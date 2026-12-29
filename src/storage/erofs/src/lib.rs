// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! EROFS filesystem.

use bitflags::bitflags;
use crc::{CRC_32_ISCSI, Crc};
use linux_uapi::{S_IFBLK, S_IFCHR, S_IFDIR, S_IFIFO, S_IFLNK, S_IFMT, S_IFREG, S_IFSOCK};
use std::sync::Arc;
use thiserror::Error;
use zerocopy::byteorder::little_endian::U32 as LEU32;
use zerocopy::{FromBytes, IntoBytes};

pub mod readers;
use readers::{Reader, ReaderError, ReaderExt};

pub mod format;
pub mod mapper;
pub use erofs_zmap::{
    COMPACT_ENTRY_LOBITS, CompactEntry, CompactPack, CompactPackEntry, CompactPackLayout,
    ErofsZmapSpec, LClusterEntry, LClusterHead, LClusterType, ResolveError, ZmapError, ZmapLayout,
};
use erofs_zmap::{CompressedWindowHeader, RawWindowExtent, ResolvedExtentKind};
pub use mapper::VolumeMapper;

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FeatureCompat: u32 {
        /// If this feature is set, the checksum field in the superblock is valid and should be
        /// used to verify the superblock integrity.
        const SB_CHKSUM = 0x00000001;
    }
}

bitflags! {
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct FeatureIncompat: u32 {
        /// If this feature is set, compressed data is right-aligned and the beginning is padded
        /// with zeros, which the decompression logic needs to trim to find the real data. This is
        /// done to support a memory optimization when decompressing in linux.
        const ZERO_PADDING = 0x00000001;
    }
}

bitflags! {
    /// Flags for various compression behaviors, stored per-inode in the compression header when
    /// the CompressedFull or CompressedCompact data layout are used.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct CompressionAdvise: u16 {
        /// There are two possible entry table layouts when using the CompressedCompact data
        /// layout. This indicates that we should expect the even more compact one.
        const COMPACTED_2B = 0x0001;
    }
}

/// Errors that can occur while interacting with an EROFS image.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ErofsError {
    #[error("Unsupported feature incompat flags: 0x{:X}. Only 0x{:X} is supported", _0, _1)]
    UnsupportedFeatureIncompat(u32, u32),

    #[error("Parsing error: {}", _0)]
    Parse(#[from] ParsingError),
    #[error("Reader error: {}", _0)]
    ReadError(#[from] ReaderError),
}

#[cfg(target_os = "fuchsia")]
impl ErofsError {
    pub fn to_status(self) -> zx::Status {
        match self {
            Self::UnsupportedFeatureIncompat(_, _) => zx::Status::NOT_SUPPORTED,
            Self::Parse(_) => zx::Status::IO_DATA_INTEGRITY,
            Self::ReadError(_) => zx::Status::IO,
        }
    }
}

/// Errors that can occur during parsing of an EROFS image.
#[derive(Debug, Error, Clone, PartialEq)]
pub enum ParsingError {
    #[error("Invalid super block magic: 0x{:X}, should be 0x{:X}", _0, format::EROFS_MAGIC)]
    InvalidSuperBlockMagic(u32),
    #[error("Checksum mismatch: expected 0x{:X}, computed 0x{:X}", _0, _1)]
    ChecksumMismatch(u32, u32),
    #[error("Invalid block size bits: {}, must be between 9 and 12", _0)]
    InvalidBlockSizeBits(u8),

    #[error("Invalid inode data layout: 0x{:X}", _0)]
    InvalidInodeDataLayout(u16),
    #[error("Invalid inode mode: 0x{:04X}", _0)]
    InvalidInodeMode(u16),
    #[error("Expected compressed inode layout, found {:?}", _0)]
    UnexpectedInodeDataLayout(InodeDataLayout),
    #[error("Missing compression map header on compressed inode")]
    MissingCompressionHeader,
    #[error("Unexpected compression algorithm type: {}", _0)]
    UnexpectedCompressionAlgorithm(u8),
    #[error("Invalid directory entry")]
    InvalidDirectoryEntry,
    #[error("Invalid file type: {}", _0)]
    InvalidFileType(u8),
    #[error("Directory entry name was not valid utf8: {}", _0)]
    InvalidDirectoryEntryName(#[source] std::str::Utf8Error),
    #[error("Inline data layout missing inline data")]
    InlineDataLayoutMissingInlineData,

    #[error("Invalid root node")]
    InvalidRootNode,
    #[error("Node has an invalid U value for its data layout")]
    InvalidUValue,
    #[error("Invalid nid: {}", _0)]
    InvalidNid(u64),
    #[error("Integer overflow during calculation")]
    Overflow,
    #[error("Decompression failed: {}", _0)]
    DecompressionFailed(String),
    #[error("Zmap error: {}", _0)]
    Zmap(#[source] ZmapError),
    #[error("Missing shared xattr area but inode has shared xattrs")]
    MissingSharedXattrArea,
    #[error("Xattr entry extends past the end of the inline xattr region")]
    XattrEntryOutOfBounds,
    #[error("Invalid xattr namespace index: {}", _0)]
    InvalidXattrNamespace(u8),

    #[error("Invalid logical cluster type {}", _0)]
    InvalidLClusterType(u16),
    #[error("Expected HEAD logical cluster at lcn {}", _0)]
    ExpectedHeadLCluster(u64),
    #[error(
        "Logical cluster number {} out of bounds (total clusters: {})",
        cluster_index,
        total_lclusters
    )]
    LClusterOutOfBounds { cluster_index: u64, total_lclusters: u64 },
    #[error("Invalid NonHead delta0 {} at cluster index {}", delta0, cluster_index)]
    InvalidLClusterDelta { cluster_index: u64, delta0: u16 },
    #[error("Corrupted compact cluster index pack: {}", _0)]
    CorruptedCompactClusterPack(&'static str),
    #[error(
        "Compact cluster pack offset {}..{} out of bounds (pack size: {})",
        byte_offset,
        byte_offset + 4,
        pack_size
    )]
    CompactPackOutOfBounds { byte_offset: usize, pack_size: usize },
    #[error("Logical offset {} is before start of initial cluster {}", offset, cluster_start)]
    InvalidClusterOffset { offset: u64, cluster_start: u64 },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InodeDataUnion {
    DataBlkAddrPlain(u32),
    DataBlkAddrInline(u32),
    CompressedBlocks(u32),
    /// Encoded 32-bit Linux `new_encode_dev` device number for `S_IFCHR`/`S_IFBLK`, or `0` for
    /// `S_IFIFO`/`S_IFSOCK`.
    Rdev(u32),
}

impl InodeDataUnion {
    fn parse(data: [u8; 4], format: InodeFormat, mode: u16) -> Self {
        let raw = u32::from_le_bytes(data);
        match u32::from(mode) & S_IFMT {
            S_IFCHR | S_IFBLK => InodeDataUnion::Rdev(raw),
            S_IFIFO | S_IFSOCK => InodeDataUnion::Rdev(0),
            _ => match format.data_layout {
                InodeDataLayout::FlatPlain => InodeDataUnion::DataBlkAddrPlain(raw),
                // Technically this is only valid for inline data where the size is more than a
                // block.
                InodeDataLayout::FlatInline => InodeDataUnion::DataBlkAddrInline(raw),
                InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact => {
                    InodeDataUnion::CompressedBlocks(raw)
                }
            },
        }
    }
}

#[derive(Debug, Clone)]
pub struct NodeInner {
    inode_offset: u64,
    format: InodeFormat,
    mode: u16,
    size: u64,
    data_union: InodeDataUnion,
    ino: u32,
    nid: u64,
    link_count: u32,
    uid: u32,
    gid: u32,
    mtime_ns: u64,
    xattr_icount: u16,
    compression_header: Option<CompressionHeader>,
}

impl NodeInner {
    fn file_type_mode(&self) -> u32 {
        u32::from(self.mode) & S_IFMT
    }

    fn inode_offset(&self) -> u64 {
        self.inode_offset
    }

    /// Returns the data layout of this node.
    pub fn data_layout(&self) -> InodeDataLayout {
        self.format.data_layout
    }

    /// Interpret the u field as a block address. This is only a valid interpretation on FlatPlain,
    /// or on FlatInline if the size is larger than a block.
    fn blkaddr(&self, block_size: u64) -> Option<u64> {
        match self.data_union {
            InodeDataUnion::DataBlkAddrPlain(addr) => Some(addr.into()),
            InodeDataUnion::DataBlkAddrInline(addr) => {
                debug_assert!(self.size / block_size > 0);
                Some(addr.into())
            }
            InodeDataUnion::CompressedBlocks(_) | InodeDataUnion::Rdev(_) => None,
        }
    }

    /// Safely calculate the on-disk offset for a read in this nodes data. This doesn't check out
    /// of bounds errors.
    pub fn blkaddr_offset(&self, block_size: u64, offset: u64) -> Result<u64, ParsingError> {
        self.blkaddr(block_size)
            .ok_or(ParsingError::InvalidUValue)?
            .checked_mul(block_size)
            .ok_or(ParsingError::Overflow)?
            .checked_add(offset)
            .ok_or(ParsingError::Overflow)
    }

    fn metadata_size(&self) -> u64 {
        match self.format.version {
            InodeVersion::Compact => 32,
            InodeVersion::Extended => 64,
        }
    }

    fn inline_xattr_size(&self) -> u64 {
        if self.xattr_icount == 0 { 0 } else { ((self.xattr_icount as u64 - 1) * 4) + 12 }
    }

    /// Offset immediately following this node's metadata and inline xattrs.
    pub fn metadata_end_offset(&self) -> Result<u64, ParsingError> {
        self.inode_offset()
            .checked_add(self.metadata_size())
            .ok_or(ParsingError::Overflow)?
            .checked_add(self.inline_xattr_size())
            .ok_or(ParsingError::Overflow)
    }

    /// Offset of the compression MapHeader (8-byte aligned after metadata and inline xattrs).
    fn map_header_offset(&self) -> Result<u64, ParsingError> {
        let metadata_end = self.metadata_end_offset()?;
        Ok(metadata_end.next_multiple_of(8))
    }

    /// Offset of the start of the logical cluster index table.
    fn index_table_offset(&self) -> Result<u64, ParsingError> {
        let map_header_offset = self.map_header_offset()?;
        let header_size = match self.format.data_layout {
            InodeDataLayout::CompressedFull => format::LEGACY_MAP_HEADER_SIZE,
            InodeDataLayout::CompressedCompact => {
                std::mem::size_of::<format::CompressionMapHeader>() as u64
            }
            _ => return Err(ParsingError::UnexpectedInodeDataLayout(self.format.data_layout)),
        };
        if self.compression_header.is_none() {
            return Err(ParsingError::MissingCompressionHeader);
        }
        map_header_offset.checked_add(header_size).ok_or(ParsingError::Overflow)
    }

    /// Returns the compression header for this node, if one was parsed.
    pub fn compression_header(&self) -> Option<&CompressionHeader> {
        self.compression_header.as_ref()
    }

    /// Returns the position and layout of a compact logical cluster index entry.
    pub fn compact_entry_pos(
        &self,
        block_size: u64,
        cluster_index: u64,
    ) -> Result<CompactEntry, ParsingError> {
        if self.format.data_layout != InodeDataLayout::CompressedCompact {
            return Err(ParsingError::UnexpectedInodeDataLayout(self.format.data_layout));
        }
        let total_clusters = self.total_lclusters(block_size);
        let table_offset = self.index_table_offset()?;
        let header =
            self.compression_header.as_ref().ok_or(ParsingError::MissingCompressionHeader)?;
        let is_compact_2b = header.advise.contains(CompressionAdvise::COMPACTED_2B);
        Ok(erofs_zmap::compact_entry_pos(
            table_offset,
            is_compact_2b,
            total_clusters,
            cluster_index,
        )?)
    }

    /// Builds an [`ErofsZmapSpec`] describing this compressed node's zmap table within an EROFS
    /// image starting at `image_offset`.
    pub fn zmap_spec(
        &self,
        image_offset: u64,
        block_size: u64,
        zero_padding: bool,
    ) -> Result<ErofsZmapSpec, ParsingError> {
        let block_size_u32 = u32::try_from(block_size).map_err(|_| ParsingError::Overflow)?;
        if !erofs_zmap::is_valid_block_size(block_size_u32) {
            return Err(ZmapError::InvalidBlockSize(block_size_u32).into());
        }
        if self.size == 0 {
            return Err(ZmapError::InvalidSpec("file_size must be non-zero").into());
        }
        let layout = match self.format.data_layout {
            InodeDataLayout::CompressedFull => ZmapLayout::Full,
            InodeDataLayout::CompressedCompact => {
                let header = self
                    .compression_header
                    .as_ref()
                    .ok_or(ParsingError::MissingCompressionHeader)?;
                if header.advise.contains(CompressionAdvise::COMPACTED_2B) {
                    ZmapLayout::Compact2B
                } else {
                    ZmapLayout::Compact4B
                }
            }
            other => return Err(ParsingError::UnexpectedInodeDataLayout(other)),
        };
        let table_offset = self.index_table_offset()?;
        let table_end = self.index_end_offset(block_size)?;
        let zmap_offset = image_offset.checked_add(table_offset).ok_or(ParsingError::Overflow)?;
        let zmap_length =
            u32::try_from(table_end.checked_sub(table_offset).ok_or(ParsingError::Overflow)?)
                .map_err(|_| ParsingError::Overflow)?;
        zmap_offset.checked_add(u64::from(zmap_length)).ok_or(ParsingError::Overflow)?;
        Ok(ErofsZmapSpec {
            image_offset,
            zmap_offset,
            zmap_length,
            file_size: self.size,
            block_size: block_size_u32,
            layout,
            zero_padding,
        })
    }

    /// Offset immediately following the logical cluster index table. For files with inline data,
    /// this is where the inline data is stored.
    pub fn index_end_offset(&self, block_size: u64) -> Result<u64, ParsingError> {
        let max_lcn = self.total_lclusters(block_size);
        match self.format.data_layout {
            InodeDataLayout::CompressedFull => {
                let index_table_offset = self.index_table_offset()?;
                index_table_offset
                    .checked_add(max_lcn.checked_mul(8).ok_or(ParsingError::Overflow)?)
                    .ok_or(ParsingError::Overflow)
            }
            InodeDataLayout::CompressedCompact => {
                if max_lcn == 0 {
                    return self.index_table_offset();
                }
                let pos = self.compact_entry_pos(block_size, max_lcn - 1)?;
                pos.pack_offset_bytes.checked_add(pos.pack_size()).ok_or(ParsingError::Overflow)
            }
            _ => Err(ParsingError::UnexpectedInodeDataLayout(self.format.data_layout)),
        }
    }

    /// Returns the total number of logical clusters for this node.
    pub fn total_lclusters(&self, lcluster_size: u64) -> u64 {
        self.size.div_ceil(lcluster_size)
    }

    pub fn size(&self) -> u64 {
        self.size
    }
    pub fn ino(&self) -> u32 {
        self.ino
    }
    pub fn nid(&self) -> u64 {
        self.nid
    }
    pub fn link_count(&self) -> u32 {
        self.link_count
    }
    pub fn uid(&self) -> u32 {
        self.uid
    }
    pub fn gid(&self) -> u32 {
        self.gid
    }
    pub fn mtime_ns(&self) -> u64 {
        self.mtime_ns
    }
    pub fn mode(&self) -> u16 {
        self.mode
    }

    /// Returns the decoded 64-bit Linux `dev_t` device number for character and block device
    /// nodes, or `0` for FIFOs, sockets, and non-special nodes.
    ///
    /// EROFS stores `i_u` using Linux's 32-bit `new_encode_dev` format (12-bit major, 20-bit
    /// minor), whose bit layout already matches the lower 32 bits of 64-bit userspace `dev_t`
    /// (`makedev`).
    pub fn rdev(&self) -> u64 {
        match self.data_union {
            InodeDataUnion::Rdev(raw) => u64::from(raw),
            _ => 0,
        }
    }

    /// Returns the storage size in bytes taken up by this node on disk.
    pub fn storage_size(&self, block_size: u64) -> u64 {
        match self.data_union {
            InodeDataUnion::CompressedBlocks(blocks) => (blocks as u64) * block_size,
            InodeDataUnion::Rdev(_) => 0,
            _ => self.size,
        }
    }
}

/// A directory node in the EROFS image.
#[derive(Debug, Clone)]
pub struct DirectoryNode(NodeInner);

impl std::ops::Deref for DirectoryNode {
    type Target = NodeInner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// File type for a directory entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FileType {
    #[default]
    Unknown = 0,
    RegFile = 1,
    Dir = 2,
    ChrDev = 3,
    BlkDev = 4,
    Fifo = 5,
    Sock = 6,
    Symlink = 7,
}

impl TryFrom<u8> for FileType {
    type Error = ParsingError;

    fn try_from(value: u8) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(FileType::Unknown),
            1 => Ok(FileType::RegFile),
            2 => Ok(FileType::Dir),
            3 => Ok(FileType::ChrDev),
            4 => Ok(FileType::BlkDev),
            5 => Ok(FileType::Fifo),
            6 => Ok(FileType::Sock),
            7 => Ok(FileType::Symlink),
            _ => Err(ParsingError::InvalidFileType(value)),
        }
    }
}

