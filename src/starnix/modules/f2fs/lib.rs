// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Read-only F2FS module for Starnix.
//!
//! Mounts an F2FS volume that lives on a Fuchsia-hosted block device (a `RemoteBlockDevice`, i.e.
//! `/dev/block/<name>` for a partition that fshost routes to the container) using the
//! `f2fs_reader` library. Only read-only mounts are supported, and the device is never written:
//! there is no roll-forward recovery, no orphan purge and no checkpoint. This makes it safe to
//! mount factory-provisioned partitions such as an Android device's `persist` partition, which
//! holds per-unit calibration data.
//!
//! Regular files are read into a VMO on first open. This is intended for small files; files larger
//! than `MAX_FILE_SIZE` cannot be opened.

#![recursion_limit = "256"]

use anyhow::{Error, bail, ensure};
use async_trait::async_trait;
use f2fs_reader::{AdviseFlags, BLOCK_SIZE, F2fsReader, FileType, Inode, XattrIndex};
use fs_args::MountParams;
use fuchsia_runtime::UtcInstant;
use starnix_core::fs::sysfs::BlockDeviceInfo;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::task::CurrentTask;
use starnix_core::vfs::{
    CacheMode, DEFAULT_BYTES_PER_BLOCK, DirEntry, DirectoryEntryType, DirentSink, FileObject,
    FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode, FsNodeFlags,
    FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, MemoryRegularFile, SeekTarget,
    SymlinkTarget, XattrOp, XattrStorage, default_seek, emit_dotdot, fileops_impl_directory,
    fileops_impl_noop_sync, fs_node_impl_dir_readonly, fs_node_impl_not_dir, fs_node_impl_symlink,
    fs_node_impl_xattr_delegate,
};
use starnix_logging::{impossible_error, log_info, log_warn};
use starnix_modules_remote_block_device::{RemoteBlockDevice, RemoteBlockDeviceRegistry};
use starnix_sync::{F2fsReaderLock, LockDepMutex};
use starnix_types::vfs::default_statfs;
use starnix_uapi::device_id::BLOCK_EXTENDED_MAJOR;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{F2FS_SUPER_MAGIC, errno, error, ino_t, off_t, statfs};
use std::future::Future;
use std::ops::Range;
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll, Waker};
use storage_device::buffer::{BufferFuture, BufferRef, MutableBufferRef};
use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
use storage_device::{Device, ReadOptions, WriteOptions};

/// Number of synthetic directory entries (`"."` and `".."`) emitted by `emit_dotdot`.
/// `f2fs_reader` does not return the on-disk `"."` and `".."` entries.
const DOT_DOTDOT_OFFSET: off_t = 2;

/// Largest regular file that can be opened. Files are read into memory on open.
const MAX_FILE_SIZE: u64 = 64 * 1024 * 1024;

/// Size of the transfer buffer heap. `f2fs_reader` reads a whole segment (2 MiB) per checkpoint
/// pack at mount time and up to 16 blocks of readahead afterwards.
const TRANSFER_HEAP_SIZE: usize = 8 * 1024 * 1024;

/// Synchronous, block-aligned reads from the device that holds the filesystem.
trait BlockReader: Send + Sync {
    /// Fills `buf` with the bytes at `offset`. Both are multiples of `BLOCK_SIZE`.
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error>;

    /// Size of the device in bytes.
    fn size(&self) -> u64;
}

impl BlockReader for RemoteBlockDevice {
    fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
        RemoteBlockDevice::read(self, offset, buf)
    }

    fn size(&self) -> u64 {
        BlockDeviceInfo::size(self).map(|size| size as u64).unwrap_or(0)
    }
}

/// Read-only `storage_device::Device` that `f2fs_reader` uses to read the filesystem.
struct ReadOnlyDevice {
    reader: Arc<dyn BlockReader>,
    allocator: BufferAllocator,
    block_count: u64,
}

impl ReadOnlyDevice {
    fn new(reader: Arc<dyn BlockReader>) -> Self {
        let block_count = reader.size() / BLOCK_SIZE as u64;
        let allocator = BufferAllocator::new(
            const { storage_units::BlockSize::new(BLOCK_SIZE as u64).unwrap() },
            // `ReadOnlyDevice` never shares this transfer VMO with a block driver, so enable the
            // direct-slice path to avoid per-read bounce copies.
            BufferSource::new_trusted(TRANSFER_HEAP_SIZE),
        );
        Self { reader, allocator, block_count }
    }
}

#[async_trait]
impl Device for ReadOnlyDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.allocator.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        BLOCK_SIZE as u32
    }

    fn block_count(&self) -> u64 {
        self.block_count
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        mut buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        ensure!(
            offset % BLOCK_SIZE as u64 == 0 && buffer.len() % BLOCK_SIZE == 0,
            "Unaligned read"
        );
        ensure!(offset + buffer.len() as u64 <= self.size(), "Reading past end of device");
        if let Some(slice) = buffer.try_as_mut_slice() {
            self.reader.read(offset, slice)
        } else {
            let mut data = vec![0u8; buffer.len()];
            self.reader.read(offset, &mut data)?;
            buffer.copy_from_slice(&data);
            Ok(())
        }
    }

    async fn write_with_opts(
        &self,
        _offset: u64,
        _buffer: BufferRef<'_>,
        _write_opts: WriteOptions,
    ) -> Result<(), Error> {
        bail!("Read-only device")
    }

    async fn trim(&self, _range: Range<u64>) -> Result<(), Error> {
        bail!("Read-only device")
    }

    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }

    async fn flush(&self) -> Result<(), Error> {
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn supports_trim(&self) -> bool {
        false
    }
}

