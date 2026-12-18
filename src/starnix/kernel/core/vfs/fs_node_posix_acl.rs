// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! VFS integration for POSIX.1e Access Control Lists (`system.posix_acl_access` and
//! `system.posix_acl_default`).
//!
//! Provides the typed [`crate::vfs::FsNodeOps`] POSIX ACL contract, per-node caching and lock-free
//! negative fast paths on [`FsNode`], reusable helpers for xattr-backed filesystems, xattr syscall
//! diversion, and `chmod(2)` synchronization.

use crate::security;
use crate::task::CurrentTask;
use crate::vfs::posix_acl::UnvalidatedPosixAcl;
use crate::vfs::{
    FsNode, FsNodeFlags, FsNodeInfo, FsStr, FsString, PosixAcl, ValueOrSize, XattrOp,
};
use fuchsia_runtime::UtcInstant;
use linux_uapi::{XATTR_NAME_POSIX_ACL_ACCESS, XATTR_NAME_POSIX_ACL_DEFAULT};
use starnix_sync::{FsNodePosixAclLock, LockDepGuard, LockDepMutex, WriteProofToken};
use starnix_uapi::auth::{CAP_FOWNER, CAP_FSETID};
use starnix_uapi::errors::{EINVAL, ENODATA, ENOTSUP, Errno};
use starnix_uapi::file_mode::FileMode;
use starnix_uapi::{XATTR_SIZE_MAX, error, gid_t, uid_t};
use std::sync::Arc;
use std::sync::atomic::Ordering;

/// Identifies which POSIX.1e ACL slot an operation targets.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixAclKind {
    /// Access ACL (`system.posix_acl_access`), enforced on permission checks and synchronized with
    /// file mode bits.
    Access,
    /// Default ACL (`system.posix_acl_default`), directories only, inherited by newly created
    /// children.
    Default,
}

impl PosixAclKind {
    /// Maps an extended attribute name to its corresponding [`PosixAclKind`], or returns `None`
    /// for non-ACL attribute names.
    pub fn from_xattr_name(name: &FsStr) -> Option<Self> {
        if name == XATTR_NAME_POSIX_ACL_ACCESS.to_bytes() {
            Some(Self::Access)
        } else if name == XATTR_NAME_POSIX_ACL_DEFAULT.to_bytes() {
            Some(Self::Default)
        } else {
            None
        }
    }

    /// Returns the Linux extended attribute name for this ACL kind.
    pub fn xattr_name(self) -> &'static FsStr {
        match self {
            Self::Access => XATTR_NAME_POSIX_ACL_ACCESS.to_bytes().into(),
            Self::Default => XATTR_NAME_POSIX_ACL_DEFAULT.to_bytes().into(),
        }
    }

    /// Returns the negative fast-path [`FsNodeFlags`] bit corresponding to this ACL kind.
    pub(super) fn no_acl_flag(self) -> FsNodeFlags {
        match self {
            Self::Access => FsNodeFlags::NO_ACCESS_ACL,
            Self::Default => FsNodeFlags::NO_DEFAULT_ACL,
        }
    }
}

/// Declares how the VFS caches POSIX.1e ACLs for a node whose filesystem supports them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixAclCachePolicy {
    /// No backing storage; `FsNode`'s ACL cache is the sole source of truth (e.g., `TmpFs`).
    ///
    /// Nodes start with `NO_ACCESS_ACL | NO_DEFAULT_ACL` and the VFS never invokes
    /// [`crate::vfs::FsNodeOps::get_posix_acl`] or [`crate::vfs::FsNodeOps::set_posix_acl`].
    InMemory,
    /// Backing storage exists (e.g., `RemoteFs`/Fxfs, `ext4`, `FUSE` with `FUSE_POSIX_ACL`).
    ///
    /// The VFS caches fetched ACLs (and negative lookups via `NO_*_ACL` flags) and calls
    /// [`crate::vfs::FsNodeOps::get_posix_acl`] on cold cache misses.
    Cached,
    /// Stacked or uncached filesystem (e.g., `OverlayFs`, or `FUSE` with `FUSE_POSIX_ACL` when
    /// attribute caching is disabled).
    ///
    /// The VFS sets `DONT_CACHE_POSIX_ACL` (plus `NO_DEFAULT_ACL` on non-directories) and
    /// delegates lookups to [`crate::vfs::FsNodeOps::get_posix_acl`].
    ///
    /// Consistency precondition: VFS snapshot re-checking after an uncached ACL fetch detects
    /// concurrent mutations whenever they go through `FsNode::info.write()` and strictly advance
    /// `time_status_change` (guaranteed by `FsNode::update_attributes`, `simple_set_posix_acl`,
    /// and `xattr_set_posix_acl` for both `!fs_manages_timestamps()` and `fs_manages_timestamps()`
    /// nodes). That holds for `OverlayFs` over in-kernel layers whose `set_posix_acl` mirrors the
    /// upper node's advanced `time_status_change` under `info.write()`, whereas a future uncached
    /// external backend (such as uncached FUSE where daemon-side updates bypass `FsNode::info`) or
    /// an `fs_manages_timestamps()` upper whose backing refresh can overwrite `time_status_change`
    /// with a stale timestamp needs backing-attribute revalidation or a monotonic `ctime` floor to
    /// close ABA and stale-info windows.
    Uncached,
}

/// Ownership authorization basis for a [`PosixAclSetOp::FromXattr`] mutation, re-verified under
/// `FsNode::info.write()` to prevent TOCTOU races against concurrent `chown(2)`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixAclOwnerAuth {
    /// Caller matched `info.uid`; fails closed with `EPERM` if `info.uid` changed before commit.
    Owner(uid_t),
    /// Caller was authorized via `CAP_FOWNER`.
    CapFowner,
}

impl PosixAclOwnerAuth {
    /// Checks that `current_task` owns the node (`fsuid == node_uid`) or holds `CAP_FOWNER`,
    /// returning the authorization basis to re-verify under `FsNode::info.write()`.
    pub fn check(current_task: &CurrentTask, node_uid: uid_t) -> Result<Self, Errno> {
        if current_task.current_creds().fsuid == node_uid {
            Ok(Self::Owner(node_uid))
        } else {
            security::check_task_capable(current_task, CAP_FOWNER)?;
            Ok(Self::CapFowner)
        }
    }

    /// Returns whether this authorization permits mutating a node whose locked owner is `node_uid`.
    pub fn allows_uid(self, node_uid: uid_t) -> bool {
        match self {
            Self::Owner(uid) => uid == node_uid,
            Self::CapFowner => true,
        }
    }

