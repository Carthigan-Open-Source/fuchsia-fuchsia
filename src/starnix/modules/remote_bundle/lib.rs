// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use anyhow::{Error, anyhow};
use ext4_metadata::{Metadata, Node, NodeInfo};
use fidl_fuchsia_io as fio;
use fs_args::MountParams;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{ProtectionFlags, VMEX_RESOURCE};
use starnix_core::task::container_namespace::{NamespaceNodePurpose, NsMountLease};
use starnix_core::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, Waiter};
use starnix_core::vfs::{
    CacheConfig, CacheMode, DEFAULT_BYTES_PER_BLOCK, DirEntry, DirectoryEntryType, DirentSink,
    FileObject, FileOps, FileSystem, FileSystemHandle, FileSystemOps, FileSystemOptions, FileToken,
    FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, InputBuffer, OutputBuffer,
    SeekTarget, StatxFlags, SymlinkTarget, ValueOrSize, default_seek, emit_dotdot,
    fileops_impl_directory, fileops_impl_noop_sync, fileops_impl_seekable,
    fs_node_impl_dir_readonly, fs_node_impl_not_dir, fs_node_impl_symlink,
};
use starnix_logging::{impossible_error, log_warn, track_stub};
use starnix_sync::{
    DynamicLockDepRwLock, LockDepMutex, LockDepReadGuard, LockDepWriteGuard, LockGuarded,
    RemoteBundleInnerLock,
};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::FsCred;
use starnix_uapi::errors::{Errno, SourceContext};
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{NAME_MAX, XATTR_NAME_CAPS, errno, error, from_status_like_fdio, off_t, statfs};
use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};

const REMOTE_BUNDLE_NODE_LRU_CAPACITY: usize = 1024;

/// RemoteBundle is a remote, immutable filesystem that stores additional metadata that would
/// otherwise not be available.  The metadata exists in the "metadata.v1" file, which contains
/// directory, symbolic link and extended attribute information.  Only the content for files are
/// accessed remotely as normal.
///
/// See `//src/storage/ext4/lib/metadata/README.md` for the remote bundle and `metadata.v1` format
/// specification.
pub struct RemoteBundle {
    metadata: Metadata,
    root: fio::DirectorySynchronousProxy,
    rights: fio::Flags,
    _ns_lease: Option<NsMountLease>,
}

impl RemoteBundle {
    /// Returns a new RemoteBundle filesystem whose path is looked up in the incoming namespace.
    pub fn new_fs(
        current_task: &CurrentTask,
        mut options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        let kernel = current_task.kernel();
        let requested_path = std::str::from_utf8(&options.source)
            .map_err(|_| errno!(EINVAL, "source path is not utf8"))?;
        let (root_proxy, subdir, ns_lease) = kernel.open_ns_dir(
            current_task,
            requested_path,
            fio::Flags::PROTOCOL_DIRECTORY,
            NamespaceNodePurpose::DirectoryMount { read_only: true },
        )?;
        options.source = subdir.into();
        Self::new_fs_in_base_with_lease(
            current_task.kernel(),
            &root_proxy,
            options,
            fio::PERM_READABLE | fio::PERM_EXECUTABLE,
            ns_lease,
        )
        .map_err(|e| errno!(EIO, format!("failed to mount remote bundle: {e}")))
    }

    /// Returns a new RemoteBundle filesystem that can be found at `options.source` relative to `base`.
    pub fn new_fs_in_base(
        kernel: &Kernel,
        base: &fio::DirectorySynchronousProxy,
        options: FileSystemOptions,
        rights: fio::Flags,
    ) -> Result<FileSystemHandle, Error> {
        Self::new_fs_in_base_with_lease(kernel, base, options, rights, None)
    }

    fn new_fs_in_base_with_lease(
        kernel: &Kernel,
        base: &fio::DirectorySynchronousProxy,
        options: FileSystemOptions,
        rights: fio::Flags,
        ns_lease: Option<NsMountLease>,
    ) -> Result<FileSystemHandle, Error> {
        let (root, server_end) = fidl::endpoints::create_sync_proxy::<fio::DirectoryMarker>();
        let path =
            std::str::from_utf8(&options.source).map_err(|_| anyhow!("Source path is not utf8"))?;
        base.open(path, rights, &Default::default(), server_end.into_channel())
            .map_err(|e| anyhow!("Failed to open root: {}", e))?;

        let metadata = {
            let (file, server_end) = fidl::endpoints::create_endpoints::<fio::FileMarker>();
            root.open(
                "metadata.v1",
                fio::PERM_READABLE,
                &Default::default(),
                server_end.into_channel(),
            )
            .source_context("open metadata file")?;
            let mut file: std::fs::File = fdio::create_fd(file.into_channel().into_handle())
                .source_context("create fd from metadata file (wrong mount path?)")?
                .into();
            let mut buf = Vec::new();
            file.read_to_end(&mut buf).source_context("read metadata file")?;
            Metadata::deserialize(&buf).source_context("deserialize metadata file")?
        };

        // Make sure the root node exists and is a valid directory before creating the root FsNode.
        let root_node = metadata
            .get(ext4_metadata::ROOT_INODE_NUM)
            .ok_or_else(|| anyhow!("Root node does not exist in remote bundle"))?;
        if root_node.directory().is_none() {
            return Err(anyhow!("Root node is not a directory"));
        }
        let root_info =
            to_fs_node_info(root_node).map_err(|_| anyhow!("Root node is not a directory"))?;

        if !rights.contains(fio::PERM_WRITABLE) {
            options.flags.fetch_or(FileSystemFlags::RDONLY, Ordering::Relaxed);
        }

        let fs = FileSystem::new(
            kernel,
            CacheMode::Cached(CacheConfig { capacity: REMOTE_BUNDLE_NODE_LRU_CAPACITY }),
            RemoteBundle { metadata, root, rights, _ns_lease: ns_lease },
            options,
        )?;
        fs.create_root_with_info(ext4_metadata::ROOT_INODE_NUM, DirectoryObject, root_info);
        Ok(fs)
    }