/// Runs a `f2fs_reader` future to completion on the calling thread.
///
/// `F2fsReaderLock` serializes all `F2fsReader` calls so concurrent threads cannot race
/// `BlockCache` eviction or exhaust the shared `TRANSFER_HEAP_SIZE` allocator; a single call holds
/// only a bounded number of buffers (e.g. a 64 KiB readahead buffer plus metadata blocks). Device
/// reads complete synchronously, so a single poll suffices. This deliberately does not use
/// `futures::executor::block_on`, because `RemoteBlockDevice::read` uses it internally and nested
/// `block_on` calls panic.
fn run_sync<T>(future: impl Future<Output = Result<T, Error>>) -> Result<T, Errno> {
    let mut future = std::pin::pin!(future);
    match future.as_mut().poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(result) => result.map_err(|e| errno!(EIO, e)),
        Poll::Pending => error!(EIO, "f2fs: I/O did not complete synchronously"),
    }
}

/// Starnix `FileSystemOps` implementation for a read-only F2FS volume.
pub struct F2fsFileSystem {
    reader: LockDepMutex<F2fsReader, F2fsReaderLock>,
    root_ino: u32,
    /// Cached from the superblock so `statfs` does not need to acquire `F2fsReaderLock`.
    block_count: u64,
}

impl F2fsFileSystem {
    fn open(reader: Arc<dyn BlockReader>) -> Result<Self, Errno> {
        let device = Arc::new(ReadOnlyDevice::new(reader));
        let reader = run_sync(F2fsReader::open_device(device.clone()))?;
        // Reclaim pages committed for checkpoint loading (2 MiB per pack) once open completes.
        device.allocator.clean_transfer_buffer();
        let root_ino = reader.root_ino();
        let block_count = reader.superblock().block_count;
        Ok(Self { reader: LockDepMutex::new(reader), root_ino, block_count })
    }

    fn read_inode(&self, ino: u32) -> Result<Box<Inode>, Errno> {
        let reader = self.reader.lock();
        run_sync(reader.read_inode(ino))
    }

    /// Mounts the F2FS volume on the block device at `options.source`. Only read-only mounts of
    /// Fuchsia-hosted block devices (`RemoteBlockDevice`) are supported.
    pub fn new_fs(
        current_task: &CurrentTask,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();
        let source = current_task.open_file(options.source.as_ref(), OpenFlags::RDONLY)?;
        let (mode, rdev) = {
            let info = source.node().info();
            (info.mode, info.rdev)
        };
        if !mode.is_blk() {
            return error!(ENOTBLK);
        }
        if rdev.major() != BLOCK_EXTENDED_MAJOR {
            log_warn!("f2fs: {:?} is not a Fuchsia-hosted block device", options.source);
            return error!(ENODEV);
        }
        let device = kernel.expando.get::<RemoteBlockDeviceRegistry>().open(rdev.minor())?;

        // Check `RDONLY` after validating the source device so invalid sources return
        // `ENOENT`/`ENOTBLK`/`ENODEV` rather than `EROFS`, matching Linux `mount_bdev`.
        if !options.flags.load(Ordering::Relaxed).contains(FileSystemFlags::RDONLY) {
            log_warn!("f2fs: only read-only mounts are supported (source={:?})", options.source);
            return error!(EROFS);
        }

        let fs_ops = Self::open(device)?;
        let root_ino = fs_ops.root_ino;
        let root_inode = fs_ops.read_inode(root_ino)?;
        let root_info = fs_node_info(&root_inode);
        if !root_info.mode.is_dir() {
            log_warn!("f2fs: root inode {root_ino} is not a directory ({:?})", root_info.mode);
            return error!(EIO);
        }
        let root = F2fsDirectory::new(F2fsNode::new(&root_inode));
        log_info!("mounting f2fs read-only source={:?}", options.source);
        let fs =
            FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), fs_ops, options)?;
        fs.create_root_with_info(root_ino as ino_t, root, root_info);
        Ok(fs)
    }
}

impl FileSystemOps for F2fsFileSystem {
    fn name(&self) -> &'static FsStr {
        "f2fs".into()
    }

    fn is_storage_backed(&self) -> bool {
        true
    }

    fn uses_external_node_ids(&self) -> bool {
        true
    }

    fn can_cache_negative_dentries(&self) -> bool {
        true
    }

    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        let mut stat = default_statfs(F2FS_SUPER_MAGIC);
        stat.f_bsize = BLOCK_SIZE as i64;
        stat.f_frsize = BLOCK_SIZE as i64;
        // The volume is read-only, so free block and inode counts stay at 0.
        stat.f_blocks = self.block_count.try_into().unwrap_or(i64::MAX);
        Ok(stat)
    }

    fn reconfigure(
        &self,
        _current_task: &CurrentTask,
        new_flags: FileSystemFlags,
        _params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        if !new_flags.contains(FileSystemFlags::RDONLY) {
            return error!(EROFS);
        }
        Ok(new_flags)
    }
}

/// Converts F2FS inode metadata into Starnix's `FsNodeInfo`.
fn fs_node_info(inode: &Inode) -> FsNodeInfo {
    // `InodeHeader` is packed, so copy fields out before using them.
    let header = &inode.header;
    let mode = header.mode;
    let (uid, gid, links, size, i_blocks) =
        (header.uid, header.gid, header.links, header.size, header.block_size);
    let time = |secs: i64, nanos: u32| {
        UtcInstant::from_nanos(secs.saturating_mul(1_000_000_000).saturating_add(nanos as i64))
    };
    FsNodeInfo {
        mode: FileMode::from_bits(mode.bits().into()),
        link_count: links as usize,
        uid,
        gid,
        size: size as usize,
        blksize: BLOCK_SIZE,
        // `i_blocks` counts F2FS blocks including the inode block itself. `st_blocks` is in
        // 512-byte (`DEFAULT_BYTES_PER_BLOCK`) units.
        blocks: (i_blocks.saturating_sub(1) as usize)
            .saturating_mul(BLOCK_SIZE / DEFAULT_BYTES_PER_BLOCK),
        time_status_change: time(header.ctime, header.ctime_nanos),
        time_access: time(header.atime, header.atime_nanos),
        time_modify: time(header.mtime, header.mtime_nanos),
        ..Default::default()
    }
}

