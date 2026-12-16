// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://github.com/rust-lang/rust/issues/39371): remove
#![allow(non_upper_case_globals)]

pub(super) mod audit;
pub(super) mod binder;
pub(super) mod bpf;
pub(super) mod file;
pub(super) mod fs_node;
pub(super) mod netlink_socket;
pub(super) mod perf_event;
pub(super) mod selinuxfs;
pub(super) mod socket;
pub(super) mod superblock;
pub(super) mod task;
pub(super) mod testing;

use super::{
    NonPrivateDirEntry, NonPrivateFsNode, NonPrivateSocket, NonPrivateSocketFile, PermissionFlags,
};
use crate::task::{CurrentTask, TaskPersistentInfo};
#[cfg(test)]
use crate::vfs::FsNode;
use crate::vfs::{DirEntry, FileHandle, FileObject, FileSystem, FileSystemOps};
use audit::{Auditable, audit_decision};
use crossbeam::utils::CachePadded;
use indexmap::IndexSet;
use selinux::permission_check::PermissionCheck;
use selinux::policy::{FsUseType, XpermsKind};
use selinux::{
    CommonFilePermission, CommonFilePermissionSet, CommonFsNodePermission,
    CommonFsNodePermissionSet, DirPermission, DirPermissionSet, FdPermission, FileClass,
    FileSystemLabel, FileSystemLabelingScheme, FileSystemMountOptions, ForClass, FsNodeClass,
    InitialSid, KernelPermission, KernelPermissionSet, PolicyCap, ProcessPermission, SecurityId,
    SecurityServer, TaskAttrs,
};
use starnix_logging::{BugRef, bug_ref, track_stub};
use starnix_sync::{
    LockDepMutex, SeLinuxPeerSidLock, SeLinuxPendingEntriesLock, SeLinuxPendingFileSystemsLock,
};
use starnix_uapi::arc_key::WeakKey;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::{errno, error};
use std::cell::Ref;
use std::num::NonZeroU32;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Empty permission set to pass to `has_file_permissions()`.
const NO_PERMISSIONS: CommonFsNodePermissionSet = CommonFsNodePermissionSet::empty();

/// Returns the `CommonFsNodePermission`s corresponding to the `READ`, `WRITE`, and `APPEND`
/// bits in `flags`.
fn common_fs_node_permissions_from_flags(flags: PermissionFlags) -> CommonFsNodePermissionSet {
    debug_assert!(!flags.contains(PermissionFlags::EXEC));
    let mut result = CommonFsNodePermissionSet::empty();

    if flags.contains(PermissionFlags::READ) {
        result |= CommonFsNodePermission::Read;
    }
    if flags.contains(PermissionFlags::WRITE) {
        // SELinux uses the `APPEND` bit to distinguish which of the "append" or the more general
        // "write" permission to check for.
        if flags.contains(PermissionFlags::APPEND) {
            result |= CommonFsNodePermission::Append;
        } else {
            result |= CommonFsNodePermission::Write;
        }
    }
    result
}

impl ForClass<FsNodeClass> for PermissionFlags {
    type Output = KernelPermissionSet;

    /// Returns the set of permissions on `class` corresponding to these flags.
    fn for_class(&self, class: FsNodeClass) -> KernelPermissionSet {
        let result = common_fs_node_permissions_from_flags(*self - PermissionFlags::EXEC);

        if let FsNodeClass::File(class) = class {
            if self.contains(PermissionFlags::EXEC) {
                if class == FileClass::Dir {
                    return (DirPermissionSet::from(result) | DirPermission::Search).into();
                } else {
                    return (CommonFilePermissionSet::from(result) | CommonFilePermission::Execute)
                        .for_class(class);
                }
            }
        }
        result.for_class(class)
    }
}

fn is_internal_operation(current_task: &CurrentTask) -> bool {
    current_task_state(current_task).internal_operation
}

/// Checks that `current_task` has permission to "use" the specified `file`, and the specified
/// `permissions` to the underlying [`crate::vfs::FsNode`].
fn has_file_permissions(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    file: &FileObject,
    permissions: impl Into<CommonFsNodePermissionSet>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    if is_internal_operation(current_task) {
        return Ok(());
    };
    // Validate that the `subject` has the "fd { use }" permission to the `file`.
    // If the file and task security domains are identical then `fd { use }` is implicitly granted.
    let file_sid = file.security_state.state.sid;
    if subject_sid != file_sid {
        let node = file.node().as_ref().as_ref();
        let audit_context = [audit_context, file.into(), node.into()];
        check_permission(
            permission_check,
            current_task,
            subject_sid,
            file_sid,
            FdPermission::Use,
            (&audit_context).into(),
        )?;
    }

    // Validate that the `subject` has the desired `permissions`, if any, to the underlying node.
    let permissions = permissions.into();
    if !permissions.is_empty()
        && let Some(fs_node) = NonPrivateFsNode::new(file.node())
    {
        let audit_context = [audit_context, file.into()];
        has_fs_node_permissions(
            permission_check,
            current_task,
            subject_sid,
            fs_node,
            permissions,
            (&audit_context).into(),
        )?;
    }

    Ok(())
}

