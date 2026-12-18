// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::device::DeviceMode;
use crate::mm::PAGE_SIZE;
use crate::security::{self, Auditable, PermissionFlags};
use crate::signals::{SignalInfo, send_standard_signal};
use crate::task::{CurrentTask, WaitQueue, Waiter, register_delayed_release};
use crate::time::utc;
use crate::vfs::fs_node_posix_acl::{
    AccessCheckSnapshot, CachedPosixAcl, ChildCreationMode, PosixAclCache, PosixAclCachePolicy,
    PosixAclKind, PosixAclSetOp,
};
use crate::vfs::fsverity::FsVerityState;
use crate::vfs::pipe::{Pipe, PipeHandle};
use crate::vfs::rw_queue::{DynamicRwQueue, RwQueueReadGuard, RwQueueWriteGuard};
use crate::vfs::socket::{SocketHandle, UnixSocket, UnixSocketBindReservation};
use crate::vfs::{
    CanonicalDirEntry, CheckAccessReason, DefaultDirEntryOps, DirEntry, DirEntryHandle,
    DirEntryOps, FileObject, FileObjectState, FileOps, FileSystem, FileSystemHandle,
    FileWriteGuardMode, FileWriteGuardRef, FileWriteGuardState, FsLockDepType, FsStr, FsString,
    MAX_LFS_FILESIZE, MountInfo, MountWriteGuard, NamespaceNode, OPathOps, OpenAccessCheck,
    PosixAcl, RecordLockCommand, RecordLockOwner, RecordLocks, TimestampPolicy, WeakFileHandle,
    inotify_hook,
};
use atomic_bitflags::atomic_bitflags;
use bitflags::bitflags;
use fuchsia_runtime::UtcInstant;
use linux_uapi::{XATTR_SECURITY_PREFIX, XATTR_SYSTEM_PREFIX, XATTR_TRUSTED_PREFIX};
use once_cell::race::OnceBool;
use smallvec::SmallVec;
use starnix_crypt::EncryptionKeyId;
use starnix_lifecycle::{ObjectReleaser, ReleaserAction};
use starnix_logging::{log_error, track_stub};
use starnix_sync::{
    BlockDeviceFsNodeAppendLevel, DynamicLockDepRwLock, FsNodeAppend, FsNodeAppendRecursive,
    FsNodeCanonicalDirEntryLock, FsNodeFlockInfoLock, FsNodeFsVerityLock, FsNodeInfoLevel,
    FsNodeInfoRecursiveLevel, FsNodePosixAclLock, FsNodeWriteGuardStateLock, FuseFsNodeAppendLevel,
    FuseFsNodeInfoLevel, LockDepMutex, LockDepReadGuard, LockDepWriteGuard, WriteProofToken,
    allow_subclass,
};
use starnix_types::ownership::{Releasable, ReleaseGuard};
use starnix_types::time::timespec_from_time;
use starnix_uapi::as_any::AsAny;
use starnix_uapi::auth::{
    CAP_CHOWN, CAP_DAC_OVERRIDE, CAP_DAC_READ_SEARCH, CAP_FOWNER, CAP_FSETID, CAP_MKNOD,
    CAP_SYS_ADMIN, CAP_SYS_RESOURCE, Credentials, FsCred,
};
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::{EACCES, ENOTSUP, EPERM, Errno};
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::mount_flags::MountFlags;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::resource_limits::Resource;
use starnix_uapi::seal_flags::SealFlags;
use starnix_uapi::signals::SIGXFSZ;
use starnix_uapi::{
    FALLOC_FL_COLLAPSE_RANGE, FALLOC_FL_INSERT_RANGE, FALLOC_FL_KEEP_SIZE, FALLOC_FL_PUNCH_HOLE,
    FALLOC_FL_UNSHARE_RANGE, FALLOC_FL_ZERO_RANGE, LOCK_EX, LOCK_NB, LOCK_SH, LOCK_UN,
    STATX__RESERVED, STATX_ATIME, STATX_ATTR_VERITY, STATX_BASIC_STATS, STATX_BLOCKS, STATX_CTIME,
    STATX_GID, STATX_INO, STATX_MTIME, STATX_NLINK, STATX_SIZE, STATX_UID, XATTR_NAME_CAPS,
    XATTR_USER_PREFIX, errno, error, fsverity_descriptor, gid_t, ino_t, statx, statx_timestamp,
    timespec, uapi, uid_t,
};
use std::sync::atomic::Ordering;
use std::sync::{Arc, OnceLock, Weak};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsNodeLinkBehavior {
    Allowed,
    Disallowed,
}

impl Default for FsNodeLinkBehavior {
    fn default() -> Self {
        FsNodeLinkBehavior::Allowed
    }
}

pub type AppendLockGuard<'a> = RwQueueReadGuard<'a>;
pub type AppendLockWriteGuard<'a> = RwQueueWriteGuard<'a>;

// Field type of `uapi::stat::st_{a,m,c}time`: `__kernel_ulong_t` (`u64`) in Linux's
// `arch/x86/include/uapi/asm/stat.h` and `long` (`i64`) in `include/uapi/asm-generic/stat.h`.
#[cfg(target_arch = "x86_64")]
type StatTimeSec = uapi::__kernel_ulong_t;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
type StatTimeSec = uapi::c_long;

// Field type of `uapi::stat::st_blksize`: `__kernel_long_t` (`i64`) in Linux's
// `arch/x86/include/uapi/asm/stat.h` and `int` (`i32`) in `include/uapi/asm-generic/stat.h`.
#[cfg(target_arch = "x86_64")]
type StatBlksize = uapi::__kernel_long_t;
#[cfg(any(target_arch = "aarch64", target_arch = "riscv64"))]
type StatBlksize = uapi::c_int;

atomic_bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub struct FsNodeFlags: u8 {
        /// If set, Mandatory and Discretionary Access Control checks are skipped on this node.
        const IS_PRIVATE = 1 << 0;

        /// If set, this node is guaranteed not to have any privileges (such as `S_ISUID`,
        /// `S_ISGID`, or `security.capability`) that need to be applied on `execve(2)` or
        /// cleared on modification. Always set for non-regular and private files.
        // TODO(https://fxbug.dev/565936266): Serialize `security.*` extended attribute mutations
        // with a per-node lock held across the underlying `FsNodeOps` call and evolve capability
        // state to cache `{ Unknown, Known(Option<FileCapabilities>) }`.
        const HAS_NO_PRIVILEGES = 1 << 1;

        /// VFS-managed negative fast-path flag: if set, this node has no extended POSIX.1e access
        /// ACL (`system.posix_acl_access`).
        ///
        /// Cleared and initialized automatically by [`FsNode::new_internal`]; callers of
        /// [`FsNode::new_uncached`] or [`FileSystem::create_node_with_flags`] should not pass it.
        const NO_ACCESS_ACL = 1 << 2;

        /// VFS-managed negative fast-path flag: if set, this node has no POSIX.1e default ACL
        /// (`system.posix_acl_default`). Always set for non-directories.
        ///
        /// Cleared and initialized automatically by [`FsNode::new_internal`]; callers of
        /// [`FsNode::new_uncached`] or [`FileSystem::create_node_with_flags`] should not pass it.
        const NO_DEFAULT_ACL = 1 << 3;

        /// VFS-managed monotonic flag indicating that `FsNodeRareData::posix_acl` has been
        /// initialized and is safe to access without allocating.
        ///
        /// Cleared and initialized automatically by [`FsNode::new_internal`]; callers of
        /// [`FsNode::new_uncached`] or [`FileSystem::create_node_with_flags`] should not pass it.
        const HAS_POSIX_ACL_CACHE = 1 << 4;

        /// VFS-managed immutable flag set for [`PosixAclCachePolicy::Uncached`] nodes: the VFS
        /// never caches POSIX.1e ACLs on this node and delegates every lookup to
        /// [`FsNodeOps::get_posix_acl`].
        ///
        /// Cleared and initialized automatically by [`FsNode::new_internal`]; callers of
        /// [`FsNode::new_uncached`] or [`FileSystem::create_node_with_flags`] should not pass it.
        const DONT_CACHE_POSIX_ACL = 1 << 5;

        /// VFS-managed flag indicating that this directory node has been removed from its
        /// filesystem (for example, by `rmdir(2)` or by being overwritten in `rename(2)`) and
        /// cannot hold or accept children.
        ///
        /// Cleared automatically by [`FsNode::new_internal`]; callers of [`FsNode::new_uncached`]
        /// or [`FileSystem::create_node_with_flags`] should not pass it.
        const IS_DEAD_DIR = 1 << 6;
    }
}

pub struct FsNode {
    /// The inode number for this FsNode.
    pub ino: ino_t,

    /// Flags for this node.
    pub(super) flags: AtomicFsNodeFlags,

    /// How the owning [`FileSystem`] manages inode timestamps. Derived from
    /// [`FileSystem::timestamp_policy`] at node creation and immutable thereafter.
    timestamp_policy: TimestampPolicy,

    /// Immutable file type (`FileMode::IFMT`) captured from `info.mode` at node creation.
    /// Used for lock-free file type checks.
    file_type: FileMode,

    /// The FsNodeOps for this FsNode.
    ///
    /// The FsNodeOps are implemented by the individual file systems to provide
    /// specific behaviors for this FsNode.
    ops: Box<dyn FsNodeOps>,

    /// The FileSystem that owns this FsNode's tree.
    fs: Weak<FileSystem>,

    /// A RwLock to synchronize append operations for this node.
    ///
    /// FileObjects writing with O_APPEND should grab a write() lock on this
    /// field to ensure they operate sequentially. FileObjects writing without
    /// O_APPEND should grab read() lock so that they can operate in parallel.
    pub append_lock: DynamicRwQueue,

    /// Mutable information about this node.
    ///
    /// This data is used to populate the uapi::stat structure.
    pub(super) info: DynamicLockDepRwLock<FsNodeInfo>,

    /// Data associated with an FsNode that is rarely needed.
    pub(super) rare_data: OnceLock<Box<FsNodeRareData>>,

    /// Tracks lock state for this file.
    pub write_guard_state: LockDepMutex<FileWriteGuardState, FsNodeWriteGuardStateLock>,

    /// Cached FsVerity state associated with this node.
    pub fsverity: LockDepMutex<FsVerityState, FsNodeFsVerityLock>,

    /// Canonical live directory entry for this node when it is a directory.
    ///
    /// Used to splice an unlocked lookup onto an existing live `DirEntry` (such as a direct-boot
    /// `NO_KEY` entry pinned by a bind mount) rather than creating a second `DirEntry` tree.
    pub(crate) canonical_dir_entry: LockDepMutex<CanonicalDirEntry, FsNodeCanonicalDirEntryLock>,

    /// The security state associated with this node. Must always be acquired last
    /// relative to other `FsNode` locks.
    pub security_state: security::FsNodeState,
}

pub(super) struct FsNodeRareData {
    /// The pipe located at this node, if any.
    ///
    /// Used if, and only if, the node has a mode of FileMode::IFIFO.
    fifo: OnceLock<PipeHandle>,

    /// The UNIX domain socket bound to this node, if any.
    bound_socket: OnceLock<SocketHandle>,

    /// Information about the locking information on this node.
    ///
    /// No other lock on this object may be taken while this lock is held.
    flock_info: LockDepMutex<FlockInfo, FsNodeFlockInfoLock>,

    /// Records locks associated with this node.
    record_locks: RecordLocks,

    /// Whether this node can be linked into a directory.
    ///
    /// Only set for nodes created with `O_TMPFILE`.
    link_behavior: OnceLock<FsNodeLinkBehavior>,

    /// Inotify watchers on this node. See inotify(7).
    watchers: inotify_hook::InotifyWatchers,

    /// Cached POSIX.1e access and default ACLs for this node.
    pub(super) posix_acl: LockDepMutex<PosixAclCache, FsNodePosixAclLock>,
}

impl FsNodeRareData {
    fn new(fs: Weak<FileSystem>) -> Self {
        Self {
            fifo: Default::default(),
            bound_socket: Default::default(),
            flock_info: Default::default(),
            record_locks: Default::default(),
            link_behavior: Default::default(),
            watchers: inotify_hook::InotifyWatchers::new(fs),
            posix_acl: Default::default(),
        }
    }

    fn ensure_fifo(&self, current_task: &CurrentTask) -> &PipeHandle {
        self.fifo.get_or_init(|| {
            let default_pipe_capacity = (*PAGE_SIZE * 16) as usize;
            let kernel = current_task.kernel();
            let max_size = kernel.system_limits.pipe_max_size.load(Ordering::Relaxed);
            let capacity = if default_pipe_capacity <= max_size
                || security::is_task_capable_noaudit(current_task, CAP_SYS_RESOURCE)
            {
                default_pipe_capacity
            } else {
                max_size
            };
            Pipe::new(capacity)
        })
    }
}

pub enum FsNodeReleaserAction {}
impl ReleaserAction<FsNode> for FsNodeReleaserAction {
    fn release(fs_node: ReleaseGuard<FsNode>) {
        register_delayed_release(fs_node);
    }
}
pub type FsNodeReleaser = ObjectReleaser<FsNode, FsNodeReleaserAction>;
pub type FsNodeHandle = Arc<FsNodeReleaser>;
pub type WeakFsNodeHandle = Weak<FsNodeReleaser>;

bitflags! {
    /// Flags configuring an fscrypt encryption policy (`fscrypt_policy_v2.flags`).
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FscryptPolicyFlags: u8 {
        const PAD_8 = uapi::FSCRYPT_POLICY_FLAGS_PAD_8 as u8;
        const PAD_16 = uapi::FSCRYPT_POLICY_FLAGS_PAD_16 as u8;
        const DIRECT_KEY = uapi::FSCRYPT_POLICY_FLAG_DIRECT_KEY as u8;
        const IV_INO_LBLK_64 = uapi::FSCRYPT_POLICY_FLAG_IV_INO_LBLK_64 as u8;
        const IV_INO_LBLK_32 = uapi::FSCRYPT_POLICY_FLAG_IV_INO_LBLK_32 as u8;
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FscryptNodePolicy {
    pub key_identifier: [u8; 16],
    pub flags: FscryptPolicyFlags,
}

bitflags! {
    /// Flags indicating which [`FsNodeInfo`] attributes are being updated in
    /// [`FsNode::update_attributes`] or checked by [`security::check_fs_node_setattr_access`].
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct FsNodeAttrFlags: u16 {
        const MODE = 1 << 0;
        const UID = 1 << 1;
        const GID = 1 << 2;
        const RDEV = 1 << 3;
        const TIME_ACCESS = 1 << 4;
        const TIME_MODIFY = 1 << 5;
        const CASEFOLD = 1 << 6;
        const ENCRYPTION_POLICY = 1 << 7;
        /// Bypasses `setattr` access checks.
        const FORCE = 1 << 8;
        /// File size change (used for access checks on truncation).
        const SIZE = 1 << 9;
        /// Current-time timestamp update (`utimensat(2)` with `NULL` or `[UTIME_NOW, UTIME_NOW]`),
        /// requiring `write` rather than `setattr` permission when paired with
        /// `TIME_ACCESS | TIME_MODIFY`.
        const TIMES_NOW = 1 << 10;
        /// Forces a `ctime` update (and checks SELinux `write` when set without `setattr` fields).
        const TIME_CHANGE = 1 << 11;
    }
}

#[derive(Debug, Default, Clone, PartialEq)]
pub struct FsNodeInfo {
    pub mode: FileMode,
    pub link_count: usize,
    pub uid: uid_t,
    pub gid: gid_t,
    pub rdev: DeviceId,
    pub size: usize,
    pub blksize: usize,
    pub blocks: usize,
    pub time_status_change: UtcInstant,
    pub time_access: UtcInstant,
    pub time_modify: UtcInstant,
    pub casefold: bool,

    // If this node is fscrypt encrypted, stores the encryption policy (main key identifier and
    // flags).
    pub encryption_policy: Option<FscryptNodePolicy>,

    // Used to indicate to filesystems that manage timestamps that an access has occurred and to
    // update the node's atime.
    // This only impacts accesses within Starnix. Most Fuchsia programs are not expected to maintain
    // access times. If the file handle is transferred out of Starnix, there may be inconsistencies.
    pub pending_time_access_update: bool,
}

impl FsNodeInfo {
    pub fn new(mode: FileMode, owner: FsCred) -> Self {
        let now = utc::utc_now();
        Self {
            mode,
            link_count: if mode.is_dir() { 2 } else { 1 },
            uid: owner.uid,
            gid: owner.gid,
            blksize: DEFAULT_BYTES_PER_BLOCK,
            time_status_change: now,
            time_access: now,
            time_modify: now,
            ..Default::default()
        }
    }

    pub fn storage_size(&self) -> usize {
        self.blocks.saturating_mul(DEFAULT_BYTES_PER_BLOCK)
    }

    pub fn chmod(&mut self, mode: FileMode) {
        self.mode = (self.mode & !FileMode::PERMISSIONS) | (mode & FileMode::PERMISSIONS);
    }

    pub fn chown(&mut self, owner: Option<uid_t>, group: Option<gid_t>) {
        if let Some(owner) = owner {
            self.uid = owner;
        }
        if let Some(group) = group {
            self.gid = group;
        }
        // From <https://man7.org/linux/man-pages/man2/chown.2.html>:
        //
        //   When the owner or group of an executable file is changed by an
        //   unprivileged user, the S_ISUID and S_ISGID mode bits are cleared.
        //   POSIX does not specify whether this also should happen when root
        //   does the chown(); the Linux behavior depends on the kernel version,
        //   and since Linux 2.2.13, root is treated like other users.
        self.clear_suid_and_sgid_bits();
    }

    fn clear_sgid_bit(&mut self) {
        // If the group execute bit is not set, the setgid bit actually indicates mandatory
        // locking and should not be cleared.
        if self.mode.intersects(FileMode::IXGRP) {
            self.mode &= !FileMode::ISGID;
        }
    }

    pub fn has_suid_or_sgid_bits(&self) -> bool {
        // ISGID is only considered as setgid bit if IXGRP is present.
        self.mode.is_reg()
            && (self.mode.contains(FileMode::ISUID)
                || self.mode.contains(FileMode::ISGID | FileMode::IXGRP))
    }

    fn clear_suid_and_sgid_bits(&mut self) {
        // Clear the setuid and setgid bits if the file is executable and a regular file.
        if self.mode.is_reg() {
            self.mode &= !FileMode::ISUID;
            self.clear_sgid_bit();
        }
    }

    pub fn cred(&self) -> FsCred {
        FsCred { uid: self.uid, gid: self.gid }
    }
}

#[derive(Default)]
struct FlockInfo {
    /// Whether the node is currently locked. The meaning of the different values are:
    /// - `None`: The node is not locked.
    /// - `Some(false)`: The node is locked non exclusively.
    /// - `Some(true)`: The node is locked exclusively.
    locked_exclusive: Option<bool>,
    /// The FileObject that hold the lock.
    locking_handles: Vec<WeakFileHandle>,
    /// The queue to notify process waiting on the lock.
    wait_queue: WaitQueue,
}

impl FlockInfo {
    /// Removes all file handle not holding `predicate` from the list of object holding the lock. If
    /// this empties the list, unlocks the node and notifies all waiting processes.
    pub fn retain<F>(&mut self, predicate: F)
    where
        F: Fn(&FileObject) -> bool,
    {
        if !self.locking_handles.is_empty() {
            self.locking_handles
                .retain(|w| if let Some(fh) = w.upgrade() { predicate(&fh) } else { false });
            if self.locking_handles.is_empty() {
                self.locked_exclusive = None;
                self.wait_queue.notify_all();
            }
        }
    }
}

/// `st_blksize` is measured in units of 512 bytes.
pub const DEFAULT_BYTES_PER_BLOCK: usize = 512;

pub struct FlockOperation {
    operation: u32,
}

impl FlockOperation {
    pub fn from_flags(operation: u32) -> Result<Self, Errno> {
        if operation & !(LOCK_SH | LOCK_EX | LOCK_UN | LOCK_NB) != 0 {
            return error!(EINVAL);
        }
        if [LOCK_SH, LOCK_EX, LOCK_UN].iter().filter(|&&o| operation & o == o).count() != 1 {
            return error!(EINVAL);
        }
        Ok(Self { operation })
    }

    pub fn is_unlock(&self) -> bool {
        self.operation & LOCK_UN > 0
    }

    pub fn is_lock_exclusive(&self) -> bool {
        self.operation & LOCK_EX > 0
    }

    pub fn is_blocking(&self) -> bool {
        self.operation & LOCK_NB == 0
    }
}

impl FileObject {
    /// Advisory locking.
    ///
    /// See flock(2).
    pub fn flock(
        &self,
        current_task: &CurrentTask,
        operation: FlockOperation,
    ) -> Result<(), Errno> {
        if self.flags().contains(OpenFlags::PATH) {
            return error!(EBADF);
        }
        security::check_file_lock_access(current_task, self)?;
        loop {
            let mut flock_info = self.name.entry.node.ensure_rare_data().flock_info.lock();
            if operation.is_unlock() {
                flock_info.retain(|fh| !std::ptr::eq(fh, self));
                return Ok(());
            }
            // Operation is a locking operation.
            // 1. File is not locked
            if flock_info.locked_exclusive.is_none() {
                flock_info.locked_exclusive = Some(operation.is_lock_exclusive());
                flock_info.locking_handles.push(self.weak_handle().clone());
                return Ok(());
            }

            let file_lock_is_exclusive = flock_info.locked_exclusive == Some(true);
            let fd_has_lock = flock_info
                .locking_handles
                .iter()
                .find_map(|w| {
                    w.upgrade().and_then(|fh| {
                        if std::ptr::eq(&fh as &FileObject, self) { Some(()) } else { None }
                    })
                })
                .is_some();

            // 2. File is locked, but fd already have a lock
            if fd_has_lock {
                if operation.is_lock_exclusive() == file_lock_is_exclusive {
                    // Correct lock is already held, return.
                    return Ok(());
                } else {
                    // Incorrect lock is held. Release the lock and loop back to try to reacquire
                    // it. flock doesn't guarantee atomic lock type switching.
                    flock_info.retain(|fh| !std::ptr::eq(fh, self));
                    continue;
                }
            }

            // 3. File is locked, and fd doesn't have a lock.
            if !file_lock_is_exclusive && !operation.is_lock_exclusive() {
                // The lock is not exclusive, let's grab it.
                flock_info.locking_handles.push(self.weak_handle().clone());
                return Ok(());
            }

            // 4. The operation cannot be done at this time.
            if !operation.is_blocking() {
                return error!(EAGAIN);
            }

            // Register a waiter to be notified when the lock is released. Release the lock on
            // FlockInfo, and wait.
            let waiter = Waiter::new();
            flock_info.wait_queue.wait_async(&waiter);
            std::mem::drop(flock_info);
            waiter.wait(current_task)?;
        }
    }
}

// The inner mod is required because bitflags cannot pass the attribute through to the single
// variant, and attributes cannot be applied to macro invocations.
mod inner_flags {
    // Part of the code for the AT_STATX_SYNC_AS_STAT case that's produced by the macro triggers the
    // lint, but as a whole, the produced code is still correct.
    #![allow(clippy::bad_bit_mask)] // TODO(b/303500202) Remove once addressed in bitflags.
    use super::{bitflags, uapi};

    bitflags! {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct StatxFlags: u32 {
            const AT_SYMLINK_NOFOLLOW = uapi::AT_SYMLINK_NOFOLLOW;
            const AT_EMPTY_PATH = uapi::AT_EMPTY_PATH;
            const AT_NO_AUTOMOUNT = uapi::AT_NO_AUTOMOUNT;
            const AT_STATX_SYNC_AS_STAT = uapi::AT_STATX_SYNC_AS_STAT;
            const AT_STATX_FORCE_SYNC = uapi::AT_STATX_FORCE_SYNC;
            const AT_STATX_DONT_SYNC = uapi::AT_STATX_DONT_SYNC;
            const STATX_ATTR_VERITY = uapi::STATX_ATTR_VERITY;
        }
    }
}

pub use inner_flags::StatxFlags;

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum UnlinkKind {
    /// Unlink a directory.
    Directory,

    /// Unlink a non-directory.
    NonDirectory,
}

#[derive(Debug)]
pub enum SymlinkTarget {
    Path(FsString),
    Node(NamespaceNode),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum XattrOp {
    /// Set the value of the extended attribute regardless of whether it exists.
    Set,
    /// Create a new extended attribute. Fail if it already exists.
    Create,
    /// Replace the value of the extended attribute. Fail if it doesn't exist.
    Replace,
}

impl XattrOp {
    pub fn into_flags(self) -> u32 {
        match self {
            Self::Set => 0,
            Self::Create => uapi::XATTR_CREATE,
            Self::Replace => uapi::XATTR_REPLACE,
        }
    }
}

/// Returns a value, or the size required to contains it.
#[derive(Clone, Debug, PartialEq)]
pub enum ValueOrSize<T> {
    Value(T),
    Size(usize),
}

impl<T> ValueOrSize<T> {
    pub fn map<F, U>(self, f: F) -> ValueOrSize<U>
    where
        F: FnOnce(T) -> U,
    {
        match self {
            Self::Size(s) => ValueOrSize::Size(s),
            Self::Value(v) => ValueOrSize::Value(f(v)),
        }
    }

    #[cfg(test)]
    pub fn unwrap(self) -> T {
        match self {
            Self::Size(_) => panic!("Unwrap ValueOrSize that is a Size"),
            Self::Value(v) => v,
        }
    }
}

impl<T> From<T> for ValueOrSize<T> {
    fn from(t: T) -> Self {
        Self::Value(t)
    }
}

#[derive(Copy, Clone, Eq, PartialEq, Debug)]
pub enum FallocMode {
    Allocate { keep_size: bool },
    PunchHole,
    Collapse,
    Zero { keep_size: bool },
    InsertRange,
    UnshareRange,
}

impl FallocMode {
    pub fn from_bits(mode: u32) -> Option<Self> {
        // `fallocate()` allows only the following values for `mode`.
        if mode == 0 {
            Some(Self::Allocate { keep_size: false })
        } else if mode == FALLOC_FL_KEEP_SIZE {
            Some(Self::Allocate { keep_size: true })
        } else if mode == FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE {
            Some(Self::PunchHole)
        } else if mode == FALLOC_FL_COLLAPSE_RANGE {
            Some(Self::Collapse)
        } else if mode == FALLOC_FL_ZERO_RANGE {
            Some(Self::Zero { keep_size: false })
        } else if mode == FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE {
            Some(Self::Zero { keep_size: true })
        } else if mode == FALLOC_FL_INSERT_RANGE {
            Some(Self::InsertRange)
        } else if mode == FALLOC_FL_UNSHARE_RANGE {
            Some(Self::UnshareRange)
        } else {
            None
        }
    }

    /// Converts this mode back into `FALLOC_FL_*` bitflags.
    pub fn into_bits(self) -> u32 {
        match self {
            Self::Allocate { keep_size: false } => 0,
            Self::Allocate { keep_size: true } => FALLOC_FL_KEEP_SIZE,
            Self::PunchHole => FALLOC_FL_PUNCH_HOLE | FALLOC_FL_KEEP_SIZE,
            Self::Collapse => FALLOC_FL_COLLAPSE_RANGE,
            Self::Zero { keep_size: false } => FALLOC_FL_ZERO_RANGE,
            Self::Zero { keep_size: true } => FALLOC_FL_ZERO_RANGE | FALLOC_FL_KEEP_SIZE,
            Self::InsertRange => FALLOC_FL_INSERT_RANGE,
            Self::UnshareRange => FALLOC_FL_UNSHARE_RANGE,
        }
    }
}

pub type LookupVec<T> = SmallVec<[T; 8]>;

pub trait FsNodeOps: Send + Sync + AsAny + 'static {
    /// Delegate the access check to the node.
    ///
    /// Implementations that override this method instead of delegating to
    /// [`FsNode::default_check_access_impl`] must still enforce mandatory access control via
    /// [`security::fs_node_permission`] (except for `CheckAccessReason::ChangeTimestamps`, where
    /// [`FsNode::update_atime_mtime`] and [`FsNode::update_attributes`] enforce
    /// [`security::check_fs_node_setattr_access`]).
    fn check_access(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        access: security::PermissionFlags,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        reason: CheckAccessReason,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        node.default_check_access_impl(current_task, access, reason, info.read(), audit_context)
    }

    /// Build the [`DirEntryOps`] for a new [`DirEntry`] that will be associated
    /// to this node.
    fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
        Box::new(DefaultDirEntryOps)
    }

    /// Build the [`DirEntryOps`] for a new [`DirEntry`] that will be a child of
    /// this directory node.
    ///
    /// If this returns `None`, the child node's [`FsNodeOps::create_dir_entry_ops`]
    /// is used.
    fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        None
    }

    /// Build the `FileOps` for the file associated to this node.
    ///
    /// The returned FileOps will be used to create a FileObject, which might
    /// be assigned an FdNumber.
    fn create_file_ops(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno>;

    /// Finds an existing child node matching `name` within the parent directory `entry`.
    fn lookup(
        &self,
        _entry: &DirEntry,
        _current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        // The default implementation here is suitable for filesystems that have permanent entries;
        // entries that already exist will get found in the cache and shouldn't get this far.
        error!(ENOENT, format!("looking for {name}"))
    }

    /// Returns whether this node supports pipelined lookups.
    fn has_lookup_pipelined(&self) -> bool {
        false
    }

    /// Finds multiple children nodes in sequence.
    ///
    /// This can be used to pipeline lookups in filesystems that support it.
    ///
    /// Each name in `names` is looked up in the node found for the previous name, starting with
    /// `entry`, and the results are returned in the same order as `names`. Lookups stop at the
    /// first error, so fewer results than `names` may be returned, but at least one result must
    /// be returned if `names` is not empty.
    fn lookup_pipelined(
        &self,
        _entry: &DirEntry,
        _current_task: &CurrentTask,
        _names: &[&FsStr],
    ) -> LookupVec<Result<FsNodeHandle, Errno>> {
        panic!("has_lookup_pipelined should be false");
    }

    /// Create and return the given child node.
    ///
    /// The mode field of the FsNodeInfo indicates what kind of child to
    /// create.
    ///
    /// This function is never called with FileMode::IFDIR. The mkdir function
    /// is used to create directories instead.
    fn mknod(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _mode: FileMode,
        _dev: DeviceId,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno>;

    /// Create and return the given child node as a subdirectory.
    fn mkdir(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _mode: FileMode,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno>;

    /// Creates a symlink with the given `target` path.
    fn create_symlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _target: &FsStr,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno>;

    /// Creates an anonymous file.
    ///
    /// The FileMode::IFMT of the FileMode is always FileMode::IFREG.
    ///
    /// Used by O_TMPFILE.
    fn create_tmpfile(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _mode: FileMode,
        _owner: FsCred,
    ) -> Result<FsNodeHandle, Errno> {
        error!(EOPNOTSUPP)
    }

    /// Reads the symlink from this node.
    fn readlink(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
    ) -> Result<SymlinkTarget, Errno> {
        error!(EINVAL)
    }

    /// Create a hard link with the given name to the given child.
    fn link(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        error!(EPERM)
    }

    /// Remove the child with the given name, if the child exists.
    ///
    /// The UnlinkKind parameter indicates whether the caller intends to unlink
    /// a directory or a non-directory child.
    fn unlink(
        &self,
        node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _child: &FsNodeHandle,
    ) -> Result<(), Errno>;

    /// Acquire the necessary append lock for the operations that depend on them.
    /// Should be done before calling `fallocate` or `truncate` to avoid lock ordering issues.
    fn append_lock_read<'a>(
        &'a self,
        node: &'a FsNode,
        current_task: &CurrentTask,
    ) -> Result<AppendLockGuard<'a>, Errno> {
        return node.append_lock.read(current_task);
    }

    /// Acquire the necessary append lock for operations that need exclusive access (e.g., write append).
    fn append_lock_write<'a>(
        &'a self,
        node: &'a FsNode,
        current_task: &CurrentTask,
    ) -> Result<AppendLockWriteGuard<'a>, Errno> {
        return node.append_lock.write(current_task);
    }

    /// Performs filesystem-specific access checks before `current_task` updates attributes
    /// indicated by `has` on `node` (including size changes via truncation).
    ///
    /// Called by [`FsNode::check_setattr_access`] after the LSM check on `node` itself (and by
    /// [`FsNode::update_attributes`] after the caller's [`security::check_fs_node_setattr_access`]
    /// check, DAC/capability checks, and seal checks). Layered filesystems (such as OverlayFS)
    /// override this to also verify access on the underlying node before privilege bits are
    /// cleared or the operation mutates the node.
    ///
    /// When called from [`FsNode::update_attributes`], `node.info` is write-locked by the caller,
    /// so implementations must not lock `node.info`.
    ///
    /// `file` is `Some` only for `ftruncate(2)` and deferred `open(2)` `O_TRUNC` (unlike
    /// [`Self::truncate`] below, where `file` is `None` for `O_TRUNC`), and `None` for path-based
    /// updates as well as other FD-based updates such as `fchmod(2)` and `fchown(2)`. When
    /// forwarded by a layered filesystem, `file` may refer to an outer layered [`FileObject`].
    fn check_setattr_access(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _has: FsNodeAttrFlags,
        _file: Option<&FileObject>,
        _audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        Ok(())
    }

    /// Change the length of the file.
    ///
    /// `file` is `Some` for `ftruncate(2)` so filesystems like FUSE can use the open file handle.
    /// It is `None` for path-based `truncate(2)` and for `open(2)` with `O_TRUNC`.
    fn truncate(
        &self,
        _guard: &AppendLockWriteGuard<'_>,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _file: Option<&FileObject>,
        _length: u64,
    ) -> Result<(), Errno> {
        error!(EINVAL)
    }

    /// Update the supplied info with initial state (e.g. size) for the node.
    ///
    /// FsNode calls this method when created, to allow the FsNodeOps to
    /// set appropriate initial values in the FsNodeInfo.
    fn initial_info(&self, _info: &mut FsNodeInfo) {}

    /// Update node.info as needed.
    ///
    /// FsNode calls this method before converting the FsNodeInfo struct into
    /// the uapi::stat struct to give the file system a chance to update this data
    /// before it is used by clients.
    ///
    /// File systems that keep the FsNodeInfo up-to-date do not need to
    /// override this function.
    ///
    /// Implementations must preserve `info.mode.fmt()` (`FileMode::IFMT`) after
    /// node creation; violating this triggers a debug assertion in
    /// [`FsNode::fetch_and_refresh_info_with_flags`].
    ///
    /// Return a read guard for the updated information.
    fn fetch_and_refresh_info<'a>(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        info: &'a DynamicLockDepRwLock<FsNodeInfo>,
        _flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'a, FsNodeInfo>, Errno> {
        Ok(info.read())
    }

    /// Syncs cached data to persistent storage.
    fn sync(&self, _node: &FsNode, _current_task: &CurrentTask) -> Result<(), Errno> {
        Ok(())
    }

    /// Update node attributes persistently.
    ///
    /// Invoked by [`FsNode::update_attributes`] while holding `node.info.write()`. During
    /// privilege revocation in `chown` and `set_attributes`, [`Self::get_xattr`] and
    /// [`Self::remove_xattr`] are also called under that lock, so implementations must not lock
    /// `node.info`. `info` holds the proposed new attributes to persist, and `info_write_proof`
    /// proves exclusive write access to the node's `FsNodeInfo` lock (for updating
    /// [`starnix_sync::LockGuarded`] fields guarded by `FsNodeInfo`).
    ///
    /// Implementations must enforce prerequisites for attribute changes (for example,
    /// enabling casefold on a non-empty directory must return [`ENOTEMPTY`]).
    fn update_attributes(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _info: &FsNodeInfo,
        _has: FsNodeAttrFlags,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> Result<(), Errno> {
        Ok(())
    }

    /// Pre-check invoked before validating or applying attribute updates in
    /// [`FsNode::update_attributes`] and [`FsNode::update_atime_mtime`] (for example, to reject
    /// updates on a bad FUSE inode with `EIO` even when no cached attribute fields change or
    /// permission checks would fail).
    ///
    /// Callers may invoke this either while holding the `FsNode::info` write lock (as in
    /// [`FsNode::update_attributes`]) or without holding `FsNode::info` (as in
    /// [`FsNode::update_atime_mtime`]), so implementations must not lock `node.info`.
    fn validate_update_attributes(&self) -> Result<(), Errno> {
        Ok(())
    }

    /// Record an access-time update for `node`.
    ///
    /// Invoked from [`NamespaceNode::update_atime`] when the mount is neither `NOATIME` nor
    /// `RDONLY`. `node.info` is not held, though callers (such as `getdents*`, `read_dirents`,
    /// and `LoopDeviceFile::read`) may hold `FileObjectOffset` (which precedes
    /// `FuseFsNodeInfoLevel`, `FsNodeInfoRecursiveLevel`, and `FsNodeInfoLevel`).
    ///
    /// The default implementation calls [`FsNode::default_update_atime`]; stacking filesystems
    /// (such as overlayfs) may override this to forward the update directly to an underlying node.
    fn update_atime(&self, node: &FsNode) {
        node.default_update_atime();
    }

    /// Records a status-change-time update on `info`.
    ///
    /// Invoked from [`FsNode::update_ctime`] and [`FsNode::update_attributes`] when
    /// `!node.fs_manages_timestamps()`, while holding `node.info.write()` (so implementations must
    /// not lock `node.info`).
    ///
    /// The default implementation advances `info.time_status_change` strictly past its current
    /// value using [`FsNode::advance_ctime`]; stacking filesystems (such as overlayfs) may
    /// override this to mirror an underlying node's updated `time_status_change` instead of
    /// sampling the clock a second time.
    fn update_ctime(&self, info: &mut FsNodeInfo) {
        info.time_status_change = FsNode::advance_ctime(info.time_status_change);
    }

    /// Get an extended attribute on the node.
    ///
    /// An implementation can systematically return a value. Otherwise, if `max_size` is 0, it can
    /// instead return the size of the attribute, and can return an ERANGE error if max_size is not
    /// 0, and lesser than the required size.
    ///
    /// May be invoked while holding `node.info.write()` (for example, during privilege revocation
    /// in `chown`), so implementations must not lock `node.info`.
    fn get_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        error!(ENOTSUP)
    }

    /// Set an extended attribute on the node.
    fn set_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
        _value: &[u8],
        _op: XattrOp,
    ) -> Result<(), Errno> {
        error!(ENOTSUP)
    }

    /// Removes an extended attribute on the node.
    ///
    /// May be invoked while holding `node.info.write()` (for example, during privilege revocation
    /// in `chown`), so implementations must not lock `node.info`.
    fn remove_xattr(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _name: &FsStr,
    ) -> Result<(), Errno> {
        error!(ENOTSUP)
    }

    /// An implementation can systematically return a value. Otherwise, if `max_size` is 0, it can
    /// instead return the size of the 0 separated string needed to represent the value, and can
    /// return an ERANGE error if max_size is not 0, and lesser than the required size.
    fn list_xattrs(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        error!(ENOTSUP)
    }

    /// Returns how the VFS should cache POSIX.1e ACLs on this node.
    ///
    /// Both this policy and [`crate::vfs::FileSystemOps::supports_posix_acl`] must remain constant
    /// for the node's lifetime: [`FsNode::new_internal`] snapshots them into [`FsNodeFlags`] once
    /// at creation, while [`FsNode::forget_cached_posix_acls`] and [`FsNode::apply_posix_acl_op`]
    /// re-query them later.
    ///
    /// Ignored unless [`crate::vfs::FileSystemOps::supports_posix_acl`] returns `true` for the
    /// owning filesystem.
    fn posix_acl_cache_policy(&self) -> PosixAclCachePolicy {
        PosixAclCachePolicy::Cached
    }

    /// Reads the POSIX.1e ACL of `kind` from backing storage.
    ///
    /// Never called for [`PosixAclCachePolicy::InMemory`], [`FsNodeFlags::IS_PRIVATE`] nodes,
    /// symlinks, non-directory [`PosixAclKind::Default`], or filesystems where
    /// `supports_posix_acl()` is `false`.
    fn get_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        error!(ENOTSUP)
    }

    /// Reads the POSIX.1e ACL of `kind` for user-facing `getxattr(2)` requests.
    ///
    /// Defaults to [`Self::get_posix_acl`], short-circuiting to `Ok(None)` when
    /// `kind == PosixAclKind::Default && !node.is_dir()`. Stacked
    /// [`PosixAclCachePolicy::Uncached`] filesystems with mounter credentials (such as OverlayFs)
    /// may override this hook (and may be called with [`PosixAclKind::Default`] on
    /// non-directories) to enforce backing-node `getxattr` LSM checks without requiring mounter
    /// `getattr` during internal discretionary access checks.
    fn get_posix_acl_for_xattr(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        if kind == PosixAclKind::Default && !node.is_dir() {
            return Ok(None);
        }
        self.get_posix_acl(node, current_task, kind)
    }

    /// Persists a POSIX.1e ACL mutation of `kind` to backing storage.
    ///
    /// Never called for [`PosixAclCachePolicy::InMemory`], [`FsNodeFlags::IS_PRIVATE`] nodes,
    /// symlinks, non-directory [`PosixAclKind::Default`], or filesystems where
    /// `supports_posix_acl()` is `false`.
    fn set_posix_acl(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _kind: PosixAclKind,
        _op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        error!(ENOTSUP)
    }

    /// Called when the FsNode is freed by the Kernel.
    fn forget(
        self: Box<Self>,
        _current_task: &CurrentTask,
        _info: FsNodeInfo,
    ) -> Result<(), Errno> {
        Ok(())
    }

    ////////////////////
    // FS-Verity operations

    /// Marks that FS-Verity is being built. Writes fsverity descriptor and merkle tree, the latter
    /// computed by the filesystem.
    /// This should ensure there are no writable file handles. Returns EEXIST if the file was
    /// already fsverity-enabled. Returns EBUSY if this ioctl was already running on this file.
    fn enable_fsverity(
        &self,
        _node: &FsNode,
        _current_task: &CurrentTask,
        _descriptor: &fsverity_descriptor,
    ) -> Result<(), Errno> {
        error!(ENOTSUP)
    }

    /// Read fsverity descriptor, if the node is fsverity-enabled. Else returns ENODATA.
    fn get_fsverity_descriptor(&self, _log_blocksize: u8) -> Result<fsverity_descriptor, Errno> {
        error!(ENOTSUP)
    }

    /// The key used to identify this node in the file system's node cache.
    ///
    /// For many file systems, this will be the same as the inode number. However, some file
    /// systems, such as FUSE, sometimes use different `node_key` and inode numbers.
    fn node_key(&self, node: &FsNode) -> ino_t {
        node.ino
    }

    /// Returns the size of the file.
    fn get_size(&self, node: &FsNode, current_task: &CurrentTask) -> Result<usize, Errno> {
        let info = node.fetch_and_refresh_info(current_task)?;
        Ok(info.size.try_into().map_err(|_| errno!(EINVAL))?)
    }
}

