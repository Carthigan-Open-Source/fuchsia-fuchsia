// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use bincode::Options;
use flyweights::{FlyByteStr, FlyStr};
use serde::{Deserialize, Serialize};
use sorted_vec_map::SortedVecMap;
use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use thiserror::Error;

// This is deliberately the same as ext4.
pub const ROOT_INODE_NUM: u64 = 2;

pub const S_IFDIR: u16 = 0x4000;
pub const S_IFREG: u16 = 0x8000;
pub const S_IFLNK: u16 = 0xa000;
pub const S_IFMT: u16 = 0xf000;

#[derive(Error, Debug)]
pub enum MetadataError {
    #[error("Node not found")]
    NotFound,
    #[error("Node is not a directory")]
    NotDir,
    #[error("Failed to deserialize metadata (corrupt?)")]
    FailedToDeserialize,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Metadata {
    nodes: SortedVecMap<u64, Node>,
}

const MAX_CHILD_NAME_LEN: usize = 255;

fn bincode_options() -> impl Options {
    bincode::DefaultOptions::new().with_fixint_encoding().reject_trailing_bytes()
}

fn is_valid_child_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_CHILD_NAME_LEN
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
}

fn is_valid_symlink_target(target: &str) -> bool {
    !target.is_empty() && !target.contains('\0')
}

impl Metadata {
    pub fn new() -> Self {
        Self { nodes: SortedVecMap::new() }
    }

    /// Finds the node with name `name` in directory with inode number `parent`.
    pub fn lookup(&self, parent: u64, name: &str) -> Result<u64, MetadataError> {
        self.nodes
            .get(&parent)
            .ok_or(MetadataError::NotFound)?
            .directory()
            .ok_or(MetadataError::NotDir)?
            .children
            .get(&FlyStr::from(name))
            .ok_or(MetadataError::NotFound)
            .cloned()
    }

    /// Returns the node with inode number `inode_num`.
    pub fn get(&self, inode_num: u64) -> Option<&Node> {
        self.nodes.get(&inode_num)
    }

    /// Deserializes and validates the metadata.
    ///
    /// Returns [`MetadataError::FailedToDeserialize`] if `bytes` cannot be decoded, has trailing
    /// bytes, or violates any `metadata.v1` invariant (missing or non-directory root inode, node
    /// `mode` file-type bits mismatched with [`NodeInfo`], invalid directory child name, invalid
    /// symlink target, dangling child inode, directory entry targeting [`ROOT_INODE_NUM`],
    /// hard-linked directory, or directory cycle).
    pub fn deserialize(bytes: &[u8]) -> Result<Self, MetadataError> {
        let mut metadata: Self =
            bincode_options().deserialize(bytes).map_err(|_| MetadataError::FailedToDeserialize)?;
        metadata.validate()?;
        metadata.dedup_xattrs();
        Ok(metadata)
    }

    /// Serializes the metadata.
    pub fn serialize(&self) -> Vec<u8> {
        bincode_options().serialize(self).unwrap()
    }

    /// Add a child at `path` with inode number `inode_num`.
    pub fn add_child(&mut self, path: &[&str], inode_num: u64) {
        for component in path {
            assert!(
                is_valid_child_name(component),
                "Invalid path component {component:?} in {path:?}"
            );
        }

        let mut node = self.nodes.get_mut(&ROOT_INODE_NUM).unwrap().directory_mut().unwrap();
        let mut iter = path.iter();
        let name = *iter.next_back().unwrap();
        for component in iter {
            let inode_num = *node.children.get(&FlyStr::from(*component)).unwrap();
            node = self.nodes.get_mut(&inode_num).unwrap().directory_mut().unwrap();
        }
        node.children.insert(name.into(), inode_num);
    }

    /// Inserts a directory node.  This will not add a child to a directory; see `add_child`.
    pub fn insert_directory(
        &mut self,
        inode_num: u64,
        mode: u16,
        uid: u16,
        gid: u16,
        extended_attributes: ExtendedAttributes,
    ) {
        assert_eq!(mode & S_IFMT, S_IFDIR);
        self.nodes.insert(
            inode_num,
            Node {
                info: NodeInfo::Directory(Directory { children: SortedVecMap::new() }),
                mode,
                uid,
                gid,
                extended_attributes,
            },
        );
    }

    /// Inserts a file node.  This will not add a child to a directory; see `add_child`.
    pub fn insert_file(
        &mut self,
        inode_num: u64,
        mode: u16,
        uid: u16,
        gid: u16,
        extended_attributes: ExtendedAttributes,
    ) {
        assert_eq!(mode & S_IFMT, S_IFREG);
        self.nodes.insert(
            inode_num,
            Node { info: NodeInfo::File(File), mode, uid, gid, extended_attributes },
        );
    }