    // Returns the bundle from the filesystem.  Panics if the filesystem isn't associated with a
    // RemoteBundle.
    fn from_fs(fs: &FileSystem) -> &RemoteBundle {
        fs.downcast_ops::<RemoteBundle>().unwrap()
    }

    // Returns a reference to the node identified by `inode_num`.  Panics if the node is not found
    // so this should only be used if the node is known to exist (e.g. the node must exist after
    // `lookup` has run for the relevant node).
    fn get_node(&self, inode_num: u64) -> &Node {
        self.metadata.get(inode_num).unwrap()
    }

    fn get_xattr(&self, node: &FsNode, name: &FsStr) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        let value = &self
            .get_node(node.ino)
            .extended_attributes
            .get(&**name)
            .ok_or_else(|| errno!(ENODATA))?[..];
        Ok(Box::<[u8]>::from(&**value).into())
    }

    fn list_xattrs(&self, node: &FsNode) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        Ok(self
            .get_node(node.ino)
            .extended_attributes
            .keys()
            .map(|k| FsString::from(&k[..]))
            .collect::<Vec<_>>()
            .into())
    }
}

impl FileSystemOps for RemoteBundle {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        const REMOTE_BUNDLE_FS_MAGIC: u32 = u32::from_be_bytes(*b"bndl");
        let mut stats = default_statfs(REMOTE_BUNDLE_FS_MAGIC);
        // Provide a placeholder non-zero block count to satisfy CTS StatFsTest.
        // 100,000 blocks (approx 400MB with 4KB page size) is safe and adequate
        // to prevent other applications from thinking the disk is full/too small.
        track_stub!(TODO("https://fxbug.dev/540853536"), "RemoteBundle statfs block count");
        stats.f_blocks = 100000;
        Ok(stats)
    }
    fn name(&self) -> &'static FsStr {
        "remote_bundle".into()
    }
    fn is_storage_backed(&self) -> bool {
        true
    }
    fn can_cache_negative_dentries(&self) -> bool {
        true
    }
    fn reconfigure(
        &self,
        _current_task: &CurrentTask,
        flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        if !params.is_empty() {
            track_stub!(TODO("https://fxbug.dev/322875506"), "MS_REMOUNT: Updating data");
        }
        Ok(flags | FileSystemFlags::RDONLY)
    }
}

struct File {
    inner: LockDepMutex<Inner, RemoteBundleInnerLock>,
    exec_memory: OnceLock<Arc<MemoryObject>>,

    /// Set once `fetch_and_refresh_info` has filled in the size attributes from the backing memory.
    /// Files in a remote bundle are immutable blobs, so the cached `FsNodeInfo` stays accurate from
    /// then on and later calls do not need to refresh it.
    info_refreshed: LockGuarded<AtomicBool, FsNodeInfo>,
}

enum Inner {
    NeedsVmo(fio::FileSynchronousProxy),
    Memory(Arc<MemoryObject>),
}

impl Inner {
    fn get_memory(&mut self) -> Result<Arc<MemoryObject>, Errno> {
        if let Inner::NeedsVmo(file) = &*self {
            let memory = Arc::new(MemoryObject::from(
                file.get_backing_memory(fio::VmoFlags::READ, zx::MonotonicInstant::INFINITE)
                    .map_err(|err| errno!(EIO, format!("Error {err} on GetBackingMemory")))?
                    .map_err(|s| from_status_like_fdio!(zx::Status::err_from_raw(s)))?,
            ));
            *self = Inner::Memory(memory);
        }
        let Inner::Memory(memory) = &*self else { unreachable!() };
        Ok(memory.clone())
    }
}

impl FsNodeOps for File {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let memory = self.inner.lock().get_memory()?;
        let size = usize::try_from(memory.get_content_size()).unwrap();
        Ok(Box::new(MemoryFile { memory, size }))
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        // The content of a remote bundle cannot change, so once the size attributes have been
        // refreshed there is no need to take the lock, query the VMO and rewrite the info again.
        if flags.contains(StatxFlags::AT_STATX_DONT_SYNC)
            || self.info_refreshed.load(Ordering::Relaxed)
        {
            return Ok(info.read());
        }
        let memory = self.inner.lock().get_memory()?;
        let content_size = memory.get_content_size();
        let mut info = info.write();
        info.size = content_size.try_into().unwrap_or(usize::MAX);
        // TODO(https://fxbug.dev/293607051): Plumb through storage size from underlying connection.
        info.blocks =
            usize::try_from(content_size).unwrap_or(usize::MAX).div_ceil(DEFAULT_BYTES_PER_BLOCK);
        info.blksize = DEFAULT_BYTES_PER_BLOCK;
        info.link_count = 1;
        // Relaxed is sufficient: the flag is stored while the info write lock is held, and a
        // thread that observes it then takes the read lock, which orders the refreshed info. The
        // flag is not used to synchronize anything else.
        self.info_refreshed.write(&info).store(true, Ordering::Relaxed);
        Ok(LockDepWriteGuard::downgrade(info))
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.get_xattr(node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.list_xattrs(node)
    }
}

// NB: This is different from MemoryRegularFile, which is designed to wrap a VMO that is owned and
// managed by Starnix.  This struct is a wrapper around a pager-backed VMO received from the
// filesystem backing the remote bundle.
// MemoryRegularFile does its own content size management, which is (a) incompatible with the content
// size management done for us by the remote filesystem, and (b) the content size is based on file
// attributes in the case of MemoryRegularFile, which we've intentionally avoided querying here for
// performance.  Specifically, MemoryFile is designed to be opened as fast as possible, and requiring
// that we stat the file whilst opening it is counter to that goal.
// Note that MemoryFile assumes that the underlying file is read-only and not resizable (which is the
// case for remote bundles since they're stored as blobs).
struct MemoryFile {
    memory: Arc<MemoryObject>,
    size: usize,
}