/// A directory entry in the EROFS image.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DirectoryEntry {
    pub nid: u64,
    pub file_type: FileType,
    pub name: String,
}

/// Zero-copy view over a single directory block's dirent array and packed filenames.
struct DirBlock<'a> {
    data: &'a [u8],
    dirents: &'a [format::Dirent],
}

impl<'a> DirBlock<'a> {
    fn parse(data: &'a [u8]) -> Result<Self, ParsingError> {
        // `format::Dirent` derives `zerocopy::Unaligned` (alignment 1), so casting from `&[u8]`
        // cannot fail due to alignment.
        let (dirent0, _) = format::Dirent::ref_from_prefix(data)
            .map_err(|_| ParsingError::InvalidDirectoryEntry)?;
        let nameoff0 = dirent0.nameoff.get() as usize;
        if nameoff0 < format::DIRENT_SIZE
            || nameoff0 >= data.len()
            || nameoff0 % format::DIRENT_SIZE != 0
        {
            return Err(ParsingError::InvalidDirectoryEntry);
        }
        let entry_count = nameoff0 / format::DIRENT_SIZE;
        let dirents_raw = data
            .get(..entry_count * format::DIRENT_SIZE)
            .ok_or(ParsingError::InvalidDirectoryEntry)?;
        let dirents = <[format::Dirent]>::ref_from_bytes(dirents_raw)
            .map_err(|_| ParsingError::InvalidDirectoryEntry)?;
        Ok(Self { data, dirents })
    }

    fn entry_count(&self) -> usize {
        self.dirents.len()
    }

    fn dirent(&self, index: usize) -> &'a format::Dirent {
        &self.dirents[index]
    }

    fn entry_name_bytes(&self, index: usize) -> Result<&'a [u8], ParsingError> {
        let entry_count = self.dirents.len();
        let nameoff = self.dirents[index].nameoff.get() as usize;
        let min_nameoff = if index == 0 {
            entry_count * format::DIRENT_SIZE
        } else {
            (self.dirents[index - 1].nameoff.get() as usize).max(entry_count * format::DIRENT_SIZE)
        };
        if nameoff < min_nameoff {
            return Err(ParsingError::InvalidDirectoryEntry);
        }
        if index + 1 == entry_count {
            // The last entry's name ends at the end of the block or is null-terminated.
            let name_data = self.data.get(nameoff..).ok_or(ParsingError::InvalidDirectoryEntry)?;
            Ok(name_data.split(|&x| x == 0).next().unwrap())
        } else {
            let nameoff_next = self.dirents[index + 1].nameoff.get() as usize;
            self.data.get(nameoff..nameoff_next).ok_or(ParsingError::InvalidDirectoryEntry)
        }
    }

    fn entry(&self, index: usize) -> Result<DirectoryEntry, ParsingError> {
        let dirent = self.dirent(index);
        let name_bytes = self.entry_name_bytes(index)?;
        let name = std::str::from_utf8(name_bytes)
            .map_err(ParsingError::InvalidDirectoryEntryName)?
            .to_string();
        Ok(DirectoryEntry { nid: dirent.nid.get(), file_type: dirent.file_type.try_into()?, name })
    }
}

/// A regular file node (`S_IFREG`) in the EROFS image.
#[derive(Debug, Clone)]
pub struct FileNode(NodeInner);

impl std::ops::Deref for FileNode {
    type Target = NodeInner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A POSIX special file node (`S_IFIFO`, `S_IFCHR`, `S_IFBLK`, or `S_IFSOCK`) in the EROFS
/// image.
#[derive(Debug, Clone)]
pub struct SpecialNode(NodeInner);

impl std::ops::Deref for SpecialNode {
    type Target = NodeInner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A symbolic link node in the EROFS image.
#[derive(Debug, Clone)]
pub struct SymlinkNode(NodeInner);

impl std::ops::Deref for SymlinkNode {
    type Target = NodeInner;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// A node in the EROFS image.
#[derive(Debug, Clone)]
pub enum Node {
    Directory(DirectoryNode),
    File(FileNode),
    Symlink(SymlinkNode),
    Special(SpecialNode),
}

impl Node {
    /// Validates the inode's `S_IFMT` bits and wraps `inner` in the matching `Node` variant.
    ///
    /// Regular files (`S_IFREG`) map strictly to [`Node::File`], and POSIX special files
    /// (`S_IFIFO`, `S_IFCHR`, `S_IFBLK`, `S_IFSOCK`) map to [`Node::Special`]. Special nodes have
    /// their reported size forced to `0` and return before reading any compression header even
    /// when the on-disk layout is compressed.
    fn new(mut inner: NodeInner, reader: &dyn Reader) -> Result<Self, ErofsError> {
        let construct: fn(NodeInner) -> Node = match inner.file_type_mode() {
            S_IFDIR => |node| Node::Directory(DirectoryNode(node)),
            S_IFLNK => |node| Node::Symlink(SymlinkNode(node)),
            S_IFREG => |node| Node::File(FileNode(node)),
            S_IFIFO | S_IFCHR | S_IFBLK | S_IFSOCK => {
                inner.size = 0;
                return Ok(Node::Special(SpecialNode(inner)));
            }
            _ => return Err(ParsingError::InvalidInodeMode(inner.mode).into()),
        };
        if matches!(
            inner.format.data_layout,
            InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact
        ) {
            let map_header_offset = inner.map_header_offset()?;
            inner.compression_header = Some(CompressionHeader::read(reader, map_header_offset)?);
        }
        Ok(construct(inner))
    }

    fn parse_compact(
        nid: u64,
        inode_offset: u64,
        format: InodeFormat,
        inode: format::InodeCompact,
        build_time_ns: u64,
        reader: &dyn Reader,
    ) -> Result<Self, ErofsError> {
        let mode = inode.mode.get();
        let data_union = InodeDataUnion::parse(inode.i_u, format, mode);
        let inner = NodeInner {
            inode_offset,
            format,
            mode,
            size: inode.size.get().into(),
            data_union,
            ino: inode.ino.get(),
            nid,
            link_count: inode.link_count.get().into(),
            uid: inode.uid.get().into(),
            gid: inode.gid.get().into(),
            mtime_ns: build_time_ns,
            xattr_icount: inode.xattr_icount.get(),
            compression_header: None,
        };
        Self::new(inner, reader)
    }

    fn parse_extended(
        nid: u64,
        inode_offset: u64,
        format: InodeFormat,
        inode: format::InodeExtended,
        reader: &dyn Reader,
    ) -> Result<Self, ErofsError> {
        let mode = inode.mode.get();
        let data_union = InodeDataUnion::parse(inode.i_u, format, mode);
        let mtime_ns = inode
            .mtime
            .get()
            .checked_mul(1_000_000_000)
            .and_then(|t| t.checked_add(inode.mtime_ns.get().into()))
            .ok_or(ParsingError::Overflow)?;
        let inner = NodeInner {
            inode_offset,
            format,
            mode,
            size: inode.size.get(),
            data_union,
            ino: inode.ino.get(),
            nid,
            link_count: inode.link_count.get(),
            uid: inode.uid.get(),
            gid: inode.gid.get(),
            mtime_ns,
            xattr_icount: inode.xattr_icount.get(),
            compression_header: None,
        };
        Self::new(inner, reader)
    }

    fn from_nid(
        nid: u64,
        meta_addr: u64,
        build_time_ns: u64,
        reader: &dyn Reader,
    ) -> Result<Self, ErofsError> {
        let node_offset =
            nid.checked_mul(format::INODE_SLOT_SIZE).ok_or(ParsingError::InvalidNid(nid))?;
        let inode_offset =
            meta_addr.checked_add(node_offset).ok_or(ParsingError::InvalidNid(nid))?;
        // Read the first 2 bytes to determine the inode format.
        let mut head = [0u8; 2];
        reader.read(inode_offset, &mut head)?;
        let format = InodeFormat::parse(u16::from_le_bytes(head))?;
        let node = match format.version {
            InodeVersion::Compact => Self::parse_compact(
                nid,
                inode_offset,
                format,
                reader.read_object(inode_offset)?,
                build_time_ns,
                reader,
            )?,
            InodeVersion::Extended => Self::parse_extended(
                nid,
                inode_offset,
                format,
                reader.read_object(inode_offset)?,
                reader,
            )?,
        };
        Ok(node)
    }
}

impl std::ops::Deref for Node {
    type Target = NodeInner;
    fn deref(&self) -> &Self::Target {
        match self {
            Node::Directory(d) => d,
            Node::File(f) => f,
            Node::Symlink(s) => s,
            Node::Special(s) => s,
        }
    }
}

/// The filesystem implementation for an EROFS image.
pub struct ErofsFilesystem {
    reader: Arc<dyn Reader>,
    feature_incompat: FeatureIncompat,
    block_size: u64,
    meta_addr: u64,
    xattr_addr: u64,
    root_node: DirectoryNode,
    total_bytes: u64,
    total_inodes: u64,
    build_time_ns: u64,
}

impl ErofsFilesystem {
    /// Creates a new filesystem instance for an EROFS image from a reader.
    pub fn new(reader: Arc<dyn Reader>) -> Result<Self, ErofsError> {
        let (super_block, feature_incompat) = Self::parse_superblock(&reader)?;
        let block_size = 1u64 << super_block.block_size_bits;
        let meta_block_addr = super_block.meta_block_addr.get().into();
        let meta_addr = block_size.checked_mul(meta_block_addr).ok_or(ParsingError::Overflow)?;
        let total_inodes = super_block.inode_count.get();
        let build_time_ns = super_block
            .epoch
            .get()
            .checked_mul(1_000_000_000)
            .and_then(|t| t.checked_add(super_block.fixed_nsec.get().into()))
            .ok_or(ParsingError::Overflow)?;
        let total_bytes = (super_block.blocks.get() as u64) * block_size;
        let xattr_block_addr = super_block.xattr_block_addr.get().into();
        let xattr_addr = block_size.checked_mul(xattr_block_addr).ok_or(ParsingError::Overflow)?;
        let root_nid = super_block.root_nid.get().into();
        let root_node = match Node::from_nid(root_nid, meta_addr, build_time_ns, &reader)? {
            Node::Directory(node) => node,
            _ => return Err(ParsingError::InvalidRootNode.into()),
        };
        Ok(Self {
            reader,
            feature_incompat,
            block_size,
            meta_addr,
            xattr_addr,
            root_node,
            total_bytes,
            total_inodes,
            build_time_ns,
        })
    }

    /// Returns the feature incompat flags of the EROFS image.
    pub fn feature_incompat(&self) -> FeatureIncompat {
        self.feature_incompat
    }

    fn parse_superblock(
        reader: &dyn Reader,
    ) -> Result<(format::SuperBlock, FeatureIncompat), ErofsError> {
        let sb: format::SuperBlock = reader.read_object(format::SUPERBLOCK_OFFSET)?;
        if sb.magic.get() != format::EROFS_MAGIC {
            return Err(ParsingError::InvalidSuperBlockMagic(sb.magic.get()).into());
        }
        // The max block size that can be made by tooling is 4096 right now, and the specified
        // minimum is 512, so make sure we are in that window.
        if sb.block_size_bits < 9 || sb.block_size_bits > 12 {
            return Err(ParsingError::InvalidBlockSizeBits(sb.block_size_bits).into());
        }
        // TODO(https://fxbug.dev/479841115): Handle more feature_compat flags.
        let feature_compat = FeatureCompat::from_bits_truncate(sb.feature_compat.get());
        if feature_compat.contains(FeatureCompat::SB_CHKSUM) {
            Self::check_superblock_checksum(reader, &sb)?;
        }
        let incompat_raw = sb.feature_incompat.get();
        let incompat = FeatureIncompat::from_bits(incompat_raw).ok_or(
            ErofsError::UnsupportedFeatureIncompat(incompat_raw, FeatureIncompat::all().bits()),
        )?;
        Ok((sb, incompat))
    }

    fn check_superblock_checksum(
        reader: &dyn Reader,
        sb: &format::SuperBlock,
    ) -> Result<(), ErofsError> {
        let block_size = 1usize << sb.block_size_bits;
        let len = block_size - (format::SUPERBLOCK_OFFSET as usize) % block_size;
        let mut buf = vec![0u8; len];
        reader.read(format::SUPERBLOCK_OFFSET, &mut buf)?;

        // Zero out checksum field, which is at a well-known offset off the superblock offset.
        buf[4..8].copy_from_slice(&[0u8; 4]);

        let crc = Crc::<u32>::new(&CRC_32_ISCSI);
        let checksum = crc.checksum(&buf);
        // Undo final bitwise inversion applied by the crc crate, as suggested by the EROFS docs
        // (https://erofs.docs.kernel.org/en/latest/ondisk/core_ondisk.html#superblock-checksum)
        let checksum = !checksum;

        if checksum != sb.checksum.get() {
            Err(ParsingError::ChecksumMismatch(sb.checksum.get(), checksum).into())
        } else {
            Ok(())
        }
    }

    /// Returns the block size of the EROFS image.
    pub fn block_size(&self) -> u64 {
        self.block_size
    }

    /// Returns the node with the given nid.
    pub fn node(&self, nid: u64) -> Result<Node, ErofsError> {
        Node::from_nid(nid, self.meta_addr, self.build_time_ns, &self.reader)
    }

