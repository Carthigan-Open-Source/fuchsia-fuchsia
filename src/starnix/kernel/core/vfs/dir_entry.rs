// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::security;
use crate::task::{CurrentTask, register_delayed_call};
use crate::vfs::{
    CheckAccessReason, DirectoryMode, FileHandle, FileObject, FileSystemHandle,
    FileSystemRenameToken, FsLockDepType, FsNode, FsNodeAttrFlags, FsNodeHandle, FsNodeInfo,
    FsNodeLinkBehavior, FsStr, FsString, FscryptNodePolicy, LookupVec, MountInfo, MountWriteGuard,
    Mounts, NamespaceNode, PathBuilder, UnlinkKind, inotify_hook, path,
};
use atomic_bitflags::atomic_bitflags;
use bitflags::bitflags;
use flyweights::FlyByteStr;
use fuchsia_rcu::{RcuArc, RcuReadScope};
use fuchsia_sync::ResetDependencies;
use fxfs_unicode::{CasefoldStr, utf8_bytes};
use smallvec::SmallVec;
use starnix_rcu::RcuString;
use starnix_sync::{
    DirEntryChildrenLevel, DirEntryChildrenRecursiveLevel, DynamicLockDepRwLock,
    FuseDirEntryChildrenLevel, LockDepGuard, LockDepReadGuard, LockDepWriteGuard, allow_subclass,
};
use starnix_uapi::as_any::AsAny;
use starnix_uapi::auth::CAP_FOWNER;
use starnix_uapi::errors::{EEXIST, ENOENT, Errno};
use starnix_uapi::file_mode::{Access, FileMode};
use starnix_uapi::inotify_mask::InotifyMask;
use starnix_uapi::open_flags::OpenFlags;
use starnix_uapi::{NAME_MAX, RENAME_EXCHANGE, RENAME_NOREPLACE, RENAME_WHITEOUT, error};
use std::collections::BTreeMap;
use std::fmt;
use std::ops::{Deref, DerefMut, RangeBounds};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Weak};

bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
    pub struct RenameFlags: u32 {
        // Exchange the entries.
        const EXCHANGE = RENAME_EXCHANGE;

        // Don't overwrite an existing DirEntry.
        const NOREPLACE = RENAME_NOREPLACE;

        // Create a "whiteout" object to replace the file.
        const WHITEOUT = RENAME_WHITEOUT;

        // Allow replacing any file with a directory. This is an internal flag used only
        // internally inside Starnix for OverlayFS.
        const REPLACE_ANY = 1 << 31;

        // Internal flags that cannot be passed to `sys_rename()`
        const INTERNAL = Self::REPLACE_ANY.bits();
    }
}

/// Outcome of [`DirEntryOps::revalidate`] for a cached [`DirEntry`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RevalidateResult {
    /// The cached entry is still valid.
    Valid,
    /// Evict the entry and any cached descendants from parent and filesystem caches (and detach
    /// any mounts on them) without marking them `IS_DEAD` or firing deletion notifications.
    Evict,
    /// Destroy the entry, removing it from caches, marking it `IS_DEAD`, detaching any mounts on
    /// it, and firing deletion notifications.
    Destroy,
}

pub trait DirEntryOps: Send + Sync + AsAny + 'static {
    /// Revalidate the [`DirEntry`], if needed.
    ///
    /// Most filesystems don't need to do any revalidations because they are "local"
    /// and all changes to nodes go through the kernel. However some filesystems
    /// allow changes to happen through other means (e.g. NFS, FUSE) and these
    /// filesystems need a way to let the kernel know it may need to refresh its
    /// cached metadata. This method provides that hook for such filesystems.
    ///
    /// For more details, see:
    ///  - https://www.halolinux.us/kernel-reference/the-dentry-cache.html
    ///  - https://www.kernel.org/doc/html/latest/filesystems/path-lookup.html#revalidation-and-automounts
    ///  - https://lwn.net/Articles/649115/
    ///  - https://www.infradead.org/~mchehab/kernel_docs/filesystems/path-walking.html
    ///
    /// Returns a [`RevalidateResult`] indicating whether the cached `DirEntry` is still valid,
    /// should be evicted from caches, or should be destroyed, or an error.
    fn revalidate(&self, _: &CurrentTask, _: &DirEntry) -> Result<RevalidateResult, Errno> {
        Ok(RevalidateResult::Valid)
    }
}

atomic_bitflags! {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    struct DirEntryFlags: u8 {
        /// Whether this directory entry has been removed from the tree.
        const IS_DEAD = 1 << 0;

        /// Whether the entry has filesystems mounted on top of it or an in-flight mount
        /// reservation holding `Kernel::mounts_lock`.
        const HAS_MOUNTS = 1 << 1;

        /// Whether the entry has been used since it was inserted into the dentry cache of its
        /// file system, or since that cache last gave it a second chance. Set by
        /// `DirEntry::record_dcache_use` and cleared by `FileSystem::purge_old_entries` and
        /// `FileSystem::forget_dir_entry_uses`.
        const DCACHE_REFERENCED = 1 << 2;

        /// Whether this entry was looked up or created while its parent directory was locked
        /// (i.e. using an fscrypt no-key name) rather than a plaintext name. Such entries are
        /// never inserted into their parent's `children` cache and cannot be renamed or unlinked
        /// once the parent's encryption key is added. Once unlocked, an unspliced `NO_KEY`
        /// directory may cache plaintext children; they stay valid when it is later spliced in
        /// place.
        const NO_KEY = 1 << 3;

        /// Conservative flag indicating that this entry's parent `DirEntry` may belong to a
        /// different `FileSystem` than `self.node` (for example, direct children of a `LayeredFs`
        /// root). May remain set spuriously after the parent is cleared, but is never clear while
        /// the parent is on another filesystem.
        const CROSS_FS_PARENT = 1 << 4;

        /// Whether this entry has been evicted from parent and filesystem caches without being
        /// marked `IS_DEAD`. Evicted entries remain usable through existing open descriptors,
        /// but cannot be mounted on and do not cache children, register descendants in the
        /// filesystem dentry cache, or populate `canonical_dir_entry` unless reparented into a
        /// live parent via `rename`.
        const IS_EVICTED = 1 << 5;

        /// Whether this directory's cached child entries use casefolded keys.
        ///
        /// Mutated only while holding `DirEntry::children`'s write lock so readers and writers
        /// holding the `children` lock always observe a consistent key representation.
        const CASEFOLD = 1 << 6;
    }
}

pub struct DefaultDirEntryOps;

impl DirEntryOps for DefaultDirEntryOps {}

/// An entry in a directory.
///
/// This structure assigns a name to an FsNode in a given file system. An
/// FsNode might have multiple directory entries, for example if there are more
/// than one hard link to the same FsNode. In those cases, each hard link will
/// have a different parent and a different local_name because each hard link
/// has its own DirEntry object.
///
/// A directory cannot have more than one hard link, which means there is a
/// single DirEntry for each Directory FsNode. That invariant lets us store the
/// children for a directory in the DirEntry rather than in the FsNode.
pub struct DirEntry {
    /// The FsNode referenced by this DirEntry.
    ///
    /// A given FsNode can be referenced by multiple DirEntry objects, for
    /// example if there are multiple hard links to a given FsNode.
    pub node: FsNodeHandle,

    /// The [`DirEntryOps`] for this `DirEntry`.
    ///
    /// The `DirEntryOps` are implemented by the individual file systems to provide
    /// specific behaviours for this `DirEntry`.
    ops: Box<dyn DirEntryOps>,

    /// The parent DirEntry.
    ///
    /// The DirEntry tree has strong references from child-to-parent and weak
    /// references from parent-to-child. This design ensures that the parent
    /// chain is always populated in the cache, but some children might be
    /// missing from the cache.
    parent: RcuArc<DirEntry>,

    /// The [`DirEntryFlags`] for this `DirEntry`.
    flags: AtomicDirEntryFlags,

    /// The name that this parent calls this child.
    ///
    /// This name might not be reflected in the full path in the namespace that
    /// contains this DirEntry. For example, this DirEntry might be the root of
    /// a chroot.
    ///
    /// Most callers that want to work with names for DirEntries should use the
    /// NamespaceNodes.
    local_name: RcuString,

    /// A partial cache of the children of this DirEntry.
    ///
    /// DirEntries are added to this cache when they are looked up and removed
    /// when they are no longer referenced.
    ///
    // FIXME(b/379929394): The lock ordering here assumes parent-to-child lock acquisition, which
    // a number of algorithms in the DirEntry operations also assume. This assumption can be broken
    // by the rename operation, which can move nodes around the hierarchy. See the referenced bug
    // for more details, the current mitigations, and potentials for long-term solutions.
    children: DynamicLockDepRwLock<DirEntryChildren>,
}

/// Canonical live directory entry for a directory [`FsNode`], along with its parent.
#[derive(Default)]
pub(crate) struct CanonicalDirEntry {
    pub parent: Weak<DirEntry>,
    pub entry: Weak<DirEntry>,
}

pub type DirEntryHandle = Arc<DirEntry>;

impl DirEntry {
    #[allow(clippy::let_and_return)]
    pub fn new_uncached(
        node: FsNodeHandle,
        parent: Option<DirEntryHandle>,
        local_name: FsString,
    ) -> DirEntryHandle {
        let ops = parent
            .as_ref()
            .and_then(|parent| parent.node.create_child_dir_entry_ops())
            .unwrap_or_else(|| node.create_dir_entry_ops());
        let fs_lockdep_type = node.fs().fs_lockdep_type();
        let mut flags = DirEntryFlags::empty();
        if node.info().casefold {
            flags |= DirEntryFlags::CASEFOLD;
        }
        if parent.as_ref().is_some_and(|parent| !node.same_fs(&parent.node)) {
            flags |= DirEntryFlags::CROSS_FS_PARENT;
        }
        let initial_children = DirEntryChildren::default();
        let result = Arc::new(DirEntry {
            node,
            ops,
            parent: RcuArc::new(parent),
            flags: flags.into(),
            local_name: local_name.into(),
            children: match fs_lockdep_type {
                FsLockDepType::Normal => {
                    DynamicLockDepRwLock::new::<DirEntryChildrenLevel>(initial_children)
                }
                FsLockDepType::Recursive => {
                    DynamicLockDepRwLock::new::<DirEntryChildrenRecursiveLevel>(initial_children)
                }
                FsLockDepType::Fuse => {
                    DynamicLockDepRwLock::new::<FuseDirEntryChildrenLevel>(initial_children)
                }
            },
        });
        #[cfg(any(test, debug_assertions))]
        {
            // Taking this lock tells the lock tracing system about the parent/child ordering
            // relation.
            let _token = allow_subclass();
            let _l1 = result.children.read();
        }
        result
    }

    pub fn new(
        node: FsNodeHandle,
        parent: Option<DirEntryHandle>,
        local_name: FsString,
    ) -> DirEntryHandle {
        let result = Self::new_uncached(node, parent, local_name);
        result.node.fs().did_create_dir_entry(&result);
        result
    }

    /// Returns a new DirEntry for the given `node` without parent. The entry has no local name and
    /// is not cached.
    pub fn new_unrooted(node: FsNodeHandle) -> DirEntryHandle {
        Self::new_uncached(node, None, FsString::default())
    }

    /// Returns a new `DirEntry` that is ready marked as having been deleted.
    pub fn new_deleted(
        node: FsNodeHandle,
        parent: Option<DirEntryHandle>,
        local_name: FsString,
    ) -> DirEntryHandle {
        let entry = DirEntry::new_uncached(node, parent, local_name);
        entry.raise_flags(DirEntryFlags::IS_DEAD);
        entry
    }

    /// Returns a file handle to this entry, associated with an anonymous namespace.
    pub fn open_anonymous(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        flags: OpenFlags,
    ) -> Result<FileHandle, Errno> {
        // Acquire a filesystem-level writer reservation before `create_file_ops` for writable
        // non-special opens so anonymous backing files (such as OverlayFS upper-layer files)
        // hold a writer count on the superblock without bumping any per-mount counter.
        let mount_write_guard = if flags.can_write() && !self.node.is_special() {
            Some(MountWriteGuard::try_new_for_filesystem(self.node.fs())?)
        } else {
            None
        };
        let write_guard = self.node.create_write_guard_for_open(flags)?;
        let ops = self.node.create_file_ops(current_task, flags)?;
        FileObject::new_with_write_guard(
            current_task,
            ops,
            NamespaceNode::new_anonymous(self.clone()),
            flags,
            write_guard,
            mount_write_guard,
        )
    }