impl FileOps for MemoryFile {
    fileops_impl_seekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        mut offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        data.write_each(&mut |buf| {
            let buflen = buf.len();
            let buf = &mut buf[..std::cmp::min(self.size.saturating_sub(offset), buflen)];
            if !buf.is_empty() {
                self.memory
                    .read_uninit(buf, offset as u64)
                    .map_err(|status| from_status_like_fdio!(status))?;
                offset += buf.len();
            }
            Ok(buf.len())
        })
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(EPERM)
    }

    fn get_memory(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        if prot.contains(ProtectionFlags::EXEC) {
            let file_node = file.node().downcast_ops::<File>().unwrap();
            Ok(file_node
                .exec_memory
                .get_or_init(|| {
                    self.memory
                        .duplicate_handle(zx::Rights::SAME_RIGHTS)
                        .and_then(|m| m.replace_as_executable(&VMEX_RESOURCE))
                        .map(Arc::new)
                        .map_err(impossible_error)
                        .unwrap()
                })
                .clone())
        } else {
            Ok(self.memory.clone())
        }
    }

    fn get_file_token(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FileToken, Errno> {
        let fs = file.node().fs();
        let bundle = RemoteBundle::from_fs(&fs);
        let ino = file.node().ino;
        let (proxy, server_end) = fidl::endpoints::create_sync_proxy::<fio::FileMarker>();
        bundle
            .root
            .open(&format!("{ino}"), bundle.rights, &Default::default(), server_end.into_channel())
            .map_err(|_| errno!(EIO))?;
        let token = proxy
            .get_token(zx::MonotonicInstant::INFINITE)
            .map_err(|err| errno!(EIO, format!("Error {err} on GetToken")))?
            .map_err(|s| from_status_like_fdio!(zx::Status::err_from_raw(s)))?;
        Ok(FileToken { token, offset: 0, keep_alive: proxy })
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _waiter: &Waiter,
        _events: FdEvents,
        _handler: EventHandler,
    ) -> Option<WaitCanceler> {
        None
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(FdEvents::POLLIN)
    }
}

struct DirectoryObject;

impl FileOps for DirectoryObject {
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

        let bundle = RemoteBundle::from_fs(&file.fs);
        let child_iter = bundle
            .metadata
            .get(file.node().ino)
            .and_then(Node::directory)
            .ok_or_else(|| errno!(EIO))?
            .children
            .iter();

        let skip = sink
            .offset()
            .checked_sub(2)
            .and_then(|offset| usize::try_from(offset).ok())
            .ok_or_else(|| errno!(EINVAL))?;

        for (name, inode_num) in child_iter.skip(skip) {
            if !is_valid_entry_name(name.as_str()) {
                return error!(EIO, "invalid directory entry name in metadata");
            }
            let node = bundle.metadata.get(*inode_num).ok_or_else(|| errno!(EIO))?;
            let mode = validated_file_mode(node)?;
            let next_offset = sink.offset().checked_add(1).ok_or_else(|| errno!(EIO))?;
            sink.add(
                *inode_num,
                next_offset,
                DirectoryEntryType::from_mode(mode),
                name.as_str().into(),
            )?;
        }

        Ok(())
    }
}

impl FsNodeOps for DirectoryObject {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        Ok(Box::new(DirectoryObject))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let name = std::str::from_utf8(name).map_err(|_| {
            log_warn!("bad utf8 in pathname! remote filesystems can't handle this");
            errno!(EINVAL)
        })?;

        let fs = entry.node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        let metadata = &bundle.metadata;
        let ino = metadata
            .lookup(entry.node.ino, name)
            .map_err(|e| errno!(ENOENT, format!("Error: {e:?} opening {name}")))?;
        let metadata_node = metadata.get(ino).ok_or_else(|| errno!(EIO))?;
        let info = to_fs_node_info(metadata_node)?;

        match metadata_node.info() {
            NodeInfo::Symlink(_) => Ok(fs.create_node(ino, SymlinkObject, info)),
            NodeInfo::Directory(_) => Ok(fs.create_node(ino, DirectoryObject, info)),
            NodeInfo::File(_) => {
                let (file, server_end) = fidl::endpoints::create_sync_proxy::<fio::FileMarker>();
                bundle
                    .root
                    .open(
                        &format!("{ino}"),
                        bundle.rights,
                        &Default::default(),
                        server_end.into_channel(),
                    )
                    .map_err(|_| errno!(EIO))?;
                let node = fs.create_node(
                    ino,
                    File {
                        inner: Inner::NeedsVmo(file).into(),
                        exec_memory: OnceLock::new(),
                        info_refreshed: LockGuarded::new(AtomicBool::new(false)),
                    },
                    info,
                );
                if metadata_node.extended_attributes.get(XATTR_NAME_CAPS.to_bytes()).is_none() {
                    node.set_has_no_privileges_if_not_suid_or_sgid();
                }
                Ok(node)
            }
        }
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.get_xattr(node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.list_xattrs(node)
    }
}

struct SymlinkObject;

impl FsNodeOps for SymlinkObject {
    fs_node_impl_symlink!();

    fn readlink(&self, node: &FsNode, _current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        let target = bundle.get_node(node.ino).symlink().ok_or_else(|| errno!(EIO))?.target.clone();
        Ok(SymlinkTarget::Path(target.as_str().into()))
    }

    fn get_xattr(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        _size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.get_xattr(node, name)
    }

    fn list_xattrs(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        let fs = node.fs();
        let bundle = RemoteBundle::from_fs(&fs);
        bundle.list_xattrs(node)
    }
}