impl<T> From<T> for Box<dyn FsNodeOps>
where
    T: FsNodeOps,
{
    fn from(ops: T) -> Box<dyn FsNodeOps> {
        Box::new(ops)
    }
}

/// Implements [`FsNodeOps`] methods in a way that makes sense for symlinks.
/// You must implement [`FsNodeOps::readlink`].
#[macro_export]
macro_rules! fs_node_impl_symlink {
    () => {
        $crate::vfs::fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            node: &$crate::vfs::FsNode,
            _current_task: &CurrentTask,
            _flags: starnix_uapi::open_flags::OpenFlags,
        ) -> Result<Box<dyn $crate::vfs::FileOps>, starnix_uapi::errors::Errno> {
            assert!(node.is_lnk());
            unreachable!("Symlink nodes cannot be opened.");
        }
    };
}

#[macro_export]
macro_rules! fs_node_impl_dir_readonly_ops {
    () => {
        fn mkdir(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            name: &$crate::vfs::FsStr,
            _mode: starnix_uapi::file_mode::FileMode,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EROFS, format!("mkdir failed: {:?}", name))
        }

        fn mknod(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            name: &$crate::vfs::FsStr,
            _mode: starnix_uapi::file_mode::FileMode,
            _dev: starnix_uapi::device_id::DeviceId,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EROFS, format!("mknod failed: {:?}", name))
        }

        fn create_symlink(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            name: &$crate::vfs::FsStr,
            _target: &$crate::vfs::FsStr,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EROFS, format!("symlink failed: {:?}", name))
        }

        fn link(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            name: &$crate::vfs::FsStr,
            _child: &$crate::vfs::FsNodeHandle,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EROFS, format!("link failed: {:?}", name))
        }

        fn unlink(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            name: &$crate::vfs::FsStr,
            _child: &$crate::vfs::FsNodeHandle,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            starnix_uapi::error!(EROFS, format!("unlink failed: {:?}", name))
        }
    };
}

#[macro_export]
macro_rules! fs_node_impl_dir_readonly {
    () => {
        $crate::vfs::fs_node_impl_dir_readonly_ops!();

        fn check_access(
            &self,
            node: &$crate::vfs::FsNode,
            current_task: &$crate::task::CurrentTask,
            permission_flags: $crate::security::PermissionFlags,
            info: &starnix_sync::DynamicLockDepRwLock<$crate::vfs::FsNodeInfo>,
            reason: $crate::vfs::CheckAccessReason,
            audit_context: $crate::security::Auditable<'_>,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            node.readonly_dir_check_access_impl(
                current_task,
                permission_flags,
                reason,
                info,
                audit_context,
            )
        }
    };
}

/// Trait that objects can implement if they need to handle extended attribute storage. Allows
/// delegating extended attribute operations in [`FsNodeOps`] to another object.
///
/// See [`fs_node_impl_xattr_delegate`] for usage details.
pub trait XattrStorage {
    /// Delegate for [`FsNodeOps::get_xattr`].
    fn get_xattr(&self, name: &FsStr) -> Result<Box<[u8]>, Errno>;

    /// Delegate for [`FsNodeOps::set_xattr`].
    fn set_xattr(&self, name: &FsStr, value: &[u8], op: XattrOp) -> Result<(), Errno>;

    /// Delegate for [`FsNodeOps::remove_xattr`].
    fn remove_xattr(&self, name: &FsStr) -> Result<(), Errno>;

    /// Delegate for [`FsNodeOps::list_xattrs`].
    fn list_xattrs(&self) -> Result<Vec<FsString>, Errno>;
}

/// Implements extended attribute ops for [`FsNodeOps`] by delegating to another object which
/// implements the [`XattrStorage`] trait or a similar interface. For example:
///
/// ```
/// struct Xattrs {}
///
/// impl XattrStorage for Xattrs {
///     // implement XattrStorage
/// }
///
/// struct Node {
///     xattrs: Xattrs
/// }
///
/// impl FsNodeOps for Node {
///     // Delegate extended attribute ops in FsNodeOps to self.xattrs
///     fs_node_impl_xattr_delegate!(self, self.xattrs);
///
///     // add other FsNodeOps impls here
/// }
/// ```
#[macro_export]
macro_rules! fs_node_impl_xattr_delegate {
    ($self:ident, $delegate:expr) => {
        fn get_xattr(
            &$self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            name: &$crate::vfs::FsStr,
            _size: usize,
        ) -> Result<$crate::vfs::ValueOrSize<Box<[u8]>>, starnix_uapi::errors::Errno> {
            Ok($delegate.get_xattr(name)?.into())
        }

        fn set_xattr(
            &$self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            name: &$crate::vfs::FsStr,
            value: &[u8],
            op: $crate::vfs::XattrOp,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            $delegate.set_xattr(name, value, op)
        }

        fn remove_xattr(
            &$self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            name: &$crate::vfs::FsStr,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            $delegate.remove_xattr(name)
        }

        fn list_xattrs(
            &$self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _size: usize,
        ) -> Result<$crate::vfs::ValueOrSize<Vec<$crate::vfs::FsString>>, starnix_uapi::errors::Errno> {
            Ok($delegate.list_xattrs()?.into())
        }
    };
}

/// Stubs out [`FsNodeOps`] methods that only apply to directories.
#[macro_export]
macro_rules! fs_node_impl_not_dir {
    () => {
        fn lookup(
            &self,
            _entry: &$crate::vfs::DirEntry,
            _current_task: &$crate::task::CurrentTask,
            _name: &$crate::vfs::FsStr,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ENOTDIR)
        }

        fn mknod(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            _name: &$crate::vfs::FsStr,
            _mode: starnix_uapi::file_mode::FileMode,
            _dev: starnix_uapi::device_id::DeviceId,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ENOTDIR)
        }

        fn mkdir(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            _name: &$crate::vfs::FsStr,
            _mode: starnix_uapi::file_mode::FileMode,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ENOTDIR)
        }

        fn create_symlink(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            _name: &$crate::vfs::FsStr,
            _target: &$crate::vfs::FsStr,
            _owner: starnix_uapi::auth::FsCred,
        ) -> Result<$crate::vfs::FsNodeHandle, starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ENOTDIR)
        }

        fn unlink(
            &self,
            _node: &$crate::vfs::FsNode,
            _current_task: &$crate::task::CurrentTask,
            _name: &$crate::vfs::FsStr,
            _child: &$crate::vfs::FsNodeHandle,
        ) -> Result<(), starnix_uapi::errors::Errno> {
            starnix_uapi::error!(ENOTDIR)
        }
    };
}

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TimeUpdateType {
    Now,
    Omit,
    Time(UtcInstant),
}

/// POSIX attribute updates passed to [`FsNode::set_attributes`].
///
/// Use `None` to leave an attribute unchanged; `owner: Some(u32::MAX)` and `group: Some(u32::MAX)`
/// are rejected with `EINVAL`. If `mode` is `Some(_)`, only [`FileMode::PERMISSIONS`] bits are
/// updated and the node's [`FileMode::IFMT`] file-type bits are preserved.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
pub struct FsNodeAttributesUpdate {
    pub owner: Option<uid_t>,
    pub group: Option<gid_t>,
    pub mode: Option<FileMode>,
    pub atime: Option<UtcInstant>,
    pub mtime: Option<UtcInstant>,
}

// Public re-export of macros allows them to be used like regular rust items.
pub use fs_node_impl_dir_readonly;
pub use fs_node_impl_dir_readonly_ops;
pub use fs_node_impl_not_dir;
pub use fs_node_impl_symlink;
pub use fs_node_impl_xattr_delegate;

pub struct SpecialNode;

impl FsNodeOps for SpecialNode {
    fs_node_impl_not_dir!();

    fn create_file_ops(
        &self,
        node: &FsNode,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        assert!(node.is_fifo(), "Only FIFO special nodes can create file ops.");
        Pipe::open(current_task, node.fifo(current_task), flags)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum CallerSetattrCheck {
    Required,
    AlreadyChecked,
}

impl FsNode {
    /// Returns true if the `fs_node` is private to the `Kernel`/`FileSystem`, in which
    /// case both MAC and DAC checks should be skipped.
    pub fn is_private(&self) -> bool {
        self.flags.load(Ordering::Relaxed).contains(FsNodeFlags::IS_PRIVATE)
    }

    /// Create a node without inserting it into the FileSystem node cache.
    ///
    /// This is usually not what you want!
    /// Only use if you're also using get_or_create_node, like ext4.
    pub fn new_uncached(
        ino: ino_t,
        ops: impl Into<Box<dyn FsNodeOps>>,
        fs: &FileSystemHandle,
        info: FsNodeInfo,
        flags: FsNodeFlags,
    ) -> FsNodeHandle {
        let ops = ops.into();
        FsNodeHandle::new(Self::new_internal(ino, ops, fs, info, flags).into())
    }

    fn new_internal(
        ino: ino_t,
        ops: Box<dyn FsNodeOps>,
        fs: &FileSystemHandle,
        info: FsNodeInfo,
        mut flags: FsNodeFlags,
    ) -> Self {
        // Allow the FsNodeOps to populate initial info.
        let mut info = info;
        ops.initial_info(&mut info);

        // From <https://man7.org/linux/man-pages/man3/write.3p.html>:
        //
        //   If the file is a regular file, the S_ISUID and S_ISGID bits of the file
        //   mode may be cleared.
        //
        // From <https://man7.org/linux/man-pages/man7/capabilities.7.html>:
        //
        //   Since Linux 2.6.24, the kernel supports associating capability sets with
        //   an executable file using setcap(8).  The file capability sets are stored
        //   in an extended attribute (see setxattr(2) and xattr(7)) named
        //   security.capability.
        //
        // Non-regular and kernel-private nodes never have privileges to clear, whereas
        // regular files start without `HAS_NO_PRIVILEGES` unless the caller knows that no
        // capability extended attributes exist on the node.
        if !info.mode.is_reg() || flags.contains(FsNodeFlags::IS_PRIVATE) {
            flags |= FsNodeFlags::HAS_NO_PRIVILEGES;
        } else if info.has_suid_or_sgid_bits() {
            flags.remove(FsNodeFlags::HAS_NO_PRIVILEGES);
        }

        flags.remove(
            FsNodeFlags::NO_ACCESS_ACL
                | FsNodeFlags::NO_DEFAULT_ACL
                | FsNodeFlags::HAS_POSIX_ACL_CACHE
                | FsNodeFlags::DONT_CACHE_POSIX_ACL
                | FsNodeFlags::IS_DEAD_DIR,
        );
        if !fs.supports_posix_acl() || flags.contains(FsNodeFlags::IS_PRIVATE) || info.mode.is_lnk()
        {
            flags |= FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL;
        } else {
            match ops.posix_acl_cache_policy() {
                PosixAclCachePolicy::InMemory => {
                    flags |= FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL;
                }
                PosixAclCachePolicy::Uncached => {
                    flags |= FsNodeFlags::DONT_CACHE_POSIX_ACL;
                    if !info.mode.is_dir() {
                        flags |= FsNodeFlags::NO_DEFAULT_ACL;
                    }
                }
                PosixAclCachePolicy::Cached => {
                    if !info.mode.is_dir() {
                        flags |= FsNodeFlags::NO_DEFAULT_ACL;
                    }
                }
            }
        }

        let file_type = info.mode.fmt();
        let is_blk = file_type.is_blk();
        let fs_lockdep_type = fs.fs_lockdep_type();
        let info_lock = match fs_lockdep_type {
            FsLockDepType::Normal => DynamicLockDepRwLock::new::<FsNodeInfoLevel>(info),
            FsLockDepType::Fuse => DynamicLockDepRwLock::new::<FuseFsNodeInfoLevel>(info),
            FsLockDepType::Recursive => DynamicLockDepRwLock::new::<FsNodeInfoRecursiveLevel>(info),
        };
        let append_lock = if is_blk {
            DynamicRwQueue::new::<BlockDeviceFsNodeAppendLevel>()
        } else {
            match fs_lockdep_type {
                FsLockDepType::Normal => DynamicRwQueue::new::<FsNodeAppend>(),
                FsLockDepType::Fuse => DynamicRwQueue::new::<FuseFsNodeAppendLevel>(),
                FsLockDepType::Recursive => DynamicRwQueue::new::<FsNodeAppendRecursive>(),
            }
        };

        Self {
            ino,
            flags: flags.into(),
            timestamp_policy: fs.timestamp_policy(),
            file_type,
            ops,
            fs: Arc::downgrade(fs),
            info: info_lock,
            append_lock,
            rare_data: Default::default(),
            write_guard_state: Default::default(),
            fsverity: Default::default(),
            canonical_dir_entry: Default::default(),
            security_state: Default::default(),
        }
    }

    pub fn fs(&self) -> FileSystemHandle {
        self.fs.upgrade().expect("FileSystem did not live long enough")
    }

    pub fn try_fs(&self) -> Option<FileSystemHandle> {
        self.fs.upgrade()
    }

    /// Returns true if `self` and `other` belong to the same `FileSystem` without upgrading
    /// either `Weak<FileSystem>`.
    #[inline]
    pub fn same_fs(&self, other: &FsNode) -> bool {
        Weak::ptr_eq(&self.fs, &other.fs)
    }

    pub fn ops(&self) -> &dyn FsNodeOps {
        self.ops.as_ref()
    }

    /// Returns an error if this node is encrypted and locked. Does not require
    /// fetch_and_refresh_info because FS_IOC_SET_ENCRYPTION_POLICY updates info and once a node is
    /// encrypted, it remains encrypted forever.
    pub fn fail_if_locked(
        &self,
        _current_task: &CurrentTask,
        node_info: &FsNodeInfo,
    ) -> Result<(), Errno> {
        self.unlocked_fscrypt_generation(node_info).map(|_| ())
    }

    /// Checks whether this node is unlocked and, if encrypted, returns the per-key generation
    /// assigned when the directory's wrapping key was installed in `CryptService`.
    ///
    /// Returns `Ok(None)` for unencrypted nodes without touching `CryptService`, `Ok(Some(gen))`
    /// for unlocked encrypted nodes, and `Err(ENOKEY)` if the node is encrypted and locked.
    pub(super) fn unlocked_fscrypt_generation(
        &self,
        node_info: &FsNodeInfo,
    ) -> Result<Option<u64>, Errno> {
        if let Some(policy) = node_info.encryption_policy {
            let crypt_service = self.fs().crypt_service().ok_or_else(|| errno!(ENOKEY))?;
            let generation = crypt_service
                .key_generation(EncryptionKeyId::from(policy.key_identifier))
                .ok_or_else(|| errno!(ENOKEY))?;
            return Ok(Some(generation));
        }
        Ok(None)
    }

    /// Returns true if this node was unlocked at `before` and its key has stayed present on the
    /// same generation since.
    pub(super) fn fscrypt_unlocked_since(
        &self,
        node_info: &FsNodeInfo,
        before: &Result<Option<u64>, Errno>,
    ) -> bool {
        matches!(
            before,
            Ok(gen_before) if self.unlocked_fscrypt_generation(node_info) == Ok(*gen_before)
        )
    }

    /// Returns the `FsNode`'s `FsNodeOps` as a `&T`, or `None` if the downcast fails.
    pub fn downcast_ops<T>(&self) -> Option<&T>
    where
        T: 'static,
    {
        self.ops().as_any().downcast_ref::<T>()
    }

    /// Returns the canonical live `DirEntry` for this directory node, if cached.
    pub fn canonical_dir_entry(&self) -> Option<DirEntryHandle> {
        self.canonical_dir_entry.lock().entry.upgrade()
    }

    pub fn on_file_closed(&self, file: &FileObjectState) {
        if let Some(rare_data) = self.rare_data.get() {
            let mut flock_info = rare_data.flock_info.lock();
            // This function will drop the flock from `file` because the `WeakFileHandle` for
            // `file` will no longer upgrade to an `FileHandle`.
            flock_info.retain(|_| true);
        }
        self.record_lock_release(RecordLockOwner::FileObject(file.id));
    }

    pub fn record_lock(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        cmd: RecordLockCommand,
        flock: uapi::flock,
    ) -> Result<Option<uapi::flock>, Errno> {
        self.ensure_rare_data().record_locks.lock(current_task, file, cmd, flock)
    }

    /// Release all record locks acquired by the given owner.
    pub fn record_lock_release(&self, owner: RecordLockOwner) {
        if let Some(rare_data) = self.rare_data.get() {
            rare_data.record_locks.release_locks(owner);
        }
    }

    pub fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
        self.ops().create_dir_entry_ops()
    }

    pub fn create_child_dir_entry_ops(&self) -> Option<Box<dyn DirEntryOps>> {
        self.ops().create_child_dir_entry_ops()
    }

    pub fn create_file_ops(
        &self,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<Box<dyn FileOps>, Errno> {
        self.ops().create_file_ops(self, current_task, flags)
    }

    /// Opens `self` for `namespace_node`, enforcing open-time permission checks and acquiring
    /// mount writer and [`FileWriteGuardMode::WriteFile`] reservations before calling
    /// `open_device()` or `create_file_ops()` for writable opens.
    ///
    /// Callers pass the returned guards into [`FileObject::new_with_write_guard`] so `FileObject`
    /// adopts the reservations directly without re-acquiring or failing with `ETXTBSY` / `EROFS`
    /// after `FileOps` has already been created.
    pub(in crate::vfs) fn open(
        &self,
        current_task: &CurrentTask,
        namespace_node: &NamespaceNode,
        open_check: impl Into<OpenAccessCheck>,
    ) -> Result<(Box<dyn FileOps>, Option<FileWriteGuardRef<'_>>, Option<MountWriteGuard>), Errno>
    {
        let open_check = open_check.into();
        let flags = open_check.open_flags();
        // If O_PATH is set, there is no need to create a real FileOps because
        // most file operations are disabled.
        if flags.contains(OpenFlags::PATH) {
            return Ok((Box::new(OPathOps::new()), None, None));
        }

        let access_check = open_check.access_check();
        if access_check.is_some() && flags.contains(OpenFlags::NOATIME) {
            // Per open(2), `O_NOATIME` requires the caller to own the file or hold `CAP_FOWNER`
            // on all non-`O_PATH` opens, even when `permission_flags` is empty (e.g., access mode
            // 3 / `O_ACCMODE`).
            self.check_o_noatime_allowed(current_task)?;
        }

        // Acquire the mount writer guard before `check_access` and `create_file_ops` so
        // open-time mutations (such as OverlayFS copy-up) cannot race with `MS_REMOUNT |
        // MS_RDONLY`. Special files (devices, FIFOs, sockets) do not write to the mount and may be
        // opened for writing on read-only mounts.
        let mount_write_guard = if flags.can_write() && !self.is_special() {
            namespace_node.mount.try_add_writer()?
        } else {
            None
        };

        if let Some(access_check) = access_check {
            let permission_flags = access_check.permission_flags();
            if !permission_flags.is_empty() {
                self.check_access(
                    current_task,
                    &namespace_node.mount,
                    permission_flags,
                    access_check.reason(),
                    namespace_node,
                )?;
            }
        }

        let (mode, rdev) = {
            // Don't hold the info lock while calling into open_device or self.ops().
            // TODO: The mode and rdev are immutable and shouldn't require a lock to read.
            let info = self.info();
            (info.mode, info.rdev)
        };

        match mode & FileMode::IFMT {
            FileMode::IFCHR | FileMode::IFBLK => {
                if namespace_node.mount.flags().contains(MountFlags::NODEV) {
                    return error!(EACCES);
                }
                let write_guard = self.create_write_guard_for_open(flags)?;
                let device_mode = if mode.is_chr() { DeviceMode::Char } else { DeviceMode::Block };
                let ops = current_task.kernel().open_device(
                    current_task,
                    namespace_node,
                    flags,
                    rdev,
                    device_mode,
                )?;
                Ok((ops, write_guard, mount_write_guard))
            }
            // UNIX domain sockets can't be opened.
            FileMode::IFSOCK => error!(ENXIO),
            _ => {
                let write_guard = self.create_write_guard_for_open(flags)?;
                let ops = self.create_file_ops(current_task, flags)?;
                Ok((ops, write_guard, mount_write_guard))
            }
        }
    }

    /// Creates a child node using `mode` verbatim without applying `current_task.fs().umask()` or
    /// inheriting parent default POSIX ACLs.
    ///
    /// Intended for internal creation paths (such as overlay upper-layer creation or callers that
    /// have already computed the final mode). User-facing creation paths should go through
    /// [`NamespaceNode::create_node`] or [`NamespaceNode::open_create_node`] (which delegate to
    /// `Self::create_node_with_umask`).
    pub fn create_node(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_node_via_dir_ops(
            current_task,
            mount,
            name,
            mode,
            dev,
            ChildCreationMode::Verbatim,
        )
    }

    /// Creates a child node for user-facing creation paths, inheriting any parent default POSIX
    /// ACL (suppressing `current_task.fs().umask()`) or applying `umask` when no default ACL is
    /// present.
    pub(super) fn create_node_with_umask(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_node_via_dir_ops(
            current_task,
            mount,
            name,
            mode,
            dev,
            ChildCreationMode::UmaskOrDefaultAcl,
        )
    }

    /// Creates a child socket node for `bind(2)`, applying `current_task.fs().umask()` first and
    /// then inheriting any parent default POSIX ACL on top of the umask-adjusted mode.
    ///
    /// Reserves `unix_socket` inside the internal node-creation callback immediately before
    /// `FsNodeOps::mknod` so directory write/permission checks run first while already-bound
    /// sockets fail with `EINVAL` before creating a node. Returns `EADDRINUSE` immediately if
    /// `mknod` returns a node that already has a bound socket, before privilege, POSIX ACL, or
    /// LSM creation hooks mutate the existing node.
    pub(super) fn create_node_for_bind<'a>(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: FileMode,
        socket: &'a SocketHandle,
        unix_socket: &'a UnixSocket,
    ) -> Result<(FsNodeHandle, UnixSocketBindReservation<'a>), Errno> {
        assert!(mode.is_sock(), "create_node_for_bind requires a socket file mode");
        if !self.is_dir() {
            return error!(ENOTDIR);
        }
        self.create_node_internal(
            current_task,
            mount,
            name,
            mode,
            DeviceId::NONE,
            ChildCreationMode::UmaskThenDefaultAcl,
            /* unlink_on_error = */ true,
            |dir, mode, owner| {
                let reservation = unix_socket.reserve_bind(socket)?;
                let node = dir.ops().mknod(dir, current_task, name, mode, DeviceId::NONE, owner)?;
                if node.bound_socket().is_some() {
                    return error!(EADDRINUSE);
                }
                Ok((node, reservation))
            },
        )
    }

    /// Creates a regular file node with the given `ops` and verbatim `mode` (without applying
    /// `current_task.fs().umask()` or inheriting parent default POSIX ACLs), running standard
    /// directory write/create access checks, child metadata inheritance, and LSM security
    /// initialization.
    ///
    /// Only sound for in-memory virtual filesystems that allocate node IDs internally via
    /// [`FileSystem::create_node_and_allocate_node_id`], as this bypasses `FsNodeOps::mknod`.
    ///
    /// # Panics
    ///
    /// Panics if `mode` does not have the regular file type (`FileMode::IFREG`), or if the
    /// filesystem uses externally assigned node IDs (e.g., `RemoteFs`, `OverlayFs`).
    pub(crate) fn create_file_with_ops(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        ops: impl Into<Box<dyn FsNodeOps>>,
        mode: FileMode,
    ) -> Result<FsNodeHandle, Errno> {
        assert!(mode.is_reg(), "create_file_with_ops requires a regular file mode");
        if !self.is_dir() {
            return error!(ENOTDIR);
        }
        let (node, ()) = self.create_node_internal(
            current_task,
            mount,
            name,
            mode,
            DeviceId::NONE,
            ChildCreationMode::Verbatim,
            /* unlink_on_error = */ false,
            |dir, mode, owner| {
                Ok((
                    dir.fs().create_node_and_allocate_node_id(ops, FsNodeInfo::new(mode, owner)),
                    (),
                ))
            },
        )?;
        Ok(node)
    }

    fn create_node_via_dir_ops(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
        creation_mode: ChildCreationMode,
    ) -> Result<FsNodeHandle, Errno> {
        let (node, ()) = self.create_node_internal(
            current_task,
            mount,
            name,
            mode,
            dev,
            creation_mode,
            /* unlink_on_error = */ true,
            |dir, mode, owner| {
                let node = if mode.is_dir() {
                    dir.ops().mkdir(dir, current_task, name, mode, owner)?
                } else {
                    dir.ops().mknod(dir, current_task, name, mode, dev, owner)?
                };
                Ok((node, ()))
            },
        )?;
        Ok(node)
    }

    fn create_node_internal<R>(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mut mode: FileMode,
        dev: DeviceId,
        creation_mode: ChildCreationMode,
        unlink_on_error: bool,
        make_node: impl FnOnce(&Self, FileMode, FsCred) -> Result<(FsNodeHandle, R), Errno>,
    ) -> Result<(FsNodeHandle, R), Errno> {
        assert!(
            !matches!(mode.fmt(), FileMode::EMPTY | FileMode::IFLNK),
            "create_node with missing or symlink node type"
        );

        let _mount_write_guard = mount.try_add_writer()?;
        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Name(name),
        )?;

        if mode.is_dir() {
            // Even though the man page for mknod(2) says that mknod "cannot be used to create
            // directories" in starnix the mkdir syscall (`sys_mkdirat`) ends up calling
            // create_node.
            security::check_fs_node_mkdir_access(current_task, self, mode, name)?;
        } else {
            // https://man7.org/linux/man-pages/man2/mknod.2.html says on error EPERM:
            //
            //   mode requested creation of something other than a regular
            //   file, FIFO (named pipe), or UNIX domain socket, and the
            //   caller is not privileged (Linux: does not have the
            //   CAP_MKNOD capability); also returned if the filesystem
            //   containing pathname does not support the type of node
            //   requested.
            match mode.fmt() {
                FileMode::IFREG | FileMode::IFIFO | FileMode::IFSOCK => (),
                FileMode::IFCHR if dev == DeviceId::NONE => (),
                _ => security::check_task_capable(current_task, CAP_MKNOD)?,
            }

            if mode.is_reg() {
                security::check_fs_node_create_access(current_task, self, mode, name)?;
            } else {
                security::check_fs_node_mknod_access(current_task, self, mode, name, dev)?;
            }
        }

        let (child_access_acl, child_default_acl) =
            self.prepare_child_posix_acl(current_task, &mut mode, creation_mode)?;

        // Propagate sticky bit(s) from parent directory to the child.
        let mut owner = current_task.current_fscred();
        self.update_metadata_for_child(current_task, &mut mode, &mut owner);

        let (new_node, extra) = make_node(self, mode, owner)?;

        // Newly created nodes do not have pre-existing file capabilities.
        new_node.set_has_no_privileges_if_not_suid_or_sgid();

        // Initialize inherited POSIX ACLs and allow the LSM to apply a security label to the new
        // node. If either post-create step fails, unlink any backing directory entry created via
        // `FsNodeOps::{mkdir,mknod}` before returning. Note that for stacked filesystems such as
        // `OverlayFs`, best-effort rollback via `unlink` has a known limitation if `mkdir`/`mknod`
        // overwrote an upper whiteout masking a lower entry (creating a replacement whiteout in
        // `work` can fail again on `ENOSPC` or cannot rename an `IFCHR` whiteout over a newly
        // created `IFDIR`), matching `init_new_node_security_on_create`.
        if let Err(err) = new_node
            .init_posix_acls_on_create(current_task, child_access_acl, child_default_acl)
            .and_then(|()| self.init_new_node_security_on_create(current_task, &new_node, name))
        {
            if unlink_on_error {
                let _ = self.ops().unlink(self, current_task, name, &new_node);
            }
            return Err(err);
        }

        Ok((new_node, extra))
    }

    pub fn create_symlink(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        target: &FsStr,
    ) -> Result<FsNodeHandle, Errno> {
        let _mount_write_guard = mount.try_add_writer()?;
        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Name(name),
        )?;
        security::check_fs_node_symlink_access(current_task, self, name, target)?;

        let mut mode = FileMode::IFLNK;
        let mut owner = current_task.current_fscred();
        self.update_metadata_for_child(current_task, &mut mode, &mut owner);
        let new_node = self.ops().create_symlink(self, current_task, name, target, owner)?;

        self.init_new_node_security_on_create(current_task, &new_node, name)?;

        Ok(new_node)
    }