fn has_file_ioctl_permission(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    file: &FileObject,
    ioctl: u16,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    // Validate that the `subject` has the "fd { use }" permission to the `file`.
    has_file_permissions(
        permission_check,
        current_task,
        subject_sid,
        file,
        NO_PERMISSIONS,
        audit_context,
    )?;

    // Validate that the `subject` has the `ioctl` permission on the underlying node,
    // as well as the specified ioctl extended permission.
    let Some(fs_node) = NonPrivateFsNode::new(file.node()) else {
        return Ok(());
    };
    let FsNodeSidAndClass { sid: target_sid, class: target_class } =
        fs_node_effective_sid_and_class(fs_node);

    let audit_context =
        &[audit_context, file.into(), fs_node.into(), Auditable::IoctlCommand(ioctl)];

    // Check the `ioctl` permission and extended permission on the underlying node.
    check_permission_and_xperms(
        permission_check,
        current_task,
        subject_sid,
        target_sid,
        CommonFsNodePermission::Ioctl.for_class(target_class),
        XpermsKind::Ioctl,
        ioctl,
        audit_context.into(),
    )
}

fn check_permission_and_xperms(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    target_sid: SecurityId,
    permission: KernelPermission,
    xperms_kind: XpermsKind,
    xperm: u16,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    if is_internal_operation(current_task) {
        return Ok(());
    }
    let result = permission_check.has_extended_permission(
        xperms_kind,
        subject_sid,
        target_sid,
        permission,
        xperm,
    );

    if let Some(audit_permissions) = result.audit_permissions(permission.class()) {
        audit_decision(
            current_task,
            permission_check,
            result,
            subject_sid,
            target_sid,
            audit_permissions,
            audit_context.into(),
        );
    }

    result.permit().then_some(()).ok_or_else(|| errno!(EACCES))
}

/// Checks that `current_task` has the specified `permissions` to the `node`, without auditing.
fn has_fs_node_permissions_dontaudit(
    permission_check: &PermissionCheck<'_>,
    _current_task: &CurrentTask,
    subject_sid: SecurityId,
    fs_node: NonPrivateFsNode<'_>,
    permissions: impl ForClass<FsNodeClass, Output: Into<KernelPermissionSet>>,
) -> Result<(), Errno> {
    let target = fs_node_effective_sid_and_class(fs_node);
    let permissions = permissions.for_class(target.class).into();
    if permissions.is_empty() {
        return Ok(());
    }

    if !permission_check.has_permissions(subject_sid, target.sid, permissions).permit() {
        return error!(EACCES);
    }

    Ok(())
}

/// Checks that `current_task` has the specified `permissions` to the `node`.
fn has_fs_node_permissions(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    fs_node: NonPrivateFsNode<'_>,
    permissions: impl ForClass<FsNodeClass, Output: Into<KernelPermissionSet>>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    let target = fs_node_effective_sid_and_class(fs_node);
    let permissions = permissions.for_class(target.class).into();
    if permissions.is_empty() {
        return Ok(());
    }

    let audit_context = [audit_context, fs_node.into()];
    check_permissions(
        permission_check,
        current_task,
        subject_sid,
        target.sid,
        permissions,
        (&audit_context).into(),
    )
}

fn file_class_from_file_mode(mode: FileMode) -> Result<FileClass, Errno> {
    let file_type = mode.bits() & starnix_uapi::S_IFMT;
    match file_type {
        starnix_uapi::S_IFLNK => Ok(FileClass::LnkFile),
        starnix_uapi::S_IFDIR => Ok(FileClass::Dir),
        starnix_uapi::S_IFREG => Ok(FileClass::File),
        starnix_uapi::S_IFCHR => Ok(FileClass::ChrFile),
        starnix_uapi::S_IFBLK => Ok(FileClass::BlkFile),
        starnix_uapi::S_IFIFO => Ok(FileClass::FifoFile),
        starnix_uapi::S_IFSOCK => Ok(FileClass::SockFile),
        0 => {
            track_stub!(TODO("https://fxbug.dev/378864191"), "File with zero IFMT?");
            Ok(FileClass::File)
        }
        _ => error!(EINVAL, format!("mode: {:?}", mode)),
    }
}

