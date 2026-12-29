// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![recursion_limit = "512"]

use fuchsia_rcu::RcuReadScope;
use linux_uapi::FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2;
use starnix_core::mm::memory::MemoryObject;
use starnix_core::mm::{MemoryAccessorExt, PAGE_SIZE, ProtectionFlags};
use starnix_core::mutable_state::Guard;
use starnix_core::security;
use starnix_core::task::waiter::WaiterOptions;
use starnix_core::task::{CurrentTask, EventHandler, Kernel, WaitCanceler, WaitQueue, Waiter};
use starnix_core::vfs::buffers::{
    Buffer, InputBuffer, InputBufferExt as _, OutputBuffer, OutputBufferCallback,
};
use starnix_core::vfs::pipe::Pipe;
use starnix_core::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
use starnix_core::vfs::pseudo::simple_directory::SimpleDirectory;
use starnix_core::vfs::pseudo::simple_file::SimpleFileNode;
use starnix_core::vfs::pseudo::vec_directory::{VecDirectory, VecDirectoryEntry};
use starnix_core::vfs::{
    AppendLockWriteGuard, CacheMode, CheckAccessReason, DirEntry, DirEntryOps, DirectoryEntryType,
    DirentSink, FallocMode, FdNumber, FileHandle, FileObject, FileObjectState, FileOps, FileSystem,
    FileSystemHandle, FileSystemOps, FileSystemOptions, FsLockDepType, FsNode, FsNodeAttrFlags,
    FsNodeFlags, FsNodeHandle, FsNodeInfo, FsNodeOps, FsStr, FsString, NamespaceNode,
    PeekBufferSegmentsCallback, RenameContext, RevalidateResult, SeekTarget, StatxFlags,
    SymlinkTarget, ValueOrSize, WeakFileHandle, XattrOp, default_eof_offset, default_fcntl,
    default_seek, fileops_impl_nonseekable, fileops_impl_noop_sync, fs_node_impl_dir_readonly,
};
use starnix_lifecycle::AtomicCounter;
use starnix_logging::{log_error, log_trace, log_warn, track_stub};
use starnix_sync::{
    AtomicMonotonicInstant, DynamicLockDepRwLock, FuseConnectionStateLock, FuseConnectionsLock,
    FuseDirEntryStateLock, FuseNodeStateLock, LockDepGuard, LockDepMutex, LockDepReadGuard,
    LockDepWriteGuard, LockGuarded, WriteProof, WriteProofToken,
};
use starnix_syscalls::{SyscallArg, SyscallResult};
use starnix_types::time::{NANOS_PER_SECOND, timespec_from_time};
use starnix_types::vfs::default_statfs;
use starnix_uapi::auth::{CAP_FOWNER, FsCred};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EINTR, EINVAL, ENOENT, ENOSYS, Errno};
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::math::round_up_to_increment;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::vfs::FdEvents;
use starnix_uapi::{
    FUSE_SUPER_MAGIC, errno, errno_from_code, error, ino_t, mode, off_t, statfs, uapi,
};
use std::cell::RefCell;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, VecDeque};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};

const FUSE_DEFAULT_MAX_PAGES: u16 = 32;
// Matches Linux FUSE_NAME_MAX.
const FUSE_NAME_MAX: u32 = 1024;

static FUSE_DEFAULT_MAX_WRITE: std::sync::LazyLock<u32> =
    std::sync::LazyLock::new(|| (FUSE_DEFAULT_MAX_PAGES as u32) * (*PAGE_SIZE as u32));

const FUSE_ROOT_ID_U64: u64 = uapi::FUSE_ROOT_ID as u64;
const CONFIGURATION_AVAILABLE_EVENT: u64 = u64::MAX;
const FUSE_MODE_MASK: FileMode =
    FileMode::from_bits(FileMode::IFMT.bits() | FileMode::PERMISSIONS.bits());

#[derive(Debug)]
struct DevFuse {
    connection: Arc<FuseConnection>,
}

pub fn open_fuse_device(
    current_task: &CurrentTask,
    _id: DeviceId,
    _node: &NamespaceNode,
    _flags: OpenFlags,
) -> Result<Box<dyn FileOps>, Errno> {
    let connection = fuse_connections(current_task.kernel()).new_connection(current_task);
    Ok(Box::new(DevFuse { connection }))
}

fn attr_valid_to_duration(attr_valid: u64, attr_valid_nsec: u32) -> zx::MonotonicDuration {
    let clamped_nsec = std::cmp::min(attr_valid_nsec, (NANOS_PER_SECOND - 1) as u32);
    zx::MonotonicDuration::from_seconds(i64::try_from(attr_valid).unwrap_or(i64::MAX))
        + zx::MonotonicDuration::from_nanos(i64::from(clamped_nsec))
}

fn attr_time_to_instant<T: zx::Timeline>(sec: u64, nsec: u32) -> zx::Instant<T> {
    // Match Linux FUSE attribute timestamp normalization: clamp `tv_nsec` to
    // `NANOS_PER_SECOND - 1` without carrying into `tv_sec`, and treat `sec` as signed `i64`.
    let clamped_nsec = std::cmp::min(nsec, (NANOS_PER_SECOND - 1) as u32);
    let nanos = (i128::from(sec as i64) * i128::from(NANOS_PER_SECOND) + i128::from(clamped_nsec))
        .clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64;
    zx::Instant::from_nanos(nanos)
}

fn is_valid_fuse_file_type(mode: FileMode) -> bool {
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

fn validate_fuse_attr(attributes: &uapi::fuse_attr) -> Result<(), Errno> {
    if !is_valid_fuse_file_type(FileMode::from_bits(attributes.mode))
        || attributes.size > i64::MAX as u64
    {
        return error!(EIO);
    }
    Ok(())
}

fn validate_new_entry(
    entry: &uapi::fuse_entry_out,
    expected_file_type: FileMode,
) -> Result<(), Errno> {
    if entry.nodeid == 0 || entry.nodeid == FUSE_ROOT_ID_U64 {
        return error!(EIO);
    }
    validate_fuse_attr(&entry.attr)?;
    if FileMode::from_bits(entry.attr.mode).fmt() != expected_file_type {
        return error!(EIO);
    }
    Ok(())
}

impl FileOps for DevFuse {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn close(self: Box<Self>, _file: &FileObjectState, _current_task: &CurrentTask) {
        self.connection.lock().disconnect();
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        file.blocking_op(current_task, FdEvents::POLLIN, None, || self.connection.lock().read(data))
    }

    fn write(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        debug_assert!(offset == 0);
        self.connection.write(current_task, data)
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
        self.connection.lock().wait_async(waiter, events, handler)
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(self.connection.lock().query_events())
    }

    fn ioctl(
        &self,
        _file: &FileObject,
        current_task: &CurrentTask,
        request: u32,
        arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        match request {
            FUSE_DEV_IOC_PASSTHROUGH_OPEN_V2 => {
                let fd = current_task.read_object::<FdNumber>(arg.into())?;
                let fd = current_task.files().get(fd)?;
                // Reject non-regular files (including `/dev/fuse` and `/dev/loopN`), non-seekable
                // or seekless files, files whose writes do not advance the seek offset (since
                // `FuseFileObject` exposes seekable persistent-offset semantics), nested FUSE
                // files, stacked filesystems (such as `overlayfs`), and files with an active
                // backing file so passthrough delegation cannot form cyclic or unboundedly deep
                // chains.
                if !fd.node().is_reg()
                    || !fd.ops().is_seekable()
                    || !fd.ops().has_persistent_offsets()
                    || !fd.ops().writes_update_seek_offset()
                    || fd.fs.downcast_ops::<FuseFs>().is_some()
                    || fd.fs.stack_depth() > 0
                    || fd.ops().backing_file().is_some()
                {
                    return error!(EINVAL);
                }
                let id = {
                    let mut connection = self.connection.lock();
                    let (mut id, _) = connection.last_passthrough_id.overflowing_add(1);
                    let mut entry = connection.registered_passthrough.entry(id);
                    while id == 0 || matches!(entry, Entry::Occupied(_)) {
                        let (new_id, _) = id.overflowing_add(1);
                        id = new_id;
                        entry = connection.registered_passthrough.entry(id);
                    }
                    entry.or_insert_with(|| Arc::downgrade(&fd));
                    connection.last_passthrough_id = id;
                    id
                };
                Ok(id.into())
            }
            _ => error!(ENOTTY),
        }
    }
}

pub fn new_fuse_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    let fd = fs_args::parse::<FdNumber>(
        options.params.get(b"fd").ok_or_else(|| errno!(EINVAL))?.as_ref(),
    )?;
    let default_permissions = options.params.get(b"default_permissions").is_some();
    let connection = current_task
        .files()
        .get(fd)?
        .downcast_file::<DevFuse>()
        .ok_or_else(|| errno!(EINVAL))?
        .connection
        .clone();

    let fs = FileSystem::new(
        current_task.kernel(),
        CacheMode::Cached(current_task.kernel().fs_cache_config()),
        FuseFs { connection: connection.clone() },
        options,
    )?;
    let fuse_node = FuseNode::new(connection.clone(), FUSE_ROOT_ID_U64, 0, FileMode::IFDIR);
    fuse_node.state.lock().nlookup += 1;

    fs.create_root(FUSE_ROOT_ID_U64, fuse_node);

    {
        let mut state = connection.lock();
        state.connect(Arc::downgrade(&fs), default_permissions);
        state.execute_operation(
            current_task,
            FuseNode::from_node(&fs.root().node),
            FuseOperation::Init,
        )?;
    }
    Ok(fs)
}

fn fuse_connections(kernel: &Kernel) -> Arc<FuseConnections> {
    kernel.expando.get::<FuseConnections>()
}

pub fn new_fusectl_fs(
    current_task: &CurrentTask,
    options: FileSystemOptions,
) -> Result<FileSystemHandle, Errno> {
    let fs = FileSystem::new(current_task.kernel(), CacheMode::Uncached, FuseCtlFs, options)?;

    let root_ino = fs.allocate_ino();
    fs.create_root_with_info(
        root_ino,
        FuseCtlConnectionsDirectory {},
        FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
    );

    Ok(fs)
}

#[derive(Debug)]
struct FuseFs {
    connection: Arc<FuseConnection>,
}

impl FileSystemOps for FuseFs {
    fn fs_lockdep_type(&self) -> FsLockDepType {
        FsLockDepType::Fuse
    }

    fn rename(
        &self,
        _fs: &FileSystem,
        current_task: &CurrentTask,
        context: &mut RenameContext<'_>,
        old_name: &FsStr,
        new_name: &FsStr,
    ) -> Result<(), Errno> {
        let old_parent = &context.old_parent().node;
        let new_parent = &context.new_parent().node;
        if FuseNode::from_node(new_parent).is_bad() {
            return error!(EIO);
        }
        self.connection.lock().execute_operation(
            current_task,
            FuseNode::from_node(&old_parent),
            FuseOperation::Rename {
                old_name: old_name.to_owned(),
                new_dir: new_parent.node_key(),
                new_name: new_name.to_owned(),
            },
        )?;
        Ok(())
    }

    fn uses_external_node_ids(&self) -> bool {
        true
    }

    fn statfs(&self, fs: &FileSystem, current_task: &CurrentTask) -> Result<statfs, Errno> {
        let node = FuseNode::from_node(&fs.root().node);
        let response =
            self.connection.lock().execute_operation(current_task, &node, FuseOperation::Statfs)?;
        let FuseResponse::Statfs(statfs_out) = response else {
            return error!(EINVAL);
        };
        Ok(statfs {
            f_type: FUSE_SUPER_MAGIC as i64,
            f_blocks: statfs_out.st.blocks.try_into().map_err(|_| errno!(EINVAL))?,
            f_bfree: statfs_out.st.bfree.try_into().map_err(|_| errno!(EINVAL))?,
            f_bavail: statfs_out.st.bavail.try_into().map_err(|_| errno!(EINVAL))?,
            f_files: statfs_out.st.files.try_into().map_err(|_| errno!(EINVAL))?,
            f_ffree: statfs_out.st.ffree.try_into().map_err(|_| errno!(EINVAL))?,
            f_bsize: statfs_out.st.bsize.try_into().map_err(|_| errno!(EINVAL))?,
            f_namelen: statfs_out.st.namelen.try_into().map_err(|_| errno!(EINVAL))?,
            f_frsize: statfs_out.st.frsize.try_into().map_err(|_| errno!(EINVAL))?,
            ..statfs::default()
        })
    }
    fn name(&self) -> &'static FsStr {
        "fuse".into()
    }
    fn is_storage_backed(&self) -> bool {
        true
    }
    fn unmount(&self) {
        self.connection.lock().disconnect();
    }
}

#[derive(Debug, Default)]
struct FuseConnections {
    connections: LockDepMutex<Vec<Weak<FuseConnection>>, FuseConnectionsLock>,
    next_identifier: AtomicCounter<u64>,
}

impl FuseConnections {
    fn new_connection(&self, current_task: &CurrentTask) -> Arc<FuseConnection> {
        let connection = Arc::new(FuseConnection {
            id: self.next_identifier.next(),
            creds: current_task.current_fscred(),
            default_permissions: LockGuarded::new(AtomicBool::new(false)),
            attr_version: AtomicU64::new(0),
            state: Default::default(),
        });
        self.connections.lock().push(Arc::downgrade(&connection));
        connection
    }

    fn for_each<F>(&self, mut f: F)
    where
        F: FnMut(Arc<FuseConnection>),
    {
        self.connections.lock().retain(|connection| {
            if let Some(connection) = connection.upgrade() {
                f(connection);
                true
            } else {
                false
            }
        });
    }
}

struct FuseCtlFs;

impl FileSystemOps for FuseCtlFs {
    fn rename(
        &self,
        _fs: &FileSystem,
        _current_task: &CurrentTask,
        _context: &mut RenameContext<'_>,
        _old_name: &FsStr,
        _new_name: &FsStr,
    ) -> Result<(), Errno> {
        error!(ENOTSUP)
    }

    fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
        // Magic number has been extracted from the stat utility.
        const FUSE_CTL_MAGIC: u32 = 0x65735543;
        Ok(default_statfs(FUSE_CTL_MAGIC))
    }

    fn name(&self) -> &'static FsStr {
        "fusectl".into()
    }
}

#[derive(Debug)]
struct FuseCtlConnectionsDirectory;

impl FsNodeOps for FuseCtlConnectionsDirectory {
    fs_node_impl_dir_readonly!();

    fn create_file_ops(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        _flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        let connnections = fuse_connections(current_task.kernel());
        let mut entries = vec![];
        connnections.for_each(|connection| {
            entries.push(VecDirectoryEntry {
                entry_type: DirectoryEntryType::DIR,
                name: connection.id.to_string().into(),
                inode: None,
            });
        });
        Ok(VecDirectory::new_file(entries))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let name = std::str::from_utf8(name).map_err(|_| errno!(ENOENT))?;
        let id = name.parse::<u64>().map_err(|_| errno!(ENOENT))?;
        let connnections = fuse_connections(current_task.kernel());
        let mut connection = None;
        connnections.for_each(|c| {
            if c.id == id {
                connection = Some(c);
            }
        });
        let Some(connection) = connection else {
            return error!(ENOENT);
        };
        let fs = entry.node.fs();
        let dir = SimpleDirectory::new();
        dir.edit(&fs, |dir| {
            dir.node(
                "abort".into(),
                fs.create_node_and_allocate_node_id(
                    AbortFile::new_node(connection.clone()),
                    FsNodeInfo::new(mode!(IFREG, 0o200), connection.creds),
                ),
            );
            dir.node(
                "waiting".into(),
                fs.create_node_and_allocate_node_id(
                    WaitingFile::new_node(connection.clone()),
                    FsNodeInfo::new(mode!(IFREG, 0o400), connection.creds),
                ),
            );
        });

        let info = FsNodeInfo::new(mode!(IFDIR, 0o500), connection.creds);
        Ok(fs.create_node_and_allocate_node_id(dir, info))
    }
}

