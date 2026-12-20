// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A simple EROFS serializer for testing and benchmarks. Emits compact inodes using `FlatInline`
//! when a file's tail fits within the metadata block and `FlatPlain` otherwise.
//!
//! [`SpecialNode`] adds POSIX special-node serialization. Inline extended attributes, ownership
//! (`uid`/`gid`), extended inodes, and metadata overrides are currently supported on special nodes
//! only; `Directory`, `File`, and `Symlink` remain unchanged to avoid caller churn.

use erofs::{FileType, InodeDataLayout, format};
use linux_uapi::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFREG, S_IFSOCK};
use zerocopy::IntoBytes;
use zerocopy::byteorder::little_endian::{U16 as LEU16, U32 as LEU32, U64 as LEU64};

const BLOCK_SIZE: usize = 4096;
const INODE_SIZE: usize = format::INODE_SLOT_SIZE as usize;
const EXTENDED_INODE_SIZE: usize = std::mem::size_of::<format::InodeExtended>();
const MAX_INLINE_TAIL_LEN: usize = BLOCK_SIZE - INODE_SIZE;
const DEFAULT_EPOCH_SECS: u64 = 1700000000;
const PERMISSION_MASK: u16 = 0o7777;
const DEFAULT_SPECIAL_PERMISSIONS: u16 = 0o644;

/// Encodes a Linux device number (`major`, `minor`) using the 32-bit `new_encode_dev` layout.
///
/// `major` must fit in 12 bits (`0..=0xfff`) and `minor` must fit in 20 bits (`0..=0xfffff`).
pub fn encode_rdev(major: u32, minor: u32) -> u32 {
    assert!(major <= 0xfff, "device major {major:#x} exceeds 12-bit new_encode_dev limit");
    assert!(minor <= 0xfffff, "device minor {minor:#x} exceeds 20-bit new_encode_dev limit");
    (minor & 0xff) | (major << 8) | ((minor & 0xfff00) << 12)
}

/// Kind of POSIX special file node.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SpecialNodeKind {
    /// Character device (`S_IFCHR`).
    CharDev,
    /// Block device (`S_IFBLK`).
    BlockDev,
    /// Named pipe / FIFO (`S_IFIFO`).
    Fifo,
    /// Unix domain socket (`S_IFSOCK`).
    Socket,
}

impl SpecialNodeKind {
    fn mode_bits(self) -> u16 {
        match self {
            Self::CharDev => S_IFCHR as u16,
            Self::BlockDev => S_IFBLK as u16,
            Self::Fifo => S_IFIFO as u16,
            Self::Socket => S_IFSOCK as u16,
        }
    }

    fn file_type(self) -> FileType {
        match self {
            Self::CharDev => FileType::ChrDev,
            Self::BlockDev => FileType::BlkDev,
            Self::Fifo => FileType::Fifo,
            Self::Socket => FileType::Sock,
        }
    }
}

/// A POSIX special file node to be serialized.
///
/// Defaults to a compact `FlatPlain` inode with permissions `0o644`, `uid = 0`, `gid = 0`, and
/// `size = 0`.
#[derive(Debug, Clone)]
pub struct SpecialNode {
    name: String,
    kind: SpecialNodeKind,
    permissions: u16,
    i_u: u32,
    uid: u32,
    gid: u32,
    xattrs: Vec<(Vec<u8>, Vec<u8>)>,
    extended: bool,
    data_layout: InodeDataLayout,
    size: u64,
    trailing_bytes: Vec<u8>,
}

impl SpecialNode {
    fn new(name: impl Into<String>, kind: SpecialNodeKind, i_u: u32) -> Self {
        Self {
            name: name.into(),
            kind,
            permissions: DEFAULT_SPECIAL_PERMISSIONS,
            i_u,
            uid: 0,
            gid: 0,
            xattrs: Vec::new(),
            extended: false,
            data_layout: InodeDataLayout::FlatPlain,
            size: 0,
            trailing_bytes: Vec::new(),
        }
    }

    /// Creates a character device node with the given Linux `(major, minor)` device numbers.
    pub fn char_dev(name: impl Into<String>, major: u32, minor: u32) -> Self {
        Self::new(name, SpecialNodeKind::CharDev, encode_rdev(major, minor))
    }

    /// Creates a block device node with the given Linux `(major, minor)` device numbers.
    pub fn block_dev(name: impl Into<String>, major: u32, minor: u32) -> Self {
        Self::new(name, SpecialNodeKind::BlockDev, encode_rdev(major, minor))
    }

    /// Creates a FIFO (named pipe) node.
    pub fn fifo(name: impl Into<String>) -> Self {
        Self::new(name, SpecialNodeKind::Fifo, 0)
    }

    /// Creates a Unix domain socket node.
    pub fn socket(name: impl Into<String>) -> Self {
        Self::new(name, SpecialNodeKind::Socket, 0)
    }

    /// Returns the entry name of this node.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Sets the permission bits (lower 12 bits of the POSIX mode, `0..=0o7777`).
    pub fn permissions(mut self, permissions: u16) -> Self {
        assert_eq!(
            permissions & !PERMISSION_MASK,
            0,
            "permissions {permissions:#o} must not include file type bits"
        );
        self.permissions = permissions;
        self
    }

    /// Sets the owner UID. Values above `u16::MAX` require [`Self::extended`].
    pub fn uid(mut self, uid: u32) -> Self {
        self.uid = uid;
        self
    }

    /// Sets the owner GID. Values above `u16::MAX` require [`Self::extended`].
    pub fn gid(mut self, gid: u32) -> Self {
        self.gid = gid;
        self
    }

    /// Appends an inline extended attribute using a built-in EROFS namespace prefix (`user.`,
    /// `system.posix_acl_access`, `system.posix_acl_default`, `trusted.`, or `security.`).
    pub fn xattr(mut self, name: impl Into<Vec<u8>>, value: impl Into<Vec<u8>>) -> Self {
        self.xattrs.push((name.into(), value.into()));
        self
    }

    /// Emits a 64-byte extended inode instead of a 32-byte compact inode.
    pub fn extended(mut self) -> Self {
        self.extended = true;
        self
    }