fn validated_file_mode(metadata_node: &Node) -> Result<FileMode, Errno> {
    let mode = FileMode::from_bits(metadata_node.mode.into());
    let matches = match metadata_node.info() {
        NodeInfo::Directory(_) => mode.is_dir(),
        NodeInfo::File(_) => mode.is_reg(),
        NodeInfo::Symlink(_) => mode.is_lnk(),
    };
    if !matches {
        return error!(EIO, "metadata node type does not match mode");
    }
    Ok(mode)
}

fn is_valid_entry_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX as usize
        && name != "."
        && name != ".."
        && !name.contains(['/', '\0'])
}

fn to_fs_node_info(metadata_node: &Node) -> Result<FsNodeInfo, Errno> {
    let mode = validated_file_mode(metadata_node)?;
    let owner = FsCred { uid: metadata_node.uid.into(), gid: metadata_node.gid.into() };
    let mut info = FsNodeInfo::new(mode, owner);
    // Set the information for directory and links. For file, they will be overwritten
    // by the FsNodeOps on first access.
    // For now, we just use some made up values. We might need to revisit this.
    info.size = 1;
    info.blocks = 1;
    info.blksize = DEFAULT_BYTES_PER_BLOCK;
    info.link_count = 1;
    Ok(info)
}

#[cfg(test)]
mod test {
    use super::{File, RemoteBundle, is_valid_entry_name, to_fs_node_info, validated_file_mode};
    use ext4_metadata::{Metadata, MetadataError, Node, ROOT_INODE_NUM, S_IFDIR, S_IFLNK, S_IFREG};
    use fidl_fuchsia_io as fio;
    use starnix_core::mm::ProtectionFlags;
    use starnix_core::testing::{spawn_kernel_and_run, spawn_kernel_and_run_with_pkgfs};
    use starnix_core::vfs::buffers::VecOutputBuffer;
    use starnix_core::vfs::{
        DirectoryEntryType, DirentSink, FileSystemOptions, FsStr, LookupContext, Namespace,
        SeekTarget, SymlinkMode, SymlinkTarget, ValueOrSize,
    };
    use starnix_uapi::errors::Errno;
    use starnix_uapi::file_mode::FileMode;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::{NAME_MAX, errno, error, ino_t, off_t};
    use std::collections::{HashMap, HashSet};
    use std::sync::Arc;
    use std::sync::atomic::Ordering;
    use zx;

    const NODE_INFO_DIRECTORY_DISCRIMINANT: u32 = 0;
    const NODE_INFO_FILE_DISCRIMINANT: u32 = 1;
    const NODE_INFO_SYMLINK_DISCRIMINANT: u32 = 2;