#[derive(Debug)]
struct AbortFile {
    connection: Arc<FuseConnection>,
}

impl AbortFile {
    fn new_node(connection: Arc<FuseConnection>) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| Ok(Self { connection: connection.clone() }))
    }
}

impl FileOps for AbortFile {
    fileops_impl_nonseekable!();
    fileops_impl_noop_sync!();

    fn read(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        _data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        Ok(0)
    }

    fn write(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        _offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let drained = data.drain();
        if drained > 0 {
            self.connection.lock().disconnect();
        }
        Ok(drained)
    }
}

#[derive(Clone, Debug)]
struct WaitingFile {
    connection: Arc<FuseConnection>,
}

impl WaitingFile {
    fn new_node(connection: Arc<FuseConnection>) -> impl FsNodeOps {
        DynamicFile::new_node(Self { connection })
    }
}

impl DynamicFileSource for WaitingFile {
    fn generate(
        &self,
        _current_task: &CurrentTask,
        sink: &mut DynamicFileBuf,
    ) -> Result<(), Errno> {
        let value = {
            let state = self.connection.state.lock();
            state.operations.len() + state.message_queue.len()
        };
        let value = format!("{value}\n");
        sink.write(value.as_bytes());
        Ok(())
    }
}

#[derive(Debug, Default)]
struct FuseNodeMutableState {
    nlookup: u64,

    /// Validity deadline from the most recent entry reply (e.g. to `FUSE_LOOKUP`) that returned
    /// this node, for the `DirEntry` created for that reply.
    ///
    /// Taken by `create_dir_entry_ops` so that the new `DirEntry` is not revalidated before the
    /// deadline, like Linux does with `fuse_change_entry_timeout()`.
    entry_valid_until: Option<zx::MonotonicInstant>,

    /// Monotonic invalidation stamp updated from `FuseConnection::attr_version` on every
    /// invalidation of this node, used to skip caching stale deadlines.
    attr_version: u64,

    /// Sampled `attr_version` of the last reply copied into `FsNodeInfo`, used to prevent
    /// out-of-order older replies from overwriting fresher cached attributes.
    info_version: u64,
}

#[derive(Debug)]
struct FuseNode {
    connection: Arc<FuseConnection>,

    /// A unique identifier for this node.
    ///
    /// This value might not be the same as the inode number ([`FsNodeInfo::ino`]).
    ///
    /// See <https://libfuse.github.io/doxygen/structfuse__operations.html#ac39a0b7125a0e5001eb5ff42e05faa5d>
    /// for more information.
    nodeid: u64,

    generation: u64,

    /// Immutable POSIX file type (`S_IFMT`) established when this node is created.
    file_type: FileMode,

    attributes_valid_until: AtomicMonotonicInstant,

    /// Set when the FUSE server reports inconsistent or invalid attributes for this node. Once
    /// set, non-lifecycle operations on this node fail with `EIO` (matching Linux's bad-inode
    /// behavior for FUSE).
    is_bad: LockGuarded<AtomicBool, FsNodeInfo>,

    state: LockDepMutex<FuseNodeMutableState, FuseNodeStateLock>,
}

impl FuseNode {
    fn new(
        connection: Arc<FuseConnection>,
        nodeid: u64,
        generation: u64,
        file_type: FileMode,
    ) -> Self {
        Self {
            connection,
            nodeid,
            generation,
            file_type,
            attributes_valid_until: zx::MonotonicInstant::INFINITE_PAST.into(),
            is_bad: LockGuarded::new(AtomicBool::new(false)),
            state: Default::default(),
        }
    }

    /// Marks this inode as bad so subsequent non-lifecycle operations fail with `EIO`.
    fn make_bad(&self, info_write_proof: WriteProofToken<'_, FsNodeInfo>) {
        self.is_bad.write(&info_write_proof).store(true, Ordering::Release);
    }

    fn is_bad(&self) -> bool {
        self.is_bad.load(Ordering::Acquire)
    }

    /// Downcasts this `node` to a [`FuseNode`].
    ///
    /// # Panics
    ///
    /// Panics if the `node` is not a `FuseNode`.
    fn from_node(node: &FsNode) -> &FuseNode {
        node.downcast_ops::<FuseNode>().expect("FUSE should only handle `FuseNode`s")
    }

    fn default_check_access_with_valid_node_attributes(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        permission_flags: security::PermissionFlags,
        reason: CheckAccessReason,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        let info = self.refresh_expired_node_attributes(current_task, info)?;
        node.default_check_access_impl(current_task, permission_flags, reason, info, audit_context)
    }

    fn refresh_expired_node_attributes<'a>(
        &self,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        if self.is_bad() {
            return error!(EIO);
        }

        // Relaxed because the attributes valid until atomic is not used to synchronize
        // anything. Its final access is protected by the info lock anyways.
        const VALID_UNTIL_LOAD_ORDERING: Ordering = Ordering::Relaxed;

        let now = zx::MonotonicInstant::get();
        // Check `attributes_valid_until` lock-free first to avoid taking and dropping a read lock
        // on uncached FUSE mounts where attributes are already expired.
        if self.attributes_valid_until.load(VALID_UNTIL_LOAD_ORDERING) >= now {
            let info = info.read();

            // Re-check `is_bad` and `valid_until` after taking the info lock because the node
            // could have been marked bad or invalidated concurrently.
            if self.is_bad() {
                return error!(EIO);
            }
            if self.attributes_valid_until.load(VALID_UNTIL_LOAD_ORDERING) >= now {
                return Ok(info);
            }
        }

        // Force a refresh of cached attributes.
        self.fetch_and_refresh_info_impl(current_task, info)
    }

    fn fetch_and_refresh_info_impl<'a>(
        &self,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        let (response, attr_version) = self.connection.lock().execute_operation_with_version(
            current_task,
            self,
            FuseOperation::GetAttr,
        )?;
        let uapi::fuse_attr_out { attr_valid, attr_valid_nsec, attr, .. } =
            if let FuseResponse::Attr(attr) = response {
                attr
            } else {
                return error!(EINVAL);
            };
        let mut info = info.write();
        self.update_node_info_from_attr(
            &mut info,
            attr,
            attr_valid_to_duration(attr_valid, attr_valid_nsec),
            attr_version,
        )?;
        Ok(LockDepWriteGuard::downgrade(info))
    }

    /// Computes the EOF offset for `lseek(2)` (`SEEK_END`, or fallback `SEEK_DATA`/`SEEK_HOLE`).
    /// On Linux, `lseek(SEEK_END)` on FUSE still issues `FUSE_GETATTR` when cached attributes have
    /// expired even on a bad inode, failing with `EIO` only when the refreshed attributes are
    /// invalid or have a mismatched `S_IFMT`, and otherwise seeking against the refreshed size
    /// without clearing `is_bad` or mutating cached `FsNodeInfo` on a bad inode.
    fn eof_offset(&self, node: &FsNode, current_task: &CurrentTask) -> Result<off_t, Errno> {
        const VALID_UNTIL_LOAD_ORDERING: Ordering = Ordering::Relaxed;
        let now = zx::MonotonicInstant::get();
        // Check `attributes_valid_until` lock-free first to avoid taking and dropping a read lock
        // on uncached FUSE mounts where attributes are already expired.
        if self.attributes_valid_until.load(VALID_UNTIL_LOAD_ORDERING) >= now {
            let info = node.info();
            if self.attributes_valid_until.load(VALID_UNTIL_LOAD_ORDERING) >= now {
                return Ok(info.size as off_t);
            }
        }
        let (response, attr_version) =
            self.connection.lock().execute_operation_allowing_bad_with_version(
                current_task,
                self,
                FuseOperation::GetAttr,
            )?;
        let FuseResponse::Attr(uapi::fuse_attr_out { attr_valid, attr_valid_nsec, attr, .. }) =
            response
        else {
            return error!(EINVAL);
        };
        if !self.is_valid_attr(&attr) {
            if !self.is_bad() {
                node.update_info(|info| self.make_bad(WriteProofToken::from(&*info)));
            }
            return error!(EIO);
        }
        let attr_valid_duration = attr_valid_to_duration(attr_valid, attr_valid_nsec);
        self.apply_validated_attr_if_not_bad(node, attr, attr_valid_duration, attr_version);
        Ok(attr.size as off_t)
    }

    fn is_attr_stale(&self, sampled_version: u64) -> bool {
        self.state.lock().attr_version > sampled_version
    }

    fn invalidate_attributes(&self) -> u64 {
        self.invalidate_attributes_impl(false)
    }

    fn invalidate_attributes_and_info(&self) -> u64 {
        self.invalidate_attributes_impl(true)
    }

    fn invalidate_attributes_impl(&self, advance_info: bool) -> u64 {
        let mut state = self.state.lock();
        let version = self.stamp_version_locked(&mut state, advance_info);
        self.attributes_valid_until.store(zx::MonotonicInstant::INFINITE_PAST, Ordering::Relaxed);
        version
    }

    fn is_valid_attr(&self, attributes: &uapi::fuse_attr) -> bool {
        validate_fuse_attr(attributes).is_ok()
            && FileMode::from_bits(attributes.mode).fmt() == self.file_type
    }

    /// Validates `attributes` against this inode's expected type, marking the node bad on failure.
    fn validate_attr(
        &self,
        attributes: &uapi::fuse_attr,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        if !self.is_valid_attr(attributes) {
            self.make_bad(info_write_proof);
            return error!(EIO);
        }
        Ok(())
    }

    /// Records a positive lookup/link reference to `entry` on `self`, refreshing
    /// `entry_valid_until` (unless `entry_stale` is true) and, when `apply_attr` is true, applying
    /// `entry.attr` unless bad or stale.
    fn record_entry_lookup(
        &self,
        node: &FsNode,
        entry: &uapi::fuse_entry_out,
        apply_attr: bool,
        attr_version: u64,
        entry_stale: bool,
    ) {
        let entry_valid_until = zx::MonotonicInstant::after(attr_valid_to_duration(
            entry.entry_valid,
            entry.entry_valid_nsec,
        ));
        {
            let mut state = self.state.lock();
            state.nlookup += 1;
            state.entry_valid_until = (!entry_stale).then_some(entry_valid_until);
        }
        if apply_attr {
            let attr_valid_duration =
                attr_valid_to_duration(entry.attr_valid, entry.attr_valid_nsec);
            self.apply_validated_attr_if_not_bad(
                node,
                entry.attr,
                attr_valid_duration,
                attr_version,
            );
        }
    }

    /// Applies already-validated `attributes` to `node` unless this node is (or concurrently
    /// becomes) bad or has been invalidated since `attr_version`.
    fn apply_validated_attr_if_not_bad(
        &self,
        node: &FsNode,
        attributes: uapi::fuse_attr,
        attr_valid_duration: zx::MonotonicDuration,
        attr_version: u64,
    ) {
        if !self.is_bad() {
            node.update_info(|info| {
                // Re-check under the info lock in case another thread marked the node bad
                // concurrently; leave cached `FsNodeInfo` untouched once bad.
                if !self.is_bad() {
                    self.apply_validated_attr(info, attributes, attr_valid_duration, attr_version);
                }
            });
        }
    }

    /// Validates `attributes` against this node's immutable `file_type` before updating `info`.
    /// Marks the node bad and returns `EIO` without modifying `info` on failure; skips stale
    /// `info` overwrites and cache deadlines when a newer reply or invalidation has landed.
    fn update_node_info_from_attr(
        &self,
        info: &mut LockDepWriteGuard<'_, FsNodeInfo>,
        attributes: uapi::fuse_attr,
        attr_valid_duration: zx::MonotonicDuration,
        attr_version: u64,
    ) -> Result<(), Errno> {
        self.validate_attr(&attributes, WriteProofToken::from(&*info))?;
        self.apply_validated_attr(info, attributes, attr_valid_duration, attr_version);
        Ok(())
    }

    /// Copies `attributes` into `info` unless an even newer reply (`info_version > attr_version`)
    /// has already been applied, and, when copied, updates `attributes_valid_until` only if this
    /// node has not been invalidated since `attr_version`.
    fn apply_validated_attr(
        &self,
        info: &mut FsNodeInfo,
        attributes: uapi::fuse_attr,
        attr_valid_duration: zx::MonotonicDuration,
        attr_version: u64,
    ) {
        let mut state = self.state.lock();
        if attr_version >= state.info_version {
            Self::copy_attr_to_info(info, attributes);
            state.info_version = attr_version;
            if state.attr_version <= attr_version {
                self.attributes_valid_until
                    .store(zx::MonotonicInstant::after(attr_valid_duration), Ordering::Relaxed);
            }
        }
    }

    fn stamp_version_locked(&self, state: &mut FuseNodeMutableState, advance_info: bool) -> u64 {
        let version = self.connection.bump_attr_version();
        state.attr_version = state.attr_version.max(version);
        if advance_info {
            state.info_version = state.info_version.max(version);
        }
        version
    }

    /// Advances both `attr_version` and `info_version` from the connection counter so earlier
    /// in-flight fetches cannot overwrite attributes updated by a local `SETATTR`.
    fn advance_version(&self) {
        let mut state = self.state.lock();
        self.stamp_version_locked(&mut state, true);
    }

    fn copy_attr_to_info(info: &mut FsNodeInfo, attributes: uapi::fuse_attr) {
        info.mode = FileMode::from_bits(attributes.mode) & FUSE_MODE_MASK;
        info.size = attributes.size as usize;
        info.blocks = attributes.blocks as usize;
        info.blksize = attributes.blksize as usize;
        info.uid = attributes.uid;
        info.gid = attributes.gid;
        info.link_count = attributes.nlink as usize;
        info.time_status_change = attr_time_to_instant(attributes.ctime, attributes.ctimensec);
        info.time_access = attr_time_to_instant(attributes.atime, attributes.atimensec);
        info.time_modify = attr_time_to_instant(attributes.mtime, attributes.mtimensec);
        info.rdev = DeviceId::from_bits(attributes.rdev as u64);
    }

    /// Validates a newly created `fuse_entry_out` against `expected_file_type` and builds its
    /// `FsNodeHandle`.
    fn fs_node_from_new_entry(
        &self,
        node: &FsNode,
        name: &FsStr,
        entry: &uapi::fuse_entry_out,
        expected_file_type: FileMode,
        attr_version: u64,
    ) -> Result<FsNodeHandle, Errno> {
        validate_new_entry(entry, expected_file_type)?;
        self.fs_node_from_entry(node, name, entry, attr_version)
    }

    /// Build a FsNodeHandle from a FuseResponse that is expected to be a FuseResponse::Entry.
    fn fs_node_from_entry(
        &self,
        node: &FsNode,
        name: &FsStr,
        entry: &uapi::fuse_entry_out,
        attr_version: u64,
    ) -> Result<FsNodeHandle, Errno> {
        self.fs_node_from_entry_with_options(
            node,
            name,
            entry,
            attr_version,
            /* reject_bound_socket = */ false,
        )
    }

    fn fs_node_from_entry_with_options(
        &self,
        node: &FsNode,
        name: &FsStr,
        entry: &uapi::fuse_entry_out,
        attr_version: u64,
        reject_bound_socket: bool,
    ) -> Result<FsNodeHandle, Errno> {
        if entry.nodeid == 0 {
            return error!(ENOENT);
        }
        if entry.nodeid == FUSE_ROOT_ID_U64 {
            return error!(EIO);
        }
        validate_fuse_attr(&entry.attr)?;
        let new_file_type = FileMode::from_bits(entry.attr.mode).fmt();
        let mut created = false;
        let stale_nodes = RefCell::new(Vec::new());
        let node = node.fs().get_and_validate_or_create_node(
            entry.nodeid,
            |existing_node| {
                let fuse_node = FuseNode::from_node(existing_node);
                if fuse_node.generation != entry.generation || fuse_node.file_type != new_file_type
                {
                    let mut stale_nodes = stale_nodes.borrow_mut();
                    if !stale_nodes.iter().any(|n| Arc::ptr_eq(n, existing_node)) {
                        stale_nodes.push(Arc::clone(existing_node));
                    }
                    return false;
                }
                true
            },
            || {
                created = true;
                let fuse_node = FuseNode::new(
                    self.connection.clone(),
                    entry.nodeid,
                    entry.generation,
                    new_file_type,
                );
                let mut info = FsNodeInfo::default();
                let attr_valid_duration =
                    attr_valid_to_duration(entry.attr_valid, entry.attr_valid_nsec);
                fuse_node.apply_validated_attr(
                    &mut info,
                    entry.attr,
                    attr_valid_duration,
                    attr_version,
                );
                Ok(FsNode::new_uncached(
                    entry.attr.ino,
                    fuse_node,
                    &node.fs(),
                    info,
                    FsNodeFlags::empty(),
                ))
            },
        )?;
        for stale in stale_nodes.into_inner() {
            let stale_fuse = FuseNode::from_node(&stale);
            if !stale_fuse.is_bad() {
                stale.update_info(|info| stale_fuse.make_bad(WriteProofToken::from(&*info)));
            }
        }
        if reject_bound_socket && !created && node.bound_socket().is_some() {
            // The daemon already incremented its lookup reference count in the successful reply,
            // so record the lookup count for the eventual `FUSE_FORGET` without updating cached
            // attributes or `entry_valid_until`.
            if !DirEntry::is_reserved_name(name) {
                FuseNode::from_node(&node).state.lock().nlookup += 1;
            }
            return error!(EIO);
        }
        // . and .. do not get their lookup count increased, nor a `DirEntry` of their own.
        if !DirEntry::is_reserved_name(name) {
            FuseNode::from_node(&node).record_entry_lookup(
                &node,
                &entry,
                !created,
                attr_version,
                self.is_attr_stale(attr_version),
            );
        }
        Ok(node)
    }
}

