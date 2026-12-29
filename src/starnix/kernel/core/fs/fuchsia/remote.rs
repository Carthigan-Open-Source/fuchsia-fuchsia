// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::fs::fuchsia::RemoteUnixDomainSocket;
use crate::fs::fuchsia::remote_volume::RemoteVolume;
use crate::fs::fuchsia::sync_file::{SyncFence, SyncFile, SyncPoint, Timeline};
use crate::fs::fuchsia::zxio::{zxio_query_events, zxio_wait_async};
use crate::mm::memory::MemoryObject;
use crate::mm::{MemoryAccessorExt, ProtectionFlags, VMEX_RESOURCE};
use crate::security;
use crate::task::container_namespace::{NamespaceNodePurpose, NsMountLease};
use crate::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, Waiter};
use crate::vfs::buffers::{InputBuffer, OutputBuffer, with_iovec_segments};
use crate::vfs::file_server::serve_file_tagged;
use crate::vfs::fsverity::FsVerityState;
use crate::vfs::pipe::{Pipe, new_pipe_file};
use crate::vfs::socket::{Socket, SocketFile, SocketHandle, ZxioBackedSocket};
use crate::vfs::{
    self, Anon, AppendLockWriteGuard, CacheMode, DEFAULT_BYTES_PER_BLOCK, DirEntry, DirEntryOps,
    DirectoryEntryType, DirentSink, FallocMode, FileHandle, FileObject, FileOps, FileSystem,
    FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode, FsNodeAttrFlags, FsNodeFlags,
    FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, LookupVec, MemoryRegularFile, PosixAcl,
    PosixAclCachePolicy, PosixAclKind, PosixAclSetOp, RenameContext, RevalidateResult, SeekTarget,
    StatxFlags, SymlinkTarget, TimestampPolicy, XattrOp, XattrStorage, default_seek,
    fileops_impl_directory, fileops_impl_nonseekable, fileops_impl_noop_sync,
    fileops_impl_seekable, fs_node_impl_not_dir, fs_node_impl_symlink, fs_node_impl_xattr_delegate,
};
use bstr::ByteSlice;
use fidl::endpoints::DiscoverableProtocolMarker as _;
use fidl_fuchsia_io as fio;
use fidl_fuchsia_starnix_binder as fbinder;
use fidl_fuchsia_unknown as funknown;
use fs_args::MountParams;
use fuchsia_runtime::UtcInstant;
use smallvec::{SmallVec, smallvec};
use starnix_crypt::EncryptionKeyId;
use starnix_logging::{CATEGORY_STARNIX_MM, impossible_error, log_warn, track_stub};
use starnix_rcu::RcuReadScope;
use starnix_sync::{
    DynamicLockDepRwLock, FuchsiaRemoteMemoryLock, FuchsiaRemoteTargetLock, LockDepMutex,
    LockDepReadGuard, LockDepRwLock, LockDepWriteGuard, LockGuarded, WriteProofToken,
};
use starnix_syscalls::{SUCCESS, SyscallArg, SyscallResult};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::{Credentials, FsCred};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{ENOENT, Errno};
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::mount_flags::FileSystemFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::user_address::UserRef;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    __kernel_fsid_t, SYNC_IOC_MERGE, XATTR_NAME_SELINUX, errno, error, from_status_like_fdio,
    fsverity_descriptor, gid_t, mode, off_t, statfs, uid_t,
};
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Weak};
use sync_io_client::{RemoteIo, SyncIo, SyncIoDirectory};
use syncio::zxio::{
    ZXIO_OBJECT_TYPE_NONE, ZXIO_OBJECT_TYPE_PACKET_SOCKET, ZXIO_OBJECT_TYPE_RAW_SOCKET,
    ZXIO_OBJECT_TYPE_STREAM_SOCKET, ZXIO_OBJECT_TYPE_SYNCHRONOUS_DATAGRAM_SOCKET,
};
use syncio::{AllocateMode, XattrSetMode, Zxio, zxio_fsverity_descriptor_t, zxio_node_attr_has_t};
use zx::Counter;

/// Optional mount-time overrides for reported node ownership and permission bits (`uid=`, `gid=`,
/// `fmode=`, `dmode=`), permitted only on read-only mounts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct NodeAttrOverrides {
    uid: Option<uid_t>,
    gid: Option<gid_t>,
    fmode: Option<FileMode>,
    dmode: Option<FileMode>,
}

impl NodeAttrOverrides {
    fn is_empty(&self) -> bool {
        self.uid.is_none() && self.gid.is_none() && self.fmode.is_none() && self.dmode.is_none()
    }

    fn apply(&self, info: &mut FsNodeInfo) {
        if let Some(uid) = self.uid {
            info.uid = uid;
        }
        if let Some(gid) = self.gid {
            info.gid = gid;
        }
        let mode_override = if info.mode.is_dir() {
            self.dmode
        } else if info.mode.is_lnk() {
            None
        } else {
            self.fmode
        };
        if let Some(perms) = mode_override {
            info.mode = perms.with_type(info.mode.fmt());
        }
    }
}

fn parse_mode_option(options: &FileSystemOptions, name: &[u8]) -> Result<Option<FileMode>, Errno> {
    let Some(raw) = options.params.get(name) else {
        return Ok(None);
    };
    let mode = FileMode::from_string(raw.as_ref())?;
    if mode.intersects(!FileMode::PERMISSIONS) {
        return error!(EINVAL);
    }
    Ok(Some(mode))
}

/// Rejects any `uid`, `gid`, `fmode`, or `dmode` mount attribute override options with `EINVAL`.
pub fn reject_attr_overrides(options: &FileSystemOptions) -> Result<(), Errno> {
    parse_attr_overrides(options, true).map(|_| ())
}

fn parse_attr_overrides(
    options: &FileSystemOptions,
    writable: bool,
) -> Result<NodeAttrOverrides, Errno> {
    let overrides = NodeAttrOverrides {
        uid: options.params.get_as::<uid_t>(b"uid")?,
        gid: options.params.get_as::<gid_t>(b"gid")?,
        fmode: parse_mode_option(options, b"fmode")?,
        dmode: parse_mode_option(options, b"dmode")?,
    };
    if !overrides.is_empty() && writable {
        return error!(EINVAL);
    }
    Ok(overrides)
}

const WRITABLE_RIGHTS: fio::Flags = fio::Flags::PERM_WRITE_BYTES
    .union(fio::Flags::PERM_MODIFY_DIRECTORY)
    .union(fio::Flags::PERM_UPDATE_ATTRIBUTES)
    .union(fio::Flags::PERM_INHERIT_WRITE);

fn parse_flag_param(params: &MountParams, name: &[u8]) -> Result<bool, Errno> {
    match params.get(FsStr::new(name)) {
        Some(val) if val.is_empty() => Ok(true),
        Some(_) => error!(EINVAL),
        None => Ok(false),
    }
}

fn parse_flag_option(options: &FileSystemOptions, name: &[u8]) -> Result<bool, Errno> {
    parse_flag_param(&options.params, name)
}

pub(super) fn parse_casefold_option(options: &FileSystemOptions) -> Result<bool, Errno> {
    parse_flag_option(options, b"casefold")
}

pub(super) fn parse_uncached_option(options: &FileSystemOptions) -> Result<bool, Errno> {
    parse_flag_option(options, b"uncached")
}

pub fn new_remote_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    parse_casefold_option(&options)?;
    let read_only = options.flags.contains(FileSystemFlags::RDONLY);
    parse_attr_overrides(&options, !read_only)?;
    let uncached = parse_uncached_option(&options)?;
    if uncached && !read_only {
        return error!(EINVAL);
    }
    let kernel = current_task.kernel();
    let requested_path = std::str::from_utf8(&options.source)
        .map_err(|_| errno!(EINVAL, "source path is not utf8"))?;
    let mut open_rights = fio::PERM_READABLE;
    let mut create_flags = fio::PERM_READABLE | fio::Flags::PROTOCOL_DIRECTORY;
    if !read_only {
        open_rights |= fio::PERM_WRITABLE;
        create_flags |= fio::PERM_WRITABLE | fio::Flags::FLAG_MAYBE_CREATE;
    }
    let (root_proxy, subdir, ns_lease) = kernel.open_ns_dir(
        current_task,
        requested_path,
        create_flags,
        NamespaceNodePurpose::DirectoryMount { read_only },
    )?;
    let subdir = if subdir.is_empty() { ".".to_string() } else { subdir };
    let mut subdir_options = options;
    subdir_options.source = subdir.into();
    new_remotefs_in_root_with_lease(kernel, &root_proxy, subdir_options, open_rights, ns_lease)
}

/// Create a filesystem to access the content of the fuchsia directory available
/// at `options.source` inside `root`.
///
/// Read-only mounts enable negative dentry caching unless the `uncached` mount option is set;
/// callers mounting read-only without `uncached` must pass an immutable root (such as a package
/// directory).
pub fn new_remotefs_in_root(
    kernel: &Kernel,
    root: &fio::DirectorySynchronousProxy,
    options: FileSystemOptions,
    rights: fio::Flags,
) -> Result<FileSystemHandle, Errno> {
    new_remotefs_in_root_with_lease(kernel, root, options, rights, None)
}

fn new_remotefs_in_root_with_lease(
    kernel: &Kernel,
    root: &fio::DirectorySynchronousProxy,
    options: FileSystemOptions,
    rights: fio::Flags,
    ns_lease: Option<NsMountLease>,
) -> Result<FileSystemHandle, Errno> {
    // Enable negative caching for leased or read-only mounts (consistent with positive dcache,
    // which assumes no out-of-band mutations on mounted namespace dirs).
    let cache_negative_dentries = ns_lease.is_some() || !rights.contains(fio::PERM_WRITABLE);
    let root = syncio::directory_open_directory_async(
        root,
        std::str::from_utf8(&options.source)
            .map_err(|_| errno!(EINVAL, "source path is not utf8"))?,
        rights,
    )
    .map_err(|e| errno!(EIO, format!("Failed to open root: {e}")))?;
    RemoteFs::new_fs_with_name_and_lease(
        kernel,
        root.into_channel(),
        options,
        rights,
        "remotefs",
        ns_lease,
        cache_negative_dentries,
    )
}

pub struct RemoteFs<I> {
    // If true, trust the remote file system's IDs (which requires that the remote file system does
    // not span mounts).  This must be true to properly support hard links.  If this is false, the
    // same node can end up having different IDs as it leaves and reenters the node cache.
    // TODO(https://fxbug.dev/42081972): At the time of writing, package directories do not have
    // unique IDs so this *must* be false in that case.
    use_remote_ids: bool,

    root_io: I,

    // The rights used for the root node.
    root_rights: fio::Flags,

    /// Whether casefolding is enabled for this mount via the `casefold` mount option.
    casefold: bool,

    /// Whether this mount is exclusive or immutable, allowing negative dentry caching.
    cache_negative_dentries: bool,

    /// Whether the underlying remote filesystem supports POSIX.1e ACLs (only Fxfs as of 2026-12-14).
    supports_posix_acl: bool,

    /// Mount-time overrides for reported node `uid`, `gid`, `fmode`, and `dmode`.
    attr_overrides: NodeAttrOverrides,

    /// Whether metadata and dentry caching are disabled for this read-only mount so an external
    /// Fuchsia component can write directly to the backing directory without confusing Starnix.
    /// Mutating access attributes (`mode`, `uid`, `gid`, and `selinux_context`) on existing nodes
    /// is not supported: they are read when the node is first opened and then cached.
    uncached: bool,

    name: &'static str,

    _ns_lease: Option<NsMountLease>,
}

impl<I: 'static> RemoteFs<I> {
    fn try_from_fs(fs: &FileSystem) -> Option<&RemoteFs<I>> {
        if let Some(remote_vol) = fs.downcast_ops::<RemoteVolume<I>>() {
            Some(remote_vol.remotefs())
        } else {
            fs.downcast_ops::<RemoteFs<I>>()
        }
    }

    fn root_rights(fs: &FileSystem) -> fio::Flags {
        Self::try_from_fs(fs).map_or(
            fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE | fio::Flags::PERM_INHERIT_EXECUTE,
            |fs_ops| fs_ops.root_rights,
        )
    }

    fn has_remote_ids(fs: &FileSystem) -> bool {
        Self::try_from_fs(fs).is_some_and(|fs_ops| fs_ops.use_remote_ids)
    }

    fn attr_overrides(fs: &FileSystem) -> NodeAttrOverrides {
        Self::try_from_fs(fs)
            .map_or_else(NodeAttrOverrides::default, |fs_ops| fs_ops.attr_overrides)
    }

    fn is_uncached(fs: &FileSystem) -> bool {
        Self::try_from_fs(fs).is_some_and(|fs_ops| fs_ops.uncached)
    }
}

const REMOTE_FS_MAGIC: u32 = u32::from_be_bytes(*b"f.io");
const DYNAMIC_FS_BYTES_PER_INODE_FALLBACK: u64 = 16384; // 16 KiB

impl<I: SyncIo> FileSystemOps for RemoteFs<I> {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        if let Ok(info) = self.root_io.query_filesystem() {
            let (total_blocks, free_blocks) = if info.block_size > 0 {
                (
                    (info.total_bytes / u64::from(info.block_size)).try_into().unwrap_or(i64::MAX),
                    ((info.total_bytes.saturating_sub(info.used_bytes))
                        / u64::from(info.block_size))
                    .try_into()
                    .unwrap_or(i64::MAX),
                )
            } else {
                (0, 0)
            };

            let total_nodes = std::cmp::min(
                info.total_nodes,
                info.total_bytes / DYNAMIC_FS_BYTES_PER_INODE_FALLBACK,
            );
            let free_nodes = total_nodes.saturating_sub(info.used_nodes);

            let fsid = __kernel_fsid_t {
                val: [(info.fs_id & 0xffffffff) as i32, ((info.fs_id >> 32) & 0xffffffff) as i32],
            };

            return Ok(statfs {
                f_type: info.fs_type as i64,
                f_bsize: info.block_size.into(),
                f_blocks: total_blocks,
                f_bfree: free_blocks,
                f_bavail: free_blocks,
                f_files: total_nodes.try_into().unwrap_or(i64::MAX),
                f_ffree: free_nodes.try_into().unwrap_or(i64::MAX),
                f_fsid: fsid,
                f_namelen: info.max_filename_size.try_into().unwrap_or(0),
                f_frsize: info.block_size.into(),
                ..statfs::default()
            });
        }
        Ok(default_statfs(REMOTE_FS_MAGIC))
    }

    fn name(&self) -> &'static FsStr {
        self.name.into()
    }

    fn is_storage_backed(&self) -> bool {
        true
    }

    fn uses_external_node_ids(&self) -> bool {
        self.use_remote_ids
    }

    fn has_casefold_support(&self) -> bool {
        self.casefold
    }

    fn can_cache_negative_dentries(&self) -> bool {
        self.cache_negative_dentries
    }

    fn supports_posix_acl(&self) -> bool {
        self.supports_posix_acl
    }

    fn rename(
        &self,
        _fs: &FileSystem,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        RemoteNode::<I>::rename(current_task, context, old_name, new_name)
    }

    fn sync(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<(), Errno> {
        self.root_io.sync().map_err(map_sync_error)
    }

    fn timestamp_policy(&self) -> TimestampPolicy {
        TimestampPolicy::FilesystemManaged
    }

    fn reconfigure(
        &self,
        _current_task: &CurrentTask,
        mut flags: FileSystemFlags,
        params: &MountParams,
    ) -> Result<FileSystemFlags, Errno> {
        let uncached = parse_flag_param(params, b"uncached")?;
        if uncached && !self.uncached {
            return error!(EINVAL);
        }
        if params.keys().count() > usize::from(uncached) {
            track_stub!(TODO("https://fxbug.dev/322875506"), "MS_REMOUNT: Updating data");
        }
        if !self.root_rights.contains(fio::PERM_WRITABLE) {
            flags |= FileSystemFlags::RDONLY;
        }
        Ok(flags)
    }
}

/// Factory is a helper that creates the appropriate node type when creating a node.  See
/// LookupFactory below for a helper that is specialised for the lookup case.  Nodes are created
/// uncached for uncached mounts, clean if attributes are returned in `OnRepresentation`, or dirty
/// otherwise.
struct Factory<'a> {
    node_info: &'a mut FsNodeInfo,
    uncached: bool,
    writable_connection: bool,
}

impl<'a> Factory<'a> {
    fn new(node_info: &'a mut FsNodeInfo, uncached: bool, writable_connection: bool) -> Self {
        Self { node_info, uncached, writable_connection }
    }

    fn initial_info_state(&self, has_attributes: bool) -> InitialInfoState {
        if self.uncached {
            InitialInfoState::Uncached
        } else if has_attributes {
            InitialInfoState::InSync
        } else {
            InitialInfoState::Dirty
        }
    }
}

impl<'a, I: SyncIo> sync_io_client::Factory<I> for Factory<'a> {
    type Result = Result<(Box<dyn FsNodeOps>, u64), Errno>;

    fn create_node(self, _io: I, _info: fio::NodeInfo) -> Self::Result {
        // `Factory` is only used when opening the mount root (`PROTOCOL_DIRECTORY`) or creating
        // children (`PROTOCOL_DIRECTORY` / `PROTOCOL_FILE`), never with `PROTOCOL_NODE`, so a
        // `NodeInfo` representation is always unexpected from the peer.
        error!(EIO)
    }

    fn create_directory(self, io: I, info: fio::DirectoryInfo) -> Self::Result {
        if !self.node_info.mode.is_dir() {
            return error!(EIO);
        }
        let initial_info_state = self.initial_info_state(info.attributes.is_some());
        let attrs = get_attributes(&info.attributes);
        let id = attrs.immutable_attributes.id.unwrap_or(fio::INO_UNKNOWN);
        if let Some(mode) = attrs.mutable_attributes.mode {
            let mode = FileMode::from_bits(mode);
            if !is_valid_file_mode(mode) || !mode.is_dir() {
                return error!(EIO);
            }
            self.node_info.mode = mode;
        }
        if let Some(uid) = attrs.mutable_attributes.uid {
            self.node_info.uid = uid;
        }
        if let Some(gid) = attrs.mutable_attributes.gid {
            self.node_info.gid = gid;
        }
        update_info_from_fidl(
            self.node_info,
            &attrs.mutable_attributes,
            &attrs.immutable_attributes,
        );
        Ok((
            Box::new(RemoteNode::new(
                io,
                initial_info_state,
                attrs.immutable_attributes.change_time,
                self.writable_connection,
            )),
            id,
        ))
    }

    fn create_file(self, io: I, info: fio::FileInfo) -> Self::Result {
        if !(self.node_info.mode.is_reg() || self.node_info.mode.is_special()) {
            return error!(EIO);
        }
        let initial_info_state = self.initial_info_state(info.attributes.is_some());
        let attrs = get_attributes(&info.attributes);
        if let Some(mode) = attrs.mutable_attributes.mode {
            let mode = FileMode::from_bits(mode);
            if !is_valid_file_mode(mode) || mode.fmt() != self.node_info.mode.fmt() {
                return error!(EIO);
            }
        }
        let id = attrs.immutable_attributes.id.unwrap_or(fio::INO_UNKNOWN);
        let ops: Box<dyn FsNodeOps> = if self.node_info.mode.is_special() {
            Box::new(RemoteSpecialNode::new(
                io,
                initial_info_state,
                attrs.immutable_attributes.change_time,
                self.writable_connection,
            ))
        } else {
            Box::new(RemoteNode::new(
                io,
                initial_info_state,
                attrs.immutable_attributes.change_time,
                self.writable_connection,
            ))
        };
        update_info_from_fidl(
            self.node_info,
            &attrs.mutable_attributes,
            &attrs.immutable_attributes,
        );
        Ok((ops, id))
    }

    fn create_symlink(self, _io: I, _info: fio::SymlinkInfo) -> Self::Result {
        // `Factory` only handles directory mounts and directory/file creation (`mkdir`, `mknod`,
        // `create_tmpfile`); symlinks are created directly via `SyncIo::create_symlink`, so a
        // `SymlinkInfo` representation is unexpected here.
        error!(EIO)
    }
}

/// LookupFactory is an optimised version of Factory which is used only for lookup.  All the
/// functions create nodes that are uncached on uncached mounts, or initially clean on cached
/// mounts (which works because lookup always requests all attributes).
struct LookupFactory<'a> {
    fs: &'a FileSystemHandle,
    current_task: &'a CurrentTask,
    writable_connection: bool,
}

impl<'a> LookupFactory<'a> {
    fn new(
        fs: &'a FileSystemHandle,
        current_task: &'a CurrentTask,
        writable_connection: bool,
    ) -> Self {
        Self { fs, current_task, writable_connection }
    }

    fn get_node<I: SyncIo>(
        &self,
        io: I,
        attributes: &fio::NodeAttributes2,
        expected_protocol: fio::NodeProtocolKinds,
        matches_representation: impl FnOnce(FileMode) -> bool,
        create_ops: impl FnOnce(I, FileMode) -> Box<dyn FsNodeOps>,
    ) -> Result<FsNodeHandle, Errno> {
        let fs = self.fs;
        let fio::NodeAttributes2 { mutable_attributes: mutable, immutable_attributes: immutable } =
            attributes;

        let mode = get_mode_from_fidl(
            mutable,
            immutable,
            expected_protocol,
            RemoteFs::<I>::root_rights(fs),
        )?;
        if !matches_representation(mode) {
            return error!(EIO);
        }
        if mutable.casefold.unwrap_or(false) && (!fs.has_casefold_support() || !mode.is_dir()) {
            return error!(EUCLEAN);
        }

        let id = immutable.id.unwrap_or(fio::INO_UNKNOWN);
        let node_id = if RemoteFs::<I>::has_remote_ids(fs) {
            if id == fio::INO_UNKNOWN {
                return error!(ENOTSUP);
            }
            id
        } else {
            fs.allocate_ino()
        };

        let node = fs.get_or_create_node(node_id, || {
            let uid = mutable.uid.unwrap_or(0);
            let gid = mutable.gid.unwrap_or(0);
            let owner = FsCred { uid, gid };
            let rdev = DeviceId::from_bits(mutable.rdev.unwrap_or(0));
            let fsverity_enabled = immutable.verity_enabled.unwrap_or(false);
            let protocols = immutable.protocols.unwrap_or(fio::NodeProtocolKinds::empty());
            // fsverity should not be enabled for non-regular file nodes.
            if fsverity_enabled
                && (!protocols.contains(fio::NodeProtocolKinds::FILE) || !mode.is_reg())
            {
                return error!(EINVAL);
            }

            let ops = create_ops(io, mode);
            let mut info = FsNodeInfo { rdev, ..FsNodeInfo::new(mode, owner) };
            RemoteFs::<I>::attr_overrides(fs).apply(&mut info);
            let child = FsNode::new_uncached(node_id, ops, fs, info, FsNodeFlags::empty());
            if fsverity_enabled {
                *child.fsverity.lock() = FsVerityState::FsVerity;
            }
            if let Some(fio::SelinuxContext::Data(data)) = mutable.selinux_context.as_ref() {
                security::fs_node_notify_security_context(
                    self.current_task,
                    &child,
                    FsStr::new(data),
                );
            }
            Ok(child)
        })?;

        node.update_info(|info| {
            if info.mode.fmt() != mode.fmt() {
                return error!(EIO);
            }
            let prev_ctime = info.time_status_change;
            update_info_from_fidl(info, mutable, immutable);
            if let Ok(base) = <&BaseNode<I>>::try_from(&**node) {
                base.clamp_ctime(info, immutable.change_time.is_some(), prev_ctime);
            }
            Ok(())
        })?;

        Ok(node)
    }

    fn initial_info_state<I: SyncIo + 'static>(&self) -> InitialInfoState {
        if RemoteFs::<I>::is_uncached(self.fs) {
            InitialInfoState::Uncached
        } else {
            InitialInfoState::InSync
        }
    }
}

impl<'a, I: SyncIo> sync_io_client::Factory<I> for LookupFactory<'a> {
    type Result = Result<FsNodeHandle, Errno>;

    fn create_node(self, _io: I, _info: fio::NodeInfo) -> Self::Result {
        // Lookups open entries without `PROTOCOL_NODE` (expecting directory, file, or symlink
        // representations), so a `NodeInfo` response indicates a malformed peer representation.
        error!(EIO)
    }

    fn create_directory(self, io: I, info: fio::DirectoryInfo) -> Self::Result {
        let initial_info_state = self.initial_info_state::<I>();
        let writable_connection = self.writable_connection;
        self.get_node(
            io,
            get_attributes(&info.attributes),
            fio::NodeProtocolKinds::DIRECTORY,
            |mode| mode.is_dir(),
            |io, _mode| {
                Box::new(RemoteNode::new(io, initial_info_state, None, writable_connection))
            },
        )
    }

    fn create_file(self, io: I, info: fio::FileInfo) -> Self::Result {
        let initial_info_state = self.initial_info_state::<I>();
        let writable_connection = self.writable_connection;
        self.get_node(
            io,
            get_attributes(&info.attributes),
            fio::NodeProtocolKinds::FILE,
            |mode| mode.is_reg() || mode.is_special(),
            |io, mode| {
                if mode.is_special() {
                    Box::new(RemoteSpecialNode::new(
                        io,
                        initial_info_state,
                        None,
                        writable_connection,
                    ))
                } else {
                    Box::new(RemoteNode::new(io, initial_info_state, None, writable_connection))
                }
            },
        )
    }

    fn create_symlink(self, io: I, mut info: fio::SymlinkInfo) -> Self::Result {
        let initial_info_state = self.initial_info_state::<I>();
        let mut target = info.target.take();
        if target.is_none() {
            return error!(EIO);
        }
        let writable_connection = self.writable_connection;
        let node = self.get_node(
            io,
            get_attributes(&info.attributes),
            fio::NodeProtocolKinds::SYMLINK,
            |mode| mode.is_lnk(),
            |io, _mode| {
                Box::new(RemoteSymlink::new(
                    BaseNode::new(io, initial_info_state, None, writable_connection),
                    target.take().unwrap(),
                ))
            },
        )?;
        // Encrypted symlinks that use fscrypt can be read as encrypted links when no key is
        // available.  When no key is available, directories will not cache their entries.  When,
        // the key is subsequently provided, the next time the symlink is read, we will come through
        // here, but since the node is cached, `get_or_create_node` will not create a new node
        // which, if we were to do nothing, would mean we'd keep the encrypted value for the target.
        // To address this, if no new node was created, we update the target of the existing node
        // here.  Once the key has been provided, the entry will be cached with the directory and
        // whilst the entry remains cached, `lookup` will not be called.
        if let Some(target) = target
            && let Some(symlink) = node.downcast_ops::<RemoteSymlink<I>>()
        {
            *symlink.target.write() = target.into_boxed_slice();
        }
        Ok(node)
    }
}

// A helper that makes it easy to deal with the rare case where no FIDL attributes are returned.
fn get_attributes(attrs: &Option<fio::NodeAttributes2>) -> &fio::NodeAttributes2 {
    static DEFAULT_NODE_ATTRIBUTES: LazyLock<fio::NodeAttributes2> =
        LazyLock::new(|| fio::NodeAttributes2 {
            mutable_attributes: Default::default(),
            immutable_attributes: Default::default(),
        });
    attrs.as_ref().unwrap_or_else(|| &*DEFAULT_NODE_ATTRIBUTES)
}

impl<I: SyncIo> RemoteFs<I> {
    pub fn new_with_io(
        root_io: I,
        root_rights: fio::Flags,
        options: &FileSystemOptions,
        name: &'static str,
    ) -> Result<(RemoteFs<I>, Box<dyn FsNodeOps>, FsNodeInfo, u64), Errno> {
        Self::new_with_io_internal(
            root_io,
            root_rights,
            options,
            name,
            /* allow_plain_options= */ false,
        )
    }

    fn new_with_io_internal(
        root_io: I,
        root_rights: fio::Flags,
        options: &FileSystemOptions,
        name: &'static str,
        allow_plain_options: bool,
    ) -> Result<(RemoteFs<I>, Box<dyn FsNodeOps>, FsNodeInfo, u64), Errno> {
        let casefold = parse_casefold_option(options)?;
        // Only plain `remotefs` mounts (`new_fs_with_name_and_lease`) accept read-only mount
        // options (`uid=`/`gid=`/`fmode=`/`dmode=` and `uncached`); reject them on wrapper
        // filesystems (`remotevol`, `erofs`) and on any mount holding write or inherit-write
        // rights.
        let attr_overrides = if allow_plain_options {
            parse_attr_overrides(options, root_rights.intersects(WRITABLE_RIGHTS))?
        } else {
            reject_attr_overrides(options)?;
            NodeAttrOverrides::default()
        };
        let uncached = parse_uncached_option(options)?;
        if uncached && (!allow_plain_options || root_rights.intersects(WRITABLE_RIGHTS)) {
            return error!(EINVAL);
        }
        let vfs_type = root_io
            .query_filesystem()
            .ok()
            .and_then(|i| fidl_fuchsia_fs::VfsType::from_primitive(i.fs_type));
        // `uncached` requires stable, non-reused remote inode IDs (`use_remote_ids`) so
        // revalidation can distinguish unchanged entries from replaced ones and preserve inode
        // identity and cross-FD locks.
        let (use_remote_ids, supports_casefold, supports_uncached, supports_posix_acl) =
            match vfs_type {
                Some(fidl_fuchsia_fs::VfsType::Fxfs) => (true, true, true, true),
                Some(fidl_fuchsia_fs::VfsType::Erofs) => (true, false, false, false),
                _ => (false, false, false, false),
            };
        let supports_posix_acl =
            supports_posix_acl && attr_overrides.fmode.is_none() && attr_overrides.dmode.is_none();
        if (casefold && !supports_casefold) || (uncached && !supports_uncached) {
            return error!(EINVAL);
        }

        // The OnRepresentation response will return an initial set of `attrs`.
        let default_mode = if root_rights.contains(fio::PERM_WRITABLE) {
            mode!(IFDIR, 0o777)
        } else {
            mode!(IFDIR, 0o555)
        };
        let mut root_open_flags =
            fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE | fio::Flags::PERM_INHERIT_EXECUTE;
        if root_rights.intersects(WRITABLE_RIGHTS) {
            root_open_flags |= fio::Flags::PERM_INHERIT_WRITE;
        }
        let mut node_info = FsNodeInfo::new(default_mode, FsCred::root());
        let (remote_node, node_id) = root_io
            .open(
                ".",
                root_open_flags,
                None,
                NODE_INFO_ATTRIBUTES
                    | fio::NodeAttributesQuery::ID
                    | fio::NodeAttributesQuery::CASEFOLD
                    | fio::NodeAttributesQuery::ENCRYPTION_POLICY
                    | fio::NodeAttributesQuery::MODE
                    | fio::NodeAttributesQuery::UID
                    | fio::NodeAttributesQuery::GID,
                Factory::new(&mut node_info, uncached, root_rights.intersects(WRITABLE_RIGHTS)),
            )
            .map_err(map_sync_io_client_error)??;
        if node_info.casefold && !casefold {
            return error!(EUCLEAN);
        }
        attr_overrides.apply(&mut node_info);

        Ok((
            RemoteFs {
                use_remote_ids,
                root_io,
                root_rights,
                casefold,
                cache_negative_dentries: false,
                supports_posix_acl,
                attr_overrides,
                uncached,
                name,
                _ns_lease: None,
            },
            remote_node,
            node_info,
            node_id,
        ))
    }

    pub(super) fn use_remote_ids(&self) -> bool {
        self.use_remote_ids
    }

    /// Configures whether the VFS may cache negative dentries for this filesystem.
    ///
    /// Must only be enabled before constructing [`FileSystem`] and only when the backing directory
    /// is immutable or exclusively mutated through this mount.
    pub fn set_cache_negative_dentries(&mut self, enabled: bool) {
        self.cache_negative_dentries = enabled && !self.uncached;
    }
}

impl RemoteFs<RemoteIo> {
    pub fn new(
        root: zx::Channel,
        root_rights: fio::Flags,
        options: &FileSystemOptions,
        name: &'static str,
    ) -> Result<(RemoteFs<RemoteIo>, Box<dyn FsNodeOps>, FsNodeInfo, u64), Errno> {
        let root_io = RemoteIo::new(fio::NodeSynchronousProxy::new(root));
        Self::new_with_io(root_io, root_rights, options, name)
    }

    /// Mounts a remote Fuchsia directory as a Starnix [`FileSystem`].
    ///
    /// Passing the `uncached` mount option (in `options.params`) creates a read-only mount with
    /// dentry and metadata caching disabled (`CacheMode::Uncached` + per-lookup identity
    /// revalidation + uncached node metadata) so an external Fuchsia component can write directly
    /// to the backing directory while Starnix readers stay coherent. Returns `EINVAL` if `rights`
    /// includes writable rights, if `uncached` is given a value (`uncached=<val>`), or if the
    /// backing filesystem does not support stable remote inode IDs (currently only Fxfs).
    /// Submounts remain intact while their backing directory resolves to the same remote inode and
    /// are detached if it is removed or replaced externally (matching Linux `d_revalidate`).
    /// External writers must not mutate security attributes (`mode`, `uid`, `gid`, or SELinux
    /// context) on existing nodes.
    pub fn new_fs(
        kernel: &Kernel,
        root: zx::Channel,
        options: FileSystemOptions,
        rights: fio::Flags,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_with_name(kernel, root, options, rights, "remotefs")
    }

    /// Creates a `RemoteFs` registered under a custom filesystem `name`.
    ///
    /// Custom names do not inherit the `"remotefs"` SELinux labeling fallback. Attribute override
    /// mount options (`uid`, `gid`, `fmode`, `dmode`) require read-only rights (`rights` must not
    /// grant any writable access).
    pub fn new_fs_with_name(
        kernel: &Kernel,
        root: zx::Channel,
        options: FileSystemOptions,
        rights: fio::Flags,
        name: &'static str,
    ) -> Result<FileSystemHandle, Errno> {
        Self::new_fs_with_name_and_lease(kernel, root, options, rights, name, None, false)
    }

    fn new_fs_with_name_and_lease(
        kernel: &Kernel,
        root: zx::Channel,
        mut options: FileSystemOptions,
        rights: fio::Flags,
        name: &'static str,
        ns_lease: Option<NsMountLease>,
        cache_negative_dentries: bool,
    ) -> Result<FileSystemHandle, Errno> {
        let (mut remotefs, root_node, info, node_id) = Self::new_with_io_internal(
            RemoteIo::new(fio::NodeSynchronousProxy::new(root)),
            rights,
            &options,
            name,
            /* allow_plain_options= */ true,
        )?;
        remotefs.cache_negative_dentries = cache_negative_dentries && !remotefs.uncached;
        remotefs._ns_lease = ns_lease;

        if !rights.contains(fio::PERM_WRITABLE) {
            options.flags |= FileSystemFlags::RDONLY;
        }
        let use_remote_ids = remotefs.use_remote_ids;
        let cache_mode = if remotefs.uncached {
            CacheMode::Uncached
        } else {
            CacheMode::Cached(kernel.fs_cache_config())
        };
        let fs = FileSystem::new(kernel, cache_mode, remotefs, options)?;

        let node_id = if use_remote_ids { node_id } else { fs.allocate_ino() };
        fs.create_root_with_info(node_id, root_node, info);

        Ok(fs)
    }
}

/// All nodes compose `BaseNode`.
///
/// NOTE: If new node types are created, the `TryFrom` implementation needs updating below.
struct BaseNode<I> {
    /// The underlying I/O object for this remote node.
    io: I,

    /// The number of active dirty operations on this node and whether the node info is in sync.
    /// See the `will_dirty` function for semantics.
    info_state: InfoState,

    /// Monotonic nanosecond floor for `info.time_status_change` seeded from creation
    /// `immutable.change_time` (when available) and updated by attribute mutations, POSIX ACL
    /// mutations, and `attr_get` / lookup refreshes carrying `immutable.change_time`, so lagging
    /// unlocked refreshes or backward backing clock steps cannot regress `ctime`. Initialized to
    /// `i64::MIN` when no creation `change_time` is provided so existing on-disk timestamps are
    /// never altered before the first refresh or mutation occurs.
    ctime_floor: LockGuarded<AtomicI64, FsNodeInfo>,

    /// Whether the underlying `fuchsia.io` connection's root rights intersect `WRITABLE_RIGHTS`,
    /// used by `FsNodeOps::forget` and `BaseNode::fetch_and_refresh_info`.
    writable_connection: bool,
}

impl<I> BaseNode<I> {
    fn new(
        io: I,
        initial_info_state: InitialInfoState,
        initial_change_time: Option<u64>,
        writable_connection: bool,
    ) -> Self {
        let initial_floor =
            initial_change_time.map_or(i64::MIN, |ct| i64::try_from(ct).unwrap_or(i64::MAX));
        Self {
            io,
            info_state: InfoState::new(initial_info_state),
            ctime_floor: LockGuarded::new(AtomicI64::new(initial_floor)),
            writable_connection,
        }
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        if self.info_state.is_uncached() {
            PosixAclCachePolicy::Uncached
        } else {
            PosixAclCachePolicy::Cached
        }
    }

    fn clamp_ctime(
        &self,
        info: &mut LockDepWriteGuard<'_, FsNodeInfo>,
        has_change_time: bool,
        prev_ctime: UtcInstant,
    ) {
        let nanos = info.time_status_change.into_nanos();
        let prev_floor = if has_change_time {
            self.ctime_floor.write(info).fetch_max(nanos, Ordering::AcqRel)
        } else {
            self.ctime_floor.load(Ordering::Acquire)
        };
        if prev_floor != i64::MIN {
            let floor = prev_floor.max(prev_ctime.into_nanos());
            if nanos < floor {
                info.time_status_change = UtcInstant::from_nanos(floor);
            }
        }
    }
}

impl<I: SyncIo> BaseNode<I> {
    fn fetch_and_refresh_info<'a>(
        &self,
        is_writable: impl FnOnce() -> bool,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        if flags.contains(StatxFlags::AT_STATX_DONT_SYNC) {
            return Ok(info.read());
        }
        self.info_state.maybe_refresh(
            info,
            |info| {
                let pending_atime =
                    self.writable_connection && info.read().pending_time_access_update;
                let flush_atime = pending_atime && is_writable();
                let mut query = NODE_INFO_ATTRIBUTES;
                if flush_atime {
                    query |= fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE;
                }
                let (mutable, immutable) =
                    self.io.attr_get(query).map_err(map_sync_io_client_error)?;
                let mut info = info.write();
                if flush_atime || !self.writable_connection {
                    info.pending_time_access_update = false;
                }
                let prev_ctime = info.time_status_change;
                update_info_from_fidl(&mut info, &mutable, &immutable);
                self.clamp_ctime(&mut info, immutable.change_time.is_some(), prev_ctime);
                Ok(LockDepWriteGuard::downgrade(info))
            },
            |info| Ok(info.read()),
        )
    }

    fn update_attributes(&self, info: &FsNodeInfo, has: FsNodeAttrFlags) -> Result<(), Errno> {
        // Omit updating creation_time. By definition, there shouldn't be a change in creation_time.
        let attributes = fio::MutableNodeAttributes {
            modification_time: has
                .contains(FsNodeAttrFlags::TIME_MODIFY)
                .then_some(info.time_modify.into_nanos() as u64),
            access_time: has
                .contains(FsNodeAttrFlags::TIME_ACCESS)
                .then_some(info.time_access.into_nanos() as u64),
            mode: has.contains(FsNodeAttrFlags::MODE).then_some(info.mode.bits()),
            uid: has.contains(FsNodeAttrFlags::UID).then_some(info.uid),
            gid: has.contains(FsNodeAttrFlags::GID).then_some(info.gid),
            rdev: has.contains(FsNodeAttrFlags::RDEV).then_some(info.rdev.bits()),
            casefold: has.contains(FsNodeAttrFlags::CASEFOLD).then_some(info.casefold),
            encryption_policy: if has.contains(FsNodeAttrFlags::ENCRYPTION_POLICY) {
                info.encryption_policy.map(|p| fio::FscryptPolicy {
                    key_identifier: Some(p.key_identifier),
                    flags: Some(fio::FscryptPolicyFlags::from_bits_retain(p.flags.bits())),
                    filenames_mode: Some(match p.filenames_mode {
                        vfs::FscryptFilenamesMode::Aes256Cts => {
                            fio::FscryptFilenamesMode::Aes256Cts
                        }
                        vfs::FscryptFilenamesMode::Aes256Hctr2 => {
                            fio::FscryptFilenamesMode::Aes256Hctr2
                        }
                    }),
                    ..Default::default()
                })
            } else {
                None
            },
            ..Default::default()
        };
        if attributes == fio::MutableNodeAttributes::default() {
            return Ok(());
        }
        will_dirty(&[self], || {
            let res = self.io.attr_set(attributes);
            res.map_err(|status| from_status_like_fdio!(status))
        })
    }

    fn update_attributes_with_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        let supports_posix_acl = node.fs().supports_posix_acl();
        let res = if has.contains(FsNodeAttrFlags::MODE) && supports_posix_acl {
            node.xattr_sync_posix_acl_on_chmod(current_task, info.mode, info_write_proof, || {
                self.update_attributes(info, has)
            })
        } else {
            self.update_attributes(info, has)
        };
        if res.is_ok() {
            self.ctime_floor
                .write(&info_write_proof)
                .fetch_max(info.time_status_change.into_nanos(), Ordering::Release);
        }
        res
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        node.xattr_set_posix_acl(
            current_task,
            kind,
            op,
            |new_info, _mode_changed, info_write_proof| {
                let min_prev_ctime = new_info
                    .time_status_change
                    .into_nanos()
                    .max(self.ctime_floor.load(Ordering::Acquire));
                // TODO(https://fxbug.dev/595543696): Fxfs's `set_extended_attribute` and
                // `remove_extended_attribute` do not advance `change_time` on their own, so persist
                // `MODE` even when `!_mode_changed` while `node.info.write()` is held. Remove this
                // extra `attr_set(MODE)` IPC on mode-preserving updates once Fxfs updates
                // `change_time` natively on xattr mutations.
                self.update_attributes(new_info, FsNodeAttrFlags::MODE)?;
                // Refresh `change_time` from the backing filesystem while `node.info.write()` is
                // still held and record a monotonic floor so stacked filesystems (`OverlayFs`) and
                // concurrent `fetch_and_refresh_info` calls cannot observe a stale, regressed, or
                // ABA `ctime`.
                if let Ok((_, immutable)) = self.io.attr_get(fio::NodeAttributesQuery::CHANGE_TIME)
                    && let Some(ct) = immutable.change_time
                {
                    new_info.time_status_change =
                        UtcInstant::from_nanos(ct.try_into().unwrap_or(i64::MAX));
                }
                if new_info.time_status_change.into_nanos() <= min_prev_ctime {
                    new_info.time_status_change =
                        UtcInstant::from_nanos(min_prev_ctime.saturating_add(1));
                }
                self.ctime_floor
                    .write(&info_write_proof)
                    .fetch_max(new_info.time_status_change.into_nanos(), Ordering::Release);
                Ok(())
            },
        )
    }
}

impl<'a, I: SyncIo> TryFrom<&'a FsNode> for &'a BaseNode<I> {
    type Error = ();
    fn try_from(value: &'a FsNode) -> Result<&'a BaseNode<I>, ()> {
        value
            .downcast_ops::<RemoteNode<I>>()
            .map(|n| &n.node)
            .or_else(|| value.downcast_ops::<RemoteSpecialNode<I>>().map(|n| &n.node))
            .or_else(|| value.downcast_ops::<RemoteSymlink<I>>().map(|n| &n.node))
            .ok_or(())
    }
}

/// This is the most common type of node.  It is used for files and directories.  Symlinks and
/// special nodes use RemoteSymlink and RemoteSpecialNode respectively.
struct RemoteNode<I> {
    node: BaseNode<I>,

    /// Weak cache of read-only and read/exec backing VMOs shared across all open
    /// `RemoteFileObject`s for this inode.
    memory: RemoteMemoryCache,
}

/// `DirEntryOps` for entries in an uncached read-only `RemoteFs` mount. Re-queries the parent
/// directory on every cached lookup so external Fuchsia mutations (creations, renames/rotations,
/// unlinks) are immediately visible even while another Starnix task still holds an open file
/// descriptor to the previous entry. Returns `Valid` when the name still resolves to the same
/// remote `FsNode` (refreshing its cached metadata in place) so active `DirEntry`s and submounts
/// stay intact, and `Evict` when the entry was removed or replaced by a different inode.
struct UncachedDirEntryOps;

impl DirEntryOps for UncachedDirEntryOps {
    fn revalidate(
        &self,
        current_task: &CurrentTask,
        child: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        let Some(parent) = child.parent() else {
            return Ok(RevalidateResult::Evict);
        };
        let name = {
            let scope = RcuReadScope::new();
            child.local_name(&scope).to_owned()
        };
        match parent.node.ops().lookup(&parent, current_task, name.as_ref()) {
            Ok(node) if Arc::ptr_eq(&node, &child.node) && !child.is_evicted() => {
                Ok(RevalidateResult::Valid)
            }
            Ok(_) => Ok(RevalidateResult::Evict),
            Err(err) if err.code == ENOENT => Ok(RevalidateResult::Evict),
            Err(err) => Err(err),
        }
    }
}

impl<I> RemoteNode<I> {
    fn new(
        io: I,
        initial_info_state: InitialInfoState,
        initial_change_time: Option<u64>,
        writable_connection: bool,
    ) -> Self {
        Self {
            node: BaseNode::new(io, initial_info_state, initial_change_time, writable_connection),
            memory: RemoteMemoryCache::default(),
        }
    }
}

impl<I: SyncIo> RemoteNode<I> {
    /// Manipulates allocated disk space. `_guard` shows that the caller holds the node's append
    /// write lock.
    fn allocate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        node: &FsNode,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        match mode {
            FallocMode::Allocate { keep_size } => {
                node.fail_if_locked(current_task, &node.info())?;
                // Disk filesystems on Linux exempt `FALLOC_FL_KEEP_SIZE` from `RLIMIT_FSIZE`.
                let new_size = if !keep_size {
                    let end = offset.checked_add(length).ok_or_else(|| errno!(EFBIG))?;
                    Some(node.check_size_limit(current_task, end)?)
                } else {
                    None
                };

                node.clear_privilege_bits(current_task)?;

                let allocate_mode =
                    if keep_size { AllocateMode::KEEP_SIZE } else { AllocateMode::empty() };

                // Do not roll back on error: on Fxfs, `allocate` can grow the VMO stream size and
                // commit partial extents before failing (e.g. with `NO_SPACE`). Mark `TRUNCATED`
                // on error so `get_size` (`SEEK_END`, `O_APPEND`) refreshes instead of reading a
                // stale cached size.
                let mut guard = self.node.info_state.dirty_op_guard(false);
                if let Err(status) = self.node.io.allocate(offset, length, allocate_mode) {
                    guard.mark_truncated();
                    return Err(from_status_like_fdio!(status));
                }
                // Keep `FsNodeInfo::size` accurate for `get_size`, matching `write`.
                if let Some(new_size) = new_size {
                    node.update_info(|info| {
                        if new_size > info.size {
                            info.size = new_size;
                        }
                    });
                }
                Ok(())
            }
            FallocMode::PunchHole => {
                node.fail_if_locked(current_task, &node.info())?;
                node.clear_privilege_bits(current_task)?;

                let mut guard = self.node.info_state.dirty_op_guard(false);
                match self.node.io.allocate(
                    offset,
                    length,
                    AllocateMode::PUNCH_HOLE | AllocateMode::KEEP_SIZE,
                ) {
                    Ok(()) => Ok(()),
                    Err(zx::Status::NOT_SUPPORTED) => {
                        guard.rollback_on_drop();
                        Ok(())
                    }
                    Err(status) => {
                        guard.mark_truncated();
                        Err(from_status_like_fdio!(status))
                    }
                }
            }
            _ => error!(EOPNOTSUPP),
        }
    }

    fn get_memory(
        &self,
        file: &FileObject,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.memory.get_or_init_traced(file, prot, |p| self.node.io.fetch_remote_memory(p))
    }

    fn rename(
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        let renamed = &context.renamed.node;
        let replaced = context.replaced.map(|r| &r.node);
        let old_parent = &context.old_parent().node;
        let new_parent = &context.new_parent().node;
        let old_parent_info = context.old_parent_info();
        let new_parent_info = context.new_parent_info();
        // Renames should fail if the src or target directory is
        // encrypted and locked.
        old_parent.fail_if_locked(current_task, old_parent_info)?;
        if let Some(info) = new_parent_info {
            new_parent.fail_if_locked(current_task, info)?;
        }

        let Some((old_parent_ops, new_parent_ops)) = old_parent
            .downcast_ops::<RemoteNode<I>>()
            .zip(new_parent.downcast_ops::<RemoteNode<I>>())
        else {
            return error!(EXDEV);
        };

        let mut nodes: SmallVec<[&FsNode; 4]> =
            smallvec![&***old_parent, &***new_parent, &***renamed];
        if let Some(r) = replaced {
            nodes.push(r);
        }

        will_dirty::<I, _, _, _>(&nodes, || {
            old_parent_ops
                .node
                .io
                .rename(get_name_str(old_name)?, &new_parent_ops.node.io, get_name_str(new_name)?)
                .map_err(|status| match status {
                    zx::Status::BAD_STATE => errno!(EXDEV),
                    zx::Status::ACCESS_DENIED => errno!(ENOKEY),
                    s => map_sync_io_client_error(s),
                })
        })
    }

    /// Shared implementation of `mknod()` and `mkdir()`.
    ///
    /// Creates a child of this directory named `name` with the given `protocol` (file or
    /// directory), supplying its mode, ownership, `extra_attributes`, and (if the file-system is
    /// xattr-labeled) its security context inline with the creation request, so that no separate
    /// `UpdateAttributes` or `SetExtendedAttribute` round-trips are needed afterwards.
    fn create_child(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: Option<&FsStr>,
        mut node_info: FsNodeInfo,
        create_flags: fio::Flags,
        extra_attributes: fio::MutableNodeAttributes,
    ) -> Result<FsNodeHandle, Errno> {
        let name_str = if let Some(name) = name {
            node.fail_if_locked(current_task, &node.info())?;
            get_name_str(name)?
        } else {
            "."
        };

        let fs = node.fs();
        let mode = node_info.mode;

        // Ask the LSM for the label the new node should receive, so that it can be applied by the
        // remote file-system as part of creation.
        let security_xattr =
            security::dentry_init_security(current_task, node, mode, name.unwrap_or_default())?;
        // `fio::MutableNodeAttributes::selinux_context` carries specifically the SELinux label (up
        // to `MAX_SELINUX_CONTEXT_ATTRIBUTE_LEN` bytes); any other or larger security xattr is left
        // to be applied by the VFS via `SetExtendedAttribute`.
        let selinux_context = security_xattr
            .as_ref()
            .filter(|xattr| {
                xattr.name.as_bytes() == XATTR_NAME_SELINUX.to_bytes()
                    && xattr.value.len() <= fio::MAX_SELINUX_CONTEXT_ATTRIBUTE_LEN as usize
            })
            .map(|xattr| xattr.value.clone());

        let open_child = || {
            self.node
                .io
                .open(
                    name_str,
                    create_flags | fio::PERM_READABLE | fio::PERM_WRITABLE,
                    Some(fio::MutableNodeAttributes {
                        mode: Some(mode.bits()),
                        uid: Some(node_info.uid),
                        gid: Some(node_info.gid),
                        selinux_context: selinux_context
                            .as_deref()
                            .map(|ctx| fio::SelinuxContext::Data(ctx.to_vec())),
                        ..extra_attributes
                    }),
                    NODE_INFO_ATTRIBUTES
                        | fio::NodeAttributesQuery::ID
                        | fio::NodeAttributesQuery::CASEFOLD
                        | fio::NodeAttributesQuery::ENCRYPTION_POLICY,
                    Factory::new(&mut node_info, false, self.node.writable_connection),
                )
                .map_err(|status| from_status_like_fdio!(status, name_str))
        };
        // `O_TMPFILE` (`name.is_none()`) creates an unnamed node without modifying the parent
        // directory's entries or timestamps, so avoid invalidating the parent's cached info.
        // Unwrap the inner `Factory` result outside `will_dirty` so malformed metadata returned
        // after remote entry creation does not roll the parent directory back to `IN_SYNC`.
        let (ops, node_id) =
            if name.is_some() { will_dirty(&[&self.node], open_child)? } else { open_child()? }?;

        let node_id = if RemoteFs::<I>::has_remote_ids(&fs) { node_id } else { fs.allocate_ino() };

        let child = fs.create_node(node_id, ops, node_info);
        if let Some(context) = selinux_context {
            let _ = security::fs_node_notify_security_context(
                current_task,
                &child,
                FsStr::new(&context),
            );
        }
        Ok(child)
    }
}

/// Classified Fuchsia handle representation returned by [`classify_remote_handle`].
enum RemoteHandle {
    Socket(SocketHandle),
    File(RemoteIo),
    Directory(RemoteIo),
    Counter(RemoteCounter),
    Zxio { zxio: Zxio, handle_type: zx::ObjectType, content_size: Option<u64> },
}

/// Inspects `handle` and constructs the corresponding [`RemoteHandle`] variant.
fn classify_remote_handle(
    current_task: &CurrentTask,
    mut handle: zx::NullableHandle,
    creds: Arc<Credentials>,
) -> Result<RemoteHandle, Errno> {
    let handle_type =
        handle.basic_info().map_err(|status| from_status_like_fdio!(status))?.object_type;

    if handle_type == zx::ObjectType::CHANNEL {
        let channel = zx::Channel::from(handle);
        let queryable = funknown::QueryableSynchronousProxy::new(channel);
        let protocol = queryable.query(zx::MonotonicInstant::INFINITE).map_err(|_| errno!(EIO))?;
        const UNIX_DOMAIN_SOCKET_PROTOCOL: &[u8] =
            fbinder::UnixDomainSocketMarker::PROTOCOL_NAME.as_bytes();
        const FILE_PROTOCOL: &[u8] = fio::FileMarker::PROTOCOL_NAME.as_bytes();
        const DIRECTORY_PROTOCOL: &[u8] = fio::DirectoryMarker::PROTOCOL_NAME.as_bytes();
        match &protocol[..] {
            UNIX_DOMAIN_SOCKET_PROTOCOL => {
                let socket_ops = RemoteUnixDomainSocket::new(queryable.into_channel(), creds)?;
                let socket = Socket::new_with_ops(Box::new(socket_ops))?;
                return Ok(RemoteHandle::Socket(socket));
            }
            FILE_PROTOCOL => {
                let file_proxy = fio::FileSynchronousProxy::from(queryable.into_channel());
                let info =
                    file_proxy.describe(zx::MonotonicInstant::INFINITE).map_err(|_| errno!(EIO))?;
                let io = RemoteIo::with_stream(
                    file_proxy.into_channel().into(),
                    info.stream.unwrap_or_else(|| zx::NullableHandle::invalid().into()),
                );
                return Ok(RemoteHandle::File(io));
            }
            DIRECTORY_PROTOCOL => {
                let io = RemoteIo::new(queryable.into_channel().into());
                return Ok(RemoteHandle::Directory(io));
            }
            _ => {
                handle = queryable.into_channel().into_handle();
                // Fall through for zxio.
            }
        }
    } else if handle_type == zx::ObjectType::COUNTER {
        return Ok(RemoteHandle::Counter(RemoteCounter::new(handle.into())));
    }

    // Otherwise, use zxio based objects.

    // NOTE: If it's a channel, this will repeat the query, which is something we can optimize if we
    // need to.
    let zxio = Zxio::create(handle).map_err(|status| from_status_like_fdio!(status))?;
    let attrs = zxio
        .attr_get(zxio_node_attr_has_t {
            protocols: true,
            content_size: true,
            storage_size: true,
            link_count: true,
            object_type: true,
            ..Default::default()
        })
        .map_err(|status| from_status_like_fdio!(status))?;
    match (handle_type, attrs.object_type) {
        (zx::ObjectType::VMO, _) | (zx::ObjectType::DEBUGLOG, _) | (_, ZXIO_OBJECT_TYPE_NONE) => {
            Ok(RemoteHandle::Zxio {
                zxio,
                handle_type,
                content_size: attrs.has.content_size.then_some(attrs.content_size),
            })
        }
        (zx::ObjectType::SOCKET, _)
        | (_, ZXIO_OBJECT_TYPE_SYNCHRONOUS_DATAGRAM_SOCKET)
        | (_, ZXIO_OBJECT_TYPE_STREAM_SOCKET)
        | (_, ZXIO_OBJECT_TYPE_RAW_SOCKET)
        | (_, ZXIO_OBJECT_TYPE_PACKET_SOCKET) => {
            let socket_ops = ZxioBackedSocket::new_with_zxio(current_task, zxio);
            let socket = Socket::new_with_ops(Box::new(socket_ops))?;
            Ok(RemoteHandle::Socket(socket))
        }
        _ => error!(ENOTSUP),
    }
}

/// Creates a [`FileHandle`] from a [`zx::NullableHandle`].
///
/// The handle must be a channel, socket, vmo, debuglog, or counter object. If the handle is a
/// channel, then the channel must implement the `fuchsia.unknown/Queryable` protocol. Not all
/// protocols are supported; files, directories, and sockets are, but symlinks are not.
///
/// The resulting object will be owned by root, and will have permissions derived from the `flags`
/// used to open this object. This is not the same as the permissions set if the object was created
/// using Starnix itself. We use this mainly for interfacing with objects created outside of Starnix
/// where these flags represent the desired permissions already.
pub fn new_remote_file(
    current_task: &CurrentTask,
    handle: zx::NullableHandle,
    flags: OpenFlags,
) -> Result<FileHandle, Errno> {
    let creds = current_task.current_creds().clone();
    match classify_remote_handle(current_task, handle, creds)? {
        RemoteHandle::Socket(socket) => {
            SocketFile::from_socket(current_task, socket, flags, /* kernel_private = */ false)
        }
        RemoteHandle::File(io) => {
            new_remote_fs_node_file(current_task, io, /* is_dir = */ false, flags)
        }
        RemoteHandle::Directory(io) => {
            new_remote_fs_node_file(current_task, io, /* is_dir = */ true, flags)
        }
        RemoteHandle::Counter(counter) => {
            Ok(Anon::new_private_file(current_task, Box::new(counter), flags, "[fuchsia:counter]"))
        }
        RemoteHandle::Zxio { zxio, handle_type, content_size } => {
            let size = content_size.map(|s| usize::try_from(s).unwrap_or(usize::MAX)).unwrap_or(0);
            let ops = Box::new(RemoteZxioFileObject::new(zxio, handle_type));
            let name = match handle_type {
                zx::ObjectType::VMO => "[fuchsia:vmo]",
                zx::ObjectType::DEBUGLOG => "[fuchsia:debuglog]",
                _ => "[fuchsia:remote]",
            };
            Ok(MemoryRegularFile::new_private_file_with_ops(current_task, ops, size, flags, name))
        }
    }
}

/// [`FileSystemOps`] for the kernel-singleton `remotefs` instance hosting unrooted remote nodes.
struct RemoteNullFs;

impl FileSystemOps for RemoteNullFs {
    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        Ok(default_statfs(0))
    }

    fn name(&self) -> &'static FsStr {
        "remotefs".into()
    }

    fn is_storage_backed(&self) -> bool {
        true
    }

    fn has_bdi(&self) -> bool {
        false
    }

    fn rename(
        &self,
        _fs: &FileSystem,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        RemoteNode::<RemoteIo>::rename(current_task, context, old_name, new_name)
    }

    fn timestamp_policy(&self) -> TimestampPolicy {
        TimestampPolicy::FilesystemManaged
    }
}

/// Returns the kernel-singleton `remotefs` [`FileSystemHandle`] used for unrooted remote nodes.
fn remote_null_fs(current_task: &CurrentTask) -> Result<FileSystemHandle, Errno> {
    struct RemoteNullFsHandle {
        fs: FileSystemHandle,
    }

    let kernel = current_task.kernel();
    let fs = kernel
        .expando
        .get_or_init(|| RemoteNullFsHandle {
            fs: FileSystem::new(
                kernel,
                CacheMode::Uncached,
                RemoteNullFs,
                FileSystemOptions::default(),
            )
            .expect("remotefs constructed with valid options"),
        })
        .fs
        .clone();
    security::file_system_resolve_security(current_task, &fs)?;
    Ok(fs)
}

/// Creates a [`FileHandle`] backed by an unrooted [`FsNode`] in [`remote_null_fs`].
fn new_remote_fs_node_file(
    current_task: &CurrentTask,
    io: RemoteIo,
    is_dir: bool,
    flags: OpenFlags,
) -> Result<FileHandle, Errno> {
    let fs = remote_null_fs(current_task)?;
    let is_xattr_labeled = security::fs_is_xattr_labeled(&fs);
    let mut query = MODE_ATTRIBUTES | NODE_INFO_ATTRIBUTES | fio::NodeAttributesQuery::CASEFOLD;
    if is_xattr_labeled {
        query |= fio::NodeAttributesQuery::SELINUX_CONTEXT;
    }
    let (mutable, immutable) = io.attr_get(query).map_err(map_sync_io_client_error)?;
    if mutable.casefold.unwrap_or(false) {
        return error!(EUCLEAN);
    }
    let expected_protocol =
        if is_dir { fio::NodeProtocolKinds::DIRECTORY } else { fio::NodeProtocolKinds::FILE };
    let mut rights = fio::Flags::empty();
    if flags.can_read() {
        rights |= fio::PERM_READABLE;
        if is_dir {
            rights |= fio::PERM_EXECUTABLE;
        }
    }
    if flags.can_write() {
        rights |= fio::PERM_WRITABLE;
    }
    let mode = get_mode_from_fidl(&mutable, &immutable, expected_protocol, rights)?;
    let mode_matches = if is_dir { mode.is_dir() } else { mode.is_reg() };
    if !mode_matches {
        return error!(EIO);
    }
    let mut info = FsNodeInfo::new(mode, FsCred::root());
    update_info_from_fidl(&mut info, &mutable, &immutable);
    let selinux_context = match mutable.selinux_context {
        Some(fio::SelinuxContext::Data(data)) => Some(data),
        Some(fio::SelinuxContext::UseExtendedAttributes(_)) => {
            io.xattr_get(XATTR_NAME_SELINUX.to_bytes().into()).ok()
        }
        _ => None,
    };
    let node = fs.create_node_and_allocate_node_id(
        RemoteNode::new(
            io,
            InitialInfoState::InSync,
            immutable.change_time,
            /* writable_connection = */ true,
        ),
        info,
    );
    if let Some(data) = selinux_context {
        security::fs_node_notify_security_context(current_task, &node, FsStr::new(&data));
    }
    let dir_entry = DirEntry::new_unrooted(node);
    security::fs_node_init_with_dentry(current_task, &dir_entry)?;
    dir_entry.open_anonymous(current_task, flags)
}

/// Creates a [`FileOps`] from a non-filesystem [`zx::NullableHandle`] (such as a socket, VMO, or
/// counter).
///
/// Returns `ENOTSUP` for `fuchsia.io` file and directory handles, which require a [`RemoteNode`]
/// created via [`new_remote_file`].
pub fn new_remote_file_ops(
    current_task: &CurrentTask,
    handle: zx::NullableHandle,
    creds: Arc<Credentials>,
) -> Result<Box<dyn FileOps>, Errno> {
    match classify_remote_handle(current_task, handle, creds)? {
        RemoteHandle::Socket(socket) => Ok(SocketFile::new(socket)),
        RemoteHandle::File(_) | RemoteHandle::Directory(_) => error!(ENOTSUP),
        RemoteHandle::Counter(counter) => Ok(Box::new(counter)),
        RemoteHandle::Zxio { zxio, handle_type, .. } => {
            Ok(Box::new(RemoteZxioFileObject::new(zxio, handle_type)))
        }
    }
}

/// Creates a `pipefs`-backed [`FileHandle`] (`S_IFIFO`) from a [`zx::Socket`].
pub fn create_fuchsia_pipe(
    current_task: &CurrentTask,
    socket: zx::Socket,
    flags: OpenFlags,
) -> Result<FileHandle, Errno> {
    let zxio = Zxio::create(socket.into()).map_err(|status| from_status_like_fdio!(status))?;
    new_pipe_file(current_task, RemotePipeObject::new(zxio), flags)
}

// This only needs to include attributes that can be out of date.  There are other attributes that
// we read when we first look up the node (see `lookup`).
const NODE_INFO_ATTRIBUTES: fio::NodeAttributesQuery = fio::NodeAttributesQuery::CONTENT_SIZE
    .union(fio::NodeAttributesQuery::STORAGE_SIZE)
    .union(fio::NodeAttributesQuery::LINK_COUNT)
    .union(fio::NodeAttributesQuery::MODIFICATION_TIME)
    .union(fio::NodeAttributesQuery::CHANGE_TIME)
    .union(fio::NodeAttributesQuery::ACCESS_TIME);

/// Updates info from FIDL attributes if they are set.
///
// Keep in sync with `NODE_INFO_ATTRIBUTES`.
fn update_info_from_fidl(
    info: &mut FsNodeInfo,
    mutable: &fio::MutableNodeAttributes,
    immutable: &fio::ImmutableNodeAttributes,
) {
    if let Some(content_size) = immutable.content_size {
        info.size = content_size.try_into().unwrap_or(usize::MAX);
    }
    if let Some(storage_size) = immutable.storage_size {
        info.blocks =
            usize::try_from(storage_size).unwrap_or(usize::MAX).div_ceil(DEFAULT_BYTES_PER_BLOCK);
    }
    info.blksize = DEFAULT_BYTES_PER_BLOCK;
    if let Some(link_count) = immutable.link_count {
        info.link_count = link_count.try_into().unwrap_or(usize::MAX);
    }
    if let Some(modification_time) = mutable.modification_time {
        info.time_modify = UtcInstant::from_nanos(modification_time.try_into().unwrap_or(i64::MAX));
    }
    if let Some(change_time) = immutable.change_time {
        info.time_status_change =
            UtcInstant::from_nanos(change_time.try_into().unwrap_or(i64::MAX));
    }
    if !info.pending_time_access_update
        && let Some(access_time) = mutable.access_time
    {
        info.time_access = UtcInstant::from_nanos(access_time.try_into().unwrap_or(i64::MAX));
    }
    // The following are only read once so they're not included in `NODE_INFO_ATTRIBUTES`.
    if let Some(casefold) = mutable.casefold {
        info.casefold = casefold;
    }
    if let Some(policy) = &mutable.encryption_policy
        && let Some(key_identifier) = policy.key_identifier
    {
        let filenames_mode = match policy.filenames_mode {
            Some(fio::FscryptFilenamesMode::Aes256Hctr2) => vfs::FscryptFilenamesMode::Aes256Hctr2,
            None | Some(fio::FscryptFilenamesMode::Aes256Cts) => {
                vfs::FscryptFilenamesMode::Aes256Cts
            }
            Some(other) => {
                log_warn!("unknown fscrypt filenames mode {other:?}; treating as Aes256Cts");
                vfs::FscryptFilenamesMode::Aes256Cts
            }
        };
        info.encryption_policy = Some(crate::vfs::FscryptNodePolicy {
            key_identifier,
            flags: crate::vfs::FscryptPolicyFlags::from_bits_retain(
                policy.flags.unwrap_or_default().bits(),
            ),
            filenames_mode,
        });
    }
}

/// The attributes we need to request to compute the right mode.
const MODE_ATTRIBUTES: fio::NodeAttributesQuery =
    fio::NodeAttributesQuery::PROTOCOLS.union(fio::NodeAttributesQuery::MODE);

const VALID_MODE_MASK: u32 = FileMode::IFMT.bits() | FileMode::PERMISSIONS.bits();

const ALL_NODE_FILE_TYPE_PROTOCOLS: fio::NodeProtocolKinds = fio::NodeProtocolKinds::DIRECTORY
    .union(fio::NodeProtocolKinds::FILE)
    .union(fio::NodeProtocolKinds::SYMLINK);

/// Validates that peer-supplied `protocols` (when present) includes `expected` and does not
/// include any conflicting file-type protocol (`DIRECTORY`, `FILE`, or `SYMLINK`).
fn validate_protocols(
    protocols: Option<fio::NodeProtocolKinds>,
    expected: fio::NodeProtocolKinds,
) -> Result<(), Errno> {
    let Some(protocols) = protocols else {
        return Ok(());
    };
    let conflicting = ALL_NODE_FILE_TYPE_PROTOCOLS.difference(expected);
    if !protocols.contains(expected) || protocols.intersects(conflicting) {
        return error!(EIO);
    }
    Ok(())
}

/// Returns true if `mode` contains only valid POSIX mode bits (`S_IFMT | 0o7777`) and a valid
/// POSIX file type in its `S_IFMT` bits.
fn is_valid_file_mode(mode: FileMode) -> bool {
    if (mode.bits() & !VALID_MODE_MASK) != 0 {
        return false;
    }
    matches!(
        mode.fmt(),
        FileMode::IFREG
            | FileMode::IFDIR
            | FileMode::IFLNK
            | FileMode::IFCHR
            | FileMode::IFBLK
            | FileMode::IFIFO
            | FileMode::IFSOCK
    )
}

// NOTE: Keep in sync with `MODE_ATTRIBUTES`.
fn get_mode_from_fidl(
    mutable: &fio::MutableNodeAttributes,
    immutable: &fio::ImmutableNodeAttributes,
    expected_protocol: fio::NodeProtocolKinds,
    rights: fio::Flags,
) -> Result<FileMode, Errno> {
    validate_protocols(immutable.protocols, expected_protocol)?;
    let protocols = immutable.protocols.unwrap_or(expected_protocol);
    if protocols.contains(fio::NodeProtocolKinds::SYMLINK) {
        // Symbolic links do not carry a mode attribute, so synthesize it instead.
        Ok(FileMode::IFLNK | FileMode::ALLOW_ALL)
    } else if let Some(mode) = mutable.mode {
        // If the filesystem supports POSIX mode bits, validate the mode bits and file type before
        // using them so malformed remote metadata cannot construct an invalid `FsNode`.
        let mode = FileMode::from_bits(mode);
        if !is_valid_file_mode(mode) {
            return error!(EIO);
        }
        Ok(mode)
    } else {
        // The filesystem doesn't support the `mode` attribute, so synthesize it from the protocols
        // this node supports, and the rights used to open it.
        let is_directory = protocols.contains(fio::NodeProtocolKinds::DIRECTORY);
        let mode = if is_directory { FileMode::IFDIR } else { FileMode::IFREG };
        let mut permissions = FileMode::EMPTY;
        if rights.contains(fio::PERM_READABLE) {
            permissions |= FileMode::IRUSR;
        }
        if rights.contains(fio::PERM_WRITABLE) || rights.contains(fio::Flags::PERM_INHERIT_WRITE) {
            permissions |= FileMode::IWUSR;
        }
        if rights.contains(fio::PERM_EXECUTABLE)
            || rights.contains(fio::Flags::PERM_INHERIT_EXECUTE)
        {
            permissions |= FileMode::IXUSR;
        }
        // Make sure the same permissions are granted to user, group, and other.
        permissions |= FileMode::from_bits((permissions.bits() >> 3) | (permissions.bits() >> 6));
        Ok(mode | permissions)
    }
}

fn get_name_str<'a>(name_bytes: &'a FsStr) -> Result<&'a str, Errno> {
    std::str::from_utf8(name_bytes.as_ref()).map_err(|_| {
        log_warn!("bad utf8 in pathname! remote filesystems can't handle this");
        errno!(EINVAL)
    })
}

impl<I: SyncIo> XattrStorage for BaseNode<I> {
    fn get_xattr(&self, name: &FsStr) -> Result<Box<[u8]>, Errno> {
        self.io.xattr_get(name).map(Vec::into_boxed_slice).map_err(|status| match status {
            zx::Status::NOT_FOUND => errno!(ENODATA),
            status => from_status_like_fdio!(status),
        })
    }

    fn set_xattr(&self, name: &FsStr, value: &[u8], op: XattrOp) -> Result<(), Errno> {
        let mode = match op {
            XattrOp::Set => XattrSetMode::Set,
            XattrOp::Create => XattrSetMode::Create,
            XattrOp::Replace => XattrSetMode::Replace,
        };

        will_dirty(&[self], || {
            self.io.xattr_set(name, value, mode).map_err(|status| match status {
                zx::Status::NOT_FOUND => errno!(ENODATA),
                status => from_status_like_fdio!(status),
            })
        })
    }

    fn remove_xattr(&self, name: &FsStr) -> Result<(), Errno> {
        will_dirty(&[self], || {
            self.io.xattr_remove(name).map_err(|status| match status {
                zx::Status::NOT_FOUND => errno!(ENODATA),
                _ => from_status_like_fdio!(status),
            })
        })
    }

    fn list_xattrs(&self) -> Result<Vec<FsString>, Errno> {
        self.io
            .xattr_list()
            .map(|attrs| attrs.into_iter().map(FsString::new).collect::<Vec<_>>())
            .map_err(map_sync_io_client_error)
    }
}

impl<I: SyncIo> FsNodeOps for RemoteNode<I> {
    fs_node_impl_xattr_delegate!(self, self.node);

    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        self.node
            .info_state
            .is_uncached()
            .then(|| Box::new(UncachedDirEntryOps) as Box<dyn DirEntryOps>)
    }

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        {
            // It is safe to read the cached node info here because the `encryption_policy` is
            // fetched when the node is first opened, and updated when set. We don't expect this to
            // change out from under Starnix.
            let node_info = node.info();
            if node_info.mode.is_dir() {
                if let Some(policy) = node_info.encryption_policy {
                    if flags.can_write() {
                        // Locked encrypted directories cannot be opened with write access.
                        let crypt_service =
                            node.fs().crypt_service().ok_or_else(|| errno!(ENOKEY))?;
                        if !crypt_service.contains_key(EncryptionKeyId::from(policy.key_identifier))
                        {
                            return error!(ENOKEY);
                        }
                    }
                }
                // For directories we need to clone the connection because we rely on the seek
                // offset.
                return Ok(Box::new(RemoteDirectoryObject::new(
                    self.node.io.open_directory().map_err(map_sync_io_client_error)?,
                )));
            }
        }

        // Locked encrypted files cannot be opened.
        node.fail_if_locked(current_task, &node.info())?;

        // fsverity files cannot be opened in write mode, including while building.
        if flags.can_write() {
            node.fsverity.lock().check_writable()?;
        }

        Ok(Box::new(RemoteFileObject::<I>::default()))
    }

    fn sync(&self, _node: &FsNode, _current_task: &CurrentTask) -> Result<(), Errno> {
        self.node.io.sync().map_err(map_sync_io_client_error)
    }

    fn mknod(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        if !(mode.is_reg() || mode.is_chr() || mode.is_blk() || mode.is_fifo() || mode.is_sock()) {
            return error!(EINVAL, name);
        }
        self.create_child(
            node,
            current_task,
            Some(name),
            FsNodeInfo { rdev: dev, ..FsNodeInfo::new(mode, owner) },
            fio::Flags::FLAG_MUST_CREATE | fio::Flags::PROTOCOL_FILE,
            fio::MutableNodeAttributes { rdev: Some(dev.bits()), ..Default::default() },
        )
    }

    fn mkdir(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        debug_assert!(mode.is_dir());
        self.create_child(
            node,
            current_task,
            Some(name),
            FsNodeInfo::new(mode, owner),
            fio::Flags::FLAG_MUST_CREATE | fio::Flags::PROTOCOL_DIRECTORY,
            fio::MutableNodeAttributes::default(),
        )
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let name = get_name_str(name)?;

        let fs = entry.node.fs();

        let mut query = MODE_ATTRIBUTES
            | NODE_INFO_ATTRIBUTES
            | fio::NodeAttributesQuery::ID
            | fio::NodeAttributesQuery::UID
            | fio::NodeAttributesQuery::GID
            | fio::NodeAttributesQuery::RDEV
            | fio::NodeAttributesQuery::ENCRYPTION_POLICY
            | fio::NodeAttributesQuery::VERITY_ENABLED
            | fio::NodeAttributesQuery::CASEFOLD;

        if security::fs_is_xattr_labeled(&fs) {
            query |= fio::NodeAttributesQuery::SELINUX_CONTEXT;
        }

        self.node
            .io
            .open(
                name,
                RemoteFs::<I>::root_rights(&fs),
                None,
                query,
                LookupFactory::new(&fs, current_task, self.node.writable_connection),
            )
            .map_err(|status| from_status_like_fdio!(status, name))?
    }

    fn has_lookup_pipelined(&self) -> bool {
        // Avoid mixing prefetched pipelined lookups with `UncachedDirEntryOps::revalidate`, which
        // can evict and replace cached entries mid-traversal.
        !self.node.info_state.is_uncached()
    }

    fn lookup_pipelined(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        names: &[&FsStr],
    ) -> LookupVec<Result<FsNodeHandle, Errno>> {
        let fs = entry.node.fs();

        let mut query = MODE_ATTRIBUTES
            | NODE_INFO_ATTRIBUTES
            | fio::NodeAttributesQuery::ID
            | fio::NodeAttributesQuery::UID
            | fio::NodeAttributesQuery::GID
            | fio::NodeAttributesQuery::RDEV
            | fio::NodeAttributesQuery::ENCRYPTION_POLICY
            | fio::NodeAttributesQuery::VERITY_ENABLED
            | fio::NodeAttributesQuery::CASEFOLD;

        if security::fs_is_xattr_labeled(&fs) {
            query |= fio::NodeAttributesQuery::SELINUX_CONTEXT;
        }

        let names_str =
            match names.iter().map(|n| get_name_str(n)).collect::<Result<LookupVec<_>, Errno>>() {
                Ok(names_str) => names_str,
                Err(e) => return vec![Err(e)].into(),
            };

        self.node
            .io
            .open_pipelined(&names_str, RemoteFs::<I>::root_rights(&fs), query, || {
                LookupFactory::new(&fs, current_task, self.node.writable_connection)
            })
            .map(|r| r.map_err(|status| from_status_like_fdio!(status)).flatten())
            .collect()
    }

    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        node: &FsNode,
        current_task: &CurrentTask,
        _file: Option<&FileObject>,
        length: u64,
    ) -> Result<(), Errno> {
        node.fail_if_locked(current_task, &node.info())?;

        let mut guard = self.node.info_state.dirty_op_guard(true);

        let result = self.node.io.truncate(length).map_err(|status| from_status_like_fdio!(status));
        if result.is_err() {
            guard.rollback_on_drop();
        }
        result
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        self.node.fetch_and_refresh_info(
            || !node.fs().flags().contains(FileSystemFlags::RDONLY),
            info,
            flags,
        )
    }

    fn update_attributes(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        // Attributes of regular remote nodes (files, directory) are valid to update.
        // Their metadata is stored and managed by the underlying Fuchsia filesystem.
        self.node.update_attributes_with_posix_acl(node, current_task, info, has, info_write_proof)
    }

    fn unlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        // We don't care about the child argument because 1. unlinking already takes the parent's
        // children lock, so we don't have to worry about conflicts on this path, and 2. the remote
        // filesystem tracks the link counts so we don't need to update them here.
        let name = get_name_str(name)?;
        will_dirty::<I, _, _, _>(&[node, child], || {
            self.node
                .io
                .unlink(name, fio::UnlinkFlags::empty())
                .map_err(|status| from_status_like_fdio!(status))
        })
    }

    fn create_symlink(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        target: &FsStr,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        node.fail_if_locked(current_task, &node.info())?;

        let name = get_name_str(name)?;
        let io = will_dirty(&[&self.node], || {
            self.node
                .io
                .create_symlink(name, target)
                .map_err(|status| from_status_like_fdio!(status))
        })?;

        let fs = node.fs();
        let mut info = FsNodeInfo {
            size: target.len(),
            ..FsNodeInfo::new(FileMode::IFLNK | FileMode::ALLOW_ALL, owner)
        };
        let (node_id, initial_info_state, initial_change_time) =
            if RemoteFs::<I>::has_remote_ids(&fs) {
                let (mutable, immutable) = io
                    .attr_get(NODE_INFO_ATTRIBUTES | fio::NodeAttributesQuery::ID)
                    .map_err(|status| from_status_like_fdio!(status))?;
                update_info_from_fidl(&mut info, &mutable, &immutable);
                info.size = target.len();
                (immutable.id.unwrap_or_default(), InitialInfoState::InSync, immutable.change_time)
            } else {
                (fs.allocate_ino(), InitialInfoState::Dirty, None)
            };
        RemoteFs::<I>::attr_overrides(&fs).apply(&mut info);
        Ok(fs.create_node(
            node_id,
            RemoteSymlink::new(
                BaseNode::new(
                    io,
                    initial_info_state,
                    initial_change_time,
                    self.node.writable_connection,
                ),
                target.as_bytes(),
            ),
            info,
        ))
    }

    fn create_tmpfile(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        mode: FileMode,
        owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        if !mode.is_reg() {
            return error!(EINVAL);
        }

        // `create_tmpfile` is used by O_TMPFILE. Note that
        // <https://man7.org/linux/man-pages/man2/open.2.html> states that if O_EXCL is specified
        // with O_TMPFILE, the temporary file created cannot be linked into the filesystem. Although
        // there exist fuchsia flags `fio::FLAG_TEMPORARY_AS_NOT_LINKABLE`, the starnix vfs already
        // handles this case and makes sure that the created file is not linkable. There is also no
        // way of passing the open flags to this function.
        self.create_child(
            node,
            current_task,
            None,
            FsNodeInfo::new(mode, owner),
            fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY | fio::Flags::PROTOCOL_FILE,
            fio::MutableNodeAttributes::default(),
        )
    }

    fn link(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        if !RemoteFs::<I>::has_remote_ids(&node.fs()) {
            return error!(EPERM);
        }
        let name = get_name_str(name)?;

        will_dirty::<I, _, _, _>(&[node, child], || {
            if let Some(child) = child.downcast_ops::<RemoteNode<I>>() {
                child.node.io.link_into(&self.node.io, name).map_err(|status| match status {
                    zx::Status::BAD_STATE => errno!(EXDEV),
                    zx::Status::ACCESS_DENIED => errno!(ENOKEY),
                    s => from_status_like_fdio!(s),
                })
            } else if let Some(child) = child.downcast_ops::<RemoteSymlink<I>>() {
                child.node.io.link_into(&self.node.io, name).map_err(|status| match status {
                    zx::Status::BAD_STATE => errno!(EXDEV),
                    zx::Status::ACCESS_DENIED => errno!(ENOKEY),
                    s => from_status_like_fdio!(s),
                })
            } else {
                error!(EXDEV)
            }
        })
    }

    fn forget(
        self: Box<Self>,
        _current_task: &CurrentTask,
        _fs: Option<&FileSystem>,
        info: FsNodeInfo,
    ) -> Result<(), Errno> {
        // Before forgetting this node, update atime if we need to and the connection is writable.
        if info.pending_time_access_update && self.node.writable_connection {
            self.node
                .io
                .attr_get(fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE)
                .map_err(|status| from_status_like_fdio!(status))?;
        }
        Ok(())
    }

    fn enable_fsverity(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        descriptor: &fsverity_descriptor,
    ) -> Result<(), Errno> {
        let descr = zxio_fsverity_descriptor_t {
            hash_algorithm: descriptor.hash_algorithm,
            salt_size: descriptor.salt_size,
            salt: descriptor.salt,
        };
        will_dirty(&[&self.node], || {
            self.node.io.enable_verity(&descr).map_err(|status| from_status_like_fdio!(status))
        })
    }

    fn get_fsverity_descriptor(&self, log_blocksize: u8) -> Result<fsverity_descriptor, Errno> {
        let (_, attrs) = self
            .node
            .io
            .attr_get(
                fio::NodeAttributesQuery::CONTENT_SIZE
                    | fio::NodeAttributesQuery::OPTIONS
                    | fio::NodeAttributesQuery::ROOT_HASH,
            )
            .map_err(|status| from_status_like_fdio!(status))?;
        let fio::ImmutableNodeAttributes {
            content_size: Some(data_size),
            options:
                Some(fio::VerificationOptions {
                    hash_algorithm: Some(hash_algorithm),
                    salt: Some(salt),
                    ..
                }),
            root_hash: Some(root_hash),
            ..
        } = attrs
        else {
            return error!(ENODATA);
        };
        let mut descriptor = fsverity_descriptor {
            version: 1,
            hash_algorithm: hash_algorithm.into_primitive(),
            log_blocksize,
            __reserved_0x04: 0u32,
            data_size,
            ..Default::default()
        };
        if salt.len() > std::mem::size_of_val(&descriptor.salt)
            || root_hash.len() > std::mem::size_of_val(&descriptor.root_hash)
        {
            return error!(EIO);
        }
        descriptor.salt_size = salt.len() as u8;
        descriptor.salt[..salt.len()].copy_from_slice(&salt);
        descriptor.root_hash[..root_hash.len()].copy_from_slice(&root_hash);
        Ok(descriptor)
    }

    fn get_size(&self, node: &FsNode, current_task: &CurrentTask) -> Result<usize, Errno> {
        if self.node.info_state.is_size_accurate() {
            node.info()
        } else {
            node.fetch_and_refresh_info(current_task)?
        }
        .size
        .try_into()
        .map_err(|_| errno!(EINVAL))
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        self.node.posix_acl_cache_policy()
    }

    fn get_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        node.xattr_get_posix_acl(current_task, kind)
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        self.node.set_posix_acl(node, current_task, kind, op)
    }
}

struct RemoteSpecialNode<I> {
    node: BaseNode<I>,
}

impl<I: SyncIo> RemoteSpecialNode<I> {
    fn new(
        mut io: I,
        initial_info_state: InitialInfoState,
        initial_change_time: Option<u64>,
        writable_connection: bool,
    ) -> Self {
        // Special nodes (devices, FIFOs, sockets) are opened as `PROTOCOL_FILE` for metadata and
        // xattr operations only and never perform remote file I/O, so release any `zx::Stream`
        // returned in `FileInfo.stream`.
        io.discard_stream();
        Self {
            node: BaseNode::new(io, initial_info_state, initial_change_time, writable_connection),
        }
    }
}

impl<I: SyncIo> FsNodeOps for RemoteSpecialNode<I> {
    fs_node_impl_not_dir!();
    fs_node_impl_xattr_delegate!(self, self.node);

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        assert!(node.is_fifo(), "Only FIFO special nodes can create file ops.");
        Pipe::open(current_task, node.fifo(current_task), flags)
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        self.node.fetch_and_refresh_info(
            || !node.fs().flags().contains(FileSystemFlags::RDONLY),
            info,
            flags,
        )
    }

    fn update_attributes(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        // Attributes of special remote nodes (sockets, devices, etc.) are valid to update.
        // Their metadata is stored and managed by the underlying Fuchsia filesystem.
        self.node.update_attributes_with_posix_acl(node, current_task, info, has, info_write_proof)
    }

    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        self.node.posix_acl_cache_policy()
    }

    fn get_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        node.xattr_get_posix_acl(current_task, kind)
    }

    fn set_posix_acl(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        self.node.set_posix_acl(node, current_task, kind, op)
    }
}

struct RemoteDirectoryObject<D>(D);

impl<D> RemoteDirectoryObject<D> {
    fn new(dir: D) -> Self {
        Self(dir)
    }
}

impl<D: SyncIoDirectory> FileOps for RemoteDirectoryObject<D> {
    fileops_impl_directory!();

    fn seek(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        Ok(self
            .0
            .seek(default_seek(current_offset, target, || error!(EINVAL))? as u64)
            .map_err(map_sync_io_client_error)? as i64)
    }

    fn readdir(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        match self
            .0
            .readdir(|mut inode_num, entry_type, name| {
                if name == b"." {
                    inode_num = file.name.entry.node.ino;
                } else if name == b".." {
                    inode_num = if let Some(parent) = file.name.parent_within_mount() {
                        parent.node.ino
                    } else {
                        // For the root .. should have the same inode number as .
                        file.name.entry.node.ino
                    };
                }
                let entry_type = match entry_type {
                    fio::DirentType::Directory => DirectoryEntryType::DIR,
                    fio::DirentType::File => DirectoryEntryType::REG,
                    fio::DirentType::Symlink => DirectoryEntryType::LNK,
                    _ => DirectoryEntryType::UNKNOWN,
                };
                match sink.add(inode_num, sink.offset() + 1, entry_type, name.into()) {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(e) => ControlFlow::Break(e),
                }
            })
            .map_err(map_sync_io_client_error)?
        {
            None => Ok(()),
            Some(e) => Err(e),
        }
    }

    fn sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        self.0.sync().map_err(map_sync_error)
    }

    fn to_handle(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        // Proxy remote directories via the Starnix file server (matching `RemoteFileObject` and
        // `FileOps::to_handle`) so both FIDL-backed and in-process `SyncIo` backends enforce
        // Starnix credentials and never export writable directory rights.
        serve_file_tagged(current_task, file, current_task.current_creds().clone(), "remote_files")
            .map(|c| Some(c.0.into_channel().into()))
    }
}

#[derive(Clone, Copy)]
enum CacheSlot {
    ReadOnly,
    ReadExec,
}

impl CacheSlot {
    fn from_prot(prot: ProtectionFlags) -> Option<Self> {
        if prot == ProtectionFlags::READ {
            Some(Self::ReadOnly)
        } else if prot == (ProtectionFlags::READ | ProtectionFlags::EXEC) {
            Some(Self::ReadExec)
        } else {
            None
        }
    }

    fn index(self) -> usize {
        match self {
            Self::ReadOnly => 0,
            Self::ReadExec => 1,
        }
    }

    fn sibling(self) -> Self {
        match self {
            Self::ReadOnly => Self::ReadExec,
            Self::ReadExec => Self::ReadOnly,
        }
    }
}

enum CacheStep {
    Hit(Arc<MemoryObject>),
    DeriveFrom(Arc<MemoryObject>),
    Miss,
}

/// Weak cache of read-only and read/exec backing VMOs shared across open files for a remote node.
///
/// Storing weak references lets idle `ZX_VMO_CHILD_REFERENCE` handles (and remote server
/// zero-children watches such as Fxfs's) drop once all live mappings unmap, while preserving
/// shared VMO KOID identity across concurrent live mappings (required by shared futexes and
/// `fork()` deduplication).
#[derive(Default)]
struct RemoteMemoryCache {
    /// Weakly cached `[ReadOnly, ReadExec]` handles, indexed by `CacheSlot::index`.
    slots: LockDepMutex<[Weak<MemoryObject>; 2], FuchsiaRemoteMemoryLock>,
}

impl RemoteMemoryCache {
    fn lookup(slots: &[Weak<MemoryObject>; 2], slot: CacheSlot) -> CacheStep {
        if let Some(memory) = slots[slot.index()].upgrade() {
            CacheStep::Hit(memory)
        } else if let Some(sibling) = slots[slot.sibling().index()].upgrade() {
            CacheStep::DeriveFrom(sibling)
        } else {
            CacheStep::Miss
        }
    }

    /// Derives a handle for `slot` from a live sibling handle so concurrent `READ` and
    /// `READ | EXEC` mappings share the same underlying VMO KOID without a second
    /// `GetBackingMemory` round-trip.
    ///
    /// Returns `Err(zx::Status::ACCESS_DENIED)` if the remote server did not grant
    /// `ZX_RIGHT_DUPLICATE` on the returned VMO.
    fn derive_from_sibling(
        sibling: &MemoryObject,
        slot: CacheSlot,
    ) -> Result<MemoryObject, zx::Status> {
        match slot {
            CacheSlot::ReadExec => sibling
                .duplicate_handle(zx::Rights::SAME_RIGHTS)
                .and_then(|m| m.replace_as_executable(&VMEX_RESOURCE)),
            CacheSlot::ReadOnly => {
                sibling.duplicate_handle(sibling.get_rights() - zx::Rights::EXECUTE)
            }
        }
    }

    /// Installs `candidate` into `slot` unless another thread already populated it, returning the
    /// winning live handle. Any discarded handle is dropped after unlocking.
    fn install_or_existing(
        &self,
        slot: CacheSlot,
        candidate: Arc<MemoryObject>,
    ) -> Arc<MemoryObject> {
        let existing = {
            let mut slots = self.slots.lock();
            let entry = &mut slots[slot.index()];
            entry.upgrade().or_else(|| {
                *entry = Arc::downgrade(&candidate);
                None
            })
        };
        existing.unwrap_or(candidate)
    }

    fn derive_or_install(
        &self,
        slot: CacheSlot,
        sibling: Arc<MemoryObject>,
        fallback: impl FnOnce() -> Result<Arc<MemoryObject>, Errno>,
    ) -> Result<Arc<MemoryObject>, Errno> {
        // Keep `sibling` alive across derivation and installation so no racing `fetch` can install
        // a different VMO KOID before the derived handle lands.
        match Self::derive_from_sibling(&sibling, slot) {
            Ok(derived) => {
                let installed = self.install_or_existing(slot, Arc::new(derived));
                drop(sibling);
                Ok(installed)
            }
            Err(zx::Status::ACCESS_DENIED) => {
                // Release `sibling` before running `fallback` (which may block on `fetch`).
                drop(sibling);
                Ok(self.install_or_existing(slot, fallback()?))
            }
            Err(status) => Err(from_status_like_fdio!(status)),
        }
    }

    fn get_or_init(
        &self,
        prot: ProtectionFlags,
        fetch: impl FnOnce(ProtectionFlags) -> Result<Arc<MemoryObject>, Errno>,
    ) -> Result<Arc<MemoryObject>, Errno> {
        let Some(slot) = CacheSlot::from_prot(prot) else {
            return fetch(prot);
        };

        let initial = Self::lookup(&self.slots.lock(), slot);
        match initial {
            CacheStep::Hit(memory) => return Ok(memory),
            CacheStep::DeriveFrom(sibling) => {
                return self.derive_or_install(slot, sibling, || fetch(prot));
            }
            CacheStep::Miss => {}
        }

        // Perform the blocking FIDL call without holding `self.slots`.
        let fetched = fetch(prot)?;

        // Re-check both slots in case a concurrent caller populated the target or sibling slot
        // while `fetch` was in flight, keeping a single VMO KOID across concurrent mappings.
        let post_fetch = {
            let mut slots = self.slots.lock();
            let step = Self::lookup(&slots, slot);
            if matches!(step, CacheStep::Miss) {
                slots[slot.index()] = Arc::downgrade(&fetched);
            }
            step
        };

        match post_fetch {
            CacheStep::Hit(existing) => Ok(existing),
            CacheStep::Miss => Ok(fetched),
            CacheStep::DeriveFrom(sibling) => self.derive_or_install(slot, sibling, || Ok(fetched)),
        }
    }

    fn get_or_init_traced(
        &self,
        file: &FileObject,
        prot: ProtectionFlags,
        fetch: impl FnOnce(ProtectionFlags) -> Result<Arc<MemoryObject>, Errno>,
    ) -> Result<Arc<MemoryObject>, Errno> {
        let start_time =
            fuchsia_trace::category_enabled(CATEGORY_STARNIX_MM).then(zx::BootTicks::get);
        let mut fetched = false;
        let result = self.get_or_init(prot, |p| {
            fetched = true;
            fetch(p)
        });
        if let Some(start_time) = start_time {
            let fs = std::str::from_utf8(file.fs.name()).unwrap_or("<non-utf8>");
            let source = std::str::from_utf8(file.fs.source_for_display()).unwrap_or("<non-utf8>");
            fuchsia_trace::complete_duration(
                CATEGORY_STARNIX_MM,
                "RemoteFileGetVmo",
                start_time,
                &[
                    fuchsia_trace::ArgValue::of("fs", fs),
                    fuchsia_trace::ArgValue::of("source", source),
                    fuchsia_trace::ArgValue::of("ino", file.node().ino),
                    fuchsia_trace::ArgValue::of("prot", prot.bits()),
                    fuchsia_trace::ArgValue::of("cached", !fetched),
                ],
            );
        }
        result
    }
}

struct RemoteFileObject<I> {
    _phantom: std::marker::PhantomData<fn() -> I>,
}

impl<I> Default for RemoteFileObject<I> {
    fn default() -> Self {
        Self { _phantom: std::marker::PhantomData }
    }
}

impl<I: SyncIo> RemoteFileObject<I> {
    /// # Panics
    ///
    /// This will panic if the node's ops are not `RemoteNode`.
    fn remote_node(file: &FileObject) -> &RemoteNode<I> {
        file.node().downcast_ops::<RemoteNode<I>>().unwrap()
    }

    fn io(file: &FileObject) -> &I {
        &Self::remote_node(file).node.io
    }
}

trait RemoteIoExt {
    fn read_to_output_buffer(
        &self,
        offset: u64,
        buffer: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno>;
    fn write_from_input_buffer(
        &self,
        offset: u64,
        buffer: &mut dyn InputBuffer,
    ) -> Result<usize, Errno>;
    fn fetch_remote_memory(&self, prot: ProtectionFlags) -> Result<Arc<MemoryObject>, Errno>;
}

impl<T: SyncIo> RemoteIoExt for T {
    fn read_to_output_buffer(
        &self,
        offset: u64,
        buffer: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        if self.supports_vectored()
            && let Some(actual) = with_iovec_segments(buffer, |iovecs| {
                // SAFETY: The iovecs are known to point to userspace, so any damage we do here is
                // limited to userspace.  Zircon will catch faults and return an error.
                unsafe { self.readv(offset, iovecs).map_err(map_stream_error) }
            })
        {
            let actual = actual?;
            // SAFETY: we successfully read `actual` bytes directly to the user's buffer
            // segments.
            unsafe { buffer.advance(actual) }?;
            Ok(actual)
        } else {
            self.read(
                offset,
                buffer.available(),
                |data| buffer.write(&data),
                map_sync_io_client_error,
            )
        }
    }

    fn write_from_input_buffer(
        &self,
        offset: u64,
        buffer: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let actual = if self.supports_vectored()
            && let Some(actual) = with_iovec_segments(buffer, |iovecs| {
                self.writev(offset, iovecs).map_err(map_stream_error)
            }) {
            actual?
        } else {
            self.write(offset as u64, &buffer.peek_all()?).map_err(map_sync_io_client_error)?
        };
        buffer.advance(actual)?;
        Ok(actual)
    }

    fn fetch_remote_memory(&self, prot: ProtectionFlags) -> Result<Arc<MemoryObject>, Errno> {
        let without_exec = self
            .vmo_get(prot.to_vmar_flags() - zx::VmarFlags::PERM_EXECUTE)
            .map_err(|status| from_status_like_fdio!(status))?;
        let all_flags = if prot.contains(ProtectionFlags::EXEC) {
            without_exec.replace_as_executable(&VMEX_RESOURCE).map_err(impossible_error)?
        } else {
            without_exec
        };
        Ok(Arc::new(MemoryObject::from(all_flags)))
    }
}

impl<I: SyncIo> FileOps for RemoteFileObject<I> {
    fileops_impl_seekable!();

    fn read(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        Self::io(file).read_to_output_buffer(offset as u64, data)
    }

    fn write(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if data.available() == 0 {
            return Ok(0);
        }
        will_dirty::<I, _, _, _>(&[&***file.node()], || {
            let written = Self::io(file).write_from_input_buffer(offset as u64, data)?;

            // If we increased the file size, we need to update that here so that `NodeInfo::size`
            // is accurate.  This is done so that we can optimize `get_size`.  If the file has been
            // truncated, then the size might not be accurate, but we track that separately and
            // `get_size` will fetch the file size from the remote end in that case.
            if written > 0 {
                file.node().update_info(|info| {
                    if offset + written > info.size {
                        info.size = offset + written;
                    }
                });
            }

            Ok(written)
        })
    }

    fn get_memory(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        Self::remote_node(file).get_memory(file, prot)
    }

    fn fallocate(
        &self,
        guard: &AppendLockWriteGuard<'_>,
        file: &FileObject,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        Self::remote_node(file).allocate(guard, file.node(), current_task, mode, offset, length)
    }

    fn to_handle(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        // To avoid cache coherency and security issues, we proxy remote files via the Starnix file
        // server.  This will incur a performance penalty which we can optimize later if we need to.
        serve_file_tagged(current_task, file, current_task.current_creds().clone(), "remote_files")
            .map(|c| Some(c.0.into_channel().into()))
    }
}

struct RemoteZxioFileObject {
    /// The underlying Zircon I/O object.  This is shared, so we must take care not to use any
    /// stateful methods on the underlying object (reading and writing is fine).
    zxio: Zxio,

    /// Kernel object type of the wrapped handle.
    handle_type: zx::ObjectType,

    /// Weak cache of read-only and read/exec backing VMOs.
    memory: RemoteMemoryCache,
}

impl RemoteZxioFileObject {
    fn new(zxio: Zxio, handle_type: zx::ObjectType) -> RemoteZxioFileObject {
        RemoteZxioFileObject { zxio, handle_type, memory: RemoteMemoryCache::default() }
    }

    fn fetch_remote_memory(&self, prot: ProtectionFlags) -> Result<Arc<MemoryObject>, Errno> {
        let without_exec = self
            .zxio
            .vmo_get(prot.to_vmar_flags() - zx::VmarFlags::PERM_EXECUTE)
            .map_err(|status| from_status_like_fdio!(status))?;
        let all_flags = if prot.contains(ProtectionFlags::EXEC) {
            without_exec.replace_as_executable(&VMEX_RESOURCE).map_err(impossible_error)?
        } else {
            without_exec
        };
        Ok(Arc::new(MemoryObject::from(all_flags)))
    }
}

impl FileOps for RemoteZxioFileObject {
    fileops_impl_seekable!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        let offset = offset as u64;
        let read_bytes = with_iovec_segments::<_, syncio::zxio::zx_iovec, _>(data, |iovecs| {
            // SAFETY: The iovecs are valid for writing because they come from OutputBuffer.
            unsafe { self.zxio.readv_at(offset, iovecs).map_err(map_stream_error) }
        });

        match read_bytes {
            Some(actual) => {
                let actual = actual?;
                // SAFETY: we successfully read `actual` bytes
                // directly to the user's buffer segments.
                unsafe { data.advance(actual) }?;
                Ok(actual)
            }
            None => {
                // Perform the (slower) operation by using an intermediate buffer.
                let total = data.available();
                let mut bytes = vec![0u8; total];
                let actual = self
                    .zxio
                    .read_at(offset, &mut bytes)
                    .map_err(|status| from_status_like_fdio!(status))?;
                data.write_all(&bytes[0..actual])
            }
        }
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let offset = offset as u64;
        let write_bytes = with_iovec_segments::<_, syncio::zxio::zx_iovec, _>(data, |iovecs| {
            // SAFETY: The iovecs are valid for reading because they come from InputBuffer.
            unsafe { self.zxio.writev_at(offset, iovecs).map_err(map_stream_error) }
        });

        match write_bytes {
            Some(actual) => {
                let actual = actual?;
                data.advance(actual)?;
                Ok(actual)
            }
            None => {
                // Perform the (slower) operation by using an intermediate buffer.
                let bytes = data.peek_all()?;
                let actual = self
                    .zxio
                    .write_at(offset, &bytes)
                    .map_err(|status| from_status_like_fdio!(status))?;
                data.advance(actual)?;
                Ok(actual)
            }
        }
    }

    fn get_memory(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        _length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        self.memory.get_or_init_traced(file, prot, |p| self.fetch_remote_memory(p))
    }

    fn to_handle(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        self.zxio.clone_handle().map(Some).map_err(|status| from_status_like_fdio!(status))
    }

    fn sync(&self, _file: &FileObject, _current_task: &CurrentTask) -> Result<(), Errno> {
        self.zxio.sync().map_err(map_sync_error)
    }

    // External Fuchsia HALs (such as sysmem-backed buffer allocators) pass DMA buffers into
    // Starnix as raw `zx::Vmo` handles over Remote Binder (`fuchsia.starnix.binder/FileHandle`),
    // which `new_remote_file` wraps in `RemoteZxioFileObject` without a separate `dma-buf` tag.
    // Linux userspace expects those buffer FDs to support `DMA_BUF_IOCTL_SYNC` (analogous to how
    // `RemoteCounter` handles `SYNC_IOC_*` on raw `zx::Counter` handles).
    //
    // Longer term, we may want to rethink this - for example, tagging DMA-BUF handles across the
    // Fuchsia/Starnix boundary so they can be represented as dedicated `dma-buf` files, or
    // allocating them through a Starnix `/dev/dma_heap` device - rather than accepting
    // `DMA_BUF_IOCTL_SYNC` on all remote VMOs.
    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        if self.handle_type != zx::ObjectType::VMO || request != linux_uapi::DMA_BUF_IOCTL_SYNC {
            return error!(ENOTTY);
        }
        let sync: linux_uapi::dma_buf_sync = current_task.read_object(UserRef::from(arg))?;
        let flags = sync.flags;
        if flags & !u64::from(linux_uapi::DMA_BUF_SYNC_VALID_FLAGS_MASK) != 0
            || flags & u64::from(linux_uapi::DMA_BUF_SYNC_RW) == 0
        {
            return error!(EINVAL);
        }
        let op = if flags & u64::from(linux_uapi::DMA_BUF_SYNC_END) != 0 {
            if flags & u64::from(linux_uapi::DMA_BUF_SYNC_WRITE) != 0 {
                zx::VmoOp::CACHE_CLEAN
            } else {
                // Read-only end has no CPU writes to flush.
                return Ok(SUCCESS);
            }
        } else {
            // Use `CACHE_CLEAN_INVALIDATE` because `ZX_VMO_OP_CACHE_INVALIDATE` requires debugging
            // syscalls.
            zx::VmoOp::CACHE_CLEAN_INVALIDATE
        };
        self.zxio
            .clone_handle()
            .and_then(|handle| {
                let vmo = zx::Vmo::from(handle);
                let size = vmo.get_size()?;
                if size == 0 {
                    // Zircon returns `ZX_ERR_INVALID_ARGS` for zero-length cache ops.
                    return Ok(());
                }
                vmo.op_range(op, 0, size)
            })
            .map_err(|status| from_status_like_fdio!(status))?;
        Ok(SUCCESS)
    }
}

/// Returns true if `file` is backed by a remote Fuchsia object.
pub fn is_remote_file(file: &FileObject) -> bool {
    file.downcast_file::<RemoteFileObject<RemoteIo>>().is_some()
        || file.downcast_file::<RemoteZxioFileObject>().is_some()
}

/// [`FileOps`] implementation for Fuchsia stream/datagram pipes backed by [`Zxio`].
#[derive(Clone)]
struct RemotePipeObject {
    zxio: Arc<Zxio>,
}

impl RemotePipeObject {
    fn new(zxio: Zxio) -> Self {
        Self { zxio: Arc::new(zxio) }
    }
}

impl FileOps for RemotePipeObject {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        if data.available() == 0 {
            return Ok(0);
        }
        file.blocking_op(current_task, FdEvents::POLLIN | FdEvents::POLLHUP, None, || {
            let read_bytes = with_iovec_segments(data, |iovecs| {
                // SAFETY: The `iovecs` are valid for writing because they come from `OutputBuffer`.
                match unsafe { self.zxio.readv(iovecs) } {
                    Ok(actual) => Ok(actual),
                    Err(zx::Status::PEER_CLOSED | zx::Status::BAD_STATE) => Ok(0),
                    Err(status) => Err(map_stream_error(status)),
                }
            });
            match read_bytes {
                Some(actual) => {
                    let actual = actual?;
                    // SAFETY: We successfully read `actual` bytes directly to the buffer segments.
                    unsafe { data.advance(actual) }?;
                    Ok(actual)
                }
                None => {
                    // Perform the (slower) operation by using an intermediate buffer.
                    let total = data.available();
                    let mut bytes = vec![0u8; total];
                    let actual = match self.zxio.read(&mut bytes) {
                        Ok(actual) => actual,
                        Err(zx::Status::PEER_CLOSED | zx::Status::BAD_STATE) => return Ok(0),
                        Err(status) => return Err(from_status_like_fdio!(status)),
                    };
                    data.write_all(&bytes[0..actual])
                }
            }
        })
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLOUT | FdEvents::POLLHUP, None, || {
            let actual = match with_iovec_segments(data, |iovecs| {
                if iovecs.is_empty() {
                    return self.zxio.write(&[]).map_err(|status| from_status_like_fdio!(status));
                }
                // SAFETY: The `iovecs` are valid for reading because they come from `InputBuffer`.
                unsafe { self.zxio.writev(iovecs).map_err(map_stream_error) }
            }) {
                Some(actual) => actual?,
                None => {
                    // Perform the (slower) operation by using an intermediate buffer.
                    let bytes = data.peek_all()?;
                    self.zxio.write(&bytes).map_err(|status| from_status_like_fdio!(status))?
                }
            };
            data.advance(actual)?;
            Ok(actual)
        })
    }

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        Some(zxio_wait_async(&self.zxio, waiter, events, handler))
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        zxio_query_events(&self.zxio)
    }

    fn to_handle(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<Option<zx::NullableHandle>, Errno> {
        self.zxio
            .deep_clone()
            .and_then(Zxio::release)
            .map(Some)
            .map_err(|status| from_status_like_fdio!(status))
    }
}

struct RemoteSymlink<I> {
    node: BaseNode<I>,
    target: LockDepRwLock<Box<[u8]>, FuchsiaRemoteTargetLock>,
}

impl<I> RemoteSymlink<I> {
    fn new(node: BaseNode<I>, target: impl Into<Box<[u8]>>) -> Self {
        Self { node, target: LockDepRwLock::new(target.into()) }
    }
}

impl<I: SyncIo> FsNodeOps for RemoteSymlink<I> {
    fs_node_impl_symlink!();
    fs_node_impl_xattr_delegate!(self, self.node);

    fn readlink(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
    ) -> Result<SymlinkTarget, Errno> {
        Ok(SymlinkTarget::Path(FsString::new(self.target.read().to_vec())))
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        self.node.fetch_and_refresh_info(
            || !node.fs().flags().contains(FileSystemFlags::RDONLY),
            info,
            flags,
        )
    }

    fn update_attributes(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        self.node.update_attributes(info, has)
    }

    fn forget(
        self: Box<Self>,
        _current_task: &CurrentTask,
        _fs: Option<&FileSystem>,
        info: FsNodeInfo,
    ) -> Result<(), Errno> {
        // Before forgetting this node, update atime if we need to and the connection is writable.
        if info.pending_time_access_update && self.node.writable_connection {
            self.node
                .io
                .attr_get(fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE)
                .map_err(|status| from_status_like_fdio!(status))?;
        }
        Ok(())
    }
}

pub struct RemoteCounter {
    counter: Counter,
    koid: std::sync::OnceLock<zx::Koid>,
}

impl RemoteCounter {
    fn new(counter: Counter) -> Self {
        Self { counter, koid: std::sync::OnceLock::new() }
    }

    pub fn duplicate_handle(&self) -> Result<Counter, Errno> {
        self.counter.duplicate_handle(zx::Rights::SAME_RIGHTS).map_err(impossible_error)
    }

    pub fn koid(&self) -> zx::Koid {
        *self.koid.get_or_init(|| self.counter.koid().unwrap())
    }

    #[cfg(test)]
    pub(crate) fn has_cached_koid(&self) -> bool {
        self.koid.get().is_some()
    }
}

impl FileOps for RemoteCounter {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENOTSUP)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        error!(ENOTSUP)
    }

    fn ioctl(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        if SyncFile::supports_ioctl(request) {
            let mut sync_points = Vec::with_capacity(1);
            let counter = self.duplicate_handle()?;
            // For other calls than SYNC_IOC_MERGE, the koid is never used, so we construct it
            // without fetching it, saving a Zircon syscall.
            let sp = if request == SYNC_IOC_MERGE {
                SyncPoint::with_koid(Timeline::Hwc, counter.into(), self.koid())
            } else {
                SyncPoint::new(Timeline::Hwc, counter.into())
            };
            sync_points.push(sp);
            let sync_file_name: &[u8; 32] = b"remote counter\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0\0";
            let sync_file = SyncFile::new(*sync_file_name, SyncFence { sync_points });
            return sync_file.ioctl(file, current_task, request, arg);
        }

        error!(ENOTTY)
    }
}

#[track_caller]
fn map_sync_error(status: zx::Status) -> Errno {
    match status {
        zx::Status::NO_RESOURCES | zx::Status::NO_MEMORY | zx::Status::NO_SPACE => {
            errno!(ENOSPC)
        }
        zx::Status::INVALID_ARGS | zx::Status::NOT_FILE => errno!(EINVAL),
        zx::Status::BAD_HANDLE => errno!(EBADFD),
        zx::Status::NOT_SUPPORTED => errno!(ENOTSUP),
        zx::Status::INTERRUPTED_RETRY => errno!(EINTR),
        _ => errno!(EIO),
    }
}

#[track_caller]
fn map_stream_error(status: zx::Status) -> Errno {
    match status {
        // zx::Stream may return invalid args or not found error because of invalid zx_iovec buffer
        // pointers.
        zx::Status::INVALID_ARGS | zx::Status::NOT_FOUND => errno!(EFAULT),
        status => from_status_like_fdio!(status),
    }
}

#[track_caller]
fn map_sync_io_client_error(status: zx::Status) -> Errno {
    from_status_like_fdio!(status)
}

/// Initial metadata synchronization state for a [`BaseNode`].
#[derive(Clone, Copy)]
enum InitialInfoState {
    /// Initial attributes were fetched from the remote filesystem and are cached as in sync until
    /// a Starnix mutation dirties the node.
    InSync,
    /// Initial attributes were not fetched (or may be stale) and must be refreshed from the remote
    /// filesystem before the node is considered in sync.
    Dirty,
    /// Metadata caching is permanently disabled for an `uncached` mount. Because `uncached` mounts
    /// are strictly read-only from Starnix, the node can never be dirtied by Starnix mutations;
    /// conversely, because an external Fuchsia component may modify the backing filesystem at any
    /// time, it is never marked `IN_SYNC` and every metadata query refreshes from the remote end.
    Uncached,
}

/// Used to keep track of whether node info is in sync or dirty so that we can avoid communicating
/// externally if we think the node information is in sync.
///
/// The upper 32 bits store a wrapping sequence counter (`dirty_seq`) incremented whenever a dirty
/// operation begins. The lower 32 bits store `IN_SYNC`, `PENDING_REFRESH`, `TRUNCATED`,
/// `UNCACHED`, and a count of the number of in-flight dirty operations.
struct InfoState(AtomicU64);

impl InfoState {
    const SEQ_SHIFT: u32 = 32;
    const SEQ_INC: u64 = 1u64 << Self::SEQ_SHIFT;
    const STATE_MASK: u64 = u32::MAX as u64;

    /// When this bit is set and the PENDING_REFRESH bit is *not* set, the node information is in
    /// sync with the external node.
    const IN_SYNC: u64 = 0x8000_0000;

    /// When this bit is set in `info_state`, it means the node information is currently being
    /// refreshed.
    const PENDING_REFRESH: u64 = 0x4000_0000;

    /// When this bit is set, it means the node has been truncated and so the size might not be
    /// accurate.
    const TRUNCATED: u64 = 0x2000_0000;

    /// When this bit is set, metadata caching is permanently disabled on this node because an
    /// external Fuchsia component may modify the backing filesystem directly.
    const UNCACHED: u64 = 0x1000_0000;

    /// The remaining bits are used to track a count of the number of in-flight dirty operations.
    const COUNT_MASK: u64 = Self::UNCACHED - 1;

    fn new(initial: InitialInfoState) -> Self {
        let bits = match initial {
            InitialInfoState::InSync => Self::IN_SYNC,
            InitialInfoState::Dirty => 0,
            InitialInfoState::Uncached => Self::UNCACHED,
        };
        Self(AtomicU64::new(bits))
    }

    fn is_uncached(&self) -> bool {
        self.0.load(Ordering::Relaxed) & Self::UNCACHED != 0
    }

    #[cfg(test)]
    fn state_bits(&self) -> u64 {
        self.0.load(Ordering::Relaxed) & Self::STATE_MASK
    }

    /// This guard should be taken whilst an operation that might result in dirty node information
    /// is in flight.  If `for_truncate` is true, this will also set the `TRUNCATED` bit.
    fn dirty_op_guard(&self, for_truncate: bool) -> DirtyOpGuard<'_> {
        // Increment the count indicating a dirty operation is in flight, clear `IN_SYNC`, and
        // bump the wrapping upper 32-bit sequence counter so an earlier failing operation cannot
        // restore `IN_SYNC` after a concurrent dirty operation starts.
        let mut current = self.0.load(Ordering::Relaxed);
        if current & Self::UNCACHED != 0 {
            // Uncached nodes always refresh on every access and never track cached dirty state.
            // Return a no-op guard so internal callers that bypass VFS `MS_RDONLY` checks (such
            // as SELinux `rootcontext=` labeling on an unlabeled root) fall through cleanly to the
            // read-only backing handle instead of mutating `InfoState`.
            return DirtyOpGuard::noop();
        }
        let truncate_bit = if for_truncate { Self::TRUNCATED } else { 0 };
        loop {
            assert!(current & Self::COUNT_MASK != Self::COUNT_MASK); // Check overflow
            let next =
                (((current & !Self::IN_SYNC) + 1) | truncate_bit).wrapping_add(Self::SEQ_INC);
            match self.0.compare_exchange_weak(current, next, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => {
                    return DirtyOpGuard {
                        state: Some(self),
                        entry_seq: next & !Self::STATE_MASK,
                        was_clean: (current & Self::STATE_MASK) == Self::IN_SYNC,
                        for_truncate,
                        rollback: false,
                    };
                }
                Err(old) => current = old,
            }
        }
    }

    /// Calls `refresh` if node information needs to be refreshed, or `not_needed` if node
    /// information does not need refreshing.
    fn maybe_refresh<'a, T: 'a>(
        &self,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        refresh: impl FnOnce(&'a DynamicLockDepRwLock<FsNodeInfo>) -> Result<T, Errno>,
        not_needed: impl FnOnce(&'a DynamicLockDepRwLock<FsNodeInfo>) -> Result<T, Errno>,
    ) -> Result<T, Errno> {
        let mut current = self.0.load(Ordering::Relaxed);
        if current & Self::UNCACHED != 0 {
            return refresh(info);
        }

        // If node information is dirty, and there are no pending dirty operations, and there is no
        // other thread currently refreshing node information, we can set the bits indicating that a
        // refresh is pending.  We want to set the `IN_SYNC` bit here in case `will_dirty` runs
        // before we're done.
        //
        // NOTE: Multiple threads can be refreshing at the same time, but only one of them will
        // succeed in setting the `PENDING_REFRESH` bit.
        let mut did_set_pending_refresh = false;
        while current & (Self::STATE_MASK & !Self::TRUNCATED) == 0 {
            match self.0.compare_exchange_weak(
                current,
                current | Self::IN_SYNC | Self::PENDING_REFRESH,
                Ordering::Relaxed,
                Ordering::Relaxed,
            ) {
                Ok(_) => {
                    did_set_pending_refresh = true;
                    break;
                }
                Err(old) => current = old,
            }
        }

        // Skip the update if the cached information is in sync and there are no pending dirty
        // operations.  If there's a pending atime update, we'll skip updating that now; it
        // shouldn't be necessary and we can do it later.
        if (current & Self::STATE_MASK) == Self::IN_SYNC {
            return not_needed(info);
        }

        let result = refresh(info);

        if did_set_pending_refresh {
            if result.is_ok() {
                // If the TRUNCATED bit was set, we can clear it now so long as no other dirty
                // operations took place (verified via the upper 32-bit sequence counter).
                if current & Self::TRUNCATED != 0 {
                    let seq = current & !Self::STATE_MASK;
                    let expected = seq | Self::TRUNCATED | Self::IN_SYNC | Self::PENDING_REFRESH;
                    if self
                        .0
                        .compare_exchange(
                            expected,
                            seq | Self::IN_SYNC,
                            Ordering::Relaxed,
                            Ordering::Relaxed,
                        )
                        .is_ok()
                    {
                        return result;
                    }
                    // In this case, we fall through and just clear the PENDING_REFRESH bit, but we
                    // leave the TRUNCATED bit untouched.
                }
                self.0.fetch_and(!Self::PENDING_REFRESH, Ordering::Relaxed);
            } else {
                // If there was an error, we should also clear the IN_SYNC bit to indicate the node
                // information is still dirty.
                self.0.fetch_and(!(Self::IN_SYNC | Self::PENDING_REFRESH), Ordering::Relaxed);
            }
        }

        result
    }

    /// Returns true if the size is accurate.
    fn is_size_accurate(&self) -> bool {
        // The size returned by `get_size` is accurate so long as the file hasn't been truncated.
        // If there are writes currently outstanding, then it's also not safe to return the current
        // size.  To understand why, consider the following scenario:
        //
        //    1. Thread A issues a write.
        //    2. Thread B performs a read which sees the write from thread A.
        //    3. Thread B now tries to seek to the end of the file.  It should be consistent with
        //       the read in #2.
        //
        // #3 needs to see the end-of-file as it is after the write, but it's possible that thread A
        // hasn't updated the size yet even though the write has been completed at the remote end.
        // For that reason, whilst there are potential writes outstanding, we must ask the remote
        // end for the size.
        let state = self.0.load(Ordering::Relaxed);
        state & (Self::UNCACHED | Self::TRUNCATED | Self::COUNT_MASK) == 0
    }
}

struct DirtyOpGuard<'a> {
    state: Option<&'a InfoState>,
    entry_seq: u64,
    was_clean: bool,
    for_truncate: bool,
    rollback: bool,
}

impl DirtyOpGuard<'_> {
    fn noop() -> Self {
        Self { state: None, entry_seq: 0, was_clean: false, for_truncate: false, rollback: false }
    }

    /// Marks the node's cached size as potentially inaccurate while this guard is held (for
    /// example, after a failing operation that may have partially changed the remote file size),
    /// preventing rollback to `IN_SYNC` on drop.
    fn mark_truncated(&mut self) {
        if let Some(state) = self.state {
            state.0.fetch_or(InfoState::TRUNCATED, Ordering::Relaxed);
            self.was_clean = false;
        }
    }

    /// Marks the guarded operation as failed so `Drop` restores `IN_SYNC` if the node was cleanly
    /// `IN_SYNC` on entry and no other dirty operation intervened.
    fn rollback_on_drop(&mut self) {
        if self.state.is_some() {
            self.rollback = true;
        }
    }
}

impl Drop for DirtyOpGuard<'_> {
    fn drop(&mut self) {
        let Some(state) = self.state else {
            return;
        };
        if self.rollback && self.was_clean {
            let truncate_bit = if self.for_truncate { InfoState::TRUNCATED } else { 0 };
            let expected = self.entry_seq | truncate_bit | 1;
            let restored = self.entry_seq | InfoState::IN_SYNC;
            if state
                .0
                .compare_exchange(expected, restored, Ordering::Relaxed, Ordering::Relaxed)
                .is_ok()
            {
                return;
            }
        }
        // Decrement the count we took when we created the guard. Since `count >= 1`, this cannot
        // borrow from the upper 32-bit sequence counter.
        state.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// A wrapper to be used around calls that will end up making node info dirty.
fn will_dirty<'a, I: SyncIo, N: TryInto<&'a BaseNode<I>> + Copy, T, E>(
    nodes: &[N],
    f: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    // We are about to execute an operation that will make the cached information for one or more
    // nodes out of date, and we must deal with races.  If we mark the node as dirty first, another
    // thread could sneak in and refresh the node information before this operation has finished,
    // and then the information would be out of date.  If we only mark the node as dirty afterwards,
    // there is a window between when the operation completes and when we mark the node as dirty
    // where another thread could observe the changes caused by this operation, but still see old
    // node information.  So, the approach we take is to mark the node as dirty before the operation
    // starts, but indicate that this operation is ongoing.  Any threads that try and retrieve node
    // information will fetch fresh information, but, importantly, they'll leave the node marked as
    // dirty.  Once this operation has finished, we'll indicate this operation is no longer
    // in-flight, and then the next time information is refreshed, we'll mark the node information
    // as being in sync.  If the operation fails, we atomically restore `IN_SYNC` on each distinct
    // node that was clean on entry and experienced no concurrent dirty operation.

    // Deduplicate nodes by pointer identity so operations such as intra-directory `rename` do not
    // acquire two guards for the same node and prevent rollback on failure.
    let mut unique_nodes: SmallVec<[&BaseNode<I>; 4]> = SmallVec::new();
    for node in nodes.iter().filter_map(|n| N::try_into(*n).ok()) {
        if !unique_nodes.iter().any(|existing| std::ptr::eq(*existing, node)) {
            unique_nodes.push(node);
        }
    }

    let mut guards: SmallVec<[_; 4]> =
        unique_nodes.into_iter().map(|n| n.info_state.dirty_op_guard(false)).collect();

    let result = f();
    if result.is_err() {
        for guard in &mut guards {
            guard.rollback_on_drop();
        }
    }
    result
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::fs::tmpfs::TmpFs;
    use crate::mm::{DesiredAddress, MappingOptions, MemoryAccessorExt, PAGE_SIZE};
    use crate::security::PermissionFlags;
    use crate::task::KernelFeatures;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::*;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::file_server::serve_file;
    use crate::vfs::socket::{SocketFile, SocketMessageFlags};
    use crate::vfs::{
        CheckAccessReason, DirectoryMode, EpollFileObject, FdFlags, LookupContext, Mount,
        Namespace, NamespaceNode, PosixAclEntry, PosixAclTag, RecordLockCommand, SymlinkMode,
        TimeUpdateType, UnlinkKind, WhatToMount,
    };
    use assert_matches::assert_matches;
    use fidl::endpoints::{ClientEnd, ServerEnd, create_proxy, create_request_stream};
    use fidl_fuchsia_io as fio;
    use flyweights::FlyByteStr;
    use fuchsia_async as fasync;
    use fuchsia_runtime::UtcDuration;
    use futures::{FutureExt, StreamExt};
    use fxfs_testing::{TestFixture, TestFixtureOptions};
    use starnix_sync::{FsNodeInfoLevel, Mutex};
    use starnix_uapi::auth::{CAP_FSETID, CAP_NET_RAW, Credentials};
    use starnix_uapi::errors::EINVAL;
    use starnix_uapi::file_mode::{Access, mode};
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::vfs::{EpollEvent, FdEvents};
    use starnix_uapi::{
        FS_IOC_ENABLE_VERITY, FS_VERITY_HASH_ALG_SHA256, VFS_CAP_FLAGS_EFFECTIVE,
        VFS_CAP_REVISION_2, XATTR_NAME_CAPS, fsverity_enable_arg, ino_t, uapi,
    };
    use std::collections::BTreeMap;
    use std::sync::Barrier;
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use storage_device::DeviceHolder;
    use storage_device::fake_device::FakeDevice;

    #[::fuchsia::test]
    async fn test_remote_uds() {
        spawn_kernel_and_run(async |current_task| {
            let (s1, s2) = zx::Socket::create_datagram();
            s2.write(&vec![0]).expect("write");
            let file = new_remote_file(&current_task, s1.into(), OpenFlags::RDWR)
                .expect("new_remote_file");
            assert!(file.node().is_sock());
            let socket_ops = file.downcast_file::<SocketFile>().unwrap();
            let flags = SocketMessageFlags::CTRUNC
                | SocketMessageFlags::TRUNC
                | SocketMessageFlags::NOSIGNAL
                | SocketMessageFlags::CMSG_CLOEXEC;
            let mut buffer = VecOutputBuffer::new(1024);
            let info = socket_ops
                .recvmsg(&current_task, &file, &mut buffer, flags, None)
                .expect("recvmsg");
            assert!(info.ancillary_data.is_empty());
            assert_eq!(info.message_length, 1);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_tree() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_EXECUTABLE;
            let (server, client) = zx::Channel::create();
            fdio::open("/pkg", rights, server).expect("failed to open /pkg");
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/pkg"), ..Default::default() },
                rights,
            )
            .unwrap();
            let ns = Namespace::new(fs);
            let root = ns.root();
            let mut context = LookupContext::default();
            assert_eq!(
                root.lookup_child(&current_task, &mut context, "nib".into()).err(),
                Some(errno!(ENOENT))
            );
            let mut context = LookupContext::default();
            root.lookup_child(&current_task, &mut context, "lib".into()).unwrap();

            let mut context = LookupContext::default();
            let _test_file = root
                .lookup_child(&current_task, &mut context, "data/tests/hello_starnix".into())
                .unwrap()
                .open(&current_task, OpenFlags::RDONLY)
                .unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_blocking_io() {
        spawn_kernel_and_run(async |current_task| {
            let (client, server) = zx::Socket::create_stream();
            let pipe = create_fuchsia_pipe(&current_task, client, OpenFlags::RDWR).unwrap();
            assert!(pipe.node().is_fifo());

            let bytes = [0u8; 64];
            assert_eq!(bytes.len(), server.write(&bytes).unwrap());

            // Spawn a kthread to get the right lock context.
            let bytes_read = pipe.read(&current_task, &mut VecOutputBuffer::new(64)).unwrap();

            assert_eq!(bytes_read, bytes.len());
            assert_eq!(pipe.read(&current_task, &mut VecOutputBuffer::new(0)).unwrap(), 0);

            assert_eq!(
                pipe.write(&current_task, &mut VecInputBuffer::new(&bytes)).unwrap(),
                bytes.len()
            );
            let mut server_buf = [0u8; 64];
            assert_eq!(server.read(&mut server_buf).unwrap(), bytes.len());

            let reopened = pipe.name.open(&current_task, OpenFlags::RDONLY).unwrap();
            assert_eq!(bytes.len(), server.write(&bytes).unwrap());
            assert_eq!(
                reopened.read(&current_task, &mut VecOutputBuffer::new(64)).unwrap(),
                bytes.len()
            );

            std::mem::drop(server);
            assert_eq!(pipe.read(&current_task, &mut VecOutputBuffer::new(64)).unwrap(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_poll() {
        spawn_kernel_and_run(async |current_task| {
            let (client, server) = zx::Socket::create_stream();
            let pipe = create_fuchsia_pipe(&current_task, client, OpenFlags::RDWR)
                .expect("create_fuchsia_pipe");
            let server_zxio = Zxio::create(server.into_handle()).expect("Zxio::create");

            assert_eq!(
                pipe.query_events(&current_task),
                Ok(FdEvents::POLLOUT | FdEvents::POLLWRNORM)
            );

            let epoll_object = EpollFileObject::new_file(&current_task);
            let epoll_file = epoll_object.downcast_file::<EpollFileObject>().unwrap();
            let event = EpollEvent::new(FdEvents::POLLIN, 0);
            epoll_file.add(&current_task, &pipe, &epoll_object, event).expect("poll_file.add");

            let fds = epoll_file.wait(&current_task, 1, zx::MonotonicInstant::ZERO).expect("wait");
            assert!(fds.is_empty());

            assert_eq!(server_zxio.write(&[0]).expect("write"), 1);

            assert_eq!(
                pipe.query_events(&current_task),
                Ok(FdEvents::POLLOUT
                    | FdEvents::POLLWRNORM
                    | FdEvents::POLLIN
                    | FdEvents::POLLRDNORM)
            );
            let fds = epoll_file.wait(&current_task, 1, zx::MonotonicInstant::ZERO).expect("wait");
            assert_eq!(fds.len(), 1);

            assert_eq!(pipe.read(&current_task, &mut VecOutputBuffer::new(64)).expect("read"), 1);

            assert_eq!(
                pipe.query_events(&current_task),
                Ok(FdEvents::POLLOUT | FdEvents::POLLWRNORM)
            );
            let fds = epoll_file.wait(&current_task, 1, zx::MonotonicInstant::ZERO).expect("wait");
            assert!(fds.is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_directory() {
        spawn_kernel_and_run(async |current_task| {
            let (server, client) = zx::Channel::create();
            fdio::open("/pkg", fio::PERM_READABLE | fio::PERM_EXECUTABLE, server)
                .expect("failed to open /pkg");

            let fd = new_remote_file(&current_task, client.into(), OpenFlags::RDWR)
                .expect("new_remote_file");
            assert!(fd.node().is_dir());
            assert!(fd.to_handle(&current_task).expect("to_handle").is_some());
            fd.name.open(&current_task, OpenFlags::RDONLY).expect("reopen directory");

            let mut context = LookupContext::default();
            let child = fd
                .name
                .lookup_child(&current_task, &mut context, "meta/contents".into())
                .expect("lookup_child");
            child.open(&current_task, OpenFlags::RDONLY).expect("open child");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_file() {
        spawn_kernel_and_run(async |current_task| {
            let (server, client) = zx::Channel::create();
            fdio::open("/pkg/meta/contents", fio::PERM_READABLE, server)
                .expect("failed to open /pkg/meta/contents");

            let fd = new_remote_file(&current_task, client.into(), OpenFlags::RDONLY)
                .expect("new_remote_file");
            assert!(fd.node().is_reg());
            assert!(fd.to_handle(&current_task).expect("to_handle").is_some());
            fd.name.open(&current_task, OpenFlags::RDONLY).expect("reopen file");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_counter() {
        spawn_kernel_and_run(async |current_task| {
            let counter = zx::Counter::create();

            let fd = new_remote_file(&current_task, counter.into(), OpenFlags::RDONLY)
                .expect("new_remote_file");
            assert!(fd.node().is_private());
            assert!(fd.to_handle(&current_task).expect("to_handle").is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_new_remote_vmo() {
        spawn_kernel_and_run(async |current_task| {
            let vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create");
            let fd = new_remote_file(&current_task, vmo.into(), OpenFlags::RDWR)
                .expect("new_remote_file");
            assert!(fd.node().is_reg());
            assert!(fd.node().is_private());
            assert_eq!(fd.node().info().size, *PAGE_SIZE as usize);
            assert!(fd.to_handle(&current_task).expect("to_handle").is_some());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remote_vmo_dma_buf_ioctl_sync() {
        spawn_kernel_and_run(async |current_task| {
            let vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create");
            let fd = new_remote_file(&current_task, vmo.into(), OpenFlags::RDWR)
                .expect("new_remote_file");

            let call_sync = |file: &FileHandle, flags: u64| {
                let sync = linux_uapi::dma_buf_sync { flags };
                let arg_addr = map_object_anywhere(current_task, &sync);
                file.ioctl(current_task, linux_uapi::DMA_BUF_IOCTL_SYNC, arg_addr.into())
            };

            for valid_flags in [
                u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_READ),
                u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_WRITE),
                u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_RW),
                u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_READ),
                u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_WRITE),
                u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_RW),
            ] {
                assert_eq!(
                    call_sync(&fd, valid_flags),
                    Ok(SUCCESS),
                    "expected Ok(SUCCESS) for flags {valid_flags:#x}"
                );
            }

            for invalid_flags in [
                0,
                u64::from(linux_uapi::DMA_BUF_SYNC_END),
                u64::from(linux_uapi::DMA_BUF_SYNC_READ | (linux_uapi::DMA_BUF_SYNC_END << 1)),
                u64::MAX,
            ] {
                assert_eq!(
                    call_sync(&fd, invalid_flags),
                    error!(EINVAL),
                    "expected EINVAL for flags {invalid_flags:#x}"
                );
            }

            assert_eq!(
                fd.ioctl(current_task, linux_uapi::DMA_BUF_IOCTL_SYNC, 0u64.into()),
                error!(EFAULT)
            );
            assert_eq!(
                fd.ioctl(current_task, linux_uapi::DMA_BUF_IOCTL_SYNC + 1, 0u64.into()),
                error!(ENOTTY)
            );

            // A read-only VMO succeeds because `ZX_VMO_OP_CACHE_CLEAN` and
            // `ZX_VMO_OP_CACHE_CLEAN_INVALIDATE` only require `ZX_RIGHT_READ`.
            let ro_vmo = zx::Vmo::create(*PAGE_SIZE)
                .expect("Vmo::create")
                .replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::WRITE)
                .expect("replace_handle");
            let ro_fd = new_remote_file(&current_task, ro_vmo.into(), OpenFlags::RDONLY)
                .expect("new_remote_file read-only");
            assert_eq!(
                call_sync(
                    &ro_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_READ),
                ),
                Ok(SUCCESS)
            );
            assert_eq!(
                call_sync(
                    &ro_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_WRITE),
                ),
                Ok(SUCCESS)
            );

            // A VMO without `ZX_RIGHT_READ` fails cache maintenance with `EACCES`, while
            // read-only `DMA_BUF_SYNC_END` skips cache maintenance and returns `Ok(SUCCESS)`.
            let no_read_vmo = zx::Vmo::create(*PAGE_SIZE)
                .expect("Vmo::create")
                .replace_handle(zx::Rights::VMO_DEFAULT - zx::Rights::READ)
                .expect("replace_handle");
            let no_read_fd = new_remote_file(&current_task, no_read_vmo.into(), OpenFlags::RDWR)
                .expect("new_remote_file no-read");
            assert_eq!(
                call_sync(
                    &no_read_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_READ),
                ),
                error!(EACCES)
            );
            assert_eq!(
                call_sync(
                    &no_read_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_WRITE),
                ),
                error!(EACCES)
            );
            assert_eq!(
                call_sync(
                    &no_read_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_READ),
                ),
                Ok(SUCCESS)
            );

            // A zero-length VMO returns `Ok(SUCCESS)` early without issuing a cache op.
            let empty_vmo = zx::Vmo::create(0).expect("Vmo::create");
            let empty_fd = new_remote_file(&current_task, empty_vmo.into(), OpenFlags::RDWR)
                .expect("new_remote_file empty");
            assert_eq!(
                call_sync(
                    &empty_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_END | linux_uapi::DMA_BUF_SYNC_RW),
                ),
                Ok(SUCCESS)
            );

            // Non-VMO remote zxio handles reject DMA_BUF_IOCTL_SYNC with ENOTTY.
            let backing_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create");
            let zxio = Zxio::create(backing_vmo.into()).expect("Zxio::create");
            let non_vmo_fd = MemoryRegularFile::new_private_file_with_ops(
                current_task,
                Box::new(RemoteZxioFileObject::new(zxio, zx::ObjectType::DEBUGLOG)),
                0,
                OpenFlags::RDWR,
                "[fuchsia:debuglog]",
            );
            assert_eq!(
                call_sync(
                    &non_vmo_fd,
                    u64::from(linux_uapi::DMA_BUF_SYNC_START | linux_uapi::DMA_BUF_SYNC_RW),
                ),
                error!(ENOTTY)
            );
        })
        .await;
    }

    #[::fuchsia::test(threads = 2)]
    async fn test_symlink() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const LINK_PATH: &'static str = "symlink";
        const LINK_TARGET: &'static str = "私は「UTF8」です";
        // We expect the reported size of the symlink to be the length of the target, in bytes,
        // *without* a null terminator. Most Linux systems assume UTF-8 encoding.
        const LINK_SIZE: usize = 22;
        assert_eq!(LINK_SIZE, LINK_TARGET.len());

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let root = ns.root();
            let symlink_node = root
                .create_symlink(&current_task, LINK_PATH.into(), LINK_TARGET.into())
                .expect("symlink failed");
            assert_matches!(&*symlink_node.entry.node.info(), FsNodeInfo { size: LINK_SIZE, .. });

            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = root
                .lookup_child(&current_task, &mut context, "symlink".into())
                .expect("lookup_child failed");

            match child.readlink(&current_task).expect("readlink failed") {
                SymlinkTarget::Path(path) => assert_eq!(path, LINK_TARGET),
                SymlinkTarget::Node(_) => panic!("readlink returned SymlinkTarget::Node"),
            }
            // Ensure the size stat reports matches what is expected.
            let stat_result = child.entry.node.stat(&current_task).expect("stat failed");
            assert_eq!(stat_result.st_size as usize, LINK_SIZE);
        })
        .await;

        // Simulate a second run to ensure the symlink was persisted correctly.
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed after remount");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("new_fs failed after remount");
            let ns = Namespace::new(fs);
            let root = ns.root();
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = root
                .lookup_child(&current_task, &mut context, "symlink".into())
                .expect("lookup_child failed after remount");

            match child.readlink(&current_task).expect("readlink failed after remount") {
                SymlinkTarget::Path(path) => assert_eq!(path, LINK_TARGET),
                SymlinkTarget::Node(_) => {
                    panic!("readlink returned SymlinkTarget::Node after remount")
                }
            }
            // Ensure the size stat reports matches what is expected.
            let stat_result =
                child.entry.node.stat(&current_task).expect("stat failed after remount");
            assert_eq!(stat_result.st_size as usize, LINK_SIZE);
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_mode_uid_gid_and_dev_persists() {
        const FILE_MODE: FileMode = mode!(IFREG, 0o467);
        const DIR_MODE: FileMode = mode!(IFDIR, 0o647);
        const BLK_MODE: FileMode = mode!(IFBLK, 0o746);

        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        // Simulate a first run of starnix.
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let creds = Credentials::clone(&current_task.current_creds());
            current_task.set_creds(Credentials { euid: 1, fsuid: 1, egid: 2, fsgid: 2, ..creds });
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            ns.root()
                .create_node(&current_task, "file".into(), FILE_MODE, DeviceId::NONE)
                .expect("create_node failed");
            ns.root()
                .create_node(&current_task, "dir".into(), DIR_MODE, DeviceId::NONE)
                .expect("create_node failed");
            ns.root()
                .create_node(&current_task, "dev".into(), BLK_MODE, DeviceId::RANDOM)
                .expect("create_node failed");
        })
        .await;

        // Simulate a second run.
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;

        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");
            assert_matches!(
                &*child.entry.node.info(),
                FsNodeInfo { mode: FILE_MODE, uid: 1, gid: 2, rdev: DeviceId::NONE, .. }
            );
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "dir".into())
                .expect("lookup_child failed");
            assert_matches!(
                &*child.entry.node.info(),
                FsNodeInfo { mode: DIR_MODE, uid: 1, gid: 2, rdev: DeviceId::NONE, .. }
            );
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("lookup_child failed");
            assert_matches!(
                &*child.entry.node.info(),
                FsNodeInfo { mode: BLK_MODE, uid: 1, gid: 2, rdev: DeviceId::RANDOM, .. }
            );
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_dot_dot_inode_numbers() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFDIR.bits() | 0o777);

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let sub_dir1 = ns
                .root()
                .create_node(&current_task, "dir".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");
            let sub_dir2 = sub_dir1
                .create_node(&current_task, "dir".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");

            let dir_handle = ns
                .root()
                .entry
                .open_anonymous(&current_task, OpenFlags::RDONLY)
                .expect("open failed");

            #[derive(Default)]
            struct Sink {
                offset: off_t,
                dot_inode_num: u64,
                dot_dot_inode_num: u64,
            }
            impl DirentSink for Sink {
                fn add(
                    &mut self,
                    inode_num: ino_t,
                    offset: off_t,
                    entry_type: DirectoryEntryType,
                    name: &FsStr,
                ) -> Result<(), Errno> {
                    if name == "." {
                        self.dot_inode_num = inode_num;
                        assert_eq!(entry_type, DirectoryEntryType::DIR);
                    } else if name == ".." {
                        self.dot_dot_inode_num = inode_num;
                        assert_eq!(entry_type, DirectoryEntryType::DIR);
                    }
                    self.offset = offset;
                    Ok(())
                }
                fn offset(&self) -> off_t {
                    self.offset
                }
            }
            let mut sink = Sink::default();
            dir_handle.readdir(&current_task, &mut sink).expect("readdir failed");

            // inode_num for . and .. for the root should be the same as root.
            assert_eq!(sink.dot_inode_num, ns.root().entry.node.ino);
            assert_eq!(sink.dot_dot_inode_num, ns.root().entry.node.ino);

            let dir_handle = sub_dir1
                .entry
                .open_anonymous(&current_task, OpenFlags::RDONLY)
                .expect("open failed");
            let mut sink = Sink::default();
            dir_handle.readdir(&current_task, &mut sink).expect("readdir failed");

            // inode_num for . should be sub_dir1, and .. should be root.
            assert_eq!(sink.dot_inode_num, sub_dir1.entry.node.ino);
            assert_eq!(sink.dot_dot_inode_num, ns.root().entry.node.ino);

            let dir_handle = sub_dir2
                .entry
                .open_anonymous(&current_task, OpenFlags::RDONLY)
                .expect("open failed");
            let mut sink = Sink::default();
            dir_handle.readdir(&current_task, &mut sink).expect("readdir failed");

            // inode_num for . should be sub_dir2, and .. should be sub_dir1.
            assert_eq!(sink.dot_inode_num, sub_dir2.entry.node.ino);
            assert_eq!(sink.dot_dot_inode_num, sub_dir1.entry.node.ino);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_remote_special_node() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const FIFO_MODE: FileMode = FileMode::from_bits(FileMode::IFIFO.bits() | 0o777);
        const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits());

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            // Create RemoteSpecialNode (e.g. FIFO)
            root.create_node(&current_task, "fifo".into(), FIFO_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let fifo_node = root
                .lookup_child(&current_task, &mut context, "fifo".into())
                .expect("lookup_child failed");

            // Test that we get expected behaviour for RemoteSpecialNode operation, e.g.
            // test that truncate should return EINVAL
            match fifo_node.truncate(&current_task, 0) {
                Ok(_) => {
                    panic!("truncate passed for special node")
                }
                Err(errno) if errno == EINVAL => {}
                Err(e) => {
                    panic!("truncate failed with error {:?}", e)
                }
            };

            // Verify `chmod` and `chown` refresh `time_status_change` from Fxfs via
            // `RemoteSpecialNode::fetch_and_refresh_info`.
            let ctime_before = fifo_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_status_change;
            fifo_node
                .entry
                .node
                .chmod(&current_task, &fifo_node.mount, mode!(IFIFO, 0o640))
                .expect("chmod failed");
            let ctime_after_chmod = fifo_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_status_change;
            assert!(ctime_after_chmod > ctime_before);

            fifo_node
                .entry
                .node
                .chown(&current_task, &fifo_node.mount, Some(100), Some(200))
                .expect("chown failed");
            let ctime_after_chown = fifo_node
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_status_change;
            assert!(ctime_after_chown > ctime_after_chmod);

            // Create regular RemoteNode
            root.create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let reg_node = root
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");

            // We should be able to perform truncate on regular files
            reg_node.truncate(&current_task, 0).expect("truncate failed");
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_hard_link() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let node = ns
                .root()
                .create_node(&current_task, "file1".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create_node failed");
            ns.root()
                .entry
                .node
                .link(&current_task, &ns.root().mount, "file2".into(), &node.entry.node)
                .expect("link failed");
        })
        .await;

        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;

        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child1 = ns
                .root()
                .lookup_child(&current_task, &mut context, "file1".into())
                .expect("lookup_child failed");
            let child2 = ns
                .root()
                .lookup_child(&current_task, &mut context, "file2".into())
                .expect("lookup_child failed");
            assert!(Arc::ptr_eq(&child1.entry.node, &child2.entry.node));
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_lookup_on_fsverity_enabled_file() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o467);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let file = ns
                .root()
                .create_node(&current_task, "file".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");
            // Enable verity on the file.
            let desc = fsverity_descriptor {
                version: 1,
                hash_algorithm: 1,
                salt_size: 32,
                log_blocksize: 12,
                ..Default::default()
            };
            file.entry.node.enable_fsverity(current_task, &desc).expect("enable fsverity failed");
        })
        .await;

        // Tear down the kernel and open the file again. The file should no longer be cached.
        // Test that lookup works as expected for an fsverity-enabled file.
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let _child = ns
                .root()
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_update_attributes_persists() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o467);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let file = ns
                .root()
                .create_node(&current_task, "file".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");
            // Change the mode, this change should persist
            file.entry
                .node
                .chmod(&current_task, &file.mount, MODE | FileMode::ALLOW_ALL)
                .expect("chmod failed");
        })
        .await;

        // Tear down the kernel and open the file again. Check that changes persisted.
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");
            assert_eq!(child.entry.node.info().mode, MODE | FileMode::ALLOW_ALL);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_statfs() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");

            let statfs = fs.statfs(&current_task).expect("statfs failed");
            assert!(statfs.f_type != 0);
            assert!(statfs.f_bsize > 0);
            assert!(statfs.f_blocks > 0);
            assert!(statfs.f_bfree > 0 && statfs.f_bfree <= statfs.f_blocks);
            assert!(statfs.f_files > 0);
            assert!(statfs.f_ffree > 0 && statfs.f_ffree <= statfs.f_files);
            assert!(statfs.f_fsid.val[0] != 0 || statfs.f_fsid.val[1] != 0);
            assert!(statfs.f_namelen > 0);
            assert!(statfs.f_frsize > 0);
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_allocate() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits());
            root.create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let reg_node = root
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");

            let file = reg_node.open(&current_task, OpenFlags::RDWR).expect("open failed");
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 20)
                .expect("fallocate failed");
            assert_eq!(file.node().get_size(&current_task), Ok(20));

            // Ranges within the current size and `keep_size` must not change `FsNodeInfo::size`.
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 10)
                .expect("fallocate within size failed");
            assert_eq!(file.node().get_size(&current_task), Ok(20));
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: true }, 0, 40)
                .expect("fallocate keep_size failed");
            assert_eq!(file.node().get_size(&current_task), Ok(20));
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Zero { keep_size: false }, 0, 20),
                error!(EOPNOTSUPP)
            );
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_allocate_overflow() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits());
            root.create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let reg_node = root
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");

            let file = reg_node.open(&current_task, OpenFlags::RDWR).expect("open failed");
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 1, u64::MAX)
                .expect_err("fallocate unexpectedly passed");
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_allocate_rlimit_fsize() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits());
            root.create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let reg_node = root
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");

            let file = reg_node.open(&current_task, OpenFlags::RDWR).expect("open failed");
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 4096)
                .expect("fallocate before setting the limit");
            current_task.thread_group().limits.lock().set(
                starnix_uapi::resource_limits::Resource::FSIZE,
                starnix_uapi::rlimit { rlim_cur: 1024, rlim_max: 1024 },
            );
            let take_sigxfsz = || {
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == starnix_uapi::signals::SIGXFSZ)
                    .is_some()
            };

            // Ranges within the current size and unsupported modes do not trigger `SIGXFSZ`.
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 2048),
                Ok(())
            );
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Zero { keep_size: false }, 4096, 4096),
                error!(EOPNOTSUPP)
            );
            assert!(!take_sigxfsz());

            // Growing past `RLIMIT_FSIZE` raises `SIGXFSZ` and fails with `EFBIG`, whereas
            // `keep_size: true` is exempt.
            assert_eq!(
                file.fallocate(
                    &current_task,
                    FallocMode::Allocate { keep_size: false },
                    4096,
                    4096,
                ),
                error!(EFBIG)
            );
            assert!(take_sigxfsz());
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Allocate { keep_size: true }, 4096, 4096),
                Ok(())
            );
            assert!(!take_sigxfsz());
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_allocate_privilege_clearing_and_validation_order() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            let mut creds = Credentials::clone(&current_task.current_creds());
            creds.cap_effective.remove(CAP_FSETID);
            current_task.set_creds(creds);
            assert!(!crate::security::is_task_capable_noaudit(&current_task, CAP_FSETID));

            let (permitted_low, permitted_high) = CAP_NET_RAW.as_abi_v3();
            let cap_bytes: Vec<u8> =
                [VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE, permitted_low, 0, permitted_high, 0]
                    .into_iter()
                    .flat_map(u32::to_le_bytes)
                    .collect();

            let reg_node = root
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o6777), DeviceId::NONE)
                .expect("create_node failed");
            let file = reg_node.open(&current_task, OpenFlags::RDWR).expect("open failed");

            let reset_privileges = || {
                reg_node
                    .entry
                    .node
                    .chmod(&current_task, &reg_node.mount, mode!(IFREG, 0o6777))
                    .expect("chmod failed");
                reg_node
                    .entry
                    .node
                    .set_xattr(
                        &current_task,
                        &reg_node.mount,
                        XATTR_NAME_CAPS.to_bytes().into(),
                        &cap_bytes,
                        XattrOp::Set,
                    )
                    .expect("set security.capability failed");
            };
            let assert_privileges_intact = || {
                assert!(
                    reg_node.entry.node.info().mode.contains(FileMode::ISUID | FileMode::ISGID)
                );
                assert!(!reg_node.entry.node.has_no_privileges());
                assert!(
                    reg_node
                        .entry
                        .node
                        .get_xattr(
                            &current_task,
                            &reg_node.mount,
                            XATTR_NAME_CAPS.to_bytes().into(),
                            usize::MAX,
                        )
                        .is_ok()
                );
            };
            let assert_privileges_cleared = || {
                assert!(!reg_node.entry.node.info().has_suid_or_sgid_bits());
                assert!(reg_node.entry.node.has_no_privileges());
                assert_eq!(
                    reg_node.entry.node.get_xattr(
                        &current_task,
                        &reg_node.mount,
                        XATTR_NAME_CAPS.to_bytes().into(),
                        usize::MAX,
                    ),
                    Err(errno!(ENODATA))
                );
            };

            reset_privileges();
            assert_privileges_intact();

            // Unsupported modes must fail with `EOPNOTSUPP` without clearing privileges.
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Zero { keep_size: false }, 0, 16),
                error!(EOPNOTSUPP)
            );
            assert_privileges_intact();

            // `RLIMIT_FSIZE` rejection must fail with `EFBIG` without clearing privileges.
            let old_rlimit = current_task
                .thread_group()
                .limits
                .lock()
                .get(starnix_uapi::resource_limits::Resource::FSIZE);
            current_task.thread_group().limits.lock().set(
                starnix_uapi::resource_limits::Resource::FSIZE,
                starnix_uapi::rlimit { rlim_cur: 8, rlim_max: 8 },
            );
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 16),
                error!(EFBIG)
            );
            assert!(
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == starnix_uapi::signals::SIGXFSZ)
                    .is_some()
            );
            current_task
                .thread_group()
                .limits
                .lock()
                .set(starnix_uapi::resource_limits::Resource::FSIZE, old_rlimit);
            assert_privileges_intact();

            // Locked encrypted files must fail with `ENOKEY` for both `Allocate` and `PunchHole`
            // without clearing privileges.
            reg_node.entry.node.update_info(|info| {
                info.encryption_policy = Some(crate::vfs::FscryptNodePolicy {
                    key_identifier: [1u8; 16],
                    ..Default::default()
                });
            });
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 16),
                error!(ENOKEY)
            );
            assert_privileges_intact();
            assert_eq!(file.fallocate(&current_task, FallocMode::PunchHole, 0, 16), error!(ENOKEY));
            assert_privileges_intact();
            reg_node.entry.node.update_info(|info| {
                info.encryption_policy = None;
            });

            // Valid `Allocate` and `PunchHole` calls clear both `S_ISUID`/`S_ISGID` and
            // `security.capability`.
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 16)
                .expect("allocate failed");
            assert_eq!(file.node().get_size(&current_task), Ok(16));
            assert_privileges_cleared();

            reset_privileges();
            assert_privileges_intact();
            file.fallocate(&current_task, FallocMode::PunchHole, 0, 16).expect("punch hole failed");
            assert_privileges_cleared();
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_time_modify_persists() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o467);

        let last_modified = spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns: Arc<Namespace> = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let child = ns
                .root()
                .create_node(&current_task, "file".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");
            // Write to file (this should update mtime (time_modify))
            let file = child.open(&current_task, OpenFlags::RDWR).expect("open failed");
            // Call `fetch_and_refresh_info(..)` to refresh `time_modify` with the time managed by the
            // underlying filesystem
            let time_before_write = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_modify;
            let write_bytes: [u8; 5] = [1, 2, 3, 4, 5];
            let written = file
                .write(&current_task, &mut VecInputBuffer::new(&write_bytes))
                .expect("write failed");
            assert_eq!(written, write_bytes.len());
            let last_modified = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_modify;
            assert!(last_modified > time_before_write);
            last_modified
        })
        .await;

        // Tear down the kernel and open the file again. Check that modification time is when we
        // last modified the contents of the file
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");
        let refreshed_modified_time = spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");
            let last_modified = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .time_modify;
            last_modified
        })
        .await;
        assert_eq!(last_modified, refreshed_modified_time);

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_update_atime_mtime() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o467);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns: Arc<Namespace> = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let child = ns
                .root()
                .create_node(&current_task, "file".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");

            let info_original = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .clone();

            child
                .entry
                .node
                .update_atime_mtime(
                    &current_task,
                    &child.mount,
                    TimeUpdateType::Time(UtcInstant::from_nanos(30)),
                    TimeUpdateType::Omit,
                )
                .expect("update_atime_mtime failed");
            let info_after_update = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .clone();
            assert_eq!(info_after_update.time_modify, info_original.time_modify);
            assert_eq!(info_after_update.time_access, UtcInstant::from_nanos(30));

            child
                .entry
                .node
                .update_atime_mtime(
                    &current_task,
                    &child.mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(UtcInstant::from_nanos(50)),
                )
                .expect("update_atime_mtime failed");
            let info_after_update2 = child
                .entry
                .node
                .fetch_and_refresh_info(&current_task)
                .expect("fetch_and_refresh_info failed")
                .clone();
            assert_eq!(info_after_update2.time_modify, UtcInstant::from_nanos(50));
            assert_eq!(info_after_update2.time_access, UtcInstant::from_nanos(30));
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_write_updates_mtime_ctime() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o467);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns: Arc<Namespace> = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let child = ns
                .root()
                .create_node(&current_task, "file".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");
            let file = child.open(&current_task, OpenFlags::RDWR).expect("open failed");
            // Call `fetch_and_refresh_info(..)` to refresh ctime and mtime with the time managed by the
            // underlying filesystem
            let (ctime_before_write, mtime_before_write) = {
                let info = child
                    .entry
                    .node
                    .fetch_and_refresh_info(&current_task)
                    .expect("fetch_and_refresh_info failed");
                (info.time_status_change, info.time_modify)
            };

            // Writing to a file should update ctime and mtime
            let write_bytes: [u8; 5] = [1, 2, 3, 4, 5];
            let written = file
                .write(&current_task, &mut VecInputBuffer::new(&write_bytes))
                .expect("write failed");
            assert_eq!(written, write_bytes.len());

            // As Fxfs, the underlying filesystem in this test, can manage file timestamps,
            // we should not see an update in mtime and ctime without first refreshing the node with
            // the metadata from Fxfs.
            let (ctime_after_write_no_refresh, mtime_after_write_no_refresh) = {
                let info = child.entry.node.info();
                (info.time_status_change, info.time_modify)
            };
            assert_eq!(ctime_after_write_no_refresh, ctime_before_write);
            assert_eq!(mtime_after_write_no_refresh, mtime_before_write);

            // Refresh information, we should see `info` with mtime and ctime from the remote
            // filesystem (assume this is true if the new timestamp values are greater than the ones
            // without the refresh).
            let (ctime_after_write_refresh, mtime_after_write_refresh) = {
                let info = child
                    .entry
                    .node
                    .fetch_and_refresh_info(&current_task)
                    .expect("fetch_and_refresh_info failed");
                (info.time_status_change, info.time_modify)
            };
            assert_eq!(ctime_after_write_refresh, mtime_after_write_refresh);
            assert!(ctime_after_write_refresh > ctime_after_write_no_refresh);
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_casefold_persists() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions {
                    source: FlyByteStr::new(b"/"),
                    params: MountParams::parse(b"casefold".into()).expect("parse params"),
                    ..Default::default()
                },
                rights,
            )
            .expect("new_fs failed");
            let ns: Arc<Namespace> = Namespace::new(fs);
            ns.root().entry.set_casefold(&current_task, true).expect("enable casefold on root");
            let child = ns
                .root()
                .create_node(
                    &current_task,
                    "dir".into(),
                    FileMode::ALLOW_ALL.with_type(FileMode::IFDIR),
                    DeviceId::NONE,
                )
                .expect("create_node failed");
            assert!(child.entry.node.info().casefold);
        })
        .await;

        // Tear down the kernel and open the dir again. Check that casefold is preserved on both
        // the remounted root directory (`RemoteFs::new_with_io`) and the child directory.
        let fixture = TestFixture::open(
            fixture.close().await,
            TestFixtureOptions { format: false, ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions {
                    source: FlyByteStr::new(b"/"),
                    params: MountParams::parse(b"casefold".into()).expect("parse params"),
                    ..Default::default()
                },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            assert!(ns.root().entry.node.info().casefold);
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let child = ns
                .root()
                .lookup_child(&current_task, &mut context, "DIR".into())
                .expect("casefolded lookup_child on remounted root");
            for dir in [ns.root(), child] {
                let _file = dir
                    .create_node(&current_task, "file.txt".into(), FileMode::IFREG, DeviceId::NONE)
                    .expect("create file.txt");
                dir.unlink(
                    &current_task,
                    "FILE.TXT".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink FILE.TXT");
                assert_eq!(
                    dir.lookup_child(&current_task, &mut context, "file.txt".into()).map(|_| ()),
                    error!(ENOENT)
                );
            }
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_pending_access_time() {
        const TEST_FILE: &str = "test_file";

        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");
        let (server, client2) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel.clone();

            let atime3 = {
                let fs = RemoteFs::new_fs(
                    &kernel,
                    client,
                    FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                    fio::PERM_READABLE | fio::PERM_WRITABLE,
                )
                .expect("new_fs failed");

                let ns = Namespace::new_with_flags(fs, MountpointFlags::RELATIME);
                let child = ns
                    .root()
                    .create_node(
                        &current_task,
                        TEST_FILE.into(),
                        FileMode::ALLOW_ALL.with_type(FileMode::IFREG),
                        DeviceId::NONE,
                    )
                    .expect("create_node failed");

                let atime1 = child.entry.node.info().time_access;

                std::thread::sleep(std::time::Duration::from_micros(1));

                let file_handle = child.open(&current_task, OpenFlags::RDWR).expect("open failed");

                file_handle
                    .read(&current_task, &mut VecOutputBuffer::new(10))
                    .expect("read failed");

                // Expect atime to have changed.
                let atime2 = child.entry.node.info().time_access;
                assert!(atime2 > atime1);

                std::thread::sleep(std::time::Duration::from_micros(1));

                file_handle
                    .read(&current_task, &mut VecOutputBuffer::new(10))
                    .expect("read failed");

                // And again.
                let atime3 = child.entry.node.info().time_access;
                assert!(atime3 > atime2);

                atime3
            };

            kernel.delayed_releaser.apply(current_task);

            // After dropping the filesystem, the atime should have been persistently updated.
            let fs = RemoteFs::new_fs(
                &kernel,
                client2,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("new_fs failed");

            let ns = Namespace::new_with_flags(fs, MountpointFlags::RELATIME);
            let child = ns
                .root()
                .lookup_child(
                    &current_task,
                    &mut LookupContext::new(Default::default()),
                    TEST_FILE.into(),
                )
                .expect("lookup_child failed");

            let atime4 = child.entry.node.info().time_access;

            assert!(atime4 >= atime3);
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_read_chunking() {
        use futures::StreamExt;
        let (client, mut stream) = create_request_stream::<fio::FileMarker>();
        let content = vec![0xAB; (fio::MAX_TRANSFER_SIZE + 100) as usize];
        let content_clone = content.clone();

        let _server_task = fasync::Task::spawn(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::FileRequest::ReadAt { count, offset, responder } => {
                        let start = offset as usize;
                        let end = std::cmp::min(start + count as usize, content_clone.len());
                        let data = if start < content_clone.len() {
                            &content_clone[start..end]
                        } else {
                            &[]
                        };
                        responder.send(Ok(data)).unwrap();
                    }
                    _ => panic!("Unexpected request: {:?}", request),
                }
            }
        });

        fasync::unblock(move || {
            let io = RemoteIo::new(client.into_channel().into());
            let mut buffer = VecOutputBuffer::new(content.len());
            assert_eq!(
                io.read_to_output_buffer(0, &mut buffer).expect("read_at failed"),
                content.len()
            );
            assert_eq!(buffer.data(), content.as_slice());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_write_chunking() {
        let (client, mut stream) = create_request_stream::<fio::FileMarker>();
        let content = vec![0xCD; (fio::MAX_TRANSFER_SIZE + 100) as usize];
        let content2 = content.clone();

        let server_task = fasync::Task::spawn(async move {
            let mut written = vec![0; content2.len()];
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::FileRequest::WriteAt { offset, data, responder, .. } => {
                        let offset = offset as usize;
                        written[offset..offset + data.len()].copy_from_slice(&data);
                        responder.send(Ok(data.len() as u64)).unwrap();
                    }
                    _ => panic!("Unexpected request: {:?}", request),
                }
            }
            assert_eq!(written, content2);
        });

        fasync::unblock(move || {
            let io = RemoteIo::new(client.into_channel().into());
            let mut buffer = VecInputBuffer::new(&content);
            assert_eq!(
                io.write_from_input_buffer(0, &mut buffer).expect("write_at failed"),
                content.len()
            );
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_cached_attribute_refresh_behavior() {
        let (client, mut stream) = create_request_stream::<fio::FileMarker>();
        let barrier = Arc::new(Barrier::new(2));
        let barrier_clone = barrier.clone();
        let get_attrs_count = Arc::new(AtomicU32::new(0));
        let get_attrs_count_clone = get_attrs_count.clone();

        let server_task = fasync::Task::spawn(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::FileRequest::GetAttributes { query: _, responder } => {
                        get_attrs_count_clone.fetch_add(1, Ordering::SeqCst);
                        let mutable_attrs = fio::MutableNodeAttributes { ..Default::default() };
                        let immutable_attrs = fio::ImmutableNodeAttributes {
                            id: Some(1),
                            link_count: Some(1),
                            ..Default::default()
                        };
                        responder.send(Ok((&mutable_attrs, &immutable_attrs))).unwrap();
                    }
                    fio::FileRequest::Resize { length: _, responder } => {
                        let barrier_clone = barrier_clone.clone();
                        fasync::Task::spawn(async move {
                            barrier_clone.async_wait().await;
                            barrier_clone.async_wait().await;
                            responder.send(Ok(())).unwrap();
                        })
                        .detach();
                    }
                    fio::FileRequest::Close { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    _ => panic!("Unexpected request: {:?}", request),
                }
            }
        });

        fasync::unblock(move || {
            let io = RemoteIo::new(client.into_channel().into());
            let node = BaseNode::new(io, InitialInfoState::InSync, None, true);
            let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

            // 1. Initial fetch. Should return cached info immediately.
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 0);
            {
                let _info = node
                    .fetch_and_refresh_info(
                        || unreachable!("cached hit should not check mount writability"),
                        &info,
                        StatxFlags::empty(),
                    )
                    .expect("fetch failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 0);

            // 2. Spawn a thread to perform a dirty operation.
            std::thread::scope(|s| {
                s.spawn(|| {
                    will_dirty(&[&node], || node.io.truncate(0)).expect("truncate failed");
                });

                // Wait for the operation to start.
                barrier.wait();

                // Now the node is dirty. Fetching attributes should trigger a request.
                {
                    let _info = node
                        .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                        .expect("fetch failed");
                }
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 1);

                // A second fetch should trigger another request.
                {
                    let _info = node
                        .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                        .expect("fetch failed");
                }
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 2);

                // Let the operation finish.
                barrier.wait();
            });

            // 3. Operation finished. The next fetch should trigger a request.
            {
                let _info = node
                    .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                    .expect("fetch failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 3);

            // 4. Subsequent fetch should return cached info.
            {
                let _info = node
                    .fetch_and_refresh_info(
                        || unreachable!("cached hit should not check mount writability"),
                        &info,
                        StatxFlags::empty(),
                    )
                    .expect("fetch failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 3);
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_attribute_refresh_during_concurrent_dirty_operation() {
        let (client, mut stream) = create_request_stream::<fio::FileMarker>();
        let get_attrs_started = Arc::new(Barrier::new(2));
        let get_attrs_started_clone = get_attrs_started.clone();
        let finish_get_attrs = Arc::new(Barrier::new(2));
        let finish_get_attrs_clone = finish_get_attrs.clone();

        let resize_started = Arc::new(Barrier::new(2));
        let resize_started_clone = resize_started.clone();
        let finish_resize = Arc::new(Barrier::new(2));
        let finish_resize_clone = finish_resize.clone();

        let get_attrs_count = Arc::new(AtomicU32::new(0));
        let get_attrs_count_clone = get_attrs_count.clone();

        let server_task = fasync::Task::spawn(async move {
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::FileRequest::GetAttributes { query: _, responder } => {
                        let count = get_attrs_count_clone.fetch_add(1, Ordering::SeqCst);
                        let finish_get_attrs_clone = finish_get_attrs_clone.clone();
                        let get_attrs_started_clone = get_attrs_started_clone.clone();

                        fasync::Task::spawn(async move {
                            if count == 0 {
                                fasync::unblock(move || {
                                    get_attrs_started_clone.wait();
                                    finish_get_attrs_clone.wait();
                                })
                                .await;
                            }
                            let mutable_attrs = fio::MutableNodeAttributes { ..Default::default() };
                            let immutable_attrs = fio::ImmutableNodeAttributes {
                                id: Some(1),
                                link_count: Some(1),
                                ..Default::default()
                            };
                            responder.send(Ok((&mutable_attrs, &immutable_attrs))).unwrap();
                        })
                        .detach();
                    }
                    fio::FileRequest::Resize { length: _, responder } => {
                        let resize_started_clone = resize_started_clone.clone();
                        let finish_resize_clone = finish_resize_clone.clone();
                        fasync::Task::spawn(async move {
                            fasync::unblock(move || {
                                resize_started_clone.wait();
                                finish_resize_clone.wait();
                            })
                            .await;
                            responder.send(Ok(())).unwrap();
                        })
                        .detach();
                    }
                    fio::FileRequest::Close { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    _ => panic!("Unexpected request: {:?}", request),
                }
            }
        });

        fasync::unblock(move || {
            let io = RemoteIo::new(client.into_channel().into());
            let node = BaseNode::new(io, InitialInfoState::Dirty, None, true);
            let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

            std::thread::scope(|s| {
                // 1. Start Refresh Thread
                let refresh_thread = s.spawn(|| {
                    let _info = node
                        .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                        .expect("fetch failed");
                });

                get_attrs_started.wait();

                // 2. Start Dirty Thread
                let dirty_thread = s.spawn(|| {
                    will_dirty(&[&node], || node.io.truncate(0)).expect("truncate failed");
                });

                resize_started.wait();

                // 3. Allow GetAttributes to finish
                finish_get_attrs.wait();
                refresh_thread.join().unwrap();
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 1);

                // 4. Refresh #2 (Should fetch because dirty op is in flight)
                {
                    let _info = node
                        .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                        .expect("fetch failed");
                }
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 2);

                // 5. Allow Dirty Op to finish
                finish_resize.wait();
                dirty_thread.join().unwrap();

                // 6. Refresh #3 (Should fetch because dirty op finished, but state was 0)
                {
                    let _info = node
                        .fetch_and_refresh_info(|| true, &info, StatxFlags::empty())
                        .expect("fetch failed");
                }
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 3);

                // 7. Refresh #4 (Should be cached)
                {
                    let _info = node
                        .fetch_and_refresh_info(
                            || unreachable!("cached hit should not check mount writability"),
                            &info,
                            StatxFlags::empty(),
                        )
                        .expect("fetch failed");
                }
                assert_eq!(get_attrs_count.load(Ordering::SeqCst), 3);
            });
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_update_attributes_invalidates_cache() {
        let (client, mut stream) = create_request_stream::<fio::DirectoryMarker>();
        let get_attrs_count = Arc::new(AtomicU32::new(0));
        let get_attrs_count_clone = get_attrs_count.clone();
        let update_attrs_payloads = Arc::new(starnix_sync::Mutex::new(Vec::new()));
        let update_attrs_payloads_clone = update_attrs_payloads.clone();
        const DIR_MODE: FileMode = mode!(IFDIR, 0o755);

        let server_task = fasync::Task::spawn(async move {
            let mut sub_tasks = Vec::new();
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::DirectoryRequest::Open { path, object, flags, .. } => {
                        assert_eq!(path, ".", "Unexpected open() for non-self");
                        let get_attrs_count = get_attrs_count_clone.clone();
                        let update_attrs_payloads = update_attrs_payloads_clone.clone();
                        sub_tasks.push(fasync::Task::spawn(async move {
                            let (mut stream, control_handle) =
                                ServerEnd::<fio::DirectoryMarker>::new(object)
                                    .into_stream_and_control_handle();
                            assert!(flags.contains(fio::Flags::FLAG_SEND_REPRESENTATION));

                            // The Representation provides the initial attributes to cache.
                            let mutable_attributes = fio::MutableNodeAttributes {
                                mode: Some(DIR_MODE.bits()),
                                uid: Some(0),
                                gid: Some(0),
                                ..Default::default()
                            };
                            let immutable_attributes = fio::ImmutableNodeAttributes {
                                id: Some(1),
                                link_count: Some(1),
                                change_time: Some(1000),
                                ..Default::default()
                            };
                            let info = fio::DirectoryInfo {
                                attributes: Some(fio::NodeAttributes2 {
                                    mutable_attributes,
                                    immutable_attributes,
                                }),
                                ..Default::default()
                            };
                            let _ = control_handle
                                .send_on_representation(fio::Representation::Directory(info));

                            while let Some(Ok(request)) = stream.next().await {
                                match request {
                                    fio::DirectoryRequest::GetAttributes {
                                        query: _,
                                        responder,
                                    } => {
                                        let count =
                                            get_attrs_count.fetch_add(1, Ordering::SeqCst) + 1;
                                        let mutable_attrs = fio::MutableNodeAttributes {
                                            mode: Some(DIR_MODE.bits()),
                                            uid: Some(0),
                                            gid: Some(0),
                                            ..Default::default()
                                        };
                                        let immutable_attrs = fio::ImmutableNodeAttributes {
                                            id: Some(1),
                                            link_count: Some(1),
                                            change_time: Some(1000 + u64::from(count) * 1000),
                                            ..Default::default()
                                        };
                                        responder
                                            .send(Ok((&mutable_attrs, &immutable_attrs)))
                                            .unwrap();
                                    }
                                    fio::DirectoryRequest::UpdateAttributes {
                                        payload,
                                        responder,
                                    } => {
                                        update_attrs_payloads.lock().push(payload);
                                        responder.send(Ok(())).unwrap();
                                    }
                                    fio::DirectoryRequest::Close { responder } => {
                                        responder.send(Ok(())).unwrap();
                                    }
                                    _ => {
                                        panic!("Unexpected request: {:?}", request)
                                    }
                                }
                            }
                        }));
                    }
                    fio::DirectoryRequest::Close { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    fio::DirectoryRequest::QueryFilesystem { responder } => {
                        responder.send(0i32, None).unwrap();
                    }
                    _ => panic!("Unexpected request: {:?}", request),
                }
            }

            for sub_task in sub_tasks {
                let _ = sub_task.await;
            }
        });

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");
            let ns = Namespace::new(fs);
            let root = ns.root();

            // 1. Initial fetch. Should use cached information from OnRepresentation.
            {
                let _info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 0);

            // 2. Update attributes. This should dirty the node.
            root.entry
                .node
                .update_attributes(current_task, FsNodeAttrFlags::empty(), |attrs| {
                    attrs.time_modify += UtcDuration::from_seconds(1);
                    Ok(())
                })
                .expect("update_attributes failed");
            {
                let payloads = update_attrs_payloads.lock();
                assert_eq!(payloads.len(), 1);
                assert!(payloads[0].modification_time.is_some());
            }

            // 3a. `AT_STATX_DONT_SYNC` returns cached info without refreshing while dirty.
            {
                let _info = root
                    .entry
                    .node
                    .fetch_and_refresh_info_with_flags(current_task, StatxFlags::AT_STATX_DONT_SYNC)
                    .expect("fetch with AT_STATX_DONT_SYNC failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 0);

            // 3b. Regular fetch should trigger a request.
            let ctime_after_first_refresh = {
                let info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
                info.time_status_change
            };
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 1);

            // 4. Subsequent fetch should use cached information.
            {
                let _info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 1);

            // 5. `TIME_CHANGE`-only `chown(None, None)` skips `UpdateAttributes`, bumps cached
            // `time_status_change` by `+1ns` for monotonicity, and keeps the attribute cache clean.
            root.entry.node.chown(current_task, &root.mount, None, None).expect("chown failed");
            assert_eq!(update_attrs_payloads.lock().len(), 1);
            {
                let info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
                assert_eq!(
                    info.time_status_change,
                    UtcInstant::from_nanos(ctime_after_first_refresh.into_nanos() + 1)
                );
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 1);

            // 6. Same-UID/GID `chown` still issues `UpdateAttributes` and invalidates the cache.
            root.entry
                .node
                .chown(current_task, &root.mount, Some(0), Some(0))
                .expect("same-owner chown failed");
            assert_eq!(
                update_attrs_payloads.lock().as_slice()[1..],
                [fio::MutableNodeAttributes { uid: Some(0), gid: Some(0), ..Default::default() }]
            );
            let ctime_after_chown = {
                let info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
                assert!(info.time_status_change > ctime_after_first_refresh);
                info.time_status_change
            };
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 2);

            // 7. Same-mode `chmod` still issues `UpdateAttributes` and invalidates the cache.
            root.entry
                .node
                .chmod(current_task, &root.mount, DIR_MODE)
                .expect("same-mode chmod failed");
            assert_eq!(
                update_attrs_payloads.lock().as_slice()[2..],
                [fio::MutableNodeAttributes { mode: Some(DIR_MODE.bits()), ..Default::default() }]
            );
            {
                let info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
                assert!(info.time_status_change > ctime_after_chown);
            }
            assert_eq!(get_attrs_count.load(Ordering::SeqCst), 3);
        })
        .await;

        server_task.await;
    }

    trait AsyncBarrier {
        async fn async_wait(&self);
    }

    impl AsyncBarrier for Arc<Barrier> {
        async fn async_wait(&self) {
            let this = self.clone();
            fasync::unblock(move || this.wait()).await;
        }
    }

    #[derive(Clone)]
    enum MockChildRepresentation {
        Node {
            mode: Option<u32>,
        },
        Directory {
            mode: Option<u32>,
            protocols: Option<fio::NodeProtocolKinds>,
            id: Option<u64>,
        },
        File {
            mode: Option<u32>,
            protocols: Option<fio::NodeProtocolKinds>,
            id: Option<u64>,
            verity_enabled: Option<bool>,
        },
        Symlink {
            mode: Option<u32>,
            protocols: Option<fio::NodeProtocolKinds>,
            id: Option<u64>,
        },
    }

    impl MockChildRepresentation {
        fn node(mode: Option<u32>) -> Self {
            Self::Node { mode }
        }

        fn dir(mode: Option<u32>) -> Self {
            Self::Directory { mode, protocols: Some(fio::NodeProtocolKinds::DIRECTORY), id: None }
        }

        fn dir_with_protocols(
            mode: Option<u32>,
            protocols: Option<fio::NodeProtocolKinds>,
        ) -> Self {
            Self::Directory { mode, protocols, id: None }
        }

        fn file(mode: Option<u32>) -> Self {
            Self::File {
                mode,
                protocols: Some(fio::NodeProtocolKinds::FILE),
                id: None,
                verity_enabled: None,
            }
        }

        fn file_with_protocols(
            mode: Option<u32>,
            protocols: Option<fio::NodeProtocolKinds>,
        ) -> Self {
            Self::File { mode, protocols, id: None, verity_enabled: None }
        }

        fn symlink(mode: Option<u32>, protocols: Option<fio::NodeProtocolKinds>) -> Self {
            Self::Symlink { mode, protocols, id: None }
        }

        fn with_id(mut self, node_id: u64) -> Self {
            match &mut self {
                Self::Node { .. } => panic!("Node representation does not support custom id"),
                Self::Directory { id, .. } | Self::File { id, .. } | Self::Symlink { id, .. } => {
                    *id = Some(node_id);
                }
            }
            self
        }
    }

    #[derive(Default)]
    struct MockRemoteFs {
        get_attrs_count: AtomicU32,
        get_backing_memory_count: AtomicU32,
        get_xattr_count: AtomicU32,
        set_xattr_count: AtomicU32,
        clone_count: AtomicU32,
        close_count: AtomicU32,
        sync_count: AtomicU32,
        file_size: AtomicUsize,
        write_offsets: Mutex<Vec<u64>>,
        open_paths: Mutex<Vec<String>>,
        create_selinux_contexts: Mutex<Vec<(String, Option<Vec<u8>>)>>,
        xattrs: Mutex<BTreeMap<Vec<u8>, Vec<u8>>>,
        data: Mutex<Vec<u8>>,
        get_attrs_hook: Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
        write_hook: Mutex<Option<futures::future::BoxFuture<'static, ()>>>,
        file_stream: Option<zx::Stream>,
        backing_memory_parent_vmo: Option<zx::Vmo>,
        use_remote_ids: bool,
        root_representation: Option<MockChildRepresentation>,
        child_representations: BTreeMap<String, MockChildRepresentation>,
        create_representations: BTreeMap<String, MockChildRepresentation>,
        tmpfile_representation: Mutex<Option<MockChildRepresentation>>,
    }

    impl MockRemoteFs {
        async fn handle_file_requests(
            self: Arc<Self>,
            stream: fio::FileRequestStream,
            control_handle: fio::FileControlHandle,
            attributes_query: fio::NodeAttributesQuery,
            mode: Option<u32>,
        ) {
            let size = self.file_size.load(Ordering::SeqCst) as u64;
            let selinux_context =
                if attributes_query.contains(fio::NodeAttributesQuery::SELINUX_CONTEXT) {
                    self.xattrs
                        .lock()
                        .get(b"security.selinux".as_slice())
                        .cloned()
                        .map(fio::SelinuxContext::Data)
                } else {
                    None
                };
            let mode =
                attributes_query.contains(fio::NodeAttributesQuery::MODE).then_some(mode).flatten();
            let file_stream = self.file_stream.as_ref().map(|stream| {
                stream.duplicate_handle(zx::Rights::SAME_RIGHTS).expect("duplicate_handle failed")
            });
            let info = fio::FileInfo {
                stream: file_stream,
                attributes: Some(fio::NodeAttributes2 {
                    mutable_attributes: fio::MutableNodeAttributes {
                        mode,
                        selinux_context,
                        ..Default::default()
                    },
                    immutable_attributes: fio::ImmutableNodeAttributes {
                        id: Some(2),
                        link_count: Some(1),
                        content_size: Some(size),
                        storage_size: Some(size),
                        ..Default::default()
                    },
                }),
                ..Default::default()
            };
            let _ = control_handle.send_on_representation(fio::Representation::File(info));
            self.handle_file_stream(stream).await;
        }

        fn handle_file_stream(
            self: Arc<Self>,
            mut stream: fio::FileRequestStream,
        ) -> futures::future::BoxFuture<'static, ()> {
            async move {
                let mut sub_tasks = Vec::new();
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        fio::FileRequest::Clone { request, .. } => {
                            self.clone_count.fetch_add(1, Ordering::SeqCst);
                            let self_clone = Arc::clone(&self);
                            sub_tasks.push(fasync::Task::spawn(async move {
                                let stream =
                                    ServerEnd::<fio::FileMarker>::new(request.into_channel())
                                        .into_stream();
                                self_clone.handle_file_stream(stream).await;
                            }));
                        }
                        fio::FileRequest::GetAttributes { responder, .. } => {
                            // Spawn a separate task so that we can handle concurrent calls.
                            let this = self.clone();
                            fasync::Task::spawn(async move {
                                this.get_attrs_count.fetch_add(1, Ordering::SeqCst);
                                let size = this.file_size.load(Ordering::SeqCst) as u64;
                                let hook = this.get_attrs_hook.lock().take();
                                if let Some(hook) = hook {
                                    hook.await;
                                }
                                responder
                                    .send(Ok((
                                        &fio::MutableNodeAttributes { ..Default::default() },
                                        &fio::ImmutableNodeAttributes {
                                            id: Some(2),
                                            link_count: Some(1),
                                            content_size: Some(size),
                                            storage_size: Some(size),
                                            ..Default::default()
                                        },
                                    )))
                                    .unwrap();
                            })
                            .detach();
                        }
                        fio::FileRequest::GetExtendedAttribute { name, responder } => {
                            self.get_xattr_count.fetch_add(1, Ordering::SeqCst);
                            match self.xattrs.lock().get(&name).cloned() {
                                Some(val) => responder
                                    .send(Ok(fio::ExtendedAttributeValue::Bytes(val)))
                                    .unwrap(),
                                None => {
                                    responder.send(Err(zx::Status::NOT_FOUND.into_raw())).unwrap()
                                }
                            }
                        }
                        fio::FileRequest::SetExtendedAttribute {
                            name, value, responder, ..
                        } => {
                            self.set_xattr_count.fetch_add(1, Ordering::SeqCst);
                            if let fio::ExtendedAttributeValue::Bytes(bytes) = value {
                                self.xattrs.lock().insert(name, bytes);
                            }
                            responder.send(Ok(())).unwrap();
                        }
                        fio::FileRequest::RemoveExtendedAttribute { name, responder } => {
                            if self.xattrs.lock().remove(&name).is_some() {
                                responder.send(Ok(())).unwrap();
                            } else {
                                responder.send(Err(zx::Status::NOT_FOUND.into_raw())).unwrap();
                            }
                        }
                        fio::FileRequest::ReadAt { count, offset, responder } => {
                            let data = self.data.lock();
                            let start = std::cmp::min(offset as usize, data.len());
                            let end = std::cmp::min(start + count as usize, data.len());
                            responder.send(Ok(&data[start..end])).unwrap();
                        }
                        fio::FileRequest::WriteAt { offset, data, responder, .. } => {
                            // Spawn a separate task so that we can test concurrent writes.
                            let self_clone = Arc::clone(&self);
                            fasync::Task::spawn(async move {
                                self_clone.write_offsets.lock().push(offset);
                                let end = offset as usize + data.len();
                                {
                                    let mut mock_data = self_clone.data.lock();
                                    if end > mock_data.len() {
                                        mock_data.resize(end, 0);
                                    }
                                    mock_data[offset as usize..end].copy_from_slice(&data);
                                }
                                let mut current_size = self_clone.file_size.load(Ordering::SeqCst);
                                while end > current_size {
                                    match self_clone.file_size.compare_exchange_weak(
                                        current_size,
                                        end,
                                        Ordering::SeqCst,
                                        Ordering::SeqCst,
                                    ) {
                                        Ok(_) => break,
                                        Err(actual) => current_size = actual,
                                    }
                                }
                                let hook = self_clone.write_hook.lock().take();
                                if let Some(hook) = hook {
                                    hook.await;
                                }
                                responder.send(Ok(data.len() as u64)).unwrap();
                            })
                            .detach();
                        }
                        fio::FileRequest::Resize { length, responder, .. } => {
                            self.file_size.store(length as usize, Ordering::SeqCst);
                            responder.send(Ok(())).unwrap();
                        }
                        fio::FileRequest::Seek { origin, offset, responder } => {
                            let new_offset = match origin {
                                fio::SeekOrigin::Start => offset as u64,
                                fio::SeekOrigin::Current => 0,
                                fio::SeekOrigin::End => {
                                    (self.file_size.load(Ordering::SeqCst) as i64 + offset) as u64
                                }
                            };
                            responder.send(Ok(new_offset)).unwrap();
                        }
                        fio::FileRequest::GetBackingMemory { flags, responder } => {
                            self.get_backing_memory_count.fetch_add(1, Ordering::SeqCst);
                            let vmo = if let Some(parent) = self.backing_memory_parent_vmo.as_ref()
                            {
                                parent
                                    .create_child(zx::VmoChildOptions::REFERENCE, 0, 0)
                                    .expect("create_child failed")
                            } else {
                                zx::Vmo::create(*PAGE_SIZE).unwrap()
                            };
                            // Mirror fuchsia.io servers: only grant WRITE if it was requested.
                            let mut rights = zx::Rights::VMO_DEFAULT;
                            if !flags.contains(fio::VmoFlags::WRITE) {
                                rights.remove(zx::Rights::WRITE);
                            }
                            let vmo = vmo.replace_handle(rights).unwrap();
                            responder.send(Ok(vmo)).unwrap();
                        }
                        fio::FileRequest::EnableVerity { responder, .. } => {
                            if self
                                .backing_memory_parent_vmo
                                .as_ref()
                                .is_some_and(|parent| parent.info().unwrap().num_children > 0)
                            {
                                responder.send(Err(zx::Status::UNAVAILABLE.into_raw())).unwrap();
                            } else {
                                responder.send(Ok(())).unwrap();
                            }
                        }
                        fio::FileRequest::Sync { responder } => {
                            self.sync_count.fetch_add(1, Ordering::SeqCst);
                            responder.send(Ok(())).unwrap();
                        }
                        fio::FileRequest::Close { responder } => {
                            self.close_count.fetch_add(1, Ordering::SeqCst);
                            responder.send(Ok(())).unwrap();
                            break;
                        }
                        _ => {}
                    }
                }
                for task in sub_tasks {
                    let _ = task.await;
                }
            }
            .boxed()
        }

        fn handle_directory_requests(
            self: Arc<Self>,
            mut stream: fio::DirectoryRequestStream,
            control_handle: fio::DirectoryControlHandle,
            attributes_query: fio::NodeAttributesQuery,
        ) -> futures::future::BoxFuture<'static, ()> {
            async move {
                let selinux_context =
                    if attributes_query.contains(fio::NodeAttributesQuery::SELINUX_CONTEXT) {
                        self.xattrs
                            .lock()
                            .get(b"security.selinux".as_slice())
                            .cloned()
                            .map(fio::SelinuxContext::Data)
                    } else {
                        None
                    };
                let info = fio::DirectoryInfo {
                    attributes: Some(fio::NodeAttributes2 {
                        mutable_attributes: fio::MutableNodeAttributes {
                            selinux_context,
                            ..Default::default()
                        },
                        immutable_attributes: fio::ImmutableNodeAttributes {
                            id: Some(1),
                            link_count: Some(1),
                            protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                            ..Default::default()
                        },
                    }),
                    ..Default::default()
                };
                let _ = control_handle.send_on_representation(fio::Representation::Directory(info));
                let mut sub_tasks = Vec::new();
                while let Some(Ok(request)) = stream.next().await {
                    match request {
                        fio::DirectoryRequest::Open { path, flags, options, object, .. } => {
                            self.open_paths.lock().push(path.clone());
                            let query = options.attributes.unwrap_or_default();
                            if flags.intersects(
                                fio::Flags::FLAG_MUST_CREATE
                                    | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                            ) {
                                let selinux_ctx = options
                                    .create_attributes
                                    .as_ref()
                                    .and_then(|attrs| attrs.selinux_context.as_ref())
                                    .and_then(|ctx| match ctx {
                                        fio::SelinuxContext::Data(d) => Some(d.clone()),
                                        _ => None,
                                    });
                                self.create_selinux_contexts
                                    .lock()
                                    .push((path.clone(), selinux_ctx));
                                let custom_create_repr = if flags
                                    .contains(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY)
                                {
                                    self.tmpfile_representation.lock().clone()
                                } else {
                                    self.create_representations.get(&path).cloned()
                                };
                                if let Some(repr) = custom_create_repr {
                                    sub_tasks.push(
                                        self.spawn_custom_representation_handler(object, repr),
                                    );
                                } else if flags.contains(fio::Flags::PROTOCOL_DIRECTORY) {
                                    sub_tasks.push(self.spawn_directory_handler(object, query));
                                } else {
                                    let create_mode = options
                                        .create_attributes
                                        .as_ref()
                                        .and_then(|attrs| attrs.mode);
                                    sub_tasks.push(self.spawn_file_handler(
                                        object,
                                        query,
                                        create_mode,
                                    ));
                                }
                            } else if let Some(repr) = self.child_representations.get(&path) {
                                sub_tasks.push(
                                    self.spawn_custom_representation_handler(object, repr.clone()),
                                );
                            } else if path == "file" || path == "fifo" {
                                let mode = (path == "fifo")
                                    .then_some((FileMode::IFIFO | FileMode::ALLOW_ALL).bits());
                                sub_tasks.push(self.spawn_file_handler(object, query, mode));
                            } else if path == "symlink" {
                                sub_tasks.push(self.spawn_custom_representation_handler(
                                    object,
                                    MockChildRepresentation::symlink(
                                        None,
                                        Some(fio::NodeProtocolKinds::SYMLINK),
                                    ),
                                ));
                            } else if path == "dir" || path == "dir2" || path == "sub" {
                                sub_tasks.push(self.spawn_directory_handler(object, query));
                            } else {
                                let _ = ServerEnd::<fio::NodeMarker>::new(object)
                                    .close_with_epitaph(zx::Status::NOT_FOUND);
                            }
                        }
                        fio::DirectoryRequest::GetAttributes { responder, .. } => {
                            self.get_attrs_count.fetch_add(1, Ordering::SeqCst);
                            responder
                                .send(Ok((
                                    &fio::MutableNodeAttributes { ..Default::default() },
                                    &fio::ImmutableNodeAttributes {
                                        id: Some(1),
                                        link_count: Some(1),
                                        protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                                        ..Default::default()
                                    },
                                )))
                                .unwrap();
                        }
                        fio::DirectoryRequest::GetExtendedAttribute { name, responder } => {
                            self.get_xattr_count.fetch_add(1, Ordering::SeqCst);
                            match self.xattrs.lock().get(&name).cloned() {
                                Some(val) => responder
                                    .send(Ok(fio::ExtendedAttributeValue::Bytes(val)))
                                    .unwrap(),
                                None => {
                                    responder.send(Err(zx::Status::NOT_FOUND.into_raw())).unwrap()
                                }
                            }
                        }
                        fio::DirectoryRequest::SetExtendedAttribute {
                            name,
                            value,
                            responder,
                            ..
                        } => {
                            self.set_xattr_count.fetch_add(1, Ordering::SeqCst);
                            if let fio::ExtendedAttributeValue::Bytes(bytes) = value {
                                self.xattrs.lock().insert(name, bytes);
                            }
                            responder.send(Ok(())).unwrap();
                        }
                        fio::DirectoryRequest::RemoveExtendedAttribute { name, responder } => {
                            if self.xattrs.lock().remove(&name).is_some() {
                                responder.send(Ok(())).unwrap();
                            } else {
                                responder.send(Err(zx::Status::NOT_FOUND.into_raw())).unwrap();
                            }
                        }
                        fio::DirectoryRequest::Close { responder } => {
                            responder.send(Ok(())).unwrap();
                        }
                        _ => {}
                    }
                }
                for task in sub_tasks {
                    let _ = task.await;
                }
            }
            .boxed()
        }

        async fn run(self: Arc<Self>, mut stream: fio::DirectoryRequestStream) {
            let mut sub_tasks = Vec::new();
            while let Some(Ok(request)) = stream.next().await {
                match request {
                    fio::DirectoryRequest::Open { path, options, object, .. } => {
                        if path == "." {
                            if let Some(repr) = &self.root_representation {
                                sub_tasks.push(
                                    self.spawn_custom_representation_handler(object, repr.clone()),
                                );
                            } else {
                                let query = options.attributes.unwrap_or_default();
                                sub_tasks.push(self.spawn_directory_handler(object, query));
                            }
                        }
                    }
                    fio::DirectoryRequest::Close { responder } => {
                        responder.send(Ok(())).unwrap();
                    }
                    fio::DirectoryRequest::QueryFilesystem { responder } => {
                        if self.use_remote_ids {
                            let info = fio::FilesystemInfo {
                                total_bytes: 1024 * 1024,
                                used_bytes: 4096,
                                total_nodes: 1000,
                                used_nodes: 10,
                                free_shared_pool_bytes: 0,
                                fs_id: 42,
                                block_size: 4096,
                                max_filename_size: 255,
                                fs_type: fidl_fuchsia_fs::VfsType::Erofs.into_primitive(),
                                padding: 0,
                                name: [0; 32],
                            };
                            responder.send(0i32, Some(&info)).unwrap();
                        } else {
                            responder.send(0i32, None).unwrap();
                        }
                    }
                    _ => {}
                }
            }
            for sub_task in sub_tasks {
                let _ = sub_task.await;
            }
        }

        fn spawn_directory_handler(
            self: &Arc<Self>,
            object: zx::Channel,
            query: fio::NodeAttributesQuery,
        ) -> fasync::Task<()> {
            let self_clone = Arc::clone(self);
            fasync::Task::spawn(async move {
                let (stream, control_handle) =
                    ServerEnd::<fio::DirectoryMarker>::new(object).into_stream_and_control_handle();
                self_clone.handle_directory_requests(stream, control_handle, query).await;
            })
        }

        fn spawn_file_handler(
            self: &Arc<Self>,
            object: zx::Channel,
            query: fio::NodeAttributesQuery,
            mode: Option<u32>,
        ) -> fasync::Task<()> {
            let self_clone = Arc::clone(self);
            fasync::Task::spawn(async move {
                let (stream, control_handle) =
                    ServerEnd::<fio::FileMarker>::new(object).into_stream_and_control_handle();
                self_clone.handle_file_requests(stream, control_handle, query, mode).await;
            })
        }

        fn spawn_custom_representation_handler(
            self: &Arc<Self>,
            object: zx::Channel,
            representation: MockChildRepresentation,
        ) -> fasync::Task<()> {
            fasync::Task::spawn(async move {
                match representation {
                    MockChildRepresentation::Node { mode } => {
                        let (mut stream, control_handle) =
                            ServerEnd::<fio::NodeMarker>::new(object)
                                .into_stream_and_control_handle();
                        let info = fio::NodeInfo {
                            attributes: Some(fio::NodeAttributes2 {
                                mutable_attributes: fio::MutableNodeAttributes {
                                    mode,
                                    ..Default::default()
                                },
                                immutable_attributes: fio::ImmutableNodeAttributes {
                                    id: Some(4),
                                    link_count: Some(1),
                                    ..Default::default()
                                },
                            }),
                            ..Default::default()
                        };
                        let _ =
                            control_handle.send_on_representation(fio::Representation::Node(info));
                        while let Some(Ok(request)) = stream.next().await {
                            if let fio::NodeRequest::Close { responder } = request {
                                responder.send(Ok(())).unwrap();
                                break;
                            }
                        }
                    }
                    MockChildRepresentation::Directory { mode, protocols, id } => {
                        let (mut stream, control_handle) =
                            ServerEnd::<fio::DirectoryMarker>::new(object)
                                .into_stream_and_control_handle();
                        let info = fio::DirectoryInfo {
                            attributes: Some(fio::NodeAttributes2 {
                                mutable_attributes: fio::MutableNodeAttributes {
                                    mode,
                                    ..Default::default()
                                },
                                immutable_attributes: fio::ImmutableNodeAttributes {
                                    id: Some(id.unwrap_or(6)),
                                    link_count: Some(1),
                                    protocols,
                                    ..Default::default()
                                },
                            }),
                            ..Default::default()
                        };
                        let _ = control_handle
                            .send_on_representation(fio::Representation::Directory(info));
                        while let Some(Ok(request)) = stream.next().await {
                            if let fio::DirectoryRequest::Close { responder } = request {
                                responder.send(Ok(())).unwrap();
                                break;
                            }
                        }
                    }
                    MockChildRepresentation::File { mode, protocols, id, verity_enabled } => {
                        let (mut stream, control_handle) =
                            ServerEnd::<fio::FileMarker>::new(object)
                                .into_stream_and_control_handle();
                        let info = fio::FileInfo {
                            attributes: Some(fio::NodeAttributes2 {
                                mutable_attributes: fio::MutableNodeAttributes {
                                    mode,
                                    ..Default::default()
                                },
                                immutable_attributes: fio::ImmutableNodeAttributes {
                                    id: Some(id.unwrap_or(5)),
                                    link_count: Some(1),
                                    protocols,
                                    verity_enabled,
                                    ..Default::default()
                                },
                            }),
                            ..Default::default()
                        };
                        let _ =
                            control_handle.send_on_representation(fio::Representation::File(info));
                        while let Some(Ok(request)) = stream.next().await {
                            if let fio::FileRequest::Close { responder } = request {
                                responder.send(Ok(())).unwrap();
                                break;
                            }
                        }
                    }
                    MockChildRepresentation::Symlink { mode, protocols, id } => {
                        let (mut stream, control_handle) =
                            ServerEnd::<fio::SymlinkMarker>::new(object)
                                .into_stream_and_control_handle();
                        let info = fio::SymlinkInfo {
                            attributes: Some(fio::NodeAttributes2 {
                                mutable_attributes: fio::MutableNodeAttributes {
                                    mode,
                                    ..Default::default()
                                },
                                immutable_attributes: fio::ImmutableNodeAttributes {
                                    id: Some(id.unwrap_or(3)),
                                    link_count: Some(1),
                                    protocols,
                                    ..Default::default()
                                },
                            }),
                            target: Some(b"dir2".to_vec()),
                            ..Default::default()
                        };
                        let _ = control_handle
                            .send_on_representation(fio::Representation::Symlink(info));
                        while let Some(Ok(request)) = stream.next().await {
                            if let fio::SymlinkRequest::Close { responder } = request {
                                responder.send(Ok(())).unwrap();
                                break;
                            }
                        }
                    }
                }
            })
        }

        async fn run_test<F>(self, test: F)
        where
            F: AsyncFnOnce(&mut CurrentTask, Arc<Self>, crate::vfs::NamespaceNode)
                + Send
                + Sync
                + 'static,
        {
            let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
            let state = Arc::new(self);
            let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

            spawn_kernel_and_run(async move |current_task| {
                let fs = RemoteFs::new_fs(
                    &current_task.kernel(),
                    client.into_channel(),
                    FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                    fio::PERM_READABLE | fio::PERM_WRITABLE,
                )
                .expect("failed to mount test remote FS");
                let ns = Namespace::new(fs);
                let root = ns.root();
                test(current_task, state, root).await;
            })
            .await;

            server_task.await;
        }
    }

    #[::fuchsia::test]
    async fn test_mknod_and_mkdir_pass_selinux_context_inline() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        const TEST_POLICY: &[u8] = selinux_test_policies::BOUNDED_TRANSITION_POLICY;

        spawn_kernel_with_selinux_and_run(async move |current_task, security_server| {
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, TEST_POLICY.to_vec())
                .expect("load policy");

            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");
            security::file_system_resolve_security(current_task, &fs).expect("resolve fs security");

            let ns = Namespace::new(fs);
            let root = ns.root();

            let file_node = root
                .create_node(current_task, "new_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create_node file failed");
            {
                let _info = file_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch file info");
            }

            let dir_node = root
                .create_node(current_task, "new_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create_node dir failed");
            {
                let _info = dir_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch dir info");
            }

            let tmp_node = root
                .create_tmpfile(current_task, mode!(IFREG, 0o644), OpenFlags::RDWR)
                .expect("create_tmpfile failed");
            {
                let _info = tmp_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch tmpfile info");
            }

            // mknod, mkdir, and create_tmpfile should all pass selinux_context inline in
            // create_attributes, with 0 SetExtendedAttribute RPCs and 0 GetAttributes RPCs!
            let created = state.create_selinux_contexts.lock().clone();
            assert_eq!(created.len(), 3);
            assert_eq!(created[0].0, "new_file");
            assert!(created[0].1.is_some(), "expected inline selinux_context for new_file");
            assert_eq!(created[1].0, "new_dir");
            assert!(created[1].1.is_some(), "expected inline selinux_context for new_dir");
            assert_eq!(created[2].0, ".");
            assert!(created[2].1.is_some(), "expected inline selinux_context for tmpfile");
            assert_eq!(state.set_xattr_count.load(Ordering::SeqCst), 0);
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_mknod_and_mkdir_do_not_trigger_get_attributes() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();

            // 1. Fetching attributes on the freshly mounted root directory should not trigger GetAttributes.
            {
                let _info =
                    root.entry.node.fetch_and_refresh_info(current_task).expect("fetch root info");
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);

            // 2. Creating a regular file (mknod) and fetching its attributes should not trigger GetAttributes.
            let file_node = root
                .create_node(current_task, "new_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create_node file failed");
            {
                let _info = file_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch file info");
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);

            // 3. Creating a directory (mkdir) and fetching its attributes should not trigger GetAttributes.
            let dir_node = root
                .create_node(current_task, "new_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create_node dir failed");
            {
                let _info = dir_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch dir info");
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);

            // 4. Creating an unnamed temporary file (create_tmpfile) and fetching its attributes should not trigger GetAttributes.
            let tmp_node = root
                .create_tmpfile(current_task, mode!(IFREG, 0o644), OpenFlags::RDWR)
                .expect("create_tmpfile failed");
            {
                let _info = tmp_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("fetch tmpfile info");
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_lookup_open_counts() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();

            // 1. Non-existent component_lookup sends only 1 Open request (not 2).
            let mut context = LookupContext::default();
            assert_eq!(
                root.lookup_child(current_task, &mut context, "nonexistent".into())
                    .expect_err("lookup should fail with ENOENT"),
                errno!(ENOENT)
            );
            assert_eq!(*state.open_paths.lock(), vec!["nonexistent"]);
            state.open_paths.lock().clear();

            // 2. Multi-component get_children_pipelined sends 1 pipelined Open per component.
            let results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["dir".into(), "sub".into(), "file".into()],
            );
            assert_eq!(results.len(), 3);
            for res in &results {
                assert!(res.is_ok(), "expected Ok, got {res:?}");
            }
            assert_eq!(*state.open_paths.lock(), vec!["dir", "sub", "file"]);
            state.open_paths.lock().clear();

            // 3. Pipelined lookup encountering ENOENT does not send duplicate Open requests.
            let results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["dir2".into(), "missing".into()],
            );
            assert_eq!(results.len(), 2);
            assert!(results[0].is_ok());
            assert_eq!(results[1].as_ref().expect_err("expected ENOENT"), &errno!(ENOENT));
            assert_eq!(*state.open_paths.lock(), vec!["dir2", "missing"]);
            state.open_paths.lock().clear();

            // 4. Re-querying a previously resolved path is served from the cache and sends no Open
            // requests.
            let results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["dir".into(), "sub".into(), "file".into()],
            );
            assert_eq!(results.len(), 3);
            for res in &results {
                assert!(res.is_ok(), "expected Ok, got {res:?}");
            }
            assert_eq!(*state.open_paths.lock(), Vec::<String>::new());
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_remote_fs_negative_cache() {
        let (leased_client, leased_stream) = create_request_stream::<fio::DirectoryMarker>();
        let leased_state = Arc::new(MockRemoteFs::default());
        let leased_server = fasync::Task::spawn(Arc::clone(&leased_state).run(leased_stream));

        let (unleased_client, unleased_stream) = create_request_stream::<fio::DirectoryMarker>();
        let unleased_state = Arc::new(MockRemoteFs::default());
        let unleased_server = fasync::Task::spawn(Arc::clone(&unleased_state).run(unleased_stream));

        let (ro_client, mut ro_outer_stream) = create_request_stream::<fio::DirectoryMarker>();
        let ro_state = Arc::new(MockRemoteFs::default());
        let ro_state_clone = Arc::clone(&ro_state);
        let ro_server = fasync::Task::spawn(async move {
            if let Some(Ok(fio::DirectoryRequest::Open { object, .. })) =
                ro_outer_stream.next().await
            {
                let inner_stream = ServerEnd::<fio::DirectoryMarker>::new(object).into_stream();
                ro_state_clone.run(inner_stream).await;
            }
        });

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let opts =
                    || FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() };
                let rw = fio::PERM_READABLE | fio::PERM_WRITABLE;
                let ro = fio::PERM_READABLE | fio::PERM_EXECUTABLE;

                // Enabled RemoteFs caches ENOENT and skips pre-lookup on create.
                let fs = RemoteFs::new_fs_with_name_and_lease(
                    current_task.kernel(),
                    leased_client.into_channel(),
                    opts(),
                    rw,
                    "remotefs",
                    None,
                    true,
                )
                .expect("mount enabled remote fs");
                let root = Namespace::new(fs).root();
                for _ in 0..2 {
                    assert_eq!(
                        root.lookup_child(
                            current_task,
                            &mut LookupContext::default(),
                            "missing".into()
                        )
                        .expect_err("expected ENOENT"),
                        errno!(ENOENT)
                    );
                }
                assert_eq!(*leased_state.open_paths.lock(), vec!["missing"]);
                leased_state.open_paths.lock().clear();

                let _created = root
                    .create_node(
                        current_task,
                        "missing".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create over negative entry");
                assert_eq!(*leased_state.open_paths.lock(), vec!["missing"]);

                // Default `RemoteFs::new_fs` (unleased component namespace dirs) stays opted out.
                let unleased_fs = RemoteFs::new_fs(
                    current_task.kernel(),
                    unleased_client.into_channel(),
                    opts(),
                    rw,
                )
                .expect("mount unleased remote fs");
                let unleased_root = Namespace::new(unleased_fs).root();
                for _ in 0..2 {
                    assert_eq!(
                        unleased_root
                            .lookup_child(
                                current_task,
                                &mut LookupContext::default(),
                                "missing".into()
                            )
                            .expect_err("expected ENOENT"),
                        errno!(ENOENT)
                    );
                }
                assert_eq!(*unleased_state.open_paths.lock(), vec!["missing", "missing"]);

                // Read-only `new_remotefs_in_root` (immutable package dirs) opts in.
                let ro_proxy = fio::DirectorySynchronousProxy::new(ro_client.into_channel());
                let ro_fs = new_remotefs_in_root(current_task.kernel(), &ro_proxy, opts(), ro)
                    .expect("mount read-only remote fs");
                let ro_root = Namespace::new(ro_fs).root();
                ro_state.open_paths.lock().clear();
                for _ in 0..2 {
                    assert_eq!(
                        ro_root
                            .lookup_child(
                                current_task,
                                &mut LookupContext::default(),
                                "missing".into()
                            )
                            .expect_err("expected ENOENT"),
                        errno!(ENOENT)
                    );
                }
                assert_eq!(*ro_state.open_paths.lock(), vec!["missing"]);
            },
            // Non-zero `dirent_cache_size` is required because `spawn_kernel_and_run` defaults it
            // to 0, which disables negative dentry caching.
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;

        leased_server.await;
        unleased_server.await;
        ro_server.await;
    }

    #[::fuchsia::test]
    async fn test_lookup_pipelined_stops_at_submount() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let fs = RemoteFs::new_fs(
                kernel,
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs.clone());
            let root = ns.root();
            let other_ns = Namespace::new(fs);
            let other_root = other_ns.root();

            let dir = root
                .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
                .expect("failed to lookup dir");

            let submount_fs = TmpFs::new_fs(kernel);
            dir.mount(WhatToMount::Fs(submount_fs), MountpointFlags::empty())
                .expect("failed to mount tmpfs on dir");

            let mounted_dir = root
                .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
                .expect("failed to lookup mounted dir");
            let mounted_file = mounted_dir
                .create_node(
                    current_task,
                    "mounted_file".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("failed to create file in submount");

            // In `ns` (where `dir` has a submount), `get_children_pipelined` stops at `dir`
            // without querying `RemoteFs` for subsequent components.
            state.open_paths.lock().clear();
            let results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["dir".into(), "sub".into()],
            );
            assert_eq!(results.len(), 1);
            assert!(results[0].is_ok());
            assert!(state.open_paths.lock().is_empty());

            // While `dir` is still searchable and `"mounted_file"` / `"sub"` are uncached on the
            // shadowed `RemoteFs` directory, `lookup_children` through `root` must enter the
            // TmpFs submount without sending leaked lookups to `RemoteFs`.
            let resolved = root
                .lookup_children(
                    current_task,
                    &mut LookupContext::default(),
                    &["dir".into(), "mounted_file".into()],
                )
                .expect("lookup through submount should succeed");
            assert!(Arc::ptr_eq(&resolved.entry, &mounted_file.entry));
            assert!(state.open_paths.lock().is_empty());

            assert_eq!(
                root.lookup_children(
                    current_task,
                    &mut LookupContext::default(),
                    &["dir".into(), "sub".into()],
                )
                .expect_err("shadowed child should not be visible through submount"),
                errno!(ENOENT)
            );
            assert!(state.open_paths.lock().is_empty());

            // In `other_ns` (where `dir` has no submount despite `HAS_MOUNTS` being set on the
            // shared `DirEntry`), pipelined lookup continues past `dir`.
            let other_results = other_root.entry.get_children_pipelined(
                current_task,
                &other_root.mount,
                &["dir".into(), "sub".into()],
            );
            assert_eq!(other_results.len(), 2);
            assert!(other_results.iter().all(Result::is_ok));
            assert_eq!(*state.open_paths.lock(), vec!["sub"]);
            state.open_paths.lock().clear();

            // Pipelined lookup also stops at intermediate non-directory components (regular files
            // and symlinks) rather than attempting to traverse into them.
            let file_results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["file".into(), "sub".into()],
            );
            assert_eq!(file_results.len(), 1);
            assert!(!file_results[0].as_ref().expect("file lookup should succeed").node.is_dir());
            state.open_paths.lock().clear();

            // Repeating the lookup once `"file"` is cached still stops at `"file"` without
            // returning a trailing `Err(ENOTDIR)` or querying `RemoteFs`.
            let cached_file_results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["file".into(), "sub".into()],
            );
            assert_eq!(cached_file_results.len(), 1);
            assert!(cached_file_results[0].is_ok());
            assert!(state.open_paths.lock().is_empty());
            assert_eq!(
                root.lookup_children(
                    current_task,
                    &mut LookupContext::default(),
                    &["file".into(), "sub".into()],
                )
                .expect_err("traversing through a regular file should fail with ENOTDIR"),
                errno!(ENOTDIR)
            );

            let symlink_results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["symlink".into(), "sub".into()],
            );
            assert_eq!(symlink_results.len(), 1);
            assert!(
                symlink_results[0].as_ref().expect("symlink lookup should succeed").node.is_lnk()
            );
            state.open_paths.lock().clear();

            // Once `"symlink"` is cached, `get_children_pipelined` stops at `"symlink"` so
            // `NamespaceNode::lookup_children` can follow the symlink to `"dir2"` and resolve
            // `"sub"` there.
            let cached_symlink_results = root.entry.get_children_pipelined(
                current_task,
                &root.mount,
                &["symlink".into(), "sub".into()],
            );
            assert_eq!(cached_symlink_results.len(), 1);
            assert!(cached_symlink_results[0].is_ok());
            assert!(state.open_paths.lock().is_empty());

            root.lookup_children(
                current_task,
                &mut LookupContext::default(),
                &["symlink".into(), "sub".into()],
            )
            .expect("lookup through symlink to dir2/sub should succeed");
            assert_eq!(*state.open_paths.lock(), vec!["dir2", "sub"]);
            state.open_paths.lock().clear();

            // Restrict permissions on the shadowed `RemoteFs` directory and drop CAP_DAC_OVERRIDE
            // so searching the shadowed `dir` directly fails with EACCES.
            dir.entry.node.update_info(|info| {
                info.mode = mode!(IFDIR, 0o000);
            });
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            assert_eq!(
                dir.entry
                    .component_lookup(current_task, &root.mount, "sub".into())
                    .expect_err("searching shadowed dir directly should fail with EACCES"),
                errno!(EACCES)
            );

            // Multi-component lookup through `root` must enter the TmpFs submount rather than
            // checking search access on or querying the shadowed `RemoteFs` directory.
            let resolved = root
                .lookup_children(
                    current_task,
                    &mut LookupContext::default(),
                    &["dir".into(), "mounted_file".into()],
                )
                .expect("lookup through submount should succeed");
            assert!(Arc::ptr_eq(&resolved.entry, &mounted_file.entry));
            assert!(state.open_paths.lock().is_empty());

            // Looking up a name that exists on the shadowed `RemoteFs` ("sub") but not in the
            // TmpFs submount must return ENOENT without querying `RemoteFs` or failing with EACCES.
            assert_eq!(
                root.lookup_children(
                    current_task,
                    &mut LookupContext::default(),
                    &["dir".into(), "sub".into()],
                )
                .expect_err("shadowed child should not be visible through submount"),
                errno!(ENOENT)
            );
            assert!(state.open_paths.lock().is_empty());
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_get_size_uses_cache_unless_truncated() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();

            let mut context = LookupContext::default();
            let file_node = root
                .lookup_child(current_task, &mut context, "file".into())
                .expect("lookup failed");

            // 1. Initial get_size.
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);
            {
                let _size = file_node.entry.node.get_size(current_task).expect("get_size failed");
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);

            // 2. Open in append mode and write.
            let file_handle = file_node
                .open(current_task, OpenFlags::RDWR | OpenFlags::APPEND)
                .expect("open failed");

            {
                let mut data = VecInputBuffer::new(b"foo");
                let written = file_handle.write(current_task, &mut data).expect("write failed");
                assert_eq!(written, 3);
            }
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 3);
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 0);
            assert_eq!(*state.write_offsets.lock(), vec![0]);

            // 3. Truncate. This should invalidate the cache.
            file_node
                .entry
                .node
                .truncate(current_task, &file_node.mount, 0)
                .expect("truncate failed");
            assert_eq!(state.file_size.load(Ordering::SeqCst), 0);

            // 4. get_size again. Should trigger a request.
            {
                let size = file_node.entry.node.get_size(current_task).expect("get_size failed");
                assert_eq!(size, 0);
            }
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 1);

            // 5. Append again. It should append at offset 0.
            {
                let mut data = VecInputBuffer::new(b"bar");
                let written = file_handle.write(current_task, &mut data).expect("write failed");
                assert_eq!(written, 3);
            }
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 3);
            // write calls seek(End, 0) which calls get_size, which uses the cache if it was just
            // refreshed.
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 1);
            assert_eq!(*state.write_offsets.lock(), vec![0, 0]);

            // 6. Truncate to 10 and append.
            file_node
                .entry
                .node
                .truncate(current_task, &file_node.mount, 10)
                .expect("truncate failed");
            {
                let mut data = VecInputBuffer::new(b"baz");
                let written = file_handle.write(current_task, &mut data).expect("write failed");
                assert_eq!(written, 3);
            }
            // write calls seek(End, 0). Since truncate was called, cache is invalid.
            assert_eq!(state.get_attrs_count.load(Ordering::SeqCst), 2);
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 13);
            assert_eq!(*state.write_offsets.lock(), vec![0, 0, 10]);
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_get_size_during_refresh_after_truncate() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();

            let mut context = LookupContext::default();
            let file_node = root
                .lookup_child(current_task, &mut context, "file".into())
                .expect("lookup failed");

            // Fill cache.
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 0);

            // Truncate to 10.
            file_node
                .entry
                .node
                .truncate(current_task, &file_node.mount, 10)
                .expect("truncate failed");

            // Set barrier to pause GetAttributes.
            let barrier = Arc::new(Barrier::new(2));
            {
                let barrier = barrier.clone();
                *state.get_attrs_hook.lock() = Some(Box::pin(async move {
                    barrier.async_wait().await;
                    barrier.async_wait().await;
                }));
            }

            // Spawn thread to call get_size. It will pause when it hits the first barrier.
            let file_node_clone = file_node.clone();
            let (result1, request) = SpawnRequestBuilder::new()
                .with_sync_closure(move |current_task| {
                    let size =
                        file_node_clone.entry.node.get_size(current_task).expect("get_size failed");
                    assert_eq!(size, 10);
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(request);

            // Wait for the first barrier to be reached.
            barrier.async_wait().await;

            // Set up the next request so it unblocks the first request.
            *state.get_attrs_hook.lock() =
                Some(Box::pin(async move { barrier.async_wait().await }));

            // Another get_size call should not use cached size (0) while refresh is in progress.
            let (result2, request) = SpawnRequestBuilder::new()
                .with_sync_closure(move |current_task| {
                    let size =
                        file_node.entry.node.get_size(current_task).expect("get_size failed");
                    assert_eq!(size, 10);
                })
                .build_with_async_result();
            current_task.kernel().kthreads.spawner().spawn_from_request(request);

            result1.await.unwrap();
            result2.await.unwrap();
        })
        .await;

        server_task.await;
    }

    #[::fuchsia::test]
    async fn test_get_size_during_outstanding_write() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());

        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();

            let mut context = LookupContext::default();
            let file_node = root
                .lookup_child(current_task, &mut context, "file".into())
                .expect("lookup failed");

            // Open the file.
            let file_handle = file_node.open(current_task, OpenFlags::RDWR).expect("open failed");

            // Set hook to stall the write response.
            let barrier = Arc::new(Barrier::new(2));
            {
                let barrier = barrier.clone();
                *state.write_hook.lock() = Some(Box::pin(async move {
                    barrier.async_wait().await;
                    barrier.async_wait().await;
                }));
            }

            // Start write in another thread.
            let file_handle_clone = file_handle.clone();
            current_task.kernel().kthreads.spawner().spawn_from_request(
                SpawnRequestBuilder::new()
                    .with_sync_closure(move |current_task| {
                        let mut data = VecInputBuffer::new(b"hello");
                        file_handle_clone.write(current_task, &mut data).expect("write failed");
                    })
                    .build(),
            );

            // Wait until the mock has processed the write and hit the hook.
            barrier.async_wait().await;

            // On this thread, verify that a read sees the new data.
            {
                let mut data = VecOutputBuffer::new(5);
                let read = file_handle.read_at(current_task, 0, &mut data).expect("read failed");
                assert_eq!(read, 5);
                assert_eq!(data.data(), b"hello");
            }

            // Now call get_size and it should see the correct size.
            let size = file_node.entry.node.get_size(current_task).expect("get_size failed");
            assert_eq!(
                size, 5,
                "get_size should return the updated size even if a write is outstanding"
            );

            // Unblock the write.
            barrier.async_wait().await;
        })
        .await;

        server_task.await;
    }

    #[test]
    fn test_info_state_initial_state() {
        let state = InfoState::new(InitialInfoState::Dirty);
        assert_eq!(state.0.load(Ordering::Relaxed), 0);

        let state = InfoState::new(InitialInfoState::InSync);
        assert_eq!(state.0.load(Ordering::Relaxed), InfoState::IN_SYNC);
    }

    #[test]
    fn test_info_state_dirty_op_guard() {
        let state = InfoState::new(InitialInfoState::InSync);
        {
            let _guard = state.dirty_op_guard(false);
            assert_eq!(state.state_bits(), 1); // IN_SYNC bit cleared, count 1
            assert!(!state.is_size_accurate());
        }
        assert_eq!(state.state_bits(), 0);
        assert!(state.is_size_accurate());

        {
            let _guard = state.dirty_op_guard(true);
            assert_eq!(state.state_bits(), InfoState::TRUNCATED | 1);
            assert!(!state.is_size_accurate());
        }
        assert_eq!(state.state_bits(), InfoState::TRUNCATED);
        assert!(!state.is_size_accurate());

        {
            let _guard1 = state.dirty_op_guard(true);
            let _guard2 = state.dirty_op_guard(true);
            assert_eq!(state.state_bits(), InfoState::TRUNCATED | 2);
            assert!(!state.is_size_accurate());
        }
        assert_eq!(state.state_bits(), InfoState::TRUNCATED);
        assert!(!state.is_size_accurate());
    }

    #[test]
    fn test_info_state_refresh_clears_truncated() {
        let state = InfoState::new(InitialInfoState::Dirty);
        // Set TRUNCATED bit.
        {
            let _guard = state.dirty_op_guard(true);
        }
        assert_eq!(state.state_bits(), InfoState::TRUNCATED);

        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());
        state.maybe_refresh(&info, |_| Ok(()), |_| unreachable!()).unwrap();

        assert_eq!(state.state_bits(), InfoState::IN_SYNC);
        assert!(state.is_size_accurate());
    }

    #[test]
    fn test_info_state_maybe_refresh_success() {
        let state = InfoState::new(InitialInfoState::Dirty);
        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

        let res = state.maybe_refresh(&info, |_| Ok(42), |_| unreachable!());
        assert_eq!(res.unwrap(), 42);
        assert_eq!(state.0.load(Ordering::Relaxed), InfoState::IN_SYNC);
    }

    #[test]
    fn test_info_state_maybe_refresh_error() {
        let state = InfoState::new(InitialInfoState::Dirty);
        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

        let res: Result<u32, Errno> =
            state.maybe_refresh(&info, |_| error!(EIO), |_| unreachable!());
        assert!(res.is_err());
        assert_eq!(state.0.load(Ordering::Relaxed), 0); // Still dirty
    }

    #[test]
    fn test_info_state_maybe_refresh_not_needed() {
        let state = InfoState::new(InitialInfoState::InSync);
        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());
        let res = state.maybe_refresh(&info, |_| unreachable!(), |_| Ok(123));
        assert_eq!(res.unwrap(), 123);
    }

    #[test]
    fn test_info_state_concurrent_dirty_op_during_refresh() {
        let state = InfoState::new(InitialInfoState::Dirty);
        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

        state
            .maybe_refresh(
                &info,
                |_| {
                    // Simulate a dirty op starting while refresh is in progress
                    let _guard = state.dirty_op_guard(false);
                    assert_eq!(state.state_bits(), InfoState::PENDING_REFRESH | 1);
                    Ok(())
                },
                |_| unreachable!(),
            )
            .unwrap();

        assert_eq!(state.state_bits(), 0);
    }

    #[::fuchsia::test]
    async fn test_sync() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));
            let root = ns.root();

            const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits());
            root.create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let mut context = LookupContext::new(SymlinkMode::NoFollow);
            let reg_node = root
                .lookup_child(&current_task, &mut context, "file".into())
                .expect("lookup_child failed");

            // sync should delegate to zxio and succeed
            reg_node
                .entry
                .node
                .ops()
                .sync(&reg_node.entry.node, &current_task)
                .expect("sync failed");
        })
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_msync_propagates_to_fxfs() {
        use crate::mm::syscalls::do_mmap;
        use crate::mm::{MemoryAccessor, MsyncFlags};
        use crate::vfs::FdFlags;
        use starnix_uapi::user_address::UserAddress;
        use starnix_uapi::{MAP_SHARED, MS_SYNC, PROT_READ, PROT_WRITE};

        // Counter to track Fxfs transactions
        let commit_count = Arc::new(AtomicUsize::new(0));
        let commit_count_clone = commit_count.clone();

        let (mut hooks, fs_hooks) = fxfs_testing::Hooks::new();
        hooks.set_pre_commit(move |_transaction| {
            commit_count_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });

        // Open fixture with hooks
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(1024 * 1024, 512)),
            TestFixtureOptions {
                format: true,
                as_blob: false,
                encrypted: true,
                hooks: Some(fs_hooks),
                ..Default::default()
            },
        )
        .await;

        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone channel");

        spawn_kernel_and_run(async move |current_task| {
            // Setup RemoteFs
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                current_task.kernel(),
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/test"), ..Default::default() },
                rights,
            )
            .expect("new_fs");
            let ns = Namespace::new(fs);
            let root = ns.root();

            // Create and Open a file
            let node = root
                .create_node(&current_task, "test_file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                .expect("create_node");
            let file_handle = node.open(&current_task, OpenFlags::RDWR).expect("open");
            let fd = current_task.add_file(file_handle, FdFlags::empty()).expect("add file");

            // Do mmap
            let len = *PAGE_SIZE as usize * 4;
            let mmap_addr = do_mmap(
                current_task,
                UserAddress::default(),
                len,
                PROT_READ | PROT_WRITE,
                MAP_SHARED,
                fd,
                0,
            )
            .expect("mmap");

            // Modify memory (multiple pages)
            for i in 0..4 {
                let data = [0xAAu8; 1];
                current_task
                    .write_memory((mmap_addr + (i * *PAGE_SIZE as usize)).unwrap(), &data)
                    .expect("write memory");
            }

            // Capture commit count before msync
            let commits_before_msync = commit_count.load(Ordering::SeqCst);

            // invoke msync()
            current_task
                .mm()
                .expect("mm")
                .msync(current_task, mmap_addr, len, MsyncFlags::from_bits_retain(MS_SYNC))
                .expect("msync");

            // Verify msync results
            let final_commits = commit_count.load(Ordering::SeqCst);
            assert!(
                final_commits > commits_before_msync,
                "msync should trigger Fxfs transaction. commits: {} -> {}",
                commits_before_msync,
                final_commits
            );
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_get_size() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let root = ns.root();

            const REG_MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o666);
            let node = root
                .create_node(&current_task, "file".into(), REG_MODE, DeviceId::NONE)
                .expect("create_node failed");
            let file = node.open(&current_task, OpenFlags::RDWR).expect("open failed");

            // Initial size should be 0.
            assert_eq!(node.entry.node.get_size(&current_task).expect("get_size failed"), 0);

            // Write some data.
            let mut data = VecInputBuffer::new(b"hello");
            file.write(&current_task, &mut data).expect("write failed");

            // Size should be 5.
            assert_eq!(node.entry.node.get_size(&current_task).expect("get_size failed"), 5);

            // Truncate to 10.
            node.truncate(&current_task, 10).expect("truncate failed");

            // Size should be 10.
            assert_eq!(node.entry.node.get_size(&current_task).expect("get_size failed"), 10);

            // Truncate to 3.
            node.truncate(&current_task, 3).expect("truncate failed");

            // Size should be 3.
            assert_eq!(node.entry.node.get_size(&current_task).expect("get_size failed"), 3);
        })
        .await;
        fixture.close().await;
    }

    #[fuchsia::test]
    async fn test_remote_fs_casefold_not_supported_on_non_fxfs() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_EXECUTABLE;
            let (server, client) = zx::Channel::create();
            fdio::open("/pkg", rights, server).expect("failed to open /pkg");
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/pkg"), ..Default::default() },
                rights,
            )
            .unwrap();
            let ns = Namespace::new(fs);
            let root = ns.root();

            assert!(!root.entry.node.fs().has_casefold_support());
            assert_eq!(
                root.entry.node.update_attributes(
                    &current_task,
                    FsNodeAttrFlags::empty(),
                    |info| {
                        info.casefold = true;
                        Ok(())
                    }
                ),
                error!(ENOTSUP)
            );
            assert_eq!(root.entry.set_casefold(&current_task, true), error!(ENOTSUP));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_remote_fs_casefold_supported_on_fxfs() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions {
                    source: FlyByteStr::new(b"/"),
                    params: MountParams::parse(b"casefold".into()).expect("parse params"),
                    ..Default::default()
                },
                rights,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let root = ns.root();

            assert!(root.entry.node.fs().has_casefold_support());

            // Casefold can be enabled on an empty directory.
            assert_eq!(root.entry.set_casefold(&current_task, true), Ok(()));
            assert!(root.entry.node.info().casefold);

            // Enabling casefold when already enabled is idempotent.
            assert_eq!(root.entry.set_casefold(&current_task, true), Ok(()));

            // Adding a child makes the directory non-empty.
            root.create_node(&current_task, "child".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create child");

            // Toggling casefold on a non-empty directory returns ENOTEMPTY.
            assert_eq!(root.entry.set_casefold(&current_task, false), error!(ENOTEMPTY));
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_close_does_not_flush_written_file_until_syncfs() {
        let commits = Arc::new(AtomicUsize::new(0));
        let commits_clone = commits.clone();
        let (mut hooks, fs_hooks) = fxfs_testing::Hooks::new();
        hooks.set_pre_commit(move |_transaction| {
            commits_clone.fetch_add(1, Ordering::SeqCst);
            Ok(())
        });
        let fixture = TestFixture::open(
            DeviceHolder::new(FakeDevice::new(16384, 512)),
            TestFixtureOptions { hooks: Some(fs_hooks), ..Default::default() },
        )
        .await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let fs = RemoteFs::new_fs(
                    current_task.kernel(),
                    client,
                    FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                    fio::PERM_READABLE | fio::PERM_WRITABLE,
                )
                .expect("new_fs failed");
                let ns = Namespace::new(fs.clone());
                let file = ns
                    .root()
                    .create_node(&current_task, "file".into(), mode!(IFREG, 0o666), DeviceId::NONE)
                    .expect("create_node failed")
                    .open(&current_task, OpenFlags::RDWR)
                    .expect("open failed");
                file.write(&current_task, &mut VecInputBuffer::new(b"hello"))
                    .expect("write failed");
                let fd = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");

                // close(2) should not synchronously flush/commit buffered writes.
                let commits_before_close = commits.load(Ordering::SeqCst);
                current_task.files().close(fd).expect("close failed");
                current_task.trigger_delayed_releaser();
                assert_eq!(commits.load(Ordering::SeqCst), commits_before_close);

                // syncfs(2) flushes the written data even after the file descriptor was closed.
                fs.sync(&current_task).expect("syncfs failed");
                assert!(commits.load(Ordering::SeqCst) > commits_before_close);
            },
            // Keep the DirEntry and RemoteNode cached across close(fd) (as in production
            // containers) rather than immediately dropping the fuchsia.io/File channel and
            // triggering Fxfs's PreClose flush.
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;
        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_remote_file_write_o_sync_and_o_dsync() {
        let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
        let state = Arc::new(MockRemoteFs::default());
        let server_task = fasync::Task::spawn(Arc::clone(&state).run(stream));

        spawn_kernel_and_run(async move |current_task| {
            let fs = RemoteFs::new_fs(
                &current_task.kernel(),
                client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("failed to mount test remote FS");

            let ns = Namespace::new(fs);
            let root = ns.root();
            let mut context = LookupContext::default();
            let file_node = root
                .lookup_child(current_task, &mut context, "file".into())
                .expect("lookup failed");

            // O_SYNC triggers remote sync on non-zero write, skips 0-byte write, and close does
            // not trigger extra Clone + Close.
            let file = file_node
                .open(current_task, OpenFlags::RDWR | OpenFlags::SYNC)
                .expect("open failed");
            file.write(current_task, &mut VecInputBuffer::new(&[])).expect("0-byte write failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 0);

            file.write(current_task, &mut VecInputBuffer::new(b"hello")).expect("write failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 1);
            let fd = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");
            current_task.files().close(fd).expect("close failed");
            current_task.trigger_delayed_releaser();
            assert_eq!(state.clone_count.load(Ordering::SeqCst), 0);
            assert_eq!(state.close_count.load(Ordering::SeqCst), 0);

            // O_DSYNC also triggers remote sync on non-zero write without close-time Clone + Close.
            let file = file_node
                .open(current_task, OpenFlags::RDWR | OpenFlags::DSYNC)
                .expect("open failed");
            file.write(current_task, &mut VecInputBuffer::new(b"world")).expect("write failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 2);
            let fd = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");
            current_task.files().close(fd).expect("close failed");
            current_task.trigger_delayed_releaser();
            assert_eq!(state.clone_count.load(Ordering::SeqCst), 0);
            assert_eq!(state.close_count.load(Ordering::SeqCst), 0);

            // Regular write without O_SYNC / O_DSYNC does not trigger sync or close-time flush.
            let file = file_node.open(current_task, OpenFlags::RDWR).expect("open failed");
            file.write(current_task, &mut VecInputBuffer::new(b"plain")).expect("write failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 2);
            let fd = current_task.add_file(file, FdFlags::empty()).expect("add_file failed");
            current_task.files().close(fd).expect("close failed");
            current_task.trigger_delayed_releaser();
            assert_eq!(state.clone_count.load(Ordering::SeqCst), 0);
            assert_eq!(state.close_count.load(Ordering::SeqCst), 0);

            // Explicit fsync(2) / fdatasync(2) on a plain file still trigger remote sync.
            let file = file_node.open(current_task, OpenFlags::RDWR).expect("open failed");
            file.write(current_task, &mut VecInputBuffer::new(b"sync")).expect("write failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 2);
            file.sync(current_task).expect("sync failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 3);
            file.data_sync(current_task).expect("data_sync failed");
            assert_eq!(state.sync_count.load(Ordering::SeqCst), 4);
        })
        .await;

        server_task.await;
    }

    #[derive(Clone, Default)]
    struct MockSyncDirectory;

    impl SyncIoDirectory for MockSyncDirectory {
        fn seek(&self, _new_index: u64) -> Result<u64, zx::Status> {
            Ok(0)
        }
        fn readdir<B, S: FnMut(u64, fio::DirentType, &[u8]) -> ControlFlow<B, ()>>(
            &self,
            _sink: S,
        ) -> Result<Option<B>, zx::Status> {
            Ok(None)
        }
        fn sync(&self) -> Result<(), zx::Status> {
            Ok(())
        }
    }

    #[derive(Clone, Default)]
    struct MockSyncIo {
        id: u64,
    }

    impl SyncIo for MockSyncIo {
        type Directory = MockSyncDirectory;

        fn attr_get(
            &self,
            _query: fio::NodeAttributesQuery,
        ) -> Result<(fio::MutableNodeAttributes, fio::ImmutableNodeAttributes), zx::Status>
        {
            Ok((
                fio::MutableNodeAttributes {
                    mode: Some(FileMode::IFDIR.bits() | 0o755),
                    ..Default::default()
                },
                fio::ImmutableNodeAttributes {
                    id: Some(self.id),
                    protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                    ..Default::default()
                },
            ))
        }

        fn attr_set(&self, _attributes: fio::MutableNodeAttributes) -> Result<(), zx::Status> {
            Ok(())
        }

        fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
            Ok(fio::FilesystemInfo {
                total_bytes: 1024 * 1024,
                used_bytes: 4096,
                total_nodes: 1000,
                used_nodes: 10,
                free_shared_pool_bytes: 0,
                fs_id: 42,
                block_size: 4096,
                max_filename_size: 255,
                fs_type: fidl_fuchsia_fs::VfsType::Fxfs.into_primitive(),
                padding: 0,
                name: [0; 32],
            })
        }

        fn open<F: sync_io_client::Factory<Self>>(
            &self,
            _path: &str,
            _flags: fio::Flags,
            _attributes: Option<fio::MutableNodeAttributes>,
            _query: fio::NodeAttributesQuery,
            factory: F,
        ) -> Result<F::Result, zx::Status> {
            Ok(factory.create_directory(
                MockSyncIo { id: self.id },
                fio::DirectoryInfo {
                    attributes: Some(fio::NodeAttributes2 {
                        mutable_attributes: fio::MutableNodeAttributes {
                            mode: Some(FileMode::IFDIR.bits() | 0o755),
                            ..Default::default()
                        },
                        immutable_attributes: fio::ImmutableNodeAttributes {
                            id: Some(self.id),
                            protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                            ..Default::default()
                        },
                    }),
                    ..Default::default()
                },
            ))
        }

        fn open_pipelined<F: sync_io_client::Factory<Self>>(
            &self,
            _paths: &[&str],
            _flags: fio::Flags,
            _query: fio::NodeAttributesQuery,
            _create_factory: impl FnMut() -> F,
        ) -> impl Iterator<Item = Result<F::Result, zx::Status>> {
            std::iter::empty()
        }

        fn link_into(&self, _target_dir: &Self, _name: &str) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn unlink(&self, _name: &str, _flags: fio::UnlinkFlags) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn rename(
            &self,
            _old_path: &str,
            _new_dir: &Self,
            _new_path: &str,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn create_symlink(&self, _name: &str, _target: &[u8]) -> Result<Self, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn read_partial(&self, _offset: u64, _max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn write(&self, _offset: u64, _data: &[u8]) -> Result<usize, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn supports_vectored(&self) -> bool {
            false
        }

        unsafe fn readv(
            &self,
            _offset: u64,
            _iovecs: &mut [zx::sys::zx_iovec_t],
        ) -> Result<usize, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn writev(
            &self,
            _offset: u64,
            _iovecs: &[zx::sys::zx_iovec_t],
        ) -> Result<usize, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn vmo_get(&self, _flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn sync(&self) -> Result<(), zx::Status> {
            Ok(())
        }

        fn enable_verity(
            &self,
            _descriptor: &zxio_fsverity_descriptor_t,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn allocate(
            &self,
            _offset: u64,
            _length: u64,
            _mode: syncio::AllocateMode,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn xattr_get(&self, _name: &[u8]) -> Result<Vec<u8>, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn xattr_set(
            &self,
            _name: &[u8],
            _value: &[u8],
            _mode: syncio::XattrSetMode,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn xattr_remove(&self, _name: &[u8]) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn xattr_list(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
            Ok(vec![])
        }

        fn open_directory(&self) -> Result<Self::Directory, zx::Status> {
            Ok(MockSyncDirectory)
        }
    }

    async fn assert_dir_open_readable(dir_proxy: &fio::DirectoryProxy, path: &str) {
        let (child_ro, child_ro_server) = fidl::endpoints::create_proxy::<fio::FileMarker>();
        dir_proxy
            .open(
                path,
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
                &fio::Options::default(),
                child_ro_server.into_channel(),
            )
            .expect("open readable child fidl");
        assert!(
            child_ro
                .get_attributes(fio::NodeAttributesQuery::MODE)
                .await
                .expect("child get_attributes fidl")
                .is_ok()
        );
        let _ = child_ro.close().await;
    }

    async fn assert_dir_open_denied(
        dir_proxy: &fio::DirectoryProxy,
        path: &str,
        flags: fio::Flags,
    ) {
        let (node_proxy, node_server) = fidl::endpoints::create_proxy::<fio::NodeMarker>();
        dir_proxy
            .open(
                path,
                flags | fio::Flags::FLAG_SEND_REPRESENTATION,
                &fio::Options::default(),
                node_server.into_channel(),
            )
            .expect("open disallowed child fidl");
        let mut events = node_proxy.take_event_stream();
        let err = events.next().await.expect("event").expect_err("expected epitaph");
        assert!(
            matches!(
                err,
                fidl::Error::ClientChannelClosed {
                    epitaph: fidl::Epitaph::Explicit(Err(zx::Status::ACCESS_DENIED)),
                    ..
                }
            ),
            "expected ACCESS_DENIED for open({path:?}, {flags:?}), got {err:?}"
        );
    }

    async fn assert_dir_to_handle_is_read_only(
        current_task: &CurrentTask,
        dir_file: &FileObject,
        expected_child: Option<&str>,
    ) {
        let unlink_name = expected_child.unwrap_or("nonexistent");
        let handle = dir_file.to_handle(current_task).expect("to_handle failed").expect("handle");
        let dir_proxy = ClientEnd::<fio::DirectoryMarker>::new(handle.into()).into_proxy();
        assert!(
            dir_proxy
                .get_attributes(fio::NodeAttributesQuery::MODE)
                .await
                .expect("get_attributes fidl")
                .is_ok()
        );
        if let Some(child_name) = expected_child {
            assert!(
                fuchsia_fs::directory::dir_contains(&dir_proxy, child_name)
                    .await
                    .expect("dir_contains")
            );
            assert_dir_open_readable(&dir_proxy, child_name).await;

            for disallowed_flags in [
                fio::PERM_WRITABLE | fio::Flags::PROTOCOL_FILE,
                fio::Flags::PERM_UPDATE_ATTRIBUTES | fio::Flags::PROTOCOL_FILE,
            ] {
                assert_dir_open_denied(&dir_proxy, child_name, disallowed_flags).await;
            }
        }
        assert_dir_open_denied(
            &dir_proxy,
            "new_child",
            fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE | fio::Flags::FLAG_MUST_CREATE,
        )
        .await;
        assert_eq!(
            dir_proxy
                .update_attributes(&fio::MutableNodeAttributes {
                    mode: Some(0o700),
                    ..Default::default()
                })
                .await
                .expect("update_attributes fidl")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::BAD_HANDLE)
        );
        assert_eq!(
            dir_proxy
                .unlink(unlink_name, &fio::UnlinkOptions::default())
                .await
                .expect("unlink fidl")
                .map_err(zx::Status::err_from_raw),
            Err(zx::Status::ACCESS_DENIED)
        );
        let _ = dir_proxy.close().await;
        drop(dir_proxy);
    }

    #[::fuchsia::test]
    async fn test_remote_fs_new_with_mock_sync_io() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let mock_io = MockSyncIo { id: 1001 };
            let (remotefs, root_node, info, node_id) = RemoteFs::new_with_io(
                mock_io,
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                &FileSystemOptions::default(),
                "mock_remotefs",
            )
            .expect("new_with_io failed");
            assert_eq!(node_id, 1001);
            assert!(remotefs.use_remote_ids());
            assert_eq!(remotefs.name(), "mock_remotefs");

            let fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                remotefs,
                FileSystemOptions::default(),
            )
            .expect("FileSystem::new failed");
            fs.create_root_with_info(node_id, root_node, info);

            let root_entry = fs.root();
            let file =
                root_entry.open_anonymous(&current_task, OpenFlags::RDONLY).expect("open failed");
            let stat = fs.statfs(&current_task).expect("statfs failed");
            assert_eq!(stat.f_bsize as u64, 4096);
            assert_eq!(stat.f_blocks, 256); // 1024 * 1024 / 4096

            // Check to_handle serves the directory read-only.
            assert_dir_to_handle_is_read_only(&current_task, &file, None).await;
        })
        .await;
    }

    /// Runs `TestFixture` on a dedicated `LocalExecutor` thread so `file_server` handlers (which
    /// run on `kernel.kthreads.ehandle()`, the test's `LocalExecutor`) cannot deadlock against
    /// in-process Fxfs.
    async fn start_remote_fixture(create_child: bool) -> (zx::Channel, impl FnOnce()) {
        let (ready_tx, ready_rx) = futures::channel::oneshot::channel();
        let (shutdown_tx, shutdown_rx) = futures::channel::oneshot::channel();
        let thread = std::thread::spawn(move || {
            let mut executor = fasync::LocalExecutor::default();
            executor.run_singlethreaded(async move {
                let fixture = TestFixture::new().await;
                if create_child {
                    let child_proxy = fuchsia_fs::directory::open_file(
                        fixture.root(),
                        "child",
                        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::FLAG_MUST_CREATE,
                    )
                    .await
                    .expect("create child");
                    child_proxy.close().await.expect("close fidl").expect("close");
                    drop(child_proxy);
                }
                let (server, client) = zx::Channel::create();
                fixture.root().clone(server.into()).expect("clone failed");
                ready_tx.send(client).expect("send root client");
                let _ = shutdown_rx.await;
                fixture.close().await;
            });
        });
        let root_client = ready_rx.await.expect("fixture ready");
        let close = move || {
            let _ = shutdown_tx.send(());
            thread.join().expect("fixture thread join");
        };
        (root_client, close)
    }

    #[::fuchsia::test]
    async fn test_remote_directory_to_handle_is_read_only() {
        let (client, close_fixture) = start_remote_fixture(false).await;

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("new_fs failed");
            let ns = Namespace::new(fs);
            let root = ns.root();
            root.create_node(
                &current_task,
                "child".into(),
                FileMode::IFREG | FileMode::from_bits(0o644),
                DeviceId::NONE,
            )
            .expect("create_node child failed");
            root.create_node(
                &current_task,
                "restricted".into(),
                FileMode::IFREG | FileMode::from_bits(0o600),
                DeviceId::NONE,
            )
            .expect("create_node restricted failed");

            let dir_file =
                root.open(&current_task, OpenFlags::RDONLY | OpenFlags::DIRECTORY).expect("open");
            assert_dir_to_handle_is_read_only(&current_task, &dir_file, Some("child")).await;

            // Verify `to_handle` enforces the caller's Starnix credentials rather than root:
            // under an unprivileged UID, opening the `0o644` child succeeds while opening the
            // root-owned `0o600` child fails with `ACCESS_DENIED`.
            current_task.set_creds(Credentials::with_ids(1000, 1000));
            let handle =
                dir_file.to_handle(&current_task).expect("unprivileged to_handle").expect("handle");
            let unpriv_proxy = ClientEnd::<fio::DirectoryMarker>::new(handle.into()).into_proxy();
            assert_dir_open_readable(&unpriv_proxy, "child").await;
            assert_dir_open_denied(
                &unpriv_proxy,
                "restricted",
                fio::PERM_READABLE | fio::Flags::PROTOCOL_FILE,
            )
            .await;
            let _ = unpriv_proxy.close().await;
            drop(unpriv_proxy);
        })
        .await;

        close_fixture();
    }

    #[::fuchsia::test]
    async fn test_new_remote_file_rdwr_directory_to_handle_is_read_only() {
        let (client, close_fixture) = start_remote_fixture(true).await;

        spawn_kernel_and_run(async move |current_task| {
            let dir_file = new_remote_file(&current_task, client.into(), OpenFlags::RDWR)
                .expect("new_remote_file failed");
            assert!(dir_file.flags().can_write());
            assert_dir_to_handle_is_read_only(&current_task, &dir_file, Some("child")).await;
        })
        .await;

        close_fixture();
    }

    #[::fuchsia::test]
    async fn test_get_memory_cached_across_opens_and_exec() {
        MockRemoteFs::default()
            .run_test(async |current_task, state, root| {
                let file_node = root
                    .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                    .expect("lookup failed");

                let file1 = file_node.open(current_task, OpenFlags::RDONLY).expect("open 1 failed");
                assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 0);

                let ro_mem1 = file1
                    .get_memory(current_task, None, ProtectionFlags::READ)
                    .expect("get_memory READ failed");
                assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);

                // Requesting READ | EXEC should derive the executable VMO from the cached READ VMO
                // without making another GetBackingMemory FIDL call.
                let rx_mem1 = file1
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .expect("get_memory READ|EXEC failed");
                assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);
                assert!(rx_mem1.get_rights().contains(zx::Rights::EXECUTE));
                assert!(!rx_mem1.get_rights().contains(zx::Rights::WRITE));
                assert_eq!(ro_mem1.get_koid(), rx_mem1.get_koid());

                drop(file1);

                // Opening the same file node again reuses the cached VMOs while live refs remain.
                let file2 = file_node.open(current_task, OpenFlags::RDONLY).expect("open 2 failed");
                let ro_mem2 = file2
                    .get_memory(current_task, None, ProtectionFlags::READ)
                    .expect("get_memory READ 2 failed");
                let rx_mem2 = file2
                    .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                    .expect("get_memory READ|EXEC 2 failed");
                assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);
                assert!(Arc::ptr_eq(&ro_mem1, &ro_mem2));
                assert!(Arc::ptr_eq(&rx_mem1, &rx_mem2));
            })
            .await;
    }

    fn mock_fetch_memory(
        parent_vmo: &zx::Vmo,
        fetch_count: &AtomicUsize,
        strip_duplicate: bool,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        fetch_count.fetch_add(1, Ordering::SeqCst);
        let child = parent_vmo
            .create_child(zx::VmoChildOptions::REFERENCE, 0, 0)
            .expect("create_child failed");
        let mut rights = zx::Rights::VMO_DEFAULT;
        if !prot.contains(ProtectionFlags::WRITE) {
            rights.remove(zx::Rights::WRITE);
        }
        if strip_duplicate {
            rights.remove(zx::Rights::DUPLICATE);
        }
        let mut vmo = child.replace_handle(rights).expect("replace_handle failed");
        if prot.contains(ProtectionFlags::EXEC) {
            vmo = vmo.replace_as_executable(&VMEX_RESOURCE).expect("replace_as_executable failed");
        }
        Ok(Arc::new(MemoryObject::from(vmo)))
    }

    #[test]
    fn test_remote_memory_cache_exec_first_derives_read_only() {
        let parent_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let fetch_count = AtomicUsize::new(0);
        let cache = RemoteMemoryCache::default();
        let fetch = |prot| mock_fetch_memory(&parent_vmo, &fetch_count, false, prot);

        // With no cached READ VMO to derive from, READ | EXEC is fetched directly.
        let rx_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert!(rx_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(!rx_mem.get_rights().contains(zx::Rights::WRITE));

        // Requesting READ while READ | EXEC is live derives a non-executable handle sharing the
        // same VMO KOID without a second fetch.
        let ro_mem =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert!(!ro_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(!ro_mem.get_rights().contains(zx::Rights::WRITE));
        assert_eq!(ro_mem.get_koid(), rx_mem.get_koid());

        let rx_mem2 = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC 2 failed");
        let ro_mem2 =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ 2 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert!(Arc::ptr_eq(&rx_mem, &rx_mem2));
        assert!(Arc::ptr_eq(&ro_mem, &ro_mem2));
    }

    #[test]
    fn test_remote_memory_cache_weak_releases_idle_vmo() {
        let parent_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let fetch_count = AtomicUsize::new(0);
        let cache = RemoteMemoryCache::default();
        let fetch = |prot| mock_fetch_memory(&parent_vmo, &fetch_count, false, prot);

        let ro_mem =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ failed");
        let rx_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert_eq!(ro_mem.get_koid(), rx_mem.get_koid());
        assert_eq!(parent_vmo.info().unwrap().num_children, 1);

        // Dropping READ while READ | EXEC stays live keeps the VMO alive, and a new READ request
        // derives from the live READ | EXEC handle with the same KOID.
        let live_koid = rx_mem.get_koid();
        drop(ro_mem);
        let ro_mem2 =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ 2 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 1);
        assert_eq!(ro_mem2.get_koid(), live_koid);
        assert!(!ro_mem2.get_rights().contains(zx::Rights::EXECUTE));

        // Dropping all live handles releases the child VMO immediately.
        drop((rx_mem, ro_mem2));
        assert_eq!(parent_vmo.info().unwrap().num_children, 0);
        assert_eq!(
            parent_vmo
                .wait_one(zx::Signals::VMO_ZERO_CHILDREN, zx::MonotonicInstant::INFINITE_PAST)
                .to_result(),
            Ok(zx::Signals::VMO_ZERO_CHILDREN)
        );

        // A subsequent request fetches a fresh VMO, which also drops on release.
        let ro_mem3 =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ 3 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert_eq!(parent_vmo.info().unwrap().num_children, 1);
        drop(ro_mem3);
        assert_eq!(parent_vmo.info().unwrap().num_children, 0);
    }

    #[test]
    fn test_remote_memory_cache_without_duplicate_right_falls_back_to_fetch() {
        let parent_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let fetch_count = AtomicUsize::new(0);
        let cache = RemoteMemoryCache::default();
        let fetch = |prot| mock_fetch_memory(&parent_vmo, &fetch_count, true, prot);

        // READ then READ | EXEC without ZX_RIGHT_DUPLICATE falls back to a second fetch.
        let ro_mem =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ failed");
        let rx_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert!(!ro_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(rx_mem.get_rights().contains(zx::Rights::EXECUTE));

        // Both slots still hit while live.
        let ro_mem2 =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ 2 failed");
        let rx_mem2 = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC 2 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert!(Arc::ptr_eq(&ro_mem, &ro_mem2));
        assert!(Arc::ptr_eq(&rx_mem, &rx_mem2));

        drop((ro_mem, ro_mem2, rx_mem, rx_mem2));

        // READ | EXEC then READ without ZX_RIGHT_DUPLICATE also falls back cleanly.
        let rx_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC 3 failed");
        let ro_mem =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ 3 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 4);
        assert!(rx_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(!ro_mem.get_rights().contains(zx::Rights::EXECUTE));
    }

    #[test]
    fn test_remote_memory_cache_concurrent_cold_miss_races() {
        let race = |cache: &RemoteMemoryCache,
                    parent_vmo: &zx::Vmo,
                    fetch_count: &AtomicUsize,
                    strip_duplicate: bool,
                    prot_a: ProtectionFlags,
                    prot_b: ProtectionFlags| {
            let barrier = Barrier::new(2);
            std::thread::scope(|s| {
                let b = s.spawn(|| {
                    cache
                        .get_or_init(prot_b, |p| {
                            barrier.wait();
                            mock_fetch_memory(parent_vmo, fetch_count, strip_duplicate, p)
                        })
                        .expect("concurrent get_or_init failed")
                });
                let a = cache
                    .get_or_init(prot_a, |p| {
                        barrier.wait();
                        mock_fetch_memory(parent_vmo, fetch_count, strip_duplicate, p)
                    })
                    .expect("get_or_init failed");
                (a, b.join().unwrap())
            })
        };

        // Cross-slot (READ vs READ | EXEC) and same-slot (READ vs READ) cold-miss races must
        // converge on a single VMO KOID and discard the losing child VMO.
        let parent_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let fetch_count = AtomicUsize::new(0);
        let cache = RemoteMemoryCache::default();

        let (ro_mem, rx_mem) = race(
            &cache,
            &parent_vmo,
            &fetch_count,
            false,
            ProtectionFlags::READ,
            ProtectionFlags::READ | ProtectionFlags::EXEC,
        );
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert_eq!(ro_mem.get_koid(), rx_mem.get_koid());
        assert!(!ro_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(rx_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert_eq!(parent_vmo.info().unwrap().num_children, 1);
        drop((ro_mem, rx_mem));
        assert_eq!(parent_vmo.info().unwrap().num_children, 0);

        let (ro_a, ro_b) = race(
            &cache,
            &parent_vmo,
            &fetch_count,
            false,
            ProtectionFlags::READ,
            ProtectionFlags::READ,
        );
        assert_eq!(fetch_count.load(Ordering::SeqCst), 4);
        assert!(Arc::ptr_eq(&ro_a, &ro_b));
        assert_eq!(parent_vmo.info().unwrap().num_children, 1);
        drop((ro_a, ro_b));
        assert_eq!(parent_vmo.info().unwrap().num_children, 0);

        // Cross-slot cold-miss race without ZX_RIGHT_DUPLICATE falls back cleanly without looping.
        let fetch_count = AtomicUsize::new(0);
        let (ro_mem, rx_mem) = race(
            &cache,
            &parent_vmo,
            &fetch_count,
            true,
            ProtectionFlags::READ,
            ProtectionFlags::READ | ProtectionFlags::EXEC,
        );
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert!(!ro_mem.get_rights().contains(zx::Rights::EXECUTE));
        assert!(rx_mem.get_rights().contains(zx::Rights::EXECUTE));
        drop((ro_mem, rx_mem));
        assert_eq!(parent_vmo.info().unwrap().num_children, 0);
    }

    #[test]
    fn test_remote_memory_cache_uncached_prot_bypasses_cache() {
        let parent_vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let fetch_count = AtomicUsize::new(0);
        let cache = RemoteMemoryCache::default();
        let fetch = |prot| mock_fetch_memory(&parent_vmo, &fetch_count, false, prot);

        // Uncached protection flags bypass the cache and must not populate either weak slot.
        let rw_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::WRITE, fetch)
            .expect("get_or_init READ|WRITE failed");
        let empty_mem =
            cache.get_or_init(ProtectionFlags::empty(), fetch).expect("get_or_init empty failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 2);
        assert_ne!(rw_mem.get_koid(), empty_mem.get_koid());

        let ro_mem =
            cache.get_or_init(ProtectionFlags::READ, fetch).expect("get_or_init READ failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 3);
        assert_ne!(ro_mem.get_koid(), rw_mem.get_koid());
        assert_ne!(ro_mem.get_koid(), empty_mem.get_koid());

        let rx_mem = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::EXEC, fetch)
            .expect("get_or_init READ|EXEC failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 3);
        assert_eq!(rx_mem.get_koid(), ro_mem.get_koid());

        // While both weak slots are live, uncached flags must still call fetch and must not
        // return either cached handle.
        let rw_mem2 = cache
            .get_or_init(ProtectionFlags::READ | ProtectionFlags::WRITE, fetch)
            .expect("get_or_init READ|WRITE 2 failed");
        let empty_mem2 =
            cache.get_or_init(ProtectionFlags::empty(), fetch).expect("get_or_init empty 2 failed");
        assert_eq!(fetch_count.load(Ordering::SeqCst), 5);
        assert_ne!(rw_mem2.get_koid(), ro_mem.get_koid());
        assert_ne!(empty_mem2.get_koid(), ro_mem.get_koid());
    }

    #[::fuchsia::test]
    async fn test_get_memory_mprotect_exec_preserves_koid() {
        MockRemoteFs {
            backing_memory_parent_vmo: Some(
                zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed"),
            ),
            ..MockRemoteFs::default()
        }
        .run_test(async |current_task, state, root| {
            let parent_vmo = state.backing_memory_parent_vmo.as_ref().unwrap();
            let file = root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup failed")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open failed");
            let mm = current_task.mm().expect("missing mm");
            let page_size = *PAGE_SIZE as usize;

            let addr1 = file
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                )
                .expect("mmap 1 failed");
            let koid1 = mm.get_mapping_memory(addr1, ProtectionFlags::READ).unwrap().0.get_koid();
            assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);

            // Upgrading to executable via mprotect must retain the probed executable handle in the
            // mapping so the weak cache slot stays alive for concurrent mappings.
            mm.protect(
                current_task,
                addr1,
                page_size,
                ProtectionFlags::READ | ProtectionFlags::EXEC,
            )
            .expect("mprotect failed");
            assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);

            let addr2 = file
                .mmap(
                    current_task,
                    DesiredAddress::Any,
                    0,
                    page_size,
                    ProtectionFlags::READ,
                    MappingOptions::SHARED,
                )
                .expect("mmap 2 failed");
            let koid2 = mm.get_mapping_memory(addr2, ProtectionFlags::READ).unwrap().0.get_koid();
            assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);
            assert_eq!(koid1, koid2);
            assert_eq!(parent_vmo.info().unwrap().num_children, 1);

            mm.unmap(addr1, page_size).expect("unmap 1 failed");
            mm.unmap(addr2, page_size).expect("unmap 2 failed");
            assert_eq!(parent_vmo.info().unwrap().num_children, 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remote_special_node_discards_stream() {
        let vmo = zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed");
        let server_stream = zx::Stream::create(
            zx::StreamOptions::MODE_READ | zx::StreamOptions::MODE_WRITE,
            &vmo,
            0,
        )
        .expect("Stream::create failed");
        MockRemoteFs { file_stream: Some(server_stream), ..MockRemoteFs::default() }
            .run_test(async |current_task, state, root| {
                let server_stream = state.file_stream.as_ref().unwrap();
                assert_eq!(server_stream.count_info().unwrap().handle_count, 1);

                // Creating a special node via mknod (Factory::create_file for a special mode)
                // must discard the duplicated stream handle.
                let created_fifo = root
                    .create_node(
                        current_task,
                        "created_fifo".into(),
                        mode!(IFIFO, 0o666),
                        DeviceId::NONE,
                    )
                    .expect("create_node failed");
                assert!(created_fifo.entry.node.is_fifo());
                assert_eq!(server_stream.count_info().unwrap().handle_count, 1);

                // Looking up an existing special node (LookupFactory::create_file) must also
                // discard the duplicated stream handle.
                let mut context = LookupContext::default();
                let looked_up_fifo = root
                    .lookup_child(current_task, &mut context, "fifo".into())
                    .expect("lookup fifo failed");
                assert!(looked_up_fifo.entry.node.is_fifo());
                assert_eq!(server_stream.count_info().unwrap().handle_count, 1);

                // Contrast with a regular file, which retains its duplicated stream handle.
                let mut context = LookupContext::default();
                let regular_file = root
                    .lookup_child(current_task, &mut context, "file".into())
                    .expect("lookup file failed");
                assert!(regular_file.entry.node.is_reg());
                assert_eq!(server_stream.count_info().unwrap().handle_count, 2);
            })
            .await;
    }

    #[::fuchsia::test]
    async fn test_enable_fsverity_after_releasing_cached_vmos() {
        MockRemoteFs {
            backing_memory_parent_vmo: Some(
                zx::Vmo::create(*PAGE_SIZE).expect("Vmo::create failed"),
            ),
            file_size: AtomicUsize::new(*PAGE_SIZE as usize),
            ..MockRemoteFs::default()
        }
        .run_test(async |current_task, state, root| {
            let parent_vmo = state.backing_memory_parent_vmo.as_ref().unwrap();
            let file = root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup failed")
                .open(current_task, OpenFlags::RDONLY)
                .expect("open failed");

            let enable_arg = fsverity_enable_arg {
                version: 1,
                hash_algorithm: FS_VERITY_HASH_ALG_SHA256,
                block_size: 4096,
                ..Default::default()
            };
            let arg_addr = map_object_anywhere(current_task, &enable_arg);

            let ro_mem =
                file.get_memory(current_task, None, ProtectionFlags::READ).expect("get_memory ro");
            let rx_mem = file
                .get_memory(current_task, None, ProtectionFlags::READ | ProtectionFlags::EXEC)
                .expect("get_memory rx");
            assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 1);
            assert_eq!(parent_vmo.info().unwrap().num_children, 1);

            // While a caller still holds an active mapping reference, `num_children > 0` so the
            // server rejects `EnableVerity` with `UNAVAILABLE` (mapped to `EBUSY`).
            let err = file
                .ioctl(current_task, FS_IOC_ENABLE_VERITY, arg_addr.into())
                .expect_err("EnableVerity should fail while VMO is actively held");
            assert_eq!(err, errno!(EBUSY));
            assert_matches!(*file.node().fsverity.lock(), FsVerityState::None);

            // Dropping all live mapping references releases the weak cache's child VMO
            // synchronously (`num_children == 0`), allowing `EnableVerity` to succeed and ensuring
            // subsequent `get_memory` calls fetch a fresh post-verity VMO.
            drop((ro_mem, rx_mem));
            assert_eq!(parent_vmo.info().unwrap().num_children, 0);

            file.ioctl(current_task, FS_IOC_ENABLE_VERITY, arg_addr.into())
                .expect("FS_IOC_ENABLE_VERITY failed after releasing mappings");
            assert_matches!(*file.node().fsverity.lock(), FsVerityState::FsVerity);

            let _post_verity_mem = file
                .get_memory(current_task, None, ProtectionFlags::READ)
                .expect("post-verity get_memory failed");
            assert_eq!(state.get_backing_memory_count.load(Ordering::SeqCst), 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_fsverity_after_mmap_and_munmap() {
        let fixture = TestFixture::new().await;
        let (server, client) = zx::Channel::create();
        fixture.root().clone(server.into()).expect("clone failed");

        const MODE: FileMode = FileMode::from_bits(FileMode::IFREG.bits() | 0o644);

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
            let fs = RemoteFs::new_fs(
                &kernel,
                client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                rights,
            )
            .expect("new_fs failed");
            let ns: Arc<Namespace> = Namespace::new(fs);
            current_task.fs().set_umask(FileMode::from_bits(0));

            let child = ns
                .root()
                .create_node(&current_task, "verity_mapped".into(), MODE, DeviceId::NONE)
                .expect("create_node failed");

            let writable_file =
                child.open(&current_task, OpenFlags::RDWR).expect("open RDWR failed");
            let data = vec![0x5Au8; 8192];
            assert_eq!(
                writable_file
                    .write(&current_task, &mut VecInputBuffer::new(&data))
                    .expect("write failed"),
                data.len()
            );
            drop(writable_file);
            current_task.trigger_delayed_releaser();

            let ro_file = child.open(&current_task, OpenFlags::RDONLY).expect("open RDONLY failed");

            // Map and read via both `MAP_PRIVATE` and `MAP_SHARED` with both `READ` and
            // `READ | EXEC` protections, then unmap all mappings before enabling fs-verity.
            for prot in [ProtectionFlags::READ, ProtectionFlags::READ | ProtectionFlags::EXEC] {
                for options in [MappingOptions::empty(), MappingOptions::SHARED] {
                    let addr = ro_file
                        .mmap(&current_task, DesiredAddress::Any, 0, data.len(), prot, options)
                        .expect("pre-verity mmap failed");
                    let mapped_bytes = current_task
                        .read_memory_to_vec(addr, data.len())
                        .expect("read pre-verity mapping failed");
                    assert_eq!(mapped_bytes, data);
                    current_task.mm().unwrap().unmap(addr, data.len()).expect("unmap failed");
                }
            }

            let enable_arg = fsverity_enable_arg {
                version: 1,
                hash_algorithm: FS_VERITY_HASH_ALG_SHA256,
                block_size: 4096,
                ..Default::default()
            };
            let arg_addr = map_object_anywhere(&current_task, &enable_arg);
            ro_file
                .ioctl(&current_task, FS_IOC_ENABLE_VERITY, arg_addr.into())
                .expect("FS_IOC_ENABLE_VERITY after munmap failed");

            let mut read_buf = VecOutputBuffer::new(data.len());
            assert_eq!(ro_file.read(&current_task, &mut read_buf).expect("read"), data.len());
            assert_eq!(read_buf.data(), &data[..]);

            for prot in [ProtectionFlags::READ, ProtectionFlags::READ | ProtectionFlags::EXEC] {
                let post_addr = ro_file
                    .mmap(
                        &current_task,
                        DesiredAddress::Any,
                        0,
                        data.len(),
                        prot,
                        MappingOptions::SHARED,
                    )
                    .expect("post-verity mmap failed");
                let post_bytes = current_task
                    .read_memory_to_vec(post_addr, data.len())
                    .expect("read post-verity mapping failed");
                assert_eq!(post_bytes, data);
                current_task.mm().unwrap().unmap(post_addr, data.len()).expect("post-verity unmap");
            }
        })
        .await;

        fixture.close().await;
    }

    const ZERO_IFMT_MODE: u32 = 0x01a4;
    const INVALID_IFMT_MODE: u32 = 0x31a4;
    const UPPER_BITS_FILE_MODE: u32 = 0x1_0000 | mode!(IFREG, 0o644).bits();
    const UPPER_BITS_DIR_MODE: u32 = 0x1_0000 | mode!(IFDIR, 0o755).bits();
    const HIGH_BIT_FILE_MODE: u32 = 0x8000_0000 | mode!(IFREG, 0o644).bits();

    #[::fuchsia::test]
    fn test_get_mode_from_fidl_validates_ifmt() {
        const VALID_TYPES: [FileMode; 7] = [
            FileMode::IFREG,
            FileMode::IFDIR,
            FileMode::IFLNK,
            FileMode::IFCHR,
            FileMode::IFBLK,
            FileMode::IFIFO,
            FileMode::IFSOCK,
        ];
        const PERMISSIONS: u32 = 0o644;

        let file_immutable = fio::ImmutableNodeAttributes {
            protocols: Some(fio::NodeProtocolKinds::FILE),
            ..Default::default()
        };

        // Check every 4-bit S_IFMT value: all 7 POSIX types succeed, and 0 plus all other
        // non-POSIX values fail with EIO.
        for ifmt_nibble in 0u32..=0xf {
            let raw_mode = (ifmt_nibble << 12) | PERMISSIONS;
            let mutable = fio::MutableNodeAttributes { mode: Some(raw_mode), ..Default::default() };
            let result = get_mode_from_fidl(
                &mutable,
                &file_immutable,
                fio::NodeProtocolKinds::FILE,
                fio::PERM_READABLE,
            );
            let expected_type = FileMode::from_bits(ifmt_nibble << 12);
            if VALID_TYPES.contains(&expected_type) {
                assert_eq!(result, Ok(FileMode::from_bits(raw_mode)));
            } else {
                assert_eq!(result, error!(EIO), "expected EIO for raw mode {raw_mode:#x}");
            }
        }

        // Zero mode with zero permissions and modes with non-zero bits above `0xffff` are rejected.
        for bad_mode in [0, UPPER_BITS_FILE_MODE, UPPER_BITS_DIR_MODE, HIGH_BIT_FILE_MODE] {
            let mutable = fio::MutableNodeAttributes { mode: Some(bad_mode), ..Default::default() };
            assert_eq!(
                get_mode_from_fidl(
                    &mutable,
                    &file_immutable,
                    fio::NodeProtocolKinds::FILE,
                    fio::PERM_READABLE,
                ),
                error!(EIO),
                "expected EIO for raw mode {bad_mode:#x}"
            );
        }

        // Conflicting peer-reported protocols are rejected with EIO.
        let no_mode = fio::MutableNodeAttributes::default();
        let dir_immutable = fio::ImmutableNodeAttributes {
            protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
            ..Default::default()
        };
        let file_and_dir_immutable = fio::ImmutableNodeAttributes {
            protocols: Some(fio::NodeProtocolKinds::FILE | fio::NodeProtocolKinds::DIRECTORY),
            ..Default::default()
        };
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &file_immutable,
                fio::NodeProtocolKinds::DIRECTORY,
                fio::PERM_READABLE,
            ),
            error!(EIO)
        );
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &dir_immutable,
                fio::NodeProtocolKinds::FILE,
                fio::PERM_READABLE,
            ),
            error!(EIO)
        );
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &file_and_dir_immutable,
                fio::NodeProtocolKinds::FILE,
                fio::PERM_READABLE,
            ),
            error!(EIO)
        );

        // When `mutable.mode` is `None`, file type is synthesized from protocols (falling back to
        // `expected_protocol` when omitted) and rights.
        let rw_rights = fio::PERM_READABLE | fio::PERM_WRITABLE;
        assert_eq!(
            get_mode_from_fidl(&no_mode, &file_immutable, fio::NodeProtocolKinds::FILE, rw_rights,),
            Ok(mode!(IFREG, 0o666))
        );
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &dir_immutable,
                fio::NodeProtocolKinds::DIRECTORY,
                fio::PERM_READABLE | fio::PERM_EXECUTABLE,
            ),
            Ok(mode!(IFDIR, 0o555))
        );
        let empty_immutable = fio::ImmutableNodeAttributes::default();
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &empty_immutable,
                fio::NodeProtocolKinds::FILE,
                fio::PERM_READABLE,
            ),
            Ok(mode!(IFREG, 0o444))
        );
        assert_eq!(
            get_mode_from_fidl(
                &no_mode,
                &empty_immutable,
                fio::NodeProtocolKinds::DIRECTORY,
                fio::PERM_READABLE | fio::PERM_EXECUTABLE,
            ),
            Ok(mode!(IFDIR, 0o555))
        );

        // Symlink protocol (explicit or via `expected_protocol` fallback) synthesizes
        // `IFLNK | ALLOW_ALL` even if `mutable.mode` is unset, non-0777, or malformed.
        let symlink_immutable = fio::ImmutableNodeAttributes {
            protocols: Some(fio::NodeProtocolKinds::SYMLINK),
            ..Default::default()
        };
        let non_0777_symlink_mutable = fio::MutableNodeAttributes {
            mode: Some(mode!(IFLNK, 0o600).bits()),
            ..Default::default()
        };
        let bad_mode_mutable =
            fio::MutableNodeAttributes { mode: Some(ZERO_IFMT_MODE), ..Default::default() };
        for immutable in [&symlink_immutable, &empty_immutable] {
            for mutable in [&no_mode, &non_0777_symlink_mutable, &bad_mode_mutable] {
                assert_eq!(
                    get_mode_from_fidl(
                        mutable,
                        immutable,
                        fio::NodeProtocolKinds::SYMLINK,
                        fio::PERM_READABLE,
                    ),
                    Ok(FileMode::IFLNK | FileMode::ALLOW_ALL)
                );
            }
        }
    }

    #[::fuchsia::test]
    async fn test_lookup_rejects_invalid_ifmt() {
        let eio_cases = vec![
            ("zero_ifmt", MockChildRepresentation::file(Some(ZERO_IFMT_MODE))),
            ("invalid_ifmt", MockChildRepresentation::file(Some(INVALID_IFMT_MODE))),
            ("upper_bits", MockChildRepresentation::file(Some(UPPER_BITS_FILE_MODE))),
            ("file_ifdir", MockChildRepresentation::file(Some(mode!(IFDIR, 0o755).bits()))),
            ("file_iflnk", MockChildRepresentation::file(Some(mode!(IFLNK, 0o777).bits()))),
            ("dir_zero_ifmt", MockChildRepresentation::dir(Some(ZERO_IFMT_MODE))),
            ("dir_invalid_ifmt", MockChildRepresentation::dir(Some(INVALID_IFMT_MODE))),
            ("dir_upper_bits", MockChildRepresentation::dir(Some(UPPER_BITS_DIR_MODE))),
            ("dir_ifreg", MockChildRepresentation::dir(Some(mode!(IFREG, 0o644).bits()))),
            ("dir_iflnk", MockChildRepresentation::dir(Some(mode!(IFLNK, 0o777).bits()))),
            ("dir_ififo", MockChildRepresentation::dir(Some(mode!(IFIFO, 0o644).bits()))),
            ("node_repr", MockChildRepresentation::node(Some(mode!(IFREG, 0o644).bits()))),
            (
                "file_dir_protocol",
                MockChildRepresentation::file_with_protocols(
                    None,
                    Some(fio::NodeProtocolKinds::DIRECTORY),
                ),
            ),
            (
                "file_symlink_protocol",
                MockChildRepresentation::file_with_protocols(
                    None,
                    Some(fio::NodeProtocolKinds::SYMLINK),
                ),
            ),
            (
                "file_fifo_symlink_protocol",
                MockChildRepresentation::file_with_protocols(
                    Some(mode!(IFIFO, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::SYMLINK),
                ),
            ),
            (
                "file_file_and_dir_protocol",
                MockChildRepresentation::file_with_protocols(
                    Some(mode!(IFREG, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::FILE | fio::NodeProtocolKinds::DIRECTORY),
                ),
            ),
            (
                "dir_file_protocol",
                MockChildRepresentation::dir_with_protocols(
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::FILE),
                ),
            ),
            (
                "dir_dir_and_file_protocol",
                MockChildRepresentation::dir_with_protocols(
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::DIRECTORY | fio::NodeProtocolKinds::FILE),
                ),
            ),
            (
                "dir_dir_and_symlink_protocol",
                MockChildRepresentation::dir_with_protocols(
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::DIRECTORY | fio::NodeProtocolKinds::SYMLINK),
                ),
            ),
            (
                "symlink_file_protocol_ifreg",
                MockChildRepresentation::symlink(
                    Some(mode!(IFREG, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::FILE),
                ),
            ),
            (
                "symlink_file_and_symlink_protocol",
                MockChildRepresentation::symlink(
                    None,
                    Some(fio::NodeProtocolKinds::SYMLINK | fio::NodeProtocolKinds::FILE),
                ),
            ),
            (
                "symlink_dir_and_symlink_protocol",
                MockChildRepresentation::symlink(
                    None,
                    Some(fio::NodeProtocolKinds::SYMLINK | fio::NodeProtocolKinds::DIRECTORY),
                ),
            ),
        ];
        let einval_cases = vec![(
            "fifo_with_verity",
            MockChildRepresentation::File {
                mode: Some(mode!(IFIFO, 0o644).bits()),
                protocols: Some(fio::NodeProtocolKinds::FILE),
                id: None,
                verity_enabled: Some(true),
            },
        )];
        let ok_cases = vec![
            ("none_mode", MockChildRepresentation::file(None), mode!(IFREG, 0o666)),
            (
                "file_no_protocol_none_mode",
                MockChildRepresentation::file_with_protocols(None, None),
                mode!(IFREG, 0o666),
            ),
            ("dir_none_mode", MockChildRepresentation::dir(None), mode!(IFDIR, 0o666)),
            (
                "dir_no_protocol_none_mode",
                MockChildRepresentation::dir_with_protocols(None, None),
                mode!(IFDIR, 0o666),
            ),
            (
                "valid_reg",
                MockChildRepresentation::file(Some(mode!(IFREG, 0o644).bits())),
                mode!(IFREG, 0o644),
            ),
            (
                "valid_fifo",
                MockChildRepresentation::file(Some(mode!(IFIFO, 0o644).bits())),
                mode!(IFIFO, 0o644),
            ),
            (
                "valid_chr",
                MockChildRepresentation::file(Some(mode!(IFCHR, 0o666).bits())),
                mode!(IFCHR, 0o666),
            ),
            (
                "valid_blk",
                MockChildRepresentation::file(Some(mode!(IFBLK, 0o660).bits())),
                mode!(IFBLK, 0o660),
            ),
            (
                "valid_sock",
                MockChildRepresentation::file(Some(mode!(IFSOCK, 0o755).bits())),
                mode!(IFSOCK, 0o755),
            ),
            (
                "dir_valid",
                MockChildRepresentation::dir(Some(mode!(IFDIR, 0o750).bits())),
                mode!(IFDIR, 0o750),
            ),
            (
                "symlink",
                MockChildRepresentation::symlink(None, Some(fio::NodeProtocolKinds::SYMLINK)),
                FileMode::IFLNK | FileMode::ALLOW_ALL,
            ),
            (
                "symlink_no_protocol_none_mode",
                MockChildRepresentation::symlink(None, None),
                FileMode::IFLNK | FileMode::ALLOW_ALL,
            ),
            (
                "symlink_no_protocol_non_0777_mode",
                MockChildRepresentation::symlink(Some(mode!(IFLNK, 0o600).bits()), None),
                FileMode::IFLNK | FileMode::ALLOW_ALL,
            ),
            (
                "symlink_no_protocol_ifdir",
                MockChildRepresentation::symlink(Some(mode!(IFDIR, 0o755).bits()), None),
                FileMode::IFLNK | FileMode::ALLOW_ALL,
            ),
        ];

        let child_representations: BTreeMap<String, MockChildRepresentation> = eio_cases
            .iter()
            .chain(einval_cases.iter())
            .map(|(name, repr)| ((*name).to_string(), repr.clone()))
            .chain(ok_cases.iter().map(|(name, repr, _)| ((*name).to_string(), repr.clone())))
            .collect();
        let eio_names: Vec<&'static str> = eio_cases.into_iter().map(|(name, _)| name).collect();
        let einval_names: Vec<&'static str> =
            einval_cases.into_iter().map(|(name, _)| name).collect();
        let ok_expected: Vec<(&'static str, FileMode)> =
            ok_cases.into_iter().map(|(name, _, mode)| (name, mode)).collect();

        MockRemoteFs { child_representations, ..MockRemoteFs::default() }
            .run_test(async move |current_task, _state, root| {
                // Single-component and pipelined lookups returning invalid S_IFMT, upper mode
                // bits, `NodeInfo`, or a mode/protocol disagreeing with the FIDL `Representation`
                // fail cleanly with EIO.
                for name in eio_names {
                    let err = root
                        .lookup_child(
                            current_task,
                            &mut LookupContext::new(SymlinkMode::NoFollow),
                            name.into(),
                        )
                        .expect_err("lookup with invalid or mismatched mode must fail");
                    assert_eq!(err, errno!(EIO), "expected EIO for {name}");

                    let results = root.entry.get_children_pipelined(
                        current_task,
                        &root.mount,
                        &["dir".into(), name.into()],
                    );
                    assert_eq!(results.len(), 2);
                    assert!(results[0].is_ok());
                    assert_eq!(
                        results[1].as_ref().err(),
                        Some(&errno!(EIO)),
                        "expected pipelined EIO for {name}"
                    );
                }

                // fsverity must not be enabled on non-regular files (such as FIFOs).
                for name in einval_names {
                    let err = root
                        .lookup_child(current_task, &mut LookupContext::default(), name.into())
                        .expect_err("fsverity on special node must fail");
                    assert_eq!(err, errno!(EINVAL), "expected EINVAL for {name}");
                }

                // Valid POSIX modes and omitted `mode`/`protocols` matching their representations
                // succeed with the expected preserved or synthesized mode bits.
                for (name, expected_mode) in ok_expected {
                    let node = root
                        .lookup_child(
                            current_task,
                            &mut LookupContext::new(SymlinkMode::NoFollow),
                            name.into(),
                        )
                        .expect("lookup with valid attributes should succeed");
                    assert_eq!(
                        node.entry.node.info().mode,
                        expected_mode,
                        "unexpected mode for {name}"
                    );
                }
            })
            .await;
    }

    #[::fuchsia::test]
    async fn test_lookup_rejects_cached_node_ifmt_mismatch() {
        const SHARED_NODE_ID: u64 = 42;
        const SHARED_SPECIAL_NODE_ID: u64 = 43;
        let child_representations = BTreeMap::from([
            (
                "cached_reg".to_string(),
                MockChildRepresentation::file(Some(mode!(IFREG, 0o644).bits()))
                    .with_id(SHARED_NODE_ID),
            ),
            (
                "alias_dir".to_string(),
                MockChildRepresentation::dir(Some(mode!(IFDIR, 0o755).bits()))
                    .with_id(SHARED_NODE_ID),
            ),
            (
                "alias_symlink".to_string(),
                MockChildRepresentation::symlink(None, Some(fio::NodeProtocolKinds::SYMLINK))
                    .with_id(SHARED_NODE_ID),
            ),
            (
                "alias_fifo".to_string(),
                MockChildRepresentation::file(Some(mode!(IFIFO, 0o644).bits()))
                    .with_id(SHARED_NODE_ID),
            ),
            (
                "alias_reg".to_string(),
                MockChildRepresentation::file(Some(mode!(IFREG, 0o600).bits()))
                    .with_id(SHARED_NODE_ID),
            ),
            (
                "cached_fifo".to_string(),
                MockChildRepresentation::file(Some(mode!(IFIFO, 0o640).bits()))
                    .with_id(SHARED_SPECIAL_NODE_ID),
            ),
            (
                "alias_chr".to_string(),
                MockChildRepresentation::file(Some(mode!(IFCHR, 0o666).bits()))
                    .with_id(SHARED_SPECIAL_NODE_ID),
            ),
        ]);

        MockRemoteFs { use_remote_ids: true, child_representations, ..MockRemoteFs::default() }
            .run_test(async |current_task, _state, root| {
                let cached = root
                    .lookup_child(current_task, &mut LookupContext::default(), "cached_reg".into())
                    .expect("initial lookup failed");
                assert_eq!(cached.entry.node.ino, SHARED_NODE_ID);
                assert!(cached.entry.node.is_reg());
                assert_eq!(cached.entry.node.info().mode, mode!(IFREG, 0o644));

                // Looking up another entry reporting the same remote ID with a different S_IFMT
                // must fail cleanly with EIO instead of reusing or mutating the cached node.
                for name in ["alias_dir", "alias_symlink", "alias_fifo"] {
                    let err = root
                        .lookup_child(
                            current_task,
                            &mut LookupContext::new(SymlinkMode::NoFollow),
                            name.into(),
                        )
                        .expect_err("cached node S_IFMT mismatch must fail");
                    assert_eq!(err, errno!(EIO), "expected EIO for {name}");
                }
                assert_eq!(cached.entry.node.info().mode, mode!(IFREG, 0o644));

                // Looking up a hard link with the same remote ID and matching S_IFMT succeeds and
                // reuses the cached node.
                let hard_link = root
                    .lookup_child(current_task, &mut LookupContext::default(), "alias_reg".into())
                    .expect("hard link with matching S_IFMT should succeed");
                assert!(Arc::ptr_eq(&cached.entry.node, &hard_link.entry.node));

                // A cached special node (`IFIFO`) must also reject another special `S_IFMT`
                // (`IFCHR`) sharing the same remote ID without mutating its cached mode.
                let cached_fifo = root
                    .lookup_child(current_task, &mut LookupContext::default(), "cached_fifo".into())
                    .expect("initial FIFO lookup failed");
                assert_eq!(cached_fifo.entry.node.ino, SHARED_SPECIAL_NODE_ID);
                assert_eq!(cached_fifo.entry.node.info().mode, mode!(IFIFO, 0o640));

                let err = root
                    .lookup_child(current_task, &mut LookupContext::default(), "alias_chr".into())
                    .expect_err("cached special node S_IFMT mismatch must fail");
                assert_eq!(err, errno!(EIO));
                assert_eq!(cached_fifo.entry.node.info().mode, mode!(IFIFO, 0o640));
            })
            .await;
    }

    #[::fuchsia::test]
    async fn test_factory_rejects_mismatched_representations() {
        let node_repr = MockChildRepresentation::node(Some(mode!(IFDIR, 0o755).bits()));
        let dir_repr = MockChildRepresentation::dir(Some(mode!(IFDIR, 0o755).bits()));
        let reg_file_repr = MockChildRepresentation::file(Some(mode!(IFREG, 0o644).bits()));
        let special_file_repr = MockChildRepresentation::file(Some(mode!(IFIFO, 0o644).bits()));
        let chr_file_repr = MockChildRepresentation::file(Some(mode!(IFCHR, 0o666).bits()));
        let dir_mode_file_repr = MockChildRepresentation::file(Some(mode!(IFDIR, 0o755).bits()));
        let zero_ifmt_file_repr = MockChildRepresentation::file(Some(ZERO_IFMT_MODE));
        let invalid_ifmt_file_repr = MockChildRepresentation::file(Some(INVALID_IFMT_MODE));
        let upper_bits_file_repr = MockChildRepresentation::file(Some(UPPER_BITS_FILE_MODE));
        let symlink_repr =
            MockChildRepresentation::symlink(None, Some(fio::NodeProtocolKinds::SYMLINK));

        // Child creation (`mkdir`, `mknod`, `create_tmpfile`) rejects mismatched representations
        // and malformed/mismatched `FileInfo` modes with EIO.
        let reject_cases = vec![
            ("mkdir_node", mode!(IFDIR, 0o755), node_repr.clone()),
            ("mkdir_file", mode!(IFDIR, 0o755), reg_file_repr.clone()),
            ("mkdir_symlink", mode!(IFDIR, 0o755), symlink_repr.clone()),
            ("reg_node", mode!(IFREG, 0o644), node_repr.clone()),
            ("reg_dir", mode!(IFREG, 0o644), dir_repr.clone()),
            ("reg_symlink", mode!(IFREG, 0o644), symlink_repr.clone()),
            ("reg_special", mode!(IFREG, 0o644), special_file_repr.clone()),
            ("reg_ifdir_mode", mode!(IFREG, 0o644), dir_mode_file_repr.clone()),
            ("reg_zero_ifmt", mode!(IFREG, 0o644), zero_ifmt_file_repr.clone()),
            ("reg_invalid_ifmt", mode!(IFREG, 0o644), invalid_ifmt_file_repr.clone()),
            ("reg_upper_bits", mode!(IFREG, 0o644), upper_bits_file_repr.clone()),
            ("fifo_node", mode!(IFIFO, 0o644), node_repr.clone()),
            ("fifo_dir", mode!(IFIFO, 0o644), dir_repr.clone()),
            ("fifo_symlink", mode!(IFIFO, 0o644), symlink_repr.clone()),
            ("fifo_reg_mode", mode!(IFIFO, 0o644), reg_file_repr.clone()),
            ("fifo_chr_mode", mode!(IFIFO, 0o644), chr_file_repr),
            ("fifo_ifdir_mode", mode!(IFIFO, 0o644), dir_mode_file_repr.clone()),
            ("fifo_zero_ifmt", mode!(IFIFO, 0o644), zero_ifmt_file_repr.clone()),
            ("fifo_invalid_ifmt", mode!(IFIFO, 0o644), invalid_ifmt_file_repr.clone()),
            ("fifo_upper_bits", mode!(IFIFO, 0o644), upper_bits_file_repr.clone()),
        ];
        let accept_cases = vec![
            ("reg_valid", mode!(IFREG, 0o644), reg_file_repr),
            ("fifo_valid", mode!(IFIFO, 0o644), special_file_repr.clone()),
        ];

        let create_representations: BTreeMap<String, MockChildRepresentation> = reject_cases
            .iter()
            .chain(accept_cases.iter())
            .map(|(name, _, repr)| ((*name).to_string(), repr.clone()))
            .collect();
        let reject_checks: Vec<(&'static str, FileMode)> =
            reject_cases.into_iter().map(|(name, mode, _)| (name, mode)).collect();
        let accept_checks: Vec<(&'static str, FileMode)> =
            accept_cases.into_iter().map(|(name, mode, _)| (name, mode)).collect();

        MockRemoteFs { create_representations, ..MockRemoteFs::default() }
            .run_test(async move |current_task, state, root| {
                for (name, create_mode) in reject_checks {
                    let err = root
                        .create_node(current_task, name.into(), create_mode, DeviceId::NONE)
                        .expect_err("create_node with mismatched representation must fail");
                    assert_eq!(err, errno!(EIO), "expected EIO for {name}");
                }

                // Matching `FileInfo` modes succeed for both regular and special node creation.
                for (name, create_mode) in accept_checks {
                    let node = root
                        .create_node(current_task, name.into(), create_mode, DeviceId::NONE)
                        .expect("create_node with matching mode should succeed");
                    assert_eq!(
                        node.entry.node.info().mode.fmt(),
                        create_mode.fmt(),
                        "unexpected S_IFMT for {name}"
                    );
                }

                for repr in [
                    node_repr,
                    dir_repr,
                    symlink_repr,
                    special_file_repr,
                    dir_mode_file_repr,
                    zero_ifmt_file_repr,
                    invalid_ifmt_file_repr,
                    upper_bits_file_repr,
                ] {
                    *state.tmpfile_representation.lock() = Some(repr);
                    let err = root
                        .create_tmpfile(current_task, mode!(IFREG, 0o644), OpenFlags::RDWR)
                        .expect_err("create_tmpfile with mismatched representation must fail");
                    assert_eq!(err, errno!(EIO));
                }
            })
            .await;
    }

    #[::fuchsia::test]
    async fn test_remote_fs_root_rejects_invalid_ifmt_mode() {
        const VALID_ROOT_MODE: FileMode = mode!(IFDIR, 0o750);
        let spawn_root = |root_representation: MockChildRepresentation| {
            let (client, stream) = create_request_stream::<fio::DirectoryMarker>();
            let state = Arc::new(MockRemoteFs {
                root_representation: Some(root_representation),
                ..MockRemoteFs::default()
            });
            let server_task = fasync::Task::spawn(state.run(stream));
            (client, server_task)
        };

        let mut bad_clients = Vec::new();
        let mut servers = Vec::new();
        for (label, repr) in [
            ("zero_ifmt", MockChildRepresentation::dir(Some(ZERO_IFMT_MODE))),
            ("invalid_ifmt", MockChildRepresentation::dir(Some(INVALID_IFMT_MODE))),
            ("upper_bits", MockChildRepresentation::dir(Some(UPPER_BITS_DIR_MODE))),
            ("dir_ifreg_mode", MockChildRepresentation::dir(Some(mode!(IFREG, 0o644).bits()))),
            ("node_repr", MockChildRepresentation::node(Some(mode!(IFDIR, 0o755).bits()))),
            ("file_repr", MockChildRepresentation::file(Some(mode!(IFREG, 0o644).bits()))),
            (
                "symlink_repr",
                MockChildRepresentation::symlink(None, Some(fio::NodeProtocolKinds::SYMLINK)),
            ),
        ] {
            let (client, server_task) = spawn_root(repr);
            bad_clients.push((label, client));
            servers.push(server_task);
        }

        let (valid_client, valid_server) =
            spawn_root(MockChildRepresentation::dir(Some(VALID_ROOT_MODE.bits())));
        let (none_client, none_server) = spawn_root(MockChildRepresentation::dir(None));
        servers.push(valid_server);
        servers.push(none_server);

        spawn_kernel_and_run(async move |current_task| {
            for (label, client) in bad_clients {
                let err = RemoteFs::new_fs(
                    current_task.kernel(),
                    client.into_channel(),
                    FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                    fio::PERM_READABLE | fio::PERM_WRITABLE,
                )
                .expect_err("mount with invalid root representation or mode must fail");
                assert_eq!(err, errno!(EIO), "expected EIO for root case {label}");
            }

            let valid_fs = RemoteFs::new_fs(
                current_task.kernel(),
                valid_client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("mount with valid IFDIR root mode should succeed");
            assert_eq!(valid_fs.root().node.info().mode, VALID_ROOT_MODE);

            let none_fs = RemoteFs::new_fs(
                current_task.kernel(),
                none_client.into_channel(),
                FileSystemOptions { source: FlyByteStr::new(b"."), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("mount with None root mode should succeed");
            assert_eq!(none_fs.root().node.info().mode, mode!(IFDIR, 0o777));
        })
        .await;

        for server_task in servers {
            server_task.await;
        }
    }

    #[::fuchsia::test]
    async fn test_new_remote_file_rejects_invalid_ifmt() {
        let spawn_mock = |is_dir: bool,
                          mode: Option<u32>,
                          protocols: Option<fio::NodeProtocolKinds>| {
            let (client, server) = zx::Channel::create();
            let server_thread = std::thread::spawn(move || {
                let mut executor = fasync::LocalExecutor::default();
                executor.run_singlethreaded(async move {
                    if is_dir {
                        let mut stream =
                            ServerEnd::<fio::DirectoryMarker>::new(server).into_stream();
                        let mut sub_tasks = Vec::new();
                        while let Some(Ok(request)) = stream.next().await {
                            match request {
                                fio::DirectoryRequest::Query { responder } => {
                                    responder
                                        .send(fio::DirectoryMarker::PROTOCOL_NAME.as_bytes())
                                        .unwrap();
                                }
                                fio::DirectoryRequest::GetAttributes { responder, .. } => {
                                    let mutable =
                                        fio::MutableNodeAttributes { mode, ..Default::default() };
                                    let immutable = fio::ImmutableNodeAttributes {
                                        id: Some(11),
                                        link_count: Some(1),
                                        protocols,
                                        ..Default::default()
                                    };
                                    responder.send(Ok((&mutable, &immutable))).unwrap();
                                }
                                fio::DirectoryRequest::Clone { request, .. } => {
                                    sub_tasks.push(fasync::Task::local(async move {
                                        let mut stream = ServerEnd::<fio::DirectoryMarker>::new(
                                            request.into_channel(),
                                        )
                                        .into_stream();
                                        while let Some(Ok(request)) = stream.next().await {
                                            if let fio::DirectoryRequest::Close { responder } =
                                                request
                                            {
                                                responder.send(Ok(())).unwrap();
                                                break;
                                            }
                                        }
                                    }));
                                }
                                fio::DirectoryRequest::Close { responder } => {
                                    responder.send(Ok(())).unwrap();
                                    break;
                                }
                                _ => {}
                            }
                        }
                        for sub_task in sub_tasks {
                            sub_task.await;
                        }
                    } else {
                        let mut stream = ServerEnd::<fio::FileMarker>::new(server).into_stream();
                        while let Some(Ok(request)) = stream.next().await {
                            match request {
                                fio::FileRequest::Query { responder } => {
                                    responder
                                        .send(fio::FileMarker::PROTOCOL_NAME.as_bytes())
                                        .unwrap();
                                }
                                fio::FileRequest::Describe { responder } => {
                                    responder.send(fio::FileInfo::default()).unwrap();
                                }
                                fio::FileRequest::GetAttributes { responder, .. } => {
                                    let mutable =
                                        fio::MutableNodeAttributes { mode, ..Default::default() };
                                    let immutable = fio::ImmutableNodeAttributes {
                                        id: Some(10),
                                        link_count: Some(1),
                                        protocols,
                                        ..Default::default()
                                    };
                                    responder.send(Ok((&mutable, &immutable))).unwrap();
                                }
                                fio::FileRequest::Close { responder } => {
                                    responder.send(Ok(())).unwrap();
                                    break;
                                }
                                _ => {}
                            }
                        }
                    }
                });
            });
            (client, server_thread)
        };

        spawn_kernel_and_run(async move |current_task| {
            // Reject invalid S_IFMT, upper mode bits, mismatched POSIX file types, and conflicting
            // protocols on both file and directory channels.
            for (is_dir, mode, protocols) in [
                (false, Some(ZERO_IFMT_MODE), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(INVALID_IFMT_MODE), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(UPPER_BITS_FILE_MODE), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFDIR, 0o755).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFLNK, 0o777).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFCHR, 0o666).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFBLK, 0o660).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFIFO, 0o644).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, Some(mode!(IFSOCK, 0o755).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (false, None, Some(fio::NodeProtocolKinds::SYMLINK)),
                (false, None, Some(fio::NodeProtocolKinds::DIRECTORY)),
                (false, Some(mode!(IFREG, 0o644).bits()), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (
                    false,
                    Some(mode!(IFREG, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::FILE | fio::NodeProtocolKinds::DIRECTORY),
                ),
                (
                    false,
                    Some(mode!(IFREG, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::FILE | fio::NodeProtocolKinds::SYMLINK),
                ),
                (false, Some(mode!(IFREG, 0o644).bits()), Some(fio::NodeProtocolKinds::empty())),
                (true, Some(ZERO_IFMT_MODE), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(INVALID_IFMT_MODE), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(UPPER_BITS_DIR_MODE), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(mode!(IFREG, 0o644).bits()), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(mode!(IFLNK, 0o777).bits()), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(mode!(IFIFO, 0o644).bits()), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, Some(mode!(IFCHR, 0o666).bits()), Some(fio::NodeProtocolKinds::DIRECTORY)),
                (true, None, Some(fio::NodeProtocolKinds::FILE)),
                (true, None, Some(fio::NodeProtocolKinds::SYMLINK)),
                (true, Some(mode!(IFDIR, 0o755).bits()), Some(fio::NodeProtocolKinds::FILE)),
                (
                    true,
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::DIRECTORY | fio::NodeProtocolKinds::FILE),
                ),
                (
                    true,
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::DIRECTORY | fio::NodeProtocolKinds::SYMLINK),
                ),
                (true, Some(mode!(IFDIR, 0o755).bits()), Some(fio::NodeProtocolKinds::empty())),
            ] {
                let (client, server_thread) = spawn_mock(is_dir, mode, protocols);
                let err = new_remote_file(current_task, client.into(), OpenFlags::RDONLY)
                    .expect_err("new_remote_file with invalid mode or protocols must fail");
                assert_eq!(
                    err,
                    errno!(EIO),
                    "expected EIO for is_dir={is_dir} mode={mode:?} protocols={protocols:?}"
                );
                server_thread.join().expect("mock server thread panicked");
            }

            // Valid modes and `None` mode/protocols succeed on both file and directory channels.
            for (is_dir, mode, protocols, expected_mode) in [
                (false, None, Some(fio::NodeProtocolKinds::FILE), mode!(IFREG, 0o444)),
                (false, None, None, mode!(IFREG, 0o444)),
                (
                    false,
                    Some(mode!(IFREG, 0o644).bits()),
                    Some(fio::NodeProtocolKinds::FILE),
                    mode!(IFREG, 0o644),
                ),
                (true, None, Some(fio::NodeProtocolKinds::DIRECTORY), mode!(IFDIR, 0o555)),
                (true, None, None, mode!(IFDIR, 0o555)),
                (
                    true,
                    Some(mode!(IFDIR, 0o755).bits()),
                    Some(fio::NodeProtocolKinds::DIRECTORY),
                    mode!(IFDIR, 0o755),
                ),
            ] {
                let (client, server_thread) = spawn_mock(is_dir, mode, protocols);
                let file = new_remote_file(current_task, client.into(), OpenFlags::RDONLY)
                    .expect("new_remote_file with valid attributes should succeed");
                assert_eq!(file.node().is_dir(), is_dir);
                assert_eq!(file.node().is_reg(), !is_dir);
                assert_eq!(file.node().info().mode, expected_mode);
                drop(file);
                current_task.trigger_delayed_releaser();
                server_thread.join().expect("mock server thread panicked");
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remote_fs_attr_overrides() {
        let fixture = TestFixture::new().await;
        // Create a file directly via fuchsia.io without POSIX mode/uid/gid attributes (matching a
        // Fuchsia writer component).
        let (fuchsia_file, fuchsia_file_server) = create_proxy::<fio::FileMarker>();
        fixture
            .root()
            .open(
                "fuchsia_file",
                fio::PERM_READABLE
                    | fio::PERM_WRITABLE
                    | fio::Flags::FLAG_MAYBE_CREATE
                    | fio::Flags::PROTOCOL_FILE,
                &fio::Options::default(),
                fuchsia_file_server.into_channel(),
            )
            .expect("open fuchsia_file");
        fuchsia_file.close().await.expect("close fidl").expect("close fuchsia_file");

        let clone_root = || {
            let (server, client) = zx::Channel::create();
            fixture.root().clone(server.into()).expect("clone failed");
            client
        };
        let rw_client = clone_root();
        let ro_client = clone_root();
        let partial_client = clone_root();
        let fmode_only_client = clone_root();
        let dmode_only_client = clone_root();

        let acl = PosixAcl::new(vec![
            PosixAclEntry { tag: PosixAclTag::UserObj, perm: Access::READ.union(Access::WRITE) },
            PosixAclEntry { tag: PosixAclTag::User(100010), perm: Access::READ },
            PosixAclEntry { tag: PosixAclTag::GroupObj, perm: Access::EXIST },
            PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ },
            PosixAclEntry { tag: PosixAclTag::Other, perm: Access::EXIST },
        ])
        .expect("valid ACL");

        spawn_kernel_and_run(async move |current_task| {
            fn check_uid_read(
                current_task: &CurrentTask,
                node: &NamespaceNode,
                uid: u32,
                expected: Result<(), Errno>,
            ) {
                let prev = Credentials::clone(&current_task.current_creds());
                current_task.set_creds(Credentials::with_ids(uid, uid));
                let res = node.entry.node.check_access(
                    current_task,
                    &node.mount,
                    PermissionFlags::READ,
                    CheckAccessReason::Access,
                    node.entry.as_ref(),
                );
                current_task.set_creds(prev);
                assert_eq!(res, expected);
            }
            fn lookup_no_follow(
                current_task: &CurrentTask,
                root: &NamespaceNode,
                name: &str,
            ) -> NamespaceNode {
                root.lookup_child(
                    current_task,
                    &mut LookupContext::new(SymlinkMode::NoFollow),
                    name.into(),
                )
                .expect("lookup child")
            }

            let kernel = current_task.kernel();
            let rw_fs = RemoteFs::new_fs(
                &kernel,
                rw_client,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("rw new_fs failed");
            let rw_ns = Namespace::new(rw_fs);
            let rw_root = rw_ns.root();

            let file = rw_root
                .create_node(current_task, "file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create file");
            file.entry.node.chown(current_task, &file.mount, Some(1), Some(2)).expect("chown");

            let acl_file = rw_root
                .create_node(current_task, "acl_file".into(), mode!(IFREG, 0o600), DeviceId::NONE)
                .expect("create acl_file");
            acl_file
                .entry
                .node
                .chown(current_task, &acl_file.mount, Some(1), Some(2))
                .expect("chown acl_file");
            acl_file
                .entry
                .node
                .set_xattr(
                    current_task,
                    &acl_file.mount,
                    PosixAclKind::Access.xattr_name(),
                    &acl.to_xattr(),
                    XattrOp::Set,
                )
                .expect("set POSIX ACL");

            let dir = rw_root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o700), DeviceId::NONE)
                .expect("create dir");
            dir.entry.node.chown(current_task, &dir.mount, Some(3), Some(4)).expect("chown");

            let fifo = rw_root
                .create_node(current_task, "fifo".into(), mode!(IFIFO, 0o600), DeviceId::NONE)
                .expect("create fifo");
            fifo.entry.node.chown(current_task, &fifo.mount, Some(5), Some(6)).expect("chown fifo");

            rw_root.create_symlink(current_task, "link".into(), "file".into()).expect("symlink");

            // Full override on a read-only mount with a custom filesystem name.
            let ro_fs = RemoteFs::new_fs_with_name(
                &kernel,
                ro_client,
                FileSystemOptions {
                    source: FlyByteStr::new(b"/"),
                    params: MountParams::parse(b"uid=1036,gid=1007,dmode=0750,fmode=0640".into())
                        .expect("parse params"),
                    ..Default::default()
                },
                fio::PERM_READABLE,
                "custom_remotefs",
            )
            .expect("ro new_fs_with_name failed");
            assert_eq!(ro_fs.name(), "custom_remotefs");
            assert!(!ro_fs.supports_posix_acl());
            let ro_ns = Namespace::new(ro_fs);
            let ro_root = ro_ns.root();

            {
                let info = ro_root.entry.node.info();
                assert_eq!(info.uid, 1036);
                assert_eq!(info.gid, 1007);
                assert_eq!(info.mode, mode!(IFDIR, 0o750));
            }
            for (name, expected_mode) in [
                ("file", mode!(IFREG, 0o640)),
                ("fuchsia_file", mode!(IFREG, 0o640)),
                ("dir", mode!(IFDIR, 0o750)),
                ("fifo", mode!(IFIFO, 0o640)),
                ("link", mode!(IFLNK, 0o777)),
            ] {
                let child = lookup_no_follow(current_task, &ro_root, name);
                let info = child.entry.node.info();
                assert_eq!(info.uid, 1036, "uid mismatch for {name}");
                assert_eq!(info.gid, 1007, "gid mismatch for {name}");
                assert_eq!(info.mode, expected_mode, "mode mismatch for {name}");
            }

            // Ownership-only override preserves backing modes and keeps POSIX ACL support active.
            let partial_fs = RemoteFs::new_fs(
                &kernel,
                partial_client,
                FileSystemOptions {
                    source: FlyByteStr::new(b"/"),
                    params: MountParams::parse(b"uid=42".into()).expect("parse params"),
                    ..Default::default()
                },
                fio::PERM_READABLE,
            )
            .expect("partial new_fs failed");
            assert!(partial_fs.supports_posix_acl());
            let partial_ns = Namespace::new(partial_fs);
            let partial_file = lookup_no_follow(current_task, &partial_ns.root(), "file");
            {
                let info = partial_file.entry.node.info();
                assert_eq!(info.uid, 42);
                assert_eq!(info.gid, 2);
                assert_eq!(info.mode, mode!(IFREG, 0o600));
            }
            let partial_acl_file = lookup_no_follow(current_task, &partial_ns.root(), "acl_file");
            assert_eq!(
                partial_acl_file
                    .entry
                    .node
                    .get_posix_acl(current_task, PosixAclKind::Access)
                    .expect("get ACL")
                    .as_deref(),
                Some(&acl)
            );
            check_uid_read(current_task, &partial_acl_file, 100010, Ok(()));

            // Setting only `fmode=` or only `dmode=` disables POSIX ACL support and hides/ignores
            // existing backing ACLs, while overriding only the matching node kinds.
            for (client, raw_param, expected_file_mode, expected_dir_mode, expected_fifo_mode) in [
                (
                    fmode_only_client,
                    b"fmode=0640".as_slice(),
                    mode!(IFREG, 0o640),
                    mode!(IFDIR, 0o700),
                    mode!(IFIFO, 0o640),
                ),
                (
                    dmode_only_client,
                    b"dmode=0750".as_slice(),
                    mode!(IFREG, 0o600),
                    mode!(IFDIR, 0o750),
                    mode!(IFIFO, 0o600),
                ),
            ] {
                let mode_fs = RemoteFs::new_fs(
                    &kernel,
                    client,
                    FileSystemOptions {
                        source: FlyByteStr::new(b"/"),
                        params: MountParams::parse(raw_param.into()).expect("parse params"),
                        ..Default::default()
                    },
                    fio::PERM_READABLE,
                )
                .expect("mode-only new_fs failed");
                assert!(!mode_fs.supports_posix_acl(), "ACL enabled for {raw_param:?}");
                let mode_ns = Namespace::new(mode_fs);
                let mode_root = mode_ns.root();
                assert_eq!(
                    lookup_no_follow(current_task, &mode_root, "file").entry.node.info().mode,
                    expected_file_mode
                );
                assert_eq!(
                    lookup_no_follow(current_task, &mode_root, "dir").entry.node.info().mode,
                    expected_dir_mode
                );
                assert_eq!(
                    lookup_no_follow(current_task, &mode_root, "fifo").entry.node.info().mode,
                    expected_fifo_mode
                );
                let mode_acl_file = lookup_no_follow(current_task, &mode_root, "acl_file");
                assert_eq!(
                    mode_acl_file
                        .entry
                        .node
                        .get_posix_acl(current_task, PosixAclKind::Access)
                        .expect("get ACL"),
                    None,
                    "backing ACL must be hidden for {raw_param:?}",
                );
                check_uid_read(current_task, &mode_acl_file, 100010, error!(EACCES));
            }

            // `new_remote_fs` rejects writable mounts and invalid/valueless override options
            // upfront before opening any namespace directory.
            for (flags, raw) in [
                (FileSystemFlags::empty(), b"uid=1036".as_slice()),
                (FileSystemFlags::empty(), b"fmode=0640"),
                (FileSystemFlags::RDONLY, b"uid"),
                (FileSystemFlags::RDONLY, b"fmode=640"),
            ] {
                let options = FileSystemOptions {
                    source: FlyByteStr::new(b"/nonexistent"),
                    flags,
                    params: MountParams::parse(raw.into()).expect("parse params"),
                };
                assert_eq!(new_remote_fs(current_task, options).unwrap_err(), errno!(EINVAL));
            }
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_remote_fs_attr_overrides_validation() {
        let make_opts = |raw: &[u8]| FileSystemOptions {
            params: MountParams::parse(raw.into()).expect("parse params"),
            ..Default::default()
        };

        // Public `RemoteFs::new_with_io` (used by wrapper filesystems such as `remotevol` and
        // `erofs`) rejects all attribute override options even on read-only mounts.
        for raw in
            [b"uid=1036".as_slice(), b"gid=1007", b"fmode=0640", b"dmode=0750", b"uid", b"fmode"]
        {
            assert_eq!(
                RemoteFs::new_with_io(
                    MockSyncIo { id: 1 },
                    fio::PERM_READABLE,
                    &make_opts(raw),
                    "remotefs",
                )
                .err(),
                Some(errno!(EINVAL)),
                "expected EINVAL from wrapper new_with_io for {raw:?}",
            );
        }

        // Attribute overrides are rejected on mounts with any write or inherit-write right
        // (including individual subsets of `PERM_WRITABLE`).
        for write_flag in [
            fio::PERM_WRITABLE,
            fio::Flags::PERM_WRITE_BYTES,
            fio::Flags::PERM_MODIFY_DIRECTORY,
            fio::Flags::PERM_UPDATE_ATTRIBUTES,
            fio::Flags::PERM_INHERIT_WRITE,
        ] {
            for raw in [b"uid=1036".as_slice(), b"gid=1007", b"fmode=0640", b"dmode=0750"] {
                assert_eq!(
                    RemoteFs::new_with_io_internal(
                        MockSyncIo { id: 1 },
                        fio::PERM_READABLE | write_flag,
                        &make_opts(raw),
                        "remotefs",
                        /* allow_plain_options= */ true,
                    )
                    .err(),
                    Some(errno!(EINVAL)),
                    "expected EINVAL for {write_flag:?} with option {raw:?}",
                );
            }
        }

        // Valueless flags, malformed values, non-`0`-prefixed octal modes, and file-type bits are
        // rejected even on read-only plain `remotefs` mounts.
        for raw in [
            b"uid".as_slice(),
            b"gid",
            b"fmode",
            b"dmode",
            b"uid=abc",
            b"gid=-1",
            b"fmode=640",
            b"fmode=0999",
            b"fmode=0100640",
            b"dmode=040750",
        ] {
            assert_eq!(
                RemoteFs::new_with_io_internal(
                    MockSyncIo { id: 1 },
                    fio::PERM_READABLE,
                    &make_opts(raw),
                    "remotefs",
                    /* allow_plain_options= */ true,
                )
                .err(),
                Some(errno!(EINVAL)),
                "expected EINVAL for invalid mount option {raw:?}",
            );
        }

        // Valid read-only override on plain `remotefs` succeeds and updates root node info.
        let (_, _, info, _) = RemoteFs::new_with_io_internal(
            MockSyncIo { id: 1 },
            fio::PERM_READABLE,
            &make_opts(b"uid=1036,gid=1007,dmode=0750"),
            "remotefs",
            /* allow_plain_options= */ true,
        )
        .expect("valid read-only attr override");
        assert_eq!(info.uid, 1036);
        assert_eq!(info.gid, 1007);
        assert_eq!(info.mode, mode!(IFDIR, 0o750));
    }

    fn root_backing_can_open_with(
        fs: &FileSystemHandle,
        flags: fio::Flags,
    ) -> Result<(), zx::Status> {
        struct ProbeFactory;
        impl sync_io_client::Factory<RemoteIo> for ProbeFactory {
            type Result = ();
            fn create_node(self, _io: RemoteIo, _info: fio::NodeInfo) {}
            fn create_directory(self, _io: RemoteIo, _info: fio::DirectoryInfo) {}
            fn create_file(self, _io: RemoteIo, _info: fio::FileInfo) {}
            fn create_symlink(self, _io: RemoteIo, _info: fio::SymlinkInfo) {}
        }
        let root_node = fs.root().node.downcast_ops::<RemoteNode<RemoteIo>>().expect("remote root");
        root_node.node.io.open(
            ".",
            fio::Flags::PROTOCOL_DIRECTORY | flags,
            None,
            fio::NodeAttributesQuery::empty(),
            ProbeFactory,
        )
    }

    fn assert_root_backing_has_no_write_rights(fs: &FileSystemHandle) {
        for right in [
            fio::Flags::PERM_WRITE_BYTES,
            fio::Flags::PERM_MODIFY_DIRECTORY,
            fio::Flags::PERM_UPDATE_ATTRIBUTES,
        ] {
            assert_eq!(
                root_backing_can_open_with(fs, right),
                Err(zx::Status::ACCESS_DENIED),
                "read-only root handle inherited {right:?}"
            );
        }
    }

    #[::fuchsia::test]
    async fn test_readonly_remote_root_omits_inherit_write() {
        let fixture = TestFixture::new().await;
        let clone_root = || {
            let (server, client) = zx::Channel::create();
            fixture.root().clone(server.into()).expect("clone failed");
            client
        };
        let ro_chan = clone_root();
        let rw_chan = clone_root();

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let ro_fs = RemoteFs::new_fs(
                &kernel,
                ro_chan,
                FileSystemOptions::default(),
                fio::PERM_READABLE,
            )
            .expect("mount read-only remotefs");
            assert_root_backing_has_no_write_rights(&ro_fs);

            let rw_fs = RemoteFs::new_fs(
                &kernel,
                rw_chan,
                FileSystemOptions::default(),
                fio::PERM_READABLE | fio::PERM_WRITABLE,
            )
            .expect("mount writable remotefs");
            assert_eq!(
                root_backing_can_open_with(&rw_fs, fio::PERM_WRITABLE),
                Ok(()),
                "writable root handle lost write flags"
            );
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    fn test_info_state_uncached() {
        let state = InfoState::new(InitialInfoState::Uncached);
        assert!(state.is_uncached());
        assert!(!state.is_size_accurate());

        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());
        let mut refreshes = 0;
        for _ in 0..2 {
            state
                .maybe_refresh(
                    &info,
                    |_| {
                        refreshes += 1;
                        Ok(())
                    },
                    |_| unreachable!("uncached InfoState must always refresh"),
                )
                .unwrap();
        }
        assert_eq!(refreshes, 2);
        assert!(!state.is_size_accurate());

        // `dirty_op_guard` must be a no-op on uncached nodes (preserving `UNCACHED` without
        // panicking if an internal caller invokes a mutating node op bypassing VFS `MS_RDONLY`).
        for for_truncate in [false, true] {
            for rollback in [false, true] {
                let mut guard = state.dirty_op_guard(for_truncate);
                assert_eq!(state.state_bits(), InfoState::UNCACHED);
                if rollback {
                    guard.rollback_on_drop();
                }
                drop(guard);
                assert_eq!(state.state_bits(), InfoState::UNCACHED);
            }
        }
    }

    #[::fuchsia::test]
    async fn test_uncached_mount_validation_and_readonly_enforcement() {
        let fixture = TestFixture::new().await;
        let clone_root = || {
            let (server, client) = zx::Channel::create();
            fixture.root().clone(server.into()).expect("clone failed");
            client
        };

        // Create a pre-existing executable file directly on Fxfs before mounting read-only.
        let writer_chan = clone_root();
        fasync::unblock(move || {
            let dir = Zxio::create(writer_chan.into()).expect("dir zxio");
            let file = dir
                .open(
                    "existing",
                    fio::PERM_READABLE
                        | fio::PERM_WRITABLE
                        | fio::Flags::FLAG_MAYBE_CREATE
                        | fio::Flags::PROTOCOL_FILE,
                    Default::default(),
                )
                .expect("create existing");
            let mut attrs = syncio::zxio_node_attributes_t::default();
            attrs.has.mode = true;
            attrs.mode = (FileMode::IFREG | FileMode::from_bits(0o755)).bits();
            file.attr_set(&attrs).expect("chmod 0755");
            assert_eq!(file.write(b"abc").expect("write"), 3);
        })
        .await;

        let bad_val_chan = clone_root();
        let wrapper_remotevol_chan = clone_root();
        let wrapper_remotefs_chan = clone_root();
        let rw_chan = clone_root();
        let inherit_w_chan = clone_root();
        let cached_chan = clone_root();
        let ro_chan = clone_root();
        let (pkg_server, pkg_client) = zx::Channel::create();
        fdio::open("/pkg", fio::PERM_READABLE, pkg_server).expect("open /pkg");

        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let uncached_opts = || FileSystemOptions {
                source: FlyByteStr::new(b"/"),
                params: MountParams::parse("uncached".into()).expect("parse uncached"),
                ..Default::default()
            };

            // Reject non-empty `uncached=<val>` and any writable rights.
            // First exercise `new_remote_fs`'s early EINVAL guards before opening any namespace
            // directory.
            for (flags, bad_param) in [
                (FileSystemFlags::empty(), b"uncached".as_slice()),
                (FileSystemFlags::empty(), b"uncached=1"),
                (FileSystemFlags::RDONLY, b"uncached=1"),
            ] {
                let options = FileSystemOptions {
                    source: FlyByteStr::new(b"/nonexistent"),
                    flags,
                    params: MountParams::parse(bad_param.into()).expect("parse params"),
                };
                assert_eq!(new_remote_fs(current_task, options).unwrap_err(), errno!(EINVAL));
            }
            assert_eq!(
                RemoteFs::new_fs(
                    &kernel,
                    bad_val_chan,
                    FileSystemOptions {
                        source: FlyByteStr::new(b"/"),
                        params: MountParams::parse("uncached=1".into()).expect("parse"),
                        ..Default::default()
                    },
                    fio::PERM_READABLE,
                )
                .unwrap_err(),
                errno!(EINVAL)
            );
            for (chan, bad_rights) in [
                (rw_chan, fio::PERM_READABLE | fio::PERM_WRITABLE),
                (inherit_w_chan, fio::PERM_READABLE | fio::Flags::PERM_INHERIT_WRITE),
            ] {
                assert_eq!(
                    RemoteFs::new_fs(&kernel, chan, uncached_opts(), bad_rights).unwrap_err(),
                    errno!(EINVAL)
                );
            }

            // Public `RemoteFs::new` (used by wrappers like `remotevol`/`erofs`) rejects
            // `uncached` regardless of filesystem name.
            for (chan, name) in
                [(wrapper_remotevol_chan, "remotevol"), (wrapper_remotefs_chan, "remotefs")]
            {
                assert_eq!(
                    RemoteFs::new(chan, fio::PERM_READABLE, &uncached_opts(), name).err(),
                    Some(errno!(EINVAL))
                );
            }

            // Non-Fxfs backends without stable remote inode IDs reject `uncached`.
            assert_eq!(
                RemoteFs::new_fs(&kernel, pkg_client, uncached_opts(), fio::PERM_READABLE)
                    .unwrap_err(),
                errno!(EINVAL)
            );

            // Read-only uncached mount succeeds, sets RDONLY, disables negative caching, and does
            // not inherit write rights onto the root node even when given a writable channel.
            let fs = RemoteFs::new_fs_with_name_and_lease(
                &kernel,
                ro_chan,
                uncached_opts(),
                fio::PERM_READABLE,
                "remotefs",
                None,
                true,
            )
            .expect("uncached read-only mount failed");
            assert!(fs.flags().contains(FileSystemFlags::RDONLY));
            assert!(
                !fs.downcast_ops::<RemoteFs<RemoteIo>>().unwrap().can_cache_negative_dentries()
            );
            // MS_REMOUNT cannot enable `uncached` on a cached mount or pass invalid
            // `uncached=<val>` on either a cached or uncached mount.
            let cached_fs = RemoteFs::new_fs(
                &kernel,
                cached_chan,
                FileSystemOptions { source: FlyByteStr::new(b"/"), ..Default::default() },
                fio::PERM_READABLE,
            )
            .expect("cached read-only mount failed");
            let uncached_param = MountParams::parse("uncached".into()).expect("parse uncached");
            let bad_uncached_param =
                MountParams::parse("uncached=1".into()).expect("parse uncached=1");
            assert_eq!(
                cached_fs
                    .reconfigure(current_task, FileSystemFlags::RDONLY, &uncached_param)
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                cached_fs
                    .reconfigure(current_task, FileSystemFlags::RDONLY, &bad_uncached_param)
                    .unwrap_err(),
                errno!(EINVAL)
            );
            assert_eq!(
                fs.reconfigure(current_task, FileSystemFlags::RDONLY, &bad_uncached_param)
                    .unwrap_err(),
                errno!(EINVAL)
            );
            // MS_REMOUNT cannot clear RDONLY on an uncached read-only mount, and re-specifying
            // `uncached` on an already-uncached mount succeeds while preserving RDONLY.
            fs.reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default())
                .expect("reconfigure");
            assert!(fs.flags().contains(FileSystemFlags::RDONLY));
            fs.reconfigure(current_task, FileSystemFlags::empty(), &uncached_param)
                .expect("reconfigure with uncached on uncached mount");
            assert!(fs.flags().contains(FileSystemFlags::RDONLY));

            assert_root_backing_has_no_write_rights(&fs);
            let ns = Namespace::new(fs);

            assert_eq!(
                ns.root()
                    .create_node(
                        current_task,
                        "new".into(),
                        FileMode::IFREG | FileMode::from_bits(0o644),
                        DeviceId::NONE,
                    )
                    .unwrap_err(),
                errno!(EROFS)
            );
            assert_eq!(
                ns.root()
                    .unlink(
                        current_task,
                        "existing".into(),
                        UnlinkKind::NonDirectory,
                        DirectoryMode::AllowAny,
                    )
                    .unwrap_err(),
                errno!(EROFS)
            );
            let existing = ns
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "existing".into())
                .expect("lookup existing");
            assert_eq!(existing.open(current_task, OpenFlags::WRONLY).unwrap_err(), errno!(EROFS));
            assert_eq!(existing.truncate(current_task, 0).unwrap_err(), errno!(EROFS));
            let ro_file = existing.open(current_task, OpenFlags::RDONLY).expect("open RDONLY");
            assert_eq!(
                ro_file.get_memory(current_task, None, ProtectionFlags::WRITE).unwrap_err(),
                errno!(EACCES)
            );
            // Direct `FsNodeOps::set_xattr` (bypassing VFS `MS_RDONLY`, as SELinux `rootcontext=`
            // labeling does on an unlabeled root) must return an error rather than panicking in
            // `InfoState::dirty_op_guard`.
            assert!(
                ns.root()
                    .entry
                    .node
                    .ops()
                    .set_xattr(
                        &ns.root().entry.node,
                        current_task,
                        b"security.selinux".into(),
                        b"u:object_r:labeledfs:s0",
                        XattrOp::Create,
                    )
                    .is_err()
            );
        })
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_uncached_mount_coherency_with_direct_fuchsia_writes() {
        let fixture = TestFixture::new().await;
        let (ro_server, ro_client) = zx::Channel::create();
        fixture
            .root()
            .open(
                ".",
                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                &fio::Options::default(),
                ro_server,
            )
            .expect("open ro root failed");
        let (rw_server, rw_client) = zx::Channel::create();
        fixture.root().clone(rw_server.into()).expect("clone rw root failed");

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let kernel = current_task.kernel();
                // Request `cache_negative_dentries = true` with a non-zero `dirent_cache_size` so
                // this test genuinely exercises `CacheMode::Uncached` and negative-dentry
                // suppression rather than relying on a globally disabled dentry cache.
                let fs = RemoteFs::new_fs_with_name_and_lease(
                    &kernel,
                    ro_client,
                    FileSystemOptions {
                        source: FlyByteStr::new(b"/"),
                        params: MountParams::parse("uncached".into()).expect("parse uncached"),
                        ..Default::default()
                    },
                    fio::PERM_READABLE,
                    "remotefs",
                    None,
                    true,
                )
                .expect("uncached mount failed");
                assert!(
                    !fs.downcast_ops::<RemoteFs<RemoteIo>>().unwrap().can_cache_negative_dentries()
                );
                let ns = Namespace::new(fs);

                // Helper that rewinds an already-open directory handle and collects all entries
                // other than `.` and `..` mapped to their inode numbers.
                fn read_dir_entries(
                    current_task: &CurrentTask,
                    dir: &FileHandle,
                ) -> BTreeMap<String, ino_t> {
                    #[derive(Default)]
                    struct CollectingSink {
                        offset: off_t,
                        entries: BTreeMap<String, ino_t>,
                    }
                    impl DirentSink for CollectingSink {
                        fn add(
                            &mut self,
                            inode_num: ino_t,
                            offset: off_t,
                            _entry_type: DirectoryEntryType,
                            name: &FsStr,
                        ) -> Result<(), Errno> {
                            if name != "." && name != ".." {
                                self.entries.insert(name.to_string(), inode_num);
                            }
                            self.offset = offset;
                            Ok(())
                        }
                        fn offset(&self) -> off_t {
                            self.offset
                        }
                    }
                    dir.seek(current_task, SeekTarget::Set(0)).expect("rewind dir");
                    let mut sink = CollectingSink::default();
                    dir.readdir(current_task, &mut sink).expect("readdir");
                    sink.entries
                }

                // Open the root directory before any external writes and verify initial empty
                // listing. The same handle is rewound after each external mutation below.
                let root_dir =
                    ns.root().open(current_task, OpenFlags::RDONLY).expect("open root dir");
                assert!(read_dir_entries(current_task, &root_dir).is_empty());

                // Seed a negative lookup before external creation; uncached mounts must not cache
                // it.
                assert_eq!(
                    ns.root()
                        .lookup_child(current_task, &mut LookupContext::default(), "logcat".into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );

                // External Fuchsia writer creates & writes directly on Fxfs.
                let (fxfs_dir, writer) = fasync::unblock(move || {
                    let fxfs_dir = Zxio::create(rw_client.into()).expect("fxfs_dir");
                    let writer = fxfs_dir
                        .open(
                            "logcat",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_FILE,
                            Default::default(),
                        )
                        .expect("create logcat");
                    let mut attrs = syncio::zxio_node_attributes_t::default();
                    attrs.has.mode = true;
                    attrs.mode = (FileMode::IFREG | FileMode::from_bits(0o440)).bits();
                    attrs.has.uid = true;
                    attrs.uid = 1036;
                    attrs.has.gid = true;
                    attrs.gid = 1007;
                    writer.attr_set(&attrs).expect("set initial attrs");
                    assert_eq!(writer.write(b"hello ").expect("write1"), 6);
                    (fxfs_dir, writer)
                })
                .await;

                // Starnix immediately sees the file and its attributes, opens it, and maps
                // PROT_READ.
                let log_node = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "logcat".into())
                    .expect("lookup logcat");
                let orig_ino = log_node.entry.node.ino;
                let st = log_node.entry.node.stat(current_task).expect("stat 1");
                assert_eq!(st.st_size, 6);
                assert_eq!(st.st_uid, 1036);
                assert_eq!(st.st_gid, 1007);
                assert_eq!(
                    FileMode::from_bits(st.st_mode),
                    FileMode::IFREG | FileMode::from_bits(0o440)
                );

                let ro_file = log_node.open(current_task, OpenFlags::RDONLY).expect("open RDONLY");
                let mapped = ro_file
                    .mmap(
                        current_task,
                        DesiredAddress::Any,
                        0,
                        *PAGE_SIZE as usize,
                        ProtectionFlags::READ,
                        MappingOptions::SHARED,
                    )
                    .expect("mmap PROT_READ");
                let (served_client, served_scope) =
                    serve_file(current_task, &ro_file, Credentials::root()).expect("serve_file");

                // External Fuchsia appends, then Starnix observes updated size across
                // fcntl(F_SETLK, SEEK_END), stat, get_size, lseek(SEEK_END), read, mmap, and
                // file_server. Run record_lock FIRST (before any other call refreshes `info().size`
                // from 6 to 11) with `l_start: -10` so a stale size of 6 would fail with EINVAL.
                let writer = fasync::unblock(move || {
                    assert_eq!(writer.write(b"world").expect("write2"), 5);
                    writer
                })
                .await;

                let flock = uapi::flock {
                    l_type: uapi::F_RDLCK as i16,
                    l_whence: uapi::SEEK_END as i16,
                    l_start: -10,
                    l_len: 5,
                    ..Default::default()
                };
                ro_file
                    .record_lock(current_task, RecordLockCommand::SETLK, flock)
                    .expect("record_lock SEEK_END must refresh size");

                // Append one more byte directly on Fxfs and immediately verify FIDL
                // `File.Seek(SeekOrigin::End, 0)` before any other call refreshes `info().size`.
                let writer = fasync::unblock(move || {
                    assert_eq!(writer.write(b"!").expect("write3"), 1);
                    writer
                })
                .await;
                assert_eq!(log_node.entry.node.info().size, 11);
                let served_file =
                    ClientEnd::<fio::FileMarker>::new(served_client.into_channel()).into_proxy();
                let seek_end = served_file
                    .seek(fio::SeekOrigin::End, 0)
                    .await
                    .expect("file_server seek fidl")
                    .map_err(zx::Status::err_from_raw)
                    .expect("file_server seek end");
                assert_eq!(seek_end, 12);

                assert_eq!(
                    log_node.entry.node.ops().posix_acl_cache_policy(),
                    PosixAclCachePolicy::Uncached
                );
                // Rewinding the pre-opened directory handle reflects external creation.
                assert_eq!(
                    read_dir_entries(current_task, &root_dir),
                    BTreeMap::from([("logcat".to_string(), orig_ino)])
                );

                // Verify end-to-end out-of-band POSIX ACL coherency (absent -> set -> updated ->
                // removed) without caching prior presence or absence.
                assert_eq!(
                    log_node
                        .entry
                        .node
                        .get_posix_acl(current_task, PosixAclKind::Access)
                        .expect("initial get_posix_acl"),
                    None
                );
                let acl_name = PosixAclKind::Access.xattr_name().as_bytes();
                let acl1 = PosixAcl::new(vec![
                    PosixAclEntry { tag: PosixAclTag::UserObj, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::User(100010), perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::GroupObj, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::Other, perm: Access::EXIST },
                ])
                .expect("valid acl1");
                let acl1_bytes = acl1.to_xattr();
                let writer = fasync::unblock(move || {
                    writer.xattr_set(acl_name, &acl1_bytes, XattrSetMode::Set).expect("set acl1");
                    writer
                })
                .await;
                assert_eq!(
                    log_node
                        .entry
                        .node
                        .get_posix_acl(current_task, PosixAclKind::Access)
                        .expect("get acl1")
                        .as_deref(),
                    Some(&acl1)
                );
                let acl2 = PosixAcl::new(vec![
                    PosixAclEntry { tag: PosixAclTag::UserObj, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::User(100010), perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::User(100011), perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::GroupObj, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::Mask, perm: Access::READ },
                    PosixAclEntry { tag: PosixAclTag::Other, perm: Access::EXIST },
                ])
                .expect("valid acl2");
                let acl2_bytes = acl2.to_xattr();
                let writer = fasync::unblock(move || {
                    writer.xattr_set(acl_name, &acl2_bytes, XattrSetMode::Set).expect("set acl2");
                    writer
                })
                .await;
                assert_eq!(
                    log_node
                        .entry
                        .node
                        .get_posix_acl(current_task, PosixAclKind::Access)
                        .expect("get acl2")
                        .as_deref(),
                    Some(&acl2)
                );
                let writer = fasync::unblock(move || {
                    writer.xattr_remove(acl_name).expect("remove acl");
                    writer
                })
                .await;
                assert_eq!(
                    log_node
                        .entry
                        .node
                        .get_posix_acl(current_task, PosixAclKind::Access)
                        .expect("get removed acl"),
                    None
                );
                // Re-looking up an unchanged pinned entry keeps the existing `DirEntry`.
                let relooked = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "logcat".into())
                    .expect("relookup unchanged logcat");
                assert!(Arc::ptr_eq(&relooked.entry, &log_node.entry));
                assert_eq!(log_node.entry.node.get_size(current_task).expect("get_size"), 12);
                assert_eq!(log_node.entry.node.stat(current_task).expect("stat 2").st_size, 12);
                assert_eq!(ro_file.seek(current_task, SeekTarget::End(0)).expect("lseek end"), 12);
                ro_file.seek(current_task, SeekTarget::Set(0)).expect("lseek 0");
                let mut out = VecOutputBuffer::new(32);
                assert_eq!(ro_file.read(current_task, &mut out).expect("read"), 12);
                assert_eq!(out.data(), b"hello world!");
                assert_eq!(
                    current_task.read_memory_to_vec(mapped, 12).expect("read mmap"),
                    b"hello world!"
                );

                // External Fuchsia truncates and rotates the file while Starnix holds `ro_file`.
                drop(served_file);
                let fxfs_dir = fasync::unblock(move || {
                    writer.truncate(4).expect("truncate");
                    drop(writer);

                    // Rotate logcat -> logcat.001 and create a new logcat while Starnix holds
                    // ro_file.
                    fxfs_dir.rename("logcat", &fxfs_dir, "logcat.001").expect("rotate");
                    let new_writer = fxfs_dir
                        .open(
                            "logcat",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_FILE,
                            Default::default(),
                        )
                        .expect("create new logcat");
                    assert_eq!(new_writer.write(b"fresh").expect("write fresh"), 5);
                    drop(new_writer);
                    fxfs_dir
                })
                .await;

                let st_after = log_node.entry.node.stat(current_task).expect("stat after trunc");
                assert_eq!(st_after.st_size, 4);
                assert_eq!(
                    current_task.read_memory_to_vec(mapped, 4).expect("mmap after trunc"),
                    b"hell"
                );

                // While old `ro_file` is still open, Starnix lookup of "logcat" must revalidate
                // and see the new inode, while "logcat.001" resolves to the rotated original
                // inode.
                let new_log = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "logcat".into())
                    .expect("lookup new logcat");
                assert_ne!(new_log.entry.node.ino, orig_ino);
                assert_eq!(new_log.entry.node.get_size(current_task).expect("new size"), 5);
                let new_ro = new_log.open(current_task, OpenFlags::RDONLY).expect("open new");
                let mut new_out = VecOutputBuffer::new(16);
                assert_eq!(new_ro.read(current_task, &mut new_out).expect("read new"), 5);
                assert_eq!(new_out.data(), b"fresh");

                let rotated = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "logcat.001".into())
                    .expect("lookup logcat.001");
                assert_eq!(rotated.entry.node.ino, orig_ino);
                // Rewinding the pre-opened directory handle reflects external rotation and new
                // inode assignment.
                assert_eq!(
                    read_dir_entries(current_task, &root_dir),
                    BTreeMap::from([
                        ("logcat".to_string(), new_log.entry.node.ino),
                        ("logcat.001".to_string(), orig_ino),
                    ])
                );

                // External unlink while Starnix holds `new_ro` open must make lookup return
                // ENOENT, and replacing a file inside an open subdirectory must be visible to
                // multi-component lookup.
                let fxfs_dir = fasync::unblock(move || {
                    fxfs_dir.unlink("logcat", fio::UnlinkFlags::empty()).expect("unlink logcat");
                    let sub = fxfs_dir
                        .open(
                            "sub",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            Default::default(),
                        )
                        .expect("create sub");
                    let n1 = sub
                        .open(
                            "nested",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_FILE,
                            Default::default(),
                        )
                        .expect("create nested");
                    assert_eq!(n1.write(b"v1").expect("write v1"), 2);
                    drop((n1, sub));
                    fxfs_dir
                })
                .await;

                assert_eq!(
                    ns.root()
                        .lookup_child(current_task, &mut LookupContext::default(), "logcat".into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                let sub_node = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "sub".into())
                    .expect("lookup sub");
                assert!(!ns.root().entry.node.ops().has_lookup_pipelined());
                assert!(!sub_node.entry.node.ops().has_lookup_pipelined());
                let expected_after_unlink = BTreeMap::from([
                    ("logcat.001".to_string(), orig_ino),
                    ("sub".to_string(), sub_node.entry.node.ino),
                ]);
                assert_eq!(read_dir_entries(current_task, &root_dir), expected_after_unlink);
                let fresh_root_dir =
                    ns.root().open(current_task, OpenFlags::RDONLY).expect("open fresh root dir");
                assert_eq!(read_dir_entries(current_task, &fresh_root_dir), expected_after_unlink);
                drop(fresh_root_dir);

                // Hold open handles to both `sub` and `sub/nested`, then replace `sub/nested`
                // externally.
                let held_nested = current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "sub/nested".into())
                    .expect("lookup sub/nested");
                let held_nested_file =
                    held_nested.open(current_task, OpenFlags::RDONLY).expect("open");
                assert_eq!(held_nested.entry.node.get_size(current_task).expect("v1 size"), 2);

                fasync::unblock(move || {
                    let sub = fxfs_dir
                        .open(
                            "sub",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::PROTOCOL_DIRECTORY,
                            Default::default(),
                        )
                        .expect("open sub");
                    sub.unlink("nested", fio::UnlinkFlags::empty()).expect("unlink nested");
                    let n2 = sub
                        .open(
                            "nested",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_FILE,
                            Default::default(),
                        )
                        .expect("create nested v2");
                    assert_eq!(n2.write(b"v2_new").expect("write v2"), 6);
                    drop((n2, sub, fxfs_dir));
                })
                .await;

                let updated_nested = current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "sub/nested".into())
                    .expect("multi-component lookup updated sub/nested");
                assert_ne!(updated_nested.entry.node.ino, held_nested.entry.node.ino);
                assert!(!Arc::ptr_eq(&updated_nested.entry, &held_nested.entry));
                assert!(Arc::ptr_eq(
                    &updated_nested.entry.parent().expect("updated parent"),
                    &held_nested.entry.parent().expect("held parent"),
                ));
                assert_eq!(updated_nested.entry.node.get_size(current_task).expect("v2 size"), 6);

                // Unpinned entries must not stay cached in the dentry LRU (`CacheMode::Uncached`).
                drop(updated_nested);
                assert!(sub_node.entry.lookup_cached_child("nested".into()).is_none());

                current_task.mm().unwrap().unmap(mapped, *PAGE_SIZE as usize).expect("unmap");
                drop((held_nested_file, new_ro, ro_file, root_dir));
                served_scope.shutdown();
                served_scope.wait().await;
            },
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;

        fixture.close().await;
    }

    #[::fuchsia::test]
    async fn test_uncached_mount_revalidate_submounts() {
        let fixture = TestFixture::new().await;
        let (ro_server, ro_client) = zx::Channel::create();
        fixture
            .root()
            .open(
                ".",
                fio::Flags::PROTOCOL_DIRECTORY | fio::PERM_READABLE,
                &fio::Options::default(),
                ro_server,
            )
            .expect("open ro root failed");
        let (rw_server, rw_client) = zx::Channel::create();
        fixture.root().clone(rw_server.into()).expect("clone rw root failed");

        let fxfs_dir = fasync::unblock(move || {
            let fxfs_dir = Zxio::create(rw_client.into()).expect("fxfs_dir");
            let dir_flags = fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::FLAG_MAYBE_CREATE
                | fio::Flags::PROTOCOL_DIRECTORY;
            let file_flags = fio::PERM_READABLE
                | fio::PERM_WRITABLE
                | fio::Flags::FLAG_MAYBE_CREATE
                | fio::Flags::PROTOCOL_FILE;
            let a = fxfs_dir.open("a", dir_flags, Default::default()).expect("create a");
            let b = a.open("b", dir_flags, Default::default()).expect("create b");
            let _shadowed = b.open("shadowed", file_flags, Default::default()).expect("shadowed");
            let _gone = a.open("gone", dir_flags, Default::default()).expect("create gone");
            fxfs_dir
        })
        .await;

        spawn_kernel_with_features_and_run(
            async move |current_task| {
                let kernel = current_task.kernel();
                let fs = RemoteFs::new_fs_with_name_and_lease(
                    &kernel,
                    ro_client,
                    FileSystemOptions {
                        source: FlyByteStr::new(b"/"),
                        params: MountParams::parse("uncached".into()).expect("parse uncached"),
                        ..Default::default()
                    },
                    fio::PERM_READABLE,
                    "remotefs",
                    None,
                    true,
                )
                .expect("uncached mount failed");
                let ns = Namespace::new(fs);

                let a_node = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "a".into())
                    .expect("lookup a");
                let b_node = a_node
                    .lookup_child(current_task, &mut LookupContext::default(), "b".into())
                    .expect("lookup b");
                let gone_node = a_node
                    .lookup_child(current_task, &mut LookupContext::default(), "gone".into())
                    .expect("lookup gone");

                b_node
                    .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                    .expect("mount tmpfs on a/b");
                gone_node
                    .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                    .expect("mount tmpfs on a/gone");

                let b_mounted = current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "a/b".into())
                    .expect("lookup mounted a/b");
                b_mounted
                    .create_node(
                        current_task,
                        "in_submount".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create in_submount");

                // Unchanged backing directories keep their `DirEntry` and submounts intact.
                for _ in 0..2 {
                    let a_again = ns
                        .root()
                        .lookup_child(current_task, &mut LookupContext::default(), "a".into())
                        .expect("relookup a");
                    assert!(Arc::ptr_eq(&a_again.entry, &a_node.entry));
                    current_task
                        .lookup_path(
                            &mut LookupContext::default(),
                            ns.root(),
                            "a/b/in_submount".into(),
                        )
                        .expect("submount file must remain visible");
                    assert_eq!(
                        current_task
                            .lookup_path(
                                &mut LookupContext::default(),
                                ns.root(),
                                "a/b/shadowed".into(),
                            )
                            .unwrap_err(),
                        errno!(ENOENT)
                    );
                    assert!(b_node.entry.has_mounts());
                    assert!(gone_node.entry.has_mounts());
                }

                // Externally rotate `a/b -> a/b.001` within the same parent `a`, create a new
                // `a/b/fresh`, and remove `a/gone`.
                let fxfs_dir = fasync::unblock(move || {
                    let rw_dir =
                        fio::PERM_READABLE | fio::PERM_WRITABLE | fio::Flags::PROTOCOL_DIRECTORY;
                    let a = fxfs_dir.open("a", rw_dir, Default::default()).expect("open a");
                    a.rename("b", &a, "b.001").expect("rotate a/b -> a/b.001");
                    let new_b = a
                        .open("b", rw_dir | fio::Flags::FLAG_MAYBE_CREATE, Default::default())
                        .expect("recreate b");
                    let _fresh = new_b
                        .open(
                            "fresh",
                            fio::PERM_READABLE
                                | fio::PERM_WRITABLE
                                | fio::Flags::FLAG_MAYBE_CREATE
                                | fio::Flags::PROTOCOL_FILE,
                            Default::default(),
                        )
                        .expect("create fresh");
                    a.unlink("gone", fio::UnlinkFlags::MUST_BE_DIRECTORY).expect("unlink gone");
                    fxfs_dir
                })
                .await;

                // Look up `a/b.001` BEFORE revalidating `a/b`: same-parent rotation must NOT
                // reuse `a/b`'s `DirEntry` or silently relocate its submount onto `a/b.001`.
                let rotated_b = a_node
                    .lookup_child(current_task, &mut LookupContext::default(), "b.001".into())
                    .expect("lookup rotated a/b.001");
                assert_eq!(rotated_b.entry.node.ino, b_node.entry.node.ino);
                assert!(!Arc::ptr_eq(&rotated_b.entry, &b_node.entry));
                assert!(!rotated_b.entry.has_mounts());
                current_task
                    .lookup_path(
                        &mut LookupContext::default(),
                        ns.root(),
                        "a/b.001/shadowed".into(),
                    )
                    .expect("backing file must be visible under rotated name");
                assert_eq!(
                    current_task
                        .lookup_path(
                            &mut LookupContext::default(),
                            ns.root(),
                            "a/b.001/in_submount".into(),
                        )
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(b_node.entry.has_mounts());
                {
                    let scope = RcuReadScope::new();
                    assert_eq!(b_node.entry.local_name(&scope), "b");
                }

                // Looking up `a/b` or `a/gone` now evicts the stale entries and detaches their
                // submounts, while leaving `a/b.001` and unchanged ancestor `a` intact.
                assert_eq!(
                    current_task
                        .lookup_path(
                            &mut LookupContext::default(),
                            ns.root(),
                            "a/b/in_submount".into(),
                        )
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(!b_node.entry.has_mounts());
                current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "a/b/fresh".into())
                    .expect("new backing entry must be visible");
                assert!(!rotated_b.entry.has_mounts());
                current_task
                    .lookup_path(
                        &mut LookupContext::default(),
                        ns.root(),
                        "a/b.001/shadowed".into(),
                    )
                    .expect("rotated backing entry must remain visible after evicting old a/b");

                assert_eq!(
                    current_task
                        .lookup_path(&mut LookupContext::default(), ns.root(), "a/gone".into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(!gone_node.entry.has_mounts());

                let a_after = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "a".into())
                    .expect("relookup a after child replacement");
                assert!(Arc::ptr_eq(&a_after.entry, &a_node.entry));

                // Mount a submount on descendant `a/b`, then externally rotate ancestor
                // `a -> a.001`. Looking up `a.001` must not relocate the descendant submount, and
                // re-accessing old ancestor `a` must recursively evict `a/b` and detach its mount.
                let nested_b = a_node
                    .lookup_child(current_task, &mut LookupContext::default(), "b".into())
                    .expect("lookup recreated a/b");
                nested_b
                    .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                    .expect("mount tmpfs on recreated a/b");
                let nested_b_mounted = current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "a/b".into())
                    .expect("lookup mounted recreated a/b");
                nested_b_mounted
                    .create_node(
                        current_task,
                        "deep_submount".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create deep_submount");
                assert!(nested_b.entry.has_mounts());

                let fxfs_dir = fasync::unblock(move || {
                    fxfs_dir.rename("a", &fxfs_dir, "a.001").expect("rotate a -> a.001");
                    fxfs_dir
                })
                .await;

                let rotated_a = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "a.001".into())
                    .expect("lookup rotated a.001");
                assert_eq!(rotated_a.entry.node.ino, a_node.entry.node.ino);
                assert!(!Arc::ptr_eq(&rotated_a.entry, &a_node.entry));
                current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "a.001/b/fresh".into())
                    .expect("backing descendant must be visible under rotated ancestor");
                assert_eq!(
                    current_task
                        .lookup_path(
                            &mut LookupContext::default(),
                            ns.root(),
                            "a.001/b/deep_submount".into(),
                        )
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(nested_b.entry.has_mounts());

                assert_eq!(
                    current_task
                        .lookup_path(&mut LookupContext::default(), ns.root(), "a".into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(a_node.entry.is_evicted());
                assert!(nested_b.entry.is_evicted());
                assert!(!nested_b.entry.has_mounts());
                // Mounting, moving a mount, or pivoting onto an already-evicted entry must fail
                // with ENOENT rather than anchoring an unreachable submount or detaching mounts.
                assert_eq!(
                    nested_b
                        .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(!nested_b.entry.has_mounts());

                let outer_ns = Namespace::new(TmpFs::new_fs(kernel));
                let move_src_mp = outer_ns
                    .root()
                    .create_node(current_task, "src".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("mkdir move src");
                move_src_mp
                    .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                    .expect("mount move src");
                let move_src_mounted = outer_ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "src".into())
                    .expect("lookup move src");
                assert_eq!(
                    Mount::move_mount(
                        move_src_mounted.mount.as_ref().expect("src mount"),
                        nested_b.mount.as_ref().expect("target mount"),
                        &nested_b.entry,
                    )
                    .unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(move_src_mp.entry.has_mounts());
                assert!(!nested_b.entry.has_mounts());

                let cur_mp = outer_ns
                    .root()
                    .create_node(current_task, "cur".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("mkdir cur");
                cur_mp
                    .mount(WhatToMount::Fs(TmpFs::new_fs(kernel)), MountpointFlags::empty())
                    .expect("mount cur");
                let cur_root = outer_ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "cur".into())
                    .expect("lookup cur");
                let mnt_mp = cur_root
                    .create_node(current_task, "mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("mkdir cur/mnt");
                mnt_mp
                    .mount(WhatToMount::Bind(ns.root()), MountpointFlags::empty())
                    .expect("bind mount uncached root");
                let new_root = cur_root
                    .lookup_child(current_task, &mut LookupContext::default(), "mnt".into())
                    .expect("lookup cur/mnt");
                let evicted_put_old = NamespaceNode {
                    mount: new_root.mount.clone(),
                    entry: Arc::clone(&nested_b.entry),
                };
                assert_eq!(
                    outer_ns.pivot_root(&cur_root, &new_root, &evicted_put_old).unwrap_err(),
                    errno!(ENOENT)
                );
                assert!(cur_mp.entry.has_mounts());
                assert!(mnt_mp.entry.has_mounts());
                assert!(!nested_b.entry.has_mounts());
                current_task
                    .lookup_path(&mut LookupContext::default(), ns.root(), "a.001/b/fresh".into())
                    .expect("rotated ancestor subtree must remain visible after evicting old a");

                // Rotating `a.001` back to `a` makes `a` resolve to `a_node.entry.node` again,
                // but `UncachedDirEntryOps::revalidate` must still return `Evict` for the already-
                // evicted `a_node` so concurrent rotate-out/rotate-back lookups resolve a fresh
                // live entry.
                fasync::unblock(move || {
                    fxfs_dir.rename("a.001", &fxfs_dir, "a").expect("rotate a.001 -> a");
                })
                .await;
                assert_eq!(
                    UncachedDirEntryOps
                        .revalidate(current_task, &a_node.entry)
                        .expect("revalidate rotated-back evicted entry"),
                    RevalidateResult::Evict
                );
                let restored_a = ns
                    .root()
                    .lookup_child(current_task, &mut LookupContext::default(), "a".into())
                    .expect("lookup restored a");
                assert_eq!(restored_a.entry.node.ino, a_node.entry.node.ino);
                assert!(!Arc::ptr_eq(&restored_a.entry, &a_node.entry));
                assert!(!restored_a.entry.is_evicted());
            },
            KernelFeatures { dirent_cache_size: 16, ..Default::default() },
        )
        .await;

        fixture.close().await;
    }

    #[derive(Default)]
    struct TrackingSyncState {
        attr_get_queries: Mutex<Vec<fio::NodeAttributesQuery>>,
        attr_set_count: AtomicU32,
        write_count: AtomicU32,
        omit_root_attributes: AtomicBool,
        use_remote_ids: AtomicBool,
        fail_mutations: AtomicBool,
        writable: AtomicBool,
        malformed_create_node: AtomicBool,
        allocate_status: Mutex<Option<zx::Status>>,
        change_time: AtomicU64,
    }

    impl TrackingSyncState {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                use_remote_ids: AtomicBool::new(true),
                writable: AtomicBool::new(true),
                change_time: AtomicU64::new(5000),
                ..Default::default()
            })
        }

        fn should_fail_mutation(&self) -> bool {
            !self.writable.load(Ordering::SeqCst) || self.fail_mutations.load(Ordering::SeqCst)
        }

        fn attr_get_count(&self) -> usize {
            self.attr_get_queries.lock().len()
        }

        fn take_attr_get_queries(&self) -> Vec<fio::NodeAttributesQuery> {
            std::mem::take(&mut *self.attr_get_queries.lock())
        }
    }

    #[derive(Clone)]
    struct TrackingSyncIo {
        id: u64,
        state: Arc<TrackingSyncState>,
    }

    impl SyncIo for TrackingSyncIo {
        type Directory = MockSyncDirectory;

        fn attr_get(
            &self,
            query: fio::NodeAttributesQuery,
        ) -> Result<(fio::MutableNodeAttributes, fio::ImmutableNodeAttributes), zx::Status>
        {
            self.state.attr_get_queries.lock().push(query);
            let mode = if self.id == 1 {
                FileMode::IFDIR.bits() | 0o755
            } else {
                FileMode::IFREG.bits() | 0o644
            };
            let ct = self.state.change_time.load(Ordering::SeqCst);
            Ok((
                fio::MutableNodeAttributes {
                    mode: Some(mode),
                    modification_time: Some(ct),
                    access_time: Some(ct),
                    ..Default::default()
                },
                fio::ImmutableNodeAttributes {
                    id: Some(self.id),
                    link_count: Some(1),
                    content_size: Some(0),
                    storage_size: Some(0),
                    change_time: Some(ct),
                    ..Default::default()
                },
            ))
        }

        fn attr_set(&self, _attributes: fio::MutableNodeAttributes) -> Result<(), zx::Status> {
            self.state.attr_set_count.fetch_add(1, Ordering::SeqCst);
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn query_filesystem(&self) -> Result<fio::FilesystemInfo, zx::Status> {
            let fs_type = if self.state.use_remote_ids.load(Ordering::SeqCst) {
                fidl_fuchsia_fs::VfsType::Fxfs.into_primitive()
            } else {
                fidl_fuchsia_fs::VfsType::Memfs.into_primitive()
            };
            Ok(fio::FilesystemInfo {
                total_bytes: 1024 * 1024,
                used_bytes: 4096,
                total_nodes: 1000,
                used_nodes: 10,
                free_shared_pool_bytes: 0,
                fs_id: 99,
                block_size: 4096,
                max_filename_size: 255,
                fs_type,
                padding: 0,
                name: [0; 32],
            })
        }

        fn open<F: sync_io_client::Factory<Self>>(
            &self,
            path: &str,
            flags: fio::Flags,
            _attributes: Option<fio::MutableNodeAttributes>,
            _query: fio::NodeAttributesQuery,
            factory: F,
        ) -> Result<F::Result, zx::Status> {
            let ct = self.state.change_time.load(Ordering::SeqCst);
            if path == "." && !flags.contains(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY) {
                let attributes = if self.state.omit_root_attributes.load(Ordering::SeqCst) {
                    None
                } else {
                    Some(fio::NodeAttributes2 {
                        mutable_attributes: fio::MutableNodeAttributes {
                            mode: Some(FileMode::IFDIR.bits() | 0o755),
                            modification_time: Some(ct),
                            access_time: Some(ct),
                            ..Default::default()
                        },
                        immutable_attributes: fio::ImmutableNodeAttributes {
                            id: Some(1),
                            link_count: Some(2),
                            change_time: Some(ct),
                            protocols: Some(fio::NodeProtocolKinds::DIRECTORY),
                            ..Default::default()
                        },
                    })
                };
                return Ok(factory.create_directory(
                    TrackingSyncIo { id: 1, state: Arc::clone(&self.state) },
                    fio::DirectoryInfo { attributes, ..Default::default() },
                ));
            }
            if flags.contains(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY)
                || path == "file"
                || flags.contains(fio::Flags::FLAG_MUST_CREATE)
            {
                if flags.intersects(
                    fio::Flags::FLAG_MUST_CREATE | fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY,
                ) && self.state.should_fail_mutation()
                {
                    return Err(zx::Status::ACCESS_DENIED);
                }
                if flags.contains(fio::Flags::FLAG_MUST_CREATE)
                    && self.state.malformed_create_node.load(Ordering::SeqCst)
                {
                    return Ok(factory.create_node(
                        TrackingSyncIo { id: 4, state: Arc::clone(&self.state) },
                        fio::NodeInfo::default(),
                    ));
                }
                let child_id = if flags.contains(fio::Flags::FLAG_CREATE_AS_UNNAMED_TEMPORARY) {
                    3
                } else {
                    2
                };
                return Ok(factory.create_file(
                    TrackingSyncIo { id: child_id, state: Arc::clone(&self.state) },
                    fio::FileInfo {
                        attributes: Some(fio::NodeAttributes2 {
                            mutable_attributes: fio::MutableNodeAttributes {
                                mode: Some(FileMode::IFREG.bits() | 0o644),
                                modification_time: Some(ct),
                                access_time: Some(ct),
                                ..Default::default()
                            },
                            immutable_attributes: fio::ImmutableNodeAttributes {
                                id: Some(child_id),
                                link_count: Some(1),
                                content_size: Some(0),
                                storage_size: Some(0),
                                change_time: Some(ct),
                                protocols: Some(fio::NodeProtocolKinds::FILE),
                                ..Default::default()
                            },
                        }),
                        ..Default::default()
                    },
                ));
            }
            Err(zx::Status::NOT_FOUND)
        }

        fn open_pipelined<F: sync_io_client::Factory<Self>>(
            &self,
            _paths: &[&str],
            _flags: fio::Flags,
            _query: fio::NodeAttributesQuery,
            _create_factory: impl FnMut() -> F,
        ) -> impl Iterator<Item = Result<F::Result, zx::Status>> {
            std::iter::empty()
        }

        fn link_into(&self, _target_dir: &Self, _name: &str) -> Result<(), zx::Status> {
            Err(zx::Status::ACCESS_DENIED)
        }

        fn unlink(&self, _name: &str, _flags: fio::UnlinkFlags) -> Result<(), zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn rename(
            &self,
            _old_path: &str,
            _new_dir: &Self,
            _new_path: &str,
        ) -> Result<(), zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn create_symlink(&self, _name: &str, _target: &[u8]) -> Result<Self, zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(TrackingSyncIo { id: 10, state: Arc::clone(&self.state) })
        }

        fn read_partial(&self, _offset: u64, _max: usize) -> Result<(Vec<u8>, bool), zx::Status> {
            Ok((vec![], true))
        }

        fn write(&self, _offset: u64, data: &[u8]) -> Result<usize, zx::Status> {
            self.state.write_count.fetch_add(1, Ordering::SeqCst);
            if !self.state.writable.load(Ordering::SeqCst) {
                return Err(zx::Status::ACCESS_DENIED);
            }
            if self.state.fail_mutations.load(Ordering::SeqCst) {
                return Err(zx::Status::IO);
            }
            Ok(data.len())
        }

        fn supports_vectored(&self) -> bool {
            false
        }

        unsafe fn readv(
            &self,
            _offset: u64,
            _iovecs: &mut [zx::sys::zx_iovec_t],
        ) -> Result<usize, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn writev(
            &self,
            _offset: u64,
            _iovecs: &[zx::sys::zx_iovec_t],
        ) -> Result<usize, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn truncate(&self, _length: u64) -> Result<(), zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn vmo_get(&self, _flags: zx::VmarFlags) -> Result<zx::Vmo, zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn sync(&self) -> Result<(), zx::Status> {
            Ok(())
        }

        fn enable_verity(
            &self,
            _descriptor: &zxio_fsverity_descriptor_t,
        ) -> Result<(), zx::Status> {
            Err(zx::Status::NOT_SUPPORTED)
        }

        fn allocate(
            &self,
            _offset: u64,
            _length: u64,
            _mode: syncio::AllocateMode,
        ) -> Result<(), zx::Status> {
            Err(self.state.allocate_status.lock().unwrap_or(zx::Status::NOT_SUPPORTED))
        }

        fn xattr_get(&self, _name: &[u8]) -> Result<Vec<u8>, zx::Status> {
            Err(zx::Status::NOT_FOUND)
        }

        fn xattr_set(
            &self,
            _name: &[u8],
            _value: &[u8],
            _mode: syncio::XattrSetMode,
        ) -> Result<(), zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn xattr_remove(&self, _name: &[u8]) -> Result<(), zx::Status> {
            if self.state.should_fail_mutation() {
                return Err(zx::Status::ACCESS_DENIED);
            }
            Ok(())
        }

        fn xattr_list(&self) -> Result<Vec<Vec<u8>>, zx::Status> {
            Ok(vec![])
        }

        fn open_directory(&self) -> Result<Self::Directory, zx::Status> {
            Ok(MockSyncDirectory)
        }
    }

    fn mount_tracking_fs(
        kernel: &Kernel,
        state: Arc<TrackingSyncState>,
        rights: fio::Flags,
        flags: FileSystemFlags,
    ) -> (FileSystemHandle, NamespaceNode) {
        state.writable.store(rights.intersects(WRITABLE_RIGHTS), Ordering::SeqCst);
        let mut options = FileSystemOptions { flags, ..Default::default() };
        let (remotefs, root_node, info, node_id) = RemoteFs::new_with_io(
            TrackingSyncIo { id: 1, state },
            rights,
            &options,
            "tracking_remotefs",
        )
        .expect("new_with_io failed");
        if !rights.contains(fio::PERM_WRITABLE) {
            options.flags |= FileSystemFlags::RDONLY;
        }
        let use_remote_ids = remotefs.use_remote_ids();
        let fs =
            FileSystem::new(kernel, CacheMode::Cached(kernel.fs_cache_config()), remotefs, options)
                .expect("FileSystem::new failed");
        let root_ino = if use_remote_ids { node_id } else { fs.allocate_ino() };
        fs.create_root_with_info(root_ino, root_node, info);
        let root = Namespace::new(fs.clone()).root();
        (fs, root)
    }

    #[test]
    fn test_info_state_rollback_and_concurrency() {
        let info = DynamicLockDepRwLock::new::<FsNodeInfoLevel>(FsNodeInfo::default());

        // 1. Isolated failed dirty op restores `IN_SYNC`.
        let state = InfoState::new(InitialInfoState::InSync);
        {
            let mut guard = state.dirty_op_guard(false);
            assert_eq!(state.state_bits(), 1);
            guard.rollback_on_drop();
        }
        assert_eq!(state.state_bits(), InfoState::IN_SYNC);
        assert!(state.is_size_accurate());

        // 2. Isolated failed truncate restores `IN_SYNC` and clears `TRUNCATED`.
        {
            let mut guard = state.dirty_op_guard(true);
            assert_eq!(state.state_bits(), InfoState::TRUNCATED | 1);
            assert!(!state.is_size_accurate());
            guard.rollback_on_drop();
        }
        assert_eq!(state.state_bits(), InfoState::IN_SYNC);
        assert!(state.is_size_accurate());

        // 3. ABA: a concurrent dirty op that starts and finishes before rollback prevents
        //    restoring `IN_SYNC` because `dirty_seq` incremented.
        {
            let mut guard1 = state.dirty_op_guard(false);
            {
                let _guard2 = state.dirty_op_guard(false);
                assert_eq!(state.state_bits(), 2);
            }
            assert_eq!(state.state_bits(), 1);
            guard1.rollback_on_drop();
        }
        assert_eq!(state.state_bits(), 0);

        // 4. Refresh back to clean; an active concurrent dirty op prevents rollback.
        state.maybe_refresh(&info, |_| Ok(()), |_| unreachable!()).unwrap();
        assert_eq!(state.state_bits(), InfoState::IN_SYNC);
        let guard2;
        {
            let mut guard1 = state.dirty_op_guard(false);
            guard2 = state.dirty_op_guard(false);
            guard1.rollback_on_drop();
        }
        assert_eq!(state.state_bits(), 1);
        drop(guard2);
        assert_eq!(state.state_bits(), 0);

        // 5. Entering while already dirty does not restore `IN_SYNC` on rollback.
        {
            let mut guard = state.dirty_op_guard(false);
            guard.rollback_on_drop();
        }
        assert_eq!(state.state_bits(), 0);

        // 6. Entering while `PENDING_REFRESH` is set does not restore `IN_SYNC` on rollback.
        state
            .maybe_refresh(
                &info,
                |_| {
                    let mut guard = state.dirty_op_guard(false);
                    assert_eq!(state.state_bits(), InfoState::PENDING_REFRESH | 1);
                    guard.rollback_on_drop();
                    Ok(())
                },
                |_| unreachable!(),
            )
            .unwrap();
        assert_eq!(state.state_bits(), 0);

        // 7. Sequence wraparound from `u32::MAX` to `0` preserves lower state bits.
        state.0.store(
            ((u32::MAX as u64) << InfoState::SEQ_SHIFT) | InfoState::IN_SYNC,
            Ordering::Relaxed,
        );
        {
            let mut guard = state.dirty_op_guard(false);
            assert_eq!(state.0.load(Ordering::Relaxed), 1);
            guard.rollback_on_drop();
        }
        assert_eq!(state.0.load(Ordering::Relaxed), InfoState::IN_SYNC);

        // 8. `mark_truncated` sets `TRUNCATED` while held, invalidates `is_size_accurate`,
        //    blocks rollback, and clears on refresh (while remaining a no-op on `UNCACHED`).
        {
            let mut guard = state.dirty_op_guard(false);
            guard.mark_truncated();
            guard.rollback_on_drop();
            assert_eq!(state.state_bits(), InfoState::TRUNCATED | 1);
            assert!(!state.is_size_accurate());
        }
        assert_eq!(state.state_bits(), InfoState::TRUNCATED);
        assert!(!state.is_size_accurate());
        state.maybe_refresh(&info, |_| Ok(()), |_| unreachable!()).unwrap();
        assert_eq!(state.state_bits(), InfoState::IN_SYNC);
        assert!(state.is_size_accurate());

        let uncached = InfoState::new(InitialInfoState::Uncached);
        {
            let mut guard = uncached.dirty_op_guard(false);
            guard.mark_truncated();
        }
        assert_eq!(uncached.state_bits(), InfoState::UNCACHED);
        assert!(!uncached.is_size_accurate());
    }

    #[test]
    fn test_will_dirty_deduplication() {
        let state = TrackingSyncState::new();
        let node =
            BaseNode::new(TrackingSyncIo { id: 1, state }, InitialInfoState::InSync, None, true);

        // Passing the same node twice (e.g. intra-directory rename) restores `IN_SYNC` on error.
        let res: Result<(), Errno> = will_dirty(&[&node, &node], || error!(EACCES));
        assert_eq!(res, error!(EACCES));
        assert_eq!(node.info_state.state_bits(), InfoState::IN_SYNC);

        // Returning `Ok` clears `IN_SYNC` and leaves the node dirty.
        let res: Result<(), Errno> = will_dirty(&[&node, &node], || Ok(()));
        assert!(res.is_ok());
        assert_eq!(node.info_state.state_bits(), 0);
    }

    #[::fuchsia::test]
    async fn test_ro_mount_preserves_in_sync_and_skips_atime_flush() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();

            // 1. `!PERM_WRITABLE` mount stays `IN_SYNC` without issuing `attr_get`; failed direct
            //    mutating ops return `EACCES` and roll back to `IN_SYNC`.
            let state = TrackingSyncState::new();
            let (ro_fs, ro_root) = mount_tracking_fs(
                kernel,
                Arc::clone(&state),
                fio::PERM_READABLE,
                FileSystemFlags::empty(),
            );
            assert!(
                !ro_root
                    .entry
                    .node
                    .downcast_ops::<RemoteNode<TrackingSyncIo>>()
                    .unwrap()
                    .node
                    .writable_connection
            );
            assert!(ro_fs.flags().contains(FileSystemFlags::RDONLY));
            ro_root.entry.node.update_info(|info| info.pending_time_access_update = true);
            {
                let info =
                    ro_root.entry.node.fetch_and_refresh_info(current_task).expect("fetch failed");
                // Cached (`not_needed`) path returns the read guard without mutating `info`.
                assert!(info.pending_time_access_update);
            }
            assert_eq!(state.attr_get_count(), 0);

            assert_eq!(
                ro_root.entry.node.ops().set_xattr(
                    &ro_root.entry.node,
                    current_task,
                    "user.k".into(),
                    b"v",
                    XattrOp::Set,
                ),
                error!(EACCES)
            );
            assert_eq!(
                ro_root.entry.node.ops().remove_xattr(
                    &ro_root.entry.node,
                    current_task,
                    "user.k".into(),
                ),
                error!(EACCES)
            );
            ro_root
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("fetch after RO xattr ops failed");
            assert_eq!(state.attr_get_count(), 0);

            // `forget` on a non-writable connection skips `PENDING_ACCESS_TIME_UPDATE`.
            let ro_node = Box::new(RemoteNode::new(
                TrackingSyncIo { id: 2, state: Arc::clone(&state) },
                InitialInfoState::InSync,
                None,
                false,
            ));
            let mut info = FsNodeInfo::default();
            info.pending_time_access_update = true;
            ro_node.forget(current_task, None, info).expect("ro forget failed");
            let ro_symlink = Box::new(RemoteSymlink::new(
                BaseNode::new(
                    TrackingSyncIo { id: 3, state: Arc::clone(&state) },
                    InitialInfoState::InSync,
                    None,
                    false,
                ),
                b"target".as_slice(),
            ));
            let mut symlink_info = FsNodeInfo::default();
            symlink_info.pending_time_access_update = true;
            ro_symlink.forget(current_task, None, symlink_info).expect("ro symlink forget failed");
            assert_eq!(state.attr_get_count(), 0);

            // `forget` on a writable connection still flushes `PENDING_ACCESS_TIME_UPDATE`.
            let rw_node = Box::new(RemoteNode::new(
                TrackingSyncIo { id: 2, state: Arc::clone(&state) },
                InitialInfoState::InSync,
                None,
                true,
            ));
            let mut info = FsNodeInfo::default();
            info.pending_time_access_update = true;
            rw_node.forget(current_task, None, info).expect("rw forget failed");
            assert_eq!(
                state.take_attr_get_queries(),
                vec![fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE]
            );

            // 2. RO mount with missing initial root attributes refreshes once (without
            //    `PENDING_ACCESS_TIME_UPDATE`) and remains `IN_SYNC` thereafter.
            let missing_state = TrackingSyncState::new();
            missing_state.omit_root_attributes.store(true, Ordering::SeqCst);
            let (_missing_fs, missing_root) = mount_tracking_fs(
                kernel,
                Arc::clone(&missing_state),
                fio::PERM_READABLE,
                FileSystemFlags::empty(),
            );
            missing_root.entry.node.update_info(|info| info.pending_time_access_update = true);
            {
                let info = missing_root
                    .entry
                    .node
                    .fetch_and_refresh_info_with_flags(current_task, StatxFlags::AT_STATX_DONT_SYNC)
                    .expect("dont_sync failed");
                assert!(info.pending_time_access_update);
            }
            assert_eq!(missing_state.attr_get_count(), 0);

            {
                let info = missing_root
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("initial refresh failed");
                assert!(!info.pending_time_access_update);
            }
            let queries = missing_state.take_attr_get_queries();
            assert_eq!(queries, vec![NODE_INFO_ATTRIBUTES]);

            missing_root
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("cached fetch failed");
            assert_eq!(missing_state.attr_get_count(), 0);

            // 3. Writable mount remounted RW -> `RDONLY` -> RW preserves
            //    `pending_time_access_update` and newer `time_access` while `RDONLY` (on both
            //    cached `stat` and dirty refresh), then flushes `PENDING_ACCESS_TIME_UPDATE` once
            //    remounted RW.
            let remount_state = TrackingSyncState::new();
            let (remount_fs, remount_root) = mount_tracking_fs(
                kernel,
                Arc::clone(&remount_state),
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                FileSystemFlags::empty(),
            );
            assert!(
                remount_root
                    .entry
                    .node
                    .downcast_ops::<RemoteNode<TrackingSyncIo>>()
                    .unwrap()
                    .node
                    .writable_connection
            );
            assert!(!remount_fs.flags().contains(FileSystemFlags::RDONLY));
            let newer_atime = UtcInstant::from_nanos(99_999);
            remount_root.entry.node.update_info(|info| {
                info.pending_time_access_update = true;
                info.time_access = newer_atime;
            });

            remount_fs
                .reconfigure(current_task, FileSystemFlags::RDONLY, &MountParams::default())
                .expect("remount RDONLY failed");
            assert!(remount_fs.flags().contains(FileSystemFlags::RDONLY));
            // Cached `stat` while `RDONLY` does not issue `attr_get` or drop pending atime.
            {
                let info = remount_root
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("cached RDONLY fetch failed");
                assert!(info.pending_time_access_update);
                assert_eq!(info.time_access, newer_atime);
            }
            assert_eq!(remount_state.attr_get_count(), 0);

            // A succeeding internal mutation on the writable backing handle while `RDONLY` still
            // invalidates `IN_SYNC`; the subsequent refresh omits `PENDING_ACCESS_TIME_UPDATE` and
            // preserves `pending_time_access_update` and `newer_atime`.
            remount_root
                .entry
                .node
                .ops()
                .set_xattr(
                    &remount_root.entry.node,
                    current_task,
                    "user.k".into(),
                    b"v",
                    XattrOp::Set,
                )
                .expect("direct set_xattr on writable handle failed");
            {
                let info = remount_root
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("dirty RDONLY fetch failed");
                assert!(info.pending_time_access_update);
                assert_eq!(info.time_access, newer_atime);
            }
            assert_eq!(remount_state.take_attr_get_queries(), vec![NODE_INFO_ATTRIBUTES]);

            // Remounting back to RW flushes `PENDING_ACCESS_TIME_UPDATE` on the next refresh.
            remount_fs
                .reconfigure(current_task, FileSystemFlags::empty(), &MountParams::default())
                .expect("remount RW failed");
            assert!(!remount_fs.flags().contains(FileSystemFlags::RDONLY));
            remount_root
                .entry
                .node
                .ops()
                .set_xattr(
                    &remount_root.entry.node,
                    current_task,
                    "user.k".into(),
                    b"v2",
                    XattrOp::Set,
                )
                .expect("RW set_xattr failed");
            {
                let info = remount_root
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("RW fetch failed");
                assert!(!info.pending_time_access_update);
            }
            assert_eq!(
                remount_state.take_attr_get_queries(),
                vec![NODE_INFO_ATTRIBUTES | fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE]
            );

            // 4. Uncached RO mount (`-o ro,uncached`) still refreshes on every `stat` while
            //    omitting `PENDING_ACCESS_TIME_UPDATE` and clearing `pending_time_access_update`.
            let uncached_state = TrackingSyncState::new();
            let uncached_opts = FileSystemOptions {
                flags: FileSystemFlags::RDONLY,
                params: MountParams::parse(b"uncached".into()).expect("parse uncached"),
                ..Default::default()
            };
            let (uncached_rfs, uncached_root_node, uncached_info, uncached_id) =
                RemoteFs::new_with_io_internal(
                    TrackingSyncIo { id: 1, state: Arc::clone(&uncached_state) },
                    fio::PERM_READABLE,
                    &uncached_opts,
                    "remotefs",
                    /* allow_plain_options = */ true,
                )
                .expect("new_with_io_internal uncached failed");
            let uncached_fs =
                FileSystem::new(kernel, CacheMode::Uncached, uncached_rfs, uncached_opts)
                    .expect("FileSystem::new uncached failed");
            uncached_fs.create_root_with_info(uncached_id, uncached_root_node, uncached_info);
            let uncached_root = Namespace::new(uncached_fs).root();
            for _ in 0..2 {
                uncached_root.entry.node.update_info(|info| info.pending_time_access_update = true);
                let info = uncached_root
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("uncached fetch failed");
                assert!(!info.pending_time_access_update);
            }
            assert_eq!(
                uncached_state.take_attr_get_queries(),
                vec![NODE_INFO_ATTRIBUTES, NODE_INFO_ATTRIBUTES]
            );

            // Look up a child file through `LookupFactory` and verify its uncached refresh also
            // omits `PENDING_ACCESS_TIME_UPDATE` and clears `pending_time_access_update`.
            let uncached_file = uncached_root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup uncached file failed");
            for _ in 0..2 {
                uncached_file.entry.node.update_info(|info| info.pending_time_access_update = true);
                let info = uncached_file
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("uncached child fetch failed");
                assert!(!info.pending_time_access_update);
            }
            assert_eq!(
                uncached_state.take_attr_get_queries(),
                vec![NODE_INFO_ATTRIBUTES, NODE_INFO_ATTRIBUTES]
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_symlink_tmpfile_zero_write_and_empty_update_attributes() {
        spawn_kernel_and_run(async move |current_task| {
            let kernel = current_task.kernel();
            let state = TrackingSyncState::new();
            state.change_time.store(12_345, Ordering::SeqCst);
            let (_fs, root) = mount_tracking_fs(
                kernel,
                Arc::clone(&state),
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                FileSystemFlags::empty(),
            );

            // 1. `create_tmpfile` (`O_TMPFILE`) does not dirty the parent directory.
            let _tmpfile = root
                .create_tmpfile(current_task, mode!(IFREG, 0o600), OpenFlags::RDWR)
                .expect("create_tmpfile failed");
            root.entry.node.fetch_and_refresh_info(current_task).expect("parent stat failed");
            assert_eq!(state.attr_get_count(), 0);

            // 2. `create_symlink` with `has_remote_ids` queries `NODE_INFO_ATTRIBUTES | ID`,
            //    preserves `IFLNK` / `target.len()` / `ctime_floor`, and starts `IN_SYNC`.
            let target = "some/symlink/target";
            let symlink = root
                .create_symlink(current_task, "link".into(), target.into())
                .expect("create_symlink failed");
            assert_eq!(
                state.take_attr_get_queries(),
                vec![NODE_INFO_ATTRIBUTES | fio::NodeAttributesQuery::ID]
            );
            {
                let info = symlink
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("symlink stat failed");
                assert!(info.mode.is_lnk());
                assert_eq!(info.size, target.len());
                assert_eq!(info.time_status_change.into_nanos(), 12_345);
            }
            assert_eq!(state.attr_get_count(), 0);
            // Lowering the backing `change_time` cannot regress `ctime` below the creation floor.
            state.change_time.store(1_000, Ordering::SeqCst);
            symlink
                .entry
                .node
                .ops()
                .set_xattr(&symlink.entry.node, current_task, "user.s".into(), b"1", XattrOp::Set)
                .expect("symlink set_xattr failed");
            {
                let info = symlink
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("symlink refresh failed");
                assert_eq!(info.time_status_change.into_nanos(), 12_345);
            }
            let _ = state.take_attr_get_queries();
            state.change_time.store(12_345, Ordering::SeqCst);

            // Without `has_remote_ids` (e.g. Memfs), `create_symlink` skips the creation-time
            // `attr_get`, allocates a local inode ID, and starts `Dirty` so the first `stat`
            // refreshes once and subsequent `stat`s hit the cache.
            let memfs_state = TrackingSyncState::new();
            memfs_state.use_remote_ids.store(false, Ordering::SeqCst);
            let (_memfs, memfs_root) = mount_tracking_fs(
                kernel,
                Arc::clone(&memfs_state),
                fio::PERM_READABLE | fio::PERM_WRITABLE,
                FileSystemFlags::empty(),
            );
            let memfs_symlink = memfs_root
                .create_symlink(current_task, "link".into(), target.into())
                .expect("non-remote-id create_symlink failed");
            assert_eq!(memfs_state.attr_get_count(), 0);
            assert_ne!(memfs_symlink.entry.node.ino, 10);
            {
                let info = memfs_symlink.entry.node.info();
                assert!(info.mode.is_lnk());
                assert_eq!(info.size, target.len());
            }
            {
                let info = memfs_symlink
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("non-remote-id symlink first stat failed");
                assert!(info.mode.is_lnk());
            }
            assert_eq!(memfs_state.take_attr_get_queries(), vec![NODE_INFO_ATTRIBUTES]);
            memfs_symlink
                .entry
                .node
                .fetch_and_refresh_info(current_task)
                .expect("non-remote-id symlink cached stat failed");
            assert_eq!(memfs_state.attr_get_count(), 0);

            // 3. Zero-byte `write` does not issue a remote write or dirty the file.
            let file_node = root
                .lookup_child(current_task, &mut LookupContext::default(), "file".into())
                .expect("lookup file failed");
            let file = file_node.open(current_task, OpenFlags::RDWR).expect("open file failed");
            assert_eq!(
                file.write(current_task, &mut VecInputBuffer::new(&[])).expect("0-byte write"),
                0
            );
            assert_eq!(state.write_count.load(Ordering::SeqCst), 0);
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            // 4. Empty `MutableNodeAttributes` (`TIME_CHANGE` only) reaches
            //    `BaseNode::update_attributes`, skips `attr_set`, and preserves `IN_SYNC`.
            let prev_ctime = file_node.entry.node.info().time_status_change;
            file_node
                .entry
                .node
                .update_attributes(current_task, FsNodeAttrFlags::TIME_CHANGE, |_info| Ok(()))
                .expect("empty update_attributes failed");
            assert!(file_node.entry.node.info().time_status_change > prev_ctime);
            assert_eq!(state.attr_set_count.load(Ordering::SeqCst), 0);
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            // 5. Failed `update_attributes`, failed `truncate`, and failed non-zero `write`
            //    restore `IN_SYNC`.
            state.fail_mutations.store(true, Ordering::SeqCst);
            let err = file_node.entry.node.update_attributes(
                current_task,
                FsNodeAttrFlags::MODE,
                |info| {
                    info.mode = mode!(IFREG, 0o600);
                    Ok(())
                },
            );
            assert!(err.is_err());
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            let err = file_node.entry.node.truncate(current_task, &file_node.mount, 16);
            assert!(err.is_err());
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            let err = file.write(current_task, &mut VecInputBuffer::new(b"abc"));
            assert_eq!(err, error!(EIO));
            assert_eq!(state.write_count.load(Ordering::SeqCst), 1);
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            // 6. Real non-zero write invalidates `IN_SYNC` (`TimestampPolicy::FilesystemManaged`),
            //    and a writable refresh flushes `PENDING_ACCESS_TIME_UPDATE`.
            state.fail_mutations.store(false, Ordering::SeqCst);
            file_node.entry.node.update_info(|info| info.pending_time_access_update = true);
            assert_eq!(
                file.write(current_task, &mut VecInputBuffer::new(b"abc")).expect("write failed"),
                3
            );
            assert_eq!(state.write_count.load(Ordering::SeqCst), 2);
            {
                let info = file_node
                    .entry
                    .node
                    .fetch_and_refresh_info(current_task)
                    .expect("file stat failed");
                assert!(!info.pending_time_access_update);
            }
            assert_eq!(
                state.take_attr_get_queries(),
                vec![NODE_INFO_ATTRIBUTES | fio::NodeAttributesQuery::PENDING_ACCESS_TIME_UPDATE]
            );

            // 7. `PunchHole` returning `NOT_SUPPORTED` succeeds without dirtying the file or
            //    invalidating `get_size`, while other `Allocate` and `PunchHole` errors leave the
            //    file dirty and mark `TRUNCATED` so `get_size` refreshes instead of reading a
            //    stale cached size.
            file.fallocate(current_task, FallocMode::PunchHole, 0, 4096)
                .expect("punch hole NOT_SUPPORTED should return Ok(())");
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 0);
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            file_node.entry.node.update_info(|info| info.size = 123);
            *state.allocate_status.lock() = Some(zx::Status::NO_SPACE);
            let err =
                file.fallocate(current_task, FallocMode::Allocate { keep_size: false }, 0, 4096);
            *state.allocate_status.lock() = None;
            assert_eq!(err, error!(ENOSPC));
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 0);
            assert_eq!(state.attr_get_count(), 1);
            let _ = state.take_attr_get_queries();
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            file_node.entry.node.update_info(|info| info.size = 456);
            *state.allocate_status.lock() = Some(zx::Status::IO);
            let err = file.fallocate(current_task, FallocMode::PunchHole, 0, 4096);
            *state.allocate_status.lock() = None;
            assert_eq!(err, error!(EIO));
            assert_eq!(file_node.entry.node.get_size(current_task).expect("get_size failed"), 0);
            assert_eq!(state.attr_get_count(), 1);
            let _ = state.take_attr_get_queries();
            file_node.entry.node.fetch_and_refresh_info(current_task).expect("file stat failed");
            assert_eq!(state.attr_get_count(), 0);

            // 8. Failed `create_node` (remote open error) restores parent `IN_SYNC`, while
            //    `create_child` rejecting malformed `Factory` metadata with `EIO` after remote
            //    open succeeds leaves the parent directory dirty (`!IN_SYNC`).
            root.entry.node.fetch_and_refresh_info(current_task).expect("parent refresh failed");
            let _ = state.take_attr_get_queries();
            state.fail_mutations.store(true, Ordering::SeqCst);
            let err = root.create_node(
                current_task,
                "denied".into(),
                mode!(IFREG, 0o644),
                DeviceId::NONE,
            );
            state.fail_mutations.store(false, Ordering::SeqCst);
            assert_eq!(err.unwrap_err(), errno!(EACCES));
            root.entry.node.fetch_and_refresh_info(current_task).expect("parent stat failed");
            assert_eq!(state.attr_get_count(), 0);

            state.malformed_create_node.store(true, Ordering::SeqCst);
            let err =
                root.create_node(current_task, "bad".into(), mode!(IFREG, 0o644), DeviceId::NONE);
            state.malformed_create_node.store(false, Ordering::SeqCst);
            assert_eq!(err.unwrap_err(), errno!(EIO));
            root.entry.node.fetch_and_refresh_info(current_task).expect("parent stat failed");
            assert_eq!(state.attr_get_count(), 1);
        })
        .await;
    }
}