/// Returns the `SecurityId` and `FsNodeClass` that should be used for SELinux access control checks
/// against `fs_node`.
fn fs_node_effective_sid_and_class(fs_node: NonPrivateFsNode<'_>) -> FsNodeSidAndClass {
    let (sid, class) = fs_node.selinux_state().sid_and_class();
    let sid = sid.unwrap_or_else(|| {
        // We should never reach here, but for now enforce it in debug builds.
        if cfg!(any(test, debug_assertions)) {
            panic!(
                "Unlabeled FsNode@{} of class {:?} in {} (label {:?})",
                fs_node.ino,
                file_class_from_file_mode(fs_node.info().mode),
                fs_node.fs().name(),
                fs_node.fs().security_state.state.label(),
            );
        } else {
            track_stub!(TODO("https://fxbug.dev/381210515"), "SID requested for unlabeled FsNode");
            InitialSid::Unlabeled.into()
        }
    });
    let class = class.unwrap_or(FsNodeClass::File(FileClass::File));
    FsNodeSidAndClass { sid, class }
}

/// Checks whether `source_sid` is allowed the specified `permission` on `target_sid`.
fn check_permission(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    source_sid: SecurityId,
    target_sid: SecurityId,
    permission: impl Into<KernelPermission>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    check_permissions(
        permission_check,
        current_task,
        source_sid,
        target_sid,
        permission.into(),
        audit_context,
    )
}

/// Checks whether `source_sid` is allowed all of the specified `permissions` on `target_sid`.
///
/// The `permissions` are checked against a single access decision, and audited, if necessary, in a
/// single audit log entry, listing the permissions to be audited.
fn check_permissions(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    source_sid: SecurityId,
    target_sid: SecurityId,
    permissions: impl Into<KernelPermissionSet>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    if is_internal_operation(current_task) {
        return Ok(());
    }
    let permissions = permissions.into();
    let result = permission_check.has_permissions(source_sid, target_sid, permissions);

    if let Some(audit_permissions) = result.audit_permissions(permissions.class()) {
        audit_decision(
            current_task,
            permission_check,
            result,
            source_sid,
            target_sid,
            audit_permissions,
            audit_context,
        );
    }

    result.permit().then_some(()).ok_or_else(|| errno!(EACCES))
}

/// Checks that `subject_sid` has the specified `permission` on `self`.
fn check_self_permission(
    permission_check: &PermissionCheck<'_>,
    current_task: &CurrentTask,
    subject_sid: SecurityId,
    permission: impl Into<KernelPermission>,
    audit_context: Auditable<'_>,
) -> Result<(), Errno> {
    check_permission(
        permission_check,
        current_task,
        subject_sid,
        subject_sid,
        permission,
        audit_context,
    )
}

/// Returns the security state structure for the kernel.
pub(super) fn kernel_init_security(
    options: String,
    inspect_node: &fuchsia_inspect::Node,
) -> KernelState {
    let server = SecurityServer::new(options);
    let inspect_node = inspect_node.create_child("selinux");
    let policy_bytes = inspect_node.create_uint("policy_bytes", 0);

    KernelState {
        server,
        pending_file_systems: LockDepMutex::default(),
        selinuxfs_null: OnceLock::default(),
        has_policy: CachePadded::new(AtomicBool::new(false)),
        policy_bytes,
        _inspect_node: inspect_node,
    }
}

/// The global SELinux security structures, held by the `Kernel`.
pub(super) struct KernelState {
    /// SELinux security server instance.
    pub(super) server: SecurityServer,

    /// Set of [`create::vfs::FileSystem`]s that have been constructed, and must be labeled as soon
    /// as a policy is loaded into the `server`. Insertion order is retained, via use of `IndexSet`,
    /// to ensure that filesystems have labels initialized in creation order, which is important
    /// e.g. when initializing "overlayfs" node labels, based on the labels of the underlying nodes.
    pub(super) pending_file_systems:
        LockDepMutex<IndexSet<WeakKey<FileSystem>>, SeLinuxPendingFileSystemsLock>,

    /// True when the `server` has a policy loaded, padded to its own cache line to avoid false
    /// sharing with concurrent `Kernel` mutations (such as `next_file_object_id`).
    has_policy: CachePadded<AtomicBool>,

    /// Stashed reference to "/sys/fs/selinux/null" used for replacing inaccessible file descriptors
    /// with a null file.
    selinuxfs_null: OnceLock<FileHandle>,

    /// Inspect property recording the size in bytes of the currently loaded binary policy.
    policy_bytes: fuchsia_inspect::UintProperty,

    /// Inspect node through which SELinux status is exposed.
    _inspect_node: fuchsia_inspect::Node,
}

impl KernelState {
    pub(super) fn has_policy(&self) -> bool {
        self.has_policy.load(Ordering::Acquire)
    }
}

// Security state for a PerfEventFileState instance.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct PerfEventState {
    sid: SecurityId,
}

pub(in crate::security) fn current_task_state(current_task: &CurrentTask) -> Ref<'_, TaskAttrs> {
    Ref::map(current_task.current_creds(), |creds| &creds.security_state)
}