    fn read_children(&self) -> DirEntryChildrenReadGuard<'_> {
        let children = self.children.read();
        let casefold = self.is_casefold(&children);
        DirEntryChildrenGuard::new(children, casefold)
    }

    fn write_children(&self) -> DirEntryChildrenWriteGuard<'_> {
        let children = self.children.write();
        let casefold = self.is_casefold(&children);
        DirEntryChildrenGuard::new(children, casefold)
    }

    fn lock_children<'a>(self: &'a DirEntryHandle) -> DirEntryLockedChildren<'a> {
        DirEntryLockedChildren::new(self, self.children.write())
    }

    /// Clears `children` and updates `DirEntryFlags::CASEFOLD` while holding `children`'s write
    /// lock.
    fn set_casefold_locked(
        &self,
        children: &mut LockDepWriteGuard<'_, DirEntryChildren>,
        casefold: bool,
    ) {
        children.clear();
        if casefold {
            self.flags.fetch_or(DirEntryFlags::CASEFOLD, Ordering::AcqRel);
        } else {
            self.flags.fetch_and(!DirEntryFlags::CASEFOLD, Ordering::AcqRel);
        }
    }

    /// Sets whether this directory is casefolded.
    ///
    /// # Errors
    ///
    /// * [`EPERM`]: If the caller neither owns the inode nor has `CAP_FOWNER`.
    /// * [`ENOTDIR`]: If this entry is not a directory.
    /// * [`ENOTSUP`]: If enabling casefolding on a filesystem without casefold support.
    /// * [`ENOTEMPTY`]: If the directory is not empty.
    /// * Propagates errors from [`FsNode::update_attributes`].
    pub fn set_casefold(&self, current_task: &CurrentTask, casefold: bool) -> Result<(), Errno> {
        // From `ioctl_iflags(2)`:
        //   In order to change the inode flags of a file using the FS_IOC_SETFLAGS
        //   operation, the effective user ID of the caller must match the owner of
        //   the file, or the caller must have the CAP_FOWNER capability.
        let (uid, current_casefold) = {
            let info = self.node.info();
            (info.uid, info.casefold)
        };
        if uid != current_task.current_creds().fsuid {
            security::check_task_capable(current_task, CAP_FOWNER)?;
        }
        if current_casefold == casefold
            && self.flags().contains(DirEntryFlags::CASEFOLD) == casefold
        {
            return Ok(());
        }
        if !self.node.is_dir() {
            return error!(ENOTDIR);
        }
        if casefold && !self.node.fs().has_casefold_support() {
            return error!(ENOTSUP);
        }

        // It is important that the `children` write lock is held across the call to
        // `update_attributes` below because it acts as the guard preventing the directory's
        // case-sensitivity from changing concurrently. Elsewhere, we read `DirEntryFlags::CASEFOLD`
        // under the `children` lock to determine whether a directory is case-folded or not.
        let mut children = self.children.write();
        if self.is_casefold(&children) == casefold && self.node.info().casefold == casefold {
            return Ok(());
        }

        self.node.update_attributes(current_task, FsNodeAttrFlags::empty(), |info| {
            if info.uid != current_task.current_creds().fsuid {
                security::check_task_capable(current_task, CAP_FOWNER)?;
            }
            if self.node.fs().has_permanent_entries() && children.has_live_children() {
                return error!(ENOTEMPTY);
            }
            info.casefold = casefold;
            Ok(())
        })?;

        self.set_casefold_locked(&mut children, casefold);
        Ok(())
    }

    /// The parent DirEntry.
    pub fn parent(&self) -> Option<DirEntryHandle> {
        self.parent.upgrade()
    }

    /// Set the parent of this DirEntry.
    fn set_parent(self: &DirEntryHandle, parent: DirEntryHandle, is_dir: bool) {
        if parent.is_uncached() {
            self.clear_canonical_dir_entry();
        } else if is_dir {
            *self.node.canonical_dir_entry.lock() =
                CanonicalDirEntry { parent: Arc::downgrade(&parent), entry: Arc::downgrade(self) };
        }
        let cross_fs = !self.node.same_fs(&parent.node);
        if cross_fs {
            self.raise_flags(DirEntryFlags::CROSS_FS_PARENT);
        }
        self.parent.update(Some(parent));
        if !cross_fs {
            self.lower_flags(DirEntryFlags::CROSS_FS_PARENT);
        }
    }

    fn clear_canonical_dir_entry(&self) {
        self.clear_canonical_dir_entry_at(self);
    }

    fn clear_canonical_dir_entry_at(&self, self_ptr: *const DirEntry) {
        if !self.node.is_dir() {
            return;
        }
        let mut canonical = self.node.canonical_dir_entry.lock();
        if std::ptr::eq(canonical.entry.as_ptr(), self_ptr) {
            *canonical = Default::default();
        }
    }

    /// The parent DirEntry object or this DirEntry if this entry is the root.
    ///
    /// Useful when traversing up the tree if you always want to find a parent
    /// (e.g., for "..").
    ///
    /// Be aware that the root of one file system might be mounted as a child
    /// in another file system. For that reason, consider walking the
    /// NamespaceNode tree (which understands mounts) rather than the DirEntry
    /// tree.
    pub fn parent_or_self(self: &DirEntryHandle) -> DirEntryHandle {
        self.parent().unwrap_or_else(|| self.clone())
    }

    /// The name that this parent calls this child.
    ///
    /// The reference is only valid for the duration of the RCU read scope.
    pub fn local_name<'a>(&self, scope: &'a RcuReadScope) -> &'a FsStr {
        self.local_name.read(scope)
    }

    /// Prepends this entry's path components relative to its filesystem root onto `path`.
    pub fn prepend_fs_relative_path(&self, path: &mut PathBuilder) {
        if self.parent.is_none() {
            return;
        }
        self.prepend_path_components(path, false);
    }

    /// Returns this entry's `/`-prefixed path within its filesystem, ignoring mounts and deletion.
    pub(super) fn fs_relative_path(&self) -> FsString {
        let mut path = PathBuilder::new();
        self.prepend_path_components(&mut path, /* include_root_name = */ true);
        path.build_absolute()
    }

    /// Releases `entry`, deferring destruction via `register_delayed_call` if this is the final
    /// strong reference so callers holding an `RcuReadScope` or locks at or after any `DirEntry`
    /// children lock level do not run `DirEntry::drop` inline.
    ///
    /// # Preconditions
    ///
    /// Must run on a thread that flushes its `DelayedReleaser` (usually via
    /// `CurrentTask::trigger_delayed_releaser`) before `DelayedReleaser::finalize` or thread-local
    /// teardown, and never after finalize or during teardown. If this is the final strong
    /// reference:
    /// - Violating the finalize or teardown timing panics (including finalizing with a queued
    ///   drop).
    /// - Exiting without flushing skips the cleanup callback and runs `DirEntry::drop` on the moved
    ///   entry, leaving stale weak entries (its address no longer matches the original `Arc`) and
    ///   panicking if the final `FsNode` drop queues another delayed release.
    fn drop_deferred(entry: DirEntryHandle) {
        // Hold a `Weak` across `Arc::into_inner` so `weak.as_ptr()` stays pinned to the original
        // `Arc` allocation (preventing reuse) until the deferred unlink matches it against the
        // parent's child cache and `canonical_dir_entry`.
        let weak = Arc::downgrade(&entry);
        if let Some(entry) = Arc::into_inner(entry) {
            register_delayed_call(move |_| {
                entry.unlink_from_parent(weak.as_ptr());
                drop(entry);
                drop(weak);
            });
        }
    }

    /// Removes this entry from its parent's child cache and clears `canonical_dir_entry` when
    /// either still references `self_ptr`. `self_ptr` is never dereferenced and must stay pinned
    /// (via a live `Arc` or `Weak`) to the entry's original `Arc` address to prevent reuse.
    fn unlink_from_parent(&self, self_ptr: *const DirEntry) {
        if let Some(parent) = self.parent.swap(None) {
            parent.internal_remove_child(self, self_ptr);
        }
    }

    fn prepend_path_components(&self, path: &mut PathBuilder, include_root_name: bool) {
        let scope = RcuReadScope::new();
        let mut parent_holder: Option<DirEntryHandle> = None;
        let mut current = self;
        // TODO(https://fxbug.dev/597313991): Synchronize this walk with `DirEntry::rename()` via a
        // shared rename sequence lock so concurrent renames cannot tear the returned path.
        loop {
            let next = current.parent();
            let name = current.local_name(&scope);
            if next.is_some() || (include_root_name && !name.is_empty()) {
                path.prepend_element(name);
            }
            if let Some(prev) = parent_holder.take() {
                Self::drop_deferred(prev);
            }
            let Some(parent) = next else {
                break;
            };
            current = parent_holder.insert(parent);
        }
    }

    /// Whether the given name has special semantics as a directory entry.
    ///
    /// Specifically, whether the name is empty (which means "self"), dot
    /// (which also means "self"), or dot dot (which means "parent").
    pub fn is_reserved_name(name: &FsStr) -> bool {
        name.is_empty() || name == "." || name == ".."
    }

    /// Returns the flags of this DirEntry.
    fn flags(&self) -> DirEntryFlags {
        self.flags.load(Ordering::Acquire)
    }

    /// Raises the flags of this DirEntry.
    ///
    /// Returns the flags of this DirEntry before the flags were raised.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `flags` contains [`DirEntryFlags::CASEFOLD`].
    fn raise_flags(&self, flags: DirEntryFlags) -> DirEntryFlags {
        debug_assert!(
            !flags.contains(DirEntryFlags::CASEFOLD),
            "CASEFOLD must be updated via set_casefold_locked"
        );
        if flags.intersects(DirEntryFlags::IS_DEAD | DirEntryFlags::IS_EVICTED) {
            self.clear_canonical_dir_entry();
        }
        self.flags.fetch_or(flags, Ordering::AcqRel)
    }

    /// Lowers the flags of this DirEntry.
    ///
    /// Returns the flags of this DirEntry before the flags were lowered.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `flags` contains [`DirEntryFlags::CASEFOLD`].
    fn lower_flags(&self, flags: DirEntryFlags) -> DirEntryFlags {
        debug_assert!(
            !flags.contains(DirEntryFlags::CASEFOLD),
            "CASEFOLD must be updated via set_casefold_locked"
        );
        self.flags.fetch_and(!flags, Ordering::AcqRel)
    }

    /// Returns true if this DirEntry is dead or its directory node has been removed.
    pub fn is_dead(&self) -> bool {
        self.flags().contains(DirEntryFlags::IS_DEAD) || self.node.is_dead_dir()
    }

    /// Returns true if this DirEntry has been evicted from parent and filesystem caches.
    pub fn is_evicted(&self) -> bool {
        self.flags().contains(DirEntryFlags::IS_EVICTED)
    }

    /// Returns true if this DirEntry was resolved via a ciphertext no-key name while its parent
    /// directory lacked its encryption key.
    pub fn has_nokey_name(&self) -> bool {
        self.flags().contains(DirEntryFlags::NO_KEY)
    }

    /// Returns true if this DirEntry is evicted, dead, or backed by a removed directory node.
    fn is_uncached(&self) -> bool {
        self.flags().intersects(DirEntryFlags::IS_EVICTED | DirEntryFlags::IS_DEAD)
            || self.node.is_dead_dir()
    }

    /// Returns true if this directory caches children using casefolded keys.
    ///
    /// Requires a reference to `self.children` (proving the caller holds the `children` lock) so
    /// the flag cannot race with [`Self::set_casefold`].
    fn is_casefold(&self, _children: &DirEntryChildren) -> bool {
        self.flags().contains(DirEntryFlags::CASEFOLD)
    }

    /// Returns true if this directory is allowed to cache children (neither an evicted/dead entry
    /// nor a locked encrypted directory).
    fn can_cache_children(&self, current_task: &CurrentTask) -> bool {
        !self.is_uncached() && self.node.fail_if_locked(current_task, &self.node.info()).is_ok()
    }

    /// Returns true if this directory is allowed to cache children using a pre-acquired
    /// `FsNodeInfo` guard.
    fn can_cache_children_with_info(&self, current_task: &CurrentTask, info: &FsNodeInfo) -> bool {
        !self.is_uncached() && self.node.fail_if_locked(current_task, info).is_ok()
    }

    fn can_use_negative_cache(&self, current_task: &CurrentTask) -> bool {
        self.node.fs().can_cache_negative_dentries() && self.can_cache_children(current_task)
    }

    fn can_use_negative_cache_with_info(
        &self,
        current_task: &CurrentTask,
        info: &FsNodeInfo,
    ) -> bool {
        self.node.fs().can_cache_negative_dentries()
            && self.can_cache_children_with_info(current_task, info)
    }

    /// Look up a directory entry with the given name as direct child of this
    /// entry.
    pub fn component_lookup(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
    ) -> Result<DirEntryHandle, Errno> {
        let (node, _) = self.get_or_create_child(
            current_task,
            mount,
            name,
            LookupMode::Lookup,
            |d, _mount, name, _known_absent| {
                Ok((d.node.ops().lookup(d, current_task, name)?, CreationStatus::Existed))
            },
        )?;
        Ok(node)
    }

    /// Looks up multiple path components in sequence starting from `self`.
    ///
    /// Traversal stops at the first lookup error, or after resolving a component that has a
    /// submount in `mount` or is not a directory (so callers may receive fewer than `names.len()`
    /// `Ok` entries, unlike [`FsNodeOps::lookup_pipelined`]).
    pub fn get_children_pipelined(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        names: &[&FsStr],
    ) -> LookupVec<Result<DirEntryHandle, Errno>> {
        let mut nodes = LookupVec::new();
        let mut results = LookupVec::new();
        let mut current_parent = self.clone();
        let mut unlocked_policy: Option<FscryptNodePolicy> = None;
        for i in 0..names.len() {
            let mut next_node = nodes.pop();
            if next_node.is_some() {
                match current_parent.node.info().encryption_policy {
                    Some(policy) if unlocked_policy != Some(policy) => {
                        // Do not consume prefetched child nodes across an encryption policy
                        // boundary unless that policy was already unlocked before pipelining
                        // started; re-run lookup from `current_parent` so `get_or_create_child`
                        // observes its lock state directly.
                        nodes.clear();
                        next_node = None;
                    }
                    None => {
                        unlocked_policy = None;
                    }
                    Some(_) => {}
                }
            }
            // Only cache `ENOENT` when `lookup_pipelined` ran under `current_parent`'s child lock;
            // prefetched `ENOENT` from an ancestor call is not serialized against creations here.
            let mode = if next_node.is_none() {
                LookupMode::Lookup
            } else {
                LookupMode::LookupNoNegativeInsert
            };
            match current_parent.get_or_create_child(
                current_task,
                mount,
                names[i],
                mode,
                |d, _mount, _name, _known_absent| {
                    let node = if let Some(node) = next_node {
                        node?
                    } else {
                        unlocked_policy = {
                            let info = d.node.info();
                            info.encryption_policy
                                .filter(|_| d.node.fail_if_locked(current_task, &info).is_ok())
                        };
                        nodes = d.node.ops().lookup_pipelined(d, current_task, &names[i..]);
                        nodes.reverse();
                        nodes.pop().expect("lookup_pipelined must return at least one result")?
                    };
                    Ok((node, CreationStatus::Existed))
                },
            ) {
                Ok((entry, _)) => {
                    results.push(Ok(entry.clone()));
                    // Stop pipelined traversal at mountpoints and non-directories (such as
                    // symlinks) so `NamespaceNode::lookup_children` can resolve the mount or
                    // symlink before looking up remaining path components.
                    if entry.has_submount(mount) || !entry.node.is_dir() {
                        break;
                    }
                    current_parent = entry;
                }
                Err(e) => {
                    results.push(Err(e));
                    break;
                }
            }
        }
        results
    }

    /// Creates a new DirEntry
    ///
    /// The create_node_fn function is called to create the underlying FsNode
    /// for the DirEntry.
    ///
    /// If the entry already exists, create_node_fn is not called, and EEXIST is
    /// returned.
    pub fn create_entry(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        create_node_fn: impl FnOnce(&FsNodeHandle, &MountInfo, &FsStr) -> Result<FsNodeHandle, Errno>,
    ) -> Result<DirEntryHandle, Errno> {
        let (entry, status) =
            self.create_entry_internal(current_task, mount, name, create_node_fn)?;
        if matches!(status, CreationStatus::Existed) {
            return error!(EEXIST);
        }
        Ok(entry)
    }

    /// Creates a new DirEntry. Works just like create_entry, except if the entry already exists,
    /// it is returned together with the [`CreationStatus`] (which carries any [`MountWriteGuard`]
    /// acquired when a new entry is created).
    pub fn get_or_create_entry(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        create_node_fn: impl FnOnce(&FsNodeHandle, &MountInfo, &FsStr) -> Result<FsNodeHandle, Errno>,
    ) -> Result<(DirEntryHandle, CreationStatus), Errno> {
        self.create_entry_internal(current_task, mount, name, create_node_fn)
    }

    fn create_entry_internal(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        create_node_fn: impl FnOnce(&FsNodeHandle, &MountInfo, &FsStr) -> Result<FsNodeHandle, Errno>,
    ) -> Result<(DirEntryHandle, CreationStatus), Errno> {
        if DirEntry::is_reserved_name(name) {
            return error!(EEXIST);
        }
        // TODO: Do we need to check name for embedded NUL characters?
        if name.contains(&path::SEPARATOR) {
            return error!(EINVAL);
        }
        let (entry, status) = self.get_or_create_child(
            current_task,
            mount,
            name,
            LookupMode::Create,
            |d, mount, name, known_absent| {
                if known_absent {
                    let guard = mount.try_add_writer()?;
                    match create_node_fn(&d.node, mount, name) {
                        Ok(node) => Ok((node, CreationStatus::Created(guard))),
                        Err(e) if e == EEXIST => {
                            drop(guard);
                            Ok((
                                d.node.ops().lookup(d, current_task, name)?,
                                CreationStatus::Existed,
                            ))
                        }
                        Err(e) => Err(e),
                    }
                } else {
                    match d.node.ops().lookup(d, current_task, name) {
                        Ok(node) => Ok((node, CreationStatus::Existed)),
                        Err(e) if e == ENOENT => {
                            let guard = mount.try_add_writer()?;
                            let node = create_node_fn(&d.node, mount, name)?;
                            Ok((node, CreationStatus::Created(guard)))
                        }
                        Err(e) => Err(e),
                    }
                }
            },
        )?;
        if matches!(status, CreationStatus::Created(_)) {
            // An entry was created. Update the ctime and mtime of this directory.
            self.node.update_ctime_mtime();
            entry.notify_creation();
        }
        Ok((entry, status))
    }

    // Creates a directory with mode 0o777 on a detached mount for testing.
    #[cfg(test)]
    pub fn create_dir(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<DirEntryHandle, Errno> {
        self.create_dir_for_testing(current_task, name)
    }

    // Creates a directory with mode 0o777 on a detached mount for testing.
    pub fn create_dir_for_testing(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        name: &FsStr,
    ) -> Result<DirEntryHandle, Errno> {
        // TODO: apply_umask
        self.create_entry(current_task, &MountInfo::detached(), name, |dir, mount, name| {
            dir.create_node(
                current_task,
                mount,
                name,
                starnix_uapi::file_mode::mode!(IFDIR, 0o777),
                starnix_uapi::device_id::DeviceId::NONE,
            )
        })
    }

    /// Creates an anonymous file.
    ///
    /// The FileMode::IFMT of the FileMode is always FileMode::IFREG.
    ///
    /// Used by O_TMPFILE.
    pub fn create_tmpfile(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        mode: FileMode,
        flags: OpenFlags,
    ) -> Result<DirEntryHandle, Errno> {
        // Only directories can have children.
        if !self.node.is_dir() {
            return error!(ENOTDIR);
        }
        assert!(mode.is_reg());

        // From <https://man7.org/linux/man-pages/man2/open.2.html>:
        //
        //   Specifying O_EXCL in conjunction with O_TMPFILE prevents a
        //   temporary file from being linked into the filesystem in
        //   the above manner.  (Note that the meaning of O_EXCL in
        //   this case is different from the meaning of O_EXCL
        //   otherwise.)
        let link_behavior = if flags.contains(OpenFlags::EXCL) {
            FsNodeLinkBehavior::Disallowed
        } else {
            FsNodeLinkBehavior::Allowed
        };

        let node = self.node.create_tmpfile_with_umask(current_task, mount, mode, link_behavior)?;
        let local_name = format!("#{}", node.ino).into();
        Ok(DirEntry::new_deleted(node, Some(self.clone()), local_name))
    }

    pub fn unlink(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        kind: UnlinkKind,
        directory_mode: DirectoryMode,
    ) -> Result<(), Errno> {
        assert!(!DirEntry::is_reserved_name(name));

        // Both `negative_purge` and `child_to_unlink` *must* be dropped after `self_children`
        // (even in the error paths).
        let mut negative_purge = NegativePurgeGuard::new(&self.node);
        let child_to_unlink;
        let was_already_dead;

        // Scope the parent and child `children` locks so both drop before `finish_destroy` evicts
        // caches, detaches mounts, and emits deletion notifications.
        {
            let mut self_children = self.lock_children();
            child_to_unlink =
                self_children.component_lookup(current_task, mount, name, &mut negative_purge)?;

            let _mount_write_guard = mount.try_add_writer()?;

            let parent_key_gen_before = self.node.unlocked_fscrypt_generation(&self.node.info());
            self.validate_unlink(
                current_task,
                mount,
                name,
                &child_to_unlink,
                &parent_key_gen_before,
                kind,
                directory_mode,
            )?;

            // Serialize removing a directory with concurrent creations or renames on this
            // `DirEntry` by holding its `children` write lock across the underlying unlink and
            // marking it dead, so a concurrent mutation either runs first (making unlink fail with
            // `ENOTEMPTY`) or runs afterward and observes `is_dead_dir()` -> `ENOENT`.
            //
            // `children` is per-`DirEntry`, so evicted or `NO_KEY` aliases on the same `FsNode`
            // have separate `children` locks; evicted or locked aliases never populate `children`
            // or `dcache`, and once `mark_dead_dir()` runs, all directory handles reject mutations
            // with `ENOENT` and stop caching. Skip locking across filesystem boundaries so LockDep
            // levels of distinct filesystems cannot invert.
            let _child_children =
                if child_to_unlink.node.is_dir() && self.node.same_fs(&child_to_unlink.node) {
                    let _token = allow_subclass();
                    Some(child_to_unlink.children.write())
                } else {
                    None
                };

            self.node.ops().unlink(&self.node, current_task, name, &child_to_unlink.node)?;
            self.node.update_ctime_mtime();
            if child_to_unlink.node.is_dir() {
                child_to_unlink.node.mark_dead_dir();
            }
            was_already_dead = child_to_unlink.mark_dead();
            // Seed a negative entry only if the parent directory stayed unlocked on the same key
            // generation across the backing unlink. This covers both a no-key unlink racing with
            // a concurrent unlock (where `parent_key_gen_before` was `Err(ENOKEY)`) and a
            // plaintext unlink racing with a remove/re-add ABA transition.
            if !self.is_uncached()
                && self.node.fs().can_cache_negative_dentries()
                && self.node.fscrypt_unlocked_since(&self.node.info(), &parent_key_gen_before)
            {
                debug_assert!(!child_to_unlink.has_nokey_name());
                self_children.seed_negative(name, &mut negative_purge);
            } else {
                self_children.children.remove(name);
            }
        }

        if !was_already_dead {
            child_to_unlink.finish_destroy(Some(&current_task.kernel().mounts));
        }

        Ok(())
    }

    /// Runs the `unlink`/`rmdir` validation checks (nokey name, trailing slash, write/sticky
    /// access, entry type, mountpoint, and LSM hooks) in Linux error-precedence order.
    #[allow(clippy::too_many_arguments)]
    fn validate_unlink(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        child_to_unlink: &DirEntryHandle,
        parent_key_gen_before: &Result<Option<u64>, Errno>,
        kind: UnlinkKind,
        directory_mode: DirectoryMode,
    ) -> Result<(), Errno> {
        if child_to_unlink.has_nokey_name() && parent_key_gen_before.is_ok() {
            return error!(ENOENT);
        }

        // On Linux, a trailing slash on `unlink(2)` (without `AT_REMOVEDIR`) fails by entry
        // type before parent-write and sticky-bit checks (`ENOTDIR` for non-directories
        // including symlinks, `EISDIR` for directories), whereas `rmdir(2)` checks parent write
        // and sticky bit first.
        if kind == UnlinkKind::NonDirectory && directory_mode == DirectoryMode::MustBeDirectory {
            if child_to_unlink.node.is_dir() {
                return error!(EISDIR);
            }
            return error!(ENOTDIR);
        }

        // Check parent write access (including its LSM permission check) and sticky-bit
        // ownership before entry-type mismatches (`ENOTDIR`/`EISDIR`), mountpoint (`EBUSY`),
        // and the unlink/rmdir LSM hooks, matching Linux.
        self.node.check_unlink_access(current_task, mount, name, &child_to_unlink.node)?;

        match kind {
            UnlinkKind::Directory => {
                if !child_to_unlink.node.is_dir() {
                    return error!(ENOTDIR);
                }
            }
            UnlinkKind::NonDirectory => {
                if child_to_unlink.node.is_dir() {
                    return error!(EISDIR);
                }
            }
        }

        child_to_unlink.require_no_mounts(mount)?;
        match kind {
            UnlinkKind::Directory => security::check_fs_node_rmdir_access(
                current_task,
                &self.node,
                &child_to_unlink.node,
                name,
            ),
            UnlinkKind::NonDirectory => security::check_fs_node_unlink_access(
                current_task,
                &self.node,
                &child_to_unlink.node,
                name,
            ),
        }
    }

    /// Evicts this directory entry and any cached descendants from filesystem caches (draining
    /// cached children of `self` and directory descendants) and detaches any mounts on them
    /// without marking them `IS_DEAD` or firing deletion notifications.
    ///
    /// Callers must have already removed `self` from its parent's `children` map and cleared
    /// `self`'s `canonical_dir_entry` (for example, via [`Self::remove_matching_child`]).
    ///
    /// Notice that this method takes `self` by value to drop this reference.
    fn evict(self: DirEntryHandle, mounts: &Mounts) {
        self.evict_subtree(Some(mounts));
    }

    fn evict_subtree(self: DirEntryHandle, mounts: Option<&Mounts>) {
        if !self.node.is_dir() {
            self.raise_flags(DirEntryFlags::IS_EVICTED);
            self.evict_from_cache(mounts);
            return;
        }
        let mut to_evict = vec![self];
        // Retain visited entries until traversal finishes and drop them in reverse
        // (child-before-parent) order so `DirEntry::drop` never recurses along a deep subtree.
        let mut evicted = Vec::new();
        while let Some(entry) = to_evict.pop() {
            if entry.node.is_dir() {
                // Raise `IS_EVICTED` and drain cached children under `entry.children.write()` so
                // concurrent lookups or creations through open directory descriptors cannot
                // repopulate `entry.children`, `dcache`, or `canonical_dir_entry` after draining,
                // then release the lock before traversing descendants or touching `dcache`/mounts.
                let mut children = entry.children.write();
                entry.raise_flags(DirEntryFlags::IS_EVICTED);
                let start = to_evict.len();
                to_evict.extend(children.drain().filter_map(|child| child.upgrade()));
                for child in &to_evict[start..] {
                    child.clear_canonical_dir_entry();
                }
            } else {
                entry.raise_flags(DirEntryFlags::IS_EVICTED);
            }
            entry.evict_from_cache(mounts);
            evicted.push(entry);
        }
        while let Some(entry) = evicted.pop() {
            std::mem::drop(entry);
        }
    }

    /// Marks this directory entry `IS_DEAD` and returns whether it was already marked `IS_DEAD`.
    fn mark_dead(&self) -> bool {
        self.raise_flags(DirEntryFlags::IS_DEAD).contains(DirEntryFlags::IS_DEAD)
    }

    /// Marks this directory entry `IS_DEAD` without running destruction cleanup, for tests.
    #[cfg(test)]
    pub(super) fn mark_dead_for_testing(&self) -> bool {
        self.mark_dead()
    }

    /// Completes destruction of a directory entry after transitioning it to `IS_DEAD`, evicting it
    /// from filesystem caches, optionally detaching mounts when `mounts` is `Some`, and emitting
    /// deletion notifications.
    ///
    /// Callers must not hold any `DirEntry::children` locks.
    fn finish_destroy(self: DirEntryHandle, mounts: Option<&Mounts>) {
        self.evict_from_cache(mounts);
        self.notify_deletion();
    }

    /// Destroy this directory entry.
    ///
    /// If `mounts` is `Some`, detaches any mounts on this entry; if `None`, leaves attached mounts
    /// on the `IS_DEAD` entry until their parent mount is detached.
    ///
    /// Notice that this method takes `self` by value to destroy this reference.
    fn destroy(self: DirEntryHandle, mounts: Option<&Mounts>) {
        if self.mark_dead() {
            return;
        }
        self.finish_destroy(mounts);
    }

    fn evict_from_cache(self: &DirEntryHandle, mounts: Option<&Mounts>) {
        debug_assert!(self.flags().intersects(DirEntryFlags::IS_DEAD | DirEntryFlags::IS_EVICTED));
        self.node.fs().will_destroy_dir_entry(self);
        // Check `HAS_MOUNTS` without clearing it so `Mounts` stays the sole writer of that bit
        // under its internal lock (keeping it synchronized with concurrent mount reservations and
        // unregistrations). Callers raise `IS_DEAD` or `IS_EVICTED` on `self.flags` before calling
        // here, so any reservation that beat that flag write is visible here and forces this path
        // into `Mounts::unmount` to wait for `Kernel::mounts_lock`.
        if let Some(mounts) = mounts
            && self.has_mounts()
        {
            mounts.unmount(self);
        }
    }

    /// Returns whether this entry is a descendant of |other|, comparing `DirEntry` identity.
    ///
    /// Use this for namespace and mount checks, where mounts are keyed by `DirEntry`. Use
    /// [`Self::is_descendant_node_of`] for checks on the directory structure itself.
    ///
    /// Safe to call while holding an `RcuReadScope` or locks ordered at or after any `DirEntry`
    /// children lock: if a visited ancestor loses its last strong reference during the walk, its
    /// cleanup is deferred to this thread's `DelayedReleaser` instead of running inline.
    ///
    /// # Preconditions
    ///
    /// Must run on a thread that flushes its `DelayedReleaser` (such as a Starnix task or kernel
    /// worker thread), before `DelayedReleaser::finalize` or thread teardown. Otherwise, a final
    /// ancestor drop can panic or leave stale weak entries in the cache.
    pub fn is_descendant_of(self: &DirEntryHandle, other: &DirEntryHandle) -> bool {
        self.is_descendant_matching(|entry| Arc::ptr_eq(entry, other))
    }

    /// Returns whether this entry is a descendant of |other|, comparing `FsNode` identity.
    ///
    /// Two distinct `DirEntry` handles can wrap the same directory `FsNode` (e.g. a no-key
    /// handle and a canonical plaintext handle for an encrypted directory). Rename lock ordering
    /// and cycle detection must treat such handles as the same directory, so they use this
    /// rather than [`Self::is_descendant_of`].
    ///
    /// Shares [`Self::is_descendant_of`]'s locking guarantees and `DelayedReleaser` preconditions,
    /// including when matching a distinct `DirEntry` alias.
    fn is_descendant_node_of(self: &DirEntryHandle, other: &DirEntryHandle) -> bool {
        self.is_descendant_matching(|entry| Arc::ptr_eq(&entry.node, &other.node))
    }

    fn is_descendant_matching(
        self: &DirEntryHandle,
        mut matches: impl FnMut(&DirEntryHandle) -> bool,
    ) -> bool {
        if matches(self) {
            return true;
        }
        let mut current = self.parent();
        while let Some(entry) = current {
            if matches(&entry) {
                // Defer even on a match: callers comparing `FsNode` identity can match a distinct
                // `DirEntry` alias that is not kept alive by the target handle.
                Self::drop_deferred(entry);
                return true;
            }
            current = entry.parent();
            Self::drop_deferred(entry);
        }
        // We reached the root of the file system.
        false
    }

    /// Rename the file with old_basename in old_parent to new_basename in
    /// new_parent.
    ///
    /// old_parent and new_parent must belong to the same file system.
    pub fn rename(
        current_task: &CurrentTask,
        old_parent: &DirEntryHandle,
        old_mount: &MountInfo,
        old_basename: &FsStr,
        new_parent: &DirEntryHandle,
        new_mount: &MountInfo,
        new_basename: &FsStr,
        flags: RenameFlags,
    ) -> Result<(), Errno> {
        // The nodes we are touching must be part of the same mount.
        if old_mount != new_mount {
            return error!(EXDEV);
        }

        // The mounts are equals, choose one.
        let mount = old_mount;

        // If either the old_basename or the new_basename is a reserved name
        // (e.g., "." or ".."), then we cannot do the rename.
        if DirEntry::is_reserved_name(old_basename) || DirEntry::is_reserved_name(new_basename) {
            if flags.contains(RenameFlags::NOREPLACE) {
                return error!(EEXIST);
            }
            return error!(EBUSY);
        }

        if !old_parent.node.is_dir() || !new_parent.node.is_dir() {
            return error!(ENOTDIR);
        }

        let _mount_write_guard = mount.try_add_writer()?;

        // The mount check ensures that the nodes we're touching are part of the
        // same file system. It doesn't matter where we grab the FileSystem reference from.
        let fs = old_parent.node.fs();

        // We need to hold these DirEntryHandles until after we drop all the
        // locks so that we do not deadlock when we drop them.
        let renamed;
        let lookup_replaced;
        let mut maybe_replaced = None;
        let mut replaced_was_already_dead = false;
        let mut peer_handles = SmallVec::<[DirEntryHandle; 2]>::new();
        let mut evicted_peer_entries = SmallVec::<[DirEntryHandle; 2]>::new();
        let mut is_case_only_rename = false;
        let mut register_replaced_in_dcache = false;
        let mut evict_replaced_from_dcache = false;
        let mut evict_replaced_subtree = false;
        let mut register_renamed_in_dcache = false;
        let mut evict_renamed_from_dcache = false;
        let mut evict_renamed_subtree = false;
        let mut negative_purge = NegativePurgeGuard::new(&old_parent.node);

        {
            // Before we take any locks, we need to take the rename mutex on
            // the file system. This lock ensures that no other rename
            // operations are happening in this file system while we're
            // analyzing this rename operation.
            //
            // For example, we grab writer locks on both old_parent and
            // new_parent. If there was another rename operation in flight with
            // old_parent and new_parent reversed, then we could deadlock while
            // trying to acquire these locks.
            let _lock = RenameLock::new(&fs, old_parent, new_parent);

            let same_parent_entry = Arc::ptr_eq(old_parent, new_parent);
            let same_parent_node = Arc::ptr_eq(&old_parent.node, &new_parent.node);

            // We cannot simply grab the locks on old_parent and new_parent
            // independently because old_parent and new_parent might be the
            // same directory entry (or distinct entries sharing an FsNode).
            // Instead, we use the RenameGuard helper to grab the appropriate locks.
            let mut state = RenameGuard::lock(old_parent, new_parent);

            // Verify search access on both parents before looking up either basename so an
            // unsearchable destination directory fails with `EACCES` even when `old_basename` does
            // not exist.
            old_parent.check_search_access(current_task, mount, old_basename)?;
            if !same_parent_node {
                new_parent.check_search_access(current_task, mount, new_basename)?;
            }

            // Now that we know the old_parent child list cannot change, we
            // establish the DirEntry that we are going to try to rename.
            renamed = state.old_parent_children().lookup_child_unchecked(
                current_task,
                mount,
                old_basename,
                LookupMode::Lookup,
                &mut negative_purge,
            )?;
            if new_parent.node.is_dead_dir() {
                return error!(ENOENT);
            }

            // Destination entry names must fit within `NAME_MAX` (for `RENAME_EXCHANGE`,
            // `old_basename` also becomes a destination entry name).
            if new_basename.len() > NAME_MAX as usize
                || (flags.contains(RenameFlags::EXCHANGE) && old_basename.len() > NAME_MAX as usize)
            {
                return error!(ENAMETOOLONG);
            }

            // If the names and parents are the same, then there's nothing to do
            // and we can report success (or `EEXIST` for `RENAME_NOREPLACE`).
            if same_parent_node && old_basename == new_basename {
                if flags.contains(RenameFlags::NOREPLACE) {
                    return error!(EEXIST);
                }
                return Ok(());
            }

            // This task must have write access to the old and new parent nodes.
            old_parent.node.check_access(
                current_task,
                mount,
                Access::WRITE,
                CheckAccessReason::InternalPermissionChecks,
                old_parent,
            )?;
            if !same_parent_node {
                new_parent.node.check_access(
                    current_task,
                    mount,
                    Access::WRITE,
                    CheckAccessReason::InternalPermissionChecks,
                    new_parent,
                )?;
            }

            // We need to check if there is already a DirEntry with
            // new_basename in new_parent. If so, there are additional checks
            // we need to perform.
            // This must be done BEFORE locking info to avoid self-deadlock.
            let new_parent_was_locked =
                new_parent.node.fail_if_locked(current_task, &new_parent.node.info()).is_err();
            let target_lookup_mode = if flags.contains(RenameFlags::EXCHANGE) {
                LookupMode::Lookup
            } else {
                LookupMode::LookupNoNegativeInsert
            };
            lookup_replaced = state.new_parent_children().lookup_child_unchecked(
                current_task,
                mount,
                new_basename,
                target_lookup_mode,
                &mut negative_purge,
            );
            let new_lookup_used_nokey = new_parent_was_locked
                || new_parent.node.fail_if_locked(current_task, &new_parent.node.info()).is_err();

            // If the target entry is an ancestor of the source parent, the
            // rename would create a cycle (for EXCHANGE) or attempt to
            // overwrite a non-empty directory.
            // We check this before acquiring child locks to avoid
            // deadlocks from bottom-up locking (locking ancestor after
            // descendant).
            // This is done early (before parent locks) as a fail-fast
            // optimization since we already have the lookup result.
            if let Ok(replaced) = &lookup_replaced {
                if old_parent.is_descendant_node_of(replaced) {
                    if flags.contains(RenameFlags::EXCHANGE) {
                        return error!(EINVAL);
                    } else {
                        return error!(ENOTEMPTY);
                    }
                }
            }

            // Hold an overwritten directory `DirEntry`'s `children` write lock across `fs.rename`
            // and marking it dead so concurrent creations or renames through this entry cannot
            // race with the emptiness check and leave live children under a dead directory.
            // (Per-`DirEntry` `children` locks do not serialize evicted or `NO_KEY` aliases on the
            // same `FsNode`, though evicted or locked aliases never populate `children` or
            // `dcache`, and `mark_dead_dir()` still causes all aliases to reject subsequent
            // mutations with `ENOENT` and stop caching.)
            let _replaced_children = match &lookup_replaced {
                Ok(replaced)
                    if !flags.intersects(RenameFlags::EXCHANGE | RenameFlags::NOREPLACE)
                        && !Arc::ptr_eq(&renamed.node, &replaced.node)
                        && replaced.node.is_dir()
                        && new_parent.node.same_fs(&replaced.node)
                        && (renamed.node.is_dir() || flags.contains(RenameFlags::REPLACE_ANY)) =>
                {
                    let _token = allow_subclass();
                    Some(replaced.children.write())
                }
                _ => None,
            };

            // Lock the info for the parents to ensure that subsequent checks on their
            // state (e.g., sticky bit checks) and the actual rename operation are not racy.
            let mut state =
                state.lock_info(old_parent, new_parent, &renamed, lookup_replaced.as_ref().ok());

            // If new_parent is a descendant of renamed, the operation would
            // create a cycle. That's disallowed.
            if new_parent.is_descendant_node_of(&renamed) {
                return error!(EINVAL);
            }

            // Check whether the sticky bit on the old parent prevents us from
            // removing this child.
            {
                // Safe because the parent is locked first, and then we check the
                // sticky bit of the child. This parent -> child acquisition follows
                // the hierarchical lock ordering.
                let _token = allow_subclass();
                old_parent.node.check_sticky_bit(
                    current_task,
                    &renamed.node,
                    state.old_parent_info(),
                )?;
            }

            // We lookup the replaced entry before locking info to avoid deadlock, but we match
            // on the result here under the parent info locks. This ensures that checks on the
            // replaced entry (e.g., existence, directory status, identity) are consistent and
            // do not race with concurrent operations.
            match &lookup_replaced {
                Ok(replaced) => {
                    // Set `maybe_replaced` now to ensure it gets dropped in the right order.
                    let replaced = maybe_replaced.insert(replaced.clone());

                    if flags.contains(RenameFlags::NOREPLACE) {
                        // From <https://man7.org/linux/man-pages/man2/rename.2.html>:
                        //
                        //   RENAME_NOREPLACE
                        //          Don't overwrite newpath of the rename. Return an error
                        //          if newpath already exists.
                        return error!(EEXIST);
                    }

                    if Arc::ptr_eq(&renamed.node, &replaced.node) {
                        // Proceed to `fs.rename` only for non-EXCHANGE case-only renames in the
                        // same casefolded directory (to update on-disk casing). Every other
                        // same-node pair (EXCHANGE, hard links, or a directory spliced in place
                        // across a concurrent fscrypt unlock/relock) is a no-op matching Linux
                        // `vfs_rename`.
                        is_case_only_rename = !flags.contains(RenameFlags::EXCHANGE)
                            && same_parent_node
                            && state.old_parent_info().casefold
                            && names_equal_casefold(old_basename, new_basename);
                        if !is_case_only_rename {
                            return Ok(());
                        }
                    }

                    // Sayeth https://man7.org/linux/man-pages/man2/rename.2.html:
                    //
                    // "oldpath can specify a directory.  In this case, newpath must"
                    // either not exist, or it must specify an empty directory."
                    if !flags.intersects(RenameFlags::EXCHANGE | RenameFlags::REPLACE_ANY) {
                        let renamed_is_dir = state.renamed_is_dir();
                        let replaced_is_dir = state.replaced_is_dir();
                        if renamed_is_dir && !replaced_is_dir {
                            return error!(ENOTDIR);
                        } else if !renamed_is_dir && replaced_is_dir {
                            return error!(EISDIR);
                        }
                    }
                }
                // It's fine for the lookup to fail to find a child.
                Err(errno) if *errno == ENOENT => {
                    if flags.contains(RenameFlags::EXCHANGE) {
                        return error!(ENOENT);
                    }
                }
                // However, other errors are fatal.
                Err(e) => return Err(e.clone()),
            }

            // For a case-only rename, no distinct entry is overwritten or unlinked, so clear
            // `state.replaced` before security, sticky-bit, and filesystem checks. `maybe_replaced`
            // stays intact for `has_nokey_name()`, dcache updates, and `will_destroy_dir_entry()`.
            if is_case_only_rename {
                state.replaced = None;
            }

            security::check_fs_node_rename_access(
                current_task,
                &old_parent.node,
                &renamed.node,
                &new_parent.node,
                state.replaced.map(|dir_entry| dir_entry.node.deref().as_ref()),
                old_basename,
                new_basename,
            )?;

            if let Some(replaced) = state.replaced {
                // Safe because the parent is locked first, and then we check the
                // sticky bit of the child. This parent -> child acquisition
                // follows the hierarchical lock ordering.
                let _token = allow_subclass();
                new_parent.node.check_sticky_bit(
                    current_task,
                    &replaced.node,
                    state.new_parent_info().unwrap_or_else(|| state.old_parent_info()),
                )?;
            }

            // Check whether the renamed or replaced entry (or a cached peer entry under another
            // DirEntry handle for the same parent FsNode) is a mountpoint, after NOREPLACE,
            // same-inode, type, security, and sticky-bit checks so those errors take precedence
            // over `EBUSY`.
            // TODO: We should hold a read lock on the mount points for this
            //       namespace to prevent the child from becoming a mount point
            //       while this function is executing.
            let mut check_no_mounts = |entry: &DirEntryHandle,
                                       peer_children: &DirEntryChildrenWriteGuard<'_>,
                                       peer_name: &FsStr|
             -> Result<(), Errno> {
                entry.require_no_mounts(mount)?;
                if !same_parent_entry && same_parent_node {
                    if let Some(peer) = peer_children.get(peer_name).and_then(Weak::upgrade) {
                        let result = peer.require_no_mounts(mount);
                        peer_handles.push(peer);
                        result?;
                    }
                }
                Ok(())
            };
            check_no_mounts(&renamed, &state.new_parent_children().children, old_basename)?;
            if let Some(replaced) = state.replaced {
                check_no_mounts(replaced, &state.old_parent_children().children, new_basename)?;
            }

            let renamed_is_dir = state.renamed_is_dir();
            let replaced_is_dir = state.replaced_is_dir();

            // Match Linux `__fscrypt_prepare_rename`: renaming into or out of a locked encrypted
            // directory, or using a source/target lookup that ran while its parent lacked its
            // encryption key before a concurrent unlock, fails with `ENOKEY`.
            old_parent.node.fail_if_locked(current_task, state.old_parent_info())?;
            if let Some(info) = state.new_parent_info() {
                new_parent.node.fail_if_locked(current_task, info)?;
            }
            if renamed.has_nokey_name()
                || maybe_replaced.as_ref().is_some_and(|r| r.has_nokey_name())
                || new_lookup_used_nokey
            {
                return error!(ENOKEY);
            }

            if flags.contains(RenameFlags::EXCHANGE) {
                fs.exchange(current_task, &mut state, old_basename, new_basename)?;
            } else {
                fs.rename(current_task, &mut state, old_basename, new_basename)?;
            }

            let renamed_was_cached = state
                .old_parent_children()
                .children
                .get(old_basename)
                .is_some_and(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(&renamed)));
            let replaced_was_cached = maybe_replaced.as_ref().is_some_and(|r| {
                state
                    .new_parent_children()
                    .children
                    .get(new_basename)
                    .is_some_and(|w| std::ptr::eq(w.as_ptr(), Arc::as_ptr(r)))
            });
            let old_parent_uncached = old_parent.is_uncached();
            let new_parent_uncached = new_parent.is_uncached();
            let new_parent_info_ref =
                state.new_parent_info().unwrap_or_else(|| state.old_parent_info());
            let new_parent_can_cache =
                new_parent.can_cache_children_with_info(current_task, new_parent_info_ref);
            let old_parent_can_cache =
                old_parent.can_cache_children_with_info(current_task, state.old_parent_info());

            let mut record_evicted_peer = |weak: Option<Weak<DirEntry>>| {
                if let Some(peer) = weak.and_then(|w| w.upgrade()) {
                    if !Arc::ptr_eq(&peer, &renamed)
                        && !maybe_replaced.as_ref().is_some_and(|r| Arc::ptr_eq(&peer, r))
                    {
                        peer.clear_canonical_dir_entry();
                        evicted_peer_entries.push(peer);
                    }
                }
            };

            if flags.contains(RenameFlags::EXCHANGE) {
                if !same_parent_entry && same_parent_node {
                    record_evicted_peer(state.new_parent_children().children.remove(old_basename));
                    record_evicted_peer(state.old_parent_children().children.remove(new_basename));
                }
                // Reparent `replaced` when exchanging.
                let replaced =
                    maybe_replaced.as_ref().expect("replaced expected with RENAME_EXCHANGE");
                if old_parent_uncached {
                    evict_replaced_subtree = true;
                } else {
                    replaced.lower_flags(DirEntryFlags::IS_EVICTED);
                }
                replaced.set_parent(old_parent.clone(), replaced_is_dir);
                replaced.local_name.update(old_basename.to_owned());
                if old_parent_can_cache {
                    state
                        .old_parent_children()
                        .children
                        .insert(old_basename, Arc::downgrade(replaced));
                    register_replaced_in_dcache = !replaced_was_cached;
                } else {
                    state.old_parent_children().children.remove(old_basename);
                    evict_replaced_from_dcache = replaced_was_cached;
                }
            } else {
                if let Some(replaced) = maybe_replaced.as_ref() {
                    if !Arc::ptr_eq(&renamed, replaced) {
                        if is_case_only_rename {
                            replaced.clear_canonical_dir_entry();
                        } else {
                            if replaced_is_dir {
                                replaced.node.mark_dead_dir();
                            }
                            replaced_was_already_dead = replaced.mark_dead();
                        }
                    }
                }
                // Remove the renamed child from the old_parent's child list.
                // In casefolded directories, removing old_basename before inserting new_basename
                // prevents removal from clobbering the freshly inserted entry when old and new
                // names canonicalize to the same key.
                if !is_case_only_rename
                    && !flags.contains(RenameFlags::WHITEOUT)
                    && old_parent
                        .can_use_negative_cache_with_info(current_task, state.old_parent_info())
                {
                    state.old_parent_children().seed_negative(old_basename, &mut negative_purge);
                } else {
                    state.old_parent_children().children.remove(old_basename);
                }
                if !same_parent_entry && same_parent_node {
                    record_evicted_peer(state.new_parent_children().children.remove(old_basename));
                    record_evicted_peer(state.old_parent_children().children.remove(new_basename));
                }
            }

            // We need to update the parent and local name for the DirEntry
            // we are renaming to reflect its new parent and its new name.
            if new_parent_uncached {
                evict_renamed_subtree = true;
            } else {
                renamed.lower_flags(DirEntryFlags::IS_EVICTED);
            }
            renamed.set_parent(new_parent.clone(), renamed_is_dir);
            renamed.local_name.update(new_basename.to_owned());

            // Add the renamed child to `new_parent`'s child cache unless `new_parent` cannot
            // cache children (e.g. a locked or evicted directory).
            if new_parent_can_cache {
                state.new_parent_children().children.insert(new_basename, Arc::downgrade(&renamed));
                register_renamed_in_dcache = !renamed_was_cached;
            } else {
                state.new_parent_children().children.remove(new_basename);
                evict_renamed_from_dcache = renamed_was_cached;
            }

            // Lock ordering is enforced from parent-to-child, and therefore we need to
            // reset the lock ordering constraints when we reorder the tree nodes. `_lock` does
            // the same for the parents when it is dropped.
            // SAFETY: We manually clear the dependency graph for these locks.
            // This is safe because `fs.rename_mutex` is held during this operation, which
            // prevents the tree topology from changing concurrently. This allows us to safely
            // dynamically enforce a sound locking order (e.g. by memory address in `RenameGuard`)
            // to avoid deadlocks. Clearing the graph prevents false-positive cycle panics from
            // `tracing-mutex` after the node is reparented.
            unsafe {
                if let Some(replaced) =
                    maybe_replaced.as_ref().filter(|_| flags.contains(RenameFlags::EXCHANGE))
                {
                    replaced.children.reset_dependencies();
                    replaced.node.info_lock().reset_dependencies();
                }
                renamed.children.reset_dependencies();
                renamed.node.info_lock().reset_dependencies();
            }
        };

        for peer in &evicted_peer_entries {
            fs.will_destroy_dir_entry(peer);
        }
        if let Some(replaced) = maybe_replaced.as_ref() {
            if evict_replaced_subtree {
                replaced.clone().evict_subtree(None);
            } else if register_replaced_in_dcache {
                fs.did_create_dir_entry(replaced);
            } else if evict_replaced_from_dcache {
                fs.will_destroy_dir_entry(replaced);
            }
        }
        if evict_renamed_subtree {
            renamed.clone().evict_subtree(None);
        } else if register_renamed_in_dcache {
            fs.did_create_dir_entry(&renamed);
        } else if evict_renamed_from_dcache {
            fs.will_destroy_dir_entry(&renamed);
        }

        fs.purge_old_entries();

        if let Some(replaced) = maybe_replaced {
            if !flags.contains(RenameFlags::EXCHANGE) && !Arc::ptr_eq(&renamed, &replaced) {
                if is_case_only_rename {
                    fs.will_destroy_dir_entry(&replaced);
                } else if !replaced_was_already_dead {
                    replaced.finish_destroy(Some(&current_task.kernel().mounts));
                }
            }
        }

        Self::notify_rename(
            current_task,
            old_parent,
            old_basename,
            new_parent,
            new_basename,
            &renamed,
        );

        Ok(())
    }

    fn notify_rename(
        current_task: &CurrentTask,
        old_parent: &DirEntryHandle,
        old_basename: &FsStr,
        new_parent: &DirEntryHandle,
        new_basename: &FsStr,
        renamed: &DirEntryHandle,
    ) {
        // Renaming a file updates its ctime.
        renamed.node.update_ctime();

        let mode = renamed.node.file_type();
        if let Some(hook) =
            current_task.kernel().expando.peek::<Arc<dyn inotify_hook::NotifyHook>>()
        {
            let cookie = hook.get_next_cookie();
            old_parent.node.notify(InotifyMask::MOVE_FROM, cookie, old_basename, mode, false);
            new_parent.node.notify(InotifyMask::MOVE_TO, cookie, new_basename, mode, false);
            renamed.node.notify(InotifyMask::MOVE_SELF, 0, Default::default(), mode, false);
        }
    }

    pub(super) fn get_children<F, T>(&self, callback: F) -> T
    where
        F: FnOnce(&DirEntryChildren) -> T,
    {
        let children = self.children.read();
        callback(&children)
    }

    /// Returns this entry's [`DirEntryOps`] as `&T`, or `None` if the downcast fails.
    pub fn downcast_ops<T: 'static>(&self) -> Option<&T> {
        self.ops.as_ref().as_any().downcast_ref::<T>()
    }

    /// Returns the live cached child with the given name without consulting the filesystem.
    pub fn lookup_cached_child(&self, name: &FsStr) -> Option<DirEntryHandle> {
        self.read_children().get(name).and_then(Weak::upgrade)
    }

    /// Inserts a newly created child `DirEntry` for `node` under `self` without checking search
    /// access on `self`, initializing (or queuing) its security label and registering it in the
    /// filesystem's dcache. Unlike [`Self::create_entry`], this does not update parent timestamps
    /// or emit inotify creation events.
    ///
    /// Returns `ENAMETOOLONG` if `name` exceeds `NAME_MAX`, `ENOENT` if `self` is uncached
    /// (evicted or dead), `ENOKEY` if `self` is a locked encrypted directory, `EEXIST` if a live
    /// positive entry already exists under `name`, or propagates errors from security label
    /// initialization (such as `EPERM` or xattr read failures).
    ///
    /// # Panics
    ///
    /// Panics if `self.node` is not a directory, `name` is reserved (`""`, `.`, or `..`) or
    /// contains `/`, `node` belongs to a different filesystem than `self`, `node.is_dead_dir()`,
    /// `node.info().mode` has no `FileMode::IFMT` file-type bits set, or `node.is_dir()` and
    /// `node.canonical_dir_entry` already holds a live entry.
    pub fn insert_child(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        name: &FsStr,
        node: FsNodeHandle,
    ) -> Result<DirEntryHandle, Errno> {
        assert!(self.node.is_dir());
        assert!(!DirEntry::is_reserved_name(name));
        assert!(!name.contains(&path::SEPARATOR));
        assert!(self.node.same_fs(&node));
        assert!(!node.is_dead_dir());
        let node_mode = node.info().mode;
        assert!(
            node_mode & FileMode::IFMT != FileMode::EMPTY,
            "FsNode initialization did not populate the FileMode in FsNodeInfo."
        );
        if name.len() > NAME_MAX as usize {
            return error!(ENAMETOOLONG);
        }
        let mut children = self.lock_children();
        if self.is_uncached() {
            return error!(ENOENT);
        }
        self.node.fail_if_locked(current_task, &self.node.info())?;
        // Check `strong_count()` instead of upgrading so a live `DirEntryHandle` is never dropped
        // while holding `self`'s children lock.
        if let Some(existing) = children.children.get(name)
            && existing.strong_count() > 0
        {
            return error!(EEXIST);
        }
        let is_dir = node_mode.is_dir();
        // Clear `parent` on any early return or unwind before insertion so dropping `child` while
        // `children` is locked cannot re-acquire `self`'s children lock in `DirEntry::drop`.
        let child = scopeguard::guard(
            DirEntry::new_uncached(node, Some(self.clone()), name.to_owned()),
            |child| {
                child.parent.update(None);
            },
        );
        security::fs_node_init_with_dentry(current_task, &child)?;
        if is_dir {
            let mut canonical = child.node.canonical_dir_entry.lock();
            assert_eq!(
                canonical.entry.strong_count(),
                0,
                "directory node already has a live canonical DirEntry"
            );
            *canonical =
                CanonicalDirEntry { parent: Arc::downgrade(self), entry: Arc::downgrade(&child) };
        }
        let child = scopeguard::ScopeGuard::into_inner(child);
        children.children.insert(name, Arc::downgrade(&child));
        child.node.fs().did_create_dir_entry(&child);
        std::mem::drop(children);
        child.node.fs().purge_old_entries();
        Ok(child)
    }

    /// Evicts `child` (and any cached descendants) if it is still cached under `name`, without
    /// marking it `IS_DEAD` or firing deletion notifications.
    pub fn evict_matching_child(&self, name: &FsStr, child: DirEntryHandle, mounts: &Mounts) {
        if self.remove_matching_child(name, &child) {
            child.evict(mounts);
        }
    }

    /// Removes the child with the given name from the children cache and marks it `IS_DEAD`.
    ///
    /// If `mounts` is `Some`, detaches any mounts on the removed child; if `None`, leaves
    /// attached mounts on the `IS_DEAD` child until their parent mount is detached.
    pub fn remove_child(&self, name: &FsStr, mounts: Option<&Mounts>) {
        self.remove_child_if(name, mounts, |_| true);
    }

    /// Removes the child with the given name from the children cache if `predicate` returns `true`
    /// while holding the children write lock, and marks the removed child `IS_DEAD`.
    ///
    /// If `mounts` is `Some`, detaches any mounts on the removed child; if `None`, leaves
    /// attached mounts on the `IS_DEAD` child until their parent mount is detached.
    pub fn remove_child_if(
        &self,
        name: &FsStr,
        mounts: Option<&Mounts>,
        predicate: impl FnOnce(&DirEntryHandle) -> bool,
    ) {
        // Declare `child` before `children` so any last reference drops after releasing the lock.
        let mut child = None;
        let mut children = self.write_children();
        let removed = children.remove_if(name, |entry| {
            child = entry.upgrade();
            child.as_ref().is_none_or(predicate)
        });
        if removed.is_some()
            && let Some(child) = child
        {
            child.clear_canonical_dir_entry();
            std::mem::drop(children);
            child.destroy(mounts);
        }
    }

    /// Verifies that `name` is not a reserved `.` or `..` entry, that this entry is a directory,
    /// and that `current_task` has search (`EXEC`) permission on it.
    fn check_search_access(
        &self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
    ) -> Result<(), Errno> {
        assert!(!DirEntry::is_reserved_name(name));
        // Only directories can have children.
        if !self.node.is_dir() {
            return error!(ENOTDIR);
        }
        // The user must be able to search the directory (requires the EXEC permission).
        self.node.check_access(
            current_task,
            mount,
            Access::EXEC,
            CheckAccessReason::InternalPermissionChecks,
            self,
        )
    }

    /// Records a use of this cached entry for the dentry cache of its file system, if `can_cache`
    /// returns true.
    ///
    /// The use is recorded with `DirEntryFlags::DCACHE_REFERENCED`: an LRU dentry cache does not
    /// move entries when they are used, but gives entries with the flag set a second chance in
    /// `FileSystem::purge_old_entries`, which clears it again. Other dentry caches ignore the flag.
    /// A use only needs to be recorded once until the flag is cleared, so for an entry that is used
    /// often this is a single atomic load and `can_cache` is not called.
    fn record_dcache_use(&self, can_cache: impl FnOnce() -> bool) {
        if !self.flags.load(Ordering::Relaxed).contains(DirEntryFlags::DCACHE_REFERENCED)
            && can_cache()
        {
            self.flags.fetch_or(DirEntryFlags::DCACHE_REFERENCED, Ordering::Relaxed);
        }
    }

    /// Clears `DirEntryFlags::DCACHE_REFERENCED` and returns whether it was set.
    pub(super) fn clear_dcache_referenced(&self) -> bool {
        self.flags
            .fetch_and(!DirEntryFlags::DCACHE_REFERENCED, Ordering::Relaxed)
            .contains(DirEntryFlags::DCACHE_REFERENCED)
    }

    /// Removes `key` from `self.children` if it is currently a cached negative entry.
    pub(super) fn remove_negative_child(&self, key: &DirEntryChildKey) {
        self.children.write().remove_negative(key);
    }

    /// Retrieves a child `DirEntry` from the cache or obtains one via `create_fn`.
    ///
    /// Checks the in-memory child cache. A cached child is validated using `revalidate()` and
    /// evicted if revalidation fails. On a cache miss, or after evicting a stale child, calls
    /// `create_fn` to acquire the underlying `FsNode` and its `CreationStatus`. Nodes returned by
    /// `create_fn` are not revalidated, and `create_fn` is called at most once.
    fn get_or_create_child(
        self: &DirEntryHandle,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: LookupMode,
        create_fn: impl FnOnce(
            &DirEntryHandle,
            &MountInfo,
            &FsStr,
            bool,
        ) -> Result<(FsNodeHandle, CreationStatus), Errno>,
    ) -> Result<(DirEntryHandle, CreationStatus), Errno> {
        self.check_search_access(current_task, mount, name)?;
        if self.node.is_dead_dir() {
            return error!(ENOENT);
        }

        // Check if the child is already in children. In that case, we can simply return the
        // child if it is still valid, and we do not need to call create_fn.
        //
        // The cache is queried in its own statement so that the children lock is released before
        // checking negative-cache eligibility or revalidating/evicting the child.
        let cached = self.read_children().lookup(name);
        let child = match cached {
            CachedChild::Positive(child) => Some(child),
            CachedChild::Negative if mode != LookupMode::Create => {
                // Casefolding can shrink multi-byte UTF-8 (e.g. U+212A -> 'k'), so an overlong
                // name can collide with a cached negative key and must still return ENAMETOOLONG.
                if name.len() > NAME_MAX as usize {
                    return error!(ENAMETOOLONG);
                }
                if self.can_use_negative_cache(current_task) {
                    return error!(ENOENT);
                }
                None
            }
            CachedChild::Negative | CachedChild::Absent => None,
        };
        if let Some(child) = child {
            if !child.has_nokey_name() {
                match child.ops.revalidate(current_task, &child)? {
                    RevalidateResult::Valid => {
                        // Do not cache a child in a locked or evicted directory.
                        child.record_dcache_use(|| self.can_cache_children(current_task));
                        return Ok((child, CreationStatus::Existed));
                    }
                    RevalidateResult::Evict => {
                        // The cached child is stale. Evict it from caches without marking it
                        // `IS_DEAD` or firing deletion notifications, so `create_fn` provides a
                        // fresh entry.
                        self.evict_matching_child(name, child, &current_task.kernel().mounts);
                    }
                    RevalidateResult::Destroy => {
                        // The cached child is no longer valid. Destroy it so that `create_fn`
                        // provides a fresh node.
                        if self.remove_matching_child(name, &child) {
                            child.destroy(Some(&current_task.kernel().mounts));
                        }
                    }
                }
            }
        }

        // If another thread added the child since the check above, it is returned without being
        // revalidated because it was just added. Otherwise, create_fn provides the node.
        let mut negative_purge = NegativePurgeGuard::new(&self.node);
        let result = {
            let mut locked = self.lock_children();
            locked.get_or_create_child(
                current_task,
                mount,
                name,
                mode,
                &mut negative_purge,
                create_fn,
            )
        };
        let (child, status) = result?;
        child.node.fs().purge_old_entries();
        Ok((child, status))
    }

    // This function is only useful for tests and has some oddities.
    //
    // For example, not all the children might have been looked up yet, which
    // means the returned vector could be missing some names.
    //
    // Also, the vector might have "extra" names that are in the process of
    // being looked up. If the lookup fails, they'll be removed.
    #[cfg(test)]
    pub fn copy_child_names(&self) -> Vec<FsString> {
        let scope = RcuReadScope::new();
        self.children.read().copy_child_names(&scope)
    }

    fn remove_matching_child(&self, name: &FsStr, child: &DirEntry) -> bool {
        let mut children = self.write_children();
        if children.remove_if_child_matches(name, child) {
            child.clear_canonical_dir_entry();
            true
        } else {
            false
        }
    }

    fn internal_remove_child(&self, child: &DirEntry, child_ptr: *const DirEntry) {
        let mut children = self.write_children();
        let scope = RcuReadScope::new();
        let local_name = child.local_name.read(&scope);
        children.remove_if_child_matches(local_name, child_ptr);
        child.clear_canonical_dir_entry_at(child_ptr);
    }

    /// Notifies watchers on the current node and its parent about an event.
    pub fn notify(&self, event_mask: InotifyMask) {
        self.notify_watchers(event_mask, self.is_dead());
    }

    /// Notifies watchers on the current node and its parent about an event.
    ///
    /// Used for FSNOTIFY_EVENT_INODE events, which ignore IN_EXCL_UNLINK.
    pub fn notify_ignoring_excl_unlink(&self, event_mask: InotifyMask) {
        // We pretend that this directory entry is not dead to ignore IN_EXCL_UNLINK.
        self.notify_watchers(event_mask, false);
    }

    fn notify_parent(&self, event_mask: InotifyMask, mode: FileMode, is_dead: bool) {
        if let Some(parent) = self.parent() {
            if parent.node.has_inotify_watchers() {
                let local_name = {
                    let scope = RcuReadScope::new();
                    self.local_name.read(&scope).to_owned()
                };
                parent.node.notify(event_mask, 0, local_name.as_ref(), mode, is_dead);
            }
        }
    }

    fn notify_watchers(&self, event_mask: InotifyMask, is_dead: bool) {
        let mode = self.node.file_type();
        self.notify_parent(event_mask, mode, is_dead);
        if self.node.has_inotify_watchers() {
            self.node.notify(event_mask, 0, Default::default(), mode, is_dead);
        }
    }

    /// Notifies parents about creation, and notifies current node about link_count change.
    fn notify_creation(&self) {
        let mode = self.node.file_type();
        if Arc::strong_count(&self.node) > 1 {
            // Notify about link change only if there is already a hardlink.
            self.node.notify(InotifyMask::ATTRIB, 0, Default::default(), mode, false);
        }
        self.notify_parent(InotifyMask::CREATE, mode, false);
    }

    /// Notifies watchers on the current node about deletion if this is the
    /// last hardlink, and drops the DirEntryHandle kept by Inotify.
    /// Parent is also notified about deletion.
    fn notify_deletion(&self) {
        let mode = self.node.file_type();
        if !mode.is_dir() {
            // Linux notifies link count change for non-directories.
            self.node.notify(InotifyMask::ATTRIB, 0, Default::default(), mode, false);
        }

        // This check is incorrect if there's another hard link to this FsNode that isn't in
        // memory at the moment.
        if Arc::strong_count(&self.node) == 1 {
            self.node.notify(InotifyMask::DELETE_SELF, 0, Default::default(), mode, false);
        }

        self.notify_parent(InotifyMask::DELETE, mode, false);
    }

    /// Returns true if this entry has mounts.
    pub fn has_mounts(&self) -> bool {
        self.flags().contains(DirEntryFlags::HAS_MOUNTS)
    }

    /// Returns true if this entry's parent may belong to a different `FileSystem` than `self.node`.
    ///
    /// This check is conservative: it may return true spuriously, but never returns false while
    /// the parent is on another filesystem.
    #[inline]
    pub fn has_cross_fs_parent(&self) -> bool {
        self.flags().contains(DirEntryFlags::CROSS_FS_PARENT)
    }

    /// Sets or clears [`DirEntryFlags::HAS_MOUNTS`].
    ///
    /// Callers must hold `Mounts`'s internal lock so all updates to `HAS_MOUNTS` are serialized.
    pub(super) fn set_has_mounts(&self, has_mounts: bool) {
        if has_mounts {
            self.raise_flags(DirEntryFlags::HAS_MOUNTS);
        } else {
            self.lower_flags(DirEntryFlags::HAS_MOUNTS);
        }
    }

    /// Sets [`DirEntryFlags::HAS_MOUNTS`] unless this entry is dead or evicted.
    ///
    /// Returns `Err(ENOENT)` if the entry is dead (including via [`Self::is_dead`]) or evicted,
    /// leaving `HAS_MOUNTS` unchanged. Callers must hold `Mounts`'s internal lock so all updates
    /// to `HAS_MOUNTS` are serialized.
    pub(super) fn try_set_has_mounts(&self) -> Result<(), Errno> {
        let mut flags = self.flags.load(Ordering::Acquire);
        loop {
            if flags.intersects(DirEntryFlags::IS_DEAD | DirEntryFlags::IS_EVICTED) {
                return error!(ENOENT);
            }
            if flags.contains(DirEntryFlags::HAS_MOUNTS) {
                // `HAS_MOUNTS` is already owned by an existing mount or reservation, so leave it
                // set even if `is_dead()` returns true.
                return if self.is_dead() { error!(ENOENT) } else { Ok(()) };
            }
            // `AcqRel` orders this transition strictly before or after `raise_flags(IS_DEAD)` /
            // `raise_flags(IS_EVICTED)` in `self.flags`'s modification order and pairs with the
            // `Acquire` loads in `evict_from_cache` and `enter_mount`.
            match self.flags.compare_exchange(
                flags,
                flags | DirEntryFlags::HAS_MOUNTS,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    // Re-check `is_dead()` after setting `HAS_MOUNTS` so removal state tracked
                    // outside `DirEntryFlags` (such as `FsNodeFlags::IS_DEAD_DIR`) is also
                    // rejected. Because we transitioned `HAS_MOUNTS` from 0 to 1 while holding
                    // `Mounts`'s lock, clearing it here cannot clobber another mount or
                    // reservation.
                    if self.is_dead() {
                        self.lower_flags(DirEntryFlags::HAS_MOUNTS);
                        return error!(ENOENT);
                    }
                    return Ok(());
                }
                Err(observed) => flags = observed,
            }
        }
    }

    /// Returns true if this entry has a submount in `parent_mount`.
    fn has_submount(self: &Arc<Self>, parent_mount: &MountInfo) -> bool {
        self.has_mounts() && parent_mount.as_ref().is_some_and(|mount| mount.has_submount(self))
    }

    /// Verifies this directory has nothing mounted on it.
    fn require_no_mounts(self: &Arc<Self>, parent_mount: &MountInfo) -> Result<(), Errno> {
        if self.has_submount(parent_mount) {
            return error!(EBUSY);
        }
        Ok(())
    }
}