    /// Returns the root node of the EROFS image.
    pub fn root_node(&self) -> DirectoryNode {
        self.root_node.clone()
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn total_inodes(&self) -> u64 {
        self.total_inodes
    }

    /// Reads the data of the given file node into a buffer.
    pub fn read_file_range(
        &self,
        node: &FileNode,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, ErofsError> {
        self.read_node_range(&node.0, offset, buf)
    }

    /// Reads the target path of the given symlink node.
    pub fn read_symlink(&self, node: &SymlinkNode) -> Result<Vec<u8>, ErofsError> {
        let mut target = vec![0u8; node.size() as usize];
        let read_bytes = self.read_node_range(&node.0, 0, &mut target)?;
        target.truncate(read_bytes);
        Ok(target)
    }

    /// Read bytes from the node's data at an offset. The length of the read is determined by the
    /// length of the provided output buf. The data is written into that buf. Returns the number of
    /// bytes read.
    ///
    /// TODO(https://fxbug.dev/479841115): This is a traditional unix-y way of handling reads -
    /// potentially reading less data than asked for - but we should determine whether that fits
    /// our apis and tweak it if needed.
    fn read_node_range(
        &self,
        node: &NodeInner,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, ErofsError> {
        if offset >= node.size {
            return Ok(0);
        }
        let read_len = std::cmp::min(buf.len() as u64, node.size - offset) as usize;
        let buf = &mut buf[..read_len];
        let block_size = self.block_size();

        match node.format.data_layout {
            InodeDataLayout::FlatPlain => {
                let read_offset = node.blkaddr_offset(block_size, offset)?;
                self.reader.read(read_offset, buf)?;
                Ok(read_len)
            }
            InodeDataLayout::FlatInline => {
                // A node will _only_ have the flat inline layout if it has a tail that that fits
                // inline after the inode, so we can assume any tail data is there.
                let full_blocks_len = (node.size / block_size) * block_size;
                let mut bytes_read = 0;

                if offset < full_blocks_len {
                    // If there are no full blocks and the full file is in the tail section, this
                    // check will never be true, so this is a valid use of the u value.
                    let current_read_len =
                        std::cmp::min(read_len as u64, full_blocks_len - offset) as usize;
                    let read_offset = node.blkaddr_offset(block_size, offset)?;
                    self.reader.read(read_offset, &mut buf[..current_read_len])?;
                    bytes_read += current_read_len;
                }

                if bytes_read < read_len {
                    let remaining_len = read_len - bytes_read;
                    let current_offset = offset + bytes_read as u64;
                    let inline_data_offset = node.metadata_end_offset()?;
                    let tail_offset = current_offset - full_blocks_len;
                    let tail_read_offset = inline_data_offset
                        .checked_add(tail_offset)
                        .ok_or(ParsingError::Overflow)?;
                    self.reader.read(tail_read_offset, &mut buf[bytes_read..])?;
                    bytes_read += remaining_len;
                }

                Ok(bytes_read)
            }
            InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact => {
                self.read_compressed_range(node, offset, buf)
            }
        }
    }

    #[cfg(test)]
    fn read_lcluster_entry(
        &self,
        node: &NodeInner,
        cluster_index: u64,
    ) -> Result<LClusterEntry, ErofsError> {
        let spec = node.zmap_spec(
            0,
            self.block_size(),
            self.feature_incompat.contains(FeatureIncompat::ZERO_PADDING),
        )?;
        Ok(spec.read_lcluster_entry(ZmapReaderAdapter(self.reader.as_ref()), cluster_index)?)
    }

    /// Reads a range of bytes from a compressed file node, decompressing as needed. This method is
    /// intended to be called by read_node_range. Use that for general reading to handle all
    /// possible data layouts.
    fn read_compressed_range(
        &self,
        node: &NodeInner,
        offset: u64,
        buf: &mut [u8],
    ) -> Result<usize, ErofsError> {
        // Bound each resolve/decompress chunk so reads with >65,535 extents never hit the `u16`
        // wire header extent count limit and peak temporary buffering stays bounded.
        const MAX_COMPRESSED_READ_CHUNK_BYTES: usize = 1024 * 1024;

        // This value is checked and tweaked as needed by read_node_range.
        let read_len = buf.len();
        if read_len == 0 {
            return Ok(0);
        }
        let zero_padding = self.feature_incompat.contains(FeatureIncompat::ZERO_PADDING);
        let spec = node.zmap_spec(0, self.block_size(), zero_padding)?;

        let mut runs_bytes = Vec::new();
        let mut wire_extents = Vec::new();
        let mut scratch = Vec::new();
        let mut bytes_written = 0usize;

        while bytes_written < read_len {
            let chunk_len =
                std::cmp::min(read_len - bytes_written, MAX_COMPRESSED_READ_CHUNK_BYTES);
            let chunk_start =
                offset.checked_add(bytes_written as u64).ok_or(ParsingError::Overflow)?;
            let chunk_end =
                chunk_start.checked_add(chunk_len as u64).ok_or(ParsingError::Overflow)?;
            let resolved = spec.resolve_window(
                ZmapReaderAdapter(self.reader.as_ref()),
                chunk_start..chunk_end,
                u64::MAX,
            )?;
            if resolved.is_empty() {
                break;
            }

            runs_bytes.clear();
            wire_extents.clear();
            for ext in &resolved {
                match ext.kind {
                    ResolvedExtentKind::Sparse => {
                        wire_extents.push(RawWindowExtent::sparse(ext.logical_len));
                    }
                    ResolvedExtentKind::Plain { parent_offset } => {
                        let data_offset =
                            u32::try_from(runs_bytes.len()).map_err(|_| ParsingError::Overflow)?;
                        let start = runs_bytes.len();
                        runs_bytes.resize(start + ext.logical_len as usize, 0);
                        self.reader.read(parent_offset, &mut runs_bytes[start..])?;
                        wire_extents.push(RawWindowExtent::plain(ext.logical_len, data_offset));
                    }
                    ResolvedExtentKind::CompressedLz4 { parent_offset, stored_len } => {
                        let data_offset =
                            u32::try_from(runs_bytes.len()).map_err(|_| ParsingError::Overflow)?;
                        let start = runs_bytes.len();
                        runs_bytes.resize(start + stored_len as usize, 0);
                        self.reader.read(parent_offset, &mut runs_bytes[start..])?;
                        wire_extents.push(RawWindowExtent::compressed_lz4(
                            ext.logical_len,
                            data_offset,
                            stored_len,
                        ));
                    }
                }
            }

            let header = CompressedWindowHeader::new(
                1,
                u16::try_from(wire_extents.len()).map_err(|_| ParsingError::Overflow)?,
                zero_padding,
                resolved[0].logical_start,
            );
            erofs_zmap::decompress_window(
                &header,
                &wire_extents,
                &runs_bytes,
                chunk_start..chunk_end,
                node.size,
                &mut buf[bytes_written..bytes_written + chunk_len],
                &mut scratch,
            )
            .map_err(ParsingError::from)?;
            bytes_written += chunk_len;
        }

        Ok(bytes_written)
    }

    /// Returns an iterator over the entries in a directory. Entries are yielded in
    /// lexicographical order.
    ///
    /// TODO(https://fxbug.dev/479841115): It is possible for directories to omit their "." entries
    /// in erofs, and in that case there is a flag marking it and we are expected to synthesize it.
    /// Parse that flag and implement it.
    pub fn read_directory<'a>(&'a self, node: &'a DirectoryNode) -> DirectoryIterator<'a> {
        DirectoryIterator {
            fs: self,
            node,
            block_buf: [0u8; format::MAX_BLOCK_SIZE],
            block_bytes: 0,
            next_block: 0,
            entry_index: 0,
            done: false,
        }
    }

    /// Looks up a node by name in a directory.
    pub fn lookup(&self, dir: &DirectoryNode, name: &str) -> Result<Option<Node>, ErofsError> {
        let block_size = self.block_size();
        let total_blocks = dir.size().div_ceil(block_size);
        if total_blocks == 0 {
            return Ok(None);
        }

        let target = name.as_bytes();
        let mut block_buf = [0u8; format::MAX_BLOCK_SIZE];
        let block_slice = &mut block_buf[..block_size as usize];

        let mut low_block = 0u64;
        let mut high_block = total_blocks;
        while low_block < high_block {
            let mid_block = low_block + (high_block - low_block) / 2;
            let base_offset = mid_block * block_size;
            let bytes_read = self.read_node_range(&dir.0, base_offset, block_slice)?;
            if bytes_read < format::DIRENT_SIZE {
                return Err(ParsingError::InvalidDirectoryEntry.into());
            }
            let dir_block = DirBlock::parse(&block_slice[..bytes_read])?;
            let entry_count = dir_block.entry_count();

            let first_name = dir_block.entry_name_bytes(0)?;
            match target.cmp(first_name) {
                std::cmp::Ordering::Less => {
                    high_block = mid_block;
                    continue;
                }
                std::cmp::Ordering::Equal => {
                    return Ok(Some(self.node(dir_block.dirent(0).nid.get())?));
                }
                std::cmp::Ordering::Greater => {}
            }

            if entry_count == 1 {
                low_block = mid_block + 1;
                continue;
            }

            let last_idx = entry_count - 1;
            let last_name = dir_block.entry_name_bytes(last_idx)?;
            match target.cmp(last_name) {
                std::cmp::Ordering::Greater => {
                    low_block = mid_block + 1;
                    continue;
                }
                std::cmp::Ordering::Equal => {
                    return Ok(Some(self.node(dir_block.dirent(last_idx).nid.get())?));
                }
                std::cmp::Ordering::Less => {}
            }

            // `first_name < target < last_name`: binary search within `1..last_idx` of this block.
            let mut low = 1usize;
            let mut high = last_idx;
            while low < high {
                let mid = low + (high - low) / 2;
                let mid_name = dir_block.entry_name_bytes(mid)?;
                match target.cmp(mid_name) {
                    std::cmp::Ordering::Less => high = mid,
                    std::cmp::Ordering::Greater => low = mid + 1,
                    std::cmp::Ordering::Equal => {
                        return Ok(Some(self.node(dir_block.dirent(mid).nid.get())?));
                    }
                }
            }
            return Ok(None);
        }

        Ok(None)
    }

    /// Returns an iterator over the xattr entry headers for a node.
    pub fn iter_xattrs<'a>(&'a self, node: &NodeInner) -> Result<XattrIterator<'a>, ErofsError> {
        if node.xattr_icount == 0 {
            return Ok(XattrIterator {
                reader: self.reader.as_ref(),
                xattr_addr: self.xattr_addr,
                shared_ids: Vec::new(),
                inline_offset: 0,
                inline_end: 0,
            });
        }
        let xattr_metadata_size = node.inline_xattr_size();
        let xattr_metadata_start =
            node.inode_offset().checked_add(node.metadata_size()).ok_or(ParsingError::Overflow)?;

        // Read the inline xattr header to get the details on the extended attributes for this node
        let header: format::XattrInlineBodyHeader =
            self.reader.read_object(xattr_metadata_start)?;
        let shared_count = header.shared_count as usize;

        let shared_ids_size = shared_count as u64 * 4;
        let inline_entries_start = xattr_metadata_start + 12 + shared_ids_size;
        let inline_end = xattr_metadata_start + xattr_metadata_size;

        if inline_entries_start > inline_end {
            return Err(ParsingError::XattrEntryOutOfBounds.into());
        }

        let shared_ids = if shared_count > 0 {
            let mut ids = vec![LEU32::ZERO; shared_count];
            self.reader.read(xattr_metadata_start + 12, ids.as_mut_bytes())?;
            ids
        } else {
            Vec::new()
        };

        Ok(XattrIterator {
            reader: self.reader.as_ref(),
            xattr_addr: self.xattr_addr,
            shared_ids,
            inline_offset: inline_entries_start,
            inline_end,
        })
    }

    /// List all xattr names for a given node.
    pub fn list_xattrs(&self, node: &NodeInner) -> Result<Vec<Vec<u8>>, ErofsError> {
        let mut names = Vec::new();
        for entry in self.iter_xattrs(node)? {
            let entry = entry?;
            names.push(entry.read_name(self.reader.as_ref())?);
        }
        Ok(names)
    }

    /// Get the value of a specific xattr for a given node.
    pub fn get_xattr(&self, node: &NodeInner, name: &[u8]) -> Result<Option<Vec<u8>>, ErofsError> {
        for entry in self.iter_xattrs(node)? {
            let entry = entry?;
            if entry.matches_name(self.reader.as_ref(), name)? {
                return Ok(Some(entry.read_value(self.reader.as_ref())?));
            }
        }
        Ok(None)
    }
}

/// An iterator over entries in an EROFS directory, holding the current directory block and cursor.
pub struct DirectoryIterator<'a> {
    fs: &'a ErofsFilesystem,
    node: &'a DirectoryNode,
    block_buf: [u8; format::MAX_BLOCK_SIZE],
    block_bytes: usize,
    next_block: u64,
    entry_index: usize,
    done: bool,
}

impl std::fmt::Debug for DirectoryIterator<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DirectoryIterator")
            .field("nid", &self.node.nid())
            .field("block_bytes", &self.block_bytes)
            .field("next_block", &self.next_block)
            .field("entry_index", &self.entry_index)
            .field("done", &self.done)
            .finish()
    }
}

impl DirectoryIterator<'_> {
    fn nth_inner(&mut self, mut n: usize) -> Result<Option<DirectoryEntry>, ErofsError> {
        if self.done {
            return Ok(None);
        }

        let block_size = self.fs.block_size();
        let block_size_usize = block_size as usize;

        loop {
            if self.block_bytes == 0 {
                let base_offset =
                    self.next_block.checked_mul(block_size).ok_or(ParsingError::Overflow)?;
                self.next_block = self.next_block.checked_add(1).ok_or(ParsingError::Overflow)?;
                let bytes_read = self.fs.read_node_range(
                    &self.node.0,
                    base_offset,
                    &mut self.block_buf[..block_size_usize],
                )?;
                if bytes_read < format::DIRENT_SIZE {
                    // We must be done if there wasn't enough data left for another dirent.
                    self.done = true;
                    return Ok(None);
                }
                self.block_bytes = bytes_read;
                self.entry_index = 0;
            }

            let dir_block = DirBlock::parse(&self.block_buf[..self.block_bytes])?;
            let entry_count = dir_block.entry_count();
            let remaining = entry_count - self.entry_index;

            if n < remaining {
                self.entry_index += n;
                let entry = dir_block.entry(self.entry_index)?;
                self.entry_index += 1;
                if self.entry_index == entry_count {
                    self.block_bytes = 0;
                }
                return Ok(Some(entry));
            }

            n -= remaining;
            self.block_bytes = 0;
        }
    }
}

impl Iterator for DirectoryIterator<'_> {
    type Item = Result<DirectoryEntry, ErofsError>;

    fn next(&mut self) -> Option<Self::Item> {
        self.nth(0)
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        match self.nth_inner(n) {
            Ok(Some(entry)) => Some(Ok(entry)),
            Ok(None) => None,
            Err(e) => {
                self.done = true;
                Some(Err(e))
            }
        }
    }
}

impl std::iter::FusedIterator for DirectoryIterator<'_> {}

/// An iterator over xattr entry headers for an inode.
pub struct XattrIterator<'a> {
    reader: &'a dyn Reader,
    xattr_addr: u64,
    shared_ids: Vec<LEU32>,
    inline_offset: u64,
    inline_end: u64,
}

impl XattrIterator<'_> {
    fn next_inner(&mut self) -> Result<Option<XattrEntryHeader>, ErofsError> {
        if let Some(shared_id) = self.shared_ids.pop() {
            let shared_entry_offset = self.xattr_addr + (shared_id.get() as u64 * 4);
            if self.shared_ids.is_empty() {
                self.shared_ids = Vec::new();
            }
            return Ok(Some(XattrEntryHeader::parse(self.reader, shared_entry_offset)?));
        }

        if self.inline_offset < self.inline_end {
            if self.inline_offset + 4 > self.inline_end {
                return Err(ParsingError::XattrEntryOutOfBounds.into());
            }

            let header = XattrEntryHeader::parse(self.reader, self.inline_offset)?;
            let next_offset = self
                .inline_offset
                .checked_add(header.entry_aligned_size)
                .ok_or(ParsingError::Overflow)?;
            if next_offset > self.inline_end {
                return Err(ParsingError::XattrEntryOutOfBounds.into());
            }
            self.inline_offset = next_offset;
            Ok(Some(header))
        } else {
            Ok(None)
        }
    }
}

impl Iterator for XattrIterator<'_> {
    type Item = Result<XattrEntryHeader, ErofsError>;

    fn next(&mut self) -> Option<Self::Item> {
        match self.next_inner() {
            // Throw out the rest of the values if we encounter an error parsing the extended
            // attributes. Since most of the errors are related to overflows and math issues, there
            // is no safe way to recover for future attributes as the locations on disk are all
            // relative to each other.
            Err(e) => {
                self.shared_ids = Vec::new();
                self.inline_offset = self.inline_end;
                Some(Err(e))
            }
            Ok(None) => None,
            Ok(Some(x)) => Some(Ok(x)),
        }
    }
}

/// A parsed representation of an EROFS xattr entry record header.
#[derive(Debug, Clone, Copy)]
pub struct XattrEntryHeader {
    pub offset: u64,
    pub prefix: &'static [u8],
    pub name_index: u8,
    pub name_len: usize,
    pub value_size: usize,
    pub entry_aligned_size: u64,
}

impl XattrEntryHeader {
    /// Read and validate an xattr entry record header from the reader.
    pub fn parse(reader: &dyn Reader, offset: u64) -> Result<Self, ErofsError> {
        let entry: format::XattrEntry = reader.read_object(offset)?;
        let prefix = Self::get_xattr_prefix(entry.name_index)?;
        let name_len = entry.name_len as usize;
        let value_size = entry.value_size.get() as usize;

        let entry_aligned_size = 4usize
            .checked_add(name_len)
            .and_then(|s| s.checked_add(value_size))
            .and_then(|s| s.checked_next_multiple_of(4))
            .ok_or(ParsingError::Overflow)? as u64;

        Ok(Self {
            offset,
            prefix,
            name_index: entry.name_index,
            name_len,
            value_size,
            entry_aligned_size,
        })
    }

    /// Check if this xattr entry matches the given full attribute name (prefix + suffix).
    pub fn matches_name(&self, reader: &dyn Reader, name: &[u8]) -> Result<bool, ReaderError> {
        let Some(suffix) = name.strip_prefix(self.prefix) else {
            return Ok(false);
        };
        if suffix.len() != self.name_len {
            return Ok(false);
        }
        if self.name_len == 0 {
            // Implies suffix.len() is also zero because of the previous check.
            return Ok(true);
        }
        let mut buf = vec![0u8; self.name_len];
        reader.read(self.offset + 4, &mut buf)?;
        Ok(buf == suffix)
    }

    /// Read the name of this xattr entry (prefix + suffix).
    pub fn read_name(&self, reader: &dyn Reader) -> Result<Vec<u8>, ReaderError> {
        let mut name_bytes = Vec::with_capacity(self.prefix.len() + self.name_len);
        name_bytes.extend_from_slice(self.prefix);
        if self.name_len > 0 {
            name_bytes.resize(self.prefix.len() + self.name_len, 0);
            reader.read(self.offset + 4, &mut name_bytes[self.prefix.len()..])?;
        }
        Ok(name_bytes)
    }