    /// Overrides the on-disk inode data layout bits (for testing malformed or edge-case images).
    pub fn data_layout(mut self, data_layout: InodeDataLayout) -> Self {
        self.data_layout = data_layout;
        self
    }

    /// Overrides the on-disk inode size field. Values above `u32::MAX` require [`Self::extended`].
    pub fn size(mut self, size: u64) -> Self {
        self.size = size;
        self
    }

    /// Overrides the raw 32-bit `i_u` field directly.
    pub fn raw_i_u(mut self, i_u: u32) -> Self {
        self.i_u = i_u;
        self
    }

    /// Appends raw bytes immediately after the inode and any inline extended attributes.
    pub fn trailing_bytes(mut self, trailing_bytes: impl Into<Vec<u8>>) -> Self {
        self.trailing_bytes = trailing_bytes.into();
        self
    }
}

/// A node in the tree to be serialized.
#[derive(Debug, Clone)]
pub enum SerializerNode {
    /// A directory with node children.
    Directory { name: String, entries: Vec<SerializerNode> },
    /// A file with byte contents.
    File { name: String, data: Vec<u8> },
    /// A symlink pointing to a target.
    Symlink { name: String, target: Vec<u8> },
    /// A POSIX special file (character device, block device, FIFO, or socket).
    Special(SpecialNode),
}

impl SerializerNode {
    pub fn name(&self) -> &str {
        match self {
            Self::Directory { name, .. } => name,
            Self::File { name, .. } => name,
            Self::Symlink { name, .. } => name,
            Self::Special(special) => special.name(),
        }
    }
}

fn encode_data_layout(layout: InodeDataLayout) -> u16 {
    match layout {
        InodeDataLayout::FlatPlain => 0,
        InodeDataLayout::CompressedFull => 1,
        InodeDataLayout::FlatInline => 2,
        InodeDataLayout::CompressedCompact => 3,
    }
}

fn encode_inline_xattrs(xattrs: &[(Vec<u8>, Vec<u8>)]) -> (u16, Vec<u8>) {
    if xattrs.is_empty() {
        return (0, Vec::new());
    }

    let header = format::XattrInlineBodyHeader {
        name_filter: LEU32::new(0),
        shared_count: 0,
        reserved: [0; 7],
    };
    let header_size = std::mem::size_of::<format::XattrInlineBodyHeader>();
    let mut buf = header.as_bytes().to_vec();

    for (name, value) in xattrs {
        let (name_index, suffix) = if name == b"system.posix_acl_access" {
            (2, b"".as_slice())
        } else if name == b"system.posix_acl_default" {
            (3, b"".as_slice())
        } else if let Some(suffix) = name.strip_prefix(b"user.") {
            (1, suffix)
        } else if let Some(suffix) = name.strip_prefix(b"trusted.") {
            (4, suffix)
        } else if let Some(suffix) = name.strip_prefix(b"security.") {
            (6, suffix)
        } else {
            panic!(
                "unsupported xattr prefix in {:?}; expected a built-in EROFS prefix",
                String::from_utf8_lossy(name)
            );
        };
        let name_len = u8::try_from(suffix.len()).expect("xattr name suffix exceeds u8::MAX");
        let value_size = u16::try_from(value.len()).expect("xattr value exceeds u16::MAX");
        let entry = format::XattrEntry { name_len, name_index, value_size: LEU16::new(value_size) };
        buf.extend_from_slice(entry.as_bytes());
        buf.extend_from_slice(suffix);
        buf.extend_from_slice(value);
        buf.resize(buf.len().next_multiple_of(4), 0);
    }

    let xattr_icount = u16::try_from((buf.len() - header_size) / 4 + 1)
        .expect("inline xattr region exceeds xattr_icount range");
    (xattr_icount, buf)
}

struct FlatNode {
    nid: u64,
    inode_offset: usize,
    is_inline: bool,
    file_type: FileType,
    contents: FlatNodeContents,
    data_block: u32,
    size: u64,
}

enum FlatNodeContents {
    Directory {
        // (name, node_index, file_type)
        entries: Vec<(String, usize, FileType)>,
        blocks: Vec<[u8; BLOCK_SIZE]>,
    },
    File {
        data: Vec<u8>,
    },
    Symlink {
        target: Vec<u8>,
    },
    Special {
        spec: SpecialNode,
        xattr_icount: u16,
        xattr_bytes: Vec<u8>,
    },
}

fn add_node(node: &SerializerNode, nodes: &mut Vec<FlatNode>, parent_idx: usize) -> usize {
    let idx = nodes.len();
    match node {
        SerializerNode::Directory { name: _, entries } => {
            nodes.push(FlatNode {
                nid: 0,
                inode_offset: 0,
                is_inline: false,
                file_type: FileType::Dir,
                contents: FlatNodeContents::Directory { entries: Vec::new(), blocks: Vec::new() },
                data_block: 0,
                size: 0,
            });

            let mut child_entries = Vec::new();
            child_entries.push((".".to_string(), idx, FileType::Dir));
            child_entries.push(("..".to_string(), parent_idx, FileType::Dir));

            for child in entries {
                let child_name = child.name().to_string();
                let child_idx = add_node(child, nodes, idx);
                let child_type = nodes[child_idx].file_type;
                child_entries.push((child_name, child_idx, child_type));
            }

            child_entries.sort_by(|a, b| a.0.cmp(&b.0));
            nodes[idx].contents =
                FlatNodeContents::Directory { entries: child_entries, blocks: Vec::new() };
        }
        SerializerNode::File { name: _, data } => {
            nodes.push(FlatNode {
                nid: 0,
                inode_offset: 0,
                is_inline: false,
                file_type: FileType::RegFile,
                contents: FlatNodeContents::File { data: data.clone() },
                data_block: 0,
                size: 0,
            });
        }
        SerializerNode::Symlink { name: _, target } => {
            nodes.push(FlatNode {
                nid: 0,
                inode_offset: 0,
                is_inline: false,
                file_type: FileType::Symlink,
                contents: FlatNodeContents::Symlink { target: target.clone() },
                data_block: 0,
                size: 0,
            });
        }
        SerializerNode::Special(spec) => {
            let (xattr_icount, xattr_bytes) = encode_inline_xattrs(&spec.xattrs);
            nodes.push(FlatNode {
                nid: 0,
                inode_offset: 0,
                is_inline: false,
                file_type: spec.kind.file_type(),
                contents: FlatNodeContents::Special {
                    spec: spec.clone(),
                    xattr_icount,
                    xattr_bytes,
                },
                data_block: 0,
                size: spec.size,
            });
        }
    }
    idx
}

