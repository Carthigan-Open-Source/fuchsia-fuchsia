// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use zerocopy::{BigEndian, FromBytes, Immutable, KnownLayout, U32, U64};

/// The devictree header.
///
/// See https://devicetree-specification.readthedocs.io/en/v0.3/flattened-format.html#header
#[derive(FromBytes, Debug, KnownLayout, Immutable, Copy, Clone, Default)]
#[repr(C)]
pub struct Header {
    /// The value 0xd00dfeed.
    pub magic: U32<BigEndian>,

    /// The total size in bytes of the devicetree data structure.
    ///
    /// This includes the header, the memory reservation block, structure block, as well
    /// as any gaps between or after the blocks.
    pub totalsize: U32<BigEndian>,

    /// The offset, in bytes, of the structure block.
    pub off_dt_struct: U32<BigEndian>,

    /// The offset, in bytes, of the strings block.
    pub off_dt_strings: U32<BigEndian>,

    /// The offset, in bytes, of the memory reservation block.
    pub off_mem_rsvmap: U32<BigEndian>,

    /// The version of the devicetree structure.
    pub version: U32<BigEndian>,

    /// The lowest version of the devicetree data structure with which this version is
    /// backwards compatible.
    pub last_comp_version: U32<BigEndian>,

    /// The physical ID of the system's boot CPU.
    pub boot_cpuid_phys: U32<BigEndian>,

    /// The size, in bytes, of the strings block section.
    pub size_dt_strings: U32<BigEndian>,

    /// The size, in bytes, of the structure block section.
    pub size_dt_struct: U32<BigEndian>,
}

#[derive(FromBytes, Debug, KnownLayout, Immutable, Copy, Clone)]
#[repr(C)]
pub struct ReserveEntry {
    /// The physical address of the reserved memory region.
    pub address: U64<BigEndian>,

    /// The size, in bytes, of the reserved memory region.
    pub size: U64<BigEndian>,
}

#[derive(Debug, Default, Clone)]
pub struct Property {
    /// The name of the property, which is stored as a null-terminated string in the strings
    /// section.
    pub name: String,

    /// The value of the property.
    pub value: Vec<u8>,
}

#[derive(Debug, Default, Clone)]
pub struct Node {
    pub name: String,
    pub properties: Vec<Property>,
    pub children: Vec<Node>,
}

impl Node {
    pub(crate) fn new(name: String) -> Self {
        Node { name, properties: vec![], children: vec![] }
    }

    pub fn get_property(&self, name: &str) -> Option<&Property> {
        self.properties.iter().find(|p| p.name == name)
    }

    /// Returns the direct child whose name is exactly `name`.
    pub fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|c| c.name == name)
    }

    /// Returns a mutable reference to the direct child whose name is exactly `name`.
    pub fn child_mut(&mut self, name: &str) -> Option<&mut Node> {
        self.children.iter_mut().find(|c| c.name == name)
    }

    fn child_mut_or_insert(&mut self, name: &str) -> &mut Node {
        let index = match self.children.iter().position(|c| c.name == name) {
            Some(index) => index,
            None => {
                self.children.push(Node::new(name.to_string()));
                self.children.len() - 1
            }
        };
        &mut self.children[index]
    }
}

/// Splits an absolute devicetree path such as `/chosen/plat` into its node names.
///
/// Returns `None` if `path` does not start with `/`.
fn path_components(path: &str) -> Option<impl Iterator<Item = &str>> {
    Some(path.strip_prefix('/')?.split('/').filter(|c| !c.is_empty()))
}

#[derive(Debug, Default)]
pub struct Devicetree {
    pub header: Header,
    pub reserve_entries: Vec<ReserveEntry>,
    pub root_node: Node,
}

impl Devicetree {
    /// Returns the node at the absolute `path` (e.g. `/chosen/plat`), matching every path
    /// component exactly. `/` is the root node.
    pub fn find_path(&self, path: &str) -> Option<&Node> {
        path_components(path)?.try_fold(&self.root_node, |node, name| node.child(name))
    }

    /// Returns a mutable reference to the node at the absolute `path` (e.g. `/chosen/plat`),
    /// matching every path component exactly. `/` is the root node.
    pub fn find_path_mut(&mut self, path: &str) -> Option<&mut Node> {
        path_components(path)?.try_fold(&mut self.root_node, |node, name| node.child_mut(name))
    }

