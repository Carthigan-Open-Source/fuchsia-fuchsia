// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! EROFS (Enhanced Read-Only File System) module for Starnix.
//!
//! Supports two mounting modes:
//! 1. **In-process driver-mapped mode**: When the backing file supports `FileOps::get_file_token`
//!    (e.g., an EROFS image stored in an Fxblob package blob, mounted directly or via a loop
//!    device / `dm-verity`) and `fuchsia.storage.mapping.FileMapper` is available, Starnix parses
//!    EROFS metadata in-process using `erofs::ErofsFilesystem` and creates pager-backed file VMOs
//!    through a `FileSession` (`erofs::VolumeMapper`). This avoids per-operation FIDL
//!    round-trips to an external filesystem component while keeping `zx::Pager` out of
//!    `starnix_kernel` so container suspend cannot freeze pager threads and deadlock.
//! 2. **Out-of-process component fallback**: When `FileMapper` is unavailable, the source file does
//!    not provide a page-aligned `FileToken`, or `FileMapper.OpenSession` fails, Starnix falls back
//!    to the out-of-process `fuchsia.erofs.Erofs` component (`Erofs.Serve`) and mounts the served
//!    directory channel via `RemoteFs`.

#![recursion_limit = "256"]

use erofs::readers::VmoReader;
use erofs::{
    DirectoryNode, ErofsFilesystem, FileNode, FileType, Node, NodeInner, SymlinkNode, VolumeMapper,
};
use fidl_fuchsia_erofs::{ErofsMarker, ErofsServeRequest};
use fidl_fuchsia_io as fio;
use fidl_fuchsia_storage_mapping::{FileMapperMarker, FileSessionMarker};
use fs_args::MountParams;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_runtime::UtcInstant;
use starnix_core::fs::fuchsia::{RemoteFs, reject_attr_overrides};
use starnix_core::mm::ProtectionFlags;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::task::CurrentTask;
use starnix_core::vfs::{
    CacheMode, DEFAULT_BYTES_PER_BLOCK, DirEntry, DirectoryEntryType, DirentSink, FileObject,
    FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode, FsNodeFlags,
    FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, MemoryRegularFile, SeekTarget,
    SpecialNode, SymlinkTarget, ValueOrSize, default_seek, emit_dotdot, fileops_impl_directory,
    fileops_impl_noop_sync, fs_node_impl_dir_readonly, fs_node_impl_not_dir, fs_node_impl_symlink,
};
use starnix_logging::{impossible_error, log_error, log_info, log_warn};
use starnix_types::vfs::default_statfs;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{
    EROFS_SUPER_MAGIC_V1, errno, error, from_status_like_fdio, ino_t, off_t, statfs,
};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use zx::{MonotonicInstant, VmoChildOptions};

/// Caches whether the `fuchsia.storage.mapping.FileMapper` protocol is routed and active.
///
/// Because `connect_to_protocol_sync` only pipelines the channel open to `/svc`, an unrouted
/// protocol manifests as `PEER_CLOSED` on the first `FileMapper.OpenSession` call. Clearing this
/// flag on transport error avoids repeated failed connection attempts on subsequent mounts, while
/// per-file application errors (`Result::Err(zx_status)`) fall back without disabling `FileMapper`
/// globally.
static FILE_MAPPER_AVAILABLE: AtomicBool = AtomicBool::new(true);

/// Number of synthetic directory entries (`"."` and `".."`) emitted by `emit_dotdot` before
/// reading entries from `ErofsFilesystem`.
const DOT_DOTDOT_OFFSET: off_t = 2;

/// Starnix `FileSystemOps` implementation for an in-process EROFS volume.
struct ErofsFileSystem {
    /// Parsed EROFS filesystem metadata and reader over the image VMO.
    fs: Arc<ErofsFilesystem>,
    /// `FileSession` used to create driver-backed VMOs for regular files.
    mapper: VolumeMapper,
}

impl FileSystemOps for ErofsFileSystem {
    fn name(&self) -> &'static FsStr {
        "erofs".into()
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
        let mut stat = default_statfs(EROFS_SUPER_MAGIC_V1);
        let block_size = self.fs.block_size();
        stat.f_bsize = block_size as i64;
        stat.f_frsize = block_size as i64;
        // EROFS is strictly read-only, so free block/inode counts remain 0 from `default_statfs`.
        stat.f_blocks = (self.fs.total_bytes() / block_size).try_into().unwrap_or(i64::MAX);
        stat.f_files = self.fs.total_inodes().try_into().unwrap_or(i64::MAX);
        Ok(stat)
    }

    fn reconfigure(
        &self,
        _current_task: &CurrentTask,
        new_flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        if !new_flags.contains(FileSystemFlags::RDONLY) {
            return error!(EROFS);
        }
        if params.get(FsStr::new(b"uncached")).is_some() {
            return error!(EINVAL);
        }
        Ok(new_flags)
    }
}

/// Validates an on-disk EROFS `i_mode` value and converts it into a Starnix [`FileMode`].
///
/// Rejects inodes whose `FileMode::IFMT` bits are empty or do not match one of the seven POSIX
/// file types so Starnix never constructs an [`FsNode`] with an invalid mode.
fn validate_file_mode(raw_mode: u16) -> Result<FileMode, Errno> {
    let mode = FileMode::from_bits(raw_mode.into());
    match mode.fmt() {
        FileMode::IFREG
        | FileMode::IFDIR
        | FileMode::IFLNK
        | FileMode::IFCHR
        | FileMode::IFBLK
        | FileMode::IFIFO
        | FileMode::IFSOCK => Ok(mode),
        _ => error!(EIO),
    }
}

/// Converts on-disk EROFS inode metadata (`NodeInner`) into Starnix's `FsNodeInfo`.
fn fs_node_info(node: &NodeInner, block_size: u64) -> Result<FsNodeInfo, Errno> {
    let mode = validate_file_mode(node.mode())?;
    // EROFS only stores a single timestamp (mtime / build time) per inode, so all three POSIX
    // timestamps are initialized to `mtime_ns`.
    let time = UtcInstant::from_nanos(node.mtime_ns() as i64);
    let storage_size = node.storage_size(block_size);
    Ok(FsNodeInfo {
        mode,
        link_count: node.link_count() as usize,
        uid: node.uid(),
        gid: node.gid(),
        rdev: DeviceId::from_bits(node.rdev()),
        size: node.size() as usize,
        // `st_blocks` is always reported in 512-byte (`DEFAULT_BYTES_PER_BLOCK`) units.
        blksize: DEFAULT_BYTES_PER_BLOCK,
        blocks: storage_size.div_ceil(DEFAULT_BYTES_PER_BLOCK as u64) as usize,
        time_status_change: time,
        time_access: time,
        time_modify: time,
        ..Default::default()
    })
}

/// Reads a single extended attribute `name` from `erofs_node`, mapping a missing attribute to
/// `ENODATA`.
fn get_node_xattr(
    node: &FsNode,
    erofs_node: &NodeInner,
    name: &FsStr,
) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
    let fs = node.fs();
    let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
    match fs_ops.fs.get_xattr(erofs_node, name.as_ref()).map_err(|e| errno!(EIO, e))? {
        Some(val) => Ok(val.into_boxed_slice().into()),
        None => error!(ENODATA),
    }
}

/// Lists all extended attribute names on `erofs_node`.
fn list_node_xattrs(
    node: &FsNode,
    erofs_node: &NodeInner,
) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
    let fs = node.fs();
    let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
    let names = fs_ops.fs.list_xattrs(erofs_node).map_err(|e| errno!(EIO, e))?;
    Ok(names.into_iter().map(FsString::from).collect::<Vec<_>>().into())
}

/// `FsNodeOps` implementation for an EROFS directory inode.
struct ErofsDirectory {
    node: DirectoryNode,
}