    /// Requests that the LSM initialise a security label for the `new_node`, and optionally provide
    /// an extended attribute to write to the file to persist it.  If no LSM is enabled, no extended
    /// attribute returned, or if the filesystem does not support extended attributes, then the call
    /// returns success. All other failure modes return an `Errno` that should be early-returned.
    fn init_new_node_security_on_create(
        &self,
        current_task: &CurrentTask,
        new_node: &FsNode,
        name: &FsStr,
    ) -> Result<(), Errno> {
        if new_node.fs().name() == "overlay" {
            // OverlayFs initializes security labels on the underlying upper filesystem node during
            // creation (via `dentry_create_files_as()`), and labels the overlay `FsNode` itself via
            // `fs_node_init_with_dentry()` once its `DirEntry` is instantiated.
            return Ok(());
        }
        security::fs_node_init_on_create(current_task, &new_node, self, name)?
            .map(|xattr| {
                match new_node.ops().set_xattr(
                    &new_node,
                    current_task,
                    xattr.name,
                    &xattr.value,
                    XattrOp::Create,
                ) {
                    Err(e) => {
                        if e.code == ENOTSUP {
                            // This should only occur if a task has an "fscreate" context set, and
                            // creates a new file in a filesystem that does not support xattrs.
                            Ok(())
                        } else {
                            Err(e)
                        }
                    }
                    result => result,
                }
            })
            .unwrap_or_else(|| Ok(()))
    }

    /// Creates an anonymous temporary file using `mode` verbatim without applying
    /// `current_task.fs().umask()` or inheriting parent default POSIX ACLs.
    ///
    /// Intended for internal creation paths. User-facing `O_TMPFILE` creation paths should go
    /// through [`NamespaceNode::create_tmpfile`] (which delegates to
    /// `Self::create_tmpfile_with_umask`).
    pub fn create_tmpfile(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        mode: FileMode,
        link_behavior: FsNodeLinkBehavior,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_tmpfile_checked(
            current_task,
            mount,
            mode,
            link_behavior,
            ChildCreationMode::Verbatim,
        )
    }

    /// Creates an anonymous temporary file for user-facing `O_TMPFILE` creation paths, inheriting
    /// any parent default POSIX ACL (suppressing `current_task.fs().umask()`) or applying `umask`
    /// when no default ACL is present.
    pub(super) fn create_tmpfile_with_umask(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        mode: FileMode,
        link_behavior: FsNodeLinkBehavior,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_tmpfile_checked(
            current_task,
            mount,
            mode,
            link_behavior,
            ChildCreationMode::UmaskOrDefaultAcl,
        )
    }

    /// Creates an unlinked regular file child for a kernel-internal operation without checking
    /// directory write or search access, applying `current_task.fs().umask()`, or inheriting
    /// parent default POSIX ACLs, while still initializing the new node's security label.
    pub(super) fn create_tmpfile_internal(
        &self,
        current_task: &CurrentTask,
        mode: FileMode,
        link_behavior: FsNodeLinkBehavior,
    ) -> Result<FsNodeHandle, Errno> {
        self.create_tmpfile_unchecked(
            current_task,
            mode,
            link_behavior,
            ChildCreationMode::Verbatim,
        )
    }

    fn create_tmpfile_checked(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        mode: FileMode,
        link_behavior: FsNodeLinkBehavior,
        creation_mode: ChildCreationMode,
    ) -> Result<FsNodeHandle, Errno> {
        let _mount_write_guard = mount.try_add_writer()?;
        self.check_access(
            current_task,
            mount,
            Access::WRITE | Access::EXEC,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        )?;
        self.create_tmpfile_unchecked(current_task, mode, link_behavior, creation_mode)
    }

    fn create_tmpfile_unchecked(
        &self,
        current_task: &CurrentTask,
        mut mode: FileMode,
        link_behavior: FsNodeLinkBehavior,
        creation_mode: ChildCreationMode,
    ) -> Result<FsNodeHandle, Errno> {
        let (child_access_acl, child_default_acl) =
            self.prepare_child_posix_acl(current_task, &mut mode, creation_mode)?;
        let mut owner = current_task.current_fscred();
        self.update_metadata_for_child(current_task, &mut mode, &mut owner);
        let node = self.ops().create_tmpfile(self, current_task, mode, owner)?;
        node.set_has_no_privileges_if_not_suid_or_sgid();
        node.init_posix_acls_on_create(current_task, child_access_acl, child_default_acl)?;
        self.init_new_node_security_on_create(current_task, &node, "".into())?;
        if link_behavior == FsNodeLinkBehavior::Disallowed {
            node.ensure_rare_data().link_behavior.set(link_behavior).unwrap();
        }
        Ok(node)
    }

    // This method does not attempt to update the atime of the node.
    // Use `NamespaceNode::readlink` which checks the mount flags and updates the atime accordingly.
    pub fn readlink(&self, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        // Only symbolic links can be read, so other nodes fail before any access checks.
        if !self.is_lnk() {
            return error!(EINVAL);
        }
        // TODO: 378864856 - Is there a permission check here other than security checks?
        security::check_fs_node_read_link_access(current_task, self)?;
        self.ops().readlink(self, current_task)
    }

    pub fn link(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<FsNodeHandle, Errno> {
        let _mount_write_guard = mount.try_add_writer()?;
        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Location(std::panic::Location::caller()),
        )?;

        if child.is_dir() {
            return error!(EPERM);
        }

        if let Some(child_rare_data) = child.rare_data.get() {
            if matches!(child_rare_data.link_behavior.get(), Some(FsNodeLinkBehavior::Disallowed)) {
                return error!(ENOENT);
            }
        }

        // Check that `current_task` has permission to create the hard link. As on Linux, these
        // checks only apply when /proc/sys/fs/protected_hardlinks is enabled.
        //
        // See description of /proc/sys/fs/protected_hardlinks in
        // https://man7.org/linux/man-pages/man5/proc.5.html for details of the security
        // vulnerabilities.
        if current_task.kernel().system_limits.protected_hardlinks.load(Ordering::Relaxed) {
            let (child_uid, mode) = {
                let info = child.info();
                (info.uid, info.mode)
            };
            // Check that the filesystem UID of the calling process (`current_task`) is the same as
            // the UID of the existing file. The check can be bypassed if the calling process has
            // `CAP_FOWNER` capability.
            if child_uid != current_task.current_creds().fsuid
                && !security::is_task_capable_noaudit(current_task, CAP_FOWNER)
            {
                // Reject links to non-regular, setuid, or group-executable setgid files before
                // checking read/write access.
                if !mode.is_reg()
                    || mode.contains(FileMode::ISUID)
                    || mode.contains(FileMode::ISGID | FileMode::IXGRP)
                {
                    return error!(EPERM);
                }
                // If current_task is not the user of the existing file, it needs to have read and
                // write access to the existing file.
                child
                    .check_access(
                        current_task,
                        mount,
                        Access::READ | Access::WRITE,
                        CheckAccessReason::InternalPermissionChecks,
                        security::Auditable::Name(name),
                    )
                    .map_err(|e| {
                        // `check_access(..)` returns EACCES when the access rights doesn't match -
                        // change it to EPERM to match Linux standards.
                        if e == EACCES { errno!(EPERM) } else { e }
                    })?;
            }
        }

        security::check_fs_node_link_access(current_task, self, child)?;

        self.ops().link(self, current_task, name, child)?;
        Ok(child.clone())
    }