/// Returns whether two filenames are equal under Unicode casefolding + NFD normalization
/// (matching `canonicalize_name`), without allocating intermediate buffers.
fn names_equal_casefold(a: &FsStr, b: &FsStr) -> bool {
    match (std::str::from_utf8(a), std::str::from_utf8(b)) {
        (Ok(a), Ok(b)) => CasefoldStr::new(a) == CasefoldStr::new(b),
        (Err(_), Err(_)) => a == b,
        _ => false,
    }
}

/// Canonicalizes a filename into its casefolded, NFD-normalized byte representation on the stack.
/// Non-UTF-8 filenames are preserved as raw bytes.
#[inline]
fn canonicalize_name(name: impl AsRef<[u8]>) -> SmallVec<[u8; NAME_MAX as usize]> {
    let name = name.as_ref();
    match std::str::from_utf8(name) {
        Ok(valid) => {
            CasefoldStr::new(valid).casefold_normalized_chars().flat_map(utf8_bytes).collect()
        }
        Err(_) => SmallVec::from_slice(name),
    }
}

/// A canonicalized key stored in the directory entry cache.
///
/// Stores pre-casefolded, NFD-normalized UTF-8 bytes (for casefolded directories) or raw bytes
/// (for case-sensitive directories and non-UTF-8 filenames).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct DirEntryChildKey(FlyByteStr);

const _: () = assert!(std::mem::size_of::<DirEntryChildKey>() == std::mem::size_of::<usize>());

impl DirEntryChildKey {
    fn new(name: &FsStr, casefold: bool) -> Self {
        if casefold {
            Self(FlyByteStr::from(canonicalize_name(name).as_slice()))
        } else {
            Self(FlyByteStr::from(name))
        }
    }
}

impl std::borrow::Borrow<FsStr> for DirEntryChildKey {
    fn borrow(&self) -> &FsStr {
        self.0.as_bstr()
    }
}

/// A cached child slot in [`DirEntryChildren`], using `Weak`'s null-pointer niche so storing
/// negative entries adds zero bytes per entry or per directory.
#[derive(Debug)]
enum DirEntryChild {
    Positive(Weak<DirEntry>),
    Negative,
}

const _: () =
    assert!(std::mem::size_of::<DirEntryChild>() == std::mem::size_of::<Weak<DirEntry>>());

impl DirEntryChild {
    fn as_positive(&self) -> Option<&Weak<DirEntry>> {
        match self {
            Self::Positive(weak) => Some(weak),
            Self::Negative => None,
        }
    }

    fn into_positive(self) -> Option<Weak<DirEntry>> {
        match self {
            Self::Positive(weak) => Some(weak),
            Self::Negative => None,
        }
    }

    fn upgrade(&self) -> Option<DirEntryHandle> {
        self.as_positive().and_then(Weak::upgrade)
    }
}

enum CachedChild {
    Positive(DirEntryHandle),
    Negative,
    Absent,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LookupMode {
    Lookup,
    LookupNoNegativeInsert,
    Create,
}

/// Defers [`FileSystem::purge_old_negative_entries`] until directory and rename locks are dropped.
struct NegativePurgeGuard<'a> {
    node: &'a FsNode,
    needed: bool,
}

impl<'a> NegativePurgeGuard<'a> {
    fn new(node: &'a FsNode) -> Self {
        Self { node, needed: false }
    }
}

impl Drop for NegativePurgeGuard<'_> {
    fn drop(&mut self) {
        if self.needed
            && let Some(fs) = self.node.try_fs()
        {
            fs.purge_old_negative_entries();
        }
    }
}

/// Cached child directory entries of a directory.
///
/// Keys stored in this map are strictly internal to the VFS cache and are never exposed back to
/// userspace. Directory listings (`readdir`) query the underlying filesystem directly for canonical
/// on-disk names, while individual child entries track their associated lookup/creation name in
/// [`DirEntry::local_name`].
///
/// Casefolding is stored in [`DirEntryFlags::CASEFOLD`] rather than here to avoid padding every
/// [`DirEntry`]. Name-keyed access goes through [`DirEntryChildrenGuard`], which pairs a lock guard
/// with that flag.
#[derive(Default, Debug)]
pub(super) struct DirEntryChildren {
    entries: BTreeMap<DirEntryChildKey, DirEntryChild>,
}

const _: () = assert!(
    std::mem::size_of::<DirEntryChildren>()
        == std::mem::size_of::<BTreeMap<DirEntryChildKey, DirEntryChild>>()
);

impl DirEntryChildren {
    /// Iterates over cached positive child entries in key order.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&DirEntryChildKey, &Weak<DirEntry>)> {
        self.entries.iter().filter_map(|(k, v)| Some((k, v.as_positive()?)))
    }

    /// Iterates over cached positive child entries within `range` in key order.
    pub(super) fn range(
        &self,
        range: impl RangeBounds<DirEntryChildKey>,
    ) -> impl Iterator<Item = (&DirEntryChildKey, &Weak<DirEntry>)> {
        self.entries.range(range).filter_map(|(k, v)| Some((k, v.as_positive()?)))
    }

    /// Returns true if any cached positive child entry still has a live strong reference.
    ///
    /// In `CacheMode::Permanent` filesystems, live children are retained until unlinked, whereas
    /// stale or dropped entries have `strong_count() == 0`.
    ///
    /// Callers hold the parent's `children` write lock, so this checks `strong_count()` instead of
    /// calling `upgrade()`: upgrading could acquire and drop the last [`DirEntryHandle`] while
    /// holding the write lock, whose `Drop` re-acquires the parent's `children` write lock and
    /// would deadlock.
    fn has_live_children(&self) -> bool {
        self.iter().any(|(_, weak)| weak.strong_count() > 0)
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    #[cfg(test)]
    /// Extracts a snapshot of all active child names, retaining the exact casing currently
    /// stored on each child node and filtering out dropped entries.
    fn copy_child_names(&self, scope: &RcuReadScope) -> Vec<FsString> {
        self.entries
            .values()
            .filter_map(|child| child.upgrade().map(|c| c.local_name.read(scope).to_owned()))
            .collect()
    }

    fn clear(&mut self) {
        self.entries.clear();
    }

    fn remove_negative(&mut self, key: &DirEntryChildKey) {
        if matches!(self.entries.get(key), Some(DirEntryChild::Negative)) {
            self.entries.remove(key);
        }
    }

    /// Removes and yields all cached weak child entries.
    fn drain(&mut self) -> impl Iterator<Item = Weak<DirEntry>> {
        std::mem::take(&mut self.entries).into_values().filter_map(DirEntryChild::into_positive)
    }
}

/// Locked view over a directory's [`DirEntryChildren`] paired with its [`DirEntryFlags::CASEFOLD`]
/// state.
struct DirEntryChildrenGuard<G> {
    children: G,
    casefold: bool,
}

type DirEntryChildrenReadGuard<'a> = DirEntryChildrenGuard<LockDepReadGuard<'a, DirEntryChildren>>;
type DirEntryChildrenWriteGuard<'a> =
    DirEntryChildrenGuard<LockDepWriteGuard<'a, DirEntryChildren>>;

impl<G> DirEntryChildrenGuard<G> {
    fn new(children: G, casefold: bool) -> Self {
        Self { children, casefold }
    }
}

impl<G: Deref<Target = DirEntryChildren>> DirEntryChildrenGuard<G> {
    fn entry(&self, name: &FsStr) -> Option<&DirEntryChild> {
        if self.casefold {
            let key = canonicalize_name(name);
            self.children.entries.get(FsStr::new(&key))
        } else {
            self.children.entries.get(name)
        }
    }

    fn lookup(&self, name: &FsStr) -> CachedChild {
        match self.entry(name) {
            Some(DirEntryChild::Positive(weak)) => {
                weak.upgrade().map_or(CachedChild::Absent, CachedChild::Positive)
            }
            Some(DirEntryChild::Negative) => CachedChild::Negative,
            None => CachedChild::Absent,
        }
    }

    /// Looks up a positive child entry by name.
    fn get(&self, name: &FsStr) -> Option<&Weak<DirEntry>> {
        self.entry(name).and_then(DirEntryChild::as_positive)
    }

    #[cfg(test)]
    fn is_casefold(&self) -> bool {
        self.casefold
    }
}

impl<G: DerefMut<Target = DirEntryChildren>> DirEntryChildrenGuard<G> {
    /// Inserts a child into the directory cache under `name`, returning the weak reference
    /// previously stored under this name, if any.
    fn insert(&mut self, name: &FsStr, child: Weak<DirEntry>) -> Option<Weak<DirEntry>> {
        self.children
            .entries
            .insert(DirEntryChildKey::new(name, self.casefold), DirEntryChild::Positive(child))
            .and_then(DirEntryChild::into_positive)
    }

    fn insert_negative(&mut self, name: &FsStr) -> DirEntryChildKey {
        let key = DirEntryChildKey::new(name, self.casefold);
        self.children.entries.insert(key.clone(), DirEntryChild::Negative);
        key
    }

    /// Removes a child from the directory cache by name, returning the stored key and cached
    /// entry if present.
    fn remove_entry(&mut self, name: &FsStr) -> Option<(DirEntryChildKey, DirEntryChild)> {
        if self.casefold {
            let key = canonicalize_name(name);
            self.children.entries.remove_entry(FsStr::new(&key))
        } else {
            self.children.entries.remove_entry(name)
        }
    }

    /// Removes a child from the directory cache by name, returning the weak reference
    /// previously stored under this name, if any.
    fn remove(&mut self, name: &FsStr) -> Option<Weak<DirEntry>> {
        self.remove_entry(name).and_then(|(_, child)| child.into_positive())
    }

    /// Removes the cached entry for `name` if `predicate` returns `true`, returning the removed
    /// entry.
    ///
    /// `predicate` runs while holding the parent's `children` write lock, so it must not drop an
    /// upgraded [`DirEntryHandle`] (whose `Drop` re-acquires the parent's `children` write lock).
    fn remove_if(
        &mut self,
        name: &FsStr,
        predicate: impl FnOnce(&DirEntryChild) -> bool,
    ) -> Option<DirEntryChild> {
        // Optimistically remove by borrowed `&FsStr` and reinsert the existing key on `false`
        // rather than using `BTreeMap::entry`, which requires constructing an owned
        // `DirEntryChildKey` (`FlyByteStr`) up front and would lock the global flyweights cache
        // for names longer than 7 bytes.
        //
        // TODO(https://github.com/rust-lang/rust/issues/107540): Switch to
        // `BTreeMap::lower_bound_mut` (`peek_next` + `remove_next`) once `btree_cursors`
        // stabilizes, to inspect and conditionally remove in place without reinserting on `false`.
        let (key, child) = self.remove_entry(name)?;
        if predicate(&child) {
            Some(child)
        } else {
            self.children.entries.insert(key, child);
            None
        }
    }

    /// Removes a child entry if the cached positive weak reference matches `expected_child`,
    /// which is never dereferenced and must stay pinned (via a live `Arc` or `Weak`) to the
    /// child's original `Arc` address to prevent reuse. Returns `true` if the entry was found and
    /// removed.
    fn remove_if_child_matches(&mut self, name: &FsStr, expected_child: *const DirEntry) -> bool {
        self.remove_if(name, |child| {
            child
                .as_positive()
                .is_some_and(|weak_child| std::ptr::eq(weak_child.as_ptr(), expected_child))
        })
        .is_some()
    }
}

struct DirEntryLockedChildren<'a> {
    entry: &'a DirEntryHandle,
    children: DirEntryChildrenWriteGuard<'a>,
}

impl<'a> DirEntryLockedChildren<'a> {
    fn new(entry: &'a DirEntryHandle, children: LockDepWriteGuard<'a, DirEntryChildren>) -> Self {
        let casefold = entry.is_casefold(&children);
        Self { entry, children: DirEntryChildrenGuard::new(children, casefold) }
    }
}

/// Represents whether a node was freshly created or already existed on the underlying
/// filesystem.
#[derive(Debug)]
pub enum CreationStatus {
    /// The node was newly created. Updates directory ctime/mtime and carries any
    /// [`MountWriteGuard`] acquired during creation.
    Created(Option<MountWriteGuard>),
    /// The node already existed (e.g., found in the cache, or resolved via lookup or pipelined
    /// lookup).
    Existed,
}

enum PrepareGetOrCreate {
    Hit(DirEntryHandle),
    Create { parent_key_gen_before: Result<Option<u64>, Errno>, known_absent: bool },
}

impl<'a> DirEntryLockedChildren<'a> {
    fn seed_negative(&mut self, name: &FsStr, negative_purge: &mut NegativePurgeGuard<'_>) {
        let key = self.children.insert_negative(name);
        negative_purge.needed |= self.entry.node.fs().did_insert_negative_entry(self.entry, key);
    }

    fn component_lookup(
        &mut self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        negative_purge: &mut NegativePurgeGuard<'_>,
    ) -> Result<DirEntryHandle, Errno> {
        self.entry.check_search_access(current_task, mount, name)?;
        self.lookup_child_unchecked(current_task, mount, name, LookupMode::Lookup, negative_purge)
    }

    /// Looks up `name` in `self` without checking search (`Access::EXEC`) access.
    ///
    /// Callers must have already verified search access on `self.entry` via
    /// [`DirEntry::check_search_access`].
    fn lookup_child_unchecked(
        &mut self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: LookupMode,
        negative_purge: &mut NegativePurgeGuard<'_>,
    ) -> Result<DirEntryHandle, Errno> {
        let (node, _) = self.get_or_create_child(
            current_task,
            mount,
            name,
            mode,
            negative_purge,
            |d, _mount, name, _known_absent| {
                Ok((d.node.ops().lookup(d, current_task, name)?, CreationStatus::Existed))
            },
        )?;
        Ok(node)
    }

    fn prepare_get_or_create_child(
        &mut self,
        current_task: &CurrentTask,
        name: &FsStr,
        mode: LookupMode,
    ) -> Result<PrepareGetOrCreate, Errno> {
        if self.entry.node.is_dead_dir() {
            return error!(ENOENT);
        }
        let cached_negative = match self.children.lookup(name) {
            CachedChild::Positive(child) => {
                debug_assert!(!child.has_nokey_name());
                debug_assert!(!self.entry.is_evicted());
                // Do not cache a child in a locked, evicted, or dead directory.
                child.record_dcache_use(|| self.entry.can_cache_children(current_task));
                return Ok(PrepareGetOrCreate::Hit(child));
            }
            CachedChild::Negative => {
                debug_assert!(!self.entry.is_evicted());
                true
            }
            CachedChild::Absent => false,
        };
        if name.len() > NAME_MAX as usize {
            return error!(ENAMETOOLONG);
        }
        // Snapshot the directory's lock state and per-key generation before calling `create_fn`
        // (unencrypted directories return `Ok(None)` without touching `CryptService`). Each
        // installation of a wrapping key assigns a fresh per-key generation, so matching
        // `Ok(Some(g0))` snapshots before and after the lookup RPC prove this directory's key
        // stayed present throughout without false positives from unrelated keys. This prevents an
        // unlock -> lock -> unlock ABA race from caching a false negative on `ENOENT` or dropping
        // `NO_KEY` / caching a no-key node on a positive lookup.
        let parent_key_gen_before =
            self.entry.node.unlocked_fscrypt_generation(&self.entry.node.info());
        let parent_unlocked_before = parent_key_gen_before.is_ok();
        let can_use_negative = cached_negative
            && parent_unlocked_before
            && !self.entry.is_uncached()
            && self.entry.node.fs().can_cache_negative_dentries();
        if cached_negative {
            if mode != LookupMode::Create && can_use_negative {
                return error!(ENOENT);
            }
            self.children.remove(name);
        }
        Ok(PrepareGetOrCreate::Create {
            parent_key_gen_before,
            known_absent: mode == LookupMode::Create && can_use_negative,
        })
    }

    fn finish_get_or_create_child(
        &mut self,
        current_task: &CurrentTask,
        name: &FsStr,
        node: FsNodeHandle,
        status: CreationStatus,
        parent_key_gen_before: &Result<Option<u64>, Errno>,
    ) -> Result<(DirEntryHandle, CreationStatus), Errno> {
        let node_mode = node.info().mode;
        assert!(
            node_mode & FileMode::IFMT != FileMode::EMPTY,
            "FsNode initialization did not populate the FileMode in FsNodeInfo."
        );

        let parent_unlocked_before = parent_key_gen_before.is_ok();
        let parent_unlocked =
            self.entry.node.fscrypt_unlocked_since(&self.entry.node.info(), parent_key_gen_before);
        let parent_uncached = self.entry.is_uncached();

        let is_nokey_lookup = !parent_unlocked_before
            || (matches!(status, CreationStatus::Existed) && !parent_unlocked);
        let reusable_dir = if node_mode.is_dir() && !parent_uncached {
            let candidate = {
                let canonical = node.canonical_dir_entry.lock();
                if std::ptr::eq(canonical.parent.as_ptr(), Arc::as_ptr(self.entry)) {
                    canonical.entry.upgrade()
                } else {
                    None
                }
            };
            // Only splice canonical directory entries across fscrypt NO_KEY transitions
            // (unlock/relock). Outside NO_KEY transitions (for example, an external same-parent
            // rename on an uncached mount), reusing the entry would silently relocate it and any
            // attached submounts onto the new name instead of letting revalidation evict the
            // stale entry. Defer dropping any rejected entry while holding `self.children` so
            // `DirEntry::drop` cannot re-enter `internal_remove_child` if the last external
            // reference vanished concurrently.
            match candidate {
                Some(entry) if entry.has_nokey_name() || is_nokey_lookup => Some(entry),
                Some(rejected) => {
                    DirEntry::drop_deferred(rejected);
                    None
                }
                None => None,
            }
        } else {
            None
        };

        let child = if let Some(entry) = reusable_dir {
            let old_name = {
                let scope = RcuReadScope::new();
                let current_name = entry.local_name(&scope);
                (current_name != name).then(|| current_name.to_owned())
            };
            if let Some(old_name) = old_name {
                self.children.remove_if_child_matches(old_name.as_ref(), Arc::as_ptr(&entry));
                entry.local_name.update(name.to_owned());
            }
            entry
        } else {
            let child = DirEntry::new_uncached(node, Some(self.entry.clone()), name.to_owned());
            if let Err(err) = security::fs_node_init_with_dentry(current_task, &child) {
                // Null out the `parent` reference from `child` otherwise dropping `child` will
                // attempt to remove itself from `parent`, triggering a deadlock with `self`.
                child.parent.update(None);
                return Err(err);
            }
            if node_mode.is_dir() && !parent_uncached {
                *child.node.canonical_dir_entry.lock() = CanonicalDirEntry {
                    parent: Arc::downgrade(self.entry),
                    entry: Arc::downgrade(&child),
                };
            }
            child
        };

        if parent_uncached {
            child.raise_flags(DirEntryFlags::IS_EVICTED);
        }
        if is_nokey_lookup {
            child.raise_flags(DirEntryFlags::NO_KEY);
        } else {
            child.lower_flags(DirEntryFlags::NO_KEY);
        }

        // Do not cache a child in a locked, evicted, or dead directory.
        if parent_unlocked && !parent_uncached {
            self.children.insert(name, Arc::downgrade(&child));
            child.node.fs().did_create_dir_entry(&child);
        } else {
            child.node.fs().will_destroy_dir_entry(&child);
        }

        Ok((child, status))
    }

