// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::{
    CurrentTask, EventHandler, Kernel, MountsWriteToken, TaskContainer, WaitCanceler, Waiter,
    confirm_fs_syscall_trace_if, register_delayed_call,
};
use crate::vfs::file_system::WriteCounter;
use crate::vfs::fs_registry::FsRegistry;
use crate::vfs::pseudo::dynamic_file::{DynamicFile, DynamicFileBuf, DynamicFileSource};
use crate::vfs::pseudo::simple_file::SimpleFileNode;
use crate::vfs::socket::{SocketAddress, SocketHandle, UnixSocket};
use crate::vfs::{
    AccessCheck, CreationStatus, DirEntry, DirEntryHandle, FileHandle, FileObject, FileOps,
    FileSystem, FileSystemHandle, FileSystemOptions, FileWriteGuardMode, FsContext, FsNodeHandle,
    FsNodeOps, FsStr, FsString, OpenAccessCheck, PathBuilder, RenameFlags, SymlinkTarget,
    UnlinkKind, fileops_impl_dataless, fileops_impl_delegate_read_write_and_seek,
    fileops_impl_nonseekable, fileops_impl_noop_sync,
};
use fidl_fuchsia_storage_cache as fstorage_cache;
use fs_args::MountParams;
use fuchsia_component::client::connect_to_protocol_sync;
use fuchsia_rcu::{RcuArc, RcuBox, RcuDroppable, RcuReadScope, RcuWeak};
use fuchsia_rcu_collections::rcu_raw_hash_map::RcuRawHashMap;
use smallvec::SmallVec;
use starnix_logging::{log_debug, log_warn};
use starnix_sync::{LockDepMutex, LockGuarded, MountSubmountsLock, MountsLock, NamespaceFlagsLock};
use starnix_uapi::arc_key::{ArcKey, PtrKey, WeakKey};
use starnix_uapi::auth::Credentials;
use starnix_uapi::device_id::DeviceId;
use starnix_uapi::errors::Errno;
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::mount_flags::{MountFlags, MountpointFlags};
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::unmount_flags::UnmountFlags;
use starnix_uapi::vfs::{FdEvents, ResolveFlags};
use starnix_uapi::{errno, error};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};

/// A mount namespace.
///
/// The namespace records at which entries filesystems are mounted.
#[derive(Debug)]
pub struct Namespace {
    root_mount: MountHandle,

    // Unique ID of this namespace.
    pub id: u64,
}

impl Namespace {
    pub fn new(fs: FileSystemHandle) -> Arc<Namespace> {
        Self::new_with_flags(fs, MountpointFlags::empty())
    }

    pub fn new_with_flags(fs: FileSystemHandle, flags: MountpointFlags) -> Arc<Namespace> {
        let kernel = fs.kernel.upgrade().expect("can't create namespace without a kernel");
        let root_mount = Mount::new(fs, flags);
        Arc::new(Self { root_mount, id: kernel.get_next_namespace_id() })
    }

    pub fn root(&self) -> NamespaceNode {
        self.root_mount.root()
    }

    /// Consumes a bootstrap `Namespace`, panicking if any references to the namespace, its root
    /// mount, or its underlying filesystem remain, or if any entries were created in its root.
    pub(super) fn destroy_bootstrap(self: Arc<Self>) {
        let ns = Arc::into_inner(self).expect("bootstrap namespace still referenced");
        let root_mount =
            Arc::into_inner(ns.root_mount).expect("bootstrap root mount still referenced");
        assert_eq!(root_mount.active_clients(), 0);
        assert_eq!(root_mount.relations.submounts_len(), 0);
        assert_eq!(Arc::strong_count(&root_mount.fs), 1, "bootstrap filesystem still referenced");
        // Both `root_mount.root` and `root_mount.fs.root` hold a strong reference to the root
        // `DirEntry`. Any child `DirEntry` created under the root would also hold a parent
        // reference, increasing the strong count above 2.
        assert_eq!(
            Arc::strong_count(&root_mount.root),
            2,
            "bootstrap root directory must not have children or external references"
        );
    }

    pub fn kernel(&self) -> Arc<Kernel> {
        self.root_mount.kernel()
    }

    pub fn clone_namespace(&self, mounts_guard: &MountsWriteToken) -> Arc<Namespace> {
        Arc::new(Self {
            root_mount: self.root_mount.clone_mount_recursive(mounts_guard),
            id: self.kernel().get_next_namespace_id(),
        })
    }

    /// Translates `node` into the equivalent passive node in `new_ns`, assuming `new_ns` is a
    /// clone of `node`'s namespace. Returns `None` if the corresponding mount path does not exist
    /// in `new_ns`.
    pub(super) fn translate_node(
        node: &NamespaceNode,
        new_ns: &Namespace,
        mounts_guard: &MountsWriteToken,
    ) -> Option<PassiveNode> {
        let mut mountpoints = vec![];
        if let Some(node_mount) = node.mount.as_ref() {
            if node_mount.is_detached(mounts_guard) {
                return PassiveNode::from_node(node);
            }
            // Collect the list of mountpoints that leads to this node's mount passively so
            // intermediate parent mounts are never pinned.
            let mut mount = Arc::clone(node_mount);
            while let Some(mountpoint) = mount.mountpoint_locked(mounts_guard) {
                mountpoints.push(mountpoint.entry);
                let prev = std::mem::replace(&mut mount, mountpoint.mount);
                mounts_guard.defer_drop(prev);
            }
            mounts_guard.defer_drop(mount);
        }
        let mountpoints = mounts_guard.defer_drop(mountpoints);

        // Follow the same path in the new namespace.
        let scope = RcuReadScope::new();
        let mut mount = Arc::clone(&new_ns.root_mount);
        for mountpoint in mountpoints.iter().rev() {
            let next_mount = match mount.relations.get_submount(&scope, &PtrKey::from(mountpoint)) {
                Some(m) => m,
                None => {
                    mounts_guard.defer_drop(mount);
                    return None;
                }
            };
            mounts_guard.defer_drop(std::mem::replace(&mut mount, next_mount));
        }
        Some(PassiveNode::new(mount, Arc::clone(&node.entry)))
    }

    pub fn pivot_root(
        self: &Arc<Namespace>,
        current_root: &NamespaceNode,
        new_root: &NamespaceNode,
        put_old: &NamespaceNode,
    ) -> Result<(), Errno> {
        debug_assert!(new_root.entry.node.is_dir());
        debug_assert!(put_old.entry.node.is_dir());

        let new_root_mount = new_root.mount.as_ref().ok_or_else(|| errno!(EINVAL))?;
        let current_root_mount = current_root.mount.as_ref().ok_or_else(|| errno!(EINVAL))?;
        let put_old_mount = put_old.mount.as_ref().ok_or_else(|| errno!(EINVAL))?;

        if Arc::ptr_eq(new_root_mount, current_root_mount)
            || Arc::ptr_eq(put_old_mount, current_root_mount)
        {
            return error!(EBUSY);
        }

        let current_root_mount = current_root.mount_if_root()?;
        let new_root_mount = new_root.mount_if_root()?;

        if !new_root.is_descendant_of(current_root) {
            return error!(EINVAL);
        }
        if !put_old.is_descendant_of(new_root) {
            return error!(EINVAL);
        }

        let kernel = self.kernel();
        let mounts_guard = kernel.mounts_lock();

        // Prevent a detached mount from being modified via chroot or lingering file descriptors.
        // (`current_root_mount` and `new_root_mount` are checked via `mountpoint()` below.)
        if put_old_mount.is_detached(&mounts_guard) {
            return error!(EINVAL);
        }
        // Reserve `put_old.entry` before mutating any mounts so attaching `current_root_mount` to
        // a removed or evicted directory fails with `ENOENT`, and a concurrent removal or eviction
        // observes `HAS_MOUNTS` and waits for `mounts_guard`.
        let _put_old_reservation =
            kernel.mounts.try_reserve_mount(&mounts_guard, &put_old.entry)?;

        let current_root_mountpoint = mounts_guard.defer_drop(
            current_root_mount.mountpoint_locked(&mounts_guard).ok_or_else(|| errno!(EINVAL))?,
        );
        let new_root_mountpoint = mounts_guard.defer_drop(
            new_root_mount.mountpoint_locked(&mounts_guard).ok_or_else(|| errno!(EINVAL))?,
        );

        // Retain mounts and mountpoint entries so that any drops triggered by
        // unlinking or reparenting under `mounts_guard` are deferred until after
        // the spinlock is released, preventing blocking operations while holding
        // the lock.
        let new_root_parent = mounts_guard.retain(&new_root_mountpoint.mount);
        mounts_guard.retain(&new_root_mountpoint.entry);

        if new_root_mount.peer_group().is_some() || new_root_parent.peer_group().is_some() {
            return error!(EINVAL);
        }

        if put_old_mount.peer_group().is_some() {
            return error!(EINVAL);
        }

        if current_root_mount.peer_group().is_some() {
            return error!(EINVAL);
        }

        let current_root_parent = mounts_guard.retain(&current_root_mountpoint.mount);
        mounts_guard.retain(&current_root_mountpoint.entry);
        if current_root_parent.peer_group().is_some() {
            return error!(EINVAL);
        }

        // Retain the remaining mounts and entries involved in the pivot before
        // detaching and attaching them below.
        mounts_guard.retain(current_root_mount);
        mounts_guard.retain(new_root_mount);
        mounts_guard.retain(put_old_mount);
        mounts_guard.retain(&put_old.entry);

        // Also reserve `current_root_mountpoint.entry` before detaching either mount so
        // `new_root_mount` is not attached to a mountpoint whose removal or eviction is in flight.
        let _current_root_reservation =
            kernel.mounts.try_reserve_mount(&mounts_guard, &current_root_mountpoint.entry)?;

        // 1. Detach new_root_mount from its parent.
        new_root_parent
            .remove_submount_internal(&mounts_guard, &new_root_mountpoint.mount_hash_key())?;

        // 2. Place new_root_mount where current_root_mount was.
        current_root_parent
            .remove_submount_internal(&mounts_guard, &current_root_mountpoint.mount_hash_key())?;
        current_root_parent.create_submount(
            &mounts_guard,
            &current_root_mountpoint.entry,
            WhatSubmount::Existing(Arc::clone(new_root_mount)),
        )?;

        // 3. Attach current_root_mount to put_old.
        put_old_mount.create_submount(
            &mounts_guard,
            &put_old.entry,
            WhatSubmount::Existing(Arc::clone(current_root_mount)),
        )?;

        Ok(())
    }
}

pub struct MountNamespaceFile(pub Arc<Namespace>);

impl FileOps for MountNamespaceFile {
    fileops_impl_nonseekable!();
    fileops_impl_dataless!();
    fileops_impl_noop_sync!();
}

/// High bit of `Mount::active_clients`, set when a non-`MNT_DETACH` unmount seals the mount
/// against new active client pins.
const UNMOUNTED_BIT: usize = 1 << (usize::BITS - 1);

/// Maximum active client count representable in the lower bits of `Mount::active_clients`.
const MAX_ACTIVE_CLIENTS: usize = UNMOUNTED_BIT - 1;

/// Marker state for [`Mount::flags_lock`], serializing updates to [`Mount::flags`].
#[derive(Default)]
struct MountFlagsLockState;

/// An instance of a filesystem mounted in a namespace.
///
/// At a mount, path traversal switches from one filesystem to another.
/// The client sees a composed directory structure that glues together the
/// directories from the underlying FsNodes from those filesystems.
///
/// The mounts in a namespace form a mount tree, with `mountpoint` pointing to the parent and
/// `submounts` pointing to the children.
pub struct Mount {
    root: DirEntryHandle,
    fs: FileSystemHandle,

    /// Holds the flags specific to this mount of the underlying filesystem (`MountpointFlags`).
    flags: LockGuarded<AtomicU32, MountFlagsLockState>,

    /// Lock used to serialize updates of `flags` to ensure consistency during remount operations.
    flags_lock: LockDepMutex<MountFlagsLockState, NamespaceFlagsLock>,

    /// A unique identifier for this mount reported in /proc/pid/mountinfo.
    id: u64,

    /// Packed count of active clients pinning this mount, with `UNMOUNTED_BIT` set once a
    /// non-`MNT_DETACH` unmount commits to removing it.
    active_clients: AtomicUsize,

    /// Active writers on this mount, packed with a read-only seal bit.
    writers: WriteCounter,

    /// The namespace node that this mount is mounted on. This is a tuple instead of a
    /// NamespaceNode because the Mount pointer has to be weak because this is the pointer to the
    /// parent mount, the parent has a pointer to the children too, and making both strong would be
    /// a cycle.
    /// Stores the relationships to other mounts (mountpoint and submounts).
    /// Both require the `MountsWriteToken` to mutate.
    relations: MountRelations,
    // Mount used to contain a Weak<Namespace>. It no longer does because since the mount point
    // hash was moved from Namespace to Mount, nothing actually uses it. Now that
    // Namespace::clone_namespace() is implemented in terms of Mount::clone_mount_recursive, it
    // won't be trivial to add it back. If you end up needing to find a Mount's Namespace, I
    // recommend turning the mountpoint field into an enum of Mountpoint or Namespace, maybe called
    // "parent", and then you can traverse up to the top of the tree.
}

type MountHandle = Arc<Mount>;

#[derive(Debug)]
enum MountWriteGuardTarget {
    Mount(MountHandle),
    FileSystem(FileSystemHandle),
}

/// Scoped guard representing an active writer on a [`FileSystem`] and, for mounted opens, its
/// [`Mount`].
///
/// While held, the [`FileSystem`] (and [`Mount`], when present) cannot be remounted read-only
/// (`MS_REMOUNT | MS_RDONLY` fails with `EBUSY`).
#[must_use]
#[derive(Debug)]
pub struct MountWriteGuard {
    target: MountWriteGuardTarget,
}

impl MountWriteGuard {
    /// Acquires a filesystem-only writer reservation on `fs` without bumping any per-mount
    /// counter, for unmounted opens such as OverlayFS upper-layer backing files.
    ///
    /// Fails with `EROFS` if `fs` is read-only.
    pub(super) fn try_new_for_filesystem(fs: FileSystemHandle) -> Result<Self, Errno> {
        fs.writers.try_acquire()?;
        Ok(Self { target: MountWriteGuardTarget::FileSystem(fs) })
    }
}

impl Drop for MountWriteGuard {
    fn drop(&mut self) {
        match &self.target {
            MountWriteGuardTarget::Mount(mount) => {
                // Release the per-mount counter before the superblock counter (the reverse of
                // acquisition order) so that observing `fs.writers == 0` guarantees
                // `mount.writers == 0` for every mount of `fs`.
                mount.writers.release();
                mount.fs.writers.release();
            }
            MountWriteGuardTarget::FileSystem(fs) => {
                fs.writers.release();
            }
        }
    }
}

/// Public representation of the mount options.
#[derive(Clone, Debug)]
pub struct MountInfo {
    handle: Option<MountHandle>,
}

impl MountInfo {
    /// `MountInfo` for a element that is not tied to a given mount. Mount flags will be considered
    /// empty.
    pub fn detached() -> Self {
        None.into()
    }

    /// The mount flags of the represented mount.
    pub fn flags(&self) -> MountFlags {
        if let Some(handle) = &self.handle {
            handle.flags()
        } else {
            // Consider not mounted node have the NOATIME flags.
            MountFlags::NOATIME
        }
    }

    /// Checks whether this `MountInfo` represents a writable file system mount.
    pub fn check_readonly_filesystem(&self) -> Result<(), Errno> {
        if self.flags().contains(MountFlags::RDONLY) {
            return error!(EROFS);
        }
        Ok(())
    }

    /// Acquires a [`MountWriteGuard`] if this `MountInfo` refers to a mounted filesystem.
    ///
    /// Returns `Ok(None)` for detached or anonymous nodes not associated with a mount, or
    /// `Err(EROFS)` if either the mount or its backing filesystem is read-only.
    pub fn try_add_writer(&self) -> Result<Option<MountWriteGuard>, Errno> {
        match &self.handle {
            Some(mount) => mount.try_add_writer().map(Some),
            None => Ok(None),
        }
    }

    /// Checks whether this `MountInfo` represents an executable file system mount.
    pub fn check_noexec_filesystem(&self) -> Result<(), Errno> {
        if self.flags().contains(MountFlags::NOEXEC) {
            return error!(EACCES);
        }
        Ok(())
    }
}

impl Deref for MountInfo {
    type Target = Option<MountHandle>;

    fn deref(&self) -> &Self::Target {
        &self.handle
    }
}

impl DerefMut for MountInfo {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.handle
    }
}

impl std::cmp::PartialEq for MountInfo {
    fn eq(&self, other: &Self) -> bool {
        self.handle.as_ref().map(Arc::as_ptr) == other.handle.as_ref().map(Arc::as_ptr)
    }
}

impl std::cmp::Eq for MountInfo {}

impl Into<MountInfo> for Option<MountHandle> {
    fn into(self) -> MountInfo {
        MountInfo { handle: self }
    }
}

/// Active client reference to an optional [`Mount`], preventing non-`MNT_DETACH` unmounts while
/// held.
///
/// Dereferences to [`MountInfo`] so callers can inspect mount flags and mount identity directly.
#[derive(Debug, PartialEq, Eq)]
pub struct ActiveMount {
    info: MountInfo,
}

impl ActiveMount {
    /// Returns an [`ActiveMount`] not tied to any [`Mount`].
    pub fn detached() -> Self {
        Self { info: MountInfo::detached() }
    }

    /// Attempts to pin `mount` as an active client, returning `Err(mount)` without dropping it if
    /// a non-`MNT_DETACH` unmount has already sealed it.
    fn try_from_mount(mount: MountHandle) -> Result<Self, MountHandle> {
        if mount.try_add_active() { Ok(Self { info: Some(mount).into() }) } else { Err(mount) }
    }

    /// Returns a passive [`MountInfo`] for the same mount without pinning it against unmounts.
    pub fn to_passive(&self) -> MountInfo {
        self.info.clone()
    }

    /// Releases this active client pin immediately and returns the underlying passive
    /// [`MountHandle`] (if mounted) without dropping the `Arc<Mount>`.
    fn into_passive(mut self) -> Option<MountHandle> {
        let mount = self.info.handle.take()?;
        mount.release_active();
        Some(mount)
    }
}

impl Clone for ActiveMount {
    fn clone(&self) -> Self {
        if let Some(mount) = self.info.as_ref() {
            mount.increment_active();
        }
        Self { info: self.info.clone() }
    }
}

impl Drop for ActiveMount {
    fn drop(&mut self) {
        if let Some(mount) = self.info.as_ref() {
            mount.release_active();
        }
    }
}

impl Deref for ActiveMount {
    type Target = MountInfo;

    fn deref(&self) -> &Self::Target {
        &self.info
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DeletedSuffix {
    Append,
    Omit,
}

/// Internal passive reference to a directory entry and its [`Mount`], used for mount-tree
/// traversal and `/proc` reporting without pinning mounts against unmounts.
#[derive(Clone)]
pub(super) struct PassiveNode {
    mount: MountHandle,
    entry: DirEntryHandle,
}

impl PassiveNode {
    fn new(mount: MountHandle, entry: DirEntryHandle) -> Self {
        Self { mount, entry }
    }

    pub(super) fn from_node(node: &NamespaceNode) -> Option<Self> {
        let mount = Arc::clone(node.mount.as_ref()?);
        Some(Self { mount, entry: Arc::clone(&node.entry) })
    }

    /// Converts this passive node into an active [`NamespaceNode`].
    ///
    /// # Panics
    ///
    /// Panics if `self.mount` has already been sealed by a non-`MNT_DETACH` unmount.
    pub(super) fn into_active(self) -> NamespaceNode {
        NamespaceNode::new(self.mount, self.entry)
    }

    fn is_mount_root(&self) -> bool {
        Arc::ptr_eq(&self.entry, &self.mount.root)
    }

    fn mount_hash_key(&self) -> PtrKey<DirEntry> {
        PtrKey::from(&self.entry)
    }

    fn mountpoint_from(
        mount: &MountHandle,
        entry: &DirEntryHandle,
        deferred_mounts: &mut SmallVec<[MountHandle; 2]>,
    ) -> Option<PassiveNode> {
        // Subsequent steps of `traverse_mounts` may land on a non-root mountpoint in the parent
        // mount, so keep checking `mount.root` here even when the caller checked the start node.
        if !Arc::ptr_eq(entry, &mount.root) {
            return None;
        }
        mount.mountpoint_defer_drop(deferred_mounts)
    }

    fn enter_one_mount_from(mount: &MountHandle, entry: &DirEntryHandle) -> Option<PassiveNode> {
        if !entry.has_mounts() {
            return None;
        }
        let submount = mount.relations.get_submount(&RcuReadScope::new(), &PtrKey::from(entry))?;
        let root = Arc::clone(&submount.root);
        Some(PassiveNode::new(submount, root))
    }

    /// Traverses mount boundaries passively under `mounts_lock.read_seq`, deferring drops of any
    /// intermediate or retried handles until after the sequence section exits, and calls `finish`
    /// on the final destination node before `read_seq` validates its sequence number.
    ///
    /// Returns `None` if `step` produces no mount transition from `(mount, entry)`. On retry,
    /// `discard` converts a previously returned `Ok` value back into any `PassiveNode` whose drop
    /// must remain deferred, and `Err(node)` from `finish` defers `node` and waits for retry.
    fn traverse_mounts<T>(
        mount: &MountHandle,
        entry: &DirEntryHandle,
        step: impl Fn(
            &MountHandle,
            &DirEntryHandle,
            &mut SmallVec<[MountHandle; 2]>,
        ) -> Option<PassiveNode>,
        finish: impl Fn(PassiveNode) -> Result<T, PassiveNode>,
        discard: impl Fn(T) -> Option<PassiveNode>,
    ) -> Option<T> {
        enum TraverseResult<T> {
            Unchanged,
            Moved(T),
            Retry,
        }
        // Defer dropping any intermediate or retried nodes until after `read_seq` finishes, since
        // dropping the last `Arc<Mount>` invokes `FileSystemOps::unmount` (which may acquire locks
        // ordered before `MountsLevel`, such as `FuseConnectionStateLock`) and dropping the last
        // `Arc<DirEntry>` runs `DirEntry::drop`, which acquires `parent.children.write()`.
        let kernel = entry.node.fs().kernel.upgrade().expect("kernel");
        let deferred_nodes = RefCell::new(SmallVec::<[PassiveNode; 4]>::new());
        let deferred_mounts = RefCell::new(SmallVec::<[MountHandle; 2]>::new());
        let result = RefCell::new(TraverseResult::Retry);
        kernel.mounts_lock.read_seq(|| {
            let mut nodes = deferred_nodes.borrow_mut();
            let mut mounts = deferred_mounts.borrow_mut();
            if let TraverseResult::Moved(prev) =
                std::mem::replace(&mut *result.borrow_mut(), TraverseResult::Retry)
            {
                if let Some(prev_passive) = discard(prev) {
                    nodes.push(prev_passive);
                }
            }
            let Some(mut current) = step(mount, entry, &mut mounts) else {
                *result.borrow_mut() = TraverseResult::Unchanged;
                return;
            };
            while let Some(next) = step(&current.mount, &current.entry, &mut mounts) {
                nodes.push(std::mem::replace(&mut current, next));
            }
            match finish(current) {
                Ok(value) => *result.borrow_mut() = TraverseResult::Moved(value),
                Err(node) => nodes.push(node),
            }
        });
        drop(deferred_nodes);
        drop(deferred_mounts);
        match result.into_inner() {
            TraverseResult::Unchanged => None,
            TraverseResult::Moved(value) => Some(value),
            TraverseResult::Retry => unreachable!("read_seq retries until a stable result"),
        }
    }

    fn escape_mount(self) -> PassiveNode {
        if !self.is_mount_root() {
            return self;
        }
        Self::traverse_mounts(&self.mount, &self.entry, Self::mountpoint_from, Ok, Some)
            .unwrap_or(self)
    }

    fn is_descendant_of(&self, ancestor: &PassiveNode) -> bool {
        let ancestor = ancestor.clone().escape_mount();
        let mut current = self.clone().escape_mount();
        while current != ancestor {
            if let Some(parent) = current.entry.parent() {
                current.entry = parent;
                current = current.escape_mount();
            } else {
                return false;
            }
        }
        true
    }

    fn path_from_root(&self, root: Option<&PassiveNode>) -> PathWithReachability {
        self.path_from_root_inner(root, DeletedSuffix::Append)
    }

    fn path_from_root_inner(
        &self,
        root: Option<&PassiveNode>,
        deleted_suffix: DeletedSuffix,
    ) -> PathWithReachability {
        let mut path = PathBuilder::new();
        let mut current = self.clone().escape_mount();
        let root = root.map(|r| r.clone().escape_mount());
        let mut reachable = true;
        // Defer dropping intermediate `DirEntryHandle`s until after `RcuReadScope` exits, and
        // exit the scope only when crossing a mount root so `escape_mount()` runs outside RCU.
        let mut deferred = SmallVec::<[DirEntryHandle; 8]>::new();
        'outer: while root.as_ref().is_none_or(|r| current != *r) {
            if current.is_mount_root() {
                reachable = root.is_none();
                break;
            }
            {
                let scope = RcuReadScope::new();
                loop {
                    let Some(parent) = current.entry.parent() else {
                        reachable = root.is_none();
                        break 'outer;
                    };
                    path.prepend_element(current.entry.local_name(&scope));
                    deferred.push(std::mem::replace(&mut current.entry, parent));
                    if root.as_ref().is_some_and(|r| current == *r) {
                        break 'outer;
                    }
                    if current.is_mount_root() {
                        break;
                    }
                }
            }
            current = current.escape_mount();
        }
        drop(deferred);

        let mut absolute_path = path.build_absolute();
        if deleted_suffix == DeletedSuffix::Append && self.entry.is_dead() {
            absolute_path.extend_from_slice(b" (deleted)");
        }

        if reachable {
            PathWithReachability::Reachable(absolute_path)
        } else {
            PathWithReachability::Unreachable(absolute_path)
        }
    }
}

impl PartialEq for PassiveNode {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.mount, &other.mount) && Arc::ptr_eq(&self.entry, &other.entry)
    }
}

impl Eq for PassiveNode {}

/// Attachment state of a [`Mount`] within a [`Namespace`]'s mount tree.
#[derive(Clone, Debug, Default, RcuDroppable)]
enum MountpointState {
    /// Root [`Mount`] of a [`Namespace`], or a newly constructed [`Mount`] prior to attachment.
    #[default]
    Root,
    /// Submount attached to a `parent` [`Mount`] at a mountpoint `entry`.
    Attached { parent: Weak<Mount>, entry: Weak<DirEntry> },
    /// Submount that has been unmounted and disconnected from the mount table.
    Detached,
}

#[derive(Default)]
struct MountRelations {
    /// Attachment state of this [`Mount`] relative to its parent [`Mount`] in the [`Namespace`].
    mountpoint: LockGuarded<RcuBox<MountpointState>, MountsWriteToken>,
    /// The active submounts, keyed by the directory entry in this mount where they are mounted.
    submounts: LockDepMutex<HashMap<PtrKey<DirEntry>, Submount>, MountSubmountsLock>,
    /// A lock-free RCU friendly view of [submounts].
    submount_lookup: RcuRawHashMap<WeakKey<DirEntry>, Weak<Mount>>,
    /// The membership of this mount in its peer group.
    peer_group: LockGuarded<RcuArc<PeerGroup>, MountsWriteToken>,
    /// The membership of this mount in a PeerGroup's downstream.
    upstream: LockGuarded<RcuWeak<PeerGroup>, MountsWriteToken>,
}

impl MountRelations {
    fn get_submount(
        &self,
        scope: &starnix_rcu::RcuReadScope,
        key: &PtrKey<DirEntry>,
    ) -> Option<MountHandle> {
        self.submount_lookup.get(scope, key).and_then(|weak| weak.upgrade())
    }

    fn has_submount(&self, scope: &starnix_rcu::RcuReadScope, key: &PtrKey<DirEntry>) -> bool {
        self.submount_lookup.get(scope, key).is_some_and(|weak| weak.strong_count() > 0)
    }

    fn insert_submount(
        &self,
        _guard: &MountsWriteToken,
        key: WeakKey<DirEntry>,
        value: Weak<Mount>,
        submount: Submount,
    ) -> Option<Submount> {
        let ptr_key = PtrKey::from(key.0.as_ptr());
        let old_submount = self.submounts.lock().insert(ptr_key, submount);
        let scope = starnix_rcu::RcuReadScope::new();
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe { self.submount_lookup.insert(&scope, key, value) };
        old_submount
    }