/// Returns the Linux name of an F2FS extended attribute, or `None` for attributes that F2FS uses
/// internally (encryption context, verity descriptor, ...) or stores in a non-standard format
/// (POSIX ACLs).
fn xattr_name(index: XattrIndex, name: &[u8]) -> Option<Vec<u8>> {
    let prefix: &[u8] = match index {
        XattrIndex::User => b"user.",
        XattrIndex::Trusted => b"trusted.",
        XattrIndex::Security => b"security.",
        _ => return None,
    };
    let mut full_name = prefix.to_vec();
    full_name.extend_from_slice(name);
    Some(full_name)
}

/// State shared by every kind of F2FS node.
struct F2fsNode {
    ino: u32,
    encrypted: bool,
    xattrs: Vec<(Vec<u8>, Box<[u8]>)>,
}

impl F2fsNode {
    fn new(inode: &Inode) -> Self {
        let advise_flags = inode.header.advise_flags;
        let xattrs = inode
            .xattr
            .iter()
            .filter_map(|x| xattr_name(x.index, &x.name).map(|name| (name, x.value.clone())))
            .collect();
        Self {
            ino: inode.footer.ino,
            encrypted: advise_flags.contains(AdviseFlags::Encrypted),
            xattrs,
        }
    }

    /// Files and directories encrypted with fscrypt can't be read: no keys are ever added.
    fn check_not_encrypted(&self) -> Result<(), Errno> {
        if self.encrypted { error!(ENOKEY) } else { Ok(()) }
    }
}

impl XattrStorage for F2fsNode {
    fn list_xattrs(&self) -> Result<Vec<FsString>, Errno> {
        Ok(self.xattrs.iter().map(|(name, _)| name.clone().into()).collect())
    }

    fn get_xattr(&self, name: &FsStr) -> Result<Box<[u8]>, Errno> {
        self.xattrs
            .iter()
            .find(|(n, _)| n.as_slice() == &**name)
            .map(|(_, value)| value.clone())
            .ok_or_else(|| errno!(ENODATA))
    }

    fn set_xattr(&self, _name: &FsStr, _value: &[u8], _op: XattrOp) -> Result<(), Errno> {
        error!(EROFS)
    }

    fn remove_xattr(&self, _name: &FsStr) -> Result<(), Errno> {
        error!(EROFS)
    }
}

/// A cached directory entry.
struct F2fsDirEntry {
    ino: u32,
    entry_type: DirectoryEntryType,
    name: Vec<u8>,
}

fn directory_entry_type(file_type: FileType) -> DirectoryEntryType {
    match file_type {
        FileType::Unknown => DirectoryEntryType::UNKNOWN,
        FileType::RegularFile => DirectoryEntryType::REG,
        FileType::Directory => DirectoryEntryType::DIR,
        FileType::CharDevice => DirectoryEntryType::CHR,
        FileType::BlockDevice => DirectoryEntryType::BLK,
        FileType::Fifo => DirectoryEntryType::FIFO,
        FileType::Socket => DirectoryEntryType::SOCK,
        FileType::Symlink => DirectoryEntryType::LNK,
    }
}

/// Directory state shared by the node and its open file descriptions.
struct F2fsDirState {
    node: F2fsNode,
    /// The volume is read-only, so the entries are read once and cached.
    entries: OnceLock<Vec<F2fsDirEntry>>,
}

impl F2fsDirState {
    fn entries(&self, fs_ops: &F2fsFileSystem) -> Result<&[F2fsDirEntry], Errno> {
        if let Some(entries) = self.entries.get() {
            return Ok(entries);
        }
        self.node.check_not_encrypted()?;
        let entries = {
            let reader = fs_ops.reader.lock();
            run_sync(reader.readdir(self.node.ino))?
        }
        .into_iter()
        .map(|e| F2fsDirEntry {
            ino: e.ino,
            entry_type: directory_entry_type(e.file_type),
            name: e.raw_filename,
        })
        .collect();
        // If another thread raced to fill `self.entries`, use the winning value.
        let _ = self.entries.set(entries);
        Ok(self.entries.get().unwrap())
    }
}

struct F2fsDirectory {
    inner: Arc<F2fsDirState>,
}

impl F2fsDirectory {
    fn new(node: F2fsNode) -> Self {
        Self { inner: Arc::new(F2fsDirState { node, entries: OnceLock::new() }) }
    }
}

impl FsNodeOps for F2fsDirectory {
    fs_node_impl_dir_readonly!();
    fs_node_impl_xattr_delegate!(self, self.inner.node);

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(F2fsDirFileObject { dir: self.inner.clone() }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let fs = entry.node.fs();
        let fs_ops = fs.downcast_ops::<F2fsFileSystem>().unwrap();
        let ino = self
            .inner
            .entries(fs_ops)?
            .iter()
            .find(|e| e.name.as_slice() == name)
            .ok_or_else(|| errno!(ENOENT, name))?
            .ino;
        fs.get_or_create_node(ino as ino_t, || {
            let inode = fs_ops.read_inode(ino)?;
            let info = fs_node_info(&inode);
            let node = F2fsNode::new(&inode);
            let ops: Box<dyn FsNodeOps> = if info.mode.is_dir() {
                Box::new(F2fsDirectory::new(node))
            } else if info.mode.is_reg() {
                Box::new(F2fsFile { inner: node, memory: OnceLock::new() })
            } else if info.mode.is_lnk() {
                Box::new(F2fsSymlink { inner: node, target: OnceLock::new() })
            } else {
                // `f2fs_reader` does not expose the device number of device nodes, and Android
                // `persist` partitions don't contain device nodes, FIFOs or sockets.
                log_warn!("f2fs: unsupported file type {:?} (ino {ino})", info.mode);
                return error!(EOPNOTSUPP);
            };
            Ok(FsNode::new_uncached(ino as ino_t, ops, &fs, info, FsNodeFlags::empty()))
        })
    }
}

struct F2fsDirFileObject {
    dir: Arc<F2fsDirState>,
}