    fn get_or_create_child(
        &mut self,
        current_task: &CurrentTask,
        mount: &MountInfo,
        name: &FsStr,
        mode: LookupMode,
        negative_purge: &mut NegativePurgeGuard<'_>,
        create_fn: impl FnOnce(
            &DirEntryHandle,
            &MountInfo,
            &FsStr,
            bool,
        ) -> Result<(FsNodeHandle, CreationStatus), Errno>,
    ) -> Result<(DirEntryHandle, CreationStatus), Errno> {
        let (parent_key_gen_before, known_absent) =
            match self.prepare_get_or_create_child(current_task, name, mode)? {
                PrepareGetOrCreate::Hit(child) => return Ok((child, CreationStatus::Existed)),
                PrepareGetOrCreate::Create { parent_key_gen_before, known_absent } => {
                    (parent_key_gen_before, known_absent)
                }
            };

        let (node, status) = match create_fn(self.entry, mount, name, known_absent) {
            Ok(res) => res,
            Err(err) => {
                if err == ENOENT
                    && mode == LookupMode::Lookup
                    && !self.entry.is_uncached()
                    && self.entry.node.fs().can_cache_negative_dentries()
                    && self
                        .entry
                        .node
                        .fscrypt_unlocked_since(&self.entry.node.info(), &parent_key_gen_before)
                {
                    self.seed_negative(name, negative_purge);
                }
                return Err(err);
            }
        };

        self.finish_get_or_create_child(current_task, name, node, status, &parent_key_gen_before)
    }
}

impl fmt::Debug for DirEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DirEntry")
            .field("fs", &self.node.fs().name())
            .field("path", &self.fs_relative_path())
            .finish()
    }
}

/// Holds a file system's `rename_mutex` for the duration of a rename.
///
/// `RenameGuard` locks unrelated parents, or two entries for the same node, in address order,
/// which can contradict the parent-to-child lock order recorded elsewhere. When dropped, this
/// clears the `tracing-mutex` dependencies of the parents' locks before releasing
/// `rename_mutex`, so the address-order edge does not outlive the rename on any exit path,
/// including errors.
struct RenameLock<'a> {
    old_parent: &'a DirEntryHandle,
    new_parent: &'a DirEntryHandle,
    _guard: LockDepGuard<'a, FileSystemRenameToken>,
}

impl<'a> RenameLock<'a> {
    fn new(
        fs: &'a FileSystemHandle,
        old_parent: &'a DirEntryHandle,
        new_parent: &'a DirEntryHandle,
    ) -> Self {
        Self { old_parent, new_parent, _guard: fs.rename_mutex.lock() }
    }
}

impl Drop for RenameLock<'_> {
    fn drop(&mut self) {
        // SAFETY: Address-order acquisitions of these locks only happen in `RenameGuard` while
        // `rename_mutex` is held, and it is still held here (`_guard` is dropped after this
        // body runs), so clearing their recorded order cannot mask a real deadlock.
        unsafe {
            for parent in [self.old_parent, self.new_parent] {
                parent.children.reset_dependencies();
                parent.node.info_lock().reset_dependencies();
            }
        }
    }
}

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
enum RenameRelationship {
    SameEntry,
    SameNode,
    NewIsDescendant,
    OldIsDescendant,
    Independent,
}

struct RenameGuard<'a> {
    old_parent_guard: DirEntryLockedChildren<'a>,
    new_parent_guard: Option<DirEntryLockedChildren<'a>>,
    relationship: RenameRelationship,
}

impl<'a> RenameGuard<'a> {
    fn lock(old_parent: &'a DirEntryHandle, new_parent: &'a DirEntryHandle) -> Self {
        if Arc::ptr_eq(old_parent, new_parent) {
            let old_parent_guard = old_parent.lock_children();
            Self {
                old_parent_guard,
                new_parent_guard: None,
                relationship: RenameRelationship::SameEntry,
            }
        } else if Arc::ptr_eq(&old_parent.node, &new_parent.node) {
            let (g1, g2) =
                starnix_sync::ordered_write_lock(&old_parent.children, &new_parent.children);
            let old_parent_guard = DirEntryLockedChildren::new(old_parent, g1);
            let new_parent_guard = DirEntryLockedChildren::new(new_parent, g2);
            Self {
                old_parent_guard,
                new_parent_guard: Some(new_parent_guard),
                relationship: RenameRelationship::SameNode,
            }
        } else if new_parent.is_descendant_node_of(old_parent) {
            let old_parent_guard = old_parent.lock_children();
            let _token = allow_subclass();
            let new_parent_guard = new_parent.lock_children();
            Self {
                old_parent_guard,
                new_parent_guard: Some(new_parent_guard),
                relationship: RenameRelationship::NewIsDescendant,
            }
        } else if old_parent.is_descendant_node_of(new_parent) {
            let new_parent_guard = new_parent.lock_children();
            let _token = allow_subclass();
            let old_parent_guard = old_parent.lock_children();
            Self {
                old_parent_guard,
                new_parent_guard: Some(new_parent_guard),
                relationship: RenameRelationship::OldIsDescendant,
            }
        } else {
            // Independent directories can be locked in address order.
            let (g1, g2) =
                starnix_sync::ordered_write_lock(&old_parent.children, &new_parent.children);
            let old_parent_guard = DirEntryLockedChildren::new(old_parent, g1);
            let new_parent_guard = DirEntryLockedChildren::new(new_parent, g2);
            Self {
                old_parent_guard,
                new_parent_guard: Some(new_parent_guard),
                relationship: RenameRelationship::Independent,
            }
        }
    }

    /// Consumes the `RenameGuard` (which only holds children locks) and locks the `info`
    /// of the parent directories in a safe order to prevent deadlocks. Returns a
    /// `RenameContext` which encapsulates all acquired locks (both children and info).
    fn lock_info(
        self,
        old_parent: &'a DirEntryHandle,
        new_parent: &'a DirEntryHandle,
        renamed: &'a DirEntryHandle,
        replaced: Option<&'a DirEntryHandle>,
    ) -> RenameContext<'a> {
        let (g1, g2) = match self.relationship {
            RenameRelationship::SameEntry | RenameRelationship::SameNode => {
                (old_parent.node.info_lock().write(), None)
            }
            RenameRelationship::NewIsDescendant => {
                let g1 = old_parent.node.info_lock().write();
                let _token = allow_subclass();
                let g2 = new_parent.node.info_lock().write();
                (g1, Some(g2))
            }
            RenameRelationship::OldIsDescendant => {
                let g2 = new_parent.node.info_lock().write();
                let _token = allow_subclass();
                let g1 = old_parent.node.info_lock().write();
                (g1, Some(g2))
            }
            RenameRelationship::Independent => {
                let (g1, g2) = starnix_sync::ordered_write_lock(
                    old_parent.node.info_lock(),
                    new_parent.node.info_lock(),
                );
                (g1, Some(g2))
            }
        };

        RenameContext {
            renamed,
            replaced,
            old_parent_guard: self.old_parent_guard,
            new_parent_guard: self.new_parent_guard,
            old_parent_info_guard: g1,
            new_parent_info_guard: g2,
        }
    }

    fn old_parent_children(&mut self) -> &mut DirEntryLockedChildren<'a> {
        &mut self.old_parent_guard
    }

    fn new_parent_children(&mut self) -> &mut DirEntryLockedChildren<'a> {
        if let Some(new_guard) = self.new_parent_guard.as_mut() {
            new_guard
        } else {
            &mut self.old_parent_guard
        }
    }
}

/// A context that holds the locked children and info of the parents during a
/// rename operation.
///
/// The context write-locks the parent directories' `children` (`old_parent`,
/// `new_parent`) and holds parent `FsNodeInfo` locks using guard `G`
/// (defaulting to a write guard). These parent locks are held for the duration
/// of the context's lifetime, preventing concurrent modifications to the
/// parents.
///
/// Child nodes (`renamed` and `replaced`) are *not* locked upon
/// construction. To query properties of the children (like whether they are
/// directories) without risking deadlocks, use the provided helper methods
/// (`renamed_is_dir`, `replaced_is_dir`) instead of locking them directly.
pub struct RenameContext<'a, G = LockDepWriteGuard<'a, crate::vfs::FsNodeInfo>> {
    pub renamed: &'a DirEntryHandle,
    pub replaced: Option<&'a DirEntryHandle>,
    old_parent_guard: DirEntryLockedChildren<'a>,
    new_parent_guard: Option<DirEntryLockedChildren<'a>>,
    old_parent_info_guard: G,
    new_parent_info_guard: Option<G>,
}

impl<'a, G: Deref<Target = crate::vfs::FsNodeInfo>> RenameContext<'a, G> {
    /// Returns whether the renamed child node is a directory.
    ///
    /// This method safely handles child info locking under the parent locks.
    /// If the renamed node is same as a parent (which is already locked),
    /// it uses the parent's guard to avoid self-deadlock. Otherwise, it
    /// locks the child info using `allow_subclass`.
    pub fn renamed_is_dir(&self) -> bool {
        self.is_dir(&self.renamed.node)
    }

    /// Returns whether the replaced child node is a directory.
    ///
    /// Returns `false` if `replaced` is `None`.
    ///
    /// This method safely handles child info locking under the parent locks.
    /// If the replaced node is same as a parent (which is already locked),
    /// it uses the parent's guard to avoid self-deadlock. Otherwise, it
    /// locks the child info using `allow_subclass`.
    pub fn replaced_is_dir(&self) -> bool {
        self.replaced.map(|r| self.is_dir(&r.node)).unwrap_or(false)
    }

    /// Returns the old parent directory entry handle.
    ///
    /// The old parent's child list is write-locked for the lifetime of the
    /// context.
    pub fn old_parent(&self) -> &DirEntryHandle {
        self.old_parent_guard.entry
    }

    /// Returns the new parent directory entry handle.
    ///
    /// The new parent's child list is write-locked for the lifetime of the
    /// context.
    pub fn new_parent(&self) -> &DirEntryHandle {
        self.new_parent_guard.as_ref().map(|g| g.entry).unwrap_or(self.old_parent_guard.entry)
    }

    /// Returns a shared reference to the `FsNodeInfo` of the old parent
    /// directory.
    pub fn old_parent_info(&self) -> &crate::vfs::FsNodeInfo {
        &self.old_parent_info_guard
    }
    /// Returns a shared reference to the `FsNodeInfo` of the new parent
    /// directory.
    ///
    /// Returns `None` if `new_parent` shares the same `FsNode` as `old_parent`.
    pub fn new_parent_info(&self) -> Option<&crate::vfs::FsNodeInfo> {
        self.new_parent_info_guard.as_deref()
    }

    fn new_parent_children(&mut self) -> &mut DirEntryLockedChildren<'a> {
        self.new_parent_guard.as_mut().unwrap_or(&mut self.old_parent_guard)
    }

    fn old_parent_children(&mut self) -> &mut DirEntryLockedChildren<'a> {
        &mut self.old_parent_guard
    }

    fn is_dir(&self, node: &FsNodeHandle) -> bool {
        if Arc::ptr_eq(node, &self.old_parent().node) {
            self.old_parent_info_guard.mode.is_dir()
        } else if Arc::ptr_eq(node, &self.new_parent().node) {
            self.new_parent_info_guard
                .as_ref()
                .map(|g| g.mode.is_dir())
                .unwrap_or_else(|| self.old_parent_info_guard.mode.is_dir())
        } else {
            let _token = allow_subclass();
            node.is_dir()
        }
    }
}

impl<'a> RenameContext<'a> {
    /// Returns mutable references to the `FsNodeInfo` of both parent
    /// directories.
    ///
    /// The references are returned as a tuple to allow them to be borrowed
    /// mutably at the same time (e.g., to update link counts in both).
    ///
    /// If `new_parent` shares the same `FsNode` as `old_parent`, the second
    /// element of the tuple will be `None` to prevent mutable aliasing of the
    /// same guard.
    pub fn parent_infos_mut(
        &mut self,
    ) -> (&mut crate::vfs::FsNodeInfo, Option<&mut crate::vfs::FsNodeInfo>) {
        let old = &mut *self.old_parent_info_guard;
        let new = self.new_parent_info_guard.as_mut().map(|g| &mut **g);
        (old, new)
    }
}