    fn remove_submount(
        &self,
        guard: &MountsWriteToken,
        key: &PtrKey<DirEntry>,
    ) -> Result<Submount, Errno> {
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        let _ = unsafe { self.submount_lookup.remove(key) };
        let submount = self.submounts.lock().remove(key).ok_or_else(|| errno!(EINVAL))?;
        submount.mount().relations.detach_mountpoint(guard);
        Ok(submount)
    }

    fn drain_submounts_into(&self, _guard: &MountsWriteToken, pending: &mut Vec<Submount>) {
        if self.submounts_len() == 0 {
            return;
        }
        pending.extend(self.submounts.lock().drain().map(|(_, sub)| sub));
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe { self.submount_lookup.clear() };
    }

    /// Iteratively disconnects all submounts below this [`Mount`] from each other and from the
    /// mount table.
    ///
    /// Per `umount2(2)`, `MNT_DETACH` must "immediately disconnect the filesystem and all
    /// filesystems mounted below it from each other and from the mount table".
    fn detach_submounts_recursive(&self, guard: &MountsWriteToken) {
        let mut pending = Vec::new();
        self.drain_submounts_into(guard, &mut pending);
        if pending.is_empty() {
            return;
        }
        let mut detached = Vec::with_capacity(pending.len());
        while let Some(submount) = pending.pop() {
            let mount = submount.mount();
            mount.relations.detach_mountpoint(guard);
            mount.make_private(guard);
            mount.relations.drain_submounts_into(guard, &mut pending);
            detached.push(submount);
        }
        guard.defer_drop(detached);
    }

    fn iter_submounts<'a>(
        &'a self,
        scope: &'a starnix_rcu::RcuReadScope,
    ) -> impl Iterator<Item = (&'a WeakKey<DirEntry>, &'a Weak<Mount>)> {
        let mut cursor = self.submount_lookup.cursor(scope);
        std::iter::from_fn(move || {
            let current = cursor.current();
            if current.is_some() {
                cursor.advance();
            }
            current
        })
    }

    fn clone_submounts(&self, _guard: &MountsWriteToken) -> Vec<(DirEntryHandle, MountHandle)> {
        self.submounts
            .lock()
            .values()
            .map(|submount| (Arc::clone(&submount.dir), Arc::clone(submount.mount())))
            .collect()
    }

    fn submounts_len(&self) -> usize {
        self.submount_lookup.len()
    }

    fn set_mountpoint(&self, guard: &MountsWriteToken, parent: Weak<Mount>, entry: Weak<DirEntry>) {
        self.mountpoint.write(guard).update(MountpointState::Attached { parent, entry });
    }

    fn detach_mountpoint(&self, guard: &MountsWriteToken) {
        self.mountpoint.write(guard).update(MountpointState::Detached);
    }

    fn mountpoint<'a>(&'a self, scope: &'a starnix_rcu::RcuReadScope) -> &'a MountpointState {
        self.mountpoint.as_ref(scope)
    }

    fn take_peer_group(&self, guard: &MountsWriteToken) -> Option<Arc<PeerGroup>> {
        let peer_group = self.peer_group.upgrade();
        self.peer_group.write(guard).update(None);
        peer_group
    }

    fn take_upstream(&self, guard: &MountsWriteToken) -> Option<Arc<PeerGroup>> {
        let upstream = self.upstream.upgrade();
        self.upstream.write(guard).update(Weak::new());
        upstream
    }
}

/// A group of mounts. Setting MS_SHARED on a mount puts it in its own peer group. Any bind mounts
/// of a mount in the group are also added to the group. A mount created in any mount in a peer
/// group will be automatically propagated (recreated) in every other mount in the group.
#[derive(Default)]
struct PeerGroup {
    id: u64,
    mounts: RcuRawHashMap<WeakKey<Mount>, ()>,
    downstream: RcuRawHashMap<WeakKey<Mount>, ()>,
}

pub enum WhatToMount {
    Fs(FileSystemHandle),
    Bind(NamespaceNode),
}

enum WhatSubmount {
    New(WhatToMount, MountpointFlags),
    Existing(MountHandle),
}

impl Mount {
    /// Creates an unattached mount backed by `fs`.
    pub fn new(fs: FileSystemHandle, mut flags: MountpointFlags) -> MountHandle {
        // If `flags` does not explicitly specify an access-time flag then default to `RELATIME`.
        flags.default_atime_from(MountpointFlags::RELATIME);
        Self::new_with_root(fs.root().clone(), flags)
    }

    fn new_from_what(
        mounts_guard: &MountsWriteToken,
        what: WhatToMount,
        flags: MountpointFlags,
    ) -> Result<MountHandle, Errno> {
        let what = mounts_guard.defer_drop(what);
        match &*what {
            WhatToMount::Fs(fs) => Ok(Self::new(Arc::clone(fs), flags)),
            WhatToMount::Bind(node) => {
                // A target node may not have a mount point if it's an anonymous node. Modern Linux
                // (6.15+) returns ENOENT in this case, rather than the more intuitive EINVAL.
                let mount = node.mount.as_ref().ok_or_else(|| errno!(ENOENT))?;
                // Prevent a detached mount from being cloned via lingering file descriptors.
                if mount.is_detached(mounts_guard) {
                    return error!(EINVAL);
                }
                Ok(mount.clone_mount(mounts_guard, &node.entry, flags.into()))
            }
        }
    }

    fn new_with_root(root: DirEntryHandle, flags: MountpointFlags) -> MountHandle {
        let fs = root.node.fs();
        let kernel = fs.kernel.upgrade().expect("can't create mount without kernel");
        let mount_flags = flags & MountpointFlags::STORED_ON_MOUNT;
        Arc::new(Self {
            id: kernel.get_next_mount_id(),
            flags: LockGuarded::new(AtomicU32::new(mount_flags.bits())),
            flags_lock: Default::default(),
            root,
            active_clients: AtomicUsize::new(0),
            writers: WriteCounter::new(mount_flags.contains(MountpointFlags::RDONLY)),
            fs,
            relations: Default::default(),
        })
    }

    /// Namespace node referring to the root of this mount.
    fn root(self: &MountHandle) -> NamespaceNode {
        NamespaceNode::new(Arc::clone(self), Arc::clone(&self.root))
    }

    /// Filesystem mounted at this mount point.
    pub(crate) fn fs(&self) -> &FileSystemHandle {
        &self.fs
    }

    fn kernel(&self) -> Arc<Kernel> {
        self.fs.kernel.upgrade().expect("No Kernel")
    }

    /// Create the specified mount as a child. Also propagate it to the mount's peer group.
    fn create_submount(
        self: &MountHandle,
        mounts_guard: &MountsWriteToken,
        dir: &DirEntryHandle,
        what: WhatSubmount,
    ) -> Result<(), Errno> {
        // Necessary to make a copy to prevent excess replication, see the comment on the
        // following Mount::new call.
        let peers = self.peer_group().map(|g| g.copy_propagation_targets()).unwrap_or_default();
        let peers = mounts_guard.defer_drop(peers);

        // Create the mount after copying the peer list, because in the case of creating a bind
        // mount inside itself, the new mount would get added to our peer group during the
        // Mount::new call, but we don't want to replicate into it already. For an example see
        // MountTest.QuizBRecursion.
        let mount = match what {
            WhatSubmount::Existing(mount) => mount,
            WhatSubmount::New(what, flags) => Mount::new_from_what(mounts_guard, what, flags)?,
        };

        if self.is_shared() {
            mount.make_shared(mounts_guard);
        }

        for peer in &*peers {
            if Arc::ptr_eq(self, peer) {
                continue;
            }
            let clone = mount.clone_mount_recursive(mounts_guard);
            peer.add_submount_internal(mounts_guard, dir, clone);
        }

        self.add_submount_internal(mounts_guard, dir, mount);
        Ok(())
    }

    fn remove_submount(
        self: &MountHandle,
        mounts_guard: &MountsWriteToken,
        target: &Mount,
        mount_hash_key: &PtrKey<DirEntry>,
        flags: UnmountFlags,
    ) -> Result<(), Errno> {
        // For non-lazy unmounts, fail fast before copying peer groups if `target` has submounts or
        // active clients, sealing `target` against new active client pins under `mounts_guard`.
        if !flags.contains(UnmountFlags::DETACH) {
            if target.relations.submounts_len() != 0 || !target.begin_unmount(mounts_guard) {
                return error!(EBUSY);
            }
        }

        if let Some(peer_group) = self.peer_group() {
            let peer_group = mounts_guard.defer_drop(peer_group);
            // create_submount explains why we need to make a copy of peers.
            let peers = mounts_guard.defer_drop(peer_group.copy_propagation_targets());

            // mount_namespaces(7): If B is shared, then all most-recently-mounted mounts at b on
            // mounts that receive propagation from mount B and do not have submounts under them are
            // unmounted.
            let mut propagated = Vec::new();
            {
                let scope = RcuReadScope::new();
                for peer in &*peers {
                    if Arc::ptr_eq(self, peer) {
                        continue;
                    }
                    if let Some(submount) = peer.relations.get_submount(&scope, mount_hash_key) {
                        if submount.relations.submounts_len() == 0 {
                            propagated.push((Arc::clone(peer), submount));
                        }
                    }
                }
            }
            if !propagated.is_empty() {
                let propagated = mounts_guard.defer_drop(propagated);
                // Seal all eligible propagated peer submounts against new active client pins before
                // detaching any of them. If any peer mount is busy, roll back previously sealed
                // mounts under `mounts_guard` and fail with `EBUSY`.
                if !flags.contains(UnmountFlags::DETACH) {
                    for (index, (_, peer_submount)) in propagated.iter().enumerate() {
                        if !peer_submount.begin_unmount(mounts_guard) {
                            for (_, sealed) in &propagated[..index] {
                                sealed.abort_unmount(mounts_guard);
                            }
                            target.abort_unmount(mounts_guard);
                            return error!(EBUSY);
                        }
                    }
                }

                for (peer, submount) in &*propagated {
                    submount.make_private(mounts_guard);
                    let _ = peer.remove_submount_internal(mounts_guard, mount_hash_key);
                }
            }
        }

        let submount = self.relations.remove_submount(mounts_guard, mount_hash_key)?;
        submount.mount().make_private(mounts_guard);
        submount.mount().relations.detach_submounts_recursive(mounts_guard);
        mounts_guard.defer_drop(submount);
        Ok(())
    }

    pub fn move_mount(
        source_mount: &MountHandle,
        target_mount: &MountHandle,
        target_dir: &DirEntryHandle,
    ) -> Result<(), Errno> {
        let kernel = target_mount.kernel();
        let mounts_guard = kernel.mounts_lock();
        // Prevent a detached mount from being modified via any lingering file descriptors to it.
        if source_mount.is_detached(&mounts_guard) || target_mount.is_detached(&mounts_guard) {
            return error!(EINVAL);
        }
        // Reserve `target_dir` before detaching `source_mount` so moving onto a removed or evicted
        // entry fails with `ENOENT`, and a concurrent removal or eviction observes `HAS_MOUNTS`
        // and waits for `mounts_guard`.
        let _target_reservation = kernel.mounts.try_reserve_mount(&mounts_guard, target_dir)?;

        let source_mountpoint =
            source_mount.mountpoint_locked(&mounts_guard).ok_or_else(|| errno!(EIO))?;
        let source_mountpoint = mounts_guard.defer_drop(source_mountpoint);
        let source_parent = mounts_guard.retain(&source_mountpoint.mount);

        // First, disconnect the mount from its parent.
        {
            if source_parent.peer_group().is_some() {
                // Sayeth mount(2):
                // EINVAL A move operation (MS_MOVE) was attempted, but the parent mount of source
                //        mount has propagation type MS_SHARED.
                return error!(EINVAL);
            }
            source_parent
                .remove_submount_internal(&mounts_guard, &source_mountpoint.mount_hash_key())?;
        }

        target_mount.create_submount(
            &mounts_guard,
            target_dir,
            WhatSubmount::Existing(Arc::clone(source_mount)),
        )?;
        Ok(())
    }

    /// Create a new mount with the same filesystem, flags, and peer group (or upstream peer group
    /// for non-shared downstream mounts). Used for bind mounts, cloned mount namespaces, and
    /// propagation.
    fn clone_mount(
        self: &MountHandle,
        mounts_guard: &MountsWriteToken,
        new_root: &DirEntryHandle,
        flags: MountFlags,
    ) -> MountHandle {
        assert!(new_root.is_descendant_of(&self.root));
        // According to mount(2) on bind mounts, all flags other than MS_REC are ignored when doing
        // a bind mount.
        let clone = Self::new_with_root(Arc::clone(new_root), self.mount_flags());

        if flags.contains(MountFlags::REC) && self.relations.submounts_len() != 0 {
            let submounts = mounts_guard.defer_drop(self.relations.clone_submounts(mounts_guard));
            for (dir, submount) in &*submounts {
                if dir.is_descendant_of(new_root) {
                    let submount = submount.clone_mount_recursive(mounts_guard);
                    clone.add_submount_internal_unchecked(mounts_guard, dir, submount);
                }
            }
        }

        // Share the source's peer group. A non-shared downstream mount has no peer group, so
        // attach the clone to the same upstream peer group instead. A shared downstream mount
        // needs no extra link: propagation to any downstream member reaches its whole peer group
        // (see `collect_propagation_targets`).
        if let Some(peer_group) = self.peer_group() {
            let peer_group = mounts_guard.defer_drop(peer_group);
            clone.set_peer_group(mounts_guard, Arc::clone(&peer_group));
        } else if let Some(upstream) = self.upstream() {
            let upstream = mounts_guard.defer_drop(upstream);
            clone.set_upstream(mounts_guard, &upstream);
        }

        clone
    }

    /// Do a clone of the full mount hierarchy below this mount. Used for creating mount
    /// namespaces and creating copies to use for propagation.
    fn clone_mount_recursive(self: &MountHandle, mounts_guard: &MountsWriteToken) -> MountHandle {
        self.clone_mount(mounts_guard, &self.root, MountFlags::REC)
    }

    /// Visits `self` and every currently attached descendant mount iteratively without dropping
    /// `MountHandle`s under `mounts_guard`.
    fn for_each_attached_mount(
        self: &MountHandle,
        mounts_guard: &MountsWriteToken,
        mut f: impl FnMut(&MountHandle),
    ) {
        let mut stack = vec![Arc::clone(self)];
        let scope = RcuReadScope::new();
        while let Some(mount) = stack.pop() {
            f(&mount);
            for (_, submount) in mount.relations.iter_submounts(&scope) {
                if let Some(submount) = submount.upgrade() {
                    stack.push(submount);
                }
            }
            mounts_guard.defer_drop(mount);
        }
    }

    pub fn change_propagation(
        self: &MountHandle,
        mounts_guard: &MountsWriteToken,
        flag: MountFlags,
        recursive: bool,
    ) {
        let apply = |mount: &MountHandle| match flag {
            MountFlags::SHARED => mount.make_shared(mounts_guard),
            MountFlags::PRIVATE => mount.make_private(mounts_guard),
            MountFlags::DOWNSTREAM => mount.make_downstream(mounts_guard),
            _ => {
                log_warn!("mount propagation {:?}", flag);
            }
        };
        if recursive {
            self.for_each_attached_mount(mounts_guard, apply);
        } else {
            apply(self);
        }
    }

    /// Returns the effective flags for the `Mount`, calculated as the union of the mount flags
    /// associated with the `FileSystem`, and with the `Mount` itself.
    fn flags(&self) -> MountFlags {
        MountFlags::from(self.mount_flags()) | self.fs.flags().into()
    }

    /// Returns the mount flags stored unique to this `Mount`.
    fn mount_flags(&self) -> MountpointFlags {
        MountpointFlags::from_bits_truncate(self.flags.load(Ordering::Acquire))
    }

    /// Acquires a [`MountWriteGuard`] on both this mount's [`FileSystem`] and this [`Mount`].
    ///
    /// Fails with `EROFS` if either the backing filesystem or this mount is read-only.
    pub fn try_add_writer(self: &MountHandle) -> Result<MountWriteGuard, Errno> {
        if self.writers.is_readonly() {
            return error!(EROFS);
        }
        self.fs.writers.try_acquire()?;
        if let Err(err) = self.writers.try_acquire() {
            self.fs.writers.release();
            return Err(err);
        }
        Ok(MountWriteGuard { target: MountWriteGuardTarget::Mount(Arc::clone(self)) })
    }

    /// Updates the `Mount` with the per-mount flags specified in `flags`, while preserving the
    /// existing access-time flag if no access-time flag is set in `flags`.
    ///
    /// Fails with `EBUSY` if `flags` sets [`MountpointFlags::RDONLY`] while writers are active on
    /// this mount.
    pub fn update_flags(&self, mut flags: MountpointFlags) -> Result<(), Errno> {
        let guard = self.flags_lock.lock();
        // Since Linux 3.17, if none of MS_NOATIME, MS_NODIRATIME,
        // MS_RELATIME, or MS_STRICTATIME is specified in mountflags, then
        // the remount operation preserves the existing values of these
        // flags (rather than defaulting to MS_RELATIME).
        flags.default_atime_from(self.mount_flags());
        flags &= MountpointFlags::STORED_ON_MOUNT;
        if flags.contains(MountpointFlags::RDONLY) {
            self.writers.try_set_readonly()?;
            self.flags.write(&guard).store(flags.bits(), Ordering::Release);
        } else {
            // Publish writable flags before unsealing writers so new writers see writable flags.
            self.flags.write(&guard).store(flags.bits(), Ordering::Release);
            self.writers.clear_readonly();
        }
        Ok(())
    }

    /// Number of active clients pinning this mount.
    fn active_clients(&self) -> usize {
        self.active_clients.load(Ordering::Acquire) & !UNMOUNTED_BIT
    }

    /// Attempts to pin this mount as an active client, returning `false` if a non-`MNT_DETACH`
    /// unmount has already sealed it.
    fn try_add_active(&self) -> bool {
        // Both success and failure use `Ordering::Acquire` so that observing `UNMOUNTED_BIT`
        // synchronizes with `begin_unmount` (`Ordering::AcqRel`), guaranteeing a concurrent
        // `RwSeqLock::read_seq` observes the updated sequence number and retries.
        self.active_clients
            .try_update(Ordering::Acquire, Ordering::Acquire, |count| {
                if count & UNMOUNTED_BIT != 0 {
                    return None;
                }
                assert!(count < MAX_ACTIVE_CLIENTS, "active client count overflow");
                Some(count + 1)
            })
            .is_ok()
    }

    /// Increments the active client count when the caller already holds an active pin.
    fn increment_active(&self) {
        let prev = self.active_clients.fetch_add(1, Ordering::Relaxed);
        debug_assert!(prev & UNMOUNTED_BIT == 0, "cloned active pin on unmounted mount");
        debug_assert!(prev >= 1, "cloned active pin with zero active count");
        assert!(prev < MAX_ACTIVE_CLIENTS, "active client count overflow");
    }

    /// Releases one active client pin on this mount.
    fn release_active(&self) {
        let prev = self.active_clients.fetch_sub(1, Ordering::Release);
        debug_assert!(prev & UNMOUNTED_BIT == 0, "released active pin on unmounted mount");
        debug_assert!(prev >= 1, "active client count underflow");
    }

    /// Seals this mount against new active clients for a non-`MNT_DETACH` unmount, returning
    /// `false` without modifying `active_clients` if any active client currently pins it.
    fn begin_unmount(&self, _mounts_guard: &MountsWriteToken) -> bool {
        self.active_clients
            .compare_exchange(0, UNMOUNTED_BIT, Ordering::AcqRel, Ordering::Acquire)
            .is_ok()
    }

    /// Reverts a [`Mount::begin_unmount`] seal when a propagated unmount fails because a peer
    /// mount is busy.
    fn abort_unmount(&self, _mounts_guard: &MountsWriteToken) {
        let prev = self.active_clients.swap(0, Ordering::Release);
        debug_assert_eq!(prev, UNMOUNTED_BIT);
    }

    fn unmount(&self, mounts_guard: &MountsWriteToken, flags: UnmountFlags) -> Result<(), Errno> {
        // Prevent a detached mount from being unmounted again via lingering file descriptors
        // (returning `EINVAL` rather than `EBUSY` even when open files keep it active).
        if self.is_detached(mounts_guard) {
            return error!(EINVAL);
        }
        let mountpoint = match self.mountpoint_locked(mounts_guard) {
            Some(mountpoint) => mounts_guard.defer_drop(mountpoint),
            None => {
                // Unmounting the namespace root fails with `EBUSY` for non-lazy unmounts when busy
                // and `EINVAL` otherwise.
                if !flags.contains(UnmountFlags::DETACH)
                    && (self.active_clients() > 0 || self.relations.submounts_len() != 0)
                {
                    return error!(EBUSY);
                }
                return error!(EINVAL);
            }
        };
        mountpoint.mount.remove_submount(mounts_guard, self, &mountpoint.mount_hash_key(), flags)
    }

    /// Reconfigures the `FileSystem` backing this mount and updates this mount's per-mount flags
    /// from `flags` atomically with respect to concurrent superblock remounts.
    ///
    /// Fails with `EBUSY` if `flags` (or the effective flags returned by
    /// [`FileSystemOps::reconfigure`]) sets `RDONLY` while writers are active on the filesystem;
    /// also propagates any error returned by [`FileSystemOps::reconfigure`].
    pub fn reconfigure(
        &self,
        current_task: &CurrentTask,
        flags: MountFlags,
        params: &MountParams,
    ) -> Result<(), Errno> {
        let (_guard, _fs_flags) =
            self.fs.reconfigure_locked(current_task, flags.file_system_flags(), params)?;
        self.update_flags(flags.mountpoint_flags())
    }

    /// Returns true if there is a submount on top of `dir_entry`.
    pub fn has_submount(&self, dir_entry: &DirEntryHandle) -> bool {
        let scope = RcuReadScope::new();
        self.relations.has_submount(&scope, &PtrKey::from(dir_entry))
    }

    /// Whether this [`Mount`] has been unmounted from the mount table.
    pub fn is_detached(&self, _mounts_guard: &MountsWriteToken) -> bool {
        // Distinguishes an unmounted submount (`MountpointState::Detached`) from a `Namespace`'s
        // `root_mount` (`MountpointState::Root`). Because
        // `MountRelations::detach_submounts_recursive` transitions all submounts beneath a lazily
        // unmounted (`MNT_DETACH`) mount to `MountpointState::Detached`, checking this `Mount`'s
        // own `MountpointState` is sufficient.
        let scope = RcuReadScope::new();
        matches!(self.relations.mountpoint(&scope), MountpointState::Detached)
    }

    fn mountpoint_locked(&self, mounts_guard: &MountsWriteToken) -> Option<PassiveNode> {
        let mut deferred_mounts = SmallVec::new();
        let mountpoint = self.mountpoint_defer_drop(&mut deferred_mounts);
        if !deferred_mounts.is_empty() {
            mounts_guard.defer_drop(deferred_mounts);
        }
        mountpoint
    }

    fn mountpoint_defer_drop(
        &self,
        deferred_mounts: &mut SmallVec<[MountHandle; 2]>,
    ) -> Option<PassiveNode> {
        let scope = RcuReadScope::new();
        match self.relations.mountpoint(&scope) {
            MountpointState::Attached { parent, entry } => {
                let parent = parent.upgrade()?;
                let Some(entry) = entry.upgrade() else {
                    deferred_mounts.push(parent);
                    return None;
                };
                Some(PassiveNode::new(parent, entry))
            }
            MountpointState::Root | MountpointState::Detached => None,
        }
    }

    /// Add a child mount *without propagating it to the peer group*. For internal use only.
    pub fn add_submount_internal(
        self: &MountHandle,
        guard: &MountsWriteToken,
        dir: &DirEntryHandle,
        mount: MountHandle,
    ) {
        if !dir.is_descendant_of(&self.root) {
            guard.defer_drop(mount);
            return;
        }
        self.add_submount_internal_unchecked(guard, dir, mount);
    }

    /// Caller must ensure `dir.is_descendant_of(&self.root)` holds.
    fn add_submount_internal_unchecked(
        self: &MountHandle,
        guard: &MountsWriteToken,
        dir: &DirEntryHandle,
        mount: MountHandle,
    ) {
        debug_assert!(dir.is_descendant_of(&self.root));
        let mount = guard.defer_drop(mount);

        let submount = mount.kernel().mounts.register_mount(dir, Arc::clone(&mount));

        // Accepts both newly constructed mounts (`MountpointState::Root`) and mounts transiently
        // disconnected from their previous parent during `move_mount` or `pivot_root`
        // (`MountpointState::Detached`).
        assert!(
            !matches!(
                mount.relations.mountpoint(&RcuReadScope::new()),
                MountpointState::Attached { .. }
            ),
            "add_submount can only take an unattached mount"
        );
        mount.relations.set_mountpoint(guard, Arc::downgrade(self), Arc::downgrade(dir));

        let old_mount = self.relations.insert_submount(
            guard,
            WeakKey::from(dir),
            Arc::downgrade(&mount),
            submount,
        );
        if let Some(old_mount) = old_mount {
            let old_mount = guard.defer_drop(old_mount);
            old_mount.mount().relations.set_mountpoint(
                guard,
                Arc::downgrade(&mount),
                Arc::downgrade(&mount.root),
            );
            let new_old_submount =
                mount.kernel().mounts.register_mount(&mount.root, old_mount.mount().clone());
            let replaced = mount.relations.insert_submount(
                guard,
                WeakKey::from(&mount.root),
                Arc::downgrade(old_mount.mount()),
                new_old_submount,
            );
            if let Some(replaced) = replaced {
                guard.defer_drop(replaced);
            }
        }
    }

    pub fn remove_submount_internal(
        self: &MountHandle,
        guard: &MountsWriteToken,
        mount_hash_key: &PtrKey<DirEntry>,
    ) -> Result<(), Errno> {
        let submount = self.relations.remove_submount(guard, mount_hash_key)?;
        guard.defer_drop(submount);
        Ok(())
    }

    /// Return this mount's current peer group.
    fn peer_group(&self) -> Option<Arc<PeerGroup>> {
        self.relations.peer_group.upgrade()
    }

    /// Handles unregistering from both peer group and upstream simultaneously.
    /// This resolves forwarding the upstream to the next mount in the peer group if necessary.
    fn unregister_from_peer_group_and_upstream(
        guard: &MountsWriteToken,
        peer_group: Option<Arc<PeerGroup>>,
        upstream: Option<Arc<PeerGroup>>,
        mount_ptr: PtrKey<Mount>,
    ) {
        let upstream_group = upstream.map(|group| {
            let group = guard.defer_drop(group);
            group.remove_downstream(guard, mount_ptr.clone());
            group
        });

        if let Some(group) = peer_group {
            let group = guard.defer_drop(group);
            group.remove(guard, mount_ptr);

            if let Some(upstream_group) = &upstream_group {
                let next_mount = {
                    let scope = RcuReadScope::new();
                    group.mounts.keys(&scope).find_map(|w| w.0.upgrade())
                };
                if let Some(next_mount) = next_mount {
                    let next_mount = guard.defer_drop(next_mount);
                    next_mount.set_upstream(guard, upstream_group);
                }
            }
        }
    }

    /// Remove this mount from its peer group.
    fn take_from_peer_group(&self, guard: &MountsWriteToken) -> Option<Arc<PeerGroup>> {
        let peer_group = self.relations.take_peer_group(guard);
        if peer_group.is_none() {
            return None;
        }
        let upstream = self.relations.take_upstream(guard);
        let return_group = peer_group.clone();
        Mount::unregister_from_peer_group_and_upstream(
            guard,
            peer_group,
            upstream,
            PtrKey::from(self),
        );
        return_group
    }

    fn upstream(&self) -> Option<Arc<PeerGroup>> {
        self.relations.upstream.upgrade()
    }

    /// Set this mount's peer group.
    fn set_peer_group(self: &Arc<Mount>, guard: &MountsWriteToken, group: Arc<PeerGroup>) {
        if let Some(prev) = self.take_from_peer_group(guard) {
            guard.defer_drop(prev);
        }
        group.add(guard, self);
        self.relations.peer_group.write(guard).update(Some(group));
    }