struct FuseFileObject {
    connection: Arc<FuseConnection>,
    /// An optional file handle to redirect all read/write to.
    passthrough_file: WeakFileHandle,
    /// The response to the open calls from the userspace process.
    open_out: uapi::fuse_open_out,
}

impl FuseFileObject {
    /// Returns the `FuseNode` associated with the opened file.
    fn get_fuse_node(file: &FileObject) -> &FuseNode {
        FuseNode::from_node(file.node())
    }
}

impl FileOps for FuseFileObject {
    fn close(self: Box<Self>, file: &FileObjectState, current_task: &CurrentTask) {
        let node = FuseNode::from_node(file.node());
        let is_dir = file.node().is_dir();
        let fs_node = Some(file.node().clone());
        let mut connection = self.connection.lock();
        if let Err(e) = connection.execute_operation(
            current_task,
            node,
            if is_dir {
                FuseOperation::ReleaseDir(self.open_out, fs_node)
            } else {
                FuseOperation::Release(self.open_out, fs_node)
            },
        ) {
            log_error!("Error when releasing fh: {e:?}");
        }
        connection.clear_released_passthrough_fds();
    }

    fn flush(&self, file: &FileObject, current_task: &CurrentTask) {
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return;
        }
        if let Err(e) = self.connection.lock().execute_operation(
            current_task,
            node,
            FuseOperation::Flush(self.open_out),
        ) {
            log_error!("Error when flushing fh: {e:?}");
        }
    }

    fn is_seekable(&self) -> bool {
        true
    }

    fn read(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        mut offset: usize,
        data: &mut dyn OutputBuffer,
    ) -> Result<usize, Errno> {
        if file.node().info().mode.is_dir() {
            return error!(EISDIR);
        }
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        if let Some(file_object) = self.passthrough_file.upgrade() {
            if !file_object.can_read() {
                return error!(EBADF);
            }
            // Delegate directly to `ops().read()` after checking open flags to avoid re-running
            // `security::file_permission` under the caller's credentials on the daemon's backing
            // fd.
            return file_object.ops().read(&file_object, current_task, offset, data);
        }

        // EOF bounds capping to prevent reading past file limits.
        let file_size = file.node().fetch_and_refresh_info(current_task)?.size;
        if offset >= file_size {
            return Ok(0);
        }
        let mut target_size = std::cmp::min(data.available(), file_size - offset);
        if target_size == 0 {
            return Ok(0);
        }

        let max_transfer = self.connection.max_read_size();
        let mut total_read = 0;

        while target_size > 0 {
            let chunk_size = std::cmp::min(target_size, max_transfer);
            let response = self.connection.lock().execute_operation(
                current_task,
                node,
                FuseOperation::Read(uapi::fuse_read_in {
                    fh: self.open_out.fh,
                    offset: offset.try_into().map_err(|_| errno!(EINVAL))?,
                    size: chunk_size.try_into().map_err(|_| errno!(EINVAL))?,
                    read_flags: 0,
                    lock_owner: 0,
                    flags: 0,
                    padding: 0,
                }),
            );

            let response = match response {
                Ok(r) => r,
                Err(e) => {
                    if total_read > 0 {
                        return Ok(total_read);
                    } else {
                        return Err(e);
                    }
                }
            };

            let FuseResponse::Read(read_out) = response else {
                if total_read > 0 {
                    return Ok(total_read);
                } else {
                    return error!(EINVAL);
                }
            };
            let read_out_len = read_out.len();
            if read_out_len == 0 {
                return Ok(total_read); // EOF from daemon
            }
            let to_write = std::cmp::min(read_out_len, chunk_size);
            let write_len = match data.write(&read_out[..to_write]) {
                Ok(len) => len,
                Err(e) => {
                    if total_read > 0 {
                        return Ok(total_read);
                    } else {
                        return Err(e);
                    }
                }
            };
            offset += write_len;
            total_read += write_len;
            target_size = target_size.saturating_sub(write_len);
            if write_len < to_write {
                // The guest buffer is full or we hit a memory fault.
                return Ok(total_read);
            }
            if read_out_len < chunk_size {
                // Short read from daemon indicates EOF or no more data available.
                return Ok(total_read);
            }
        }
        Ok(total_read)
    }

    fn write(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        mut offset: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if file.node().info().mode.is_dir() {
            return error!(EISDIR);
        }
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        if let Some(file_object) = self.passthrough_file.upgrade() {
            if !file_object.can_write() {
                return error!(EBADF);
            }
            // Delegate directly to `ops().write()` after checking open flags to avoid re-running
            // `security::file_permission` under the caller's credentials or re-applying the
            // backing fd's `O_APPEND` / privilege-bit logic.
            let written = file_object.ops().write(&file_object, current_task, offset, data)?;
            if written > 0 {
                node.invalidate_attributes();
            }
            return Ok(written);
        }

        let max_transfer = self.connection.max_write_size();
        let mut total_written = 0;

        while data.available() > 0 {
            let chunk_size = std::cmp::min(data.available(), max_transfer);
            let mut chunk = Vec::with_capacity(chunk_size);
            let bytes_peeked = data.peek(chunk.spare_capacity_mut())?;
            if bytes_peeked == 0 {
                break;
            }
            // SAFETY: `data.peek` guarantees that it has initialized `bytes_peeked` bytes in the
            // buffer. `bytes_peeked` is `<= chunk_size` (which is the capacity of the vector).
            unsafe {
                chunk.set_len(bytes_peeked);
            }

            let response = self.connection.lock().execute_operation(
                current_task,
                node,
                FuseOperation::Write {
                    write_in: uapi::fuse_write_in {
                        fh: self.open_out.fh,
                        offset: offset.try_into().map_err(|_| errno!(EINVAL))?,
                        size: bytes_peeked.try_into().map_err(|_| errno!(EINVAL))?,
                        write_flags: 0,
                        lock_owner: 0,
                        flags: 0,
                        padding: 0,
                    },
                    content: chunk,
                },
            );

            let response = match response {
                Ok(r) => r,
                Err(e) => {
                    if total_written > 0 {
                        break;
                    } else {
                        return Err(e);
                    }
                }
            };

            let FuseResponse::Write(write_out) = response else {
                if total_written > 0 {
                    break;
                } else {
                    return error!(EINVAL);
                }
            };

            let written = std::cmp::min(write_out.size as usize, bytes_peeked);
            offset += written;
            total_written += written;
            data.advance(written)?;
            if written < bytes_peeked {
                break; // Short write from daemon
            }
        }
        if total_written > 0 {
            node.invalidate_attributes();
        }
        Ok(total_written)
    }

    fn seek(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        current_offset: off_t,
        target: SeekTarget,
    ) -> Result<off_t, Errno> {
        // Only delegate SEEK_DATA and SEEK_HOLE to the userspace process.
        if matches!(target, SeekTarget::Data(_) | SeekTarget::Hole(_)) {
            let node = Self::get_fuse_node(file);
            let response = self.connection.lock().execute_operation(
                current_task,
                node,
                FuseOperation::Seek(uapi::fuse_lseek_in {
                    fh: self.open_out.fh,
                    offset: target.offset().try_into().map_err(|_| errno!(EINVAL))?,
                    whence: target.whence(),
                    padding: 0,
                }),
            );
            match response {
                Ok(response) => {
                    let FuseResponse::Seek(seek_out) = response else {
                        return error!(EINVAL);
                    };
                    return seek_out.offset.try_into().map_err(|_| errno!(EINVAL));
                }
                // If errno is ENOSYS, the userspace process doesn't support the seek operation and
                // the default seek must be used.
                Err(errno) if errno == ENOSYS => {}
                Err(errno) => return Err(errno),
            };
        }

        // Resolve `eof_offset` eagerly for `SeekTarget::Data` so `EIO` from an invalid or
        // mismatched `FUSE_GETATTR` reply is propagated instead of being swallowed by
        // `default_seek`'s `unwrap_or(off_t::MAX)`.
        if matches!(target, SeekTarget::Data(_)) {
            let eof = Self::get_fuse_node(file).eof_offset(file.node(), current_task)?;
            return default_seek(current_offset, target, || Ok(eof));
        }

        default_seek(current_offset, target, || {
            Self::get_fuse_node(file).eof_offset(file.node(), current_task)
        })
    }

    fn append_eof_offset(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<off_t, Errno> {
        default_eof_offset(file, current_task)
    }

    fn sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        if let Some(file_object) = self.passthrough_file.upgrade() {
            return file_object.ops().sync(&file_object, current_task);
        }
        let is_dir = file.node().info().mode.is_dir();
        let _response = self.connection.lock().execute_operation(
            current_task,
            node,
            FuseOperation::Fsync { fh: self.open_out.fh, is_dir, datasync: false },
        )?;
        Ok(())
    }

    fn data_sync(&self, file: &FileObject, current_task: &CurrentTask) -> Result<(), Errno> {
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        if let Some(file_object) = self.passthrough_file.upgrade() {
            return file_object.ops().data_sync(&file_object, current_task);
        }
        let is_dir = file.node().info().mode.is_dir();
        let _response = self.connection.lock().execute_operation(
            current_task,
            node,
            FuseOperation::Fsync { fh: self.open_out.fh, is_dir, datasync: true },
        )?;
        Ok(())
    }

    fn backing_file(&self) -> Option<FileHandle> {
        self.passthrough_file.upgrade()
    }

    fn get_memory(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        length: Option<usize>,
        prot: ProtectionFlags,
    ) -> Result<Arc<MemoryObject>, Errno> {
        if !file.node().is_reg() {
            return error!(ENODEV);
        }
        // Intentionally do not reject `is_bad()` here: on Linux, `mmap(2)` on a bad passthrough
        // inode still delegates to the backing file (verified against Linux in
        // `FuseServerTest.PassthroughBadInode`).
        let Some(file_object) = self.passthrough_file.upgrade() else {
            return error!(ENODEV);
        };
        file_object.get_memory(current_task, length, prot)
    }

    fn can_map_executable(&self) -> bool {
        // Capability checks across backing chains are performed iteratively by
        // `FileObject::can_map_executable()` via `backing_files()`.
        self.passthrough_file.strong_count() > 0
    }

    fn supports_shared_mmap_write_upgrade(&self) -> bool {
        // Capability checks across backing chains are performed iteratively by
        // `FileObject::supports_shared_mmap_write_upgrade()` via `backing_files()`.
        self.passthrough_file.strong_count() > 0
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
        file: &FileObject,
        current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        if file.node().is_dir() {
            return Ok(FdEvents::POLLIN | FdEvents::POLLOUT);
        }
        let node = Self::get_fuse_node(file);
        let response = self.connection.lock().execute_operation(
            current_task,
            node,
            FuseOperation::Poll(uapi::fuse_poll_in {
                fh: self.open_out.fh,
                kh: 0,
                flags: 0,
                events: FdEvents::all().bits(),
            }),
        )?;
        let FuseResponse::Poll(poll_out) = response else {
            return error!(EINVAL);
        };
        FdEvents::from_bits(poll_out.revents).ok_or_else(|| errno!(EINVAL))
    }

    fn readdir(
        &self,
        file: &FileObject,
        current_task: &CurrentTask,
        sink: &mut dyn DirentSink,
    ) -> Result<(), Errno> {
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        let mut state = self.connection.lock();
        let configuration = state.get_configuration(current_task)?;
        let use_readdirplus = {
            if configuration.flags.contains(FuseInitFlags::DO_READDIRPLUS) {
                if configuration.flags.contains(FuseInitFlags::READDIRPLUS_AUTO) {
                    sink.offset() == 0
                } else {
                    true
                }
            } else {
                false
            }
        };
        // Request a number of bytes related to the user capacity. If none is given, default to a
        // single page of data.
        let user_capacity = if let Some(base_user_capacity) = sink.user_capacity() {
            if use_readdirplus {
                // Add some amount of capacity for the entries.
                base_user_capacity * 3 / 2
            } else {
                base_user_capacity
            }
        } else {
            *PAGE_SIZE as usize
        };
        let (response, attr_version) = state.execute_operation_with_version(
            current_task,
            node,
            FuseOperation::Readdir {
                read_in: uapi::fuse_read_in {
                    fh: self.open_out.fh,
                    offset: sink.offset().try_into().map_err(|_| errno!(EINVAL))?,
                    size: user_capacity.try_into().map_err(|_| errno!(EINVAL))?,
                    read_flags: 0,
                    lock_owner: 0,
                    flags: 0,
                    padding: 0,
                },
                use_readdirplus,
            },
        )?;
        std::mem::drop(state);
        let FuseResponse::Readdir(dirents) = response else {
            return error!(EINVAL);
        };
        let mut sink_result = Ok(());
        for (dirent, name, entry) in dirents {
            if let Some(entry) = entry {
                // nodeid == 0 means the server doesn't want to send entry info.
                // Skip `.` and `..` so READDIRPLUS replies for reserved names (which may carry
                // `FUSE_ROOT_ID`) are never passed to `fs_node_from_entry`.
                if entry.nodeid != 0 && !DirEntry::is_reserved_name(name.as_ref()) {
                    if let Err(e) =
                        node.fs_node_from_entry(file.node(), name.as_ref(), &entry, attr_version)
                    {
                        log_error!("Unable to prefill entry: {e:?}");
                    }
                }
            }
            if sink_result.is_ok() {
                sink_result = sink.add(
                    dirent.ino,
                    dirent.off.try_into().map_err(|_| errno!(EINVAL))?,
                    DirectoryEntryType::from_bits(
                        dirent.type_.try_into().map_err(|_| errno!(EINVAL))?,
                    ),
                    name.as_ref(),
                );
            }
        }
        sink_result
    }

    fn ioctl(
        &self,
        file: &FileObject,
        _current_task: &CurrentTask,
        _request: u32,
        _arg: SyscallArg,
    ) -> Result<SyscallResult, Errno> {
        if Self::get_fuse_node(file).is_bad() {
            return error!(EIO);
        }
        track_stub!(TODO("https://fxbug.dev/322875259"), "fuse ioctl");
        error!(ENOTTY)
    }

    fn fcntl(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        cmd: u32,
        _arg: u64,
    ) -> Result<SyscallResult, Errno> {
        track_stub!(TODO("https://fxbug.dev/322875764"), "fuse fcntl");
        default_fcntl(cmd)
    }

    fn fallocate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        file: &FileObject,
        current_task: &CurrentTask,
        mode: FallocMode,
        offset: u64,
        length: u64,
    ) -> Result<(), Errno> {
        let node = Self::get_fuse_node(file);
        if node.is_bad() {
            return error!(EIO);
        }
        // FUSE only supports allocating, zeroing, and punching holes. Always send the request to
        // the daemon, even when passthrough is active, so the daemon keeps cached attributes in
        // sync.
        let keep_size = match mode {
            FallocMode::Allocate { keep_size } | FallocMode::Zero { keep_size } => keep_size,
            FallocMode::PunchHole => true,
            FallocMode::Collapse | FallocMode::InsertRange | FallocMode::UnshareRange => {
                return error!(EOPNOTSUPP);
            }
        };
        // Check cached `FUSE_FALLOCATE` support before `RLIMIT_FSIZE` so unsupported calls do not
        // raise `SIGXFSZ`.
        if let Some(result) =
            self.connection.lock().operations_state.get(&uapi::fuse_opcode_FUSE_FALLOCATE).cloned()
        {
            result?;
        }
        // Unlike tmpfs, Linux FUSE exempts `FALLOC_FL_KEEP_SIZE` from `RLIMIT_FSIZE`.
        let new_size = if !keep_size {
            let end = offset.checked_add(length).ok_or_else(|| errno!(EFBIG))?;
            Some(file.node().check_size_limit(current_task, end)?)
        } else {
            None
        };

        file.node().clear_privilege_bits(current_task)?;

        self.connection.lock().execute_operation(
            current_task,
            node,
            FuseOperation::Fallocate(uapi::fuse_fallocate_in {
                fh: self.open_out.fh,
                offset,
                length,
                mode: mode.into_bits(),
                padding: 0,
            }),
        )?;

        // Update `info.size` and invalidate cached attributes under the `FsNodeInfo` lock so
        // concurrent `stat` calls cannot observe the updated size with stale cached attributes.
        file.node().update_info(|info| {
            // Re-check under the info lock in case another thread marked the node bad
            // concurrently; leave cached `FsNodeInfo` untouched once bad.
            if !node.is_bad() {
                if let Some(new_size) = new_size
                    && new_size > info.size
                {
                    info.size = new_size;
                }
                node.invalidate_attributes_and_info();
            }
        });
        Ok(())
    }
}