fn pack_directory_blocks(
    entries: &[(String, usize, FileType)],
    nodes: &[FlatNode],
) -> Vec<[u8; BLOCK_SIZE]> {
    let mut blocks = Vec::new();
    let mut start = 0;
    while start < entries.len() {
        let mut end = start;
        let mut names_len = 0usize;
        while end < entries.len() {
            let next_count = end - start + 1;
            let next_names_len = names_len + entries[end].0.len();
            if next_count * format::DIRENT_SIZE + next_names_len > BLOCK_SIZE {
                break;
            }
            names_len = next_names_len;
            end += 1;
        }
        assert!(end > start, "Single directory entry exceeds 4096-byte block size");

        let slice = &entries[start..end];
        let mut dir_block = [0u8; BLOCK_SIZE];
        let mut current_nameoff = (slice.len() * format::DIRENT_SIZE) as u16;
        let mut dirents = Vec::with_capacity(slice.len());
        let mut name_bytes = Vec::with_capacity(names_len);

        for (name, target_idx, file_type) in slice {
            dirents.push(format::Dirent {
                nid: LEU64::new(nodes[*target_idx].nid),
                nameoff: LEU16::new(current_nameoff),
                file_type: *file_type as u8,
                reserved: 0,
            });
            name_bytes.extend_from_slice(name.as_bytes());
            current_nameoff += name.len() as u16;
        }

        let dirents_bytes = dirents.as_slice().as_bytes();
        dir_block[..dirents_bytes.len()].copy_from_slice(dirents_bytes);
        let names_start = dirents_bytes.len();
        dir_block[names_start..names_start + name_bytes.len()].copy_from_slice(&name_bytes);
        blocks.push(dir_block);
        start = end;
    }
    blocks
}

struct ResolvedInodeFields {
    extended: bool,
    data_layout: InodeDataLayout,
    mode: u16,
    link_count: u32,
    i_u: u32,
    uid: u32,
    gid: u32,
    xattr_icount: u16,
}

impl Default for ResolvedInodeFields {
    fn default() -> Self {
        Self {
            extended: false,
            data_layout: InodeDataLayout::FlatPlain,
            mode: 0,
            link_count: 1,
            i_u: 0,
            uid: 100,
            gid: 200,
            xattr_icount: 0,
        }
    }
}