    /// Combines two ownership authorizations (e.g., caller and OverlayFs mounter) so the mutation
    /// succeeds only if both authorizations permit the final locked `info.uid`.
    pub fn intersect(self, other: Self) -> Result<Self, Errno> {
        match (self, other) {
            (Self::CapFowner, x) | (x, Self::CapFowner) => Ok(x),
            (Self::Owner(a), Self::Owner(b)) if a == b => Ok(Self::Owner(a)),
            (Self::Owner(_), Self::Owner(_)) => error!(EPERM),
        }
    }
}

/// Setgid retention basis for a [`PosixAclSetOp::FromXattr`] access ACL mutation, re-verified
/// under `FsNode::info.write()` against `info.gid`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PosixAclSgidAuth {
    /// Always clear `S_ISGID`.
    Clear,
    /// Retain `S_ISGID` only while `info.gid` still matches this group.
    IfInGroup(gid_t),
    /// Retain `S_ISGID` via `CAP_FSETID`.
    CapFsetid,
}

impl PosixAclSgidAuth {
    /// Computes `current_task`'s `S_ISGID` retention basis for a node with `(gid, has_sgid)`.
    ///
    /// Performs an auditing `CAP_FSETID` check only when `has_sgid` is true and the task is not in
    /// `gid`; when `has_sgid` is false, checks `CAP_FSETID` without auditing so a concurrent
    /// `chmod +s` before `info.write()` is not stripped while avoiding spurious capability audits
    /// on non-SGID files.
    pub fn check(current_task: &CurrentTask, gid: gid_t, has_sgid: bool) -> Self {
        if current_task.current_creds().is_in_fs_group(gid) {
            return Self::IfInGroup(gid);
        }
        let has_cap = if has_sgid {
            security::check_task_capable(current_task, CAP_FSETID).is_ok()
        } else {
            security::is_task_capable_noaudit(current_task, CAP_FSETID)
        };
        if has_cap { Self::CapFsetid } else { Self::Clear }
    }

    /// Combines two `S_ISGID` retention bases (e.g., caller and OverlayFs mounter) so `S_ISGID` is
    /// retained only when both permit retaining it for the final locked `info.gid`.
    pub fn intersect(self, other: Self) -> Self {
        match (self, other) {
            (Self::Clear, _) | (_, Self::Clear) => Self::Clear,
            (Self::CapFsetid, x) | (x, Self::CapFsetid) => x,
            (Self::IfInGroup(a), Self::IfInGroup(b)) => {
                if a == b {
                    Self::IfInGroup(a)
                } else {
                    Self::Clear
                }
            }
        }
    }

    /// Returns whether `S_ISGID` may be retained for a node whose locked group is `node_gid`.
    pub fn allows_retain(self, node_gid: gid_t) -> bool {
        match self {
            Self::Clear => false,
            Self::IfInGroup(gid) => gid == node_gid,
            Self::CapFsetid => true,
        }
    }
}

/// Describes a POSIX.1e ACL mutation passed to [`crate::vfs::FsNodeOps::set_posix_acl`] or
/// [`FsNode::apply_posix_acl_op`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PosixAclSetOp {
    /// Mutation originating from `setxattr(2)` or `removexattr(2)`.
    ///
    /// For all `FromXattr` mutations, the implementation must re-verify `owner_auth` against the
    /// locked `info.uid`, persist or remove backing storage, update the VFS cache when
    /// [`PosixAclCachePolicy::Cached`], and advance `ctime`. For [`PosixAclKind::Access`] with
    /// `Some(acl)`, it must additionally synchronize `info.mode` from `acl` (clearing `S_ISGID`
    /// when `!sgid_auth.allows_retain(info.gid)`), enforce `F_SEAL_EXEC`, and remove the stored
    /// ACL when `acl.is_minimal()`. For [`PosixAclKind::Default`] (and `acl: None`), `info.mode`
    /// is unchanged and minimal default ACLs are stored as-is.
    FromXattr {
        acl: Option<Arc<PosixAcl>>,
        owner_auth: PosixAclOwnerAuth,
        sgid_auth: PosixAclSgidAuth,
    },
    /// Mutation originating from child node creation or stacked copy-up.
    ///
    /// The node's `mode` is already finalized; only persistence and cache population are required.
    OnCreate { acl: Arc<PosixAcl> },
}

/// Controls how `umask(2)` and parent default POSIX.1e ACL inheritance are applied when creating a
/// child node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ChildCreationMode {
    /// Use `mode` verbatim without applying `umask` or inheriting parent default POSIX ACLs.
    ///
    /// Intended for internal creation paths (such as overlay upper-layer staging or kernel-internal
    /// anonymous temporary files).
    Verbatim,
    /// User-facing creation (`open(O_CREAT)`, `mkdir`, `mknod`, `O_TMPFILE`): inherit the parent
    /// directory's default POSIX ACL (suppressing `umask` when present), or apply `umask` when no
    /// default ACL exists.
    UmaskOrDefaultAcl,
    /// UNIX domain socket `bind(2)`: apply `umask` first (matching Linux `unix_bind_bsd` computing
    /// `mode & ~current_umask()` before `vfs_mknod`), then inherit any parent default POSIX ACL on
    /// top of the umask-adjusted mode.
    UmaskThenDefaultAcl,
}

/// State of a single cached POSIX ACL slot on an [`FsNode`].
#[derive(Clone, Debug, Default)]
pub(super) enum CachedPosixAcl {
    #[default]
    Uncached,
    Absent,
    Present(Arc<PosixAcl>),
}

/// Per-slot cached ACL state paired with its monotonic generation counter.
///
/// Even generation values indicate quiescent state, while odd values indicate a mutation is
/// currently in flight for that slot. Cold readers snapshot the target slot's generation before
/// calling backing storage and only populate the cache if the slot is quiescent and its generation
/// has not changed.
#[derive(Debug, Default)]
struct PosixAclSlot {
    acl: CachedPosixAcl,
    generation: u64,
}

impl PosixAclSlot {
    fn is_mutation_in_flight(&self) -> bool {
        self.generation & 1 == 1
    }

    fn begin_mutation(&mut self) -> u64 {
        debug_assert_eq!(self.generation & 1, 0, "POSIX ACL mutation already in flight");
        self.generation = self.generation.wrapping_add(1);
        self.generation
    }

    fn end_mutation(&mut self) {
        debug_assert_eq!(self.generation & 1, 1, "POSIX ACL mutation not in flight");
        self.generation = self.generation.wrapping_add(1);
    }

    fn forget(&mut self) {
        self.acl = CachedPosixAcl::Uncached;
        // Always advance by 2 so generation parity is preserved (even stays even, odd stays odd)
        // while fencing both concurrent cold readers and any in-flight mutation.
        self.generation = self.generation.wrapping_add(2);
    }
}

/// Per-node POSIX.1e ACL cache stored in `FsNodeRareData`.
#[derive(Debug, Default)]
pub(super) struct PosixAclCache {
    access: PosixAclSlot,
    default: PosixAclSlot,
}