    /// Checks parent write access (including its LSM permission check) and sticky-bit ownership
    /// restrictions for removing `child` named `name` from this directory.
    ///
    /// Callers must have already verified search permission on `self` (when looking up `child`)
    /// and acquired a mount write guard via [`MountInfo::try_add_writer`]. Both `self`'s and
    /// `child`'s `FsNodeInfo` locks are released before returning.
    pub(super) fn check_unlink_access(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::InternalPermissionChecks,
            security::Auditable::Name(name),
        )?;
        let parent_info = self.info();
        // Safe because we acquire the parent directory lock first, and then the child lock
        // inside check_sticky_bit. This parent -> child acquisition follows the
        // hierarchical lock ordering.
        let _token = allow_subclass();
        self.check_sticky_bit(current_task, child, &parent_info)
    }

    /// Runs the unlink/rmdir LSM hook, removes `child` named `name` from this directory via
    /// [`FsNodeOps::unlink`], and updates `self`'s timestamps.
    ///
    /// Callers must hold a mount write guard from [`MountInfo::try_add_writer`], have passed
    /// [`Self::check_unlink_access`], have validated the entry type against the requested
    /// [`UnlinkKind`], and have verified that `child`'s directory entry is not a mountpoint.
    pub(super) fn unlink_checked(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        child: &FsNodeHandle,
    ) -> Result<(), Errno> {
        if child.is_dir() {
            security::check_fs_node_rmdir_access(current_task, self, child, name)?;
        } else {
            security::check_fs_node_unlink_access(current_task, self, child, name)?;
        }
        self.ops().unlink(self, current_task, name, child)?;
        self.update_ctime_mtime();
        Ok(())
    }

    /// Acquires a [`FileWriteGuardMode`] reservation on this node for the lifetime of the returned
    /// [`FileWriteGuardRef`].
    ///
    /// The internal [`FileWriteGuardState`] mutex is locked only for the duration of the counter
    /// update and is dropped before returning.
    pub fn create_write_guard(
        &self,
        mode: FileWriteGuardMode,
    ) -> Result<FileWriteGuardRef<'_>, Errno> {
        FileWriteGuardRef::new(self, mode)
    }

    /// Acquires a [`FileWriteGuardMode::WriteFile`] reservation if `flags` allow writing
    /// (excluding `O_PATH` opens).
    pub(in crate::vfs) fn create_write_guard_for_open(
        &self,
        flags: OpenFlags,
    ) -> Result<Option<FileWriteGuardRef<'_>>, Errno> {
        flags
            .can_write()
            .then(|| self.create_write_guard(FileWriteGuardMode::WriteFile))
            .transpose()
    }

    pub fn truncate(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        length: u64,
    ) -> Result<(), Errno> {
        self.truncate_with_audit(
            current_task,
            mount,
            length,
            security::Auditable::Location(std::panic::Location::caller()),
        )
    }

    pub(in crate::vfs) fn truncate_with_audit(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        length: u64,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        if self.is_dir() {
            return error!(EISDIR);
        }
        // Reject other non-regular files before `truncate_common` checks `RLIMIT_FSIZE`.
        if !self.is_reg() {
            return error!(EINVAL);
        }
        let _mount_write_guard = mount.try_add_writer()?;
        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::InternalPermissionChecks,
            audit_context,
        )?;
        if length > MAX_LFS_FILESIZE as u64 {
            return error!(EINVAL);
        }
        self.check_setattr_access(current_task, FsNodeAttrFlags::SIZE, None, audit_context)?;

        // Per `truncate(2)`:
        // "ETXTBSY: The file is an executable file that is being executed."
        //
        // Hold a `FileWriteGuardMode::WriteFile` reservation for the duration of the truncation so
        // that truncating an actively executing file fails with `ETXTBSY`, and any concurrent
        // `execve(2)` (`FileWriteGuardMode::ExecMapping`) fails with `ETXTBSY` while truncation is
        // in flight.
        // `create_write_guard` drops the `write_guard_state` mutex immediately while keeping the
        // `WriteFile` reservation active until `_write_guard` is dropped, avoiding lock-order
        // inversion or self-deadlock when filesystem truncate ops lock `write_guard_state` to check
        // seals (e.g., `check_no_seal`).
        let _write_guard = self.create_write_guard(FileWriteGuardMode::WriteFile)?;

        self.truncate_common(current_task, None, length)
    }

    /// Truncates the node to 0 bytes after `open(2)` and `security::file_open()` have succeeded.
    ///
    /// Callers must have already enforced open-time write access and `check_setattr_access()`
    /// (unless [`OpenAccessCheck::skip`] was requested). Acquires a
    /// [`FileWriteGuardMode::WriteFile`] reservation for the duration of the truncation so
    /// actively executing files fail with `ETXTBSY` even for non-writable `O_TRUNC` opens.
    pub(in crate::vfs) fn truncate_after_open(
        &self,
        current_task: &CurrentTask,
    ) -> Result<(), Errno> {
        if self.is_dir() {
            return error!(EISDIR);
        }
        // Only regular files can be truncated.
        if !self.is_reg() {
            return error!(EINVAL);
        }
        let _write_guard = self.create_write_guard(FileWriteGuardMode::WriteFile)?;
        self.truncate_common(current_task, None, 0)
    }

    /// Avoid calling this method directly. You probably want to call `FileObject::ftruncate()`
    /// which will also perform all file-descriptor based verifications.
    pub fn ftruncate(
        &self,
        current_task: &CurrentTask,
        file: &FileObject,
        length: u64,
    ) -> Result<(), Errno> {
        if !self.is_reg() {
            // Only regular files can be truncated. When truncating via a file descriptor,
            // directories also return `EINVAL` rather than `EISDIR`.
            //
            // See https://man7.org/linux/man-pages/man2/ftruncate.2.html#ERRORS
            return error!(EINVAL);
        }
        if length > MAX_LFS_FILESIZE as u64 {
            return error!(EINVAL);
        }

        // For ftruncate, we do not need to check that the file node is writable.
        //
        // The file object that calls this method must verify that the file was opened
        // with write permissions.
        //
        // This matters because a file could be opened with O_CREAT + O_RDWR + 0444 mode.
        // The file descriptor returned from such an operation can be truncated, even
        // though the file was created with a read-only mode.
        //
        // See https://man7.org/linux/man-pages/man2/ftruncate.2.html#DESCRIPTION
        // which says:
        //
        // "With ftruncate(), the file must be open for writing; with truncate(),
        // the file must be writable."

        self.check_setattr_access(
            current_task,
            FsNodeAttrFlags::SIZE,
            Some(file),
            (&file.name.entry).into(),
        )?;
        self.truncate_common(current_task, Some(file), length)
    }

    /// Checks whether `current_task` is allowed to set the attributes indicated by `has` on this
    /// node.
    ///
    /// When called from [`FsNode::update_attributes`], `self.info` is write-locked by the caller,
    /// so [`FsNodeOps::check_setattr_access`] overrides must not lock `self.info`.
    ///
    /// `file` is `Some` only for `ftruncate(2)` and deferred `open(2)` `O_TRUNC` (unlike
    /// [`FsNodeOps::truncate`], where `file` is `None` for `O_TRUNC`), and `None` for path-based
    /// updates as well as other FD-based updates such as `fchmod(2)` and `fchown(2)`. When
    /// forwarded by a layered filesystem, `file` may refer to an outer layered [`FileObject`].
    pub fn check_setattr_access(
        &self,
        current_task: &CurrentTask,
        has: FsNodeAttrFlags,
        file: Option<&FileObject>,
        audit_context: security::Auditable<'_>,
    ) -> Result<(), Errno> {
        security::check_fs_node_setattr_access(current_task, self, has, file, audit_context)?;
        self.ops().check_setattr_access(self, current_task, has, file, audit_context)
    }

    // Called by `truncate_with_audit`, `truncate_after_open`, and `ftruncate` above.
    // Callers are responsible for enforcing access checks before calling this method.
    fn truncate_common(
        &self,
        current_task: &CurrentTask,
        file: Option<&FileObject>,
        length: u64,
    ) -> Result<(), Errno> {
        if length > MAX_LFS_FILESIZE as u64 {
            return error!(EINVAL);
        }
        let guard = self.ops().append_lock_write(self, current_task)?;
        self.check_size_limit(current_task, length)?;
        self.clear_privilege_bits(current_task)?;

        self.ops().truncate(&guard, self, current_task, file, length)?;
        self.update_ctime_mtime();
        Ok(())
    }

    /// Enforces `RLIMIT_FSIZE` for an operation whose target end offset is `new_size`.
    ///
    /// Sends `SIGXFSZ` and returns `EFBIG` only when `new_size` exceeds both `RLIMIT_FSIZE` and
    /// the current file size, allowing files already above the limit to shrink. `fallocate`
    /// implementations call this after validating `mode` so unsupported modes do not raise
    /// `SIGXFSZ`. On success, returns `new_size` as a `usize`.
    pub fn check_size_limit(
        &self,
        current_task: &CurrentTask,
        new_size: u64,
    ) -> Result<usize, Errno> {
        // Read the current size last because it may require a filesystem round trip.
        if new_size > current_task.thread_group().get_rlimit(Resource::FSIZE)
            && new_size > self.get_size(current_task)? as u64
        {
            send_standard_signal(current_task, SignalInfo::kernel(SIGXFSZ));
            return error!(EFBIG);
        }
        usize::try_from(new_size).map_err(|_| errno!(EFBIG))
    }

    fn update_metadata_for_child(
        &self,
        current_task: &CurrentTask,
        mode: &mut FileMode,
        owner: &mut FsCred,
    ) {
        // The setgid bit on a directory causes the gid to be inherited by new children and the
        // setgid bit to be inherited by new child directories. See SetgidDirTest in gvisor.
        {
            let self_info = self.info();
            if self_info.mode.contains(FileMode::ISGID) {
                owner.gid = self_info.gid;
                if mode.is_dir() {
                    *mode |= FileMode::ISGID;
                }
            }
        }

        if !mode.is_dir() && mode.contains(FileMode::ISGID | FileMode::IXGRP) {
            // https://man7.org/linux/man-pages/man7/inode.7.html says:
            //
            //   For an executable file, the set-group-ID bit causes the
            //   effective group ID of a process that executes the file to change
            //   as described in execve(2).
            //
            // We need to check whether the current task has permission to create such a file.
            // See a similar check in `FsNode::chmod`.
            if !can_retain_sgid(current_task, owner.gid) {
                *mode &= !FileMode::ISGID;
            }
        }
    }

    /// Checks if O_NOATIME is allowed,
    pub fn check_o_noatime_allowed(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        // Per open(2),
        //
        //   O_NOATIME (since Linux 2.6.8)
        //      ...
        //
        //      This flag can be employed only if one of the following
        //      conditions is true:
        //
        //      *  The effective UID of the process matches the owner UID
        //         of the file.
        //
        //      *  The calling process has the CAP_FOWNER capability in
        //         its user namespace and the owner UID of the file has a
        //         mapping in the namespace.
        if current_task.current_creds().fsuid != self.info().uid {
            security::check_task_capable(current_task, CAP_FOWNER)?;
        }
        Ok(())
    }

    /// Captures a metadata snapshot and peeks the cached access ACL while holding `self.info()`.
    fn capture_access_snapshot(
        &self,
        info: &FsNodeInfo,
        needs_acl: impl FnOnce(&AccessCheckSnapshot) -> bool,
    ) -> (AccessCheckSnapshot, CachedPosixAcl) {
        let snapshot = AccessCheckSnapshot::from(info);
        let cached_acl = if needs_acl(&snapshot) {
            self.peek_cached_posix_acl(PosixAclKind::Access)
        } else {
            CachedPosixAcl::Absent
        };
        (snapshot, cached_acl)
    }

    pub fn default_check_access_impl(
        &self,
        current_task: &CurrentTask,
        permission_flags: security::PermissionFlags,
        reason: CheckAccessReason,
        info: LockDepReadGuard<'_, FsNodeInfo>,
        audit_context: Auditable<'_>,
    ) -> Result<(), Errno> {
        let fsuid = current_task.current_creds().fsuid;
        let needs_acl = |s: &AccessCheckSnapshot| {
            !permission_flags.as_access().is_empty()
                && !matches!(reason, CheckAccessReason::ChangeTimestamps { now: false })
                && s.needs_access_acl(fsuid)
        };
        let (snapshot, cached_acl) = self.capture_access_snapshot(&info, needs_acl);
        std::mem::drop(info);
        if let CheckAccessReason::ChangeTimestamps { now } = reason {
            // To set the timestamps to the current time the caller must either be the file owner,
            // hold `CAP_FOWNER`, or have discretionary write access (including `CAP_DAC_OVERRIDE`);
            // SELinux `write` is enforced once by `FsNode::update_attributes` via
            // `check_fs_node_setattr_access`.
            // To set the timestamps to other values the caller must either be the file owner or
            // hold `CAP_FOWNER` (SELinux `setattr` is enforced beforehand by
            // `FsNode::update_atime_mtime`).
            if fsuid == snapshot.uid {
                return Ok(());
            }
            let cap_result = security::check_task_capable(current_task, CAP_FOWNER);
            if cap_result.is_ok() || !now {
                return cap_result;
            }
            let (snapshot, acl) =
                self.resolve_access_posix_acl(current_task, snapshot, cached_acl, needs_acl)?;
            if fsuid == snapshot.uid {
                return Ok(());
            }
            return check_access(
                self,
                current_task,
                permission_flags,
                snapshot.uid,
                snapshot.gid,
                snapshot.mode,
                acl.as_deref(),
            );
        }
        let (snapshot, acl) =
            self.resolve_access_posix_acl(current_task, snapshot, cached_acl, needs_acl)?;
        check_access(
            self,
            current_task,
            permission_flags,
            snapshot.uid,
            snapshot.gid,
            snapshot.mode,
            acl.as_deref(),
        )?;
        security::fs_node_permission(current_task, self, permission_flags, audit_context)
    }

    /// Checks access for a read-only directory node.
    ///
    /// For `access(2)` / `faccessat(2)`, defers to DAC and LSM checks so `access(2)` reports the
    /// DAC and LSM result on writable mounts (read-only mounts already return `EROFS` in
    /// `FsNode::check_access()`). Retains the early `EROFS` rejection for mutating VFS checks
    /// (`mkdir`, `mknod`, `open(O_CREAT)`, etc.) so they fail before MAC creation checks.
    pub fn readonly_dir_check_access_impl(
        &self,
        current_task: &CurrentTask,
        permission_flags: security::PermissionFlags,
        reason: CheckAccessReason,
        info: &DynamicLockDepRwLock<FsNodeInfo>,
        audit_context: Auditable<'_>,
    ) -> Result<(), Errno> {
        // TODO(https://fxbug.dev/585101896): Linux reports EPERM or EACCES rather than EROFS for
        // mutating checks on read-only directories in writable mounts.
        if reason != CheckAccessReason::Access
            && permission_flags.as_access().contains(Access::WRITE)
        {
            return error!(EROFS, "check_access failed: read-only directory");
        }
        self.default_check_access_impl(
            current_task,
            permission_flags,
            reason,
            info.read(),
            audit_context,
        )
    }

    /// Check whether the node can be accessed in the current context with the specified access
    /// flags (read, write, or exec). Accounts for capabilities and whether the current user is the
    /// owner or is in the file's group.
    pub fn check_access<'a>(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        access: impl Into<security::PermissionFlags>,
        reason: CheckAccessReason,
        audit_context: impl Into<security::Auditable<'a>>,
    ) -> Result<(), Errno> {
        let mut permission_flags = access.into();
        if permission_flags.contains(security::PermissionFlags::WRITE)
            && let Err(err) = mount.check_readonly_filesystem()
            && !self.info().mode.is_special()
        {
            return Err(err);
        }
        if permission_flags.contains(security::PermissionFlags::EXEC)
            && let Err(err) = mount.check_noexec_filesystem()
            && !self.is_dir()
        {
            return Err(err);
        }
        if reason == CheckAccessReason::Access {
            permission_flags |= PermissionFlags::ACCESS;
        }
        self.ops().check_access(
            self,
            current_task,
            permission_flags,
            &self.info,
            reason,
            audit_context.into(),
        )
    }

    /// Applies `S_ISUID` and `S_ISGID` mode bits from a single `info` snapshot to `creds`.
    ///
    /// Re-checks discretionary execute permission under that same snapshot so a concurrent
    /// `chmod()`/`chown()` between `open_file_for_exec()` and credential calculation cannot
    /// elevate privileges on a file the caller cannot execute.
    pub(super) fn apply_suid_and_sgid(
        &self,
        current_task: &CurrentTask,
        creds: &mut Credentials,
    ) -> Result<(), Errno> {
        // See <https://man7.org/linux/man-pages/man7/inode.7.html>:
        //
        //   For an executable file, the set-group-ID bit causes the
        //   effective group ID of a process that executes the file to change
        //   as described in execve(2).  For a file that does not have the
        //   group execution bit (S_IXGRP) set, the set-group-ID bit indicates
        //   mandatory file/record locking.
        let apply_bits = |mode: FileMode| {
            (mode.contains(FileMode::ISUID), mode.contains(FileMode::ISGID | FileMode::IXGRP))
        };
        let fsuid = current_task.current_creds().fsuid;
        let needs_acl = |s: &AccessCheckSnapshot| {
            let (apply_uid, apply_gid) = apply_bits(s.mode);
            (apply_uid || apply_gid) && s.needs_access_acl(fsuid)
        };
        let (snapshot, cached_acl) = {
            let info = self.info();
            self.capture_access_snapshot(&info, needs_acl)
        };
        let (apply_uid, apply_gid) = apply_bits(snapshot.mode);
        if apply_uid || apply_gid {
            let (snapshot, acl) =
                self.resolve_access_posix_acl(current_task, snapshot, cached_acl, needs_acl)?;
            let (apply_uid, apply_gid) = apply_bits(snapshot.mode);
            if apply_uid || apply_gid {
                check_access(
                    self,
                    current_task,
                    PermissionFlags::EXEC,
                    snapshot.uid,
                    snapshot.gid,
                    snapshot.mode,
                    acl.as_deref(),
                )?;
                if apply_uid {
                    creds.euid = snapshot.uid;
                }
                if apply_gid {
                    creds.egid = snapshot.gid;
                }
            }
        }
        Ok(())
    }

    /// Check whether the stick bit, `S_ISVTX`, forbids the `current_task` from removing the given
    /// `child`. If this node has `S_ISVTX`, then either the child must be owned by the `fsuid` of
    /// `current_task` or `current_task` must have `CAP_FOWNER`.
    pub fn check_sticky_bit(
        &self,
        current_task: &CurrentTask,
        child: &FsNodeHandle,
        self_info: &FsNodeInfo,
    ) -> Result<(), Errno> {
        if self_info.mode.contains(FileMode::ISVTX)
            && child.info().uid != current_task.current_creds().fsuid
        {
            security::check_task_capable(current_task, CAP_FOWNER)?;
        }
        Ok(())
    }

    pub fn fifo(&self, current_task: &CurrentTask) -> &PipeHandle {
        assert!(self.is_fifo());
        self.ensure_rare_data().ensure_fifo(current_task)
    }

    /// Returns the UNIX domain socket bound to this node, if any.
    pub fn bound_socket(&self) -> Option<&SocketHandle> {
        if let Some(rare_data) = self.rare_data.get() { rare_data.bound_socket.get() } else { None }
    }

    /// Register the provided socket as the UNIX domain socket bound to this node.
    ///
    /// Returns `EADDRINUSE` if a socket has already been bound to this node.
    pub fn set_bound_socket(&self, socket: SocketHandle) -> Result<(), Errno> {
        self.ensure_rare_data().bound_socket.set(socket).map_err(|_| errno!(EADDRINUSE))
    }

    pub(super) fn check_no_exec_seal(
        &self,
        old_mode: FileMode,
        new_mode: FileMode,
    ) -> Result<(), Errno> {
        let exec_bits = (FileMode::IXUSR | FileMode::IXGRP | FileMode::IXOTH).bits();
        if (old_mode.bits() ^ new_mode.bits()) & exec_bits != 0 {
            let write_guard_state = self.write_guard_state.lock();
            if let Ok(seals) = write_guard_state.get_seals() {
                if seals.contains(SealFlags::NO_EXEC) {
                    return error!(EPERM);
                }
            }
        }
        Ok(())
    }

    /// Updates node attributes and persists changes via [`FsNodeOps::update_attributes`].
    ///
    /// Explicit `requested` flags are merged with flags inferred from fields mutated by `mutator`.
    /// No-op attribute updates (such as `chown(path, -1, -1)` or setting an attribute to its
    /// existing value) bypass the unchanged-`info` short-circuit only when `requested` includes at
    /// least one non-[`FsNodeAttrFlags::FORCE`] flag, ensuring they still update `ctime` (when
    /// `!self.fs_manages_timestamps()`), run access checks, and invoke [`FsNodeOps::update_attributes`].
    /// Passing [`FsNodeAttrFlags::empty`] or [`FsNodeAttrFlags::FORCE`] alone still returns early
    /// if `info` is unchanged.
    ///
    /// When `requested` is non-empty and omits [`FsNodeAttrFlags::FORCE`], the caller's
    /// [`security::check_fs_node_setattr_access`] hook runs *before* `mutator` on `requested` (so
    /// caller MAC checks precede DAC, capability, and `SealFlags::NO_EXEC` checks), while
    /// backing/layered filesystem checks ([`FsNodeOps::check_setattr_access`], such as OverlayFS
    /// mounter checks) run *after* `mutator` and `SealFlags::NO_EXEC` on the diffed flags. When
    /// `requested` is empty, both checks run after `mutator` and `SealFlags::NO_EXEC` on the
    /// diffed flags.
    ///
    /// Preconditions on `requested`:
    /// - [`FsNodeAttrFlags::SIZE`] is disallowed.
    /// - [`FsNodeAttrFlags::TIMES_NOW`] requires both [`FsNodeAttrFlags::TIME_ACCESS`] and
    ///   [`FsNodeAttrFlags::TIME_MODIFY`]; timestamp updates without `TIMES_NOW` are treated as
    ///   explicit updates requiring `setattr`.
    ///
    /// Including [`FsNodeAttrFlags::FORCE`] in `requested` bypasses
    /// [`FsNode::check_setattr_access`] (for example, during kernel-enforced privilege revocation or
    /// when forwarding an already-checked update to an underlying node).
    ///
    /// For directory-level attributes like `casefold` and `wrapping_key_id`, callers should
    /// use directory helpers (such as [`DirEntry::set_casefold`]) to synchronize child caches
    /// and directory locks.
    ///
    /// # Panics
    ///
    /// Panics if `mutator` modifies `info.time_status_change`, which is managed by this method
    /// (updated locally only when `!self.fs_manages_timestamps()`). In debug builds, also panics
    /// if `mutator` changes `info.mode.fmt()` (`FileMode::IFMT`), which is immutable after node
    /// creation.
    ///
    /// # Errors
    ///
    /// Returns `EPERM` if [`SealFlags::NO_EXEC`] forbids executable mode bits, `ENOTSUP` if
    /// [`FsNodeAttrFlags::CASEFOLD`] is set on a filesystem without casefold support, or any error
    /// returned by [`FsNodeOps::validate_update_attributes`], `mutator`,
    /// [`FsNode::check_setattr_access`], or [`FsNodeOps::update_attributes`].
    pub fn update_attributes<F>(
        &self,
        current_task: &CurrentTask,
        requested: FsNodeAttrFlags,
        mutator: F,
    ) -> Result<(), Errno>
    where
        F: FnOnce(&mut FsNodeInfo) -> Result<(), Errno>,
    {
        self.update_attributes_internal(
            current_task,
            requested,
            |_| FsNodeAttrFlags::empty(),
            /* kill_priv = */ false,
            CallerSetattrCheck::Required,
            security::Auditable::None,
            mutator,
        )
    }

    fn update_attributes_internal<P, F>(
        &self,
        current_task: &CurrentTask,
        requested: FsNodeAttrFlags,
        precheck_flags: P,
        kill_priv: bool,
        caller_check: CallerSetattrCheck,
        audit_context: security::Auditable<'_>,
        mutator: F,
    ) -> Result<(), Errno>
    where
        P: FnOnce(&FsNodeInfo) -> FsNodeAttrFlags,
        F: FnOnce(&mut FsNodeInfo) -> Result<(), Errno>,
    {
        const BOTH_TIMES: FsNodeAttrFlags =
            FsNodeAttrFlags::TIME_ACCESS.union(FsNodeAttrFlags::TIME_MODIFY);
        const CURRENT_TIME_TOUCH: FsNodeAttrFlags = BOTH_TIMES.union(FsNodeAttrFlags::TIMES_NOW);
        let requires_setattr_permission = |flags: FsNodeAttrFlags| {
            let has_explicit_time_update =
                flags.intersects(BOTH_TIMES) && !flags.contains(CURRENT_TIME_TOUCH);
            flags.intersects(
                FsNodeAttrFlags::MODE
                    | FsNodeAttrFlags::UID
                    | FsNodeAttrFlags::GID
                    | FsNodeAttrFlags::CASEFOLD,
            ) || has_explicit_time_update
        };
        debug_assert!(!requested.contains(FsNodeAttrFlags::SIZE));
        debug_assert!(
            !requested.contains(FsNodeAttrFlags::TIMES_NOW) || requested.contains(BOTH_TIMES),
            "TIMES_NOW requires both TIME_ACCESS and TIME_MODIFY"
        );
        let force = requested.contains(FsNodeAttrFlags::FORCE);
        let requested_attrs = requested.difference(FsNodeAttrFlags::FORCE);
        debug_assert!(
            !force || caller_check == CallerSetattrCheck::Required,
            "FORCE cannot be combined with CallerSetattrCheck::AlreadyChecked"
        );
        debug_assert!(
            caller_check == CallerSetattrCheck::Required || !requested_attrs.is_empty(),
            "CallerSetattrCheck::AlreadyChecked requires non-empty requested attributes"
        );

        let mut info = self.info.write();
        self.ops().validate_update_attributes()?;

        if requested_attrs.contains(FsNodeAttrFlags::CASEFOLD) && !self.fs().has_casefold_support()
        {
            return error!(ENOTSUP);
        }

        // Run the caller's `check_fs_node_setattr_access` hook before `mutator` (which evaluates
        // DAC and capability checks) and `check_no_exec_seal` to match Linux ordering so denied
        // callers fail with `EACCES` instead of `EPERM` or spurious capability AVCs, while keeping
        // backing/layered filesystem checks (`FsNodeOps::check_setattr_access`, such as OverlayFS
        // mounter checks) after caller DAC and `check_no_exec_seal` checks.
        let prechecked_flags = if force {
            None
        } else if caller_check == CallerSetattrCheck::AlreadyChecked {
            Some(requested_attrs)
        } else {
            let flags = precheck_flags(&info) | requested_attrs;
            if !flags.is_empty() {
                security::check_fs_node_setattr_access(
                    current_task,
                    self,
                    flags,
                    None,
                    audit_context,
                )?;
                Some(flags)
            } else {
                None
            }
        };

        let mut new_info = info.clone();
        mutator(&mut new_info)?;

        self.check_no_exec_seal(info.mode, new_info.mode)?;

        // `mutator`s should not update the attribute change time, which is managed by this API,
        // or the file type (`FileMode::IFMT`), which is immutable after node creation.
        assert_eq!(info.time_status_change, new_info.time_status_change);
        debug_assert_eq!(self.file_type, new_info.mode.fmt());
        if *info == new_info && requested_attrs.is_empty() {
            debug_assert!(!kill_priv);
            return Ok(());
        }

        let mut persisted = FsNodeAttrFlags::empty();
        persisted.set(FsNodeAttrFlags::TIME_MODIFY, info.time_modify != new_info.time_modify);
        persisted.set(FsNodeAttrFlags::TIME_ACCESS, info.time_access != new_info.time_access);
        persisted.set(FsNodeAttrFlags::MODE, info.mode != new_info.mode);
        persisted.set(FsNodeAttrFlags::UID, info.uid != new_info.uid);
        persisted.set(FsNodeAttrFlags::GID, info.gid != new_info.gid);
        persisted.set(FsNodeAttrFlags::RDEV, info.rdev != new_info.rdev);
        persisted.set(FsNodeAttrFlags::CASEFOLD, info.casefold != new_info.casefold);
        persisted.set(
            FsNodeAttrFlags::ENCRYPTION_POLICY,
            info.encryption_policy != new_info.encryption_policy,
        );
        persisted |= requested_attrs;
        if persisted.contains(FsNodeAttrFlags::TIME_ACCESS) {
            new_info.pending_time_access_update = false;
        }

        if persisted.contains(FsNodeAttrFlags::CASEFOLD) && !self.fs().has_casefold_support() {
            return error!(ENOTSUP);
        }
        if !force {
            let caller_checked = prechecked_flags.is_some_and(|prechecked| {
                requires_setattr_permission(prechecked) || !requires_setattr_permission(persisted)
            });
            if caller_checked {
                self.ops().check_setattr_access(
                    self,
                    current_task,
                    persisted,
                    None,
                    audit_context,
                )?;
            } else {
                self.check_setattr_access(current_task, persisted, None, audit_context)?;
            }
        }

        // Advance `time_status_change` strictly past `info.time_status_change` for
        // `FilesystemManaged` nodes so concurrent uncached ACL lookups detect same-tick ABA
        // attribute mutations without jumping to `utc::utc_now()` before the next backing refresh.
        // Unmanaged nodes update `new_info.time_status_change` via `FsNodeOps::update_ctime` after
        // `update_attributes` so stacking filesystems can mirror their upper node's timestamp.
        if self.fs_manages_timestamps() {
            new_info.time_status_change = self.next_ctime_for_mutation(info.time_status_change);
        }

        // Clear file capabilities before persisting attributes so a `killpriv` failure cannot
        // commit ownership or mode changes with file capabilities intact.
        // TODO(https://fxbug.dev/565936266): Synchronize privilege revocation and `security.*`
        // xattr mutations with attribute persistence under a dedicated per-node lock rather than
        // holding `self.info.write()` across `FsNodeOps` xattr calls.
        let privileges_checked = kill_priv && !self.has_no_privileges();
        if privileges_checked && security::fs_node_needs_killpriv(current_task, self) {
            let _ = security::fs_node_killpriv(current_task, self)?;
        }

        // Call `update_attributes(..)` if any persisted attributes (including `TIME_CHANGE`) are
        // set, so filesystems are also notified for forced `ctime` updates when no `FsNodeInfo`
        // fields changed.
        if !persisted.is_empty() {
            self.ops().update_attributes(
                self,
                current_task,
                &new_info,
                persisted,
                WriteProofToken::from(&info),
            )?;
        }

        if !self.fs_manages_timestamps() {
            self.ops().update_ctime(&mut new_info);
        }

        let perm_changed =
            (info.mode & FileMode::ALLOW_ALL) != (new_info.mode & FileMode::ALLOW_ALL);
        *info = new_info;
        if perm_changed {
            self.sync_in_memory_posix_acl_on_chmod(info.mode);
        }
        if privileges_checked && !info.has_suid_or_sgid_bits() {
            // TODO(https://fxbug.dev/565936266): Synchronize with concurrent `setxattr` calls.
            self.flags.fetch_or(FsNodeFlags::HAS_NO_PRIVILEGES, Ordering::Release);
        } else {
            self.update_has_no_privileges(&info);
        }
        Ok(())
    }

    /// Set the permissions on this FsNode to the given values.
    ///
    /// Does not change the IFMT of the node.
    pub fn chmod(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        mode: FileMode,
    ) -> Result<(), Errno> {
        let _mount_write_guard = mount.try_add_writer()?;
        self.update_attributes(
            current_task,
            FsNodeAttrFlags::MODE | FsNodeAttrFlags::TIME_CHANGE,
            |info| {
                check_owner_or_fowner(current_task, info)?;
                apply_chmod_unchecked(current_task, info, mode);
                Ok(())
            },
        )
    }

    /// Sets the owner and/or group on this FsNode.
    pub fn chown(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        owner: Option<uid_t>,
        group: Option<gid_t>,
    ) -> Result<(), Errno> {
        let _mount_write_guard = mount.try_add_writer()?;
        let mut flags = FsNodeAttrFlags::TIME_CHANGE;
        if owner.is_some() {
            flags |= FsNodeAttrFlags::UID;
        }
        if group.is_some() {
            flags |= FsNodeAttrFlags::GID;
        }
        // From <https://man7.org/linux/man-pages/man2/chown.2.html>:
        //
        //   When the owner or group of an executable file is changed (by any user),
        //   all capability sets for the file are cleared.
        self.update_attributes_internal(
            current_task,
            flags,
            |info| {
                if owner.is_none()
                    && group.is_none()
                    && info.mode.is_reg()
                    && info.mode.intersects(FileMode::ISUID | FileMode::ISGID)
                {
                    FsNodeAttrFlags::MODE
                } else {
                    FsNodeAttrFlags::empty()
                }
            },
            /* kill_priv = */ true,
            CallerSetattrCheck::Required,
            security::Auditable::None,
            |info| apply_chown(current_task, info, owner, group),
        )
    }

    /// Validates and applies a combination of POSIX attribute updates (`chown`, `chmod`, and/or
    /// explicit `utimens`) to this node.
    ///
    /// Rejects sentinel IDs (`owner == Some(u32::MAX)` or `group == Some(u32::MAX)`) with `EINVAL`
    /// before checking read-only mounts. Enforces read-only mounts, the caller's SELinux `setattr`
    /// check (including for no-op updates matching current values, evaluated before DAC/capability
    /// and seal checks), DAC/ownership and capability checks (`CAP_CHOWN`, `CAP_FOWNER`,
    /// `CAP_FSETID`), `SealFlags::NO_EXEC`, layered-filesystem access checks (such as OverlayFS
    /// mounter checks), backing filesystem persistence, and privilege bit clearing. When
    /// `update.mode` is `Some(_)`, only [`FileMode::PERMISSIONS`] bits are updated and the node's
    /// [`FileMode::IFMT`] file-type bits are preserved.
    ///
    /// Updates to `owner`, `group`, `mode`, `atime`, and `mtime` are validated and persisted
    /// together (rolling back on error), with `security.capability` cleared before persisting
    /// attributes when `owner` or `group` is specified.
    pub fn set_attributes(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        update: FsNodeAttributesUpdate,
    ) -> Result<(), Errno> {
        let FsNodeAttributesUpdate { owner, group, mode, atime, mtime } = update;
        if owner == Some(u32::MAX) || group == Some(u32::MAX) {
            return error!(EINVAL);
        }
        let _mount_write_guard = mount.try_add_writer()?;

        // Pass all explicitly requested flags to `update_attributes` so `check_setattr_access`,
        // `time_status_change`, and `FsNodeOps::update_attributes` run even for no-op updates;
        // keeping `MODE` in `requested` also ensures backing filesystems (such as FUSE or
        // RemoteFs) that clear SUID/SGID on ownership changes still receive `MODE` even when
        // `info.mode == new_info.mode` after `apply_chown` + `apply_chmod_unchecked`.
        let mut requested = FsNodeAttrFlags::empty();
        requested.set(FsNodeAttrFlags::UID, owner.is_some());
        requested.set(FsNodeAttrFlags::GID, group.is_some());
        requested.set(FsNodeAttrFlags::MODE, mode.is_some());
        requested.set(FsNodeAttrFlags::TIME_ACCESS, atime.is_some());
        requested.set(FsNodeAttrFlags::TIME_MODIFY, mtime.is_some());
        if requested.is_empty() {
            return Ok(());
        }

        let changing_owner = requested.intersects(FsNodeAttrFlags::UID | FsNodeAttrFlags::GID);
        let changing_times =
            requested.intersects(FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY);

        self.update_attributes_internal(
            current_task,
            requested,
            |_| FsNodeAttrFlags::empty(),
            /* kill_priv = */ changing_owner,
            CallerSetattrCheck::Required,
            security::Auditable::None,
            |info| {
                // Security-critical ordering: run `apply_chown` on the cloned `FsNodeInfo` before
                // `check_owner_or_fowner` and `apply_chmod_unchecked`. This prevents an owner with
                // `CAP_CHOWN` (but without `CAP_FOWNER`) from atomically chowning to another UID
                // while setting `S_ISUID`, and ensures `can_retain_sgid` checks the post-chown
                // `gid`.
                if changing_owner {
                    apply_chown(current_task, info, owner, group)?;
                }
                if mode.is_some() || changing_times {
                    check_owner_or_fowner(current_task, info)?;
                }
                if let Some(mode) = mode {
                    apply_chmod_unchecked(current_task, info, mode);
                }
                if let Some(time) = atime {
                    info.time_access = time;
                }
                if let Some(time) = mtime {
                    info.time_modify = time;
                }
                Ok(())
            },
        )
    }

    /// Forcefully change the owner and group of this node.
    ///
    /// # Safety
    ///
    /// This function skips all the security checks and just updates the owner and group. Also, does
    /// not check if the filesystem is read-only and does not update the attribute change time.
    ///
    /// This function is used to set the owner and group of /proc/pid to the credentials of the
    /// current task. Please consider carefully whether you want to use this function for another
    /// purpose.
    pub unsafe fn force_chown(&self, creds: FsCred) {
        self.update_info(|info| {
            info.chown(Some(creds.uid), Some(creds.gid));
        });
    }

    /// Returns the immutable file type (`FileMode::IFMT`) of this node without taking `info`.
    #[inline]
    pub(super) fn file_type(&self) -> FileMode {
        self.file_type
    }

    /// Whether this node is a regular file.
    pub fn is_reg(&self) -> bool {
        self.file_type.is_reg()
    }

    /// Whether this node is a block device.
    pub fn is_blk(&self) -> bool {
        self.file_type.is_blk()
    }

    /// Whether this node is a directory.
    pub fn is_dir(&self) -> bool {
        self.file_type.is_dir()
    }

    /// Whether this node is a socket.
    pub fn is_sock(&self) -> bool {
        self.file_type.is_sock()
    }

    /// Whether this node is a FIFO.
    pub fn is_fifo(&self) -> bool {
        self.file_type.is_fifo()
    }

    /// Whether this node is a symbolic link.
    pub fn is_lnk(&self) -> bool {
        self.file_type.is_lnk()
    }

    /// Whether this node is a special file (device, FIFO, or socket).
    pub fn is_special(&self) -> bool {
        self.file_type.is_special()
    }

    pub fn dev(&self) -> DeviceId {
        self.fs().dev_id
    }

    pub fn stat(&self, current_task: &CurrentTask) -> Result<uapi::stat, Errno> {
        security::check_fs_node_getattr_access(current_task, self)?;

        let info = self.fetch_and_refresh_info(current_task)?;

        // Linux's `stat(2)` UAPI defines `struct stat` differently across architectures
        // (`arch/x86/include/uapi/asm/stat.h` uses `__kernel_ulong_t` for `st_*time` and
        // `__kernel_long_t` for `st_blksize`/`st_blocks`, while `include/uapi/asm-generic/stat.h`
        // uses `long` for `st_*time`/`st_blocks` and `int` for `st_blksize`). Convert via C-style
        // casts rather than fallible `TryFrom` so negative (pre-1970) `time_t` timestamps (see
        // `stat(3type)`) and full-range `u32` block sizes / `u64` block counts do not fail with
        // `EINVAL`.
        let time_to_kernel_timespec_pair = |t| {
            let timespec { tv_sec, tv_nsec } = timespec_from_time(t);
            (tv_sec as StatTimeSec, tv_nsec as uapi::c_ulong)
        };

        let (st_atime, st_atime_nsec) = time_to_kernel_timespec_pair(info.time_access);
        let (st_mtime, st_mtime_nsec) = time_to_kernel_timespec_pair(info.time_modify);
        let (st_ctime, st_ctime_nsec) = time_to_kernel_timespec_pair(info.time_status_change);

        Ok(uapi::stat {
            st_dev: self.dev().bits(),
            st_ino: self.ino,
            st_nlink: info.link_count.try_into().map_err(|_| errno!(EINVAL))?,
            st_mode: info.mode.bits(),
            st_uid: info.uid,
            st_gid: info.gid,
            st_rdev: info.rdev.bits(),
            st_size: info.size.try_into().map_err(|_| errno!(EINVAL))?,
            st_blksize: u32::try_from(info.blksize).map_err(|_| errno!(EINVAL))? as StatBlksize,
            st_blocks: info.blocks as uapi::c_long,
            st_atime,
            st_atime_nsec,
            st_mtime,
            st_mtime_nsec,
            st_ctime,
            st_ctime_nsec,
            ..Default::default()
        })
    }

    /// Returns the current size of the file.  This is inherently racy, so any caller that
    /// might want to use the value returned should hold their own locks if necessary.  For
    /// example, if using the value here to implement append (which is the case at the time
    /// of writing this comment), locks must be held to prevent the file size being changed
    /// concurrently.
    // TODO(https://fxbug.dev/454730248): This is probably the wrong way to implement O_APPEND.
    pub fn get_size(&self, current_task: &CurrentTask) -> Result<usize, Errno> {
        self.ops().get_size(self, current_task)
    }

    fn statx_timestamp_from_time(time: UtcInstant) -> statx_timestamp {
        let timespec { tv_sec, tv_nsec } = timespec_from_time(time);
        statx_timestamp { tv_sec, tv_nsec: tv_nsec as u32, ..Default::default() }
    }

    pub fn statx(
        &self,
        current_task: &CurrentTask,
        flags: StatxFlags,
        mask: u32,
    ) -> Result<statx, Errno> {
        security::check_fs_node_getattr_access(current_task, self)?;

        // Ignore mask for now and fill in all of the fields.
        let info = self.fetch_and_refresh_info_with_flags(current_task, flags)?;
        if mask & STATX__RESERVED == STATX__RESERVED {
            return error!(EINVAL);
        }

        track_stub!(TODO("https://fxbug.dev/302594110"), "statx attributes");
        let stx_mnt_id = 0;
        let mut stx_attributes = 0;
        let stx_attributes_mask = STATX_ATTR_VERITY as u64;

        if matches!(*self.fsverity.lock(), FsVerityState::FsVerity) {
            stx_attributes |= STATX_ATTR_VERITY as u64;
        }

        Ok(statx {
            stx_mask: STATX_NLINK
                | STATX_UID
                | STATX_GID
                | STATX_ATIME
                | STATX_MTIME
                | STATX_CTIME
                | STATX_INO
                | STATX_SIZE
                | STATX_BLOCKS
                | STATX_BASIC_STATS,
            stx_blksize: info.blksize.try_into().map_err(|_| errno!(EINVAL))?,
            stx_attributes,
            stx_nlink: info.link_count.try_into().map_err(|_| errno!(EINVAL))?,
            stx_uid: info.uid,
            stx_gid: info.gid,
            stx_mode: info.mode.bits().try_into().map_err(|_| errno!(EINVAL))?,
            stx_ino: self.ino,
            stx_size: info.size.try_into().map_err(|_| errno!(EINVAL))?,
            stx_blocks: info.blocks.try_into().map_err(|_| errno!(EINVAL))?,
            stx_attributes_mask,
            stx_ctime: Self::statx_timestamp_from_time(info.time_status_change),
            stx_mtime: Self::statx_timestamp_from_time(info.time_modify),
            stx_atime: Self::statx_timestamp_from_time(info.time_access),

            stx_rdev_major: info.rdev.major(),
            stx_rdev_minor: info.rdev.minor(),

            stx_dev_major: self.fs().dev_id.major(),
            stx_dev_minor: self.fs().dev_id.minor(),
            stx_mnt_id,
            ..Default::default()
        })
    }

    /// Checks whether `current_task` has capabilities required for the specified `access` to the
    /// extended attribute `name`.
    fn check_xattr_access(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        access: Access,
    ) -> Result<(), Errno> {
        assert!(access == Access::READ || access == Access::WRITE);

        let enodata_if_read =
            |e: Errno| if access == Access::READ && e.code == EPERM { errno!(ENODATA) } else { e };

        // man xattr(7) describes the different access checks applied to each extended attribute
        // namespace.
        if name.starts_with(XATTR_USER_PREFIX.to_bytes()) {
            let (mode, uid) = {
                let info = self.info();
                (info.mode, info.uid)
            };
            if !mode.is_reg() && !mode.is_dir() {
                return Err(enodata_if_read(errno!(EPERM)));
            }
            if access == Access::WRITE
                && mode.is_dir()
                && mode.contains(FileMode::ISVTX)
                && current_task.current_creds().fsuid != uid
            {
                security::check_task_capable(current_task, CAP_FOWNER)?;
            }

            self.check_access(
                current_task,
                mount,
                access,
                CheckAccessReason::InternalPermissionChecks,
                security::Auditable::Name(name),
            )?;
        } else if name.starts_with(XATTR_TRUSTED_PREFIX.to_bytes()) {
            // Trusted extended attributes require `CAP_SYS_ADMIN` to read or write.
            security::check_task_capable(current_task, CAP_SYS_ADMIN).map_err(enodata_if_read)?;
        } else if name.starts_with(XATTR_SYSTEM_PREFIX.to_bytes()) {
            // System extended attributes have attribute-specific access policy.
            // TODO: https://fxbug.dev/460734830 -  Revise how system extended attributes are
            // access-controlled.
            security::check_task_capable(current_task, CAP_SYS_ADMIN).map_err(enodata_if_read)?;
        } else if name.starts_with(XATTR_SECURITY_PREFIX.to_bytes()) {
            if access == Access::WRITE {
                // Writes require `CAP_SYS_ADMIN`, unless the LSM owning `name` specifies to skip.
                if !security::fs_node_xattr_skipcap(current_task, name) {
                    security::check_task_capable(current_task, CAP_SYS_ADMIN)
                        .map_err(enodata_if_read)?;
                }
            }
        } else {
            // Unknown prefixes still undergo discretionary access checks before
            // `validate_xattr_name` rejects the unknown namespace with ENOTSUP.
            self.check_access(
                current_task,
                mount,
                access,
                CheckAccessReason::InternalPermissionChecks,
                security::Auditable::Name(name),
            )?;
        }
        Ok(())
    }

    fn validate_xattr_name(name: &FsStr) -> Result<(), Errno> {
        for prefix in [
            XATTR_USER_PREFIX.to_bytes(),
            XATTR_TRUSTED_PREFIX.to_bytes(),
            XATTR_SYSTEM_PREFIX.to_bytes(),
            XATTR_SECURITY_PREFIX.to_bytes(),
        ] {
            if let Some(suffix) = name.strip_prefix(prefix) {
                return if suffix.is_empty() { error!(EINVAL) } else { Ok(()) };
            }
        }
        error!(ENOTSUP)
    }

    pub fn get_xattr(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        if let Some(kind) = PosixAclKind::from_xattr_name(name) {
            return self.get_posix_acl_xattr(current_task, kind, max_size);
        }

        // Perform discretionary capability & access checks appropriate to the xattr prefix.
        self.check_xattr_access(current_task, mount, name, Access::READ)?;

        // LSM access checks must be performed after discretionary checks.
        security::check_fs_node_getxattr_access(current_task, self, name)?;

        Self::validate_xattr_name(name)?;

        if name.starts_with(XATTR_SECURITY_PREFIX.to_bytes()) {
            // If the attribute is in the security.* domain then allow the LSM to handle the
            // request, or to delegate to `FsNodeOps::get_xattr()`.
            security::fs_node_getsecurity(current_task, self, name, max_size)
        } else {
            // If the attribute is outside security.*, delegate the read to the `FsNodeOps`.
            self.ops().get_xattr(self, current_task, name, max_size)
        }
    }

    pub fn set_xattr(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        value: &[u8],
        op: XattrOp,
    ) -> Result<(), Errno> {
        let _mount_write_guard = mount.try_add_writer()?;

        if let Some(kind) = PosixAclKind::from_xattr_name(name) {
            return self.set_posix_acl_xattr(current_task, kind, value, op);
        }

        // Perform discretionary capability & access checks appropriate to the xattr prefix.
        self.check_xattr_access(current_task, mount, name, Access::WRITE)?;

        // LSM access checks must be performed after discretionary checks.
        security::check_fs_node_setxattr_access(current_task, self, name, value, op)?;

        Self::validate_xattr_name(name)?;

        if name.starts_with(XATTR_SECURITY_PREFIX.to_bytes()) {
            // If the attribute is in the security.* domain then allow the LSM to handle the
            // request, or to delegate to `FsNodeOps::set_xattr()`.
            security::fs_node_setsecurity(current_task, self, name, value, op)?;
        } else {
            // If the attribute is outside security.*, delegate the write to the `FsNodeOps`.
            self.ops().set_xattr(self, current_task, name, value, op)?;
        }
        self.update_ctime();
        Ok(())
    }

    pub fn remove_xattr(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
    ) -> Result<(), Errno> {
        let _mount_write_guard = mount.try_add_writer()?;

        if let Some(kind) = PosixAclKind::from_xattr_name(name) {
            return self.remove_posix_acl_xattr(current_task, kind);
        }

        // Perform discretionary capability & access checks appropriate to the xattr prefix.
        self.check_xattr_access(current_task, mount, name, Access::WRITE)?;

        // LSM access checks must be performed after discretionary checks.
        security::check_fs_node_removexattr_access(current_task, self, name)?;
        Self::validate_xattr_name(name)?;

        self.ops().remove_xattr(self, current_task, name)?;
        if name == XATTR_NAME_CAPS.to_bytes() {
            self.set_has_no_privileges_if_not_suid_or_sgid();
        }
        self.update_ctime();
        Ok(())
    }

    pub fn list_xattrs(
        &self,
        current_task: &CurrentTask,
        max_size: usize,
    ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
        security::check_fs_node_listxattr_access(current_task, self)?;
        let supports_posix_acl = self.check_posix_acl_supported().is_ok();
        let is_in_memory_posix_acl = supports_posix_acl
            && self.ops().posix_acl_cache_policy() == PosixAclCachePolicy::InMemory;
        let listed = match self.ops().list_xattrs(self, current_task, max_size) {
            Ok(listed) => listed,
            Err(err) if err == ENOTSUP && is_in_memory_posix_acl => ValueOrSize::Value(Vec::new()),
            Err(err) => return Err(err),
        };
        Ok(match listed {
            ValueOrSize::Size(size) => {
                // Filesystems that return only a raw byte count for `max_size == 0` (such as FUSE)
                // do not expose individual attribute names here, so `Size` acts as an upper bound
                // (consistent with `trusted.*` filtering below and avoiding `ERANGE` if the caller
                // subsequently allocates `size` bytes for `listxattr(buf, size)`).
                let extra =
                    if is_in_memory_posix_acl { self.in_memory_posix_acl_xattrs_size() } else { 0 };
                ValueOrSize::Size(size + extra)
            }
            ValueOrSize::Value(mut v) => {
                // Extended attributes may be listed even if the caller would not be able to read
                // (or modify) the attribute's value.
                // trusted.* attributes are only accessible with CAP_SYS_ADMIN and are omitted by
                // `listxattr()` unless the caller holds CAP_SYS_ADMIN.
                if !security::is_task_capable_noaudit(current_task, CAP_SYS_ADMIN) {
                    v.retain(|name| !name.starts_with(XATTR_TRUSTED_PREFIX.to_bytes()));
                }
                if !supports_posix_acl || is_in_memory_posix_acl {
                    v.retain(|name| PosixAclKind::from_xattr_name(name.as_ref()).is_none());
                    if is_in_memory_posix_acl {
                        self.list_in_memory_posix_acl_xattrs(&mut v);
                    }
                } else if !self.is_dir() {
                    v.retain(|name| {
                        PosixAclKind::from_xattr_name(name.as_ref()) != Some(PosixAclKind::Default)
                    });
                }
                ValueOrSize::Value(v)
            }
        })
    }

    /// Returns current `FsNodeInfo`.
    pub fn info(&self) -> LockDepReadGuard<'_, FsNodeInfo> {
        self.info.read()
    }

    /// Returns a reference to the `info` lock itself.
    ///
    /// This should ONLY be used by `RenameGuard` to perform ordered write locking on independent
    /// nodes.
    pub(super) fn info_lock(&self) -> &DynamicLockDepRwLock<FsNodeInfo> {
        &self.info
    }

    /// Refreshes the `FsNodeInfo` if necessary and returns a read guard.
    pub fn fetch_and_refresh_info(
        &self,
        current_task: &CurrentTask,
    ) -> Result<LockDepReadGuard<'_, FsNodeInfo>, Errno> {
        self.fetch_and_refresh_info_with_flags(current_task, StatxFlags::empty())
    }

    pub fn fetch_and_refresh_info_with_flags(
        &self,
        current_task: &CurrentTask,
        flags: StatxFlags,
    ) -> Result<LockDepReadGuard<'_, FsNodeInfo>, Errno> {
        let info = self.ops().fetch_and_refresh_info(self, current_task, &self.info, flags)?;
        self.update_has_no_privileges(&info);
        debug_assert_eq!(self.file_type, info.mode.fmt());
        Ok(info)
    }

    /// Updates this node's [`FsNodeInfo`] while holding the `info` write lock.
    ///
    /// # Panics
    ///
    /// In debug builds, panics if `mutator` changes `info.mode.fmt()` (`FileMode::IFMT`), which
    /// is immutable after node creation.
    pub fn update_info<F, T>(&self, mutator: F) -> T
    where
        F: FnOnce(&mut LockDepWriteGuard<'_, FsNodeInfo>) -> T,
    {
        let mut info = self.info.write();
        let result = mutator(&mut info);
        self.update_has_no_privileges(&info);
        debug_assert_eq!(self.file_type, info.mode.fmt());
        result
    }

    /// Returns `true` if [`FsNodeFlags::HAS_NO_PRIVILEGES`] is set on this node.
    pub fn has_no_privileges(&self) -> bool {
        self.flags.load(Ordering::Acquire).contains(FsNodeFlags::HAS_NO_PRIVILEGES)
    }

    /// Marks this directory node as removed from its filesystem.
    pub(super) fn mark_dead_dir(&self) {
        debug_assert!(self.is_dir());
        self.flags.fetch_or(FsNodeFlags::IS_DEAD_DIR, Ordering::Release);
    }

    /// Returns `true` if this node is a directory that has been removed from its filesystem.
    pub fn is_dead_dir(&self) -> bool {
        self.flags.load(Ordering::Acquire).contains(FsNodeFlags::IS_DEAD_DIR)
    }

    /// Sets [`FsNodeFlags::HAS_NO_PRIVILEGES`] if `self.info()` does not have `S_ISUID` or
    /// `S_ISGID` mode bits set, holding the `info` read guard across the check and flag update
    /// to serialize against concurrent [`Self::update_attributes`] and [`Self::update_info`] calls.
    pub fn set_has_no_privileges_if_not_suid_or_sgid(&self) {
        // TODO(https://fxbug.dev/565936266): Synchronize with concurrent `setxattr` calls.
        let info = self.info();
        if !info.has_suid_or_sgid_bits() {
            self.flags.fetch_or(FsNodeFlags::HAS_NO_PRIVILEGES, Ordering::Release);
        }
    }

    /// Clears [`FsNodeFlags::HAS_NO_PRIVILEGES`] if `info` has `S_ISUID` or `S_ISGID` mode bits
    /// set, so that subsequent modifications will clear them via [`Self::clear_privilege_bits`].
    pub(super) fn update_has_no_privileges(&self, info: &FsNodeInfo) {
        if self.is_private() || !info.has_suid_or_sgid_bits() {
            return;
        }
        self.flags.fetch_and(!FsNodeFlags::HAS_NO_PRIVILEGES, Ordering::Release);
    }

    /// Clears [`FsNodeFlags::HAS_NO_PRIVILEGES`] on a non-private regular file so that subsequent
    /// modifications will clear privilege state via [`Self::clear_privilege_bits`].
    pub(crate) fn clear_has_no_privileges(&self) {
        if self.is_private() || !self.is_reg() {
            return;
        }
        self.flags.fetch_and(!FsNodeFlags::HAS_NO_PRIVILEGES, Ordering::Release);
    }

    /// Clears the `S_ISUID` and `S_ISGID` mode bits (unless `current_task` has [`CAP_FSETID`]),
    /// and removes any `security.capability` extended attribute.
    pub fn clear_privilege_bits(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        if self.has_no_privileges() {
            return Ok(());
        }

        // From <https://man7.org/linux/man-pages/man7/capabilities.7.html>:
        //
        //   CAP_FSETID
        //          •  Don't clear set-user-ID and set-group-ID mode bits when a
        //             file is modified;
        let has_suid_or_sgid = self.info().has_suid_or_sgid_bits();
        let clear_suid_and_sgid =
            has_suid_or_sgid && security::check_task_capable(current_task, CAP_FSETID).is_err();

        // Always clear `security.capability` when file contents or ownership are modified,
        // regardless of `CAP_FSETID`.
        let kill_priv = security::fs_node_needs_killpriv(current_task, self);

        // Clear `S_ISUID` and `S_ISGID` before removing `security.capability` so that if
        // persisting the mode update fails, a SUID-root binary whose capabilities are restricted
        // by `security.capability` is not left with `S_ISUID` still set after
        // `security.capability` has been removed.
        if clear_suid_and_sgid {
            self.update_attributes(current_task, FsNodeAttrFlags::FORCE, |info| {
                info.clear_suid_and_sgid_bits();
                Ok(())
            })?;
        }
        if kill_priv && security::fs_node_killpriv(current_task, self)? {
            self.update_ctime();
        }

        self.set_has_no_privileges_if_not_suid_or_sgid();
        Ok(())
    }

    /// Returns whether the owning [`FileSystem`] manages inode timestamps itself
    /// ([`TimestampPolicy::FilesystemManaged`]).
    pub(super) fn fs_manages_timestamps(&self) -> bool {
        self.timestamp_policy == TimestampPolicy::FilesystemManaged
    }

    /// Update the ctime and mtime of a file to now.
    pub fn update_ctime_mtime(&self) {
        if self.fs_manages_timestamps() {
            return;
        }
        let mut info = self.info.write();
        let now = Self::advance_ctime(info.time_status_change);
        info.time_status_change = now;
        info.time_modify = now;
    }

    /// Update the ctime and mtime of a file to now after a write, unless the owning
    /// [`FileSystem`] skips write-path timestamp updates or manages timestamps itself.
    pub(super) fn update_ctime_mtime_for_write(&self) {
        match self.timestamp_policy {
            TimestampPolicy::VfsManaged => self.update_ctime_mtime(),
            TimestampPolicy::SkipWriteUpdates | TimestampPolicy::FilesystemManaged => {}
        }
    }

    /// Update the ctime of a file via [`FsNodeOps::update_ctime`].
    pub fn update_ctime(&self) {
        if self.fs_manages_timestamps() {
            return;
        }
        let mut info = self.info.write();
        self.ops().update_ctime(&mut info);
    }

    /// Returns a status-change timestamp strictly later than `prev_ctime`, using `utc::utc_now()`
    /// when the UTC clock has moved forward and `prev_ctime + 1ns` otherwise.
    pub fn advance_ctime(prev_ctime: UtcInstant) -> UtcInstant {
        Self::clamp_ctime_past(utc::utc_now(), prev_ctime)
    }

    /// Returns `candidate` if it is strictly later than `prev_ctime`, or `prev_ctime + 1ns`
    /// (saturating at `i64::MAX`) otherwise.
    pub fn clamp_ctime_past(candidate: UtcInstant, prev_ctime: UtcInstant) -> UtcInstant {
        if candidate > prev_ctime {
            candidate
        } else {
            UtcInstant::from_nanos(prev_ctime.into_nanos().saturating_add(1))
        }
    }

    /// Returns the next status-change timestamp for an in-memory attribute or ACL mutation.
    ///
    /// For `fs_manages_timestamps()` (`TimestampPolicy::FilesystemManaged`) nodes, bumps by `+1ns`
    /// rather than jumping to `utc::utc_now()` so cached `ctime` stays anchored in the backing
    /// filesystem's clock domain until the next backing refresh. For `VfsManaged` and
    /// `SkipWriteUpdates` nodes, uses [`Self::advance_ctime`].
    pub(super) fn next_ctime_for_mutation(&self, current_ctime: UtcInstant) -> UtcInstant {
        if self.fs_manages_timestamps() {
            Self::clamp_ctime_past(current_ctime, current_ctime)
        } else {
            Self::advance_ctime(current_ctime)
        }
    }

    /// Advances `time_status_change` in memory to at least `ctime`.
    pub fn advance_ctime_to(&self, ctime: UtcInstant) {
        let mut info = self.info.write();
        info.time_status_change = info.time_status_change.max(ctime);
    }

    /// Advances `time_status_change` in memory strictly past its current value, jumping to
    /// `min_ctime` when `min_ctime` is already strictly later and bumping by `+1ns` otherwise.
    pub fn advance_ctime_past(&self, min_ctime: UtcInstant) {
        let mut info = self.info.write();
        info.time_status_change = Self::clamp_ctime_past(min_ctime, info.time_status_change);
    }

    /// Default access-time update for [`FsNodeOps::update_atime`]: updates `time_access` in memory
    /// to now and sets `pending_time_access_update = true`.
    pub fn default_update_atime(&self) {
        let mut info = self.info.write();
        info.time_access = utc::utc_now();
        info.pending_time_access_update = true;
    }

    /// Update the atime and mtime if the `current_task` has write access, is the file owner, or
    /// holds either the CAP_DAC_OVERRIDE or CAP_FOWNER capability.
    pub fn update_atime_mtime(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        atime: TimeUpdateType,
        mtime: TimeUpdateType,
    ) -> Result<(), Errno> {
        // If the filesystem is read-only, this always fails.
        let _mount_write_guard = mount.try_add_writer()?;

        if matches!((atime, mtime), (TimeUpdateType::Omit, TimeUpdateType::Omit)) {
            return Ok(());
        }

        let now = matches!((atime, mtime), (TimeUpdateType::Now, TimeUpdateType::Now));
        let audit_context = security::Auditable::Location(std::panic::Location::caller());

        let mut flags = FsNodeAttrFlags::empty();
        flags.set(FsNodeAttrFlags::TIME_ACCESS, atime != TimeUpdateType::Omit);
        flags.set(FsNodeAttrFlags::TIME_MODIFY, mtime != TimeUpdateType::Omit);
        flags.set(FsNodeAttrFlags::TIMES_NOW, now);

        let caller_check = if !now {
            // For explicit timestamp updates (including setting only one of `atime`/`mtime` to
            // `UTIME_NOW`), enforce the caller's SELinux `setattr` check before DAC ownership /
            // `CAP_FOWNER` checks and backing/layered filesystem checks.
            self.ops().validate_update_attributes()?;
            security::check_fs_node_setattr_access(current_task, self, flags, None, audit_context)?;
            CallerSetattrCheck::AlreadyChecked
        } else {
            // For current-time updates (`NULL` or `[UTIME_NOW, UTIME_NOW]`), check ownership /
            // `CAP_FOWNER` and discretionary write access first; SELinux `write` is then enforced
            // once by `update_attributes_internal` via `check_fs_node_setattr_access`.
            CallerSetattrCheck::Required
        };

        self.check_access(
            current_task,
            mount,
            Access::WRITE,
            CheckAccessReason::ChangeTimestamps { now },
            audit_context,
        )?;

        // This function is called by `utimensat(2)` to update the access and modification
        // times. Use `update_attributes_internal()` to forward updates to filesystems that manage
        // timestamps, preserve attribute checks and `st_ctime` updates when timestamps match
        // cached values, and distinguish current-time updates from explicit updates.
        self.update_attributes_internal(
            current_task,
            flags,
            |_| FsNodeAttrFlags::empty(),
            /* kill_priv = */ false,
            caller_check,
            audit_context,
            |info| {
                let now = utc::utc_now();
                let get_time = |time: TimeUpdateType| match time {
                    TimeUpdateType::Now => Some(now),
                    TimeUpdateType::Time(t) => Some(t),
                    TimeUpdateType::Omit => None,
                };
                if let Some(time) = get_time(atime) {
                    info.time_access = time;
                }
                if let Some(time) = get_time(mtime) {
                    info.time_modify = time;
                }
                Ok(())
            },
        )
    }

    /// The key used to identify this node in the file system's node cache.
    ///
    /// For many file systems, this will be the same as the inode number. However, some file
    /// systems, such as FUSE, sometimes use different `node_key` and inode numbers.
    pub fn node_key(&self) -> ino_t {
        self.ops().node_key(self)
    }

    pub(super) fn ensure_rare_data(&self) -> &FsNodeRareData {
        self.rare_data.get_or_init(|| Box::new(FsNodeRareData::new(self.fs.clone())))
    }

    /// Returns true if this node currently has any active inotify watchers.
    #[inline]
    pub fn has_inotify_watchers(&self) -> bool {
        self.rare_data.get().is_some_and(|rare_data| rare_data.watchers.has_watchers())
    }

    /// Returns the set of watchers for this node.
    ///
    /// Only call this function if you require this node to actually store a list of watchers. If
    /// you just wish to notify any watchers that might exist, please use `notify` instead.
    pub fn ensure_watchers(&self) -> &inotify_hook::InotifyWatchers {
        &self.ensure_rare_data().watchers
    }

    /// Notify the watchers of the given event.
    pub fn notify(
        &self,
        event_mask: InotifyMask,
        cookie: u32,
        name: &FsStr,
        mode: FileMode,
        is_dead: bool,
    ) {
        if let Some(rare_data) = self.rare_data.get() {
            if !rare_data.watchers.has_watchers() {
                return;
            }
            let kernel = self.fs().kernel.upgrade().expect("kernel is dead");
            if let Some(hook) = kernel.expando.peek::<Arc<dyn inotify_hook::NotifyHook>>() {
                hook.notify(&rare_data.watchers, event_mask, cookie, name, mode, is_dead);
            }
        }
    }

    /// Calls through to the filesystem to enable fs-verity on this file.
    pub fn enable_fsverity(
        &self,
        current_task: &CurrentTask,
        descriptor: &fsverity_descriptor,
    ) -> Result<(), Errno> {
        self.ops().enable_fsverity(self, current_task, descriptor)
    }
}