#[derive(Default)]
struct FuseDirEntryState {
    invalidation_version: u64,
    valid_version: u64,
}

struct FuseDirEntry {
    /// Lockless fast-path read of the entry validity deadline; updates and invalidations are
    /// serialized by `state` so a stale reply never publishes a transient future deadline.
    valid_until: AtomicMonotonicInstant,
    state: LockDepMutex<FuseDirEntryState, FuseDirEntryStateLock>,
}

impl FuseDirEntry {
    fn invalidate(&self, version: u64) {
        let mut state = self.state.lock();
        state.invalidation_version = state.invalidation_version.max(version);
        self.valid_until.store(zx::MonotonicInstant::INFINITE_PAST, Ordering::Relaxed);
    }

    fn store_valid_until(&self, deadline: zx::MonotonicInstant, sampled_version: u64) {
        let mut state = self.state.lock();
        if sampled_version >= state.valid_version && state.invalidation_version <= sampled_version {
            state.valid_version = sampled_version;
            self.valid_until.store(deadline, Ordering::Relaxed);
        }
    }
}

impl DirEntryOps for FuseDirEntry {
    fn revalidate(
        &self,
        current_task: &CurrentTask,
        dir_entry: &DirEntry,
    ) -> Result<RevalidateResult, Errno> {
        // Relaxed load for the lockless fast path; deadline stores and invalidations are
        // serialized under `state`.
        const VALID_UNTIL_ORDERING: Ordering = Ordering::Relaxed;

        let node = FuseNode::from_node(&dir_entry.node);
        if node.nodeid == FUSE_ROOT_ID_U64 {
            // The root node entry is always valid.
            return Ok(RevalidateResult::Valid);
        }
        if node.is_bad() {
            return Ok(RevalidateResult::Evict);
        }

        let now = zx::MonotonicInstant::get();
        if self.valid_until.load(VALID_UNTIL_ORDERING) >= now {
            return Ok(RevalidateResult::Valid);
        }

        // Perform a lookup on this entry's parent FUSE node to revalidate this
        // entry.
        let (parent, name) = {
            let scope = RcuReadScope::new();
            let parent = dir_entry.parent().expect("non-root nodes always has a parent");
            let name = dir_entry.local_name(&scope).to_owned();
            (parent, name)
        };
        let parent = FuseNode::from_node(&parent.node);
        let (
            uapi::fuse_entry_out {
                nodeid,
                generation,
                entry_valid,
                entry_valid_nsec,
                attr,
                attr_valid,
                attr_valid_nsec,
            },
            attr_version,
        ) = match parent.connection.lock().execute_operation_with_version(
            current_task,
            parent,
            FuseOperation::Lookup { name },
        ) {
            Ok((FuseResponse::Entry(entry), attr_version)) => (entry, attr_version),
            Ok(_) => return error!(EINVAL),
            Err(errno) => {
                if errno == ENOENT {
                    // The entry no longer exists.
                    return Ok(RevalidateResult::Evict);
                } else {
                    return Err(errno);
                };
            }
        };

        if nodeid != node.nodeid || generation != node.generation || !node.is_valid_attr(&attr) {
            // A different, invalid, or changed entry exists for this name. Evict this `DirEntry`
            // so the caller restarts the lookup and lets `fs_node_from_entry` validate or replace
            // the cached node.
            return Ok(RevalidateResult::Evict);
        }

        let attr_valid_duration = attr_valid_to_duration(attr_valid, attr_valid_nsec);
        let entry_valid_until =
            zx::MonotonicInstant::after(attr_valid_to_duration(entry_valid, entry_valid_nsec));
        let result = dir_entry.node.update_info(|info| {
            // Re-check under the info lock in case another thread marked the node bad
            // concurrently.
            if node.is_bad() {
                return RevalidateResult::Evict;
            }
            node.apply_validated_attr(info, attr, attr_valid_duration, attr_version);
            RevalidateResult::Valid
        });
        if matches!(result, RevalidateResult::Valid) {
            self.store_valid_until(entry_valid_until, attr_version);
        }

        Ok(result)
    }
}

// `FuseConnection::default_permissions` is not used to synchronize anything.
const DEFAULT_PERMISSIONS_ATOMIC_ORDERING: Ordering = Ordering::Relaxed;

impl FsNodeOps for FuseNode {
    fn check_access(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        permission_flags: security::PermissionFlags,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        reason: CheckAccessReason,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }

        // Perform access checks regardless of the reason when userspace configured
        // the kernel to perform its default access checks on behalf of the FUSE fs.
        if self.connection.default_permissions.load(DEFAULT_PERMISSIONS_ATOMIC_ORDERING) {
            return self.default_check_access_with_valid_node_attributes(
                node,
                current_task,
                permission_flags,
                reason,
                info,
                audit_context,
            );
        }

        match reason {
            CheckAccessReason::Access | CheckAccessReason::Chdir | CheckAccessReason::Chroot => {
                // Per `libfuse`'s low-level handler for `FUSE_ACCESS` requests, the kernel
                // is only expected to send `FUSE_ACCESS` requests for the `access` and `chdir`
                // family of syscalls when the `default_permissions` flag isn't set on the FUSE
                // fs. Seems like `chroot` also triggers a `FUSE_ACCESS` request on Linux.
                let response = self.connection.lock().execute_operation(
                    current_task,
                    self,
                    FuseOperation::Access {
                        mask: (permission_flags.as_access() & Access::ACCESS_MASK).bits() as u32,
                    },
                )?;

                let FuseResponse::Access(result) = response else {
                    return error!(EINVAL);
                };
                result?;
            }
            CheckAccessReason::Exec => {
                return self.default_check_access_with_valid_node_attributes(
                    node,
                    current_task,
                    permission_flags,
                    reason,
                    info,
                    audit_context,
                );
            }
            CheckAccessReason::ChangeTimestamps { now } => {
                // Without `default_permissions`, discretionary ownership/write checks for
                // timestamp updates are delegated to the FUSE daemon, while SELinux `setattr` (for
                // `!now`) or `write` (for `now`) is enforced by `FsNode::update_attributes`. For
                // current-time updates (`now`), still check ownership and audited `CAP_FOWNER`
                // after refreshing expired node attributes to match Linux's capability audit
                // behavior.
                if now {
                    let node_uid = self.refresh_expired_node_attributes(current_task, info)?.uid;
                    if current_task.current_creds().fsuid != node_uid {
                        let _ = security::check_task_capable(current_task, CAP_FOWNER);
                    }
                }
                return Ok(());
            }
            CheckAccessReason::InternalPermissionChecks => {
                // Per FUSE's mount options, the kernel does not perform discretionary file access
                // checks unless the `default_permissions` mount option is set, but mandatory
                // access control checks still apply as in Linux's `inode_permission`.
                //
                // See https://www.kernel.org/doc/html/v5.6/filesystems/fuse.html#mount-options.
            }
        }