    /// Adds `node` as a child of the node at the absolute `parent_path`, creating any missing
    /// ancestors.
    ///
    /// Existing nodes are never replaced: if `parent_path` is not absolute, `node.name` is empty
    /// or contains `/`, or the parent already has a child named `node.name`, the tree is left
    /// unchanged and `node` is returned as the error.
    pub fn insert_node(&mut self, parent_path: &str, node: Node) -> Result<(), Node> {
        if node.name.is_empty() || node.name.contains('/') {
            return Err(node);
        }
        let Some(components) = path_components(parent_path) else {
            return Err(node);
        };
        let parent =
            components.fold(&mut self.root_node, |parent, name| parent.child_mut_or_insert(name));
        if parent.child(&node.name).is_some() {
            return Err(node);
        }
        parent.children.push(node);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn node(name: &str, children: Vec<Node>) -> Node {
        Node { name: name.to_string(), properties: vec![], children }
    }

    #[test]
    fn test_find_path_matches_exact_names() {
        let tree = Devicetree {
            root_node: node(
                "",
                vec![
                    node("platform@0", vec![]),
                    node("chosen", vec![node("plat", vec![]), node("config", vec![])]),
                ],
            ),
            ..Default::default()
        };

        assert_eq!(tree.find_path("/").unwrap().name, "");
        assert_eq!(tree.find_path("/chosen").unwrap().name, "chosen");
        assert_eq!(tree.find_path("/chosen/plat").unwrap().name, "plat");
        assert_eq!(tree.find_path("/platform@0").unwrap().name, "platform@0");
        assert!(tree.find_path("/plat").is_none());
        assert!(tree.find_path("/chosen/pla").is_none());
        assert!(tree.find_path("/chosen/plat/product").is_none());
        assert!(tree.find_path("").is_none());
        assert!(tree.find_path("chosen").is_none());
        assert!(tree.find_path("chosen/plat").is_none());
    }

    #[test]
    fn test_find_path_mut_updates_matching_node() {
        let mut tree = Devicetree {
            root_node: node(
                "",
                vec![node(
                    "chosen",
                    vec![Node {
                        name: "plat".to_string(),
                        properties: vec![Property { name: "product".to_string(), value: vec![1] }],
                        children: vec![],
                    }],
                )],
            ),
            ..Default::default()
        };

        assert!(tree.find_path_mut("").is_none());
        assert!(tree.find_path_mut("chosen/plat").is_none());
        assert!(tree.find_path_mut("/chosen/missing").is_none());

        let plat = tree.find_path_mut("/chosen/plat").unwrap();
        plat.properties[0].value = vec![0, 0, 0, 1];

        assert_eq!(
            tree.find_path("/chosen/plat").unwrap().get_property("product").unwrap().value,
            vec![0, 0, 0, 1]
        );
    }

    #[test]
    fn test_insert_node_creates_ancestors() {
        let mut tree = Devicetree::default();
        let plat = Node {
            name: "plat".to_string(),
            properties: vec![Property { name: "product".to_string(), value: vec![0, 0, 0, 0x80] }],
            children: vec![],
        };

        assert!(tree.insert_node("/chosen", plat).is_ok());

        let plat = tree.find_path("/chosen/plat").unwrap();
        assert_eq!(plat.get_property("product").unwrap().value, vec![0, 0, 0, 0x80]);
    }

    #[test]
    fn test_insert_node_reuses_existing_parent() {
        let mut tree = Devicetree {
            root_node: node("", vec![node("chosen", vec![node("config", vec![])])]),
            ..Default::default()
        };

        assert!(tree.insert_node("/chosen", node("plat", vec![])).is_ok());

        assert_eq!(tree.root_node.children.len(), 1);
        let chosen = tree.find_path("/chosen").unwrap();
        assert_eq!(chosen.children.len(), 2);
        assert!(chosen.child("config").is_some());
        assert!(chosen.child("plat").is_some());
    }

    #[test]
    fn test_insert_node_keeps_existing_node() {
        let existing = Node {
            name: "plat".to_string(),
            properties: vec![Property { name: "product".to_string(), value: vec![1] }],
            children: vec![],
        };
        let mut tree = Devicetree {
            root_node: node("", vec![node("chosen", vec![existing])]),
            ..Default::default()
        };

        let rejected = tree.insert_node("/chosen", node("plat", vec![])).unwrap_err();

        assert_eq!(rejected.name, "plat");
        let chosen = tree.find_path("/chosen").unwrap();
        assert_eq!(chosen.children.len(), 1);
        assert_eq!(chosen.child("plat").unwrap().get_property("product").unwrap().value, vec![1]);
    }

    #[test]
    fn test_insert_node_rejects_invalid_path_and_name() {
        let mut tree = Devicetree::default();

        assert_eq!(tree.insert_node("", node("plat", vec![])).unwrap_err().name, "plat");
        assert_eq!(tree.insert_node("chosen", node("plat", vec![])).unwrap_err().name, "plat");
        assert_eq!(tree.insert_node("/chosen", node("", vec![])).unwrap_err().name, "");
        assert_eq!(tree.insert_node("/chosen", node("a/b", vec![])).unwrap_err().name, "a/b");
        assert!(tree.root_node.children.is_empty());
    }
}