/// Serialize a directory tree into an EROFS image.
///
/// Directories, files, and symlinks are emitted as compact inodes (`FlatInline` when a file's tail
/// fits within a metadata block, and `FlatPlain` otherwise). [`SpecialNode`] entries can also emit
/// extended inodes, inline extended attributes, ownership overrides, and metadata overrides.
pub fn serialize(root_entries: &[SerializerNode]) -> Vec<u8> {
    let mut nodes = Vec::<FlatNode>::new();

    // Create root directory at index 0 (which will receive NID 0 at offset 4096).
    nodes.push(FlatNode {
        nid: 0,
        inode_offset: 0,
        is_inline: false,
        file_type: FileType::Dir,
        contents: FlatNodeContents::Directory { entries: Vec::new(), blocks: Vec::new() },
        data_block: 0,
        size: 0,
    });

    let mut root_child_entries = Vec::new();
    root_child_entries.push((".".to_string(), 0, FileType::Dir));
    root_child_entries.push(("..".to_string(), 0, FileType::Dir));

    for child in root_entries {
        let child_name = child.name().to_string();
        let child_idx = add_node(child, &mut nodes, 0);
        let child_type = nodes[child_idx].file_type;
        root_child_entries.push((child_name, child_idx, child_type));
    }

    root_child_entries.sort_by(|a, b| a.0.cmp(&b.0));
    nodes[0].contents =
        FlatNodeContents::Directory { entries: root_child_entries, blocks: Vec::new() };

    // 1. Assign metadata offsets and NIDs in the metadata zone (starting at block 1 = byte 4096).
    // Files with a non-zero tail <= 4064 bytes use FlatInline so their tail sits immediately after
    // their 32-byte InodeCompact within the same 4096-byte metadata block. Special nodes may also
    // use 64-byte extended inodes, inline extended attributes, and trailing bytes.
    let meta_base = BLOCK_SIZE;
    let mut current_meta_offset = meta_base;
    for node in &mut nodes {
        let required_meta_bytes = match &node.contents {
            FlatNodeContents::File { data } => {
                let tail_len = data.len() % BLOCK_SIZE;
                if tail_len > 0 && tail_len <= MAX_INLINE_TAIL_LEN {
                    node.is_inline = true;
                    INODE_SIZE + tail_len
                } else {
                    INODE_SIZE
                }
            }
            FlatNodeContents::Special { spec, xattr_bytes, .. } => {
                let inode_bytes = if spec.extended { EXTENDED_INODE_SIZE } else { INODE_SIZE };
                inode_bytes + xattr_bytes.len() + spec.trailing_bytes.len()
            }
            FlatNodeContents::Directory { .. } | FlatNodeContents::Symlink { .. } => INODE_SIZE,
        };
        assert!(
            required_meta_bytes <= BLOCK_SIZE,
            "node metadata ({required_meta_bytes} bytes) exceeds {BLOCK_SIZE}-byte block size"
        );
        if (current_meta_offset % BLOCK_SIZE) + required_meta_bytes > BLOCK_SIZE {
            current_meta_offset = current_meta_offset.next_multiple_of(BLOCK_SIZE);
        }
        node.inode_offset = current_meta_offset;
        node.nid = ((current_meta_offset - meta_base) / INODE_SIZE) as u64;
        current_meta_offset =
            (current_meta_offset + required_meta_bytes).next_multiple_of(INODE_SIZE);
    }

    // 2. Build directory blocks first now that all NIDs are assigned, then allocate file and
    // symlink data blocks so directory lookups do not sit adjacent to file data blocks.
    let data_start_block = current_meta_offset.div_ceil(BLOCK_SIZE) as u32;
    let mut next_free_block = std::cmp::max(2, data_start_block);

    for i in 0..nodes.len() {
        if let FlatNodeContents::Directory { entries, .. } = &nodes[i].contents {
            let blocks = pack_directory_blocks(entries, &nodes);
            nodes[i].data_block = next_free_block;
            nodes[i].size = (blocks.len() * BLOCK_SIZE) as u64;
            next_free_block += blocks.len() as u32;
            if let FlatNodeContents::Directory { blocks: dst_blocks, .. } = &mut nodes[i].contents {
                *dst_blocks = blocks;
            }
        }
    }

    for node in &mut nodes {
        match &node.contents {
            FlatNodeContents::Directory { .. } | FlatNodeContents::Special { .. } => {}
            FlatNodeContents::File { data } => {
                let len = data.len() as u64;
                node.size = len;
                let data_blocks = if node.is_inline {
                    (len / BLOCK_SIZE as u64) as u32
                } else {
                    len.div_ceil(BLOCK_SIZE as u64) as u32
                };
                if data_blocks > 0 {
                    node.data_block = next_free_block;
                    next_free_block += data_blocks;
                } else {
                    node.data_block = 0;
                }
            }
            FlatNodeContents::Symlink { target } => {
                let len = target.len() as u64;
                node.size = len;
                if len > 0 {
                    node.data_block = next_free_block;
                    let blocks_needed = len.div_ceil(BLOCK_SIZE as u64);
                    next_free_block += blocks_needed as u32;
                } else {
                    node.data_block = 0;
                }
            }
        }
    }

    let total_blocks = next_free_block;
    let mut image = vec![0u8; total_blocks as usize * BLOCK_SIZE];

    // 3. Write Superblock
    let sb = format::SuperBlock {
        magic: LEU32::new(format::EROFS_MAGIC),
        checksum: LEU32::new(0),
        feature_compat: LEU32::new(0),
        block_size_bits: 12, // 4096
        sb_ext_slots: 0,
        root_nid: LEU16::new(0),
        inode_count: LEU64::new(nodes.len() as u64),
        epoch: LEU64::new(DEFAULT_EPOCH_SECS),
        fixed_nsec: LEU32::new(0),
        blocks: LEU32::new(total_blocks),
        meta_block_addr: LEU32::new(1),
        xattr_block_addr: LEU32::new(0),
        uuid: [0; 16],
        volume_name: [0; 16],
        feature_incompat: LEU32::new(0),
        available_compr_algs: LEU16::new(0),
        extra_devices: LEU32::new(0),
        dirblkbits: 0,
        reserved: [0; 37],
    };
    let sb_offset = format::SUPERBLOCK_OFFSET as usize;
    image[sb_offset..sb_offset + std::mem::size_of::<format::SuperBlock>()]
        .copy_from_slice(sb.as_bytes());

    // 4. Write Inodes (and inline tails / xattrs / trailing bytes) + Data Blocks
    for node in &nodes {
        let fields = match &node.contents {
            FlatNodeContents::Directory { .. } => ResolvedInodeFields {
                mode: S_IFDIR as u16 | 0o755,
                link_count: 2,
                i_u: node.data_block,
                ..Default::default()
            },
            FlatNodeContents::File { .. } => ResolvedInodeFields {
                data_layout: if node.is_inline {
                    InodeDataLayout::FlatInline
                } else {
                    InodeDataLayout::FlatPlain
                },
                mode: S_IFREG as u16 | 0o644,
                i_u: node.data_block,
                ..Default::default()
            },
            FlatNodeContents::Symlink { .. } => ResolvedInodeFields {
                mode: S_IFLNK as u16 | 0o777,
                i_u: node.data_block,
                ..Default::default()
            },
            FlatNodeContents::Special { spec, xattr_icount, .. } => ResolvedInodeFields {
                extended: spec.extended,
                data_layout: spec.data_layout,
                mode: spec.kind.mode_bits() | spec.permissions,
                link_count: 1,
                i_u: spec.i_u,
                uid: spec.uid,
                gid: spec.gid,
                xattr_icount: *xattr_icount,
            },
        };

        let inode_offset = node.inode_offset;
        let format_bits =
            u16::from(fields.extended) | (encode_data_layout(fields.data_layout) << 1);
        let inode_bytes = if fields.extended {
            let inode = format::InodeExtended {
                format: LEU16::new(format_bits),
                xattr_icount: LEU16::new(fields.xattr_icount),
                mode: LEU16::new(fields.mode),
                reserved_1: [0; 2],
                size: LEU64::new(node.size),
                i_u: fields.i_u.to_le_bytes(),
                ino: LEU32::new(node.nid as u32),
                uid: LEU32::new(fields.uid),
                gid: LEU32::new(fields.gid),
                mtime: LEU64::new(DEFAULT_EPOCH_SECS),
                mtime_ns: LEU32::new(0),
                link_count: LEU32::new(fields.link_count),
                reserved_2: [0; 16],
            };
            image[inode_offset..inode_offset + EXTENDED_INODE_SIZE]
                .copy_from_slice(inode.as_bytes());
            EXTENDED_INODE_SIZE
        } else {
            let size = u32::try_from(node.size)
                .expect("compact inode size exceeds u32::MAX; use SpecialNode::extended()");
            let uid = u16::try_from(fields.uid)
                .expect("compact inode uid exceeds u16::MAX; use SpecialNode::extended()");
            let gid = u16::try_from(fields.gid)
                .expect("compact inode gid exceeds u16::MAX; use SpecialNode::extended()");
            let link_count =
                u16::try_from(fields.link_count).expect("compact link_count exceeds u16::MAX");
            let inode = format::InodeCompact {
                format: LEU16::new(format_bits),
                xattr_icount: LEU16::new(fields.xattr_icount),
                mode: LEU16::new(fields.mode),
                link_count: LEU16::new(link_count),
                size: LEU32::new(size),
                reserved_1: [0; 4],
                i_u: fields.i_u.to_le_bytes(),
                ino: LEU32::new(node.nid as u32),
                uid: LEU16::new(uid),
                gid: LEU16::new(gid),
                reserved_2: [0; 4],
            };
            image[inode_offset..inode_offset + INODE_SIZE].copy_from_slice(inode.as_bytes());
            INODE_SIZE
        };

        match &node.contents {
            FlatNodeContents::Directory { blocks, .. } => {
                let offset = node.data_block as usize * BLOCK_SIZE;
                for (b_idx, block) in blocks.iter().enumerate() {
                    let block_offset = offset + b_idx * BLOCK_SIZE;
                    image[block_offset..block_offset + BLOCK_SIZE].copy_from_slice(block);
                }
            }
            FlatNodeContents::File { data } => {
                if node.is_inline {
                    let full_blocks_len = (data.len() / BLOCK_SIZE) * BLOCK_SIZE;
                    if full_blocks_len > 0 {
                        let offset = node.data_block as usize * BLOCK_SIZE;
                        image[offset..offset + full_blocks_len]
                            .copy_from_slice(&data[..full_blocks_len]);
                    }
                    let tail = &data[full_blocks_len..];
                    image[inode_offset + INODE_SIZE..inode_offset + INODE_SIZE + tail.len()]
                        .copy_from_slice(tail);
                } else if !data.is_empty() {
                    let offset = node.data_block as usize * BLOCK_SIZE;
                    image[offset..offset + data.len()].copy_from_slice(data);
                }
            }
            FlatNodeContents::Symlink { target } => {
                if !target.is_empty() {
                    let offset = node.data_block as usize * BLOCK_SIZE;
                    image[offset..offset + target.len()].copy_from_slice(target);
                }
            }
            FlatNodeContents::Special { spec, xattr_bytes, .. } => {
                let xattr_start = inode_offset + inode_bytes;
                if !xattr_bytes.is_empty() {
                    image[xattr_start..xattr_start + xattr_bytes.len()]
                        .copy_from_slice(xattr_bytes);
                }
                let trailing_start = xattr_start + xattr_bytes.len();
                if !spec.trailing_bytes.is_empty() {
                    image[trailing_start..trailing_start + spec.trailing_bytes.len()]
                        .copy_from_slice(&spec.trailing_bytes);
                }
            }
        }
    }

    image
}