        security::fs_node_permission(current_task, node, permission_flags, audit_context)
    }

    fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
        let valid_until = self
            .state
            .lock()
            .entry_valid_until
            .take()
            .unwrap_or(zx::MonotonicInstant::INFINITE_PAST);
        Box::new(FuseDirEntry { valid_until: valid_until.into(), state: Default::default() })
    }

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        let mode = node.info().mode;
        if mode.is_fifo() {
            return Pipe::open(current_task, node.fifo(current_task), flags);
        }
        // The node already exists. The creation has been handled before calling this method.
        let flags = flags & !(OpenFlags::CREAT | OpenFlags::EXCL);
        let response = self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::Open { flags, mode },
        )?;
        let FuseResponse::Open(open_out) = response else {
            return error!(EINVAL);
        };
        // SAFETY: The data has been read with zerocopy which ensures every bits have been
        // initialized.
        let passthrough_fh = unsafe { open_out.__bindgen_anon_1.passthrough_fh };
        let passthrough_file = if passthrough_fh != 0 {
            let mut connection = self.connection.lock();
            let removed = connection.registered_passthrough.remove(&passthrough_fh);
            // Only attach passthrough backing files to regular FUSE nodes; ignore `passthrough_fh`
            // on directories or special files while still removing the registration entry.
            if mode.is_reg() { removed.unwrap_or_default() } else { Weak::new() }
        } else {
            Weak::new()
        };
        Ok(Box::new(FuseFileObject {
            connection: self.connection.clone(),
            passthrough_file,
            open_out,
        }))
    }

    fn lookup(
        &self,
        entry: &DirEntry,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let (response, attr_version) = self.connection.lock().execute_operation_with_version(
            current_task,
            self,
            FuseOperation::Lookup { name: name.to_owned() },
        )?;
        self.fs_node_from_entry(
            &entry.node,
            name,
            response.entry().ok_or_else(|| errno!(EINVAL))?,
            attr_version,
        )
    }

    fn mknod(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let get_entry = || {
            let umask = current_task.fs().umask().bits();
            let mut connection = self.connection.lock();

            if mode.is_reg() && dev == DeviceId::NONE && !connection.no_create {
                match connection.execute_operation_with_version(
                    current_task,
                    self,
                    FuseOperation::Create(
                        uapi::fuse_create_in {
                            flags: OpenFlags::CREAT.bits(),
                            mode: mode.bits(),
                            umask,
                            open_flags: 0,
                        },
                        name.to_owned(),
                    ),
                ) {
                    Ok((response, attr_version)) => {
                        let FuseResponse::Create(response) = response else {
                            return error!(EINVAL);
                        };
                        // SAFETY: The data has been read with zerocopy which ensures every bit has
                        // been initialized.
                        let passthrough_fh =
                            unsafe { response.open.__bindgen_anon_1.passthrough_fh };
                        if passthrough_fh != 0 {
                            // `mknod` immediately releases the handle returned by `FUSE_CREATE`
                            // without constructing a `FuseFileObject`, so drain any registered
                            // passthrough entry before validating or releasing.
                            connection.registered_passthrough.remove(&passthrough_fh);
                        }
                        validate_new_entry(&response.entry, FileMode::IFREG)?;

                        let fuse_node = FuseNode::new(
                            self.connection.clone(),
                            response.entry.nodeid,
                            response.entry.generation,
                            FileMode::IFREG,
                        );

                        // It is unfortunate that we have to immediately release the file (only for
                        // it to typically be reopened a short time later), but it will be a little
                        // tricky to fix this properly, and there are Fuse implementations that rely
                        // on us using create rather than mknod to create regular files.  We will
                        // have to tackle this if it shows up as a performance issue.
                        if let Err(e) = connection.execute_operation(
                            current_task,
                            &fuse_node,
                            FuseOperation::Release(response.open, None),
                        ) {
                            log_error!("Error when releasing fh: {e:?}");
                        }

                        return Ok((response.entry, attr_version));
                    }
                    Err(e) if e == ENOSYS => {
                        connection.no_create = true;
                        // Fall through to use mknod below.
                    }
                    Err(e) => return Err(e),
                }
            }

            let (response, attr_version) = connection.execute_operation_with_version(
                current_task,
                self,
                FuseOperation::Mknod {
                    mknod_in: uapi::fuse_mknod_in {
                        mode: mode.bits(),
                        rdev: dev.bits() as u32,
                        umask,
                        padding: 0,
                    },
                    name: name.to_owned(),
                },
            )?;
            let entry = response.entry().copied().ok_or_else(|| errno!(EINVAL))?;
            validate_new_entry(&entry, mode.fmt())?;
            Ok((entry, attr_version))
        };

        let (entry, attr_version) = get_entry()?;
        // Reject reusing a cached node that already has a bound socket on every socket `FUSE_MKNOD`
        // (both `bind(2)` and plain `mknod(2)`) so the reply cannot overwrite cached attributes or
        // entry validity of the bound socket. `fs_node_from_entry_with_options` only rejects
        // `!created && node.bound_socket().is_some()` when `reject_bound_socket` is true, so
        // unbound cached socket nodes (`node.bound_socket().is_none()`, e.g., from a concurrent
        // `FUSE_READDIRPLUS` or `FUSE_LOOKUP`) and non-socket file types (e.g., case-insensitive
        // FUSE servers) remain allowed here as well as in `lookup`/`readdirplus` via
        // `fs_node_from_entry`.
        self.fs_node_from_entry_with_options(
            node,
            name,
            &entry,
            attr_version,
            /* reject_bound_socket = */ mode.is_sock(),
        )
    }

    fn mkdir(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let (response, attr_version) = self.connection.lock().execute_operation_with_version(
            current_task,
            self,
            FuseOperation::Mkdir {
                mkdir_in: uapi::fuse_mkdir_in {
                    mode: mode.bits(),
                    umask: current_task.fs().umask().bits(),
                },
                name: name.to_owned(),
            },
        )?;
        let entry = response.entry().ok_or_else(|| errno!(EINVAL))?;
        self.fs_node_from_new_entry(node, name, entry, FileMode::IFDIR, attr_version)
    }

    fn create_symlink(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        target: &FsStr,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        let (response, attr_version) = self.connection.lock().execute_operation_with_version(
            current_task,
            self,
            FuseOperation::Symlink { target: target.to_owned(), name: name.to_owned() },
        )?;
        let entry = response.entry().ok_or_else(|| errno!(EINVAL))?;
        self.fs_node_from_new_entry(node, name, entry, FileMode::IFLNK, attr_version)
    }

    fn readlink(&self, _node: &FsNode, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        let response = self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::Readlink,
        )?;
        let FuseResponse::Read(read_out) = response else {
            return error!(EINVAL);
        };
        Ok(SymlinkTarget::Path(read_out.into()))
    }

    fn link(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        let child_node = FuseNode::from_node(child);
        let (response, attr_version) = self.connection.lock().execute_operation_with_version(
            current_task,
            self,
            FuseOperation::Link {
                link_in: uapi::fuse_link_in { oldnodeid: child_node.nodeid },
                name: name.to_owned(),
            },
        )?;
        let entry = response.entry().ok_or_else(|| errno!(EINVAL))?;
        validate_new_entry(entry, child_node.file_type)?;
        if entry.nodeid != child_node.nodeid || entry.generation != child_node.generation {
            return error!(EINVAL);
        }
        child_node.record_entry_lookup(
            child,
            entry,
            /* apply_attr = */ false,
            attr_version,
            self.is_attr_stale(attr_version),
        );
        if !child_node.is_bad() {
            let attr_valid_duration =
                attr_valid_to_duration(entry.attr_valid, entry.attr_valid_nsec);
            child.update_info(|info| {
                if !child_node.is_bad() {
                    let mut state = child_node.state.lock();
                    let cache_deadline = state.attr_version <= attr_version;
                    if attr_version >= state.info_version {
                        Self::copy_attr_to_info(info, entry.attr);
                        child_node.stamp_version_locked(&mut state, true);
                        if cache_deadline {
                            child_node.attributes_valid_until.store(
                                zx::MonotonicInstant::after(attr_valid_duration),
                                Ordering::Relaxed,
                            );
                        }
                    } else {
                        // A newer reply landed while `FUSE_LINK` was in flight; advance the
                        // stamps and expire the cached deadline so the next stat refreshes the
                        // post-link attributes instead of serving stale `nlink`/`ctime`.
                        child_node.stamp_version_locked(&mut state, true);
                        child_node
                            .attributes_valid_until
                            .store(zx::MonotonicInstant::INFINITE_PAST, Ordering::Relaxed);
                    }
                }
            });
        }
        Ok(())
    }

    fn unlink(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        let is_dir = child.is_dir();
        self.connection
            .lock()
            .execute_operation(
                current_task,
                self,
                if is_dir {
                    FuseOperation::Rmdir { name: name.to_owned() }
                } else {
                    FuseOperation::Unlink { name: name.to_owned() }
                },
            )
            .map(|_| ())
    }

    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        node: &FsNode,
        current_task: &CurrentTask,
        file: Option<&FileObject>,
        length: u64,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        // Truncate updates file attributes; attach the open file handle when available.
        let mut attributes =
            uapi::fuse_setattr_in { size: length, valid: uapi::FATTR_SIZE, ..Default::default() };
        if let Some(fuse_file) = file.and_then(|file| file.downcast_file::<FuseFileObject>()) {
            attributes.valid |= uapi::FATTR_FH;
            attributes.fh = fuse_file.open_out.fh;
        }

        node.update_info(|info| {
            let (response, attr_version) = self.connection.lock().execute_operation_with_version(
                current_task,
                self,
                FuseOperation::SetAttr(attributes),
            )?;
            let uapi::fuse_attr_out { attr_valid, attr_valid_nsec, attr, .. } =
                if let FuseResponse::Attr(attr) = response {
                    attr
                } else {
                    return error!(EINVAL);
                };
            self.validate_attr(&attr, WriteProofToken::from(&*info))?;
            let mut state = self.state.lock();
            let cache_deadline = state.attr_version <= attr_version;
            Self::copy_attr_to_info(info, attr);
            self.stamp_version_locked(&mut state, true);
            if cache_deadline {
                self.attributes_valid_until.store(
                    zx::MonotonicInstant::after(attr_valid_to_duration(
                        attr_valid,
                        attr_valid_nsec,
                    )),
                    Ordering::Relaxed,
                );
            }
            Ok(())
        })
    }

    fn fetch_and_refresh_info<'a>(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        if flags.contains(StatxFlags::AT_STATX_DONT_SYNC) {
            let info = info.read();
            if self.is_bad() {
                return error!(EIO);
            }
            return Ok(info);
        }
        // NOTE: Do not be tempted to always refresh information here; sadly, there are CTS tests
        // that rely on this only updating attributes if they have expired, and this matches what
        // Linux appears to do.
        self.refresh_expired_node_attributes(current_task, info)
    }

    fn update_attributes(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
        has: FsNodeAttrFlags,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        let mut valid = 0u32;
        // Nb: There is no mechanism for 'FATTR_*TIME_NOW'.
        // `FsNodeAttrFlags::TIME_CHANGE` is intentionally not mapped to `FATTR_CTIME`:
        // `FATTR_CTIME` is only sent when `FUSE_WRITEBACK_CACHE` is negotiated; otherwise the
        // FUSE server updates `ctime` itself on `FUSE_SETATTR` (including `valid == 0` for
        // `chown(-1, -1)`).
        if has.contains(FsNodeAttrFlags::TIME_MODIFY) {
            valid |= uapi::FATTR_MTIME;
        }
        if has.contains(FsNodeAttrFlags::TIME_ACCESS) {
            valid |= uapi::FATTR_ATIME;
        }
        if has.contains(FsNodeAttrFlags::MODE) {
            valid |= uapi::FATTR_MODE;
        }
        if has.contains(FsNodeAttrFlags::UID) {
            valid |= uapi::FATTR_UID;
        }
        if has.contains(FsNodeAttrFlags::GID) {
            valid |= uapi::FATTR_GID;
        }

        let atime = timespec_from_time(info.time_access);
        let mtime = timespec_from_time(info.time_modify);
        let ctime = timespec_from_time(info.time_status_change);
        let attributes = uapi::fuse_setattr_in {
            valid,
            atime: atime.tv_sec as u64,
            mtime: mtime.tv_sec as u64,
            ctime: ctime.tv_sec as u64,
            atimensec: atime.tv_nsec as u32,
            mtimensec: mtime.tv_nsec as u32,
            ctimensec: ctime.tv_nsec as u32,
            mode: info.mode.bits(),
            uid: info.uid,
            gid: info.gid,
            ..Default::default()
        };

        let response = self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::SetAttr(attributes),
        )?;
        let FuseResponse::Attr(attr_out) = response else {
            return error!(EINVAL);
        };
        self.validate_attr(&attr_out.attr, info_write_proof)?;
        self.advance_version();
        Ok(())
    }

    fn validate_update_attributes(&self) -> Result<(), Errno> {
        if self.is_bad() { error!(EIO) } else { Ok(()) }
    }

    fn get_xattr(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        let response = self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::GetXAttr {
                getxattr_in: uapi::fuse_getxattr_in {
                    size: max_size.try_into().map_err(|_| errno!(EINVAL))?,
                    padding: 0,
                },
                name: name.to_owned(),
            },
        )?;
        if let FuseResponse::GetXAttr(result) = response { Ok(result) } else { error!(EINVAL) }
    }

    fn set_xattr(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
        value: &[u8],
        op: XattrOp,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        let mut state = self.connection.lock();
        let configuration = state.get_configuration(current_task)?;
        state.execute_operation(
            current_task,
            self,
            FuseOperation::SetXAttr {
                setxattr_in: uapi::fuse_setxattr_in {
                    size: value.len().try_into().map_err(|_| errno!(EINVAL))?,
                    flags: op.into_flags(),
                    setxattr_flags: 0,
                    padding: 0,
                },
                is_ext: configuration.flags.contains(FuseInitFlags::SETXATTR_EXT),
                name: name.to_owned(),
                value: value.into(),
            },
        )?;
        Ok(())
    }

    fn remove_xattr(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<(), Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::RemoveXAttr { name: name.to_owned() },
        )?;
        Ok(())
    }

    fn list_xattrs(
        &self,
        _node: &FsNode,
        current_task: &CurrentTask,
        max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        if self.is_bad() {
            return error!(EIO);
        }
        let response = self.connection.lock().execute_operation(
            current_task,
            self,
            FuseOperation::ListXAttr(uapi::fuse_getxattr_in {
                size: max_size.try_into().map_err(|_| errno!(EINVAL))?,
                padding: 0,
            }),
        )?;
        if let FuseResponse::GetXAttr(result) = response {
            Ok(result.map(|s| {
                let mut result = s.split(|c| *c == 0).map(FsString::from).collect::<Vec<_>>();
                // The returned string ends with a '\0', so the split ends with an empty value that
                // needs to be removed.
                result.pop();
                result
            }))
        } else {
            error!(EINVAL)
        }
    }

    fn forget(
        self: Box<Self>,
        current_task: &CurrentTask,
        _fs: Option<&FileSystem>,
        _info: FsNodeInfo,
    ) -> Result<(), Errno> {
        let nlookup = self.state.lock().nlookup;
        let mut state = self.connection.lock();
        if !state.is_connected() {
            return Ok(());
        }
        if nlookup > 0 {
            state.execute_operation(
                current_task,
                self.as_ref(),
                FuseOperation::Forget(uapi::fuse_forget_in { nlookup }),
            )?;
        };
        Ok(())
    }

    fn node_key(&self, _node: &FsNode) -> ino_t {
        self.nodeid
    }
}

/// The state of the connection to the /dev/fuse file descriptor.
#[derive(Debug, Default)]
enum FuseConnectionState {
    #[default]
    /// The /dev/fuse device has been opened, but the filesystem has not been mounted yet.
    Waiting,
    /// The file system is mounted, holding a weak reference for daemon-to-kernel cache
    /// invalidation notifications.
    Connected(Weak<FileSystem>),
    /// The file system has been unmounted.
    Disconnected,
}

#[derive(Debug)]
struct FuseConnection {
    /// Connection identifier for fusectl.
    id: u64,

    /// Credentials of the task that opened the connection.
    creds: FsCred,

    /// Whether the kernel performs default access checks on behalf of the FUSE fs.
    default_permissions: LockGuarded<AtomicBool, FuseMutableState>,

    /// Monotonic counter incremented on every attribute invalidation to stamp `FuseNode`s and
    /// `FuseDirEntry`s.
    attr_version: AtomicU64,

    /// Mutable state of the connection.
    state: LockDepMutex<FuseMutableState, FuseConnectionStateLock>,
}

struct FuseMutableStateGuard<'a>(Guard<'a, FuseConnection, LockDepGuard<'a, FuseMutableState>>);

impl<'a> Deref for FuseMutableStateGuard<'a> {
    type Target = Guard<'a, FuseConnection, LockDepGuard<'a, FuseMutableState>>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<'a> DerefMut for FuseMutableStateGuard<'a> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl WriteProof<FuseMutableState> for FuseMutableStateGuard<'_> {
    #[inline(always)]
    #[track_caller]
    fn assert_owns(&self, field_ptr: *const ()) {
        self.0.assert_owns(field_ptr);
    }
}

impl FuseConnection {
    fn attr_version(&self) -> u64 {
        self.attr_version.load(Ordering::SeqCst)
    }

    fn bump_attr_version(&self) -> u64 {
        self.attr_version.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn lock<'a>(&'a self) -> FuseMutableStateGuard<'a> {
        FuseMutableStateGuard(Guard::<'a, FuseConnection, LockDepGuard<'a, FuseMutableState>>::new(
            self,
            self.state.lock(),
        ))
    }

    fn max_read_size(&self) -> usize {
        self.lock()
            .configuration
            .map(|c| c.max_read_size())
            .unwrap_or((FUSE_DEFAULT_MAX_PAGES as usize) * (*PAGE_SIZE as usize))
    }

    fn max_write_size(&self) -> usize {
        self.lock()
            .configuration
            .map(|c| c.max_write_size())
            .unwrap_or(*FUSE_DEFAULT_MAX_WRITE as usize)
    }

    fn write(
        &self,
        current_task: &CurrentTask,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        let fs = {
            let state = self.lock();
            match &state.state {
                FuseConnectionState::Waiting => return error!(EPERM),
                FuseConnectionState::Disconnected => return error!(ENODEV),
                FuseConnectionState::Connected(fs) => fs.clone(),
            }
        };
        // Drop `FuseConnectionStateLock` before copying from userspace (which may fault) or taking
        // VFS locks (lookups acquire `FuseDirEntryChildrenLevel` before
        // `FuseConnectionStateLock`).
        let header: uapi::fuse_out_header = data.read_to_object()?;
        let payload_size = (header.len as usize)
            .checked_sub(std::mem::size_of::<uapi::fuse_out_header>())
            .ok_or_else(|| errno!(EINVAL))?;
        if payload_size > data.available() {
            return error!(EINVAL);
        }
        if header.unique == 0 {
            handle_fuse_notification(current_task, fs, header.error, payload_size, data)?;
            return Ok(data.bytes_read());
        }
        let mut state = self.lock();
        match &state.state {
            FuseConnectionState::Waiting => return error!(EPERM),
            FuseConnectionState::Disconnected => return error!(ENODEV),
            FuseConnectionState::Connected(_) => {}
        }
        state.write_reply(header, payload_size, data)
    }
}

#[derive(Clone, Copy, Debug)]
struct FuseConfiguration {
    flags: FuseInitFlags,
    max_write: u32,
    max_pages: u16,
}

impl FuseConfiguration {
    // TODO: Support `max_read` mount option parsing if needed. For now, fall back
    // to page-based limitation (max_pages * PAGE_SIZE).
    fn max_read_size(&self) -> usize {
        (self.max_pages as usize) * (*PAGE_SIZE as usize)
    }

    fn max_write_size(&self) -> usize {
        let limit_by_write = self.max_write as usize;
        let limit_by_pages = (self.max_pages as usize) * (*PAGE_SIZE as usize);
        std::cmp::min(limit_by_write, limit_by_pages)
    }
}

impl TryFrom<uapi::fuse_init_out> for FuseConfiguration {
    type Error = Errno;
    fn try_from(init_out: uapi::fuse_init_out) -> Result<Self, Errno> {
        let flags = FuseInitFlags::try_from(init_out)?;
        let max_write =
            if init_out.max_write == 0 { *FUSE_DEFAULT_MAX_WRITE } else { init_out.max_write };
        let max_pages =
            if init_out.max_pages == 0 { FUSE_DEFAULT_MAX_PAGES } else { init_out.max_pages };
        Ok(Self { flags, max_write, max_pages })
    }
}

/// A per connection state for operations that can be shortcircuited.
///
/// For a number of Fuse operation, Fuse protocol specifies that if they fail in a specific way,
/// they should not be sent to the server again and must be handled in a predefined way. This
/// map keep track of these operations for a given connection. If this map contains a result for a
/// given opcode, any further attempt to send this opcode to userspace will be answered with the
/// content of the map.
type OperationsState = HashMap<uapi::fuse_opcode, Result<FuseResponse, Errno>>;

#[derive(Debug, Default)]
struct FuseMutableState {
    /// The state of the mount.
    state: FuseConnectionState,

    /// Last unique id used to identify messages between the kernel and user space.
    last_unique_id: u64,

    /// The configuration, negotiated with the client.
    configuration: Option<FuseConfiguration>,

    /// In progress operations.
    operations: HashMap<u64, RunningOperation>,

    /// Enqueued messages. These messages have not yet been sent to userspace. There should be
    /// multiple queues, but for now, push every messages to the same queue.
    /// New messages are added at the end of the queues. Read consume from the front of the queue.
    message_queue: VecDeque<FuseKernelMessage>,