/// Returns the SID of a task. Panics if the task is using overridden credentials.
pub(in crate::security) fn task_consistent_attrs(current_task: &CurrentTask) -> Ref<'_, TaskAttrs> {
    assert!(!current_task.has_overridden_creds());
    current_task_state(current_task)
}

/// Builds a `PermissionCheck` from the local cache of `current_task` and the given `security_server`.
pub(in crate::security) fn build_permission_check<'a>(
    current_task: &'a CurrentTask,
    security_server: &'a SecurityServer,
) -> PermissionCheck<'a> {
    security_server.as_permission_check(&current_task.security_state.state.local_cache)
}

/// Security state for a [`crate::vfs::FileObject`] instance.
#[derive(Debug)]
pub(super) struct FileObjectState {
    sid: SecurityId,
    open_state: OnceLock<FileObjectOpenState>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct FileObjectOpenState {
    /// The SID of the FsNode when it was opened.
    node_sid: SecurityId,
    /// The policy version (change count) when it was opened.
    policy_seqno: selinux::PolicySeqNo,
}

/// Security state for a [`crate::vfs::FileSystem`] instance. This holds the security fields
/// parsed from the mount options and the selected labeling scheme.
#[derive(Debug)]
pub(super) struct FileSystemState {
    // Fields used prior to policy-load, to hold mount options, etc.
    mount_options: FileSystemMountOptions,
    pending_entries: LockDepMutex<IndexSet<WeakKey<DirEntry>>, SeLinuxPendingEntriesLock>,

    // Set once the initial policy has been loaded, taking into account `mount_options`.
    label: OnceLock<FileSystemLabel>,
}

impl FileSystemState {
    fn new(mount_options: FileSystemMountOptions, _ops: &dyn FileSystemOps) -> Self {
        let pending_entries = IndexSet::new().into();
        let label = OnceLock::new();

        Self { mount_options, pending_entries, label }
    }

    /// Returns the resolved `FileSystemLabel`, or `None` if no policy has yet been loaded.
    pub fn label(&self) -> Option<&FileSystemLabel> {
        self.label.get()
    }

    /// Returns true if this file system supports dynamic re-labeling of file nodes.
    pub fn supports_relabel(&self) -> bool {
        let Some(label) = self.label() else {
            return false;
        };
        match label.scheme {
            FileSystemLabelingScheme::Mountpoint { .. } | FileSystemLabelingScheme::None => false,
            FileSystemLabelingScheme::FsUse { .. } => true,
            FileSystemLabelingScheme::GenFsCon { supports_seclabel } => supports_seclabel,
        }
    }

    /// Returns true if this file system persists labels in extended attributes.
    pub fn supports_xattr(&self) -> bool {
        let Some(label) = self.label() else {
            return false;
        };
        match label.scheme {
            FileSystemLabelingScheme::Mountpoint { .. }
            | FileSystemLabelingScheme::GenFsCon { .. }
            | FileSystemLabelingScheme::None => false,
            FileSystemLabelingScheme::FsUse { fs_use_type, .. } => fs_use_type == FsUseType::Xattr,
        }
    }
}

struct TaskBoundState {
    // TODO(https://fxbug.dev/451613626): Consider replacing by a reference to a task-or-zombie.
    task_state: TaskPersistentInfo,
    class: FsNodeClass,
}

enum DecodedState<'a> {
    Uninitialized,
    Inline { sid: Option<SecurityId>, class: FsNodeClass, explicit: bool },
    FromTask(&'a TaskBoundState),
}

/// Holds security state associated with a [`crate::vfs::FsNode`].
///
/// Packs the node's security label and [`FsNodeClass`] into a single tagged `AtomicUsize`.
/// A node can be in one of 4 states:
/// - **1. Uninitialized** (`raw == 0`):
///   - Bit 0 is `0`, all other bits are `0`.
///   - Decodes to `(None, None)`. `is_labeled()` is `false`.
/// - **2. Class set, unlabeled** (`(raw & INLINE_TAG) == 1`, bits 32..64 are `0`):
///   - Bit 0 is `1`, bits 16..32 hold `FsNodeClass` (`u16`), bits 32..64 are `0`.
///   - Decodes to `(None, Some(class))`. `is_labeled()` is `false`.
/// - **3. Inline SID and class** (`(raw & INLINE_TAG) == 1`, bits 32..64 are non-zero):
///   - Bit 0 is `1`, bit 1 (`EXPLICIT_LABEL_TAG`) indicates whether the label was explicitly
///     assigned via `setxattr("security.selinux")` or inherited through `kernfs_init_security`,
///     bits 16..32 hold `FsNodeClass` (`u16`), bits 32..64 hold `SecurityId` (`NonZeroU32`).
///   - Decodes to `(Some(sid), Some(class))`. `is_labeled()` is `true`.
/// - **4. Task-bound pointer** (`(raw & INLINE_TAG) == 0` and `raw != 0`):
///   - Bit 0 is `0` because `raw` is an 8-byte-aligned `Box<TaskBoundState>` pointer.
///   - Decodes to `(Some(task_sid), Some(class))`. `is_labeled()` is `true`.
///
/// State transitions are monotonic:
/// - `class` is initialized on the first transition out of `UNINITIALIZED` (either to
///   `(None, Some(class))` via `ensure_class` or directly to `(Some(sid), Some(class))` via
///   `set_sid_and_class`). `set_sid`, `set_explicit_sid`, and `set_from_task` preserve the
///   existing `class`, whereas `set_sid_and_class` may refine `class` before the node is
///   published (e.g., `new_memfd` refining `FileClass::File` to `FileClass::MemFdFile`).
/// - A node is labeled either from a task (`set_from_task`) or with a `SecurityId` (`set_sid` /
///   `set_explicit_sid` / `set_sid_and_class`) and never switches between the two. Because a
///   published `TaskBoundState` pointer is never replaced until [`Drop::drop`], readers can
///   borrow it directly for `&self` without RCU.
#[derive(Debug, Default)]
pub(super) struct FsNodeState(AtomicUsize);

impl FsNodeState {
    const _LAYOUT_ASSERTIONS: () = {
        // Inline packing places the 32-bit `SecurityId` in bits 32..64, the 16-bit `FsNodeClass`
        // in bits 16..32, the explicit-label flag in bit 1, and the inline tag in bit 0,
        // requiring at least a 64-bit `AtomicUsize`.
        assert!(std::mem::size_of::<AtomicUsize>() >= 8);
        // `TaskBoundState` is boxed and its raw pointer is stored in `self.0`; an alignment of at
        // least 2 guarantees bit 0 is `0`, distinguishing pointers from `INLINE_TAG` (`1`).
        assert!(std::mem::align_of::<TaskBoundState>() >= 2);
    };