impl std::fmt::Debug for FsNode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FsNode")
            .field("fs", &self.fs().name())
            .field("info", &*self.info())
            .field("ops_ty", &self.ops().type_name())
            .finish()
    }
}

impl Releasable for FsNode {
    type Context<'a> = &'a CurrentTask;

    fn release<'a>(self, context: &'a CurrentTask) {
        let current_task = context;
        if let Some(fs) = self.fs.upgrade() {
            fs.remove_node(&self);
        }
        if let Err(err) = self.ops.forget(current_task, self.info.into_inner()) {
            log_error!("Error on FsNodeOps::forget: {err:?}");
        }
    }
}

/// Returns whether the `current_task` may set (or keep) the setgid bit on a file with group `gid`.
///
/// This is the case if `gid` is the task's fsgid or one of its supplementary groups, or if the
/// task has `CAP_FSETID`. Note that the egid is intentionally not considered.
fn can_retain_sgid(current_task: &CurrentTask, gid: gid_t) -> bool {
    let in_group = current_task.current_creds().is_in_fs_group(gid);
    in_group || security::check_task_capable(current_task, CAP_FSETID).is_ok()
}

fn check_owner_or_fowner(current_task: &CurrentTask, info: &FsNodeInfo) -> Result<(), Errno> {
    if info.uid != current_task.current_creds().fsuid {
        security::check_task_capable(current_task, CAP_FOWNER)?;
    }
    Ok(())
}

fn apply_chmod_unchecked(current_task: &CurrentTask, info: &mut FsNodeInfo, mut mode: FileMode) {
    if mode.intersects(FileMode::ISGID) && !can_retain_sgid(current_task, info.gid) {
        mode &= !FileMode::ISGID;
    }
    info.chmod(mode);
}

fn apply_chown(
    current_task: &CurrentTask,
    info: &mut FsNodeInfo,
    owner: Option<uid_t>,
    group: Option<gid_t>,
) -> Result<(), Errno> {
    let original_gid = info.gid;
    let (is_owner, needs_cap_chown) = {
        let current_creds = current_task.current_creds();
        let is_owner = current_creds.fsuid == info.uid;
        // Check owner/group DAC permissions before falling back to audited `CAP_CHOWN`.
        // File owners may specify the file's existing GID even when not a member of it.
        let needs_cap_chown = if is_owner {
            owner.is_some_and(|uid| uid != info.uid)
                || group.is_some_and(|gid| gid != info.gid && !current_creds.is_in_fs_group(gid))
        } else {
            owner.is_some() || group.is_some()
        };
        (is_owner, needs_cap_chown)
    };
    if needs_cap_chown {
        security::check_task_capable(current_task, CAP_CHOWN)?;
    }

    // `chown()` on a regular file with `S_ISUID` or `S_ISGID` set requires file ownership
    // or `CAP_FOWNER` (not `CAP_CHOWN`), even for `chown(file, -1, -1)`, when `CAP_CHOWN`
    // is held, or when `S_ISGID` is set without `S_IXGRP`. Checked against the original
    // owner before mutating `info`.
    if info.mode.is_reg() && info.mode.intersects(FileMode::ISUID | FileMode::ISGID) && !is_owner {
        security::check_task_capable(current_task, CAP_FOWNER)?;
    }

    info.chown(owner, group);
    // If `S_ISGID` remains set on a regular file (i.e. without `S_IXGRP`), drop it unless
    // the caller is in the file's original group or holds `CAP_FSETID`.
    if info.mode.is_reg()
        && info.mode.intersects(FileMode::ISGID)
        && !can_retain_sgid(current_task, original_gid)
    {
        info.mode &= !FileMode::ISGID;
    }
    Ok(())
}