    /// Queue to notify of new messages.
    waiters: WaitQueue,

    /// The state of the different operations, to allow short-circuiting the userspace process.
    operations_state: OperationsState,

    /// If true, then the create operation is not supported in which case mknod will be used.
    no_create: bool,

    /// Last used id for registered fd for passthrough.
    last_passthrough_id: u32,

    /// All currently registered fd for passthrough, associated with their id. The elements are
    /// cleared when used and regularly to check for closed files.
    registered_passthrough: HashMap<u32, WeakFileHandle>,
}

impl<'a> FuseMutableStateGuard<'a> {
    fn wait_for_configuration<T>(
        &mut self,
        current_task: &CurrentTask,
        f: impl Fn(&FuseConfiguration) -> T,
    ) -> Result<T, Errno> {
        if let Some(configuration) = self.configuration.as_ref() {
            return Ok(f(configuration));
        }
        loop {
            if !self.is_connected() {
                return error!(ECONNABORTED);
            }
            let waiter = Waiter::new();
            self.waiters.wait_async_value(&waiter, CONFIGURATION_AVAILABLE_EVENT);
            if let Some(configuration) = self.configuration.as_ref() {
                return Ok(f(configuration));
            }
            Guard::<'a, FuseConnection, LockDepGuard<'a, FuseMutableState>>::unlocked(
                self,
                || waiter.wait(current_task),
            )?;
        }
    }

    fn get_configuration(
        &mut self,
        current_task: &CurrentTask,
    ) -> Result<FuseConfiguration, Errno> {
        self.wait_for_configuration(current_task, Clone::clone)
    }

    fn wait_for_configuration_ready(&mut self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.wait_for_configuration(current_task, |_| ())
    }

    /// Execute the given operation on the `node`. If the operation is not asynchronous, this
    /// method will wait on the userspace process for a response. If the operation is interrupted,
    /// an interrupt will be sent to the userspace process and the operation will then block until
    /// the initial operation has a response. This block can only be interrupted by the filesystem
    /// being unmounted.
    fn execute_operation(
        &mut self,
        current_task: &CurrentTask,
        node: &FuseNode,
        operation: FuseOperation,
    ) -> Result<FuseResponse, Errno> {
        self.execute_operation_with_version(current_task, node, operation)
            .map(|(response, _)| response)
    }

    fn execute_operation_with_version(
        &mut self,
        current_task: &CurrentTask,
        node: &FuseNode,
        operation: FuseOperation,
    ) -> Result<(FuseResponse, u64), Errno> {
        // On Linux, `poll(2)`/`epoll(7)`, `lseek(2)` (`SEEK_DATA`/`SEEK_HOLE`), and
        // `statfs(2)`/`fstatfs(2)` still forward their FUSE requests on bad inodes instead of
        // failing immediately with `EIO`.
        if node.is_bad()
            && !matches!(
                operation,
                FuseOperation::Init
                    | FuseOperation::Forget(_)
                    | FuseOperation::Release(..)
                    | FuseOperation::ReleaseDir(..)
                    | FuseOperation::Poll(_)
                    | FuseOperation::Seek(_)
                    | FuseOperation::Statfs
                    | FuseOperation::Interrupt { .. }
            )
        {
            return error!(EIO);
        }

        self.execute_operation_allowing_bad_with_version(current_task, node, operation)
    }

    fn execute_operation_allowing_bad_with_version(
        &mut self,
        current_task: &CurrentTask,
        node: &FuseNode,
        operation: FuseOperation,
    ) -> Result<(FuseResponse, u64), Errno> {
        // Block until we have a valid configuration to make sure that the FUSE
        // implementation has initialized, indicated by its response to the
        // `FUSE_INIT` request. Obviously, we skip this check for the `FUSE_INIT`
        // request itself.
        if !matches!(operation, FuseOperation::Init) {
            self.wait_for_configuration_ready(current_task)?;
        }

        let attr_version = node.connection.attr_version();
        if let Some(result) = self.operations_state.get(&operation.opcode()) {
            return result.clone().map(|response| (response, attr_version));
        }
        if !operation.has_response() || operation.is_async() {
            self.queue_operation(current_task, node.nodeid, operation, /* waiter = */ None)?;
            return Ok((FuseResponse::None, attr_version));
        }
        let waiter = Waiter::with_options(WaiterOptions::UNSAFE_CALLSTACK);
        let unique_id =
            self.queue_operation(current_task, node.nodeid, operation, Some(&waiter))?;
        let mut first_loop = true;
        loop {
            if !self.is_connected() {
                return error!(ECONNABORTED);
            }
            if let Some(response) = self.get_response(unique_id) {
                return response.map(|response| (response, attr_version));
            }
            match Guard::<'a, FuseConnection, LockDepGuard<'a, FuseMutableState>>::unlocked(
                self,
                || waiter.wait(current_task),
            ) {
                Ok(()) => {}
                Err(e) if e == EINTR => {
                    // If interrupted by another process, send an interrupt command to the server
                    // the first time, then wait unconditionally.
                    if first_loop {
                        self.interrupt(current_task, node.nodeid, unique_id)?;
                        first_loop = false;
                    }
                }
                Err(e) => {
                    log_error!("Unexpected error: {e:?}");
                    return Err(e);
                }
            }
        }
    }

    fn connect(&mut self, fs: Weak<FileSystem>, default_permissions: bool) {
        debug_assert!(matches!(self.state, FuseConnectionState::Waiting));
        self.state = FuseConnectionState::Connected(fs);
        self.base
            .default_permissions
            .write(self)
            .store(default_permissions, DEFAULT_PERMISSIONS_ATOMIC_ORDERING);
    }

    fn write_reply(
        &mut self,
        header: uapi::fuse_out_header,
        payload_size: usize,
        data: &mut dyn InputBuffer,
    ) -> Result<usize, Errno> {
        if header.error <= -1000 || header.error > 0 {
            return error!(EINVAL);
        }
        let state: &mut FuseMutableState = &mut *self;
        let mut running_operation = match state.operations.entry(header.unique) {
            Entry::Occupied(e) => e,
            Entry::Vacant(_) => return error!(EINVAL),
        };
        let operation = &running_operation.get().operation;
        let is_async = operation.is_async();
        if header.error < 0 {
            if payload_size != 0 {
                return error!(EINVAL);
            }
            log_trace!("Fuse: {operation:?} -> {header:?}");
            let code = header
                .error
                .checked_neg()
                .and_then(|e| i16::try_from(e).ok())
                .unwrap_or_else(|| EINVAL.error_code() as i16);
            let errno = errno_from_code!(code);
            let response = operation.handle_error(&mut state.operations_state, errno);
            if is_async {
                let operation = running_operation.remove();
                if let Ok(response) = response {
                    self.handle_async(operation, response)?;
                }
            } else {
                running_operation.get_mut().response = Some(response);
            }
        } else {
            let buffer = data.read_to_vec_limited(payload_size)?;
            if buffer.len() != payload_size {
                return error!(EINVAL);
            }
            let response = operation.parse_response(buffer)?;
            log_trace!("Fuse: {operation:?} -> {response:?}");
            if is_async {
                let operation = running_operation.remove();
                self.handle_async(operation, response)?;
            } else {
                running_operation.get_mut().response = Some(Ok(response));
            }
        }
        if !is_async {
            self.waiters.notify_value(header.unique);
        }
        Ok(data.bytes_read())
    }

    fn handle_async(
        &mut self,
        operation: RunningOperation,
        response: FuseResponse,
    ) -> Result<(), Errno> {
        match (operation.operation, response) {
            (RunningOperationKind::Init, FuseResponse::Init(init_out)) => {
                let configuration = FuseConfiguration::try_from(init_out)?;
                if configuration.flags.contains(FuseInitFlags::POSIX_ACL) {
                    // Per libfuse's documentation on `FUSE_CAP_POSIX_ACL`,
                    // the POSIX_ACL flag implicitly enables the
                    // `default_permissions` mount option.
                    self.base
                        .default_permissions
                        .write(self)
                        .store(true, DEFAULT_PERMISSIONS_ATOMIC_ORDERING);
                }
                self.set_configuration(configuration);
                Ok(())
            }
            (RunningOperationKind::Release { .. }, FuseResponse::None) => {
                self.clear_released_passthrough_fds();
                Ok(())
            }
            operation => {
                panic!("Incompatible operation={operation:?}");
            }
        }
    }
}

impl FuseMutableState {
    fn wait_async(
        &self,
        waiter: &Waiter,
        events: FdEvents,
        handler: EventHandler,
    ) -> Option<WaitCanceler> {
        Some(self.waiters.wait_async_fd_events(waiter, events, handler))
    }

    fn is_connected(&self) -> bool {
        matches!(self.state, FuseConnectionState::Connected(_))
    }

    fn set_configuration(&mut self, configuration: FuseConfiguration) {
        debug_assert!(self.configuration.is_none());
        log_trace!("Fuse configuration: {configuration:?}");
        self.configuration = Some(configuration);
        self.waiters.notify_value(CONFIGURATION_AVAILABLE_EVENT);
    }

    /// Disconnect the mount. Happens on unmount. Every filesystem operation will fail with
    /// ECONNABORTED, and every read/write on the /dev/fuse fd will fail with ENODEV.
    fn disconnect(&mut self) {
        if matches!(self.state, FuseConnectionState::Disconnected) {
            return;
        }
        self.state = FuseConnectionState::Disconnected;
        self.message_queue.clear();
        self.operations.clear();
        self.waiters.notify_all();
    }

    /// Queue the given operation on the internal queue for the userspace daemon to read. If
    /// `waiter` is not None, register `waiter` to be notified when userspace responds to the
    /// operation. This should only be used if the operation expects a synchronous response.
    fn queue_operation(
        &mut self,
        current_task: &CurrentTask,
        nodeid: u64,
        operation: FuseOperation,
        waiter: Option<&Waiter>,
    ) -> Result<u64, Errno> {
        debug_assert!(
            waiter.is_some() == (operation.has_response() && !operation.is_async()),
            "{operation:?}"
        );
        if !self.is_connected() {
            return error!(ECONNABORTED);
        }
        self.last_unique_id += 1;
        let message = FuseKernelMessage::new(self.last_unique_id, current_task, nodeid, operation)?;
        if let Some(waiter) = waiter {
            self.waiters.wait_async_value(waiter, self.last_unique_id);
        }
        if message.operation.has_response() {
            self.operations.insert(self.last_unique_id, message.operation.as_running().into());
        }
        self.message_queue.push_back(message);
        self.waiters.notify_fd_events(FdEvents::POLLIN);
        Ok(self.last_unique_id)
    }

    /// Interrupt the operation with the given unique_id.
    ///
    /// If the operation is still enqueued, this will immediately dequeue the operation and return
    /// with an EINTR error.
    ///
    /// If not, it will send an interrupt operation.
    fn interrupt(
        &mut self,
        current_task: &CurrentTask,
        nodeid: u64,
        unique_id: u64,
    ) -> Result<(), Errno> {
        debug_assert!(self.operations.contains_key(&unique_id));

        let mut in_queue = false;
        self.message_queue.retain(|m| {
            if m.header.unique == unique_id {
                self.operations.remove(&unique_id);
                in_queue = true;
                false
            } else {
                true
            }
        });
        if in_queue {
            // Nothing to do, the operation has been cancelled before being sent.
            return error!(EINTR);
        }
        self.queue_operation(current_task, nodeid, FuseOperation::Interrupt { unique_id }, None)
            .map(|_| ())
    }

    /// Returns the response for the operation with the given identifier. Returns None if the
    /// operation is still in flight.
    fn get_response(&mut self, unique_id: u64) -> Option<Result<FuseResponse, Errno>> {
        match self.operations.entry(unique_id) {
            Entry::Vacant(_) => Some(error!(EINVAL)),
            Entry::Occupied(mut entry) => {
                let result = entry.get_mut().response.take();
                if result.is_some() {
                    entry.remove();
                }
                result
            }
        }
    }

    fn query_events(&self) -> FdEvents {
        let mut events = FdEvents::POLLOUT;
        if !self.is_connected() || !self.message_queue.is_empty() {
            events |= FdEvents::POLLIN
        };
        if !self.is_connected() {
            events |= FdEvents::POLLERR;
        }
        events
    }

    fn read(&mut self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        match self.state {
            FuseConnectionState::Waiting => return error!(EPERM),
            FuseConnectionState::Disconnected => return error!(ENODEV),
            _ => {}
        }
        let Some(message) = self.message_queue.front() else {
            return error!(EAGAIN);
        };
        let min_size = match &message.operation {
            FuseOperation::Write { write_in, content } => {
                message.header.as_bytes().len()
                    + write_in.as_bytes().len()
                    + usize::from(!content.is_empty())
            }
            _ => message.header.len as usize,
        };
        if data.available() < min_size {
            return error!(EINVAL);
        }
        let message = self.message_queue.pop_front().expect("checked non-empty above");
        message.serialize(data)
    }

    fn clear_released_passthrough_fds(&mut self) {
        self.registered_passthrough.retain(|_, s| s.strong_count() > 0);
    }
}

fn handle_fuse_notification(
    current_task: &CurrentTask,
    fs: Weak<FileSystem>,
    code: i32,
    payload_size: usize,
    data: &mut dyn InputBuffer,
) -> Result<(), Errno> {
    if payload_size != data.available() {
        return error!(EINVAL);
    }
    match u32::try_from(code) {
        Ok(uapi::fuse_notify_code_FUSE_NOTIFY_INVAL_INODE) => {
            if payload_size != std::mem::size_of::<uapi::fuse_notify_inval_inode_out>() {
                return error!(EINVAL);
            }
            let out: uapi::fuse_notify_inval_inode_out = data.read_to_object()?;
            let fs = fs.upgrade().ok_or_else(|| errno!(ENOENT))?;
            let node = fs.get_node(out.ino).ok_or_else(|| errno!(ENOENT))?;
            // Non-passthrough Starnix FUSE has no page cache (passthrough VMOs stay coherent with
            // the lower filesystem), so `out.off` and `out.len` need no page invalidation.
            FuseNode::from_node(&node).invalidate_attributes();
            Ok(())
        }
        Ok(uapi::fuse_notify_code_FUSE_NOTIFY_INVAL_ENTRY) => {
            let header_size = std::mem::size_of::<uapi::fuse_notify_inval_entry_out>();
            if payload_size < header_size {
                return error!(EINVAL);
            }
            let out: uapi::fuse_notify_inval_entry_out = data.read_to_object()?;
            if out.namelen > FUSE_NAME_MAX {
                return error!(ENAMETOOLONG);
            }
            let name_len = out.namelen as usize;
            if payload_size != header_size + name_len + 1 {
                return error!(EINVAL);
            }
            let buf = data.read_to_vec_exact(name_len + 1)?;
            // Drop the trailing terminator byte included in `FUSE_NOTIFY_INVAL_ENTRY` framing.
            let name: &FsStr = (&buf[..name_len]).into();
            let fs = fs.upgrade().ok_or_else(|| errno!(ENOENT))?;
            let parent_dir = if out.parent == FUSE_ROOT_ID_U64 {
                fs.root().clone()
            } else {
                let parent_node = fs.get_node(out.parent).ok_or_else(|| errno!(ENOENT))?;
                if !parent_node.is_dir() {
                    return error!(ENOTDIR);
                }
                parent_node.canonical_dir_entry().ok_or_else(|| errno!(ENOENT))?
            };
            let child = parent_dir.lookup_cached_child(name).ok_or_else(|| errno!(ENOENT))?;
            let version = FuseNode::from_node(&parent_dir.node).invalidate_attributes();
            if let Some(ops) = child.downcast_ops::<FuseDirEntry>() {
                ops.invalidate(version);
            }
            if out.flags & uapi::FUSE_EXPIRE_ONLY == 0 {
                // Note: `evict_subtree` acquires descendant `children` write locks (unlike Linux
                // `d_invalidate`), which can deadlock if a daemon thread serving a lookup inside
                // `child` synchronously notifies `INVAL_ENTRY` without `FUSE_EXPIRE_ONLY`.
                parent_dir.evict_matching_child(name, child, &current_task.kernel().mounts);
            }
            Ok(())
        }
        Ok(
            c
            @ uapi::fuse_notify_code_FUSE_NOTIFY_POLL..uapi::fuse_notify_code_FUSE_NOTIFY_CODE_MAX,
        ) => {
            track_stub!(TODO("https://fxbug.dev/322873416"), "Fuse notification from userspace", c);
            error!(ENOTSUP)
        }
        _ => error!(EINVAL),
    }
}