    const UNINITIALIZED: usize = 0;
    const INLINE_TAG: usize = 1;
    const EXPLICIT_LABEL_TAG: usize = 1 << 1;
    const CLASS_SHIFT: u32 = 16;
    const SID_SHIFT: u32 = 32;

    #[inline]
    fn is_task_ptr(raw: usize) -> bool {
        (raw != Self::UNINITIALIZED) && ((raw & Self::INLINE_TAG) == 0)
    }

    #[inline]
    fn encode_inline(sid: Option<SecurityId>, class: FsNodeClass, explicit: bool) -> usize {
        debug_assert!(!explicit || sid.is_some());
        let sid_bits = sid.map_or(0, |security_id| security_id.0.get() as usize) << Self::SID_SHIFT;
        let raw_class: u16 = zerocopy::transmute!(class);
        let explicit_bits = if explicit { Self::EXPLICIT_LABEL_TAG } else { 0 };
        Self::INLINE_TAG | explicit_bits | ((raw_class as usize) << Self::CLASS_SHIFT) | sid_bits
    }

    #[inline]
    fn decode(&self, raw: usize) -> DecodedState<'_> {
        if (raw & Self::INLINE_TAG) != 0 {
            let sid = NonZeroU32::new((raw >> Self::SID_SHIFT) as u32).map(SecurityId);
            // SAFETY: Any value with `INLINE_TAG` set was constructed by `encode_inline`, which
            // wrote a valid `FsNodeClass` into bits 16..32.
            let class = unsafe {
                std::mem::transmute::<u16, FsNodeClass>((raw >> Self::CLASS_SHIFT) as u16)
            };
            let explicit = (raw & Self::EXPLICIT_LABEL_TAG) != 0;
            DecodedState::Inline { sid, class, explicit }
        } else if raw != Self::UNINITIALIZED {
            // SAFETY: A non-zero value without `INLINE_TAG` is a write-once `TaskBoundState`
            // pointer that is only freed in `Drop::drop(&mut self)`, so the pointee remains valid
            // and immutable for the lifetime of `&self`.
            DecodedState::FromTask(unsafe { &*(raw as *const TaskBoundState) })
        } else {
            DecodedState::Uninitialized
        }
    }

    #[inline]
    fn decode_class(&self, raw: usize) -> Option<FsNodeClass> {
        match self.decode(raw) {
            DecodedState::Uninitialized => None,
            DecodedState::Inline { class, .. } => Some(class),
            DecodedState::FromTask(state) => Some(state.class),
        }
    }

    #[inline]
    pub(super) fn sid_and_class(&self) -> (Option<SecurityId>, Option<FsNodeClass>) {
        match self.decode(self.0.load(Ordering::Acquire)) {
            DecodedState::Uninitialized => (None, None),
            DecodedState::Inline { sid, class, .. } => (sid, Some(class)),
            DecodedState::FromTask(TaskBoundState { task_state, class }) => {
                (Some(task_state.real_creds().security_state.current_sid), Some(*class))
            }
        }
    }