impl FsNodeOps for ErofsDirectory {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(ErofsDirFileObject { node: self.node.clone() }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        // The `erofs` parser validates directory entry names as UTF-8, so any non-UTF-8 lookup
        // name cannot match an existing entry.
        let name_str = std::str::from_utf8(name.as_ref()).map_err(|_| errno!(ENOENT))?;
        let fs = entry.node.fs();
        let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
        let child_node = fs_ops
            .fs
            .lookup(&self.node, name_str)
            .map_err(|e| errno!(EIO, e))?
            .ok_or_else(|| errno!(ENOENT, name))?;
        // EROFS 64-bit node IDs (`nid`) uniquely identify inodes within the volume and are used
        // directly as Starnix inode numbers (`ino_t`).
        let nid = child_node.nid() as ino_t;
        fs.get_or_create_node(nid, || {
            let info = fs_node_info(&child_node, fs_ops.fs.block_size())?;
            let ops: Box<dyn FsNodeOps> = match child_node {
                Node::Directory(dir) if info.mode.is_dir() => {
                    Box::new(ErofsDirectory { node: dir })
                }
                Node::File(file) if info.mode.is_reg() => {
                    Box::new(ErofsFile { node: file, memory: OnceLock::new() })
                }
                Node::Special(special) if info.mode.is_special() => {
                    Box::new(ErofsSpecialNode { node: special })
                }
                Node::Symlink(symlink) if info.mode.is_lnk() => {
                    Box::new(ErofsSymlink { node: symlink, target: OnceLock::new() })
                }
                _ => return error!(EIO),
            };
            Ok(FsNode::new_uncached(nid, ops, &fs, info, FsNodeFlags::empty()))
        })
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        get_node_xattr(node, &self.node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        list_node_xattrs(node, &self.node)
    }
}

/// `FileOps` implementation for an open EROFS directory descriptor.
struct ErofsDirFileObject {
    node: DirectoryNode,
}

impl FileOps for ErofsDirFileObject {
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
        // `emit_dotdot` emits `"."` at `sink.offset() == 0` and `".."` at `sink.offset() == 1`
        // (resolving `".."` via the VFS `DirEntry` parent across mount boundaries), leaving
        // `sink.offset() >= DOT_DOTDOT_OFFSET`.
        emit_dotdot(file, sink)?;

        let fs = file.node().fs();
        let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
        let entry_offset = (sink.offset() - DOT_DOTDOT_OFFSET) as usize;

        for (i, entry) in fs_ops.fs.read_directory(&self.node).enumerate().skip(entry_offset) {
            let entry = entry.map_err(|e| errno!(EIO, e))?;
            let next_entry_offset = i + 1;
            // On-disk EROFS directories include `"."` and `".."` entries, which were already
            // emitted by `emit_dotdot` above. Skip them while still advancing
            // `next_entry_offset` so subsequent entries map to stable offsets.
            if entry.name == "." || entry.name == ".." {
                continue;
            }
            let entry_type = match entry.file_type {
                FileType::RegFile => DirectoryEntryType::REG,
                FileType::Dir => DirectoryEntryType::DIR,
                FileType::ChrDev => DirectoryEntryType::CHR,
                FileType::BlkDev => DirectoryEntryType::BLK,
                FileType::Fifo => DirectoryEntryType::FIFO,
                FileType::Sock => DirectoryEntryType::SOCK,
                FileType::Symlink => DirectoryEntryType::LNK,
                FileType::Unknown => DirectoryEntryType::UNKNOWN,
            };
            sink.add(
                entry.nid as ino_t,
                next_entry_offset as off_t + DOT_DOTDOT_OFFSET,
                entry_type,
                entry.name.as_bytes().into(),
            )?;
        }
        Ok(())
    }
}

/// `FsNodeOps` implementation for an EROFS regular file inode.
struct ErofsFile {
    node: FileNode,
    /// Lazily initialized `MemoryObject` wrapping the file's VMO, created on the first `open`
    /// (`create_file_ops`) rather than during `lookup`/`stat`.
    memory: OnceLock<Arc<MemoryObject>>,
}

impl FsNodeOps for ErofsFile {
    fs_node_impl_not_dir!();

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
            let fs = node.fs();
            let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
            let vmo = fs_ops
                .mapper
                .get_or_create_vmo(&fs_ops.fs, &self.node)
                .map_err(|status| from_status_like_fdio!(status))?;
            let memory = Arc::new(MemoryObject::from(vmo).with_zx_name(b"starnix:erofs"));
            // If another thread raced to initialize `self.memory`, use the winning `MemoryObject`.
            let _ = self.memory.set(memory);
            self.memory.get().unwrap().clone()
        };
        Ok(Box::new(MemoryRegularFile::new(memory)))
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        get_node_xattr(node, &self.node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        list_node_xattrs(node, &self.node)
    }
}

/// `FsNodeOps` implementation for an EROFS special inode (FIFO, character/block device, or
/// socket).
struct ErofsSpecialNode {
    node: erofs::SpecialNode,
}

impl FsNodeOps for ErofsSpecialNode {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        SpecialNode.create_file_ops(node, current_task, flags)
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        get_node_xattr(node, &self.node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        list_node_xattrs(node, &self.node)
    }
}

/// `FsNodeOps` implementation for an EROFS symbolic link inode.
struct ErofsSymlink {
    node: SymlinkNode,
    /// Cached symlink target string, populated on the first `readlink` call.
    target: OnceLock<FsString>,
}

impl FsNodeOps for ErofsSymlink {
    fs_node_impl_symlink!();

    fn readlink(&self, node: &FsNode, _current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        if let Some(target) = self.target.get() {
            return Ok(SymlinkTarget::Path(target.clone()));
        }
        let fs = node.fs();
        let fs_ops = fs.downcast_ops::<ErofsFileSystem>().unwrap();
        let target: FsString =
            fs_ops.fs.read_symlink(&self.node).map_err(|e| errno!(EIO, e))?.into();
        let _ = self.target.set(target.clone());
        Ok(SymlinkTarget::Path(target))
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        get_node_xattr(node, &self.node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        list_node_xattrs(node, &self.node)
    }
}

/// Mounts an EROFS filesystem from `options.source` (with optional page-aligned `fsoffset` mount
/// parameter), using in-process driver mapping via `fuchsia.storage.mapping.FileMapper` when
/// available and falling back to the out-of-process `fuchsia.erofs.Erofs` component otherwise.
pub fn new_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    let kernel = current_task.kernel();

    // EROFS is strictly read-only.
    if !options.flags.contains(FileSystemFlags::RDONLY) {
        return Err(errno!(EROFS));
    }

    if options.params.get(FsStr::new(b"casefold")).is_some()
        || options.params.get(FsStr::new(b"uncached")).is_some()
    {
        return Err(errno!(EINVAL));
    }
    reject_attr_overrides(&options)?;

    let fsoffset = options.params.get_as::<u64>(b"fsoffset")?;
    let page_size = zx::system_get_page_size() as u64;

    let source_device = current_task.open_file(options.source.as_ref(), OpenFlags::RDONLY)?;
    let memory = source_device.get_memory(current_task, None, ProtectionFlags::READ)?;
    let backing_vmo = memory
        .as_vmo()
        .ok_or_else(|| errno!(EINVAL))?
        .duplicate_handle(zx::Rights::SAME_RIGHTS)
        .map_err(impossible_error)?;

    // If `fsoffset` is non-zero, create a `SLICE` child VMO starting at `fsoffset` so that offset
    // 0 of `backing_vmo` corresponds to the start of the EROFS image for both `VmoReader` and the
    // `Erofs.Serve` fallback.
    let backing_vmo = match fsoffset {
        None => {
            log_info!("mounting erofs image source={:?}", options.source);
            backing_vmo
        }
        Some(fsoffset) if fsoffset > 0 => {
            if fsoffset % page_size != 0 {
                log_warn!("fsoffset {} is not page-aligned (page size {})", fsoffset, page_size);
                return Err(errno!(EINVAL));
            }
            let vmo_size = backing_vmo.get_size().map_err(impossible_error)?;
            let clone_len =
                vmo_size.checked_sub(fsoffset).filter(|&len| len > 0).ok_or_else(|| {
                    log_warn!("fsoffset {} exceeds or equals vmo size {}", fsoffset, vmo_size);
                    errno!(EINVAL)
                })?;
            log_info!("mounting erofs image with fsoffset={}, len={}", fsoffset, clone_len);
            backing_vmo.create_child(VmoChildOptions::SLICE, fsoffset, clone_len).map_err(|e| {
                log_error!("Failed to create child VMO slice for fsoffset {}: {:?}", fsoffset, e);
                errno!(EINVAL)
            })?
        }
        Some(_) => {
            log_info!("mounting erofs image with fsoffset of zero");
            backing_vmo
        }
    };