#[cfg(test)]
mod tests {
    use super::*;
    use erofs::readers::VecReader;
    use erofs::{ErofsFilesystem, Node};
    use std::sync::Arc;

    fn patterned_bytes(seed: usize, len: usize) -> Vec<u8> {
        (0..len).map(|i| (i.wrapping_mul(31).wrapping_add(seed * 17)) as u8).collect()
    }

    fn assert_dir_recursive(
        fs: &ErofsFilesystem,
        expected_entries: &[SerializerNode],
        actual_dir: &erofs::DirectoryNode,
        expected_parent_nid: u64,
    ) {
        let mut actual_entries: Vec<erofs::DirectoryEntry> =
            fs.read_directory(actual_dir).collect::<Result<Vec<_>, _>>().unwrap();

        // Verify '.' and '..' entries before filtering them out.
        let dot_entry =
            actual_entries.iter().find(|e| e.name == ".").expect("missing '.' directory entry");
        assert_eq!(dot_entry.nid, actual_dir.nid());
        assert_eq!(dot_entry.file_type, FileType::Dir);

        let dotdot_entry =
            actual_entries.iter().find(|e| e.name == "..").expect("missing '..' directory entry");
        assert_eq!(dotdot_entry.nid, expected_parent_nid);
        assert_eq!(dotdot_entry.file_type, FileType::Dir);

        actual_entries.retain(|e| e.name != "." && e.name != "..");

        assert_eq!(actual_entries.len(), expected_entries.len(), "Directory entry count mismatch");

        let mut sorted_expected: Vec<&SerializerNode> = expected_entries.iter().collect();
        sorted_expected.sort_by(|a, b| a.name().cmp(b.name()));

        for (i, expected_node) in sorted_expected.iter().enumerate() {
            let actual_entry = &actual_entries[i];
            assert_eq!(actual_entry.name, expected_node.name());

            let child_node = fs.node(actual_entry.nid).expect("failed to read child node");

            match expected_node {
                SerializerNode::Directory { entries, .. } => {
                    assert_eq!(actual_entry.file_type, FileType::Dir);
                    let actual_child_dir = match child_node {
                        Node::Directory(d) => d,
                        _ => panic!("Expected directory node for {}", expected_node.name()),
                    };
                    assert_dir_recursive(fs, entries, &actual_child_dir, actual_dir.nid());
                }
                SerializerNode::File { data, .. } => {
                    assert_eq!(actual_entry.file_type, FileType::RegFile);
                    let actual_child_file = match child_node {
                        Node::File(f) => f,
                        _ => panic!("Expected file node for {}", expected_node.name()),
                    };
                    assert_eq!(actual_child_file.size(), data.len() as u64);
                    let tail_len = data.len() % BLOCK_SIZE;
                    if tail_len > 0 && tail_len <= MAX_INLINE_TAIL_LEN {
                        assert_eq!(actual_child_file.data_layout(), InodeDataLayout::FlatInline);
                    } else {
                        assert_eq!(actual_child_file.data_layout(), InodeDataLayout::FlatPlain);
                    }
                    let mut file_buf = vec![0u8; data.len()];
                    fs.read_file_range(&actual_child_file, 0, &mut file_buf).unwrap();
                    assert_eq!(&file_buf, data);
                }
                SerializerNode::Symlink { target, .. } => {
                    assert_eq!(actual_entry.file_type, FileType::Symlink);
                    let actual_child_symlink = match child_node {
                        Node::Symlink(s) => s,
                        _ => panic!("Expected symlink node for {}", expected_node.name()),
                    };
                    assert_eq!(actual_child_symlink.size(), target.len() as u64);
                    let actual_target = fs.read_symlink(&actual_child_symlink).unwrap();
                    assert_eq!(&actual_target, target);
                }
                SerializerNode::Special(spec) => {
                    assert_eq!(actual_entry.file_type, spec.kind.file_type());
                    assert_eq!(child_node.mode(), spec.kind.mode_bits() | spec.permissions);
                    assert_eq!(child_node.uid(), spec.uid);
                    assert_eq!(child_node.gid(), spec.gid);
                    assert_eq!(child_node.size(), 0);
                    assert_eq!(child_node.storage_size(BLOCK_SIZE as u64), 0);
                    assert_eq!(child_node.data_layout(), spec.data_layout);
                    let expected_rdev = match spec.kind {
                        SpecialNodeKind::CharDev | SpecialNodeKind::BlockDev => u64::from(spec.i_u),
                        SpecialNodeKind::Fifo | SpecialNodeKind::Socket => 0,
                    };
                    assert_eq!(child_node.rdev(), expected_rdev);

                    let mut actual_xattrs = fs.list_xattrs(&child_node).unwrap();
                    actual_xattrs.sort();
                    let mut expected_names: Vec<Vec<u8>> =
                        spec.xattrs.iter().map(|(k, _)| k.clone()).collect();
                    expected_names.sort();
                    assert_eq!(actual_xattrs, expected_names);
                    for (name, value) in &spec.xattrs {
                        assert_eq!(fs.get_xattr(&child_node, name).unwrap().as_ref(), Some(value));
                    }
                }
            }
        }
    }