    #[inline]
    pub(super) fn sid(&self) -> Option<SecurityId> {
        self.sid_and_class().0
    }

    /// Returns the node's `SecurityId` if it was explicitly assigned (via
    /// `setxattr("security.selinux")` or `kernfs_init_security`), or `None` otherwise.
    #[inline]
    pub(super) fn explicit_sid(&self) -> Option<SecurityId> {
        match self.decode(self.0.load(Ordering::Acquire)) {
            DecodedState::Inline { sid: Some(sid), explicit: true, .. } => Some(sid),
            _ => None,
        }
    }

    #[inline]
    pub(super) fn class(&self) -> Option<FsNodeClass> {
        self.decode_class(self.0.load(Ordering::Acquire))
    }

    #[inline]
    pub(super) fn is_labeled(&self) -> bool {
        match self.decode(self.0.load(Ordering::Acquire)) {
            DecodedState::Uninitialized => false,
            DecodedState::Inline { sid, .. } => sid.is_some(),
            DecodedState::FromTask(_) => true,
        }
    }

    #[inline]
    pub(super) fn task_state(&self) -> Option<&TaskPersistentInfo> {
        match self.decode(self.0.load(Ordering::Acquire)) {
            DecodedState::FromTask(state) => Some(&state.task_state),
            DecodedState::Uninitialized | DecodedState::Inline { .. } => None,
        }
    }

    pub(super) fn set_sid_and_class(&self, sid: SecurityId, class: FsNodeClass) {
        let old_raw = self
            .0
            .swap(Self::encode_inline(Some(sid), class, /* explicit = */ false), Ordering::AcqRel);
        assert!(!Self::is_task_ptr(old_raw), "Cannot overwrite a FromTask node");
    }

    fn set_sid_internal(&self, sid: SecurityId, explicit: bool) {
        let class = self.class().expect("Class must be set before updating FsNode label");
        let old_raw =
            self.0.swap(Self::encode_inline(Some(sid), class, explicit), Ordering::AcqRel);
        assert!(!Self::is_task_ptr(old_raw), "Cannot overwrite a FromTask node");
    }

    pub(super) fn set_sid(&self, sid: SecurityId) {
        self.set_sid_internal(sid, /* explicit = */ false);
    }

    /// Updates the node's SID and marks it as explicitly labeled (e.g. via
    /// `setxattr("security.selinux")` or `kernfs_init_security`).
    pub(super) fn set_explicit_sid(&self, sid: SecurityId) {
        self.set_sid_internal(sid, /* explicit = */ true);
    }

    pub(super) fn set_from_task(&self, task_state: &TaskPersistentInfo) {
        let class = self.class().expect("Class must be set before updating FsNode label");
        let ptr = Box::into_raw(Box::new(TaskBoundState { task_state: task_state.clone(), class }));
        let old_raw = self.0.swap(ptr as usize, Ordering::AcqRel);
        assert_eq!(
            old_raw,
            Self::encode_inline(None, class, /* explicit = */ false),
            "FromTask transition requires an unlabeled node"
        );
    }

    pub(super) fn ensure_class(&self, fallback_class: FsNodeClass) -> FsNodeClass {
        let new_raw = Self::encode_inline(None, fallback_class, /* explicit = */ false);
        match self.0.compare_exchange(
            Self::UNINITIALIZED,
            new_raw,
            Ordering::AcqRel,
            Ordering::Acquire,
        ) {
            Ok(_) => fallback_class,
            Err(observed) => {
                self.decode_class(observed).expect("class is set when not UNINITIALIZED")
            }
        }
    }

    #[cfg(test)]
    pub(super) fn clear_label_for_test(&self) {
        let class = self.class().expect("Class must be set before clearing FsNode label");
        let old_raw =
            self.0.swap(Self::encode_inline(None, class, /* explicit = */ false), Ordering::AcqRel);
        assert!(!Self::is_task_ptr(old_raw), "Cannot overwrite a FromTask node");
    }
}

impl Drop for FsNodeState {
    fn drop(&mut self) {
        let raw = *self.0.get_mut();
        if Self::is_task_ptr(raw) {
            // SAFETY: `raw` was produced by `Box::into_raw` on a `TaskBoundState`, and
            // `&mut self` guarantees exclusive access during drop.
            drop(unsafe { Box::from_raw(raw as *mut TaskBoundState) });
        }
    }
}

/// Holds the SID and class with which an `FsNode` is labeled, for use in permissions checks.
#[derive(Debug, PartialEq)]
pub(super) struct FsNodeSidAndClass {
    pub sid: SecurityId,
    pub class: FsNodeClass,
}

/// Security state for a [`crate::vfs::Socket`] instance. This holds the [`starnix_uapi::selinux::SecurityId`] of
/// the peer socket.
#[derive(Debug, Default)]
pub(super) struct SocketState {
    peer_sid: LockDepMutex<Option<SecurityId>, SeLinuxPeerSidLock>,
}