    /// Inserts a symlink node.  This will not add a child to a directory; see `add_child`.
    pub fn insert_symlink(
        &mut self,
        inode_num: u64,
        target: String,
        mode: u16,
        uid: u16,
        gid: u16,
        extended_attributes: ExtendedAttributes,
    ) {
        assert_eq!(mode & S_IFMT, S_IFLNK);
        assert!(is_valid_symlink_target(&target), "Invalid symlink target {target:?}");
        self.nodes.insert(
            inode_num,
            Node {
                info: NodeInfo::Symlink(Symlink { target: target.into() }),
                mode,
                uid,
                gid,
                extended_attributes,
            },
        );
    }

    /// Validates all `metadata.v1` invariants on this [`Metadata`] instance.
    fn validate(&self) -> Result<(), MetadataError> {
        let root = self.nodes.get(&ROOT_INODE_NUM).ok_or(MetadataError::FailedToDeserialize)?;
        if root.directory().is_none() {
            return Err(MetadataError::FailedToDeserialize);
        }

        let mut parent_directories = HashMap::new();
        for (&inode_num, node) in &self.nodes {
            let expected_file_type = match node.info() {
                NodeInfo::Directory(_) => S_IFDIR,
                NodeInfo::File(_) => S_IFREG,
                NodeInfo::Symlink(_) => S_IFLNK,
            };
            if node.mode & S_IFMT != expected_file_type {
                return Err(MetadataError::FailedToDeserialize);
            }

            match node.info() {
                NodeInfo::Directory(directory) => {
                    for (name, &child_inode) in &directory.children {
                        if !is_valid_child_name(name.as_str()) {
                            return Err(MetadataError::FailedToDeserialize);
                        }
                        let child_node = self
                            .nodes
                            .get(&child_inode)
                            .ok_or(MetadataError::FailedToDeserialize)?;
                        if child_node.directory().is_some()
                            && (child_inode == ROOT_INODE_NUM
                                || parent_directories.insert(child_inode, inode_num).is_some())
                        {
                            return Err(MetadataError::FailedToDeserialize);
                        }
                    }
                }
                NodeInfo::File(_) => {}
                NodeInfo::Symlink(symlink) => {
                    if !is_valid_symlink_target(symlink.target.as_str()) {
                        return Err(MetadataError::FailedToDeserialize);
                    }
                }
            }
        }

        // Every non-root directory has at most one parent and root has none, so walking parent
        // pointers iteratively detects any remaining directory cycles (including cycles among
        // unlinked directories) in linear time without recursion. Each visited inode is tagged
        // with the walk's starting inode: encountering the current walk's tag indicates a cycle,
        // while any earlier walk's tag is already validated.
        let mut visited_by = HashMap::with_capacity(parent_directories.len());
        for &start in parent_directories.keys() {
            let mut current = start;
            loop {
                match visited_by.entry(current) {
                    Entry::Occupied(entry) if *entry.get() == start => {
                        return Err(MetadataError::FailedToDeserialize);
                    }
                    Entry::Occupied(_) => break,
                    Entry::Vacant(entry) => {
                        entry.insert(start);
                        match parent_directories.get(&current) {
                            Some(&parent) => current = parent,
                            None => break,
                        }
                    }
                }
            }
        }

        Ok(())
    }

    /// Nodes will often have the exact same set of extended attributes as other nodes. For this
    /// reason, entire sets of extended attributes are reference counted and shared between nodes.
    /// The serialized format of the metadata writes out the extended attributes along with each
    /// node. After deserializing the metadata, each node will contain its own copy of the extended
    /// attributes. This function scans all of the nodes and deduplicates the extended attributes to
    /// save memory.
    fn dedup_xattrs(&mut self) {
        let mut xattrs: HashSet<Arc<SortedVecMap<FlyByteStr, FlyByteStr>>> = HashSet::new();
        for node in self.nodes.values_mut() {
            match xattrs.get(node.extended_attributes.0.as_ref()) {
                Some(existing) => {
                    node.extended_attributes.0 = existing.clone();
                }
                None => {
                    xattrs.insert(node.extended_attributes.0.clone());
                }
            }
        }
    }
}

#[derive(Default, Clone, PartialEq, Eq, Debug)]
pub struct ExtendedAttributes(Arc<SortedVecMap<FlyByteStr, FlyByteStr>>);