    fn set_upstream(self: &Arc<Mount>, guard: &MountsWriteToken, group: &Arc<PeerGroup>) {
        if let Some(prev) = self.relations.upstream.upgrade() {
            prev.remove_downstream(guard, PtrKey::from(self));
            guard.defer_drop(prev);
        }
        group.add_downstream(guard, self);
        self.relations.upstream.write(guard).update(Arc::downgrade(group));
    }

    /// Is the mount in a peer group? Corresponds to MS_SHARED.
    pub fn is_shared(&self) -> bool {
        self.relations.peer_group.is_some()
    }

    /// Put the mount in a peer group. Implements MS_SHARED.
    fn make_shared(self: &Arc<Mount>, guard: &MountsWriteToken) {
        if self.is_shared() {
            return;
        }
        let kernel = self.kernel();
        self.set_peer_group(guard, PeerGroup::new(kernel.get_next_peer_group_id()))
    }

    /// Take the mount out of its peer group, also remove upstream if any. Implements MS_PRIVATE.
    fn make_private(&self, guard: &MountsWriteToken) {
        let peer_group = self.relations.take_peer_group(guard);
        let upstream = self.relations.take_upstream(guard);
        Mount::unregister_from_peer_group_and_upstream(
            guard,
            peer_group,
            upstream,
            PtrKey::from(self),
        );
    }

    /// Take the mount out of its peer group and make it downstream instead. Implements
    /// MountFlags::DOWNSTREAM (MS_SLAVE).
    fn make_downstream(self: &Arc<Mount>, guard: &MountsWriteToken) {
        if let Some(peer_group) = self.take_from_peer_group(guard) {
            let peer_group = guard.defer_drop(peer_group);
            self.set_upstream(guard, &peer_group);
        }
    }
}

impl PeerGroup {
    fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            mounts: RcuRawHashMap::default(),
            downstream: RcuRawHashMap::default(),
        })
    }

    fn add(&self, _guard: &MountsWriteToken, mount: &Arc<Mount>) {
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe { self.mounts.insert(&starnix_rcu::RcuReadScope::new(), WeakKey::from(mount), ()) };
    }

    fn remove(&self, _guard: &MountsWriteToken, mount: PtrKey<Mount>) {
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe { self.mounts.remove(&mount) };
    }

    fn add_downstream(&self, _guard: &MountsWriteToken, mount: &Arc<Mount>) {
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe {
            self.downstream.insert(&starnix_rcu::RcuReadScope::new(), WeakKey::from(mount), ())
        };
    }

    fn remove_downstream(&self, _guard: &MountsWriteToken, mount: PtrKey<Mount>) {
        // SAFETY: The MountsWriteToken proves we have exclusive write access.
        unsafe { self.downstream.remove(&mount) };
    }

    fn copy_propagation_targets(&self) -> Vec<MountHandle> {
        let mut buf = vec![];
        self.collect_propagation_targets(&mut buf);
        buf
    }

    fn collect_propagation_targets(&self, buf: &mut Vec<MountHandle>) {
        let downstream_mounts: Vec<_> = {
            let scope = RcuReadScope::new();
            buf.extend(self.mounts.keys(&scope).filter_map(|m| m.0.upgrade()));
            self.downstream.keys(&scope).filter_map(|m| m.0.upgrade()).collect()
        };
        for mount in downstream_mounts {
            let peer_group = mount.peer_group();
            match peer_group {
                Some(group) => group.collect_propagation_targets(buf),
                None => buf.push(mount),
            }
        }
    }
}

impl Kernel {
    pub fn get_next_mount_id(&self) -> u64 {
        self.next_mount_id.next()
    }

    pub fn get_next_peer_group_id(&self) -> u64 {
        self.next_peer_group_id.next()
    }

    pub fn get_next_namespace_id(&self) -> u64 {
        self.next_namespace_id.next()
    }
}

impl CurrentTask {
    pub fn create_filesystem(
        &self,
        fs_type: &FsStr,
        options: FileSystemOptions,
    ) -> Result<FileSystemHandle, Errno> {
        // Please register new file systems via //src/starnix/modules/lib.rs, even if the file
        // system is implemented inside starnix_core.
        //
        // Most file systems should be implemented as modules. The VFS provides various traits that
        // let starnix_core integrate file systems without needing to depend on the file systems
        // directly.
        self.kernel()
            .expando
            .get::<FsRegistry>()
            .create(self, fs_type, options)
            .ok_or_else(|| errno!(ENODEV, fs_type))?
    }
}

fn snapshot_root_and_namespace(
    target: &TaskContainer,
) -> Result<(NamespaceNode, Arc<Namespace>), Errno> {
    let task_fs = target.get_task().and_then(|task| task.fs()).map_err(|_| errno!(EINVAL))?;
    Ok(task_fs.root_and_namespace())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ProcMountFieldKind {
    PathOrOptions,
    SourceOrType,
}

/// Writes `input` to `sink`, octal-escaping bytes that break `/proc/<pid>/mounts` and
/// `/proc/<pid>/mountinfo` parsing (`' '`, `'\t'`, `'\n'`, `'\\'`, and `'#'` for
/// [`ProcMountFieldKind::SourceOrType`]) without allocating or replacing non-UTF-8 bytes.
fn write_escaped_proc_mount_field(
    sink: &mut DynamicFileBuf,
    input: &[u8],
    kind: ProcMountFieldKind,
) {
    let escape_hash = kind == ProcMountFieldKind::SourceOrType;
    let needs_escape =
        |b: &u8| matches!(*b, b' ' | b'\t' | b'\n' | b'\\') || (escape_hash && *b == b'#');
    if !input.iter().any(needs_escape) {
        sink.write(input);
        return;
    }
    sink.write_iter(
        input
            .iter()
            .flat_map(|b| match *b {
                b' ' => &b"\\040"[..],
                b'\t' => &b"\\011"[..],
                b'\n' => &b"\\012"[..],
                b'\\' => &b"\\134"[..],
                b'#' if escape_hash => &b"\\043"[..],
                _ => std::slice::from_ref(b),
            })
            .copied(),
    );
}

struct ProcMountsFileSource {
    root: NamespaceNode,
    namespace: Arc<Namespace>,
}

impl DynamicFileSource for ProcMountsFileSource {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        // TODO(tbodt): We should figure out a way to have a real iterator instead of grabbing the
        // entire list in one go. Should we have a BTreeMap<u64, Weak<Mount>> in the Namespace?
        // Also has the benefit of correct (i.e. chronological) ordering. But then we have to do
        // extra work to maintain it.
        for_each_visible_mount(&self.root, &self.namespace, &mut |mount, _parent, path| {
            let source = mount.fs.source_for_display();
            let options = mount.fs.format_options(current_task.kernel())?;
            write_escaped_proc_mount_field(sink, source.as_ref(), ProcMountFieldKind::SourceOrType);
            sink.write(b" ");
            write_escaped_proc_mount_field(sink, path.as_ref(), ProcMountFieldKind::PathOrOptions);
            sink.write(b" ");
            write_escaped_proc_mount_field(sink, mount.fs.name(), ProcMountFieldKind::SourceOrType);
            // Report the union of the FileSystem and Mount flags, as well as any FileSystem-
            // or LSM-specific options.
            write!(sink, " {}", mount.flags())?;
            write_escaped_proc_mount_field(
                sink,
                options.as_ref(),
                ProcMountFieldKind::PathOrOptions,
            );
            writeln!(sink, " 0 0")?;
            Ok(())
        })
    }
}

pub struct ProcMountsFile {
    dynamic_file: DynamicFile<ProcMountsFileSource>,
}

impl ProcMountsFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| {
            let (root, namespace) = snapshot_root_and_namespace(&target)?;
            Ok(Self { dynamic_file: DynamicFile::new(ProcMountsFileSource { root, namespace }) })
        })
    }
}

impl FileOps for ProcMountsFile {
    fileops_impl_delegate_read_write_and_seek!(self, self.dynamic_file);
    fileops_impl_noop_sync!();

    fn supports_epoll(&self) -> bool {
        true
    }

    fn wait_async(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
        waiter: &Waiter,
        _events: FdEvents,
        _handler: EventHandler,
    ) -> Option<WaitCanceler> {
        // Polling this file gives notifications when any change to mounts occurs. This is not
        // implemented yet, but stubbed for Android init.
        Some(waiter.fake_wait())
    }

    fn query_events(
        &self,
        _file: &FileObject,
        _current_task: &CurrentTask,
    ) -> Result<FdEvents, Errno> {
        Ok(FdEvents::empty())
    }
}

pub struct ProcMountinfoFile {
    root: NamespaceNode,
    namespace: Arc<Namespace>,
}
impl ProcMountinfoFile {
    pub fn new_node(target: TaskContainer) -> impl FsNodeOps {
        SimpleFileNode::new(move |_| {
            let (root, namespace) = snapshot_root_and_namespace(&target)?;
            Ok(DynamicFile::new(Self { root, namespace }))
        })
    }
}
impl DynamicFileSource for ProcMountinfoFile {
    fn generate(&self, current_task: &CurrentTask, sink: &mut DynamicFileBuf) -> Result<(), Errno> {
        // Returns path to the `dir` from the root of the file system.
        fn path_from_fs_root(dir: &DirEntry) -> FsString {
            let mut path = PathBuilder::new();
            if dir.is_dead() {
                // Return `/foo/dir//deleted` if the dir was deleted.
                path.prepend_element("/deleted".into());
            }
            dir.prepend_fs_relative_path(&mut path);
            path.build_absolute()
        }

        // TODO(tbodt): We should figure out a way to have a real iterator instead of grabbing the
        // entire list in one go. Should we have a BTreeMap<u64, Weak<Mount>> in the Namespace?
        // Also has the benefit of correct (i.e. chronological) ordering. But then we have to do
        // extra work to maintain it.
        for_each_visible_mount(&self.root, &self.namespace, &mut |mount, parent, path| {
            let fs_root = path_from_fs_root(&mount.root);
            let source = mount.fs.source_for_display();
            let options = mount.fs.format_options(current_task.kernel())?;
            write!(sink, "{} {} {} ", mount.id, parent.id, mount.root.node.fs().dev_id)?;
            write_escaped_proc_mount_field(
                sink,
                fs_root.as_ref(),
                ProcMountFieldKind::PathOrOptions,
            );
            sink.write(b" ");
            write_escaped_proc_mount_field(sink, path.as_ref(), ProcMountFieldKind::PathOrOptions);
            write!(sink, " {}", mount.mount_flags())?;
            if let Some(peer_group) = mount.peer_group() {
                write!(sink, " shared:{}", peer_group.id)?;
            }
            if let Some(upstream) = mount.upstream() {
                write!(sink, " master:{}", upstream.id)?;
            }
            sink.write(b" - ");
            write_escaped_proc_mount_field(sink, mount.fs.name(), ProcMountFieldKind::SourceOrType);
            sink.write(b" ");
            write_escaped_proc_mount_field(sink, source.as_ref(), ProcMountFieldKind::SourceOrType);
            // Options (including LSM options) are associated with the FileSystem rather than
            // the Mount.
            write!(sink, " {}", mount.fs.flags())?;
            write_escaped_proc_mount_field(
                sink,
                options.as_ref(),
                ProcMountFieldKind::PathOrOptions,
            );
            sink.write(b"\n");
            Ok(())
        })
    }
}

fn visible_parent_and_path(
    root: &PassiveNode,
    ns: &Namespace,
    mount: &MountHandle,
) -> Option<(MountHandle, FsString)> {
    let mountpoint = if Arc::ptr_eq(mount, &ns.root_mount) {
        PassiveNode::new(Arc::clone(mount), Arc::clone(&mount.root))
    } else {
        // Skip mounts detached concurrently during iteration.
        mount.mountpoint_defer_drop(&mut SmallVec::new())?
    };
    // On Linux, `/proc/<pid>/mountinfo` and `/proc/<pid>/mounts` report the unlinked mountpoint
    // path without a `" (deleted)"` suffix (for example, for a single-file bind mount on a closed
    // `devpts` replica).
    let PathWithReachability::Reachable(path) =
        mountpoint.path_from_root_inner(Some(root), DeletedSuffix::Omit)
    else {
        return None;
    };
    Some((mountpoint.mount, path))
}

fn for_each_visible_mount(
    root: &NamespaceNode,
    ns: &Namespace,
    callback: &mut impl FnMut(&MountHandle, &MountHandle, FsString) -> Result<(), Errno>,
) -> Result<(), Errno> {
    let Some(root) = PassiveNode::from_node(root) else {
        return Ok(());
    };
    for_each_mount(&ns.root_mount, &mut |mount| {
        let Some((parent, path)) = visible_parent_and_path(&root, ns, mount) else {
            return Ok(());
        };
        callback(mount, &parent, path)
    })
}

fn for_each_mount<E>(
    mount: &MountHandle,
    callback: &mut impl FnMut(&MountHandle) -> Result<(), E>,
) -> Result<(), E> {
    let mut stack = vec![Arc::downgrade(mount)];
    let mut submounts = Vec::new();
    while let Some(current) = stack.pop() {
        let Some(current) = current.upgrade() else {
            continue;
        };
        callback(&current)?;
        if current.relations.submounts_len() == 0 {
            continue;
        }
        // Snapshot weak submounts under a short-lived `RcuReadScope` and push in reverse so the
        // LIFO stack pops siblings in iteration order and only upgrades the next mount to visit.
        {
            let scope = RcuReadScope::new();
            submounts.extend(current.relations.iter_submounts(&scope).map(|(_, s)| s.clone()));
        }
        stack.extend(submounts.drain(..).rev());
    }
    Ok(())
}

/// The `SymlinkMode` enum encodes how symlinks are followed during path traversal.
#[derive(Default, PartialEq, Eq, Copy, Clone, Debug)]
pub enum SymlinkMode {
    /// Follow a symlink at the end of a path resolution.
    #[default]
    Follow,

    /// Do not follow a symlink at the end of a path resolution.
    NoFollow,
}

/// The `DirectoryMode` enum encodes whether a lookup requires the target to be a directory.
#[derive(Default, PartialEq, Eq, Copy, Clone, Debug)]
pub enum DirectoryMode {
    /// The target of the path resolution can be any file type.
    #[default]
    AllowAny,

    /// The target of the path resolution must be a directory.
    MustBeDirectory,
}

/// The maximum number of symlink traversals that can be made during path resolution.
pub const MAX_SYMLINK_FOLLOWS: u8 = 40;

/// The context passed during namespace lookups.
///
/// Namespace lookups need to mutate a shared context in order to correctly
/// count the number of remaining symlink traversals.
pub struct LookupContext {
    /// The SymlinkMode for the lookup.
    ///
    /// As the lookup proceeds, the follow count is decremented each time the
    /// lookup traverses a symlink.
    pub symlink_mode: SymlinkMode,

    /// The number of symlinks remaining the follow.
    ///
    /// Each time path resolution calls readlink, this value is decremented.
    pub remaining_follows: u8,

    /// Whether the result of the lookup must be a directory.
    ///
    /// For example, if the path ends with a `/` or if userspace passes
    /// O_DIRECTORY. This flag can be set if the lookup encounters a
    /// symlink that ends with a `/`.
    pub directory_mode: DirectoryMode,

    /// Resolve flags passed to `openat2`. Empty if the lookup originated in any other syscall.
    pub resolve_flags: ResolveFlags,

    /// Base directory for the lookup. Set only when either `RESOLVE_BENEATH` or `RESOLVE_IN_ROOT`
    /// is passed to `openat2`.
    pub resolve_base: ResolveBase,
}

/// Used to specify base directory in `LookupContext` for lookups originating in the `openat2`
/// syscall with either `RESOLVE_BENEATH` or `RESOLVE_IN_ROOT` flag.
#[derive(Clone, Eq, PartialEq)]
pub enum ResolveBase {
    None,

    /// The lookup is not allowed to traverse any node that's not beneath the specified node.
    Beneath(NamespaceNode),

    /// The lookup should be handled as if the root specified node is the file-system root.
    InRoot(NamespaceNode),
}

impl LookupContext {
    pub fn new(symlink_mode: SymlinkMode) -> LookupContext {
        LookupContext {
            symlink_mode,
            remaining_follows: MAX_SYMLINK_FOLLOWS,
            directory_mode: DirectoryMode::default(),
            resolve_flags: ResolveFlags::empty(),
            resolve_base: ResolveBase::None,
        }
    }

    pub fn with(&self, symlink_mode: SymlinkMode, directory_mode: DirectoryMode) -> LookupContext {
        LookupContext {
            symlink_mode,
            directory_mode,
            resolve_base: self.resolve_base.clone(),
            ..*self
        }
    }

    pub fn update_for_path(&mut self, path: &FsStr) {
        if path.last() == Some(&b'/') {
            // The last path element must resolve to a directory. This is because a trailing slash
            // was found in the path.
            self.directory_mode = DirectoryMode::MustBeDirectory;
            // If the last path element is a symlink, we should follow it.
            // See https://pubs.opengroup.org/onlinepubs/9699919799/xrat/V4_xbd_chap03.html#tag_21_03_00_75
            self.symlink_mode = SymlinkMode::Follow;
        }
    }
}

impl Default for LookupContext {
    fn default() -> Self {
        LookupContext::new(SymlinkMode::Follow)
    }
}

/// Whether the path is reachable from the given root.
#[derive(Debug, PartialEq, Eq)]
pub enum PathWithReachability {
    /// The path is reachable from the given root.
    Reachable(FsString),

    /// The path is not reachable from the given root.
    Unreachable(FsString),
}

impl PathWithReachability {
    pub fn into_path(self) -> FsString {
        match self {
            PathWithReachability::Reachable(path) => path,
            PathWithReachability::Unreachable(path) => path,
        }
    }
}

/// Node in a mount namespace that pins its [`Mount`] against non-`MNT_DETACH` unmounts while held.
///
/// This tree is a composite of the mount tree and the FsNode tree.
///
/// These nodes are used when traversing paths in a namespace in order to
/// present the client the directory structure that includes the mounted
/// filesystems.
#[derive(Clone)]
pub struct NamespaceNode {
    /// Active reference to the mount where this namespace node is mounted.
    ///
    /// A given FsNode can be mounted in multiple places in a namespace. This
    /// field distinguishes between them and keeps the mount pinned while live.
    pub mount: ActiveMount,

    /// The FsNode that corresponds to this namespace entry.
    pub entry: DirEntryHandle,
}

/// Target returned by [`NamespaceNode::resolve_symlink`].
pub enum ResolvedSymlink {
    /// A path-based symlink resolved against its starting directory.
    Path(NamespaceNode, FsString),
    /// A procfs magic link resolved to its target [`NamespaceNode`] (after entering mounts).
    Node(NamespaceNode),
}

impl NamespaceNode {
    /// Creates an active [`NamespaceNode`] pinning `mount` at `entry`.
    ///
    /// # Panics
    ///
    /// Panics if `mount` has already been sealed by a non-`MNT_DETACH` unmount. Callers holding
    /// an unpinned [`MountHandle`] across concurrent unmounts must pin it while validating mount
    /// visibility rather than calling `new`.
    pub(super) fn new(mount: MountHandle, entry: DirEntryHandle) -> Self {
        let mount = ActiveMount::try_from_mount(mount)
            .expect("cannot create active NamespaceNode for unmounted mount");
        Self { mount, entry }
    }

    /// Create a namespace node that is not mounted in a namespace.
    pub fn new_anonymous(entry: DirEntryHandle) -> Self {
        Self { mount: ActiveMount::detached(), entry }
    }

    fn into_passive(self) -> Option<PassiveNode> {
        let mount = self.mount.into_passive()?;
        Some(PassiveNode::new(mount, self.entry))
    }

    /// Create a namespace node that is not mounted in a namespace and that refers to a node that
    /// is not rooted in a hierarchy and has no name.
    pub fn new_anonymous_unrooted(current_task: &CurrentTask, node: FsNodeHandle) -> Self {
        let dir_entry = DirEntry::new_unrooted(node);
        let _ = security::fs_node_init_with_dentry_no_xattr(current_task, &dir_entry);
        Self::new_anonymous(dir_entry)
    }

    /// Create a FileObject corresponding to this namespace node.
    ///
    /// This function is the primary way of instantiating FileObjects. Each
    /// FileObject records the NamespaceNode that created it in order to
    /// remember its path in the Namespace.
    pub fn open(
        &self,
        current_task: &CurrentTask,
        open_check: impl Into<OpenAccessCheck>,
    ) -> Result<FileHandle, Errno> {
        let open_check = open_check.into();
        let (ops, write_guard, mount_write_guard) =
            self.entry.node.open(current_task, self, open_check)?;
        FileObject::new_with_write_guard(
            current_task,
            ops,
            self.clone(),
            open_check.open_flags(),
            write_guard,
            mount_write_guard,
        )
    }

    /// Creates or opens a node in the file system, returning the existing node if there is one and
    /// its [`CreationStatus`] (carrying any [`MountWriteGuard`] acquired on creation so callers
    /// can keep the mount writable across subsequent open steps).
    ///
    /// Works for any type of node other than a symlink. The existence check and creation happen
    /// atomically with respect to other VFS operations on this directory.
    pub(crate) fn open_create_node(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
    ) -> Result<(NamespaceNode, CreationStatus), Errno> {
        let (entry, status) = self.entry.get_or_create_entry(
            current_task,
            &self.mount,
            name,
            |dir, mount, name| dir.create_node_with_umask(current_task, mount, name, mode, dev),
        )?;
        Ok((self.with_new_entry(entry), status))
    }

    /// Create a node in the file system.
    ///
    /// Works for any type of node other than a symlink.
    ///
    /// Does not return an existing node.
    pub fn create_node(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: FileMode,
        dev: DeviceId,
    ) -> Result<NamespaceNode, Errno> {
        let entry =
            self.entry.create_entry(current_task, &self.mount, name, |dir, mount, name| {
                dir.create_node_with_umask(current_task, mount, name, mode, dev)
            })?;
        Ok(self.with_new_entry(entry))
    }

    /// Create a symlink in the file system.
    ///
    /// To create another type of node, use `create_node`.
    pub fn create_symlink(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        target: &FsStr,
    ) -> Result<NamespaceNode, Errno> {
        let entry =
            self.entry.create_entry(current_task, &self.mount, name, |dir, mount, name| {
                dir.create_symlink(current_task, mount, name, target)
            })?;
        Ok(self.with_new_entry(entry))
    }

    /// Creates an anonymous file.
    ///
    /// The FileMode::IFMT of the FileMode is always FileMode::IFREG.
    ///
    /// Used by O_TMPFILE.
    pub fn create_tmpfile(
        &self,
        current_task: &CurrentTask,
        mode: FileMode,
        flags: OpenFlags,
    ) -> Result<NamespaceNode, Errno> {
        Ok(self.with_new_entry(self.entry.create_tmpfile(
            current_task,
            &self.mount,
            mode,
            flags,
        )?))
    }

    /// Creates a hard link named `name` in `self` pointing to `target`.
    ///
    /// Returns `EXDEV` if `target` is on a different mount than `self`.
    pub fn link(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        target: &NamespaceNode,
    ) -> Result<NamespaceNode, Errno> {
        let dir_entry =
            self.entry.create_entry(current_task, &self.mount, name, |dir, mount, name| {
                if target.mount.info != *mount {
                    return error!(EXDEV);
                }
                dir.link(current_task, mount, name, &target.entry.node)
            })?;
        Ok(self.with_new_entry(dir_entry))
    }

    /// Creates a socket node `name` bound to `socket`. The socket holds a strong reference to the
    /// node until `Socket::close()`, so callers must close it to avoid leaking both.
    pub fn bind_socket(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        socket: SocketHandle,
        socket_address: SocketAddress,
        mode: FileMode,
    ) -> Result<NamespaceNode, Errno> {
        let unix_socket = socket.downcast_socket::<UnixSocket>().ok_or_else(|| errno!(ENOTSUP))?;
        let dir_entry =
            self.entry.create_entry(current_task, &self.mount, name, |dir, mount, name| {
                let (node, reservation) = dir.create_node_for_bind(
                    current_task,
                    mount,
                    name,
                    mode,
                    &socket,
                    unix_socket,
                )?;
                reservation.bind_to_node(socket_address, &node)?;
                Ok(node)
            })?;
        Ok(self.with_new_entry(dir_entry))
    }

    pub fn unlink(
        &self,
        current_task: &CurrentTask,
        name: &FsStr,
        kind: UnlinkKind,
        directory_mode: DirectoryMode,
    ) -> Result<(), Errno> {
        if DirEntry::is_reserved_name(name) {
            match kind {
                UnlinkKind::Directory => {
                    if name == ".." {
                        error!(ENOTEMPTY)
                    } else if self.parent().is_none() {
                        // The client is attempting to remove the root.
                        error!(EBUSY)
                    } else {
                        error!(EINVAL)
                    }
                }
                UnlinkKind::NonDirectory => error!(ENOTDIR),
            }
        } else {
            self.entry.unlink(current_task, &self.mount, name, kind, directory_mode)
        }
    }

    /// Reads a symbolic link and resolves its target base directory or magic-link node according
    /// to `context`'s [`ResolveFlags`], [`ResolveBase`], and remaining symlink budget.
    ///
    /// Callers must handle `SymlinkMode::NoFollow` beforehand (since `resolve_symlink` ignores
    /// `context.symlink_mode`) and check whether a returned [`ResolvedSymlink::Node`] target is
    /// itself a symlink.
    pub fn resolve_symlink(
        &self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
    ) -> Result<ResolvedSymlink, Errno> {
        if context.remaining_follows == 0
            || context.resolve_flags.contains(ResolveFlags::NO_SYMLINKS)
        {
            return error!(ELOOP);
        }
        context.remaining_follows -= 1;
        match self.readlink(current_task)? {
            SymlinkTarget::Path(link_target) => {
                if link_target.is_empty() {
                    return error!(ENOENT);
                }
                let link_directory = if link_target[0] == b'/' {
                    // If the path is absolute, we'll resolve the root directory.
                    match &context.resolve_base {
                        ResolveBase::None => current_task.fs().root(),
                        ResolveBase::Beneath(_) => return error!(EXDEV),
                        ResolveBase::InRoot(root) => root.clone(),
                    }
                } else {
                    // If the path is not absolute, it's a relative directory.
                    // Let's try to get the parent of the current node, or in the case that
                    // the node is the root we can just use that directly.
                    self.parent().unwrap_or_else(|| self.clone())
                };
                if context.resolve_flags.contains(ResolveFlags::NO_XDEV)
                    && link_directory.mount != self.mount
                {
                    return error!(EXDEV);
                }
                Ok(ResolvedSymlink::Path(link_directory, link_target))
            }
            SymlinkTarget::Node(target) => {
                if context.resolve_flags.contains(ResolveFlags::NO_MAGICLINKS) {
                    return error!(ELOOP);
                }
                if !matches!(context.resolve_base, ResolveBase::None) {
                    return error!(EXDEV);
                }
                let target = target.enter_mount();
                if context.resolve_flags.contains(ResolveFlags::NO_XDEV)
                    && target.mount != self.mount
                {
                    return error!(EXDEV);
                }
                Ok(ResolvedSymlink::Node(target))
            }
        }
    }

    // Resolve the current node.
    //
    // Depending on context, this will resolve symlink and mount point.
    fn resolve(
        self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
    ) -> Result<NamespaceNode, Errno> {
        let mut node = self;

        loop {
            if !node.entry.node.is_lnk() || context.symlink_mode == SymlinkMode::NoFollow {
                break;
            }
            confirm_fs_syscall_trace_if(|| node.entry.node.fs().is_storage_backed());
            node = match node.resolve_symlink(current_task, context)? {
                ResolvedSymlink::Path(link_directory, link_target) => {
                    current_task.lookup_path(context, link_directory, link_target.as_ref())?
                }
                ResolvedSymlink::Node(target) => target,
            };
        }
        Ok(node.enter_mount())
    }

    /// Traverse down a parent-to-child link in the namespace.
    pub fn lookup_child(
        &self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
        basename: &FsStr,
    ) -> Result<NamespaceNode, Errno> {
        self.lookup_children(current_task, context, &[basename])
    }

    /// Looks up an already-cached direct child named `basename` under `self` without enforcing
    /// directory search (`EXEC`) permission, consulting the underlying filesystem, or following
    /// symlinks, entering any mount stacked on that child.
    ///
    /// Returns `None` if `basename` is not currently present in `self`'s child cache (including
    /// reserved names `.` and `..`, when `self` is not a directory, or when `self` is no longer a
    /// descendant of its mount root).
    pub fn lookup_cached_child(&self, basename: &FsStr) -> Option<NamespaceNode> {
        if self.mount.as_ref().is_some_and(|mount| !self.entry.is_descendant_of(&mount.root)) {
            return None;
        }
        let entry = self.entry.lookup_cached_child(basename)?;
        Some(self.with_new_entry(entry).enter_mount())
    }

