// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::crypto;
use crate::dir::InlineDentry;
use crate::reader::{BlockAddr, COMPRESS_ADDR, NEW_ADDR, NULL_ADDR, Reader};
use crate::superblock::{
    BLOCK_SIZE, FEATURE_COMPRESSION, FEATURE_FLEXIBLE_INLINE_XATTR, LOG_BLOCK_SIZE,
};
use crate::xattr::{DEFAULT_INLINE_XATTR_SIZE, XattrEntry, XattrHeader, decode_xattr};
use anyhow::{Context, Error, anyhow, ensure};
use bitflags::bitflags;
use f2fs_compression::ClusterParams;
use std::collections::{HashMap, HashSet};
use std::fmt::Debug;
use storage_device::buffer::Buffer;
use zerocopy::{FromBytes, FromZeros, Immutable, IntoBytes, KnownLayout, Ref, Unaligned};

const NAME_MAX: usize = 255;
// The number of addresses that fit in an Inode block with a header and footer.
const INODE_BLOCK_MAX_ADDR: usize = 923;
// Hard coded constant from layout.h -- Number of 32-bit addresses that fit in an address block.
const ADDR_BLOCK_NUM_ADDR: u32 = 1018;

/// F2fs supports an extent tree and cached the largest extent for the file here.
/// (We don't make use of this.)
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct Extent {
    file_offset: u32,
    block_address: u32,
    len: u32,
}

#[derive(Copy, Clone, Debug, Immutable, FromBytes, IntoBytes)]
pub struct Mode(u16);
bitflags! {
    impl Mode: u16 {
        const RegularFile = 0o100000;
        const Directory = 0o040000;
    }
}

impl Mode {
    pub fn is_regular_file(self) -> bool {
        // The file type is a 4-bit field (S_IFMT), not independent flags.
        self.bits() & 0o170000 == 0o100000
    }

    pub fn is_symlink(self) -> bool {
        // The file type is a 4-bit field (S_IFMT), not independent flags.
        self.bits() & 0o170000 == 0o120000
    }
}

#[derive(Copy, Clone, Debug, Immutable, FromBytes, IntoBytes)]
pub struct AdviseFlags(u8);
bitflags! {
    impl AdviseFlags: u8 {
        const Encrypted = 0x04;
        const EncryptedName = 0x08;
        const Verity = 0x40;
    }
}

#[derive(Copy, Clone, Debug, Immutable, FromBytes, IntoBytes)]
pub struct InlineFlags(u8);
bitflags! {
    impl InlineFlags: u8 {
        const Xattr = 0b00000001;
        const Data = 0b00000010;
        const Dentry = 0b00000100;
        const ExtraAttr = 0b00100000;
        const CompressReleased = 0b10000000;
    }
}

#[derive(Copy, Clone, Debug, Immutable, FromBytes, IntoBytes)]
pub struct Flags(u32);
bitflags! {
    impl Flags: u32 {
        const Compression = 0x00000004;
        const NoCompression = 0x00000400;
        const Casefold = 0x40000000;
    }
}

/// F2FS compression parameters parsed from an inode's flags and extra attributes.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CompressionParams {
    pub cluster: ClusterParams,
    pub released: bool,
}

impl CompressionParams {
    /// Returns the number of compression blocks in a cluster.
    pub const fn cluster_blocks(&self) -> u32 {
        // `ClusterParams` enforces `log_cluster_size <= MAX_LOG_CLUSTER_SIZE (8)`, so this fits in
        // `u32` losslessly.
        self.cluster.cluster_blocks() as u32
    }

    /// Rounds a block index or slot count down to a multiple of [`Self::cluster_blocks`].
    pub const fn align_down_cluster_blocks(&self, blocks: u32) -> u32 {
        blocks & !(self.cluster_blocks() - 1)
    }
}

/// A contiguous run of data blocks belonging to a compressed F2FS file, distinguishing
/// compressed cluster blocks (`compressed == true`, mapped in slots `1..=k` after `COMPRESS_ADDR`
/// in slot `0`) from uncompressed blocks (`compressed == false`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct CompressedDataExtent {
    pub logical_block_num: u32,
    pub physical_block_num: u32,
    pub length: u32,
    pub compressed: bool,
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct InodeHeader {
    pub mode: Mode,
    pub advise_flags: AdviseFlags,
    pub inline_flags: InlineFlags,
    pub uid: u32,
    pub gid: u32,
    pub links: u32,
    pub size: u64,
    pub block_size: u64,
    pub atime: i64,
    pub ctime: i64,
    pub mtime: i64,
    pub atime_nanos: u32,
    pub ctime_nanos: u32,
    pub mtime_nanos: u32,
    pub generation: u32,
    pub dir_depth: u32,
    pub xattr_nid: u32,
    pub flags: Flags,
    pub parent_inode: u32,
    pub name_len: u32,
    pub name: [u8; NAME_MAX],
    pub dir_level: u8,

    ext: Extent, // Holds the largest extent of this file, if using read extents. We ignore this.
}

/// This is optionally written after the header and before 'addr[0]' in Inode.
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct InodeExtraAttr {
    pub extra_size: u16,
    pub inline_xattr_size: u16,
    pub project_id: u32,
    pub inode_checksum: u32,
    pub creation_time: u64,
    pub creation_time_nanos: u32,
    pub compressed_blocks: u64,
    pub compression_algorithm: u8,
    pub log_cluster_size: u8,
    pub compression_flags: u16,
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct InodeFooter {
    pub nid: u32,
    pub ino: u32,
    pub flag: u32,
    pub cp_ver: u64,
    pub next_blkaddr: u32,
}

/// Inode represents a file or directory and consumes one 4kB block in the metadata region.
///
/// An Inode's basic layout is as follows:
///    +--------------+
///    | InodeHeader  |
///    +--------------+
///    | i_addrs[923] |
///    +--------------+
///    | nids[5]      |
///    +--------------+
///    | InodeFooter  |
///    +--------------+
///
/// The i_addrs region consists of 32-bit block addresses to data associated with the inode.
/// Some or all of this may be repurposed for optional structures based on header flags:
///
///   * extra: Contains additional metadata. Consumes the first 9 entries of i_addrs.
///   * xattr: Extended attributes. Consumes the last 50 entries of i_addrs.
///   * inline_data: Consumes all remaining i_addrs. If used, no external data blocks are used.
///   * inline_dentry: Consumes all remaining i_addrs. If used, no external data blocks are used.
///
/// For inodes that do not contain inline data or inline dentry, the remaining i_addrs[] list
/// the block offsets for data blocks that contain the contents of the inode. A value of NULL_ADDR
/// indicates a zero page. A value of NEW_ADDR indicates a page that has not yet been allocated and
/// should be treated the same as a zero page for our purposes.
///
/// If a file contains more data than available i_addrs[], nids[] will be used.
///
/// nids[0] and nids[1] are what F2fs called "direct node" blocks. These contain nids (i.e. NAT
/// translated block addresses) to RawAddrBlock. Each RawAddrBlock contains up to 1018 block
/// offsets to data blocks.
///
/// If that is insufficient, nids[2] and nids[3] contain what F2fs calls "indirect node" blocks.
/// This is the same format as RawAddrBlock but each entry contains the nid of another
/// RawAddrBlock, providing another layer of indirection and thus the ability to reference
/// 1018^2 further blocks.
///
/// Finally, nids[4] may point at a "double indirect node" block. This adds one more layer of
/// indirection, allowing for a further 1018^3 blocks.
///
/// For sparse files, any individual blocks or pages of blocks (at any indirection level) may be
/// replaced with NULL_ADDR.
///
/// Block addressing starts at i_addrs and flows through each of nids[0..5] in order.
pub struct Inode {
    pub header: InodeHeader,
    pub extra: Option<InodeExtraAttr>,
    pub inline_data: Option<Box<[u8]>>,
    pub(super) inline_dentry: Option<InlineDentry>,
    pub(super) i_addrs: Vec<u32>,
    nids: [u32; 5],
    pub footer: InodeFooter,

    // These are loaded from additional nodes.
    nid_pages: HashMap<u32, Box<RawAddrBlock>>,
    pub xattr: Vec<XattrEntry>,

    // Crypto context, if present in xattr.
    pub context: Option<fscrypt::Context>,

    // Contains the set of block addresses in the data segment used by this inode.
    // This includes nids, indirect and double indirect address pages, and the xattr page
    pub block_addrs: Vec<u32>,
}

/// Both direct and indirect node address pages use this same format.
/// In the case of direct nodes, the addrs point to data blocks.
/// In the case of indirect and double-indirect nodes, the addrs point to nids of the next layer.
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct RawAddrBlock {
    pub addrs: [u32; ADDR_BLOCK_NUM_ADDR as usize],
    _reserved:
        [u8; BLOCK_SIZE - std::mem::size_of::<InodeFooter>() - 4 * ADDR_BLOCK_NUM_ADDR as usize],
    pub footer: InodeFooter,
}

impl TryFrom<Buffer<'_>> for Box<RawAddrBlock> {
    type Error = Error;
    fn try_from(block: Buffer<'_>) -> Result<Self, Self::Error> {
        let raw = block
            .as_ptr_slice()
            .read::<RawAddrBlock>()
            .ok_or_else(|| anyhow!("Block size too small"))?;
        Ok(Box::new(raw))
    }
}

impl Debug for Inode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut out = f.debug_struct("Inode");
        out.field("header", &self.header);
        if let Some(extra) = &self.extra {
            out.field("extra", &extra);
        }
        if let Some(inline_dentry) = &self.inline_dentry {
            out.field("inline_dentry", &inline_dentry);
        }
        out.field("i_addrs", &self.i_addrs).field("footer", &self.footer);
        out.field("xattr", &self.xattr);
        out.finish()
    }
}

fn is_allocated_nid(nid: u32) -> bool {
    nid != NULL_ADDR && nid != NEW_ADDR
}