    #[fuchsia::test]
    fn test_serialize_and_parse() {
        let mut many_files = Vec::new();
        for i in 0..200 {
            let size = match i % 3 {
                0 => 512,
                1 => 4096,
                _ => 4608,
            };
            many_files.push(SerializerNode::File {
                name: format!("small_file_{i:03}"),
                data: patterned_bytes(i, size),
            });
        }
        many_files.push(SerializerNode::Symlink {
            name: "nested_symlink".to_string(),
            target: b"../../file1".to_vec(),
        });

        let tree = vec![
            SerializerNode::File { name: "file1".to_string(), data: b"hello world".to_vec() },
            SerializerNode::File {
                name: "exact_block".to_string(),
                data: patterned_bytes(301, 4096),
            },
            SerializerNode::File {
                name: "multi_block_inline".to_string(),
                data: patterned_bytes(302, 4608),
            },
            SerializerNode::Symlink { name: "symlink1".to_string(), target: b"file1".to_vec() },
            SerializerNode::Directory {
                name: "dir1".to_string(),
                entries: vec![
                    SerializerNode::File {
                        name: "file2".to_string(),
                        data: b"another file!".to_vec(),
                    },
                    SerializerNode::Directory { name: "subdir".to_string(), entries: many_files },
                ],
            },
        ];

        let image = serialize(&tree);
        let reader = Arc::new(VecReader::new(image));
        let fs = ErofsFilesystem::new(reader).expect("Failed to parse serialized EROFS image");

        let root = fs.root_node();
        assert_eq!(root.ino(), 0);

        assert_dir_recursive(&fs, &tree, &root, root.nid());
    }

    #[fuchsia::test]
    fn test_file_tail_boundaries() {
        // Test boundary sizes across empty, 32-byte slot boundaries, max inline tail (4064),
        // non-inlinable tail fallback to FlatPlain (4065..=4095), exact block (4096), and
        // multi-block variants.
        let sizes = [
            0,
            1,
            31,
            32,
            33,
            MAX_INLINE_TAIL_LEN - 1,
            MAX_INLINE_TAIL_LEN,
            MAX_INLINE_TAIL_LEN + 1,
            BLOCK_SIZE - 1,
            BLOCK_SIZE,
            BLOCK_SIZE + 1,
            BLOCK_SIZE + MAX_INLINE_TAIL_LEN,
            BLOCK_SIZE + MAX_INLINE_TAIL_LEN + 1,
            BLOCK_SIZE * 2 - 1,
            BLOCK_SIZE * 2,
            BLOCK_SIZE * 2 + 123,
        ];

        let tree: Vec<SerializerNode> = sizes
            .iter()
            .enumerate()
            .map(|(i, &size)| SerializerNode::File {
                name: format!("file_{size:05}"),
                data: patterned_bytes(i + 1, size),
            })
            .collect();

        let image = serialize(&tree);
        let reader = Arc::new(VecReader::new(image));
        let fs = ErofsFilesystem::new(reader).expect("Failed to parse serialized EROFS image");

        let root = fs.root_node();
        assert_dir_recursive(&fs, &tree, &root, root.nid());
    }

    #[fuchsia::test]
    fn test_empty_root_and_empty_subdir() {
        // 1. Empty root directory
        let empty_image = serialize(&[]);
        let empty_fs = ErofsFilesystem::new(Arc::new(VecReader::new(empty_image))).unwrap();
        let empty_root = empty_fs.root_node();
        assert_dir_recursive(&empty_fs, &[], &empty_root, empty_root.nid());

        // 2. Root directory with an empty subdirectory and an empty file
        let tree = vec![
            SerializerNode::Directory { name: "empty_dir".to_string(), entries: Vec::new() },
            SerializerNode::File { name: "empty_file".to_string(), data: Vec::new() },
        ];
        let image = serialize(&tree);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();
        assert_dir_recursive(&fs, &tree, &root, root.nid());
    }

    #[fuchsia::test]
    fn test_directory_block_exact_boundary() {
        // Construct a directory where the first block's dirents (12B each) + names sum to
        // exactly 4096 bytes (no trailing zero padding in block 0), plus one additional entry
        // that spills into block 1:
        //   "."  -> 12 + 1 = 13 bytes
        //   ".." -> 12 + 2 = 14 bytes
        //   15 entries with 250-byte names -> 15 * (12 + 250) = 3930 bytes
        //   1 entry with 127-byte name -> 12 + 127 = 139 bytes
        //   Total for first 18 entries = 13 + 14 + 3930 + 139 = 4096 bytes.
        let mut entries = Vec::new();
        for i in 0..15 {
            let prefix = format!("entry_{i:02}_");
            let name = format!("{prefix}{}", "a".repeat(250 - prefix.len()));
            assert_eq!(name.len(), 250);
            entries.push(SerializerNode::File { name, data: patterned_bytes(i, 64) });
        }
        let prefix_15 = "entry_15_";
        let name_15 = format!("{prefix_15}{}", "b".repeat(127 - prefix_15.len()));
        assert_eq!(name_15.len(), 127);
        entries.push(SerializerNode::File { name: name_15, data: patterned_bytes(15, 64) });

        // 17th child entry spills into the second directory block.
        entries.push(SerializerNode::File {
            name: "entry_16_spill".to_string(),
            data: patterned_bytes(16, 64),
        });

        let image = serialize(&entries);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();
        assert_eq!(root.size(), (2 * BLOCK_SIZE) as u64);
        assert_dir_recursive(&fs, &entries, &root, root.nid());
    }