impl FileOps for F2fsDirFileObject {
    fileops_impl_directory!();
    fileops_impl_noop_sync!();

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        default_seek(current_offset, target, || error!(EINVAL))
    }

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        emit_dotdot(file, sink)?;

        let fs = file.node().fs();
        let fs_ops = fs.downcast_ops::<F2fsFileSystem>().unwrap();
        let entries = self.dir.entries(fs_ops)?;
        let start = (sink.offset() - DOT_DOTDOT_OFFSET) as usize;
        for (i, entry) in entries.iter().enumerate().skip(start) {
            sink.add(
                entry.ino as ino_t,
                i as off_t + DOT_DOTDOT_OFFSET + 1,
                entry.entry_type,
                entry.name.as_slice().into(),
            )?;
        }
        Ok(())
    }
}

/// Strips `zx::Rights::WRITE` from a VMO so cached file memory is enforced read-only and
/// `MemoryRegularFile::get_memory` can clone the `Arc` without duplicating the handle.
fn strip_write_right(vmo: zx::Vmo) -> Result<zx::Vmo, Errno> {
    let info = vmo.basic_info().map_err(impossible_error)?;
    vmo.replace_handle(info.rights - zx::Rights::WRITE).map_err(impossible_error)
}

/// Reads the whole contents of the regular file `inode` into a read-only VMO.
fn read_file_memory(fs_ops: &F2fsFileSystem, inode: &Inode) -> Result<MemoryObject, Errno> {
    let size = inode.header.size;
    if size > MAX_FILE_SIZE {
        return error!(EFBIG);
    }
    let vmo = zx::Vmo::create(size).map_err(|_| errno!(ENOMEM))?;
    if let Some(data) = &inode.inline_data {
        vmo.write(data, 0).map_err(|_| errno!(EIO))?;
    } else {
        let block_count = size.div_ceil(BLOCK_SIZE as u64) as u32;
        for extent in inode.data_blocks() {
            if extent.logical_block_num >= block_count {
                break;
            }
            let end = extent.logical_block_num.saturating_add(extent.length).min(block_count);
            for block in extent.logical_block_num..end {
                // Lock per block so `vmo.write` does not hold `F2fsReaderLock`.
                let data = {
                    let reader = fs_ops.reader.lock();
                    run_sync(reader.read_data(inode, block))?
                };
                let Some(data) = data else {
                    continue;
                };
                let offset = block as u64 * BLOCK_SIZE as u64;
                let len = std::cmp::min(data.len() as u64, size - offset) as usize;
                vmo.write(&data[..len], offset).map_err(|_| errno!(EIO))?;
            }
        }
    }
    Ok(MemoryObject::from(strip_write_right(vmo)?).with_zx_name(b"starnix:f2fs"))
}

struct F2fsFile {
    inner: F2fsNode,
    /// The file contents, read on the first open.
    memory: OnceLock<Arc<MemoryObject>>,
}

impl FsNodeOps for F2fsFile {
    fs_node_impl_not_dir!();
    fs_node_impl_xattr_delegate!(self, self.inner);

    fn create_file_ops(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        if flags.can_write() {
            return error!(EROFS);
        }
        let memory = if let Some(memory) = self.memory.get() {
            memory.clone()
        } else {
            self.inner.check_not_encrypted()?;
            let fs = node.fs();
            let fs_ops = fs.downcast_ops::<F2fsFileSystem>().unwrap();
            let inode = fs_ops.read_inode(self.inner.ino)?;
            let memory = Arc::new(read_file_memory(fs_ops, &inode)?);
            // If another thread raced to fill `self.memory`, use the winning value.
            let _ = self.memory.set(memory);
            self.memory.get().unwrap().clone()
        };
        Ok(Box::new(MemoryRegularFile::new(memory)))
    }
}

struct F2fsSymlink {
    inner: F2fsNode,
    /// The link target, read on the first `readlink`.
    target: OnceLock<FsString>,
}

impl FsNodeOps for F2fsSymlink {
    fs_node_impl_symlink!();
    fs_node_impl_xattr_delegate!(self, self.inner);