impl Inode {
    /// Attempt to load (and validate) an inode at a given nid.
    pub(super) async fn try_load(f2fs: &impl Reader, ino: u32) -> Result<Box<Inode>, Error> {
        ensure!(is_allocated_nid(ino), "Invalid inode number {ino}");
        let max_node_blocks = f2fs.max_node_blocks();
        let mut visited_nids = HashSet::new();
        visited_nids.insert(ino);
        ensure!(
            visited_nids.len() <= max_node_blocks,
            "Inode {ino} exceeds maximum valid node count ({max_node_blocks})"
        );

        let mut block_addrs = vec![];
        let mut raw_xattr = vec![];
        let mut this = {
            let block = f2fs.read_node(ino).await?;
            block_addrs.push(f2fs.get_nat_entry(ino).await?.block_addr);
            let data = block.to_vec();
            // Layout:
            //   header: InodeHeader
            //   extra: InodeExtraAttr # optional, based on header flag.
            //   i_addr: [u32; N]       # N = <=923 addr data or repurposed for inline fields.
            //   [u8; 200]      # optional, inline_xattr.
            //   [u32; 5]       # nids (for large block maps)
            //   InodeFooter
            let (header, rest): (Ref<_, InodeHeader>, _) = Ref::from_prefix(&data[..]).unwrap();
            let (rest, footer): (_, Ref<_, InodeFooter>) = Ref::from_suffix(rest).unwrap();
            let footer_ino = footer.ino;
            let footer_nid = footer.nid;
            ensure!(
                footer_ino == ino && footer_nid == ino,
                "Footer ino/nid doesn't match: expected {ino}, got ino={footer_ino}, nid={footer_nid}"
            );

            // nids are additional nodes pointing to data blocks. index has a specific meaning:
            //  - 0..2 => nid of nodes that contain addresses to data blocks.
            //  - 2..4 => nid of nodes that contain addresses to addresses of data blocks.
            //  - 5 => nid of a node that contains double-indirect addresses ot data blocks.
            let mut nids = [0u32; 5];
            nids.as_mut_bytes()
                .copy_from_slice(&rest[INODE_BLOCK_MAX_ADDR * 4..(INODE_BLOCK_MAX_ADDR + 5) * 4]);
            let rest = &rest[..INODE_BLOCK_MAX_ADDR * 4];

            let (extra, rest) = if header.inline_flags.contains(InlineFlags::ExtraAttr) {
                ensure!(rest.len() >= 2, "Insufficient space for extra_size");
                let extra_size = u16::from_le_bytes([rest[0], rest[1]]) as usize;
                ensure!(
                    extra_size >= 4 && extra_size % 4 == 0 && extra_size <= rest.len(),
                    "Bad extra_size in inode: {extra_size}"
                );
                // Copy only `extra_size` bytes so trailing `i_addrs[]` words do not alias
                // optional extra-attribute fields when `extra_size < size_of::<InodeExtraAttr>()`.
                let mut extra = InodeExtraAttr::new_zeroed();
                let copy_len = extra_size.min(std::mem::size_of::<InodeExtraAttr>());
                extra.as_mut_bytes()[..copy_len].copy_from_slice(&rest[..copy_len]);
                (Some(extra), &rest[extra_size..])
            } else {
                (None, rest)
            };

            let has_flexible_inline_xattr =
                f2fs.superblock_features() & FEATURE_FLEXIBLE_INLINE_XATTR != 0;
            let inline_xattr_bytes =
                if let Some(extra) = extra.filter(|_| has_flexible_inline_xattr) {
                    // With FEATURE_FLEXIBLE_INLINE_XATTR and InlineFlags::ExtraAttr,
                    // `i_inline_xattr_size` (in 4-byte slots) determines how much of the tail of
                    // `i_addr` is reserved, even when `InlineFlags::Xattr` is unset.
                    let addrs = extra.inline_xattr_size as usize;
                    let bytes = addrs * 4;
                    ensure!(
                        !header.inline_flags.contains(InlineFlags::Xattr)
                            || bytes >= std::mem::size_of::<XattrHeader>(),
                        "Invalid inline_xattr_size {addrs} for inline xattr"
                    );
                    bytes
                } else if header.inline_flags.contains(InlineFlags::Xattr)
                    || header.inline_flags.contains(InlineFlags::Dentry)
                {
                    // Without flexible inline xattr (or on legacy inodes without ExtraAttr), both
                    // inline xattr and inline dentry reserve the fixed 50-slot (200-byte) tail of
                    // `i_addr`.
                    DEFAULT_INLINE_XATTR_SIZE
                } else {
                    0
                };

            let rest = if inline_xattr_bytes > 0 {
                ensure!(
                    rest.len() >= inline_xattr_bytes,
                    "Insufficient space for inline xattr ({} < {inline_xattr_bytes}). Likely bad extra_size.",
                    rest.len()
                );
                if header.inline_flags.contains(InlineFlags::Xattr) {
                    raw_xattr.extend_from_slice(&rest[rest.len() - inline_xattr_bytes..]);
                }
                &rest[..rest.len() - inline_xattr_bytes]
            } else {
                rest
            };

            let mut inline_data = None;
            let mut inline_dentry = None;
            let mut i_addrs: Vec<u32> = Vec::new();

            if header.inline_flags.contains(InlineFlags::Data) {
                ensure!(
                    nids.iter().all(|&nid| nid == NULL_ADDR),
                    "Inline data inode must not have external node pointers"
                );
                // Inline data skips the first address slot then repurposes the remainder as data.
                ensure!(rest.len() >= 4, "Invalid inline data (insufficient remaining space)");
                let data = &rest[4..];
                ensure!(header.size <= data.len() as u64, "Invalid or corrupt inode.");
                inline_data = Some(data[..header.size as usize].to_vec().into_boxed_slice());
            } else if header.inline_flags.contains(InlineFlags::Dentry) {
                ensure!(
                    nids.iter().all(|&nid| nid == NULL_ADDR),
                    "Inline dentry inode must not have external node pointers"
                );
                // Repurposes i_addr to store a set of directory entry records.
                inline_dentry = Some(InlineDentry::try_from_bytes(rest)?);
            } else {
                // &rest[..] is not necessarily 4-byte aligned so can't simply cast to [u32].
                i_addrs.resize(rest.len() / 4, 0);
                i_addrs.as_mut_bytes().copy_from_slice(&rest[..rest.len() / 4 * 4]);
            };

            Box::new(Self {
                header: (*header).clone(),
                extra,
                inline_data: inline_data.map(|x| x.into()),
                inline_dentry,
                i_addrs,
                nids,
                footer: (*footer).clone(),

                nid_pages: HashMap::new(),
                xattr: vec![],
                context: None,

                block_addrs,
            })
        };

        // Note that this call is done outside the above block to reduce the size of the future
        // that '.await' produces by ensuring any unnecessary local variables are out of scope.
        let xattr_nid = this.header.xattr_nid;
        if is_allocated_nid(xattr_nid) {
            ensure!(
                visited_nids.insert(xattr_nid),
                "Duplicate or self-referential xattr_nid {xattr_nid} in inode {ino}"
            );
            ensure!(
                visited_nids.len() <= max_node_blocks,
                "Inode {ino} exceeds maximum valid node count ({max_node_blocks})"
            );
            {
                let node_block = f2fs.read_node(xattr_nid).await?;
                let node_bytes = node_block.to_vec();
                let (xattr_payload, xattr_footer): (_, Ref<_, InodeFooter>) =
                    Ref::from_suffix(&node_bytes[..])
                        .map_err(|_| anyhow!("Xattr node block too small"))?;
                let footer_ino = xattr_footer.ino;
                let footer_nid = xattr_footer.nid;
                ensure!(
                    footer_ino == ino && footer_nid == xattr_nid,
                    "Xattr node footer mismatch: expected ino={ino}, nid={xattr_nid}, \
                     got ino={footer_ino}, nid={footer_nid}"
                );
                raw_xattr.extend_from_slice(xattr_payload);
            }
            this.block_addrs.push(f2fs.get_nat_entry(xattr_nid).await?.block_addr);
        }
        this.xattr = decode_xattr(&raw_xattr)?;

        this.context = crypto::try_read_context_from_xattr(&this.xattr)?;

        // The set of blocks making up the file begin with i_addrs. If more blocks are required
        // nids[0..5] are used. Zero/unallocated pages (NULL_ADDR or NEW_ADDR) are omitted.
        // Push in reverse so LIFO pop() traverses sequentially allocated nodes in forward order,
        // preserving read_raw_block's forward readahead.
        let mut worklist: Vec<(u32, u8)> = Vec::new();
        for (i, nid) in this.nids.into_iter().enumerate().rev() {
            if is_allocated_nid(nid) {
                let depth = match i {
                    0..2 => 0,
                    2..4 => 1,
                    4 => 2,
                    _ => unreachable!(),
                };
                worklist.push((nid, depth));
            }
        }
        while let Some((nid, depth)) = worklist.pop() {
            ensure!(visited_nids.insert(nid), "Duplicate or cyclic nid {nid} in inode {ino}");
            ensure!(
                visited_nids.len() <= max_node_blocks,
                "Inode {ino} exceeds maximum valid node count ({max_node_blocks})"
            );
            let block = Box::<RawAddrBlock>::try_from(f2fs.read_node(nid).await?)?;
            let footer_ino = block.footer.ino;
            let footer_nid = block.footer.nid;
            ensure!(
                footer_ino == ino && footer_nid == nid,
                "Node block footer mismatch: expected ino={ino}, nid={nid}, \
                 got ino={footer_ino}, nid={footer_nid}"
            );
            this.block_addrs.push(f2fs.get_nat_entry(nid).await?.block_addr);
            if depth > 0 {
                let addrs = block.addrs;
                for child_nid in addrs.into_iter().rev() {
                    if is_allocated_nid(child_nid) {
                        worklist.push((child_nid, depth - 1));
                    }
                }
            }
            this.nid_pages.insert(nid, block);
        }

        if f2fs.superblock_features() & FEATURE_COMPRESSION != 0 {
            this.compression_params()?;
        } else {
            let mode = this.header.mode;
            let flags = this.header.flags;
            ensure!(
                !mode.is_regular_file() || !flags.contains(Flags::Compression),
                "Compressed inode without FEATURE_COMPRESSION"
            );
        }

        Ok(this)
    }