    /// Traverse down to `child`, a child of this node that was already looked up, e.g. with
    /// `DirEntry::component_lookup` or `open_create_node`.
    ///
    /// Follows a symlink and enters mounts as requested by `context`, and enforces
    /// `ResolveFlags::NO_XDEV` and `DirectoryMode::MustBeDirectory`.
    pub fn resolve_child(
        &self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
        child: NamespaceNode,
    ) -> Result<NamespaceNode, Errno> {
        let child = child.resolve(current_task, context)?;
        if context.resolve_flags.contains(ResolveFlags::NO_XDEV) && child.mount != self.mount {
            return error!(EXDEV);
        }
        if context.directory_mode == DirectoryMode::MustBeDirectory && !child.entry.node.is_dir() {
            return error!(ENOTDIR);
        }
        Ok(child)
    }

    /// Advances `self` to `child_entry`, following symlinks and entering mounts as required by
    /// `context`.
    ///
    /// Returns `Ok(true)` if `self` stayed on `(self.mount, child_entry)` (meaning any remaining
    /// pipelined child lookups under `child_entry` are still valid), or `Ok(false)` if resolution
    /// crossed a mountpoint or followed a symlink to a different entry.
    fn advance_to_child(
        &mut self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
        child_entry: DirEntryHandle,
    ) -> Result<bool, Errno> {
        if (!child_entry.node.is_lnk() || context.symlink_mode == SymlinkMode::NoFollow)
            && !child_entry.has_mounts()
        {
            if context.directory_mode == DirectoryMode::MustBeDirectory
                && !child_entry.node.is_dir()
            {
                return error!(ENOTDIR);
            }
            self.entry = child_entry;
            return Ok(true);
        }
        let expected_entry = Arc::clone(&child_entry);
        let child = self.with_new_entry(child_entry);
        let resolved = self.resolve_child(current_task, context, child)?;
        let stayed_on_child =
            resolved.mount == self.mount && Arc::ptr_eq(&resolved.entry, &expected_entry);
        *self = resolved;
        Ok(stayed_on_child)
    }

    /// Traverse down a parent-to-child link in the namespace.
    pub fn lookup_children(
        &self,
        current_task: &CurrentTask,
        context: &mut LookupContext,
        mut basenames: &[&FsStr],
    ) -> Result<NamespaceNode, Errno> {
        let mut current_namespace_node = scopeguard::guard(self.clone(), |node| {
            confirm_fs_syscall_trace_if(|| node.entry.node.fs().is_storage_backed());
        });

        while basenames.len() > 0 {
            if !current_namespace_node.entry.node.is_dir() {
                return error!(ENOTDIR);
            }

            let basename = basenames[0];
            if basename.is_empty() {
                basenames = &basenames[1..];
                continue;
            }
            if basename == "." {
                current_namespace_node
                    .check_access(current_task, AccessCheck::for_internal(Access::EXEC))?;
                basenames = &basenames[1..];
                continue;
            }
            if basename == ".." {
                current_namespace_node
                    .check_access(current_task, AccessCheck::for_internal(Access::EXEC))?;
                let root = match &context.resolve_base {
                    ResolveBase::None => current_task.fs().root(),
                    ResolveBase::Beneath(node) => {
                        // Do not allow traversal out of the 'node'.
                        if *current_namespace_node == *node {
                            return error!(EXDEV);
                        }
                        current_task.fs().root()
                    }
                    ResolveBase::InRoot(root) => root.clone(),
                };

                // Make sure this can't escape a chroot.
                if *current_namespace_node != root {
                    if let Some(parent_entry) = current_namespace_node.parent_within_mount() {
                        current_namespace_node.entry = parent_entry;
                    } else if let Some(parent) = current_namespace_node.parent() {
                        *current_namespace_node = parent;
                    }
                }
                if context.resolve_flags.contains(ResolveFlags::NO_XDEV)
                    && current_namespace_node.mount != self.mount
                {
                    return error!(EXDEV);
                }

                if context.directory_mode == DirectoryMode::MustBeDirectory
                    && !current_namespace_node.entry.node.is_dir()
                {
                    return error!(ENOTDIR);
                }
                basenames = &basenames[1..];
                continue;
            }
            if basenames.len() == 1
                || !current_namespace_node.entry.node.ops().has_lookup_pipelined()
            {
                let child_entry = current_namespace_node.entry.component_lookup(
                    current_task,
                    &current_namespace_node.mount,
                    basename,
                )?;
                current_namespace_node.advance_to_child(current_task, context, child_entry)?;
                basenames = &basenames[1..];
                continue;
            }

            let pipelined_basenames = if let Some(pos) =
                basenames.iter().position(|&name| name.is_empty() || name == "." || name == "..")
            {
                &basenames[..pos]
            } else {
                basenames
            };
            let precomputed_entries = current_namespace_node.entry.get_children_pipelined(
                current_task,
                &current_namespace_node.mount,
                pipelined_basenames,
            );
            for entry in precomputed_entries {
                basenames = &basenames[1..];
                if !current_namespace_node.advance_to_child(current_task, context, entry?)? {
                    break;
                }
            }
        }

        Ok(scopeguard::ScopeGuard::into_inner(current_namespace_node))
    }

    /// Traverse up a child-to-parent link in the namespace.
    ///
    /// This traversal matches the child-to-parent link in the underlying
    /// FsNode except at mountpoints, where the link switches from one
    /// filesystem to another.
    pub fn parent(&self) -> Option<NamespaceNode> {
        if let Ok(mount) = self.mount_if_root() {
            let mut mountpoint =
                self.traverse_mounts_and_pin(mount, PassiveNode::mountpoint_from)?;
            let parent = mountpoint.parent_within_mount()?;
            mountpoint.entry = parent;
            Some(mountpoint)
        } else {
            self.entry.parent().map(|parent| self.with_new_entry(parent))
        }
    }

    /// Returns the parent, but does not escape mounts i.e. returns None if this node
    /// is the root of a mount.
    pub fn parent_within_mount(&self) -> Option<DirEntryHandle> {
        if let Ok(_) = self.mount_if_root() {
            return None;
        }
        self.entry.parent()
    }

    /// Whether this namespace node is a descendant of the given node.
    ///
    /// Walks up the namespace node tree looking for ancestor. If ancestor is
    /// found, returns true. Otherwise, returns false.
    pub fn is_descendant_of(&self, ancestor: &NamespaceNode) -> bool {
        match (PassiveNode::from_node(self), PassiveNode::from_node(ancestor)) {
            (Some(this), Some(ancestor)) => this.is_descendant_of(&ancestor),
            (None, None) => self.entry.is_descendant_of(&ancestor.entry),
            _ => false,
        }
    }

    /// Traverses mount boundaries passively under `mounts_lock.read_seq` and pins only the final
    /// target mount before `read_seq` validates its sequence number.
    fn traverse_mounts_and_pin(
        &self,
        mount: &MountHandle,
        step: impl Fn(
            &MountHandle,
            &DirEntryHandle,
            &mut SmallVec<[MountHandle; 2]>,
        ) -> Option<PassiveNode>,
    ) -> Option<NamespaceNode> {
        PassiveNode::traverse_mounts(
            mount,
            &self.entry,
            step,
            |PassiveNode { mount, entry }| {
                // A concurrent non-`MNT_DETACH` unmount may have sealed this mount;
                // `try_add_active`'s `Acquire` failure guarantees `read_seq` sees a changed
                // sequence number and retries.
                match ActiveMount::try_from_mount(mount) {
                    Ok(mount) => Ok(NamespaceNode { mount, entry }),
                    Err(unmounted) => Err(PassiveNode::new(unmounted, entry)),
                }
            },
            NamespaceNode::into_passive,
        )
    }

    /// If this is a mount point, returns the root of the mount. Otherwise returns `self`.
    ///
    /// Traverses stacked mounts passively under `mounts_lock.read_seq` and pins only the final
    /// target mount before `read_seq` validates its sequence number.
    pub fn enter_mount(self) -> NamespaceNode {
        // `Mounts::try_reserve_mount()` and `Mounts::register_mount()` set `HAS_MOUNTS` before a
        // submount is published, and `Mounts` clears it only after the last mount (and any
        // in-flight mount reservation) on this `DirEntry` is removed (including via
        // `Mounts::unmount()`), so we can skip the slow path when it is clear.
        if !self.entry.has_mounts() {
            return self;
        }
        let Some(mount) = self.mount.as_ref() else {
            return self;
        };
        let entered = self.traverse_mounts_and_pin(mount, |mount, entry, _| {
            PassiveNode::enter_one_mount_from(mount, entry)
        });
        entered.unwrap_or(self)
    }

    /// If this node is the root of a mount, return it. Otherwise EINVAL.
    pub fn mount_if_root(&self) -> Result<&MountHandle, Errno> {
        if let Some(mount) = self.mount.as_ref() {
            if Arc::ptr_eq(&self.entry, &mount.root) {
                return Ok(mount);
            }
        }
        error!(EINVAL)
    }

    /// The path from the filesystem root to this node.
    pub fn path(&self, fs: &FsContext) -> FsString {
        let Some(node) = PassiveNode::from_node(self) else {
            return self.unmounted_path(None).into_path();
        };
        node.path_from_root(fs.passive_root().as_ref()).into_path()
    }

    /// The path from the root of the namespace to this node.
    pub fn path_escaping_chroot(&self) -> FsString {
        self.path_from_root(None).into_path()
    }

    /// Returns the path to this node, accounting for a custom root.
    /// A task may have a custom root set by `chroot`.
    pub fn path_from_root(&self, root: Option<&NamespaceNode>) -> PathWithReachability {
        let Some(node) = PassiveNode::from_node(self) else {
            return self.unmounted_path(root);
        };
        match root.map(PassiveNode::from_node) {
            Some(Some(root)) => node.path_from_root(Some(&root)),
            // A mounted node can never be under an unmounted custom root.
            Some(None) => PathWithReachability::Unreachable(node.path_from_root(None).into_path()),
            None => node.path_from_root(None),
        }
    }

    fn unmounted_path(&self, root: Option<&NamespaceNode>) -> PathWithReachability {
        let fs = self.entry.node.fs();
        let (custom_name, is_named) = {
            let scope = RcuReadScope::new();
            let local_name = self.entry.local_name(&scope);
            if !local_name.is_empty() {
                (fs.format_unmounted_name(local_name), true)
            } else {
                (None, false)
            }
        };

        if let Some(name) = custom_name {
            return PathWithReachability::Reachable(name);
        }

        // Entries belonging to a filesystem hierarchy (for example, backing `DirEntry`s opened
        // via `DirEntry::open_anonymous()` in OverlayFS, or internal filesystems traversed
        // without a `Mount`) still carry a `DirEntry` tree even though `self.mount` is `None`.
        // Format their filesystem-relative path rather than treating them as anonymous
        // pseudo-nodes.
        if is_named || fs.maybe_root().is_some_and(|fs_root| Arc::ptr_eq(&self.entry, fs_root)) {
            let mut absolute_path = self.entry.fs_relative_path();
            if self.entry.is_dead() {
                absolute_path.extend_from_slice(b" (deleted)");
            }
            // TODO(https://fxbug.dev/596925164): Check reachability against unmounted roots.
            return if root.is_some() {
                PathWithReachability::Unreachable(absolute_path)
            } else {
                PathWithReachability::Reachable(absolute_path)
            };
        }

        let path = if self.entry.node.is_sock() {
            format!("socket:[{}]", self.entry.node.ino)
        } else if self.entry.node.is_fifo() {
            format!("pipe:[{}]", self.entry.node.ino)
        } else {
            format!("file:[{}]", self.entry.node.ino)
        };
        PathWithReachability::Reachable(path.into())
    }

    pub fn mount(&self, what: WhatToMount, flags: MountpointFlags) -> Result<(), Errno> {
        // A target node may not have a mount point if it's an anonymous node. Modern Linux (6.15+)
        // returns ENOENT in this case, rather than the more intuitive EINVAL.
        let Some(passive_self) = PassiveNode::from_node(self) else {
            return error!(ENOENT);
        };

        let source_is_dir = match &what {
            WhatToMount::Fs(fs) => fs.root().node.is_dir(),
            WhatToMount::Bind(node) => node.entry.node.is_dir(),
        };

        let kernel = self.entry.node.fs().kernel.upgrade().expect("can't mount without a kernel");
        let mounts_guard = kernel.mounts_lock();
        let what = mounts_guard.defer_drop(what);
        let mut mountpoint = passive_self;
        while let Some(inner_root) =
            PassiveNode::enter_one_mount_from(&mountpoint.mount, &mountpoint.entry)
        {
            drop(mounts_guard.defer_drop(std::mem::replace(&mut mountpoint, inner_root)));
        }
        let mountpoint = mounts_guard.defer_drop(mountpoint);

        // Prevent a detached mount from being modified via any lingering file descriptors to it.
        if mountpoint.mount.is_detached(&mounts_guard) {
            return error!(EINVAL);
        }
        // Reserve `mountpoint.entry` before checking type compatibility (so `ENOENT` takes
        // precedence over `ENOTDIR`) and before calling `create_submount` (so a concurrent removal
        // or eviction observes `HAS_MOUNTS` and waits for `mounts_guard`).
        let _reservation = kernel.mounts.try_reserve_mount(&mounts_guard, &mountpoint.entry)?;
        // The source and target need to both be identical types. In other words, if attempting to
        // mount a source file onto a target directory (or vice versa), we should err.
        if source_is_dir != mountpoint.entry.node.is_dir() {
            return error!(ENOTDIR);
        }
        let writeable_mount = mounts_guard.retain(&mountpoint.mount);
        let writeable_entry = mounts_guard.retain(&mountpoint.entry);
        writeable_mount.create_submount(
            &mounts_guard,
            &writeable_entry,
            WhatSubmount::New(scopeguard::ScopeGuard::into_inner(what), flags),
        )
    }

    /// Unmounts the filesystem rooted at `self` without entering stacked overmounts, returning
    /// `EINVAL` if `self` is not a mount root.
    pub fn unmount(self, flags: UnmountFlags) -> Result<(), Errno> {
        let _ = self.mount_if_root()?;
        let kernel = self.entry.node.fs().kernel.upgrade().expect("can't mount without a kernel");
        let mounts_guard = kernel.mounts_lock();

        // Release `self`'s active client pin inside `mounts_guard` (while deferring `Arc` drops
        // until after the lock is released) so `self` does not keep its own target mount busy.
        let passive_self =
            mounts_guard.defer_drop(self.into_passive().expect("verified mount root above"));
        passive_self.mount.unmount(&mounts_guard, flags)
    }

    pub fn rename(
        current_task: &CurrentTask,
        old_parent: &NamespaceNode,
        old_name: &FsStr,
        new_parent: &NamespaceNode,
        new_name: &FsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        DirEntry::rename(
            current_task,
            &old_parent.entry,
            &old_parent.mount,
            old_name,
            &new_parent.entry,
            &new_parent.mount,
            new_name,
            flags,
        )
    }

    fn with_new_entry(&self, entry: DirEntryHandle) -> NamespaceNode {
        Self { mount: self.mount.clone(), entry }
    }

    pub fn apply_suid_and_sgid(
        &self,
        current_task: &CurrentTask,
        creds: &mut Credentials,
    ) -> Result<(), Errno> {
        // From <https://man7.org/linux/man-pages/man2/execve.2.html>:
        //
        //   The aforementioned transformations of the effective IDs are not
        //   performed ... if ... the underlying filesystem is mounted nosuid
        //   (the MS_NOSUID flag for mount(2)).
        if self.entry.node.has_no_privileges() || self.mount.flags().contains(MountFlags::NOSUID) {
            return Ok(());
        }
        self.entry.node.apply_suid_and_sgid(current_task, creds)
    }

    pub fn update_atime(&self) {
        // Do not update the atime of this node if it is mounted with the NOATIME or RDONLY flag.
        if !self.mount.flags().intersects(MountFlags::NOATIME | MountFlags::RDONLY) {
            self.entry.node.ops().update_atime(&self.entry.node);
        }
    }

    pub fn readlink(&self, current_task: &CurrentTask) -> Result<SymlinkTarget, Errno> {
        self.update_atime();
        self.entry.node.readlink(current_task)
    }

    /// Check whether the node can be accessed in the current context with the specified access
    /// flags (read, write, or exec). Accounts for capabilities and whether the current user is the
    /// owner or is in the file's group.
    pub fn check_access(
        &self,
        current_task: &CurrentTask,
        access_check: AccessCheck,
    ) -> Result<(), Errno> {
        self.entry.node.check_access(
            current_task,
            &self.mount,
            access_check.permission_flags(),
            access_check.reason(),
            self,
        )
    }

    /// Checks if O_NOATIME is allowed,
    pub fn check_o_noatime_allowed(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        self.entry.node.check_o_noatime_allowed(current_task)
    }

    pub fn truncate(&self, current_task: &CurrentTask, length: u64) -> Result<(), Errno> {
        self.entry.node.truncate_with_audit(
            current_task,
            &self.mount,
            length,
            (&self.entry).into(),
        )?;
        self.entry.notify_ignoring_excl_unlink(InotifyMask::MODIFY);
        Ok(())
    }

    /// Truncates the node to 0 bytes after `open(2)` and `security::file_open()` have succeeded.
    ///
    /// Unlike path-based [`Self::truncate`], skips node-level access and `setattr` checks because
    /// the open path already enforced write access and `check_setattr_access()` (unless
    /// [`OpenAccessCheck::skip`] was used) and `security::file_open()` already enforced
    /// `file { open }`. Acquires a [`FileWriteGuardMode::WriteFile`] reservation for the duration
    /// of the truncation so actively executing files fail with `ETXTBSY`.
    pub(crate) fn truncate_after_open(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        let _mount_write_guard = self.mount.try_add_writer()?;
        self.entry.node.truncate_after_open(current_task)?;
        self.entry.notify_ignoring_excl_unlink(InotifyMask::MODIFY);
        Ok(())
    }
}

impl fmt::Debug for NamespaceNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NamespaceNode")
            .field("path", &self.path_escaping_chroot())
            .field("mount", &self.mount)
            .field("entry", &self.entry)
            .finish()
    }
}

// Eq/Hash impls intended for the MOUNT_POINTS hash
impl PartialEq for NamespaceNode {
    fn eq(&self, other: &Self) -> bool {
        self.mount.as_ref().map(Arc::as_ptr).eq(&other.mount.as_ref().map(Arc::as_ptr))
            && Arc::ptr_eq(&self.entry, &other.entry)
    }
}
impl Eq for NamespaceNode {}
impl Hash for NamespaceNode {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.mount.as_ref().map(Arc::as_ptr).hash(state);
        Arc::as_ptr(&self.entry).hash(state);
    }
}

/// Mapping of a file into memory, holding a reference to the [`FileHandle`] and an optional
/// write guard on the underlying node (and any backing passthrough nodes).
#[derive(Debug)]
#[must_use]
pub struct FileMapping {
    file: FileHandle,
    mode: Option<FileWriteGuardMode>,
    backing_guarded_nodes: SmallVec<[FsNodeHandle; 1]>,
}

impl FileMapping {
    /// Creates a new [`FileMapping`], acquiring the specified write guard mode on the node (and
    /// any backing passthrough nodes) if any.
    pub fn new(file: FileHandle, mode: Option<FileWriteGuardMode>) -> Result<Arc<Self>, Errno> {
        let backing_files = if mode.is_some() { file.backing_files() } else { SmallVec::new() };
        Self::new_with_backing_files(file, &backing_files, mode)
    }

    /// Creates a new [`FileMapping`] using a pre-resolved slice of backing files so weak backing
    /// references stay alive between permission/seal validation and guard acquisition.
    pub(crate) fn new_with_backing_files(
        file: FileHandle,
        backing_files: &[FileHandle],
        mode: Option<FileWriteGuardMode>,
    ) -> Result<Arc<Self>, Errno> {
        let Some(mode) = mode else {
            return Ok(Arc::new(Self { file, mode: None, backing_guarded_nodes: SmallVec::new() }));
        };
        if mode == FileWriteGuardMode::WriteMapping
            && (!file.can_write() || backing_files.iter().any(|b| !b.can_write()))
        {
            return error!(EACCES);
        }
        file.name.entry.node.write_guard_state.lock().acquire(mode)?;
        let mut mapping = Self { file, mode: Some(mode), backing_guarded_nodes: SmallVec::new() };
        for backing in backing_files {
            let node = backing.node();
            if Arc::ptr_eq(node, mapping.file.node())
                || mapping.backing_guarded_nodes.iter().any(|n| Arc::ptr_eq(n, node))
            {
                continue;
            }
            node.write_guard_state.lock().acquire(mode)?;
            mapping.backing_guarded_nodes.push(node.clone());
        }
        Ok(Arc::new(mapping))
    }

    /// File backing this mapping.
    pub fn file(&self) -> &FileHandle {
        &self.file
    }

    /// Namespace node associated with the underlying file.
    pub fn name(&self) -> &NamespaceNode {
        &self.file.name
    }

    /// Filesystem node associated with the underlying file.
    pub fn node(&self) -> &FsNodeHandle {
        self.file.node()
    }
}

impl PartialEq for FileMapping {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.file, &other.file)
            && self.mode == other.mode
            && self.backing_guarded_nodes.len() == other.backing_guarded_nodes.len()
            && self
                .backing_guarded_nodes
                .iter()
                .zip(other.backing_guarded_nodes.iter())
                .all(|(a, b)| Arc::ptr_eq(a, b))
    }
}

impl Eq for FileMapping {}

impl Drop for FileMapping {
    fn drop(&mut self) {
        if let Some(mode) = self.mode {
            for node in self.backing_guarded_nodes.iter().rev() {
                node.write_guard_state.lock().release(mode);
            }
            self.file.name.entry.node.write_guard_state.lock().release(mode);
        }
    }
}

#[derive(Default)]
struct MountsState {
    mounts: HashMap<PtrKey<DirEntry>, HashMap<WeakKey<Mount>, usize>>,
    /// Mountpoints reserved by in-flight mount operations holding `Kernel::mounts_lock`.
    ///
    /// Stored as a multiset so operations reserving multiple targets (such as `pivot_root`) may
    /// reserve the same `DirEntry` more than once. `HAS_MOUNTS` remains set on a `DirEntry`
    /// whenever it appears in either `mounts` or `reserved`.
    reserved: SmallVec<[PtrKey<DirEntry>; 2]>,
}

/// Scoped reservation keeping `HAS_MOUNTS` set on a mountpoint while a mount operation holds
/// `Kernel::mounts_lock`.
#[must_use]
struct MountReservation<'a> {
    mounts: &'a Mounts,
    dir_entry: &'a DirEntry,
    _guard: &'a MountsWriteToken,
}

impl Drop for MountReservation<'_> {
    fn drop(&mut self) {
        let mut state = self.mounts.state.lock();
        let key = PtrKey::from(self.dir_entry);
        let index = state
            .reserved
            .iter()
            .position(|entry| *entry == key)
            .expect("reserved mountpoint missing from MountsState");
        state.reserved.swap_remove(index);
        if !state.mounts.contains_key(&key) && !state.reserved.contains(&key) {
            self.dir_entry.set_has_mounts(false);
        }
    }
}

/// Tracks all mounts, keyed by mount point.
///
/// Each mountpoint tracks the active [`Mount`]s mounted there with their registration count
/// (which can transiently be 2 when reparenting an overmounted submount whose old `Submount` drop
/// is deferred until `mounts_lock` is released).
pub struct Mounts {
    state: LockDepMutex<MountsState, MountsLock>,
}

impl Mounts {
    pub fn new() -> Self {
        Mounts { state: LockDepMutex::default() }
    }

    /// Reserves `dir_entry` as a mount target while holding `Kernel::mounts_lock`.
    ///
    /// Returns `Err(ENOENT)` if `dir_entry` is dead or evicted. While the returned reservation is
    /// held, `HAS_MOUNTS` stays set even if another thread concurrently unregisters the last
    /// previously attached mount on `dir_entry`, ensuring any concurrent removal or eviction sees
    /// `HAS_MOUNTS` and waits for `Kernel::mounts_lock` in [`Self::unmount`].
    fn try_reserve_mount<'a>(
        &'a self,
        guard: &'a MountsWriteToken,
        dir_entry: &'a DirEntry,
    ) -> Result<MountReservation<'a>, Errno> {
        let mut state = self.state.lock();
        dir_entry.try_set_has_mounts()?;
        state.reserved.push(PtrKey::from(dir_entry));
        Ok(MountReservation { mounts: self, dir_entry, _guard: guard })
    }

    /// Registers the mount in the global mounts map.
    fn register_mount(&self, dir_entry: &DirEntryHandle, mount: MountHandle) -> Submount {
        let mut state = self.state.lock();
        state
            .mounts
            .entry(PtrKey::from(dir_entry))
            .or_insert_with(|| {
                dir_entry.set_has_mounts(true);
                HashMap::new()
            })
            .entry(WeakKey::from(&mount))
            .and_modify(|count| *count += 1)
            .or_insert(1);
        Submount { dir: dir_entry.clone(), mount: Some(mount) }
    }

    /// Unregisters the mount. This is called by `Submount::drop`.
    fn unregister_mount(&self, dir_entry: &DirEntryHandle, mount: &MountHandle) {
        let mut state = self.state.lock();
        let key = PtrKey::from(dir_entry);
        let mount_key = PtrKey::from(mount);
        let remove_entry = if let Some(entry_mounts) = state.mounts.get_mut(&key) {
            // `Mounts::unmount` may have removed `key` (and another mount may have re-inserted it)
            // before this deferred `Submount::drop` ran.
            if let Some(count) = entry_mounts.get_mut(&mount_key) {
                *count -= 1;
                if *count == 0 {
                    entry_mounts.remove(&mount_key);
                }
            }
            entry_mounts.is_empty()
        } else {
            false
        };
        if remove_entry {
            state.mounts.remove(&key);
            if !state.reserved.contains(&key) {
                dir_entry.set_has_mounts(false);
            }
        }
    }

    /// Unmounts all mounts associated with `dir_entry`. This is called when `dir_entry` is
    /// unlinked (which would normally result in EBUSY, but not if it isn't mounted in the local
    /// namespace).
    pub fn unmount(&self, dir_entry: &DirEntry) {
        let Some(kernel) = dir_entry.node.fs().kernel.upgrade() else {
            return;
        };
        let mounts_guard = kernel.mounts_lock();
        let mounts = {
            let mut state = self.state.lock();
            debug_assert!(state.reserved.is_empty());
            let mounts = state.mounts.remove(&PtrKey::from(dir_entry));
            if mounts.is_some() {
                dir_entry.set_has_mounts(false);
            }
            mounts
        };
        if let Some(mounts) = mounts {
            let upgraded: Vec<_> = mounts.into_keys().filter_map(|m| m.0.upgrade()).collect();
            let mounts = mounts_guard.defer_drop(upgraded);
            let dir_ptr = dir_entry as *const DirEntry;
            for mount in &*mounts {
                // Skip mounts whose deferred `Submount::drop` has not yet run after being moved or
                // detached from `dir_entry`.
                let still_attached = {
                    let scope = RcuReadScope::new();
                    matches!(
                        mount.relations.mountpoint(&scope),
                        MountpointState::Attached { entry, .. }
                            if std::ptr::eq(entry.as_ptr(), dir_ptr)
                    )
                };
                if still_attached {
                    // Ignore errors.
                    let _ = mount.unmount(&mounts_guard, UnmountFlags::DETACH);
                }
            }
        }
    }

    /// Drain mounts. For each drained mount, force a FileSystem unmount.
    // TODO(https://fxbug.dev/295073633): Graceful shutdown should try to first unmount the mounts
    // and only force a FileSystem unmount on failure.
    pub fn clear(&self) {
        let drained = std::mem::take(&mut self.state.lock().mounts);
        for (_dir_entry, mounts) in drained {
            for mount in mounts.into_keys() {
                if let Some(mount) = mount.0.upgrade() {
                    mount.fs.force_unmount_ops();
                }
            }
        }
    }

    /// Returns the set of unique mounted filesystems, including any underlying filesystems
    /// wrapped by stacked filesystems such as OverlayFs.
    fn unique_filesystems(&self) -> HashSet<ArcKey<FileSystem>> {
        let mut filesystems = HashSet::new();
        let mut queue = Vec::new();
        let mounts: Vec<Weak<Mount>> =
            self.state.lock().mounts.values().flat_map(|m| m.keys().map(|w| w.0.clone())).collect();
        for m in mounts {
            if let Some(mount) = m.upgrade() {
                if filesystems.insert(ArcKey(mount.fs.clone())) {
                    queue.push(mount.fs.clone());
                }
            }
        }
        while let Some(fs) = queue.pop() {
            for sub_fs in fs.sub_filesystems() {
                if filesystems.insert(ArcKey(sub_fs.clone())) {
                    queue.push(sub_fs);
                }
            }
        }
        filesystems
    }

    pub fn sync_all(&self, current_task: &CurrentTask) -> Result<(), Errno> {
        for fs in self.unique_filesystems() {
            if let Err(e) = fs.sync(current_task) {
                log_warn!("sync failed for filesystem {:?}: {:?}", fs.name(), e);
            }
        }
        Ok(())
    }

    /// Drops cached directory entries, backend caches across all mounted filesystems, and
    /// unreferenced blobs in the system-wide blob pager cache.
    ///
    /// Callers must not hold VFS locks (such as `FileObjectOffset`, `FsNodeAppend`, directory,
    /// cache, or mount locks), as purging dcaches and triggering delayed releases can execute
    /// cleanups that acquire filesystem and subsystem locks.
    pub fn drop_caches(&self, current_task: &CurrentTask) {
        self.drop_caches_with(current_task, drop_blob_pager_caches);
    }

    fn drop_caches_with(&self, current_task: &CurrentTask, clear_blob_pager_caches: impl FnOnce()) {
        let filesystems = self.unique_filesystems();
        // First purge all directory entry caches so that stacked filesystems (like OverlayFs)
        // drop references to underlying DirEntries/FsNodes before backend caches are cleared.
        for fs in &filesystems {
            fs.purge_dcache();
            // Drain delayed releases per filesystem so evicted FsNodes drop before backend
            // caches are cleared without accumulating a large queue across all filesystems.
            current_task.trigger_delayed_releaser();
        }
        // Clear blob pager caches after Starnix has dropped its own dcache/delayed-release VMO
        // references, and before dropping backend filesystem caches so that closing blob mapping
        // sessions releases their `OpenedNode<FxBlob>` handles before Fxfs clears its caches.
        clear_blob_pager_caches();
        for fs in &filesystems {
            fs.drop_backend_caches();
        }
    }
}