/// Security state for a datagram message. This holds the [`SecurityId`] of the sending socket.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct SecurityContextToken {
    sid: SecurityId,
}

/// Security state for a bpf [`ebpf_api::maps::Map`] instance. This currently just holds the
/// SID that the [`crate::task::Task`] that created the file object had.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct BpfMapState {
    sid: SecurityId,
}

/// Security state for a bpf [`starnix_core::bpf::program::Program`]. instance. This currently just
/// holds the SID that the [`crate::task::Task`] that created the file object had.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct BpfProgState {
    sid: SecurityId,
}

/// Sets the cached security id associated with `fs_node` to `sid`. Storing the security id will
/// cause the security id to *not* be recomputed by the SELinux LSM when determining the effective
/// security id of this [`NonPrivateFsNode`].
pub(super) fn set_cached_sid(fs_node: NonPrivateFsNode<'_>, sid: SecurityId) {
    fs_node.selinux_state().set_sid(sid);
}

/// Ensures that the `fs_node`'s security state has an appropriate security class set.
/// As per the NSA report description, the security class is chosen based on the `FileMode`, unless
/// a security class more specific than "file" has already been set on the node.
fn fs_node_ensure_class(fs_node: NonPrivateFsNode<'_>) -> Result<FsNodeClass, Errno> {
    if let Some(class) = fs_node.selinux_state().class() {
        return Ok(class);
    }

    let file_mode = fs_node.info().mode;
    let class = file_class_from_file_mode(file_mode)?.into();
    Ok(fs_node.selinux_state().ensure_class(class))
}

#[cfg(test)]
/// Returns the SID with which the node is labeled, if any, for use by `FsNode` labeling tests.
pub(super) fn get_cached_sid(fs_node: &FsNode) -> Option<SecurityId> {
    fs_node.security_state.selinux_for_test().sid()
}

/// Returned by `policycap_support()` to indicate whether a policy is always-on, always-off,
/// the affected functionality is not-implemented, or it is fully supported/configurable.
#[derive(Debug)]
pub enum PolicyCapSupport {
    AlwaysOn(BugRef),
    AlwaysOff(BugRef),
    Configurable,
    NotImplemented,
}

/// Returns a `PolicyCapSupport` indicating the state of support, and the `BugRef` to report if
/// emitting a partial support warning.
fn policycap_support(policy_cap: PolicyCap) -> PolicyCapSupport {
    match policy_cap {
        PolicyCap::AlwaysCheckNetwork => {
            PolicyCapSupport::AlwaysOff(bug_ref!("https://fxbug.dev/452453565"))
        }
        PolicyCap::CgroupSeclabel => PolicyCapSupport::Configurable,
        PolicyCap::ExtendedSocketClass => PolicyCapSupport::Configurable,
        PolicyCap::FunctionfsSeclabel => PolicyCapSupport::Configurable,
        PolicyCap::GenfsSeclabelSymlinks => PolicyCapSupport::Configurable,
        PolicyCap::GenfsSeclabelWildcard => PolicyCapSupport::Configurable,
        PolicyCap::IoctlSkipCloexec => PolicyCapSupport::Configurable,
        PolicyCap::MemfdClass => PolicyCapSupport::Configurable,
        PolicyCap::NetifWildcard => {
            PolicyCapSupport::AlwaysOff(bug_ref!("https://fxbug.dev/452453565"))
        }
        PolicyCap::NetlinkXperm => PolicyCapSupport::Configurable,
        PolicyCap::NetworkPeerControls => PolicyCapSupport::NotImplemented,
        PolicyCap::NnpNosuidTransition => PolicyCapSupport::Configurable,
        PolicyCap::OpenPerms => PolicyCapSupport::AlwaysOn(bug_ref!("https://fxbug.dev/452453565")),
        PolicyCap::UserspaceInitialContext => PolicyCapSupport::Configurable,
    }
}

/// Security state for a current task. This holds the task-local cache for permission check results.
#[derive(Clone, Default, Debug)]
pub struct CurrentTaskState {
    pub local_cache: selinux::PerThreadCache,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::spawn_kernel_and_run;
    use selinux::SocketClass;
    use std::sync::Arc;