    fn readlink(&self, node: &FsNode, _current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        if let Some(target) = self.target.get() {
            return Ok(SymlinkTarget::Path(target.clone()));
        }
        self.inner.check_not_encrypted()?;
        let fs = node.fs();
        let fs_ops = fs.downcast_ops::<F2fsFileSystem>().unwrap();
        let inode = fs_ops.read_inode(self.inner.ino)?;
        let target: FsString = {
            let reader = fs_ops.reader.lock();
            run_sync(reader.read_symlink(&inode))?
        }
        .to_vec()
        .into();
        let _ = self.target.set(target.clone());
        Ok(SymlinkTarget::Path(target))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fidl::endpoints::RequestStream;
    use fidl_fuchsia_storage_block::BlockMarker;
    use starnix_core::mm::ProtectionFlags;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::VecOutputBuffer;
    use starnix_core::vfs::{DirEntryHandle, MountInfo};
    use starnix_modules_remote_block_device::remote_block_device_init;
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use vmo_backed_block_server::VmoBackedServer;

    /// A `BlockReader` over an in-memory image.
    struct MemoryBlockReader(Vec<u8>);

    impl BlockReader for MemoryBlockReader {
        fn read(&self, offset: u64, buf: &mut [u8]) -> Result<(), Error> {
            let start = offset as usize;
            ensure!(start + buf.len() <= self.0.len(), "read past end");
            buf.copy_from_slice(&self.0[start..start + buf.len()]);
            Ok(())
        }

        fn size(&self) -> u64 {
            self.0.len() as u64
        }
    }

    struct TestDirentSink {
        offset: off_t,
        max_entries: Option<usize>,
        entries: Vec<(FsString, DirectoryEntryType)>,
    }

    impl TestDirentSink {
        fn new(offset: off_t, max_entries: Option<usize>) -> Self {
            Self { offset, max_entries, entries: Vec::new() }
        }
    }

    impl DirentSink for TestDirentSink {
        fn add(
            &mut self,
            _inode_num: ino_t,
            offset: off_t,
            entry_type: DirectoryEntryType,
            name: &FsStr,
        ) -> Result<(), Errno> {
            if let Some(max) = self.max_entries
                && self.entries.len() >= max
            {
                return error!(ENOSPC);
            }
            self.offset = offset;
            self.entries.push((name.to_owned(), entry_type));
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    /// Loads the uncompressed `f2fs_reader` test image bytes
    /// (see //src/storage/f2fs_reader/scripts/mk_test_img.sh).
    fn load_test_image() -> Vec<u8> {
        let compressed =
            std::fs::read("/pkg/testdata/f2fs.img.zst").expect("failed to read f2fs image");
        zstd::bulk::decompress(&compressed, 256 * 1024 * 1024)
            .expect("failed to decompress f2fs image")
    }

    fn open_test_image() -> F2fsFileSystem {
        F2fsFileSystem::open(Arc::new(MemoryBlockReader(load_test_image()))).expect("open")
    }

    /// Serves `image` via `VmoBackedServer`, registers it with `RemoteBlockDeviceRegistry`, and
    /// creates a matching block device node at `/{name}`.
    fn register_block_device(
        current_task: &CurrentTask,
        name: &str,
        minor: u32,
        image: Vec<u8>,
    ) -> FsString {
        let kernel = current_task.kernel();
        let block_count = (image.len() / BLOCK_SIZE) as u64;
        let server = VmoBackedServer::new(block_count, BLOCK_SIZE as u32, &image)
            .expect("VmoBackedServer::new");
        drop(image);
        let (client, server_end) = fidl::endpoints::create_endpoints::<BlockMarker>();
        std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let _ = server.serve(server_end.into_stream().cast_stream()).await;
            });
        });
        kernel
            .expando
            .get::<RemoteBlockDeviceRegistry>()
            .create_remote_block_device(kernel, name, client)
            .expect("create_remote_block_device");
        let path: FsString = format!("/{name}").into();
        current_task
            .fs()
            .root()
            .create_node(
                current_task,
                name.into(),
                mode!(IFBLK, 0o600),
                DeviceId::new(BLOCK_EXTENDED_MAJOR, minor),
            )
            .expect("create block device node");
        path
    }

    fn mount_options(source: &FsStr, flags: FileSystemFlags) -> FileSystemOptions {
        FileSystemOptions {
            source: source.to_owned().into(),
            flags: flags.into(),
            params: MountParams::default(),
        }
    }

    fn lookup_entry(
        current_task: &CurrentTask,
        fs: &FileSystemHandle,
        path: &str,
    ) -> Result<DirEntryHandle, Errno> {
        let mount = MountInfo::detached();
        let mut entry = fs.root().clone();
        for name in path.split('/').filter(|n| !n.is_empty()) {
            entry = entry.component_lookup(current_task, &mount, name.into())?;
        }
        Ok(entry)
    }

    fn lookup(fs: &F2fsFileSystem, path: &str) -> Box<Inode> {
        let mut ino = fs.root_ino;
        for name in path.split('/').filter(|n| !n.is_empty()) {
            let dir = F2fsDirectory::new(F2fsNode::new(&fs.read_inode(ino).expect("read_inode")));
            ino = dir
                .inner
                .entries(fs)
                .expect("entries")
                .iter()
                .find(|e| e.name.as_slice() == name.as_bytes())
                .unwrap_or_else(|| panic!("{name} not found"))
                .ino;
        }
        fs.read_inode(ino).expect("read_inode")
    }

    fn read_contents(fs: &F2fsFileSystem, path: &str) -> Vec<u8> {
        let inode = lookup(fs, path);
        let memory = read_file_memory(fs, &inode).expect("read_file_memory");
        let mut data = vec![0u8; inode.header.size as usize];
        memory.read(&mut data, 0).expect("read");
        data
    }

    #[::fuchsia::test]
    fn test_readdir_root() {
        let fs = open_test_image();
        let root = F2fsDirectory::new(F2fsNode::new(&fs.read_inode(fs.root_ino).expect("root")));
        let names: Vec<_> = root
            .inner
            .entries(&fs)
            .expect("entries")
            .iter()
            .map(|e| String::from_utf8(e.name.clone()).unwrap())
            .collect();
        assert_eq!(
            names,
            ["a", "large_dir", "large_dir2", "sparse.dat", "verity", "fscrypt", "large_zero"]
        );
        assert_eq!(root.inner.entries(&fs).unwrap()[0].entry_type, DirectoryEntryType::DIR);
    }

    #[::fuchsia::test]
    fn test_read_inline_file() {
        let fs = open_test_image();
        assert_eq!(read_contents(&fs, "/a/b/c/inlined"), b"inline_data\n");
    }

    #[::fuchsia::test]
    fn test_read_regular_file() {
        let fs = open_test_image();
        let data = read_contents(&fs, "/a/b/c/regular");
        assert_eq!(data.len(), 8 * BLOCK_SIZE + 8);
        assert!(data[..8 * BLOCK_SIZE].iter().all(|b| *b == 0));
        assert_eq!(&data[8 * BLOCK_SIZE..], b"01234567");
    }

    #[::fuchsia::test]
    fn test_node_info() {
        let fs = open_test_image();
        let info = fs_node_info(&lookup(&fs, "/a/b/c/chowned"));
        assert!(info.mode.is_reg());
        assert_eq!((info.uid, info.gid), (999, 999));
        assert_eq!(info.size, 0);

        let info = fs_node_info(&lookup(&fs, "/a/b/c/regular"));
        // 9 data blocks + 1 xattr node block (for >200B user.large), in 512-byte units.
        // `regular` also has a hard link.
        assert_eq!(info.blocks, 10 * 8);
        assert_eq!(info.link_count, 2);

        assert!(fs_node_info(&lookup(&fs, "/a/b/c/symlink")).mode.is_lnk());
        assert!(fs_node_info(&lookup(&fs, "/a")).mode.is_dir());
    }

    #[::fuchsia::test]
    fn test_symlink() {
        let fs = open_test_image();
        let inode = lookup(&fs, "/a/b/c/symlink");
        let target = {
            let reader = fs.reader.lock();
            run_sync(reader.read_symlink(&inode)).expect("read_symlink")
        };
        assert_eq!(&*target, b"regular");
    }

    #[::fuchsia::test]
    fn test_xattrs() {
        let fs = open_test_image();
        let node = F2fsNode::new(&lookup(&fs, "/sparse.dat"));
        let names = node.list_xattrs().expect("list_xattrs");
        assert_eq!(names.len(), 7);
        assert_eq!(names[0], FsString::from("user.a"));
        assert_eq!(&*node.get_xattr("user.a".into()).expect("get_xattr"), b"value");
        assert_eq!(node.get_xattr("user.missing".into()), error!(ENODATA));
        assert_eq!(node.set_xattr("user.a".into(), b"x", XattrOp::Set), error!(EROFS));
        assert_eq!(node.remove_xattr("user.a".into()), error!(EROFS));
    }

    #[::fuchsia::test]
    fn test_xattr_name() {
        assert_eq!(
            xattr_name(XattrIndex::Security, b"selinux"),
            Some(b"security.selinux".to_vec())
        );
        assert_eq!(xattr_name(XattrIndex::User, b"a"), Some(b"user.a".to_vec()));
        assert_eq!(xattr_name(XattrIndex::Encryption, b"c"), None);
        assert_eq!(xattr_name(XattrIndex::Verity, b"v"), None);
        assert_eq!(xattr_name(XattrIndex::PosixAclAccess, b""), None);
    }

    #[::fuchsia::test]
    fn test_encrypted_without_key() {
        let fs = open_test_image();
        let dir = F2fsDirectory::new(F2fsNode::new(&lookup(&fs, "/fscrypt")));
        assert_eq!(dir.inner.entries(&fs).err(), Some(errno!(ENOKEY)));
    }

    #[::fuchsia::test]
    fn test_read_only_device_operations() {
        let device = ReadOnlyDevice::new(Arc::new(MemoryBlockReader(vec![0; BLOCK_SIZE * 2])));
        let mut buffer =
            run_sync(async { Ok::<_, Error>(device.allocate_buffer(BLOCK_SIZE).await) }).unwrap();
        assert!(buffer.try_as_mut_slice().is_some());
        assert!(run_sync(device.write(0, buffer.as_ref())).is_err());
        assert!(run_sync(device.trim(0..BLOCK_SIZE as u64)).is_err());
        assert!(device.is_read_only());
        assert!(!device.supports_trim());

        let mut unaligned =
            run_sync(async { Ok::<_, Error>(device.allocate_buffer(BLOCK_SIZE).await) }).unwrap();
        assert!(run_sync(device.read(1, unaligned.as_mut())).is_err());
        assert!(run_sync(device.read(0, unaligned.as_mut().subslice_mut(0..1))).is_err());

        let mut oob =
            run_sync(async { Ok::<_, Error>(device.allocate_buffer(BLOCK_SIZE * 3).await) })
                .unwrap();
        assert!(run_sync(device.read(0, oob.as_mut())).is_err());
        assert!(run_sync(device.read(BLOCK_SIZE as u64 * 2, unaligned.as_mut())).is_err());
        drop(unaligned);
        drop(oob);
        drop(buffer);
        device.allocator.clean_transfer_buffer();
    }

    #[::fuchsia::test]
    async fn test_vfs_mount_and_operations() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            remote_block_device_init(kernel);

            // Invalid sources fail with ENOENT/ENOTBLK/ENODEV even without RDONLY.
            let root = current_task.fs().root();
            root.create_node(current_task, "not_blk".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create regular file");
            root.create_node(
                current_task,
                "other_blk".into(),
                mode!(IFBLK, 0o600),
                DeviceId::new(7, 0),
            )
            .expect("create non-remote block device");
            for flags in [FileSystemFlags::empty(), FileSystemFlags::RDONLY] {
                assert_eq!(
                    F2fsFileSystem::new_fs(current_task, mount_options("/missing".into(), flags))
                        .map(|_| ()),
                    error!(ENOENT)
                );
                assert_eq!(
                    F2fsFileSystem::new_fs(current_task, mount_options("/not_blk".into(), flags))
                        .map(|_| ()),
                    error!(ENOTBLK)
                );
                assert_eq!(
                    F2fsFileSystem::new_fs(current_task, mount_options("/other_blk".into(), flags))
                        .map(|_| ()),
                    error!(ENODEV)
                );
            }

            let image = load_test_image();
            let dev_path = register_block_device(current_task, "f2fs_test", 0, image);

            // Read-write mount on a valid remote block device is rejected with EROFS.
            assert_eq!(
                F2fsFileSystem::new_fs(
                    current_task,
                    mount_options(dev_path.as_ref(), FileSystemFlags::empty()),
                )
                .map(|_| ()),
                error!(EROFS)
            );

            // End-to-end read-only mount.
            let fs = F2fsFileSystem::new_fs(
                current_task,
                mount_options(dev_path.as_ref(), FileSystemFlags::RDONLY),
            )
            .expect("mount f2fs read-only");
            let fs_ops = fs.downcast_ops::<F2fsFileSystem>().expect("downcast F2fsFileSystem");
            assert!(fs_ops.is_storage_backed());
            assert!(fs_ops.can_cache_negative_dentries());
            assert!(fs_ops.uses_external_node_ids());

            // `reconfigure`: rw remount rejected, ro remount accepted.
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default()),
                error!(EROFS)
            );
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default()),
                Ok(FileSystemFlags::RDONLY)
            );

            // `statfs`: reports block size and cached block count.
            let stat = fs.statfs(current_task).expect("statfs");
            assert_eq!(stat.f_type, F2FS_SUPER_MAGIC as i64);
            assert_eq!(stat.f_bsize, BLOCK_SIZE as i64);
            assert_eq!(stat.f_frsize, BLOCK_SIZE as i64);
            let expected_blocks = {
                let reader = fs_ops.reader.lock();
                reader.superblock().block_count
            };
            assert_eq!(stat.f_blocks, expected_blocks.try_into().unwrap_or(i64::MAX));

            // `F2fsDirectory::lookup`: ENOENT and hard-link inode deduplication.
            assert_eq!(
                lookup_entry(current_task, &fs, "/does_not_exist").err(),
                Some(errno!(ENOENT))
            );
            let regular =
                lookup_entry(current_task, &fs, "/a/b/c/regular").expect("lookup regular");
            let hardlink =
                lookup_entry(current_task, &fs, "/a/b/c/hardlink").expect("lookup hardlink");
            assert_eq!(regular.node.ino, hardlink.node.ino);
            assert!(Arc::ptr_eq(&regular.node, &hardlink.node));

            // `F2fsDirFileObject::readdir` and `seek` (`.`/`..`, ENOSPC pagination, past EOF).
            let dir_file =
                fs.root().open_anonymous(current_task, OpenFlags::RDONLY).expect("open root dir");
            let mut full_sink = TestDirentSink::new(0, None);
            dir_file.ops().readdir(&dir_file, current_task, &mut full_sink).expect("readdir");
            let full_names: Vec<_> = full_sink.entries.iter().map(|(n, _)| n.clone()).collect();
            assert_eq!(
                full_names,
                [
                    FsString::from("."),
                    "..".into(),
                    "a".into(),
                    "large_dir".into(),
                    "large_dir2".into(),
                    "sparse.dat".into(),
                    "verity".into(),
                    "fscrypt".into(),
                    "large_zero".into(),
                ]
            );

            let mut paged_names = Vec::new();
            let mut offset = 0;
            loop {
                let mut sink = TestDirentSink::new(offset, Some(2));
                match dir_file.ops().readdir(&dir_file, current_task, &mut sink) {
                    Ok(()) => {
                        paged_names.extend(sink.entries.into_iter().map(|(n, _)| n));
                        break;
                    }
                    Err(e) => {
                        assert_eq!(e, errno!(ENOSPC));
                        assert_eq!(sink.entries.len(), 2);
                        offset = sink.offset();
                        paged_names.extend(sink.entries.into_iter().map(|(n, _)| n));
                    }
                }
            }
            assert_eq!(paged_names, full_names);
            assert_eq!(dir_file.seek(current_task, SeekTarget::Set(0)), Ok(0));
            assert_eq!(dir_file.seek(current_task, SeekTarget::Cur(3)), Ok(3));
            assert_eq!(dir_file.seek(current_task, SeekTarget::End(0)), error!(EINVAL));
            let past_eof_offset = full_names.len() as off_t + 10;
            assert_eq!(
                dir_file.seek(current_task, SeekTarget::Set(past_eof_offset)),
                Ok(past_eof_offset)
            );
            let mut empty_sink = TestDirentSink::new(past_eof_offset, None);
            dir_file.ops().readdir(&dir_file, current_task, &mut empty_sink).expect("readdir eof");
            assert!(empty_sink.entries.is_empty());

            // `F2fsFile::create_file_ops`: writable open -> EROFS, >MAX_FILE_SIZE -> EFBIG,
            // read via MemoryRegularFile, and WRITE right stripped from cached VMO.
            assert_eq!(
                regular.open_anonymous(current_task, OpenFlags::WRONLY).map(|_| ()),
                error!(EROFS)
            );
            assert_eq!(
                regular.open_anonymous(current_task, OpenFlags::RDWR).map(|_| ()),
                error!(EROFS)
            );
            let sparse = lookup_entry(current_task, &fs, "/sparse.dat").expect("lookup sparse.dat");
            assert_eq!(
                sparse.open_anonymous(current_task, OpenFlags::RDONLY).map(|_| ()),
                error!(EFBIG)
            );
            let reg_file =
                regular.open_anonymous(current_task, OpenFlags::RDONLY).expect("open regular");
            let reg_len = 8 * BLOCK_SIZE + 8;
            let mut reg_buf = VecOutputBuffer::new(reg_len);
            assert_eq!(reg_file.read(current_task, &mut reg_buf).expect("read regular"), reg_len);
            assert_eq!(&reg_buf.data()[8 * BLOCK_SIZE..], b"01234567");
            let memory =
                reg_file.get_memory(current_task, None, ProtectionFlags::READ).expect("get_memory");
            let memory2 = reg_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory 2");
            assert!(Arc::ptr_eq(&memory, &memory2));
            assert!(!memory.get_rights().contains(zx::Rights::WRITE));
            let regular_inode =
                fs_ops.read_inode(regular.node.ino as u32).expect("read regular inode");
            assert!(
                !read_file_memory(fs_ops, &regular_inode)
                    .expect("read_file_memory regular")
                    .get_rights()
                    .contains(zx::Rights::WRITE)
            );

            let inlined =
                lookup_entry(current_task, &fs, "/a/b/c/inlined").expect("lookup inlined");
            let inlined_file =
                inlined.open_anonymous(current_task, OpenFlags::RDONLY).expect("open inlined");
            let mut inlined_buf = VecOutputBuffer::new(12);
            assert_eq!(
                inlined_file.read(current_task, &mut inlined_buf).expect("read inlined"),
                12
            );
            assert_eq!(inlined_buf.data(), b"inline_data\n");

            // Sparse file with fs-verity Merkle blocks past EOF exercises hole skipping and
            // breaking once `extent.logical_block_num >= block_count`.
            let merkle_entry = lookup_entry(current_task, &fs, "/verity/merkle_layers.dat")
                .expect("lookup /verity/merkle_layers.dat");
            let merkle_file =
                merkle_entry.open_anonymous(current_task, OpenFlags::RDONLY).expect("open merkle");
            let merkle_len = 130 * BLOCK_SIZE + 3;
            let mut merkle_buf = VecOutputBuffer::new(merkle_len);
            assert_eq!(
                merkle_file.read(current_task, &mut merkle_buf).expect("read merkle"),
                merkle_len
            );
            assert_eq!(&merkle_buf.data()[..3], b"foo");
            assert!(merkle_buf.data()[3..130 * BLOCK_SIZE].iter().all(|b| *b == 0));
            assert_eq!(&merkle_buf.data()[130 * BLOCK_SIZE..], b"bar");

            // `F2fsSymlink::readlink`: inline and non-inline symlinks.
            let inline_link =
                lookup_entry(current_task, &fs, "/a/b/c/symlink").expect("lookup symlink");
            match inline_link.node.readlink(current_task).expect("readlink inline") {
                SymlinkTarget::Path(target) => assert_eq!(&*target, b"regular"),
                SymlinkTarget::Node(_) => panic!("expected SymlinkTarget::Path"),
            }
            let noinline_link = lookup_entry(current_task, &fs, "/a/b/c/noinline_symlink")
                .expect("lookup noinline_symlink");
            match noinline_link.node.readlink(current_task).expect("readlink noinline") {
                SymlinkTarget::Path(target) => assert_eq!(&*target, b"regular"),
                SymlinkTarget::Node(_) => panic!("expected SymlinkTarget::Path"),
            }

            // Encrypted file and symlink obtained via raw `reader.readdir` return ENOKEY.
            let fscrypt_entry =
                lookup_entry(current_task, &fs, "/fscrypt").expect("lookup fscrypt");
            let mut pending = vec![fscrypt_entry.node.ino as u32];
            let mut enc_file_inode = None;
            let mut enc_symlink_inode = None;
            while let Some(dir_ino) = pending.pop() {
                if enc_file_inode.is_some() && enc_symlink_inode.is_some() {
                    break;
                }
                let entries = {
                    let reader = fs_ops.reader.lock();
                    run_sync(reader.readdir(dir_ino)).expect("raw readdir encrypted dir")
                };
                for entry in entries {
                    match entry.file_type {
                        FileType::Directory => pending.push(entry.ino),
                        FileType::RegularFile if enc_file_inode.is_none() => {
                            enc_file_inode = Some(fs_ops.read_inode(entry.ino).expect("enc file"));
                        }
                        FileType::Symlink if enc_symlink_inode.is_none() => {
                            enc_symlink_inode =
                                Some(fs_ops.read_inode(entry.ino).expect("enc symlink"));
                        }
                        _ => {}
                    }
                }
            }
            let enc_file_inode = enc_file_inode.expect("found encrypted regular file");
            let enc_file_node = FsNode::new_uncached(
                enc_file_inode.footer.ino as ino_t,
                F2fsFile { inner: F2fsNode::new(&enc_file_inode), memory: OnceLock::new() },
                &fs,
                fs_node_info(&enc_file_inode),
                FsNodeFlags::empty(),
            );
            assert_eq!(
                enc_file_node
                    .ops()
                    .create_file_ops(&enc_file_node, current_task, OpenFlags::RDONLY)
                    .map(|_| ()),
                error!(ENOKEY)
            );
            let enc_symlink_inode = enc_symlink_inode.expect("found encrypted symlink");
            let enc_symlink_node = FsNode::new_uncached(
                enc_symlink_inode.footer.ino as ino_t,
                F2fsSymlink { inner: F2fsNode::new(&enc_symlink_inode), target: OnceLock::new() },
                &fs,
                fs_node_info(&enc_symlink_inode),
                FsNodeFlags::empty(),
            );
            assert_eq!(enc_symlink_node.readlink(current_task).err(), Some(errno!(ENOKEY)));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_statfs_block_count_overflow() {
        spawn_kernel_and_run(async |current_task| {
            let mut fs_ops = open_test_image();
            fs_ops.block_count = u64::MAX;
            let dummy_fs = current_task.fs().root().entry.node.fs();
            assert_eq!(
                fs_ops.statfs(&dummy_fs, current_task).expect("overflow statfs").f_blocks,
                i64::MAX
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_corrupt_root_returns_eio() {
        spawn_kernel_and_run(async |current_task| {
            remote_block_device_init(current_task.kernel());

            let (mut image, root_block_addr) = {
                let image = load_test_image();
                let fs = F2fsFileSystem::open(Arc::new(MemoryBlockReader(image))).expect("open");
                let root = fs.read_inode(fs.root_ino).expect("root inode");
                let root_block_addr = root.block_addrs[0] as usize;
                drop(fs);
                (load_test_image(), root_block_addr)
            };

            // Corrupt root inode mode to IFREG -> `new_fs` rejects with EIO instead of panicking.
            let reg_mode = (FileMode::IFREG.bits() as u16 | 0o644).to_le_bytes();
            let root_offset = root_block_addr * BLOCK_SIZE;
            image[root_offset..root_offset + 2].copy_from_slice(&reg_mode);
            let corrupt_dev = register_block_device(current_task, "f2fs_corrupt_root", 0, image);
            assert_eq!(
                F2fsFileSystem::new_fs(
                    current_task,
                    mount_options(corrupt_dev.as_ref(), FileSystemFlags::RDONLY),
                )
                .map(|_| ()),
                error!(EIO)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unsupported_node_type_returns_eopnotsupp() {
        spawn_kernel_and_run(async |current_task| {
            remote_block_device_init(current_task.kernel());

            let chowned_block_addr = {
                let fs = open_test_image();
                let chowned = lookup(&fs, "/a/b/c/chowned");
                chowned.block_addrs[0] as usize
            };

            // Patch `/a/b/c/chowned` mode to IFIFO -> `lookup` rejects with EOPNOTSUPP.
            let mut fifo_img = load_test_image();
            let fifo_mode = (FileMode::IFIFO.bits() as u16 | 0o644).to_le_bytes();
            let chowned_offset = chowned_block_addr * BLOCK_SIZE;
            fifo_img[chowned_offset..chowned_offset + 2].copy_from_slice(&fifo_mode);
            let fifo_dev = register_block_device(current_task, "f2fs_fifo", 0, fifo_img);
            let fs = F2fsFileSystem::new_fs(
                current_task,
                mount_options(fifo_dev.as_ref(), FileSystemFlags::RDONLY),
            )
            .expect("mount fifo test image");
            assert_eq!(
                lookup_entry(current_task, &fs, "/a/b/c/chowned").err(),
                Some(errno!(EOPNOTSUPP))
            );
        })
        .await;
    }
}