    // Fast path: if the source device provides a page-aligned `FileToken` for the underlying
    // Fuchsia blob and `FileMapper` is available, open a `FileSession` and serve EROFS in-process.
    if FILE_MAPPER_AVAILABLE.load(Ordering::Relaxed)
        && let Some(file_token) = source_device
            .get_file_token(current_task)
            .and_then(|t| t.add_offset(fsoffset.unwrap_or(0)))
            .ok()
            .filter(|t| t.offset % page_size == 0)
    {
        if let Ok(file_mapper) = connect_to_protocol_sync::<FileMapperMarker>() {
            let (session, session_server) =
                fidl::endpoints::create_sync_proxy::<FileSessionMarker>();
            let open_res = file_mapper.open_session(
                file_token.token,
                session_server,
                MonotonicInstant::INFINITE,
            );

            // `keep_alive` keeps the `fuchsia.io/Node.GetToken` token registered in the server's
            // VFS token registry until `FileMapper.OpenSession` has resolved it to a `VmoBlob` and
            // opened the `FileSession`.
            drop(file_token.keep_alive);
            match open_res {
                Ok(Ok(())) => {
                    let mapper = VolumeMapper::new(session, file_token.offset);
                    let reader = Arc::new(
                        VmoReader::new(Arc::new(backing_vmo)).map_err(|e| errno!(EIO, e))?,
                    );
                    let erofs_fs =
                        Arc::new(ErofsFilesystem::new(reader).map_err(|e| errno!(EINVAL, e))?);
                    let root_node = erofs_fs.root_node();
                    let root_nid = root_node.nid() as ino_t;
                    let root_info = fs_node_info(&root_node, erofs_fs.block_size())?;
                    if !root_info.mode.is_dir() {
                        return error!(EIO);
                    }
                    let fs_ops = ErofsFileSystem { fs: erofs_fs, mapper };
                    let fs = FileSystem::new(
                        kernel,
                        CacheMode::Cached(kernel.fs_cache_config()),
                        fs_ops,
                        options,
                    )?;
                    fs.create_root_with_info(
                        root_nid,
                        ErofsDirectory { node: root_node },
                        root_info,
                    );
                    return Ok(fs);
                }
                Ok(Err(_)) => {}
                Err(_) => FILE_MAPPER_AVAILABLE.store(false, Ordering::Relaxed),
            }
        } else {
            FILE_MAPPER_AVAILABLE.store(false, Ordering::Relaxed);
        }
    }

    // Fallback path: delegate serving the EROFS image to the out-of-process `fuchsia.erofs.Erofs`
    // component and mount the resulting `fuchsia.io/Directory` channel as a `RemoteFs`.
    let erofs_provider = connect_to_protocol_sync::<ErofsMarker>().map_err(|_| errno!(ENOENT))?;

    let (root_client, root_server) = fidl::endpoints::create_endpoints();
    erofs_provider
        .serve(
            ErofsServeRequest {
                backing_vmo: Some(backing_vmo),
                root: Some(root_server),
                ..Default::default()
            },
            MonotonicInstant::INFINITE,
        )
        .map_err(|e| {
            log_error!("FIDL error on Erofs.Serve: {e:?}");
            errno!(EIO)
        })?
        .map_err(|e| {
            log_error!("Erofs.Serve failed: {e:?}");
            from_status_like_fdio!(zx::Status::err_from_raw(e))
        })?;

    let (mut remotefs, root_node, info, node_id) =
        RemoteFs::new(root_client.into_channel(), fio::PERM_READABLE, &options, "erofs")?;
    remotefs.set_cache_negative_dentries(true);

    let fs =
        FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), remotefs, options)?;

    fs.create_root_with_info(node_id, root_node, info);

    Ok(fs)
}

#[cfg(test)]
mod tests {
    use super::*;
    use erofs::format::{DIRENT_SIZE, EROFS_MAGIC, INODE_SLOT_SIZE, SUPERBLOCK_OFFSET};
    use erofs::{ErofsError, InodeDataLayout};
    use fidl_fuchsia_storage_mapping::FileSessionRequest;
    use futures::TryStreamExt as _;
    use starnix_core::device::mem::mem_device_init;
    use starnix_core::testing::spawn_kernel_and_run;
    use starnix_core::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use starnix_core::vfs::{LookupContext, Namespace, NamespaceNode, SymlinkMode, WhatToMount};
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    const SYNTHETIC_BLOCK_SIZE: usize = 4096;
    const SYNTHETIC_BLOCK_SIZE_BITS: u8 = 12;
    const SYNTHETIC_META_BLOCK: u32 = 1;
    const SYNTHETIC_DIR_DATA_BLOCK: u32 = 2;
    const SYNTHETIC_TOTAL_BLOCKS: u32 = 3;
    const SYNTHETIC_ROOT_NID: u64 = 0;
    const SYNTHETIC_SUPERBLOCK_SIZE: usize = 128;
    const SYNTHETIC_SPECIAL_NODE_SIZE: u32 = 16;

    struct TestDirentSink {
        offset: off_t,
        max_entries: Option<usize>,
        entries: Vec<(String, DirectoryEntryType)>,
    }

    impl TestDirentSink {
        fn new() -> Self {
            Self { offset: 0, max_entries: None, entries: Vec::new() }
        }

        fn with_limit(offset: off_t, max_entries: usize) -> Self {
            Self { offset, max_entries: Some(max_entries), entries: Vec::new() }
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
            if let Some(max) = self.max_entries {
                if self.entries.len() >= max {
                    return error!(ENOSPC);
                }
            }
            self.offset = offset;
            self.entries.push((String::from_utf8_lossy(name.as_ref()).into_owned(), entry_type));
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    fn mount_test_erofs(
        current_task: &CurrentTask,
        create_vmo_count: Arc<AtomicUsize>,
        fail_create_vmo: bool,
    ) -> (FileSystemHandle, Arc<Namespace>) {
        mount_test_erofs_from_path(
            current_task,
            "/pkg/data/simple.erofs",
            create_vmo_count,
            fail_create_vmo,
        )
    }

    fn mount_test_erofs_from_path(
        current_task: &CurrentTask,
        image_path: &str,
        create_vmo_count: Arc<AtomicUsize>,
        fail_create_vmo: bool,
    ) -> (FileSystemHandle, Arc<Namespace>) {
        let fs =
            create_test_erofs_fs(current_task, image_path, create_vmo_count, fail_create_vmo, None);
        let ns = Namespace::new(fs.clone());
        (fs, ns)
    }

    fn create_test_erofs_fs(
        current_task: &CurrentTask,
        image_path: &str,
        create_vmo_count: Arc<AtomicUsize>,
        fail_create_vmo: bool,
        session_closed_tx: Option<mpsc::SyncSender<()>>,
    ) -> FileSystemHandle {
        let erofs_bytes = std::fs::read(image_path).expect("read erofs image");
        create_test_erofs_fs_from_bytes(
            current_task,
            &erofs_bytes,
            create_vmo_count,
            fail_create_vmo,
            session_closed_tx,
            FileSystemOptions::default(),
        )
    }

    fn create_test_erofs_fs_from_bytes(
        current_task: &CurrentTask,
        erofs_bytes: &[u8],
        create_vmo_count: Arc<AtomicUsize>,
        fail_create_vmo: bool,
        session_closed_tx: Option<mpsc::SyncSender<()>>,
        options: FileSystemOptions,
    ) -> FileSystemHandle {
        let (expected_file1, expected_photosynthesis, expected_mixed) = if fail_create_vmo {
            (Vec::new(), Vec::new(), Vec::new())
        } else {
            (
                std::fs::read("/pkg/data/simple/file1").expect("read file1"),
                std::fs::read("/pkg/data/simple/photosynthesis").expect("read photosynthesis"),
                std::fs::read("/pkg/data/simple/mixed_compression")
                    .expect("read mixed_compression"),
            )
        };

        let (session, server_end) = fidl::endpoints::create_sync_proxy::<FileSessionMarker>();
        std::thread::spawn(move || {
            let mut executor = fuchsia_async::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let mut stream = server_end.into_stream();
                let mut next_key = 1u64;
                while let Ok(Some(req)) = stream.try_next().await {
                    match req {
                        FileSessionRequest::CreateVmo { size, responder, .. } => {
                            create_vmo_count.fetch_add(1, Ordering::Relaxed);
                            if fail_create_vmo {
                                let _ = responder.send(Err(zx::Status::IO.into_raw()));
                                continue;
                            }
                            let key = next_key;
                            next_key += 1;
                            let vmo = zx::Vmo::create(size).unwrap();
                            if size == expected_file1.len() as u64 {
                                vmo.write(&expected_file1, 0).unwrap();
                            } else if size == expected_photosynthesis.len() as u64 {
                                vmo.write(&expected_photosynthesis, 0).unwrap();
                            }
                            let _ = responder.send(Ok((key, vmo)));
                        }
                        FileSessionRequest::CreateCompressedVmo { size, spec, responder } => {
                            create_vmo_count.fetch_add(1, Ordering::Relaxed);
                            if fail_create_vmo {
                                let _ = responder.send(Err(zx::Status::IO.into_raw()));
                                continue;
                            }
                            assert_eq!(spec.image_offset, 4096);
                            assert_eq!(spec.block_size, 4096);
                            assert!(spec.zmap_length > 0);
                            assert!(spec.zmap_offset >= spec.image_offset);
                            let key = next_key;
                            next_key += 1;
                            let vmo = zx::Vmo::create(size).unwrap();
                            if size == expected_mixed.len() as u64 {
                                vmo.write(&expected_mixed, 0).unwrap();
                            } else if size == expected_photosynthesis.len() as u64 {
                                vmo.write(&expected_photosynthesis, 0).unwrap();
                            } else if size == expected_file1.len() as u64 {
                                vmo.write(&expected_file1, 0).unwrap();
                            }
                            let _ = responder.send(Ok((key, vmo)));
                        }
                        FileSessionRequest::CloseVmo { .. } => {}
                        _ => unreachable!(),
                    }
                }
                if let Some(tx) = session_closed_tx {
                    let _ = tx.send(());
                }
            });
        });
        let mapper = VolumeMapper::new(session, 4096);