fn check_access(
    fs_node: &FsNode,
    current_task: &CurrentTask,
    permission_flags: security::PermissionFlags,
    node_uid: uid_t,
    node_gid: gid_t,
    mode: FileMode,
    access_acl: Option<&PosixAcl>,
) -> Result<(), Errno> {
    let access = permission_flags.as_access();
    let granted = {
        let current_creds = current_task.current_creds();
        if let Some(acl) = access_acl {
            acl.check_access(FsCred { uid: node_uid, gid: node_gid }, &current_creds, access)
        } else {
            let class_access = if current_creds.fsuid == node_uid {
                mode.user_access()
            } else if current_creds.is_in_fs_group(node_gid) {
                mode.group_access()
            } else {
                mode.other_access()
            };
            class_access.contains(access)
        }
    };

    if granted {
        return Ok(());
    }

    // If this check was triggered by `access()`, or a variant, then check for a `dontaudit`
    // statement for the `audit_access` permission for this caller & file.
    let have_dont_audit = OnceBool::new();
    let has_capability = move |current_task, capability| {
        let dont_audit = have_dont_audit.get_or_init(|| {
            permission_flags.contains(PermissionFlags::ACCESS)
                && security::has_dontaudit_access(current_task, fs_node)
        });
        if dont_audit {
            security::is_task_capable_noaudit(current_task, capability)
        } else {
            security::check_task_capable(current_task, capability).is_ok()
        }
    };

    // CAP_DAC_READ_SEARCH bypasses file read checks and directory read/search (execute) checks,
    // but only when the entire requested access mask is limited to those permissions (not when
    // write access, or non-directory execute access, is also requested).
    let dac_read_search_access =
        if mode.is_dir() { Access::READ | Access::EXEC } else { Access::READ };
    if dac_read_search_access.contains(access) && has_capability(current_task, CAP_DAC_READ_SEARCH)
    {
        return Ok(());
    }

    // CAP_DAC_OVERRIDE bypasses all checks (except file execute when no execute bit is set).
    let mut dac_override_access = Access::READ | Access::WRITE;
    dac_override_access |= if mode.is_dir() {
        Access::EXEC
    } else {
        // File execute access checks may not be bypassed unless at least one executable bit is set.
        (mode.user_access() | mode.group_access() | mode.other_access()) & Access::EXEC
    };
    if dac_override_access.contains(access) && has_capability(current_task, CAP_DAC_OVERRIDE) {
        return Ok(());
    }

    return error!(EACCES);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::device::mem::mem_device_init;
    use crate::task::Kernel;
    use crate::testing::*;
    use crate::vfs::buffers::{VecInputBuffer, VecOutputBuffer};
    use crate::vfs::{
        CacheMode, FileSystemOps, FileSystemOptions, MemoryRegularNode, MemoryXattrStorage, Mount,
        WhatToMount, new_memfd,
    };
    use linux_uapi::{
        VFS_CAP_FLAGS_EFFECTIVE, VFS_CAP_REVISION_2, XATTR_NAME_SELINUX, vfs_cap_data,
        vfs_cap_data__bindgen_ty_1,
    };
    use starnix_sync::Mutex;
    use starnix_uapi::auth::{
        CAP_NET_BIND_SERVICE, CAP_NET_RAW, CAP_SETFCAP, Capabilities, Credentials,
    };
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::mount_flags::MountpointFlags;
    use std::sync::atomic::{AtomicBool, AtomicU32};
    use zerocopy::IntoBytes;

    fn make_v2_file_cap(cap: Capabilities) -> vfs_cap_data {
        let (permitted_low, permitted_high) = cap.as_abi_v3();
        vfs_cap_data {
            magic_etc: (VFS_CAP_REVISION_2 | VFS_CAP_FLAGS_EFFECTIVE).to_le(),
            data: [
                vfs_cap_data__bindgen_ty_1 { permitted: permitted_low.to_le(), inheritable: 0 },
                vfs_cap_data__bindgen_ty_1 { permitted: permitted_high.to_le(), inheritable: 0 },
            ],
        }
    }

    #[::fuchsia::test]
    async fn open_device_file() {
        spawn_kernel_and_run(async |current_task| {
            mem_device_init(current_task.kernel()).expect("mem_device_init");

            // Create a device file that points to the `zero` device (which is automatically
            // registered in the kernel).
            current_task
                .fs()
                .root()
                .create_node(&current_task, "zero".into(), mode!(IFCHR, 0o666), DeviceId::ZERO)
                .expect("create_node");

            const CONTENT_LEN: usize = 10;
            let mut buffer = VecOutputBuffer::new(CONTENT_LEN);

            // Read from the zero device.
            let device_file =
                current_task.open_file("zero".into(), OpenFlags::RDONLY).expect("open device file");
            device_file.read(&current_task, &mut buffer).expect("read from zero");

            // Assert the contents.
            assert_eq!(&[0; CONTENT_LEN], buffer.data());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn node_info_is_reflected_in_stat() {
        spawn_kernel_and_run(async |current_task| {
            // Create a node.
            let created = current_task
                .fs()
                .root()
                .create_node(&current_task, "sock".into(), mode!(IFSOCK, 0o600), DeviceId::NONE)
                .expect("create_node");
            let node = &created.entry.node;
            assert_eq!(node.file_type(), FileMode::IFSOCK);
            assert!(node.is_sock());
            assert!(!node.is_reg());
            node.update_info(|info| {
                info.chmod(FileMode::from_bits(0o640));
                info.size = 1;
                info.blocks = 2;
                info.blksize = 4;
                info.uid = 9;
                info.gid = 10;
                info.link_count = 11;
                info.time_status_change = UtcInstant::from_nanos(1);
                info.time_access = UtcInstant::from_nanos(2);
                info.time_modify = UtcInstant::from_nanos(3);
                info.rdev = DeviceId::new(13, 13);
            });
            let stat = node.stat(&current_task).expect("stat");

            assert_eq!(stat.st_mode, mode!(IFSOCK, 0o640).bits());
            assert_eq!(stat.st_size, 1);
            assert_eq!(stat.st_blksize, 4);
            assert_eq!(stat.st_blocks, 2);
            assert_eq!(stat.st_uid, 9);
            assert_eq!(stat.st_gid, 10);
            assert_eq!(stat.st_nlink, 11);
            assert_eq!(stat.st_ctime, 0);
            assert_eq!(stat.st_ctime_nsec, 1);
            assert_eq!(stat.st_atime, 0);
            assert_eq!(stat.st_atime_nsec, 2);
            assert_eq!(stat.st_mtime, 0);
            assert_eq!(stat.st_mtime_nsec, 3);
            assert_eq!(stat.st_rdev, DeviceId::new(13, 13).bits());

            node.chmod(&current_task, &created.mount, FileMode::from_bits(0o755)).expect("chmod");
            assert_eq!(node.info().mode, mode!(IFSOCK, 0o755));
            assert_eq!(node.file_type(), FileMode::IFSOCK);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn node_info_negative_timestamps_and_large_stat_fields() {
        spawn_kernel_and_run(async |current_task| {
            let created = current_task
                .fs()
                .root()
                .create_node(&current_task, "neg".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node");
            let node = &created.entry.node;
            node.update_info(|info| {
                info.blocks = usize::MAX;
                info.blksize = u32::MAX as usize;
                info.time_access = UtcInstant::from_nanos(-9_500_000_000);
                info.time_modify = UtcInstant::from_nanos(-1);
                info.time_status_change = UtcInstant::from_nanos(-1_000_000_000);
            });

            let stat = node.stat(&current_task).expect("stat");
            assert_eq!(stat.st_blocks as u64, u64::MAX);
            assert_eq!(stat.st_blksize, u32::MAX as StatBlksize);
            assert_eq!(stat.st_atime, (-10i64) as StatTimeSec);
            assert_eq!(stat.st_atime_nsec, 500_000_000);
            assert_eq!(stat.st_mtime, (-1i64) as StatTimeSec);
            assert_eq!(stat.st_mtime_nsec, 999_999_999);
            assert_eq!(stat.st_ctime, (-1i64) as StatTimeSec);
            assert_eq!(stat.st_ctime_nsec, 0);

            let statx = node.statx(&current_task, StatxFlags::empty(), 0).expect("statx");
            assert_eq!(statx.stx_blocks, u64::MAX);
            assert_eq!(statx.stx_blksize, u32::MAX);
            assert_eq!(statx.stx_atime.tv_sec, -10);
            assert_eq!(statx.stx_atime.tv_nsec, 500_000_000);
            assert_eq!(statx.stx_mtime.tv_sec, -1);
            assert_eq!(statx.stx_mtime.tv_nsec, 999_999_999);
            assert_eq!(statx.stx_ctime.tv_sec, -1);
            assert_eq!(statx.stx_ctime.tv_nsec, 0);

            node.update_info(|info| {
                info.blksize = u32::MAX as usize + 1;
            });
            assert_eq!(node.stat(&current_task).unwrap_err(), errno!(EINVAL));
            assert_eq!(
                node.statx(&current_task, StatxFlags::empty(), 0).unwrap_err(),
                errno!(EINVAL)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_flock_operation() {
        assert!(FlockOperation::from_flags(0).is_err());
        assert!(FlockOperation::from_flags(u32::MAX).is_err());

        let operation1 = FlockOperation::from_flags(LOCK_SH).expect("from_flags");
        assert!(!operation1.is_unlock());
        assert!(!operation1.is_lock_exclusive());
        assert!(operation1.is_blocking());

        let operation2 = FlockOperation::from_flags(LOCK_EX | LOCK_NB).expect("from_flags");
        assert!(!operation2.is_unlock());
        assert!(operation2.is_lock_exclusive());
        assert!(!operation2.is_blocking());

        let operation3 = FlockOperation::from_flags(LOCK_UN).expect("from_flags");
        assert!(operation3.is_unlock());
        assert!(!operation3.is_lock_exclusive());
        assert!(operation3.is_blocking());
    }

    #[::fuchsia::test]
    async fn test_check_access() {
        spawn_kernel_and_run(async |current_task| {
            let mut creds = Credentials::with_ids(1, 2);
            creds.groups = vec![3, 4];
            current_task.set_creds(creds);

            // Create a node.
            let node = &current_task
                .fs()
                .root()
                .create_node(&current_task, "foo".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node")
                .entry
                .node;
            let check_access = |uid: uid_t, gid: gid_t, perm: u32, access: Access| {
                node.update_info(|info| {
                    info.mode = mode!(IFREG, perm);
                    info.uid = uid;
                    info.gid = gid;
                });
                node.check_access(
                    &current_task,
                    &MountInfo::detached(),
                    access,
                    CheckAccessReason::InternalPermissionChecks,
                    security::Auditable::Location(std::panic::Location::caller()),
                )
            };

            assert_eq!(check_access(0, 0, 0o700, Access::EXEC), error!(EACCES));
            assert_eq!(check_access(0, 0, 0o700, Access::READ), error!(EACCES));
            assert_eq!(check_access(0, 0, 0o700, Access::WRITE), error!(EACCES));

            assert_eq!(check_access(0, 0, 0o070, Access::EXEC), error!(EACCES));
            assert_eq!(check_access(0, 0, 0o070, Access::READ), error!(EACCES));
            assert_eq!(check_access(0, 0, 0o070, Access::WRITE), error!(EACCES));

            assert_eq!(check_access(0, 0, 0o007, Access::EXEC), Ok(()));
            assert_eq!(check_access(0, 0, 0o007, Access::READ), Ok(()));
            assert_eq!(check_access(0, 0, 0o007, Access::WRITE), Ok(()));

            assert_eq!(check_access(1, 0, 0o700, Access::EXEC), Ok(()));
            assert_eq!(check_access(1, 0, 0o700, Access::READ), Ok(()));
            assert_eq!(check_access(1, 0, 0o700, Access::WRITE), Ok(()));

            assert_eq!(check_access(1, 0, 0o100, Access::EXEC), Ok(()));
            assert_eq!(check_access(1, 0, 0o100, Access::READ), error!(EACCES));
            assert_eq!(check_access(1, 0, 0o100, Access::WRITE), error!(EACCES));

            assert_eq!(check_access(1, 0, 0o200, Access::EXEC), error!(EACCES));
            assert_eq!(check_access(1, 0, 0o200, Access::READ), error!(EACCES));
            assert_eq!(check_access(1, 0, 0o200, Access::WRITE), Ok(()));

            assert_eq!(check_access(1, 0, 0o400, Access::EXEC), error!(EACCES));
            assert_eq!(check_access(1, 0, 0o400, Access::READ), Ok(()));
            assert_eq!(check_access(1, 0, 0o400, Access::WRITE), error!(EACCES));

            assert_eq!(check_access(0, 2, 0o700, Access::EXEC), error!(EACCES));
            assert_eq!(check_access(0, 2, 0o700, Access::READ), error!(EACCES));
            assert_eq!(check_access(0, 2, 0o700, Access::WRITE), error!(EACCES));

            assert_eq!(check_access(0, 2, 0o070, Access::EXEC), Ok(()));
            assert_eq!(check_access(0, 2, 0o070, Access::READ), Ok(()));
            assert_eq!(check_access(0, 2, 0o070, Access::WRITE), Ok(()));

            assert_eq!(check_access(0, 3, 0o070, Access::EXEC), Ok(()));
            assert_eq!(check_access(0, 3, 0o070, Access::READ), Ok(()));
            assert_eq!(check_access(0, 3, 0o070, Access::WRITE), Ok(()));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn set_security_xattr_fails_without_security_module_or_root() {
        spawn_kernel_and_run(async |current_task| {
            let mut creds = Credentials::with_ids(1, 2);
            creds.groups = vec![3, 4];
            current_task.set_creds(creds);

            // Create a node.
            let node = &current_task
                .fs()
                .root()
                .create_node(&current_task, "foo".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node")
                .entry
                .node;

            // Give read-write-execute access.
            node.update_info(|info| info.mode = mode!(IFREG, 0o777));

            // Without a security module, and without CAP_SYS_ADMIN capabilities, setting the xattr
            // should fail.
            assert_eq!(
                node.set_xattr(
                    &current_task,
                    &MountInfo::detached(),
                    "security.name".into(),
                    b"security_label",
                    XattrOp::Create,
                ),
                error!(EPERM)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn set_non_user_xattr_fails_without_security_module_or_root() {
        spawn_kernel_and_run(async |current_task| {
            let mut creds = Credentials::with_ids(1, 2);
            creds.groups = vec![3, 4];
            current_task.set_creds(creds);

            // Create a node.
            let node = &current_task
                .fs()
                .root()
                .create_node(&current_task, "foo".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node")
                .entry
                .node;

            // Give read-write-execute access.
            node.update_info(|info| info.mode = mode!(IFREG, 0o777));

            // Without a security module, and without CAP_SYS_ADMIN capabilities, setting the xattr
            // should fail.
            assert_eq!(
                node.set_xattr(
                    &current_task,
                    &MountInfo::detached(),
                    "trusted.name".into(),
                    b"some data",
                    XattrOp::Create,
                ),
                error!(EPERM)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn get_security_xattr_succeeds_without_read_access() {
        spawn_kernel_and_run(async |current_task| {
            let mut creds = Credentials::with_ids(1, 2);
            creds.groups = vec![3, 4];
            current_task.set_creds(creds);

            // Create a node.
            let node = &current_task
                .fs()
                .root()
                .create_node(&current_task, "foo".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node")
                .entry
                .node;

            // Only give read access to the root and give root access to the current task.
            node.update_info(|info| info.mode = mode!(IFREG, 0o100));
            current_task.set_creds(Credentials::with_ids(0, 0));

            // Setting the label should succeed even without write access to the file.
            assert_eq!(
                node.set_xattr(
                    &current_task,
                    &MountInfo::detached(),
                    "security.name".into(),
                    b"security_label",
                    XattrOp::Create,
                ),
                Ok(())
            );

            // Remove root access from the current task.
            current_task.set_creds(Credentials::with_ids(1, 1));

            // Getting the label should succeed even without read access to the file.
            assert_eq!(
                node.get_xattr(&current_task, &MountInfo::detached(), "security.name".into(), 4096),
                Ok(ValueOrSize::Value(b"security_label"[..].into()))
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn set_and_remove_xattr_fail_on_readonly_mount() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let node = &root
                .create_node(&current_task, "foo".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create_node")
                .entry
                .node;
            let rw_mount = &root.mount;

            let initial_cap_data = make_v2_file_cap(CAP_NET_BIND_SERVICE);
            let new_cap_data = make_v2_file_cap(CAP_NET_RAW);
            let initial_cap_bytes = initial_cap_data.as_bytes();
            let new_cap_bytes = new_cap_data.as_bytes();

            // Populate extended attributes while writable.
            let initial_attrs: [(&FsStr, &[u8]); 6] = [
                ("user.test".into(), b"user_orig"),
                ("trusted.test".into(), b"trusted_orig"),
                ("system.test".into(), b"system_orig"),
                (XATTR_NAME_CAPS.to_bytes().into(), initial_cap_bytes),
                (XATTR_NAME_SELINUX.to_bytes().into(), b"u:object_r:unlabeled:s0"),
                ("security.custom".into(), b"security_orig"),
            ];
            for (name, value) in initial_attrs {
                node.set_xattr(&current_task, rw_mount, name, value, XattrOp::Create)
                    .expect("initial set_xattr");
            }

            let ro_mount: MountInfo = {
                let mounts_guard = current_task.kernel().mounts_lock();
                Some(
                    Mount::new(&mounts_guard, WhatToMount::Fs(node.fs()), MountpointFlags::RDONLY)
                        .expect("create read-only mount"),
                )
                .into()
            };

            let all_attrs: [(&FsStr, &[u8]); 8] = [
                ("user.test".into(), b"user_new"),
                ("trusted.test".into(), b"trusted_new"),
                ("system.test".into(), b"system_new"),
                (XATTR_NAME_CAPS.to_bytes().into(), new_cap_bytes),
                (XATTR_NAME_SELINUX.to_bytes().into(), b"u:object_r:new_t:s0"),
                ("security.custom".into(), b"security_new"),
                ("unknown.attr".into(), b"unknown_val"),
                ("user.".into(), b"empty_suffix"),
            ];

            let root_creds = Credentials::with_ids(0, 0);
            let mut setfcap_only_creds = Credentials::with_ids(1, 1);
            setfcap_only_creds.cap_effective = CAP_SETFCAP.into();
            let unprivileged_creds = Credentials::with_ids(1, 1);

            for creds in [root_creds, setfcap_only_creds, unprivileged_creds] {
                current_task.set_creds(creds);
                for (name, value) in all_attrs {
                    assert_eq!(
                        node.set_xattr(&current_task, &ro_mount, name, value, XattrOp::Set),
                        error!(EROFS),
                        "set_xattr({name:?}) should fail with EROFS"
                    );
                    assert_eq!(
                        node.remove_xattr(&current_task, &ro_mount, name),
                        error!(EROFS),
                        "remove_xattr({name:?}) should fail with EROFS"
                    );
                }
            }

            // Reading attributes on the read-only mount still succeeds with unchanged values.
            current_task.set_creds(Credentials::with_ids(0, 0));
            for (name, expected) in initial_attrs {
                assert_eq!(
                    node.get_xattr(&current_task, &ro_mount, name, 4096),
                    Ok(ValueOrSize::Value(expected.into())),
                    "get_xattr({name:?}) value changed after EROFS mutations"
                );
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_casefold_not_supported_by_default() {
        spawn_kernel_and_run(async |current_task| {
            let file_node = &current_task
                .fs()
                .root()
                .create_node(&current_task, "foo".into(), FileMode::IFREG, DeviceId::NONE)
                .expect("create_node")
                .entry;

            assert!(!file_node.node.fs().has_casefold_support());
            assert_eq!(
                file_node.node.update_attributes(&current_task, FsNodeAttrFlags::empty(), |info| {
                    info.casefold = true;
                    Ok(())
                }),
                error!(ENOTSUP)
            );
            // Calling set_casefold on a regular file returns Ok(()) when casefold is already false,
            // and ENOTDIR when attempting to enable casefolding.
            assert_eq!(file_node.set_casefold(&current_task, false), Ok(()));
            assert_eq!(file_node.set_casefold(&current_task, true), error!(ENOTDIR));

            // Calling set_casefold on a directory in an unsupported filesystem returns ENOTSUP.
            let dir_entry = &current_task
                .fs()
                .root()
                .create_node(&current_task, "dir".into(), FileMode::IFDIR, DeviceId::NONE)
                .expect("create_dir")
                .entry;
            assert_eq!(dir_entry.set_casefold(&current_task, true), error!(ENOTSUP));
            assert_eq!(dir_entry.set_casefold(&current_task, false), Ok(()));
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_falloc_mode_bits_roundtrip() {
        let modes = [
            FallocMode::Allocate { keep_size: false },
            FallocMode::Allocate { keep_size: true },
            FallocMode::PunchHole,
            FallocMode::Collapse,
            FallocMode::Zero { keep_size: false },
            FallocMode::Zero { keep_size: true },
            FallocMode::InsertRange,
            FallocMode::UnshareRange,
        ];
        for mode in modes {
            assert_eq!(FallocMode::from_bits(mode.into_bits()), Some(mode));
        }
    }

    #[fuchsia::test]
    async fn test_fallocate_rlimit_fsize() {
        spawn_kernel_and_run(async |current_task| {
            current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "rlimit_file".into(),
                    mode!(IFREG, 0o666),
                    DeviceId::NONE,
                )
                .expect("create_node");
            let file = current_task
                .open_file("rlimit_file".into(), OpenFlags::RDWR)
                .expect("open rlimit_file");
            file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 4096)
                .expect("fallocate before setting the limit");
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::FSIZE, starnix_uapi::rlimit { rlim_cur: 1024, rlim_max: 1024 });
            let take_sigxfsz = || {
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == SIGXFSZ)
                    .is_some()
            };

            // A range past the limit is allowed if it does not grow the file.
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Allocate { keep_size: false }, 0, 2048),
                Ok(())
            );
            // Modes the filesystem does not support fail with its error rather than `EFBIG`,
            // even if they would extend the file past `RLIMIT_FSIZE`.
            assert_eq!(
                file.fallocate(&current_task, FallocMode::Zero { keep_size: false }, 4096, 4096),
                error!(EOPNOTSUPP)
            );
            assert!(!take_sigxfsz());

            // Linux tmpfs enforces `RLIMIT_FSIZE` even when `keep_size` leaves `st_size` unchanged.
            for keep_size in [false, true] {
                assert_eq!(
                    file.fallocate(&current_task, FallocMode::Allocate { keep_size }, 4096, 4096),
                    error!(EFBIG)
                );
                assert!(take_sigxfsz());
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_truncate_rlimit_fsize() {
        spawn_kernel_and_run(async |current_task| {
            let node = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "truncate_rlimit".into(),
                    mode!(IFREG, 0o666),
                    DeviceId::NONE,
                )
                .expect("create_node");
            let file = current_task
                .open_file("truncate_rlimit".into(), OpenFlags::RDWR)
                .expect("open truncate_rlimit");
            file.ftruncate(&current_task, 4096).expect("ftruncate before setting the limit");
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::FSIZE, starnix_uapi::rlimit { rlim_cur: 1024, rlim_max: 1024 });
            let take_sigxfsz = || {
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == SIGXFSZ)
                    .is_some()
            };

            // Shrinking a file already larger than `RLIMIT_FSIZE` succeeds, even if the new length
            // remains above the limit.
            assert_eq!(file.ftruncate(&current_task, 2048), Ok(()));
            assert_eq!(node.truncate(&current_task, 1536), Ok(()));
            assert_eq!(node.entry.node.info().size, 1536);
            assert!(!take_sigxfsz());

            // Growing past `RLIMIT_FSIZE` raises `SIGXFSZ` and fails with `EFBIG`.
            assert_eq!(file.ftruncate(&current_task, 2048), error!(EFBIG));
            assert!(take_sigxfsz());
            assert_eq!(node.truncate(&current_task, 2048), error!(EFBIG));
            assert!(take_sigxfsz());
            assert_eq!(node.entry.node.info().size, 1536);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_truncate_non_regular_file_ignores_rlimit_fsize() {
        spawn_kernel_and_run(async |current_task| {
            let node = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "truncate_fifo".into(),
                    mode!(IFIFO, 0o666),
                    DeviceId::NONE,
                )
                .expect("create_node");
            current_task
                .thread_group()
                .limits
                .lock()
                .set(Resource::FSIZE, starnix_uapi::rlimit { rlim_cur: 1024, rlim_max: 1024 });

            // Truncating a FIFO past `RLIMIT_FSIZE` fails with `EINVAL`, not `EFBIG`, and does not
            // raise `SIGXFSZ`.
            assert_eq!(node.truncate(&current_task, 4096), error!(EINVAL));
            let file = current_task
                .open_file("truncate_fifo".into(), OpenFlags::RDWR | OpenFlags::NONBLOCK)
                .expect("open truncate_fifo");
            assert_eq!(file.ftruncate(&current_task, 4096), error!(EINVAL));
            assert!(
                current_task
                    .write()
                    .signals_mut()
                    .take_next_where(|sig| sig.signal == SIGXFSZ)
                    .is_none()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_update_ctime_mtime_timestamp_policy() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let sentinel_ctime = UtcInstant::from_nanos(1);
            let sentinel_mtime = UtcInstant::from_nanos(2);
            let reset_timestamps = |node: &FsNodeHandle| {
                node.update_info(|info| {
                    info.time_status_change = sentinel_ctime;
                    info.time_modify = sentinel_mtime;
                });
            };

            // 1. `VfsManaged` (default, e.g., tmpfs): `update_ctime`, `update_ctime_mtime`, and
            // `update_ctime_mtime_for_write` update timestamps locally.
            let unmanaged = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "unmanaged_ts".into(),
                    mode!(IFREG, 0o666),
                    DeviceId::NONE,
                )
                .expect("create_node");
            let node = &unmanaged.entry.node;
            assert_eq!(node.timestamp_policy, TimestampPolicy::VfsManaged);
            assert!(!node.fs_manages_timestamps());

            reset_timestamps(node);
            node.update_ctime();
            {
                let info = node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_modify, sentinel_mtime);
            }

            node.update_info(|info| {
                info.time_status_change = sentinel_ctime;
                info.time_modify = sentinel_mtime;
                info.mode |= FileMode::ISUID;
            });
            let suid_mode = node.info().mode;
            assert!(!node.has_no_privileges());
            node.update_ctime_mtime();
            {
                let info = node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_status_change, info.time_modify);
                assert_eq!(info.mode, suid_mode);
            }
            assert!(!node.has_no_privileges());

            reset_timestamps(node);
            node.update_ctime_mtime_for_write();
            {
                let info = node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_status_change, info.time_modify);
            }

            // 2. `SkipWriteUpdates` (e.g., tracefs): `update_ctime`, `update_ctime_mtime`,
            // `truncate`, and `truncate_after_open` (`O_TRUNC`) update timestamps locally, while
            // `update_ctime_mtime_for_write` and `write` leave both `ctime` and `mtime` unchanged.
            let skip_write_fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                ConfigurableTimestampsFs { timestamp_policy: TimestampPolicy::SkipWriteUpdates },
                FileSystemOptions::default(),
            )
            .expect("create skip_write fs");
            let skip_write_node = FsNode::new_uncached(
                1,
                MemoryRegularNode::new(current_task.kernel()).expect("memory regular node"),
                &skip_write_fs,
                FsNodeInfo::new(mode!(IFREG, 0o666), FsCred::root()),
                FsNodeFlags::empty(),
            );
            assert_eq!(skip_write_node.timestamp_policy, TimestampPolicy::SkipWriteUpdates);
            assert!(!skip_write_node.fs_manages_timestamps());

            reset_timestamps(&skip_write_node);
            skip_write_node.update_ctime();
            {
                let info = skip_write_node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_modify, sentinel_mtime);
            }

            reset_timestamps(&skip_write_node);
            skip_write_node.update_ctime_mtime();
            {
                let info = skip_write_node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_status_change, info.time_modify);
            }

            reset_timestamps(&skip_write_node);
            skip_write_node.update_ctime_mtime_for_write();
            {
                let info = skip_write_node.info();
                assert_eq!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_modify, sentinel_mtime);
            }

            let skip_write_file =
                NamespaceNode::new_anonymous_unrooted(&current_task, skip_write_node.clone())
                    .open(&current_task, OpenAccessCheck::skip(OpenFlags::RDWR))
                    .expect("open skip_write node");
            reset_timestamps(&skip_write_node);
            let mut input = VecInputBuffer::new(b"hello");
            assert_eq!(skip_write_file.write(&current_task, &mut input).expect("write"), 5);
            {
                let info = skip_write_node.info();
                assert_eq!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_modify, sentinel_mtime);
            }

            reset_timestamps(&skip_write_node);
            skip_write_node.truncate(&current_task, &mount, 0).expect("truncate");
            {
                let info = skip_write_node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_status_change, info.time_modify);
            }

            reset_timestamps(&skip_write_node);
            skip_write_node.truncate_after_open(&current_task).expect("truncate_after_open");
            {
                let info = skip_write_node.info();
                assert_ne!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_status_change, info.time_modify);
            }

            // 3. `FilesystemManaged`: `update_ctime`, `update_ctime_mtime`, and
            // `update_ctime_mtime_for_write` skip local timestamp updates.
            let managed_fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Uncached,
                ConfigurableTimestampsFs { timestamp_policy: TimestampPolicy::FilesystemManaged },
                FileSystemOptions::default(),
            )
            .expect("create managed fs");
            let managed_node = FsNode::new_uncached(
                1,
                SpecialNode,
                &managed_fs,
                FsNodeInfo::new(mode!(IFREG, 0o666), FsCred::root()),
                FsNodeFlags::empty(),
            );
            assert_eq!(managed_node.timestamp_policy, TimestampPolicy::FilesystemManaged);
            assert!(managed_node.fs_manages_timestamps());
            reset_timestamps(&managed_node);
            managed_node.update_ctime();
            managed_node.update_ctime_mtime();
            managed_node.update_ctime_mtime_for_write();
            {
                let info = managed_node.info();
                assert_eq!(info.time_status_change, sentinel_ctime);
                assert_eq!(info.time_modify, sentinel_mtime);
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_update_attributes_keeps_ctime_monotonic() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            for timestamp_policy in [
                TimestampPolicy::VfsManaged,
                TimestampPolicy::SkipWriteUpdates,
                TimestampPolicy::FilesystemManaged,
            ] {
                let fs_manages_timestamps = timestamp_policy == TimestampPolicy::FilesystemManaged;
                let fixture = make_recording_node(
                    current_task.kernel(),
                    timestamp_policy,
                    FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
                );
                let future_ctime = UtcInstant::from_nanos(
                    utc::utc_now().into_nanos().saturating_add(60_000_000_000),
                );
                fixture.node.update_info(|info| {
                    info.time_status_change = future_ctime;
                });

                // `chmod` and `set_attributes` (`utimensat`/`chown`) must strictly advance cached
                // `time_status_change` rather than regressing below an existing later timestamp.
                fixture
                    .node
                    .chmod(&current_task, &mount, mode!(IFREG, 0o600))
                    .expect("chmod with future ctime");
                assert_eq!(
                    fixture.node.info().time_status_change,
                    UtcInstant::from_nanos(future_ctime.into_nanos() + 1)
                );

                fixture
                    .node
                    .set_attributes(
                        &current_task,
                        &mount,
                        FsNodeAttributesUpdate {
                            atime: Some(UtcInstant::from_nanos(1234)),
                            mtime: Some(UtcInstant::from_nanos(5678)),
                            ..Default::default()
                        },
                    )
                    .expect("utimens with future ctime");
                assert_eq!(
                    fixture.node.info().time_status_change,
                    UtcInstant::from_nanos(future_ctime.into_nanos() + 2)
                );

                // `update_ctime` and `update_ctime_mtime` on `VfsManaged` and `SkipWriteUpdates`
                // nodes must also advance strictly past a future `time_status_change` rather than
                // stepping back to `utc::utc_now()`.
                if !fs_manages_timestamps {
                    fixture.node.update_ctime();
                    assert_eq!(
                        fixture.node.info().time_status_change,
                        UtcInstant::from_nanos(future_ctime.into_nanos() + 3)
                    );
                    fixture.node.update_ctime_mtime();
                    let info = fixture.node.info();
                    assert_eq!(
                        info.time_status_change,
                        UtcInstant::from_nanos(future_ctime.into_nanos() + 4)
                    );
                    assert_eq!(info.time_modify, info.time_status_change);
                }

                // An earlier `time_status_change` advances to at least `utc_now()` for `VfsManaged`
                // and `SkipWriteUpdates` nodes, while `FilesystemManaged` bumps by `+1ns` to stay
                // anchored in the backing filesystem's clock domain until the next refresh.
                let past_ctime = UtcInstant::from_nanos(1);
                fixture.node.update_info(|info| {
                    info.time_status_change = past_ctime;
                });
                let before_update = utc::utc_now();
                fixture
                    .node
                    .chmod(&current_task, &mount, mode!(IFREG, 0o640))
                    .expect("chmod with past ctime");
                if fs_manages_timestamps {
                    assert_eq!(
                        fixture.node.info().time_status_change,
                        UtcInstant::from_nanos(past_ctime.into_nanos() + 1)
                    );
                } else {
                    assert!(fixture.node.info().time_status_change >= before_update);
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_advance_ctime_to() {
        spawn_kernel_and_run(async |current_task| {
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let advanced_ctime = UtcInstant::from_nanos(
                fixture.node.info().time_status_change.into_nanos().saturating_add(10_000),
            );
            fixture.node.advance_ctime_to(advanced_ctime);
            assert_eq!(fixture.node.info().time_status_change, advanced_ctime);
            fixture
                .node
                .advance_ctime_to(UtcInstant::from_nanos(advanced_ctime.into_nanos() - 5_000));
            assert_eq!(fixture.node.info().time_status_change, advanced_ctime);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_advance_ctime_past() {
        spawn_kernel_and_run(async |current_task| {
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let jumped_ctime = UtcInstant::from_nanos(
                fixture.node.info().time_status_change.into_nanos().saturating_add(10_000),
            );
            fixture.node.advance_ctime_past(jumped_ctime);
            assert_eq!(fixture.node.info().time_status_change, jumped_ctime);

            // Equal and older `min_ctime` values still advance strictly by `+1ns`.
            fixture.node.advance_ctime_past(jumped_ctime);
            let after_equal = UtcInstant::from_nanos(jumped_ctime.into_nanos() + 1);
            assert_eq!(fixture.node.info().time_status_change, after_equal);

            fixture
                .node
                .advance_ctime_past(UtcInstant::from_nanos(jumped_ctime.into_nanos() - 5_000));
            assert_eq!(
                fixture.node.info().time_status_change,
                UtcInstant::from_nanos(after_equal.into_nanos() + 1)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_clamp_ctime_past() {
        let prev = UtcInstant::from_nanos(1_000);
        assert_eq!(
            FsNode::clamp_ctime_past(UtcInstant::from_nanos(1_500), prev),
            UtcInstant::from_nanos(1_500)
        );
        assert_eq!(FsNode::clamp_ctime_past(prev, prev), UtcInstant::from_nanos(1_001));
        assert_eq!(
            FsNode::clamp_ctime_past(UtcInstant::from_nanos(500), prev),
            UtcInstant::from_nanos(1_001)
        );
        let max = UtcInstant::from_nanos(i64::MAX);
        assert_eq!(FsNode::clamp_ctime_past(max, max), max);
        assert_eq!(FsNode::clamp_ctime_past(prev, max), max);
    }

    #[::fuchsia::test]
    async fn test_validate_update_attributes_runs_before_mutator() {
        struct RejectingUpdateAttrsNode;

        impl FsNodeOps for RejectingUpdateAttrsNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(EIO)
            }

            fn validate_update_attributes(&self) -> Result<(), Errno> {
                error!(EIO)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let node = FsNode::new_uncached(
                1,
                RejectingUpdateAttrsNode,
                &root.entry.node.fs(),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
                FsNodeFlags::empty(),
            );

            let mut mutator_called = false;
            assert_eq!(
                node.update_attributes(&current_task, FsNodeAttrFlags::empty(), |_info| {
                    mutator_called = true;
                    error!(EPERM)
                }),
                error!(EIO)
            );
            assert!(!mutator_called);

            assert_eq!(
                node.update_attributes(&current_task, FsNodeAttrFlags::empty(), |_info| {
                    mutator_called = true;
                    Ok(())
                }),
                error!(EIO)
            );
            assert!(!mutator_called);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_open_acquires_write_guard_before_create_file_ops() {
        struct CountingOpenNode {
            create_file_ops_called: Arc<AtomicBool>,
            fail_open: Arc<AtomicBool>,
        }

        impl FsNodeOps for CountingOpenNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                node: &FsNode,
                _current_task: &CurrentTask,
                flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                self.create_file_ops_called.store(true, Ordering::SeqCst);
                if flags.can_write() {
                    assert_eq!(
                        node.create_write_guard(FileWriteGuardMode::ExecMapping).unwrap_err(),
                        errno!(ETXTBSY)
                    );
                }
                if self.fail_open.load(Ordering::SeqCst) {
                    return error!(EIO);
                }
                Ok(Box::new(crate::device::mem::DevNull))
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let called = Arc::new(AtomicBool::new(false));
            let fail_open = Arc::new(AtomicBool::new(false));
            let node = FsNode::new_uncached(
                1,
                CountingOpenNode {
                    create_file_ops_called: called.clone(),
                    fail_open: fail_open.clone(),
                },
                &root.entry.node.fs(),
                FsNodeInfo::new(mode!(IFREG, 0o755), FsCred::root()),
                FsNodeFlags::empty(),
            );
            let dir_entry = crate::vfs::DirEntry::new_uncached(node.clone(), None, "".into());
            let ns_node = NamespaceNode::new_anonymous(dir_entry.clone());

            let exec_guard = node
                .create_write_guard(FileWriteGuardMode::ExecMapping)
                .expect("acquire exec guard");

            assert_eq!(
                ns_node.open(&current_task, OpenFlags::WRONLY).unwrap_err(),
                errno!(ETXTBSY)
            );
            assert!(!called.load(Ordering::SeqCst));

            assert_eq!(
                dir_entry.open_anonymous(&current_task, OpenFlags::RDWR).unwrap_err(),
                errno!(ETXTBSY)
            );
            assert!(!called.load(Ordering::SeqCst));

            std::mem::drop(exec_guard);

            // Once `ExecMapping` is released, writable open succeeds and adopts the `WriteFile`
            // guard (blocking `ExecMapping` while the file remains open, and releasing it cleanly
            // once the file is dropped and released).
            let file = ns_node.open(&current_task, OpenFlags::WRONLY).expect("open WRONLY");
            assert!(called.load(Ordering::SeqCst));
            assert_eq!(
                node.create_write_guard(FileWriteGuardMode::ExecMapping).unwrap_err(),
                errno!(ETXTBSY)
            );
            std::mem::drop(file);
            current_task.trigger_delayed_releaser();
            let exec_guard = node
                .create_write_guard(FileWriteGuardMode::ExecMapping)
                .expect("exec guard after releasing writable file");
            std::mem::drop(exec_guard);

            let anon_file =
                dir_entry.open_anonymous(&current_task, OpenFlags::RDWR).expect("open_anonymous");
            assert_eq!(
                node.create_write_guard(FileWriteGuardMode::ExecMapping).unwrap_err(),
                errno!(ETXTBSY)
            );
            std::mem::drop(anon_file);
            current_task.trigger_delayed_releaser();
            let exec_guard = node
                .create_write_guard(FileWriteGuardMode::ExecMapping)
                .expect("exec guard after releasing anonymous writable file");
            std::mem::drop(exec_guard);

            // If `create_file_ops()` fails after the `WriteFile` guard was pre-acquired, the guard
            // must be released on the error path.
            fail_open.store(true, Ordering::SeqCst);
            called.store(false, Ordering::SeqCst);
            assert_eq!(ns_node.open(&current_task, OpenFlags::WRONLY).unwrap_err(), errno!(EIO));
            assert!(called.load(Ordering::SeqCst));
            let exec_guard = node
                .create_write_guard(FileWriteGuardMode::ExecMapping)
                .expect("exec guard after failed open");
            std::mem::drop(exec_guard);

            called.store(false, Ordering::SeqCst);
            assert_eq!(
                dir_entry.open_anonymous(&current_task, OpenFlags::RDWR).unwrap_err(),
                errno!(EIO)
            );
            assert!(called.load(Ordering::SeqCst));
            let exec_guard = node
                .create_write_guard(FileWriteGuardMode::ExecMapping)
                .expect("exec guard after failed open_anonymous");
            std::mem::drop(exec_guard);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_open_access_mode_3_noatime() {
        const OWNER_UID: uid_t = 1000;
        const OWNER_GID: gid_t = 1000;
        const NON_OWNER_UID: uid_t = 2000;
        const NON_OWNER_GID: gid_t = 2000;

        spawn_kernel_and_run(async |current_task| {
            let namespace_node = current_task
                .fs()
                .root()
                .create_node(
                    &current_task,
                    "noatime_mode3".into(),
                    mode!(IFREG, 0o666),
                    DeviceId::NONE,
                )
                .expect("create_node");
            namespace_node.entry.node.update_info(|info| {
                info.uid = OWNER_UID;
                info.gid = OWNER_GID;
            });

            // Non-owner without CAP_FOWNER is rejected with EPERM for access mode 3 + O_NOATIME.
            current_task.set_creds(Credentials::with_ids(NON_OWNER_UID, NON_OWNER_GID));
            assert_eq!(
                namespace_node
                    .open(&current_task, OpenFlags::ACCESS_MASK | OpenFlags::NOATIME)
                    .err(),
                Some(errno!(EPERM))
            );

            // Access mode 3 without O_NOATIME, O_PATH + O_NOATIME, and explicit skip all succeed.
            assert!(namespace_node.open(&current_task, OpenFlags::ACCESS_MASK).is_ok());
            assert!(
                namespace_node
                    .open(
                        &current_task,
                        OpenFlags::ACCESS_MASK | OpenFlags::PATH | OpenFlags::NOATIME,
                    )
                    .is_ok()
            );
            assert!(
                namespace_node
                    .open(
                        &current_task,
                        OpenAccessCheck::skip(OpenFlags::ACCESS_MASK | OpenFlags::NOATIME),
                    )
                    .is_ok()
            );

            // Owner without CAP_FOWNER is allowed.
            current_task.set_creds(Credentials::with_ids(OWNER_UID, OWNER_GID));
            assert!(
                namespace_node
                    .open(&current_task, OpenFlags::ACCESS_MASK | OpenFlags::NOATIME)
                    .is_ok()
            );

            // Non-owner with CAP_FOWNER is allowed.
            let mut fowner_creds = Credentials::with_ids(NON_OWNER_UID, NON_OWNER_GID);
            fowner_creds.cap_effective = CAP_FOWNER;
            current_task.set_creds(fowner_creds);
            assert!(
                namespace_node
                    .open(&current_task, OpenFlags::ACCESS_MASK | OpenFlags::NOATIME)
                    .is_ok()
            );
        })
        .await;
    }

    struct ConfigurableTimestampsFs {
        timestamp_policy: TimestampPolicy,
    }

    impl FileSystemOps for ConfigurableTimestampsFs {
        fn statfs(
            &self,
            _fs: &FileSystem,
            _current_task: &CurrentTask,
        ) -> Result<starnix_uapi::statfs, Errno> {
            Ok(Default::default())
        }

        fn name(&self) -> &'static FsStr {
            "configurable_ts".into()
        }

        fn timestamp_policy(&self) -> TimestampPolicy {
            self.timestamp_policy
        }
    }

    struct RecordingUpdateAttrsNode {
        recorded: Arc<Mutex<Vec<FsNodeAttrFlags>>>,
        fail_with: Arc<Mutex<Option<Errno>>>,
    }

    impl FsNodeOps for RecordingUpdateAttrsNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            error!(EIO)
        }

        fn update_attributes(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _info: &FsNodeInfo,
            has: FsNodeAttrFlags,
            _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        ) -> Result<(), Errno> {
            self.recorded.lock().push(has);
            if let Some(err) = self.fail_with.lock().clone() {
                return Err(err);
            }
            Ok(())
        }
    }

    struct RecordingNodeFixture {
        _fs: FileSystemHandle,
        node: FsNodeHandle,
        recorded: Arc<Mutex<Vec<FsNodeAttrFlags>>>,
        fail_with: Arc<Mutex<Option<Errno>>>,
    }

    fn make_recording_node(
        kernel: &Kernel,
        timestamp_policy: TimestampPolicy,
        info: FsNodeInfo,
    ) -> RecordingNodeFixture {
        let fs = FileSystem::new(
            kernel,
            CacheMode::Uncached,
            ConfigurableTimestampsFs { timestamp_policy },
            FileSystemOptions::default(),
        )
        .expect("create recording fs");
        let recorded = Arc::new(Mutex::new(Vec::new()));
        let fail_with = Arc::new(Mutex::new(None));
        let node = FsNode::new_uncached(
            1,
            RecordingUpdateAttrsNode { recorded: recorded.clone(), fail_with: fail_with.clone() },
            &fs,
            info,
            FsNodeFlags::empty(),
        );
        RecordingNodeFixture { _fs: fs, node, recorded, fail_with }
    }

    #[::fuchsia::test]
    async fn test_set_attributes_forwards_requested_timestamps_even_when_unchanged() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let cached_atime = UtcInstant::from_nanos(100);
            let cached_mtime = UtcInstant::from_nanos(200);
            let sentinel_ctime = UtcInstant::from_nanos(1);

            // Explicit timestamp updates matching Starnix's cached values must still be forwarded
            // to `FsNodeOps::update_attributes` regardless of the filesystem's `TimestampPolicy`,
            // while `time_status_change` is updated locally only when
            // `timestamp_policy != TimestampPolicy::FilesystemManaged`.
            for timestamp_policy in [
                TimestampPolicy::FilesystemManaged,
                TimestampPolicy::SkipWriteUpdates,
                TimestampPolicy::VfsManaged,
            ] {
                let fixture = make_recording_node(
                    current_task.kernel(),
                    timestamp_policy,
                    FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
                );
                assert_eq!(fixture.node.timestamp_policy, timestamp_policy);
                fixture.node.update_info(|info| {
                    info.time_access = cached_atime;
                    info.time_modify = cached_mtime;
                    info.time_status_change = sentinel_ctime;
                });

                fixture
                    .node
                    .set_attributes(
                        &current_task,
                        &mount,
                        FsNodeAttributesUpdate {
                            atime: Some(cached_atime),
                            mtime: Some(cached_mtime),
                            ..Default::default()
                        },
                    )
                    .expect("cached timestamp update");
                assert_eq!(
                    *fixture.recorded.lock(),
                    vec![FsNodeAttrFlags::TIME_ACCESS | FsNodeAttrFlags::TIME_MODIFY]
                );
                if timestamp_policy == TimestampPolicy::FilesystemManaged {
                    assert_eq!(
                        fixture.node.info().time_status_change,
                        UtcInstant::from_nanos(sentinel_ctime.into_nanos() + 1)
                    );
                } else {
                    assert_ne!(fixture.node.info().time_status_change, sentinel_ctime);
                }

                fixture.recorded.lock().clear();
                fixture
                    .node
                    .set_attributes(
                        &current_task,
                        &mount,
                        FsNodeAttributesUpdate {
                            mode: Some(FileMode::from_bits(0o600)),
                            mtime: Some(cached_mtime),
                            ..Default::default()
                        },
                    )
                    .expect("mode + cached mtime update");
                assert_eq!(
                    *fixture.recorded.lock(),
                    vec![FsNodeAttrFlags::MODE | FsNodeAttrFlags::TIME_MODIFY]
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_sets_mode_flag_on_uid_or_gid_change() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o4755), FsCred { uid: 1000, gid: 1000 }),
            );

            // Re-specifying the same SUID mode alongside a UID change leaves `info.mode`
            // equal to `new_info.mode`, but must still pass `FsNodeAttrFlags::MODE` to
            // `FsNodeOps::update_attributes`.
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2000),
                        mode: Some(FileMode::from_bits(0o4755)),
                        ..Default::default()
                    },
                )
                .expect("uid + same mode update");
            assert_eq!(
                *fixture.recorded.lock(),
                vec![FsNodeAttrFlags::UID | FsNodeAttrFlags::MODE]
            );
            assert_eq!(fixture.node.info().uid, 2000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o4755));

            // Same behavior for a GID change combined with a matching mode.
            fixture.recorded.lock().clear();
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        group: Some(2000),
                        mode: Some(FileMode::from_bits(0o4755)),
                        ..Default::default()
                    },
                )
                .expect("gid + same mode update");
            assert_eq!(
                *fixture.recorded.lock(),
                vec![FsNodeAttrFlags::GID | FsNodeAttrFlags::MODE]
            );
            assert_eq!(fixture.node.info().gid, 2000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o4755));

            // Explicit no-op UID/GID/mode update still forwards the requested flags.
            fixture.recorded.lock().clear();
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2000),
                        group: Some(2000),
                        mode: Some(FileMode::from_bits(0o4755)),
                        ..Default::default()
                    },
                )
                .expect("noop uid/gid/mode update");
            assert_eq!(
                *fixture.recorded.lock(),
                vec![FsNodeAttrFlags::UID | FsNodeAttrFlags::GID | FsNodeAttrFlags::MODE]
            );

            // An empty update returns early without invoking `FsNodeOps::update_attributes`.
            fixture.recorded.lock().clear();
            fixture
                .node
                .set_attributes(&current_task, &mount, FsNodeAttributesUpdate::default())
                .expect("empty update");
            assert!(fixture.recorded.lock().is_empty());

            // Updating `mode` only modifies `FileMode::PERMISSIONS` and preserves `IFMT`.
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        mode: Some(FileMode::IFDIR | FileMode::from_bits(0o644)),
                        ..Default::default()
                    },
                )
                .expect("mode preserves IFMT");
            assert_eq!(*fixture.recorded.lock(), vec![FsNodeAttrFlags::MODE]);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o644));

            // Changing UID without requesting `mode` on a non-SUID file does not set `MODE`.
            fixture.recorded.lock().clear();
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { owner: Some(3000), ..Default::default() },
                )
                .expect("uid only update");
            assert_eq!(*fixture.recorded.lock(), vec![FsNodeAttrFlags::UID]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_clears_suid_sgid_on_owner_or_group_update() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;

            // Regular file: mutating and no-op `owner`/`group` updates with `mode: None` clear
            // `S_ISUID` and `S_ISGID` (with `S_IXGRP`), emit `FsNodeAttrFlags::MODE`, and set
            // `HAS_NO_PRIVILEGES`.
            let cases = [
                (
                    "mutating uid clears S_ISUID",
                    mode!(IFREG, 0o4755),
                    FsNodeAttributesUpdate { owner: Some(2000), ..Default::default() },
                    2000,
                    1000,
                    FsNodeAttrFlags::UID | FsNodeAttrFlags::MODE,
                ),
                (
                    "noop uid clears S_ISUID",
                    mode!(IFREG, 0o4755),
                    FsNodeAttributesUpdate { owner: Some(1000), ..Default::default() },
                    1000,
                    1000,
                    FsNodeAttrFlags::UID | FsNodeAttrFlags::MODE,
                ),
                (
                    "mutating gid clears S_ISGID",
                    mode!(IFREG, 0o2755),
                    FsNodeAttributesUpdate { group: Some(2000), ..Default::default() },
                    1000,
                    2000,
                    FsNodeAttrFlags::GID | FsNodeAttrFlags::MODE,
                ),
                (
                    "noop gid clears S_ISGID",
                    mode!(IFREG, 0o2755),
                    FsNodeAttributesUpdate { group: Some(1000), ..Default::default() },
                    1000,
                    1000,
                    FsNodeAttrFlags::GID | FsNodeAttrFlags::MODE,
                ),
            ];
            for (label, initial_mode, update, expected_uid, expected_gid, expected_flags) in cases {
                let fixture = make_recording_node(
                    current_task.kernel(),
                    TimestampPolicy::VfsManaged,
                    FsNodeInfo::new(initial_mode, FsCred { uid: 1000, gid: 1000 }),
                );
                assert!(!fixture.node.has_no_privileges(), "{label}");
                fixture.node.set_attributes(&current_task, &mount, update).expect(label);
                assert_eq!(fixture.node.info().uid, expected_uid, "{label}");
                assert_eq!(fixture.node.info().gid, expected_gid, "{label}");
                assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o755), "{label}");
                assert_eq!(*fixture.recorded.lock(), vec![expected_flags], "{label}");
                assert!(fixture.node.has_no_privileges(), "{label}");
            }

            // Regular file with `S_ISGID` and without `S_IXGRP` (mandatory locking): preserved when
            // the caller is in the original group or holds `CAP_FSETID` (root), and cleared when
            // an unprivileged owner is not in the original group.
            let lock_fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o2644), FsCred { uid: 1000, gid: 2000 }),
            );
            lock_fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { owner: Some(1000), ..Default::default() },
                )
                .expect("root preserves mandatory-lock S_ISGID");
            assert_eq!(lock_fixture.node.info().mode, mode!(IFREG, 0o2644));
            assert_eq!(*lock_fixture.recorded.lock(), vec![FsNodeAttrFlags::UID]);

            current_task.set_creds(Credentials::with_ids(1000, 2000));
            lock_fixture.recorded.lock().clear();
            lock_fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { group: Some(2000), ..Default::default() },
                )
                .expect("owner in original group preserves mandatory-lock S_ISGID");
            assert_eq!(lock_fixture.node.info().mode, mode!(IFREG, 0o2644));
            assert_eq!(*lock_fixture.recorded.lock(), vec![FsNodeAttrFlags::GID]);

            current_task.set_creds(Credentials::with_ids(1000, 1000));
            lock_fixture.recorded.lock().clear();
            lock_fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { group: Some(2000), ..Default::default() },
                )
                .expect("owner outside original group drops mandatory-lock S_ISGID");
            assert_eq!(lock_fixture.node.info().mode, mode!(IFREG, 0o644));
            assert_eq!(
                *lock_fixture.recorded.lock(),
                vec![FsNodeAttrFlags::GID | FsNodeAttrFlags::MODE]
            );

            // Directory: `S_ISUID` and `S_ISGID` are preserved on both mutating and no-op
            // `owner`/`group` updates when `mode` is `None`.
            current_task.set_creds(Credentials::with_ids(0, 0));
            let dir_fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFDIR, 0o6755), FsCred { uid: 1000, gid: 1000 }),
            );
            dir_fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { owner: Some(2000), ..Default::default() },
                )
                .expect("dir mutating uid preserves S_ISUID/S_ISGID");
            assert_eq!(dir_fixture.node.info().uid, 2000);
            assert_eq!(dir_fixture.node.info().mode, mode!(IFDIR, 0o6755));
            assert_eq!(*dir_fixture.recorded.lock(), vec![FsNodeAttrFlags::UID]);

            dir_fixture.recorded.lock().clear();
            dir_fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { group: Some(1000), ..Default::default() },
                )
                .expect("dir noop gid preserves S_ISUID/S_ISGID");
            assert_eq!(dir_fixture.node.info().mode, mode!(IFDIR, 0o6755));
            assert_eq!(*dir_fixture.recorded.lock(), vec![FsNodeAttrFlags::GID]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_clears_pending_time_access_update() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let cached_atime = UtcInstant::from_nanos(100);
            let new_atime = UtcInstant::from_nanos(200);
            let new_mtime = UtcInstant::from_nanos(300);
            let sentinel_ctime = UtcInstant::from_nanos(1);

            let managed = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::FilesystemManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            managed.node.update_info(|info| {
                info.time_access = cached_atime;
                info.time_status_change = sentinel_ctime;
                info.pending_time_access_update = true;
            });

            // Explicit `atime` matching the cached timestamp clears `pending_time_access_update`.
            managed
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { atime: Some(cached_atime), ..Default::default() },
                )
                .expect("explicit cached atime update");
            assert!(!managed.node.info().pending_time_access_update);
            assert_eq!(managed.node.info().time_access, cached_atime);
            assert_eq!(
                managed.node.info().time_status_change,
                UtcInstant::from_nanos(sentinel_ctime.into_nanos() + 1)
            );
            assert_eq!(*managed.recorded.lock(), vec![FsNodeAttrFlags::TIME_ACCESS]);

            // Updating `mtime` without `atime` leaves `pending_time_access_update` intact.
            managed.node.update_info(|info| {
                info.pending_time_access_update = true;
            });
            managed
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { mtime: Some(new_mtime), ..Default::default() },
                )
                .expect("mtime only update");
            assert!(managed.node.info().pending_time_access_update);
            assert_eq!(managed.node.info().time_modify, new_mtime);

            // Explicit new `atime` clears `pending_time_access_update`.
            managed
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { atime: Some(new_atime), ..Default::default() },
                )
                .expect("explicit new atime update");
            assert!(!managed.node.info().pending_time_access_update);
            assert_eq!(managed.node.info().time_access, new_atime);

            // Unmanaged filesystem clears `pending_time_access_update` on explicit `atime` and
            // behaves identically for `pending == true` and `pending == false`: both advance
            // `time_status_change` and forward `TIME_ACCESS` to `FsNodeOps::update_attributes`.
            for initial_pending in [true, false] {
                let unmanaged = make_recording_node(
                    current_task.kernel(),
                    TimestampPolicy::VfsManaged,
                    FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
                );
                unmanaged.node.update_info(|info| {
                    info.time_access = cached_atime;
                    info.time_status_change = sentinel_ctime;
                    info.pending_time_access_update = initial_pending;
                });
                unmanaged
                    .node
                    .set_attributes(
                        &current_task,
                        &mount,
                        FsNodeAttributesUpdate { atime: Some(cached_atime), ..Default::default() },
                    )
                    .expect("unmanaged explicit cached atime update");
                assert!(!unmanaged.node.info().pending_time_access_update);
                assert_eq!(unmanaged.node.info().time_access, cached_atime);
                assert_ne!(unmanaged.node.info().time_status_change, sentinel_ctime);
                assert_eq!(*unmanaged.recorded.lock(), vec![FsNodeAttrFlags::TIME_ACCESS]);
            }

            // `update_atime_mtime` (`utimensat(2)`) also clears `pending_time_access_update` when
            // updating `atime` (even to the cached value), preserves it on `mtime`-only updates,
            // and rolls it back when `FsNodeOps::update_attributes` fails.
            managed.node.update_info(|info| {
                info.time_access = cached_atime;
                info.pending_time_access_update = true;
            });
            managed.recorded.lock().clear();
            managed
                .node
                .update_atime_mtime(
                    &current_task,
                    &mount,
                    TimeUpdateType::Omit,
                    TimeUpdateType::Time(new_mtime),
                )
                .expect("update_atime_mtime mtime-only");
            assert!(managed.node.info().pending_time_access_update);
            assert_eq!(managed.node.info().time_modify, new_mtime);
            assert_eq!(*managed.recorded.lock(), vec![FsNodeAttrFlags::TIME_MODIFY]);

            *managed.fail_with.lock() = Some(errno!(EIO));
            assert_eq!(
                managed.node.update_atime_mtime(
                    &current_task,
                    &mount,
                    TimeUpdateType::Time(cached_atime),
                    TimeUpdateType::Omit,
                ),
                error!(EIO)
            );
            assert!(managed.node.info().pending_time_access_update);
            *managed.fail_with.lock() = None;

            managed.recorded.lock().clear();
            managed
                .node
                .update_atime_mtime(
                    &current_task,
                    &mount,
                    TimeUpdateType::Time(cached_atime),
                    TimeUpdateType::Omit,
                )
                .expect("update_atime_mtime cached atime");
            assert!(!managed.node.info().pending_time_access_update);
            assert_eq!(managed.node.info().time_access, cached_atime);
            assert_eq!(*managed.recorded.lock(), vec![FsNodeAttrFlags::TIME_ACCESS]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_noop_chown_killpriv_updates_ctime() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let node = &root
                .create_node(
                    &current_task,
                    "killpriv_ctime".into(),
                    mode!(IFREG, 0o755),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry
                .node;
            let mount = &root.mount;

            let cap_data = make_v2_file_cap(CAP_NET_BIND_SERVICE);
            let cap_bytes = cap_data.as_bytes();
            let cap_name: &FsStr = XATTR_NAME_CAPS.to_bytes().into();
            let sentinel_ctime = UtcInstant::from_nanos(1);
            let uid = node.info().uid;
            let gid = node.info().gid;

            let assert_clears_cap_and_updates_ctime =
                |label: &str, op: &dyn Fn() -> Result<(), Errno>| {
                    node.set_xattr(&current_task, mount, cap_name, cap_bytes, XattrOp::Create)
                        .expect(label);
                    assert!(!node.has_no_privileges(), "{label}");
                    node.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                    });
                    op().expect(label);
                    assert_eq!(
                        node.get_xattr(&current_task, mount, cap_name, 4096),
                        error!(ENODATA),
                        "{label}"
                    );
                    assert!(node.has_no_privileges(), "{label}");
                    assert_ne!(node.info().time_status_change, sentinel_ctime, "{label}");
                };

            // No-op UID and GID updates via `set_attributes`, as well as the shared `chown` path,
            // clear `security.capability` and advance `time_status_change`.
            assert_clears_cap_and_updates_ctime("noop uid set_attributes", &|| {
                node.set_attributes(
                    &current_task,
                    mount,
                    FsNodeAttributesUpdate { owner: Some(uid), ..Default::default() },
                )
            });
            assert_clears_cap_and_updates_ctime("noop gid set_attributes", &|| {
                node.set_attributes(
                    &current_task,
                    mount,
                    FsNodeAttributesUpdate { group: Some(gid), ..Default::default() },
                )
            });
            assert_clears_cap_and_updates_ctime("noop chown", &|| {
                node.chown(&current_task, mount, Some(uid), None)
            });

            // Once `security.capability` is gone, both a subsequent no-op `chown` and an explicit
            // no-op `set_attributes` still advance `ctime`.
            node.update_info(|info| {
                info.time_status_change = sentinel_ctime;
            });
            node.chown(&current_task, mount, Some(uid), None).expect("second noop chown");
            assert_ne!(node.info().time_status_change, sentinel_ctime);

            node.update_info(|info| {
                info.time_status_change = sentinel_ctime;
            });
            node.set_attributes(
                &current_task,
                mount,
                FsNodeAttributesUpdate { owner: Some(uid), ..Default::default() },
            )
            .expect("second noop uid set_attributes");
            assert_ne!(node.info().time_status_change, sentinel_ctime);

            // Updating only `mode`, `atime`, and/or `mtime` (with `owner` and `group` left `None`)
            // leaves `security.capability` intact and `has_no_privileges()` false.
            node.set_xattr(&current_task, mount, cap_name, cap_bytes, XattrOp::Create)
                .expect("set cap before non-chown set_attributes");
            assert!(!node.has_no_privileges());
            node.set_attributes(
                &current_task,
                mount,
                FsNodeAttributesUpdate {
                    mode: Some(FileMode::from_bits(0o750)),
                    atime: Some(UtcInstant::from_nanos(100)),
                    mtime: Some(UtcInstant::from_nanos(200)),
                    ..Default::default()
                },
            )
            .expect("mode/atime/mtime set_attributes");
            assert_eq!(
                node.get_xattr(&current_task, mount, cap_name, 4096),
                Ok(ValueOrSize::Value(cap_bytes.into()))
            );
            assert!(!node.has_no_privileges());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_rejects_u32_max_and_readonly_mount() {
        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let rw_mount = &root.mount;
            let initial_atime = UtcInstant::from_nanos(100);
            let initial_mtime = UtcInstant::from_nanos(200);
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred { uid: 1000, gid: 2000 }),
            );
            fixture.node.update_info(|info| {
                info.time_access = initial_atime;
                info.time_modify = initial_mtime;
            });

            let ro_mount: MountInfo = {
                let mounts_guard = current_task.kernel().mounts_lock();
                Some(
                    Mount::new(
                        &mounts_guard,
                        WhatToMount::Fs(root.entry.node.fs()),
                        MountpointFlags::RDONLY,
                    )
                    .expect("create read-only mount"),
                )
                .into()
            };

            let invalid_updates = [
                FsNodeAttributesUpdate { owner: Some(u32::MAX), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(u32::MAX), ..Default::default() },
                FsNodeAttributesUpdate {
                    owner: Some(u32::MAX),
                    mode: Some(FileMode::from_bits(0o600)),
                    ..Default::default()
                },
                FsNodeAttributesUpdate {
                    group: Some(u32::MAX),
                    mtime: Some(UtcInstant::from_nanos(999)),
                    ..Default::default()
                },
            ];

            // Sentinel `(uid_t)-1` / `(gid_t)-1` values are rejected with `EINVAL` on both
            // writable and read-only mounts (before checking read-only filesystem state).
            for update in invalid_updates {
                assert_eq!(
                    fixture.node.set_attributes(&current_task, rw_mount, update),
                    error!(EINVAL)
                );
                assert_eq!(
                    fixture.node.set_attributes(&current_task, &ro_mount, update),
                    error!(EINVAL)
                );
            }

            // Read-only mounts reject all attribute updates with `EROFS`, even as root.
            let ro_updates = [
                FsNodeAttributesUpdate::default(),
                FsNodeAttributesUpdate {
                    mode: Some(FileMode::from_bits(0o600)),
                    ..Default::default()
                },
                FsNodeAttributesUpdate { owner: Some(3000), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(3000), ..Default::default() },
                FsNodeAttributesUpdate {
                    atime: Some(UtcInstant::from_nanos(500)),
                    ..Default::default()
                },
                FsNodeAttributesUpdate {
                    mtime: Some(UtcInstant::from_nanos(600)),
                    ..Default::default()
                },
            ];
            for update in ro_updates {
                assert_eq!(
                    fixture.node.set_attributes(&current_task, &ro_mount, update),
                    error!(EROFS)
                );
            }

            assert!(fixture.recorded.lock().is_empty());
            let info = fixture.node.info();
            assert_eq!(info.uid, 1000);
            assert_eq!(info.gid, 2000);
            assert_eq!(info.mode, mode!(IFREG, 0o644));
            assert_eq!(info.time_access, initial_atime);
            assert_eq!(info.time_modify, initial_mtime);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_enforces_dac_and_owner_group_rules() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred { uid: 1000, gid: 2000 }),
            );
            let t1 = UtcInstant::from_nanos(500);
            let t2 = UtcInstant::from_nanos(600);

            // Non-owner without capabilities cannot update mode, timestamps, or uid/gid
            // (including unchanged uid/gid).
            current_task.set_creds(Credentials::with_ids(1001, 1001));
            for update in [
                FsNodeAttributesUpdate {
                    mode: Some(FileMode::from_bits(0o600)),
                    ..Default::default()
                },
                FsNodeAttributesUpdate { atime: Some(t1), ..Default::default() },
                FsNodeAttributesUpdate { mtime: Some(t1), ..Default::default() },
                FsNodeAttributesUpdate { owner: Some(1001), ..Default::default() },
                FsNodeAttributesUpdate { owner: Some(1000), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(1001), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(2000), ..Default::default() },
            ] {
                assert_eq!(
                    fixture.node.set_attributes(&current_task, &mount, update),
                    error!(EPERM)
                );
            }
            assert!(fixture.recorded.lock().is_empty());

            // Non-owner with `CAP_FOWNER` can update mode/timestamps, but still needs `CAP_CHOWN`
            // for ownership or group updates.
            let mut fowner_creds = Credentials::with_ids(1001, 1001);
            fowner_creds.cap_effective = CAP_FOWNER.into();
            current_task.set_creds(fowner_creds);
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        mode: Some(FileMode::from_bits(0o640)),
                        mtime: Some(t1),
                        ..Default::default()
                    },
                )
                .expect("CAP_FOWNER mode + mtime");
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o640));
            assert_eq!(fixture.node.info().time_modify, t1);
            for update in [
                FsNodeAttributesUpdate { owner: Some(1001), ..Default::default() },
                FsNodeAttributesUpdate { owner: Some(1000), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(1001), ..Default::default() },
                FsNodeAttributesUpdate { group: Some(2000), ..Default::default() },
            ] {
                assert_eq!(
                    fixture.node.set_attributes(&current_task, &mount, update),
                    error!(EPERM)
                );
            }

            // Unprivileged owner (`uid = 1000`, `gid = 1000`, supplementary group `3000`, NOT a
            // member of the file's existing `gid = 2000`) can pass unchanged `owner`/`group`
            // alongside other attributes (and via `chown`), can chgrp to supplementary group
            // `3000`, and gets `EPERM` when changing to an unmembered group or another owner.
            let mut owner_creds = Credentials::with_ids(1000, 1000);
            owner_creds.groups = vec![3000];
            current_task.set_creds(owner_creds);

            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(1000),
                        group: Some(2000),
                        mode: Some(FileMode::from_bits(0o600)),
                        atime: Some(t2),
                        ..Default::default()
                    },
                )
                .expect("owner unchanged group snapshot");
            assert_eq!(fixture.node.info().uid, 1000);
            assert_eq!(fixture.node.info().gid, 2000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o600));
            assert_eq!(fixture.node.info().time_access, t2);

            fixture
                .node
                .chown(&current_task, &mount, Some(1000), Some(2000))
                .expect("owner unchanged group chown");

            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { group: Some(4000), ..Default::default() },
                ),
                error!(EPERM)
            );
            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { owner: Some(1001), ..Default::default() },
                ),
                error!(EPERM)
            );
            assert_eq!(fixture.node.info().uid, 1000);
            assert_eq!(fixture.node.info().gid, 2000);

            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { group: Some(3000), ..Default::default() },
                )
                .expect("owner chgrp to supplementary group");
            assert_eq!(fixture.node.info().gid, 3000);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_chown_chmod_security_ordering() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let initial_mtime = UtcInstant::from_nanos(100);
            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::VfsManaged,
                FsNodeInfo::new(mode!(IFREG, 0o755), FsCred { uid: 1000, gid: 1000 }),
            );
            fixture.node.update_info(|info| {
                info.time_modify = initial_mtime;
            });

            // Owner holds `CAP_CHOWN` only (no `CAP_FOWNER`, no `CAP_FSETID`).
            let mut chown_only_creds = Credentials::with_ids(1000, 1000);
            chown_only_creds.cap_effective = CAP_CHOWN.into();
            current_task.set_creds(chown_only_creds);

            // Chowning to another UID while setting `S_ISUID` or timestamps must fail atomically:
            // `apply_chown` runs before `check_owner_or_fowner`, so post-chown `uid != fsuid`.
            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(0),
                        mode: Some(FileMode::from_bits(0o4755)),
                        ..Default::default()
                    },
                ),
                error!(EPERM)
            );
            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(0),
                        mtime: Some(UtcInstant::from_nanos(500)),
                        ..Default::default()
                    },
                ),
                error!(EPERM)
            );
            assert!(fixture.recorded.lock().is_empty());
            assert_eq!(fixture.node.info().uid, 1000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o755));
            assert_eq!(fixture.node.info().time_modify, initial_mtime);

            // Chowning to an unmembered GID while requesting `S_ISGID` must evaluate
            // `can_retain_sgid` against the post-chown GID (`3000`) and strip `S_ISGID`.
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        group: Some(3000),
                        mode: Some(FileMode::from_bits(0o2755)),
                        ..Default::default()
                    },
                )
                .expect("chown to unmembered gid + sgid mode");
            assert_eq!(fixture.node.info().gid, 3000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o755));

            // Conversely, chowning back to the caller's own GID (`1000`) while requesting
            // `S_ISGID` evaluates `can_retain_sgid` against post-chown `gid == 1000` and retains
            // `S_ISGID`.
            fixture
                .node
                .set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        group: Some(1000),
                        mode: Some(FileMode::from_bits(0o2755)),
                        ..Default::default()
                    },
                )
                .expect("chown back to member gid + sgid mode");
            assert_eq!(fixture.node.info().gid, 1000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o2755));

            // Non-owner holding only `CAP_CHOWN` (no `CAP_FOWNER`) cannot `set_attributes` on a
            // file with `S_ISGID` set.
            let mut non_owner_chown_only = Credentials::with_ids(2000, 2000);
            non_owner_chown_only.cap_effective = CAP_CHOWN.into();
            current_task.set_creds(non_owner_chown_only);
            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate { owner: Some(2000), ..Default::default() },
                ),
                error!(EPERM)
            );
            assert_eq!(fixture.node.info().uid, 1000);
            assert_eq!(fixture.node.info().mode, mode!(IFREG, 0o2755));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_enforces_no_exec_seal() {
        spawn_kernel_and_run(async |current_task| {
            let file =
                new_memfd(&current_task, "no_exec".into(), SealFlags::NO_EXEC, OpenFlags::RDWR)
                    .expect("new_memfd");
            let node = file.node();
            let mount = &file.name.mount;
            let initial_uid = node.info().uid;
            let initial_mtime = UtcInstant::from_nanos(100);
            node.update_info(|info| {
                info.time_modify = initial_mtime;
            });
            assert_eq!(node.info().mode, mode!(IFREG, 0o666));

            // Adding execute bits on a `SealFlags::NO_EXEC` node fails with `EPERM`, even when
            // combined with other valid updates, leaving all attributes unchanged.
            assert_eq!(
                node.set_attributes(
                    &current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        mode: Some(FileMode::from_bits(0o755)),
                        ..Default::default()
                    },
                ),
                error!(EPERM)
            );
            assert_eq!(
                node.set_attributes(
                    &current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        owner: Some(1234),
                        mode: Some(FileMode::from_bits(0o755)),
                        mtime: Some(UtcInstant::from_nanos(500)),
                        ..Default::default()
                    },
                ),
                error!(EPERM)
            );
            assert_eq!(node.info().uid, initial_uid);
            assert_eq!(node.info().mode, mode!(IFREG, 0o666));
            assert_eq!(node.info().time_modify, initial_mtime);

            // Non-execute permission updates remain allowed.
            node.set_attributes(
                &current_task,
                mount,
                FsNodeAttributesUpdate {
                    mode: Some(FileMode::from_bits(0o600)),
                    ..Default::default()
                },
            )
            .expect("non-exec mode update");
            assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_is_atomic_on_ops_update_error() {
        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let initial_atime = UtcInstant::from_nanos(100);
            let initial_mtime = UtcInstant::from_nanos(200);
            let initial_ctime = UtcInstant::from_nanos(300);

            let fixture = make_recording_node(
                current_task.kernel(),
                TimestampPolicy::FilesystemManaged,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred { uid: 1000, gid: 1000 }),
            );
            fixture.node.update_info(|info| {
                info.time_access = initial_atime;
                info.time_modify = initial_mtime;
                info.time_status_change = initial_ctime;
                info.pending_time_access_update = true;
            });
            *fixture.fail_with.lock() = Some(errno!(ENOSPC));

            assert_eq!(
                fixture.node.set_attributes(
                    &current_task,
                    &mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2000),
                        group: Some(3000),
                        mode: Some(FileMode::from_bits(0o600)),
                        atime: Some(UtcInstant::from_nanos(400)),
                        mtime: Some(UtcInstant::from_nanos(500)),
                    },
                ),
                error!(ENOSPC)
            );

            assert_eq!(
                *fixture.recorded.lock(),
                vec![
                    FsNodeAttrFlags::UID
                        | FsNodeAttrFlags::GID
                        | FsNodeAttrFlags::MODE
                        | FsNodeAttrFlags::TIME_ACCESS
                        | FsNodeAttrFlags::TIME_MODIFY,
                ]
            );
            let info = fixture.node.info();
            assert_eq!(info.uid, 1000);
            assert_eq!(info.gid, 1000);
            assert_eq!(info.mode, mode!(IFREG, 0o644));
            assert_eq!(info.time_access, initial_atime);
            assert_eq!(info.time_modify, initial_mtime);
            assert_eq!(info.time_status_change, initial_ctime);
            assert!(info.pending_time_access_update);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_enforces_selinux_setattr_on_noop_and_mutating_updates() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/micro_policies/hooks_tests_policy")
                    .to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            // Under `hooks_tests_policy`, `kernel_t` can create files with `unlabeled_file_t`
            // but lacks `file { setattr }` on `unlabeled_file_t`.
            let root = current_task.fs().root();
            let node = &root
                .create_node(
                    current_task,
                    "selinux_setattr".into(),
                    mode!(IFREG, 0o755),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry
                .node;
            let mount = &root.mount;

            let cap_data = make_v2_file_cap(CAP_NET_BIND_SERVICE);
            let cap_bytes = cap_data.as_bytes();
            let cap_name: &FsStr = XATTR_NAME_CAPS.to_bytes().into();
            node.set_xattr(current_task, mount, cap_name, cap_bytes, XattrOp::Create)
                .expect("set security.capability");

            let (uid, mode, atime) = {
                let info = node.info();
                (info.uid, info.mode, info.time_access)
            };

            // In enforcing mode, both no-op and mutating `set_attributes` calls are denied with
            // `EACCES`, and a denied no-op chown does not clear `security.capability`.
            security_server.set_enforcing(true);
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate { mode: Some(mode), ..Default::default() },
                ),
                error!(EACCES)
            );
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate { atime: Some(atime), ..Default::default() },
                ),
                error!(EACCES)
            );
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate { owner: Some(uid), ..Default::default() },
                ),
                error!(EACCES)
            );
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        mode: Some(FileMode::from_bits(0o600)),
                        ..Default::default()
                    },
                ),
                error!(EACCES)
            );
            assert_eq!(node.info().mode, mode!(IFREG, 0o755));

            // Passing `FsNodeAttrFlags::FORCE` bypasses the SELinux check, whereas omitting it
            // enforces `check_setattr_access` even on a no-op update.
            assert_eq!(
                node.update_attributes(current_task, FsNodeAttrFlags::MODE, |_| Ok(())),
                error!(EACCES)
            );
            node.update_attributes(
                current_task,
                FsNodeAttrFlags::MODE | FsNodeAttrFlags::FORCE,
                |_| Ok(()),
            )
            .expect("FORCE bypasses SELinux");

            // Switching to permissive mode confirms `security.capability` survived the denied
            // no-op chown and that subsequent updates succeed.
            security_server.set_enforcing(false);
            assert_eq!(
                node.get_xattr(current_task, mount, cap_name, 4096),
                Ok(ValueOrSize::Value(cap_bytes.into()))
            );
            node.set_attributes(
                current_task,
                mount,
                FsNodeAttributesUpdate { owner: Some(uid), ..Default::default() },
            )
            .expect("permissive noop chown");
            assert_eq!(node.get_xattr(current_task, mount, cap_name, 4096), error!(ENODATA));
            node.set_attributes(
                current_task,
                mount,
                FsNodeAttributesUpdate {
                    mode: Some(FileMode::from_bits(0o600)),
                    ..Default::default()
                },
            )
            .expect("permissive chmod");
            assert_eq!(node.info().mode, mode!(IFREG, 0o600));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_attributes_checks_selinux_before_dac() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/micro_policies/hooks_tests_policy")
                    .to_vec();
            security_server.set_enforcing(false);
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let root = current_task.fs().root();
            let node = &root
                .create_node(
                    current_task,
                    "selinux_order".into(),
                    mode!(IFREG, 0o4755),
                    DeviceId::NONE,
                )
                .expect("create_node")
                .entry
                .node;
            let mount = &root.mount;

            node.update_info(|info| {
                info.uid = 1;
                info.gid = 1;
                info.mode = mode!(IFREG, 0o4755);
            });

            let mut non_owner_creds = Credentials::with_ids(1000, 1000);
            non_owner_creds.cap_effective = Capabilities::empty();

            security_server.set_enforcing(true);
            current_task.set_creds(non_owner_creds);

            // Unprivileged non-owner lacking `file { setattr }` gets `EACCES` (not `EPERM`)
            // across combined and `atime`-only `set_attributes` calls.
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2),
                        mode: Some(FileMode::from_bits(0o600)),
                        atime: Some(UtcInstant::from_nanos(2000)),
                        ..Default::default()
                    },
                ),
                error!(EACCES)
            );
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        atime: Some(UtcInstant::from_nanos(2000)),
                        ..Default::default()
                    },
                ),
                error!(EACCES)
            );

            // Control: in permissive mode, SELinux passes and DAC returns `EPERM`.
            security_server.set_enforcing(false);
            assert_eq!(
                node.set_attributes(
                    current_task,
                    mount,
                    FsNodeAttributesUpdate {
                        owner: Some(2),
                        mode: Some(FileMode::from_bits(0o600)),
                        ..Default::default()
                    },
                ),
                error!(EPERM)
            );
            assert_eq!(node.info().uid, 1);
            assert_eq!(node.info().gid, 1);
            assert_eq!(node.info().mode, mode!(IFREG, 0o4755));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_xattr_updates_ctime_unless_fs_manages_timestamps() {
        const REMOVE_NORMAL: u32 = 0;
        const REMOVE_FAIL_EIO: u32 = 1;
        const REMOVE_RACE_ENODATA: u32 = 2;
        const REMOVE_ENOTSUP: u32 = 3;

        struct MemoryXattrNode {
            xattrs: MemoryXattrStorage,
            remove_mode: Arc<AtomicU32>,
        }
        impl FsNodeOps for MemoryXattrNode {
            fs_node_impl_not_dir!();

            fn get_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
                _size: usize,
            ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
                Ok(self.xattrs.get_xattr(name)?.into())
            }

            fn set_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
                value: &[u8],
                op: XattrOp,
            ) -> Result<(), Errno> {
                self.xattrs.set_xattr(name, value, op)
            }

            fn remove_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
            ) -> Result<(), Errno> {
                match self.remove_mode.load(Ordering::Relaxed) {
                    REMOVE_FAIL_EIO => error!(EIO),
                    REMOVE_RACE_ENODATA => error!(ENODATA),
                    REMOVE_ENOTSUP => error!(ENOTSUP),
                    _ => self.xattrs.remove_xattr(name),
                }
            }

            fn list_xattrs(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _size: usize,
            ) -> Result<ValueOrSize<Vec<FsString>>, Errno> {
                Ok(self.xattrs.list_xattrs()?.into())
            }

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(EIO)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let mount = current_task.fs().root().mount;
            let sentinel_ctime = UtcInstant::from_nanos(1);
            let sentinel_mtime = UtcInstant::from_nanos(2);
            let user_name: &FsStr = "user.ctime_test".into();
            let cap_name: &FsStr = XATTR_NAME_CAPS.to_bytes().into();
            let cap_bytes = make_v2_file_cap(CAP_NET_RAW).as_bytes().to_vec();

            for timestamp_policy in [
                TimestampPolicy::VfsManaged,
                TimestampPolicy::SkipWriteUpdates,
                TimestampPolicy::FilesystemManaged,
            ] {
                let expect_ctime_update = timestamp_policy != TimestampPolicy::FilesystemManaged;
                let fs = FileSystem::new(
                    current_task.kernel(),
                    CacheMode::Uncached,
                    ConfigurableTimestampsFs { timestamp_policy },
                    FileSystemOptions::default(),
                )
                .expect("create xattr fs");
                let remove_mode = Arc::new(AtomicU32::new(REMOVE_NORMAL));
                let node = FsNode::new_uncached(
                    1,
                    MemoryXattrNode {
                        xattrs: MemoryXattrStorage::default(),
                        remove_mode: remove_mode.clone(),
                    },
                    &fs,
                    FsNodeInfo::new(mode!(IFREG, 0o755), FsCred::root()),
                    FsNodeFlags::empty(),
                );
                assert_eq!(node.timestamp_policy, timestamp_policy);
                assert_eq!(node.fs_manages_timestamps(), !expect_ctime_update);

                let reset_sentinels = || {
                    node.update_info(|info| {
                        info.time_status_change = sentinel_ctime;
                        info.time_modify = sentinel_mtime;
                    });
                };

                // Failing set_xattr / remove_xattr must never advance ctime or mtime.
                reset_sentinels();
                assert_eq!(
                    node.set_xattr(current_task, &mount, user_name, b"v1", XattrOp::Replace),
                    error!(ENODATA)
                );
                assert_eq!(node.info().time_status_change, sentinel_ctime);
                assert_eq!(node.info().time_modify, sentinel_mtime);
                assert_eq!(node.remove_xattr(current_task, &mount, user_name), error!(ENODATA));
                assert_eq!(node.info().time_status_change, sentinel_ctime);
                assert_eq!(node.info().time_modify, sentinel_mtime);
                assert_eq!(
                    node.set_xattr(current_task, &mount, cap_name, b"bad", XattrOp::Set),
                    error!(EINVAL)
                );
                assert_eq!(node.info().time_status_change, sentinel_ctime);
                assert_eq!(node.info().time_modify, sentinel_mtime);

                // Succeeding set_xattr and remove_xattr for both non-security.* and security.*
                // attributes advance ctime unless `FilesystemManaged` and never alter mtime.
                for (attr_name, val1, val2) in [
                    (user_name, b"v1".as_slice(), b"v2".as_slice()),
                    (cap_name, cap_bytes.as_slice(), cap_bytes.as_slice()),
                ] {
                    reset_sentinels();
                    node.set_xattr(current_task, &mount, attr_name, val1, XattrOp::Create)
                        .expect("create xattr");
                    assert_eq!(
                        node.info().time_status_change != sentinel_ctime,
                        expect_ctime_update,
                        "create {attr_name} timestamp_policy={timestamp_policy:?}"
                    );
                    assert_eq!(node.info().time_modify, sentinel_mtime);

                    // `XattrOp::Create` on an existing attribute fails with `EEXIST` without
                    // advancing ctime or mtime.
                    reset_sentinels();
                    assert_eq!(
                        node.set_xattr(current_task, &mount, attr_name, val2, XattrOp::Create),
                        error!(EEXIST)
                    );
                    assert_eq!(node.info().time_status_change, sentinel_ctime);
                    assert_eq!(node.info().time_modify, sentinel_mtime);

                    reset_sentinels();
                    node.set_xattr(current_task, &mount, attr_name, val2, XattrOp::Replace)
                        .expect("replace xattr");
                    assert_eq!(
                        node.info().time_status_change != sentinel_ctime,
                        expect_ctime_update,
                        "replace {attr_name} timestamp_policy={timestamp_policy:?}"
                    );
                    assert_eq!(node.info().time_modify, sentinel_mtime);

                    reset_sentinels();
                    node.remove_xattr(current_task, &mount, attr_name).expect("remove xattr");
                    assert_eq!(
                        node.info().time_status_change != sentinel_ctime,
                        expect_ctime_update,
                        "remove {attr_name} timestamp_policy={timestamp_policy:?}"
                    );
                    assert_eq!(node.info().time_modify, sentinel_mtime);
                }

                // Stripping `security.capability` (without SUID/SGID) via either
                // `clear_privilege_bits` or a no-op `chown` advances ctime unless
                // `FilesystemManaged` and leaves mtime unchanged. A failing `remove_xattr` (`EIO`)
                // leaves ctime unchanged for both; a repeat call with no remaining privileges or
                // ignored `ENODATA`/`ENOTSUP` returns leaves ctime unchanged for
                // `clear_privilege_bits`, while no-op `chown` still updates ctime unless
                // `FilesystemManaged`.
                let killpriv_ops: [(&str, bool, Box<dyn Fn(&FsNode) -> Result<(), Errno>>); 2] = [
                    (
                        "clear_privilege_bits",
                        false,
                        Box::new(|n: &FsNode| n.clear_privilege_bits(current_task)),
                    ),
                    (
                        "noop chown",
                        true,
                        Box::new(|n: &FsNode| n.chown(current_task, &mount, Some(0), None)),
                    ),
                ];
                for (op_label, always_updates_ctime, op) in &killpriv_ops {
                    let assert_ctime_after_op = |always: bool, label: &str| {
                        if always && expect_ctime_update {
                            assert_ne!(node.info().time_status_change, sentinel_ctime, "{label}");
                        } else if always {
                            // `FilesystemManaged` attribute updates bump cached `ctime` by `+1ns`
                            // for monotonicity rather than jumping to `utc::utc_now()`.
                            assert_eq!(
                                node.info().time_status_change,
                                UtcInstant::from_nanos(sentinel_ctime.into_nanos() + 1),
                                "{label}"
                            );
                        } else {
                            assert_eq!(node.info().time_status_change, sentinel_ctime, "{label}");
                        }
                    };
                    node.set_xattr(current_task, &mount, cap_name, &cap_bytes, XattrOp::Create)
                        .expect("set cap for killpriv");
                    reset_sentinels();
                    op(&node).expect(op_label);
                    assert_eq!(
                        node.get_xattr(current_task, &mount, cap_name, 4096),
                        error!(ENODATA),
                        "{op_label}"
                    );
                    assert_ctime_after_op(
                        *always_updates_ctime || expect_ctime_update,
                        &format!("{op_label} timestamp_policy={timestamp_policy:?}"),
                    );
                    assert_eq!(node.info().time_modify, sentinel_mtime, "{op_label}");

                    // A second call when no privileges remain leaves ctime unchanged for
                    // `clear_privilege_bits`, while no-op `chown` updates ctime (or bumps by
                    // `+1ns` for `FilesystemManaged`).
                    reset_sentinels();
                    op(&node).expect("second killpriv call");
                    assert_ctime_after_op(*always_updates_ctime, &format!("second {op_label}"));
                    assert_eq!(node.info().time_modify, sentinel_mtime, "second {op_label}");

                    // Failing `remove_xattr` (`EIO`) leaves ctime and mtime unchanged for both.
                    node.set_xattr(current_task, &mount, cap_name, &cap_bytes, XattrOp::Create)
                        .expect("set cap for failing killpriv");
                    remove_mode.store(REMOVE_FAIL_EIO, Ordering::Relaxed);
                    reset_sentinels();
                    assert_eq!(op(&node), error!(EIO), "{op_label} EIO");
                    assert_eq!(node.info().time_status_change, sentinel_ctime, "{op_label} EIO");
                    assert_eq!(node.info().time_modify, sentinel_mtime, "{op_label} EIO");

                    for (mode, err_label) in
                        [(REMOVE_RACE_ENODATA, "ENODATA race"), (REMOVE_ENOTSUP, "ENOTSUP")]
                    {
                        remove_mode.store(mode, Ordering::Relaxed);
                        reset_sentinels();
                        op(&node).expect(err_label);
                        assert_ctime_after_op(
                            *always_updates_ctime,
                            &format!("{op_label} {err_label}"),
                        );
                        assert_eq!(
                            node.info().time_modify,
                            sentinel_mtime,
                            "{op_label} {err_label}"
                        );
                        // Reset `HAS_NO_PRIVILEGES` by re-setting the capability xattr before the
                        // next iteration.
                        node.set_xattr(
                            current_task,
                            &mount,
                            cap_name,
                            &cap_bytes,
                            XattrOp::Replace,
                        )
                        .expect("re-arm cap after ignored killpriv");
                    }
                    remove_mode.store(REMOVE_NORMAL, Ordering::Relaxed);
                    node.remove_xattr(current_task, &mount, cap_name)
                        .expect("cleanup cap before next killpriv op");
                }
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn check_access_partial_grant_capability_semantics() {
        spawn_kernel_and_run(async |current_task| {
            const OWNER_UID: uid_t = 1000;
            const OWNER_GID: gid_t = 1000;

            let create_owned_node = |name: &str, mode: FileMode| {
                let node = current_task
                    .fs()
                    .root()
                    .create_node(&current_task, name.into(), mode, DeviceId::NONE)
                    .expect("create test node");
                node.entry.node.update_info(|info| {
                    info.uid = OWNER_UID;
                    info.gid = OWNER_GID;
                    info.mode = mode;
                });
                node
            };

            let write_only_file =
                ("write_only_file", create_owned_node("write_only", mode!(IFREG, 0o200)));
            let exec_only_file =
                ("exec_only_file", create_owned_node("exec_only", mode!(IFREG, 0o100)));
            let other_exec_file =
                ("other_exec_file", create_owned_node("other_exec", mode!(IFREG, 0o001)));
            let write_only_dir =
                ("write_only_dir", create_owned_node("write_only_dir", mode!(IFDIR, 0o200)));

            let check = |node: &NamespaceNode, access: Access| {
                node.entry.node.check_access(
                    &current_task,
                    &node.mount,
                    access,
                    CheckAccessReason::InternalPermissionChecks,
                    node,
                )
            };

            // Owner with only CAP_DAC_READ_SEARCH: partial mode grants do not let
            // CAP_DAC_READ_SEARCH bypass combined masks containing missing bits.
            let mut read_search_creds = Credentials::with_ids(OWNER_UID, OWNER_GID);
            read_search_creds.cap_effective = CAP_DAC_READ_SEARCH;
            current_task.set_creds(read_search_creds);

            let read_search_cases = [
                (&write_only_file, Access::READ, Ok(())),
                (&write_only_file, Access::WRITE, Ok(())),
                (&write_only_file, Access::READ | Access::WRITE, error!(EACCES)),
                (&write_only_file, Access::WRITE | Access::EXEC, error!(EACCES)),
                (&exec_only_file, Access::READ, Ok(())),
                (&exec_only_file, Access::EXEC, Ok(())),
                (&exec_only_file, Access::READ | Access::EXEC, error!(EACCES)),
                (&write_only_dir, Access::READ | Access::EXEC, Ok(())),
                (&write_only_dir, Access::WRITE, Ok(())),
                (&write_only_dir, Access::READ | Access::WRITE, error!(EACCES)),
                (&write_only_dir, Access::WRITE | Access::EXEC, error!(EACCES)),
            ];
            for ((name, node), access, expected) in read_search_cases {
                assert_eq!(
                    check(node, access),
                    expected,
                    "CAP_DAC_READ_SEARCH node={name} mode={:?} access={access:?}",
                    node.entry.node.info().mode,
                );
            }

            // Owner with only CAP_DAC_OVERRIDE bypasses RW on regular files, RX/X on files with
            // any execute bit set (including non-owner `0o001`), and RWX on directories, while
            // still denying EXEC (alone or combined) on non-executable regular files.
            let mut override_creds = Credentials::with_ids(OWNER_UID, OWNER_GID);
            override_creds.cap_effective = CAP_DAC_OVERRIDE;
            current_task.set_creds(override_creds);

            let override_cases = [
                (&write_only_file, Access::READ | Access::WRITE, Ok(())),
                (&write_only_file, Access::EXEC, error!(EACCES)),
                (&write_only_file, Access::WRITE | Access::EXEC, error!(EACCES)),
                (&exec_only_file, Access::READ | Access::EXEC, Ok(())),
                (&other_exec_file, Access::EXEC, Ok(())),
                (&other_exec_file, Access::READ | Access::EXEC, Ok(())),
                (&write_only_dir, Access::READ | Access::WRITE | Access::EXEC, Ok(())),
            ];
            for ((name, node), access, expected) in override_cases {
                assert_eq!(
                    check(node, access),
                    expected,
                    "CAP_DAC_OVERRIDE node={name} mode={:?} access={access:?}",
                    node.entry.node.info().mode,
                );
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_update_attributes_flags_and_killpriv_order() {
        #[derive(Debug, PartialEq, Eq)]
        enum Event {
            CheckSetattrAccess(FsNodeAttrFlags),
            RemoveCapsXattr,
            UpdateAttributes(FsNodeAttrFlags),
        }

        struct RecordingNode {
            events: Arc<starnix_sync::Mutex<Vec<Event>>>,
            has_caps_xattr: Arc<AtomicBool>,
            fail_remove_xattr: Arc<AtomicBool>,
            fail_update_attributes: Arc<AtomicBool>,
        }

        impl FsNodeOps for RecordingNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(EIO)
            }

            fn check_setattr_access(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                has: FsNodeAttrFlags,
                _file: Option<&FileObject>,
                _audit_context: security::Auditable<'_>,
            ) -> Result<(), Errno> {
                self.events.lock().push(Event::CheckSetattrAccess(has));
                Ok(())
            }

            fn update_attributes(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _info: &FsNodeInfo,
                has: FsNodeAttrFlags,
                _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
            ) -> Result<(), Errno> {
                self.events.lock().push(Event::UpdateAttributes(has));
                if self.fail_update_attributes.load(Ordering::SeqCst) {
                    return error!(EIO);
                }
                Ok(())
            }

            fn get_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
                _size: usize,
            ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
                if name == XATTR_NAME_CAPS.to_bytes() && self.has_caps_xattr.load(Ordering::SeqCst)
                {
                    return Ok(ValueOrSize::Size(20));
                }
                error!(ENODATA)
            }

            fn remove_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                name: &FsStr,
            ) -> Result<(), Errno> {
                if name == XATTR_NAME_CAPS.to_bytes() {
                    self.events.lock().push(Event::RemoveCapsXattr);
                    if self.fail_remove_xattr.load(Ordering::SeqCst) {
                        return error!(EPERM);
                    }
                    self.has_caps_xattr.store(false, Ordering::SeqCst);
                    return Ok(());
                }
                error!(ENODATA)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let root = current_task.fs().root();
            let events = Arc::new(starnix_sync::Mutex::new(Vec::new()));
            let has_caps_xattr = Arc::new(AtomicBool::new(true));
            let fail_remove_xattr = Arc::new(AtomicBool::new(false));
            let fail_update_attributes = Arc::new(AtomicBool::new(false));
            let node = FsNode::new_uncached(
                1,
                RecordingNode {
                    events: events.clone(),
                    has_caps_xattr: has_caps_xattr.clone(),
                    fail_remove_xattr: fail_remove_xattr.clone(),
                    fail_update_attributes: fail_update_attributes.clone(),
                },
                &root.entry.node.fs(),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
                FsNodeFlags::empty(),
            );

            // `FORCE` alone still short-circuits when `FsNodeInfo` is unchanged.
            node.update_attributes(&current_task, FsNodeAttrFlags::FORCE, |_info| Ok(()))
                .expect("force no-op update_attributes");
            assert!(events.lock().is_empty());

            // If `remove_xattr` fails during `killpriv`, `FsNodeOps::update_attributes` is not
            // called and `info` and `HAS_NO_PRIVILEGES` remain unchanged.
            fail_remove_xattr.store(true, Ordering::SeqCst);
            assert_eq!(
                node.chown(&current_task, &root.mount, Some(1000), Some(2000)).unwrap_err(),
                errno!(EPERM)
            );
            assert_eq!(
                std::mem::take(&mut *events.lock()),
                vec![
                    Event::CheckSetattrAccess(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::UID | FsNodeAttrFlags::GID,
                    ),
                    Event::RemoveCapsXattr,
                ]
            );
            assert_eq!(node.info().uid, 0);
            assert_eq!(node.info().gid, 0);
            assert_eq!(node.info().mode, mode!(IFREG, 0o644));
            assert!(!node.has_no_privileges());
            assert!(has_caps_xattr.load(Ordering::SeqCst));
            fail_remove_xattr.store(false, Ordering::SeqCst);

            // `chown` revokes `security.capability` before persisting attributes, and leaves
            // `info` and `HAS_NO_PRIVILEGES` unchanged if `FsNodeOps::update_attributes` fails.
            fail_update_attributes.store(true, Ordering::SeqCst);
            assert_eq!(
                node.chown(&current_task, &root.mount, Some(1000), Some(2000)).unwrap_err(),
                errno!(EIO)
            );
            assert_eq!(
                std::mem::take(&mut *events.lock()),
                vec![
                    Event::CheckSetattrAccess(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::UID | FsNodeAttrFlags::GID,
                    ),
                    Event::RemoveCapsXattr,
                    Event::UpdateAttributes(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::UID | FsNodeAttrFlags::GID,
                    ),
                ]
            );
            assert_eq!(node.info().uid, 0);
            assert_eq!(node.info().gid, 0);
            assert_eq!(node.info().mode, mode!(IFREG, 0o644));
            assert!(!node.has_no_privileges());

            // No-op `chown`/`chmod` revoke `security.capability` (when present) and forward the
            // expected flags to `FsNodeOps::update_attributes`.
            fail_update_attributes.store(false, Ordering::SeqCst);
            has_caps_xattr.store(true, Ordering::SeqCst);
            node.chown(&current_task, &root.mount, None, None).expect("chown(-1, -1)");
            assert!(!has_caps_xattr.load(Ordering::SeqCst));
            node.chown(&current_task, &root.mount, Some(0), Some(0)).expect("same-owner chown");
            node.chmod(&current_task, &root.mount, mode!(IFREG, 0o644)).expect("same-mode chmod");
            assert_eq!(
                std::mem::take(&mut *events.lock()),
                vec![
                    Event::CheckSetattrAccess(FsNodeAttrFlags::TIME_CHANGE),
                    Event::RemoveCapsXattr,
                    Event::UpdateAttributes(FsNodeAttrFlags::TIME_CHANGE),
                    Event::CheckSetattrAccess(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::UID | FsNodeAttrFlags::GID,
                    ),
                    Event::UpdateAttributes(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::UID | FsNodeAttrFlags::GID,
                    ),
                    Event::CheckSetattrAccess(FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::MODE),
                    Event::UpdateAttributes(FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::MODE),
                ]
            );
            assert!(node.has_no_privileges());

            // Owner `chown(-1, -1)` clearing `S_ISUID` includes `MODE` in both
            // `check_setattr_access` and `FsNodeOps::update_attributes` and restores
            // `HAS_NO_PRIVILEGES`.
            node.chmod(&current_task, &root.mount, mode!(IFREG, 0o4755)).expect("set S_ISUID");
            assert!(!node.has_no_privileges());
            events.lock().clear();
            node.chown(&current_task, &root.mount, None, None).expect("chown(-1, -1) on SUID");
            assert_eq!(
                std::mem::take(&mut *events.lock()),
                vec![
                    Event::CheckSetattrAccess(
                        FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::MODE,
                    ),
                    Event::UpdateAttributes(FsNodeAttrFlags::TIME_CHANGE | FsNodeAttrFlags::MODE),
                ]
            );
            assert_eq!(node.info().mode, mode!(IFREG, 0o755));
            assert!(node.has_no_privileges());
        })
        .await;
    }
}