    #[fuchsia::test]
    fn test_directory_blocks_precede_file_data_blocks() {
        let tree = vec![
            SerializerNode::Directory {
                name: "a_dir".to_string(),
                entries: vec![SerializerNode::File {
                    name: "first_file".to_string(),
                    data: patterned_bytes(1, BLOCK_SIZE),
                }],
            },
            SerializerNode::Directory {
                name: "z_dir".to_string(),
                entries: vec![SerializerNode::File {
                    name: "second_file".to_string(),
                    data: patterned_bytes(2, BLOCK_SIZE),
                }],
            },
        ];

        let image = serialize(&tree);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();

        let root_entries: Vec<erofs::DirectoryEntry> =
            fs.read_directory(&root).collect::<Result<Vec<_>, _>>().unwrap();
        let find_child = |entries: &[erofs::DirectoryEntry], name: &str| {
            entries.iter().find(|e| e.name == name).unwrap().nid
        };

        let a_dir = match fs.node(find_child(&root_entries, "a_dir")).unwrap() {
            Node::Directory(d) => d,
            _ => panic!("expected directory"),
        };
        let z_dir = match fs.node(find_child(&root_entries, "z_dir")).unwrap() {
            Node::Directory(d) => d,
            _ => panic!("expected directory"),
        };

        let a_entries: Vec<erofs::DirectoryEntry> =
            fs.read_directory(&a_dir).collect::<Result<Vec<_>, _>>().unwrap();
        let first_file = match fs.node(find_child(&a_entries, "first_file")).unwrap() {
            Node::File(f) => f,
            _ => panic!("expected file"),
        };

        assert!(
            z_dir.blkaddr_offset(BLOCK_SIZE as u64, 0).unwrap()
                < first_file.blkaddr_offset(BLOCK_SIZE as u64, 0).unwrap(),
            "all directory blocks must be placed before file data blocks"
        );
    }