    enum RawNodeInfo<'a> {
        Directory(&'a [(&'a str, u64)]),
        File,
        Symlink(&'a str),
    }

    struct RawNode<'a> {
        inode_num: u64,
        info: RawNodeInfo<'a>,
        mode: u16,
        uid: u16,
        gid: u16,
    }

    impl<'a> RawNode<'a> {
        const fn new(inode_num: u64, info: RawNodeInfo<'a>, mode: u16) -> Self {
            Self { inode_num, info, mode, uid: 0, gid: 0 }
        }
    }

    /// Encodes a `metadata.v1` payload directly using the little-endian `bincode` 1.x wire format
    /// documented in `//src/storage/ext4/lib/metadata/README.md`, allowing tests to construct
    /// malformed payloads that `ext4_metadata::Metadata::insert_*` builders refuse to create.
    fn encode_raw_metadata(nodes: &[RawNode<'_>]) -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&(nodes.len() as u64).to_le_bytes());
        for node in nodes {
            bytes.extend_from_slice(&node.inode_num.to_le_bytes());
            match node.info {
                RawNodeInfo::Directory(children) => {
                    bytes.extend_from_slice(&NODE_INFO_DIRECTORY_DISCRIMINANT.to_le_bytes());
                    bytes.extend_from_slice(&(children.len() as u64).to_le_bytes());
                    for (name, child_inode_num) in children {
                        bytes.extend_from_slice(&(name.len() as u64).to_le_bytes());
                        bytes.extend_from_slice(name.as_bytes());
                        bytes.extend_from_slice(&child_inode_num.to_le_bytes());
                    }
                }
                RawNodeInfo::File => {
                    bytes.extend_from_slice(&NODE_INFO_FILE_DISCRIMINANT.to_le_bytes());
                }
                RawNodeInfo::Symlink(target) => {
                    bytes.extend_from_slice(&NODE_INFO_SYMLINK_DISCRIMINANT.to_le_bytes());
                    bytes.extend_from_slice(&(target.len() as u64).to_le_bytes());
                    bytes.extend_from_slice(target.as_bytes());
                }
            }
            bytes.extend_from_slice(&node.mode.to_le_bytes());
            bytes.extend_from_slice(&node.uid.to_le_bytes());
            bytes.extend_from_slice(&node.gid.to_le_bytes());
            // Empty extended_attributes map.
            bytes.extend_from_slice(&0u64.to_le_bytes());
        }
        bytes
    }

    fn make_node(node_info: RawNodeInfo<'_>, mode: u16, uid: u16, gid: u16) -> Node {
        let info_json = match node_info {
            RawNodeInfo::Directory(children) => {
                let children: HashMap<_, _> = children.iter().copied().collect();
                serde_json::json!({ "Directory": { "children": children } })
            }
            RawNodeInfo::File => serde_json::json!({ "File": null }),
            RawNodeInfo::Symlink(target) => serde_json::json!({ "Symlink": { "target": target } }),
        };
        serde_json::from_value(serde_json::json!({
            "info": info_json,
            "mode": mode,
            "uid": uid,
            "gid": gid,
            "extended_attributes": {},
        }))
        .expect("construct synthetic metadata node")
    }

    fn serve_bundle_dir(
        scope: &vfs::ExecutionScope,
        metadata_bytes: Vec<u8>,
    ) -> fio::DirectorySynchronousProxy {
        let base_dir = vfs::pseudo_directory! {
            "bundle" => vfs::pseudo_directory! {
                "metadata.v1" => vfs::file::read_only(metadata_bytes),
            },
        };
        let (base_proxy, server_end) = fidl::endpoints::create_sync_proxy::<fio::DirectoryMarker>();
        vfs::directory::serve_on(base_dir, fio::PERM_READABLE, scope.clone(), server_end);
        base_proxy
    }

    struct TestDirentSink {
        offset: off_t,
        limit: Option<usize>,
        entries: HashMap<Vec<u8>, (ino_t, DirectoryEntryType)>,
    }

    impl TestDirentSink {
        fn new() -> Self {
            Self::with_offset(0)
        }

        fn with_offset(offset: off_t) -> Self {
            Self { offset, limit: None, entries: HashMap::new() }
        }

        fn with_limit(offset: off_t, limit: usize) -> Self {
            Self { offset, limit: Some(limit), entries: HashMap::new() }
        }
    }

    impl DirentSink for TestDirentSink {
        fn add(
            &mut self,
            inode_num: ino_t,
            offset: off_t,
            entry_type: DirectoryEntryType,
            name: &FsStr,
        ) -> Result<(), Errno> {
            if self.limit.is_some_and(|limit| self.entries.len() >= limit) {
                return error!(ENOSPC);
            }
            assert_eq!(offset, self.offset + 1);
            self.entries.insert(name.to_vec(), (inode_num, entry_type));
            self.offset = offset;
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    #[::fuchsia::test]
    async fn test_read_image() {
        spawn_kernel_and_run_with_pkgfs(async |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_EXECUTABLE;
            let (server, client) = zx::Channel::create();
            fdio::open("/pkg", rights, server).expect("failed to open /pkg");
            let fs = RemoteBundle::new_fs_in_base(
                &kernel,
                &fio::DirectorySynchronousProxy::new(client),
                FileSystemOptions { source: "data/test-image".into(), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let root = ns.root();
            {
                let info = root.entry.node.info();
                assert_eq!(info.mode, FileMode::from_bits(0o40755));
                assert_eq!(info.uid, 49152); // These values come from the test image generated in
                assert_eq!(info.gid, 0); // ext4_to_pkg.
            }
            let mut context = LookupContext::new(SymlinkMode::NoFollow);

            let test_dir = root
                .lookup_child(&current_task, &mut context, "foo".into())
                .expect("lookup failed");

            let test_file_node = test_dir
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup failed");
            let test_file =
                test_file_node.open(&current_task, OpenFlags::RDONLY).expect("open failed");

            let ro_mem1 = test_file
                .get_memory(&current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ failed");
            let rx_mem1 = test_file
                .get_memory(&current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory READ|EXEC failed");
            assert!(rx_mem1.get_rights().contains(zx::Rights::EXECUTE));

            let test_file2 =
                test_file_node.open(&current_task, OpenFlags::RDONLY).expect("open 2 failed");
            let ro_mem2 = test_file2
                .get_memory(&current_task, None, ProtectionFlags::READ)
                .expect("get_memory READ 2 failed");
            let rx_mem2 = test_file2
                .get_memory(&current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory READ|EXEC 2 failed");
            assert!(Arc::ptr_eq(&ro_mem1, &ro_mem2));
            assert!(Arc::ptr_eq(&rx_mem1, &rx_mem2));

            let mut buffer = VecOutputBuffer::new(64);
            assert_eq!(test_file.read(&current_task, &mut buffer).expect("read failed"), 6);
            let buffer: Vec<u8> = buffer.into();
            assert_eq!(&buffer[..6], b"hello\n");

            // The size is read from the backing memory on the first refresh, which marks the info
            // as refreshed, and served from the cached node info afterwards.
            let file_ops =
                test_file.node().downcast_ops::<File>().expect("not a remote bundle file");
            for _ in 0..2 {
                let info = test_file
                    .node()
                    .fetch_and_refresh_info(&current_task)
                    .expect("fetch_and_refresh_info failed");
                assert_eq!(info.size, 6);
                assert_eq!(info.link_count, 1);
                assert!(file_ops.info_refreshed.load(Ordering::Relaxed));
            }

            let file_token =
                test_file.get_file_token(&current_task).expect("get_file_token failed");
            assert_eq!(file_token.offset, 0);

            let ValueOrSize::Value(xattr_a) = test_file
                .node()
                .get_xattr(&current_task, &test_dir.mount, "user.a".into(), usize::MAX)
                .expect("get_xattr failed")
            else {
                panic!("expected ValueOrSize::Value");
            };
            assert_eq!(&*xattr_a, b"apple");

            let ValueOrSize::Value(xattr_b) = test_file
                .node()
                .get_xattr(&current_task, &test_dir.mount, "user.b".into(), usize::MAX)
                .expect("get_xattr failed")
            else {
                panic!("expected ValueOrSize::Value");
            };
            assert_eq!(&*xattr_b, b"ball");

            let ValueOrSize::Value(xattrs) =
                test_file.node().list_xattrs(&current_task, usize::MAX).expect("list_xattr failed")
            else {
                panic!("expected ValueOrSize::Value");
            };
            assert_eq!(
                xattrs.into_iter().collect::<HashSet<_>>(),
                ["user.a".into(), "user.b".into()].into_iter().collect::<HashSet<_>>(),
            );

            {
                let info = test_file.node().info();
                assert_eq!(info.mode, FileMode::from_bits(0o100640));
                assert_eq!(info.uid, 49152); // These values come from the test image generated in
                assert_eq!(info.gid, 24403); // ext4_to_pkg.
            }

            let test_symlink = test_dir
                .lookup_child(&current_task, &mut context, "symlink".into())
                .expect("lookup failed");

            if let SymlinkTarget::Path(target) =
                test_symlink.readlink(&current_task).expect("readlink failed")
            {
                assert_eq!(&target, "file");
            } else {
                panic!("unexpected symlink type");
            }

            let opened_dir = test_dir.open(&current_task, OpenFlags::RDONLY).expect("open failed");

            let mut sink = TestDirentSink::new();
            opened_dir.readdir(&current_task, &mut sink).expect("readdir failed");

            assert_eq!(
                sink.entries,
                [
                    (b".".into(), (test_dir.entry.node.ino, DirectoryEntryType::DIR)),
                    (b"..".into(), (root.entry.node.ino, DirectoryEntryType::DIR)),
                    (b"file".into(), (test_file.node().ino, DirectoryEntryType::REG)),
                    (b"symlink".into(), (test_symlink.entry.node.ino, DirectoryEntryType::LNK))
                ]
                .into()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_raw_metadata_encoding_matches_ext4_metadata() {
        let mut metadata = Metadata::new();
        metadata.insert_directory(ROOT_INODE_NUM, S_IFDIR | 0o755, 10, 20, Default::default());
        metadata.insert_file(3, S_IFREG | 0o644, 11, 21, Default::default());
        metadata.add_child(&["file"], 3);
        metadata.insert_symlink(4, "file".to_string(), S_IFLNK | 0o777, 12, 22, Default::default());
        metadata.add_child(&["link"], 4);

        let raw = encode_raw_metadata(&[
            RawNode {
                inode_num: ROOT_INODE_NUM,
                info: RawNodeInfo::Directory(&[("file", 3), ("link", 4)]),
                mode: S_IFDIR | 0o755,
                uid: 10,
                gid: 20,
            },
            RawNode {
                inode_num: 3,
                info: RawNodeInfo::File,
                mode: S_IFREG | 0o644,
                uid: 11,
                gid: 21,
            },
            RawNode {
                inode_num: 4,
                info: RawNodeInfo::Symlink("file"),
                mode: S_IFLNK | 0o777,
                uid: 12,
                gid: 22,
            },
        ]);

        assert_eq!(raw, metadata.serialize());
    }

    #[::fuchsia::test]
    async fn test_malformed_root_metadata_returns_error() {
        let scope = vfs::ExecutionScope::new();
        let valid_proxy = serve_bundle_dir(
            &scope,
            encode_raw_metadata(&[RawNode::new(
                ROOT_INODE_NUM,
                RawNodeInfo::Directory(&[]),
                S_IFDIR | 0o755,
            )]),
        );

        let cases: &[(&'static str, &[RawNode<'_>])] = &[
            ("empty metadata (missing root inode)", &[]),
            (
                "non-root directory only (missing root inode)",
                &[RawNode::new(3, RawNodeInfo::Directory(&[]), S_IFDIR | 0o755)],
            ),
            (
                "root inode is a regular file",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::File, S_IFREG | 0o644)],
            ),
            (
                "root inode is a regular file with directory mode",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::File, S_IFDIR | 0o755)],
            ),
            (
                "root inode is a symlink",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Symlink("target"), S_IFLNK | 0o777)],
            ),
            (
                "root inode is a symlink with directory mode",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Symlink("target"), S_IFDIR | 0o755)],
            ),
            (
                "root directory has mode 0",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Directory(&[]), 0)],
            ),
            (
                "root directory has S_IFREG mode",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Directory(&[]), S_IFREG | 0o755)],
            ),
            (
                "root directory has S_IFLNK mode",
                &[RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Directory(&[]), S_IFLNK | 0o755)],
            ),
        ];

        let malformed_cases: Vec<(&'static str, bool, fio::DirectorySynchronousProxy)> = cases
            .iter()
            .map(|(case_name, nodes)| {
                let bytes = encode_raw_metadata(nodes);
                let rejected_on_deserialize = Metadata::deserialize(&bytes).is_err();
                (*case_name, rejected_on_deserialize, serve_bundle_dir(&scope, bytes))
            })
            .collect();

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let valid_fs = RemoteBundle::new_fs_in_base(
                kernel,
                &valid_proxy,
                FileSystemOptions { source: "bundle".into(), ..Default::default() },
                fio::PERM_READABLE,
            );
            assert!(valid_fs.is_ok(), "valid minimal root bundle should mount");

            for (case_name, rejected_on_deserialize, proxy) in malformed_cases {
                let err = RemoteBundle::new_fs_in_base(
                    kernel,
                    &proxy,
                    FileSystemOptions { source: "bundle".into(), ..Default::default() },
                    fio::PERM_READABLE,
                )
                .err()
                .unwrap_or_else(|| {
                    panic!("expected error for malformed metadata case: {case_name}")
                });
                if rejected_on_deserialize {
                    assert!(
                        err.chain().any(|cause| cause.is::<MetadataError>()),
                        "expected MetadataError for {case_name}, got: {err:#}"
                    );
                } else {
                    assert!(
                        err.to_string().contains("Root node"),
                        "expected root node validation error for {case_name}, got: {err:#}"
                    );
                }
            }
        })
        .await;

        scope.shutdown();
        scope.wait().await;
    }

    #[::fuchsia::test]
    async fn test_malformed_child_lookup_and_readdir() {
        let scope = vfs::ExecutionScope::new();
        let mismatched_children_bytes = encode_raw_metadata(&[
            RawNode::new(
                ROOT_INODE_NUM,
                RawNodeInfo::Directory(&[
                    ("bad_dir", 3),
                    ("bad_file", 4),
                    ("bad_symlink", 5),
                    ("dangling", 99),
                ]),
                S_IFDIR | 0o755,
            ),
            RawNode::new(3, RawNodeInfo::Directory(&[]), S_IFREG | 0o755),
            RawNode::new(4, RawNodeInfo::File, S_IFDIR | 0o644),
            RawNode::new(5, RawNodeInfo::Symlink("target"), 0),
        ]);
        let mismatched_children_deserializes =
            Metadata::deserialize(&mismatched_children_bytes).is_ok();
        let mismatched_children_proxy = serve_bundle_dir(&scope, mismatched_children_bytes);

        let invalid_name_bytes = encode_raw_metadata(&[
            RawNode::new(ROOT_INODE_NUM, RawNodeInfo::Directory(&[("a/b", 3)]), S_IFDIR | 0o755),
            RawNode::new(3, RawNodeInfo::File, S_IFREG | 0o644),
        ]);
        let invalid_name_deserializes = Metadata::deserialize(&invalid_name_bytes).is_ok();
        let invalid_name_proxy = serve_bundle_dir(&scope, invalid_name_bytes);

        // `ext4_metadata::Metadata::deserialize` does not enforce `NAME_MAX`, so an entry name
        // exceeding `NAME_MAX` bytes always mounts and directly exercises `readdir` validation.
        let overlong_name = "a".repeat(NAME_MAX as usize + 1);
        let overlong_name_bytes = encode_raw_metadata(&[
            RawNode::new(
                ROOT_INODE_NUM,
                RawNodeInfo::Directory(&[(&overlong_name, 3)]),
                S_IFDIR | 0o755,
            ),
            RawNode::new(3, RawNodeInfo::File, S_IFREG | 0o644),
        ]);
        let overlong_name_proxy = serve_bundle_dir(&scope, overlong_name_bytes);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let options = || FileSystemOptions { source: "bundle".into(), ..Default::default() };

            let mismatched_mount = RemoteBundle::new_fs_in_base(
                kernel,
                &mismatched_children_proxy,
                options(),
                fio::PERM_READABLE,
            );
            if mismatched_children_deserializes {
                let fs = mismatched_mount
                    .expect("mount should succeed when Metadata::deserialize accepts input");
                let ns = Namespace::new(fs);
                let root = ns.root();
                let mut context = LookupContext::new(SymlinkMode::NoFollow);

                for child_name in ["bad_dir", "bad_file", "bad_symlink", "dangling"] {
                    let result = root.lookup_child(current_task, &mut context, child_name.into());
                    assert_eq!(
                        result.err(),
                        Some(errno!(EIO)),
                        "expected EIO looking up malformed child {child_name}"
                    );
                }

                let opened_root =
                    root.open(current_task, OpenFlags::RDONLY).expect("open root failed");
                let mut sink = TestDirentSink::new();
                assert_eq!(opened_root.readdir(current_task, &mut sink), Err(errno!(EIO)));
            } else {
                let err = mismatched_mount.err().expect("expected deserialization error");
                assert!(
                    err.chain().any(|cause| cause.is::<MetadataError>()),
                    "expected MetadataError for malformed children, got: {err:#}"
                );
            }

            let invalid_name_mount = RemoteBundle::new_fs_in_base(
                kernel,
                &invalid_name_proxy,
                options(),
                fio::PERM_READABLE,
            );
            if invalid_name_deserializes {
                let fs = invalid_name_mount
                    .expect("mount should succeed when Metadata::deserialize accepts input");
                let ns = Namespace::new(fs);
                let root = ns.root();
                let opened_root =
                    root.open(current_task, OpenFlags::RDONLY).expect("open root failed");
                let mut sink = TestDirentSink::new();
                assert_eq!(opened_root.readdir(current_task, &mut sink), Err(errno!(EIO)));
            } else {
                let err = invalid_name_mount.err().expect("expected deserialization error");
                assert!(
                    err.chain().any(|cause| cause.is::<MetadataError>()),
                    "expected MetadataError for invalid entry name, got: {err:#}"
                );
            }

            let overlong_fs = RemoteBundle::new_fs_in_base(
                kernel,
                &overlong_name_proxy,
                options(),
                fio::PERM_READABLE,
            )
            .expect("overlong entry name bundle should mount");
            let overlong_ns = Namespace::new(overlong_fs);
            let overlong_root =
                overlong_ns.root().open(current_task, OpenFlags::RDONLY).expect("open root failed");
            let mut overlong_sink = TestDirentSink::new();
            assert_eq!(overlong_root.readdir(current_task, &mut overlong_sink), Err(errno!(EIO)));
        })
        .await;

        scope.shutdown();
        scope.wait().await;
    }

    #[::fuchsia::test]
    async fn test_readdir_offset_arithmetic() {
        struct MaxOffsetAfterFirstEntrySink {
            offset: off_t,
            added: usize,
        }

        impl DirentSink for MaxOffsetAfterFirstEntrySink {
            fn add(
                &mut self,
                _inode_num: ino_t,
                _offset: off_t,
                _entry_type: DirectoryEntryType,
                _name: &FsStr,
            ) -> Result<(), Errno> {
                self.added += 1;
                self.offset = off_t::MAX;
                Ok(())
            }

            fn offset(&self) -> off_t {
                self.offset
            }
        }

        let scope = vfs::ExecutionScope::new();
        let bundle_proxy = serve_bundle_dir(
            &scope,
            encode_raw_metadata(&[
                RawNode::new(
                    ROOT_INODE_NUM,
                    RawNodeInfo::Directory(&[("a", 3), ("b", 4), ("c", 5)]),
                    S_IFDIR | 0o755,
                ),
                RawNode::new(3, RawNodeInfo::File, S_IFREG | 0o644),
                RawNode::new(4, RawNodeInfo::Directory(&[]), S_IFDIR | 0o755),
                RawNode::new(5, RawNodeInfo::Symlink("a"), S_IFLNK | 0o777),
            ]),
        );

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteBundle::new_fs_in_base(
                current_task.kernel(),
                &bundle_proxy,
                FileSystemOptions { source: "bundle".into(), ..Default::default() },
                fio::PERM_READABLE,
            )
            .expect("mount failed");
            let ns = Namespace::new(fs);
            let opened_root =
                ns.root().open(current_task, OpenFlags::RDONLY).expect("open root failed");

            // Negative sink offsets must return EINVAL rather than underflowing.
            for negative_offset in [-1, off_t::MIN] {
                let mut sink = TestDirentSink::with_offset(negative_offset);
                assert_eq!(opened_root.readdir(current_task, &mut sink), Err(errno!(EINVAL)));
                assert!(sink.entries.is_empty());
            }

            // Read ".", "..", and the first entry ("a"), then resume mid-directory from offset 3.
            let mut partial_sink = TestDirentSink::with_limit(0, 3);
            assert_eq!(opened_root.readdir(current_task, &mut partial_sink), Err(errno!(ENOSPC)));
            assert_eq!(partial_sink.offset, 3);
            assert_eq!(
                partial_sink.entries,
                [
                    (b".".into(), (ROOT_INODE_NUM, DirectoryEntryType::DIR)),
                    (b"..".into(), (ROOT_INODE_NUM, DirectoryEntryType::DIR)),
                    (b"a".into(), (3, DirectoryEntryType::REG)),
                ]
                .into()
            );

            let mut resumed_sink = TestDirentSink::with_offset(partial_sink.offset);
            opened_root.readdir(current_task, &mut resumed_sink).expect("resumed readdir failed");
            assert_eq!(resumed_sink.offset, 5);
            assert_eq!(
                resumed_sink.entries,
                [
                    (b"b".into(), (4, DirectoryEntryType::DIR)),
                    (b"c".into(), (5, DirectoryEntryType::LNK)),
                ]
                .into()
            );

            // Seeking to off_t::MAX and reading at off_t::MAX succeeds with no remaining entries.
            assert_eq!(opened_root.seek(current_task, SeekTarget::Set(off_t::MAX)), Ok(off_t::MAX));
            let mut max_sink = TestDirentSink::with_offset(off_t::MAX);
            opened_root.readdir(current_task, &mut max_sink).expect("readdir at off_t::MAX failed");
            assert!(max_sink.entries.is_empty());

            // Reaching off_t::MAX while more entries remain returns EIO instead of overflowing.
            let mut overflow_sink = MaxOffsetAfterFirstEntrySink { offset: 2, added: 0 };
            assert_eq!(opened_root.readdir(current_task, &mut overflow_sink), Err(errno!(EIO)));
            assert_eq!(overflow_sink.added, 1);
        })
        .await;

        scope.shutdown();
        scope.wait().await;
    }

    #[::fuchsia::test]
    fn test_validated_file_mode_and_to_fs_node_info() {
        let valid_dir = make_node(RawNodeInfo::Directory(&[]), S_IFDIR | 0o755, 100, 200);
        assert_eq!(validated_file_mode(&valid_dir), Ok(FileMode::from_bits(0o40755)));
        let dir_info = to_fs_node_info(&valid_dir).expect("valid directory node");
        assert_eq!(dir_info.mode, FileMode::from_bits(0o40755));
        assert_eq!(dir_info.uid, 100);
        assert_eq!(dir_info.gid, 200);

        let valid_file = make_node(RawNodeInfo::File, S_IFREG | 0o644, 1, 2);
        assert_eq!(validated_file_mode(&valid_file), Ok(FileMode::from_bits(0o100644)));
        assert!(to_fs_node_info(&valid_file).is_ok());

        let valid_symlink = make_node(RawNodeInfo::Symlink("target"), S_IFLNK | 0o777, 3, 4);
        assert_eq!(validated_file_mode(&valid_symlink), Ok(FileMode::from_bits(0o120777)));
        assert!(to_fs_node_info(&valid_symlink).is_ok());

        let invalid_nodes = [
            make_node(RawNodeInfo::Directory(&[]), 0, 0, 0),
            make_node(RawNodeInfo::Directory(&[]), S_IFREG | 0o755, 0, 0),
            make_node(RawNodeInfo::Directory(&[]), S_IFLNK | 0o755, 0, 0),
            make_node(RawNodeInfo::Directory(&[]), FileMode::IFCHR.bits() as u16 | 0o666, 0, 0),
            make_node(RawNodeInfo::File, 0, 0, 0),
            make_node(RawNodeInfo::File, S_IFDIR | 0o755, 0, 0),
            make_node(RawNodeInfo::File, S_IFLNK | 0o777, 0, 0),
            make_node(RawNodeInfo::File, FileMode::IFIFO.bits() as u16 | 0o644, 0, 0),
            make_node(RawNodeInfo::Symlink("target"), 0, 0, 0),
            make_node(RawNodeInfo::Symlink("target"), S_IFDIR | 0o755, 0, 0),
            make_node(RawNodeInfo::Symlink("target"), S_IFREG | 0o644, 0, 0),
            make_node(RawNodeInfo::Symlink("target"), FileMode::IFSOCK.bits() as u16 | 0o777, 0, 0),
        ];

        for invalid_node in &invalid_nodes {
            assert_eq!(validated_file_mode(invalid_node), Err(errno!(EIO)));
            assert_eq!(to_fs_node_info(invalid_node).err(), Some(errno!(EIO)));
        }

        assert!(is_valid_entry_name("file"));
        assert!(is_valid_entry_name("a.b"));
        assert!(is_valid_entry_name("..hidden"));
        assert!(is_valid_entry_name(&"a".repeat(NAME_MAX as usize)));
        assert!(!is_valid_entry_name(""));
        assert!(!is_valid_entry_name("."));
        assert!(!is_valid_entry_name(".."));
        assert!(!is_valid_entry_name("a/b"));
        assert!(!is_valid_entry_name("a\0b"));
        assert!(!is_valid_entry_name(&"a".repeat(NAME_MAX as usize + 1)));
    }
}