/// The Drop trait for DirEntry removes the entry from the child list of the
/// parent entry, which means we cannot drop DirEntry objects while holding a
/// lock on the parent's child list.
impl Drop for DirEntry {
    fn drop(&mut self) {
        self.unlink_from_parent(self);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tmpfs::TmpFs;
    use crate::testing::{PanickingFile, spawn_kernel_and_run, spawn_kernel_with_selinux_and_run};
    use crate::vfs::inotify_hook::{InotifyWatchers, NotifyHook};
    use crate::vfs::pseudo::simple_directory::SimpleDirectory;
    use crate::vfs::{
        CacheConfig, CacheMode, DirectoryEntryType, DirentSink, FileOps, FileSystem,
        FileSystemHandle, FileSystemOps, FileSystemOptions, FsNode, FsNodeOps, FscryptPolicyFlags,
        LookupContext, MemoryDirectoryFile, Namespace, SpecialNode, SymlinkNode, ValueOrSize,
        WdNumber, WhatToMount, fs_node_impl_not_dir,
    };
    use assert_matches::assert_matches;
    use fs_args::MountParams;
    use fuchsia_runtime::UtcInstant;
    use linux_uapi::XATTR_NAME_SELINUX;
    use starnix_crypt::CryptService;
    use starnix_sync::Mutex;
    use starnix_types::vfs::default_statfs;
    use starnix_uapi::arc_key::WeakKey;
    use starnix_uapi::auth::{Credentials, FsCred};
    use starnix_uapi::device_id::DeviceId;
    use starnix_uapi::file_mode::mode;
    use starnix_uapi::mount_flags::MountpointFlags;
    use starnix_uapi::signals::SIGCHLD;
    use starnix_uapi::unmount_flags::UnmountFlags;
    use starnix_uapi::vfs::ResolveFlags;
    use starnix_uapi::{errno, ino_t, off_t, statfs};
    use std::sync::atomic::AtomicUsize;

    #[fuchsia::test]
    async fn test_dir_entry_debug() {
        spawn_kernel_and_run(async |current_task| {
            let fs = current_task.fs().root().entry.node.fs();
            let check = |parent: Option<&DirEntryHandle>, name: &str, expected_path: &str| {
                let node = SimpleDirectory::new().into_node(&fs, 0o755);
                let entry = DirEntry::new(node, parent.cloned(), name.into());
                assert_eq!(
                    format!("{entry:?}"),
                    format!("DirEntry {{ fs: {:?}, path: {expected_path:?} }}", fs.name())
                );
                entry
            };

            let root = check(None, "", "/");
            let bus = check(Some(&root), "bus", "/bus");
            check(Some(&bus), "pci", "/bus/pci");
            check(None, "[eventfd]", "/[eventfd]");
        })
        .await;
    }

    #[test]
    fn test_canonicalize_name() {
        let upper = canonicalize_name("FooBar.TXT");
        let lower = canonicalize_name("foobar.txt");
        let mixed = canonicalize_name("FOOBAR.TXT");
        let diff = canonicalize_name("other.txt");

        assert_eq!(upper.as_slice(), lower.as_slice());
        assert_eq!(upper.as_slice(), mixed.as_slice());
        assert_ne!(upper.as_slice(), diff.as_slice());

        // Unicode decomposed vs composed
        let composed = canonicalize_name("\u{03AA}");
        let decomposed = canonicalize_name("\u{0399}\u{0308}");
        assert_eq!(composed.as_slice(), decomposed.as_slice());

        // Unicode accent folding (e\u{0301} vs \u{00c9})
        let e_accent_lower = canonicalize_name("e\u{0301}");
        let e_accent_upper = canonicalize_name("\u{00c9}");
        assert_eq!(e_accent_lower.as_slice(), e_accent_upper.as_slice());

        // Unicode German sharp S (straße vs STRASSE)
        let strasse_lower = canonicalize_name("straße");
        let strasse_upper = canonicalize_name("STRASSE");
        assert_eq!(strasse_lower.as_slice(), strasse_upper.as_slice());

        // Non-UTF-8 preserved as-is
        let non_utf8 = canonicalize_name(b"foo\x80bar");
        assert_eq!(non_utf8.as_slice(), b"foo\x80bar");
    }

    #[test]
    fn test_names_equal_casefold() {
        assert!(names_equal_casefold("FooBar.TXT".into(), "foobar.txt".into()));
        assert!(!names_equal_casefold("FooBar.TXT".into(), "other.txt".into()));
        assert!(names_equal_casefold("\u{03AA}".into(), "\u{0399}\u{0308}".into()));
        assert!(names_equal_casefold("e\u{0301}".into(), "\u{00c9}".into()));
        assert!(names_equal_casefold("straße".into(), "STRASSE".into()));
        assert!(names_equal_casefold("foo".into(), "foo\u{00ad}".into()));
        assert!(names_equal_casefold(b"foo\x80bar".into(), b"foo\x80bar".into()));
        assert!(!names_equal_casefold(b"foo\x80bar".into(), b"FOO\x80bar".into()));
        assert!(!names_equal_casefold("foo".into(), b"foo\x80".into()));
    }

    #[test]
    fn test_dir_entry_children_casefold() {
        let mut raw_children = DirEntryChildren::default();
        let mut children =
            DirEntryChildrenGuard::new(&mut raw_children, /* casefold = */ true);

        // 1. Insert and lookup casefolded UTF-8
        children.insert("FooBar.TXT".into(), Weak::new());
        assert!(children.get("foobar.txt".into()).is_some());
        assert!(children.get("FOOBAR.TXT".into()).is_some());
        assert!(children.get("FooBar.TXT".into()).is_some());
        assert!(children.get("other.txt".into()).is_none());

        // 2. Insert valid Unicode with decomposed/composed characters
        children.insert("\u{03AA}".into(), Weak::new());
        assert!(children.get("\u{0399}\u{0308}".into()).is_some());

        // 3. Insert non-UTF-8
        children.insert(b"foo\x80bar".into(), Weak::new());
        assert!(children.get(b"foo\x80bar".into()).is_some());
        assert!(children.get(b"FOO\x80bar".into()).is_none());

        // 4. Removal
        assert!(children.remove("FOOBAR.TXT".into()).is_some());
        assert!(children.get("foobar.txt".into()).is_none());
        assert!(children.remove("\u{0399}\u{0308}".into()).is_some());
        assert!(children.get("\u{03AA}".into()).is_none());
        assert!(children.remove(b"foo\x80bar".into()).is_some());
        assert!(children.get(b"foo\x80bar".into()).is_none());
        assert!(raw_children.is_empty());
    }

    #[::fuchsia::test]
    async fn test_dir_entry_casefold_flag() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs_with_options(
                current_task.kernel(),
                FileSystemOptions {
                    params: MountParams::parse("casefold".into()).expect("parse casefold"),
                    ..Default::default()
                },
            )
            .expect("create casefold tmpfs");
            let dir = fs.root().create_dir(current_task, "cf".into()).expect("create cf");
            assert!(!dir.read_children().is_casefold());

            // Seed a stale cached entry, then toggle casefolding and verify the flag updates and
            // cached entries are cleared.
            dir.write_children().insert("Foo.TXT".into(), Weak::new());
            assert!(!dir.children.read().is_empty());

            dir.set_casefold(current_task, true).expect("enable casefold");
            assert!(dir.read_children().is_casefold());
            assert!(dir.children.read().is_empty());

            // Child directories inherit `CASEFOLD` from their `FsNodeInfo` on creation.
            let sub = dir.create_dir(current_task, "Sub".into()).expect("create Sub");
            assert!(sub.read_children().is_casefold());
            assert!(dir.read_children().get("sub".into()).is_some());

            // A no-op `set_casefold` must preserve cached entries.
            dir.set_casefold(current_task, true).expect("no-op enable casefold");
            assert!(dir.read_children().is_casefold());
            assert!(dir.read_children().get("sub".into()).is_some());

            // A failing `set_casefold` must leave both `CASEFOLD` and cached entries intact.
            let unprivileged_creds = Credentials::with_ids(1000, 1000).into();
            let err = current_task
                .override_creds(unprivileged_creds, || dir.set_casefold(current_task, false));
            assert_eq!(err, error!(EPERM));
            assert!(dir.read_children().is_casefold());
            assert!(dir.read_children().get("sub".into()).is_some());

            let plain_fs = TmpFs::new_fs(current_task.kernel());
            let plain_dir =
                plain_fs.root().create_dir(current_task, "plain".into()).expect("create plain");
            plain_dir.write_children().insert("Keep.TXT".into(), Weak::new());
            assert_eq!(plain_dir.set_casefold(current_task, true), error!(ENOTSUP));
            assert!(!plain_dir.read_children().is_casefold());
            assert!(plain_dir.read_children().get("Keep.TXT".into()).is_some());

            // Disabling casefolding clears cached keys and restores case-sensitive lookups.
            sub.write_children().insert("Bar.TXT".into(), Weak::new());
            sub.set_casefold(current_task, false).expect("disable casefold");
            assert!(!sub.read_children().is_casefold());
            assert!(sub.children.read().is_empty());

            sub.write_children().insert("Bar.TXT".into(), Weak::new());
            assert!(sub.read_children().get("Bar.TXT".into()).is_some());
            assert!(sub.read_children().get("bar.txt".into()).is_none());

            // If `FsNodeInfo::casefold` already matches the target value but `CASEFOLD` is out of
            // sync (e.g., via an alias `DirEntry`), `set_casefold` still resyncs the flag and
            // clears stale cached entries.
            sub.node.update_info(|info| info.casefold = true);
            assert!(!sub.read_children().is_casefold());
            sub.set_casefold(current_task, true).expect("resync casefold");
            assert!(sub.read_children().is_casefold());
            assert!(sub.children.read().is_empty());

            // Conversely, if `CASEFOLD` is already set while `FsNodeInfo::casefold` is stale,
            // `set_casefold(true)` still resyncs `info.casefold` and clears cached entries.
            sub.write_children().insert("Baz.TXT".into(), Weak::new());
            sub.node.update_info(|info| info.casefold = false);
            assert!(sub.read_children().is_casefold());
            sub.set_casefold(current_task, true).expect("resync info.casefold");
            assert!(sub.read_children().is_casefold());
            assert!(sub.node.info().casefold);
            assert!(sub.children.read().is_empty());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_dir_entry_set_casefold_permanent_non_empty() {
        spawn_kernel_and_run(async |current_task| {
            // `CountingTestFs` enables casefold support while leaving `FsNodeOps::update_attributes`
            // as a no-op, so this directly tests `DirEntry::set_casefold`'s `CacheMode::Permanent`
            // non-empty guard.
            let (fs, _) = create_counting_fs_with_options(
                current_task,
                CacheMode::Permanent,
                CountingTestFs::default(),
            );
            assert!(fs.has_permanent_entries());
            let root = Namespace::new(fs).root();
            let dir = root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            let child = dir
                .create_node(current_task, "Child".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Child");
            // Drop the caller handle; `CacheMode::Permanent` retains the child entry.
            drop(child);

            // An unprivileged non-owner must still receive `EPERM` rather than `ENOTEMPTY` on a
            // non-empty permanent-cache directory.
            let unprivileged_creds = Credentials::with_ids(1000, 1000).into();
            let err = current_task
                .override_creds(unprivileged_creds, || dir.entry.set_casefold(current_task, true));
            assert_eq!(err, error!(EPERM));
            assert!(!dir.entry.read_children().is_casefold());
            assert!(!dir.entry.node.info().casefold);
            assert!(dir.entry.read_children().get("Child".into()).is_some());

            assert_eq!(dir.entry.set_casefold(current_task, true), error!(ENOTEMPTY));
            assert!(!dir.entry.read_children().is_casefold());
            assert!(!dir.entry.node.info().casefold);
            assert!(dir.entry.read_children().get("Child".into()).is_some());

            // Even if `info.casefold` already matches the requested value while
            // `DirEntryFlags::CASEFOLD` is out of sync, `set_casefold` must not clear `children`
            // or flip `DirEntryFlags::CASEFOLD` while a live child exists.
            dir.entry.node.update_info(|info| info.casefold = true);
            assert_eq!(dir.entry.set_casefold(current_task, true), error!(ENOTEMPTY));
            assert!(!dir.entry.read_children().is_casefold());
            assert!(dir.entry.node.info().casefold);
            assert!(dir.entry.read_children().get("Child".into()).is_some());
            dir.entry.node.update_info(|info| info.casefold = false);

            // Unlinking the child allows enabling casefolding; inserting a new live child blocks
            // disabling it (both normally and when `info.casefold` is out of sync).
            dir.unlink(
                current_task,
                "Child".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink Child");
            assert_eq!(dir.entry.set_casefold(current_task, true), Ok(()));
            assert!(dir.entry.read_children().is_casefold());
            assert!(dir.entry.node.info().casefold);

            let child2 = dir
                .create_node(current_task, "Child2".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Child2");
            drop(child2);

            assert_eq!(dir.entry.set_casefold(current_task, false), error!(ENOTEMPTY));
            assert!(dir.entry.read_children().is_casefold());
            assert!(dir.entry.node.info().casefold);
            assert!(dir.entry.read_children().get("child2".into()).is_some());

            dir.entry.node.update_info(|info| info.casefold = false);
            assert_eq!(dir.entry.set_casefold(current_task, false), error!(ENOTEMPTY));
            assert!(dir.entry.read_children().is_casefold());
            assert!(!dir.entry.node.info().casefold);
            assert!(dir.entry.read_children().get("child2".into()).is_some());
        })
        .await;
    }

    #[test]
    fn test_dir_entry_children_remove_if() {
        for casefold in [false, true] {
            let mut raw_children = DirEntryChildren::default();
            let mut children = DirEntryChildrenGuard::new(&mut raw_children, casefold);
            children.insert("LongFileName.TXT".into(), Weak::new());

            // Missing entry does not invoke the predicate.
            assert!(
                children
                    .remove_if("missing_name".into(), |_| {
                        panic!("predicate must not be called for missing entry")
                    })
                    .is_none()
            );

            let query: &FsStr =
                if casefold { "longfilename.txt".into() } else { "LongFileName.TXT".into() };

            // Returning `false` preserves the entry and its canonical key.
            assert!(children.remove_if(query, |_| false).is_none());
            assert!(children.get("LongFileName.TXT".into()).is_some());
            assert_eq!(children.get("longfilename.txt".into()).is_some(), casefold);

            // Returning `true` removes the entry.
            assert!(children.remove_if(query, |_| true).is_some());
            assert!(raw_children.is_empty());
        }
    }

    #[::fuchsia::test]
    async fn test_remove_child_if() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = fs.root();
            let mounts = Some(&current_task.kernel().mounts);

            // Missing entry does not invoke the predicate.
            root.remove_child_if("missing".into(), mounts, |_| {
                panic!("predicate must not be called for missing entry")
            });

            // Dead weak reference is removed without invoking the predicate.
            root.write_children().insert("stale_entry".into(), Weak::new());
            root.remove_child_if("stale_entry".into(), mounts, |_| {
                panic!("predicate must not be called for dead weak entry")
            });
            assert!(root.read_children().get("stale_entry".into()).is_none());

            // Negative entry is removed without invoking the predicate.
            root.write_children().insert_negative("neg_entry".into());
            root.remove_child_if("neg_entry".into(), mounts, |_| {
                panic!("predicate must not be called for negative entry")
            });
            assert!(root.read_children().entry("neg_entry".into()).is_none());

            // Live child is retained when predicate returns `false`, and removed when `true`.
            let child = root.create_dir(current_task, "live_entry".into()).expect("create dir");
            root.remove_child_if("live_entry".into(), mounts, |candidate| {
                assert!(Arc::ptr_eq(candidate, &child));
                false
            });
            assert!(!child.is_dead());
            assert!(root.read_children().get("live_entry".into()).is_some());
            assert!(child.node.canonical_dir_entry.lock().entry.upgrade().is_some());

            root.remove_child_if("live_entry".into(), mounts, |candidate| {
                assert!(Arc::ptr_eq(candidate, &child));
                true
            });
            assert!(child.is_dead());
            assert!(root.read_children().get("live_entry".into()).is_none());
            assert!(child.node.canonical_dir_entry.lock().entry.upgrade().is_none());

            // Dropping the last external reference inside a `false`-returning predicate must drop
            // the local `DirEntryHandle` after releasing `children.write()` to avoid self-deadlock.
            let uncached_node = SimpleDirectory::new().into_node(&fs, 0o755);
            let uncached =
                DirEntry::new_uncached(uncached_node, Some(root.clone()), "uncached_entry".into());
            root.write_children().insert("uncached_entry".into(), Arc::downgrade(&uncached));
            let mut external = Some(uncached);
            root.remove_child_if("uncached_entry".into(), mounts, |candidate| {
                assert!(Arc::ptr_eq(candidate, external.as_ref().unwrap()));
                external.take();
                assert_eq!(Arc::strong_count(candidate), 1);
                false
            });
            assert!(root.read_children().get("uncached_entry".into()).is_none());

            // Passing `Some(mounts)` detaches mounts on the removed child; passing `None` leaves
            // them attached on the `IS_DEAD` entry until the parent mount is detached.
            let ns = Namespace::new(fs.clone());
            let target = ns
                .root()
                .create_node(current_task, "target".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create target");
            let mnt_fs = TmpFs::new_fs(current_task.kernel());
            let mnt_point = ns
                .root()
                .create_node(current_task, "mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create mnt");
            mnt_point
                .mount(WhatToMount::Fs(mnt_fs.clone()), MountpointFlags::empty())
                .expect("mount mnt_fs");
            let mnt_root = ns
                .root()
                .lookup_child(current_task, &mut LookupContext::default(), "mnt".into())
                .expect("lookup mnt");

            let detach_dir = mnt_root
                .create_node(current_task, "detach_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create detach_dir");
            detach_dir
                .mount(WhatToMount::Bind(target.clone()), MountpointFlags::empty())
                .expect("bind mount on detach_dir");
            assert!(detach_dir.entry.has_mounts());
            mnt_fs.root().remove_child("detach_dir".into(), mounts);
            assert!(detach_dir.entry.is_dead());
            assert!(!detach_dir.entry.has_mounts());

            let keep_dir = mnt_root
                .create_node(current_task, "keep_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create keep_dir");
            keep_dir
                .mount(WhatToMount::Bind(target), MountpointFlags::empty())
                .expect("bind mount on keep_dir");
            assert!(keep_dir.entry.has_mounts());
            mnt_fs.root().remove_child("keep_dir".into(), None);
            assert!(keep_dir.entry.is_dead());
            assert!(keep_dir.entry.has_mounts());
            let keep_entry = Arc::clone(&keep_dir.entry);
            std::mem::drop(keep_dir);
            std::mem::drop(detach_dir);
            mnt_root.unmount(UnmountFlags::DETACH).expect("detach mnt_fs");
            assert!(!keep_entry.has_mounts());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_remove_if_child_matches() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = fs.root();
            let child = root.create_dir(current_task, "child".into()).expect("create dir");
            let other = root.create_dir(current_task, "other".into()).expect("create dir");

            assert!(
                !root.write_children().remove_if_child_matches("child".into(), Arc::as_ptr(&other))
            );
            assert!(root.read_children().get("child".into()).is_some());

            // Negative entry is preserved and does not match any positive child.
            root.write_children().insert_negative("neg_child".into());
            assert!(
                !root
                    .write_children()
                    .remove_if_child_matches("neg_child".into(), Arc::as_ptr(&child))
            );
            assert!(matches!(
                root.read_children().entry("neg_child".into()),
                Some(DirEntryChild::Negative)
            ));

            assert!(
                root.write_children().remove_if_child_matches("child".into(), Arc::as_ptr(&child))
            );
            assert!(root.read_children().get("child".into()).is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_insert_child_invariants() {
        spawn_kernel_and_run(async |current_task| {
            let kernel = current_task.kernel();
            let hook = Arc::new(RecordingNotifyHook { events: Mutex::new(Vec::new()) });
            let hook_for_expando: Arc<dyn NotifyHook> = hook.clone();
            kernel.expando.get_or_init(move || hook_for_expando);

            let fs = TmpFs::new_fs(kernel);
            let root = fs.root();
            let root_file = NamespaceNode::new_anonymous(root.clone())
                .open(current_task, OpenFlags::RDONLY)
                .expect("open root");
            let watcher_key = WeakKey::from(&root_file);
            root.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(1),
                watcher_key.clone(),
            );
            // Pin `root`'s timestamps to a fixed non-current value so any unexpected timestamp
            // update during `insert_child` is detected.
            let pinned_time = UtcInstant::from_nanos(1_000_000);
            root.node.update_info(|info| {
                info.time_status_change = pinned_time;
                info.time_modify = pinned_time;
                info.time_access = pinned_time;
            });
            hook.events.lock().clear();

            // Inserting a directory populates `canonical_dir_entry` and caches it under `root`,
            // without updating parent timestamps or emitting inotify creation events.
            let dir_node = fs.create_node_and_allocate_node_id(
                SimpleDirectory::new(),
                FsNodeInfo::new(mode!(IFDIR, 0o700), FsCred::root()),
            );
            let dir_entry =
                root.insert_child(current_task, "sub".into(), dir_node).expect("insert dir");
            assert!(Arc::ptr_eq(&root.lookup_cached_child("sub".into()).unwrap(), &dir_entry));
            assert!(Weak::ptr_eq(
                &dir_entry.node.canonical_dir_entry.lock().entry,
                &Arc::downgrade(&dir_entry),
            ));
            {
                let root_info = root.node.info();
                assert_eq!(root_info.time_status_change, pinned_time);
                assert_eq!(root_info.time_modify, pinned_time);
                assert_eq!(root_info.time_access, pinned_time);
            }
            assert!(hook.events.lock().is_empty());

            // Inserting a duplicate live entry returns EEXIST without replacing the existing one.
            let dup_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                root.insert_child(current_task, "sub".into(), dup_node),
                Err(e) if e == errno!(EEXIST)
            );
            assert!(Arc::ptr_eq(&root.lookup_cached_child("sub".into()).unwrap(), &dir_entry));

            // Inserting into a non-searchable directory succeeds without checking EXEC access.
            let unpriv = current_task.clone_task_for_test(0, Some(SIGCHLD));
            unpriv.set_creds(Credentials::with_ids(1000, 1000));
            let file_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let file_entry = dir_entry
                .insert_child(&unpriv, "dev".into(), file_node)
                .expect("insert without search perm");
            assert!(Arc::ptr_eq(
                &dir_entry.lookup_cached_child("dev".into()).unwrap(),
                &file_entry
            ));
            // Non-directory entries do not populate `canonical_dir_entry`.
            assert!(file_entry.node.canonical_dir_entry.lock().entry.strong_count() == 0);
            unpriv.trigger_delayed_releaser();

            // Removing the live entry allows inserting a replacement with the same name.
            dir_entry.remove_child("dev".into(), Some(&kernel.mounts));
            let replacement_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let replacement = dir_entry
                .insert_child(current_task, "dev".into(), replacement_node)
                .expect("re-insert after remove");
            assert!(!Arc::ptr_eq(&file_entry, &replacement));

            // Inserting into a dead weak slot (`strong_count() == 0`) succeeds.
            dir_entry.write_children().insert("dead_slot".into(), Weak::new());
            let dead_slot_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let dead_slot_entry = dir_entry
                .insert_child(current_task, "dead_slot".into(), dead_slot_node)
                .expect("insert into dead weak slot");
            assert!(Arc::ptr_eq(
                &dir_entry.lookup_cached_child("dead_slot".into()).unwrap(),
                &dead_slot_entry
            ));

            // Inserting into a locked encrypted directory returns ENOKEY without caching.
            let locked_node = fs.create_node_and_allocate_node_id(
                SimpleDirectory::new(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let locked_dir = root
                .insert_child(current_task, "locked".into(), locked_node)
                .expect("insert locked dir");
            locked_dir
                .node
                .update_info(|info| info.encryption_policy = Some(FscryptNodePolicy::default()));
            let under_locked = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                locked_dir.insert_child(current_task, "child".into(), under_locked),
                Err(e) if e == errno!(ENOKEY)
            );
            assert!(locked_dir.lookup_cached_child("child".into()).is_none());

            // Inserting into an evicted (`IS_EVICTED`) directory returns ENOENT without caching.
            let evict_node = fs.create_node_and_allocate_node_id(
                SimpleDirectory::new(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let evict_dir = root
                .insert_child(current_task, "evictable".into(), evict_node)
                .expect("insert evictable dir");
            root.evict_matching_child("evictable".into(), evict_dir.clone(), &kernel.mounts);
            assert!(evict_dir.is_evicted());
            let under_evicted = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                evict_dir.insert_child(current_task, "after_evict".into(), under_evicted),
                Err(e) if e == errno!(ENOENT)
            );
            assert!(evict_dir.lookup_cached_child("after_evict".into()).is_none());

            // Inserting into a `CacheMode::Cached` filesystem purges old siblings after dropping
            // the children lock so the LRU cache stays bounded without deadlocking, and replaces
            // any cached negative entry so a subsequent negative purge leaves the positive child.
            let (cached_fs, lookup_count) = create_counting_fs_with_options(
                current_task,
                CacheMode::Cached(CacheConfig { capacity: 1 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let cached_root = cached_fs.root();
            let cached_ns_root = Namespace::new(cached_fs.clone()).root();
            let first_cached = cached_fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let first_weak = Arc::downgrade(
                &cached_root
                    .insert_child(current_task, "first".into(), first_cached)
                    .expect("insert first cached"),
            );
            assert!(first_weak.upgrade().is_some());
            let second_cached = cached_fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let second_entry = cached_root
                .insert_child(current_task, "second".into(), second_cached)
                .expect("insert second cached");
            assert!(first_weak.upgrade().is_none());
            assert!(cached_root.lookup_cached_child("first".into()).is_none());
            assert!(Arc::ptr_eq(
                &cached_root.lookup_cached_child("second".into()).unwrap(),
                &second_entry
            ));

            assert_eq!(
                cached_ns_root
                    .lookup_child(current_task, &mut LookupContext::default(), "neg_target".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            let count_after_miss = lookup_count.load(Ordering::SeqCst);
            assert_eq!(
                cached_ns_root
                    .lookup_child(current_task, &mut LookupContext::default(), "neg_target".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookup_count.load(Ordering::SeqCst), count_after_miss);
            let neg_replacement = cached_fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let neg_entry = cached_root
                .insert_child(current_task, "neg_target".into(), neg_replacement)
                .expect("insert over cached negative entry");
            // Overflow the capacity-1 negative cache to trigger `purge_old_negative_entries`.
            assert_eq!(
                cached_ns_root
                    .lookup_child(current_task, &mut LookupContext::default(), "neg_other".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert!(Arc::ptr_eq(
                &cached_root.lookup_cached_child("neg_target".into()).unwrap(),
                &neg_entry
            ));
            let count_before_hit = lookup_count.load(Ordering::SeqCst);
            let resolved = cached_ns_root
                .lookup_child(current_task, &mut LookupContext::default(), "neg_target".into())
                .expect("positive entry survives negative purge");
            assert!(Arc::ptr_eq(&resolved.entry, &neg_entry));
            assert_eq!(lookup_count.load(Ordering::SeqCst), count_before_hit);

            // Overlong names fail with ENAMETOOLONG before entering the dentry cache.
            let too_long_name = FsString::from(vec![b'a'; NAME_MAX as usize + 1]);
            let too_long_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                root.insert_child(current_task, too_long_name.as_ref(), too_long_node),
                Err(e) if e == errno!(ENAMETOOLONG)
            );
            assert!(root.lookup_cached_child(too_long_name.as_ref()).is_none());

            // Inserting into a removed (uncached/dead) directory returns ENOENT without caching.
            root.remove_child("sub".into(), Some(&kernel.mounts));
            let dead_child_node = fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                dir_entry.insert_child(current_task, "after_remove".into(), dead_child_node),
                Err(e) if e == errno!(ENOENT)
            );
            assert!(dir_entry.lookup_cached_child("after_remove".into()).is_none());

            root.node.ensure_watchers().remove(&watcher_key);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_insert_child_selinux_labeling() {
        // Verify SELinux security initialization in `insert_child`:
        // 1. Entries inserted before policy load are queued and resolved once policy loads.
        // 2. Entries inserted after policy load are labeled immediately.
        // 3. When `security::fs_node_init_with_dentry` returns an error, `insert_child` clears
        //    `child.parent` before dropping `child` (avoiding deadlock under the children lock)
        //    and leaves the child uncached.
        spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
            struct FailingXattrNode;
            impl FsNodeOps for FailingXattrNode {
                fs_node_impl_not_dir!();
                fn create_file_ops(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _flags: OpenFlags,
                ) -> Result<Box<dyn FileOps>, Errno> {
                    error!(ENOTSUP)
                }
                fn get_xattr(
                    &self,
                    _node: &FsNode,
                    _current_task: &CurrentTask,
                    _name: &FsStr,
                    _max_size: usize,
                ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
                    error!(EIO)
                }
            }

            let selinux_xattr = XATTR_NAME_SELINUX.to_bytes().into();
            let pre_policy_fs = TmpFs::new_fs(current_task.kernel());
            security::file_system_resolve_security(current_task, &pre_policy_fs)
                .expect("queue pre-policy fs security");
            let pre_node = pre_policy_fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let pre_entry = pre_policy_fs
                .root()
                .insert_child(current_task, "pre_policy".into(), pre_node)
                .expect("insert pre-policy child");
            assert_eq!(
                security::fs_node_getsecurity(current_task, &pre_entry.node, selinux_xattr, 4096),
                error!(ENOTSUP)
            );

            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/policies/aosp_sepolicy").to_vec();
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            // `fs_node_getsecurity` panics in test builds if `pre_entry.node` was never queued
            // and labeled on policy load.
            let pre_label = match security::fs_node_getsecurity(
                current_task,
                &pre_entry.node,
                selinux_xattr,
                4096,
            )
            .expect("get pre-policy label after load")
            {
                ValueOrSize::Value(label) => label,
                ValueOrSize::Size(_) => panic!("expected SELinux label value"),
            };
            assert!(!pre_label.is_empty());
            assert_ne!(pre_label.as_ref(), b"u:object_r:unlabeled:s0\0");

            let post_node = pre_policy_fs.create_node_and_allocate_node_id(
                SpecialNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            let post_entry = pre_policy_fs
                .root()
                .insert_child(current_task, "post_policy".into(), post_node)
                .expect("insert post-policy child");
            let post_label = match security::fs_node_getsecurity(
                current_task,
                &post_entry.node,
                selinux_xattr,
                4096,
            )
            .expect("get post-policy label")
            {
                ValueOrSize::Value(label) => label,
                ValueOrSize::Size(_) => panic!("expected SELinux label value"),
            };
            assert_eq!(post_label, pre_label);

            let xattr_fs = TmpFs::new_fs_with_name(current_task.kernel(), "ext4".into());
            security::file_system_resolve_security(current_task, &xattr_fs)
                .expect("resolve ext4 fs security");
            let bad_node = xattr_fs.create_node_and_allocate_node_id(
                FailingXattrNode,
                FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
            );
            assert_matches!(
                xattr_fs.root().insert_child(current_task, "bad".into(), bad_node),
                Err(e) if e == errno!(EIO)
            );
            assert!(xattr_fs.root().lookup_cached_child("bad".into()).is_none());
        })
        .await;
    }

    #[::fuchsia::test(logging = false)]
    #[should_panic(expected = "!node.is_dead_dir()")]
    async fn test_insert_child_dead_dir_panics() {
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        let fs = TmpFs::new_fs(&kernel);
        let dir_node = fs.create_node_and_allocate_node_id(
            SimpleDirectory::new(),
            FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
        );
        dir_node.mark_dead_dir();
        let _ = fs.root().insert_child(system_task, "dead_dir".into(), dir_node);
    }

    #[::fuchsia::test(logging = false)]
    #[should_panic(expected = "boom in get_xattr")]
    async fn test_insert_child_security_init_panic_does_not_deadlock() {
        struct PanickingXattrNode;
        impl FsNodeOps for PanickingXattrNode {
            fs_node_impl_not_dir!();
            fn create_file_ops(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _flags: OpenFlags,
            ) -> Result<Box<dyn FileOps>, Errno> {
                error!(ENOTSUP)
            }
            fn get_xattr(
                &self,
                _node: &FsNode,
                _current_task: &CurrentTask,
                _name: &FsStr,
                _max_size: usize,
            ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
                panic!("boom in get_xattr");
            }
        }

        // Run the panicking call on the test thread so `#[should_panic]` catches it and confirms
        // unwinding clears `child.parent` without deadlocking on `children`.
        let kernel = spawn_kernel_with_selinux_and_run(async |current_task, _security_server| {
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/policies/aosp_sepolicy").to_vec();
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");
            current_task.kernel().clone()
        })
        .await;
        let system_task = kernel.kthreads.system_task();
        let xattr_fs = TmpFs::new_fs_with_name(&kernel, "ext4".into());
        security::file_system_resolve_security(system_task, &xattr_fs)
            .expect("resolve ext4 fs security");
        let panicking_node = xattr_fs.create_node_and_allocate_node_id(
            PanickingXattrNode,
            FsNodeInfo::new(mode!(IFCHR, 0o600), FsCred::root()),
        );
        let _ = xattr_fs.root().insert_child(system_task, "panic".into(), panicking_node);
    }

    #[::fuchsia::test(logging = false)]
    #[should_panic(expected = "FsNode initialization did not populate the FileMode in FsNodeInfo.")]
    async fn test_insert_child_empty_file_mode_panics() {
        // Run the panicking call on the test thread so `#[should_panic]` catches it rather than
        // aborting a spawned task thread.
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        let fs = TmpFs::new_fs(&kernel);
        let node = fs.create_node_and_allocate_node_id(
            SpecialNode,
            FsNodeInfo::new(FileMode::from_bits(0o600), FsCred::root()),
        );
        let _ = fs.root().insert_child(system_task, "no_ifmt".into(), node);
    }

    #[::fuchsia::test(logging = false)]
    #[should_panic(expected = "directory node already has a live canonical DirEntry")]
    async fn test_insert_child_live_canonical_dir_entry_panics() {
        // Run the panicking call on the test thread so `#[should_panic]` catches it rather than
        // aborting a spawned task thread, and confirm unwinding does not deadlock on `children`.
        let kernel = spawn_kernel_and_run(async |current_task| current_task.kernel().clone()).await;
        let system_task = kernel.kthreads.system_task();
        let fs = TmpFs::new_fs(&kernel);
        let dir_node = fs.create_node_and_allocate_node_id(
            SimpleDirectory::new(),
            FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
        );
        let _first = fs
            .root()
            .insert_child(system_task, "first".into(), dir_node.clone())
            .expect("insert first dir");
        let _ = fs.root().insert_child(system_task, "second".into(), dir_node);
    }

    #[::fuchsia::test]
    async fn test_drop_deferred() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = fs.root();
            let node = SimpleDirectory::new().into_node(&fs, 0o755);
            let child = DirEntry::new_uncached(node.clone(), Some(root.clone()), "deferred".into());
            let child_weak = Arc::downgrade(&child);
            root.write_children().insert("deferred".into(), child_weak.clone());
            *node.canonical_dir_entry.lock() =
                CanonicalDirEntry { parent: Arc::downgrade(root), entry: child_weak.clone() };

            // Dropping a non-unique handle releases it immediately without unlinking.
            DirEntry::drop_deferred(Arc::clone(&child));
            assert_eq!(Arc::strong_count(&child), 1);

            // Dropping the final handle while holding the parent's child write lock must defer
            // unlinking rather than deadlocking, then still match the original `Arc` address once
            // delayed release runs.
            let children = root.write_children();
            DirEntry::drop_deferred(child);
            assert!(child_weak.upgrade().is_none());
            assert_matches!(children.entry("deferred".into()), Some(DirEntryChild::Positive(_)));
            assert!(Weak::ptr_eq(&node.canonical_dir_entry.lock().entry, &child_weak));
            drop(children);

            current_task.trigger_delayed_releaser();
            assert!(root.read_children().entry("deferred".into()).is_none());
            assert!(Weak::ptr_eq(&node.canonical_dir_entry.lock().entry, &Weak::new()));

            // Replacing the cached child and canonical entry with a new `DirEntry` for the same
            // node before delayed release runs must leave both pointing at the replacement.
            let stale = DirEntry::new_uncached(node.clone(), Some(root.clone()), "replaced".into());
            let stale_weak = Arc::downgrade(&stale);
            root.write_children().insert("replaced".into(), stale_weak.clone());
            *node.canonical_dir_entry.lock() =
                CanonicalDirEntry { parent: Arc::downgrade(root), entry: stale_weak };

            DirEntry::drop_deferred(stale);
            let replacement =
                DirEntry::new_uncached(node.clone(), Some(root.clone()), "replaced".into());
            let replacement_weak = Arc::downgrade(&replacement);
            root.write_children().insert("replaced".into(), replacement_weak.clone());
            *node.canonical_dir_entry.lock() =
                CanonicalDirEntry { parent: Arc::downgrade(root), entry: replacement_weak.clone() };

            current_task.trigger_delayed_releaser();
            assert_matches!(
                root.read_children().entry("replaced".into()),
                Some(DirEntryChild::Positive(cached)) if Weak::ptr_eq(cached, &replacement_weak)
            );
            assert!(Weak::ptr_eq(&node.canonical_dir_entry.lock().entry, &replacement_weak));
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_is_descendant_defers_ancestor_drop() {
        struct Harness<'a> {
            current_task: &'a CurrentTask,
            fs: FileSystemHandle,
            root: DirEntryHandle,
        }

        impl Harness<'_> {
            fn make_dir(&self, parent: &DirEntryHandle, name: &FsStr) -> DirEntryHandle {
                let node = SimpleDirectory::new().into_node(&self.fs, 0o755);
                DirEntry::new_uncached(node, Some(parent.clone()), name.into())
            }

            fn make_cached_root_dir(&self, name: &FsStr) -> DirEntryHandle {
                let entry = self.make_dir(&self.root, name);
                let weak = Arc::downgrade(&entry);
                self.root.write_children().insert(name, weak.clone());
                *entry.node.canonical_dir_entry.lock() =
                    CanonicalDirEntry { parent: Arc::downgrade(&self.root), entry: weak };
                entry
            }

            #[track_caller]
            fn assert_cached(&self, name: &FsStr, node: &FsNodeHandle, weak: &Weak<DirEntry>) {
                assert_matches!(
                    self.root.read_children().entry(name),
                    Some(DirEntryChild::Positive(cached)) if Weak::ptr_eq(cached, weak)
                );
                assert!(Weak::ptr_eq(&node.canonical_dir_entry.lock().entry, weak));
            }

            #[track_caller]
            fn assert_deferred_drop<G>(
                &self,
                name: &FsStr,
                ancestor: DirEntryHandle,
                leaf: &DirEntryHandle,
                expected: bool,
                guard: G,
                mut predicate: impl FnMut(&DirEntryHandle) -> bool,
            ) {
                let ancestor_node = ancestor.node.clone();
                let ancestor_weak = Arc::downgrade(&ancestor);
                let mut external_ancestor = Some(ancestor);

                let actual = leaf.is_descendant_matching(|entry| {
                    if !Arc::ptr_eq(entry, leaf)
                        && let Some(ancestor) = external_ancestor.take()
                    {
                        assert!(Arc::ptr_eq(entry, &ancestor));
                        assert_eq!(Arc::strong_count(entry), 3);
                        leaf.parent.update(Some(self.root.clone()));
                        drop(ancestor);
                        assert_eq!(Arc::strong_count(entry), 1);
                    }
                    predicate(entry)
                });
                assert_eq!(actual, expected);
                assert!(external_ancestor.is_none());
                assert!(ancestor_weak.upgrade().is_none());
                drop(guard);

                self.assert_cached(name, &ancestor_node, &ancestor_weak);
                self.current_task.trigger_delayed_releaser();
                assert!(self.root.read_children().entry(name).is_none());
                assert!(Weak::ptr_eq(
                    &ancestor_node.canonical_dir_entry.lock().entry,
                    &Weak::new()
                ));
            }
        }

        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = fs.root().clone();
            let harness = Harness { current_task, fs, root };

            // Dropping the final strong reference to a visited ancestor while holding
            // `mounts_lock` must defer unlinking instead of panicking on LockDep inversion.
            let ancestor = harness.make_cached_root_dir("ancestor_mounts".into());
            let leaf = harness.make_dir(&ancestor, "leaf".into());
            let other = harness.make_dir(&harness.root, "other".into());
            assert!(!leaf.is_descendant_of(&other));
            harness.assert_deferred_drop(
                "ancestor_mounts".into(),
                ancestor,
                &leaf,
                /* expected = */ false,
                current_task.kernel().mounts_lock(),
                |entry| Arc::ptr_eq(entry, &other),
            );

            // Dropping the final strong reference to a visited ancestor while holding the parent's
            // child write lock must defer unlinking rather than deadlocking, including when a
            // higher ancestor matches `other`.
            let ancestor = harness.make_cached_root_dir("ancestor_children".into());
            let leaf = harness.make_dir(&ancestor, "leaf".into());
            harness.assert_deferred_drop(
                "ancestor_children".into(),
                ancestor,
                &leaf,
                /* expected = */ true,
                harness.root.write_children(),
                |entry| Arc::ptr_eq(entry, &harness.root),
            );

            // Returning early when visiting `other` itself does not enqueue a deferred drop even if
            // `leaf` is reparented away, because the caller's borrow of `other` keeps a strong
            // reference alive.
            let target = harness.make_cached_root_dir("target".into());
            let target_weak = Arc::downgrade(&target);
            let leaf = harness.make_dir(&target, "leaf".into());
            let mut reparented = false;
            let mounts_guard = current_task.kernel().mounts_lock();
            assert!(leaf.is_descendant_matching(|entry| {
                if !Arc::ptr_eq(entry, &leaf) && !reparented {
                    assert!(Arc::ptr_eq(entry, &target));
                    leaf.parent.update(Some(harness.root.clone()));
                    assert_eq!(Arc::strong_count(entry), 2);
                    reparented = true;
                }
                Arc::ptr_eq(entry, &target)
            }));
            assert!(reparented);
            assert_eq!(Arc::strong_count(&target), 1);
            drop(mounts_guard);
            harness.assert_cached("target".into(), &target.node, &target_weak);

            // Comparing `FsNode` identity (`is_descendant_node_of`) can match a distinct `DirEntry`
            // alias that is not kept alive by `other`, so the early return must also defer dropping
            // the final strong reference.
            let target_alias = harness.make_cached_root_dir("target_alias".into());
            let other_alias = DirEntry::new_uncached(
                target_alias.node.clone(),
                Some(harness.root.clone()),
                "other_alias".into(),
            );
            assert!(!Arc::ptr_eq(&target_alias, &other_alias));
            let leaf = harness.make_dir(&target_alias, "leaf".into());
            assert!(leaf.is_descendant_node_of(&other_alias));
            harness.assert_deferred_drop(
                "target_alias".into(),
                target_alias,
                &leaf,
                /* expected = */ true,
                harness.root.write_children(),
                |entry| Arc::ptr_eq(&entry.node, &other_alias.node),
            );
        })
        .await;
    }

    #[derive(Default)]
    struct CountingTestFs {
        /// The nodes that lookups find. Tests add nodes here to simulate files that exist in the
        /// filesystem but are not in the dcache.
        existing_nodes: Mutex<BTreeMap<FsString, FsNodeHandle>>,

        /// Optional node whose encryption policy is cleared mid-lookup to simulate a concurrent
        /// `FS_IOC_ADD_ENCRYPTION_KEY` racing with VFS lookup/rename/unlink.
        unlock_node_on_lookup: Mutex<Option<FsNodeHandle>>,

        /// The number of times that the entry of a `CountingFileNode` was revalidated.
        revalidate_count: AtomicUsize,

        /// Outcome returned by `CountingDirEntryOps::revalidate` (defaults to `Valid`).
        revalidate_result: Mutex<Option<RevalidateResult>>,

        /// Optional one-shot hook invoked inside `CountingDirEntryOps::revalidate` to simulate
        /// concurrent operations (such as `rename()`) during revalidation.
        on_revalidate:
            Mutex<Option<Box<dyn FnOnce(&CurrentTask, &DirEntry) -> RevalidateResult + Send>>>,

        /// The number of times `FileSystemOps::rename` was invoked.
        rename_count: AtomicUsize,

        /// Optional crypt service for simulating locked/unlocked fscrypt directories.
        crypt_service: Option<Arc<CryptService>>,

        /// Whether this test filesystem opts into negative dentry caching.
        cache_negative_dentries: bool,

        /// Optional error injected by `CountingDirNode::mknod` (for `EEXIST`, also populates the
        /// backing entry to simulate a racing creation).
        fail_mknod_err: Mutex<Option<Errno>>,

        /// Optional one-shot hook invoked inside `CountingDirNode::lookup_in_dir`; returning
        /// `Some(res)` short-circuits lookup with `res`.
        on_lookup: Mutex<
            Option<Box<dyn FnOnce(&FsNode, &FsStr) -> Option<Result<FsNodeHandle, Errno>> + Send>>,
        >,

        /// Optional one-shot hook invoked inside `CountingDirNode::unlink` after removing the
        /// entry to simulate concurrent fscrypt key addition during unlink.
        on_unlink: Mutex<Option<Box<dyn FnOnce(&FsNode, &FsStr) + Send>>>,
    }

    impl FileSystemOps for CountingTestFs {
        fn statfs(&self, _fs: &FileSystem, _current_task: &CurrentTask) -> Result<statfs, Errno> {
            Ok(default_statfs(0))
        }

        fn name(&self) -> &'static FsStr {
            "counting_test_fs".into()
        }

        fn crypt_service(&self) -> Option<Arc<CryptService>> {
            self.crypt_service.clone()
        }

        fn has_casefold_support(&self) -> bool {
            true
        }

        fn can_cache_negative_dentries(&self) -> bool {
            self.cache_negative_dentries
        }

        fn rename(
            &self,
            _fs: &FileSystem,
            _current_task: &CurrentTask,
            context: &mut RenameContext<'_>,
            old_name: &FsStr,
            new_name: &FsStr,
        ) -> Result<(), Errno> {
            self.rename_count.fetch_add(1, Ordering::SeqCst);
            if let Some(replaced) = context.replaced {
                if context.replaced_is_dir() && !dir_entries(&replaced.node).lock().is_empty() {
                    return error!(ENOTEMPTY);
                }
            }
            let old_parent = context.old_parent().node.clone();
            let new_parent = context.new_parent().node.clone();
            let renamed = context.renamed.node.clone();
            let (old_info, _) = context.parent_infos_mut();
            let casefold = old_info.casefold;
            {
                let mut old_entries = dir_entries(&old_parent).lock();
                if old_entries.remove(old_name).is_none() && casefold {
                    if let Some(key) =
                        old_entries.keys().find(|k| k.eq_ignore_ascii_case(old_name)).cloned()
                    {
                        old_entries.remove(&key);
                    }
                }
            }
            dir_entries(&new_parent).lock().insert(new_name.to_owned(), renamed);
            Ok(())
        }

        fn exchange(
            &self,
            _fs: &FileSystem,
            _current_task: &CurrentTask,
            context: &mut RenameContext<'_>,
            name1: &FsStr,
            name2: &FsStr,
        ) -> Result<(), Errno> {
            let replaced = context.replaced.expect("exchange requires replaced entry");
            dir_entries(&context.old_parent().node)
                .lock()
                .insert(name1.to_owned(), replaced.node.clone());
            dir_entries(&context.new_parent().node)
                .lock()
                .insert(name2.to_owned(), context.renamed.node.clone());
            Ok(())
        }
    }

    /// Returns the `CountingTestFs` of `fs`.
    fn counting_fs(fs: &FileSystem) -> &CountingTestFs {
        fs.downcast_ops::<CountingTestFs>().expect("not a CountingTestFs")
    }

    fn dir_entries(node: &FsNode) -> &Mutex<BTreeMap<FsString, FsNodeHandle>> {
        &node.downcast_ops::<CountingDirNode>().expect("not a CountingDirNode").entries
    }

    struct CountingDirNode {
        lookup_count: Arc<AtomicUsize>,
        entries: Mutex<BTreeMap<FsString, FsNodeHandle>>,
    }

    impl CountingDirNode {
        fn lookup_in_dir(&self, dir_node: &FsNode, name: &FsStr) -> Result<FsNodeHandle, Errno> {
            self.lookup_count.fetch_add(1, Ordering::SeqCst);
            let fs = dir_node.fs();
            let hook = counting_fs(&fs).on_lookup.lock().take();
            if let Some(hook) = hook {
                if let Some(res) = hook(dir_node, name) {
                    return res;
                }
            }
            let casefold = dir_node.info().casefold;
            let in_dir = {
                let entries = self.entries.lock();
                entries.get(name).cloned().or_else(|| {
                    casefold.then(|| {
                        entries
                            .iter()
                            .find(|(k, _)| k.eq_ignore_ascii_case(name))
                            .map(|(_, v)| v.clone())
                    })?
                })
            };
            let node = in_dir.or_else(|| counting_fs(&fs).existing_nodes.lock().get(name).cloned());
            if let Some(node_to_unlock) = counting_fs(&fs).unlock_node_on_lookup.lock().take() {
                node_to_unlock.update_info(|info| {
                    info.encryption_policy = None;
                });
            }
            node.ok_or_else(|| errno!(ENOENT))
        }
    }

    impl FsNodeOps for CountingDirNode {
        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(MemoryDirectoryFile::new()))
        }

        fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
            Box::new(CountingDirEntryOps)
        }

        fn lookup(
            &self,
            entry: &DirEntry,
            _current_task: &CurrentTask,
            name: &FsStr,
        ) -> Result<FsNodeHandle, Errno> {
            self.lookup_in_dir(&entry.node, name)
        }

        fn lookup_pipelined(
            &self,
            entry: &DirEntry,
            _current_task: &CurrentTask,
            names: &[&FsStr],
        ) -> LookupVec<Result<FsNodeHandle, Errno>> {
            let mut out = LookupVec::new();
            let mut current_dir = entry.node.clone();
            for name in names {
                let Some(dir_ops) = current_dir.downcast_ops::<CountingDirNode>() else {
                    out.push(error!(ENOTDIR));
                    break;
                };
                match dir_ops.lookup_in_dir(&current_dir, name) {
                    Ok(node) => {
                        current_dir = node;
                        out.push(Ok(current_dir.clone()));
                    }
                    Err(e) => {
                        out.push(Err(e));
                        break;
                    }
                }
            }
            out
        }

        fn mknod(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            name: &FsStr,
            mode: FileMode,
            dev: DeviceId,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let mut info = FsNodeInfo::new(mode, owner);
            info.rdev = dev;
            let fs = node.fs();
            let created = fs.create_node_and_allocate_node_id(CountingFileNode, info);
            if let Some(err) = counting_fs(&fs).fail_mknod_err.lock().clone() {
                if err == EEXIST {
                    self.entries.lock().insert(name.to_owned(), created);
                }
                return Err(err);
            }
            self.entries.lock().insert(name.to_owned(), created.clone());
            Ok(created)
        }

        fn mkdir(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            name: &FsStr,
            mode: FileMode,
            owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            let mut info = FsNodeInfo::new(mode, owner);
            info.casefold = node.info().casefold;
            let created = node.fs().create_node_and_allocate_node_id(
                CountingDirNode {
                    lookup_count: self.lookup_count.clone(),
                    entries: Default::default(),
                },
                info,
            );
            self.entries.lock().insert(name.to_owned(), created.clone());
            Ok(created)
        }

        fn link(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            name: &FsStr,
            child: &FsNodeHandle,
        ) -> Result<(), Errno> {
            self.entries.lock().insert(name.to_owned(), child.clone());
            Ok(())
        }

        fn unlink(
            &self,
            node: &FsNode,
            _current_task: &CurrentTask,
            name: &FsStr,
            _child: &FsNodeHandle,
        ) -> Result<(), Errno> {
            let casefold = node.info().casefold;
            // `self.entries` is released before running `on_unlink` because test hooks lock
            // `dir_entries(node)` (the same map) again.
            {
                let mut entries = self.entries.lock();
                if entries.remove(name).is_none() && casefold {
                    if let Some(key) =
                        entries.keys().find(|k| k.eq_ignore_ascii_case(name)).cloned()
                    {
                        entries.remove(&key);
                    }
                }
            }
            let fs = node.fs();
            let hook = counting_fs(&fs).on_unlink.lock().take();
            if let Some(hook) = hook {
                hook(node, name);
            }
            Ok(())
        }

        fn create_symlink(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _name: &FsStr,
            _target: &FsStr,
            _owner: FsCred,
        ) -> Result<FsNodeHandle, Errno> {
            error!(ENOTSUP)
        }
    }

    struct CountingFileNode;
    impl FsNodeOps for CountingFileNode {
        fs_node_impl_not_dir!();

        fn create_file_ops(
            &self,
            _node: &FsNode,
            _current_task: &CurrentTask,
            _flags: OpenFlags,
        ) -> Result<Box<dyn FileOps>, Errno> {
            Ok(Box::new(PanickingFile))
        }

        fn create_dir_entry_ops(&self) -> Box<dyn DirEntryOps> {
            Box::new(CountingDirEntryOps)
        }
    }

    struct CountingDirEntryOps;
    impl DirEntryOps for CountingDirEntryOps {
        fn revalidate(
            &self,
            current_task: &CurrentTask,
            entry: &DirEntry,
        ) -> Result<RevalidateResult, Errno> {
            let file_system = entry.node.fs();
            let fs = counting_fs(&file_system);
            fs.revalidate_count.fetch_add(1, Ordering::SeqCst);
            let hook = fs.on_revalidate.lock().take();
            if let Some(hook) = hook {
                return Ok(hook(current_task, entry));
            }
            Ok(fs.revalidate_result.lock().unwrap_or(RevalidateResult::Valid))
        }
    }

    fn create_counting_fs(current_task: &CurrentTask) -> (FileSystemHandle, Arc<AtomicUsize>) {
        create_counting_fs_with_crypt(current_task, None)
    }

    fn create_counting_fs_with_crypt(
        current_task: &CurrentTask,
        crypt_service: Option<Arc<CryptService>>,
    ) -> (FileSystemHandle, Arc<AtomicUsize>) {
        create_counting_fs_with_options(
            current_task,
            CacheMode::Cached(CacheConfig { capacity: 16 }),
            CountingTestFs { crypt_service, ..Default::default() },
        )
    }

    fn create_counting_fs_with_options(
        current_task: &CurrentTask,
        cache_mode: CacheMode,
        ops: CountingTestFs,
    ) -> (FileSystemHandle, Arc<AtomicUsize>) {
        let lookup_count = Arc::new(AtomicUsize::new(0));
        let fs =
            FileSystem::new(current_task.kernel(), cache_mode, ops, FileSystemOptions::default())
                .expect("create filesystem");
        let root_ino = fs.allocate_ino();
        fs.create_root(
            root_ino,
            CountingDirNode { lookup_count: lookup_count.clone(), entries: Default::default() },
        );
        (fs, lookup_count)
    }

    #[fuchsia::test]
    async fn test_open_create_looks_up_once() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs(&current_task);
            let dir = Namespace::new(fs.clone()).root();
            let open = |name: &str, flags: OpenFlags| {
                current_task.open_namespace_node_at(
                    dir.clone(),
                    name.into(),
                    flags,
                    mode!(IFREG, 0o644),
                    ResolveFlags::empty(),
                )
            };

            // Creating a new file looks up the name only once before creating it.
            let created = open("file", OpenFlags::CREAT | OpenFlags::RDWR).expect("create file");
            assert_eq!(lookup_count.load(Ordering::SeqCst), 1);

            // Opening the existing file with O_CREAT is served from the cache, and revalidates the
            // cached entry only once.
            let opened = open("file", OpenFlags::CREAT | OpenFlags::RDWR).expect("open file");
            assert!(Arc::ptr_eq(&created.name.entry, &opened.name.entry));
            assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
            assert_eq!(counting_fs(&fs).revalidate_count.load(Ordering::SeqCst), 1);

            // O_EXCL still fails for an existing file.
            assert_eq!(
                open("file", OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::RDWR).unwrap_err(),
                errno!(EEXIST)
            );
            assert_eq!(lookup_count.load(Ordering::SeqCst), 1);

            // Creating a new file with O_EXCL also looks up the name only once.
            open("excl", OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::RDWR)
                .expect("create excl");
            assert_eq!(lookup_count.load(Ordering::SeqCst), 2);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_open_create_existing() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs(&current_task);
            let ns = Namespace::new(fs.clone());
            let dir = ns.root();
            let open = |name: &str, resolve_flags: ResolveFlags| {
                current_task.open_namespace_node_at(
                    dir.clone(),
                    name.into(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    mode!(IFREG, 0o644),
                    resolve_flags,
                )
            };
            let add_existing_node = |name: &str, node: FsNodeHandle| {
                counting_fs(&fs).existing_nodes.lock().insert(name.into(), node);
            };

            // Opening a file that exists but is not in the dcache with O_CREAT looks it up only
            // once, and does not revalidate the entry that was just looked up.
            let file = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            add_existing_node("file", file.clone());
            let opened = open("file", ResolveFlags::empty()).expect("open file");
            assert!(Arc::ptr_eq(&opened.name.entry.node, &file));
            assert_eq!(lookup_count.load(Ordering::SeqCst), 1);
            assert_eq!(counting_fs(&fs).revalidate_count.load(Ordering::SeqCst), 0);

            // Opening a symlink with O_CREAT opens its target.
            let (link, info) = SymlinkNode::new("file".into(), FsCred::root());
            add_existing_node("link", fs.create_node_and_allocate_node_id(link, info));
            let via_link = open("link", ResolveFlags::empty()).expect("open link");
            assert!(Arc::ptr_eq(&via_link.name.entry, &opened.name.entry));
            assert_eq!(lookup_count.load(Ordering::SeqCst), 2);

            // Opening a mount point with O_CREAT opens the root of the mount, unless the path must
            // not cross mount points.
            let mounted = open("mounted", ResolveFlags::empty()).expect("create mounted");
            opened
                .name
                .mount(WhatToMount::Bind(mounted.name.clone()), MountpointFlags::empty())
                .expect("bind mount");
            let over_mount = open("file", ResolveFlags::empty()).expect("open mount point");
            assert!(Arc::ptr_eq(&over_mount.name.entry, &mounted.name.entry));
            assert_eq!(open("file", ResolveFlags::NO_XDEV).unwrap_err(), errno!(EXDEV));

            // With O_EXCL, opening a mount point fails with EEXIST, but only after the mount has
            // been entered, so a path that must not cross mount points fails with EXDEV instead,
            // as in Linux.
            let open_excl = |name: &str, resolve_flags: ResolveFlags| {
                current_task.open_namespace_node_at(
                    dir.clone(),
                    name.into(),
                    OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::RDWR,
                    mode!(IFREG, 0o644),
                    resolve_flags,
                )
            };
            assert_eq!(open_excl("file", ResolveFlags::empty()).unwrap_err(), errno!(EEXIST));
            assert_eq!(open_excl("file", ResolveFlags::NO_XDEV).unwrap_err(), errno!(EXDEV));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_dcache_keeps_recently_used_entries() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs(&current_task);
            let dir = Namespace::new(fs.clone()).root();
            // The entries are only kept alive by the cache, so a weak reference to an entry tells
            // whether the entry is still cached without recording a use.
            let create = |name: &str| -> Weak<DirEntry> {
                let node = dir
                    .create_node(&current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create_node failed");
                Arc::downgrade(&node.entry)
            };
            let is_cached = |entry: &Weak<DirEntry>| entry.upgrade().is_some();

            // Fill the cache, which holds 16 entries.
            let mut entries: Vec<_> = (0..16).map(|i| create(&format!("file{i}"))).collect();

            // Use the oldest entry, then add another entry, which evicts one entry.
            let lookups = lookup_count.load(Ordering::SeqCst);
            dir.lookup_child(&current_task, &mut LookupContext::default(), "file0".into())
                .expect("lookup_child failed");
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups);
            entries.push(create("file16"));

            // The entry that was used got a second chance, and the next oldest one was evicted.
            assert!(is_cached(&entries[0]));
            assert!(!is_cached(&entries[1]));

            // The second chance cleared the use: without another use, the entry is evicted once
            // the 15 entries that are now ahead of it have been evicted.
            for i in 17..32 {
                entries.push(create(&format!("file{i}")));
            }
            assert!(is_cached(&entries[0]));
            assert!((2..17).all(|i| !is_cached(&entries[i])));
            entries.push(create("file32"));
            assert!(!is_cached(&entries[0]));
            assert!((17..33).all(|i| is_cached(&entries[i])));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_rename_across_distinct_entries_sharing_fs_node() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, _lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();

            let create_file = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create file")
            };
            let create_dir = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create dir")
            };
            let lookup = |dir: &NamespaceNode, name: &str| {
                dir.lookup_child(&current_task, &mut LookupContext::default(), name.into())
            };
            let alias = |dir: &NamespaceNode, alias_name: &str| NamespaceNode {
                mount: root.mount.clone(),
                entry: DirEntry::new_uncached(
                    dir.entry.node.clone(),
                    Some(root.entry.clone()),
                    alias_name.into(),
                ),
            };
            let rename =
                |old_dir: &NamespaceNode, old: &str, new_dir: &NamespaceNode, new: &str| {
                    NamespaceNode::rename(
                        &current_task,
                        old_dir,
                        old.into(),
                        new_dir,
                        new.into(),
                        RenameFlags::empty(),
                    )
                };

            let dir1 = create_dir(&root, "dir");
            let dir2 = alias(&dir1, "dir_alias");
            let src = create_file(&dir1, "src");
            let _dst = create_file(&dir1, "dst");
            let _child_dir = create_dir(&dir1, "child_dir");

            // Rename across `dir2` -> `dir1` succeeds without deadlocking and evicts `"src"` from
            // `dir1`'s child cache.
            rename(&dir2, "src", &dir1, "dst").expect("rename across alias handles");
            assert_eq!(lookup(&dir1, "src").unwrap_err(), errno!(ENOENT));
            assert!(Arc::ptr_eq(&lookup(&dir1, "dst").unwrap().entry.node, &src.entry.node));

            // `RENAME_EXCHANGE` across `dir1` and `dir2` keeps both handles' caches consistent.
            let other = create_file(&dir1, "other");
            NamespaceNode::rename(
                &current_task,
                &dir1,
                "dst".into(),
                &dir2,
                "other".into(),
                RenameFlags::EXCHANGE,
            )
            .expect("exchange across alias handles");
            assert!(Arc::ptr_eq(&lookup(&dir1, "dst").unwrap().entry.node, &other.entry.node));
            assert!(Arc::ptr_eq(&lookup(&dir1, "other").unwrap().entry.node, &src.entry.node));

            // Cycle and ancestor checks compare `FsNode` identity across distinct handles.
            assert_eq!(rename(&root, "dir", &dir2, "into_self").unwrap_err(), errno!(EINVAL));
            assert_eq!(rename(&dir2, "child_dir", &root, "dir").unwrap_err(), errno!(ENOTEMPTY));

            // In a casefolded directory, renaming across hard links is a no-op, whereas a
            // case-only rename proceeds to `fs.rename`.
            let cf1 = create_dir(&root, "cf_dir");
            cf1.entry.set_casefold(&current_task, true).expect("enable casefold");
            let cf2 = alias(&cf1, "cf_dir_alias");
            let shared = create_file(&cf1, "link1");
            cf1.link(&current_task, "link2".into(), &shared).expect("hard link");
            let _foo = create_file(&cf1, "Foo");

            let renames_before = counting_fs(&fs).rename_count.load(Ordering::SeqCst);
            rename(&cf2, "link1", &cf1, "link2").expect("hard-link rename in casefold dir");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames_before);

            rename(&cf2, "Foo", &cf1, "foo").expect("case-only rename across alias handles");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames_before + 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_splice_no_key_dir_entry_on_unlock() {
        spawn_kernel_and_run(async |current_task| {
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key = [3u8; 64];
            let key_id = crypt.add_wrapping_key(&key, 0).expect("add wrapping key");
            let (fs, lookup_count) =
                create_counting_fs_with_crypt(&current_task, Some(crypt.clone()));
            let ns = Namespace::new(fs.clone());
            let root = ns.root();

            let locked_dir = root
                .create_node(&current_task, "locked".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create locked dir");
            let bind_mountpoint = root
                .create_node(&current_task, "mnt".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create bind mountpoint");
            locked_dir.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            let app_node = fs.create_node_and_allocate_node_id(
                CountingDirNode { lookup_count: lookup_count.clone(), entries: Default::default() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            {
                let mut existing = counting_fs(&fs).existing_nodes.lock();
                existing.insert("_nokey_app".into(), app_node.clone());
                existing.insert("com.example.app".into(), app_node);
            }

            // Lock the directory and look up the child via its no-key name.
            crypt.forget_wrapping_key(key_id, 0).expect("forget wrapping key");
            let no_key_1 = locked_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "_nokey_app".into())
                .expect("no-key lookup 1");
            assert!(no_key_1.entry.flags().contains(DirEntryFlags::NO_KEY));
            assert!(locked_dir.entry.copy_child_names().is_empty());

            // A second locked lookup while the NO_KEY entry is live reuses the canonical entry.
            let no_key_2 = locked_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "_nokey_app".into())
                .expect("no-key lookup 2");
            assert!(Arc::ptr_eq(&no_key_1.entry, &no_key_2.entry));
            drop(no_key_2);

            // Bind-mount the NO_KEY entry onto /mnt.
            bind_mountpoint
                .mount(WhatToMount::Bind(no_key_1.clone()), MountpointFlags::empty())
                .expect("bind mount no_key_1");

            // Unlock and look up by the plaintext name: the live NO_KEY entry is spliced in place.
            crypt.add_wrapping_key(&key, 0).expect("re-add wrapping key");
            let plaintext = locked_dir
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    "com.example.app".into(),
                )
                .expect("plaintext lookup");
            assert!(Arc::ptr_eq(&plaintext.entry, &no_key_1.entry));
            assert!(!plaintext.entry.flags().contains(DirEntryFlags::NO_KEY));
            {
                let scope = RcuReadScope::new();
                assert_eq!(plaintext.entry.local_name(&scope), "com.example.app");
            }
            assert_eq!(
                locked_dir.entry.copy_child_names(),
                vec![FsString::from("com.example.app")]
            );

            // Verify that the bind mount at /mnt resolves to the spliced DirEntry and that `..`
            // from the bind mount root traverses to / (the mountpoint's parent), not /locked.
            let mnt_resolved = root
                .lookup_child(&current_task, &mut LookupContext::default(), "mnt".into())
                .expect("lookup mnt");
            assert!(Arc::ptr_eq(&mnt_resolved.entry, &plaintext.entry));
            let mnt_parent = mnt_resolved
                .lookup_child(&current_task, &mut LookupContext::default(), "..".into())
                .expect("lookup .. from mnt");
            assert!(Arc::ptr_eq(&mnt_parent.entry, &root.entry));

            // Subsequent plaintext lookup hits the dcache without calling lookup.
            let lookups_before = lookup_count.load(Ordering::SeqCst);
            let cached = locked_dir
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    "com.example.app".into(),
                )
                .expect("cached lookup");
            assert!(Arc::ptr_eq(&cached.entry, &plaintext.entry));
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups_before);

            // Re-locking the directory and looking up via the no-key name splices the canonical
            // DirEntry back to NO_KEY and evicts the plaintext name from `children`.
            crypt.forget_wrapping_key(key_id, 0).expect("forget wrapping key again");
            let relocked = locked_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "_nokey_app".into())
                .expect("relocked no-key lookup");
            assert!(Arc::ptr_eq(&relocked.entry, &plaintext.entry));
            assert!(relocked.entry.flags().contains(DirEntryFlags::NO_KEY));
            assert!(locked_dir.entry.copy_child_names().is_empty());

            // Dead NO_KEY canonical entries must not be spliced on unlock, and canonical_dir_entry
            // must be updated to point to the fresh entry.
            let locked_dir2 = root
                .create_node(&current_task, "locked2".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create locked2");
            locked_dir2.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });
            // Looking up `app_node` under a different parent (`locked_dir2`) must not splice
            // `locked_dir`'s canonical entry across parents, and updates `canonical_dir_entry`.
            let cross_parent = locked_dir2
                .lookup_child(&current_task, &mut LookupContext::default(), "_nokey_app".into())
                .expect("lookup app_node under locked_dir2");
            assert!(!Arc::ptr_eq(&cross_parent.entry, &relocked.entry));
            assert!(Arc::ptr_eq(
                &cross_parent.entry.node.canonical_dir_entry.lock().entry.upgrade().unwrap(),
                &cross_parent.entry
            ));

            let dead_target = fs.create_node_and_allocate_node_id(
                CountingDirNode { lookup_count, entries: Default::default() },
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            {
                let mut existing = counting_fs(&fs).existing_nodes.lock();
                existing.insert("_nokey_dead".into(), dead_target.clone());
                existing.insert("dead.app".into(), dead_target);
            }
            let dead_entry = locked_dir2
                .lookup_child(&current_task, &mut LookupContext::default(), "_nokey_dead".into())
                .expect("lookup dead no-key");
            dead_entry.entry.raise_flags(DirEntryFlags::IS_DEAD);
            crypt.add_wrapping_key(&key, 0).expect("re-add key");
            let fresh = locked_dir2
                .lookup_child(&current_task, &mut LookupContext::default(), "dead.app".into())
                .expect("lookup plaintext after dead no-key");
            assert!(!Arc::ptr_eq(&fresh.entry, &dead_entry.entry));
            assert!(!fresh.entry.is_dead());
            assert!(Arc::ptr_eq(
                &fresh.entry.node.canonical_dir_entry.lock().entry.upgrade().unwrap(),
                &fresh.entry
            ));
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_nokey_name_dir_entry() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();

            let create_file = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create file")
            };
            let create_dir = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create dir")
            };
            let lookup = |dir: &NamespaceNode, name: &str| {
                dir.lookup_child(&current_task, &mut LookupContext::default(), name.into())
            };
            let rename =
                |old_dir: &NamespaceNode, old: &str, new_dir: &NamespaceNode, new: &str| {
                    NamespaceNode::rename(
                        &current_task,
                        old_dir,
                        old.into(),
                        new_dir,
                        new.into(),
                        RenameFlags::empty(),
                    )
                };
            let set_locked = |dir: &NamespaceNode, is_locked: bool| {
                dir.entry.node.update_info(|info| {
                    info.encryption_policy = is_locked.then(FscryptNodePolicy::default);
                });
            };

            let locked = create_dir(&root, "locked");
            let setup_sub = create_dir(&locked, "nokey_sub");
            create_file(&setup_sub, "leaf");
            create_file(&locked, "locked_file");
            set_locked(&setup_sub, true);
            drop(setup_sub);
            locked.entry.remove_child("nokey_sub".into(), Some(&current_task.kernel().mounts));
            locked.entry.remove_child("locked_file".into(), Some(&current_task.kernel().mounts));
            set_locked(&locked, true);

            // 1. A child resolved under a locked directory is marked `NO_KEY` and not cached in
            // `locked`, and a locked `NO_KEY` directory likewise refrains from caching lookups.
            let before = lookup_count.load(Ordering::SeqCst);
            let nokey_sub = lookup(&locked, "nokey_sub").expect("lookup nokey_sub");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before + 1);
            assert!(nokey_sub.entry.has_nokey_name());
            let _ = lookup(&locked, "nokey_sub").expect("second lookup while locked");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before + 2);
            let locked_leaf = lookup(&nokey_sub, "leaf").expect("lookup leaf while locked");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before + 3);
            assert!(locked_leaf.entry.has_nokey_name());
            let _ = lookup(&nokey_sub, "leaf").expect("second lookup leaf while locked");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before + 4);
            assert_eq!(
                rename(&locked, "nokey_sub", &locked, "renamed_while_locked").unwrap_err(),
                errno!(ENOKEY),
            );

            // 2. Unlock `locked` and `nokey_sub`: `nokey_sub` caches plaintext children in the
            // filesystem dcache even before being spliced, without stamping them `NO_KEY`, and
            // cached children survive a relock without re-marking `DCACHE_REFERENCED`.
            set_locked(&locked, false);
            set_locked(&nokey_sub, false);
            let before_leaf = lookup_count.load(Ordering::SeqCst);
            let leaf1 = lookup(&nokey_sub, "leaf").expect("lookup leaf 1");
            assert!(!leaf1.entry.has_nokey_name());
            let leaf1_weak = Arc::downgrade(&leaf1.entry);
            drop(leaf1);
            let leaf2 = lookup(&nokey_sub, "leaf").expect("lookup leaf 2");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before_leaf + 1);
            assert!(Arc::ptr_eq(&leaf2.entry, &leaf1_weak.upgrade().expect("leaf kept by dcache")));
            assert!(leaf2.entry.flags().contains(DirEntryFlags::DCACHE_REFERENCED));

            set_locked(&nokey_sub, true);
            fs.forget_dir_entry_uses();
            drop(leaf2);
            let leaf3 = lookup(&nokey_sub, "leaf").expect("lookup cached leaf while relocked");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before_leaf + 1);
            assert!(Arc::ptr_eq(&leaf3.entry, &leaf1_weak.upgrade().expect("leaf kept by dcache")));
            assert!(!leaf3.entry.flags().contains(DirEntryFlags::DCACHE_REFERENCED));
            drop(leaf3);
            set_locked(&nokey_sub, false);

            // 3. Concurrent unlock mid-lookup rejects `NO_KEY` entries with `ENOKEY` on `rename`
            // and `ENOENT` on `unlink`.
            set_locked(&locked, true);
            *counting_fs(&fs).unlock_node_on_lookup.lock() = Some(locked.entry.node.clone());
            assert_eq!(
                rename(&locked, "nokey_sub", &locked, "new_name").unwrap_err(),
                errno!(ENOKEY),
            );

            set_locked(&locked, true);
            *counting_fs(&fs).unlock_node_on_lookup.lock() = Some(locked.entry.node.clone());
            assert_eq!(
                locked
                    .unlink(
                        &current_task,
                        "locked_file".into(),
                        UnlinkKind::NonDirectory,
                        DirectoryMode::AllowAny,
                    )
                    .unwrap_err(),
                errno!(ENOENT),
            );

            // 3b. Pipelined lookup across an unencrypted -> locked encrypted directory boundary
            // discards prefetched nodes so the child under the locked directory is stamped
            // `NO_KEY` and not cached.
            let pipelined_enc = create_dir(&root, "pipelined_enc");
            create_dir(&pipelined_enc, "nokey_sub");
            set_locked(&pipelined_enc, true);
            drop(pipelined_enc);
            root.entry.remove_child("pipelined_enc".into(), Some(&current_task.kernel().mounts));

            let pipelined = root.entry.get_children_pipelined(
                &current_task,
                &root.mount,
                &["pipelined_enc".into(), "nokey_sub".into()],
            );
            let pipelined_enc_entry = pipelined[0].as_ref().expect("pipelined_enc");
            let pipelined_sub_entry = pipelined[1].as_ref().expect("pipelined nokey_sub");
            assert!(!pipelined_enc_entry.has_nokey_name());
            assert!(pipelined_sub_entry.has_nokey_name());

            // 4. Destination unlock mid-lookup (`lookup_replaced` TOCTOU) returns `ENOKEY` for
            // both missing and existing destinations, and moving a directory with a submount into
            // an unlocked unspliced `NO_KEY` parent keeps it cached and preserves the submount.
            let cached_dir = create_dir(&root, "cached_dir");
            create_file(&cached_dir, "toctou_src");
            set_locked(&locked, true);
            *counting_fs(&fs).unlock_node_on_lookup.lock() = Some(locked.entry.node.clone());
            assert_eq!(
                rename(&cached_dir, "toctou_src", &locked, "missing_while_locked").unwrap_err(),
                errno!(ENOKEY),
            );
            set_locked(&locked, true);
            *counting_fs(&fs).unlock_node_on_lookup.lock() = Some(locked.entry.node.clone());
            assert_eq!(
                rename(&cached_dir, "toctou_src", &locked, "locked_file").unwrap_err(),
                errno!(ENOKEY),
            );

            let moved_dir = create_dir(&cached_dir, "moved");
            let submount_point = create_dir(&moved_dir, "mnt");
            let (sub_fs, _) = create_counting_fs(&current_task);
            submount_point
                .mount(WhatToMount::Fs(sub_fs.clone()), MountpointFlags::empty())
                .expect("mount sub_fs");

            rename(&cached_dir, "moved", &nokey_sub, "moved_in_nokey")
                .expect("rename plaintext dir into unlocked nokey parent");
            assert!(!moved_dir.entry.has_nokey_name());
            assert!(!submount_point.entry.has_nokey_name());
            let lookups_before_nokey = lookup_count.load(Ordering::SeqCst);
            let moved_in_nokey =
                lookup(&nokey_sub, "moved_in_nokey").expect("lookup moved_in_nokey");
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups_before_nokey);
            assert!(Arc::ptr_eq(&moved_in_nokey.entry, &moved_dir.entry));
            let resolved_mnt = lookup(&moved_dir, "mnt").expect("lookup mnt after rename");
            assert!(Arc::ptr_eq(&resolved_mnt.entry.node.fs(), &sub_fs));

            // 5. Renaming a plaintext entry out of `nokey_sub` into `cached_dir` keeps it cached
            // under `cached_dir`.
            create_dir(&nokey_sub, "from_nokey");
            rename(&nokey_sub, "from_nokey", &cached_dir, "into_cached")
                .expect("rename from nokey parent into cached_dir");
            let lookups_before = lookup_count.load(Ordering::SeqCst);
            let moved_into_cached = lookup(&cached_dir, "into_cached").expect("lookup into_cached");
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups_before);
            assert!(!moved_into_cached.entry.has_nokey_name());

            // 6. Looking up `nokey_sub` under the unlocked `locked` directory splices it in place,
            // clears `NO_KEY`, and preserves its already-cached children.
            let canonical_sub = lookup(&locked, "nokey_sub").expect("lookup canonical_sub");
            assert!(Arc::ptr_eq(&canonical_sub.entry, &nokey_sub.entry));
            assert!(!canonical_sub.entry.has_nokey_name());

            let before_cached_leaf = lookup_count.load(Ordering::SeqCst);
            let cached_leaf = lookup(&canonical_sub, "leaf").expect("lookup cached_leaf");
            assert_eq!(lookup_count.load(Ordering::SeqCst), before_cached_leaf);
            assert!(Arc::ptr_eq(
                &cached_leaf.entry,
                &leaf1_weak.upgrade().expect("leaf kept by dcache across splice"),
            ));

            // 7. Purging the dcache drops a cached child and unpins its unspliced `NO_KEY`
            // directory when no external handles remain.
            let setup_ephemeral = create_dir(&locked, "ephemeral_sub");
            create_file(&setup_ephemeral, "ephemeral_leaf");
            set_locked(&setup_ephemeral, true);
            drop(setup_ephemeral);
            locked.entry.remove_child("ephemeral_sub".into(), Some(&current_task.kernel().mounts));
            set_locked(&locked, true);

            let ephemeral_sub = lookup(&locked, "ephemeral_sub").expect("lookup ephemeral_sub");
            assert!(ephemeral_sub.entry.has_nokey_name());
            set_locked(&locked, false);
            set_locked(&ephemeral_sub, false);
            let ephemeral_leaf =
                lookup(&ephemeral_sub, "ephemeral_leaf").expect("lookup ephemeral_leaf");
            let ephemeral_sub_weak = Arc::downgrade(&ephemeral_sub.entry);
            let ephemeral_leaf_weak = Arc::downgrade(&ephemeral_leaf.entry);
            drop(ephemeral_leaf);
            drop(ephemeral_sub);
            assert!(ephemeral_leaf_weak.upgrade().is_some());
            assert!(ephemeral_sub_weak.upgrade().is_some());

            fs.purge_dcache();
            assert!(ephemeral_leaf_weak.upgrade().is_none());
            assert!(ephemeral_sub_weak.upgrade().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_failed_rename_does_not_leave_lock_order_behind() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, _lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();

            let create_dir = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create dir")
            };
            let create_file = |dir: &NamespaceNode, name: &str| {
                dir.create_node(&current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create file")
            };
            let rename = |old_dir: &NamespaceNode,
                          old: &str,
                          new_dir: &NamespaceNode,
                          new: &str,
                          flags: RenameFlags| {
                NamespaceNode::rename(
                    &current_task,
                    old_dir,
                    old.into(),
                    new_dir,
                    new.into(),
                    flags,
                )
            };

            // Renames lock unrelated parents in address order. Sort three directories by the
            // address of one of their locks into `a < b < c`. Then move `a` under `c`, so that
            // renames from `c` into `a` lock `c` before `a`.
            let setup = |prefix: &str, lock_addr: fn(&DirEntry) -> usize| {
                let mut dirs = [0, 1, 2].map(|i| {
                    let name = format!("{prefix}{i}");
                    let dir = create_dir(&root, &name);
                    create_file(&dir, "file");
                    (name, dir)
                });
                dirs.sort_by_key(|(_, dir)| lock_addr(&dir.entry));
                let [(a_name, a), (_, b), (_, c)] = dirs;
                rename(&root, &a_name, &c, &a_name, RenameFlags::empty()).expect("move a under c");
                (a, b, c)
            };
            // If a failed rename left its lock order behind, this closes `a -> b -> c -> a`.
            let rename_between = |a: &NamespaceNode, b: &NamespaceNode| {
                rename(a, "file", b, "moved", RenameFlags::empty())
                    .expect("rename between a and b");
            };

            // Renames that fail while holding the `children` locks.
            let (a, b, c) = setup("children", |entry| std::ptr::from_ref(&entry.children).addr());
            let flags = RenameFlags::empty();
            assert_eq!(rename(&c, "missing", &a, "x", flags).unwrap_err(), errno!(ENOENT));
            assert_eq!(rename(&b, "missing", &c, "x", flags).unwrap_err(), errno!(ENOENT));
            rename_between(&a, &b);

            // Renames that fail while also holding the `info` locks.
            let (a, b, c) =
                setup("info", |entry| std::ptr::from_ref(entry.node.info_lock()).addr());
            let flags = RenameFlags::NOREPLACE;
            assert_eq!(rename(&c, "file", &a, "file", flags).unwrap_err(), errno!(EEXIST));
            assert_eq!(rename(&b, "file", &c, "file", flags).unwrap_err(), errno!(EEXIST));
            rename_between(&a, &b);
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_set_parent_updates_cross_fs_parent() {
        spawn_kernel_and_run(async |current_task| {
            let root1 = current_task.fs().root();
            let fs2 = crate::fs::tmpfs::TmpFs::new_fs(current_task.kernel());
            let child = root1
                .create_node(&current_task, "child".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create child");

            let entry = DirEntry::new_uncached(
                child.entry.node.clone(),
                Some(root1.entry.clone()),
                "c1".into(),
            );
            assert!(!entry.has_cross_fs_parent());

            entry.set_parent(fs2.root().clone(), false);
            assert!(entry.has_cross_fs_parent());

            entry.set_parent(root1.entry.clone(), false);
            assert!(!entry.has_cross_fs_parent());

            let cross_entry = DirEntry::new_uncached(
                child.entry.node.clone(),
                Some(fs2.root().clone()),
                "c2".into(),
            );
            assert!(cross_entry.has_cross_fs_parent());

            cross_entry.set_parent(root1.entry.clone(), false);
            assert!(!cross_entry.has_cross_fs_parent());
        })
        .await;
    }

    struct RecordingNotifyHook {
        events: Mutex<Vec<(InotifyMask, FsString)>>,
    }

    impl NotifyHook for RecordingNotifyHook {
        fn notify(
            &self,
            _watchers: &InotifyWatchers,
            event_mask: InotifyMask,
            _cookie: u32,
            name: &FsStr,
            _mode: FileMode,
            _is_dead: bool,
        ) {
            self.events.lock().push((event_mask, name.to_owned()));
        }

        fn get_next_cookie(&self) -> u32 {
            1
        }
    }

    #[derive(Default)]
    struct NoopDirentSink {
        offset: off_t,
    }

    impl DirentSink for NoopDirentSink {
        fn add(
            &mut self,
            _inode_num: ino_t,
            offset: off_t,
            _entry_type: DirectoryEntryType,
            _name: &FsStr,
        ) -> Result<(), Errno> {
            self.offset = offset;
            Ok(())
        }

        fn offset(&self) -> off_t {
            self.offset
        }
    }

    #[::fuchsia::test]
    async fn test_revalidate_evict_vs_destroy() {
        spawn_kernel_and_run(async |current_task| {
            let hook = Arc::new(RecordingNotifyHook { events: Mutex::new(Vec::new()) });
            let hook_for_expando: Arc<dyn NotifyHook> = hook.clone();
            current_task.kernel().expando.get_or_init(move || hook_for_expando);

            let (fs, lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();
            let make_dir = || CountingDirNode {
                lookup_count: lookup_count.clone(),
                entries: Default::default(),
            };

            let evict_dir_node = fs.create_node_and_allocate_node_id(
                make_dir(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let destroy_dir_node = fs.create_node_and_allocate_node_id(
                make_dir(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let unref_file_node = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let mount_dir_node = fs.create_node_and_allocate_node_id(
                make_dir(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let nested_child_node = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let unref_subdir_ops = make_dir();
            unref_subdir_ops.entries.lock().insert("nested".into(), nested_child_node);
            let unref_subdir_node = fs.create_node_and_allocate_node_id(
                unref_subdir_ops,
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let unref_dir_ops = make_dir();
            unref_dir_ops.entries.lock().insert("subdir".into(), unref_subdir_node);
            let unref_dir_node = fs.create_node_and_allocate_node_id(
                unref_dir_ops,
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let submount_child_node = fs.create_node_and_allocate_node_id(
                make_dir(),
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            let submount_parent_ops = make_dir();
            submount_parent_ops.entries.lock().insert("submount".into(), submount_child_node);
            let submount_parent_node = fs.create_node_and_allocate_node_id(
                submount_parent_ops,
                FsNodeInfo::new(mode!(IFDIR, 0o755), FsCred::root()),
            );
            {
                let mut root_entries = dir_entries(&root.entry.node).lock();
                root_entries.insert("evict_dir".into(), evict_dir_node);
                root_entries.insert("destroy_dir".into(), destroy_dir_node);
                root_entries.insert("unref_file".into(), unref_file_node);
                root_entries.insert("mount_dir".into(), mount_dir_node);
                root_entries.insert("unref_dir".into(), unref_dir_node);
                root_entries.insert("submount_parent".into(), submount_parent_node);
            }

            let evict_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "evict_dir".into())
                .expect("lookup evict_dir");
            let evict_dir_file =
                evict_dir.open(&current_task, OpenFlags::RDONLY).expect("open evict_dir");

            let destroy_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "destroy_dir".into())
                .expect("lookup destroy_dir");
            let destroy_dir_file =
                destroy_dir.open(&current_task, OpenFlags::RDONLY).expect("open destroy_dir");

            // Hold only a weak reference to `unref_file`'s `DirEntry` so cache eviction drops it.
            let weak_unref_file = {
                let entry = root
                    .lookup_child(&current_task, &mut LookupContext::default(), "unref_file".into())
                    .expect("lookup unref_file");
                Arc::downgrade(&entry.entry)
            };
            assert!(weak_unref_file.upgrade().is_some());

            // Cache a multi-level unreferenced directory tree (`unref_dir/subdir/nested`), keeping
            // only weak handles to verify iterative eviction drops every level's `DirEntry` and
            // `FsNode`.
            let (
                weak_unref_dir,
                weak_unref_dir_node,
                weak_subdir,
                weak_subdir_node,
                weak_nested,
                weak_nested_node,
            ) = {
                let dir_entry = root
                    .lookup_child(&current_task, &mut LookupContext::default(), "unref_dir".into())
                    .expect("lookup unref_dir");
                let subdir_entry = dir_entry
                    .lookup_child(&current_task, &mut LookupContext::default(), "subdir".into())
                    .expect("lookup unref_dir/subdir");
                let child_entry = subdir_entry
                    .lookup_child(&current_task, &mut LookupContext::default(), "nested".into())
                    .expect("lookup unref_dir/subdir/nested");
                (
                    Arc::downgrade(&dir_entry.entry),
                    Arc::downgrade(&dir_entry.entry.node),
                    Arc::downgrade(&subdir_entry.entry),
                    Arc::downgrade(&subdir_entry.entry.node),
                    Arc::downgrade(&child_entry.entry),
                    Arc::downgrade(&child_entry.entry.node),
                )
            };
            assert!(weak_unref_dir.upgrade().is_some());
            assert!(weak_subdir.upgrade().is_some());
            assert!(weak_nested.upgrade().is_some());

            // Attach a bind mount onto `mount_dir` and onto a descendant `submount_parent/submount`
            // to verify `Evict` detaches mounts on both the entry and cached descendants.
            let mount_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "mount_dir".into())
                .expect("lookup mount_dir");
            mount_dir
                .mount(WhatToMount::Bind(evict_dir.clone()), MountpointFlags::empty())
                .expect("bind mount on mount_dir");
            assert!(mount_dir.entry.has_mounts());

            let submount_parent = root
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    "submount_parent".into(),
                )
                .expect("lookup submount_parent");
            let submount_child = submount_parent
                .lookup_child(&current_task, &mut LookupContext::default(), "submount".into())
                .expect("lookup submount_parent/submount");
            submount_child
                .mount(WhatToMount::Bind(evict_dir.clone()), MountpointFlags::empty())
                .expect("bind mount on submount_parent/submount");
            assert!(submount_child.entry.has_mounts());
            assert!(Arc::ptr_eq(
                &submount_child
                    .entry
                    .node
                    .canonical_dir_entry
                    .lock()
                    .entry
                    .upgrade()
                    .expect("submount_child canonical entry before evict"),
                &submount_child.entry,
            ));

            // Register inotify watchers on `root`, `evict_dir`, `destroy_dir`, `submount_parent`,
            // and `submount_child`.
            let watcher_key = WeakKey::from(&evict_dir_file);
            root.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(1),
                watcher_key.clone(),
            );
            evict_dir.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(2),
                watcher_key.clone(),
            );
            destroy_dir.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(3),
                watcher_key.clone(),
            );
            submount_parent.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(4),
                watcher_key.clone(),
            );
            submount_child.entry.node.ensure_watchers().add(
                InotifyMask::ALL_EVENTS,
                WdNumber::from_raw(5),
                watcher_key,
            );
            hook.events.lock().clear();

            // `RevalidateResult::Evict` removes cached entries and detaches mounts without marking
            // them `IS_DEAD` or firing deletion notifications.
            *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Evict);
            let fresh_evict_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "evict_dir".into())
                .expect("re-lookup evict_dir");
            assert!(!Arc::ptr_eq(&fresh_evict_dir.entry, &evict_dir.entry));
            assert!(evict_dir.entry.is_evicted());
            assert!(!evict_dir.entry.is_dead());
            assert!(!fresh_evict_dir.entry.is_evicted());
            assert!(hook.events.lock().is_empty());
            let mut sink = NoopDirentSink::default();
            evict_dir_file
                .readdir(&current_task, &mut sink)
                .expect("readdir on evicted open dir should not fail with ENOENT");
            hook.events.lock().clear();

            // Unreferenced entries evicted from cache are dropped from the filesystem dcache.
            dir_entries(&root.entry.node).lock().remove("unref_file".as_bytes());
            assert_eq!(
                root.lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    "unref_file".into()
                )
                .unwrap_err(),
                errno!(ENOENT)
            );
            assert!(weak_unref_file.upgrade().is_none());

            // Evicting an unreferenced multi-level directory tree iteratively evicts cached
            // descendants (`subdir` and `nested`) so no `DirEntry` or `FsNode` remains pinned in
            // `dcache` or `FsNodeCache`.
            dir_entries(&root.entry.node).lock().remove("unref_dir".as_bytes());
            assert_eq!(
                root.lookup_child(&current_task, &mut LookupContext::default(), "unref_dir".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert!(weak_nested.upgrade().is_none());
            assert!(weak_subdir.upgrade().is_none());
            assert!(weak_unref_dir.upgrade().is_none());
            assert!(weak_unref_dir_node.upgrade().is_none());
            // Flush delayed `FsNode` release across both directory levels so `unref_dir` drops
            // `subdir` and `subdir` drops `nested`.
            current_task.trigger_delayed_releaser();
            assert!(weak_subdir_node.upgrade().is_none());
            current_task.trigger_delayed_releaser();
            assert!(weak_nested_node.upgrade().is_none());

            // Evicting a mountpoint or an ancestor of a mountpoint detaches mounts and clears
            // descendant `canonical_dir_entry` references without marking any evicted entry
            // `IS_DEAD` or firing deletion notifications.
            let fresh_mount_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "mount_dir".into())
                .expect("re-lookup mount_dir");
            assert!(!Arc::ptr_eq(&fresh_mount_dir.entry, &mount_dir.entry));
            assert!(mount_dir.entry.is_evicted());
            assert!(!mount_dir.entry.is_dead());
            assert!(!mount_dir.entry.has_mounts());

            let fresh_submount_parent = root
                .lookup_child(
                    &current_task,
                    &mut LookupContext::default(),
                    "submount_parent".into(),
                )
                .expect("re-lookup submount_parent");
            assert!(!Arc::ptr_eq(&fresh_submount_parent.entry, &submount_parent.entry));
            assert!(submount_parent.entry.is_evicted());
            assert!(submount_child.entry.is_evicted());
            assert!(!submount_parent.entry.is_dead());
            assert!(!submount_child.entry.is_dead());
            assert!(!submount_child.entry.has_mounts());
            assert!(submount_child.entry.node.canonical_dir_entry.lock().entry.upgrade().is_none());
            assert!(hook.events.lock().is_empty());

            // `RevalidateResult::Destroy` marks the evicted entry `IS_DEAD`, causes `readdir` on
            // the open directory descriptor to fail with `ENOENT`, and fires deletion events.
            *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Destroy);
            let fresh_destroy_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "destroy_dir".into())
                .expect("re-lookup destroy_dir");
            assert!(!Arc::ptr_eq(&fresh_destroy_dir.entry, &destroy_dir.entry));
            assert!(destroy_dir.entry.is_dead());
            let mut sink = NoopDirentSink::default();
            assert_eq!(
                destroy_dir_file.readdir(&current_task, &mut sink).unwrap_err(),
                errno!(ENOENT)
            );
            assert!(
                hook.events
                    .lock()
                    .iter()
                    .any(|(mask, name)| *mask == InotifyMask::DELETE && name == "destroy_dir")
            );
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_evicted_dir_does_not_repopulate_caches() {
        spawn_kernel_and_run(async |current_task| {
            // Use `CacheMode::Permanent` so any child erroneously registered in `dcache` stays
            // strongly pinned forever, making cache-pinning regressions deterministic.
            let lookup_count = Arc::new(AtomicUsize::new(0));
            let fs = FileSystem::new(
                current_task.kernel(),
                CacheMode::Permanent,
                CountingTestFs::default(),
                FileSystemOptions::default(),
            )
            .expect("create permanent counting fs");
            let root_ino = fs.allocate_ino();
            fs.create_root(
                root_ino,
                CountingDirNode { lookup_count: lookup_count.clone(), entries: Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();

            let evicted_dir = root
                .create_node(&current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            let sub = evicted_dir
                .create_node(&current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir/sub");
            let _ = sub
                .create_node(&current_task, "leaf".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create dir/sub/leaf");
            drop(sub);

            // Evict `dir` while keeping `evicted_dir` open/referenced, and establish a live
            // canonical `DirEntry` under `fresh_dir/sub`.
            *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Evict);
            let fresh_dir = root
                .lookup_child(&current_task, &mut LookupContext::default(), "dir".into())
                .expect("re-lookup dir");
            *counting_fs(&fs).revalidate_result.lock() = None;
            assert!(evicted_dir.entry.is_evicted());
            assert!(!evicted_dir.entry.is_dead());
            assert!(evicted_dir.entry.children.read().is_empty());

            let fresh_sub = fresh_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "sub".into())
                .expect("lookup fresh_dir/sub");
            assert!(!fresh_sub.entry.is_evicted());

            // Lookups and creations through the evicted handle succeed, propagate `IS_EVICTED`,
            // do not repopulate `children` or `dcache`, and do not overwrite live
            // `canonical_dir_entry` pointers.
            let (
                weak_detached_sub,
                weak_detached_leaf,
                weak_created_file,
                weak_created_dir,
                weak_created_grandchild,
            ) = {
                let detached_sub = evicted_dir
                    .lookup_child(&current_task, &mut LookupContext::default(), "sub".into())
                    .expect("lookup sub via evicted dir");
                assert!(detached_sub.entry.is_evicted());
                assert!(!detached_sub.entry.is_dead());
                assert!(!Arc::ptr_eq(&detached_sub.entry, &fresh_sub.entry));

                let detached_leaf = detached_sub
                    .lookup_child(&current_task, &mut LookupContext::default(), "leaf".into())
                    .expect("lookup leaf via detached sub");
                assert!(detached_leaf.entry.is_evicted());

                let created_file = evicted_dir
                    .create_node(
                        &current_task,
                        "created_file".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create file in evicted dir");
                assert!(created_file.entry.is_evicted());

                let created_dir = evicted_dir
                    .create_node(
                        &current_task,
                        "created_dir".into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create dir in evicted dir");
                assert!(created_dir.entry.is_evicted());
                assert!(
                    created_dir.entry.node.canonical_dir_entry.lock().entry.upgrade().is_none()
                );

                let created_grandchild = created_dir
                    .create_node(
                        &current_task,
                        "grandchild".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create grandchild in detached dir");
                assert!(created_grandchild.entry.is_evicted());

                assert!(evicted_dir.entry.children.read().is_empty());
                assert!(detached_sub.entry.children.read().is_empty());
                assert!(created_dir.entry.children.read().is_empty());
                {
                    let canonical = fresh_sub.entry.node.canonical_dir_entry.lock();
                    assert!(Arc::ptr_eq(
                        &canonical.entry.upgrade().expect("live canonical entry intact"),
                        &fresh_sub.entry,
                    ));
                    assert!(Arc::ptr_eq(
                        &canonical.parent.upgrade().expect("live canonical parent intact"),
                        &fresh_dir.entry,
                    ));
                }

                (
                    Arc::downgrade(&detached_sub.entry),
                    Arc::downgrade(&detached_leaf.entry),
                    Arc::downgrade(&created_file.entry),
                    Arc::downgrade(&created_dir.entry),
                    Arc::downgrade(&created_grandchild.entry),
                )
            };
            assert!(weak_detached_sub.upgrade().is_none());
            assert!(weak_detached_leaf.upgrade().is_none());
            assert!(weak_created_file.upgrade().is_none());
            assert!(weak_created_dir.upgrade().is_none());
            assert!(weak_created_grandchild.upgrade().is_none());

            // Renaming out of an evicted directory into a live directory clears `IS_EVICTED`,
            // restores `canonical_dir_entry`, and caches the entry under the live parent.
            let live_dir = root
                .create_node(&current_task, "live_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create live_dir");
            NamespaceNode::rename(
                &current_task,
                &evicted_dir,
                "created_dir".into(),
                &live_dir,
                "rescued".into(),
                RenameFlags::empty(),
            )
            .expect("rename out of evicted dir");
            let lookups_before = lookup_count.load(Ordering::SeqCst);
            let rescued = live_dir
                .lookup_child(&current_task, &mut LookupContext::default(), "rescued".into())
                .expect("lookup rescued");
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups_before);
            assert!(!rescued.entry.is_evicted());
            {
                let canonical = rescued.entry.node.canonical_dir_entry.lock();
                assert!(Arc::ptr_eq(
                    &canonical.entry.upgrade().expect("rescued canonical entry"),
                    &rescued.entry,
                ));
                assert!(Arc::ptr_eq(
                    &canonical.parent.upgrade().expect("rescued canonical parent"),
                    &live_dir.entry,
                ));
            }

            // Renaming a live directory with a cached descendant into an evicted directory evicts
            // the moved subtree from caches so `evicted_dir` is not pinned in `dcache`.
            let (weak_evicted_dir, weak_moved_in, weak_moved_child) = {
                let moved_in = live_dir
                    .create_node(
                        &current_task,
                        "to_evicted".into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create to_evicted");
                let moved_child = moved_in
                    .create_node(&current_task, "child".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                    .expect("create to_evicted/child");
                NamespaceNode::rename(
                    &current_task,
                    &live_dir,
                    "to_evicted".into(),
                    &evicted_dir,
                    "moved_in".into(),
                    RenameFlags::empty(),
                )
                .expect("rename into evicted dir");
                assert!(moved_in.entry.is_evicted());
                assert!(moved_child.entry.is_evicted());
                assert!(moved_in.entry.children.read().is_empty());
                assert!(evicted_dir.entry.children.read().is_empty());
                assert!(moved_in.entry.node.canonical_dir_entry.lock().entry.upgrade().is_none());
                let weak_evicted_dir = Arc::downgrade(&evicted_dir.entry);
                let weak_moved_in = Arc::downgrade(&moved_in.entry);
                let weak_moved_child = Arc::downgrade(&moved_child.entry);
                drop(evicted_dir);
                (weak_evicted_dir, weak_moved_in, weak_moved_child)
            };
            assert!(weak_moved_child.upgrade().is_none());
            assert!(weak_moved_in.upgrade().is_none());
            assert!(weak_evicted_dir.upgrade().is_none());
        })
        .await;
    }

    #[::fuchsia::test]
    async fn test_revalidate_concurrent_rename_preserves_moved_entry() {
        spawn_kernel_and_run(async |current_task| {
            let hook = Arc::new(RecordingNotifyHook { events: Mutex::new(Vec::new()) });
            let hook_for_expando: Arc<dyn NotifyHook> = hook.clone();
            current_task.kernel().expando.get_or_init(move || hook_for_expando);

            let (fs, _lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();
            let mount_target = root
                .create_node(&current_task, "target".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create mount target");
            let watcher_file =
                mount_target.open(&current_task, OpenFlags::RDONLY).expect("open mount target");
            let watcher_key = WeakKey::from(&watcher_file);
            let mut next_wd = 1i32;

            let cases = [
                (true, RevalidateResult::Evict, false, "same_evict"),
                (true, RevalidateResult::Destroy, false, "same_destroy"),
                (false, RevalidateResult::Evict, false, "cross_evict"),
                (false, RevalidateResult::Destroy, false, "cross_destroy"),
                (true, RevalidateResult::Evict, true, "same_evict_replaced"),
                (true, RevalidateResult::Destroy, true, "same_destroy_replaced"),
                (false, RevalidateResult::Evict, true, "cross_evict_replaced"),
                (false, RevalidateResult::Destroy, true, "cross_destroy_replaced"),
            ];

            for (same_parent, result, replace_source, prefix) in cases {
                let old_dir = root
                    .create_node(
                        &current_task,
                        format!("{prefix}_old").as_str().into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create old_dir");
                let new_dir = if same_parent {
                    old_dir.clone()
                } else {
                    root.create_node(
                        &current_task,
                        format!("{prefix}_new").as_str().into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create new_dir")
                };

                let child = old_dir
                    .create_node(&current_task, "a".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create a");
                let child_file = child.open(&current_task, OpenFlags::RDONLY).expect("open a");
                let sub = child
                    .create_node(&current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create a/sub");
                sub.mount(WhatToMount::Bind(mount_target.clone()), MountpointFlags::empty())
                    .expect("bind mount on a/sub");
                assert!(sub.entry.has_mounts());

                for node in [&old_dir.entry.node, &child.entry.node, &sub.entry.node] {
                    node.ensure_watchers().add(
                        InotifyMask::ALL_EVENTS,
                        WdNumber::from_raw(next_wd),
                        watcher_key.clone(),
                    );
                    next_wd += 1;
                }
                if !same_parent {
                    new_dir.entry.node.ensure_watchers().add(
                        InotifyMask::ALL_EVENTS,
                        WdNumber::from_raw(next_wd),
                        watcher_key.clone(),
                    );
                    next_wd += 1;
                }

                // Perform a concurrent rename of `old_dir/a` -> `new_dir/b` (and when
                // `replace_source` is set, create a fresh replacement at `old_dir/a` to exercise
                // the `std::ptr::eq` mismatch check in `remove_if_child_matches`) while
                // `revalidate()` on `old_dir/a` is in flight, then return `Evict` or `Destroy`.
                let old_dir_for_hook = old_dir.clone();
                let new_dir_for_hook = new_dir.clone();
                let child_entry_for_hook = child.entry.clone();
                let mount_target_for_hook = mount_target.clone();
                let notify_hook_for_revalidate = hook.clone();
                let replacement_slot: Arc<Mutex<Option<(NamespaceNode, NamespaceNode)>>> =
                    Arc::new(Mutex::new(None));
                let replacement_slot_for_hook = replacement_slot.clone();
                *counting_fs(&fs).on_revalidate.lock() = Some(Box::new(move |task, entry| {
                    assert!(std::ptr::eq(entry, Arc::as_ptr(&child_entry_for_hook)));
                    NamespaceNode::rename(
                        task,
                        &old_dir_for_hook,
                        "a".into(),
                        &new_dir_for_hook,
                        "b".into(),
                        RenameFlags::empty(),
                    )
                    .expect("concurrent rename during revalidate");
                    let moved_b = new_dir_for_hook
                        .lookup_child(task, &mut LookupContext::default(), "b".into())
                        .expect("lookup moved b");
                    assert!(Arc::ptr_eq(&moved_b.entry, &child_entry_for_hook));
                    moved_b
                        .mount(
                            WhatToMount::Bind(mount_target_for_hook.clone()),
                            MountpointFlags::empty(),
                        )
                        .expect("bind mount on moved b");
                    if replace_source {
                        let replacement = old_dir_for_hook
                            .create_node(task, "a".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                            .expect("create replacement a");
                        let replacement_sub = replacement
                            .create_node(task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                            .expect("create replacement a/sub");
                        replacement_sub
                            .mount(
                                WhatToMount::Bind(mount_target_for_hook),
                                MountpointFlags::empty(),
                            )
                            .expect("bind mount on replacement a/sub");
                        *replacement_slot_for_hook.lock() = Some((replacement, replacement_sub));
                    }
                    notify_hook_for_revalidate.events.lock().clear();
                    result
                }));

                let lookup_res =
                    old_dir.lookup_child(&current_task, &mut LookupContext::default(), "a".into());
                assert!(counting_fs(&fs).on_revalidate.lock().is_none());

                if replace_source {
                    let (replacement, replacement_sub) =
                        replacement_slot.lock().take().expect("replacement created");
                    let looked_up = lookup_res.expect("lookup sees replacement a");
                    assert!(Arc::ptr_eq(&looked_up.entry, &replacement.entry));
                    assert!(!Arc::ptr_eq(&looked_up.entry, &child.entry));
                    let cached_a = old_dir
                        .entry
                        .read_children()
                        .get("a".into())
                        .and_then(Weak::upgrade)
                        .expect("replacement still cached at old_dir/a");
                    assert!(Arc::ptr_eq(&cached_a, &replacement.entry));
                    {
                        let canonical = replacement.entry.node.canonical_dir_entry.lock();
                        assert!(Arc::ptr_eq(
                            &canonical.entry.upgrade().expect("replacement canonical entry"),
                            &replacement.entry,
                        ));
                        assert!(Arc::ptr_eq(
                            &canonical.parent.upgrade().expect("replacement canonical parent"),
                            &old_dir.entry,
                        ));
                    }
                    assert!(replacement_sub.entry.has_mounts());
                    assert!(!replacement.entry.is_dead());
                    assert!(!replacement.entry.is_evicted());
                    assert!(!replacement_sub.entry.is_dead());
                    assert!(!replacement_sub.entry.is_evicted());
                } else {
                    assert_eq!(lookup_res.unwrap_err(), errno!(ENOENT));
                }

                // The moved entry remains cached at its destination with its child,
                // `canonical_dir_entry`, and mounts intact, is not marked `IS_DEAD` or `IS_EVICTED`,
                // and emits no deletion notifications.
                let cached_b = new_dir
                    .entry
                    .read_children()
                    .get("b".into())
                    .and_then(Weak::upgrade)
                    .expect("moved entry still cached at destination");
                assert!(Arc::ptr_eq(&cached_b, &child.entry));
                let cached_sub = child
                    .entry
                    .read_children()
                    .get("sub".into())
                    .and_then(Weak::upgrade)
                    .expect("sub still cached under moved entry");
                assert!(Arc::ptr_eq(&cached_sub, &sub.entry));

                {
                    let canonical = child.entry.node.canonical_dir_entry.lock();
                    assert!(Arc::ptr_eq(
                        &canonical.entry.upgrade().expect("moved canonical entry"),
                        &child.entry,
                    ));
                    assert!(Arc::ptr_eq(
                        &canonical.parent.upgrade().expect("moved canonical parent"),
                        &new_dir.entry,
                    ));
                }
                {
                    let sub_canonical = sub.entry.node.canonical_dir_entry.lock();
                    assert!(Arc::ptr_eq(
                        &sub_canonical.entry.upgrade().expect("sub canonical entry"),
                        &sub.entry,
                    ));
                }
                assert!(child.entry.has_mounts());
                assert!(sub.entry.has_mounts());
                assert!(!child.entry.is_dead());
                assert!(!child.entry.is_evicted());
                assert!(!sub.entry.is_dead());
                assert!(!sub.entry.is_evicted());
                assert!(hook.events.lock().is_empty());
                let mut sink = NoopDirentSink::default();
                child_file
                    .readdir(&current_task, &mut sink)
                    .expect("readdir on moved open dir should succeed");
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_casefold_case_only_rename() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, _lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();
            let cf = root
                .create_node(&current_task, "cf".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create cf");
            cf.entry.set_casefold(&current_task, true).expect("enable casefold");

            let foo = cf
                .create_node(&current_task, "Foo".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Foo");
            let sub = cf
                .create_node(&current_task, "Sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create Sub");
            sub.create_node(&current_task, "nested".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create nested");

            let rename = |old_dir: &NamespaceNode,
                          old: &str,
                          new_dir: &NamespaceNode,
                          new: &str,
                          flags: RenameFlags| {
                NamespaceNode::rename(
                    &current_task,
                    old_dir,
                    old.into(),
                    new_dir,
                    new.into(),
                    flags,
                )
            };

            // NOREPLACE fails with EEXIST; EXCHANGE with itself is a no-op.
            let renames = counting_fs(&fs).rename_count.load(Ordering::SeqCst);
            assert_eq!(
                rename(&cf, "Foo", &cf, "foo", RenameFlags::NOREPLACE).unwrap_err(),
                errno!(EEXIST),
            );
            rename(&cf, "Foo", &cf, "foo", RenameFlags::EXCHANGE).expect("exchange self");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames);

            // Single-handle case-only file and non-empty dir renames invoke fs.rename with
            // `state.replaced == None` (otherwise `CountingTestFs::rename` returns ENOTEMPTY) and
            // keep the entry alive.
            rename(&cf, "Foo", &cf, "foo", RenameFlags::empty()).expect("rename Foo -> foo");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames + 1);
            assert!(!foo.entry.is_dead());

            rename(&cf, "Sub", &cf, "sub", RenameFlags::empty()).expect("rename Sub -> sub");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames + 2);
            assert!(!sub.entry.is_dead());

            // Cross-handle case-only rename of a non-empty directory clears `state.replaced` and
            // does not destroy the peer handle.
            let cf_alias = NamespaceNode {
                mount: root.mount.clone(),
                entry: DirEntry::new_uncached(
                    cf.entry.node.clone(),
                    Some(root.entry.clone()),
                    "cf_alias".into(),
                ),
            };
            let peer_sub = cf_alias
                .lookup_child(&current_task, &mut LookupContext::default(), "sub".into())
                .expect("lookup peer_sub");
            rename(&cf_alias, "sub", &cf, "SUB", RenameFlags::empty())
                .expect("cross-handle rename sub -> SUB");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames + 3);
            assert!(!sub.entry.is_dead());
            assert!(!peer_sub.entry.is_dead());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_casefold_rename_distinct_nodes_matching_casefold() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, _lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();
            let cf = root
                .create_node(&current_task, "cf".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create cf");
            cf.entry.set_casefold(&current_task, true).expect("enable casefold");

            let cf_alias = NamespaceNode {
                mount: root.mount.clone(),
                entry: DirEntry::new_uncached(
                    cf.entry.node.clone(),
                    Some(root.entry.clone()),
                    "cf_alias".into(),
                ),
            };
            // `CountingTestFs` only folds ASCII, so NFC and NFD variants resolve to distinct
            // `FsNode`s even though `names_equal_casefold` treats them as equal.
            let nfc_dir = cf_alias
                .create_node(&current_task, "\u{00e4}".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create nfc_dir");
            let nfd_dir = cf
                .create_node(&current_task, "a\u{0308}".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create nfd_dir");
            nfd_dir
                .create_node(&current_task, "inside".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create inside");

            let rename = |flags: RenameFlags| {
                NamespaceNode::rename(
                    &current_task,
                    &cf_alias,
                    "\u{00e4}".into(),
                    &cf,
                    "a\u{0308}".into(),
                    flags,
                )
            };

            // Distinct nodes must not be treated as a case-only rename: `EXCHANGE` keeps
            // `state.replaced` and swaps them, non-empty overwrite fails with `ENOTEMPTY`, and
            // overwriting the emptied target destroys it.
            rename(RenameFlags::EXCHANGE).expect("exchange distinct NFC/NFD dirs");
            {
                let entries = dir_entries(&cf.entry.node).lock();
                assert!(Arc::ptr_eq(&entries[FsStr::new("\u{00e4}")], &nfd_dir.entry.node));
                assert!(Arc::ptr_eq(&entries[FsStr::new("a\u{0308}")], &nfc_dir.entry.node));
            }
            rename(RenameFlags::EXCHANGE).expect("exchange back distinct NFC/NFD dirs");

            assert_eq!(rename(RenameFlags::empty()).unwrap_err(), errno!(ENOTEMPTY));

            nfd_dir
                .unlink(
                    &current_task,
                    "inside".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink inside");
            rename(RenameFlags::empty()).expect("overwrite empty NFD dir");
            assert!(nfd_dir.entry.is_dead());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_rename_concurrent_unlock_dir_splice_is_noop() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs(&current_task);
            let root = Namespace::new(fs.clone()).root();

            let locked = root
                .create_node(&current_task, "locked".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create locked");
            let sub = locked
                .create_node(&current_task, "plain_sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create plain_sub");
            // Map a simulated ciphertext alias to the same directory FsNode on the backend.
            dir_entries(&locked.entry.node)
                .lock()
                .insert("cipher_sub".into(), sub.entry.node.clone());
            locked.entry.remove_child("plain_sub".into(), Some(&current_task.kernel().mounts));
            drop(sub);

            // Lock `locked` and trigger unlock mid-source-lookup so `renamed` ("cipher_sub") is
            // stamped `NO_KEY`, then target lookup ("plain_sub") splices `renamed` in place via
            // `reusable_dir` so `renamed` and `replaced` are the same `DirEntry`.
            let renames = counting_fs(&fs).rename_count.load(Ordering::SeqCst);
            locked.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy::default());
            });
            *counting_fs(&fs).unlock_node_on_lookup.lock() = Some(locked.entry.node.clone());
            NamespaceNode::rename(
                &current_task,
                &locked,
                "cipher_sub".into(),
                &locked,
                "plain_sub".into(),
                RenameFlags::empty(),
            )
            .expect("concurrent-unlock splice rename is a no-op");
            assert_eq!(counting_fs(&fs).rename_count.load(Ordering::SeqCst), renames);
            assert_eq!(locked.entry.copy_child_names(), vec![FsString::from("plain_sub")]);

            let lookups_before = lookup_count.load(Ordering::SeqCst);
            let post_splice = locked
                .lookup_child(&current_task, &mut LookupContext::default(), "plain_sub".into())
                .expect("lookup plain_sub after splice");
            assert_eq!(lookup_count.load(Ordering::SeqCst), lookups_before);
            assert!(!post_splice.entry.has_nokey_name());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_casefold_case_only_rename_selinux_skips_unlink() {
        spawn_kernel_with_selinux_and_run(async |current_task, security_server| {
            let policy_bytes =
                include_bytes!("../../../lib/selinux/testdata/policies/aosp_sepolicy").to_vec();
            security::selinuxfs_load_policy(current_task, policy_bytes).expect("load policy");

            let fs = TmpFs::new_fs_with_options(
                current_task.kernel(),
                FileSystemOptions {
                    params: MountParams::parse("casefold".into()).expect("parse casefold"),
                    ..Default::default()
                },
            )
            .expect("create casefold tmpfs");
            security::file_system_resolve_security(current_task, &fs).expect("resolve fs security");
            let root = Namespace::new(fs).root();

            // Under `aosp_sepolicy`, `system_server` has `dir:{search,remove_name,add_name}` on
            // `system_data_file` and `file:rename` (without `file:unlink`) on `fscklogs`.
            let create_with_context =
                |parent: &NamespaceNode, name: &str, mode: FileMode, context: &[u8]| {
                    let fscreate_sid = security_server
                        .security_context_to_sid(context.into())
                        .expect("resolve fscreate context");
                    let mut creds = Credentials::clone(&current_task.current_creds());
                    creds.security_state.fscreate_sid = Some(fscreate_sid);
                    current_task.override_creds(creds.into(), || {
                        parent
                            .create_node(current_task, name.into(), mode, DeviceId::NONE)
                            .expect("create labeled node")
                    })
                };

            let cf = create_with_context(
                &root,
                "cf",
                mode!(IFDIR, 0o755),
                b"u:object_r:system_data_file:s0",
            );
            cf.entry.set_casefold(current_task, true).expect("enable casefold");
            create_with_context(&cf, "Foo", mode!(IFREG, 0o644), b"u:object_r:fscklogs:s0");
            create_with_context(&cf, "bar", mode!(IFREG, 0o644), b"u:object_r:fscklogs:s0");

            security_server.set_enforcing(true);
            let domain_sid = security_server
                .security_context_to_sid(b"u:r:system_server:s0".into())
                .expect("resolve domain context");
            let mut creds = Credentials::clone(&current_task.current_creds());
            creds.security_state.current_sid = domain_sid;
            creds.security_state.fscreate_sid = None;
            current_task.set_creds(creds);

            // Replacing a distinct file requires `file:unlink` and is denied.
            assert_eq!(
                NamespaceNode::rename(
                    current_task,
                    &cf,
                    "Foo".into(),
                    &cf,
                    "bar".into(),
                    RenameFlags::empty(),
                )
                .unwrap_err(),
                errno!(EACCES),
            );

            // A case-only rename does not remove any entry and must not require `file:unlink`.
            NamespaceNode::rename(
                current_task,
                &cf,
                "Foo".into(),
                &cf,
                "foo".into(),
                RenameFlags::empty(),
            )
            .expect("case-only rename should not check file:unlink");
            let mut names = cf.entry.copy_child_names();
            names.sort();
            assert_eq!(names, vec![FsString::from("bar"), FsString::from("foo")]);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_lookup_create_unlink_and_rename() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();
            let lookup = |dir: &NamespaceNode, name: &[u8]| {
                dir.lookup_child(&current_task, &mut LookupContext::default(), name.into())
            };
            let lookups = || lookup_count.load(Ordering::SeqCst);

            // Lookup miss caches ENOENT; create over a negative entry skips the pre-lookup.
            assert_eq!(lookup(&root, b"missing").unwrap_err(), errno!(ENOENT));
            let n = lookups();
            assert_eq!(lookup(&root, b"missing").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n);
            let created = root
                .create_node(&current_task, "missing".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create over negative");
            assert_eq!(lookups(), n);

            // Unlink and rmdir seed negative entries; hard link replaces a negative entry.
            root.unlink(
                &current_task,
                "missing".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink file");
            let n = lookups();
            assert_eq!(lookup(&root, b"missing").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n);

            let sub = root
                .create_node(&current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("mkdir sub");
            root.unlink(
                &current_task,
                "sub".into(),
                UnlinkKind::Directory,
                DirectoryMode::AllowAny,
            )
            .expect("rmdir sub");
            drop(sub);
            let n = lookups();
            assert_eq!(lookup(&root, b"sub").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n);

            let target = root
                .create_node(&current_task, "target".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create target");
            root.link(&current_task, "missing".into(), &target).expect("link");
            assert!(lookup(&root, b"missing").is_ok());
            drop(created);

            // Plain rename seeds negative on old name; EXCHANGE keeps both positive.
            NamespaceNode::rename(
                &current_task,
                &root,
                "missing".into(),
                &root,
                "moved".into(),
                RenameFlags::empty(),
            )
            .expect("plain rename");
            let n = lookups();
            assert_eq!(lookup(&root, b"missing").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n);

            let _other = root
                .create_node(&current_task, "other".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create other");
            NamespaceNode::rename(
                &current_task,
                &root,
                "moved".into(),
                &root,
                "other".into(),
                RenameFlags::EXCHANGE,
            )
            .expect("exchange rename");
            assert!(lookup(&root, b"moved").is_ok());
            assert!(lookup(&root, b"other").is_ok());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_casefold_and_name_max() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs).root();
            let lookup = |dir: &NamespaceNode, name: &[u8]| {
                dir.lookup_child(&current_task, &mut LookupContext::default(), name.into())
            };
            let lookups = || lookup_count.load(Ordering::SeqCst);

            let cf = root
                .create_node(&current_task, "cf".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create cf");
            cf.entry.set_casefold(&current_task, true).expect("enable casefold");
            assert_eq!(lookup(&cf, "caf\u{00e9}".as_bytes()).unwrap_err(), errno!(ENOENT));
            assert_eq!(lookup(&cf, "stra\u{00df}e".as_bytes()).unwrap_err(), errno!(ENOENT));
            assert_eq!(lookup(&cf, b"bad\x80name").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookup(&cf, "k".repeat(100).as_bytes()).unwrap_err(), errno!(ENOENT));
            let n = lookups();
            assert_eq!(lookup(&cf, "CAFE\u{0301}".as_bytes()).unwrap_err(), errno!(ENOENT));
            assert_eq!(lookup(&cf, b"STRASSE").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookup(&cf, b"bad\x80name").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n);
            // Kelvin sign (3 bytes) folds to 'k' (1 byte); overlong input still returns ENAMETOOLONG.
            assert_eq!(
                lookup(&cf, "\u{212A}".repeat(100).as_bytes()).unwrap_err(),
                errno!(ENAMETOOLONG)
            );

            let _foo = cf
                .create_node(&current_task, "Foo".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create Foo");
            NamespaceNode::rename(
                &current_task,
                &cf,
                "Foo".into(),
                &cf,
                "foo".into(),
                RenameFlags::empty(),
            )
            .expect("case-only rename");
            assert!(lookup(&cf, b"FOO").is_ok());

            cf.unlink(
                &current_task,
                "foo".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink foo");
            cf.entry.set_casefold(&current_task, false).expect("disable casefold");
            let n = lookups();
            assert_eq!(lookup(&cf, b"foo").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n + 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_create_errors_and_eexist_race() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookup_count) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();
            let lookup = |name: &[u8]| {
                root.lookup_child(&current_task, &mut LookupContext::default(), name.into())
            };
            let lookups = || lookup_count.load(Ordering::SeqCst);

            // Failed create clears cached negative; EEXIST falls back to lookup on O_CREAT & O_EXCL.
            assert_eq!(lookup(b"errfile").unwrap_err(), errno!(ENOENT));
            *counting_fs(&fs).fail_mknod_err.lock() = Some(errno!(EIO));
            assert_eq!(
                root.create_node(
                    &current_task,
                    "errfile".into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE
                )
                .unwrap_err(),
                errno!(EIO)
            );
            let n = lookups();
            assert_eq!(lookup(b"errfile").unwrap_err(), errno!(ENOENT));
            assert_eq!(lookups(), n + 1);

            *counting_fs(&fs).fail_mknod_err.lock() = Some(errno!(EEXIST));
            let opened = current_task
                .open_namespace_node_at(
                    root.clone(),
                    "errfile".into(),
                    OpenFlags::CREAT | OpenFlags::RDWR,
                    mode!(IFREG, 0o644),
                    ResolveFlags::empty(),
                )
                .expect("O_CREAT recovers from EEXIST");
            assert!(lookup(b"errfile").is_ok());
            drop(opened);

            assert_eq!(lookup(b"exclrace").unwrap_err(), errno!(ENOENT));
            assert_eq!(
                current_task
                    .open_namespace_node_at(
                        root.clone(),
                        "exclrace".into(),
                        OpenFlags::CREAT | OpenFlags::EXCL | OpenFlags::RDWR,
                        mode!(IFREG, 0o644),
                        ResolveFlags::empty(),
                    )
                    .unwrap_err(),
                errno!(EEXIST)
            );
            *counting_fs(&fs).fail_mknod_err.lock() = None;
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_capacity_purge_and_opt_out() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 3 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();
            let dir = root
                .create_node(&current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            let miss = |parent: &NamespaceNode, name: &str| {
                assert_eq!(
                    parent
                        .lookup_child(&current_task, &mut LookupContext::default(), name.into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
            };

            // FIFO capacity bound (3) evicts oldest negative across directories.
            miss(&root, "n0");
            miss(&dir, "n1");
            miss(&root, "n2");
            let n = lookups.load(Ordering::SeqCst);
            miss(&root, "n0");
            miss(&dir, "n1");
            assert_eq!(lookups.load(Ordering::SeqCst), n);

            miss(&root, "n3"); // evicts n0
            let n = lookups.load(Ordering::SeqCst);
            miss(&dir, "n1");
            miss(&root, "n2");
            assert_eq!(lookups.load(Ordering::SeqCst), n);
            miss(&root, "n0"); // cache miss
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            // `forget_dir_entry_uses` and `purge_dcache` clear cached negatives, including on a
            // live directory evicted from the positive LRU.
            fs.forget_dir_entry_uses();
            let n = lookups.load(Ordering::SeqCst);
            miss(&dir, "n1");
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            for i in 0..4 {
                root.create_node(
                    &current_task,
                    format!("pos{i}").as_str().into(),
                    mode!(IFREG, 0o644),
                    DeviceId::NONE,
                )
                .expect("create file to evict dir from positive LRU");
            }
            fs.purge_dcache();
            let n = lookups.load(Ordering::SeqCst);
            miss(&dir, "n1");
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            // Opted-out FS, CacheMode::Uncached, and capacity 0 never cache negatives.
            for (mode, enabled) in [
                (CacheMode::Cached(CacheConfig { capacity: 16 }), false),
                (CacheMode::Uncached, true),
                (CacheMode::Cached(CacheConfig { capacity: 0 }), true),
            ] {
                let (other_fs, other_lookups) = create_counting_fs_with_options(
                    &current_task,
                    mode,
                    CountingTestFs { cache_negative_dentries: enabled, ..Default::default() },
                );
                let other_root = Namespace::new(other_fs).root();
                miss(&other_root, "x");
                miss(&other_root, "x");
                assert_eq!(other_lookups.load(Ordering::SeqCst), 2);
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_pipelined_lookup() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();
            let sub = root
                .create_node(&current_task, "sub".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create sub");

            // Drop `sub` from `root.children` so pipelining runs at `root` and prefetches `missing`.
            drop(sub);
            root.entry.remove_child("sub".into(), Some(&current_task.kernel().mounts));
            let res = root.entry.get_children_pipelined(
                &current_task,
                &root.mount,
                &["sub".into(), "missing".into()],
            );
            assert_eq!(res.len(), 2);
            let sub = NamespaceNode {
                mount: root.mount.clone(),
                entry: res[0].as_ref().expect("sub").clone(),
            };
            assert_eq!(res[1].as_ref().unwrap_err(), &errno!(ENOENT));

            // Ancestor-prefetched ENOENT is not cached; next lookup under `sub`'s lock caches it.
            let n = lookups.load(Ordering::SeqCst);
            let res = root.entry.get_children_pipelined(
                &current_task,
                &root.mount,
                &["sub".into(), "missing".into()],
            );
            assert_eq!(res[1].as_ref().unwrap_err(), &errno!(ENOENT));
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            let n = lookups.load(Ordering::SeqCst);
            assert_eq!(
                sub.lookup_child(&current_task, &mut LookupContext::default(), "missing".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n);

            // `remove_child` invalidates the cached negative.
            sub.entry.remove_child("missing".into(), Some(&current_task.kernel().mounts));
            assert_eq!(
                sub.lookup_child(&current_task, &mut LookupContext::default(), "missing".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_dead_and_encrypted_dirs() {
        spawn_kernel_and_run(async |current_task| {
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&[3u8; 64], 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let miss = |dir: &NamespaceNode, name: &str| {
                assert_eq!(
                    dir.lookup_child(&current_task, &mut LookupContext::default(), name.into())
                        .unwrap_err(),
                    errno!(ENOENT)
                );
            };

            // Removed directory (`IS_DEAD_DIR`) short-circuits to `ENOENT` without consulting the
            // filesystem or populating negative entries.
            let dead = root
                .create_node(&current_task, "dead".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dead");
            miss(&dead, "ghost");
            root.unlink(
                &current_task,
                "dead".into(),
                UnlinkKind::Directory,
                DirectoryMode::AllowAny,
            )
            .expect("rmdir dead");
            let n = lookups.load(Ordering::SeqCst);
            miss(&dead, "ghost");
            miss(&dead, "ghost");
            assert_eq!(lookups.load(Ordering::SeqCst), n);

            // Entry-only invalidated directory (`IS_DEAD` without `IS_DEAD_DIR`) neither serves
            // pre-existing negatives nor caches new ones.
            let destroyed = root
                .create_node(&current_task, "destroyed".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create destroyed");
            miss(&destroyed, "ghost");
            *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Destroy);
            let _fresh = root
                .lookup_child(&current_task, &mut LookupContext::default(), "destroyed".into())
                .expect("re-lookup destroyed");
            *counting_fs(&fs).revalidate_result.lock() = None;
            assert!(destroyed.entry.is_dead());
            assert!(!destroyed.entry.node.is_dead_dir());
            let n = lookups.load(Ordering::SeqCst);
            miss(&destroyed, "ghost");
            miss(&destroyed, "ghost");
            assert_eq!(lookups.load(Ordering::SeqCst), n + 2);

            // Unlocked encrypted dir caches negatives; locking it stops serving & caching them.
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });
            miss(&enc, "absent");
            let n = lookups.load(Ordering::SeqCst);
            miss(&enc, "absent");
            assert_eq!(lookups.load(Ordering::SeqCst), n);

            crypt.forget_wrapping_key(key_id, 0).expect("lock dir");
            let n = lookups.load(Ordering::SeqCst);
            miss(&enc, "absent");
            miss(&enc, "absent");
            assert_eq!(lookups.load(Ordering::SeqCst), n + 2);
        })
        .await;
    }

    fn create_permanent_counting_fs(
        current_task: &CurrentTask,
    ) -> (FileSystemHandle, NamespaceNode) {
        let (fs, _) = create_counting_fs_with_options(
            current_task,
            CacheMode::Permanent,
            CountingTestFs::default(),
        );
        let root = Namespace::new(fs.clone()).root();
        (fs, root)
    }

    #[fuchsia::test]
    async fn test_dead_dir_does_not_leak_dcache() {
        spawn_kernel_and_run(async |current_task| {
            let fs = TmpFs::new_fs(current_task.kernel());
            let root = Namespace::new(fs).root();

            let assert_dead_dir = |dead: &NamespaceNode| {
                assert!(dead.entry.flags().contains(DirEntryFlags::IS_DEAD));
                assert!(dead.entry.node.is_dead_dir());
                assert_eq!(
                    dead.open_create_node(
                        current_task,
                        "file".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .unwrap_err(),
                    errno!(ENOENT),
                );
                assert!(dead.entry.copy_child_names().is_empty());
            };

            // Directory removed via `rmdir`.
            let (weak_rmdir_entry, weak_rmdir_node) = {
                let dead = root
                    .create_node(current_task, "dead".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                    .expect("create dead");
                let weak_entry = Arc::downgrade(&dead.entry);
                let weak_node = Arc::downgrade(&dead.entry.node);

                root.unlink(
                    current_task,
                    "dead".into(),
                    UnlinkKind::Directory,
                    DirectoryMode::AllowAny,
                )
                .expect("rmdir dead");
                assert_dead_dir(&dead);

                (weak_entry, weak_node)
            };

            // Directory overwritten via `rename`.
            let src_dir = root
                .create_node(current_task, "src_dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create src_dir");
            let (weak_renamed_entry, weak_renamed_node) = {
                let dst_dir = root
                    .create_node(
                        current_task,
                        "dst_dir".into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create dst_dir");
                let weak_entry = Arc::downgrade(&dst_dir.entry);
                let weak_node = Arc::downgrade(&dst_dir.entry.node);

                NamespaceNode::rename(
                    current_task,
                    &root,
                    "src_dir".into(),
                    &root,
                    "dst_dir".into(),
                    RenameFlags::empty(),
                )
                .expect("rename src_dir over dst_dir");
                assert_dead_dir(&dst_dir);
                (weak_entry, weak_node)
            };
            drop(src_dir);

            current_task.trigger_delayed_releaser();
            assert!(weak_rmdir_entry.upgrade().is_none());
            assert!(weak_rmdir_node.upgrade().is_none());
            assert!(weak_renamed_entry.upgrade().is_none());
            assert!(weak_renamed_node.upgrade().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_evicted_alias_observes_dead_dir_after_unlink() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, root) = create_permanent_counting_fs(current_task);
            let src_file = root
                .create_node(current_task, "src_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create src_file");
            let (weak_alias_entry, weak_alias_node) = {
                let evicted_alias = root
                    .create_node(
                        current_task,
                        "aliased".into(),
                        mode!(IFDIR, 0o755),
                        DeviceId::NONE,
                    )
                    .expect("create aliased");
                *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Evict);
                let live_dir = root
                    .lookup_child(current_task, &mut LookupContext::default(), "aliased".into())
                    .expect("re-lookup aliased");
                *counting_fs(&fs).revalidate_result.lock() = None;
                assert!(evicted_alias.entry.is_evicted());
                assert!(!Arc::ptr_eq(&evicted_alias.entry, &live_dir.entry));
                assert!(Arc::ptr_eq(&evicted_alias.entry.node, &live_dir.entry.node));

                root.unlink(
                    current_task,
                    "aliased".into(),
                    UnlinkKind::Directory,
                    DirectoryMode::AllowAny,
                )
                .expect("rmdir aliased");
                drop(live_dir);

                assert!(evicted_alias.entry.is_dead());
                assert!(evicted_alias.entry.node.is_dead_dir());
                assert_eq!(
                    evicted_alias
                        .open_create_node(
                            current_task,
                            "child".into(),
                            mode!(IFREG, 0o644),
                            DeviceId::NONE,
                        )
                        .unwrap_err(),
                    errno!(ENOENT),
                );
                assert_eq!(
                    NamespaceNode::rename(
                        current_task,
                        &root,
                        "src_file".into(),
                        &evicted_alias,
                        "moved".into(),
                        RenameFlags::empty(),
                    )
                    .unwrap_err(),
                    errno!(ENOENT),
                );
                (Arc::downgrade(&evicted_alias.entry), Arc::downgrade(&evicted_alias.entry.node))
            };
            drop(src_file);
            current_task.trigger_delayed_releaser();
            assert!(weak_alias_entry.upgrade().is_none());
            assert!(weak_alias_node.upgrade().is_none());
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_revalidate_destroy_marks_entry_dead_without_dead_dir() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, root) = create_permanent_counting_fs(current_task);
            let src_file = root
                .create_node(current_task, "src_file".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create src_file");
            let destroyed_dir = root
                .create_node(
                    current_task,
                    "destroyed_dir".into(),
                    mode!(IFDIR, 0o755),
                    DeviceId::NONE,
                )
                .expect("create destroyed_dir");
            let existing_child = destroyed_dir
                .create_node(current_task, "existing".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create existing");
            drop(existing_child);
            destroyed_dir
                .entry
                .remove_child("existing".into(), Some(&current_task.kernel().mounts));

            *counting_fs(&fs).revalidate_result.lock() = Some(RevalidateResult::Destroy);
            let fresh = root
                .lookup_child(current_task, &mut LookupContext::default(), "destroyed_dir".into())
                .expect("re-lookup destroyed_dir");
            *counting_fs(&fs).revalidate_result.lock() = None;
            assert!(destroyed_dir.entry.is_dead());
            assert!(!destroyed_dir.entry.node.is_dead_dir());
            assert!(!fresh.entry.is_dead());
            assert!(!fresh.entry.node.is_dead_dir());

            // Entry-only invalidation (such as `SimpleDirectory` or procfs revalidation) leaves
            // the underlying node writable for both the invalidated handle and fresh entries,
            // while preventing the invalidated entry from repopulating `children` or the dcache.
            let weak_created = {
                let (created, status) = destroyed_dir
                    .open_create_node(
                        current_task,
                        "created".into(),
                        mode!(IFREG, 0o644),
                        DeviceId::NONE,
                    )
                    .expect("create on live invalidated dir entry");
                assert!(matches!(status, CreationStatus::Created(_)));
                assert!(destroyed_dir.entry.copy_child_names().is_empty());
                Arc::downgrade(&created.entry)
            };
            assert!(weak_created.upgrade().is_none());
            fresh
                .lookup_child(current_task, &mut LookupContext::default(), "created".into())
                .expect("fresh entry sees created child");

            NamespaceNode::rename(
                current_task,
                &root,
                "src_file".into(),
                &destroyed_dir,
                "moved".into(),
                RenameFlags::empty(),
            )
            .expect("rename into live invalidated dir entry");
            assert!(destroyed_dir.entry.copy_child_names().is_empty());
            destroyed_dir
                .unlink(
                    current_task,
                    "moved".into(),
                    UnlinkKind::NonDirectory,
                    DirectoryMode::AllowAny,
                )
                .expect("unlink in live invalidated dir entry");

            let weak_existing = {
                let looked_up = destroyed_dir
                    .lookup_child(current_task, &mut LookupContext::default(), "existing".into())
                    .expect("lookup existing on destroyed dir entry");
                assert!(destroyed_dir.entry.copy_child_names().is_empty());
                Arc::downgrade(&looked_up.entry)
            };
            assert!(weak_existing.upgrade().is_none());
            drop(src_file);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_fscrypt_aba_race_does_not_cache_false_negative() {
        spawn_kernel_and_run(async |current_task| {
            let raw_key = [3u8; 64];
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&raw_key, 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            // Create an existing plaintext file, then evict it from the VFS child cache while
            // keeping it in the backing directory.
            let secret = enc
                .create_node(&current_task, "secret".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create secret");
            let secret_ino = secret.entry.node.ino;
            drop(secret);
            enc.entry.remove_child("secret".into(), Some(&current_task.kernel().mounts));

            // Simulate the ABA race: the directory starts unlocked, the key is removed before the
            // backing lookup sees it (so the backing filesystem returns ENOENT for the plaintext
            // name), and the same key is re-added before `get_or_create_child`'s post-lookup check
            // runs.
            let crypt_for_hook = crypt.clone();
            *counting_fs(&fs).on_lookup.lock() = Some(Box::new(move |_dir, _name| {
                crypt_for_hook.forget_wrapping_key(key_id, 0).expect("lock during lookup");
                let readded =
                    crypt_for_hook.add_wrapping_key(&raw_key, 0).expect("re-add during lookup");
                assert_eq!(readded, key_id);
                Some(error!(ENOENT))
            }));

            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "secret".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );

            // The racy ENOENT must NOT have been cached as a negative entry: the next lookup must
            // reach the backing directory and find the existing file.
            let n = lookups.load(Ordering::SeqCst);
            let found = enc
                .lookup_child(&current_task, &mut LookupContext::default(), "secret".into())
                .expect("existing file must not be masked by stale negative entry");
            assert_eq!(found.entry.node.ino, secret_ino);
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            // Positive control: an ordinary miss in the unlocked encrypted directory with no key
            // transition is still cached.
            let n = lookups.load(Ordering::SeqCst);
            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "missing".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);
            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "missing".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_nokey_unlink_concurrent_unlock_does_not_seed_negative() {
        spawn_kernel_and_run(async |current_task| {
            let raw_key = [4u8; 64];
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&raw_key, 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            // Populate an entry representing the ciphertext no-key name visible while locked, plus
            // a distinct plaintext node that happens to share that literal name once unlocked.
            let nokey_name = "_nokey_ciphertext_name";
            let locked_target = enc
                .create_node(&current_task, nokey_name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create target");
            drop(locked_target);
            enc.entry.remove_child(nokey_name.into(), Some(&current_task.kernel().mounts));

            let plaintext_node = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let plaintext_ino = plaintext_node.ino;

            // Lock `enc` so `unlink` resolves `child_to_unlink` with `NO_KEY`. Mid-unlink, unlock
            // `enc` and expose the distinct plaintext file sharing the literal name.
            crypt.forget_wrapping_key(key_id, 0).expect("lock dir");
            let crypt_for_hook = crypt.clone();
            let plaintext_for_hook = plaintext_node.clone();
            *counting_fs(&fs).on_unlink.lock() = Some(Box::new(move |dir_node, name| {
                dir_entries(dir_node).lock().insert(name.to_owned(), plaintext_for_hook);
                let readded =
                    crypt_for_hook.add_wrapping_key(&raw_key, 0).expect("unlock during unlink");
                assert_eq!(readded, key_id);
            }));

            enc.unlink(
                &current_task,
                nokey_name.into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink via no-key name");

            // Unlinking a `NO_KEY` entry must not seed a negative entry in the now-unlocked
            // directory, so looking up the literal plaintext name must succeed.
            let n = lookups.load(Ordering::SeqCst);
            let found = enc
                .lookup_child(&current_task, &mut LookupContext::default(), nokey_name.into())
                .expect("plaintext entry sharing literal no-key name must remain visible");
            assert_eq!(found.entry.node.ino, plaintext_ino);
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_plaintext_unlink_fscrypt_aba_race_does_not_seed_negative() {
        spawn_kernel_and_run(async |current_task| {
            let raw_key = [8u8; 64];
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&raw_key, 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            // Create a plaintext entry that happens to match a valid no-key name.
            let name = "_plaintext_matching_proxy";
            let plaintext = enc
                .create_node(&current_task, name.into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create plaintext");
            let plaintext_node = plaintext.entry.node.clone();
            let plaintext_ino = plaintext_node.ino;
            drop(plaintext);

            // Simulate the ABA race during `unlink`: the directory starts unlocked, the key is
            // removed before the backend executes unlink (so the backend interprets `name` as a
            // no-key name and leaves the plaintext entry intact), and the key is re-added before
            // the post-unlink negative-seeding check runs.
            let crypt_for_hook = crypt.clone();
            let surviving_plaintext = plaintext_node.clone();
            *counting_fs(&fs).on_unlink.lock() = Some(Box::new(move |dir_node, unlinked_name| {
                dir_entries(dir_node).lock().insert(unlinked_name.to_owned(), surviving_plaintext);
                crypt_for_hook.forget_wrapping_key(key_id, 0).expect("lock during unlink");
                let readded =
                    crypt_for_hook.add_wrapping_key(&raw_key, 0).expect("re-add during unlink");
                assert_eq!(readded, key_id);
            }));

            enc.unlink(
                &current_task,
                name.into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink during key ABA");

            // The racy unlink must not have seeded a negative entry, so the next lookup hits the
            // backing directory and finds the surviving plaintext file.
            let n = lookups.load(Ordering::SeqCst);
            let found = enc
                .lookup_child(&current_task, &mut LookupContext::default(), name.into())
                .expect("surviving plaintext file must not be hidden by negative entry");
            assert_eq!(found.entry.node.ino, plaintext_ino);
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            // Positive control: unlinking without a key transition still seeds a negative entry.
            let normal = enc
                .create_node(&current_task, "normal".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create normal");
            drop(normal);
            enc.unlink(
                &current_task,
                "normal".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("normal unlink");
            let n = lookups.load(Ordering::SeqCst);
            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "normal".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_negative_cache_non_enoent_errors_not_cached() {
        spawn_kernel_and_run(async |current_task| {
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs { cache_negative_dentries: true, ..Default::default() },
            );
            let root = Namespace::new(fs.clone()).root();

            for err in [errno!(EACCES), errno!(ENOKEY), errno!(EIO), errno!(ENAMETOOLONG)] {
                let injected = err.clone();
                *counting_fs(&fs).on_lookup.lock() =
                    Some(Box::new(move |_dir, _name| Some(Err(injected))));
                let n = lookups.load(Ordering::SeqCst);
                assert_eq!(
                    root.lookup_child(
                        &current_task,
                        &mut LookupContext::default(),
                        "transient_err".into(),
                    )
                    .unwrap_err(),
                    err
                );
                assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

                // A second lookup must still hit the backing directory (returning ENOENT now that
                // the one-shot error cleared) rather than serving a cached negative from the error.
                assert_eq!(
                    root.lookup_child(
                        &current_task,
                        &mut LookupContext::default(),
                        "transient_err".into(),
                    )
                    .unwrap_err(),
                    errno!(ENOENT)
                );
                assert_eq!(lookups.load(Ordering::SeqCst), n + 2);
                root.entry
                    .remove_child("transient_err".into(), Some(&current_task.kernel().mounts));
            }
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_fscrypt_aba_race_positive_lookup_keeps_nokey_and_uncached() {
        spawn_kernel_and_run(async |current_task| {
            let raw_key = [5u8; 64];
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&raw_key, 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            // A backing node representing a file resolved via its ciphertext no-key name while
            // locked, plus a distinct plaintext node sharing that literal name once unlocked.
            let nokey_name = "_nokey_aba_target";
            let locked_node = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let locked_ino = locked_node.ino;
            let plaintext_node = fs.create_node_and_allocate_node_id(
                CountingFileNode,
                FsNodeInfo::new(mode!(IFREG, 0o644), FsCred::root()),
            );
            let plaintext_ino = plaintext_node.ino;
            dir_entries(&enc.entry.node)
                .lock()
                .insert(FsString::from(nokey_name), plaintext_node.clone());

            // Simulate the ABA race on a positive lookup: the directory starts unlocked, the key
            // is removed while lookup is in flight (so the backend resolves the no-key entry),
            // and the same key is re-added before `get_or_create_child`'s post-lookup check runs.
            let crypt_for_hook = crypt.clone();
            let locked_for_hook = locked_node.clone();
            *counting_fs(&fs).on_lookup.lock() = Some(Box::new(move |_dir, _name| {
                crypt_for_hook.forget_wrapping_key(key_id, 0).expect("lock during lookup");
                let readded =
                    crypt_for_hook.add_wrapping_key(&raw_key, 0).expect("re-add during lookup");
                assert_eq!(readded, key_id);
                Some(Ok(locked_for_hook))
            }));

            let racy_entry = enc
                .lookup_child(&current_task, &mut LookupContext::default(), nokey_name.into())
                .expect("racy lookup should return backend node");
            assert_eq!(racy_entry.entry.node.ino, locked_ino);
            assert!(
                racy_entry.entry.has_nokey_name(),
                "node resolved across key ABA transition must keep NO_KEY flag"
            );

            // Even while `racy_entry` is still held alive, it must NOT have been inserted into
            // `enc.children`, so the next unlocked lookup hits the backend and resolves the
            // plaintext node instead of returning the stale no-key entry.
            let n = lookups.load(Ordering::SeqCst);
            let unlocked_entry = enc
                .lookup_child(&current_task, &mut LookupContext::default(), nokey_name.into())
                .expect("unlocked lookup must resolve plaintext node");
            assert_eq!(unlocked_entry.entry.node.ino, plaintext_ino);
            assert!(!unlocked_entry.entry.has_nokey_name());
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);

            // A subsequent lookup without a race hits the cached unlocked entry.
            let cached_entry = enc
                .lookup_child(&current_task, &mut LookupContext::default(), nokey_name.into())
                .expect("cached unlocked lookup must succeed");
            assert_eq!(cached_entry.entry.node.ino, plaintext_ino);
            assert!(!cached_entry.entry.has_nokey_name());
            assert_eq!(lookups.load(Ordering::SeqCst), n + 1);
            drop(racy_entry);
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_fscrypt_unrelated_key_transition_does_not_disrupt_lookup_caching() {
        spawn_kernel_and_run(async |current_task| {
            let raw_key = [6u8; 64];
            let other_raw_key = [7u8; 64];
            let crypt = Arc::new(CryptService::new(&[1; 32], &[2; 32], None));
            let key_id = crypt.add_wrapping_key(&raw_key, 0).expect("add wrapping key");
            let (fs, lookups) = create_counting_fs_with_options(
                &current_task,
                CacheMode::Cached(CacheConfig { capacity: 16 }),
                CountingTestFs {
                    cache_negative_dentries: true,
                    crypt_service: Some(crypt.clone()),
                    ..Default::default()
                },
            );
            let root = Namespace::new(fs.clone()).root();
            let enc = root
                .create_node(&current_task, "enc".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create enc");
            enc.entry.node.update_info(|info| {
                info.encryption_policy = Some(FscryptNodePolicy {
                    key_identifier: key_id,
                    flags: FscryptPolicyFlags::empty(),
                    ..Default::default()
                });
            });

            let target = enc
                .create_node(&current_task, "target".into(), mode!(IFREG, 0o644), DeviceId::NONE)
                .expect("create target");
            let target_ino = target.entry.node.ino;
            drop(target);
            enc.entry.remove_child("target".into(), Some(&current_task.kernel().mounts));

            // 1. Positive hit while an unrelated key is added and removed in flight: the entry
            // must stay unlocked (`!NO_KEY`) and cached, and `unlink` must still succeed.
            let crypt_for_hit = crypt.clone();
            *counting_fs(&fs).on_lookup.lock() = Some(Box::new(move |_dir, _name| {
                let other_id =
                    crypt_for_hit.add_wrapping_key(&other_raw_key, 1).expect("add unrelated key");
                crypt_for_hit.forget_wrapping_key(other_id, 1).expect("remove unrelated key");
                None
            }));

            let found = enc
                .lookup_child(&current_task, &mut LookupContext::default(), "target".into())
                .expect("lookup target");
            assert_eq!(found.entry.node.ino, target_ino);
            assert!(
                !found.entry.has_nokey_name(),
                "unrelated key transition must not mark entry NO_KEY"
            );
            let n = lookups.load(Ordering::SeqCst);
            let cached = enc
                .lookup_child(&current_task, &mut LookupContext::default(), "target".into())
                .expect("cached lookup target");
            assert_eq!(cached.entry.node.ino, target_ino);
            assert_eq!(lookups.load(Ordering::SeqCst), n, "hit should have been cached");
            drop(cached);
            drop(found);
            enc.unlink(
                &current_task,
                "target".into(),
                UnlinkKind::NonDirectory,
                DirectoryMode::AllowAny,
            )
            .expect("unlink must succeed after unrelated key transition");

            // 2. Negative miss while an unrelated key is added and removed in flight: the miss
            // must still seed a negative entry.
            let crypt_for_miss = crypt.clone();
            *counting_fs(&fs).on_lookup.lock() = Some(Box::new(move |_dir, _name| {
                let other_id =
                    crypt_for_miss.add_wrapping_key(&other_raw_key, 1).expect("add unrelated key");
                crypt_for_miss.forget_wrapping_key(other_id, 1).expect("remove unrelated key");
                None
            }));

            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "absent".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            let n = lookups.load(Ordering::SeqCst);
            assert_eq!(
                enc.lookup_child(&current_task, &mut LookupContext::default(), "absent".into())
                    .unwrap_err(),
                errno!(ENOENT)
            );
            assert_eq!(lookups.load(Ordering::SeqCst), n, "miss should have been cached");
        })
        .await;
    }

    #[fuchsia::test]
    async fn test_get_or_create_child_does_not_splice_unlocked_dir() {
        spawn_kernel_and_run(async |current_task| {
            let (_fs, root) = create_permanent_counting_fs(current_task);
            let orig = root
                .create_node(current_task, "dir".into(), mode!(IFDIR, 0o755), DeviceId::NONE)
                .expect("create dir");
            assert!(!orig.entry.has_nokey_name());
            {
                let canonical = orig.entry.node.canonical_dir_entry.lock();
                assert_eq!(
                    canonical.entry.upgrade().as_ref().map(Arc::as_ptr),
                    Some(Arc::as_ptr(&orig.entry))
                );
            }

            // Simulate an external same-parent rename where lookup returns the same unlocked
            // directory node under a new name without an fscrypt NO_KEY transition.
            dir_entries(&root.entry.node).lock().insert("dir.001".into(), orig.entry.node.clone());
            let renamed = root
                .lookup_child(current_task, &mut LookupContext::default(), "dir.001".into())
                .expect("lookup dir.001");

            assert!(Arc::ptr_eq(&renamed.entry.node, &orig.entry.node));
            assert!(!Arc::ptr_eq(&renamed.entry, &orig.entry));
            {
                let scope = RcuReadScope::new();
                assert_eq!(orig.entry.local_name(&scope), "dir");
                assert_eq!(renamed.entry.local_name(&scope), "dir.001");
            }
            let orig_again = root
                .lookup_child(current_task, &mut LookupContext::default(), "dir".into())
                .expect("existing entry remains cached under original name");
            assert!(Arc::ptr_eq(&orig_again.entry, &orig.entry));
        })
        .await;
    }
}