/// An operation that is either queued to be send to userspace, or already sent to userspace and
/// waiting for a response.
#[derive(Debug)]
struct RunningOperation {
    operation: RunningOperationKind,
    response: Option<Result<FuseResponse, Errno>>,
}

impl From<RunningOperationKind> for RunningOperation {
    fn from(operation: RunningOperationKind) -> Self {
        Self { operation, response: None }
    }
}

#[derive(Debug)]
struct FuseKernelMessage {
    header: uapi::fuse_in_header,
    operation: FuseOperation,
}

impl FuseKernelMessage {
    fn new(
        unique: u64,
        current_task: &CurrentTask,
        nodeid: u64,
        operation: FuseOperation,
    ) -> Result<Self, Errno> {
        let fscred = current_task.current_fscred();
        Ok(Self {
            header: uapi::fuse_in_header {
                len: u32::try_from(std::mem::size_of::<uapi::fuse_in_header>() + operation.len())
                    .map_err(|_| errno!(EINVAL))?,
                opcode: operation.opcode(),
                unique,
                nodeid,
                uid: fscred.uid,
                gid: fscred.gid,
                pid: current_task.get_tid() as u32,
                __bindgen_anon_1: Default::default(),
            },
            operation,
        })
    }

    fn serialize(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        let mut header = self.header;
        header.len = std::cmp::min(header.len, u32::try_from(data.available()).unwrap_or(u32::MAX));
        let size = data.write_all(header.as_bytes())?;
        Ok(size + self.operation.serialize(data)?)
    }
}

bitflags::bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct FuseInitFlags : u64 {
        const BIG_WRITES = uapi::FUSE_BIG_WRITES as u64;
        const DONT_MASK = uapi::FUSE_DONT_MASK as u64;
        const SPLICE_WRITE = uapi::FUSE_SPLICE_WRITE as u64;
        const SPLICE_MOVE = uapi::FUSE_SPLICE_MOVE as u64;
        const SPLICE_READ = uapi::FUSE_SPLICE_READ as u64;
        const DO_READDIRPLUS = uapi::FUSE_DO_READDIRPLUS as u64;
        const READDIRPLUS_AUTO = uapi::FUSE_READDIRPLUS_AUTO as u64;
        const SETXATTR_EXT = uapi::FUSE_SETXATTR_EXT as u64;
        const POSIX_ACL = uapi::FUSE_POSIX_ACL as u64;
        const PASSTHROUGH = uapi::FUSE_PASSTHROUGH as u64;
        const INIT_EXT = uapi::FUSE_INIT_EXT as u64;
    }
}

impl TryFrom<uapi::fuse_init_out> for FuseInitFlags {
    type Error = Errno;
    fn try_from(init_out: uapi::fuse_init_out) -> Result<Self, Errno> {
        let flags = (init_out.flags as u64) | ((init_out.flags2 as u64) << 32);
        let unknown_flags = flags & !Self::all().bits();
        if unknown_flags != 0 {
            track_stub!(
                TODO("https://fxbug.dev/322875725"),
                "FUSE unknown init flags",
                unknown_flags
            );
            log_warn!("FUSE daemon requested unknown flags in init: {unknown_flags}");
        }
        Ok(Self::from_bits_truncate(flags))
    }
}

impl FuseInitFlags {
    /// Returns the 2 u32 components for these flags. The lowest part is returned first.
    fn get_u32_components(&self) -> (u32, u32) {
        let flags = (self.bits() & (u32::MAX as u64)) as u32;
        let flags2 = (self.bits() >> 32) as u32;
        (flags, flags2)
    }
}

#[derive(Clone, Debug)]
enum RunningOperationKind {
    Access,
    Create,
    Fallocate,
    Flush,
    Forget,
    Fsync { dir: bool },
    GetAttr,
    Init,
    Interrupt,
    GetXAttr { size: u32 },
    ListXAttr { size: u32 },
    Lookup,
    Mkdir,
    Mknod,
    Link,
    Open { dir: bool },
    Poll,
    Read,
    Readdir { use_readdirplus: bool },
    Readlink,
    Release { dir: bool, _node: Option<FsNodeHandle> },
    RemoveXAttr,
    Rename,
    Rmdir,
    Seek,
    SetAttr,
    SetXAttr,
    Statfs,
    Symlink,
    Unlink,
    Write,
}

impl RunningOperationKind {
    fn is_async(&self) -> bool {
        matches!(self, Self::Init | Self::Release { .. })
    }

    fn opcode(&self) -> u32 {
        match self {
            Self::Access => uapi::fuse_opcode_FUSE_ACCESS,
            Self::Create => uapi::fuse_opcode_FUSE_CREATE,
            Self::Fallocate => uapi::fuse_opcode_FUSE_FALLOCATE,
            Self::Flush => uapi::fuse_opcode_FUSE_FLUSH,
            Self::Forget => uapi::fuse_opcode_FUSE_FORGET,
            Self::Fsync { dir } => {
                if *dir {
                    uapi::fuse_opcode_FUSE_FSYNCDIR
                } else {
                    uapi::fuse_opcode_FUSE_FSYNC
                }
            }
            Self::GetAttr => uapi::fuse_opcode_FUSE_GETATTR,
            Self::GetXAttr { .. } => uapi::fuse_opcode_FUSE_GETXATTR,
            Self::Init => uapi::fuse_opcode_FUSE_INIT,
            Self::Interrupt => uapi::fuse_opcode_FUSE_INTERRUPT,
            Self::ListXAttr { .. } => uapi::fuse_opcode_FUSE_LISTXATTR,
            Self::Lookup => uapi::fuse_opcode_FUSE_LOOKUP,
            Self::Mkdir => uapi::fuse_opcode_FUSE_MKDIR,
            Self::Mknod => uapi::fuse_opcode_FUSE_MKNOD,
            Self::Link => uapi::fuse_opcode_FUSE_LINK,
            Self::Open { dir } => {
                if *dir {
                    uapi::fuse_opcode_FUSE_OPENDIR
                } else {
                    uapi::fuse_opcode_FUSE_OPEN
                }
            }
            Self::Poll => uapi::fuse_opcode_FUSE_POLL,
            Self::Read => uapi::fuse_opcode_FUSE_READ,
            Self::Readdir { use_readdirplus } => {
                if *use_readdirplus {
                    uapi::fuse_opcode_FUSE_READDIRPLUS
                } else {
                    uapi::fuse_opcode_FUSE_READDIR
                }
            }
            Self::Readlink => uapi::fuse_opcode_FUSE_READLINK,
            Self::Release { dir, .. } => {
                if *dir {
                    uapi::fuse_opcode_FUSE_RELEASEDIR
                } else {
                    uapi::fuse_opcode_FUSE_RELEASE
                }
            }
            Self::RemoveXAttr => uapi::fuse_opcode_FUSE_REMOVEXATTR,
            Self::Rename => uapi::fuse_opcode_FUSE_RENAME2,
            Self::Rmdir => uapi::fuse_opcode_FUSE_RMDIR,
            Self::Seek => uapi::fuse_opcode_FUSE_LSEEK,
            Self::SetAttr => uapi::fuse_opcode_FUSE_SETATTR,
            Self::SetXAttr => uapi::fuse_opcode_FUSE_SETXATTR,
            Self::Statfs => uapi::fuse_opcode_FUSE_STATFS,
            Self::Symlink => uapi::fuse_opcode_FUSE_SYMLINK,
            Self::Unlink => uapi::fuse_opcode_FUSE_UNLINK,
            Self::Write => uapi::fuse_opcode_FUSE_WRITE,
        }
    }

    fn to_response<T: FromBytes + IntoBytes + Immutable>(buffer: &[u8]) -> T {
        let mut result = T::new_zeroed();
        let length_to_copy = std::cmp::min(buffer.len(), std::mem::size_of::<T>());
        result.as_mut_bytes()[..length_to_copy].copy_from_slice(&buffer[..length_to_copy]);
        result
    }

    fn parse_response(&self, buffer: Vec<u8>) -> Result<FuseResponse, Errno> {
        match self {
            Self::Access => Ok(FuseResponse::Access(Ok(()))),
            Self::Create { .. } => {
                Ok(FuseResponse::Create(Self::to_response::<CreateResponse>(&buffer)))
            }
            Self::GetAttr | Self::SetAttr => {
                Ok(FuseResponse::Attr(Self::to_response::<uapi::fuse_attr_out>(&buffer)))
            }
            Self::GetXAttr { size } | Self::ListXAttr { size } => {
                if *size == 0 {
                    if buffer.len() < std::mem::size_of::<uapi::fuse_getxattr_out>() {
                        return error!(EINVAL);
                    }
                    let getxattr_out = Self::to_response::<uapi::fuse_getxattr_out>(&buffer);
                    Ok(FuseResponse::GetXAttr(ValueOrSize::Size(getxattr_out.size as usize)))
                } else {
                    Ok(FuseResponse::GetXAttr(buffer.into_boxed_slice().into()))
                }
            }
            Self::Init => Ok(FuseResponse::Init(Self::to_response::<uapi::fuse_init_out>(&buffer))),
            Self::Lookup | Self::Mkdir | Self::Mknod | Self::Link | Self::Symlink => {
                Ok(FuseResponse::Entry(Self::to_response::<uapi::fuse_entry_out>(&buffer)))
            }
            Self::Open { .. } => {
                Ok(FuseResponse::Open(Self::to_response::<uapi::fuse_open_out>(&buffer)))
            }
            Self::Poll => Ok(FuseResponse::Poll(Self::to_response::<uapi::fuse_poll_out>(&buffer))),
            Self::Read | Self::Readlink => Ok(FuseResponse::Read(buffer)),
            Self::Readdir { use_readdirplus, .. } => {
                let mut result = vec![];
                let mut slice = &buffer[..];
                while !slice.is_empty() {
                    // If using READDIRPLUS, the data starts with the entry.
                    let entry = if *use_readdirplus {
                        if slice.len() < std::mem::size_of::<uapi::fuse_entry_out>() {
                            return error!(EINVAL);
                        }
                        let entry = Self::to_response::<uapi::fuse_entry_out>(slice);
                        slice = &slice[std::mem::size_of::<uapi::fuse_entry_out>()..];
                        Some(entry)
                    } else {
                        None
                    };
                    // The next item is the dirent.
                    if slice.len() < std::mem::size_of::<uapi::fuse_dirent>() {
                        return error!(EINVAL);
                    }
                    let dirent = Self::to_response::<uapi::fuse_dirent>(slice);
                    // And it ends with the name.
                    slice = &slice[std::mem::size_of::<uapi::fuse_dirent>()..];
                    let namelen = dirent.namelen as usize;
                    if slice.len() < namelen {
                        return error!(EINVAL);
                    }
                    let name = FsString::from(&slice[..namelen]);
                    result.push((dirent, name, entry));
                    let skipped = round_up_to_increment(namelen, 8)?;
                    if slice.len() < skipped {
                        return error!(EINVAL);
                    }
                    slice = &slice[skipped..];
                }
                Ok(FuseResponse::Readdir(result))
            }
            Self::Fallocate
            | Self::Flush
            | Self::Fsync { .. }
            | Self::Release { .. }
            | Self::RemoveXAttr
            | Self::Rename
            | Self::Rmdir
            | Self::SetXAttr
            | Self::Unlink => Ok(FuseResponse::None),
            Self::Statfs => {
                Ok(FuseResponse::Statfs(Self::to_response::<uapi::fuse_statfs_out>(&buffer)))
            }
            Self::Seek => {
                Ok(FuseResponse::Seek(Self::to_response::<uapi::fuse_lseek_out>(&buffer)))
            }
            Self::Write => {
                Ok(FuseResponse::Write(Self::to_response::<uapi::fuse_write_out>(&buffer)))
            }
            Self::Interrupt | Self::Forget => {
                panic!("Response for operation without one");
            }
        }
    }

    /// Handles an error from the userspace daemon.
    ///
    /// Given the `errno` returned by the userspace daemon, returns the response the caller should
    /// see. This can also update the `OperationState` to allow shortcircuit on future requests.
    fn handle_error(
        &self,
        state: &mut OperationsState,
        errno: Errno,
    ) -> Result<FuseResponse, Errno> {
        match self {
            Self::Access if errno == ENOSYS => {
                // Per libfuse, ENOSYS is interpreted as a "permanent success"
                // so we don't need to do anything further, including performing
                // the default/standard file permission checks like we do
                // when the `default_permissions` mount option is set.
                const UNIMPLEMENTED_ACCESS_RESPONSE: Result<FuseResponse, Errno> =
                    Ok(FuseResponse::Access(Ok(())));
                state.insert(self.opcode(), UNIMPLEMENTED_ACCESS_RESPONSE);
                UNIMPLEMENTED_ACCESS_RESPONSE
            }
            Self::Flush | Self::Fsync { .. } if errno == ENOSYS => {
                state.insert(self.opcode(), Ok(FuseResponse::None));
                Ok(FuseResponse::None)
            }
            Self::Seek if errno == ENOSYS => {
                state.insert(self.opcode(), Err(errno.clone()));
                Err(errno)
            }
            Self::Poll if errno == ENOSYS => {
                let response = FuseResponse::Poll(uapi::fuse_poll_out {
                    revents: (FdEvents::POLLIN | FdEvents::POLLOUT).bits(),
                    padding: 0,
                });
                state.insert(self.opcode(), Ok(response.clone()));
                Ok(response)
            }
            Self::Fallocate
            | Self::GetXAttr { .. }
            | Self::SetXAttr
            | Self::RemoveXAttr
            | Self::ListXAttr { .. }
                if errno == ENOSYS =>
            {
                let response = error!(ENOTSUP);
                state.insert(self.opcode(), response.clone());
                response
            }
            Self::Release { .. } => Ok(FuseResponse::None),
            _ => Err(errno),
        }
    }
}