fn drop_blob_pager_caches() {
    drop_blob_pager_caches_with(|| {
        connect_to_protocol_sync::<fstorage_cache::CacheControlMarker>()
    });
}

fn drop_blob_pager_caches_with(
    connect: impl FnOnce() -> Result<fstorage_cache::CacheControlSynchronousProxy, anyhow::Error>,
) {
    let proxy = match connect() {
        Ok(proxy) => proxy,
        Err(e) => {
            log_debug!(e:%; "failed to connect to fuchsia.storage.cache.CacheControl");
            return;
        }
    };
    match proxy.clear_caches(zx::MonotonicInstant::INFINITE) {
        Ok(Ok(())) => {}
        Ok(Err(raw)) => {
            let status = zx::Status::err_from_raw(raw);
            log_warn!(status:?; "fuchsia.storage.cache.CacheControl.ClearCaches returned error");
        }
        Err(e) if e.is_closed() => {
            log_debug!(e:%; "fuchsia.storage.cache.CacheControl unavailable");
        }
        Err(e) => {
            log_warn!(e:%; "fuchsia.storage.cache.CacheControl.ClearCaches failed");
        }
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        let mut unregistrations = Vec::new();
        let peer_group = std::mem::take(self.relations.peer_group.get_mut()).upgrade();
        let upstream = std::mem::take(self.relations.upstream.get_mut()).upgrade();
        if peer_group.is_some() || upstream.is_some() {
            unregistrations.push((peer_group, upstream, PtrKey::from(self as &Mount)));
        }

        // Drain nested submounts iteratively so dropping a deep mount chain cannot overflow the
        // stack. Record each child's heap `PtrKey<Mount>` before `Arc::try_unwrap` moves it onto
        // the stack, and clear its group links so its stack drop is a no-op.
        let mut pending: Vec<Submount> =
            self.relations.submounts.get_mut().drain().map(|(_, sub)| sub).collect();
        while let Some(sub) = pending.pop() {
            let mount = sub.take_mount();
            let child_ptr = PtrKey::from(&mount);
            if let Ok(mut child) = Arc::try_unwrap(mount) {
                let peer_group = std::mem::take(child.relations.peer_group.get_mut()).upgrade();
                let upstream = std::mem::take(child.relations.upstream.get_mut()).upgrade();
                if peer_group.is_some() || upstream.is_some() {
                    unregistrations.push((peer_group, upstream, child_ptr));
                }
                pending.extend(child.relations.submounts.get_mut().drain().map(|(_, grand)| grand));
            }
        }

        if !unregistrations.is_empty() {
            let kernel = self.kernel();
            register_delayed_call(move |_current_task| {
                let guard = kernel.mounts_lock();
                for (peer_group, upstream, mount_ptr) in unregistrations {
                    Mount::unregister_from_peer_group_and_upstream(
                        &guard, peer_group, upstream, mount_ptr,
                    );
                }
            });
        }
    }
}

impl fmt::Debug for Mount {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Snapshot the mountpoint and submount handles under a short-lived `RcuReadScope` so
        // formatting `self.root` / child mounts and dropping upgraded `MountHandle`s run outside
        // any RCU read lock.
        let (mountpoint, submounts) = {
            let scope = RcuReadScope::new();
            let mountpoint = self.relations.mountpoint(&scope).clone();
            let submounts: Vec<_> =
                self.relations.iter_submounts(&scope).filter_map(|(_, m)| m.upgrade()).collect();
            (mountpoint, submounts)
        };
        f.debug_struct("Mount")
            .field("id", &(self as *const Mount))
            .field("root", &self.root)
            .field("mountpoint", &mountpoint)
            .field("submounts", &submounts)
            .finish()
    }
}

/// A RAII object that unregisters a mount when dropped.
#[derive(Debug)]
struct Submount {
    dir: DirEntryHandle,
    mount: Option<MountHandle>,
}

impl Submount {
    fn mount(&self) -> &MountHandle {
        self.mount.as_ref().expect("submount mount present")
    }

    fn take_mount(mut self) -> MountHandle {
        let mount = self.mount.take().expect("submount mount present");
        mount.kernel().mounts.unregister_mount(&self.dir, &mount);
        mount
    }
}

impl Drop for Submount {
    fn drop(&mut self) {
        if let Some(mount) = &self.mount {
            mount.kernel().mounts.unregister_mount(&self.dir, mount);
        }
    }
}