        let vmo = zx::Vmo::create(erofs_bytes.len() as u64).unwrap();
        vmo.write(erofs_bytes, 0).unwrap();
        let reader = Arc::new(VmoReader::new(Arc::new(vmo)).unwrap());
        let erofs_fs = Arc::new(ErofsFilesystem::new(reader).unwrap());

        let kernel = current_task.kernel();
        let root_node = erofs_fs.root_node();
        let root_nid = root_node.nid() as ino_t;
        let root_info = fs_node_info(&root_node, erofs_fs.block_size()).expect("root fs_node_info");
        let fs_ops = ErofsFileSystem { fs: erofs_fs, mapper };
        let fs =
            FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), fs_ops, options)
                .expect("FileSystem::new");
        fs.create_root_with_info(root_nid, ErofsDirectory { node: root_node }, root_info);
        fs
    }

    fn lookup_node(
        current_task: &CurrentTask,
        parent: &NamespaceNode,
        name: &[u8],
    ) -> NamespaceNode {
        let mut context = LookupContext::new(SymlinkMode::NoFollow);
        parent.lookup_child(current_task, &mut context, name.into()).expect("lookup_child")
    }

    #[::fuchsia::test]
    async fn test_statfs_and_node_metadata() {
        spawn_kernel_and_run(async move |current_task| {
            let expected_file1 = std::fs::read("/pkg/data/simple/file1").expect("read file1");
            let (fs, ns) = mount_test_erofs(current_task, Arc::new(AtomicUsize::new(0)), false);

            let stat = fs.statfs(current_task).expect("statfs");
            assert_eq!(stat.f_type, EROFS_SUPER_MAGIC_V1 as i64);
            assert_eq!(stat.f_bsize, 4096);
            assert!(stat.f_blocks > 0);
            assert!(stat.f_files > 0);

            // Remounting without RDONLY must fail with EROFS, whereas keeping RDONLY succeeds.
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default()),
                error!(EROFS)
            );
            assert!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default())
                    .is_ok()
            );
            for bad_param in [b"uncached".as_slice(), b"uncached=1"] {
                let params = MountParams::parse(bad_param.into()).expect("parse params");
                assert_eq!(
                    fs.reconfigure(current_task, FileSystemFlags::RDONLY, &params),
                    error!(EINVAL),
                    "expected EINVAL for reconfigure with {bad_param:?}",
                );
            }

            // `new_fs` without RDONLY must fail with EROFS.
            assert_eq!(
                new_fs(current_task, FileSystemOptions::default()).map(|_| ()),
                error!(EROFS)
            );

            // Create an 8192-byte backing file in TmpFs to test `new_fs` `fsoffset` validation.
            let img_file = current_task
                .open_file_at(
                    starnix_core::vfs::FdNumber::AT_FDCWD,
                    "/image.bin".into(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    FileMode::from_bits(0o644),
                    starnix_uapi::vfs::ResolveFlags::empty(),
                )
                .expect("create /image.bin");
            img_file
                .node()
                .truncate(current_task, &current_task.fs().root().mount, 8192)
                .expect("truncate /image.bin");
            for bad_param in [
                b"fsoffset=100".as_slice(),
                b"fsoffset=8192",
                b"fsoffset=16384",
                b"uid=1036",
                b"gid=1007",
                b"fmode=0640",
                b"dmode=0750",
                b"uid",
                b"fmode",
                b"uncached",
                b"uncached=1",
            ] {
                let options = FileSystemOptions {
                    source: "/image.bin".into(),
                    flags: FileSystemFlags::RDONLY,
                    params: MountParams::parse(bad_param.into()).expect("parse MountParams"),
                };
                assert_eq!(new_fs(current_task, options).map(|_| ()), error!(EINVAL));
            }

            let root = ns.root();
            {
                let root_info = root.entry.node.info();
                assert!(root_info.mode.is_dir());
                assert!(root_info.link_count >= 2);
            }

            let file1_entry = lookup_node(current_task, &root, b"file1");
            {
                let file1_info = file1_entry.entry.node.info();
                assert!(file1_info.mode.is_reg());
                assert_eq!(file1_info.size, expected_file1.len());
                assert_eq!(file1_info.blksize, DEFAULT_BYTES_PER_BLOCK);
                assert_eq!(
                    file1_info.blocks,
                    expected_file1.len().div_ceil(DEFAULT_BYTES_PER_BLOCK)
                );
            }

            let symlink_entry = lookup_node(current_task, &root, b"symlink_to_file1");
            assert!(symlink_entry.entry.node.info().mode.is_lnk());
            let SymlinkTarget::Path(target) =
                symlink_entry.readlink(current_task).expect("readlink")
            else {
                panic!("expected SymlinkTarget::Path");
            };
            assert_eq!(target, "file1");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_directory_readdir_pagination_and_seek() {
        spawn_kernel_and_run(async move |current_task| {
            let (_fs, ns) = mount_test_erofs(current_task, Arc::new(AtomicUsize::new(0)), false);
            let root = ns.root();

            // 1. Root directory readdir
            let root_dir = root.open(current_task, OpenFlags::RDONLY).expect("open root");
            let mut sink = TestDirentSink::new();
            root_dir.readdir(current_task, &mut sink).expect("readdir root");
            let names: Vec<&str> = sink.entries.iter().map(|(n, _)| n.as_str()).collect();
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

            // 2. Directory seek (Set, Cur, and negative offset error)
            assert_eq!(root_dir.seek(current_task, SeekTarget::Set(0)).unwrap(), 0);
            assert_eq!(root_dir.seek(current_task, SeekTarget::Cur(3)).unwrap(), 3);
            assert_eq!(root_dir.seek(current_task, SeekTarget::Set(-1)), error!(EINVAL));

            // 3. Multi-batch readdir on `large_dir` (> 16 entries across multiple blocks)
            let large_dir_node = lookup_node(current_task, &root, b"large_dir");
            let large_dir =
                large_dir_node.open(current_task, OpenFlags::RDONLY).expect("open large_dir");
            let mut full_sink = TestDirentSink::new();
            large_dir.readdir(current_task, &mut full_sink).expect("readdir large_dir");
            assert!(
                full_sink.entries.len() > 32,
                "expected > 32 entries in large_dir, got {}",
                full_sink.entries.len()
            );
            assert_eq!(full_sink.entries[0], (".".to_string(), DirectoryEntryType::DIR));
            assert_eq!(full_sink.entries[1], ("..".to_string(), DirectoryEntryType::DIR));
            for (name, kind) in &full_sink.entries[2..] {
                assert!(name.starts_with("file_number_"), "unexpected entry: {name}");
                assert_eq!(*kind, DirectoryEntryType::REG);
            }

            // 4. Resuming readdir after partial-buffer ENOSPC (5 entries at a time)
            let mut paged_entries = Vec::new();
            let mut offset = 0;
            loop {
                let mut page_sink = TestDirentSink::with_limit(offset, 5);
                let res = large_dir.readdir(current_task, &mut page_sink);
                let count = page_sink.entries.len();
                offset = page_sink.offset();
                paged_entries.extend(page_sink.entries);
                if res.is_ok() {
                    break;
                }
                assert_eq!(res, error!(ENOSPC));
                assert_eq!(count, 5);
            }
            assert_eq!(paged_entries, full_sink.entries);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_read_get_memory_and_caching() {
        spawn_kernel_and_run(async move |current_task| {
            let expected_file1 = std::fs::read("/pkg/data/simple/file1").expect("read file1");
            let expected_photosynthesis =
                std::fs::read("/pkg/data/simple/photosynthesis").expect("read photosynthesis");
            let create_vmo_count = Arc::new(AtomicUsize::new(0));
            let (_fs, ns) = mount_test_erofs(current_task, create_vmo_count.clone(), false);
            let root = ns.root();

            // Lookup alone must not create any VMOs.
            let file1_entry = lookup_node(current_task, &root, b"file1");
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 0);

            // Opening for write must fail with EROFS.
            assert_eq!(file1_entry.open(current_task, OpenFlags::RDWR).unwrap_err(), errno!(EROFS));
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 0);

            // First open creates the VMO via VolumeMapper.
            let file1 = file1_entry.open(current_task, OpenFlags::RDONLY).expect("open file1");
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 1);

            // Second open reuses the cached MemoryObject without another CreateVmo RPC.
            let _file1_again =
                file1_entry.open(current_task, OpenFlags::RDONLY).expect("re-open file1");
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 1);

            let mut buf = VecOutputBuffer::new(expected_file1.len() + 64);
            let n = file1.read(current_task, &mut buf).expect("read file1");
            assert_eq!(n, expected_file1.len());
            assert_eq!(buf.data(), expected_file1.as_slice());

            // Test get_memory (READ, READ|EXEC, and WRITE rejected with EACCES).
            let mem_ro =
                file1.get_memory(current_task, None, ProtectionFlags::READ).expect("get_memory RO");
            assert_eq!(mem_ro.read_to_vec(0, expected_file1.len() as u64).unwrap(), expected_file1);
            let mem_exec = file1
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory EXEC");
            assert!(mem_exec.get_rights().contains(zx::Rights::EXECUTE));
            assert_eq!(
                file1.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );

            // Test multi-block photosynthesis file.
            let photo_file = lookup_node(current_task, &root, b"photosynthesis")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open photosynthesis");
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 2);
            let mut buf = VecOutputBuffer::new(expected_photosynthesis.len() + 64);
            let n = photo_file.read(current_task, &mut buf).expect("read photosynthesis");
            assert_eq!(n, expected_photosynthesis.len());
            assert_eq!(buf.data(), expected_photosynthesis.as_slice());

            // Test compressed file (`mixed_compression` in `simple_lz4.erofs`), which is mapped
            // via `FileSession.CreateCompressedVmo` and cached across opens.
            let expected_mixed = std::fs::read("/pkg/data/simple/mixed_compression")
                .expect("read mixed_compression");
            let lz4_vmo_count = Arc::new(AtomicUsize::new(0));
            let (_lz4_fs, lz4_ns) = mount_test_erofs_from_path(
                current_task,
                "/pkg/data/simple_lz4.erofs",
                lz4_vmo_count.clone(),
                false,
            );
            let mixed_file = lookup_node(current_task, &lz4_ns.root(), b"mixed_compression")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open mixed_compression");
            assert_eq!(lz4_vmo_count.load(Ordering::Relaxed), 1);
            let mut buf = VecOutputBuffer::new(expected_mixed.len() + 64);
            let n = mixed_file.read(current_task, &mut buf).expect("read mixed_compression");
            assert_eq!(n, expected_mixed.len());
            assert_eq!(buf.data(), expected_mixed.as_slice());

            let mixed_mem = mixed_file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("get_memory mixed_compression");
            assert_eq!(
                mixed_mem.read_to_vec(0, expected_mixed.len() as u64).unwrap(),
                expected_mixed
            );

            // Re-opening the same compressed file must reuse the cached VMO.
            let _mixed_file2 = lookup_node(current_task, &lz4_ns.root(), b"mixed_compression")
                .open(current_task, OpenFlags::RDONLY)
                .expect("reopen mixed_compression");
            assert_eq!(lz4_vmo_count.load(Ordering::Relaxed), 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_xattrs_and_error_paths() {
        spawn_kernel_and_run(async move |current_task| {
            let (_fs, ns) = mount_test_erofs(current_task, Arc::new(AtomicUsize::new(0)), false);
            let root = ns.root();

            // Non-existent and invalid UTF-8 lookups must return ENOENT.
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            assert_eq!(
                root.lookup_child(current_task, &mut context, "does_not_exist".into()).unwrap_err(),
                errno!(ENOENT)
            );
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            assert_eq!(
                root.lookup_child(current_task, &mut context, b"\xff\xfe".into()).unwrap_err(),
                errno!(ENOENT)
            );

            // File xattrs: present and absent (ENODATA).
            let file1_node = &lookup_node(current_task, &root, b"file1").entry.node;
            let ValueOrSize::Value(flavor) = file1_node
                .ops()
                .get_xattr(file1_node, current_task, "user.flavor".into(), usize::MAX)
                .expect("get_xattr user.flavor")
            else {
                panic!("expected Value");
            };
            assert_eq!(&*flavor, b"vanilla");
            assert_eq!(
                file1_node
                    .ops()
                    .get_xattr(file1_node, current_task, "user.missing".into(), usize::MAX)
                    .unwrap_err(),
                errno!(ENODATA)
            );

            let ValueOrSize::Value(mut xattr_list) = file1_node
                .ops()
                .list_xattrs(file1_node, current_task, usize::MAX)
                .expect("list_xattrs")
            else {
                panic!("expected Value");
            };
            xattr_list.sort();
            assert_eq!(
                xattr_list,
                vec![
                    FsString::from("security.selinux"),
                    FsString::from("user.flavor"),
                    FsString::from("user.security"),
                    FsString::from("user.shared"),
                ]
            );

            // Directory and symlink xattr calls.
            let root_node = &root.entry.node;
            assert!(root_node.ops().list_xattrs(root_node, current_task, usize::MAX).is_ok());
            assert_eq!(
                root_node
                    .ops()
                    .get_xattr(root_node, current_task, "user.missing".into(), usize::MAX)
                    .unwrap_err(),
                errno!(ENODATA)
            );

            let symlink_node = &lookup_node(current_task, &root, b"symlink_to_file1").entry.node;
            assert!(symlink_node.ops().list_xattrs(symlink_node, current_task, usize::MAX).is_ok());
            assert_eq!(
                symlink_node
                    .ops()
                    .get_xattr(symlink_node, current_task, "user.missing".into(), usize::MAX)
                    .unwrap_err(),
                errno!(ENODATA)
            );

            // FileSession.CreateVmo failure propagation when opening a file.
            let (_bad_fs, bad_ns) =
                mount_test_erofs(current_task, Arc::new(AtomicUsize::new(0)), true);
            let bad_file1 = lookup_node(current_task, &bad_ns.root(), b"file1");
            assert_eq!(bad_file1.open(current_task, OpenFlags::RDONLY).unwrap_err(), errno!(EIO));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmount_closes_file_session() {
        spawn_kernel_and_run(async move |current_task| {
            let expected_file1 = std::fs::read("/pkg/data/simple/file1").expect("read file1");
            let root = current_task.fs().root();
            let mount_and_open = |dir: &[u8]| {
                root.entry.create_dir_for_testing(current_task, dir.into()).expect("mkdir");
                let (closed_tx, closed_rx) = mpsc::sync_channel(1);
                let fs = create_test_erofs_fs(
                    current_task,
                    "/pkg/data/simple.erofs",
                    Arc::new(AtomicUsize::new(0)),
                    false,
                    Some(closed_tx),
                );
                lookup_node(current_task, &root, dir)
                    .mount(WhatToMount::Fs(fs), MountpointFlags::empty())
                    .expect("mount");
                let mnt = lookup_node(current_task, &root, dir);
                let file = lookup_node(current_task, &mnt, b"file1")
                    .open(current_task, OpenFlags::RDONLY)
                    .expect("open file1");
                (file, closed_rx)
            };

            // 1. Normal unmount: `EBUSY` while a file is open; once closed and unmounted,
            // `ErofsFileSystem` drops `VolumeMapper` and closes the `FileSession` channel.
            let (file1, closed_rx1) = mount_and_open(b"mnt1");
            assert_eq!(
                lookup_node(current_task, &root, b"mnt1").unmount(UnmountFlags::empty()),
                error!(EBUSY)
            );
            assert!(closed_rx1.try_recv().is_err());

            drop(file1);
            current_task.trigger_delayed_releaser();
            lookup_node(current_task, &root, b"mnt1")
                .unmount(UnmountFlags::empty())
                .expect("unmount mnt1");
            current_task.trigger_delayed_releaser();
            closed_rx1
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("FileSession should close on unmount");

            // 2. Lazy unmount (`MNT_DETACH`): keeps `FileSession` open while an open file handle
            // remains active, then closes `FileSession` once the last open file handle drops.
            let (file2, closed_rx2) = mount_and_open(b"mnt2");
            lookup_node(current_task, &root, b"mnt2")
                .unmount(UnmountFlags::DETACH)
                .expect("lazy unmount mnt2");
            current_task.trigger_delayed_releaser();
            assert!(closed_rx2.try_recv().is_err());

            let mut buf = VecOutputBuffer::new(expected_file1.len() + 64);
            assert_eq!(
                file2.read(current_task, &mut buf).expect("read after MNT_DETACH"),
                expected_file1.len()
            );
            assert_eq!(buf.data(), expected_file1.as_slice());

            drop(file2);
            current_task.trigger_delayed_releaser();
            closed_rx2
                .recv_timeout(std::time::Duration::from_secs(5))
                .expect("FileSession should close after last file on detached mount drops");
        })
        .await;
    }

    const fn encode_data_layout(data_layout: InodeDataLayout) -> u16 {
        match data_layout {
            InodeDataLayout::FlatPlain => 0,
            InodeDataLayout::CompressedFull => 1,
            InodeDataLayout::FlatInline => 2,
            InodeDataLayout::CompressedCompact => 3,
        }
    }

    /// Writes a compact EROFS inode (`erofs::format::InodeCompact`, 32 bytes) into `slot`.
    fn write_compact_inode(
        slot: &mut [u8],
        data_layout: InodeDataLayout,
        mode: u16,
        link_count: u16,
        size: u32,
        raw_u: u32,
        ino: u32,
    ) {
        assert_eq!(slot.len(), INODE_SLOT_SIZE as usize);
        slot.fill(0);
        let format = encode_data_layout(data_layout) << 1;
        slot[0..2].copy_from_slice(&format.to_le_bytes());
        slot[4..6].copy_from_slice(&mode.to_le_bytes());
        slot[6..8].copy_from_slice(&link_count.to_le_bytes());
        slot[8..12].copy_from_slice(&size.to_le_bytes());
        slot[16..20].copy_from_slice(&raw_u.to_le_bytes());
        slot[20..24].copy_from_slice(&ino.to_le_bytes());
    }

    /// Writes an extended EROFS inode (`erofs::format::InodeExtended`, 64 bytes) into `slot`.
    fn write_extended_inode(
        slot: &mut [u8],
        data_layout: InodeDataLayout,
        mode: u16,
        link_count: u32,
        size: u64,
        raw_u: u32,
        ino: u32,
    ) {
        assert_eq!(slot.len(), (INODE_SLOT_SIZE * 2) as usize);
        slot.fill(0);
        let format = 1u16 | (encode_data_layout(data_layout) << 1);
        slot[0..2].copy_from_slice(&format.to_le_bytes());
        slot[4..6].copy_from_slice(&mode.to_le_bytes());
        slot[8..16].copy_from_slice(&size.to_le_bytes());
        slot[16..20].copy_from_slice(&raw_u.to_le_bytes());
        slot[20..24].copy_from_slice(&ino.to_le_bytes());
        slot[44..48].copy_from_slice(&link_count.to_le_bytes());
    }

    struct SyntheticChild<'a> {
        name: &'a str,
        file_type: FileType,
        mode: u16,
        size: u64,
        raw_u: u32,
        extended: bool,
        data_layout: InodeDataLayout,
    }

    impl<'a> SyntheticChild<'a> {
        const fn new(name: &'a str, file_type: FileType, mode: u16) -> Self {
            Self {
                name,
                file_type,
                mode,
                size: 0,
                raw_u: 0,
                extended: false,
                data_layout: InodeDataLayout::FlatPlain,
            }
        }

        const fn extended(mut self) -> Self {
            self.extended = true;
            self
        }

        const fn with_raw_u(mut self, raw_u: u32) -> Self {
            self.raw_u = raw_u;
            self
        }

        const fn with_size(mut self, size: u64) -> Self {
            self.size = size;
            self
        }

        const fn with_data_layout(mut self, data_layout: InodeDataLayout) -> Self {
            self.data_layout = data_layout;
            self
        }
    }

    /// Builds a minimal 3-block EROFS image containing a root directory (`nid = 0`) and one
    /// child inode per entry in `children`.
    fn build_synthetic_erofs_image(children: &[SyntheticChild<'_>]) -> Vec<u8> {
        let mut image = vec![0u8; SYNTHETIC_TOTAL_BLOCKS as usize * SYNTHETIC_BLOCK_SIZE];
        let meta_offset = SYNTHETIC_META_BLOCK as usize * SYNTHETIC_BLOCK_SIZE;
        let dir_data_offset = SYNTHETIC_DIR_DATA_BLOCK as usize * SYNTHETIC_BLOCK_SIZE;
        let inode_slot_size = INODE_SLOT_SIZE as usize;

        // Build sorted directory entries including `"."` and `".."`, since `ErofsFilesystem::lookup`
        // binary-searches directory blocks by name.
        let mut dirents: Vec<(&str, u64, FileType)> = Vec::with_capacity(children.len() + 2);
        dirents.push((".", SYNTHETIC_ROOT_NID, FileType::Dir));
        dirents.push(("..", SYNTHETIC_ROOT_NID, FileType::Dir));

        let mut next_nid = 1u64;
        for (index, child) in children.iter().enumerate() {
            let nid = next_nid;
            let ino = (index + 2) as u32;
            let slot_start = meta_offset + nid as usize * inode_slot_size;
            if child.extended {
                write_extended_inode(
                    &mut image[slot_start..slot_start + 2 * inode_slot_size],
                    child.data_layout,
                    child.mode,
                    1,
                    child.size,
                    child.raw_u,
                    ino,
                );
                next_nid += 2;
            } else {
                let compact_size =
                    u32::try_from(child.size).expect("compact inode size must fit in u32");
                write_compact_inode(
                    &mut image[slot_start..slot_start + inode_slot_size],
                    child.data_layout,
                    child.mode,
                    1,
                    compact_size,
                    child.raw_u,
                    ino,
                );
                next_nid += 1;
            }
            dirents.push((child.name, nid, child.file_type));
        }
        dirents.sort_by(|left, right| left.0.as_bytes().cmp(right.0.as_bytes()));

        // Write packed dirents and filenames into the root directory data block.
        let dir_block = &mut image[dir_data_offset..dir_data_offset + SYNTHETIC_BLOCK_SIZE];
        let mut name_offset = dirents.len() * DIRENT_SIZE;
        for (index, &(name, nid, file_type)) in dirents.iter().enumerate() {
            let dirent_start = index * DIRENT_SIZE;
            dir_block[dirent_start..dirent_start + 8].copy_from_slice(&nid.to_le_bytes());
            dir_block[dirent_start + 8..dirent_start + 10]
                .copy_from_slice(&(name_offset as u16).to_le_bytes());
            dir_block[dirent_start + 10] = file_type as u8;
            dir_block[dirent_start + 11] = 0;

            let name_bytes = name.as_bytes();
            dir_block[name_offset..name_offset + name_bytes.len()].copy_from_slice(name_bytes);
            name_offset += name_bytes.len();
        }

        // Write the root directory compact inode at `nid = 0`.
        write_compact_inode(
            &mut image[meta_offset..meta_offset + inode_slot_size],
            InodeDataLayout::FlatPlain,
            (FileMode::IFDIR | FileMode::from_bits(0o755)).bits() as u16,
            2,
            name_offset as u32,
            SYNTHETIC_DIR_DATA_BLOCK,
            1,
        );

        // Write the EROFS superblock at `SUPERBLOCK_OFFSET`.
        let superblock_start = SUPERBLOCK_OFFSET as usize;
        let superblock = &mut image[superblock_start..superblock_start + SYNTHETIC_SUPERBLOCK_SIZE];
        superblock[0..4].copy_from_slice(&EROFS_MAGIC.to_le_bytes());
        superblock[12] = SYNTHETIC_BLOCK_SIZE_BITS;
        superblock[14..16].copy_from_slice(&(SYNTHETIC_ROOT_NID as u16).to_le_bytes());
        superblock[16..24].copy_from_slice(&((children.len() as u64) + 1).to_le_bytes());
        superblock[36..40].copy_from_slice(&SYNTHETIC_TOTAL_BLOCKS.to_le_bytes());
        superblock[40..44].copy_from_slice(&SYNTHETIC_META_BLOCK.to_le_bytes());

        image
    }

    fn mount_synthetic_erofs(
        current_task: &CurrentTask,
        erofs_bytes: &[u8],
        create_vmo_count: Arc<AtomicUsize>,
    ) -> (FileSystemHandle, Arc<Namespace>) {
        let fs = create_test_erofs_fs_from_bytes(
            current_task,
            erofs_bytes,
            create_vmo_count,
            true,
            None,
            FileSystemOptions { flags: FileSystemFlags::RDONLY, ..Default::default() },
        );
        let ns = Namespace::new(fs.clone());
        (fs, ns)
    }

    #[::fuchsia::test]
    fn test_validate_file_mode_and_fs_node_info() {
        // Zero S_IFMT (e.g. `0x01a4` = 0o000644) and invalid S_IFMT values (e.g. `0x31a4`) must
        // be rejected with EIO.
        assert_eq!(validate_file_mode(0x0000), error!(EIO));
        assert_eq!(validate_file_mode(0x01a4), error!(EIO));
        assert_eq!(validate_file_mode(0x31a4), error!(EIO));
        for invalid_ifmt in
            [0x0000u16, 0x3000, 0x5000, 0x7000, 0x9000, 0xb000, 0xd000, 0xe000, 0xf000]
        {
            assert_eq!(validate_file_mode(invalid_ifmt | 0o644), error!(EIO));
        }

        // All seven POSIX file types must be accepted with their permission bits preserved.
        let valid_types = [
            FileMode::IFREG,
            FileMode::IFDIR,
            FileMode::IFLNK,
            FileMode::IFCHR,
            FileMode::IFBLK,
            FileMode::IFIFO,
            FileMode::IFSOCK,
        ];
        for file_type in valid_types {
            for perms in [0o644u16, 0o7777] {
                let raw = (file_type.bits() as u16) | perms;
                assert_eq!(validate_file_mode(raw), Ok(FileMode::from_bits(raw.into())));
            }
        }

        // Verify `fs_node_info` directly against parsed `NodeInner` instances from a synthetic
        // image (including both all valid POSIX types and malformed `0x01a4` / `0x31a4` inodes).
        let children = [
            SyntheticChild::new("reg", FileType::RegFile, 0o100644),
            SyntheticChild::new("dir", FileType::Dir, 0o040755),
            SyntheticChild::new("lnk", FileType::Symlink, 0o120777),
            SyntheticChild::new("chr", FileType::ChrDev, 0o020644),
            SyntheticChild::new("blk", FileType::BlkDev, 0o060644),
            SyntheticChild::new("fifo", FileType::Fifo, 0o010644),
            SyntheticChild::new("sock", FileType::Sock, 0o140644),
            SyntheticChild::new("zero_ifmt", FileType::Unknown, 0x01a4),
            SyntheticChild::new("invalid_ifmt", FileType::Unknown, 0x31a4),
        ];
        let image = build_synthetic_erofs_image(&children);
        let vmo = zx::Vmo::create(image.len() as u64).expect("create vmo");
        vmo.write(&image, 0).expect("write vmo");
        let reader = Arc::new(VmoReader::new(Arc::new(vmo)).expect("VmoReader::new"));
        let erofs_fs = ErofsFilesystem::new(reader).expect("ErofsFilesystem::new");

        for (index, child) in children[..7].iter().enumerate() {
            let node = erofs_fs.node((index + 1) as u64).expect("parse valid node");
            let info =
                fs_node_info(&node, erofs_fs.block_size()).expect("fs_node_info on valid node");
            assert_eq!(info.mode, FileMode::from_bits(child.mode.into()));
        }

        // If the `erofs` crate returns a node with zero or invalid `S_IFMT`, `fs_node_info` must
        // reject it with EIO; if the parser rejects it first, `node()` returns a parse error.
        for bad_nid in [8u64, 9u64] {
            match erofs_fs.node(bad_nid) {
                Ok(node) => {
                    assert_eq!(fs_node_info(&node, erofs_fs.block_size()).map(|_| ()), error!(EIO));
                }
                Err(ErofsError::Parse(_)) => {}
                Err(err) => panic!("unexpected error reading bad_nid {bad_nid}: {err:?}"),
            }
        }
    }

    #[::fuchsia::test]
    async fn test_lookup_invalid_ifmt_returns_eio() {
        spawn_kernel_and_run(async move |current_task| {
            let image = build_synthetic_erofs_image(&[
                SyntheticChild::new("invalid_ifmt", FileType::RegFile, 0x31a4),
                SyntheticChild::new("valid_reg", FileType::RegFile, 0o100644),
                SyntheticChild::new("zero_ifmt", FileType::Unknown, 0x01a4),
                SyntheticChild::new("zero_ifmt_reg_dirent", FileType::RegFile, 0x01a4),
            ]);
            let (_fs, ns) =
                mount_synthetic_erofs(current_task, &image, Arc::new(AtomicUsize::new(0)));
            let root = ns.root();

            let valid_entry = lookup_node(current_task, &root, b"valid_reg");
            assert_eq!(valid_entry.entry.node.info().mode, FileMode::from_bits(0o100644));

            for bad_name in [b"zero_ifmt".as_slice(), b"zero_ifmt_reg_dirent", b"invalid_ifmt"] {
                let mut context = LookupContext::new(SymlinkMode::NoFollow);
                assert_eq!(
                    root.lookup_child(current_task, &mut context, bad_name.into()).unwrap_err(),
                    errno!(EIO),
                    "expected EIO looking up {:?}",
                    std::str::from_utf8(bad_name)
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_lookup_and_open_special_nodes() {
        spawn_kernel_and_run(async move |current_task| {
            // Give special nodes a non-zero on-disk size so `VolumeMapper` would invoke
            // `FileSession.CreateVmo` (rather than short-circuiting `size == 0`) if they were
            // erroneously routed through `ErofsFile`.
            let image = build_synthetic_erofs_image(&[
                SyntheticChild::new("blk", FileType::BlkDev, 0o060644)
                    .with_size(SYNTHETIC_SPECIAL_NODE_SIZE.into()),
                SyntheticChild::new("chr", FileType::ChrDev, 0o020644)
                    .with_size(SYNTHETIC_SPECIAL_NODE_SIZE.into()),
                SyntheticChild::new("fifo", FileType::Fifo, 0o010644)
                    .with_size(SYNTHETIC_SPECIAL_NODE_SIZE.into()),
                SyntheticChild::new("sock", FileType::Sock, 0o140644)
                    .with_size(SYNTHETIC_SPECIAL_NODE_SIZE.into()),
            ]);
            let create_vmo_count = Arc::new(AtomicUsize::new(0));
            let (_fs, ns) = mount_synthetic_erofs(current_task, &image, create_vmo_count.clone());
            let root = ns.root();

            // FIFO node should use `ErofsSpecialNode` (`SpecialNode::create_file_ops` / `Pipe`)
            // rather than creating a `MemoryRegularFile` VMO, and should support xattr queries.
            let fifo_entry = lookup_node(current_task, &root, b"fifo");
            assert!(fifo_entry.entry.node.info().mode.is_fifo());
            let fifo_node = &fifo_entry.entry.node;
            assert!(fifo_node.ops().list_xattrs(fifo_node, current_task, usize::MAX).is_ok());
            assert_eq!(
                fifo_node
                    .ops()
                    .get_xattr(fifo_node, current_task, "user.missing".into(), usize::MAX)
                    .unwrap_err(),
                errno!(ENODATA)
            );
            let reader = fifo_entry
                .open(current_task, OpenFlags::RDONLY | OpenFlags::NONBLOCK)
                .expect("open fifo reader");
            let writer = fifo_entry
                .open(current_task, OpenFlags::WRONLY | OpenFlags::NONBLOCK)
                .expect("open fifo writer");
            let mut input = VecInputBuffer::new(b"hello");
            assert_eq!(writer.write(current_task, &mut input).expect("write fifo"), 5);
            let mut output = VecOutputBuffer::new(16);
            assert_eq!(reader.read(current_task, &mut output).expect("read fifo"), 5);
            assert_eq!(output.data(), b"hello");

            // Socket node cannot be opened (`ENXIO`) and must not create a VMO.
            let sock_entry = lookup_node(current_task, &root, b"sock");
            assert!(sock_entry.entry.node.info().mode.is_sock());
            assert_eq!(
                sock_entry.open(current_task, OpenFlags::RDONLY).unwrap_err(),
                errno!(ENXIO)
            );

            // Character and block device nodes retain their POSIX modes, support xattr queries,
            // and route `open` to `open_device` (`ENODEV` for unregistered `DeviceId::NONE`)
            // rather than `ErofsFile` or `SpecialNode`'s FIFO path.
            let chr_entry = lookup_node(current_task, &root, b"chr");
            assert!(chr_entry.entry.node.info().mode.is_chr());
            assert!(
                chr_entry
                    .entry
                    .node
                    .ops()
                    .list_xattrs(&chr_entry.entry.node, current_task, usize::MAX)
                    .is_ok()
            );
            assert_eq!(
                chr_entry.open(current_task, OpenFlags::RDONLY).unwrap_err(),
                errno!(ENODEV)
            );

            let blk_entry = lookup_node(current_task, &root, b"blk");
            assert!(blk_entry.entry.node.info().mode.is_blk());
            assert!(
                blk_entry
                    .entry
                    .node
                    .ops()
                    .list_xattrs(&blk_entry.entry.node, current_task, usize::MAX)
                    .is_ok()
            );
            assert_eq!(
                blk_entry.open(current_task, OpenFlags::RDONLY).unwrap_err(),
                errno!(ENODEV)
            );

            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_special_node_rdev_and_metadata() {
        fn new_encode_dev(major: u32, minor: u32) -> u32 {
            (minor & 0xff) | ((major & 0xfff) << 8) | ((minor & 0xfff00) << 12)
        }

        let chr_compact_dev = DeviceId::new(1, 3);
        let chr_ext_dev = DeviceId::new(0xabc, 0x12345);
        let blk_compact_dev = DeviceId::new(259, 0x101);
        let blk_ext_dev = DeviceId::new(0xfff, 0xfffff);

        let children = [
            SyntheticChild::new("blk_compact", FileType::BlkDev, 0o060600)
                .with_raw_u(new_encode_dev(blk_compact_dev.major(), blk_compact_dev.minor()))
                .with_size(u32::MAX as u64)
                .with_data_layout(InodeDataLayout::CompressedCompact),
            SyntheticChild::new("blk_ext", FileType::BlkDev, 0o060640)
                .extended()
                .with_raw_u(new_encode_dev(blk_ext_dev.major(), blk_ext_dev.minor()))
                .with_size(u64::MAX)
                .with_data_layout(InodeDataLayout::CompressedFull),
            SyntheticChild::new("chr_compact", FileType::ChrDev, 0o020666)
                .with_raw_u(new_encode_dev(chr_compact_dev.major(), chr_compact_dev.minor()))
                .with_size(u32::MAX as u64),
            SyntheticChild::new("chr_ext", FileType::ChrDev, 0o020600)
                .extended()
                .with_raw_u(new_encode_dev(chr_ext_dev.major(), chr_ext_dev.minor()))
                .with_size(u64::MAX)
                .with_data_layout(InodeDataLayout::CompressedCompact),
            SyntheticChild::new("fifo", FileType::Fifo, 0o010644)
                .with_raw_u(0xdead_beef)
                .with_size(u32::MAX as u64)
                .with_data_layout(InodeDataLayout::CompressedFull),
            SyntheticChild::new("sock", FileType::Sock, 0o140755)
                .extended()
                .with_raw_u(0xcafe_babe)
                .with_size(u64::MAX),
        ];
        let image = build_synthetic_erofs_image(&children);

        let expected = [
            ("blk_compact", 0o060600u16, blk_compact_dev),
            ("blk_ext", 0o060640, blk_ext_dev),
            ("chr_compact", 0o020666, chr_compact_dev),
            ("chr_ext", 0o020600, chr_ext_dev),
            ("fifo", 0o010644, DeviceId::NONE),
            ("sock", 0o140755, DeviceId::NONE),
        ];

        // 1. Verify `fs_node_info` directly.
        let vmo = zx::Vmo::create(image.len() as u64).expect("create vmo");
        vmo.write(&image, 0).expect("write vmo");
        let reader = Arc::new(VmoReader::new(Arc::new(vmo)).expect("VmoReader::new"));
        let erofs_fs = ErofsFilesystem::new(reader).expect("ErofsFilesystem::new");
        let root_node = erofs_fs.root_node();
        for &(name, mode, expected_dev) in &expected {
            let parsed = erofs_fs
                .lookup(&root_node, name)
                .expect("erofs lookup")
                .unwrap_or_else(|| panic!("missing {name}"));
            assert!(matches!(parsed, Node::Special(_)), "{name} should be Node::Special");
            let info = fs_node_info(&parsed, erofs_fs.block_size()).expect("fs_node_info");
            assert_eq!(info.mode, FileMode::from_bits(mode.into()), "{name} mode");
            assert_eq!(info.rdev, expected_dev, "{name} rdev");
            assert_eq!(info.size, 0, "{name} size");
            assert_eq!(info.blocks, 0, "{name} blocks");
        }

        // 2. Verify `lookup_node`, `stat()`, and in-process device dispatch through a mounted
        // Starnix filesystem.
        spawn_kernel_and_run(async move |current_task| {
            mem_device_init(current_task.kernel()).expect("mem_device_init");
            let create_vmo_count = Arc::new(AtomicUsize::new(0));
            let (_fs, ns) = mount_synthetic_erofs(current_task, &image, create_vmo_count.clone());
            let root = ns.root();
            for &(name, mode, expected_dev) in &expected {
                let entry = lookup_node(current_task, &root, name.as_bytes());
                assert_eq!(entry.entry.node.info().rdev, expected_dev, "{name} info.rdev");
                let stat = entry.entry.node.stat(current_task).expect("stat");
                assert_eq!(stat.st_mode, u32::from(mode), "{name} st_mode");
                assert_eq!(stat.st_rdev, expected_dev.bits(), "{name} st_rdev");
                assert_eq!(stat.st_size, 0, "{name} st_size");
                assert_eq!(stat.st_blocks, 0, "{name} st_blocks");
            }

            // `chr_compact` is 1:3 (`/dev/null`): verify writes are discarded and reads return EOF.
            let null_entry = lookup_node(current_task, &root, b"chr_compact");
            let null_file = null_entry
                .open(current_task, OpenFlags::RDWR)
                .expect("open chr_compact (/dev/null)");
            let mut input = VecInputBuffer::new(b"discard");
            assert_eq!(null_file.write(current_task, &mut input).expect("write /dev/null"), 7);
            let mut output = VecOutputBuffer::new(16);
            assert_eq!(null_file.read(current_task, &mut output).expect("read /dev/null"), 0);
            assert_eq!(create_vmo_count.load(Ordering::Relaxed), 0);
        })
        .await;
    }
}