impl PosixAclCache {
    fn slot(&self, kind: PosixAclKind) -> &PosixAclSlot {
        match kind {
            PosixAclKind::Access => &self.access,
            PosixAclKind::Default => &self.default,
        }
    }

    fn slot_mut(&mut self, kind: PosixAclKind) -> &mut PosixAclSlot {
        match kind {
            PosixAclKind::Access => &mut self.access,
            PosixAclKind::Default => &mut self.default,
        }
    }

    fn forget(&mut self, include_default: bool) {
        self.access.forget();
        if include_default {
            self.default.forget();
        }
    }
}

/// RAII guard marking a [`PosixAclKind`] slot's generation counter odd while backing storage I/O
/// is in flight. Writers must hold `FsNode::info.write()` for the lifetime of this guard.
struct PosixAclMutationGuard<'a> {
    node: &'a FsNode,
    kind: PosixAclKind,
    mutation_generation: Option<u64>,
}

impl<'a> PosixAclMutationGuard<'a> {
    fn commit(mut self, acl: Option<Arc<PosixAcl>>) {
        let Some(mutation_generation) = self.mutation_generation.take() else {
            return;
        };
        let mut cache = self.node.posix_acl_cache().lock();
        let slot = cache.slot_mut(self.kind);
        if slot.generation == mutation_generation {
            match acl {
                Some(acl) => {
                    slot.acl = CachedPosixAcl::Present(acl);
                    self.node.flags.fetch_and(!self.kind.no_acl_flag(), Ordering::Release);
                }
                None => {
                    slot.acl = CachedPosixAcl::Absent;
                    self.node.flags.fetch_or(self.kind.no_acl_flag(), Ordering::Release);
                }
            }
        } else {
            // `forget_cached_posix_acls()` raced while this mutation was in flight; keep the slot
            // `Uncached` so the next reader reloads from backing storage.
            slot.acl = CachedPosixAcl::Uncached;
            self.node.flags.fetch_and(!self.kind.no_acl_flag(), Ordering::Release);
        }
        slot.end_mutation();
    }

    fn invalidate(mut self) {
        if self.mutation_generation.take().is_none() {
            return;
        }
        let mut cache = self.node.posix_acl_cache().lock();
        let slot = cache.slot_mut(self.kind);
        slot.acl = CachedPosixAcl::Uncached;
        self.node.flags.fetch_and(!self.kind.no_acl_flag(), Ordering::Release);
        slot.end_mutation();
    }
}

impl Drop for PosixAclMutationGuard<'_> {
    fn drop(&mut self) {
        let Some(mutation_generation) = self.mutation_generation.take() else {
            return;
        };
        let mut cache = self.node.posix_acl_cache().lock();
        let slot = cache.slot_mut(self.kind);
        if slot.generation == mutation_generation && matches!(slot.acl, CachedPosixAcl::Absent) {
            self.node.flags.fetch_or(self.kind.no_acl_flag(), Ordering::Release);
        }
        slot.end_mutation();
    }
}

/// Resolved storage and mode effects of applying a [`PosixAclSetOp`] to a node.
struct ResolvedPosixAclMutation {
    stored_acl: Option<Arc<PosixAcl>>,
    new_mode: Option<FileMode>,
}

/// Snapshot of node metadata needed to evaluate discretionary access alongside an access ACL.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct AccessCheckSnapshot {
    pub uid: uid_t,
    pub gid: gid_t,
    pub mode: FileMode,
    pub time_status_change: UtcInstant,
}

impl From<&FsNodeInfo> for AccessCheckSnapshot {
    fn from(info: &FsNodeInfo) -> Self {
        Self {
            uid: info.uid,
            gid: info.gid,
            mode: info.mode,
            time_status_change: info.time_status_change,
        }
    }
}

impl AccessCheckSnapshot {
    /// Returns `true` if discretionary access for `fsuid` may depend on an extended access ACL.
    ///
    /// Matches Linux `acl_permission_check()` (`IS_POSIXACL && (mode & S_IRWXG)`): owners always
    /// bypass `check_acl()`, and when `S_IRWXG` (`ACL_MASK`) is clear, Linux skips `check_acl()`
    /// and evaluates owner, empty group, and other mode bits.
    pub(super) fn needs_access_acl(&self, fsuid: uid_t) -> bool {
        fsuid != self.uid && self.mode.intersects(FileMode::IRWXG)
    }
}

impl FsNode {
    /// Returns `true` if the negative fast-path flag for `kind` is set on this node.
    ///
    /// For [`PosixAclKind::Access`] (where minimal ACLs are omitted), returning `true` guarantees
    /// that no extended access ACL is present. For [`PosixAclKind::Default`] (where minimal
    /// default ACLs are stored and clear [`FsNodeFlags::NO_DEFAULT_ACL`]), returning `true`
    /// guarantees that no default ACL is present at all.
    ///
    /// Returning `false` does not guarantee that an ACL is present (for example, on cold
    /// [`PosixAclCachePolicy::Cached`] nodes or [`PosixAclCachePolicy::Uncached`] directories).
    #[inline]
    pub fn has_no_posix_acl(&self, kind: PosixAclKind) -> bool {
        self.flags.load(Ordering::Acquire).contains(kind.no_acl_flag())
    }

    /// Returns `true` if [`FsNodeFlags::NO_ACCESS_ACL`] is set on this node, guaranteeing that no
    /// extended access ACL is present.
    #[inline]
    pub fn has_no_access_acl(&self) -> bool {
        self.has_no_posix_acl(PosixAclKind::Access)
    }

    /// Returns `true` if [`FsNodeFlags::NO_DEFAULT_ACL`] is set on this node, guaranteeing that
    /// no default ACL is present.
    #[inline]
    pub fn has_no_default_acl(&self) -> bool {
        self.has_no_posix_acl(PosixAclKind::Default)
    }

    /// Invalidates cached POSIX.1e ACLs on [`PosixAclCachePolicy::Cached`] nodes (analogous to
    /// Linux `forget_all_cached_acls`).
    ///
    /// No-op on [`PosixAclCachePolicy::InMemory`], [`PosixAclCachePolicy::Uncached`], symlinks,
    /// kernel-private nodes, or filesystems that do not support POSIX ACLs.
    pub fn forget_cached_posix_acls(&self) {
        if self.check_posix_acl_supported().is_err() {
            return;
        }
        if self.ops().posix_acl_cache_policy() != PosixAclCachePolicy::Cached {
            return;
        }
        let is_dir = self.is_dir();
        let clear_mask = if is_dir {
            FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL
        } else {
            FsNodeFlags::NO_ACCESS_ACL
        };
        // Ensure `HAS_POSIX_ACL_CACHE` is visible and bump generation counters under the cache
        // lock so even cold reads that started before `HAS_POSIX_ACL_CACHE` was set are fenced.
        let mut cache = self.ensure_posix_acl_cache_and_lock();
        self.flags.fetch_and(!clear_mask, Ordering::AcqRel);
        cache.forget(is_dir);
    }