#[cfg(test)]
mod test {
    use super::{
        DynamicFileBuf, DynamicFileSource, ProcMountinfoFile, ProcMountsFileSource, WhatSubmount,
        for_each_visible_mount, fstorage_cache,
    };
    use crate::fs::tmpfs::TmpFs;
    use crate::mm::PAGE_SIZE;
    use crate::task::CurrentTask;
    use crate::task::dynamic_thread_spawner::SpawnRequestBuilder;
    use crate::testing::{
        create_fs_node_for_testing, create_namespace_node_for_testing, create_testfs,
        spawn_kernel_and_run,
    };
    use crate::vfs::eventfd::{EventFdType, new_eventfd};
    use crate::vfs::memory_regular::MemoryRegularFile;
    use crate::vfs::namespace::DeviceId;
    use crate::vfs::pipe::new_pipe;
    use crate::vfs::pseudo::simple_file::SimpleFileNode;
    use crate::vfs::socket::{
        Socket, SocketAddress, SocketDomain, SocketFile, SocketPeer, SocketProtocol, SocketType,
        UnixSocket,
    };
    use crate::vfs::{
        CacheConfig, CacheMode, CallbackSymlinkNode, CloseFreeSafe, DirEntry, DirectoryMode,
        FileHandle, FileMapping, FileObject, FileOps, FileSystem, FileSystemOps, FileSystemOptions,
        FileWriteGuardMode, FsContext, FsLockDepType, FsNode, FsNodeHandle, FsNodeInfo, FsNodeOps,
        FsStr, FsString, LookupContext, MemoryDirectoryFile, MountInfo, Namespace, NamespaceNode,
        PathWithReachability, RenameFlags, SymlinkMode, SymlinkTarget, UnlinkKind, WeakFileHandle,
        WhatToMount, fileops_impl_noop_sync, fs_node_impl_dir_readonly, fs_node_impl_not_dir,
        new_memfd,
    };
    use futures::TryStreamExt as _;
    use starnix_sync::Mutex;
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::arc_key::PtrKey;
    use starnix_uapi::auth::{Credentials, FsCred};
    use starnix_uapi::errors::Errno;
    use starnix_uapi::mount_flags::{FileSystemFlags, MountFlags, MountpointFlags};
    use starnix_uapi::open_flags::OpenFlags;
    use starnix_uapi::seal_flags::SealFlags;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use starnix_uapi::{errno, error, mode, statfs};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Barrier, Weak};

    fn lookup(current_task: &CurrentTask, parent: &NamespaceNode, path: &str) -> NamespaceNode {
        let components: Vec<&FsStr> = path.split('/').map(Into::into).collect();
        parent
            .lookup_children(current_task, &mut LookupContext::default(), &components)
            .unwrap_or_else(|e| panic!("lookup {path}: {e:?}"))
    }

    fn mount_at(
        current_task: &CurrentTask,
        parent: &NamespaceNode,
        path: &str,
        what: WhatToMount,
    ) -> NamespaceNode {
        lookup(current_task, parent, path)
            .mount(what, MountpointFlags::empty())
            .unwrap_or_else(|e| panic!("mount {path}: {e:?}"));
        lookup(current_task, parent, path)
    }

    fn mount_tmpfs(
        current_task: &CurrentTask,
        parent: &NamespaceNode,
        path: &str,
    ) -> NamespaceNode {
        mount_at(current_task, parent, path, WhatToMount::Fs(TmpFs::new_fs(current_task.kernel())))
    }

    #[::fuchsia::test]
    async fn test_namespace() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let root_node = Arc::clone(root_fs.root());
            let _dev_node =
                root_node.create_dir(&current_task, "dev".into()).expect("failed to mkdir dev");
            let dev_fs = TmpFs::new_fs(&kernel);
            let dev_root_node = Arc::clone(dev_fs.root());
            let _dev_pts_node =
                dev_root_node.create_dir(&current_task, "pts".into()).expect("failed to mkdir pts");

            let ns = Namespace::new(root_fs);
            let mut context = LookupContext::default();
            let dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev");
            dev.mount(WhatToMount::Fs(dev_fs), MountpointFlags::empty())
                .expect("failed to mount dev root node");

            let mut context = LookupContext::default();
            let dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev");
            let mut context = LookupContext::default();
            let pts = dev
                .lookup_child(&current_task, &mut context, "pts".into())
                .expect("failed to lookup pts");
            let pts_parent =
                pts.parent().ok_or_else(|| errno!(ENOENT)).expect("failed to get parent of pts");
            assert!(Arc::ptr_eq(&pts_parent.entry, &dev.entry));

            let dev_parent =
                dev.parent().ok_or_else(|| errno!(ENOENT)).expect("failed to get parent of dev");
            assert!(Arc::ptr_eq(&dev_parent.entry, &ns.root().entry));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mount_does_not_upgrade() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let root_node = Arc::clone(root_fs.root());
            let _dev_node =
                root_node.create_dir(&current_task, "dev".into()).expect("failed to mkdir dev");
            let dev_fs = TmpFs::new_fs(&kernel);
            let dev_root_node = Arc::clone(dev_fs.root());
            let _dev_pts_node =
                dev_root_node.create_dir(&current_task, "pts".into()).expect("failed to mkdir pts");

            let ns = Namespace::new(root_fs);
            let mut context = LookupContext::default();
            let dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev");
            dev.mount(WhatToMount::Fs(dev_fs), MountpointFlags::empty())
                .expect("failed to mount dev root node");
            let mut context = LookupContext::default();
            let new_dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev again");
            assert!(!Arc::ptr_eq(&dev.entry, &new_dev.entry));
            assert_ne!(&dev, &new_dev);

            let mut context = LookupContext::default();
            let _new_pts = new_dev
                .lookup_child(&current_task, &mut context, "pts".into())
                .expect("failed to lookup pts");
            let mut context = LookupContext::default();
            assert!(dev.lookup_child(&current_task, &mut context, "pts".into()).is_err());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_path() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let root_node = Arc::clone(root_fs.root());
            let _dev_node =
                root_node.create_dir(&current_task, "dev".into()).expect("failed to mkdir dev");
            let dev_fs = TmpFs::new_fs(&kernel);
            let dev_root_node = Arc::clone(dev_fs.root());
            let _dev_pts_node =
                dev_root_node.create_dir(&current_task, "pts".into()).expect("failed to mkdir pts");

            let ns = Namespace::new(root_fs);
            let mut context = LookupContext::default();
            let dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev");
            dev.mount(WhatToMount::Fs(dev_fs), MountpointFlags::empty())
                .expect("failed to mount dev root node");

            let mut context = LookupContext::default();
            let dev = ns
                .root()
                .lookup_child(&current_task, &mut context, "dev".into())
                .expect("failed to lookup dev");
            let mut context = LookupContext::default();
            let pts = dev
                .lookup_child(&current_task, &mut context, "pts".into())
                .expect("failed to lookup pts");

            assert_eq!("/", ns.root().path_escaping_chroot());
            assert_eq!("/dev", dev.path_escaping_chroot());
            assert_eq!("/dev/pts", pts.path_escaping_chroot());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_path_from_root() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let root_entry = Arc::clone(root_fs.root());
            for name in ["dev", "outside", "bind_inner"] {
                root_entry.create_dir(&current_task, name.into()).expect("mkdir");
            }
            let sub = root_entry.create_dir(&current_task, "sub".into()).expect("mkdir sub");
            let inner = sub.create_dir(&current_task, "inner".into()).expect("mkdir inner");
            inner.create_dir(&current_task, "leaf".into()).expect("mkdir leaf");

            let ns = Namespace::new(root_fs);
            let dev = mount_tmpfs(&current_task, &ns.root(), "dev");
            dev.entry.create_dir(&current_task, "pts".into()).expect("mkdir pts");
            let pts = lookup(&current_task, &dev, "pts");
            let outside = lookup(&current_task, &ns.root(), "outside");

            // Custom root across a mount boundary and at a mountpoint: reachable vs. unreachable.
            assert_eq!(
                pts.path_from_root(Some(&ns.root())),
                PathWithReachability::Reachable("/dev/pts".into())
            );
            assert_eq!(dev.path_from_root(Some(&dev)), PathWithReachability::Reachable("/".into()));
            assert_eq!(
                pts.path_from_root(Some(&dev)),
                PathWithReachability::Reachable("/pts".into())
            );
            assert_eq!(
                outside.path_from_root(Some(&dev)),
                PathWithReachability::Unreachable("/outside".into())
            );
            assert_eq!(
                pts.path_from_root(Some(&outside)),
                PathWithReachability::Unreachable("/dev/pts".into())
            );

            // Subdirectory bind mount whose `mount.root` has a parent: walking past `mount.root`
            // must escape the bind mount rather than ascending into `/sub`.
            let src_inner = lookup(&current_task, &ns.root(), "sub/inner");
            let bind_inner =
                mount_at(&current_task, &ns.root(), "bind_inner", WhatToMount::Bind(src_inner));
            let bind_leaf = lookup(&current_task, &bind_inner, "leaf");
            assert_eq!("/bind_inner/leaf", bind_leaf.path_escaping_chroot());
            assert_eq!(
                bind_leaf.path_from_root(Some(&bind_inner)),
                PathWithReachability::Reachable("/leaf".into())
            );

            // Detaching the subdirectory bind mount stops `path_from_root` at `mount.root`
            // instead of ascending into `/sub/inner`.
            bind_inner.clone().unmount(UnmountFlags::DETACH).expect("detach bind_inner");
            assert_eq!("/leaf", bind_leaf.path_escaping_chroot());
            assert_eq!(
                bind_leaf.path_from_root(Some(&ns.root())),
                PathWithReachability::Unreachable("/leaf".into())
            );
            assert_eq!(
                bind_inner.path_from_root(Some(&ns.root())),
                PathWithReachability::Unreachable("/".into())
            );
            assert_eq!(
                bind_leaf.path_from_root(Some(&bind_inner)),
                PathWithReachability::Reachable("/leaf".into())
            );

            // Deleted entry appends " (deleted)" for both reachable and unreachable paths.
            let doomed = pts
                .create_node(&current_task, "doomed".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create doomed");
            pts.unlink(
                &current_task,
                "doomed".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink doomed");
            assert_eq!(
                doomed.path_from_root(Some(&dev)),
                PathWithReachability::Reachable("/pts/doomed (deleted)".into())
            );
            assert_eq!(
                doomed.path_from_root(Some(&outside)),
                PathWithReachability::Unreachable("/dev/pts/doomed (deleted)".into())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmounted_path() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let fs = TmpFs::new_fs(&kernel);
            let overlay =
                fs.root().create_dir(&current_task, "overlay".into()).expect("mkdir overlay");
            let vendor = overlay.create_dir(&current_task, "vendor".into()).expect("mkdir vendor");
            let work_base = vendor.create_dir(&current_task, "work".into()).expect("mkdir work");
            let work = work_base.create_dir(&current_task, "work".into()).expect("mkdir work/work");

            // Backing `DirEntry`s opened via `open_anonymous()` drop their `Mount`, but still
            // belong to a filesystem tree and must report their filesystem-relative path rather
            // than `anon_inode:<basename>`.
            let work_file = work
                .open_anonymous(&current_task, OpenFlags::DIRECTORY)
                .expect("open_anonymous work");
            assert_eq!(
                PathWithReachability::Reachable("/overlay/vendor/work/work".into()),
                work_file.name.path_from_root(None)
            );
            assert_eq!(
                PathWithReachability::Unreachable("/overlay/vendor/work/work".into()),
                work_file.name.path_from_root(Some(&ns.root()))
            );

            // Unlinking the backing directory marks it dead while keeping its path.
            work_base
                .unlink(
                    &current_task,
                    &MountInfo::detached(),
                    "work".into(),
                    UnlinkKind::Directory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink work");
            assert_eq!(
                PathWithReachability::Reachable("/overlay/vendor/work/work (deleted)".into()),
                work_file.name.path_from_root(None)
            );
            assert_eq!(
                PathWithReachability::Unreachable("/overlay/vendor/work/work (deleted)".into()),
                work_file.name.path_from_root(Some(&ns.root()))
            );

            // An unmounted filesystem root formats as `/`.
            let root_file = fs
                .root()
                .open_anonymous(&current_task, OpenFlags::DIRECTORY)
                .expect("open_anonymous root");
            assert_eq!(
                PathWithReachability::Reachable("/".into()),
                root_file.name.path_from_root(None)
            );
            assert_eq!(
                PathWithReachability::Unreachable("/".into()),
                root_file.name.path_from_root(Some(&ns.root()))
            );

            // A parentless named entry on a non-`anon_inodefs` filesystem (such as
            // `selinuxfs/null`) formats as `/<name>`, not `anon_inode:<name>`.
            let detached_named = NamespaceNode::new_anonymous(DirEntry::new(
                fs.root().node.clone(),
                None,
                "null".into(),
            ));
            assert_eq!(
                PathWithReachability::Reachable("/null".into()),
                detached_named.path_from_root(None)
            );

            // Real `anon_inodefs` descriptors keep the `anon_inode:<name>` format.
            let eventfd = new_eventfd(
                &current_task,
                /* value = */ 0,
                EventFdType::Counter,
                /* blocking = */ false,
            );
            assert_eq!(
                PathWithReachability::Reachable("anon_inode:[eventfd]".into()),
                eventfd.name.path_from_root(None)
            );

            // Unnamed unrooted pseudo-nodes keep their `<kind>:[<ino>]` format.
            let (pipe_read, _pipe_write) = new_pipe(&current_task).expect("new_pipe");
            let expected_pipe = format!("pipe:[{}]", pipe_read.node().ino);
            assert_eq!(
                PathWithReachability::Reachable(expected_pipe.into()),
                pipe_read.name.path_from_root(None)
            );

            let sock_file = SocketFile::new_socket(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("new_socket");
            let expected_sock = format!("socket:[{}]", sock_file.node().ino);
            assert_eq!(
                PathWithReachability::Reachable(expected_sock.into()),
                sock_file.name.path_from_root(None)
            );

            let reg_node = fs.create_node_and_allocate_node_id(
                SimpleFileNode::new(|_| Ok(MemoryDirectoryFile::new())),
                FsNodeInfo::new(mode!(IFREG, 0o600), FsCred::root()),
            );
            let expected_file = format!("file:[{}]", reg_node.ino);
            let reg_ns = NamespaceNode::new_anonymous_unrooted(&current_task, reg_node);
            assert_eq!(
                PathWithReachability::Reachable(expected_file.into()),
                reg_ns.path_from_root(None)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_shadowing() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(root_fs.clone());
            let _foo_node = root_fs.root().create_dir(&current_task, "foo".into()).unwrap();
            let mut context = LookupContext::default();
            let foo_dir =
                ns.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap();

            let foofs1 = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(foofs1.clone()), MountpointFlags::empty()).unwrap();
            let mut context = LookupContext::default();
            assert!(Arc::ptr_eq(
                &ns.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap().entry,
                foofs1.root()
            ));
            let foo_dir =
                ns.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap();

            let ns_clone = ns.clone_namespace(&kernel.mounts_lock());

            let foofs2 = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(foofs2.clone()), MountpointFlags::empty()).unwrap();
            let mut context = LookupContext::default();
            assert!(Arc::ptr_eq(
                &ns.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap().entry,
                foofs2.root()
            ));

            assert!(Arc::ptr_eq(
                &ns_clone
                    .root()
                    .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                    .unwrap()
                    .entry,
                foofs1.root()
            ));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unlink_mounted_directory() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns1 = Namespace::new(root_fs.clone());
            let ns2 = Namespace::new(root_fs.clone());
            let _foo_node = root_fs.root().create_dir(&current_task, "foo".into()).unwrap();
            let mut context = LookupContext::default();
            let foo_dir =
                ns1.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap();

            let foofs = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(foofs), MountpointFlags::empty()).unwrap();

            // Trying to unlink from ns1 should fail.
            assert_eq!(
                ns1.root()
                    .unlink(
                        &current_task,
                        "foo".into(),
                        UnlinkKind::Directory,
                        DirectoryMode::AllowAny
                    )
                    .unwrap_err(),
                errno!(EBUSY),
            );

            // But unlinking from ns2 should succeed.
            ns2.root()
                .unlink(&current_task, "foo".into(), UnlinkKind::Directory, DirectoryMode::AllowAny)
                .expect("unlink failed");

            // And it should no longer show up in ns1.
            assert_eq!(
                ns1.root()
                    .unlink(
                        &current_task,
                        "foo".into(),
                        UnlinkKind::Directory,
                        DirectoryMode::AllowAny
                    )
                    .unwrap_err(),
                errno!(ENOENT),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_rename_mounted_directory() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns1 = Namespace::new(root_fs.clone());
            let ns2 = Namespace::new(root_fs.clone());
            let _foo_node = root_fs.root().create_dir(&current_task, "foo".into()).unwrap();
            let _bar_node = root_fs.root().create_dir(&current_task, "bar".into()).unwrap();
            let _baz_node = root_fs.root().create_dir(&current_task, "baz".into()).unwrap();
            let mut context = LookupContext::default();
            let foo_dir =
                ns1.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap();

            let foofs = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(foofs), MountpointFlags::empty()).unwrap();

            // Trying to rename over foo from ns1 should fail.
            let root = ns1.root();
            assert_eq!(
                NamespaceNode::rename(
                    &current_task,
                    &root,
                    "bar".into(),
                    &root,
                    "foo".into(),
                    RenameFlags::empty()
                )
                .unwrap_err(),
                errno!(EBUSY),
            );
            // Likewise the other way.
            assert_eq!(
                NamespaceNode::rename(
                    &current_task,
                    &root,
                    "foo".into(),
                    &root,
                    "bar".into(),
                    RenameFlags::empty()
                )
                .unwrap_err(),
                errno!(EBUSY),
            );

            // But renaming from ns2 should succeed.
            let root = ns2.root();

            // First rename the directory with the mount.
            NamespaceNode::rename(
                &current_task,
                &root,
                "foo".into(),
                &root,
                "bar".into(),
                RenameFlags::empty(),
            )
            .expect("rename failed");

            // Renaming over a directory with a mount should also work.
            NamespaceNode::rename(
                &current_task,
                &root,
                "baz".into(),
                &root,
                "bar".into(),
                RenameFlags::empty(),
            )
            .expect("rename failed");

            // "foo" and "baz" should no longer show up in ns1.
            assert_eq!(
                ns1.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(
                ns1.root().lookup_child(&current_task, &mut context, "baz".into()).unwrap_err(),
                errno!(ENOENT)
            );
        })
        .await;
    }

    /// Symlinks which need to be traversed across types (nodes and paths), as well as across
    /// owning directories, can be tricky to get right.
    #[::fuchsia::test]
    async fn test_lookup_with_symlink_chain() {
        spawn_kernel_and_run(async |current_task| {
            // Set up the root filesystem
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let root_node = Arc::clone(root_fs.root());
            let _first_subdir_node = root_node
                .create_dir(&current_task, "first_subdir".into())
                .expect("failed to mkdir dev");
            let _second_subdir_node = root_node
                .create_dir(&current_task, "second_subdir".into())
                .expect("failed to mkdir dev");

            // Set up two subdirectories under the root filesystem
            let first_subdir_fs = TmpFs::new_fs(&kernel);
            let second_subdir_fs = TmpFs::new_fs(&kernel);

            let ns = Namespace::new(root_fs);
            let mut context = LookupContext::default();
            let first_subdir = ns
                .root()
                .lookup_child(&current_task, &mut context, "first_subdir".into())
                .expect("failed to lookup first_subdir");
            first_subdir
                .mount(WhatToMount::Fs(first_subdir_fs), MountpointFlags::empty())
                .expect("failed to mount first_subdir fs node");
            let second_subdir = ns
                .root()
                .lookup_child(&current_task, &mut context, "second_subdir".into())
                .expect("failed to lookup second_subdir");
            second_subdir
                .mount(WhatToMount::Fs(second_subdir_fs), MountpointFlags::empty())
                .expect("failed to mount second_subdir fs node");

            // Create the symlink structure. To trigger potential symlink traversal bugs, we're going
            // for the following directory structure:
            // / (root)
            //     + first_subdir/
            //         - real_file
            //         - path_symlink (-> real_file)
            //     + second_subdir/
            //         - node_symlink (-> path_symlink)
            let real_file_node = first_subdir
                .create_node(&current_task, "real_file".into(), mode!(IFREG, 0o777), DeviceId::NONE)
                .expect("failed to create real_file");
            first_subdir
                .create_symlink(&current_task, "path_symlink".into(), "real_file".into())
                .expect("failed to create path_symlink");

            let mut no_follow_lookup_context = LookupContext::new(SymlinkMode::NoFollow);
            let path_symlink_node = first_subdir
                .lookup_child(&current_task, &mut no_follow_lookup_context, "path_symlink".into())
                .expect("Failed to lookup path_symlink");

            // The second symlink needs to be of type SymlinkTarget::Node in order to trip the sensitive
            // code path. There's no easy method for creating this type of symlink target, so we'll need
            // to construct a node from scratch and insert it into the directory manually.
            let node_symlink_node = second_subdir.entry.node.fs().create_node_and_allocate_node_id(
                CallbackSymlinkNode::new(move || {
                    let node = path_symlink_node.clone();
                    Ok(SymlinkTarget::Node(node))
                }),
                FsNodeInfo::new(mode!(IFLNK, 0o777), current_task.current_fscred()),
            );
            second_subdir
                .entry
                .create_entry(
                    &current_task,
                    &MountInfo::detached(),
                    "node_symlink".into(),
                    move |_dir, _mount, _name| Ok(node_symlink_node),
                )
                .expect("failed to create node_symlink entry");

            // Finally, exercise the lookup under test.
            let mut follow_lookup_context = LookupContext::new(SymlinkMode::Follow);
            let node_symlink_resolution = second_subdir
                .lookup_child(&current_task, &mut follow_lookup_context, "node_symlink".into())
                .expect("lookup with symlink chain failed");

            // The lookup resolution should have correctly followed the symlinks to the real_file node.
            assert!(node_symlink_resolution.entry.node.ino == real_file_node.entry.node.ino);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mounts_registration_and_unmount_updates_has_mounts() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns1 = Namespace::new(root_fs.clone());
            let _foo_node = root_fs.root().create_dir(&current_task, "foo".into()).unwrap();
            let mut context = LookupContext::default();
            let foo_dir =
                ns1.root().lookup_child(&current_task, &mut context, "foo".into()).unwrap();
            let mountpoint_entry = Arc::clone(&foo_dir.entry);
            assert!(!mountpoint_entry.has_mounts());

            let foofs = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(foofs), MountpointFlags::empty()).unwrap();
            assert!(mountpoint_entry.has_mounts());

            // Cloning the namespace registers a second Submount on the same DirEntry.
            let ns1_clone = ns1.clone_namespace(&kernel.mounts_lock());
            assert!(mountpoint_entry.has_mounts());

            // Dropping the cloned namespace unregisters its Submount, leaving ns1's Submount active.
            drop(ns1_clone);
            assert!(mountpoint_entry.has_mounts());

            // Unmounting the remaining mount in ns1 calls `unregister_mount` for the last entry
            // and clears `has_mounts` without destroying the DirEntry.
            let mounted_foo = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            mounted_foo.unmount(UnmountFlags::empty()).unwrap();
            assert!(!mountpoint_entry.has_mounts());

            // Also verify recursive (`REC`) bind mount of a subdirectory skips sibling mounts
            // outside the new root while cloning submounts under the subdirectory.
            let _sub_node = root_fs.root().create_dir(&current_task, "sub".into()).unwrap();
            let _dst_node = root_fs.root().create_dir(&current_task, "dst".into()).unwrap();
            let sub_dir = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "sub".into())
                .unwrap();
            let _inner_node = sub_dir.entry.create_dir(&current_task, "inner".into()).unwrap();
            let inner_dir = sub_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "inner".into())
                .unwrap();
            let inner_fs = TmpFs::new_fs(&kernel);
            let _inner_marker = inner_fs.root().create_dir(&current_task, "marker".into()).unwrap();
            inner_dir.mount(WhatToMount::Fs(inner_fs), MountpointFlags::empty()).unwrap();

            let sibling_fs = TmpFs::new_fs(&kernel);
            foo_dir.mount(WhatToMount::Fs(sibling_fs), MountpointFlags::empty()).unwrap();

            let dst_dir = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "dst".into())
                .unwrap();
            dst_dir.mount(WhatToMount::Bind(sub_dir), MountpointFlags::REC).unwrap();

            let dst_inner = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "dst".into())
                .unwrap()
                .lookup_child(&current_task, &mut LookupContext::default(), "inner".into())
                .unwrap();
            assert!(
                dst_inner
                    .lookup_child(&current_task, &mut LookupContext::default(), "marker".into())
                    .is_ok()
            );
            assert_eq!(
                kernel.mounts.state.lock().mounts.get(&PtrKey::from(&foo_dir.entry)).unwrap().len(),
                1
            );
        })
        .await;
    }

    #[derive(Clone, Default)]
    struct DropCachesTestFs {
        live_nodes: Arc<AtomicUsize>,
        live_at_drop_caches: Arc<AtomicUsize>,
        events: Arc<std::sync::Mutex<Vec<&'static str>>>,
    }

    impl FileSystemOps for DropCachesTestFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }

        fn name(&self) -> &'static FsStr {
            "drop_caches_test_fs".into()
        }

        fn drop_caches(&self, _fs: &FileSystem) -> Result<(), Errno> {
            self.live_at_drop_caches
                .store(self.live_nodes.load(Ordering::SeqCst), Ordering::SeqCst);
            self.events.lock().unwrap().push("drop_backend_caches");
            Ok(())
        }
    }

    impl FsNodeOps for DropCachesTestFs {
        fs_node_impl_dir_readonly!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(MemoryDirectoryFile::new()))
        }

        fn lookup(
            &self,
            entry: &DirEntry,
            _current_task: &CurrentTask,
            name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            if name != "cached_file" {
                return error!(ENOENT);
            }
            self.live_nodes.fetch_add(1, Ordering::SeqCst);
            Ok(entry.node.fs().create_node_and_allocate_node_id(
                self.clone(),
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            ))
        }

        fn forget(
            self: Box<Self>,
            _current_task: &CurrentTask,
            _fs: Option<&FileSystem>,
            info: FsNodeInfo,
        ) -> Result<(), Errno> {
            if info.mode.is_reg() {
                assert!(self.live_nodes.fetch_sub(1, Ordering::SeqCst) > 0);
                self.events.lock().unwrap().push("forget");
            }
            Ok(())
        }
    }

    #[::fuchsia::test]
    async fn test_drop_caches_flushes_delayed_releaser_before_backend() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let _mnt_node = root_fs.root().create_dir(&current_task, "mnt".into()).unwrap();
            let ns = Namespace::new(root_fs);

            let ops = DropCachesTestFs {
                live_nodes: Arc::new(AtomicUsize::new(0)),
                live_at_drop_caches: Arc::new(AtomicUsize::new(usize::MAX)),
                ..Default::default()
            };
            let test_fs = FileSystem::new(
                &kernel,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                ops.clone(),
                FileSystemOptions::default(),
            )
            .unwrap();
            let root_ino = test_fs.allocate_ino();
            test_fs.create_root(root_ino, ops.clone());
            let weak_fs = Arc::downgrade(&test_fs);

            let mnt_dir = ns
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                .unwrap();
            mnt_dir.mount(WhatToMount::Fs(test_fs), MountpointFlags::empty()).unwrap();
            drop(mnt_dir);

            {
                let mounted_mnt = ns
                    .root()
                    .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                    .unwrap();
                let _cached_child = mounted_mnt
                    .lookup_child(
                        &current_task,
                        &mut LookupContext::default(),
                        "cached_file".into(),
                    )
                    .unwrap();
            }
            assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 1);

            kernel.mounts.drop_caches(&current_task);

            assert_eq!(ops.live_at_drop_caches.load(Ordering::SeqCst), 0);
            assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 0);

            // Unmounting and draining delayed releases destroys the root directory node without
            // underflowing `live_nodes`.
            {
                let mounted_mnt = ns
                    .root()
                    .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                    .unwrap();
                mounted_mnt.unmount(UnmountFlags::empty()).unwrap();
            }
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_fs.strong_count(), 0);
            assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_drop_caches_sends_blob_pager_cache_control_request() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let _mnt_node = root_fs.root().create_dir(&current_task, "mnt".into()).unwrap();
            let ns = Namespace::new(root_fs);

            let ops = DropCachesTestFs {
                live_nodes: Arc::new(AtomicUsize::new(0)),
                live_at_drop_caches: Arc::new(AtomicUsize::new(usize::MAX)),
                ..Default::default()
            };
            let test_fs = FileSystem::new(
                &kernel,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                ops.clone(),
                FileSystemOptions::default(),
            )
            .unwrap();
            let root_ino = test_fs.allocate_ino();
            test_fs.create_root(root_ino, ops.clone());

            let mnt_dir = ns
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                .unwrap();
            mnt_dir.mount(WhatToMount::Fs(test_fs), MountpointFlags::empty()).unwrap();
            drop(mnt_dir);

            {
                let mounted_mnt = ns
                    .root()
                    .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                    .unwrap();
                let _cached_child = mounted_mnt
                    .lookup_child(
                        &current_task,
                        &mut LookupContext::default(),
                        "cached_file".into(),
                    )
                    .unwrap();
            }
            assert_eq!(ops.live_nodes.load(Ordering::SeqCst), 1);

            let (client_end, server_end) =
                fidl::endpoints::create_endpoints::<fstorage_cache::CacheControlMarker>();
            let sync_proxy = client_end.into_sync_proxy();
            let server_events = ops.events.clone();

            let server_thread = std::thread::spawn(move || {
                fuchsia_async::LocalExecutor::default().run_singlethreaded(async move {
                    let mut stream = server_end.into_stream();
                    while let Some(request) = stream.try_next().await.unwrap() {
                        match request {
                            fstorage_cache::CacheControlRequest::ClearCaches { responder } => {
                                server_events.lock().unwrap().push("clear_blob_pager_caches");
                                responder.send(Ok(())).unwrap();
                            }
                            fstorage_cache::CacheControlRequest::_UnknownMethod { .. } => {}
                        }
                    }
                });
            });

            kernel.mounts.drop_caches_with(&current_task, || {
                super::drop_blob_pager_caches_with(|| Ok(sync_proxy));
            });
            assert_eq!(
                *ops.events.lock().unwrap(),
                vec!["forget", "clear_blob_pager_caches", "drop_backend_caches"]
            );

            // Verify that a closed channel is handled cleanly without panicking.
            let (closed_client, closed_server) =
                fidl::endpoints::create_endpoints::<fstorage_cache::CacheControlMarker>();
            drop(closed_server);
            kernel.mounts.drop_caches_with(&current_task, || {
                super::drop_blob_pager_caches_with(|| Ok(closed_client.into_sync_proxy()));
            });

            server_thread.join().unwrap();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_enter_mount_has_mounts_lifecycle() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns1 = Namespace::new(root_fs.clone());
            let ns2 = Namespace::new(root_fs.clone());
            let foo_entry = root_fs.root().create_dir(&current_task, "foo".into()).unwrap();
            assert!(!foo_entry.has_mounts());

            // Non-mountpoint lookup takes the !has_mounts() fast path and returns foo_entry.
            let foo_ns1 = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&foo_ns1.entry, &foo_entry));

            // Mounting foofs1 in ns1 raises HAS_MOUNTS on foo_entry; ns1 enters foofs1, while ns2
            // (sharing foo_entry with HAS_MOUNTS set) still resolves to foo_entry.
            let foofs1 = TmpFs::new_fs(&kernel);
            foo_ns1.mount(WhatToMount::Fs(foofs1.clone()), MountpointFlags::empty()).unwrap();
            assert!(foo_entry.has_mounts());
            assert!(!foofs1.root().has_mounts());

            let mounted1 = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&mounted1.entry, foofs1.root()));
            let foo_ns2 = ns2
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&foo_ns2.entry, &foo_entry));

            // Stacking foofs2 on top of foofs1 in ns1 raises HAS_MOUNTS on foofs1.root().
            let foofs2 = TmpFs::new_fs(&kernel);
            mounted1.mount(WhatToMount::Fs(foofs2.clone()), MountpointFlags::empty()).unwrap();
            drop(mounted1);
            assert!(foofs1.root().has_mounts());
            assert!(!foofs2.root().has_mounts());

            let mounted2 = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&mounted2.entry, foofs2.root()));

            // Unmounting foofs2 lowers HAS_MOUNTS on foofs1.root() and exposes foofs1 again.
            mounted2.unmount(UnmountFlags::empty()).unwrap();
            assert!(!foofs1.root().has_mounts());
            assert!(foo_entry.has_mounts());
            let after_unmount2 = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&after_unmount2.entry, foofs1.root()));

            // Unmounting foofs1 lowers HAS_MOUNTS on foo_entry and exposes the underlying dir.
            after_unmount2.unmount(UnmountFlags::empty()).unwrap();
            assert!(!foo_entry.has_mounts());
            let after_unmount1 = ns1
                .root()
                .lookup_child(&current_task, &mut LookupContext::default(), "foo".into())
                .unwrap();
            assert!(Arc::ptr_eq(&after_unmount1.entry, &foo_entry));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_resolve_empty_symlink_target_returns_enoent() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(root_fs.clone());
            ns.root()
                .create_symlink(&current_task, "empty_link".into(), "".into())
                .expect("create_symlink");
            assert_eq!(
                ns.root()
                    .lookup_child(&current_task, &mut LookupContext::default(), "empty_link".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(
                current_task
                    .open_namespace_node_at(
                        ns.root(),
                        "empty_link".into(),
                        super::OpenFlags::RDONLY,
                        super::FileMode::default(),
                        super::ResolveFlags::empty(),
                    )
                    .unwrap_err(),
                errno!(ENOENT)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mount_relations_upstream() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let set_prop = |ns: &Namespace, flag| {
                ns.root_mount.change_propagation(&kernel.mounts_lock(), flag, false);
            };
            let has_downstream = |group: &super::PeerGroup, key: &PtrKey<super::Mount>| {
                group.downstream.get(&super::RcuReadScope::new(), key).is_some()
            };

            let ns_upstream = Namespace::new(TmpFs::new_fs(&kernel));
            set_prop(&ns_upstream, MountFlags::SHARED);
            let upstream_group = ns_upstream.root_mount.peer_group().expect("upstream peer group");

            // MountFlags::DOWNSTREAM attaches to upstream_group as upstream.
            let ns_downstream1 = ns_upstream.clone_namespace(&kernel.mounts_lock());
            set_prop(&ns_downstream1, MountFlags::DOWNSTREAM);
            assert!(ns_downstream1.root_mount.peer_group().is_none());
            assert!(Arc::ptr_eq(&ns_downstream1.root_mount.upstream().unwrap(), &upstream_group));
            assert!(has_downstream(&upstream_group, &PtrKey::from(&ns_downstream1.root_mount)));

            // Making downstream1 also SHARED and cloning forwards upstream to downstream2 on PRIVATE.
            set_prop(&ns_downstream1, MountFlags::SHARED);
            let ns_downstream2 = ns_downstream1.clone_namespace(&kernel.mounts_lock());
            assert!(ns_downstream2.root_mount.upstream().is_none());

            set_prop(&ns_downstream1, MountFlags::PRIVATE);
            assert!(ns_downstream1.root_mount.peer_group().is_none());
            assert!(ns_downstream1.root_mount.upstream().is_none());
            assert!(!has_downstream(&upstream_group, &PtrKey::from(&ns_downstream1.root_mount)));
            assert!(Arc::ptr_eq(&ns_downstream2.root_mount.upstream().unwrap(), &upstream_group));
            assert!(has_downstream(&upstream_group, &PtrKey::from(&ns_downstream2.root_mount)));

            // Dropping a Namespace with a live upstream PeerGroup unregisters via Mount::drop.
            let downstream2_ptr = PtrKey::from(&ns_downstream2.root_mount);
            drop(ns_downstream2);
            current_task.trigger_delayed_releaser();
            assert!(!has_downstream(&upstream_group, &downstream2_ptr));
            assert!(upstream_group.downstream.is_empty());

            // Dropping a Namespace whose upstream PeerGroup was already dropped.
            let ns_downstream3 = ns_upstream.clone_namespace(&kernel.mounts_lock());
            set_prop(&ns_downstream3, MountFlags::DOWNSTREAM);
            assert!(Arc::ptr_eq(&ns_downstream3.root_mount.upstream().unwrap(), &upstream_group));

            let weak_upstream = Arc::downgrade(&upstream_group);
            drop(upstream_group);
            drop(ns_upstream);
            current_task.trigger_delayed_releaser();
            assert_eq!(weak_upstream.strong_count(), 0);
            assert!(ns_downstream3.root_mount.upstream().is_none());

            drop(ns_downstream3);
            current_task.trigger_delayed_releaser();
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_update_atime_hook_respects_mount_flags() {
        spawn_kernel_and_run(async |current_task| {
            struct CountingAtimeFs;
            impl FileSystemOps for CountingAtimeFs {
                fn statfs(
                    &self,
                    _fs: &FileSystem,
                    _current_task: &CurrentTask,
                ) -> Result<statfs, Errno> {
                    Ok(default_statfs(0))
                }

                fn name(&self) -> &'static FsStr {
                    "counting_atime".into()
                }
            }

            struct CountingAtimeDir {
                calls: Arc<AtomicUsize>,
            }
            impl FsNodeOps for CountingAtimeDir {
                fs_node_impl_dir_readonly!();

                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    Ok(Box::new(MemoryDirectoryFile::new()))
                }

                fn update_atime(&self, _node: &FsNode) {
                    self.calls.fetch_add(1, Ordering::SeqCst);
                }
            }

            let kernel = current_task.kernel();
            let calls = Arc::new(AtomicUsize::new(0));
            let fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                CountingAtimeFs,
                FileSystemOptions::default(),
            )
            .expect("create counting fs");
            fs.create_root(fs.allocate_ino(), CountingAtimeDir { calls: calls.clone() });

            let rw_ns = Namespace::new(fs.clone());
            rw_ns.root().update_atime();
            assert_eq!(calls.load(Ordering::SeqCst), 1);
            assert!(!rw_ns.root().entry.node.info().pending_time_access_update);

            for skip_flags in [MountpointFlags::NOATIME, MountpointFlags::RDONLY] {
                let ns = Namespace::new_with_flags(fs.clone(), skip_flags);
                ns.root().update_atime();
                assert_eq!(
                    calls.load(Ordering::SeqCst),
                    1,
                    "update_atime hook must be skipped for {skip_flags:?}"
                );
            }

            // Detached/anonymous nodes map to `MountFlags::NOATIME`, skipping the hook.
            NamespaceNode::new_anonymous(fs.root().clone()).update_atime();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "update_atime hook must be skipped for anonymous nodes"
            );

            // A read-only superblock (`FileSystemFlags::RDONLY` with empty `MountpointFlags`)
            // also skips the hook.
            let ro_fs = FileSystem::new(
                kernel,
                CacheMode::Uncached,
                CountingAtimeFs,
                FileSystemOptions { flags: FileSystemFlags::RDONLY, ..Default::default() },
            )
            .expect("create readonly counting fs");
            ro_fs.create_root(ro_fs.allocate_ino(), CountingAtimeDir { calls: calls.clone() });
            Namespace::new(ro_fs).root().update_atime();
            assert_eq!(
                calls.load(Ordering::SeqCst),
                1,
                "update_atime hook must be skipped for RDONLY superblock"
            );

            // Default `FsNodeOps::update_atime` sets `pending_time_access_update` and updates
            // `time_access` on a writable mount.
            let tmp_fs = TmpFs::new_fs(kernel);
            let tmp_rw = Namespace::new(tmp_fs);
            let old_atime = fuchsia_runtime::UtcInstant::from_nanos(1);
            tmp_rw.root().entry.node.update_info(|info| {
                info.time_access = old_atime;
                info.pending_time_access_update = false;
            });
            tmp_rw.root().update_atime();
            assert!(tmp_rw.root().entry.node.info().time_access > old_atime);
            assert!(tmp_rw.root().entry.node.info().pending_time_access_update);
        })
        .await;
    }

    struct BackingFileOps(WeakFileHandle);
    impl CloseFreeSafe for BackingFileOps {}
    impl FileOps for BackingFileOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn backing_file(&self) -> Option<FileHandle> {
            self.0.upgrade()
        }

        fn can_map_executable(&self) -> bool {
            self.0.strong_count() > 0
        }

        fn supports_shared_mmap_write_upgrade(&self) -> bool {
            self.0.strong_count() > 0
        }
    }

    struct SwappableBackingOps(Arc<Mutex<WeakFileHandle>>);
    impl CloseFreeSafe for SwappableBackingOps {}
    impl FileOps for SwappableBackingOps {
        crate::fileops_impl_dataless!();
        crate::fileops_impl_nonseekable!();
        fileops_impl_noop_sync!();

        fn backing_file(&self) -> Option<FileHandle> {
            self.0.lock().upgrade()
        }

        fn can_map_executable(&self) -> bool {
            self.0.lock().strong_count() > 0
        }

        fn supports_shared_mmap_write_upgrade(&self) -> bool {
            self.0.lock().strong_count() > 0
        }
    }

    fn new_rdonly_memfd(current_task: &CurrentTask, name: &str) -> FileHandle {
        let ro = {
            let rw =
                new_memfd(current_task, name.into(), SealFlags::empty(), OpenFlags::RDWR).unwrap();
            rw.ftruncate(current_task, *PAGE_SIZE).unwrap();
            rw.name.open(current_task, OpenFlags::RDONLY).unwrap()
        };
        current_task.trigger_delayed_releaser();
        ro
    }

    fn wrap_backing_ops(
        current_task: &CurrentTask,
        ops: Box<dyn FileOps>,
        flags: OpenFlags,
        name: &'static str,
    ) -> FileHandle {
        MemoryRegularFile::new_private_file_with_ops(
            current_task,
            ops,
            *PAGE_SIZE as usize,
            flags,
            name,
        )
    }

    fn wrap_backing(
        current_task: &CurrentTask,
        backing: &FileHandle,
        flags: OpenFlags,
        name: &'static str,
    ) -> FileHandle {
        wrap_backing_ops(
            current_task,
            Box::new(BackingFileOps(Arc::downgrade(backing))),
            flags,
            name,
        )
    }

    #[::fuchsia::test]
    async fn test_file_mapping_write_mapping_rejects_unwritable_file_or_backing() {
        spawn_kernel_and_run(async |current_task| {
            let ro_backing = new_rdonly_memfd(current_task, "fm_ro_back");
            let rw_over_ro = wrap_backing(current_task, &ro_backing, OpenFlags::RDWR, "fm_rw_ro");
            assert_eq!(
                FileMapping::new(rw_over_ro.clone(), Some(FileWriteGuardMode::WriteMapping))
                    .unwrap_err(),
                errno!(EACCES)
            );
            assert_eq!(
                rw_over_ro.to_mapping(Some(FileWriteGuardMode::WriteMapping)).unwrap_err(),
                errno!(EACCES)
            );

            let rw_backing =
                new_memfd(current_task, "fm_rw_back".into(), SealFlags::empty(), OpenFlags::RDWR)
                    .unwrap();
            let ro_over_rw = wrap_backing(current_task, &rw_backing, OpenFlags::RDONLY, "fm_ro_rw");
            assert_eq!(
                FileMapping::new(ro_over_rw, Some(FileWriteGuardMode::WriteMapping)).unwrap_err(),
                errno!(EACCES)
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_mapping_multihop_exec_mapping_rollback_and_eq() {
        spawn_kernel_and_run(async |current_task| {
            // `FileMapping::new(..., Some(ExecMapping))` acquires `ExecMapping` across multi-hop
            // backing chains (`outer -> mid -> backing`), rolling back both outer and intermediate
            // node guards when a deeper node returns `ETXTBSY`, and blocking writers on every node
            // in the chain until the mapping drops.
            let exec_backing_rw = new_memfd(
                current_task,
                "pt_exec_guard".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .expect("new_memfd");
            let exec_backing_ro =
                exec_backing_rw.name.open(current_task, OpenFlags::RDONLY).expect("open RDONLY");
            let exec_mid =
                wrap_backing(current_task, &exec_backing_ro, OpenFlags::RDONLY, "pt_exec_mid");
            let exec_outer =
                wrap_backing(current_task, &exec_mid, OpenFlags::RDONLY, "pt_exec_outer");
            assert_eq!(exec_outer.backing_files().len(), 2);
            assert!(exec_outer.can_map_executable());
            assert!(!exec_outer.supports_shared_mmap_write_upgrade());

            assert_eq!(
                FileMapping::new(exec_outer.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .unwrap_err(),
                errno!(ETXTBSY)
            );
            // Both outer and intermediate guards must have been rolled back on deeper failure.
            drop(
                exec_outer
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("outer WriteFile after failed 2-hop ExecMapping"),
            );
            drop(
                exec_mid
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("intermediate WriteFile after failed 2-hop ExecMapping"),
            );

            // Closing the writer allows `ExecMapping`, which then blocks writers on all 3 nodes
            // even after the backing `FileHandle` is dropped.
            drop(exec_backing_rw);
            current_task.trigger_delayed_releaser();
            let exec_backing_node = exec_backing_ro.node().clone();
            let exec_mapping =
                FileMapping::new(exec_outer.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("2-hop ExecMapping succeeds once backing writer is closed");
            let exec_mapping_same =
                FileMapping::new(exec_outer.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("second 2-hop ExecMapping");
            let exec_mapping_none = FileMapping::new(exec_outer.clone(), None).expect("None mode");
            assert_eq!(exec_mapping, exec_mapping_same);
            assert_ne!(exec_mapping, exec_mapping_none);
            drop((exec_mapping_same, exec_mapping_none));

            // Drop the backing `FileHandle` while `exec_mapping` is still held.
            drop(exec_backing_ro);
            current_task.trigger_delayed_releaser();
            // A newly created `ExecMapping` now only guards `[mid]`, so `PartialEq` distinguishes
            // it from `exec_mapping` which still guards `[mid, backing]`.
            let exec_mapping_shorter =
                FileMapping::new(exec_outer.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("1-hop ExecMapping after deepest backing expired");
            assert_ne!(exec_mapping, exec_mapping_shorter);
            drop(exec_mapping_shorter);

            let chain_nodes = [
                ("outer", exec_outer.node()),
                ("mid", exec_mid.node()),
                ("backing", &exec_backing_node),
            ];
            for (label, node) in chain_nodes {
                assert_eq!(
                    node.create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                    errno!(ETXTBSY),
                    "{label} node must reject WriteFile while 2-hop ExecMapping is held"
                );
            }
            drop(exec_mapping);
            for (label, node) in chain_nodes {
                let _after_drop =
                    node.create_write_guard(FileWriteGuardMode::WriteFile).unwrap_or_else(|e| {
                        panic!("{label} WriteFile should succeed after drop: {e:?}")
                    });
            }

            // `FileMapping::eq` also compares backing guarded nodes element-wise when lengths
            // match.
            let backing_a = new_rdonly_memfd(current_task, "pt_eq_a");
            let backing_b = new_rdonly_memfd(current_task, "pt_eq_b");
            let swappable_slot = Arc::new(Mutex::new(Arc::downgrade(&backing_a)));
            let swappable = wrap_backing_ops(
                current_task,
                Box::new(SwappableBackingOps(Arc::clone(&swappable_slot))),
                OpenFlags::RDONLY,
                "pt_swappable",
            );
            let map_a1 = FileMapping::new(swappable.clone(), Some(FileWriteGuardMode::ExecMapping))
                .expect("ExecMapping on backing_a");
            let map_a2 = FileMapping::new(swappable.clone(), Some(FileWriteGuardMode::ExecMapping))
                .expect("second ExecMapping on backing_a");
            assert_eq!(map_a1, map_a2);
            *swappable_slot.lock() = Arc::downgrade(&backing_b);
            let map_b = FileMapping::new(swappable.clone(), Some(FileWriteGuardMode::ExecMapping))
                .expect("ExecMapping on backing_b");
            assert_ne!(map_a1, map_b);
            drop((map_a1, map_a2, map_b));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_mapping_cyclic_backing_chains() {
        spawn_kernel_and_run(async |current_task| {
            // Cyclic backing chains (`a -> b -> a`, `entry -> a -> b -> a`, and
            // `self_loop -> self_loop`) terminate cleanly in `backing_files()`, capability
            // helpers, and `FileMapping` guard acquisition/release without infinite recursion or
            // double-locking.
            let slot_a = Arc::new(Mutex::new(Weak::new()));
            let slot_b = Arc::new(Mutex::new(Weak::new()));
            let cycle_a = wrap_backing_ops(
                current_task,
                Box::new(SwappableBackingOps(Arc::clone(&slot_a))),
                OpenFlags::RDONLY,
                "pt_cycle_a",
            );
            let cycle_b = wrap_backing_ops(
                current_task,
                Box::new(SwappableBackingOps(Arc::clone(&slot_b))),
                OpenFlags::RDONLY,
                "pt_cycle_b",
            );
            *slot_a.lock() = Arc::downgrade(&cycle_b);
            *slot_b.lock() = Arc::downgrade(&cycle_a);

            let cycle_chain = cycle_a.backing_files();
            assert_eq!(cycle_chain.len(), 1);
            assert!(Arc::ptr_eq(&cycle_chain[0], &cycle_b));
            assert!(cycle_a.can_map_executable());
            assert!(!cycle_a.supports_shared_mmap_write_upgrade());

            // A lasso (`entry -> cycle_a -> cycle_b -> cycle_a`) loops back to an interior entry
            // rather than `self`, exercising `backing_files.iter().any(...)` cycle detection.
            let lasso_entry =
                wrap_backing(current_task, &cycle_a, OpenFlags::RDONLY, "pt_cycle_entry");
            let lasso_chain = lasso_entry.backing_files();
            assert_eq!(lasso_chain.len(), 2);
            assert!(Arc::ptr_eq(&lasso_chain[0], &cycle_a));
            assert!(Arc::ptr_eq(&lasso_chain[1], &cycle_b));
            assert!(lasso_entry.can_map_executable());
            assert!(!lasso_entry.supports_shared_mmap_write_upgrade());

            let cycle_mapping =
                FileMapping::new(cycle_a.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("cyclic ExecMapping terminates");
            assert_eq!(
                cycle_a.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );
            assert_eq!(
                cycle_b.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );
            drop(cycle_mapping);
            drop(
                cycle_a
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("cycle_a guard released"),
            );
            drop(
                cycle_b
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("cycle_b guard released"),
            );

            let slot_self = Arc::new(Mutex::new(Weak::new()));
            let self_loop = wrap_backing_ops(
                current_task,
                Box::new(SwappableBackingOps(Arc::clone(&slot_self))),
                OpenFlags::RDONLY,
                "pt_cycle_self",
            );
            *slot_self.lock() = Arc::downgrade(&self_loop);
            assert!(self_loop.backing_files().is_empty());
            assert!(self_loop.can_map_executable());
            let self_mapping =
                FileMapping::new(self_loop.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("self-cyclic ExecMapping terminates");
            drop(self_mapping);
            drop(
                self_loop
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("self_loop guard released"),
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_file_mapping_deduplicates_shared_nodes() {
        spawn_kernel_and_run(async |current_task| {
            // Two distinct `FileHandle`s sharing the same `FsNode`
            // (`same_node_wrap -> backing_ro`), wrapped by a distinct-node outer wrapper
            // (`distinct_outer -> same_node_wrap -> backing_ro`).
            let backing_ro = new_rdonly_memfd(current_task, "pt_dedup_exec");
            let same_node_wrap = FileObject::new(
                current_task,
                Box::new(BackingFileOps(Arc::downgrade(&backing_ro))),
                backing_ro.name.clone(),
                OpenFlags::RDONLY,
            )
            .expect("FileObject::new on shared FsNode");
            assert!(!Arc::ptr_eq(&same_node_wrap, &backing_ro));
            assert!(Arc::ptr_eq(same_node_wrap.node(), backing_ro.node()));
            assert_eq!(same_node_wrap.backing_files().len(), 1);

            // Exercises `Arc::ptr_eq(node, mapping.file.node())` deduplication.
            let same_node_exec =
                FileMapping::new(same_node_wrap.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("ExecMapping deduplicates backing node equal to outer node");
            assert!(same_node_exec.backing_guarded_nodes.is_empty());
            assert_eq!(
                backing_ro.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );
            drop(same_node_exec);
            drop(
                backing_ro
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("shared node guard released after same_node_exec drop"),
            );

            // Exercises `backing_guarded_nodes.iter().any(|n| Arc::ptr_eq(n, node))` deduplication
            // across two distinct backing `FileHandle`s that share the same `FsNode`.
            let distinct_outer =
                wrap_backing(current_task, &same_node_wrap, OpenFlags::RDONLY, "pt_dedup_out");
            assert!(!Arc::ptr_eq(distinct_outer.node(), backing_ro.node()));
            assert_eq!(distinct_outer.backing_files().len(), 2);
            let distinct_exec =
                FileMapping::new(distinct_outer.clone(), Some(FileWriteGuardMode::ExecMapping))
                    .expect("ExecMapping deduplicates repeated backing FsNode");
            assert_eq!(distinct_exec.backing_guarded_nodes.len(), 1);
            assert!(Arc::ptr_eq(&distinct_exec.backing_guarded_nodes[0], backing_ro.node()));
            assert_eq!(
                distinct_outer
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .unwrap_err(),
                errno!(ETXTBSY)
            );
            assert_eq!(
                backing_ro.node().create_write_guard(FileWriteGuardMode::WriteFile).unwrap_err(),
                errno!(ETXTBSY)
            );
            drop(distinct_exec);
            drop(
                distinct_outer
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("outer node guard released"),
            );
            drop(
                backing_ro
                    .node()
                    .create_write_guard(FileWriteGuardMode::WriteFile)
                    .expect("shared backing node guard released"),
            );

            // Also verify `WriteMapping` deduplication across distinct writable `FileHandle`s
            // sharing the same `FsNode`.
            let backing_rw = new_memfd(
                current_task,
                "pt_dedup_write".into(),
                SealFlags::empty(),
                OpenFlags::RDWR,
            )
            .expect("new_memfd");
            backing_rw.ftruncate(current_task, *PAGE_SIZE).expect("ftruncate");
            let same_node_rw = FileObject::new(
                current_task,
                Box::new(BackingFileOps(Arc::downgrade(&backing_rw))),
                backing_rw.name.clone(),
                OpenFlags::RDWR,
            )
            .expect("FileObject::new RDWR on shared FsNode");
            let distinct_outer_rw =
                wrap_backing(current_task, &same_node_rw, OpenFlags::RDWR, "pt_dedup_out_rw");
            assert_eq!(distinct_outer_rw.backing_files().len(), 2);
            let distinct_write =
                FileMapping::new(distinct_outer_rw.clone(), Some(FileWriteGuardMode::WriteMapping))
                    .expect("WriteMapping deduplicates repeated backing FsNode");
            assert_eq!(distinct_write.backing_guarded_nodes.len(), 1);
            assert!(Arc::ptr_eq(&distinct_write.backing_guarded_nodes[0], backing_rw.node()));
            assert_eq!(
                backing_rw.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                error!(EBUSY)
            );
            drop(distinct_write);
            assert_eq!(
                backing_rw.node().write_guard_state.lock().try_add_seal(SealFlags::WRITE),
                Ok(())
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_open_anonymous_holds_filesystem_writer() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(fs);
            let file_node = ns
                .root()
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");
            let fifo_node = ns
                .root()
                .create_node(&current_task, "fifo".into(), mode!(IFIFO, 0o666), DeviceId::NONE)
                .expect("create fifo");

            // Writable anonymous open holds a filesystem-level writer without bumping the mount's
            // per-mount writer counter.
            let anon_writer = file_node
                .entry
                .open_anonymous(&current_task, OpenFlags::RDWR)
                .expect("open_anonymous RDWR");
            assert_eq!(
                ns.root_mount.reconfigure(&current_task, MountFlags::RDONLY, &Default::default()),
                Err(errno!(EBUSY))
            );
            assert_eq!(ns.root_mount.update_flags(MountpointFlags::RDONLY), Ok(()));
            assert_eq!(ns.root_mount.update_flags(MountpointFlags::empty()), Ok(()));

            drop(anon_writer);
            current_task.trigger_delayed_releaser();

            // Once closed, superblock read-only remount succeeds and blocks new writable anonymous
            // opens on regular files, while read-only and special-file opens still succeed.
            assert_eq!(
                ns.root_mount.reconfigure(&current_task, MountFlags::RDONLY, &Default::default()),
                Ok(())
            );
            assert_eq!(
                file_node.entry.open_anonymous(&current_task, OpenFlags::RDWR).unwrap_err(),
                errno!(EROFS)
            );
            let _ro = file_node
                .entry
                .open_anonymous(&current_task, OpenFlags::RDONLY)
                .expect("open_anonymous RDONLY");
            let _fifo = fifo_node
                .entry
                .open_anonymous(&current_task, OpenFlags::RDWR | OpenFlags::NONBLOCK)
                .expect("open_anonymous FIFO");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_for_each_mount_runs_callback_outside_rcu_scope() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            root_fs.root().create_dir(&current_task, "sub".into()).expect("mkdir sub");

            let ns = Namespace::new(root_fs);
            let _ = mount_tmpfs(&current_task, &ns.root(), "sub");

            let mut visited = 0;
            super::for_each_mount(&ns.root_mount, &mut |_mount| {
                visited += 1;
                let mut nesting_level = usize::MAX;
                fuchsia_rcu::with_thread_block_counters(|nesting_ptr, _| {
                    // SAFETY: `nesting_ptr` points to the current thread's `RcuThreadBlock`
                    // counter, which remains valid for the duration of this closure.
                    nesting_level = unsafe { (*nesting_ptr).load(Ordering::Relaxed) };
                });
                assert_eq!(nesting_level, 0);
                Ok::<(), Errno>(())
            })
            .expect("for_each_mount");
            assert_eq!(visited, 2);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_for_each_mount_preserves_sibling_order_and_defers_upgrade() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            for name in ["a", "b"] {
                root_fs.root().create_dir(&current_task, name.into()).unwrap();
            }
            let ns = Namespace::new(root_fs);
            let a_mnt = mount_tmpfs(&current_task, &ns.root(), "a");
            a_mnt.entry.create_dir(&current_task, "nested".into()).unwrap();
            let nested_mnt = mount_tmpfs(&current_task, &a_mnt, "nested");
            let b_mnt = mount_tmpfs(&current_task, &ns.root(), "b");

            let a_weak = Arc::downgrade(a_mnt.mount_if_root().unwrap());
            let nested_weak = Arc::downgrade(nested_mnt.mount_if_root().unwrap());
            let b_weak = Arc::downgrade(b_mnt.mount_if_root().unwrap());
            drop((a_mnt, nested_mnt, b_mnt));

            let sibling_order: Vec<PtrKey<super::Mount>> = {
                let scope = starnix_rcu::RcuReadScope::new();
                ns.root_mount
                    .relations
                    .iter_submounts(&scope)
                    .map(|(_, s)| PtrKey::from(Weak::as_ptr(s)))
                    .collect()
            };
            assert_eq!(sibling_order.len(), 2);

            let a_ptr = PtrKey::from(Weak::as_ptr(&a_weak));
            let nested_ptr = PtrKey::from(Weak::as_ptr(&nested_weak));
            let mut expected = vec![PtrKey::from(&ns.root_mount)];
            for ptr in &sibling_order {
                expected.push(*ptr);
                if *ptr == a_ptr {
                    expected.push(nested_ptr);
                }
            }
            let second_sibling = if sibling_order[1] == a_ptr { &a_weak } else { &b_weak };

            let mut visited = Vec::new();
            super::for_each_mount(&ns.root_mount, &mut |mount| {
                let ptr = PtrKey::from(mount);
                if ptr == sibling_order[0] {
                    // Sibling waiting on the stack must remain un-upgraded until popped.
                    assert_eq!(second_sibling.strong_count(), 1);
                }
                visited.push(ptr);
                Ok::<(), Errno>(())
            })
            .expect("for_each_mount");
            assert_eq!(visited, expected);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_lookup_cached_child() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let sub_entry = root_fs.root().create_dir(&current_task, "sub".into()).unwrap();
            sub_entry.create_dir(&current_task, "mnt".into()).unwrap();
            let bind_root_entry = sub_entry.create_dir(&current_task, "bind_root".into()).unwrap();
            let nested_entry = bind_root_entry.create_dir(&current_task, "nested".into()).unwrap();
            nested_entry.create_dir(&current_task, "leaf".into()).unwrap();

            let ns = Namespace::new(root_fs);
            let sub_node = lookup(&current_task, &ns.root(), "sub");
            let file_node = sub_node
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .unwrap();

            // Entering stacked mounts returns the top mount's root via cached child lookup.
            let mnt_fs2 = TmpFs::new_fs(&kernel);
            let _ = mount_tmpfs(&current_task, &sub_node, "mnt");
            let _ = mount_at(&current_task, &sub_node, "mnt", WhatToMount::Fs(mnt_fs2.clone()));
            let cached_mnt = sub_node.lookup_cached_child("mnt".into()).unwrap();
            assert!(Arc::ptr_eq(&cached_mnt.entry, mnt_fs2.root()));

            // Symlink children are returned without following the link target.
            let symlink_node =
                sub_node.create_symlink(&current_task, "mnt_link".into(), "mnt".into()).unwrap();
            let cached_symlink = sub_node.lookup_cached_child("mnt_link".into()).unwrap();
            assert!(Arc::ptr_eq(&cached_symlink.entry, &symlink_node.entry));

            // Reserved names, missing entries, and non-directories return `None`.
            for name in [".", "..", "missing"] {
                assert!(sub_node.lookup_cached_child(name.into()).is_none());
            }
            assert!(file_node.lookup_cached_child("anything".into()).is_none());

            // Uncached on-disk entries (`CacheMode::Uncached`) return `None` once not pinned.
            let ops = DropCachesTestFs::default();
            let uncached_fs = FileSystem::new(
                &kernel,
                CacheMode::Uncached,
                ops.clone(),
                FileSystemOptions::default(),
            )
            .unwrap();
            let root_ino = uncached_fs.allocate_ino();
            uncached_fs.create_root(root_ino, ops);
            ns.root()
                .create_node(&current_task, "uncached".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .unwrap()
                .mount(WhatToMount::Fs(uncached_fs), MountpointFlags::empty())
                .unwrap();
            let uncached_root = lookup(&current_task, &ns.root(), "uncached");
            assert!(uncached_root.lookup_cached_child("cached_file".into()).is_none());
            let pinned = lookup(&current_task, &uncached_root, "cached_file");
            assert!(uncached_root.lookup_cached_child("cached_file".into()).is_some());
            drop(pinned);
            assert!(uncached_root.lookup_cached_child("cached_file".into()).is_none());

            // Detached file bind mount returns `None` from `parent()` instead of escaping into
            // its underlying parent directory, and an above-root node on that mount returns `None`
            // from `lookup_cached_child`.
            ns.root()
                .create_node(&current_task, "bind_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .unwrap();
            let mounted_bind_file =
                mount_at(&current_task, &ns.root(), "bind_file", WhatToMount::Bind(file_node));
            mounted_bind_file.clone().unmount(UnmountFlags::DETACH).unwrap();
            assert!(mounted_bind_file.parent().is_none());
            let detached_above_root = mounted_bind_file.with_new_entry(sub_entry.clone());
            assert!(detached_above_root.lookup_cached_child("mnt".into()).is_none());

            // Escaped subdirectory inside a directory bind mount returns `None`.
            ns.root().entry.create_dir(&current_task, "bind_dir".into()).unwrap();
            let src_bind_root = lookup(&current_task, &sub_node, "bind_root");
            let _ = mount_at(
                &current_task,
                &ns.root(),
                "bind_dir",
                WhatToMount::Bind(src_bind_root.clone()),
            );
            let escaped_nested = lookup(&current_task, &ns.root(), "bind_dir/nested");
            assert!(escaped_nested.lookup_cached_child("leaf".into()).is_some());
            NamespaceNode::rename(
                &current_task,
                &src_bind_root,
                "nested".into(),
                &ns.root(),
                "escaped_nested".into(),
                RenameFlags::empty(),
            )
            .unwrap();
            assert!(escaped_nested.lookup_cached_child("leaf".into()).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_for_each_visible_mount_chroot_filtering() {
        spawn_kernel_and_run(async |current_task| {
            let root_fs = TmpFs::new_fs(current_task.kernel());
            for name in ["outside", "jail"] {
                root_fs.root().create_dir(&current_task, name.into()).expect("mkdir");
            }
            let ns = Namespace::new(root_fs);
            let outside_root = mount_tmpfs(&current_task, &ns.root(), "outside");
            let jail_root = mount_tmpfs(&current_task, &ns.root(), "jail");
            for name in ["inner", "subdir"] {
                jail_root.entry.create_dir(&current_task, name.into()).expect("mkdir");
            }
            let inner_root = mount_tmpfs(&current_task, &jail_root, "inner");
            let subdir = lookup(&current_task, &jail_root, "subdir");
            subdir.entry.create_dir(&current_task, "deep".into()).expect("mkdir deep");
            let deep_root = mount_tmpfs(&current_task, &subdir, "deep");

            let id_of = |node: &NamespaceNode| node.mount_if_root().expect("mount root").id;
            let root_id = ns.root_mount.id;
            let (outside_id, jail_id, inner_id, deep_id) =
                (id_of(&outside_root), id_of(&jail_root), id_of(&inner_root), id_of(&deep_root));

            let collect_mounts = |root: &NamespaceNode| {
                let mut entries: Vec<(u64, u64, FsString)> = Vec::new();
                for_each_visible_mount(root, &ns, &mut |mount, parent, path| {
                    entries.push((mount.id, parent.id, path));
                    Ok(())
                })
                .expect("for_each_visible_mount");
                entries.sort();
                entries
            };

            let mut expected_all = vec![
                (root_id, root_id, FsString::from("/")),
                (outside_id, root_id, FsString::from("/outside")),
                (jail_id, root_id, FsString::from("/jail")),
                (inner_id, jail_id, FsString::from("/jail/inner")),
                (deep_id, jail_id, FsString::from("/jail/subdir/deep")),
            ];
            expected_all.sort();
            assert_eq!(collect_mounts(&ns.root()), expected_all);

            // Chrooting onto a mountpoint omits `ns.root_mount` and outside mounts, reports `/`
            // for the chroot mount, and reports chroot-relative paths for nested submounts.
            let mut expected_jail = vec![
                (jail_id, root_id, FsString::from("/")),
                (inner_id, jail_id, FsString::from("/inner")),
                (deep_id, jail_id, FsString::from("/subdir/deep")),
            ];
            expected_jail.sort();
            assert_eq!(collect_mounts(&jail_root), expected_jail);

            // Chrooting into a subdirectory inside `jail` omits `jail` itself and keeps only
            // mounts reachable beneath that subdirectory.
            assert_eq!(collect_mounts(&subdir), vec![(deep_id, jail_id, FsString::from("/deep"))]);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_for_each_visible_mount_skips_detached_mount() {
        spawn_kernel_and_run(async |current_task| {
            let root_fs = TmpFs::new_fs(current_task.kernel());
            for name in ["a", "b"] {
                root_fs.root().create_dir(&current_task, name.into()).expect("mkdir");
            }
            let ns = Namespace::new(root_fs);
            // Keep strong `NamespaceNode` references alive so the RCU iterator upgrades the
            // detached sibling mount and skips it once its mountpoint is `None`.
            let mut siblings = [
                Some(mount_tmpfs(&current_task, &ns.root(), "a")),
                Some(mount_tmpfs(&current_task, &ns.root(), "b")),
            ];

            let root = ns.root();
            let mut visited: Vec<(u64, FsString)> = Vec::new();
            let mut detached_root = None;
            for_each_visible_mount(&root, &ns, &mut |mount, _parent, path| {
                visited.push((mount.id, path));
                if detached_root.is_none() && !Arc::ptr_eq(mount, &ns.root_mount) {
                    let other = siblings
                        .iter_mut()
                        .find(|slot| {
                            slot.as_ref().is_some_and(|n| {
                                !Arc::ptr_eq(n.mount_if_root().expect("sibling mount"), mount)
                            })
                        })
                        .and_then(Option::take)
                        .expect("sibling to detach");
                    other.clone().unmount(UnmountFlags::DETACH).expect("detach sibling");
                    detached_root = Some(other);
                }
                Ok(())
            })
            .expect("for_each_visible_mount");

            let detached_root = detached_root.expect("should have detached sibling submount");
            let detached_mount = detached_root.mount_if_root().expect("detached mount").clone();
            assert_eq!(visited.len(), 2);
            assert!(visited.iter().any(|(id, path)| *id == ns.root_mount.id && path == "/"));
            assert!(!visited.iter().any(|(id, _)| *id == detached_mount.id));
            assert!(
                detached_mount.mountpoint_locked(&current_task.kernel().mounts_lock()).is_none()
            );
            // Regression check: even when chrooted onto the detached mount itself,
            // `visible_parent_and_path` skips it instead of falling back to `mount.root()`.
            let detached_passive = super::PassiveNode::from_node(&detached_root)
                .expect("passive node for detached root");
            assert!(
                super::visible_parent_and_path(&detached_passive, &ns, &detached_mount).is_none()
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_for_each_visible_mount_omits_deleted_suffix_for_dead_mountpoint() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let mnt_fs = TmpFs::new_fs(&kernel);
            let ns = Namespace::new(root_fs);

            let backing = ns
                .root()
                .create_node(&current_task, "backing".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create backing");
            let mnt_dir = ns
                .root()
                .create_node(&current_task, "mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create mnt");
            mnt_dir
                .mount(WhatToMount::Fs(mnt_fs.clone()), MountpointFlags::empty())
                .expect("mount mnt_fs");
            let mnt_root = lookup(&current_task, &ns.root(), "mnt");
            let file = mnt_root
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");
            file.mount(WhatToMount::Bind(backing), MountpointFlags::empty())
                .expect("bind mount file");

            mnt_fs.root().remove_child("file".into(), None);
            assert!(file.entry.is_dead());
            assert!(file.entry.has_mounts());
            assert_eq!(
                file.path_from_root(Some(&ns.root())),
                PathWithReachability::Reachable("/mnt/file (deleted)".into())
            );

            let mut paths = Vec::new();
            for_each_visible_mount(&ns.root(), &ns, &mut |_mount, _parent, path| {
                paths.push(path);
                Ok(())
            })
            .expect("for_each_visible_mount");
            assert!(paths.iter().any(|p| p == "/mnt/file"), "paths={paths:?}");
            assert!(!paths.iter().any(|p| p == "/mnt/file (deleted)"), "paths={paths:?}");

            let mut mounts_buf = DynamicFileBuf::default();
            ProcMountsFileSource { root: ns.root(), namespace: Arc::clone(&ns) }
                .generate(&current_task, &mut mounts_buf)
                .expect("generate /proc/mounts");
            let mounts = String::from_utf8(Vec::from(mounts_buf)).expect("mounts utf8");
            assert!(
                mounts.lines().any(|line| line.split(' ').nth(1) == Some("/mnt/file")),
                "mounts={mounts}"
            );
            assert!(!mounts.contains("/mnt/file\\040(deleted)"), "mounts={mounts}");

            let mut mountinfo_buf = DynamicFileBuf::default();
            ProcMountinfoFile { root: ns.root(), namespace: Arc::clone(&ns) }
                .generate(&current_task, &mut mountinfo_buf)
                .expect("generate /proc/mountinfo");
            let mountinfo = String::from_utf8(Vec::from(mountinfo_buf)).expect("mountinfo utf8");
            assert!(
                mountinfo.lines().any(|line| line.split(' ').nth(4) == Some("/mnt/file")),
                "mountinfo={mountinfo}"
            );
            assert!(!mountinfo.contains("/mnt/file\\040(deleted)"), "mountinfo={mountinfo}");

            std::mem::drop(file);
            mnt_root.unmount(UnmountFlags::DETACH).expect("detach mnt");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_namespace_node_pins_mount_until_dropped() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let _mnt_dir = root_fs.root().create_dir(&current_task, "mnt".into()).unwrap();
            let ns = Namespace::new(root_fs);

            // Unmounting the namespace root fails with `EINVAL` when idle or with `MNT_DETACH`,
            // and `EBUSY` for non-lazy unmount when another `NamespaceNode` or submount holds a
            // reference.
            assert_eq!(ns.root().unmount(UnmountFlags::empty()), error!(EINVAL));
            assert_eq!(ns.root().unmount(UnmountFlags::DETACH), error!(EINVAL));
            {
                let root_pin = ns.root();
                assert_eq!(ns.root().unmount(UnmountFlags::empty()), error!(EBUSY));
                assert_eq!(ns.root().unmount(UnmountFlags::DETACH), error!(EINVAL));
                drop(root_pin);
            }

            let _ = mount_tmpfs(&current_task, &ns.root(), "mnt");
            assert_eq!(ns.root().unmount(UnmountFlags::empty()), error!(EBUSY));
            assert_eq!(ns.root().unmount(UnmountFlags::DETACH), error!(EINVAL));

            // Holding a `NamespaceNode` alone causes normal unmount to return `EBUSY`, while
            // dropping it allows normal unmount to succeed.
            let pinned = lookup(&current_task, &ns.root(), "mnt");
            assert_eq!(
                lookup(&current_task, &ns.root(), "mnt").unmount(UnmountFlags::empty()),
                error!(EBUSY)
            );
            drop(pinned);
            lookup(&current_task, &ns.root(), "mnt")
                .unmount(UnmountFlags::empty())
                .expect("unmount after dropping pinned NamespaceNode");

            // `MNT_DETACH` succeeds even while a `NamespaceNode` is still held.
            let pinned = mount_tmpfs(&current_task, &ns.root(), "mnt");
            lookup(&current_task, &ns.root(), "mnt")
                .unmount(UnmountFlags::DETACH)
                .expect("lazy unmount while NamespaceNode held");
            assert_eq!(pinned.unmount(UnmountFlags::empty()), error!(EINVAL));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_unmount_does_not_enter_overmount() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let _mnt_dir = root_fs.root().create_dir(&current_task, "mnt".into()).unwrap();
            let ns = Namespace::new(root_fs);

            let under_fs = TmpFs::new_fs(&kernel);
            let under_node =
                mount_at(&current_task, &ns.root(), "mnt", WhatToMount::Fs(under_fs.clone()));

            let over_fs = TmpFs::new_fs(&kernel);
            under_node.mount(WhatToMount::Fs(over_fs.clone()), MountpointFlags::empty()).unwrap();

            // `unmount` targets `under_node`'s mount directly rather than entering `over_fs`,
            // so it fails with `EBUSY` and leaves `over_fs` mounted.
            assert_eq!(under_node.unmount(UnmountFlags::empty()), error!(EBUSY));
            let top = lookup(&current_task, &ns.root(), "mnt");
            assert!(Arc::ptr_eq(&top.entry, over_fs.root()));

            top.unmount(UnmountFlags::empty()).expect("unmount over_fs");
            let exposed = lookup(&current_task, &ns.root(), "mnt");
            assert!(Arc::ptr_eq(&exposed.entry, under_fs.root()));
            exposed.unmount(UnmountFlags::empty()).expect("unmount under_fs");
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_path_from_root_and_is_descendant_of_do_not_pin_mounts() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let _a_dir = root_fs.root().create_dir(&current_task, "a".into()).unwrap();
            let ns = Namespace::new(root_fs);

            let a_node = mount_tmpfs(&current_task, &ns.root(), "a");
            a_node.entry.create_dir(&current_task, "b".into()).unwrap();
            let _ = mount_tmpfs(&current_task, &a_node, "b");
            let passive_a = super::PassiveNode::from_node(&a_node).unwrap();
            drop(a_node);
            assert_eq!(passive_a.mount.active_clients(), 0);

            let b_node = lookup(&current_task, &ns.root(), "a/b");
            assert_eq!(passive_a.mount.active_clients(), 0);

            // Seal `passive_a.mount` while running passive queries so any regression that
            // attempts to acquire an `ActiveMount` pin on it fails `try_from_mount` against the
            // sealed mount and panics deterministically.
            {
                let mounts_guard = kernel.mounts_lock();
                assert!(passive_a.mount.begin_unmount(&mounts_guard));
            }
            {
                let _unseal_a = scopeguard::guard((), |()| {
                    let mounts_guard = kernel.mounts_lock();
                    passive_a.mount.abort_unmount(&mounts_guard);
                });

                let root_node = ns.root();
                let fs_ctx = FsContext::new(ns.clone());
                assert!(b_node.is_descendant_of(&root_node));
                let super::PathWithReachability::Reachable(path) =
                    b_node.path_from_root(Some(&root_node))
                else {
                    panic!("expected reachable path");
                };
                assert_eq!(path, "/a/b");
                assert_eq!(b_node.path(&fs_ctx), "/a/b");

                let mut seen_a = false;
                let mut seen_b = false;
                for_each_visible_mount(&root_node, &ns, &mut |mount, _parent, path| {
                    if Arc::ptr_eq(mount, &passive_a.mount) {
                        assert_eq!(path, "/a");
                        seen_a = true;
                    } else if path == "/a/b" {
                        seen_b = true;
                    }
                    Ok(())
                })
                .expect("for_each_visible_mount");
                assert!(seen_a && seen_b);

                // Seal `passive_b.mount` as well and verify `PassiveNode` queries succeed without
                // pinning either mount.
                let passive_b = super::PassiveNode::from_node(&b_node).unwrap();
                let passive_root = super::PassiveNode::from_node(&root_node).unwrap();
                drop(b_node);
                {
                    let mounts_guard = kernel.mounts_lock();
                    assert!(passive_b.mount.begin_unmount(&mounts_guard));
                }
                let _unseal_b = scopeguard::guard((), |()| {
                    let mounts_guard = kernel.mounts_lock();
                    passive_b.mount.abort_unmount(&mounts_guard);
                });
                assert!(passive_b.is_descendant_of(&passive_root));
                let super::PathWithReachability::Reachable(path) =
                    passive_b.path_from_root(Some(&passive_root))
                else {
                    panic!("expected reachable path");
                };
                assert_eq!(path, "/a/b");
            }
            assert_eq!(passive_a.mount.active_clients(), 0);

            // Holding `FsContext::passive_root` must not increment the chroot mount's active pins.
            let fs_ctx = FsContext::new(ns.clone());
            let chroot_a = lookup(&current_task, &ns.root(), "a");
            fs_ctx.chroot(&current_task, chroot_a).unwrap();
            assert_eq!(passive_a.mount.active_clients(), 1);
            let passive_fs_root = fs_ctx.passive_root().expect("passive_root");
            assert_eq!(passive_a.mount.active_clients(), 1);
            drop(passive_fs_root);
            drop(fs_ctx);
            assert_eq!(passive_a.mount.active_clients(), 0);
        })
        .await;
    }

    #[::fuchsia::test]
    fn test_write_escaped_proc_mount_field() {
        let escape = |input: &[u8], kind: super::ProcMountFieldKind| -> Vec<u8> {
            let mut buf = super::DynamicFileBuf::default();
            super::write_escaped_proc_mount_field(&mut buf, input, kind);
            Vec::from(buf)
        };

        let plain = b"/plain/mount-path";
        assert_eq!(escape(plain, super::ProcMountFieldKind::PathOrOptions), plain);
        assert_eq!(escape(plain, super::ProcMountFieldKind::SourceOrType), plain);

        let special = b"/a b\tc\nd\\e#f\xff (deleted)";
        assert_eq!(
            escape(special, super::ProcMountFieldKind::PathOrOptions),
            b"/a\\040b\\011c\\012d\\134e#f\xff\\040(deleted)"
        );
        assert_eq!(
            escape(special, super::ProcMountFieldKind::SourceOrType),
            b"/a\\040b\\011c\\012d\\134e\\043f\xff\\040(deleted)"
        );
    }

    #[::fuchsia::test]
    async fn test_pivot_root_rejects_dead_current_root_mountpoint() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();

            let cur_mp = root.entry.create_dir(&current_task, "cur".into()).expect("create cur");
            let cur_root = mount_tmpfs(&current_task, &root, "cur");
            let new_mp =
                cur_root.entry.create_dir(&current_task, "new".into()).expect("create new");
            let new_root = mount_tmpfs(&current_task, &cur_root, "new");
            new_root.entry.create_dir(&current_task, "old".into()).expect("create old");
            let put_old = lookup(&current_task, &new_root, "old");

            // Simulate `current_root`'s mountpoint being marked dead before `Mounts::unmount`
            // detaches it: `pivot_root` fails with `ENOENT`, keeps both mounts attached, preserves
            // `cur_mp`'s existing `HAS_MOUNTS`, and clears `HAS_MOUNTS` on `put_old`.
            cur_mp.mark_dead_for_testing();
            assert_eq!(ns.pivot_root(&cur_root, &new_root, &put_old), error!(ENOENT));
            assert!(cur_mp.has_mounts());
            assert!(!put_old.entry.has_mounts());
            assert!(ns.root_mount.has_submount(&cur_mp));
            assert!(cur_root.mount_if_root().unwrap().has_submount(&new_mp));
            kernel.mounts.unmount(&cur_mp);
            assert!(!cur_mp.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mount_reservation_clears_or_preserves_has_mounts() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();

            let unmounted = root
                .create_node(&current_task, "unmounted".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create unmounted");
            let file = root
                .create_node(&current_task, "file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create file");

            // A failing mount on an unmounted entry clears `HAS_MOUNTS`.
            assert_eq!(
                unmounted.mount(WhatToMount::Bind(file), MountpointFlags::empty()),
                error!(ENOTDIR)
            );
            assert!(!unmounted.entry.has_mounts());

            // `IS_DEAD_DIR` on the underlying node (with `DirEntryFlags::IS_DEAD` and `IS_EVICTED`
            // clear) fails with `ENOENT`, clearing `HAS_MOUNTS` when unmounted and preserving it
            // when a mount is already registered.
            let mounted =
                root.entry.create_dir(&current_task, "mounted".into()).expect("create mounted");
            let _mounted_root = mount_tmpfs(&current_task, &root, "mounted");
            unmounted.entry.node.mark_dead_dir();
            mounted.node.mark_dead_dir();
            {
                let mounts_guard = kernel.mounts_lock();
                assert_eq!(
                    kernel.mounts.try_reserve_mount(&mounts_guard, &unmounted.entry).err(),
                    Some(errno!(ENOENT))
                );
                assert_eq!(
                    kernel.mounts.try_reserve_mount(&mounts_guard, &mounted).err(),
                    Some(errno!(ENOENT))
                );
            }
            assert!(!unmounted.entry.has_mounts());
            assert!(mounted.has_mounts());
            kernel.mounts.unmount(&mounted);
            assert!(!mounted.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mount_reservation_survives_unregister_and_overlap() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let root_fs = TmpFs::new_fs(&kernel);
            let ns1 = Namespace::new(Arc::clone(&root_fs));
            let ns2 = Namespace::new(root_fs);

            let dir = ns1.root().entry.create_dir(&current_task, "dir".into()).expect("create dir");

            // Deferred `Submount::drop` running while a reservation is held keeps `HAS_MOUNTS` set
            // until the reservation drops, then clears it unless a replacement mount was added.
            for register_replacement in [false, true] {
                let _ = mount_tmpfs(&current_task, &ns1.root(), "dir");
                let mut replacement_fs = register_replacement.then(|| TmpFs::new_fs(&kernel));
                {
                    let mounts_guard = kernel.mounts_lock();
                    let removed = ns1
                        .root_mount
                        .relations
                        .remove_submount(&mounts_guard, &PtrKey::from(&dir))
                        .expect("remove submount");
                    // Retain `mount` and `dir` so dropping `removed` only runs `unregister_mount`.
                    let _retained_mount = mounts_guard.retain(removed.mount());
                    let _retained_dir = mounts_guard.retain(&removed.dir);
                    let reservation =
                        kernel.mounts.try_reserve_mount(&mounts_guard, &dir).expect("reserve dir");
                    drop(removed);
                    assert!(!kernel.mounts.state.lock().mounts.contains_key(&PtrKey::from(&dir)));
                    assert!(dir.has_mounts());
                    if let Some(fs) = replacement_fs.take() {
                        ns2.root_mount
                            .create_submount(
                                &mounts_guard,
                                &dir,
                                WhatSubmount::New(WhatToMount::Fs(fs), MountpointFlags::empty()),
                            )
                            .expect("register replacement");
                    }
                    drop(reservation);
                    assert_eq!(dir.has_mounts(), register_replacement);
                }
                if register_replacement {
                    lookup(&current_task, &ns2.root(), "dir")
                        .unmount(UnmountFlags::empty())
                        .expect("unmount replacement");
                    assert!(!dir.has_mounts());
                }
            }

            // Overlapping reservations on the same entry keep `HAS_MOUNTS` set until the last drops.
            let mounts_guard = kernel.mounts_lock();
            let first = kernel.mounts.try_reserve_mount(&mounts_guard, &dir).expect("first");
            let second = kernel.mounts.try_reserve_mount(&mounts_guard, &dir).expect("second");
            drop(first);
            assert!(dir.has_mounts());
            drop(second);
            assert!(!dir.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_concurrent_removal_or_eviction_waits_for_reserved_mount() {
        #[derive(Clone, Copy)]
        enum RemovalKind {
            Unlink,
            Evict,
        }

        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            for (kind, register_submount) in [
                (RemovalKind::Unlink, /* register_submount = */ true),
                (RemovalKind::Unlink, /* register_submount = */ false),
                (RemovalKind::Evict, /* register_submount = */ true),
            ] {
                let ns = Namespace::new(TmpFs::new_fs(&kernel));
                let root = ns.root();
                root.entry.create_dir(&current_task, "parent".into()).expect("create parent");
                let parent_fs = TmpFs::new_fs(&kernel);
                let parent = mount_at(
                    &current_task,
                    &root,
                    "parent",
                    WhatToMount::Fs(Arc::clone(&parent_fs)),
                );
                let parent_mount = Arc::clone(parent.mount.as_ref().expect("parent mount"));
                let dir_entry =
                    parent.entry.create_dir(&current_task, "target".into()).expect("create target");

                let other_parent = Namespace::new(parent_fs).root();
                let parent_entry = Arc::clone(&parent.entry);
                let worker_entry = Arc::clone(&dir_entry);
                let ready = Arc::new(Barrier::new(2));
                let finished = Arc::new(AtomicBool::new(false));
                let (thread_tx, thread_rx) = std::sync::mpsc::sync_channel(1);
                let ready_worker = Arc::clone(&ready);
                let finished_worker = Arc::clone(&finished);

                let (done, req) = SpawnRequestBuilder::new()
                    .with_sync_closure(move |task: &CurrentTask| {
                        let worker_thread = fuchsia_runtime::with_thread_self(|thread| {
                            thread.duplicate_handle(zx::Rights::INSPECT)
                        })
                        .expect("duplicate worker thread");
                        thread_tx.send(worker_thread).expect("send worker thread");
                        ready_worker.wait();
                        match kind {
                            RemovalKind::Unlink => other_parent
                                .unlink(
                                    task,
                                    "target".into(),
                                    UnlinkKind::Directory,
                                    DirectoryMode::AllowAny,
                                )
                                .expect("concurrent unlink"),
                            RemovalKind::Evict => parent_entry.evict_matching_child(
                                "target".into(),
                                worker_entry,
                                &task.kernel().mounts,
                            ),
                        }
                        finished_worker.store(true, Ordering::Release);
                    })
                    .build_with_sync_result();
                kernel.kthreads.spawner().spawn_from_request(req);

                let worker_thread = thread_rx.recv().expect("receive worker thread");
                let mut maybe_sub_fs = register_submount.then(|| TmpFs::new_fs(&kernel));
                let weak_sub_fs = maybe_sub_fs.as_ref().map(Arc::downgrade);
                {
                    let mounts_guard = kernel.mounts_lock();
                    let reservation = kernel
                        .mounts
                        .try_reserve_mount(&mounts_guard, &dir_entry)
                        .expect("reserve target");
                    assert!(dir_entry.has_mounts());
                    ready.wait();

                    // Wait until the worker raises `IS_DEAD` or `IS_EVICTED` first (so the poll
                    // cannot observe the barrier's own futex), then wait until it blocks on
                    // `mounts_lock` or finishes.
                    while !match kind {
                        RemovalKind::Unlink => dir_entry.is_dead(),
                        RemovalKind::Evict => dir_entry.is_evicted(),
                    } {
                        assert!(
                            !finished.load(Ordering::Acquire),
                            "removal completed while reservation held mounts_lock"
                        );
                        std::thread::yield_now();
                    }
                    while !finished.load(Ordering::Acquire)
                        && worker_thread.info().expect("worker thread info").state
                            != zx::ThreadState::Blocked(zx::ThreadBlockType::Futex)
                    {
                        std::thread::yield_now();
                    }
                    assert!(
                        !finished.load(Ordering::Acquire),
                        "removal completed while reservation held mounts_lock"
                    );

                    if let Some(fs) = maybe_sub_fs.take() {
                        parent_mount
                            .create_submount(
                                &mounts_guard,
                                &dir_entry,
                                WhatSubmount::New(WhatToMount::Fs(fs), MountpointFlags::empty()),
                            )
                            .expect("create submount");
                    }
                    assert!(
                        !finished.load(Ordering::Acquire),
                        "removal bypassed mounts_lock before mount finished"
                    );
                    drop(reservation);
                }

                done().expect("removal worker task");
                assert!(!dir_entry.has_mounts());
                assert!(!parent_mount.has_submount(&dir_entry));
                assert!(!kernel.mounts.state.lock().mounts.contains_key(&PtrKey::from(&dir_entry)));
                assert!(kernel.mounts.state.lock().reserved.is_empty());
                drop(dir_entry);
                current_task.trigger_delayed_releaser();
                assert!(weak_sub_fs.is_none_or(|weak| weak.upgrade().is_none()));
                assert_eq!(parent.unmount(UnmountFlags::empty()), Ok(()));
            }
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mounts_unmount_skips_remounted_stale_entry() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();
            let src = root.entry.create_dir(&current_task, "src".into()).expect("create src");
            let dst = root.entry.create_dir(&current_task, "dst".into()).expect("create dst");
            let _ = mount_tmpfs(&current_task, &root, "src");

            // Keep `old_submount` alive past `mounts_guard` drop to simulate a deferred
            // `Submount::drop` after moving the mount from `src` to `dst`.
            let old_submount = {
                let mounts_guard = kernel.mounts_lock();
                let old_submount = ns
                    .root_mount
                    .relations
                    .remove_submount(&mounts_guard, &PtrKey::from(&src))
                    .expect("remove submount");
                ns.root_mount.add_submount_internal(
                    &mounts_guard,
                    &dst,
                    Arc::clone(old_submount.mount()),
                );
                old_submount
            };

            kernel.mounts.unmount(&src);
            assert!(!src.has_mounts());
            assert!(ns.root_mount.has_submount(&dst));
            assert!(dst.has_mounts());

            drop(old_submount);
            assert!(ns.root_mount.has_submount(&dst));
            assert!(dst.has_mounts());
            lookup(&current_task, &root, "dst")
                .unmount(UnmountFlags::empty())
                .expect("unmount dst");
            assert!(!dst.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_deferred_submount_unregister_ignores_missing_entry() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let ns = Namespace::new(TmpFs::new_fs(&kernel));
            let root = ns.root();
            let dir = root.entry.create_dir(&current_task, "dir".into()).expect("create dir");
            let _ = mount_tmpfs(&current_task, &root, "dir");
            let replacement_ns = Namespace::new(TmpFs::new_fs(&kernel));

            let old_submount = {
                let mounts_guard = kernel.mounts_lock();
                ns.root_mount
                    .relations
                    .remove_submount(&mounts_guard, &PtrKey::from(&dir))
                    .expect("remove submount")
            };

            // Remove `dir`'s mount-table entry and register another mount before `old_submount`
            // drops and calls `unregister_mount` for the original mount pointer.
            kernel.mounts.unmount(&dir);
            let new_submount =
                kernel.mounts.register_mount(&dir, Arc::clone(&replacement_ns.root_mount));
            drop(old_submount);
            assert!(dir.has_mounts());
            assert_eq!(
                kernel
                    .mounts
                    .state
                    .lock()
                    .mounts
                    .get(&PtrKey::from(&dir))
                    .expect("dir mount entry")
                    .len(),
                1
            );

            drop(new_submount);
            assert!(!dir.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_bind_socket_rejects_invalid_sockets_without_creating_nodes() {
        struct CountingMknodDirNode {
            mknod_count: Arc<AtomicUsize>,
        }

        impl FsNodeOps for CountingMknodDirNode {
            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOSYS)
            }

            fn lookup(
                &self,
                _entry: &DirEntry,
                _current_task: &CurrentTask,
                _name: &FsStr,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOENT)
            }

            fn mknod(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _mode: super::FileMode,
                _dev: DeviceId,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                self.mknod_count.fetch_add(1, Ordering::SeqCst);
                error!(ENOSYS)
            }

            fn mkdir(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _mode: super::FileMode,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn create_symlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _target: &FsStr,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn unlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _child: &FsNodeHandle,
            ) -> Result<(), Errno> {
                error!(ENOSYS)
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let mknod_count = Arc::new(AtomicUsize::new(0));
            let counting_fs = create_testfs(current_task.kernel());
            let counting_dir = create_namespace_node_for_testing(
                &counting_fs,
                CountingMknodDirNode { mknod_count: mknod_count.clone() },
            );

            let tmp_fs = TmpFs::new_fs(current_task.kernel());
            tmp_fs
                .root()
                .create_dir(&current_task, "bind_validation_dir".into())
                .expect("create tmp subdir");
            let tmp_ns = Namespace::new(tmp_fs);
            let tmp_root = tmp_ns.root();
            let tmp_subdir = lookup(&current_task, &tmp_root, "bind_validation_dir");

            let non_unix_socket = Socket::new(
                &current_task,
                SocketDomain::Netlink,
                SocketType::Datagram,
                SocketProtocol::from_raw(starnix_uapi::NETLINK_KOBJECT_UEVENT),
                /* kernel_private = */ false,
            )
            .expect("create netlink socket");

            let already_bound_socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create bound unix socket");
            let _bound = tmp_root
                .bind_socket(
                    &current_task,
                    "already_bound_sock".into(),
                    already_bound_socket.clone(),
                    SocketAddress::Unix("already_bound_sock".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("initial bind should succeed");

            let unbound_socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create unbound unix socket");

            let failure_cases = [
                // Non-UNIX sockets are rejected with ENOTSUP before lookup/mknod, even when the
                // target path already exists.
                (&counting_dir, "non_unix", &non_unix_socket, errno!(ENOTSUP)),
                (&tmp_subdir, "non_unix", &non_unix_socket, errno!(ENOTSUP)),
                (&tmp_root, "already_bound_sock", &non_unix_socket, errno!(ENOTSUP)),
                // Already-bound UNIX sockets are rejected with EINVAL before mknod on missing
                // paths, while still returning EEXIST when targeting an existing path.
                (&counting_dir, "rebind", &already_bound_socket, errno!(EINVAL)),
                (&tmp_subdir, "rebind", &already_bound_socket, errno!(EINVAL)),
                (&tmp_root, "already_bound_sock", &already_bound_socket, errno!(EEXIST)),
                // Binding an unbound UNIX socket to an existing path fails with EEXIST and leaves
                // it unbound for later binds.
                (&tmp_root, "already_bound_sock", &unbound_socket, errno!(EEXIST)),
            ];
            for (dir, name, socket, expected_errno) in failure_cases {
                assert_eq!(
                    dir.bind_socket(
                        &current_task,
                        name.into(),
                        socket.clone(),
                        SocketAddress::Unix(name.into()),
                        mode!(IFSOCK, 0o777),
                    )
                    .expect_err("bind_socket should fail"),
                    expected_errno,
                    "unexpected errno for {name}"
                );
            }

            assert_eq!(mknod_count.load(Ordering::SeqCst), 0);
            for name in ["non_unix", "rebind"] {
                assert_eq!(
                    counting_dir
                        .lookup_child(&current_task, &mut LookupContext::default(), name.into())
                        .expect_err("counting dir should remain empty"),
                    errno!(ENOENT)
                );
                assert_eq!(
                    tmp_subdir
                        .lookup_child(&current_task, &mut LookupContext::default(), name.into())
                        .expect_err("tmp subdir should remain empty"),
                    errno!(ENOENT)
                );
            }

            // While an active bind reservation is held, concurrent `bind_socket` calls on the same
            // socket fail with EINVAL without calling `mknod`, and dropping the reservation lets
            // the socket proceed.
            let unbound_unix = unbound_socket.downcast_socket::<UnixSocket>().expect("unix socket");
            let reservation =
                unbound_unix.reserve_bind(&unbound_socket).expect("reserve should succeed");
            assert_eq!(
                counting_dir
                    .bind_socket(
                        &current_task,
                        "during_reservation".into(),
                        unbound_socket.clone(),
                        SocketAddress::Unix("during_reservation".into()),
                        mode!(IFSOCK, 0o777),
                    )
                    .expect_err("concurrent bind_socket during reservation should fail"),
                errno!(EINVAL)
            );
            assert_eq!(mknod_count.load(Ordering::SeqCst), 0);
            std::mem::drop(reservation);

            // A `mknod` failure after acquiring the reservation also releases it so subsequent valid
            // binds still succeed.
            assert_eq!(
                counting_dir
                    .bind_socket(
                        &current_task,
                        "mknod_fails".into(),
                        unbound_socket.clone(),
                        SocketAddress::Unix("mknod_fails".into()),
                        mode!(IFSOCK, 0o777),
                    )
                    .expect_err("mknod failure should propagate"),
                errno!(ENOSYS)
            );
            assert_eq!(mknod_count.load(Ordering::SeqCst), 1);

            // Confirm permission checks precede the already-bound EINVAL check without calling
            // `mknod` (returns EACCES for an unprivileged caller on a 0o555 directory).
            let ro_counting_root_node = create_fs_node_for_testing(
                &counting_fs,
                CountingMknodDirNode { mknod_count: mknod_count.clone() },
            );
            ro_counting_root_node.update_info(|info| info.mode = mode!(IFDIR, 0o555));
            let ro_counting_dir =
                NamespaceNode::new_anonymous(DirEntry::new_unrooted(ro_counting_root_node));
            let tmp_ro_subdir = tmp_root
                .create_node(
                    &current_task,
                    "ro_bind_dir".into(),
                    mode!(IFDIR, 0o555),
                    DeviceId::NONE,
                )
                .expect("create read-only tmp subdir");
            tmp_ro_subdir.entry.node.update_info(|info| info.mode = mode!(IFDIR, 0o555));

            let unprivileged_creds = Credentials::with_ids(1000, 1000).into();
            current_task.override_creds(unprivileged_creds, || {
                for (dir, name, socket) in [
                    (&ro_counting_dir, "ro_rebind", &already_bound_socket),
                    (&tmp_ro_subdir, "ro_rebind", &already_bound_socket),
                    (&ro_counting_dir, "ro_unbound", &unbound_socket),
                    (&tmp_ro_subdir, "ro_unbound", &unbound_socket),
                ] {
                    assert_eq!(
                        dir.bind_socket(
                            &current_task,
                            name.into(),
                            socket.clone(),
                            SocketAddress::Unix(name.into()),
                            mode!(IFSOCK, 0o777),
                        )
                        .expect_err("bind into read-only directory should fail"),
                        errno!(EACCES),
                        "unexpected errno for read-only {name}"
                    );
                }
            });
            assert_eq!(mknod_count.load(Ordering::SeqCst), 1);

            // Confirm TmpFs directory child count remained zero so `rmdir` succeeds.
            std::mem::drop(tmp_subdir);
            std::mem::drop(tmp_ro_subdir);
            for dir_name in ["bind_validation_dir", "ro_bind_dir"] {
                tmp_root
                    .unlink(
                        &current_task,
                        dir_name.into(),
                        UnlinkKind::Directory,
                        DirectoryMode::AllowAny,
                    )
                    .expect("empty tmp subdir should be removable with rmdir");
            }

            let fresh_bound = tmp_root
                .bind_socket(
                    &current_task,
                    "fresh_after_failed_binds".into(),
                    unbound_socket.clone(),
                    SocketAddress::Unix("fresh_after_failed_binds".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("unbound socket should bind after failed binds");
            assert!(Arc::ptr_eq(
                fresh_bound.entry.node.bound_socket().expect("fresh node should be bound"),
                &unbound_socket,
            ));

            non_unix_socket.close(&current_task);
            already_bound_socket.close(&current_task);
            unbound_socket.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_bind_socket_recursive_fs_lock_ordering() {
        struct RecursiveSocketFs;
        impl FileSystemOps for RecursiveSocketFs {
            fn statfs(
                &self,
                _fs: &FileSystem,
                _current_task: &CurrentTask,
            ) -> Result<statfs, Errno> {
                Ok(default_statfs(0))
            }

            fn name(&self) -> &'static FsStr {
                "recursive_socket_fs".into()
            }

            fn fs_lockdep_type(&self) -> FsLockDepType {
                FsLockDepType::Recursive
            }
        }

        struct RecursiveSocketNode;
        impl FsNodeOps for RecursiveSocketNode {
            fs_node_impl_not_dir!();

            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENXIO)
            }
        }

        struct RecursiveDirNode;
        impl FsNodeOps for RecursiveDirNode {
            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOSYS)
            }

            fn lookup(
                &self,
                _entry: &DirEntry,
                _current_task: &CurrentTask,
                _name: &FsStr,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOENT)
            }

            fn mknod(
                &self,
                node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                mode: super::FileMode,
                _dev: DeviceId,
                owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                Ok(node.fs().create_node_and_allocate_node_id(
                    RecursiveSocketNode,
                    FsNodeInfo::new(mode, owner),
                ))
            }

            fn mkdir(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _mode: super::FileMode,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn create_symlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _target: &FsStr,
                _owner: FsCred,
            ) -> Result<FsNodeHandle, Errno> {
                error!(ENOSYS)
            }

            fn unlink(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _child: &FsNodeHandle,
            ) -> Result<(), Errno> {
                Ok(())
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                RecursiveSocketFs,
                FileSystemOptions::default(),
            )
            .expect("create recursive socket fs");
            let root_node = fs.create_node_and_allocate_node_id(
                RecursiveDirNode,
                FsNodeInfo::new(mode!(IFDIR, 0o777), FsCred::root()),
            );
            let root_dir = NamespaceNode::new_anonymous(DirEntry::new(root_node, None, "".into()));

            let server_socket = Socket::new(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create server unix socket");
            let client_file = SocketFile::new_socket(
                &current_task,
                SocketDomain::Unix,
                SocketType::Stream,
                OpenFlags::RDWR,
                SocketProtocol::default(),
                /* kernel_private = */ false,
            )
            .expect("create client unix socket");

            // Binding on an `FsLockDepType::Recursive` filesystem acquires `UnixSocketInnerLock`
            // while holding `DirEntryChildrenRecursiveLevel`.
            let bound_node = root_dir
                .bind_socket(
                    &current_task,
                    "recursive_sock".into(),
                    server_socket.clone(),
                    SocketAddress::Unix("recursive_sock".into()),
                    mode!(IFSOCK, 0o777),
                )
                .expect("bind on recursive fs should succeed");
            assert!(Arc::ptr_eq(
                bound_node.entry.node.bound_socket().expect("recursive node should be bound"),
                &server_socket,
            ));

            // Rebinding an already-bound socket on the recursive filesystem also exercises
            // `DirEntryChildrenRecursiveLevel => UnixSocketInnerLock` on the rejection path.
            assert_eq!(
                root_dir
                    .bind_socket(
                        &current_task,
                        "rebind_sock".into(),
                        server_socket.clone(),
                        SocketAddress::Unix("rebind_sock".into()),
                        mode!(IFSOCK, 0o777),
                    )
                    .expect_err("rebind on recursive fs must fail"),
                errno!(EINVAL)
            );

            server_socket.listen(&current_task, 1).expect("listen on recursive socket");
            let looked_up = root_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "recursive_sock".into())
                .expect("lookup bound recursive socket");
            let target_socket =
                looked_up.entry.node.bound_socket().expect("looked up node bound").clone();
            client_file
                .downcast_file::<SocketFile>()
                .expect("client socket file")
                .connect(&current_task, SocketPeer::Handle(target_socket))
                .expect("connect to bound socket on recursive fs");
            let accepted =
                server_socket.accept(&current_task).expect("accept recursive client connection");

            accepted.close(&current_task);
            std::mem::drop(client_file);
            server_socket.close(&current_task);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_mount_drop_unregisters_submount_heap_keys_from_peer_group() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let parent = super::Mount::new(TmpFs::new_fs(&kernel), MountpointFlags::empty());
            let sub_dir = parent
                .root()
                .create_node(&current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .unwrap();
            let child = super::Mount::new(TmpFs::new_fs(&kernel), MountpointFlags::empty());
            let child_sub_dir = child
                .root()
                .create_node(&current_task, "nested".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .unwrap();
            let grandchild = super::Mount::new(TmpFs::new_fs(&kernel), MountpointFlags::empty());
            let peer_ref = super::Mount::new(TmpFs::new_fs(&kernel), MountpointFlags::empty());

            let group = {
                let mounts_guard = kernel.mounts_lock();
                child.make_shared(&mounts_guard);
                let group = child.peer_group().unwrap();
                grandchild.set_peer_group(&mounts_guard, Arc::clone(&group));
                peer_ref.set_peer_group(&mounts_guard, Arc::clone(&group));
                child.add_submount_internal_unchecked(
                    &mounts_guard,
                    &child_sub_dir.entry,
                    grandchild,
                );
                parent.add_submount_internal_unchecked(&mounts_guard, &sub_dir.entry, child);
                group
            };

            drop(child_sub_dir);
            drop(sub_dir);
            drop(parent);
            current_task.trigger_delayed_releaser();

            let scope = starnix_rcu::RcuReadScope::new();
            let live_ptrs: Vec<PtrKey<super::Mount>> =
                group.mounts.keys(&scope).map(|w| Weak::as_ptr(&w.0).into()).collect();
            assert_eq!(live_ptrs, vec![PtrKey::from(&peer_ref)]);
        })
        .await;
    }
}