#[derive(Debug)]
enum FuseOperation {
    Access {
        mask: u32,
    },
    Create(uapi::fuse_create_in, FsString),
    Fallocate(uapi::fuse_fallocate_in),
    Flush(uapi::fuse_open_out),
    Forget(uapi::fuse_forget_in),
    Fsync {
        fh: u64,
        is_dir: bool,
        datasync: bool,
    },
    GetAttr,
    Init,
    Interrupt {
        /// Identifier of the operation to interrupt
        unique_id: u64,
    },
    GetXAttr {
        getxattr_in: uapi::fuse_getxattr_in,
        /// Name of the attribute
        name: FsString,
    },
    ListXAttr(uapi::fuse_getxattr_in),
    Lookup {
        /// Name of the entry to lookup
        name: FsString,
    },
    Mkdir {
        mkdir_in: uapi::fuse_mkdir_in,
        /// Name of the entry to create
        name: FsString,
    },
    Mknod {
        mknod_in: uapi::fuse_mknod_in,
        /// Name of the node to create
        name: FsString,
    },
    Link {
        link_in: uapi::fuse_link_in,
        /// Name of the link to create
        name: FsString,
    },
    Open {
        flags: OpenFlags,
        mode: FileMode,
    },
    Poll(uapi::fuse_poll_in),
    Read(uapi::fuse_read_in),
    Readdir {
        read_in: uapi::fuse_read_in,
        /// Whether to use the READDIRPLUS api
        use_readdirplus: bool,
    },
    Readlink,
    Release(uapi::fuse_open_out, Option<FsNodeHandle>),
    ReleaseDir(uapi::fuse_open_out, Option<FsNodeHandle>),
    RemoveXAttr {
        /// Name of the attribute
        name: FsString,
    },
    Rename {
        old_name: FsString,
        new_dir: u64,
        new_name: FsString,
    },
    Rmdir {
        name: FsString,
    },
    Seek(uapi::fuse_lseek_in),
    SetAttr(uapi::fuse_setattr_in),
    SetXAttr {
        setxattr_in: uapi::fuse_setxattr_in,
        /// Indicates if userspace supports the, most-recent/extended variant of
        /// `fuse_setxattr_in`.
        is_ext: bool,
        /// Name of the attribute
        name: FsString,
        /// Value of the attribute
        value: Box<[u8]>,
    },
    Statfs,
    Symlink {
        /// Target of the link
        target: FsString,
        /// Name of the link
        name: FsString,
    },
    Unlink {
        /// Name of the file to unlink
        name: FsString,
    },
    Write {
        write_in: uapi::fuse_write_in,
        // Content to write
        content: Vec<u8>,
    },
}

#[derive(Clone, Debug)]
enum FuseResponse {
    Access(Result<(), Errno>),
    Attr(uapi::fuse_attr_out),
    Create(CreateResponse),
    Entry(uapi::fuse_entry_out),
    GetXAttr(ValueOrSize<Box<[u8]>>),
    Init(uapi::fuse_init_out),
    Open(uapi::fuse_open_out),
    Poll(uapi::fuse_poll_out),
    Read(
        // Content read
        Vec<u8>,
    ),
    Seek(uapi::fuse_lseek_out),
    Readdir(Vec<(uapi::fuse_dirent, FsString, Option<uapi::fuse_entry_out>)>),
    Statfs(uapi::fuse_statfs_out),
    Write(uapi::fuse_write_out),
    None,
}

impl FuseResponse {
    fn entry(&self) -> Option<&uapi::fuse_entry_out> {
        if let Self::Entry(entry) = self { Some(entry) } else { None }
    }
}

#[repr(C)]
#[derive(Clone, Debug, KnownLayout, FromBytes, IntoBytes, Immutable)]
struct CreateResponse {
    entry: uapi::fuse_entry_out,
    open: uapi::fuse_open_out,
}

static_assertions::const_assert_eq!(
    std::mem::offset_of!(CreateResponse, open),
    std::mem::size_of::<uapi::fuse_entry_out>()
);

impl FuseOperation {
    fn serialize(&self, data: &mut dyn OutputBuffer) -> Result<usize, Errno> {
        match self {
            Self::Access { mask } => {
                let message = uapi::fuse_access_in { mask: *mask, padding: 0 };
                data.write_all(message.as_bytes())
            }
            Self::Create(create_in, name) => {
                Ok(data.write_all(create_in.as_bytes())? + Self::write_null_terminated(data, name)?)
            }
            Self::Fallocate(fallocate_in) => data.write_all(fallocate_in.as_bytes()),
            Self::Flush(open_in) => {
                let message =
                    uapi::fuse_flush_in { fh: open_in.fh, unused: 0, padding: 0, lock_owner: 0 };
                data.write_all(message.as_bytes())
            }
            Self::Forget(forget_in) => data.write_all(forget_in.as_bytes()),
            Self::Fsync { fh, datasync, .. } => {
                let fsync_flags = if *datasync { uapi::FUSE_FSYNC_FDATASYNC } else { 0 };
                let message = uapi::fuse_fsync_in { fh: *fh, fsync_flags, padding: 0 };
                data.write_all(message.as_bytes())
            }
            Self::GetAttr | Self::Readlink | Self::Statfs => Ok(0),
            Self::GetXAttr { getxattr_in, name } => {
                let mut len = data.write_all(getxattr_in.as_bytes())?;
                len += Self::write_null_terminated(data, name)?;
                Ok(len)
            }
            Self::Init => {
                let (flags, flags2) = FuseInitFlags::all().get_u32_components();
                let message = uapi::fuse_init_in {
                    major: uapi::FUSE_KERNEL_VERSION,
                    minor: uapi::FUSE_KERNEL_MINOR_VERSION,
                    flags,
                    flags2,
                    ..Default::default()
                };
                data.write_all(message.as_bytes())
            }
            Self::Interrupt { unique_id } => {
                let message = uapi::fuse_interrupt_in { unique: *unique_id };
                data.write_all(message.as_bytes())
            }
            Self::ListXAttr(getxattr_in) => data.write_all(getxattr_in.as_bytes()),
            Self::Lookup { name } => Self::write_null_terminated(data, name),
            Self::Open { flags, .. } => {
                let message = uapi::fuse_open_in { flags: flags.bits(), open_flags: 0 };
                data.write_all(message.as_bytes())
            }
            Self::Poll(poll_in) => data.write_all(poll_in.as_bytes()),
            Self::Mkdir { mkdir_in, name } => {
                let mut len = data.write_all(mkdir_in.as_bytes())?;
                len += Self::write_null_terminated(data, name)?;
                Ok(len)
            }
            Self::Mknod { mknod_in, name } => {
                let mut len = data.write_all(mknod_in.as_bytes())?;
                len += Self::write_null_terminated(data, name)?;
                Ok(len)
            }
            Self::Link { link_in, name } => {
                let mut len = data.write_all(link_in.as_bytes())?;
                len += Self::write_null_terminated(data, name)?;
                Ok(len)
            }
            Self::Read(read_in) | Self::Readdir { read_in, .. } => {
                data.write_all(read_in.as_bytes())
            }
            Self::Release(open_out, _) | Self::ReleaseDir(open_out, _) => {
                let message = uapi::fuse_release_in {
                    fh: open_out.fh,
                    flags: 0,
                    release_flags: 0,
                    lock_owner: 0,
                };
                data.write_all(message.as_bytes())
            }
            Self::RemoveXAttr { name } => Self::write_null_terminated(data, name),
            Self::Rename { old_name, new_dir, new_name } => {
                Ok(data.write_all(
                    uapi::fuse_rename2_in { newdir: *new_dir, flags: 0, padding: 0 }.as_bytes(),
                )? + Self::write_null_terminated(data, old_name)?
                    + Self::write_null_terminated(data, new_name)?)
            }
            Self::Seek(seek_in) => data.write_all(seek_in.as_bytes()),
            Self::SetAttr(setattr_in) => data.write_all(setattr_in.as_bytes()),
            Self::SetXAttr { setxattr_in, is_ext, name, value } => {
                let header =
                    if *is_ext { setxattr_in.as_bytes() } else { &setxattr_in.as_bytes()[..8] };
                let mut len = data.write_all(header)?;
                len += Self::write_null_terminated(data, name)?;
                len += data.write_all(value)?;
                Ok(len)
            }
            Self::Symlink { target, name } => {
                let mut len = Self::write_null_terminated(data, name)?;
                len += Self::write_null_terminated(data, target)?;
                Ok(len)
            }
            Self::Rmdir { name } | Self::Unlink { name } => Self::write_null_terminated(data, name),
            &Self::Write { mut write_in, ref content } => {
                let mut write_in_size = write_in.size as usize;
                assert!(write_in_size == content.len());
                let header_len = write_in.as_bytes().len();
                if data.available() < header_len {
                    return error!(EINVAL);
                }
                if write_in_size.saturating_add(header_len) > data.available() {
                    write_in_size = data.available() - header_len;
                    write_in.size = write_in_size as u32;
                }
                let mut len = data.write_all(write_in.as_bytes())?;
                len += data.write_all(&content[..write_in_size])?;
                Ok(len)
            }
        }
    }

    fn write_null_terminated(
        data: &mut dyn OutputBuffer,
        content: &Vec<u8>,
    ) -> Result<usize, Errno> {
        let mut len = data.write_all(content.as_bytes())?;
        len += data.write_all(&[0])?;
        Ok(len)
    }

    fn opcode(&self) -> u32 {
        match self {
            Self::Access { .. } => uapi::fuse_opcode_FUSE_ACCESS,
            Self::Create { .. } => uapi::fuse_opcode_FUSE_CREATE,
            Self::Fallocate(_) => uapi::fuse_opcode_FUSE_FALLOCATE,
            Self::Flush(_) => uapi::fuse_opcode_FUSE_FLUSH,
            Self::Forget(_) => uapi::fuse_opcode_FUSE_FORGET,
            Self::Fsync { is_dir, .. } => {
                if *is_dir {
                    uapi::fuse_opcode_FUSE_FSYNCDIR
                } else {
                    uapi::fuse_opcode_FUSE_FSYNC
                }
            }
            Self::GetAttr => uapi::fuse_opcode_FUSE_GETATTR,
            Self::GetXAttr { .. } => uapi::fuse_opcode_FUSE_GETXATTR,
            Self::Init => uapi::fuse_opcode_FUSE_INIT,
            Self::Interrupt { .. } => uapi::fuse_opcode_FUSE_INTERRUPT,
            Self::ListXAttr(_) => uapi::fuse_opcode_FUSE_LISTXATTR,
            Self::Lookup { .. } => uapi::fuse_opcode_FUSE_LOOKUP,
            Self::Mkdir { .. } => uapi::fuse_opcode_FUSE_MKDIR,
            Self::Mknod { .. } => uapi::fuse_opcode_FUSE_MKNOD,
            Self::Link { .. } => uapi::fuse_opcode_FUSE_LINK,
            Self::Open { flags, mode } => {
                if mode.is_dir() || flags.contains(OpenFlags::DIRECTORY) {
                    uapi::fuse_opcode_FUSE_OPENDIR
                } else {
                    uapi::fuse_opcode_FUSE_OPEN
                }
            }
            Self::Poll(_) => uapi::fuse_opcode_FUSE_POLL,
            Self::Read(_) => uapi::fuse_opcode_FUSE_READ,
            Self::Readdir { use_readdirplus, .. } => {
                if *use_readdirplus {
                    uapi::fuse_opcode_FUSE_READDIRPLUS
                } else {
                    uapi::fuse_opcode_FUSE_READDIR
                }
            }
            Self::Readlink => uapi::fuse_opcode_FUSE_READLINK,
            Self::Release(..) => uapi::fuse_opcode_FUSE_RELEASE,
            Self::ReleaseDir(..) => uapi::fuse_opcode_FUSE_RELEASEDIR,
            Self::RemoveXAttr { .. } => uapi::fuse_opcode_FUSE_REMOVEXATTR,
            Self::Rename { .. } => uapi::fuse_opcode_FUSE_RENAME2,
            Self::Rmdir { .. } => uapi::fuse_opcode_FUSE_RMDIR,
            Self::Seek(_) => uapi::fuse_opcode_FUSE_LSEEK,
            Self::SetAttr(_) => uapi::fuse_opcode_FUSE_SETATTR,
            Self::SetXAttr { .. } => uapi::fuse_opcode_FUSE_SETXATTR,
            Self::Statfs => uapi::fuse_opcode_FUSE_STATFS,
            Self::Symlink { .. } => uapi::fuse_opcode_FUSE_SYMLINK,
            Self::Unlink { .. } => uapi::fuse_opcode_FUSE_UNLINK,
            Self::Write { .. } => uapi::fuse_opcode_FUSE_WRITE,
        }
    }

    fn as_running(&self) -> RunningOperationKind {
        match self {
            Self::Access { .. } => RunningOperationKind::Access,
            Self::Create { .. } => RunningOperationKind::Create,
            Self::Fallocate(_) => RunningOperationKind::Fallocate,
            Self::Flush(_) => RunningOperationKind::Flush,
            Self::Forget(_) => RunningOperationKind::Forget,
            Self::Fsync { is_dir, .. } => RunningOperationKind::Fsync { dir: *is_dir },
            Self::GetAttr => RunningOperationKind::GetAttr,
            Self::GetXAttr { getxattr_in, .. } => {
                RunningOperationKind::GetXAttr { size: getxattr_in.size }
            }
            Self::Init => RunningOperationKind::Init,
            Self::Interrupt { .. } => RunningOperationKind::Interrupt,
            Self::ListXAttr(getxattr_in) => {
                RunningOperationKind::ListXAttr { size: getxattr_in.size }
            }
            Self::Lookup { .. } => RunningOperationKind::Lookup,
            Self::Mkdir { .. } => RunningOperationKind::Mkdir,
            Self::Mknod { .. } => RunningOperationKind::Mknod,
            Self::Link { .. } => RunningOperationKind::Link,
            Self::Open { flags, mode } => RunningOperationKind::Open {
                dir: mode.is_dir() || flags.contains(OpenFlags::DIRECTORY),
            },
            Self::Poll(_) => RunningOperationKind::Poll,
            Self::Read(_) => RunningOperationKind::Read,
            Self::Readdir { use_readdirplus, .. } => {
                RunningOperationKind::Readdir { use_readdirplus: *use_readdirplus }
            }
            Self::Readlink => RunningOperationKind::Readlink,
            Self::Release(_, node) => {
                RunningOperationKind::Release { dir: false, _node: node.clone() }
            }
            Self::ReleaseDir(_, node) => {
                RunningOperationKind::Release { dir: true, _node: node.clone() }
            }
            Self::RemoveXAttr { .. } => RunningOperationKind::RemoveXAttr,
            Self::Rename { .. } => RunningOperationKind::Rename,
            Self::Rmdir { .. } => RunningOperationKind::Rmdir,
            Self::Seek(_) => RunningOperationKind::Seek,
            Self::SetAttr(_) => RunningOperationKind::SetAttr,
            Self::SetXAttr { .. } => RunningOperationKind::SetXAttr,
            Self::Statfs => RunningOperationKind::Statfs,
            Self::Symlink { .. } => RunningOperationKind::Symlink,
            Self::Unlink { .. } => RunningOperationKind::Unlink,
            Self::Write { .. } => RunningOperationKind::Write,
        }
    }

    fn len(&self) -> usize {
        #[derive(Debug, Default)]
        struct CountingOutputBuffer {
            written: usize,
        }

        impl Buffer for CountingOutputBuffer {
            fn segments_count(&self) -> Result<usize, Errno> {
                panic!("Should not be called");
            }

            fn peek_each_segment(
                &mut self,
                _callback: &mut PeekBufferSegmentsCallback<'_>,
            ) -> Result<(), Errno> {
                panic!("Should not be called");
            }
        }

        impl OutputBuffer for CountingOutputBuffer {
            fn available(&self) -> usize {
                usize::MAX
            }

            fn bytes_written(&self) -> usize {
                self.written
            }

            fn zero(&mut self) -> Result<usize, Errno> {
                panic!("Should not be called");
            }

            fn write_each(
                &mut self,
                _callback: &mut OutputBufferCallback<'_>,
            ) -> Result<usize, Errno> {
                panic!("Should not be called.");
            }

            fn write_all(&mut self, buffer: &[u8]) -> Result<usize, Errno> {
                self.written += buffer.len();
                Ok(buffer.len())
            }

            unsafe fn advance(&mut self, _length: usize) -> Result<(), Errno> {
                panic!("Should not be called.");
            }
        }

        let mut counting_output_buffer = CountingOutputBuffer::default();
        self.serialize(&mut counting_output_buffer).expect("Serialization should not fail");
        counting_output_buffer.written
    }

    fn has_response(&self) -> bool {
        !matches!(self, Self::Interrupt { .. } | Self::Forget(_))
    }

    fn is_async(&self) -> bool {
        matches!(self, Self::Init | Self::Release(..) | Self::ReleaseDir(..))
    }
}