    /// Returns F2FS compression parameters if `Flags::Compression` is set on a regular file inode.
    ///
    /// Directories may carry `Flags::Compression` for child inheritance, but Linux F2FS never
    /// compresses directory blocks or rounds down their `addrs_per_page` slot counts.
    pub fn compression_params(&self) -> Result<Option<CompressionParams>, Error> {
        let mode = self.header.mode;
        let flags = self.header.flags;
        if !mode.is_regular_file() || !flags.contains(Flags::Compression) {
            return Ok(None);
        }
        ensure!(
            !flags.contains(Flags::NoCompression),
            "Inode cannot have both Compression and NoCompression flags set"
        );
        ensure!(
            !self.header.inline_flags.intersects(InlineFlags::Data | InlineFlags::Dentry),
            "Compressed file cannot have inline data or dentries"
        );
        let extra = self
            .extra
            .as_ref()
            .ok_or_else(|| anyhow!("Compressed inode missing InodeExtraAttr"))?;
        ensure!(
            extra.extra_size as usize >= std::mem::size_of::<InodeExtraAttr>(),
            "Compressed inode extra_size {} too small for compression fields",
            { extra.extra_size }
        );
        let cluster = ClusterParams::new(
            extra.compression_algorithm,
            LOG_BLOCK_SIZE,
            extra.log_cluster_size,
            extra.compression_flags,
        )
        .context("Invalid compressed inode parameters")?;
        Ok(Some(CompressionParams {
            cluster,
            released: self.header.inline_flags.contains(InlineFlags::CompressReleased),
        }))
    }

    /// Returns the number of logical data block slots stored directly in `i_addrs`, matching
    /// Linux F2FS `addrs_per_page(inode, true)`: rounded down to a multiple of `cluster_blocks`
    /// on compressed inodes so clusters never straddle dnode boundaries.
    ///
    /// Manually constructed inodes with invalid compression metadata fall back to the unaligned
    /// count; `Inode::try_load` validates compression metadata at load time.
    pub fn addrs_per_inode(&self) -> u32 {
        let raw = self.i_addrs.len() as u32;
        if let Ok(Some(params)) = self.compression_params() {
            params.align_down_cluster_blocks(raw)
        } else {
            raw
        }
    }

    /// Returns the number of logical data block slots per direct node block, matching Linux F2FS
    /// `addrs_per_page(inode, false)`: `ALIGN_DOWN(ADDR_BLOCK_NUM_ADDR, cluster_blocks)` on
    /// compressed inodes (e.g. `1016` for 4-block clusters), otherwise `ADDR_BLOCK_NUM_ADDR`.
    ///
    /// Manually constructed inodes with invalid compression metadata fall back to the unaligned
    /// count; `Inode::try_load` validates compression metadata at load time.
    pub fn addrs_per_direct_block(&self) -> u32 {
        if let Ok(Some(params)) = self.compression_params() {
            params.align_down_cluster_blocks(ADDR_BLOCK_NUM_ADDR)
        } else {
            ADDR_BLOCK_NUM_ADDR
        }
    }

    /// Walks data blocks of a compressed file, interpreting `COMPRESS_ADDR` in cluster slot 0 and
    /// validating that compressed clusters occupy contiguous slots `1..=k` (`1 <= k <
    /// cluster_blocks`). Never merges across EOF (`ceil(size / BLOCK_SIZE)`), matching
    /// [`Self::data_blocks`].
    pub fn compressed_data_extents(&self) -> Result<Vec<CompressedDataExtent>, Error> {
        let params = self
            .compression_params()?
            .ok_or_else(|| anyhow!("compressed_data_extents called on uncompressed inode"))?;
        let cluster_blocks = params.cluster_blocks();
        let size = self.header.size;
        let max_size = BLOCK_SIZE as u64 * u32::MAX as u64;
        ensure!(size <= max_size, "Compressed inode size {size} exceeds F2FS block limit");
        let file_end = size.div_ceil(BLOCK_SIZE as u64) as u32;
        let mut iter = BlockIter::new(self).peekable();
        let mut out: Vec<CompressedDataExtent> = Vec::new();
        let mut push_extent = |log: u32, addr: u32, compressed: bool| {
            if let Some(last) = out.last_mut()
                && last.compressed == compressed
                && Some(log) == last.logical_block_num.checked_add(last.length)
                && Some(addr) == last.physical_block_num.checked_add(last.length)
                && log != file_end
            {
                last.length += 1;
            } else {
                out.push(CompressedDataExtent {
                    logical_block_num: log,
                    physical_block_num: addr,
                    length: 1,
                    compressed,
                });
            }
        };

        while let Some(&(first_log, first_addr)) = iter.peek() {
            let cluster_start = params.align_down_cluster_blocks(first_log);
            let cluster_end = cluster_start.checked_add(cluster_blocks).ok_or_else(|| {
                anyhow!("Compressed cluster offset overflow at block {cluster_start}")
            })?;

            if first_log == cluster_start && first_addr == COMPRESS_ADDR {
                iter.next(); // consume COMPRESS_ADDR marker in slot 0
                let mut expected_log = cluster_start + 1;
                let mut count = 0u32;
                while let Some(&(log, addr)) = iter.peek() {
                    if log >= cluster_end {
                        break;
                    }
                    ensure!(
                        addr != COMPRESS_ADDR,
                        "Unexpected COMPRESS_ADDR at non-zero cluster slot {log}"
                    );
                    ensure!(
                        log == expected_log,
                        "Non-contiguous compressed cluster slot {log} (expected {expected_log})"
                    );
                    iter.next();
                    expected_log += 1;
                    count += 1;
                    push_extent(log, addr, true);
                }
                ensure!(count >= 1, "Empty compressed cluster at block {cluster_start}");
            } else {
                while let Some(&(log, addr)) = iter.peek() {
                    if log >= cluster_end {
                        break;
                    }
                    ensure!(
                        addr != COMPRESS_ADDR,
                        "Unexpected COMPRESS_ADDR at non-zero cluster slot {log}"
                    );
                    iter.next();
                    push_extent(log, addr, false);
                }
            }
        }
        Ok(out)
    }

    /// Walks through the data blocks of the file in order, handling sparse regions.
    /// Emits extents of (logical_block_num, physical_block_num, length). On compressed inodes,
    /// slot-0 `COMPRESS_ADDR` markers are emitted verbatim; use [`Self::compressed_data_extents`].
    pub fn data_blocks(&self) -> DataBlocksIter<'_> {
        DataBlocksIter { iter: BlockIter::new(self), next_block: None }
    }

    /// Get the address of a specific logical data block.
    ///
    /// Returns [`BlockAddr::Compressed`] for slot 0 of a compressed cluster (use
    /// [`Self::compressed_data_extents`] to read compressed files).
    pub fn data_block_addr(&self, mut block_num: u32) -> BlockAddr {
        let offset = block_num;
        let addrs_per_inode = self.addrs_per_inode();
        let direct_blks = self.addrs_per_direct_block();

        if block_num < addrs_per_inode {
            return BlockAddr::from(self.i_addrs[block_num as usize]);
        }
        block_num -= addrs_per_inode;

        // Indirect node pointer blocks always hold `ADDR_BLOCK_NUM_ADDR` (1018) NIDs; only
        // leaf direct node blocks round down to `direct_blks` on compressed inodes (matching
        // Linux F2FS `get_node_path`).
        let indirect_blks = direct_blks * ADDR_BLOCK_NUM_ADDR;
        let nid0_end = direct_blks;
        let nid1_end = nid0_end + direct_blks;
        let nid2_end = nid1_end + indirect_blks;
        let nid3_end = nid2_end + indirect_blks;

        let mut iter = if block_num < nid0_end {
            BlockIter {
                inode: self,
                addrs_per_inode,
                addrs_per_direct_block: direct_blks,
                stage: 1,
                offset,
                a: block_num,
                b: 0,
                c: 0,
            }
        } else if block_num < nid1_end {
            BlockIter {
                inode: self,
                addrs_per_inode,
                addrs_per_direct_block: direct_blks,
                stage: 2,
                offset,
                a: block_num - nid0_end,
                b: 0,
                c: 0,
            }
        } else if block_num < nid2_end {
            block_num -= nid1_end;
            BlockIter {
                inode: self,
                addrs_per_inode,
                addrs_per_direct_block: direct_blks,
                stage: 3,
                offset,
                a: block_num / direct_blks,
                b: block_num % direct_blks,
                c: 0,
            }
        } else if block_num < nid3_end {
            block_num -= nid2_end;
            BlockIter {
                inode: self,
                addrs_per_inode,
                addrs_per_direct_block: direct_blks,
                stage: 4,
                offset,
                a: block_num / direct_blks,
                b: block_num % direct_blks,
                c: 0,
            }
        } else {
            block_num -= nid3_end;
            BlockIter {
                inode: self,
                addrs_per_inode,
                addrs_per_direct_block: direct_blks,
                stage: 5,
                offset,
                a: block_num / indirect_blks,
                b: (block_num % indirect_blks) / direct_blks,
                c: block_num % direct_blks,
            }
        };
        match iter.next() {
            Some((logical, physical)) if logical == offset => BlockAddr::from(physical),
            _ => BlockAddr::Unallocated,
        }
    }
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub struct DataBlockExtent {
    /// The starting logical block number.
    pub logical_block_num: u32,
    /// The starting physical block number.
    pub physical_block_num: u32,
    /// The number of contiguous blocks in this extent.
    pub length: u32,
}