    #[fuchsia::test]
    async fn fs_node_state_encoding_and_lifecycle() {
        assert_eq!(std::mem::size_of::<FsNodeState>(), std::mem::size_of::<usize>());

        spawn_kernel_and_run(async |current_task| {
            // Default `(None, None)` (`0`).
            let state = FsNodeState::default();
            assert!(!state.is_labeled());
            assert_eq!(state.sid(), None);
            assert_eq!(state.explicit_sid(), None);
            assert_eq!(state.class(), None);
            assert_eq!(state.sid_and_class(), (None, None));
            assert_eq!(state.task_state(), None);

            // `(None, Some(class))` via `ensure_class`, followed by `set_sid` preserving `class`.
            assert_eq!(
                state.ensure_class(FsNodeClass::File(FileClass::Dir)),
                FsNodeClass::File(FileClass::Dir)
            );
            assert_eq!(
                state.ensure_class(FsNodeClass::File(FileClass::File)),
                FsNodeClass::File(FileClass::Dir)
            );
            assert!(!state.is_labeled());
            assert_eq!(state.sid(), None);
            assert_eq!(state.explicit_sid(), None);
            assert_eq!(state.class(), Some(FsNodeClass::File(FileClass::Dir)));
            assert_eq!(state.sid_and_class(), (None, Some(FsNodeClass::File(FileClass::Dir))));

            let sid = SecurityId(NonZeroU32::new(7).unwrap());
            state.set_sid(sid);
            assert!(state.is_labeled());
            assert_eq!(state.sid(), Some(sid));
            assert_eq!(state.explicit_sid(), None);
            assert_eq!(state.class(), Some(FsNodeClass::File(FileClass::Dir)));
            assert_eq!(state.sid_and_class(), (Some(sid), Some(FsNodeClass::File(FileClass::Dir))));

            let explicit_sid = SecurityId(NonZeroU32::new(9).unwrap());
            state.set_explicit_sid(explicit_sid);
            assert!(state.is_labeled());
            assert_eq!(state.sid(), Some(explicit_sid));
            assert_eq!(state.explicit_sid(), Some(explicit_sid));
            assert_eq!(state.class(), Some(FsNodeClass::File(FileClass::Dir)));
            assert_eq!(
                state.sid_and_class(),
                (Some(explicit_sid), Some(FsNodeClass::File(FileClass::Dir)))
            );

            state.clear_label_for_test();
            assert!(!state.is_labeled());
            assert_eq!(state.explicit_sid(), None);
            assert_eq!(state.sid_and_class(), (None, Some(FsNodeClass::File(FileClass::Dir))));

            // Round-trip `SecurityId` boundary values and both `FileClass` and `SocketClass`
            // variants.
            for raw_sid in [1u32, 42, u32::MAX] {
                let sid = SecurityId(NonZeroU32::new(raw_sid).unwrap());
                for class in [
                    FsNodeClass::File(FileClass::AnonFsNode),
                    FsNodeClass::File(FileClass::Dir),
                    FsNodeClass::File(FileClass::ChrFile),
                    FsNodeClass::Socket(SocketClass::UnixStreamSocket),
                    FsNodeClass::Socket(SocketClass::NetlinkRouteSocket),
                    FsNodeClass::Socket(SocketClass::VsockSocket),
                ] {
                    state.set_sid_and_class(sid, class);
                    assert!(state.is_labeled());
                    assert_eq!(state.sid(), Some(sid));
                    assert_eq!(state.class(), Some(class));
                    assert_eq!(state.sid_and_class(), (Some(sid), Some(class)));
                }
            }

            // Verify `set_from_task` pointer tagging, class preservation, zero-clone reads, and
            // `Drop` releasing the `Arc` directly.
            let task_info = current_task.persistent_info.clone();
            let task_sid = task_info.real_creds().security_state.current_sid;
            let baseline_count = Arc::strong_count(&task_info);
            {
                let task_state = FsNodeState::default();
                assert_eq!(
                    task_state.ensure_class(FsNodeClass::File(FileClass::LnkFile)),
                    FsNodeClass::File(FileClass::LnkFile)
                );
                task_state.set_from_task(&task_info);
                assert_eq!(Arc::strong_count(&task_info), baseline_count + 1);
                assert!(task_state.is_labeled());

                // Reading `task_state`, `sid`, `class`, and `sid_and_class` borrows without cloning
                // the `Arc`.
                assert_eq!(task_state.task_state(), Some(&task_info));
                assert_eq!(task_state.sid(), Some(task_sid));
                assert_eq!(task_state.explicit_sid(), None);
                assert_eq!(task_state.class(), Some(FsNodeClass::File(FileClass::LnkFile)));
                assert_eq!(
                    task_state.sid_and_class(),
                    (Some(task_sid), Some(FsNodeClass::File(FileClass::LnkFile)))
                );
                assert_eq!(Arc::strong_count(&task_info), baseline_count + 1);

                // Subsequent `ensure_class` calls on a `FromTask` node preserve the existing
                // class and allocation.
                assert_eq!(
                    task_state.ensure_class(FsNodeClass::File(FileClass::File)),
                    FsNodeClass::File(FileClass::LnkFile)
                );
                assert_eq!(Arc::strong_count(&task_info), baseline_count + 1);
            }
            assert_eq!(Arc::strong_count(&task_info), baseline_count);
        })
        .await;
    }
}