    #[fuchsia::test]
    fn test_special_nodes_and_xattrs() {
        let tree = vec![
            SerializerNode::Special(
                SpecialNode::char_dev("chr_compact", 0x105, 0x12345)
                    .permissions(0o660)
                    .uid(100)
                    .gid(200)
                    .size(4096)
                    .xattr(b"user.tag", b"dev")
                    .xattr(b"security.selinux", b"u:object_r:null_device:s0")
                    .xattr(b"trusted.meta", b"v1")
                    .xattr(b"system.posix_acl_access", b"acl-a")
                    .xattr(b"system.posix_acl_default", b"acl-d"),
            ),
            SerializerNode::Special(
                SpecialNode::block_dev("blk_extended", 8, 0x201)
                    .permissions(0o600)
                    .uid(100_000)
                    .gid(200_000)
                    .extended()
                    .data_layout(InodeDataLayout::CompressedFull)
                    .size(u64::MAX)
                    .trailing_bytes(vec![0, 0, 0, 0, 0, 0, 0xff]),
            ),
            SerializerNode::Special(
                SpecialNode::fifo("fifo_compact")
                    .permissions(0o644)
                    .raw_i_u(0xdead_beef)
                    .data_layout(InodeDataLayout::CompressedCompact)
                    .size(u32::MAX as u64),
            ),
            SerializerNode::Special(
                SpecialNode::socket("sock_extended")
                    .permissions(0o755)
                    .extended()
                    .raw_i_u(0xcafe_babe)
                    .size(u64::MAX)
                    .xattr(b"user.sock", b"ok"),
            ),
            SerializerNode::Special(SpecialNode::socket("sock_default")),
        ];

        let image = serialize(&tree);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image.clone()))).unwrap();
        let root = fs.root_node();
        assert_dir_recursive(&fs, &tree, &root, root.nid());

        // Verify compact and extended special nodes share the default epoch timestamp and decode
        // concrete Linux `new_encode_dev` device numbers.
        let chr = fs.lookup(&root, "chr_compact").unwrap().unwrap();
        assert_eq!(chr.rdev(), 0x1231_0545);
        assert_eq!(chr.mtime_ns(), DEFAULT_EPOCH_SECS * 1_000_000_000);

        // Verify the extended block device's on-disk raw size, format, and trailing byte offset.
        let blk = fs.lookup(&root, "blk_extended").unwrap().unwrap();
        let blk_offset = BLOCK_SIZE + blk.nid() as usize * INODE_SIZE;
        assert_eq!(image[blk_offset + EXTENDED_INODE_SIZE + 6], 0xff);
        assert_eq!(
            u64::from_le_bytes(image[blk_offset + 8..blk_offset + 16].try_into().unwrap()),
            u64::MAX
        );
        assert_eq!(blk.rdev(), 0x0020_0801);
        assert_eq!(blk.mtime_ns(), DEFAULT_EPOCH_SECS * 1_000_000_000);
        assert!(blk.compression_header().is_none());

        // Verify raw size and i_u were written on disk for the FIFO even though rdev() decodes to 0.
        let fifo = fs.lookup(&root, "fifo_compact").unwrap().unwrap();
        let fifo_offset = BLOCK_SIZE + fifo.nid() as usize * INODE_SIZE;
        assert_eq!(
            u32::from_le_bytes(image[fifo_offset + 8..fifo_offset + 12].try_into().unwrap()),
            u32::MAX
        );
        assert_eq!(
            u32::from_le_bytes(image[fifo_offset + 16..fifo_offset + 20].try_into().unwrap()),
            0xdead_beef
        );
        assert_eq!(fifo.rdev(), 0);

        // Verify a default socket without raw_i_u writes zero on disk.
        let sock_default = fs.lookup(&root, "sock_default").unwrap().unwrap();
        let sock_default_offset = BLOCK_SIZE + sock_default.nid() as usize * INODE_SIZE;
        assert_eq!(
            u32::from_le_bytes(
                image[sock_default_offset + 16..sock_default_offset + 20].try_into().unwrap()
            ),
            0
        );
        assert_eq!(sock_default.rdev(), 0);
    }

    #[fuchsia::test]
    fn test_special_node_metadata_block_rollover() {
        // Fill most of the first metadata block with an extended special node and large trailing
        // bytes so the next special node must advance to the second metadata block without
        // straddling the 4096-byte boundary.
        let big_trailing = vec![0xab; 2000];
        let tree = vec![
            SerializerNode::Special(
                SpecialNode::char_dev("first", 1, 3).extended().trailing_bytes(big_trailing),
            ),
            SerializerNode::Special(
                SpecialNode::char_dev("second", 1, 5)
                    .extended()
                    .xattr(b"user.pad", vec![b'z'; 2000]),
            ),
        ];

        let image = serialize(&tree);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();
        assert_dir_recursive(&fs, &tree, &root, root.nid());

        let first = fs.lookup(&root, "first").unwrap().unwrap();
        let second = fs.lookup(&root, "second").unwrap().unwrap();
        let second_offset = BLOCK_SIZE + second.nid() as usize * INODE_SIZE;
        assert!(second.nid() > first.nid());
        assert_eq!(second_offset % BLOCK_SIZE, 0);
    }

    #[fuchsia::test]
    fn test_compact_special_node_xattrs_and_trailing_bytes() {
        let xattrs = vec![
            (b"user.tag".to_vec(), b"compact".to_vec()),
            (b"security.selinux".to_vec(), b"u:object_r:null_device:s0".to_vec()),
        ];
        let trailing = b"\xde\xad\xbe\xef\x42".to_vec();
        let (_, encoded_xattrs) = encode_inline_xattrs(&xattrs);

        let tree = vec![SerializerNode::Special(
            SpecialNode::char_dev("chr_xattr_trailing", 1, 3)
                .xattr(b"user.tag", b"compact")
                .xattr(b"security.selinux", b"u:object_r:null_device:s0")
                .trailing_bytes(trailing.clone()),
        )];

        let image = serialize(&tree);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image.clone()))).unwrap();
        let root = fs.root_node();
        assert_dir_recursive(&fs, &tree, &root, root.nid());

        let node = fs.lookup(&root, "chr_xattr_trailing").unwrap().unwrap();
        let mut actual_xattrs = fs.list_xattrs(&node).unwrap();
        actual_xattrs.sort();
        assert_eq!(actual_xattrs, vec![b"security.selinux".to_vec(), b"user.tag".to_vec()]);
        assert_eq!(
            fs.get_xattr(&node, b"user.tag").unwrap().as_deref(),
            Some(b"compact".as_slice())
        );
        assert_eq!(
            fs.get_xattr(&node, b"security.selinux").unwrap().as_deref(),
            Some(b"u:object_r:null_device:s0".as_slice())
        );

        let compact_offset = BLOCK_SIZE + node.nid() as usize * INODE_SIZE;
        let trailing_offset = compact_offset + INODE_SIZE + encoded_xattrs.len();
        assert_eq!(&image[trailing_offset..trailing_offset + trailing.len()], trailing.as_slice());
    }

    #[test]
    #[should_panic(expected = "compact inode size exceeds u32::MAX")]
    fn test_compact_special_node_rejects_large_size() {
        let _ = serialize(&[SerializerNode::Special(SpecialNode::fifo("f").size(u64::MAX))]);
    }

    #[test]
    #[should_panic(expected = "compact inode uid exceeds u16::MAX")]
    fn test_compact_special_node_rejects_large_uid() {
        let _ = serialize(&[SerializerNode::Special(SpecialNode::fifo("f").uid(u32::MAX))]);
    }

    #[test]
    #[should_panic(expected = "must not include file type bits")]
    fn test_special_node_rejects_file_type_in_permissions() {
        let _ = SpecialNode::fifo("f").permissions(S_IFIFO as u16 | 0o644);
    }

    #[test]
    #[should_panic(expected = "unsupported xattr prefix")]
    fn test_special_node_rejects_unknown_xattr_prefix() {
        let _ = serialize(&[SerializerNode::Special(
            SpecialNode::fifo("f").xattr(b"custom.foo", b"bar"),
        )]);
    }

    #[test]
    #[should_panic(expected = "unsupported xattr prefix")]
    fn test_special_node_rejects_posix_acl_access_with_suffix() {
        let _ = serialize(&[SerializerNode::Special(
            SpecialNode::fifo("f").xattr(b"system.posix_acl_access_extra", b"bar"),
        )]);
    }

    #[test]
    #[should_panic(expected = "unsupported xattr prefix")]
    fn test_special_node_rejects_posix_acl_default_with_suffix() {
        let _ = serialize(&[SerializerNode::Special(
            SpecialNode::fifo("f").xattr(b"system.posix_acl_default_extra", b"bar"),
        )]);
    }

    #[fuchsia::test]
    fn test_encode_rdev() {
        assert_eq!(encode_rdev(0, 0), 0);
        assert_eq!(encode_rdev(1, 3), 0x0000_0103);
        assert_eq!(encode_rdev(8, 0x201), 0x0020_0801);
        assert_eq!(encode_rdev(0x105, 0x12345), 0x1231_0545);
        assert_eq!(encode_rdev(0xfff, 0xfffff), 0xffff_ffff);
    }

    #[test]
    #[should_panic(expected = "exceeds 12-bit new_encode_dev limit")]
    fn test_encode_rdev_rejects_large_major() {
        let _ = encode_rdev(0x1000, 0);
    }

    #[test]
    #[should_panic(expected = "exceeds 20-bit new_encode_dev limit")]
    fn test_encode_rdev_rejects_large_minor() {
        let _ = encode_rdev(0, 0x10_0000);
    }
}