/// Iterates extents in the file. Will always create an extent break at end of file.
pub struct DataBlocksIter<'a> {
    iter: BlockIter<'a>,
    next_block: Option<(u32, u32)>,
}

impl Iterator for DataBlocksIter<'_> {
    type Item = DataBlockExtent;
    fn next(&mut self) -> Option<Self::Item> {
        let (log_start, phys_start) = self.next_block.take().or_else(|| self.iter.next())?;
        let mut len = 1;

        // Maximum file size is 2^32 blocks.
        // Iterators don't return errors so we ignore over-sized files to avoid overflow issues.
        if self.iter.inode.header.size > BLOCK_SIZE as u64 * u32::MAX as u64 {
            return None;
        }
        let file_end = (self.iter.inode.header.size.next_multiple_of(BLOCK_SIZE as u64)
            / BLOCK_SIZE as u64) as u32;

        loop {
            match self.iter.next() {
                Some((log, phys))
                    if Some(log) == log_start.checked_add(len)
                        && Some(phys) == phys_start.checked_add(len)
                        && log != file_end =>
                {
                    len += 1;
                }
                other => {
                    self.next_block = other;
                    return Some(DataBlockExtent {
                        logical_block_num: log_start,
                        physical_block_num: phys_start,
                        length: len,
                    });
                }
            }
        }
    }
}

struct BlockIter<'a> {
    inode: &'a Inode,
    addrs_per_inode: u32,
    addrs_per_direct_block: u32,
    stage: u32, // 0 -> i_addr, 1-> nids[0], 2 -> nids[1] -> ...
    offset: u32,
    a: u32, // depends on stage
    b: u32, // used for nids 2+ for indirection
    c: u32, // used for nids[4] for double-indirection.
}

impl<'a> BlockIter<'a> {
    fn new(inode: &'a Inode) -> Self {
        Self {
            inode,
            addrs_per_inode: inode.addrs_per_inode(),
            addrs_per_direct_block: inode.addrs_per_direct_block(),
            stage: 0,
            offset: 0,
            a: 0,
            b: 0,
            c: 0,
        }
    }
}