    /// Returns the POSIX.1e ACL of `kind` for this node, consulting fast-path flags and the warm
    /// VFS cache before delegating cold misses to [`crate::vfs::FsNodeOps::get_posix_acl`].
    pub fn get_posix_acl(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        let flags = self.flags.load(Ordering::Acquire);
        if flags.contains(kind.no_acl_flag()) {
            return Ok(None);
        }
        if flags.contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
            return self.ops().get_posix_acl(self, current_task, kind);
        }

        let observed_generation = if flags.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE) {
            let cache = self.posix_acl_cache().lock();
            let slot = cache.slot(kind);
            match &slot.acl {
                CachedPosixAcl::Present(acl) => return Ok(Some(Arc::clone(acl))),
                CachedPosixAcl::Absent => return Ok(None),
                CachedPosixAcl::Uncached => slot.generation,
            }
        } else {
            0
        };

        debug_assert_ne!(
            self.ops().posix_acl_cache_policy(),
            PosixAclCachePolicy::InMemory,
            "InMemory POSIX ACL node must never miss cache"
        );
        let fetched = self.ops().get_posix_acl(self, current_task, kind)?;

        match &fetched {
            None => self.set_cached_posix_acl_absent(kind, Some(observed_generation)),
            Some(acl) => {
                let mut cache = self.ensure_posix_acl_cache_and_lock();
                let slot = cache.slot_mut(kind);
                if !slot.is_mutation_in_flight() && slot.generation == observed_generation {
                    slot.acl = CachedPosixAcl::Present(Arc::clone(acl));
                    self.flags.fetch_and(!kind.no_acl_flag(), Ordering::Release);
                }
            }
        }

        Ok(fetched)
    }

    /// Applies a pre-validated POSIX.1e ACL mutation to this node, handling both
    /// [`PosixAclCachePolicy::InMemory`] and backing-store-backed nodes without re-entering
    /// [`FsNode::set_xattr`] or duplicating LSM checks.
    pub fn apply_posix_acl_op(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
    ) -> Result<(), Errno> {
        self.check_posix_acl_supported()?;
        if kind == PosixAclKind::Default && !self.is_dir() {
            return match op {
                PosixAclSetOp::FromXattr { acl: None, .. } => Ok(()),
                PosixAclSetOp::FromXattr { acl: Some(_), .. } | PosixAclSetOp::OnCreate { .. } => {
                    error!(EACCES)
                }
            };
        }
        if self.ops().posix_acl_cache_policy() == PosixAclCachePolicy::InMemory {
            self.simple_set_posix_acl(kind, op)
        } else {
            self.ops().set_posix_acl(self, current_task, kind, op)
        }
    }

    /// Reads and parses a POSIX.1e ACL from backing xattr storage via
    /// [`crate::vfs::FsNodeOps::get_xattr`], mapping `ENODATA` to `Ok(None)`.
    pub fn xattr_get_posix_acl(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        match self.ops().get_xattr(self, current_task, kind.xattr_name(), XATTR_SIZE_MAX as usize) {
            Ok(ValueOrSize::Value(bytes)) => Ok(PosixAcl::from_xattr(&bytes)?.map(Arc::new)),
            Ok(ValueOrSize::Size(_)) => {
                debug_assert!(false, "get_xattr(XATTR_SIZE_MAX) returned Size instead of Value");
                error!(EIO)
            }
            Err(err) if err == ENODATA => Ok(None),
            Err(err) => Err(err),
        }
    }

    /// Persists a POSIX.1e ACL mutation on an xattr-backed node ([`PosixAclCachePolicy::Cached`]
    /// or [`PosixAclCachePolicy::Uncached`]), synchronizing `info.mode`, `F_SEAL_EXEC`, `ctime`,
    /// backing xattrs, and the VFS ACL cache with rollback on failure.
    ///
    /// `persist_attrs(&mut new_info, mode_changed, info_write_proof)` must persist only raw node
    /// attributes without re-entering [`FsNode::xattr_sync_posix_acl_on_chmod`] (for instance, by
    /// bypassing an [`crate::vfs::FsNodeOps::update_attributes`] implementation that calls
    /// [`FsNode::xattr_sync_posix_acl_on_chmod`]). It is never invoked on
    /// [`PosixAclSetOp::OnCreate`]. On [`PosixAclSetOp::FromXattr`], it is invoked whenever mode
    /// bits change (`mode_changed == true`) or `self.fs_manages_timestamps()` is `true`
    /// (`mode_changed == false`), allowing backing filesystems to persist raw attributes, update
    /// [`starnix_sync::LockGuarded`] state keyed by `FsNodeInfo` via `info_write_proof`, and
    /// refresh `new_info.time_status_change` atomically while `self.info.write()` is held (without
    /// re-acquiring `self.info`). `FsNodeOps::{validate_update_attributes, get_posix_acl,
    /// get_xattr, set_xattr, remove_xattr}` are also invoked while `self.info.write()` is held, so
    /// those hooks must not re-acquire `self.info`. When `persist_posix_acl_xattr(..., None)`
    /// fails with `mode_changed == true`, `persist_attrs` is invoked a second time with the
    /// pre-mutation `FsNodeInfo` to roll back the mode change; it is not re-invoked for rollback
    /// when `mode_changed == false`. Any [`starnix_sync::LockGuarded`] updates performed via
    /// `info_write_proof` take effect immediately and are not automatically rolled back.
    /// `info.time_status_change` is guaranteed to advance strictly past its pre-mutation value
    /// before committing.
    pub fn xattr_set_posix_acl<F>(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        op: PosixAclSetOp,
        mut persist_attrs: F,
    ) -> Result<(), Errno>
    where
        F: FnMut(&mut FsNodeInfo, bool, WriteProofToken<'_, FsNodeInfo>) -> Result<(), Errno>,
    {
        let is_on_create = matches!(op, PosixAclSetOp::OnCreate { .. });
        let mut info = self.info.write();
        let resolved = self.resolve_posix_acl_mutation(kind, op, &info)?;

        if is_on_create {
            if resolved.stored_acl.is_none() {
                if !self.flags.load(Ordering::Acquire).contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
                    self.set_cached_posix_acl_absent(kind, None);
                }
                return Ok(());
            }
            let mutation = self.begin_posix_acl_mutation(kind, WriteProofToken::from(&info));
            self.persist_posix_acl_xattr(current_task, kind, resolved.stored_acl.as_deref())?;
            mutation.commit(resolved.stored_acl);
            return Ok(());
        }

        let mode_changed = resolved.new_mode.is_some();
        if !mode_changed && !self.fs_manages_timestamps() {
            let mutation = self.begin_posix_acl_mutation(kind, WriteProofToken::from(&info));
            self.persist_posix_acl_xattr(current_task, kind, resolved.stored_acl.as_deref())?;
            info.time_status_change = Self::advance_ctime(info.time_status_change);
            mutation.commit(resolved.stored_acl);
            return Ok(());
        }

        let prev_ctime = info.time_status_change;
        let mut new_info = info.clone();
        if let Some(new_mode) = resolved.new_mode {
            new_info.mode = new_mode;
        }
        if !self.fs_manages_timestamps() {
            new_info.time_status_change = Self::advance_ctime(prev_ctime);
        }

        let mutation = match resolved.stored_acl.as_deref() {
            Some(acl) => {
                // Capture any existing ACL before overwriting the backing xattr so we can roll
                // the xattr back if `persist_attrs` fails. If the existing backing xattr is
                // malformed (`EINVAL`) or has an unsupported version (`ENOTSUP`), allow the valid
                // `setxattr` to overwrite it and fall back to cache invalidation if
                // `persist_attrs` subsequently fails.
                let previous_acl = match self.get_posix_acl(current_task, kind) {
                    Ok(prev) => Some(prev),
                    Err(err) if err == EINVAL || err == ENOTSUP => None,
                    Err(err) => return Err(err),
                };
                let mutation = self.begin_posix_acl_mutation(kind, WriteProofToken::from(&info));
                // Persist the ACL xattr before updating on-disk attributes so widening the group
                // bits to match `ACL_MASK` never leaves the node fail-open on crash or `ENOSPC`.
                self.persist_posix_acl_xattr(current_task, kind, Some(acl))?;
                if let Err(err) =
                    persist_attrs(&mut new_info, mode_changed, WriteProofToken::from(&info))
                {
                    if previous_acl.is_none_or(|prev| {
                        self.persist_posix_acl_xattr(current_task, kind, prev.as_deref()).is_err()
                    }) {
                        mutation.invalidate();
                    }
                    return Err(err);
                }
                mutation
            }
            None => {
                let mutation = self.begin_posix_acl_mutation(kind, WriteProofToken::from(&info));
                // Persist attributes before removing the xattr so mode minimization fails closed
                // on crash/error and `fs_manages_timestamps()` attribute failures abort before
                // removing the backing xattr.
                persist_attrs(&mut new_info, mode_changed, WriteProofToken::from(&info))?;
                if let Err(err) = self.persist_posix_acl_xattr(current_task, kind, None) {
                    if mode_changed {
                        let mut rollback_info = info.clone();
                        if persist_attrs(&mut rollback_info, true, WriteProofToken::from(&info))
                            .is_err()
                        {
                            self.commit_xattr_acl_info(&mut info, new_info, prev_ctime, true);
                            mutation.invalidate();
                        }
                    }
                    return Err(err);
                }
                mutation
            }
        };

        self.commit_xattr_acl_info(&mut info, new_info, prev_ctime, mode_changed);
        mutation.commit(resolved.stored_acl);
        Ok(())
    }

    fn commit_xattr_acl_info(
        &self,
        info: &mut FsNodeInfo,
        mut new_info: FsNodeInfo,
        prev_ctime: UtcInstant,
        mode_changed: bool,
    ) {
        new_info.time_status_change =
            Self::clamp_ctime_past(new_info.time_status_change, prev_ctime);
        *info = new_info;
        if mode_changed {
            self.update_has_no_privileges(info);
            debug_assert_eq!(self.file_type(), info.mode.fmt());
        }
    }

    /// Synchronizes an xattr-backed node's access ACL xattr (and VFS cache when cached) during
    /// `chmod(2)` / attribute updates while `self.info.write()` is held.
    ///
    /// When the node has an access ACL whose permission bits change for `new_mode`, marks the
    /// `Access` slot generation odd (if cached), persists the updated xattr, runs `persist_attrs`,
    /// and commits the cache on success or rolls back the xattr (invalidating the cache if
    /// rollback fails) on error. `FsNodeOps::{get_posix_acl, get_xattr, set_xattr, remove_xattr}`
    /// are invoked while `self.info.write()` is held, so those hooks must not re-acquire
    /// `self.info`.
    pub fn xattr_sync_posix_acl_on_chmod<F>(
        &self,
        current_task: &CurrentTask,
        new_mode: FileMode,
        info_write_proof: WriteProofToken<'_, FsNodeInfo>,
        persist_attrs: F,
    ) -> Result<(), Errno>
    where
        F: FnOnce() -> Result<(), Errno>,
    {
        if self.has_no_access_acl() {
            return persist_attrs();
        }
        let Some(existing) = self.get_posix_acl(current_task, PosixAclKind::Access)? else {
            return persist_attrs();
        };
        let mut updated = (*existing).clone();
        updated.chmod(new_mode);
        if updated == *existing {
            return persist_attrs();
        }
        let updated = Arc::new(updated);
        let mutation = self.begin_posix_acl_mutation(PosixAclKind::Access, info_write_proof);
        self.persist_posix_acl_xattr(current_task, PosixAclKind::Access, Some(&updated))?;
        match persist_attrs() {
            Ok(()) => {
                mutation.commit(Some(updated));
                Ok(())
            }
            Err(err) => {
                if self
                    .persist_posix_acl_xattr(current_task, PosixAclKind::Access, Some(&existing))
                    .is_err()
                {
                    mutation.invalidate();
                }
                Err(err)
            }
        }
    }

    /// Returns the POSIX.1e ACL of `kind` for user-facing `getxattr(2)` requests.
    ///
    /// Delegates to [`crate::vfs::FsNodeOps::get_posix_acl_for_xattr`] on
    /// [`PosixAclCachePolicy::Uncached`] nodes (allowing stacked filesystems such as OverlayFs to
    /// enforce backing-node `getattr` checks without affecting internal access checks), and
    /// delegates to [`Self::get_posix_acl`] on cached/in-memory nodes.
    pub fn get_posix_acl_for_xattr(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<Option<Arc<PosixAcl>>, Errno> {
        let flags = self.flags.load(Ordering::Acquire);
        if flags.contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
            return self.ops().get_posix_acl_for_xattr(self, current_task, kind);
        }
        self.get_posix_acl(current_task, kind)
    }

    /// Peeks the warm POSIX ACL cache without invoking `FsNodeOps`. Safe to call while holding
    /// `self.info.read()`.
    pub(super) fn peek_cached_posix_acl(&self, kind: PosixAclKind) -> CachedPosixAcl {
        let flags = self.flags.load(Ordering::Acquire);
        if flags.contains(kind.no_acl_flag()) {
            return CachedPosixAcl::Absent;
        }
        if flags.contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
            return CachedPosixAcl::Uncached;
        }
        if !flags.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE) {
            return CachedPosixAcl::Uncached;
        }
        let cache = self.posix_acl_cache().lock();
        cache.slot(kind).acl.clone()
    }

    /// Resolves a [`CachedPosixAcl`] peek result captured alongside `snapshot`, guaranteeing that
    /// the returned `(AccessCheckSnapshot, Option<Arc<PosixAcl>>)` come from a consistent state
    /// even when a cold/uncached lookup races with `chmod(2)`, `chown(2)`, or `setxattr(2)`.
    pub(super) fn resolve_access_posix_acl(
        &self,
        current_task: &CurrentTask,
        mut snapshot: AccessCheckSnapshot,
        cached: CachedPosixAcl,
        needs_acl: impl Fn(&AccessCheckSnapshot) -> bool,
    ) -> Result<(AccessCheckSnapshot, Option<Arc<PosixAcl>>), Errno> {
        match cached {
            CachedPosixAcl::Absent => Ok((snapshot, None)),
            CachedPosixAcl::Present(acl) => Ok((snapshot, Some(acl))),
            CachedPosixAcl::Uncached => {
                if self.flags.load(Ordering::Acquire).contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
                    // See `PosixAclCachePolicy::Uncached` for the `time_status_change`
                    // monotonicity precondition required for snapshot validation.
                    loop {
                        let fetched = self.get_posix_acl(current_task, PosixAclKind::Access)?;
                        let new_snapshot = AccessCheckSnapshot::from(&*self.info());
                        if new_snapshot == snapshot {
                            return Ok((snapshot, fetched));
                        }
                        snapshot = new_snapshot;
                        if !needs_acl(&snapshot) {
                            return Ok((snapshot, None));
                        }
                    }
                } else {
                    loop {
                        // Warm the cache, dropping the returned `Arc` before acquiring
                        // `self.info()` so the refreshed snapshot and peek come from the same
                        // `self.info` read lock.
                        let _ = self.get_posix_acl(current_task, PosixAclKind::Access)?;
                        let info = self.info();
                        snapshot = AccessCheckSnapshot::from(&*info);
                        if !needs_acl(&snapshot) {
                            return Ok((snapshot, None));
                        }
                        match self.peek_cached_posix_acl(PosixAclKind::Access) {
                            CachedPosixAcl::Absent => return Ok((snapshot, None)),
                            CachedPosixAcl::Present(acl) => return Ok((snapshot, Some(acl))),
                            CachedPosixAcl::Uncached => {}
                        }
                    }
                }
            }
        }
    }

    /// Handles `getxattr(2)` for `system.posix_acl_{access,default}`.
    pub(super) fn get_posix_acl_xattr(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        max_size: usize,
    ) -> Result<ValueOrSize<Box<[u8]>>, Errno> {
        security::check_fs_node_getxattr_access(current_task, self, kind.xattr_name())?;
        self.check_posix_acl_supported()?;
        let Some(acl) = self.get_posix_acl_for_xattr(current_task, kind)? else {
            return error!(ENODATA);
        };
        let size = acl.xattr_size();
        if max_size == 0 {
            return Ok(ValueOrSize::Size(size));
        }
        if max_size < size {
            return error!(ERANGE);
        }
        Ok(ValueOrSize::Value(acl.to_xattr().into_boxed_slice()))
    }

    /// Handles `setxattr(2)` for `system.posix_acl_{access,default}`.
    ///
    /// Callers must already hold a mount write guard (`mount.try_add_writer()?`).
    pub(super) fn set_posix_acl_xattr(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        value: &[u8],
        op: XattrOp,
    ) -> Result<(), Errno> {
        security::check_fs_node_setxattr_access(current_task, self, kind.xattr_name(), value, op)?;
        // Decode wire framing/version/tags before filesystem support, non-directory default, and
        // ownership checks so malformed wire payloads fail with `EINVAL` (or `ENOTSUP` for
        // unsupported versions) before `ENOTSUP`/`EACCES`/`EPERM`, while deferring semantic ACL
        // validation until after ownership checks (matching Linux `posix_acl_from_xattr` +
        // `set_posix_acl`). `XATTR_CREATE` and `XATTR_REPLACE` are ignored per Linux POSIX ACL
        // semantics.
        let raw_acl = PosixAcl::decode_xattr(value)?;
        self.check_posix_acl_supported()?;
        if kind == PosixAclKind::Default && !self.is_dir() {
            return if raw_acl.is_some() { error!(EACCES) } else { Ok(()) };
        }
        let (node_uid, node_gid, has_sgid) = {
            let info = self.info();
            (info.uid, info.gid, info.mode.intersects(FileMode::ISGID))
        };
        let owner_auth = PosixAclOwnerAuth::check(current_task, node_uid)?;
        let acl = raw_acl.map(UnvalidatedPosixAcl::validate).transpose()?.map(Arc::new);
        let sgid_auth = if kind == PosixAclKind::Access && acl.is_some() {
            PosixAclSgidAuth::check(current_task, node_gid, has_sgid)
        } else {
            PosixAclSgidAuth::Clear
        };
        self.apply_posix_acl_op(
            current_task,
            kind,
            PosixAclSetOp::FromXattr { acl, owner_auth, sgid_auth },
        )
    }

    /// Handles `removexattr(2)` for `system.posix_acl_{access,default}`.
    ///
    /// Callers must already hold a mount write guard (`mount.try_add_writer()?`).
    pub(super) fn remove_posix_acl_xattr(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
    ) -> Result<(), Errno> {
        security::check_fs_node_removexattr_access(current_task, self, kind.xattr_name())?;
        self.check_posix_acl_supported()?;
        if kind == PosixAclKind::Default && !self.is_dir() {
            return Ok(());
        }
        let node_uid = self.info().uid;
        let owner_auth = PosixAclOwnerAuth::check(current_task, node_uid)?;
        self.apply_posix_acl_op(
            current_task,
            kind,
            PosixAclSetOp::FromXattr { acl: None, owner_auth, sgid_auth: PosixAclSgidAuth::Clear },
        )
    }

    fn for_each_in_memory_posix_acl_name(&self, mut f: impl FnMut(&'static FsStr)) {
        let flags = self.flags.load(Ordering::Acquire);
        if flags.contains(FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::NO_DEFAULT_ACL)
            || !flags.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE)
        {
            return;
        }
        let cache = self.posix_acl_cache().lock();
        for kind in [PosixAclKind::Access, PosixAclKind::Default] {
            if matches!(cache.slot(kind).acl, CachedPosixAcl::Present(_)) {
                f(kind.xattr_name());
            }
        }
    }

    /// Appends present `system.posix_acl_{access,default}` names from the in-memory VFS ACL cache
    /// for [`PosixAclCachePolicy::InMemory`] nodes.
    ///
    /// Callers must strip any backing `system.posix_acl_*` names from `names` first so the
    /// in-memory cache remains the sole source of truth without duplicate entries.
    pub(super) fn list_in_memory_posix_acl_xattrs(&self, names: &mut Vec<FsString>) {
        self.for_each_in_memory_posix_acl_name(|name| {
            names.push(name.to_owned());
        });
    }

    /// Returns the additional NUL-terminated byte length of present in-memory POSIX ACL names for
    /// [`PosixAclCachePolicy::InMemory`] nodes when `ops().list_xattrs` returned a size.
    pub(super) fn in_memory_posix_acl_xattrs_size(&self) -> usize {
        let mut size = 0;
        self.for_each_in_memory_posix_acl_name(|name| {
            size += name.len() + 1;
        });
        size
    }

    /// Synchronizes a [`PosixAclCachePolicy::InMemory`] node's cached access ACL in place after
    /// permission bits change in `info.mode` while `self.info.write()` is held.
    pub(super) fn sync_in_memory_posix_acl_on_chmod(&self, new_mode: FileMode) {
        let flags = self.flags.load(Ordering::Acquire);
        if flags.intersects(FsNodeFlags::NO_ACCESS_ACL | FsNodeFlags::DONT_CACHE_POSIX_ACL)
            || !flags.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE)
        {
            return;
        }
        if self.ops().posix_acl_cache_policy() != PosixAclCachePolicy::InMemory {
            return;
        }
        let mut cache = self.posix_acl_cache().lock();
        let slot = cache.slot_mut(PosixAclKind::Access);
        if let CachedPosixAcl::Present(existing) = &mut slot.acl {
            Arc::make_mut(existing).chmod(new_mode);
        }
    }

    pub(super) fn check_posix_acl_supported(&self) -> Result<(), Errno> {
        if !self.fs().supports_posix_acl() || self.is_private() || self.is_lnk() {
            return error!(ENOTSUP);
        }
        Ok(())
    }

    fn resolve_posix_acl_mutation(
        &self,
        kind: PosixAclKind,
        op: PosixAclSetOp,
        info: &FsNodeInfo,
    ) -> Result<ResolvedPosixAclMutation, Errno> {
        match op {
            PosixAclSetOp::OnCreate { acl } => {
                let stored_acl =
                    if kind == PosixAclKind::Access && acl.is_minimal() { None } else { Some(acl) };
                Ok(ResolvedPosixAclMutation { stored_acl, new_mode: None })
            }
            PosixAclSetOp::FromXattr { acl, owner_auth, sgid_auth } => {
                if !owner_auth.allows_uid(info.uid) {
                    return error!(EPERM);
                }
                match (kind, acl) {
                    (PosixAclKind::Access, Some(acl)) => {
                        let mut new_mode = acl.apply_to_mode(info.mode);
                        if !sgid_auth.allows_retain(info.gid) {
                            new_mode &= !FileMode::ISGID;
                        }
                        if new_mode != info.mode {
                            self.ops().validate_update_attributes()?;
                        }
                        self.check_no_exec_seal(info.mode, new_mode)?;
                        let stored_acl = (!acl.is_minimal()).then_some(acl);
                        Ok(ResolvedPosixAclMutation {
                            stored_acl,
                            new_mode: (new_mode != info.mode).then_some(new_mode),
                        })
                    }
                    (_, stored_acl) => Ok(ResolvedPosixAclMutation { stored_acl, new_mode: None }),
                }
            }
        }
    }

    /// Computes a child node's final permission bits and inherited `(access_acl, default_acl)`
    /// according to `creation_mode`.
    ///
    /// - [`ChildCreationMode::Verbatim`]: leaves `mode` untouched and skips parent default ACL
    ///   inheritance.
    /// - [`ChildCreationMode::UmaskOrDefaultAcl`]: inherits this parent directory's default ACL
    ///   (suppressing `umask`) when present, or applies `umask` otherwise.
    /// - [`ChildCreationMode::UmaskThenDefaultAcl`]: applies `umask` first and then inherits this
    ///   parent directory's default ACL on top of the umask-adjusted mode.
    pub(super) fn prepare_child_posix_acl(
        &self,
        current_task: &CurrentTask,
        mode: &mut FileMode,
        creation_mode: ChildCreationMode,
    ) -> Result<(Option<Arc<PosixAcl>>, Option<Arc<PosixAcl>>), Errno> {
        if creation_mode == ChildCreationMode::Verbatim {
            return Ok((None, None));
        }
        if let Some(default_acl) = self.get_posix_acl(current_task, PosixAclKind::Default)? {
            if creation_mode == ChildCreationMode::UmaskThenDefaultAcl {
                *mode = current_task.fs().apply_umask(*mode);
            }
            let inherited = default_acl.inherit_for_child(*mode);
            *mode = inherited.mode;
            Ok((inherited.access.map(Arc::new), inherited.default.map(Arc::new)))
        } else {
            *mode = current_task.fs().apply_umask(*mode);
            Ok((None, None))
        }
    }

    /// Initializes POSIX.1e ACLs and negative fast-path flags on a newly created child node.
    pub(super) fn init_posix_acls_on_create(
        &self,
        current_task: &CurrentTask,
        access_acl: Option<Arc<PosixAcl>>,
        default_acl: Option<Arc<PosixAcl>>,
    ) -> Result<(), Errno> {
        if !self.fs().supports_posix_acl() || self.is_private() || self.is_lnk() {
            debug_assert!(access_acl.is_none() && default_acl.is_none());
            return Ok(());
        }

        // Minimal access ACLs are represented solely by Unix mode bits and are never stored.
        let access_acl = access_acl.filter(|acl| !acl.is_minimal());
        let default_acl = default_acl.filter(|_| self.is_dir());

        let policy = self.ops().posix_acl_cache_policy();
        if policy == PosixAclCachePolicy::InMemory {
            if access_acl.is_none() && default_acl.is_none() {
                return Ok(());
            }
            let mut cache = self.ensure_posix_acl_cache_and_lock();
            let mut set_flags = FsNodeFlags::empty();
            let mut clear_flags = FsNodeFlags::empty();
            for (kind, acl) in
                [(PosixAclKind::Access, access_acl), (PosixAclKind::Default, default_acl)]
            {
                match acl {
                    Some(acl) => {
                        cache.slot_mut(kind).acl = CachedPosixAcl::Present(acl);
                        clear_flags |= kind.no_acl_flag();
                    }
                    None => {
                        cache.slot_mut(kind).acl = CachedPosixAcl::Absent;
                        set_flags |= kind.no_acl_flag();
                    }
                }
            }
            self.flags.update(
                set_flags,
                set_flags | clear_flags,
                Ordering::Release,
                Ordering::Acquire,
            );
            return Ok(());
        }

        let has_access = access_acl.is_some();
        let has_default = default_acl.is_some();
        if let Some(acl) = access_acl {
            self.ops().set_posix_acl(
                self,
                current_task,
                PosixAclKind::Access,
                PosixAclSetOp::OnCreate { acl },
            )?;
        }
        if let Some(acl) = default_acl {
            self.ops().set_posix_acl(
                self,
                current_task,
                PosixAclKind::Default,
                PosixAclSetOp::OnCreate { acl },
            )?;
        }
        if policy == PosixAclCachePolicy::Cached {
            if !has_access {
                self.set_cached_posix_acl_absent(PosixAclKind::Access, None);
            }
            if !has_default {
                self.set_cached_posix_acl_absent(PosixAclKind::Default, None);
            }
        }
        Ok(())
    }

    fn posix_acl_cache(&self) -> &LockDepMutex<PosixAclCache, FsNodePosixAclLock> {
        &self.rare_data.get().expect("HAS_POSIX_ACL_CACHE implies rare_data initialized").posix_acl
    }

    fn ensure_posix_acl_cache_and_lock(&self) -> LockDepGuard<'_, PosixAclCache> {
        let rare_data = self.ensure_rare_data();
        // Publish `HAS_POSIX_ACL_CACHE` before acquiring the mutex so concurrent invalidations and
        // cold negative-read CAS loops synchronize via the cache lock.
        self.flags.fetch_or(FsNodeFlags::HAS_POSIX_ACL_CACHE, Ordering::AcqRel);
        rare_data.posix_acl.lock()
    }

    fn begin_posix_acl_mutation<'a>(
        &'a self,
        kind: PosixAclKind,
        _info_write_proof: WriteProofToken<'_, FsNodeInfo>,
    ) -> PosixAclMutationGuard<'a> {
        if self.flags.load(Ordering::Acquire).contains(FsNodeFlags::DONT_CACHE_POSIX_ACL) {
            return PosixAclMutationGuard { node: self, kind, mutation_generation: None };
        }
        let mut cache = self.ensure_posix_acl_cache_and_lock();
        let prev_flags = self.flags.fetch_and(!kind.no_acl_flag(), Ordering::AcqRel);
        let slot = cache.slot_mut(kind);
        if prev_flags.contains(kind.no_acl_flag()) && matches!(slot.acl, CachedPosixAcl::Uncached) {
            slot.acl = CachedPosixAcl::Absent;
        }
        let mutation_generation = slot.begin_mutation();
        PosixAclMutationGuard { node: self, kind, mutation_generation: Some(mutation_generation) }
    }

    fn simple_set_posix_acl(&self, kind: PosixAclKind, op: PosixAclSetOp) -> Result<(), Errno> {
        let is_from_xattr = matches!(op, PosixAclSetOp::FromXattr { .. });
        let mut info = self.info.write();
        let resolved = self.resolve_posix_acl_mutation(kind, op, &info)?;
        if let Some(new_mode) = resolved.new_mode {
            info.mode = new_mode;
            self.update_has_no_privileges(&info);
            debug_assert_eq!(self.file_type(), info.mode.fmt());
        }
        self.store_in_memory_posix_acl(kind, resolved.stored_acl);
        if is_from_xattr {
            info.time_status_change = self.next_ctime_for_mutation(info.time_status_change);
        }
        Ok(())
    }

    fn store_in_memory_posix_acl(&self, kind: PosixAclKind, acl: Option<Arc<PosixAcl>>) {
        match acl {
            Some(acl) => {
                let mut cache = self.ensure_posix_acl_cache_and_lock();
                cache.slot_mut(kind).acl = CachedPosixAcl::Present(acl);
                self.flags.fetch_and(!kind.no_acl_flag(), Ordering::Release);
            }
            None => self.set_cached_posix_acl_absent(kind, None),
        }
    }

    /// Records an absent POSIX ACL in `self.flags` (and in `PosixAclCache` once
    /// `HAS_POSIX_ACL_CACHE` is set) without allocating `FsNodeRareData` while
    /// `HAS_POSIX_ACL_CACHE` remains clear.
    ///
    /// - `Some(observed)`: conditional store for a cold [`Self::get_posix_acl`] miss, applied only
    ///   when no mutation is in flight and the slot's generation still equals `observed`.
    /// - `None`: unconditional store. Because the pre-initialization CAS path does not allocate
    ///   `FsNodeRareData` or advance `slot.generation`, `None` is only safe for
    ///   [`PosixAclCachePolicy::InMemory`] nodes, unpublished `OnCreate` nodes, or callers that
    ///   guarantee no concurrent mutation or pre-init cold `get_posix_acl` can race.
    fn set_cached_posix_acl_absent(&self, kind: PosixAclKind, observed_generation: Option<u64>) {
        let mut cur = self.flags.load(Ordering::Acquire);
        loop {
            if cur.contains(FsNodeFlags::HAS_POSIX_ACL_CACHE) {
                let mut cache = self.posix_acl_cache().lock();
                let slot = cache.slot_mut(kind);
                match observed_generation {
                    Some(observed) => {
                        if !slot.is_mutation_in_flight() && slot.generation == observed {
                            slot.acl = CachedPosixAcl::Absent;
                            self.flags.fetch_or(kind.no_acl_flag(), Ordering::Release);
                        }
                    }
                    None => {
                        debug_assert!(
                            !slot.is_mutation_in_flight(),
                            "unconditional Absent store raced with in-flight POSIX ACL mutation"
                        );
                        slot.acl = CachedPosixAcl::Absent;
                        slot.generation = slot.generation.wrapping_add(2);
                        self.flags.fetch_or(kind.no_acl_flag(), Ordering::Release);
                    }
                }
                break;
            }
            if cur.contains(kind.no_acl_flag()) {
                break;
            }
            match self.flags.compare_exchange(
                cur,
                cur | kind.no_acl_flag(),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(actual) => cur = actual,
            }
        }
    }

    fn persist_posix_acl_xattr(
        &self,
        current_task: &CurrentTask,
        kind: PosixAclKind,
        acl: Option<&PosixAcl>,
    ) -> Result<(), Errno> {
        let name = kind.xattr_name();
        match acl {
            Some(acl) => {
                self.ops().set_xattr(self, current_task, name, &acl.to_xattr(), XattrOp::Set)
            }
            None => match self.ops().remove_xattr(self, current_task, name) {
                Ok(()) => Ok(()),
                Err(err) if err == ENODATA => Ok(()),
                Err(err) => Err(err),
            },
        }
    }
}

#[cfg(test)]
#[path = "fs_node_posix_acl_tests.rs"]
mod tests;