impl<'de> serde::Deserialize<'de> for ExtendedAttributes {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let mut map = SortedVecMap::deserialize(deserializer)?;
        map.shrink_to_fit();
        Ok(Self(Arc::new(map)))
    }
}

impl serde::Serialize for ExtendedAttributes {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        self.0.as_ref().serialize(serializer)
    }
}

impl FromIterator<(FlyByteStr, FlyByteStr)> for ExtendedAttributes {
    fn from_iter<T: IntoIterator<Item = (FlyByteStr, FlyByteStr)>>(iter: T) -> Self {
        let mut map = SortedVecMap::from_iter(iter);
        map.shrink_to_fit();
        ExtendedAttributes(Arc::new(map))
    }
}

impl<const N: usize> From<[(FlyByteStr, FlyByteStr); N]> for ExtendedAttributes {
    fn from(value: [(FlyByteStr, FlyByteStr); N]) -> Self {
        value.into_iter().collect()
    }
}

impl From<BTreeMap<Box<[u8]>, Box<[u8]>>> for ExtendedAttributes {
    fn from(value: BTreeMap<Box<[u8]>, Box<[u8]>>) -> Self {
        value.into_iter().map(|(k, v)| (k.into(), v.into())).collect()
    }
}

impl ExtendedAttributes {
    pub fn get(&self, key: &[u8]) -> Option<&FlyByteStr> {
        self.0.get(&FlyByteStr::from(key))
    }