impl Iterator for BlockIter<'_> {
    type Item = (u32, u32);
    fn next(&mut self) -> Option<Self::Item> {
        let direct_blks = self.addrs_per_direct_block;
        let indirect_blks = ADDR_BLOCK_NUM_ADDR * direct_blks;
        loop {
            match self.stage {
                0 => {
                    // i_addrs (capped to `addrs_per_inode` on compressed inodes)
                    while self.a < self.addrs_per_inode {
                        let addr = self.inode.i_addrs[self.a as usize];
                        self.a += 1;
                        self.offset += 1;
                        if addr != NULL_ADDR && addr != NEW_ADDR {
                            return Some((self.offset - 1, addr));
                        }
                    }
                    self.stage += 1;
                    self.a = 0;
                }
                1..3 => {
                    // "direct"
                    let nid = self.inode.nids[self.stage as usize - 1];

                    if nid == NULL_ADDR || nid == NEW_ADDR {
                        self.stage += 1;
                        self.offset += direct_blks;
                    } else {
                        let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                        while self.a < direct_blks {
                            let addr = addrs[self.a as usize];
                            self.a += 1;
                            self.offset += 1;
                            if addr != NULL_ADDR && addr != NEW_ADDR {
                                return Some((self.offset - 1, addr));
                            }
                        }
                        self.stage += 1;
                        self.a = 0;
                    }
                }

                3..5 => {
                    let nid = self.inode.nids[self.stage as usize - 1];
                    // "indirect"
                    if nid == NULL_ADDR || nid == NEW_ADDR {
                        self.stage += 1;
                        self.offset += indirect_blks;
                    } else {
                        let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                        while let Some(&nid) = addrs.get(self.a as usize) {
                            if nid == NULL_ADDR || nid == NEW_ADDR {
                                self.a += 1;
                                self.offset += direct_blks;
                            } else {
                                let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                                while self.b < direct_blks {
                                    let addr = addrs[self.b as usize];
                                    self.b += 1;
                                    self.offset += 1;
                                    if addr != NULL_ADDR && addr != NEW_ADDR {
                                        return Some((self.offset - 1, addr));
                                    }
                                }
                                self.a += 1;
                                self.b = 0;
                            }
                        }
                        self.stage += 1;
                        self.a = 0;
                    }
                }

                5 => {
                    let nid = self.inode.nids[4];
                    // "double-indirect"
                    if nid != NULL_ADDR && nid != NEW_ADDR {
                        let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                        while let Some(&nid) = addrs.get(self.a as usize) {
                            if nid == NULL_ADDR || nid == NEW_ADDR {
                                self.a += 1;
                                self.offset += indirect_blks;
                            } else {
                                let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                                while let Some(&nid) = addrs.get(self.b as usize) {
                                    if nid == NULL_ADDR || nid == NEW_ADDR {
                                        self.b += 1;
                                        self.offset += direct_blks;
                                    } else {
                                        let addrs = self.inode.nid_pages.get(&nid).unwrap().addrs;
                                        while self.c < direct_blks {
                                            let addr = addrs[self.c as usize];
                                            self.c += 1;
                                            self.offset += 1;
                                            if addr != NULL_ADDR && addr != NEW_ADDR {
                                                return Some((self.offset - 1, addr));
                                            }
                                        }
                                        self.b += 1;
                                        self.c = 0;
                                    }
                                }

                                self.a += 1;
                                self.b = 0;
                            }
                        }
                    }
                    self.stage += 1;
                }
                _ => {
                    break;
                }
            }
        }
        None
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::nat::RawNatEntry;
    use crate::reader;
    use anyhow;
    use async_trait::async_trait;
    use f2fs_compression::{COMPRESS_ALGORITHM_LZ4, COMPRESS_FLAG_CHKSUM};
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use storage_units::BlockSize;

    use crate::superblock::FEATURE_EXTRA_ATTR;
    use crate::xattr::{Index as XattrIndex, XATTR_MAGIC};

    /// A simple reader that can be filled explicitly with blocks to exercise inode.
    struct FakeReader {
        data: HashMap<u32, Box<[u8; 4096]>>,
        nids: HashMap<u32, Box<[u8; 4096]>>,
        features: u32,
        max_node_blocks: usize,
        allocator: BufferAllocator,
    }

    impl FakeReader {
        fn new(nids: HashMap<u32, Box<[u8; 4096]>>, features: u32) -> Self {
            Self {
                data: HashMap::new(),
                nids,
                features,
                max_node_blocks: usize::MAX,
                allocator: BufferAllocator::new(
                    const { BlockSize::new(BLOCK_SIZE as u64).unwrap() },
                    BufferSource::new(BLOCK_SIZE * 10),
                ),
            }
        }
    }

    #[async_trait]
    impl reader::Reader for FakeReader {
        async fn read_raw_block(&self, block_addr: u32) -> Result<Buffer<'_>, Error> {
            match self.data.get(&block_addr) {
                None => Err(anyhow!("unexpected block {block_addr}")),
                Some(value) => {
                    let mut block = self.allocator.allocate_buffer(BLOCK_SIZE).await;
                    block.copy_from_slice(value.as_ref());
                    Ok(block)
                }
            }
        }

        async fn read_node(&self, nid: u32) -> Result<Buffer<'_>, Error> {
            match self.nids.get(&nid) {
                None => Err(anyhow!("unexpected nid {nid}")),
                Some(value) => {
                    let mut block = self.allocator.allocate_buffer(BLOCK_SIZE).await;
                    block.copy_from_slice(value.as_ref());
                    Ok(block)
                }
            }
        }

        fn fs_uuid(&self) -> &[u8; 16] {
            &[0; 16]
        }

        fn superblock_features(&self) -> u32 {
            self.features
        }

        fn max_node_blocks(&self) -> usize {
            self.max_node_blocks
        }

        async fn get_nat_entry(&self, nid: u32) -> Result<RawNatEntry, Error> {
            Ok(RawNatEntry { ino: nid, block_addr: 0, ..Default::default() })
        }
    }

    // Builds a bare-bones inode block.
    fn build_inode(ino: u32) -> Box<[u8; BLOCK_SIZE]> {
        let mut header = InodeHeader::new_zeroed();
        let mut footer = InodeFooter::new_zeroed();
        let mut extra = InodeExtraAttr::new_zeroed();

        extra.extra_size = std::mem::size_of::<InodeExtraAttr>().try_into().unwrap();

        header.mode = Mode::RegularFile;
        header.inline_flags.set(InlineFlags::ExtraAttr, true);
        header.inline_flags.set(InlineFlags::Xattr, true);
        footer.ino = ino;
        footer.nid = ino;

        let mut out = [0u8; BLOCK_SIZE];
        out[..std::mem::size_of::<InodeHeader>()].copy_from_slice(&header.as_bytes());
        out[std::mem::size_of::<InodeHeader>()
            ..std::mem::size_of::<InodeHeader>() + std::mem::size_of::<InodeExtraAttr>()]
            .copy_from_slice(&extra.as_bytes());
        out[BLOCK_SIZE - std::mem::size_of::<InodeFooter>()..].copy_from_slice(&footer.as_bytes());
        Box::new(out)
    }

    fn build_addr_block(ino: u32, nid: u32, addrs: &[u32]) -> Box<[u8; BLOCK_SIZE]> {
        let mut node = RawAddrBlock::new_zeroed();
        for (i, &addr) in addrs.iter().enumerate() {
            node.addrs[i] = addr;
        }
        node.footer.ino = ino;
        node.footer.nid = nid;
        let mut out = Box::new([0u8; BLOCK_SIZE]);
        out.copy_from_slice(node.as_bytes());
        out
    }

    fn set_inode_nids(block: &mut [u8; BLOCK_SIZE], nids: [u32; 5]) {
        let nids_offset = std::mem::size_of::<InodeHeader>() + INODE_BLOCK_MAX_ADDR * 4;
        block[nids_offset..nids_offset + 20].copy_from_slice(nids.as_bytes());
    }

    fn update_inode_header(block: &mut [u8; BLOCK_SIZE], update: impl FnOnce(&mut InodeHeader)) {
        let (header, _) = Ref::<_, InodeHeader>::from_prefix(&mut block[..]).unwrap();
        update(Ref::into_mut(header));
    }

    #[fuchsia::test]
    async fn test_xattr_bounds() {
        let mut reader = FakeReader::new(
            [(1, build_inode(1)), (2, [0u8; 4096].into()), (3, [0u8; 4096].into())].into(),
            0,
        );
        assert!(Inode::try_load(&reader, 1).await.is_ok());

        let header_len = std::mem::size_of::<InodeHeader>();
        let footer_len = std::mem::size_of::<InodeFooter>();
        let nids_len = std::mem::size_of::<u32>() * 5;
        let overheads = header_len + footer_len + nids_len;

        // Just enough room for xattrs.
        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = (BLOCK_SIZE - overheads - 200) as u16;
        reader.nids.get_mut(&1).unwrap()[std::mem::size_of::<InodeHeader>()
            ..std::mem::size_of::<InodeHeader>() + std::mem::size_of::<InodeExtraAttr>()]
            .copy_from_slice(&extra.as_bytes());
        assert!(Inode::try_load(&reader, 1).await.is_ok());

        // No room for xattrs.
        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = (BLOCK_SIZE - overheads - 199) as u16;
        reader.nids.get_mut(&1).unwrap()[std::mem::size_of::<InodeHeader>()
            ..std::mem::size_of::<InodeHeader>() + std::mem::size_of::<InodeExtraAttr>()]
            .copy_from_slice(&extra.as_bytes());
        assert!(Inode::try_load(&reader, 1).await.is_err());
    }

    #[fuchsia::test]
    async fn test_flexible_inline_xattr_size_and_nid_boundary() {
        let header_len = std::mem::size_of::<InodeHeader>();
        let extra_len = std::mem::size_of::<InodeExtraAttr>();
        let inline_xattr_addrs: u16 = 60; // 240 bytes (non-default > 50 slots)
        let inline_xattr_bytes = inline_xattr_addrs as usize * 4;
        let expected_addrs = INODE_BLOCK_MAX_ADDR - (extra_len / 4) - inline_xattr_addrs as usize;

        // Build a direct node block for `nids[0]` holding block address 9001 at slot 0.
        let mut direct_node = RawAddrBlock::new_zeroed();
        direct_node.addrs[0] = 9001;
        direct_node.footer.nid = 10;
        direct_node.footer.ino = 1;
        let mut direct_block = Box::new([0u8; BLOCK_SIZE]);
        direct_block.copy_from_slice(direct_node.as_bytes());

        // Build an inode with InlineFlags::Xattr and a real inline xattr at the 240-byte tail,
        // plus a data block at the last `i_addrs` slot and `nids[0] = 10`.
        let mut inode_block = build_inode(1);
        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = extra_len as u16;
        extra.inline_xattr_size = inline_xattr_addrs;
        inode_block[header_len..header_len + extra_len].copy_from_slice(extra.as_bytes());

        // Write `i_addrs[expected_addrs - 1] = 5000`.
        let last_addr_offset = header_len + extra_len + (expected_addrs - 1) * 4;
        inode_block[last_addr_offset..last_addr_offset + 4].copy_from_slice(&5000u32.to_le_bytes());

        // Write a valid inline xattr ("user.k" = "v") at the start of the 240-byte tail.
        let xattr_offset = header_len + INODE_BLOCK_MAX_ADDR * 4 - inline_xattr_bytes;
        let mut xattr_header = XattrHeader::new_zeroed();
        xattr_header.magic = XATTR_MAGIC;
        inode_block[xattr_offset..xattr_offset + std::mem::size_of::<XattrHeader>()]
            .copy_from_slice(xattr_header.as_bytes());
        let entry_offset = xattr_offset + std::mem::size_of::<XattrHeader>();
        // RawXattrEntry: index=User(1), name_len=1, value_size=1, followed by b"kv" + 2 pad bytes.
        inode_block[entry_offset] = XattrIndex::User as u8;
        inode_block[entry_offset + 1] = 1;
        inode_block[entry_offset + 2..entry_offset + 4].copy_from_slice(&1u16.to_le_bytes());
        inode_block[entry_offset + 4] = b'k';
        inode_block[entry_offset + 5] = b'v';

        // Write `nids[0] = 10`.
        let nids_offset = header_len + INODE_BLOCK_MAX_ADDR * 4;
        inode_block[nids_offset..nids_offset + 4].copy_from_slice(&10u32.to_le_bytes());

        let mut reader = FakeReader::new(
            [(1, inode_block.clone()), (10, direct_block.clone())].into(),
            FEATURE_EXTRA_ATTR | FEATURE_FLEXIBLE_INLINE_XATTR,
        );

        let inode = Inode::try_load(&reader, 1).await.expect("flexible inline xattr inode loads");
        assert_eq!(inode.i_addrs.len(), expected_addrs);
        assert_eq!(inode.data_block_addr((expected_addrs - 1) as u32), BlockAddr::Block(5000));
        assert_eq!(inode.data_block_addr(expected_addrs as u32), BlockAddr::Block(9001));
        assert_eq!(inode.xattr.len(), 1);
        assert_eq!(inode.xattr[0].index, XattrIndex::User);
        assert_eq!(&*inode.xattr[0].name, b"k");
        assert_eq!(&*inode.xattr[0].value, b"v");

        // Even with InlineFlags::Xattr cleared, FEATURE_FLEXIBLE_INLINE_XATTR still reserves
        // `inline_xattr_size` slots so `i_addrs.len()` and `nids[0]` alignment stay identical.
        let mut no_xattr_block = inode_block.clone();
        update_inode_header(&mut no_xattr_block, |header| {
            header.inline_flags.set(InlineFlags::Xattr, false);
        });
        no_xattr_block[nids_offset..nids_offset + 4].copy_from_slice(&11u32.to_le_bytes());
        reader.nids.insert(11, build_addr_block(2, 11, &[9001]));
        reader.nids.insert(2, no_xattr_block);
        let footer_offset = BLOCK_SIZE - std::mem::size_of::<InodeFooter>();
        let mut footer = InodeFooter::new_zeroed();
        footer.ino = 2;
        footer.nid = 2;
        reader.nids.get_mut(&2).unwrap()[footer_offset..].copy_from_slice(footer.as_bytes());

        let inode_no_xattr =
            Inode::try_load(&reader, 2).await.expect("inode without InlineFlags::Xattr loads");
        assert_eq!(inode_no_xattr.i_addrs.len(), expected_addrs);
        assert_eq!(
            inode_no_xattr.data_block_addr((expected_addrs - 1) as u32),
            BlockAddr::Block(5000)
        );
        assert_eq!(inode_no_xattr.data_block_addr(expected_addrs as u32), BlockAddr::Block(9001));
        assert!(inode_no_xattr.xattr.is_empty());

        // Reject InlineFlags::Xattr with inline_xattr_size too small for XattrHeader.
        let mut bad_xattr_block = inode_block;
        extra.inline_xattr_size = 0;
        bad_xattr_block[header_len..header_len + extra_len].copy_from_slice(extra.as_bytes());
        reader.nids.insert(3, bad_xattr_block);
        footer.ino = 3;
        footer.nid = 3;
        reader.nids.get_mut(&3).unwrap()[footer_offset..].copy_from_slice(footer.as_bytes());
        assert!(Inode::try_load(&reader, 3).await.is_err());
    }

    #[fuchsia::test]
    async fn test_flexible_feature_falls_back_without_extra_attr() {
        let header_len = std::mem::size_of::<InodeHeader>();
        let xattr_offset = header_len + INODE_BLOCK_MAX_ADDR * 4 - DEFAULT_INLINE_XATTR_SIZE;

        // Legacy inode (InlineFlags::ExtraAttr unset) with InlineFlags::Xattr on a superblock
        // advertising FEATURE_FLEXIBLE_INLINE_XATTR should fall back to DEFAULT_INLINE_XATTR_SIZE.
        let mut xattr_block = build_inode(1);
        update_inode_header(&mut xattr_block, |header| {
            header.inline_flags.set(InlineFlags::ExtraAttr, false);
            header.inline_flags.set(InlineFlags::Xattr, true);
        });
        let mut xattr_header = XattrHeader::new_zeroed();
        xattr_header.magic = XATTR_MAGIC;
        xattr_block[xattr_offset..xattr_offset + std::mem::size_of::<XattrHeader>()]
            .copy_from_slice(xattr_header.as_bytes());
        let entry_offset = xattr_offset + std::mem::size_of::<XattrHeader>();
        xattr_block[entry_offset] = XattrIndex::User as u8;
        xattr_block[entry_offset + 1] = 1;
        xattr_block[entry_offset + 2..entry_offset + 4].copy_from_slice(&1u16.to_le_bytes());
        xattr_block[entry_offset + 4] = b'k';
        xattr_block[entry_offset + 5] = b'v';

        // Legacy inline dentry inode (InlineFlags::ExtraAttr and InlineFlags::Xattr unset)
        // on the same superblock should still reserve the default 200-byte xattr tail.
        let mut dentry_block = build_inode(2);
        update_inode_header(&mut dentry_block, |header| {
            header.mode = Mode::Directory;
            header.inline_flags.set(InlineFlags::ExtraAttr, false);
            header.inline_flags.set(InlineFlags::Xattr, false);
            header.inline_flags.set(InlineFlags::Dentry, true);
        });

        let reader = FakeReader::new(
            [(1, xattr_block), (2, dentry_block)].into(),
            FEATURE_EXTRA_ATTR | FEATURE_FLEXIBLE_INLINE_XATTR,
        );

        let xattr_inode = Inode::try_load(&reader, 1)
            .await
            .expect("legacy inline xattr inode loads under flexible feature");
        assert_eq!(xattr_inode.i_addrs.len(), INODE_BLOCK_MAX_ADDR - DEFAULT_INLINE_XATTR_SIZE / 4);
        assert_eq!(xattr_inode.xattr.len(), 1);
        assert_eq!(&*xattr_inode.xattr[0].name, b"k");
        assert_eq!(&*xattr_inode.xattr[0].value, b"v");

        let dentry_inode = Inode::try_load(&reader, 2)
            .await
            .expect("legacy inline dentry inode loads under flexible feature");
        let dentry = dentry_inode.inline_dentry.expect("inline_dentry parsed");
        assert_eq!(dentry.dentry.len(), 182);
    }

    #[fuchsia::test]
    async fn test_short_extra_size_does_not_alias_i_addrs() {
        let header_len = std::mem::size_of::<InodeHeader>();
        let mut inode_block = build_inode(1);
        update_inode_header(&mut inode_block, |header| {
            header.inline_flags.set(InlineFlags::Xattr, false);
        });

        // Only 4 bytes of extra attrs (`extra_size = 4`, `inline_xattr_size = 0`); the next word
        // at offset +4 is `i_addrs[0]`, not `project_id`.
        inode_block[header_len..header_len + 2].copy_from_slice(&4u16.to_le_bytes());
        inode_block[header_len + 2..header_len + 4].copy_from_slice(&0u16.to_le_bytes());
        inode_block[header_len + 4..header_len + 8].copy_from_slice(&0x1234_5678u32.to_le_bytes());

        let reader = FakeReader::new(
            [(1, inode_block)].into(),
            FEATURE_EXTRA_ATTR | FEATURE_FLEXIBLE_INLINE_XATTR,
        );
        let inode = Inode::try_load(&reader, 1).await.expect("short extra_size inode loads");
        let extra = inode.extra.expect("extra attrs present");
        assert_eq!({ extra.extra_size }, 4);
        assert_eq!({ extra.project_id }, 0);
        assert_eq!(inode.data_block_addr(0), BlockAddr::Block(0x1234_5678));
    }

    #[fuchsia::test]
    async fn test_try_load_compression() {
        let header_len = std::mem::size_of::<InodeHeader>();
        let extra_len = std::mem::size_of::<InodeExtraAttr>();

        let make_compressed_block =
            |ino: u32, update_hdr: fn(&mut InodeHeader), extra: Option<InodeExtraAttr>| {
                let mut block = build_inode(ino);
                update_inode_header(&mut block, |header| {
                    header.inline_flags.set(InlineFlags::Xattr, false);
                    header.flags = Flags::Compression;
                    update_hdr(header);
                });
                if let Some(extra) = extra {
                    block[header_len..header_len + extra_len].copy_from_slice(extra.as_bytes());
                }
                block
            };

        let mut valid_extra = InodeExtraAttr::new_zeroed();
        valid_extra.extra_size = extra_len as u16;
        valid_extra.compressed_blocks = 7;
        valid_extra.compression_algorithm = COMPRESS_ALGORITHM_LZ4;
        valid_extra.log_cluster_size = 2; // 4 blocks
        valid_extra.compression_flags = COMPRESS_FLAG_CHKSUM;

        // 1: Valid compressed regular file (with CompressReleased).
        let valid_file = make_compressed_block(
            1,
            |h| h.inline_flags.set(InlineFlags::CompressReleased, true),
            Some(valid_extra),
        );
        // 2: Directory with Flags::Compression and InlineFlags::Dentry (child inheritance).
        let comp_dir = make_compressed_block(
            2,
            |h| {
                h.mode = Mode::Directory;
                h.inline_flags.set(InlineFlags::Dentry, true);
            },
            Some(valid_extra),
        );
        // 3: Missing ExtraAttr flag.
        let no_extra_file =
            make_compressed_block(3, |h| h.inline_flags.set(InlineFlags::ExtraAttr, false), None);
        // 4: Truncated extra_size (smaller than InodeExtraAttr).
        let mut short_extra = valid_extra;
        short_extra.extra_size = (extra_len - 4) as u16;
        let short_extra_file = make_compressed_block(4, |_| {}, Some(short_extra));
        // 5: Invalid log_cluster_size.
        let mut bad_log_extra = valid_extra;
        bad_log_extra.log_cluster_size = 1;
        let bad_log_file = make_compressed_block(5, |_| {}, Some(bad_log_extra));
        // 6: Mutually exclusive Compression | NoCompression.
        let conflict_flags_file = make_compressed_block(
            6,
            |h| h.flags = Flags::Compression | Flags::NoCompression,
            Some(valid_extra),
        );
        // 7: Corrupt combination of Flags::Compression and InlineFlags::Data.
        let inline_comp_file = make_compressed_block(
            7,
            |h| {
                h.inline_flags.set(InlineFlags::Data, true);
                h.size = 5;
            },
            Some(valid_extra),
        );
        // 8: Corrupt combination of Flags::Compression and InlineFlags::Dentry.
        let inline_dentry_comp_file = make_compressed_block(
            8,
            |h| h.inline_flags.set(InlineFlags::Dentry, true),
            Some(valid_extra),
        );

        let mut reader = FakeReader::new(
            [
                (1, valid_file),
                (2, comp_dir),
                (3, no_extra_file),
                (4, short_extra_file),
                (5, bad_log_file),
                (6, conflict_flags_file),
                (7, inline_comp_file),
                (8, inline_dentry_comp_file),
            ]
            .into(),
            FEATURE_EXTRA_ATTR,
        );

        // Without FEATURE_COMPRESSION: compressed regular files fail; directories succeed.
        assert!(Inode::try_load(&reader, 1).await.is_err());
        let dir = Inode::try_load(&reader, 2)
            .await
            .expect("directory with Flags::Compression loads without FEATURE_COMPRESSION");
        assert!(dir.inline_dentry.is_some());
        assert_eq!(dir.compression_params().unwrap(), None);

        // With FEATURE_COMPRESSION: valid file loads with deserialized extra fields; invalid fail.
        reader.features |= FEATURE_COMPRESSION;
        let inode =
            Inode::try_load(&reader, 1).await.expect("valid compressed inode loads from raw bytes");
        let extra = inode.extra.expect("extra attrs present");
        assert_eq!({ extra.compressed_blocks }, 7);
        assert_eq!(extra.compression_algorithm, COMPRESS_ALGORITHM_LZ4);
        assert_eq!(extra.log_cluster_size, 2);
        assert_eq!({ extra.compression_flags }, COMPRESS_FLAG_CHKSUM);
        assert_eq!(
            inode.compression_params().unwrap(),
            Some(CompressionParams {
                cluster: ClusterParams::new(
                    COMPRESS_ALGORITHM_LZ4,
                    LOG_BLOCK_SIZE,
                    2,
                    COMPRESS_FLAG_CHKSUM,
                )
                .unwrap(),
                released: true,
            })
        );
        let dir = Inode::try_load(&reader, 2)
            .await
            .expect("directory with Flags::Compression loads with FEATURE_COMPRESSION");
        assert!(dir.inline_dentry.is_some());
        assert_eq!(dir.compression_params().unwrap(), None);
        for bad_ino in 3..=8 {
            assert!(
                Inode::try_load(&reader, bad_ino).await.is_err(),
                "expected Inode::try_load to reject invalid compressed inode {bad_ino}"
            );
        }
    }

    #[fuchsia::test]
    async fn test_legacy_inline_dentry_reserves_default_xattr_tail() {
        let mut inode_block = build_inode(1);
        update_inode_header(&mut inode_block, |header| {
            header.mode = Mode::Directory;
            header.inline_flags.set(InlineFlags::ExtraAttr, false);
            header.inline_flags.set(InlineFlags::Xattr, false);
            header.inline_flags.set(InlineFlags::Dentry, true);
        });

        let reader = FakeReader::new([(1, inode_block)].into(), 0);
        let inode = Inode::try_load(&reader, 1).await.expect("legacy inline dentry loads");
        let dentry = inode.inline_dentry.expect("inline_dentry parsed");
        // (923 * 4 - 200 - 4) = 3488 bytes -> 8 * 3488 / (8 * 19 + 1) = 182 entries
        // (without the 200-byte reservation, this would be 192 entries).
        assert_eq!(dentry.dentry.len(), 182);
    }

    #[fuchsia::test]
    async fn test_rejects_cyclic_and_duplicate_nids() {
        // Self-referential double-indirect node (nid 2 -> [2; 1018]) must be rejected immediately.
        let mut inode_block = build_inode(1);
        set_inode_nids(&mut inode_block, [0, 0, 0, 0, 2]);
        let self_ref = build_addr_block(1, 2, &[2; ADDR_BLOCK_NUM_ADDR as usize]);
        let reader = FakeReader::new([(1, inode_block), (2, self_ref)].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // Direct node pointing back to inode itself (`nids[0] == ino`).
        let mut inode_block = build_inode(1);
        set_inode_nids(&mut inode_block, [1, 0, 0, 0, 0]);
        let reader = FakeReader::new([(1, inode_block)].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // Duplicate direct node across `nids[0]` and `nids[1]`.
        let mut inode_block = build_inode(1);
        set_inode_nids(&mut inode_block, [10, 10, 0, 0, 0]);
        let reader =
            FakeReader::new([(1, inode_block), (10, build_addr_block(1, 10, &[500]))].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // xattr_nid colliding with inode or direct node.
        let mut inode_block = build_inode(1);
        update_inode_header(&mut inode_block, |h| h.xattr_nid = 1);
        let reader = FakeReader::new([(1, inode_block)].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        let mut inode_block = build_inode(1);
        update_inode_header(&mut inode_block, |h| h.xattr_nid = 10);
        set_inode_nids(&mut inode_block, [10, 0, 0, 0, 0]);
        let reader =
            FakeReader::new([(1, inode_block), (10, build_addr_block(1, 10, &[500]))].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());
    }

    #[fuchsia::test]
    async fn test_rejects_mismatched_node_footer() {
        // Wrong footer.nid on the inode block itself (footer.ino == 1, footer.nid != 1).
        let mut bad_inode_block = build_inode(1);
        let footer_offset = BLOCK_SIZE - std::mem::size_of::<InodeFooter>();
        let mut footer = InodeFooter::read_from_bytes(&bad_inode_block[footer_offset..]).unwrap();
        footer.nid = 2;
        bad_inode_block[footer_offset..].copy_from_slice(footer.as_bytes());
        let reader = FakeReader::new([(1, bad_inode_block)].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // Wrong footer.ino on direct node block.
        let mut inode_block = build_inode(1);
        set_inode_nids(&mut inode_block, [10, 0, 0, 0, 0]);
        let reader = FakeReader::new(
            [(1, inode_block.clone()), (10, build_addr_block(99, 10, &[500]))].into(),
            0,
        );
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // Wrong footer.nid on direct node block.
        let reader =
            FakeReader::new([(1, inode_block), (10, build_addr_block(1, 11, &[500]))].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());

        // Wrong footer on xattr node block.
        let mut inode_block = build_inode(1);
        update_inode_header(&mut inode_block, |h| h.xattr_nid = 20);
        let bad_xattr = build_addr_block(99, 20, &[]);
        let reader = FakeReader::new([(1, inode_block), (20, bad_xattr)].into(), 0);
        assert!(Inode::try_load(&reader, 1).await.is_err());
    }

    #[fuchsia::test]
    async fn test_inline_inode_rejects_nids_and_new_addr_is_skipped() {
        // Inline data and inline dentry inodes with non-null nids[0] must be rejected.
        for flag in [InlineFlags::Data, InlineFlags::Dentry] {
            let mut inline_block = build_inode(1);
            update_inode_header(&mut inline_block, |h| {
                h.inline_flags.set(flag, true);
            });
            set_inode_nids(&mut inline_block, [10, 0, 0, 0, 0]);
            let reader = FakeReader::new(
                [(1, inline_block), (10, build_addr_block(1, 10, &[500]))].into(),
                0,
            );
            assert!(Inode::try_load(&reader, 1).await.is_err());
        }

        // NEW_ADDR entries in nids[0..5] and indirect blocks are treated as unallocated.
        let mut regular_block = build_inode(1);
        set_inode_nids(&mut regular_block, [NEW_ADDR, NEW_ADDR, 10, NEW_ADDR, NEW_ADDR]);
        let indirect = build_addr_block(1, 10, &[NEW_ADDR, NULL_ADDR]);
        let reader = FakeReader::new([(1, regular_block), (10, indirect)].into(), 0);
        let inode = Inode::try_load(&reader, 1).await.expect("NEW_ADDR nids should be skipped");
        assert_eq!(inode.data_blocks().count(), 0);
    }

    #[fuchsia::test]
    async fn test_rejects_inode_exceeding_max_node_blocks() {
        let mut inode_block = build_inode(1);
        set_inode_nids(&mut inode_block, [10, 11, 0, 0, 0]);
        let mut reader = FakeReader::new(
            [
                (1, inode_block),
                (10, build_addr_block(1, 10, &[500])),
                (11, build_addr_block(1, 11, &[501])),
            ]
            .into(),
            0,
        );
        reader.max_node_blocks = 2; // Only room for inode + 1 direct node, not 2.
        assert!(Inode::try_load(&reader, 1).await.is_err());

        reader.max_node_blocks = 3;
        assert!(Inode::try_load(&reader, 1).await.is_ok());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use f2fs_compression::{COMPRESS_ALGORITHM_LZ4, COMPRESS_FLAG_CHKSUM};

    fn last_addr_block(addr: u32) -> Box<RawAddrBlock> {
        let mut addr_block = RawAddrBlock::new_zeroed();
        addr_block.addrs[ADDR_BLOCK_NUM_ADDR as usize - 1] = addr;
        Box::new(addr_block)
    }

    #[test]
    fn test_data_iter() {
        // Fake up an inode with datablocks for the last block in each layer.
        //   1. The last i_addrs.
        //   2. The last nids[0] and nids[1].
        //   3. The last block of the last nids[2] and nids[3] blocks.
        //   4. The last block of the last block of nids[4] block.
        // All other blocks are unallocated.
        let header = InodeHeader::new_zeroed();
        let footer = InodeFooter::new_zeroed();
        let mut nids = [0u32; 5];
        let mut nid_pages = HashMap::new();
        nid_pages.insert(101, last_addr_block(1001));
        nid_pages.insert(102, last_addr_block(1002));

        let mut i_addrs: Vec<u32> = Vec::new();
        i_addrs.resize(INODE_BLOCK_MAX_ADDR, 0);
        i_addrs[0] = 100;
        i_addrs[1] = 101;
        i_addrs[2] = 102;
        i_addrs[INODE_BLOCK_MAX_ADDR - 1] = 1000;

        nids[0] = 101;
        nid_pages.insert(101, last_addr_block(1001));

        nids[1] = 102;
        nid_pages.insert(102, last_addr_block(1002));

        nids[2] = 103;
        nid_pages.insert(103, last_addr_block(104));
        nid_pages.insert(104, last_addr_block(1003));

        nids[3] = 105;
        nid_pages.insert(105, last_addr_block(106));
        nid_pages.insert(106, last_addr_block(1004));

        nids[4] = 107;
        nid_pages.insert(107, last_addr_block(108));
        nid_pages.insert(108, last_addr_block(109));
        nid_pages.insert(109, last_addr_block(1005));

        let inode = Box::new(Inode {
            header,
            extra: None,
            inline_data: None,
            inline_dentry: None,
            i_addrs,
            nids,
            footer: footer,

            nid_pages,
            xattr: vec![],
            context: None,

            block_addrs: vec![],
        });

        // Also test data_block_addr while we're walking.
        assert_eq!(inode.data_block_addr(0), BlockAddr::Block(100));

        let mut iter = inode.data_blocks();
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent { logical_block_num: 0, physical_block_num: 100, length: 3 })
        );

        let mut block_num = 922;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1000,
                length: 1
            })
        ); // i_addrs
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1000));
        block_num += ADDR_BLOCK_NUM_ADDR;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1001,
                length: 1
            })
        ); // nids[0]
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1001));
        block_num += ADDR_BLOCK_NUM_ADDR;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1002,
                length: 1
            })
        ); // nids[1]
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1002));
        block_num += ADDR_BLOCK_NUM_ADDR * ADDR_BLOCK_NUM_ADDR;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1003,
                length: 1
            })
        ); // nids[2]
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1003));
        block_num += ADDR_BLOCK_NUM_ADDR * ADDR_BLOCK_NUM_ADDR;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1004,
                length: 1
            })
        ); // nids[3]
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1004));
        block_num += ADDR_BLOCK_NUM_ADDR * ADDR_BLOCK_NUM_ADDR * ADDR_BLOCK_NUM_ADDR;
        assert_eq!(
            iter.next(),
            Some(DataBlockExtent {
                logical_block_num: block_num,
                physical_block_num: 1005,
                length: 1
            })
        ); // nids[4]
        assert_eq!(inode.data_block_addr(block_num), BlockAddr::Block(1005));
        assert_eq!(iter.next(), None);
        assert_eq!(inode.data_block_addr(block_num - 1), BlockAddr::Unallocated);
        assert_eq!(inode.data_block_addr(block_num + 1), BlockAddr::Unallocated);
    }

    #[fuchsia::test]
    fn test_compressed_params_and_extents() {
        let mut header = InodeHeader::new_zeroed();
        header.mode = Mode::RegularFile;
        header.flags = Flags::Compression;
        header.inline_flags = InlineFlags::ExtraAttr | InlineFlags::CompressReleased;
        header.size = 12 * BLOCK_SIZE as u64;

        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = std::mem::size_of::<InodeExtraAttr>() as u16;
        extra.compression_algorithm = COMPRESS_ALGORITHM_LZ4;
        extra.log_cluster_size = 2; // 4 blocks
        extra.compression_flags = COMPRESS_FLAG_CHKSUM;

        // Cluster 0 (0..4): compressed into 2 fragmented blocks (phys 50, phys 90)
        // Cluster 1 (4..8): uncompressed contiguous 4 blocks (phys 200..204)
        // Cluster 2 (8..12): compressed into 2 contiguous blocks (phys 300..302)
        let mut i_addrs = vec![0u32; 16];
        i_addrs[0] = COMPRESS_ADDR;
        i_addrs[1] = 50;
        i_addrs[2] = 90;
        i_addrs[3] = NEW_ADDR;
        i_addrs[4] = 200;
        i_addrs[5] = 201;
        i_addrs[6] = 202;
        i_addrs[7] = 203;
        i_addrs[8] = COMPRESS_ADDR;
        i_addrs[9] = 300;
        i_addrs[10] = 301;

        let inode = Inode {
            header,
            extra: Some(extra),
            inline_data: None,
            inline_dentry: None,
            i_addrs,
            nids: [0; 5],
            footer: InodeFooter::new_zeroed(),
            nid_pages: HashMap::new(),
            xattr: vec![],
            context: None,
            block_addrs: vec![],
        };

        assert_eq!(
            inode.compression_params().unwrap(),
            Some(CompressionParams {
                cluster: ClusterParams::new(
                    COMPRESS_ALGORITHM_LZ4,
                    LOG_BLOCK_SIZE,
                    2,
                    COMPRESS_FLAG_CHKSUM,
                )
                .unwrap(),
                released: true,
            })
        );
        assert_eq!(inode.data_block_addr(0), BlockAddr::Compressed);
        assert_eq!(inode.data_block_addr(3), BlockAddr::Unallocated);
        assert_eq!(
            inode.compressed_data_extents().unwrap(),
            vec![
                CompressedDataExtent {
                    logical_block_num: 1,
                    physical_block_num: 50,
                    length: 1,
                    compressed: true,
                },
                CompressedDataExtent {
                    logical_block_num: 2,
                    physical_block_num: 90,
                    length: 1,
                    compressed: true,
                },
                CompressedDataExtent {
                    logical_block_num: 4,
                    physical_block_num: 200,
                    length: 4,
                    compressed: false,
                },
                CompressedDataExtent {
                    logical_block_num: 9,
                    physical_block_num: 300,
                    length: 2,
                    compressed: true,
                },
            ]
        );

        // Misplaced `COMPRESS_ADDR` at non-zero cluster slot must fail.
        let mut bad = inode;
        bad.i_addrs[5] = COMPRESS_ADDR;
        assert!(bad.compressed_data_extents().is_err());

        // Bare `COMPRESS_ADDR` with zero payload blocks must fail.
        bad.i_addrs[0..4].copy_from_slice(&[COMPRESS_ADDR, NULL_ADDR, NULL_ADDR, NULL_ADDR]);
        bad.i_addrs[5] = 201;
        assert!(bad.compressed_data_extents().is_err());

        // Non-contiguous payload slots inside a compressed cluster must fail.
        bad.i_addrs[0..4].copy_from_slice(&[COMPRESS_ADDR, NULL_ADDR, 50, NULL_ADDR]);
        assert!(bad.compressed_data_extents().is_err());

        // `COMPRESS_ADDR` at a non-zero slot inside a compressed cluster must fail.
        bad.i_addrs[0..4].copy_from_slice(&[COMPRESS_ADDR, COMPRESS_ADDR, 50, NULL_ADDR]);
        assert!(bad.compressed_data_extents().is_err());
    }

    #[fuchsia::test]
    fn test_compressed_dnode_cluster_alignment() {
        // Linux F2FS rounds both `i_addrs` (`CUR_ADDRS_PER_INODE - inline_xattr_addrs`) and
        // `ADDR_BLOCK_NUM_ADDR` (1018) down to a multiple of `cluster_blocks` on compressed
        // inodes so clusters never straddle dnodes. Verify zero offset drift across `i_addrs`,
        // `nids[0]`, `nids[1]`, and `nids[2]` (indirect).
        let mut header = InodeHeader::new_zeroed();
        header.mode = Mode::RegularFile;
        header.flags = Flags::Compression;
        header.inline_flags = InlineFlags::ExtraAttr;
        let addrs_per_inode = 868u32; // ALIGN_DOWN(869, 4)
        let direct_blks = 1016u32; // ALIGN_DOWN(1018, 4)
        let ind_cluster = addrs_per_inode + 2 * direct_blks + direct_blks; // nids[2] child[1]
        header.size = (ind_cluster + 4) as u64 * BLOCK_SIZE as u64;

        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = std::mem::size_of::<InodeExtraAttr>() as u16;
        extra.compression_algorithm = COMPRESS_ALGORITHM_LZ4;
        extra.log_cluster_size = 2; // 4 blocks

        // Deliberately non-multiple of 4 length (869); slot 868 is unused padding in Linux F2FS.
        let mut i_addrs = vec![0u32; 869];
        i_addrs[864] = COMPRESS_ADDR;
        i_addrs[865] = 100;
        i_addrs[866] = 101;
        i_addrs[868] = COMPRESS_ADDR; // Padding slot beyond `addrs_per_inode`; must be ignored!

        // Direct node 0 (nid 10): cluster at logical block 868 (slot 0..4 of nid 10)
        // plus unused padding slots 1016..1018 that must be ignored.
        let mut d0 = Box::new(RawAddrBlock::new_zeroed());
        d0.addrs[0] = COMPRESS_ADDR;
        d0.addrs[1] = 200;
        d0.addrs[1016] = COMPRESS_ADDR;

        // Direct node 1 (nid 11): cluster at logical block 868 + 1016 = 1884
        let mut d1 = Box::new(RawAddrBlock::new_zeroed());
        d1.addrs[0] = COMPRESS_ADDR;
        d1.addrs[1] = 300;
        d1.addrs[2] = 301;

        // Indirect node 2 (nid 12) -> child[1] = direct node nid 13 (skipping child[0] = 1016 blks)
        let mut ind = Box::new(RawAddrBlock::new_zeroed());
        ind.addrs[1] = 13;
        let mut d2 = Box::new(RawAddrBlock::new_zeroed());
        d2.addrs[0] = COMPRESS_ADDR;
        d2.addrs[1] = 400;

        let mut nid_pages = HashMap::new();
        nid_pages.insert(10, d0);
        nid_pages.insert(11, d1);
        nid_pages.insert(12, ind);
        nid_pages.insert(13, d2);

        let inode = Inode {
            header,
            extra: Some(extra),
            inline_data: None,
            inline_dentry: None,
            i_addrs,
            nids: [10, 11, 12, 0, 0],
            footer: InodeFooter::new_zeroed(),
            nid_pages,
            xattr: vec![],
            context: None,
            block_addrs: vec![],
        };

        assert_eq!(inode.addrs_per_inode(), addrs_per_inode);
        assert_eq!(inode.addrs_per_direct_block(), direct_blks);
        assert_eq!(inode.data_block_addr(865), BlockAddr::Block(100));
        assert_eq!(inode.data_block_addr(addrs_per_inode), BlockAddr::Compressed);
        assert_eq!(inode.data_block_addr(addrs_per_inode + 1), BlockAddr::Block(200));
        assert_eq!(inode.data_block_addr(addrs_per_inode + direct_blks + 1), BlockAddr::Block(300));
        assert_eq!(inode.data_block_addr(ind_cluster + 1), BlockAddr::Block(400));

        let extents = inode.compressed_data_extents().unwrap();
        assert_eq!(
            extents,
            vec![
                CompressedDataExtent {
                    logical_block_num: 865,
                    physical_block_num: 100,
                    length: 2,
                    compressed: true,
                },
                CompressedDataExtent {
                    logical_block_num: addrs_per_inode + 1,
                    physical_block_num: 200,
                    length: 1,
                    compressed: true,
                },
                CompressedDataExtent {
                    logical_block_num: addrs_per_inode + direct_blks + 1,
                    physical_block_num: 300,
                    length: 2,
                    compressed: true,
                },
                CompressedDataExtent {
                    logical_block_num: ind_cluster + 1,
                    physical_block_num: 400,
                    length: 1,
                    compressed: true,
                },
            ]
        );
    }

    #[fuchsia::test]
    fn test_compressed_params_validation_and_non_regular() {
        let mut header = InodeHeader::new_zeroed();
        header.mode = Mode::Directory;
        header.flags = Flags::Compression;
        header.inline_flags = InlineFlags::ExtraAttr;
        let mut extra = InodeExtraAttr::new_zeroed();
        extra.extra_size = std::mem::size_of::<InodeExtraAttr>() as u16;
        extra.compression_algorithm = COMPRESS_ALGORITHM_LZ4;
        extra.log_cluster_size = 2;

        let make_inode = |header, extra: Option<InodeExtraAttr>| Inode {
            header,
            extra,
            inline_data: None,
            inline_dentry: None,
            i_addrs: vec![0u32; 869],
            nids: [0; 5],
            footer: InodeFooter::new_zeroed(),
            nid_pages: HashMap::new(),
            xattr: vec![],
            context: None,
            block_addrs: vec![],
        };

        // Directories inherit `Flags::Compression` on Linux, so they must not be treated as
        // compressed files or have their dnode address counts rounded down.
        let dir = make_inode(header, Some(extra));
        assert_eq!(dir.compression_params().unwrap(), None);
        assert_eq!(dir.addrs_per_inode(), 869);
        assert_eq!(dir.addrs_per_direct_block(), ADDR_BLOCK_NUM_ADDR);

        // Symlinks share the `0o100000` bit in `S_IFMT` (`0o120000`) and are never compressed.
        let mut symlink_hdr = header;
        symlink_hdr.mode = Mode::from_bits_retain(0o120000);
        assert_eq!(make_inode(symlink_hdr, Some(extra)).compression_params().unwrap(), None);

        header.mode = Mode::RegularFile;
        // Missing or truncated `InodeExtraAttr` must fail.
        assert!(make_inode(header, None).compression_params().is_err());
        let mut short_extra = extra;
        short_extra.extra_size = (std::mem::size_of::<InodeExtraAttr>() - 4) as u16;
        assert!(make_inode(header, Some(short_extra)).compression_params().is_err());

        for bad_log in [0u8, 1, 9, 32, 255] {
            let mut bad_extra = extra;
            bad_extra.log_cluster_size = bad_log;
            assert!(
                make_inode(header, Some(bad_extra)).compression_params().is_err(),
                "expected error for log_cluster_size={bad_log}"
            );
        }

        let mut inline_hdr = header;
        inline_hdr.inline_flags |= InlineFlags::Data;
        assert!(make_inode(inline_hdr, Some(extra)).compression_params().is_err());
        assert!(make_inode(inline_hdr, Some(extra)).compressed_data_extents().is_err());

        let mut huge_hdr = header;
        huge_hdr.size = u64::MAX;
        assert!(make_inode(huge_hdr, Some(extra)).compressed_data_extents().is_err());

        // `Compression | NoCompression` is mutually exclusive in Linux F2FS.
        let mut conflict_hdr = header;
        conflict_hdr.flags = Flags::Compression | Flags::NoCompression;
        assert!(make_inode(conflict_hdr, Some(extra)).compression_params().is_err());

        // `compressed_data_extents` rejects uncompressed inodes.
        assert!(dir.compressed_data_extents().is_err());
    }
}