    /// Read the value payload for this entry.
    pub fn read_value(&self, reader: &dyn Reader) -> Result<Vec<u8>, ReaderError> {
        let mut value_bytes = vec![0u8; self.value_size];
        reader.read(self.offset + 4 + self.name_len as u64, &mut value_bytes)?;
        Ok(value_bytes)
    }

    /// Read both key name and value payload for this entry.
    pub fn read_payload(&self, reader: &dyn Reader) -> Result<(Vec<u8>, Vec<u8>), ReaderError> {
        let name = self.read_name(reader)?;
        let value = self.read_value(reader)?;
        Ok((name, value))
    }

    fn get_xattr_prefix(index: u8) -> Result<&'static [u8], ParsingError> {
        match index {
            1 => Ok(b"user."),
            2 => Ok(b"system.posix_acl_access"),
            3 => Ok(b"system.posix_acl_default"),
            4 => Ok(b"trusted."),
            6 => Ok(b"security."),
            _ => Err(ParsingError::InvalidXattrNamespace(index)),
        }
    }
}

/// The version of the on-disk format of the inode. Can be either 32-byte compact or 64-byte
/// extended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InodeVersion {
    Compact,
    Extended,
}

/// The layout of the data portion of the inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InodeDataLayout {
    /// The data union is interpreted as a block address. The data for this inode is stored in
    /// consecutive blocks starting from that block address.
    FlatPlain,
    /// Compressed inode with non-compact indexes. This is a legacy metadata layout, by default
    /// erofs images use CompressedCompact for compressed nodes.
    CompressedFull,
    /// The data union is interpreted as a block address. The data for this inode is stored in
    /// consecutive blocks starting from that block address, except for the tail of the data which
    /// is stored immediately following this metadata. If the whole tail is inlined, the data union
    /// is unused and doesn't matter. For this to be used, the data _must_ have a tail section that
    /// fits within the current metadata block.
    FlatInline,
    /// Compressed inode with compact indexes.
    CompressedCompact,
}

/// The format of the inode, containing the version and data layout.
#[derive(Debug, Clone, Copy)]
pub struct InodeFormat {
    pub version: InodeVersion,
    pub data_layout: InodeDataLayout,
}

impl InodeFormat {
    /// Parse the inode format from the given format value.
    pub fn parse(format: u16) -> Result<Self, ParsingError> {
        let version =
            if format & 0x1 == 0 { InodeVersion::Compact } else { InodeVersion::Extended };
        let data_layout_raw = (format >> 1) & 0x7;
        let data_layout = match data_layout_raw {
            0 => InodeDataLayout::FlatPlain,
            1 => InodeDataLayout::CompressedFull,
            2 => InodeDataLayout::FlatInline,
            3 => InodeDataLayout::CompressedCompact,
            _ => return Err(ParsingError::InvalidInodeDataLayout(data_layout_raw)),
        };
        Ok(Self { version, data_layout })
    }
}

struct ZmapReaderAdapter<'a>(&'a dyn Reader);

impl erofs_zmap::ZmapReader for ZmapReaderAdapter<'_> {
    type Error = ReaderError;

    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Self::Error> {
        self.0.read(offset, buf)
    }
}

impl From<ZmapError> for ParsingError {
    fn from(err: ZmapError) -> Self {
        match err {
            ZmapError::InvalidLClusterType(v) => Self::InvalidLClusterType(v),
            ZmapError::ExpectedHeadLCluster(lcn) => Self::ExpectedHeadLCluster(lcn),
            ZmapError::LClusterOutOfBounds { cluster_index, total_lclusters } => {
                Self::LClusterOutOfBounds { cluster_index, total_lclusters }
            }
            ZmapError::InvalidLClusterDelta { cluster_index, delta0 } => {
                Self::InvalidLClusterDelta { cluster_index, delta0 }
            }
            ZmapError::CorruptedCompactClusterPack(msg) => Self::CorruptedCompactClusterPack(msg),
            ZmapError::CompactPackOutOfBounds { byte_offset, pack_size } => {
                Self::CompactPackOutOfBounds { byte_offset, pack_size }
            }
            ZmapError::InvalidClusterOffset { offset, cluster_start } => {
                Self::InvalidClusterOffset { offset, cluster_start }
            }
            ZmapError::Overflow => Self::Overflow,
            ZmapError::DecompressionFailed(e) => Self::DecompressionFailed(e.to_string()),
            other => Self::Zmap(other),
        }
    }
}

impl From<ResolveError<ReaderError>> for ErofsError {
    fn from(err: ResolveError<ReaderError>) -> Self {
        match err {
            ResolveError::Zmap(e) => Self::Parse(e.into()),
            ResolveError::Read(e) => Self::ReadError(e),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionHeader {
    pub advise: CompressionAdvise,
}

impl CompressionHeader {
    pub fn read(reader: &dyn Reader, offset: u64) -> Result<Self, ErofsError> {
        let raw: format::CompressionMapHeader = reader.read_object(offset)?;
        if raw.algorithm_type != 0 {
            return Err(ParsingError::UnexpectedCompressionAlgorithm(raw.algorithm_type).into());
        }
        let advise = CompressionAdvise::from_bits_truncate(raw.advisory_flags.get());
        Ok(Self { advise })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::readers::VecReader;
    use std::fs;
    use test_case::test_case;
    use zerocopy::byteorder::little_endian::{U16 as LEU16, U32 as LEU32, U64 as LEU64};

    #[test]
    fn test_lcluster_type_and_parsing() {
        assert_eq!(LClusterType::try_from(0).unwrap(), LClusterType::Plain);
        assert_eq!(LClusterType::try_from(1).unwrap(), LClusterType::Head1);
        assert_eq!(LClusterType::try_from(2).unwrap(), LClusterType::NonHead);
        assert_eq!(LClusterType::try_from(3).unwrap(), LClusterType::Head2);
        assert!(LClusterType::Head1.is_head());
        assert!(LClusterType::Plain.is_head());
        assert!(!LClusterType::NonHead.is_head());

        // Parse Head entry
        let raw_head = format::LClusterIndex {
            advisory_flags: LEU16::new(1),
            extent_start_offset: LEU16::new(128),
            data_union: 0x1000u32.to_le_bytes(),
        };
        let reader = VecReader::new(raw_head.as_bytes().to_vec());
        let parsed_head = LClusterEntry::read_full_entry(&reader, 0).unwrap();
        assert_eq!(
            parsed_head,
            LClusterEntry::Head(LClusterHead {
                cluster_type: LClusterType::Head1,
                block_addr: 0x1000,
                extent_start_offset: 128,
            })
        );

        // Parse NonHead entry
        let raw_nonhead = format::LClusterIndex {
            advisory_flags: LEU16::new(2),
            extent_start_offset: LEU16::new(0),
            data_union: [4, 0, 0, 0],
        };
        let reader_nonhead = VecReader::new(raw_nonhead.as_bytes().to_vec());
        let parsed_nonhead = LClusterEntry::read_full_entry(&reader_nonhead, 0).unwrap();
        assert_eq!(parsed_nonhead, LClusterEntry::NonHead { delta0: 4 });
    }

    #[test]
    fn test_compact_entry_pos_and_index_end_offset() {
        let block_size = 4096u64;
        let num_lclusters = 10u64;
        let node = NodeInner {
            inode_offset: 4096,
            format: InodeFormat {
                version: InodeVersion::Compact,
                data_layout: InodeDataLayout::CompressedCompact,
            },
            mode: 0o100644,
            size: num_lclusters * block_size,
            data_union: InodeDataUnion::CompressedBlocks(0),
            ino: 1,
            nid: 1,
            link_count: 1,
            uid: 0,
            gid: 0,
            mtime_ns: 0,
            xattr_icount: 0,
            compression_header: Some(CompressionHeader { advise: CompressionAdvise::empty() }),
        };

        // map_header_offset = (4096 + 32).next_multiple_of(8) = 4128
        assert_eq!(node.map_header_offset().unwrap(), 4128);
        // index_table_offset = 4128 + 8 = 4136
        assert_eq!(node.index_table_offset().unwrap(), 4136);

        // Test compact_entry_pos for 4B entries (8-byte packs)
        let pos0 = node.compact_entry_pos(block_size, 0).unwrap();
        assert_eq!(pos0.pack_offset_bytes, 4136);
        assert_eq!(pos0.layout, CompactPackLayout::Pack4B);
        assert_eq!(pos0.pack_size(), 8);
        assert_eq!(pos0.entry_index, 0);
        assert_eq!(pos0.encode_bits(), 16);
        assert_eq!(pos0.entry_count(), 2);

        let pos1 = node.compact_entry_pos(block_size, 1).unwrap();
        assert_eq!(pos1.pack_offset_bytes, 4136);
        assert_eq!(pos1.layout, CompactPackLayout::Pack4B);
        assert_eq!(pos1.entry_index, 1);

        let pos2 = node.compact_entry_pos(block_size, 2).unwrap();
        assert_eq!(pos2.pack_offset_bytes, 4144);
        assert_eq!(pos2.layout, CompactPackLayout::Pack4B);
        assert_eq!(pos2.entry_index, 0);

        // Out of bounds lcn
        assert_eq!(
            node.compact_entry_pos(block_size, num_lclusters),
            Err(ParsingError::LClusterOutOfBounds { cluster_index: 10, total_lclusters: 10 })
        );

        // Missing compression header
        let mut no_header_node = node.clone();
        no_header_node.compression_header = None;
        assert_eq!(
            no_header_node.compact_entry_pos(block_size, 0),
            Err(ParsingError::MissingCompressionHeader)
        );

        // Unexpected layout (FlatPlain)
        let mut plain_node = node.clone();
        plain_node.format.data_layout = InodeDataLayout::FlatPlain;
        assert_eq!(
            plain_node.compact_entry_pos(block_size, 0),
            Err(ParsingError::UnexpectedInodeDataLayout(InodeDataLayout::FlatPlain))
        );
        assert_eq!(
            plain_node.index_end_offset(block_size),
            Err(ParsingError::UnexpectedInodeDataLayout(InodeDataLayout::FlatPlain))
        );

        // index_end_offset for 10 clusters (last cluster 9 is in pack 4168..4176)
        assert_eq!(node.index_end_offset(block_size).unwrap(), 4176);

        // `zmap_spec` must reject `image_offset` values where `zmap_offset + zmap_length` wraps
        // past `u64::MAX`, while accepting the exact `zmap_offset + zmap_length == u64::MAX`
        // boundary.
        assert_eq!(node.zmap_spec(u64::MAX - 4175, block_size, true), Err(ParsingError::Overflow));
        let boundary_spec = node.zmap_spec(u64::MAX - 4176, block_size, true).unwrap();
        assert_eq!(boundary_spec.zmap_offset, u64::MAX - 40);
        assert_eq!(boundary_spec.zmap_length, 40);

        // Empty file with CompressedCompact layout
        let mut empty_compact_node = node.clone();
        empty_compact_node.size = 0;
        assert_eq!(empty_compact_node.index_end_offset(block_size).unwrap(), 4136);

        // CompressedFull layout
        let mut full_node = node.clone();
        full_node.format.data_layout = InodeDataLayout::CompressedFull;
        // index_table_offset = 4128 + 16 = 4144
        assert_eq!(full_node.index_table_offset().unwrap(), 4144);
        // index_end_offset = 4144 + 10 * 8 = 4224
        assert_eq!(full_node.index_end_offset(block_size).unwrap(), 4224);
    }

    #[test]
    fn test_unexpected_compression_algorithm() {
        let raw = format::CompressionMapHeader {
            reserved_1: [0; 2],
            inline_data_size: LEU16::new(0),
            advisory_flags: LEU16::new(0),
            algorithm_type: 2, // Non-zero (e.g. LZMA)
            lcluster_bits: 0,
        };
        let reader = VecReader::new(raw.as_bytes().to_vec());
        let result = CompressionHeader::read(&reader, 0);
        assert_eq!(result, Err(ErofsError::Parse(ParsingError::UnexpectedCompressionAlgorithm(2))));
    }

    #[test]
    fn test_compact_entry_decode() {
        // Pack buffer with 2 entries of 16 bits each (4 bytes total + 4 bytes base_pblk)
        // Entry 0: lo = 128 (0x0080), type = Head1 (1) -> raw = (1 << 12) | 128 = 0x1080
        // Entry 1: lo = 3, type = NonHead (2) -> raw = (2 << 12) | 3 = 0x2003
        // base_pblk: 0x00000020
        let entry1_raw = (2u16 << 12) | 3;
        let mut pack_buf = [0u8; 8];
        pack_buf[0..2].copy_from_slice(&0x1080u16.to_le_bytes());
        pack_buf[2..4].copy_from_slice(&entry1_raw.to_le_bytes());
        pack_buf[4..8].copy_from_slice(&0x00000020u32.to_le_bytes());

        let pack = CompactPack::from_bytes(CompactPackLayout::Pack4B, &pack_buf).unwrap();
        assert_eq!(pack.base_pblk().unwrap(), 0x20);

        let entry0 = pack.entry(0).unwrap();
        assert_eq!(entry0.extent_start_offset(), 128);
        assert_eq!(entry0.cluster_type(), LClusterType::Head1);

        let entry1 = pack.entry(1).unwrap();
        assert_eq!(entry1.cluster_type(), LClusterType::NonHead);
        assert_eq!(entry1.delta0(), 3);
    }

    fn create_synthetic_sparse_filesystem() -> (ErofsFilesystem, FileNode) {
        let block_size = 4096usize;
        let num_blocks = 8;
        let mut image = vec![0u8; num_blocks * block_size];

        // 1. Superblock at offset 1024
        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(2),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(num_blocks as u32),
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
        image[format::SUPERBLOCK_OFFSET as usize
            ..format::SUPERBLOCK_OFFSET as usize + std::mem::size_of::<format::SuperBlock>()]
            .copy_from_slice(sb.as_bytes());

        // 2. Root directory inode at nid 0 (offset 4096)
        let root_inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(2),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(1),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4096..4096 + 32].copy_from_slice(root_inode.as_bytes());

        // 3. Compressed file inode at nid 1 (offset 4128)
        let file_size = 16384u32; // 4 clusters of 4096
        let file_inode = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::CompressedFull as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(file_size),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(2),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4128..4128 + 32].copy_from_slice(file_inode.as_bytes());

        // 4. CompressionMapHeader at map_header_offset = 4160
        let map_header = format::CompressionMapHeader {
            reserved_1: [0; 2],
            inline_data_size: LEU16::new(0),
            advisory_flags: LEU16::new(0),
            algorithm_type: 0,
            lcluster_bits: 0,
        };
        image[4160..4160 + 8].copy_from_slice(map_header.as_bytes());

        // 5. LClusterIndex table at index_table_offset = 4160 + 16 = 4176
        // Cluster 0 (0..4096): Plain data pointing to Block 4
        let cluster0 = format::LClusterIndex {
            advisory_flags: LEU16::new(0),
            extent_start_offset: LEU16::new(0),
            data_union: 4u32.to_le_bytes(),
        };
        // Cluster 1 (4096..8192): Sparse hole (blkaddr = 0)
        let cluster1 = format::LClusterIndex {
            advisory_flags: LEU16::new(0),
            extent_start_offset: LEU16::new(0),
            data_union: 0u32.to_le_bytes(),
        };
        // Cluster 2 (8192..12288): Sparse hole (blkaddr = 0)
        let cluster2 = format::LClusterIndex {
            advisory_flags: LEU16::new(0),
            extent_start_offset: LEU16::new(0),
            data_union: 0u32.to_le_bytes(),
        };
        // Cluster 3 (12288..16384): Plain data pointing to Block 5
        let cluster3 = format::LClusterIndex {
            advisory_flags: LEU16::new(0),
            extent_start_offset: LEU16::new(0),
            data_union: 5u32.to_le_bytes(),
        };
        image[4176..4176 + 8].copy_from_slice(cluster0.as_bytes());
        image[4184..4184 + 8].copy_from_slice(cluster1.as_bytes());
        image[4192..4192 + 8].copy_from_slice(cluster2.as_bytes());
        image[4200..4200 + 8].copy_from_slice(cluster3.as_bytes());

        // 6. Data in Block 4 (offset 16384) and Block 5 (offset 20480)
        image[16384..16384 + 4096].fill(0xAA);
        image[20480..20480 + 4096].fill(0xBB);

        let reader = Arc::new(VecReader::new(image));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse synthetic fs");
        let node = fs.node(1).expect("failed to get node 1");
        let Node::File(file_node) = node else { panic!("expected file node") };

        (fs, file_node)
    }

    #[test]
    fn test_synthetic_sparse_extents() {
        let (fs, file_node) = create_synthetic_sparse_filesystem();
        let spec = file_node
            .0
            .zmap_spec(
                0,
                fs.block_size(),
                fs.feature_incompat.contains(FeatureIncompat::ZERO_PADDING),
            )
            .unwrap();
        let extent_at = |offset| {
            spec.extent_at(ZmapReaderAdapter(fs.reader.as_ref()), offset, u64::MAX).unwrap()
        };

        // Cluster 0: Block extent (0..4096)
        let extent0 = extent_at(0);
        assert_eq!(extent0.logical_start, 0);
        assert_eq!(extent0.logical_len, 4096);
        assert_eq!(extent0.kind, ResolvedExtentKind::Plain { parent_offset: 4 * 4096 });

        // Cluster 1: Sparse extent (4096..8192)
        let extent1 = extent_at(4096);
        assert_eq!(extent1.logical_start, 4096);
        assert_eq!(extent1.logical_len, 4096);
        assert_eq!(extent1.kind, ResolvedExtentKind::Sparse);

        // Inside Cluster 1: Sparse extent at offset 5000
        let extent_mid = extent_at(5000);
        assert_eq!(extent_mid.logical_start, 4096);
        assert_eq!(extent_mid.logical_len, 4096);
        assert_eq!(extent_mid.kind, ResolvedExtentKind::Sparse);

        // Cluster 2: Sparse extent (8192..12288)
        let extent2 = extent_at(8192);
        assert_eq!(extent2.logical_start, 8192);
        assert_eq!(extent2.logical_len, 4096);
        assert_eq!(extent2.kind, ResolvedExtentKind::Sparse);

        // Cluster 3: Block extent (12288..16384)
        let extent3 = extent_at(12288);
        assert_eq!(extent3.logical_start, 12288);
        assert_eq!(extent3.logical_len, 4096);
        assert_eq!(extent3.kind, ResolvedExtentKind::Plain { parent_offset: 5 * 4096 });
    }

    #[test]
    fn test_synthetic_sparse_reads() {
        let (fs, file_node) = create_synthetic_sparse_filesystem();

        // 1. Full read across all extents (Plain -> Sparse -> Sparse -> Plain)
        let mut full_buf = vec![0u8; 16384];
        let bytes_read = fs.read_file_range(&file_node, 0, &mut full_buf).unwrap();
        assert_eq!(bytes_read, 16384);
        assert_eq!(&full_buf[0..4096], &[0xAA; 4096]);
        assert_eq!(&full_buf[4096..12288], &[0x00; 8192]);
        assert_eq!(&full_buf[12288..16384], &[0xBB; 4096]);

        // 2. Read entirely within a sparse extent
        let mut sparse_buf = vec![0xFFu8; 2000];
        let bytes_read = fs.read_file_range(&file_node, 5000, &mut sparse_buf).unwrap();
        assert_eq!(bytes_read, 2000);
        assert_eq!(&sparse_buf, &[0x00; 2000]);

        // 3. Read spanning Plain -> Sparse boundary
        let mut span_start_buf = vec![0xFFu8; 200];
        let bytes_read = fs.read_file_range(&file_node, 4000, &mut span_start_buf).unwrap();
        assert_eq!(bytes_read, 200);
        assert_eq!(&span_start_buf[..96], &[0xAA; 96]); // 4000..4096
        assert_eq!(&span_start_buf[96..], &[0x00; 104]); // 4096..4200

        // 4. Read spanning Sparse -> Plain boundary
        let mut span_end_buf = vec![0xFFu8; 200];
        let bytes_read = fs.read_file_range(&file_node, 12200, &mut span_end_buf).unwrap();
        assert_eq!(bytes_read, 200);
        assert_eq!(&span_end_buf[..88], &[0x00; 88]); // 12200..12288
        assert_eq!(&span_end_buf[88..], &[0xBB; 112]); // 12288..12400

        // 5. Read spanning multiple sparse clusters (Plain -> Sparse 1 -> Sparse 2 -> Plain)
        let mut multi_sparse_buf = vec![0xFFu8; 9000];
        let bytes_read = fs.read_file_range(&file_node, 4000, &mut multi_sparse_buf).unwrap();
        assert_eq!(bytes_read, 9000);
        assert_eq!(&multi_sparse_buf[..96], &[0xAA; 96]); // 4000..4096
        assert_eq!(&multi_sparse_buf[96..8288], &[0x00; 8192]); // 4096..12288
        assert_eq!(&multi_sparse_buf[8288..9000], &[0xBB; 712]); // 12288..13000

        // 6. Empty buffer read at offset 0 enters `read_compressed_range` and returns Ok(0).
        assert_eq!(fs.read_file_range(&file_node, 0, &mut []).unwrap(), 0);
    }

    /// Encodes a valid raw LZ4 block that decompresses to `len` bytes (`len >= 28`):
    /// `out[i] = pat[i % 8]` for `0 <= i < len - 5`, followed by `tail[0..5]`.
    fn encode_synthetic_lz4_block(pat: [u8; 8], tail: [u8; 5], len: usize) -> (Vec<u8>, Vec<u8>) {
        assert!(len >= 28);
        let match_len = len - 8 - 5;
        let match_extra = match_len - 4;
        assert!(match_extra >= 15);
        let mut compressed = Vec::new();
        // Token: 8 literals, 15+ match length.
        compressed.push((8u8 << 4) | 15u8);
        compressed.extend_from_slice(&pat);
        // Match offset = 8 bytes back.
        compressed.extend_from_slice(&8u16.to_le_bytes());
        let mut rem = match_extra - 15;
        while rem >= 255 {
            compressed.push(255);
            rem -= 255;
        }
        compressed.push(rem as u8);
        // Final sequence: 5 trailing literals, no match.
        compressed.push(5u8 << 4);
        compressed.extend_from_slice(&tail);

        let mut expected = Vec::with_capacity(len);
        for i in 0..(len - 5) {
            expected.push(pat[i % 8]);
        }
        expected.extend_from_slice(&tail);
        (compressed, expected)
    }

    fn build_synthetic_compressed_image(
        num_blocks: usize,
        file_size: u32,
        feature_incompat: FeatureIncompat,
    ) -> Vec<u8> {
        let block_size = 4096usize;
        let mut image = vec![0u8; num_blocks * block_size];

        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(2),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(num_blocks as u32),
            meta_block_addr: LEU32::new(1),
            xattr_block_addr: LEU32::new(0),
            uuid: [0; 16],
            volume_name: [0; 16],
            feature_incompat: LEU32::new(feature_incompat.bits()),
            available_compr_algs: LEU16::new(0),
            extra_devices: LEU32::new(0),
            dirblkbits: 0,
            reserved: [0; 37],
        };
        image[format::SUPERBLOCK_OFFSET as usize
            ..format::SUPERBLOCK_OFFSET as usize + std::mem::size_of::<format::SuperBlock>()]
            .copy_from_slice(sb.as_bytes());

        let root_inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(2),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(1),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4096..4096 + 32].copy_from_slice(root_inode.as_bytes());

        let file_inode = format::InodeCompact {
            format: LEU16::new((InodeDataLayout::CompressedFull as u16) << 1),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o100644),
            link_count: LEU16::new(1),
            size: LEU32::new(file_size),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(2),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        image[4128..4128 + 32].copy_from_slice(file_inode.as_bytes());

        let map_header = format::CompressionMapHeader {
            reserved_1: [0; 2],
            inline_data_size: LEU16::new(0),
            advisory_flags: LEU16::new(0),
            algorithm_type: 0,
            lcluster_bits: 0,
        };
        image[4160..4160 + 8].copy_from_slice(map_header.as_bytes());
        image
    }