    pub fn keys(&self) -> impl Iterator<Item = &FlyByteStr> {
        self.0.keys()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Node {
    info: NodeInfo,
    pub mode: u16,
    pub uid: u16,
    pub gid: u16,
    pub extended_attributes: ExtendedAttributes,
}

impl Node {
    pub fn info(&self) -> &NodeInfo {
        &self.info
    }

    pub fn directory(&self) -> Option<&Directory> {
        match &self.info {
            NodeInfo::Directory(d) => Some(d),
            _ => None,
        }
    }

    pub fn directory_mut(&mut self) -> Option<&mut Directory> {
        match &mut self.info {
            NodeInfo::Directory(d) => Some(d),
            _ => None,
        }
    }

    pub fn file(&self) -> Option<&File> {
        match &self.info {
            NodeInfo::File(f) => Some(f),
            _ => None,
        }
    }

    pub fn symlink(&self) -> Option<&Symlink> {
        match &self.info {
            NodeInfo::Symlink(s) => Some(s),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
pub enum NodeInfo {
    Directory(Directory),
    File(File),
    Symlink(Symlink),
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Directory {
    pub children: SortedVecMap<FlyStr, u64>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct File;

#[derive(Debug, Serialize, Deserialize)]
pub struct Symlink {
    pub target: FlyStr,
}

#[cfg(test)]
mod tests {
    use super::{
        Directory, ExtendedAttributes, File, MAX_CHILD_NAME_LEN, Metadata, MetadataError, Node,
        NodeInfo, ROOT_INODE_NUM, S_IFDIR, S_IFLNK, S_IFREG, Symlink,
    };
    use assert_matches::assert_matches;
    use sorted_vec_map::SortedVecMap;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    #[fuchsia::test]
    fn test_serialize_and_deserialize() {
        let mut m = Metadata::new();
        let xattr: ExtendedAttributes =
            [((*b"a").into(), (*b"apple").into()), ((*b"b").into(), (*b"ball").into())].into();
        m.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 2, 3, Default::default());
        m.insert_directory(3, S_IFDIR | 0o775, 2, 3, xattr.clone());
        m.add_child(&["foo"], 3);
        m.insert_file(4, S_IFREG | 0o644, 2, 3, xattr.clone());
        m.add_child(&["foo", "bar"], 4);
        m.insert_symlink(5, "symlink-target".to_string(), S_IFLNK | 0o777, 2, 3, xattr.clone());
        m.add_child(&["foo", "baz"], 5);

        let m = Metadata::deserialize(&m.serialize()).expect("deserialize failed");
        let node = m.get(ROOT_INODE_NUM).expect("root not found");
        assert_matches!(node.info(), NodeInfo::Directory(_));
        assert_eq!(node.mode, S_IFDIR | 0o755);
        assert_eq!(node.uid, 2);
        assert_eq!(node.gid, 3);
        assert!(node.extended_attributes.is_empty());

        assert_eq!(m.lookup(ROOT_INODE_NUM, "foo").expect("foo not found"), 3);
        let node = m.get(3).expect("root not found");
        assert_matches!(node.info(), NodeInfo::Directory(_));
        assert_eq!(node.mode, S_IFDIR | 0o775);
        assert_eq!(node.uid, 2);
        assert_eq!(node.gid, 3);
        assert_eq!(&node.extended_attributes, &xattr);

        assert_eq!(m.lookup(3, "bar").expect("foo/bar not found"), 4);
        let node = m.get(4).expect("root not found");
        assert_matches!(node.info(), NodeInfo::File(_));
        assert_eq!(node.mode, S_IFREG | 0o644);
        assert_eq!(node.uid, 2);
        assert_eq!(node.gid, 3);
        assert_eq!(&node.extended_attributes, &xattr);

        assert_eq!(m.lookup(3, "baz").expect("foo/baz not found"), 5);
        let node = m.get(5).expect("root not found");
        assert_matches!(node.info(), NodeInfo::Symlink(_));
        assert_eq!(node.mode, S_IFLNK | 0o777);
        assert_eq!(node.uid, 2);
        assert_eq!(node.gid, 3);
        assert_eq!(&node.extended_attributes, &xattr);
    }

    #[fuchsia::test]
    fn test_serialization_is_deterministic() {
        // Builds a Metadata instance with fixed contents.
        let build_fs = || {
            let mut m = Metadata::new();
            let xattr: ExtendedAttributes =
                [((*b"a").into(), (*b"apple").into()), ((*b"b").into(), (*b"ball").into())].into();
            m.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 2, 3, Default::default());
            m.insert_directory(3, S_IFDIR | 0o775, 2, 3, xattr.clone());
            m.add_child(&["foo"], 3);
            m.insert_file(4, S_IFREG | 0o644, 2, 3, xattr.clone());
            m.add_child(&["foo", "bar"], 4);
            m.insert_symlink(5, "symlink-target".to_string(), S_IFLNK | 0o777, 2, 3, xattr.clone());
            m.add_child(&["foo", "baz"], 5);
            m
        };

        // Build it twice and verify that the serialized representations match.
        let data1 = build_fs().serialize();
        let data2 = build_fs().serialize();
        assert_eq!(data1, data2);
    }

    #[fuchsia::test]
    fn test_dedup_extended_attributes() {
        let mut m = Metadata::new();
        m.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 2, 3, Default::default());
        m.insert_file(3, S_IFREG, 2, 3, [("a".into(), "b".into())].into());
        m.add_child(&["foo"], 3);
        m.insert_file(4, S_IFREG, 2, 3, [("a".into(), "b".into())].into());
        m.add_child(&["bar"], 4);

        // The extended attributes are equal but they haven't been deduplicated yet.
        assert_eq!(
            m.get(3).unwrap().extended_attributes.0,
            m.get(4).unwrap().extended_attributes.0
        );
        assert!(!Arc::ptr_eq(
            &m.get(3).unwrap().extended_attributes.0,
            &m.get(4).unwrap().extended_attributes.0
        ));

        m.dedup_xattrs();
        // The extended attributes are now deduplicated.
        assert!(Arc::ptr_eq(
            &m.get(3).unwrap().extended_attributes.0,
            &m.get(4).unwrap().extended_attributes.0
        ));

        // The extended attributes are duplicated in the serialized data but get deduplicated again
        // when being deserialized.
        let m = Metadata::deserialize(&m.serialize()).unwrap();
        assert!(Arc::ptr_eq(
            &m.get(3).unwrap().extended_attributes.0,
            &m.get(4).unwrap().extended_attributes.0
        ));
    }

    #[fuchsia::test]
    fn test_extended_attribute_serialization_backwards_compatibility() {
        let xattrs = [(b"a", b"b"), (b"c", b"d"), (b"e", b"f")];
        let btree_map: BTreeMap<Box<[u8]>, Box<[u8]>> =
            xattrs.iter().map(|&(&k, &v)| (k.into(), v.into())).collect();

        let serialized = bincode::serialize(&btree_map).unwrap();

        let extended_attributes: ExtendedAttributes = bincode::deserialize(&serialized).unwrap();
        let expected_xattrs: ExtendedAttributes =
            xattrs.iter().map(|&(&k, &v)| (k.into(), v.into())).collect();
        assert_eq!(extended_attributes, expected_xattrs);
    }

    #[fuchsia::test]
    fn test_extended_attribute_serialization_forwards_compatibility() {
        let xattrs = [(b"a", b"b"), (b"c", b"d"), (b"e", b"f")];
        let extended_attributes: ExtendedAttributes =
            xattrs.iter().map(|&(&k, &v)| (k.into(), v.into())).collect();

        let serialized = bincode::serialize(&extended_attributes).unwrap();

        let btree_map: BTreeMap<Box<[u8]>, Box<[u8]>> = bincode::deserialize(&serialized).unwrap();
        let expected_xattrs: BTreeMap<Box<[u8]>, Box<[u8]>> =
            xattrs.iter().map(|&(&k, &v)| (k.into(), v.into())).collect();
        assert_eq!(btree_map, expected_xattrs);
    }

    fn make_raw_node(info: NodeInfo, mode: u16) -> Node {
        Node { info, mode, uid: 0, gid: 0, extended_attributes: Default::default() }
    }

    fn make_valid_root_metadata() -> Metadata {
        let mut metadata = Metadata::new();
        metadata.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata
    }

    fn insert_raw_child(metadata: &mut Metadata, parent: u64, name: &str, child: u64) {
        metadata
            .nodes
            .get_mut(&parent)
            .unwrap()
            .directory_mut()
            .unwrap()
            .children
            .insert(name.into(), child);
    }

    #[fuchsia::test]
    fn test_serialize_matches_bincode_default_format() {
        let mut metadata = Metadata::new();
        let xattrs: ExtendedAttributes =
            [((*b"user.a").into(), (*b"apple").into()), ((*b"user.b").into(), (*b"ball").into())]
                .into();
        metadata.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 2, 3, Default::default());
        metadata.insert_directory(3, S_IFDIR | 0o775, 2, 3, xattrs.clone());
        metadata.add_child(&["foo"], 3);
        metadata.insert_file(4, S_IFREG | 0o644, 2, 3, xattrs.clone());
        metadata.add_child(&["foo", "bar"], 4);
        metadata.insert_symlink(5, "symlink-target".to_string(), S_IFLNK | 0o777, 2, 3, xattrs);
        metadata.add_child(&["foo", "baz"], 5);

        assert_eq!(metadata.serialize(), bincode::serialize(&metadata).unwrap());
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_trailing_bytes() {
        let metadata = make_valid_root_metadata();
        let mut bytes = metadata.serialize();
        bytes.push(0);
        assert_matches!(Metadata::deserialize(&bytes), Err(MetadataError::FailedToDeserialize));
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid path component")]
    fn test_add_child_rejects_empty_path_component() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_file(3, S_IFREG | 0o644, 0, 0, Default::default());
        metadata.add_child(&[""], 3);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid path component")]
    fn test_add_child_rejects_empty_nested_path_component() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["foo"], 3);
        metadata.insert_file(4, S_IFREG | 0o644, 0, 0, Default::default());
        metadata.add_child(&["foo", ""], 4);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid path component")]
    fn test_add_child_rejects_overlong_path_component() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_file(3, S_IFREG | 0o644, 0, 0, Default::default());
        let overlong_name = "a".repeat(MAX_CHILD_NAME_LEN + 1);
        metadata.add_child(&[overlong_name.as_str()], 3);
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid symlink target")]
    fn test_insert_symlink_rejects_empty_target() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_symlink(3, String::new(), S_IFLNK | 0o777, 0, 0, Default::default());
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid symlink target")]
    fn test_insert_symlink_rejects_nul_target() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_symlink(3, "\0".to_string(), S_IFLNK | 0o777, 0, 0, Default::default());
    }

    #[fuchsia::test(logging = false)]
    #[should_panic(expected = "Invalid symlink target")]
    fn test_insert_symlink_rejects_embedded_nul_target() {
        let mut metadata = make_valid_root_metadata();
        metadata.insert_symlink(3, "a\0b".to_string(), S_IFLNK | 0o777, 0, 0, Default::default());
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_missing_root_inode() {
        let empty = Metadata::new();
        assert_matches!(
            Metadata::deserialize(&empty.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        let mut without_root = Metadata::new();
        without_root.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        assert_matches!(
            Metadata::deserialize(&without_root.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_non_directory_root_inode() {
        let invalid_roots = [
            make_raw_node(NodeInfo::File(File), S_IFREG | 0o644),
            make_raw_node(NodeInfo::File(File), S_IFDIR | 0o755),
            make_raw_node(NodeInfo::Symlink(Symlink { target: "target".into() }), S_IFLNK | 0o777),
            make_raw_node(NodeInfo::Symlink(Symlink { target: "target".into() }), S_IFDIR | 0o755),
        ];

        for root_node in invalid_roots {
            let mut nodes = SortedVecMap::new();
            nodes.insert(ROOT_INODE_NUM, root_node);
            let metadata = Metadata { nodes };
            assert_matches!(
                Metadata::deserialize(&metadata.serialize()),
                Err(MetadataError::FailedToDeserialize)
            );
        }
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_invalid_root_mode() {
        for invalid_mode in [0, 0o755, S_IFREG | 0o755, S_IFLNK | 0o755] {
            let mut nodes = SortedVecMap::new();
            nodes.insert(
                ROOT_INODE_NUM,
                make_raw_node(
                    NodeInfo::Directory(Directory { children: SortedVecMap::new() }),
                    invalid_mode,
                ),
            );
            let metadata = Metadata { nodes };
            assert_matches!(
                Metadata::deserialize(&metadata.serialize()),
                Err(MetadataError::FailedToDeserialize),
                "expected root mode {invalid_mode:#o} to be rejected"
            );
        }
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_mismatched_non_root_node_mode() {
        let cases: [(&str, fn() -> NodeInfo, [u16; 4]); 3] = [
            (
                "directory",
                || NodeInfo::Directory(Directory { children: SortedVecMap::new() }),
                [0, 0o755, S_IFREG | 0o755, S_IFLNK | 0o755],
            ),
            ("file", || NodeInfo::File(File), [0, 0o644, S_IFDIR | 0o644, S_IFLNK | 0o644]),
            (
                "symlink",
                || NodeInfo::Symlink(Symlink { target: "target".into() }),
                [0, 0o777, S_IFDIR | 0o777, S_IFREG | 0o777],
            ),
        ];

        for (label, make_info, invalid_modes) in cases {
            for invalid_mode in invalid_modes {
                // Linked child node.
                let mut linked = make_valid_root_metadata();
                linked.nodes.insert(3, make_raw_node(make_info(), invalid_mode));
                linked.add_child(&["entry"], 3);
                assert_matches!(
                    Metadata::deserialize(&linked.serialize()),
                    Err(MetadataError::FailedToDeserialize),
                    "expected linked {label} with mode {invalid_mode:#o} to be rejected"
                );

                // Unlinked node still present in the inode table.
                let mut unlinked = make_valid_root_metadata();
                unlinked.nodes.insert(3, make_raw_node(make_info(), invalid_mode));
                assert_matches!(
                    Metadata::deserialize(&unlinked.serialize()),
                    Err(MetadataError::FailedToDeserialize),
                    "expected unlinked {label} with mode {invalid_mode:#o} to be rejected"
                );
            }
        }
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_invalid_directory_child_names() {
        let overlong_name = "a".repeat(MAX_CHILD_NAME_LEN + 1);
        let invalid_names = ["", ".", "..", "a/b", "/", "a\0b", "\0", overlong_name.as_str()];

        for invalid_name in invalid_names {
            // Invalid name directly in root directory.
            let mut in_root = make_valid_root_metadata();
            in_root.insert_file(3, S_IFREG | 0o644, 0, 0, Default::default());
            insert_raw_child(&mut in_root, ROOT_INODE_NUM, invalid_name, 3);
            assert_matches!(
                Metadata::deserialize(&in_root.serialize()),
                Err(MetadataError::FailedToDeserialize),
                "expected invalid root child name {invalid_name:?} to be rejected"
            );

            // Invalid name in a nested subdirectory.
            let mut in_subdir = make_valid_root_metadata();
            in_subdir.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
            in_subdir.add_child(&["subdir"], 3);
            in_subdir.insert_file(4, S_IFREG | 0o644, 0, 0, Default::default());
            insert_raw_child(&mut in_subdir, 3, invalid_name, 4);
            assert_matches!(
                Metadata::deserialize(&in_subdir.serialize()),
                Err(MetadataError::FailedToDeserialize),
                "expected invalid subdir child name {invalid_name:?} to be rejected"
            );
        }
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_invalid_symlink_targets() {
        for invalid_target in ["", "\0", "a\0b", "target\0"] {
            // Linked symlink under root.
            let mut linked = make_valid_root_metadata();
            linked.nodes.insert(
                3,
                make_raw_node(
                    NodeInfo::Symlink(Symlink { target: invalid_target.into() }),
                    S_IFLNK | 0o777,
                ),
            );
            linked.add_child(&["link"], 3);
            assert_matches!(
                Metadata::deserialize(&linked.serialize()),
                Err(MetadataError::FailedToDeserialize),
                "expected linked symlink target {invalid_target:?} to be rejected"
            );

            // Unlinked symlink still present in the inode table.
            let mut unlinked = make_valid_root_metadata();
            unlinked.nodes.insert(
                3,
                make_raw_node(
                    NodeInfo::Symlink(Symlink { target: invalid_target.into() }),
                    S_IFLNK | 0o777,
                ),
            );
            assert_matches!(
                Metadata::deserialize(&unlinked.serialize()),
                Err(MetadataError::FailedToDeserialize),
                "expected unlinked symlink target {invalid_target:?} to be rejected"
            );
        }
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_dangling_child_inode() {
        // Dangling child inode in root directory.
        let mut in_root = make_valid_root_metadata();
        insert_raw_child(&mut in_root, ROOT_INODE_NUM, "dangling", 99);
        assert_matches!(
            Metadata::deserialize(&in_root.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Dangling child inode in a nested subdirectory.
        let mut in_subdir = make_valid_root_metadata();
        in_subdir.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        in_subdir.add_child(&["subdir"], 3);
        insert_raw_child(&mut in_subdir, 3, "dangling", 99);
        assert_matches!(
            Metadata::deserialize(&in_subdir.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_directory_entry_targeting_root() {
        // Root pointing to itself.
        let mut root_self_link = make_valid_root_metadata();
        insert_raw_child(&mut root_self_link, ROOT_INODE_NUM, "self", ROOT_INODE_NUM);
        assert_matches!(
            Metadata::deserialize(&root_self_link.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Nested subdirectory pointing back to root.
        let mut subdir_to_root = make_valid_root_metadata();
        subdir_to_root.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        subdir_to_root.add_child(&["subdir"], 3);
        insert_raw_child(&mut subdir_to_root, 3, "root", ROOT_INODE_NUM);
        assert_matches!(
            Metadata::deserialize(&subdir_to_root.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Unlinked directory pointing to root.
        let mut unlinked_to_root = make_valid_root_metadata();
        unlinked_to_root.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        insert_raw_child(&mut unlinked_to_root, 3, "root", ROOT_INODE_NUM);
        assert_matches!(
            Metadata::deserialize(&unlinked_to_root.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_hard_linked_directory() {
        // Same directory referenced twice from root.
        let mut duplicate_in_root = make_valid_root_metadata();
        duplicate_in_root.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        duplicate_in_root.add_child(&["first"], 3);
        duplicate_in_root.add_child(&["second"], 3);
        assert_matches!(
            Metadata::deserialize(&duplicate_in_root.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Same directory referenced from two distinct parent directories.
        let mut two_parents = make_valid_root_metadata();
        two_parents.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        two_parents.add_child(&["parent_a"], 3);
        two_parents.insert_directory(4, S_IFDIR | 0o755, 0, 0, Default::default());
        two_parents.add_child(&["parent_b"], 4);
        two_parents.insert_directory(5, S_IFDIR | 0o755, 0, 0, Default::default());
        two_parents.add_child(&["parent_a", "shared"], 5);
        two_parents.add_child(&["parent_b", "shared"], 5);
        assert_matches!(
            Metadata::deserialize(&two_parents.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );
    }

    #[fuchsia::test]
    fn test_deserialize_rejects_directory_cycles() {
        // Reachable cycle: root -> 3 -> 4 -> 3.
        let mut reachable_cycle = make_valid_root_metadata();
        reachable_cycle.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        reachable_cycle.add_child(&["a"], 3);
        reachable_cycle.insert_directory(4, S_IFDIR | 0o755, 0, 0, Default::default());
        reachable_cycle.add_child(&["a", "b"], 4);
        insert_raw_child(&mut reachable_cycle, 4, "back", 3);
        assert_matches!(
            Metadata::deserialize(&reachable_cycle.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Unlinked self-loop: 3 -> 3.
        let mut unlinked_self_loop = make_valid_root_metadata();
        unlinked_self_loop.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        insert_raw_child(&mut unlinked_self_loop, 3, "self", 3);
        assert_matches!(
            Metadata::deserialize(&unlinked_self_loop.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Unlinked multi-node cycle: 3 -> 4 -> 3.
        let mut unlinked_cycle = make_valid_root_metadata();
        unlinked_cycle.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        unlinked_cycle.insert_directory(4, S_IFDIR | 0o755, 0, 0, Default::default());
        insert_raw_child(&mut unlinked_cycle, 3, "next", 4);
        insert_raw_child(&mut unlinked_cycle, 4, "prev", 3);
        assert_matches!(
            Metadata::deserialize(&unlinked_cycle.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );

        // Unlinked cycle with a branching descendant: 3 -> 4 -> 5 -> 3 and 4 -> 6.
        let mut unlinked_cycle_with_branch = make_valid_root_metadata();
        for inode in [3, 4, 5, 6] {
            unlinked_cycle_with_branch.insert_directory(
                inode,
                S_IFDIR | 0o755,
                0,
                0,
                Default::default(),
            );
        }
        insert_raw_child(&mut unlinked_cycle_with_branch, 3, "d4", 4);
        insert_raw_child(&mut unlinked_cycle_with_branch, 4, "d5", 5);
        insert_raw_child(&mut unlinked_cycle_with_branch, 5, "d3", 3);
        insert_raw_child(&mut unlinked_cycle_with_branch, 4, "branch", 6);
        assert_matches!(
            Metadata::deserialize(&unlinked_cycle_with_branch.serialize()),
            Err(MetadataError::FailedToDeserialize)
        );
    }

    #[fuchsia::test]
    fn test_deserialize_accepts_valid_edge_cases() {
        // Root-only metadata.
        let root_only = make_valid_root_metadata();
        let deserialized_root = Metadata::deserialize(&root_only.serialize())
            .expect("root-only metadata should deserialize");
        assert!(deserialized_root.get(ROOT_INODE_NUM).unwrap().directory().is_some());

        // Special permission bits, valid dot-containing names, max-length child name,
        // hard-linked files, and an unlinked non-cyclic directory subtree.
        let mut metadata = Metadata::new();
        metadata.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o3777, 0, 0, Default::default());
        metadata.insert_file(3, S_IFREG | 0o4755, 0, 0, Default::default());
        metadata.add_child(&[".hidden"], 3);
        metadata.add_child(&["a..b"], 3);
        let max_len_name = "a".repeat(MAX_CHILD_NAME_LEN);
        metadata.add_child(&[max_len_name.as_str()], 3);
        metadata.insert_symlink(
            4,
            "../target".to_string(),
            S_IFLNK | 0o777,
            0,
            0,
            Default::default(),
        );
        metadata.add_child(&["..leading"], 4);
        metadata.insert_directory(5, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.insert_directory(6, S_IFDIR | 0o755, 0, 0, Default::default());
        insert_raw_child(&mut metadata, 5, "nested", 6);
        insert_raw_child(&mut metadata, 6, "file", 3);

        let deserialized = Metadata::deserialize(&metadata.serialize())
            .expect("valid metadata should deserialize");
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, ".hidden").unwrap(), 3);
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, "a..b").unwrap(), 3);
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, max_len_name.as_str()).unwrap(), 3);
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, "..leading").unwrap(), 4);
        assert_eq!(deserialized.lookup(5, "nested").unwrap(), 6);
        assert_eq!(deserialized.lookup(6, "file").unwrap(), 3);
    }

    #[fuchsia::test]
    fn test_deserialize_accepts_branching_directory_tree() {
        // Multi-level branching tree with sibling subdirectories sharing ancestors so cycle
        // detection exercises already-validated ancestor walks.
        let mut metadata = make_valid_root_metadata();
        metadata.insert_directory(3, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a"], 3);
        metadata.insert_directory(4, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a", "a1"], 4);
        metadata.insert_directory(5, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a", "a1", "leaf1"], 5);
        metadata.insert_directory(6, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a", "a1", "leaf2"], 6);
        metadata.insert_directory(7, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a", "a2"], 7);
        metadata.insert_directory(8, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["a", "a2", "leaf3"], 8);
        metadata.insert_directory(9, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["b"], 9);
        metadata.insert_directory(10, S_IFDIR | 0o755, 0, 0, Default::default());
        metadata.add_child(&["b", "b1"], 10);
        metadata.insert_file(11, S_IFREG | 0o644, 0, 0, Default::default());
        metadata.add_child(&["a", "a1", "leaf1", "file"], 11);
        metadata.add_child(&["b", "b1", "file_hardlink"], 11);

        let deserialized = Metadata::deserialize(&metadata.serialize())
            .expect("branching directory tree should deserialize");
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, "a").unwrap(), 3);
        assert_eq!(deserialized.lookup(3, "a1").unwrap(), 4);
        assert_eq!(deserialized.lookup(4, "leaf1").unwrap(), 5);
        assert_eq!(deserialized.lookup(4, "leaf2").unwrap(), 6);
        assert_eq!(deserialized.lookup(3, "a2").unwrap(), 7);
        assert_eq!(deserialized.lookup(7, "leaf3").unwrap(), 8);
        assert_eq!(deserialized.lookup(ROOT_INODE_NUM, "b").unwrap(), 9);
        assert_eq!(deserialized.lookup(9, "b1").unwrap(), 10);
        assert_eq!(deserialized.lookup(5, "file").unwrap(), 11);
        assert_eq!(deserialized.lookup(10, "file_hardlink").unwrap(), 11);
    }
}