    #[test]
    fn test_read_compressed_range_multi_chunk_straddling_1mib() {
        // Build a synthetic >1 MiB compressed file (260 clusters = 1,064,960 bytes) with:
        //   lcn 0:         Plain (block 10, position-sensitive pattern)
        //   lcn 1..255:    Sparse (holes)
        //   lcn 255..257:  CompressedLz4 8 KiB extent straddling the 1 MiB chunk boundary
        //                  (1 MiB - 4 KiB .. 1 MiB + 4 KiB, pcluster at block 11, ZERO_PADDING=1)
        //   lcn 257..259:  CompressedLz4 8 KiB extent after 1 MiB (pcluster at block 12)
        //   lcn 259:       Plain (block 13, position-sensitive pattern)
        let block_size = 4096usize;
        let num_lclusters = 260usize;
        let file_size = num_lclusters * block_size;
        let mut image =
            build_synthetic_compressed_image(16, file_size as u32, FeatureIncompat::ZERO_PADDING);

        // Zmap table starts at 4176 (260 * 8 = 2080 bytes -> fits well inside blocks 1..2).
        let zmap_start = 4176usize;
        let write_entry = |img: &mut [u8], lcn: usize, entry: format::LClusterIndex| {
            let off = zmap_start + lcn * 8;
            img[off..off + 8].copy_from_slice(entry.as_bytes());
        };
        write_entry(
            &mut image,
            0,
            format::LClusterIndex {
                advisory_flags: LEU16::new(0), // Plain
                extent_start_offset: LEU16::new(0),
                data_union: 10u32.to_le_bytes(),
            },
        );
        for lcn in 1..255 {
            write_entry(
                &mut image,
                lcn,
                format::LClusterIndex {
                    advisory_flags: LEU16::new(0), // Sparse
                    extent_start_offset: LEU16::new(0),
                    data_union: 0u32.to_le_bytes(),
                },
            );
        }
        // Straddling 1 MiB (lcn 255..257): CompressedLz4 at block 11.
        write_entry(
            &mut image,
            255,
            format::LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1
                extent_start_offset: LEU16::new(0),
                data_union: 11u32.to_le_bytes(),
            },
        );
        write_entry(
            &mut image,
            256,
            format::LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead, delta0 = 1
                extent_start_offset: LEU16::new(0),
                data_union: [1, 0, 0, 0],
            },
        );
        // Second compressed extent after 1 MiB (lcn 257..259): block 12.
        write_entry(
            &mut image,
            257,
            format::LClusterIndex {
                advisory_flags: LEU16::new(1), // Head1
                extent_start_offset: LEU16::new(0),
                data_union: 12u32.to_le_bytes(),
            },
        );
        write_entry(
            &mut image,
            258,
            format::LClusterIndex {
                advisory_flags: LEU16::new(2), // NonHead, delta0 = 1
                extent_start_offset: LEU16::new(0),
                data_union: [1, 0, 0, 0],
            },
        );
        // Trailing plain extent (lcn 259): block 13.
        write_entry(
            &mut image,
            259,
            format::LClusterIndex {
                advisory_flags: LEU16::new(0), // Plain
                extent_start_offset: LEU16::new(0),
                data_union: 13u32.to_le_bytes(),
            },
        );

        let plain0: Vec<u8> = (0..block_size).map(|i| (i.wrapping_mul(7) ^ 0x13) as u8).collect();
        let plain_tail: Vec<u8> =
            (0..block_size).map(|i| (i.wrapping_mul(11) ^ 0x5A) as u8).collect();
        let (comp11, exp11) = encode_synthetic_lz4_block(
            [0x10, 0x21, 0x32, 0x43, 0x54, 0x65, 0x76, 0x87],
            [1, 2, 3, 4, 5],
            8192,
        );
        let (comp12, exp12) = encode_synthetic_lz4_block(
            [0x90, 0xA1, 0xB2, 0xC3, 0xD4, 0xE5, 0xF6, 0x07],
            [6, 7, 8, 9, 10],
            8192,
        );

        image[10 * block_size..11 * block_size].copy_from_slice(&plain0);
        // ZERO_PADDING=1: place LZ4 block at the end of the pcluster with leading zeroes.
        image[12 * block_size - comp11.len()..12 * block_size].copy_from_slice(&comp11);
        image[13 * block_size - comp12.len()..13 * block_size].copy_from_slice(&comp12);
        image[13 * block_size..14 * block_size].copy_from_slice(&plain_tail);

        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let Node::File(file_node) = fs.node(1).unwrap() else { panic!("expected file") };

        let mut expected = vec![0u8; file_size];
        expected[0..block_size].copy_from_slice(&plain0);
        expected[255 * block_size..257 * block_size].copy_from_slice(&exp11);
        expected[257 * block_size..259 * block_size].copy_from_slice(&exp12);
        expected[259 * block_size..260 * block_size].copy_from_slice(&plain_tail);

        // 1. Full multi-chunk (> 1 MiB) read.
        let mut full = vec![0xFFu8; file_size];
        assert_eq!(fs.read_file_range(&file_node, 0, &mut full).unwrap(), file_size);
        assert_eq!(full, expected);

        // 2. Unaligned non-zero-offset read crossing the 1 MiB chunk boundary.
        let off = 1000usize;
        let len = (1024 * 1024) + 5000;
        let mut unaligned = vec![0xEEu8; len];
        assert_eq!(fs.read_file_range(&file_node, off as u64, &mut unaligned).unwrap(), len);
        assert_eq!(unaligned, expected[off..off + len]);
    }

    #[test]
    fn test_read_compressed_range_without_zero_padding_and_errors() {
        let block_size = 4096usize;
        // 8 KiB compressed extent at block 4 (lcn 0..2), ZERO_PADDING disabled.
        let mut image = build_synthetic_compressed_image(8, 8192, FeatureIncompat::empty());
        let head = format::LClusterIndex {
            advisory_flags: LEU16::new(1), // Head1
            extent_start_offset: LEU16::new(0),
            data_union: 4u32.to_le_bytes(),
        };
        let non_head = format::LClusterIndex {
            advisory_flags: LEU16::new(2), // NonHead, delta0 = 1
            extent_start_offset: LEU16::new(0),
            data_union: [1, 0, 0, 0],
        };
        image[4176..4184].copy_from_slice(head.as_bytes());
        image[4184..4192].copy_from_slice(non_head.as_bytes());

        // Without ZERO_PADDING, LZ4 stream starts at byte 0 followed by non-zero trailing garbage.
        let (comp, expected) = encode_synthetic_lz4_block(
            [0x31, 0x42, 0x53, 0x64, 0x75, 0x86, 0x97, 0xA8],
            [0xD1, 0xD2, 0xD3, 0xD4, 0xD5],
            8192,
        );
        image[4 * block_size..5 * block_size].fill(0xEE);
        image[4 * block_size..4 * block_size + comp.len()].copy_from_slice(&comp);

        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image.clone()))).unwrap();
        let Node::File(file_node) = fs.node(1).unwrap() else { panic!("expected file") };

        let mut out = vec![0u8; 8192];
        assert_eq!(fs.read_file_range(&file_node, 0, &mut out).unwrap(), 8192);
        assert_eq!(out, expected);

        let mut partial = vec![0u8; 3000];
        assert_eq!(fs.read_file_range(&file_node, 2500, &mut partial).unwrap(), 3000);
        assert_eq!(partial, expected[2500..5500]);

        // Corrupt the compressed pcluster and verify `ParsingError::DecompressionFailed`.
        let mut corrupt_image = image.clone();
        corrupt_image[4 * block_size..5 * block_size].fill(0xFF);
        let corrupt_fs = ErofsFilesystem::new(Arc::new(VecReader::new(corrupt_image))).unwrap();
        let Node::File(corrupt_file) = corrupt_fs.node(1).unwrap() else { panic!("expected file") };
        assert!(matches!(
            corrupt_fs.read_file_range(&corrupt_file, 0, &mut out),
            Err(ErofsError::Parse(ParsingError::DecompressionFailed(_)))
        ));

        // Truncate the backing image before block 4 and verify `ErofsError::ReadError`.
        let mut trunc_image = image;
        trunc_image.truncate(4 * block_size);
        let trunc_fs = ErofsFilesystem::new(Arc::new(VecReader::new(trunc_image))).unwrap();
        let Node::File(trunc_file) = trunc_fs.node(1).unwrap() else { panic!("expected file") };
        assert!(matches!(
            trunc_fs.read_file_range(&trunc_file, 0, &mut out),
            Err(ErofsError::ReadError(_))
        ));
    }

    fn load_image(file: &str) -> Vec<u8> {
        fs::read(format!("/pkg/data/{file}")).expect("failed to read test file")
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_parse_superblock(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles.clone()));
        // The fs validates the superblock during construction.
        let _fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");

        // Now mutate a byte in the superblock. This ensures the checksumming is actually happening
        // and getting evaluated correctly.
        let mut mutated_runfiles = runfiles.clone();
        mutated_runfiles[1088] ^= 0xFF;

        let reader = Arc::new(VecReader::new(mutated_runfiles));
        let fs = ErofsFilesystem::new(reader);
        assert!(fs.is_err());
        match fs.err().unwrap() {
            ErofsError::Parse(ParsingError::ChecksumMismatch(_, _)) => {}
            e => panic!("Expected ChecksumMismatch error, got {:?}", e),
        }
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_list_dir(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let names: Vec<String> = fs
            .read_directory(&root_node)
            .map(|e| e.expect("failed to read directory entry").name)
            .collect();
        assert_eq!(
            names,
            vec![
                ".",
                "..",
                "file1",
                "large_dir",
                "mixed_compression",
                "photosynthesis",
                "quantum",
                "symlink_to_file1",
            ]
        );
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_overflow_nid(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let result = fs.node(u64::MAX);
        assert!(result.is_err());
        assert_eq!(result.unwrap_err(), ErofsError::Parse(ParsingError::InvalidNid(u64::MAX)));
    }

    #[test_case("simple.erofs", "file1" ; "4096 block size file1")]
    #[test_case("simple_512.erofs", "file1" ; "512 block size file1")]
    #[test_case("simple_lz4.erofs", "file1" ; "4096 block size lz4 file1")]
    #[test_case("simple_lz4_legacy.erofs", "file1" ; "4096 block size lz4 legacy file1")]
    #[test_case("simple.erofs", "photosynthesis" ; "4096 block size photosynthesis")]
    #[test_case("simple_512.erofs", "photosynthesis" ; "512 block size photosynthesis")]
    #[test_case("simple_lz4.erofs", "photosynthesis" ; "4096 block size lz4 photosynthesis")]
    #[test_case("simple_lz4_legacy.erofs", "photosynthesis" ; "4096 block size lz4 legacy photosynthesis")]
    #[test_case("simple_lz4.erofs", "quantum" ; "4096 block size lz4 quantum")]
    #[test_case("simple_lz4_legacy.erofs", "quantum" ; "4096 block size lz4 legacy quantum")]
    #[test_case("simple.erofs", "mixed_compression" ; "4096 block size mixed_compression")]
    #[test_case("simple_512.erofs", "mixed_compression" ; "512 block size mixed_compression")]
    #[test_case("simple_lz4.erofs", "mixed_compression" ; "4096 block size lz4 mixed_compression")]
    #[test_case("simple_lz4_legacy.erofs", "mixed_compression" ; "4096 block size lz4 legacy mixed_compression")]
    #[fuchsia::test]
    fn test_read_file_range(file: &str, name: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let node = fs.lookup(&root_node, name).expect("failed to lookup").expect("file not found");
        let file_node = match node {
            Node::File(f) => f,
            _ => panic!("Expected file node"),
        };

        let size = file_node.size() as usize;
        let mut buf = vec![0u8; size];
        let bytes_read = fs.read_file_range(&file_node, 0, &mut buf).expect("failed to read");
        assert_eq!(bytes_read, size);
        let expected =
            fs::read(format!("/pkg/data/simple/{}", name)).expect("failed to read source file");
        assert_eq!(buf, expected);

        // Test partial read within file
        let mut buf = vec![0u8; 5];
        let bytes_read =
            fs.read_file_range(&file_node, 5, &mut buf).expect("failed to read partial");
        assert_eq!(bytes_read, 5);
        assert_eq!(&buf, &expected[5..10]);

        // Test non-extent-aligned seek reads into multi-cluster extents
        if size > 5000 {
            let mut buf = vec![0u8; 100];
            let bytes_read =
                fs.read_file_range(&file_node, 5000, &mut buf).expect("failed to read at 5000");
            assert_eq!(bytes_read, 100);
            assert_eq!(&buf, &expected[5000..5100]);
        }
        if size > 15000 {
            let mut buf = vec![0u8; 200];
            let bytes_read =
                fs.read_file_range(&file_node, 15000, &mut buf).expect("failed to read at 15000");
            assert_eq!(bytes_read, 200);
            assert_eq!(&buf, &expected[15000..15200]);
        }

        // Test read spanning across EOF (buffer larger than remaining data)
        let mut buf = vec![0u8; 100];
        let bytes_read = fs
            .read_file_range(&file_node, (size - 5) as u64, &mut buf)
            .expect("failed to read past eof");
        assert_eq!(bytes_read, 5);
        if name == "file1" {
            assert_eq!(&buf[..5], b"file\n");
        }

        // Test read at EOF
        let mut buf = vec![0u8; 100];
        let bytes_read =
            fs.read_file_range(&file_node, size as u64, &mut buf).expect("failed to read");
        assert_eq!(bytes_read, 0);
    }

    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_mixed_compression(file: &str) {
        let runfiles = load_image(file);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(runfiles))).unwrap();
        let root = fs.root_node();
        let node = fs.lookup(&root, "mixed_compression").unwrap().unwrap();
        let Node::File(file_node) = node else { panic!() };

        let lcluster_size = fs.block_size();
        let totalidx = file_node.total_lclusters(lcluster_size);
        let mut has_compressed_head = false;
        let mut has_plain_cluster = false;
        for lcn in 0..totalidx {
            if let Ok(LClusterEntry::Head(head)) = fs.read_lcluster_entry(&file_node.0, lcn) {
                if head.cluster_type.is_head() && head.cluster_type != LClusterType::Plain {
                    has_compressed_head = true;
                }
                if head.cluster_type == LClusterType::Plain {
                    has_plain_cluster = true;
                }
            }
        }
        assert!(
            has_compressed_head && has_plain_cluster,
            "mixed_compression should contain some plain clusters"
        );

        let size = file_node.size() as usize;
        let mut buf = vec![0u8; size];
        let bytes_read = fs.read_file_range(&file_node, 0, &mut buf).expect("failed to read");
        assert_eq!(bytes_read, size);

        let expected =
            fs::read("/pkg/data/simple/mixed_compression").expect("failed to read source file");
        assert_eq!(buf, expected);
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_read_symlink(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let node = fs
            .lookup(&root_node, "symlink_to_file1")
            .expect("failed to lookup")
            .expect("symlink not found");
        let symlink_node = match node {
            Node::Symlink(s) => s,
            _ => panic!("Expected symlink node"),
        };

        let target = fs.read_symlink(&symlink_node).expect("failed to read symlink");
        assert_eq!(target, b"file1");

        let selinux_val = fs.get_xattr(&symlink_node, b"security.selinux").unwrap().unwrap();
        assert_eq!(selinux_val, b"u:object_r:symlink_t:s0");
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[fuchsia::test]
    fn test_read_directory_pagination(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let expected_names = vec![
            ".",
            "..",
            "file1",
            "large_dir",
            "mixed_compression",
            "photosynthesis",
            "quantum",
            "symlink_to_file1",
        ];

        // Test reading in pages of size 2 using `.skip()` and `.take()`
        for page in 0..4 {
            let offset = page * 2;
            let entries: Vec<DirectoryEntry> = fs
                .read_directory(&root_node)
                .skip(offset)
                .take(2)
                .collect::<Result<Vec<_>, _>>()
                .expect("failed to read dir");
            assert_eq!(entries.len(), 2);
            assert_eq!(entries[0].name, expected_names[offset]);
            assert_eq!(entries[1].name, expected_names[offset + 1]);
        }

        // Offset 8 (EOF)
        assert!(fs.read_directory(&root_node).skip(8).next().is_none());

        // Test reading 1 entry at a time via `.nth(i)`
        for (i, expected_name) in expected_names.iter().enumerate() {
            let entry = fs
                .read_directory(&root_node)
                .nth(i)
                .expect("expected entry")
                .expect("failed to read dir");
            assert_eq!(&entry.name, expected_name);
        }
        assert!(fs.read_directory(&root_node).nth(expected_names.len()).is_none());
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_read_directory_large_dir(file: &str) {
        // Note: the large directory in the golden image is only large enough to split the entries
        // into multiple blocks on the 512 block size golden.
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let large_dir_node = fs
            .lookup(&root_node, "large_dir")
            .expect("failed to look up large_dir")
            .expect("large_dir not found");

        let large_dir = match large_dir_node {
            Node::Directory(d) => d,
            _ => panic!("Expected directory node"),
        };

        assert_eq!(fs.get_xattr(&root_node, b"security.selinux").unwrap(), None);
        let selinux_val = fs.get_xattr(&large_dir, b"security.selinux").unwrap().unwrap();
        assert_eq!(
            selinux_val,
            b"u:object_r:very_long_selinux_context_exceeding_the_inline_limit_of_two_hundred_and_fifty_six_bytes_and_requiring_the_use_of_extended_attributes_instead_of_returning_the_context_inline_in_the_node_attributes_table_representation_as_dictated_by_the_fuchsia_io_node_fidl_specification:s0"
        );
        let file1_node = fs.lookup(&large_dir, "file_number_1").unwrap().unwrap();
        let file1_selinux = fs.get_xattr(&file1_node, b"security.selinux").unwrap().unwrap();
        assert_eq!(
            file1_selinux,
            b"u:object_r:very_long_selinux_context_exceeding_the_inline_limit_of_two_hundred_and_fifty_six_bytes_and_requiring_the_use_of_extended_attributes_instead_of_returning_the_context_inline_in_the_node_attributes_table_representation_as_dictated_by_the_fuchsia_io_node_fidl_specification:s0"
        );

        // Skip the first two entries, . and ..
        let mut count = 0;
        for entry in fs.read_directory(&large_dir).skip(2) {
            let entry = entry.unwrap();
            assert_eq!(&entry.name[..12], "file_number_");
            count += 1;
        }
        assert!(count > 0);
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_filesystem_metadata(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");

        assert!(fs.total_bytes() > 0);
        assert!(fs.total_inodes() > 0);
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[fuchsia::test]
    fn test_node_metadata(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        assert!(root_node.link_count() >= 2);
        assert!(root_node.mtime_ns() > 0);

        let file1_node = fs.lookup(&root_node, "file1").unwrap().unwrap();
        assert_eq!(file1_node.link_count(), 1);
        assert!(file1_node.mtime_ns() > 0);
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[fuchsia::test]
    fn test_xattrs(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        // Check file1 (has both inline and shared xattrs)
        let file1_node = fs.lookup(&root_node, "file1").unwrap().unwrap();

        let xattr_names = fs.list_xattrs(&file1_node).unwrap();
        // Should contain user.flavor, user.security, user.shared, security.selinux
        assert!(xattr_names.contains(&b"user.flavor".to_vec()));
        assert!(xattr_names.contains(&b"user.security".to_vec()));
        assert!(xattr_names.contains(&b"user.shared".to_vec()));
        assert!(xattr_names.contains(&b"security.selinux".to_vec()));
        assert_eq!(xattr_names.len(), 4);

        let flavor_val = fs.get_xattr(&file1_node, b"user.flavor").unwrap().unwrap();
        assert_eq!(flavor_val, b"vanilla");

        let security_val = fs.get_xattr(&file1_node, b"user.security").unwrap().unwrap();
        assert_eq!(security_val, b"high");

        let shared_val = fs.get_xattr(&file1_node, b"user.shared").unwrap().unwrap();
        assert_eq!(shared_val, b"same_value");

        let selinux_val = fs.get_xattr(&file1_node, b"security.selinux").unwrap().unwrap();
        assert_eq!(selinux_val, b"u:object_r:file1_t:s0");

        // Check photosynthesis (has only shared xattr)
        let photo_node = fs.lookup(&root_node, "photosynthesis").unwrap().unwrap();

        let photo_xattrs = fs.list_xattrs(&photo_node).unwrap();
        assert_eq!(photo_xattrs, vec![b"user.shared".to_vec()]);

        let photo_shared_val = fs.get_xattr(&photo_node, b"user.shared").unwrap().unwrap();
        assert_eq!(photo_shared_val, b"same_value");
        assert_eq!(fs.get_xattr(&photo_node, b"security.selinux").unwrap(), None);

        // Check quantum (has no xattrs)
        let quantum_node = fs.lookup(&root_node, "quantum").unwrap().unwrap();
        assert_eq!(fs.get_xattr(&quantum_node, b"security.selinux").unwrap(), None);

        // Verify that we can still read the file content of photosynthesis
        let file_node = match photo_node {
            Node::File(f) => f,
            _ => panic!("Expected file node"),
        };
        let size = file_node.size() as usize;
        let mut buf = vec![0u8; size];
        let bytes_read = fs.read_file_range(&file_node, 0, &mut buf).expect("failed to read");
        assert_eq!(bytes_read, size);
        assert!(size > 0);

        // Check non-existent xattr
        let val = fs.get_xattr(&file1_node, b"user.non_existent").unwrap();
        assert_eq!(val, None);
    }

    // EROFS doesn't seem to make shared xattr groups with simple xattrs like the one above (I
    // assume it has some heuristics for judging when it is worth the cost) so this test manually
    // constructs a shared xattr area to test that part of the parsing logic.
    #[fuchsia::test]
    fn test_shared_xattr_parsing() {
        let block_size = 4096usize;
        let mut buf = vec![0u8; 3 * block_size];

        // Superblock at offset 1024
        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(1),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(3),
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
        buf[1024..1024 + 128].copy_from_slice(sb.as_bytes());

        // Compact Inode at meta_block_addr (block 1, offset 4096)
        let inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(2),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(1),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(0),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        buf[4096..4096 + 32].copy_from_slice(inode.as_bytes());

        // XattrInlineBodyHeader at offset 4128
        let header = format::XattrInlineBodyHeader {
            name_filter: LEU32::new(0),
            shared_count: 1,
            reserved: [0; 7],
        };
        buf[4128..4128 + 12].copy_from_slice(header.as_bytes());
        // shared_id index 512 (512 * 4 = offset 2048 in block 0) at offset 4140
        buf[4140..4144].copy_from_slice(&512u32.to_le_bytes());

        // Shared Xattr Entry at xattr_block_addr (block 0, offset 2048)
        let xentry = format::XattrEntry {
            name_len: 6,
            name_index: 1, // "user."
            value_size: LEU16::new(10),
        };
        buf[2048..2052].copy_from_slice(xentry.as_bytes());
        buf[2052..2058].copy_from_slice(b"shared");
        buf[2058..2068].copy_from_slice(b"same_value");

        let reader = Arc::new(VecReader::new(buf));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let xattr_names = fs.list_xattrs(&root_node).expect("failed to list xattrs");
        assert_eq!(xattr_names, vec![b"user.shared".to_vec()]);

        let shared_val =
            fs.get_xattr(&root_node, b"user.shared").expect("failed to get xattr").unwrap();
        assert_eq!(shared_val, b"same_value");
    }

    #[fuchsia::test]
    fn test_xattr_iterator_fusing_on_error() {
        let block_size = 4096usize;
        let mut buf = vec![0u8; 3 * block_size];

        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(1),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(3),
            meta_block_addr: LEU32::new(1),
            xattr_block_addr: LEU32::new(2),
            uuid: [0; 16],
            volume_name: [0; 16],
            feature_incompat: LEU32::new(0),
            available_compr_algs: LEU16::new(0),
            extra_devices: LEU32::new(0),
            dirblkbits: 0,
            reserved: [0; 37],
        };
        buf[1024..1024 + 128].copy_from_slice(sb.as_bytes());

        let inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(3),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(1),
            size: LEU32::new(0),
            reserved_1: [0; 4],
            i_u: [0; 4],
            ino: LEU32::new(0),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        buf[4096..4096 + 32].copy_from_slice(inode.as_bytes());

        let header = format::XattrInlineBodyHeader {
            name_filter: LEU32::new(0),
            shared_count: 2,
            reserved: [0; 7],
        };
        buf[4128..4128 + 12].copy_from_slice(header.as_bytes());
        buf[4140..4144].copy_from_slice(&0u32.to_le_bytes());
        buf[4144..4148].copy_from_slice(&1u32.to_le_bytes());

        // Invalid shared xattr entry (invalid name_index 99) at xattr_block_addr for shared_id 0
        // (offset 8192)
        let invalid_xentry =
            format::XattrEntry { name_len: 6, name_index: 99, value_size: LEU16::new(10) };
        buf[8192..8196].copy_from_slice(invalid_xentry.as_bytes());

        let reader = Arc::new(VecReader::new(buf));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let mut iter = fs.iter_xattrs(&root_node).expect("failed to create iterator");
        assert!(iter.next().unwrap().is_err());
        // Iterator MUST be fused now: subsequent next() calls MUST return None
        assert!(iter.next().is_none());
    }

    #[test_case("simple.erofs" ; "4096 block size")]
    #[test_case("simple_512.erofs" ; "512 block size")]
    #[test_case("simple_lz4.erofs" ; "4096 block size lz4 compressed")]
    #[test_case("simple_lz4_legacy.erofs" ; "4096 block size lz4 legacy compressed")]
    #[fuchsia::test]
    fn test_lookup_large_dir_binary_search(file: &str) {
        let runfiles = load_image(file);
        let reader = Arc::new(VecReader::new(runfiles));
        let fs = ErofsFilesystem::new(reader).expect("failed to parse superblock");
        let root_node = fs.root_node();

        let Node::Directory(large_dir) =
            fs.lookup(&root_node, "large_dir").unwrap().expect("large_dir not found")
        else {
            panic!("Expected directory node");
        };

        // Collect all entries via read_directory and verify lookup finds each one with matching nid.
        let all_entries: Vec<DirectoryEntry> =
            fs.read_directory(&large_dir).collect::<Result<Vec<_>, _>>().unwrap();
        assert!(all_entries.len() > 20);

        for entry in &all_entries {
            let found = fs
                .lookup(&large_dir, &entry.name)
                .expect("lookup failed")
                .unwrap_or_else(|| panic!("missing entry '{}'", entry.name));
            assert_eq!(found.nid(), entry.nid);
        }

        // Verify negative lookups: before first entry ("."), between entries, and after last entry.
        assert!(fs.lookup(&large_dir, "").unwrap().is_none());
        assert!(fs.lookup(&large_dir, "-").unwrap().is_none());
        assert!(fs.lookup(&large_dir, "file_number_0").unwrap().is_none());
        assert!(fs.lookup(&large_dir, "file_number_10a").unwrap().is_none());
        assert!(fs.lookup(&large_dir, "file_number_99999").unwrap().is_none());
        assert!(fs.lookup(&large_dir, "zzzzzzzz").unwrap().is_none());
    }

    struct CountingReader {
        inner: VecReader,
        reads: fuchsia_sync::Mutex<Vec<(u64, usize)>>,
    }

    impl CountingReader {
        fn new(data: Vec<u8>) -> Self {
            Self { inner: VecReader::new(data), reads: fuchsia_sync::Mutex::new(Vec::new()) }
        }

        fn take_reads(&self) -> Vec<(u64, usize)> {
            std::mem::take(&mut *self.reads.lock())
        }
    }

    impl Reader for CountingReader {
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), ReaderError> {
            self.reads.lock().push((offset, buf.len()));
            self.inner.read(offset, buf)
        }
    }

    /// Writes a packed directory block into `block` from `(nid, file_type, name_bytes)` tuples.
    fn write_dir_block(block: &mut [u8], entries: &[(u64, u8, &[u8])]) {
        block.fill(0);
        let dirents_size = entries.len() * format::DIRENT_SIZE;
        let mut name_offset = dirents_size;
        for (i, &(nid, file_type, name)) in entries.iter().enumerate() {
            let dirent = format::Dirent {
                nid: LEU64::new(nid),
                nameoff: LEU16::new(name_offset as u16),
                file_type,
                reserved: 0,
            };
            let start = i * format::DIRENT_SIZE;
            block[start..start + format::DIRENT_SIZE].copy_from_slice(dirent.as_bytes());
            block[name_offset..name_offset + name.len()].copy_from_slice(name);
            name_offset += name.len();
        }
    }

    /// Builds a minimal EROFS image whose root directory (`nid = 0`) uses `FlatPlain` layout
    /// starting at block 2 with `dir_size` bytes and `dir_blocks` content.
    fn build_synthetic_dir_image(dir_size: u32, dir_blocks: &[u8]) -> Vec<u8> {
        let block_size = 4096usize;
        let num_data_blocks = dir_blocks.len().div_ceil(block_size);
        let total_blocks = 2 + num_data_blocks;
        let mut buf = vec![0u8; total_blocks * block_size];

        let sb = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(1),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(total_blocks as u32),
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
        buf[1024..1024 + 128].copy_from_slice(sb.as_bytes());

        // Root directory compact inode at block 1 (offset 4096), FlatPlain data at block 2.
        let inode = format::InodeCompact {
            format: LEU16::new(0),
            xattr_icount: LEU16::new(0),
            mode: LEU16::new(0o040755),
            link_count: LEU16::new(2),
            size: LEU32::new(dir_size),
            reserved_1: [0; 4],
            i_u: 2u32.to_le_bytes(),
            ino: LEU32::new(1),
            uid: LEU16::new(0),
            gid: LEU16::new(0),
            reserved_2: [0; 4],
        };
        buf[4096..4096 + 32].copy_from_slice(inode.as_bytes());
        buf[2 * block_size..2 * block_size + dir_blocks.len()].copy_from_slice(dir_blocks);
        buf
    }

    #[fuchsia::test]
    fn test_directory_iterator_multi_block() {
        let block_size = 4096usize;
        let mut dir_data = vec![0u8; 3 * block_size];
        let mut expected = Vec::new();

        // Block 0: 18 entries filling all 4096 bytes with zero trailing padding (the final entry's
        // name ends right at the 4096-byte block boundary without a null terminator):
        //   "."  -> 12 + 1 = 13B
        //   ".." -> 12 + 2 = 14B
        //   15 entries with 250-byte names -> 15 * (12 + 250) = 3930B
        //   1 entry with 127-byte name -> 12 + 127 = 139B
        //   Total = 13 + 14 + 3930 + 139 = 4096B.
        let mut block0_names = vec![".".to_string(), "..".to_string()];
        for i in 0..15 {
            let prefix = format!("b0_entry_{i:02}_");
            block0_names.push(format!("{prefix}{}", "a".repeat(250 - prefix.len())));
        }
        let prefix_15 = "b0_entry_15_";
        block0_names.push(format!("{prefix_15}{}", "b".repeat(127 - prefix_15.len())));
        assert_eq!(
            block0_names.iter().map(|n| format::DIRENT_SIZE + n.len()).sum::<usize>(),
            block_size
        );

        let block0_raw: Vec<(u64, u8, &[u8])> = block0_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let nid = 100 + i as u64;
                let ft = if i < 2 { FileType::Dir } else { FileType::RegFile };
                expected.push(DirectoryEntry { nid, file_type: ft, name: name.clone() });
                (nid, ft as u8, name.as_bytes())
            })
            .collect();
        write_dir_block(&mut dir_data[..block_size], &block0_raw);

        // Block 1: 40 entries with null-padded remainder at the end of the block.
        let block1_names: Vec<String> = (0..40).map(|i| format!("b1_entry_{i:02}")).collect();
        let block1_raw: Vec<(u64, u8, &[u8])> = block1_names
            .iter()
            .enumerate()
            .map(|(i, name)| {
                let nid = 200 + i as u64;
                let ft = if i % 2 == 0 { FileType::RegFile } else { FileType::Symlink };
                expected.push(DirectoryEntry { nid, file_type: ft, name: name.clone() });
                (nid, ft as u8, name.as_bytes())
            })
            .collect();
        write_dir_block(&mut dir_data[block_size..2 * block_size], &block1_raw);

        // Block 2: single-entry final block.
        let block2_name = "b2_final_single_entry";
        expected.push(DirectoryEntry {
            nid: 300,
            file_type: FileType::Dir,
            name: block2_name.to_string(),
        });
        write_dir_block(
            &mut dir_data[2 * block_size..3 * block_size],
            &[(300, FileType::Dir as u8, block2_name.as_bytes())],
        );

        let image = build_synthetic_dir_image(dir_data.len() as u32, &dir_data);
        let reader = Arc::new(CountingReader::new(image));
        let fs = ErofsFilesystem::new(reader.clone()).expect("failed to parse superblock");
        let root_node = fs.root_node();

        // Clear setup reads (superblock + root inode).
        reader.take_reads();

        // Full iteration across all 3 directory blocks (59 entries total).
        let mut iter = fs.read_directory(&root_node);
        let actual: Vec<DirectoryEntry> =
            (&mut iter).collect::<Result<Vec<_>, _>>().expect("iteration failed");
        assert_eq!(actual, expected);
        // Iterator must be fused after exhaustion.
        assert!(iter.next().is_none());

        // Each of the 3 directory blocks must have been read from the reader exactly once.
        let reads = reader.take_reads();
        assert_eq!(
            reads,
            vec![
                (2 * block_size as u64, block_size),
                (3 * block_size as u64, block_size),
                (4 * block_size as u64, block_size),
            ]
        );

        // Verify `.skip()` across the first block into the middle of the second block.
        let skipped: Vec<DirectoryEntry> = fs
            .read_directory(&root_node)
            .skip(25)
            .collect::<Result<Vec<_>, _>>()
            .expect("skip iteration failed");
        assert_eq!(skipped, expected[25..]);
        assert_eq!(reader.take_reads().len(), 3);

        // Verify `.nth()` jumping directly to the last entry in block 0, first entry in block 1,
        // and the single entry in block 2.
        let mut iter = fs.read_directory(&root_node);
        assert_eq!(iter.nth(17).unwrap().unwrap(), expected[17]);
        assert_eq!(iter.next().unwrap().unwrap(), expected[18]);
        assert_eq!(iter.nth(39).unwrap().unwrap(), expected[58]);
        assert!(iter.next().is_none());
        assert!(iter.nth(10).is_none());
    }

    #[fuchsia::test]
    fn test_directory_iterator_empty_and_all_file_types() {
        // 1. Empty directory (`size == 0`) yields `None` immediately without reading any blocks.
        let empty_image = build_synthetic_dir_image(0, &[]);
        let reader = Arc::new(CountingReader::new(empty_image));
        let fs = ErofsFilesystem::new(reader.clone()).unwrap();
        let root = fs.root_node();
        reader.take_reads();

        let mut iter = fs.read_directory(&root);
        assert!(iter.next().is_none());
        assert!(iter.next().is_none());
        assert!(reader.take_reads().is_empty());

        // 2. Directory with all 8 valid `FileType` values (`0..=7`) plus a trailing partial tail
        // smaller than `DIRENT_SIZE` (`4096 + 8` bytes).
        let mut block = vec![0u8; 2 * 4096];
        let all_types = [
            (10, FileType::Unknown, "type_0_unknown"),
            (11, FileType::RegFile, "type_1_reg"),
            (12, FileType::Dir, "type_2_dir"),
            (13, FileType::ChrDev, "type_3_chr"),
            (14, FileType::BlkDev, "type_4_blk"),
            (15, FileType::Fifo, "type_5_fifo"),
            (16, FileType::Sock, "type_6_sock"),
            (17, FileType::Symlink, "type_7_symlink"),
        ];
        let raw_entries: Vec<(u64, u8, &[u8])> =
            all_types.iter().map(|&(nid, ft, name)| (nid, ft as u8, name.as_bytes())).collect();
        write_dir_block(&mut block[..4096], &raw_entries);

        let image = build_synthetic_dir_image(4096 + 8, &block);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();

        let entries: Vec<DirectoryEntry> =
            fs.read_directory(&root).collect::<Result<Vec<_>, _>>().unwrap();
        let expected: Vec<DirectoryEntry> = all_types
            .iter()
            .map(|&(nid, file_type, name)| DirectoryEntry {
                nid,
                file_type,
                name: name.to_string(),
            })
            .collect();
        assert_eq!(entries, expected);
    }

    #[fuchsia::test]
    fn test_directory_iterator_fusing_on_error() {
        let block_size = 4096usize;

        // Helper to run an iterator on a 1-block directory image and verify it fuses on error.
        let check_single_block_err = |block: &[u8], expected_ok_count: usize| -> ErofsError {
            let image = build_synthetic_dir_image(block_size as u32, block);
            let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
            let root = fs.root_node();
            let mut iter = fs.read_directory(&root);
            for _ in 0..expected_ok_count {
                assert!(iter.next().unwrap().is_ok());
            }
            let err = iter.next().unwrap().expect_err("expected directory parsing error");
            // Iterator MUST be fused after returning an error.
            assert!(iter.next().is_none());
            assert!(iter.nth(0).is_none());
            err
        };

        // Case 1: `nameoff0 < DIRENT_SIZE` (4 < 12).
        let mut block = vec![0u8; block_size];
        write_dir_block(&mut block, &[(1, FileType::RegFile as u8, b"a")]);
        block[8..10].copy_from_slice(&4u16.to_le_bytes());
        assert_eq!(
            check_single_block_err(&block, 0),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntry)
        );

        // Case 2: `nameoff0` not a multiple of `DIRENT_SIZE` (15 % 12 != 0).
        let mut block = vec![0u8; block_size];
        write_dir_block(&mut block, &[(1, FileType::RegFile as u8, b"a")]);
        block[8..10].copy_from_slice(&15u16.to_le_bytes());
        assert_eq!(
            check_single_block_err(&block, 0),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntry)
        );

        // Case 3: `nameoff0 >= block_size` (4096).
        let mut block = vec![0u8; block_size];
        write_dir_block(&mut block, &[(1, FileType::RegFile as u8, b"a")]);
        block[8..10].copy_from_slice(&(block_size as u16).to_le_bytes());
        assert_eq!(
            check_single_block_err(&block, 0),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntry)
        );

        // Case 4: Valid first entry, invalid `file_type` (99) on second entry, valid third entry.
        let mut block = vec![0u8; block_size];
        write_dir_block(
            &mut block,
            &[
                (1, FileType::Dir as u8, b"."),
                (2, 99, b"bad_type"),
                (3, FileType::RegFile as u8, b"unreachable"),
            ],
        );
        assert_eq!(
            check_single_block_err(&block, 1),
            ErofsError::Parse(ParsingError::InvalidFileType(99))
        );

        // Case 5: Valid first entry, invalid UTF-8 name on second entry, valid third entry.
        let mut block = vec![0u8; block_size];
        write_dir_block(
            &mut block,
            &[
                (1, FileType::Dir as u8, b"."),
                (2, FileType::RegFile as u8, b"\xff\xfe"),
                (3, FileType::RegFile as u8, b"unreachable"),
            ],
        );
        assert!(matches!(
            check_single_block_err(&block, 1),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntryName(_))
        ));

        // Case 6: Out-of-order `nameoff` (entry 1's `nameoff` > entry 2's `nameoff`).
        let mut block = vec![0u8; block_size];
        write_dir_block(
            &mut block,
            &[
                (1, FileType::Dir as u8, b"."),
                (2, FileType::RegFile as u8, b"second"),
                (3, FileType::RegFile as u8, b"third"),
            ],
        );
        // Set entry 2's nameoff (at byte offset 2 * 12 + 8 = 32) to be smaller than entry 1's.
        block[32..34].copy_from_slice(&36u16.to_le_bytes());
        assert_eq!(
            check_single_block_err(&block, 1),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntry)
        );
        // Jumping directly to entry 2 via `nth(2)` must also reject the out-of-order `nameoff`
        // and fuse the iterator.
        let image = build_synthetic_dir_image(block_size as u32, &block);
        let fs = ErofsFilesystem::new(Arc::new(VecReader::new(image))).unwrap();
        let root = fs.root_node();
        let mut iter = fs.read_directory(&root);
        assert_eq!(
            iter.nth(2).unwrap().expect_err("expected error on nth(2)"),
            ErofsError::Parse(ParsingError::InvalidDirectoryEntry)
        );
        assert!(iter.next().is_none());
    }

    const MODE_TEST_BLOCK_SIZE: usize = 4096;
    const MODE_TEST_CHILD_NID: u64 = 2;

    fn make_mode(file_type: u32, permissions: u16) -> u16 {
        u16::try_from(file_type).expect("POSIX S_IF* fits in u16") | permissions
    }

    fn encode_inode_format(version: InodeVersion, data_layout: InodeDataLayout) -> u16 {
        let version_bit = match version {
            InodeVersion::Compact => 0,
            InodeVersion::Extended => 1,
        };
        version_bit | ((data_layout as u16) << 1)
    }

    fn write_test_inode(
        image: &mut [u8],
        offset: usize,
        version: InodeVersion,
        data_layout: InodeDataLayout,
        mode: u16,
        size: u32,
        data_block_addr: u32,
        ino: u32,
    ) {
        let encoded_format = encode_inode_format(version, data_layout);
        match version {
            InodeVersion::Compact => {
                let inode = format::InodeCompact {
                    format: LEU16::new(encoded_format),
                    xattr_icount: LEU16::new(0),
                    mode: LEU16::new(mode),
                    link_count: LEU16::new(1),
                    size: LEU32::new(size),
                    reserved_1: [0; 4],
                    i_u: data_block_addr.to_le_bytes(),
                    ino: LEU32::new(ino),
                    uid: LEU16::new(0),
                    gid: LEU16::new(0),
                    reserved_2: [0; 4],
                };
                let inode_bytes = inode.as_bytes();
                image[offset..offset + inode_bytes.len()].copy_from_slice(inode_bytes);
            }
            InodeVersion::Extended => {
                let inode = format::InodeExtended {
                    format: LEU16::new(encoded_format),
                    xattr_icount: LEU16::new(0),
                    mode: LEU16::new(mode),
                    reserved_1: [0; 2],
                    size: LEU64::new(size.into()),
                    i_u: data_block_addr.to_le_bytes(),
                    ino: LEU32::new(ino),
                    uid: LEU32::new(0),
                    gid: LEU32::new(0),
                    mtime: LEU64::new(0),
                    mtime_ns: LEU32::new(0),
                    link_count: LEU32::new(1),
                    reserved_2: [0; 16],
                };
                let inode_bytes = inode.as_bytes();
                image[offset..offset + inode_bytes.len()].copy_from_slice(inode_bytes);
            }
        }
    }

    fn build_mode_test_image(
        root_version: InodeVersion,
        root_mode: u16,
        child_version: InodeVersion,
        child_mode: u16,
    ) -> Vec<u8> {
        const TOTAL_BLOCKS: usize = 3;
        let mut image = vec![0u8; TOTAL_BLOCKS * MODE_TEST_BLOCK_SIZE];

        let super_block = format::SuperBlock {
            magic: LEU32::new(format::EROFS_MAGIC),
            checksum: LEU32::new(0),
            feature_compat: LEU32::new(0),
            block_size_bits: 12,
            sb_ext_slots: 0,
            root_nid: LEU16::new(0),
            inode_count: LEU64::new(2),
            epoch: LEU64::new(0),
            fixed_nsec: LEU32::new(0),
            blocks: LEU32::new(TOTAL_BLOCKS as u32),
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
        let super_block_offset = format::SUPERBLOCK_OFFSET as usize;
        let super_block_bytes = super_block.as_bytes();
        image[super_block_offset..super_block_offset + super_block_bytes.len()]
            .copy_from_slice(super_block_bytes);

        let meta_offset = MODE_TEST_BLOCK_SIZE;
        write_test_inode(
            &mut image,
            meta_offset,
            root_version,
            InodeDataLayout::FlatPlain,
            root_mode,
            MODE_TEST_BLOCK_SIZE as u32,
            2,
            1,
        );
        let child_offset = meta_offset + (MODE_TEST_CHILD_NID * format::INODE_SLOT_SIZE) as usize;
        write_test_inode(
            &mut image,
            child_offset,
            child_version,
            InodeDataLayout::FlatPlain,
            child_mode,
            0,
            0,
            2,
        );

        write_dir_block(
            &mut image[2 * MODE_TEST_BLOCK_SIZE..3 * MODE_TEST_BLOCK_SIZE],
            &[(MODE_TEST_CHILD_NID, FileType::RegFile as u8, b"child")],
        );
        image
    }

    #[test_case(InodeVersion::Compact ; "compact inode")]
    #[test_case(InodeVersion::Extended ; "extended inode")]
    #[fuchsia::test]
    fn test_invalid_child_inode_mode(version: InodeVersion) {
        let invalid_modes = [
            0x0000, 0x01a4, 0x31a4, 0x51a4, 0x71a4, 0x91a4, 0xb1a4, 0xd1a4, 0xe1a4, 0xf000, 0xf1a4,
        ];

        for mode in invalid_modes {
            let image = build_mode_test_image(version, make_mode(S_IFDIR, 0o755), version, mode);
            let reader = Arc::new(VecReader::new(image));
            let expected_err = ErofsError::Parse(ParsingError::InvalidInodeMode(mode));

            assert_eq!(
                Node::from_nid(
                    MODE_TEST_CHILD_NID,
                    MODE_TEST_BLOCK_SIZE as u64,
                    0,
                    reader.as_ref(),
                )
                .unwrap_err(),
                expected_err,
                "Node::from_nid should reject mode 0x{mode:04X}",
            );

            let filesystem = ErofsFilesystem::new(reader).expect("valid root directory");
            let root_node = filesystem.root_node();

            assert_eq!(
                filesystem.node(MODE_TEST_CHILD_NID).unwrap_err(),
                expected_err,
                "ErofsFilesystem::node should reject mode 0x{mode:04X}",
            );
            assert_eq!(
                filesystem.lookup(&root_node, "child").unwrap_err(),
                expected_err,
                "ErofsFilesystem::lookup should reject mode 0x{mode:04X}",
            );
        }
    }

    #[test_case(InodeVersion::Compact ; "compact root inode")]
    #[test_case(InodeVersion::Extended ; "extended root inode")]
    #[fuchsia::test]
    fn test_invalid_root_inode_mode(version: InodeVersion) {
        let invalid_modes =
            [0x0000, 0x01a4, 0x31a4, 0x51a4, 0x71a4, 0x91a4, 0xb1a4, 0xd1a4, 0xe1a4, 0xf000];

        for mode in invalid_modes {
            let image = build_mode_test_image(version, mode, version, make_mode(S_IFREG, 0o644));
            let reader = Arc::new(VecReader::new(image));
            assert_eq!(
                ErofsFilesystem::new(reader).err(),
                Some(ErofsError::Parse(ParsingError::InvalidInodeMode(mode))),
                "ErofsFilesystem::new should reject root mode 0x{mode:04X}",
            );
        }

        // Valid non-directory root modes should still fail with InvalidRootNode.
        for non_dir_mode in
            [make_mode(S_IFREG, 0o644), make_mode(S_IFLNK, 0o777), make_mode(S_IFIFO, 0o644)]
        {
            let image =
                build_mode_test_image(version, non_dir_mode, version, make_mode(S_IFREG, 0o644));
            let reader = Arc::new(VecReader::new(image));
            assert_eq!(
                ErofsFilesystem::new(reader).err(),
                Some(ErofsError::Parse(ParsingError::InvalidRootNode)),
                "ErofsFilesystem::new should reject non-directory root mode 0x{non_dir_mode:04X}",
            );
        }
    }

    #[test_case(InodeVersion::Compact ; "compact inode")]
    #[test_case(InodeVersion::Extended ; "extended inode")]
    #[fuchsia::test]
    fn test_valid_inode_modes(version: InodeVersion) {
        #[derive(Debug, PartialEq, Eq)]
        enum ExpectedKind {
            Directory,
            Symlink,
            File,
            Special,
        }

        let valid_cases = [
            (make_mode(S_IFDIR, 0o755), ExpectedKind::Directory),
            (make_mode(S_IFLNK, 0o777), ExpectedKind::Symlink),
            (make_mode(S_IFREG, 0o644), ExpectedKind::File),
            (make_mode(S_IFIFO, 0o644), ExpectedKind::Special),
            (make_mode(S_IFCHR, 0o600), ExpectedKind::Special),
            (make_mode(S_IFBLK, 0o600), ExpectedKind::Special),
            (make_mode(S_IFSOCK, 0o755), ExpectedKind::Special),
        ];

        for (mode, expected_kind) in valid_cases {
            let root_mode = make_mode(S_IFDIR, 0o755);
            let image = build_mode_test_image(version, root_mode, version, mode);
            let reader = Arc::new(VecReader::new(image));
            let filesystem = ErofsFilesystem::new(reader).expect("valid filesystem");
            let root_node = filesystem.root_node();
            assert_eq!(root_node.mode(), root_mode);

            let nodes = [
                filesystem.node(MODE_TEST_CHILD_NID).expect("node should parse"),
                filesystem.lookup(&root_node, "child").expect("lookup should succeed").unwrap(),
            ];

            for node in nodes {
                assert_eq!(node.mode(), mode);
                let actual_kind = match &node {
                    Node::Directory(_) => ExpectedKind::Directory,
                    Node::Symlink(_) => ExpectedKind::Symlink,
                    Node::File(_) => ExpectedKind::File,
                    Node::Special(_) => ExpectedKind::Special,
                };
                assert_eq!(
                    actual_kind, expected_kind,
                    "unexpected node variant for mode 0x{mode:04X}",
                );
            }
        }
    }

    #[test_case(InodeVersion::Compact, InodeDataLayout::CompressedFull ; "compact compressed full")]
    #[test_case(InodeVersion::Compact, InodeDataLayout::CompressedCompact ; "compact compressed compact")]
    #[test_case(InodeVersion::Extended, InodeDataLayout::CompressedFull ; "extended compressed full")]
    #[test_case(InodeVersion::Extended, InodeDataLayout::CompressedCompact ; "extended compressed compact")]
    #[fuchsia::test]
    fn test_invalid_mode_rejected_before_compression_header(
        version: InodeVersion,
        data_layout: InodeDataLayout,
    ) {
        let inode_size = match version {
            InodeVersion::Compact => std::mem::size_of::<format::InodeCompact>(),
            InodeVersion::Extended => std::mem::size_of::<format::InodeExtended>(),
        };

        // 1. Buffer ends right after the inode, so reading a compression header would fail with
        // ReaderError::OutOfBounds.
        let mut truncated = vec![0u8; inode_size];
        write_test_inode(&mut truncated, 0, version, data_layout, 0x01a4, 4096, 0, 1);
        let reader = CountingReader::new(truncated);
        assert_eq!(
            Node::from_nid(0, 0, 0, &reader).unwrap_err(),
            ErofsError::Parse(ParsingError::InvalidInodeMode(0x01a4)),
        );
        // Only the 2-byte format peek and the inode struct itself should be read.
        assert_eq!(reader.take_reads().len(), 2);

        // 2. Corrupted compression header immediately follows the inode, so reading it would fail
        // with ParsingError::UnexpectedCompressionAlgorithm.
        let map_header_size = std::mem::size_of::<format::CompressionMapHeader>();
        let mut corrupted = vec![0u8; inode_size + map_header_size];
        write_test_inode(&mut corrupted, 0, version, data_layout, 0x31a4, 4096, 0, 1);
        let bad_header = format::CompressionMapHeader {
            reserved_1: [0; 2],
            inline_data_size: LEU16::new(0),
            advisory_flags: LEU16::new(0),
            algorithm_type: 2,
            lcluster_bits: 0,
        };
        corrupted[inode_size..inode_size + map_header_size].copy_from_slice(bad_header.as_bytes());
        let reader = CountingReader::new(corrupted);
        assert_eq!(
            Node::from_nid(0, 0, 0, &reader).unwrap_err(),
            ErofsError::Parse(ParsingError::InvalidInodeMode(0x31a4)),
        );
        assert_eq!(reader.take_reads().len(), 2);
    }

    fn new_encode_dev(major: u32, minor: u32) -> u32 {
        (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & 0xfff00) << 12)
    }

    fn linux_makedev(major: u32, minor: u32) -> u64 {
        let major = u64::from(major);
        let minor = u64::from(minor);
        ((major & 0xffff_f000) << 32)
            | ((major & 0xfff) << 8)
            | ((minor & 0xffff_ff00) << 12)
            | (minor & 0xff)
    }

    fn assert_special_node(buf: Vec<u8>, mode: u16, layout: InodeDataLayout, expected_rdev: u64) {
        let reader = CountingReader::new(buf);
        let node = Node::from_nid(0, 0, 0, &reader)
            .expect("special node should parse without compression header");
        // Only the 2-byte format peek and the inode struct itself should be read.
        assert_eq!(reader.take_reads().len(), 2);
        assert_eq!(node.rdev(), expected_rdev);
        let Node::Special(special) = node else {
            panic!("expected Node::Special for mode 0x{mode:04X}");
        };
        assert_eq!(special.rdev(), expected_rdev);
        assert_eq!(special.size(), 0);
        let block_size = MODE_TEST_BLOCK_SIZE as u64;
        assert_eq!(special.storage_size(block_size), 0);
        assert!(special.compression_header().is_none());
        assert_eq!(special.blkaddr_offset(block_size, 0), Err(ParsingError::InvalidUValue));
        let expected_index_err = match layout {
            InodeDataLayout::CompressedFull | InodeDataLayout::CompressedCompact => {
                ParsingError::MissingCompressionHeader
            }
            _ => ParsingError::UnexpectedInodeDataLayout(layout),
        };
        assert_eq!(special.index_table_offset(), Err(expected_index_err.clone()));
        assert_eq!(special.index_end_offset(block_size), Err(expected_index_err));
    }

    #[test_case(InodeVersion::Compact ; "compact inode")]
    #[test_case(InodeVersion::Extended ; "extended inode")]
    #[fuchsia::test]
    fn test_special_inode_rdev_and_metadata(version: InodeVersion) {
        let inode_size = match version {
            InodeVersion::Compact => std::mem::size_of::<format::InodeCompact>(),
            InodeVersion::Extended => std::mem::size_of::<format::InodeExtended>(),
        };
        let dev_cases =
            [(0u32, 0u32), (1, 3), (8, 0), (259, 0x12345), (0xabc, 0x100), (0xfff, 0xfffff)];

        for layout in [
            InodeDataLayout::FlatPlain,
            InodeDataLayout::FlatInline,
            InodeDataLayout::CompressedFull,
            InodeDataLayout::CompressedCompact,
        ] {
            for file_type in [S_IFCHR, S_IFBLK] {
                let mode = make_mode(file_type, 0o600);
                for &(major, minor) in &dev_cases {
                    let raw_rdev = new_encode_dev(major, minor);
                    let mut buf = vec![0u8; inode_size];
                    write_test_inode(&mut buf, 0, version, layout, mode, u32::MAX, raw_rdev, 1);
                    assert_special_node(buf, mode, layout, linux_makedev(major, minor));
                }
            }

            for file_type in [S_IFIFO, S_IFSOCK] {
                let mode = make_mode(file_type, 0o644);
                let mut buf = vec![0u8; inode_size];
                write_test_inode(&mut buf, 0, version, layout, mode, u32::MAX, 0xdead_beef, 1);
                assert_special_node(buf, mode, layout, 0);
            }
        }

        // Non-special nodes always report rdev == 0 even with non-zero i_u.
        for file_type in [S_IFREG, S_IFDIR, S_IFLNK] {
            let mode = make_mode(file_type, 0o644);
            let mut buf = vec![0u8; inode_size];
            write_test_inode(
                &mut buf,
                0,
                version,
                InodeDataLayout::FlatPlain,
                mode,
                16,
                0x1234_5678,
                1,
            );
            let node = Node::from_nid(0, 0, 0, &VecReader::new(buf)).expect("valid non-special");
            assert_eq!(node.rdev(), 0);
        }
    }

    #[test_case(InodeDataLayout::CompressedFull ; "compressed full")]
    #[test_case(InodeDataLayout::CompressedCompact ; "compressed compact")]
    #[fuchsia::test]
    fn test_extended_special_inode_clamps_max_size_and_skips_corrupt_header(
        layout: InodeDataLayout,
    ) {
        let inode_size = std::mem::size_of::<format::InodeExtended>();
        let map_header_size = std::mem::size_of::<format::CompressionMapHeader>();
        let raw_rdev = new_encode_dev(511, 0x20001);
        let expected_rdev = linux_makedev(511, 0x20001);

        for file_type in [S_IFCHR, S_IFBLK, S_IFIFO, S_IFSOCK] {
            let mode = make_mode(file_type, 0o600);
            let mut buf = vec![0u8; inode_size + map_header_size];
            let inode = format::InodeExtended {
                format: LEU16::new(encode_inode_format(InodeVersion::Extended, layout)),
                xattr_icount: LEU16::new(0),
                mode: LEU16::new(mode),
                reserved_1: [0; 2],
                size: LEU64::new(u64::MAX),
                i_u: raw_rdev.to_le_bytes(),
                ino: LEU32::new(7),
                uid: LEU32::new(0),
                gid: LEU32::new(0),
                mtime: LEU64::new(0),
                mtime_ns: LEU32::new(0),
                link_count: LEU32::new(1),
                reserved_2: [0; 16],
            };
            buf[..inode_size].copy_from_slice(inode.as_bytes());
            let bad_header = format::CompressionMapHeader {
                reserved_1: [0; 2],
                inline_data_size: LEU16::new(0),
                advisory_flags: LEU16::new(0),
                algorithm_type: 2,
                lcluster_bits: 0,
            };
            buf[inode_size..].copy_from_slice(bad_header.as_bytes());

            let expected =
                if file_type == S_IFCHR || file_type == S_IFBLK { expected_rdev } else { 0 };
            assert_special_node(buf, mode, layout, expected);
        }
    }
}
