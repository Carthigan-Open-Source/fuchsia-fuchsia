// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::exceptions_config::ExceptionsConfig;
use crate::kernel::{
    AccessVectorCache, CacheStats, KernelAccessDecision, KernelXpermsAccessDecision, PolicyIndex,
    Query,
};
use crate::permission_check::PermissionCheck;
use crate::policy::{
    AccessDecision, AccessVector, ClassId, FsUseLabelAndType, HandleUnknown, HasName as _,
    HasPolicyId as _, PermissionId, Policy, PolicyData, SELINUX_AVD_FLAGS_PERMISSIVE,
    SecurityContext, XpermsBitmap, XpermsKind,
};
use crate::sid_table::{PortableSidTable, SidTable};
use crate::{
    FileClass, FileSystemLabel, FileSystemLabelingScheme, FileSystemMountOptions,
    FileSystemMountSids, HashStats, InitialSid, KernelClass, KernelPermission, NullessByteStr,
    ObjectClass, PerThreadCache, PolicyCap, SeLinuxStatus, SeLinuxStatusPublisher, SecurityId,
};
use anyhow::Context as _;
use crossbeam_utils::CachePadded;
use fuchsia_rcu::{RcuDroppable, RcuOptionArc, RcuReadScope};
use starnix_logging::log_info;
use starnix_sync::{
    LockDepGuard, LockDepMutex, LockGuarded, SeLinuxSecurityServerStateLock, SeLinuxStatusLock,
};
use std::borrow::Cow;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

const ROOT_PATH: &'static str = "/";

#[derive(RcuDroppable)]
struct ActivePolicy {
    /// Parsed policy structure.
    parsed: PolicyIndex,

    /// Allocates and maintains the mapping between `SecurityId`s (SIDs) and Security Contexts.
    sid_table: SidTable,

    /// Describes access checks that should be granted, with associated bug Ids.
    exceptions: ExceptionsConfig,

    /// Size in bytes of the loaded binary policy.
    binary_policy_size: usize,
}

impl ActivePolicy {
    fn compute_access_decision_raw(
        &self,
        scope: &RcuReadScope,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: ObjectClass,
    ) -> AccessDecision {
        let (source_context, target_context) =
            self.sid_table.sids_to_security_contexts(scope, source_sid, target_sid);
        self.compute_access_decision_for_contexts(source_context, target_context, target_class)
    }

    fn compute_access_decision_for_contexts(
        &self,
        source_context: &SecurityContext,
        target_context: &SecurityContext,
        target_class: ObjectClass,
    ) -> AccessDecision {
        let mut decision =
            self.parsed.compute_access_decision(source_context, target_context, target_class);

        decision.todo_bug =
            self.exceptions.lookup(source_context.type_(), target_context.type_(), target_class);

        decision
    }
}

#[derive(Default)]
struct SecurityServerState {
    /// Pending values for any conditional booleans modified since the last commit or policy load.
    pending_booleans: HashMap<String, bool>,

    /// Write-only interface to the data stored in the selinuxfs status file.
    status_publisher: Option<Box<dyn SeLinuxStatusPublisher>>,
}

/// Opaque identifier for the policy version, which can be used to detect if the policy has changed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct PolicySeqNo(u32);

impl PolicySeqNo {
    pub const INITIAL: Self = Self(0);

    #[cfg(test)]
    pub const OTHER: Self = Self(1);
}

/// Read-mostly policy and enforcement state queried on permission-check fast paths, padded to its
/// own cache line to prevent false sharing with lock acquisitions or sibling fields.
struct ReadMostlyState {
    /// Currently active policy and its per-policy SID table, read lock-free via RCU.
    active_policy: RcuOptionArc<ActivePolicy>,

    /// True if the security server is enforcing, rather than permissive.
    is_enforcing: LockGuarded<AtomicBool, SecurityServerState>,

    /// Count of changes to the active policy. Changes include both loads
    /// of complete new policies, and modifications to a previously loaded
    /// policy, e.g. by committing new values to conditional booleans in it.
    policy_change_count: LockGuarded<AtomicU32, SecurityServerState>,
}

impl Default for ReadMostlyState {
    fn default() -> Self {
        Self {
            active_policy: RcuOptionArc::default(),
            is_enforcing: LockGuarded::new(AtomicBool::new(false)),
            policy_change_count: LockGuarded::new(AtomicU32::new(0)),
        }
    }
}

pub struct SecurityServer {
    /// Read-mostly policy and enforcement state queried on every permission check.
    read_mostly: CachePadded<ReadMostlyState>,

    /// Shared access vector cache.
    access_vector_cache: AccessVectorCache,

    /// Serializes policy loads, boolean changes, enforcing mode changes, AVC resets, and status
    /// publication.
    state: LockDepMutex<SecurityServerState, SeLinuxStatusLock>,

    /// Canonical strings for all dynamic SIDs allocated across policy loads.
    ///
    /// Locked when minting new SIDs into `active_policy.sid_table` or replacing `active_policy`.
    portable_sids: LockDepMutex<PortableSidTable, SeLinuxSecurityServerStateLock>,

    /// Optional set of exceptions to apply to access checks, via `ExceptionsConfig`.
    exceptions: Vec<String>,

    /// Indicates whether `allow_unimplemented` mode is enabled.
    allow_unimplemented: bool,
}

impl SecurityServer {
    /// Returns an instance with default configuration and no exceptions.
    pub fn new_default() -> Self {
        Self::new(String::new(), Vec::new())
    }

    /// Returns an instance with the specified options and exceptions configured.
    pub fn new(options: String, exceptions: Vec<String>) -> Self {
        let mut allow_unimplemented = false;
        for option in options.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            match option {
                "allow_unimplemented" => allow_unimplemented = true,
                _ => {}
            }
        }

        Self {
            read_mostly: CachePadded::new(ReadMostlyState::default()),
            access_vector_cache: AccessVectorCache::default(),
            state: LockDepMutex::new(SecurityServerState::default()),
            portable_sids: LockDepMutex::new(PortableSidTable::default()),
            exceptions,
            allow_unimplemented,
        }
    }

    /// Returns a [`PermissionCheck`] borrowing this [`SecurityServer`] and `local_cache`.
    pub fn as_permission_check<'a>(
        self: &'a Self,
        local_cache: &'a PerThreadCache,
    ) -> PermissionCheck<'a> {
        PermissionCheck::new(self, &self.access_vector_cache, local_cache)
    }

    /// Returns the security ID mapped to `security_context`, creating it if it does not exist.
    ///
    /// All objects with the same security context will have the same SID associated.
    pub fn security_context_to_sid(
        &self,
        security_context: NullessByteStr<'_>,
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_sid(|_scope, active_policy| {
            active_policy
                .parsed
                .parse_security_context(security_context)
                .map(Cow::Owned)
                .map_err(anyhow::Error::from)
        })
    }

    /// Returns the Security Context string for the requested `sid`.
    ///
    /// This is used where Contexts need to be stringified to expose to userspace, as
    /// is the case for e.g. the `/proc/*/attr/` filesystem and `security.selinux` extended
    /// attribute values, and for audit logging. If `sid` was invalidated by a policy
    /// reload then the "unlabeled" context is returned instead.
    pub fn sid_to_security_context(&self, sid: SecurityId) -> Option<Vec<u8>> {
        let scope = RcuReadScope::new();
        let active_policy = self.read_mostly.active_policy.as_ref(&scope)?;
        let context = active_policy.sid_table.sid_to_security_context(&scope, sid);
        Some(active_policy.parsed.serialize_security_context(context))
    }

    /// Returns the Security Context for the requested `sid` with a terminating NUL.
    pub fn sid_to_security_context_with_nul(&self, sid: SecurityId) -> Option<Vec<u8>> {
        self.sid_to_security_context(sid).map(|mut context| {
            context.push(0u8);
            context
        })
    }

    /// Applies the supplied policy to the security server.
    pub fn load_policy(&self, binary_policy: Vec<u8>) -> Result<(), anyhow::Error> {
        // Parse the supplied policy, and reject the load operation if it is
        // malformed or invalid.
        let binary_policy_size = binary_policy.len();
        let policy = Policy::parse(&binary_policy)?;
        policy.validate()?;
        if !self.allow_unimplemented {
            validate_no_unsupported_policy_features_used(&policy)?;
        }

        let exceptions = self.exceptions.iter().map(String::as_str).collect::<Vec<&str>>();
        let exceptions = ExceptionsConfig::new(&policy, &exceptions)?;
        let parsed = PolicyIndex::new(policy)?;

        log_info!(
            "SELinux:  {} users, {} roles, {} types, {} bools, {} sens, {} cats",
            parsed.users().len(),
            parsed.roles().len(),
            parsed.types().primary_names_count(),
            parsed.conditional_booleans().len(),
            parsed.sensitivities().len(),
            parsed.categories().len(),
        );
        log_info!(
            "SELinux:  {} classes, {} rules",
            parsed.classes().len(),
            parsed.access_vector_rules().rules_count(),
        );

        // Replace any existing policy and push update to `state.status_publisher`.
        self.with_mut_state_and_reset_cache(|state| {
            // TODO(b/324265752): Determine whether SELinux booleans need to be retained across
            // policy (re)loads.
            state.pending_booleans.clear();

            let portable_sids = self.portable_sids.lock();
            let sid_table = SidTable::new(&parsed, &portable_sids);
            self.read_mostly.active_policy.update(Some(Arc::new(ActivePolicy {
                parsed,
                sid_table,
                exceptions,
                binary_policy_size,
            })));
        });

        Ok(())
    }

    /// Returns true if a policy has been loaded.
    pub fn has_policy(&self) -> bool {
        let scope = RcuReadScope::new();
        self.read_mostly.active_policy.as_ref(&scope).is_some()
    }

    /// Returns the size in bytes of the active binary policy, or `None` if no policy is loaded.
    pub fn binary_policy_size(&self) -> Option<usize> {
        let scope = RcuReadScope::new();
        let active_policy = self.read_mostly.active_policy.as_ref(&scope)?;
        Some(active_policy.binary_policy_size)
    }

    /// Returns the active policy in binary form, or `None` if no policy has yet been loaded.
    pub fn get_binary_policy(&self) -> Option<PolicyData> {
        let scope = RcuReadScope::new();
        let active_policy = self.read_mostly.active_policy.as_ref(&scope)?;
        let mut bytes = Vec::with_capacity(active_policy.binary_policy_size);
        active_policy
            .parsed
            .serialize(&mut bytes)
            .expect("Serializing an ActivePolicy should not fail.");
        Some(Arc::from(bytes))
    }

    /// Set to enforcing mode if `enforce` is true, permissive mode otherwise.
    pub fn set_enforcing(&self, enforcing: bool) {
        self.with_mut_state_and_update_status(|state| {
            self.read_mostly.is_enforcing.write(state).store(enforcing, Ordering::Release);
        });
    }

    pub fn is_enforcing(&self) -> bool {
        self.read_mostly.is_enforcing.load(Ordering::Acquire)
    }

    /// Returns true if the policy requires unknown class / permissions to be
    /// denied. Defaults to true until a policy is loaded.
    pub fn deny_unknown(&self) -> bool {
        let scope = RcuReadScope::new();
        self.read_mostly
            .active_policy
            .as_ref(&scope)
            .is_none_or(|p| p.parsed.handle_unknown() != HandleUnknown::Allow)
    }

    /// Returns true if the policy requires unknown class / permissions to be
    /// rejected. Defaults to false until a policy is loaded.
    pub fn reject_unknown(&self) -> bool {
        let scope = RcuReadScope::new();
        self.read_mostly
            .active_policy
            .as_ref(&scope)
            .is_some_and(|p| p.parsed.handle_unknown() == HandleUnknown::Reject)
    }

    /// Returns the list of names of boolean conditionals defined by the
    /// loaded policy.
    pub fn conditional_booleans(&self) -> Vec<String> {
        let scope = RcuReadScope::new();
        let Some(active_policy) = self.read_mostly.active_policy.as_ref(&scope) else {
            return Vec::new();
        };
        active_policy
            .parsed
            .conditional_booleans()
            .iter()
            // TODO(b/324392507): Relax the UTF8 requirement on policy strings.
            .map(|boolean| std::str::from_utf8(boolean.name()).unwrap().to_owned())
            .collect()
    }

    /// Returns the active and pending values of a policy boolean, if it exists.
    pub fn get_boolean(&self, name: &str) -> Result<(bool, bool), ()> {
        let state = self.state.lock();
        let scope = RcuReadScope::new();
        let active_policy = self.read_mostly.active_policy.as_ref(&scope).ok_or(())?;
        let active = active_policy
            .parsed
            .conditional_booleans()
            .get_by_name(name.as_bytes())
            .ok_or(())?
            .active();
        let pending = state.pending_booleans.get(name).copied().unwrap_or(active);
        Ok((active, pending))
    }

    /// Sets the pending value of a boolean, if it is defined in the policy.
    pub fn set_pending_boolean(&self, name: &str, value: bool) -> Result<(), ()> {
        let mut state = self.state.lock();
        let scope = RcuReadScope::new();
        let active_policy = self.read_mostly.active_policy.as_ref(&scope).ok_or(())?;
        if active_policy.parsed.conditional_booleans().get_by_name(name.as_bytes()).is_none() {
            return Err(());
        }
        state.pending_booleans.insert(name.into(), value);
        Ok(())
    }

    /// Commits all pending changes to conditional booleans.
    pub fn commit_pending_booleans(&self) {
        self.with_mut_state_and_reset_cache(|state| {
            let scope = RcuReadScope::new();
            let Some(active_policy) = self.read_mostly.active_policy.as_ref(&scope) else {
                return;
            };
            let mut parsed = active_policy.parsed.clone();
            parsed.update_conditional_booleans(state.pending_booleans.drain());

            let portable_sids = self.portable_sids.lock();
            let sid_table = SidTable::new(&parsed, &portable_sids);
            let exceptions = active_policy.exceptions.clone();
            let binary_policy_size = active_policy.binary_policy_size;
            self.read_mostly.active_policy.update(Some(Arc::new(ActivePolicy {
                parsed,
                sid_table,
                exceptions,
                binary_policy_size,
            })));
        });
    }

    /// Returns whether a standard policy capability is enabled in the loaded policy.
    pub fn is_policycap_enabled(&self, policy_cap: PolicyCap) -> bool {
        let scope = RcuReadScope::new();
        let Some(policy) = self.read_mostly.active_policy.as_ref(&scope) else {
            return false;
        };
        policy.parsed.has_policycap(policy_cap)
    }

    /// Returns a snapshot of the AVC usage statistics.
    pub fn avc_cache_stats(&self) -> CacheStats {
        self.access_vector_cache.cache_stats()
    }

    /// Returns a snapshot of the AVC hash distribution statistics.
    pub fn avc_hash_stats(&self) -> HashStats {
        self.access_vector_cache.hash_stats()
    }

    /// Returns a snapshot of the SID table hash distribution statistics.
    pub fn sid_table_hash_stats(&self) -> HashStats {
        let scope = RcuReadScope::new();
        self.read_mostly
            .active_policy
            .as_ref(&scope)
            .map(|policy| policy.sid_table.hash_stats(&scope))
            .unwrap_or_default()
    }

    /// Returns the current policy version.
    ///
    /// Uses `Ordering::Relaxed` to avoid an acquire barrier on every [`PerThreadCache`] hit;
    /// callers that reset cached state upon observing a changed [`PolicySeqNo`] execute an
    /// `Ordering::Acquire` fence before querying [`SecurityServer`].
    pub fn policy_seqno(&self) -> PolicySeqNo {
        PolicySeqNo(self.read_mostly.policy_change_count.load(Ordering::Relaxed))
    }

    /// Returns the list of all class names.
    pub fn class_names(&self) -> Result<Vec<Vec<u8>>, ()> {
        let scope = RcuReadScope::new();
        let names = self
            .expect_active_policy(&scope)
            .parsed
            .classes()
            .iter()
            .map(|class| class.name().to_vec())
            .collect();
        Ok(names)
    }

    /// Returns the class identifier of a class, if it exists.
    pub fn class_id_by_name(&self, name: &str) -> Result<ClassId, ()> {
        let scope = RcuReadScope::new();
        Ok(self
            .expect_active_policy(&scope)
            .parsed
            .classes()
            .get_by_name(name.as_bytes())
            .ok_or(())?
            .id())
    }

    /// Returns the set of permissions associated with a class. Each permission
    /// is represented as a tuple of the permission ID (in the scope of its
    /// associated class) and the permission name.
    pub fn class_permissions_by_name(
        &self,
        name: &str,
    ) -> Result<Vec<(PermissionId, Vec<u8>)>, ()> {
        let scope = RcuReadScope::new();
        self.expect_active_policy(&scope).parsed.find_class_permissions_by_name(name)
    }

    /// Determines the appropriate [`FileSystemLabel`] for a mounted filesystem given this security
    /// server's loaded policy, the name of the filesystem type ("ext4" or "tmpfs", for example),
    /// and the security-relevant mount options passed for the mount operation.
    pub fn resolve_fs_label(
        &self,
        fs_type: NullessByteStr<'_>,
        mount_options: &FileSystemMountOptions,
    ) -> Result<FileSystemLabel, anyhow::Error> {
        // Lock `portable_sids` upfront so that any new SIDs allocated for mount options or
        // filesystem labels are resolved against a single consistent `active_policy`.
        let mut portable_sids = self.portable_sids.lock();
        let scope = RcuReadScope::new();
        let active_policy = self.expect_active_policy(&scope);

        let mut resolve_sid =
            |context: Cow<'_, SecurityContext>| -> Result<SecurityId, anyhow::Error> {
                // SAFETY: `self.portable_sids` is locked, ensuring exclusive writer access.
                unsafe {
                    active_policy
                        .sid_table
                        .security_context_to_sid(
                            &scope,
                            &active_policy.parsed,
                            &mut portable_sids,
                            context,
                        )
                        .map_err(anyhow::Error::from)
                }
            };

        let mut sid_from_mount_option =
            |mount_option: Option<&[u8]>| -> Result<Option<SecurityId>, anyhow::Error> {
                let Some(label) = mount_option else {
                    return Ok(None);
                };
                let context = active_policy.parsed.parse_security_context(label.into())?;
                resolve_sid(Cow::Owned(context)).map(Some)
            };

        let mount_sids = FileSystemMountSids {
            context: sid_from_mount_option(mount_options.context.as_deref())?,
            fs_context: sid_from_mount_option(mount_options.fs_context.as_deref())?,
            def_context: sid_from_mount_option(mount_options.def_context.as_deref())?,
            root_context: sid_from_mount_option(mount_options.root_context.as_deref())?,
        };
        let label = if let Some(mountpoint_sid) = mount_sids.context {
            // `mount_options` has `context` set, so the file-system and the nodes it contains are
            // labeled with that value, which is not modifiable. The `fs_context` option, if set,
            // overrides the file-system label.
            FileSystemLabel {
                sid: mount_sids.fs_context.unwrap_or(mountpoint_sid),
                scheme: FileSystemLabelingScheme::Mountpoint { sid: mountpoint_sid },
                mount_sids,
            }
        } else if let Some(FsUseLabelAndType { context, use_type }) =
            active_policy.parsed.fs_use_label_and_type(fs_type)
        {
            // There is an `fs_use` statement for this file-system type in the policy.
            let fs_sid_from_policy = resolve_sid(Cow::Borrowed(context))?;
            let fs_sid = mount_sids.fs_context.unwrap_or(fs_sid_from_policy);
            FileSystemLabel {
                sid: fs_sid,
                scheme: FileSystemLabelingScheme::FsUse {
                    fs_use_type: use_type,
                    default_sid: mount_sids.def_context.unwrap_or_else(|| InitialSid::File.into()),
                },
                mount_sids,
            }
        } else if active_policy.parsed.has_genfscon_for_fs(fs_type) {
            // There is a `genfscon` statement for this file-system type in the policy.
            // Look up the filesystem root using `dir` so classless `/` and `-d` root rules apply
            // while non-directory class-specific rules (such as `--`) are ignored, falling back
            // to `unlabeled` if no rule matches the root, matching Linux.
            let genfscon_sid = if let Some(context) =
                active_policy.parsed.genfscon_label_for_fs_and_path(
                    fs_type,
                    ROOT_PATH.into(),
                    Some(FileClass::Dir.into()),
                ) {
                resolve_sid(Cow::Borrowed(context))?
            } else {
                InitialSid::Unlabeled.into()
            };
            let fs_sid = mount_sids.fs_context.unwrap_or(genfscon_sid);

            // For relabeling to make sense with `genfscon` labeling they must ensure to persist the
            // `FsNode` security state. That is implicitly the case for filesystems which persist all
            // `FsNode`s in-memory (independent of the `DirEntry` cache), e.g. those whose contents are
            // managed as a `SimpleDirectory` structure.
            let fs_type = fs_type.as_bytes();
            let mut supports_seclabel = matches!(fs_type, b"sysfs" | b"tracefs" | b"pstore");
            supports_seclabel |= matches!(fs_type, b"cgroup" | b"cgroup2")
                && active_policy.parsed.has_policycap(PolicyCap::CgroupSeclabel);
            supports_seclabel |= fs_type == b"functionfs"
                && active_policy.parsed.has_policycap(PolicyCap::FunctionfsSeclabel);

            FileSystemLabel {
                sid: fs_sid,
                scheme: FileSystemLabelingScheme::GenFsCon { supports_seclabel },
                mount_sids,
            }
        } else {
            // The name of the filesystem type was not recognized.
            FileSystemLabel {
                sid: mount_sids.fs_context.unwrap_or_else(|| InitialSid::Unlabeled.into()),
                scheme: FileSystemLabelingScheme::None,
                mount_sids,
            }
        };
        Ok(label)
    }

    /// Returns whether a policy is loaded and defines any `genfscon` statements for `fs_type`.
    pub fn has_genfscon_for_fs(&self, fs_type: NullessByteStr<'_>) -> bool {
        let scope = RcuReadScope::new();
        self.read_mostly
            .active_policy
            .as_ref(&scope)
            .is_some_and(|policy| policy.parsed.has_genfscon_for_fs(fs_type))
    }

    /// Returns the [`SecurityId`] with which to label an [`FsNode`] in a filesystem of `fs_type`,
    /// at the specified filesystem-relative `node_path`, or [`InitialSid::Unlabeled`] if no
    /// `genfscon` rule matches `fs_type`, `node_path`, and `class`.
    ///
    /// Callers are responsible for ensuring that this API is never called prior to a policy first
    /// being loaded.
    pub fn genfscon_label_for_fs_and_path(
        &self,
        fs_type: NullessByteStr<'_>,
        node_path: NullessByteStr<'_>,
        class: Option<KernelClass>,
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_optional_sid(|_scope, active_policy| {
            Ok(active_policy
                .parsed
                .genfscon_label_for_fs_and_path(fs_type, node_path, class)
                .map(Cow::Borrowed))
        })
        .map(|maybe_sid| maybe_sid.unwrap_or_else(|| InitialSid::Unlabeled.into()))
    }

    /// Returns true if `bounded_sid` is bounded by `parent_sid`, directly or transitively.
    pub fn is_bounded_by(&self, bounded_sid: SecurityId, parent_sid: SecurityId) -> bool {
        let scope = RcuReadScope::new();
        let active_policy = self.expect_active_policy(&scope);
        let (bounded_context, parent_context) =
            active_policy.sid_table.sids_to_security_contexts(&scope, bounded_sid, parent_sid);
        active_policy.parsed.is_bounded_by(bounded_context.type_(), parent_context.type_())
    }

    /// Assign a [`SeLinuxStatusPublisher`] to be used for pushing updates to the security server's
    /// policy status. This should be invoked exactly once when `selinuxfs` is initialized.
    ///
    /// # Panics
    ///
    /// This will panic on debug builds if it is invoked multiple times.
    pub fn set_status_publisher(&self, status_holder: Box<dyn SeLinuxStatusPublisher>) {
        self.with_mut_state_and_update_status(|state| {
            assert!(state.status_publisher.is_none());
            state.status_publisher = Some(status_holder);
        });
    }

    /// Locks the security server state for modification and calls the supplied function to update
    /// it. Once the update is complete, the configured `SeLinuxStatusPublisher` (if any) is called
    /// to update the userspace-facing "status" file to reflect the new state.
    fn with_mut_state_and_update_status(
        &self,
        f: impl FnOnce(&mut LockDepGuard<'_, SecurityServerState>),
    ) {
        let mut locked_state = self.state.lock();
        f(&mut locked_state);
        self.update_status(&mut locked_state);
    }

    /// Locks the security server state to apply a policy change via `f`, then resets the shared
    /// access vector cache before incrementing `policy_change_count` and updating the
    /// userspace-facing "status" file.
    fn with_mut_state_and_reset_cache(&self, f: impl FnOnce(&mut SecurityServerState)) {
        let mut locked_state = self.state.lock();
        f(&mut locked_state);

        // Reset the shared AVC before incrementing `policy_change_count` or updating the
        // userspace-facing status file.
        self.access_vector_cache.reset();

        // Use `Ordering::Release` so that any reader observing the incremented sequence number
        // (and executing an `Ordering::Acquire` fence on `PerThreadCache` reset) is guaranteed
        // to observe both the updated `active_policy` and the reset `access_vector_cache`.
        self.read_mostly.policy_change_count.write(&locked_state).fetch_add(1, Ordering::Release);
        self.update_status(&mut locked_state);
    }

    fn update_status(&self, state: &mut SecurityServerState) {
        let new_value = SeLinuxStatus {
            is_enforcing: self.is_enforcing(),
            change_count: self.read_mostly.policy_change_count.load(Ordering::Relaxed),
            deny_unknown: self.deny_unknown(),
        };
        if let Some(status_publisher) = &mut state.status_publisher {
            status_publisher.set_status(new_value);
        }
    }

    /// Returns the security identifier ([`SecurityId`]) with which to label a new object of `target_class`,
    /// based on the specified source & target security SIDs and optional `name`.
    /// For named objects (e.g. directory entries or named `anon_inode` files), a non-empty
    /// `name` is passed so filename-dependent transition rules are evaluated; for unnamed
    /// objects (e.g. processes, sockets, `memfd`s, or filesystem root/anonymous nodes), `name`
    /// is empty.
    // TODO: Move this API to sit alongside the other `compute_*()` APIs.
    // TODO: https://fxbug.dev/335397745 - APIs should not mix SecurityId and (raw) ClassId.
    pub fn compute_create_sid_raw(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: ClassId,
        name: &[u8],
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_create_sid_uncached(source_sid, target_sid, target_class.into(), name)
    }

    fn expect_active_policy<'a>(&self, scope: &'a RcuReadScope) -> &'a ActivePolicy {
        self.read_mostly.active_policy.as_ref(scope).expect("policy should be loaded")
    }

    fn compute_create_sid_uncached(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: ObjectClass,
        name: &[u8],
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_sid(|scope, active_policy| {
            let (source_context, target_context) =
                active_policy.sid_table.sids_to_security_contexts(scope, source_sid, target_sid);

            Ok(Cow::Owned(active_policy.parsed.compute_create_context(
                source_context,
                target_context,
                target_class,
                name,
            )))
        })
        .context("computing new security context from policy")
    }

    /// Helper for call-sites that need to compute a `SecurityContext` and assign a SID to it.
    fn compute_sid(
        &self,
        compute_context: impl for<'a> Fn(
            &'a RcuReadScope,
            &'a ActivePolicy,
        ) -> Result<Cow<'a, SecurityContext>, anyhow::Error>,
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_optional_sid(|scope, active_policy| {
            compute_context(scope, active_policy).map(Some)
        })
        .map(|maybe_sid| maybe_sid.expect("compute_context always returns Some"))
    }

    /// Helper for call-sites that optionally compute a `SecurityContext` and assign a SID to it.
    fn compute_optional_sid(
        &self,
        compute_context: impl for<'a> Fn(
            &'a RcuReadScope,
            &'a ActivePolicy,
        )
            -> Result<Option<Cow<'a, SecurityContext>>, anyhow::Error>,
    ) -> Result<Option<SecurityId>, anyhow::Error> {
        // Initially assume that the computed context will most likely already have a SID assigned,
        // so that the operation can be completed via RCU without taking any lock.
        let scope = RcuReadScope::new();
        let active_policy = self
            .read_mostly
            .active_policy
            .as_ref(&scope)
            .ok_or_else(|| anyhow::anyhow!("no policy loaded"))?;
        let Some(context) = compute_context(&scope, active_policy)? else {
            return Ok(None);
        };
        if let Some(sid) =
            active_policy.sid_table.security_context_to_existing_sid(&scope, &context)
        {
            return Ok(Some(sid));
        }

        // Since the computed context was not found in the table, acquire the writer lock to
        // update the SID table without blocking concurrent RCU readers. In the rare case of a
        // new policy having been loaded before the writer lock was acquired, recompute `context`
        // against the new policy state.
        let mut portable_sids = self.portable_sids.lock();
        let current_policy = self
            .read_mostly
            .active_policy
            .as_ref(&scope)
            .expect("policy cannot be unloaded once loaded");
        let context = if !std::ptr::eq(active_policy, current_policy) {
            let Some(context) = compute_context(&scope, current_policy)? else {
                return Ok(None);
            };
            context
        } else {
            context
        };
        // SAFETY: `self.portable_sids` is locked, ensuring exclusive writer access to `sid_table`.
        unsafe {
            current_policy
                .sid_table
                .security_context_to_sid(
                    &scope,
                    &current_policy.parsed,
                    &mut portable_sids,
                    context,
                )
                .map(Some)
                .map_err(anyhow::Error::from)
        }
    }

    /// Returns the raw `AccessDecision` for a specified source, target and class.
    // TODO: APIs should not mix SecurityId and (raw) ClassId.
    pub fn compute_access_decision_raw(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: ClassId,
    ) -> AccessDecision {
        let scope = RcuReadScope::new();
        let Some(active_policy) = self.read_mostly.active_policy.as_ref(&scope) else {
            // All permissions are allowed when no policy is loaded, regardless of enforcing state.
            return AccessDecision::allow(AccessVector::ALL);
        };
        active_policy.compute_access_decision_raw(
            &scope,
            source_sid,
            target_sid,
            target_class.into(),
        )
    }
}

impl Query for SecurityServer {
    fn compute_access_decision(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
    ) -> KernelAccessDecision {
        let scope = RcuReadScope::new();
        let Some(active_policy) = self.read_mostly.active_policy.as_ref(&scope) else {
            return KernelAccessDecision::ALLOW_ALL;
        };
        let (source_context, target_context) =
            active_policy.sid_table.sids_to_security_contexts(&scope, source_sid, target_sid);
        let decision = active_policy.compute_access_decision_for_contexts(
            source_context,
            target_context,
            target_class.into(),
        );
        active_policy.parsed.access_decision_to_kernel_access_decision(
            source_context,
            target_class,
            decision,
        )
    }

    fn compute_create_sid(
        &self,
        source_sid: SecurityId,
        target_sid: SecurityId,
        target_class: KernelClass,
        name: &[u8],
    ) -> Result<SecurityId, anyhow::Error> {
        self.compute_create_sid_uncached(source_sid, target_sid, target_class.into(), name)
    }

    fn compute_xperms_access_decision(
        &self,
        xperms_kind: XpermsKind,
        source_sid: SecurityId,
        target_sid: SecurityId,
        permission: KernelPermission,
        xperms_prefix: u8,
    ) -> KernelXpermsAccessDecision {
        let scope = RcuReadScope::new();
        let Some(active_policy) = self.read_mostly.active_policy.as_ref(&scope) else {
            // All permissions are allowed when no policy is loaded, regardless of enforcing state.
            return KernelXpermsAccessDecision::ALLOW_ALL;
        };

        let (source_context, target_context) =
            active_policy.sid_table.sids_to_security_contexts(&scope, source_sid, target_sid);
        let target_class = permission.class();

        // Look up the decision for the base permission.
        let base_decision_raw = active_policy.compute_access_decision_for_contexts(
            source_context,
            target_context,
            target_class.into(),
        );

        let (base_permit, base_audit) =
            match active_policy.parsed.kernel_permission_to_access_vector(permission) {
                Some(perm_bit) => (
                    (base_decision_raw.allow & perm_bit) != AccessVector::NONE,
                    (base_decision_raw.audit() & perm_bit) != AccessVector::NONE,
                ),
                None => {
                    if active_policy.parsed.handle_unknown() == HandleUnknown::Allow {
                        (true, false)
                    } else {
                        (false, !active_policy.parsed.is_neveraudit(source_context.type_()))
                    }
                }
            };

        // Look up the extended permission decision.
        let xperms_decision = active_policy.parsed.compute_xperms_access_decision(
            xperms_kind,
            source_context,
            target_context,
            target_class,
            xperms_prefix,
        );

        // Combine the base and extended decisions.
        let allow = if !base_permit { XpermsBitmap::NONE } else { xperms_decision.allow };
        let audit = if base_audit { XpermsBitmap::ALL } else { xperms_decision.audit() };
        let permissive = (base_decision_raw.flags & SELINUX_AVD_FLAGS_PERMISSIVE) != 0;
        let has_todo = base_decision_raw.todo_bug.is_some();
        KernelXpermsAccessDecision { allow, audit, permissive, has_todo }
    }
}

fn check_policy_feature_is_empty<T>(name: &'static str, items: &[T]) -> Result<(), anyhow::Error> {
    if !items.is_empty() {
        anyhow::bail!("Policy contains unsupported feature: {name} ({})", items.len());
    }
    Ok(())
}

fn validate_no_unsupported_policy_features_used(policy: &Policy) -> Result<(), anyhow::Error> {
    let object_contexts = policy.object_contexts();
    check_policy_feature_is_empty("ports", object_contexts.ports())?;
    check_policy_feature_is_empty("network_interfaces", object_contexts.network_interfaces())?;
    check_policy_feature_is_empty("nodes", object_contexts.ipv4_nodes())?;
    check_policy_feature_is_empty("ipv6_nodes", object_contexts.ipv6_nodes())?;
    check_policy_feature_is_empty(
        "infiniband_partition_keys",
        object_contexts.infiniband_partition_keys(),
    )?;
    check_policy_feature_is_empty("infiniband_end_ports", object_contexts.infiniband_end_ports())?;
    check_policy_feature_is_empty("filesystems", object_contexts.filesystems())?;

    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::permission_check::PermissionCheckResult;
    use crate::{
        CommonFsNodePermission, DirPermission, FileClass, FilePermission, ForClass, KernelClass,
        ProcessPermission,
    };
    use std::num::NonZeroU32;

    const TESTSUITE_BINARY_POLICY: &[u8] = include_bytes!("../testdata/policies/selinux_testsuite");
    const TESTS_BINARY_POLICY: &[u8] =
        include_bytes!("../testdata/micro_policies/security_server_tests_policy");
    const MINIMAL_BINARY_POLICY: &[u8] =
        include_bytes!("../testdata/policies/prebuilt/minimal_policy");

    pub(crate) fn security_server_with_tests_policy() -> SecurityServer {
        let policy_bytes = TESTS_BINARY_POLICY.to_vec();
        let security_server = SecurityServer::new_default();
        assert_eq!(
            Ok(()),
            security_server.load_policy(policy_bytes).map_err(|e| format!("{:?}", e))
        );
        security_server
    }

    #[test]
    fn read_mostly_state_is_cache_line_isolated() {
        let server = SecurityServer::new_default();
        let read_mostly_addr = std::ptr::addr_of!(server.read_mostly) as usize;
        let state_addr = std::ptr::addr_of!(server.state) as usize;
        let portable_sids_addr = std::ptr::addr_of!(server.portable_sids) as usize;
        let pad_align = std::mem::align_of::<CachePadded<()>>();

        assert_eq!(read_mostly_addr % pad_align, 0);
        assert_eq!(std::mem::size_of_val(&server.read_mostly), pad_align);
        let read_mostly_end = read_mostly_addr + pad_align;
        assert!(
            state_addr + std::mem::size_of_val(&server.state) <= read_mostly_addr
                || state_addr >= read_mostly_end
        );
        assert!(
            portable_sids_addr + std::mem::size_of_val(&server.portable_sids) <= read_mostly_addr
                || portable_sids_addr >= read_mostly_end
        );
    }

    #[test]
    fn test_unsupported_policy_features_check() {
        let default_server = SecurityServer::new_default();
        let testsuite_server = SecurityServer::new("allow_unimplemented".into(), vec![]);

        assert!(default_server.load_policy(MINIMAL_BINARY_POLICY.to_vec()).is_ok());
        assert!(testsuite_server.load_policy(MINIMAL_BINARY_POLICY.to_vec()).is_ok());
        assert!(testsuite_server.load_policy(TESTSUITE_BINARY_POLICY.to_vec()).is_ok());
    }

    #[test]
    fn compute_access_vector_allows_all() {
        let security_server = SecurityServer::new_default();
        let sid1 = InitialSid::Kernel.into();
        let sid2 = InitialSid::Unlabeled.into();
        assert_eq!(
            security_server.compute_access_decision(sid1, sid2, KernelClass::Process).allow,
            AccessVector::ALL
        );
    }

    #[test]
    fn loaded_policy_can_be_retrieved() {
        let security_server = security_server_with_tests_policy();
        assert_eq!(TESTS_BINARY_POLICY, security_server.get_binary_policy().unwrap().as_ref());
    }

    #[test]
    fn loaded_policy_is_validated() {
        let not_really_a_policy = "not a real policy".as_bytes().to_vec();
        let security_server = SecurityServer::new_default();
        assert!(security_server.load_policy(not_really_a_policy.clone()).is_err());
    }

    #[test]
    fn enforcing_mode_is_reported() {
        let security_server = SecurityServer::new_default();
        assert!(!security_server.is_enforcing());

        security_server.set_enforcing(true);
        assert!(security_server.is_enforcing());
    }

    #[test]
    fn without_policy_conditional_booleans_are_empty() {
        let security_server = SecurityServer::new_default();
        assert!(security_server.conditional_booleans().is_empty());
    }

    #[test]
    fn parse_security_context_no_policy() {
        let security_server = SecurityServer::new_default();
        let error = security_server
            .security_context_to_sid(b"unconfined_u:unconfined_r:unconfined_t:s0".into())
            .expect_err("expected error");
        let error_string = format!("{:?}", error);
        assert!(error_string.contains("no policy"));
    }

    #[test]
    fn compute_sid_recomputes_when_policy_reloaded() {
        let security_server = security_server_with_tests_policy();
        let compute_calls = std::cell::Cell::new(0usize);

        let sid = security_server
            .compute_sid(|_scope, active_policy| {
                let call_index = compute_calls.get();
                compute_calls.set(call_index + 1);
                let context = active_policy
                    .parsed
                    .parse_security_context(b"user0:object_r:type0:s0".into())
                    .map_err(anyhow::Error::from)?;
                if call_index == 0 {
                    // Simulate a concurrent policy reload completing before the writer lock is
                    // acquired on the slow path.
                    security_server
                        .load_policy(TESTS_BINARY_POLICY.to_vec())
                        .expect("policy reload succeeds");
                }
                Ok(Cow::Owned(context))
            })
            .expect("compute_sid succeeds across policy reload");

        assert_eq!(compute_calls.get(), 2);
        assert_eq!(
            security_server.sid_to_security_context(sid),
            Some(b"user0:object_r:type0:s0".to_vec())
        );
    }

    #[track_caller]
    fn assert_compute_create_sid(
        policy_bytes: &[u8],
        source_context: &[u8],
        target_context: &[u8],
        expected_context: &[u8],
    ) {
        let security_server = SecurityServer::new_default();
        security_server.load_policy(policy_bytes.to_vec()).expect("binary policy loads");

        let source_sid = security_server
            .security_context_to_sid(source_context.into())
            .expect("creating SID from security context should succeed");
        let target_sid = security_server
            .security_context_to_sid(target_context.into())
            .expect("creating SID from security context should succeed");

        let computed_sid = security_server
            .as_permission_check(&Default::default())
            .compute_create_sid(source_sid, target_sid, FileClass::File.into(), &[])
            .expect("new sid computed");
        let computed_context = security_server
            .sid_to_security_context(computed_sid)
            .expect("computed sid associated with context");

        assert_eq!(computed_context, expected_context);
    }

    #[test]
    fn compute_create_sid_no_defaults() {
        // User and low security level should be copied from the source,
        // and the role and type from the target.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_no_defaults_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s1",
            b"file_u:object_r:file_t:s0",
            b"user_u:object_r:file_t:s0",
        );
    }

    #[test]
    fn compute_create_sid_source_defaults() {
        // All fields should be copied from the source, but only the "low" part of the security
        // range.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_source_defaults_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s2:c0",
            b"file_u:object_r:file_t:s1-s3:c0",
            b"user_u:unconfined_r:unconfined_t:s0",
        );
    }

    #[test]
    fn compute_create_sid_target_defaults() {
        // User, role and type copied from target, with source's low security level.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_target_defaults_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s2:c0",
            b"file_u:object_r:file_t:s1-s3:c0",
            b"file_u:object_r:file_t:s0",
        );
    }

    #[test]
    fn compute_create_sid_range_source_low_default() {
        // User and low security level copied from source, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_source_low_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s1:c0",
            b"file_u:object_r:file_t:s1",
            b"user_u:object_r:file_t:s0",
        );
    }

    #[test]
    fn compute_create_sid_range_source_low_high_default() {
        // User and full security range copied from source, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_source_low_high_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s1:c0",
            b"file_u:object_r:file_t:s1",
            b"user_u:object_r:file_t:s0-s1:c0",
        );
    }

    #[test]
    fn compute_create_sid_range_source_high_default() {
        // User and high security level copied from source, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_source_high_policy"),
            b"user_u:unconfined_r:unconfined_t:s0-s1:c0",
            b"file_u:object_r:file_t:s0",
            b"user_u:object_r:file_t:s1:c0",
        );
    }

    #[test]
    fn compute_create_sid_range_target_low_default() {
        // User copied from source, low security level from target, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_target_low_policy"),
            b"user_u:unconfined_r:unconfined_t:s1",
            b"file_u:object_r:file_t:s0-s1:c0",
            b"user_u:object_r:file_t:s0",
        );
    }

    #[test]
    fn compute_create_sid_range_target_low_high_default() {
        // User copied from source, full security range from target, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_target_low_high_policy"),
            b"user_u:unconfined_r:unconfined_t:s1",
            b"file_u:object_r:file_t:s0-s1:c0",
            b"user_u:object_r:file_t:s0-s1:c0",
        );
    }

    #[test]
    fn compute_create_sid_range_target_high_default() {
        // User copied from source, high security level from target, role and type as default.
        assert_compute_create_sid(
            include_bytes!("../testdata/micro_policies/file_range_target_high_policy"),
            b"user_u:unconfined_r:unconfined_t:s0",
            b"file_u:object_r:file_t:s0-s1:c0",
            b"user_u:object_r:file_t:s1:c0",
        );
    }

    #[test]
    fn compute_create_sid_with_name() {
        let security_server = SecurityServer::new_default();
        let policy_bytes =
            include_bytes!("../testdata/policies/prebuilt/type_transition_policy").to_vec();
        security_server.load_policy(policy_bytes).expect("binary policy loads");

        let source_sid = security_server
            .security_context_to_sid(b"source_u:source_r:source_t:s0".into())
            .expect("creating SID from security context should succeed");
        let target_sid = security_server
            .security_context_to_sid(b"target_u:object_r:target_t:s0".into())
            .expect("creating SID from security context should succeed");

        const SPECIAL_FILE_NAME: &[u8] = b"special_file";
        let computed_sid = security_server
            .as_permission_check(&Default::default())
            .compute_create_sid(source_sid, target_sid, FileClass::File.into(), SPECIAL_FILE_NAME)
            .expect("new sid computed");
        let computed_context = security_server
            .sid_to_security_context(computed_sid)
            .expect("computed sid associated with context");

        // New domain should be derived from the filename-specific rule.
        assert_eq!(computed_context, b"source_u:object_r:special_transition_t:s0");

        let computed_sid = security_server
            .as_permission_check(&Default::default())
            .compute_create_sid(
                source_sid,
                target_sid,
                FileClass::ChrFile.into(),
                SPECIAL_FILE_NAME,
            )
            .expect("new sid computed");
        let computed_context = security_server
            .sid_to_security_context(computed_sid)
            .expect("computed sid associated with context");

        // New domain should be copied from the target, because the class does not match either the
        // filename-specific nor generic type transition rules.
        assert_eq!(computed_context, b"source_u:object_r:target_t:s0");

        const OTHER_FILE_NAME: &[u8] = b"other_file";
        let computed_sid = security_server
            .as_permission_check(&Default::default())
            .compute_create_sid(source_sid, target_sid, FileClass::File.into(), OTHER_FILE_NAME)
            .expect("new sid computed");
        let computed_context = security_server
            .sid_to_security_context(computed_sid)
            .expect("computed sid associated with context");

        // New domain should be derived from the non-filename-specific rule, because the filename
        // does not match.
        assert_eq!(computed_context, b"source_u:object_r:transition_t:s0");
    }

    #[test]
    fn permissions_are_fresh_after_different_policy_load() {
        let minimal_bytes = MINIMAL_BINARY_POLICY.to_vec();
        let allow_fork_bytes =
            include_bytes!("../testdata/policies/prebuilt/allow_fork_policy").to_vec();
        let context = b"source_u:object_r:source_t:s0:c0";

        let security_server = SecurityServer::new_default();
        security_server.set_enforcing(true);

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Load the minimal policy and get a SID for the context.
        assert_eq!(
            Ok(()),
            security_server.load_policy(minimal_bytes).map_err(|e| format!("{:?}", e))
        );
        let sid = security_server.security_context_to_sid(context.into()).unwrap();

        // The minimal policy does not grant fork allowance.
        assert!(!permission_check.has_permission(sid, sid, ProcessPermission::Fork).granted);

        // Load a policy that does grant fork allowance.
        assert_eq!(
            Ok(()),
            security_server.load_policy(allow_fork_bytes).map_err(|e| format!("{:?}", e))
        );

        // Reuse the cache to check invalidation.
        let permission_check = security_server.as_permission_check(&local_cache);

        // The now-loaded "allow_fork" policy allows the context represented by `sid` to fork.
        assert!(permission_check.has_permission(sid, sid, ProcessPermission::Fork).granted);
    }

    #[test]
    fn unknown_sids_are_effectively_unlabeled() {
        let with_unlabeled_access_domain_policy_bytes =
            include_bytes!("../testdata/policies/prebuilt/with_unlabeled_access_domain_policy")
                .to_vec();
        let with_additional_domain_policy_bytes =
            include_bytes!("../testdata/policies/prebuilt/with_additional_domain_policy").to_vec();
        let allowed_type_context = b"source_u:object_r:allowed_t:s0:c0";
        let additional_type_context = b"source_u:object_r:additional_t:s0:c0";

        let security_server = SecurityServer::new_default();
        security_server.set_enforcing(true);

        // Load a policy, get a SID for a context that is valid for that policy, and verify
        // that a context that is not valid for that policy is not issued a SID.
        assert_eq!(
            Ok(()),
            security_server
                .load_policy(with_unlabeled_access_domain_policy_bytes.clone())
                .map_err(|e| format!("{:?}", e))
        );
        let allowed_type_sid =
            security_server.security_context_to_sid(allowed_type_context.into()).unwrap();
        assert!(security_server.security_context_to_sid(additional_type_context.into()).is_err());

        // Load the policy that makes the second context valid, and verify that it is valid, and
        // verify that the first context remains valid (and unchanged).
        assert_eq!(
            Ok(()),
            security_server
                .load_policy(with_additional_domain_policy_bytes.clone())
                .map_err(|e| format!("{:?}", e))
        );
        let additional_type_sid =
            security_server.security_context_to_sid(additional_type_context.into()).unwrap();
        assert_eq!(
            allowed_type_sid,
            security_server.security_context_to_sid(allowed_type_context.into()).unwrap()
        );

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // "allowed_t" is allowed the process getsched capability to "unlabeled_t" - but since
        // the currently-loaded policy defines "additional_t", the SID for "additional_t" does
        // not get treated as effectively unlabeled, and these permission checks are denied.
        assert!(
            !permission_check
                .has_permission(additional_type_sid, allowed_type_sid, ProcessPermission::GetSched)
                .granted
        );
        assert!(
            !permission_check
                .has_permission(additional_type_sid, allowed_type_sid, ProcessPermission::SetSched)
                .granted
        );
        assert!(
            !permission_check
                .has_permission(allowed_type_sid, additional_type_sid, ProcessPermission::GetSched)
                .granted
        );
        assert!(
            !permission_check
                .has_permission(allowed_type_sid, additional_type_sid, ProcessPermission::SetSched)
                .granted
        );

        // We now flip back to the policy that does not recognize "additional_t"...
        assert_eq!(
            Ok(()),
            security_server
                .load_policy(with_unlabeled_access_domain_policy_bytes)
                .map_err(|e| format!("{:?}", e))
        );

        // Reuse the cache to check invalidation.
        let permission_check = security_server.as_permission_check(&local_cache);

        // The now-loaded policy allows "allowed_t" the process getsched capability
        // to "unlabeled_t" and since the now-loaded policy does not recognize "additional_t",
        // "allowed_t" is now allowed the process getsched capability to "additional_t".
        assert!(
            permission_check
                .has_permission(allowed_type_sid, additional_type_sid, ProcessPermission::GetSched)
                .granted
        );
        assert!(
            !permission_check
                .has_permission(allowed_type_sid, additional_type_sid, ProcessPermission::SetSched)
                .granted
        );

        // ... and the now-loaded policy also allows "unlabeled_t" the process
        // setsched capability to "allowed_t" and since the now-loaded policy does not recognize
        // "additional_t", "unlabeled_t" is now allowed the process setsched capability to
        // "allowed_t".
        assert!(
            !permission_check
                .has_permission(additional_type_sid, allowed_type_sid, ProcessPermission::GetSched)
                .granted
        );
        assert!(
            permission_check
                .has_permission(additional_type_sid, allowed_type_sid, ProcessPermission::SetSched)
                .granted
        );

        // When "additional_t" is unrecognized, looking up its context string returns
        // the effective (unlabeled) context.
        let unlabeled_context =
            security_server.sid_to_security_context(InitialSid::Unlabeled.into()).unwrap();
        assert_eq!(
            unlabeled_context,
            security_server.sid_to_security_context(additional_type_sid).unwrap()
        );

        // ... but if we flip forward to the policy that recognizes "additional_t", then we see
        // the serialization succeed and return the original context string.
        assert_eq!(
            Ok(()),
            security_server
                .load_policy(with_additional_domain_policy_bytes)
                .map_err(|e| format!("{:?}", e))
        );
        assert_eq!(
            additional_type_context.to_vec(),
            security_server.sid_to_security_context(additional_type_sid).unwrap()
        );
    }

    #[test]
    fn permission_check_permissive() {
        let security_server = security_server_with_tests_policy();
        security_server.set_enforcing(false);
        assert!(!security_server.is_enforcing());

        let sid =
            security_server.security_context_to_sid("user0:object_r:type0:s0".into()).unwrap();
        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Test policy grants "type0" the process-fork permission to itself.
        // Since the permission is granted by policy, the check will not be audit logged.
        assert_eq!(
            permission_check.has_permission(sid, sid, ProcessPermission::Fork),
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );

        // Test policy does not grant "type0" the process-getrlimit permission to itself, but
        // the security server is configured to be permissive. Because the permission was not
        // granted by the policy, the check will be audit logged.
        let result = permission_check.has_permission(sid, sid, ProcessPermission::GetRlimit);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetRlimit.as_access_vector(),
                permissive: true,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Test policy is built with "deny unknown" behaviour, and has no "blk_file" class defined.
        // This permission should be treated like a defined permission that is not allowed to the
        // source, and both allowed and audited here.
        let result = permission_check.has_permission(
            sid,
            sid,
            CommonFsNodePermission::GetAttr.for_class(FileClass::BlkFile),
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: CommonFsNodePermission::GetAttr
                    .for_class(FileClass::BlkFile)
                    .as_access_vector(),
                permissive: true,
                todo_bug: None
            }
        );
        assert!(result.permit());
    }

    #[test]
    fn permission_check_enforcing() {
        let security_server = security_server_with_tests_policy();
        security_server.set_enforcing(true);
        assert!(security_server.is_enforcing());

        let sid =
            security_server.security_context_to_sid("user0:object_r:type0:s0".into()).unwrap();
        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Test policy grants "type0" the process-fork permission to itself.
        let result = permission_check.has_permission(sid, sid, ProcessPermission::Fork);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Test policy does not grant "type0" the process-getrlimit permission to itself.
        // Permission denials are audit logged in enforcing mode.
        let result = permission_check.has_permission(sid, sid, ProcessPermission::GetRlimit);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetRlimit.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Test policy is built with "deny unknown" behaviour, and has no "blk_file" class defined.
        // This permission should therefore be denied, and the denial audited.
        let result = permission_check.has_permission(
            sid,
            sid,
            CommonFsNodePermission::GetAttr.for_class(FileClass::BlkFile),
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: CommonFsNodePermission::GetAttr
                    .for_class(FileClass::BlkFile)
                    .as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
    }

    #[test]
    fn permissive_domain() {
        let security_server = security_server_with_tests_policy();
        security_server.set_enforcing(true);
        assert!(security_server.is_enforcing());

        let permissive_sid = security_server
            .security_context_to_sid("user0:object_r:permissive_t:s0".into())
            .unwrap();
        let non_permissive_sid = security_server
            .security_context_to_sid("user0:object_r:non_permissive_t:s0".into())
            .unwrap();

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Test policy grants process-getsched permission to both of the test domains.
        let result = permission_check.has_permission(
            permissive_sid,
            permissive_sid,
            ProcessPermission::GetSched,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: true,
                todo_bug: None
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(
            non_permissive_sid,
            non_permissive_sid,
            ProcessPermission::GetSched,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Test policy does not grant process-getsched permission to the test domains on one another.
        // The permissive domain will be granted the permission, since it is marked permissive.
        let result = permission_check.has_permission(
            permissive_sid,
            non_permissive_sid,
            ProcessPermission::GetSched,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetSched.as_access_vector(),
                permissive: true,
                todo_bug: None
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(
            non_permissive_sid,
            permissive_sid,
            ProcessPermission::GetSched,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetSched.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Test policy has "deny unknown" behaviour and does not define the "blk_file" class, so
        // access to a permission on it will depend on whether the source is permissive.
        // The target domain is irrelevant, since the class/permission do not exist, so the non-
        // permissive SID is used for both checks.
        let result = permission_check.has_permission(
            permissive_sid,
            non_permissive_sid,
            CommonFsNodePermission::GetAttr.for_class(FileClass::BlkFile),
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: CommonFsNodePermission::GetAttr
                    .for_class(FileClass::BlkFile)
                    .as_access_vector(),
                permissive: true,
                todo_bug: None
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(
            non_permissive_sid,
            non_permissive_sid,
            CommonFsNodePermission::GetAttr.for_class(FileClass::BlkFile),
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: CommonFsNodePermission::GetAttr
                    .for_class(FileClass::BlkFile)
                    .as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
    }

    #[test]
    fn auditallow_and_dontaudit() {
        let security_server = security_server_with_tests_policy();
        security_server.set_enforcing(true);
        assert!(security_server.is_enforcing());

        let audit_sid = security_server
            .security_context_to_sid("user0:object_r:test_audit_t:s0".into())
            .unwrap();

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Test policy grants the domain self-fork permission, and marks it audit-allow.
        let result = permission_check.has_permission(audit_sid, audit_sid, ProcessPermission::Fork);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: ProcessPermission::Fork.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Self-setsched permission is granted, and marked dont-audit, which takes no effect.
        let result =
            permission_check.has_permission(audit_sid, audit_sid, ProcessPermission::SetSched);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Self-getsched permission is denied, but marked dont-audit.
        let result =
            permission_check.has_permission(audit_sid, audit_sid, ProcessPermission::GetSched);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Self-getpgid permission is denied, with neither audit-allow nor dont-audit.
        let result =
            permission_check.has_permission(audit_sid, audit_sid, ProcessPermission::GetPgid);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetPgid.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
    }

    #[test]
    fn auditallow_and_dontaudit_permission_sets() {
        // Pre-register with RCU so `RcuReadScope` takes the lock-free fast path instead of
        // allocating in `fuchsia_rseq` (`free_list` growth on unregister in any build, or lock-cycle
        // edge tracking while `insert_miss` holds the cache reset lock).
        let _rcu_registration = fuchsia_rcu::register_thread();
        let security_server = security_server_with_tests_policy();
        security_server.set_enforcing(true);
        assert!(security_server.is_enforcing());

        let audit_sid = security_server
            .security_context_to_sid("user0:object_r:test_audit_t:s0".into())
            .unwrap();

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Self-fork (audit-allow) and self-setsched (dont-audit) are granted, and only the
        // audit-allow permission is audited.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permissions(
                audit_sid,
                audit_sid,
                ProcessPermission::Fork | ProcessPermission::SetSched,
            )
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: ProcessPermission::Fork.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Self-getpgid is denied, so the set is denied, and only the denied permission is audited.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permissions(
                audit_sid,
                audit_sid,
                ProcessPermission::Fork | ProcessPermission::GetPgid,
            )
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetPgid.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Self-getsched and self-getpgid are both denied, but only the latter is audited, since
        // self-getsched is dont-audit.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permissions(
                audit_sid,
                audit_sid,
                ProcessPermission::GetSched | ProcessPermission::GetPgid,
            )
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetPgid.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Self-getsched is denied, but dont-audit, so the denial of the set is not audited.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permissions(
                audit_sid,
                audit_sid,
                ProcessPermission::SetSched | ProcessPermission::GetSched,
            )
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
    }

    #[test]
    fn access_checks_with_exceptions_config() {
        // Pre-register with RCU so `RcuReadScope` takes the lock-free fast path instead of
        // allocating in `fuchsia_rseq` (`free_list` growth on unregister in any build, or lock-cycle
        // edge tracking while `insert_miss` holds the cache reset lock).
        let _rcu_registration = fuchsia_rcu::register_thread();
        const EXCEPTIONS_CONFIG: &[&str] = &[
            // These statement should all be resolved.
            "todo_deny b/001 test_exception_source_t test_exception_target_t file",
            "todo_deny b/002 test_exception_other_t test_exception_target_t chr_file",
            "todo_deny b/003 test_exception_source_t test_exception_other_t anon_inode",
            "todo_deny b/004 test_exception_permissive_t test_exception_target_t file",
            "todo_permissive b/005 test_exception_todo_permissive_t",
            // These statements should not be resolved.
            "todo_deny b/101 test_undefined_source_t test_exception_target_t file",
            "todo_deny b/102 test_exception_source_t test_undefined_target_t file",
            "todo_permissive b/103 test_undefined_source_t",
        ];
        let exceptions_config = EXCEPTIONS_CONFIG.iter().map(|x| String::from(*x)).collect();
        let security_server = SecurityServer::new(String::new(), exceptions_config);
        security_server.set_enforcing(true);

        const EXCEPTIONS_POLICY: &[u8] =
            include_bytes!("../testdata/policies/prebuilt/exceptions_config_policy");
        assert!(security_server.load_policy(EXCEPTIONS_POLICY.into()).is_ok());

        let source_sid = security_server
            .security_context_to_sid("test_exception_u:object_r:test_exception_source_t:s0".into())
            .unwrap();
        let target_sid = security_server
            .security_context_to_sid("test_exception_u:object_r:test_exception_target_t:s0".into())
            .unwrap();
        let other_sid = security_server
            .security_context_to_sid("test_exception_u:object_r:test_exception_other_t:s0".into())
            .unwrap();
        let permissive_sid = security_server
            .security_context_to_sid(
                "test_exception_u:object_r:test_exception_permissive_t:s0".into(),
            )
            .unwrap();
        let unmatched_sid = security_server
            .security_context_to_sid(
                "test_exception_u:object_r:test_exception_unmatched_t:s0".into(),
            )
            .unwrap();
        let todo_permissive_sid = security_server
            .security_context_to_sid(
                "test_exception_u:object_r:test_exception_todo_permissive_t:s0".into(),
            )
            .unwrap();

        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Source SID has no "process" permissions to target SID, and no exceptions.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permission(source_sid, target_sid, ProcessPermission::GetPgid)
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetPgid.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Source SID has no "file:entrypoint" permission to target SID, but there is an exception defined.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permission(source_sid, target_sid, FilePermission::Entrypoint)
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(1).unwrap())
            }
        );
        assert!(result.permit());

        // Source SID has "file:execute_no_trans" permission to target SID.
        let result = crate::assert_no_alloc(|| {
            permission_check.has_permission(source_sid, target_sid, FilePermission::ExecuteNoTrans)
        });
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None,
            }
        );
        assert!(result.permit());

        // Source SID has only one of the requested "file" permissions to target SID. The exception
        // applies to the denied permission, which is the only one audited.
        let result = permission_check.has_permissions(
            source_sid,
            target_sid,
            FilePermission::Entrypoint | FilePermission::ExecuteNoTrans,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(1).unwrap())
            }
        );
        assert!(result.permit());

        // Other SID has no "file:entrypoint" permissions to target SID, and the exception does not match "file" class.
        let result =
            permission_check.has_permission(other_sid, target_sid, FilePermission::Entrypoint);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Other SID has no "chr_file" permissions to target SID, but there is an exception defined.
        let result = permission_check.has_permission(
            other_sid,
            target_sid,
            CommonFsNodePermission::Read.for_class(FileClass::ChrFile),
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: CommonFsNodePermission::Read
                    .for_class(FileClass::ChrFile)
                    .as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(2).unwrap())
            }
        );
        assert!(result.permit());

        // Source SID has no "file:entrypoint" permissions to unmatched SID, and no exception is defined.
        let result =
            permission_check.has_permission(source_sid, unmatched_sid, FilePermission::Entrypoint);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Unmatched SID has no "file:entrypoint" permissions to target SID, and no exception is defined.
        let result =
            permission_check.has_permission(unmatched_sid, target_sid, FilePermission::Entrypoint);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Todo-deny exceptions are processed before the permissive bit is handled.
        let result =
            permission_check.has_permission(permissive_sid, target_sid, FilePermission::Entrypoint);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: true,
                todo_bug: Some(NonZeroU32::new(4).unwrap())
            }
        );
        assert!(result.permit());

        // Todo-permissive SID is not granted any permissions, so all permissions should be granted,
        // to all target domains and classes, and all grants should be associated with the bug.
        let result = permission_check.has_permission(
            todo_permissive_sid,
            target_sid,
            FilePermission::Entrypoint,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(5).unwrap())
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(
            todo_permissive_sid,
            todo_permissive_sid,
            FilePermission::Entrypoint,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(5).unwrap())
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(
            todo_permissive_sid,
            target_sid,
            FilePermission::Entrypoint,
        );
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: FilePermission::Entrypoint.as_access_vector(),
                permissive: false,
                todo_bug: Some(NonZeroU32::new(5).unwrap())
            }
        );
        assert!(result.permit());
    }

    #[test]
    fn handle_unknown() {
        let security_server = security_server_with_tests_policy();

        let sid = security_server
            .security_context_to_sid("user0:object_r:type0:s0".into())
            .expect("Resolve Context to SID");

        // Load a policy that is missing some elements, and marked handle_unknown=reject.
        // The policy should be rejected, since not all classes/permissions are defined.
        // Rejecting policy is not controlled by permissive vs enforcing.
        const REJECT_POLICY: &[u8] =
            include_bytes!("../testdata/policies/prebuilt/handle_unknown_policy-reject");
        assert!(security_server.load_policy(REJECT_POLICY.to_vec()).is_err());

        security_server.set_enforcing(true);

        // Load a policy that is missing some elements, and marked handle_unknown=deny.
        const DENY_POLICY: &[u8] =
            include_bytes!("../testdata/policies/prebuilt/handle_unknown_policy-deny");
        assert!(security_server.load_policy(DENY_POLICY.to_vec()).is_ok());
        let local_cache = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache);

        // Check against undefined classes or permissions should deny access and audit.
        let result = permission_check.has_permission(sid, sid, ProcessPermission::GetSched);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: ProcessPermission::GetSched.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
        let result = permission_check.has_permission(sid, sid, DirPermission::AddName);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: DirPermission::AddName.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Check that permissions that are defined are unaffected by handle-unknown.
        let result = permission_check.has_permission(sid, sid, DirPermission::Search);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(sid, sid, DirPermission::Reparent);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: DirPermission::Reparent.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());

        // Load a policy that is missing some elements, and marked handle_unknown=allow.
        const ALLOW_POLICY: &[u8] =
            include_bytes!("../testdata/policies/prebuilt/handle_unknown_policy-allow");
        assert!(security_server.load_policy(ALLOW_POLICY.to_vec()).is_ok());
        let local_cache2 = Default::default();
        let permission_check = security_server.as_permission_check(&local_cache2);

        // Check against undefined classes or permissions should grant access without audit.
        let result = permission_check.has_permission(sid, sid, ProcessPermission::GetSched);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());
        let result = permission_check.has_permission(sid, sid, DirPermission::AddName);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        // Check that permissions that are defined are unaffected by handle-unknown.
        let result = permission_check.has_permission(sid, sid, DirPermission::Search);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: true,
                audit: AccessVector::NONE,
                permissive: false,
                todo_bug: None
            }
        );
        assert!(result.permit());

        let result = permission_check.has_permission(sid, sid, DirPermission::Reparent);
        assert_eq!(
            result,
            PermissionCheckResult {
                granted: false,
                audit: DirPermission::Reparent.as_access_vector(),
                permissive: false,
                todo_bug: None
            }
        );
        assert!(!result.permit());
    }

    #[test]
    fn hash_stats() {
        let security_server = SecurityServer::new_default();
        assert_eq!(security_server.sid_table_hash_stats(), HashStats::default());
        let initial_avc_stats = security_server.avc_hash_stats();
        assert_eq!(initial_avc_stats.entries, 0);
        assert_eq!(initial_avc_stats.buckets_used, 0);
        assert_eq!(initial_avc_stats.longest_chain, 0);
        assert!(initial_avc_stats.total_buckets > 0);

        security_server.load_policy(TESTS_BINARY_POLICY.to_vec()).expect("load policy");
        assert_eq!(security_server.sid_table_hash_stats().entries, 0);

        let sid = security_server
            .security_context_to_sid(b"user0:object_r:type0:s0:c0".into())
            .expect("resolve sid");
        let sid_stats = security_server.sid_table_hash_stats();
        assert_eq!(sid_stats.entries, 1);
        assert_eq!(sid_stats.buckets_used, 1);
        assert_eq!(sid_stats.longest_chain, 1);
        assert!(sid_stats.total_buckets > 0);

        let local_cache = PerThreadCache::default();
        let permission_check = security_server.as_permission_check(&local_cache);
        let _ = permission_check.has_permission(sid, sid, ProcessPermission::Fork);
        let avc_stats = security_server.avc_hash_stats();
        assert_eq!(avc_stats.entries, 1);
        assert_eq!(avc_stats.buckets_used, 1);
        assert_eq!(avc_stats.longest_chain, 1);
    }

    #[test]
    fn genfscon_wildcard_resolves_filesystem_labels() {
        let policy_bytes = include_bytes!("../testdata/policies/prebuilt/genfscon_wildcard_policy");
        let security_server = SecurityServer::new_default();
        security_server.load_policy(policy_bytes.to_vec()).expect("load wildcard policy");
        assert!(security_server.is_policycap_enabled(PolicyCap::GenfsSeclabelWildcard));

        // Base-policy filesystems whose `/` rules are compiled to `/*` must still resolve as
        // `GenFsCon`, not fall back to `None`/`Unlabeled`.
        for (fs_type, expected_ctx) in [
            ("proc", b"system_u:object_r:unconfined_t:s0".as_slice()),
            ("sysfs", b"system_u:object_r:unconfined_t:s0".as_slice()),
            ("selinuxfs", b"system_u:object_r:selinuxfs_t:s0".as_slice()),
            ("fs_wc", b"system_u:object_r:fs_wc_root_t:s0".as_slice()),
        ] {
            let fs_label = security_server
                .resolve_fs_label(fs_type.into(), &FileSystemMountOptions::default())
                .expect("resolve fs label");
            assert!(
                matches!(fs_label.scheme, FileSystemLabelingScheme::GenFsCon { .. }),
                "expected GenFsCon scheme for {fs_type}, got {:?}",
                fs_label.scheme
            );
            assert_eq!(
                security_server.sid_to_security_context(fs_label.sid).as_deref(),
                Some(expected_ctx),
                "unexpected root label for {fs_type}"
            );
        }

        let sid = security_server
            .genfscon_label_for_fs_and_path(
                "fs_wc".into(),
                "/typed/mynode".into(),
                Some(FileClass::Dir.into()),
            )
            .expect("resolve wildcard genfscon label");
        assert_eq!(
            security_server.sid_to_security_context(sid).as_deref(),
            Some(b"system_u:object_r:fs_wc_typed_dir_t:s0".as_slice())
        );
    }

    #[test]
    fn genfscon_resolve_fs_label_uses_dir_class() {
        let policy_bytes = include_bytes!("../testdata/policies/prebuilt/genfscon_policy");
        let security_server = SecurityServer::new_default();
        security_server.load_policy(policy_bytes.to_vec()).expect("load genfscon policy");
        assert!(!security_server.is_policycap_enabled(PolicyCap::GenfsSeclabelWildcard));

        // When a policy defines both `/ --` and `/ -d`, resolving the filesystem label queries `/`
        // with `FileClass::Dir` and selects the `-d` context.
        let matched_fs_label = security_server
            .resolve_fs_label("fs_root_dir_and_file".into(), &FileSystemMountOptions::default())
            .expect("resolve fs_root_dir_and_file label");
        assert!(
            matches!(matched_fs_label.scheme, FileSystemLabelingScheme::GenFsCon { .. }),
            "expected GenFsCon scheme, got {:?}",
            matched_fs_label.scheme
        );
        assert_eq!(
            security_server.sid_to_security_context(matched_fs_label.sid).as_deref(),
            Some(b"system_u:object_r:fs_root_dir_t:s0".as_slice())
        );

        // Filesystems with `genfscon` rules that don't match `/` with `dir` still use `GenFsCon`
        // labeling, with `InitialSid::Unlabeled` as the superblock label.
        let unmatched_fs_label = security_server
            .resolve_fs_label("fs_root_file_only".into(), &FileSystemMountOptions::default())
            .expect("resolve fs_root_file_only label");
        assert_eq!(unmatched_fs_label.sid, InitialSid::Unlabeled.into());
        assert!(
            matches!(unmatched_fs_label.scheme, FileSystemLabelingScheme::GenFsCon { .. }),
            "expected GenFsCon scheme, got {:?}",
            unmatched_fs_label.scheme
        );

        // Unmatched lookups on `genfscon`-labeled filesystems fall back to `unlabeled`, while
        // matched lookups resolve to the rule's context.
        assert_eq!(
            security_server
                .genfscon_label_for_fs_and_path(
                    "fs_root_file_only".into(),
                    "/".into(),
                    Some(FileClass::Dir.into()),
                )
                .expect("unmatched root dir falls back to unlabeled"),
            InitialSid::Unlabeled.into()
        );
        let file_sid = security_server
            .genfscon_label_for_fs_and_path(
                "fs_root_file_only".into(),
                "/file".into(),
                Some(FileClass::File.into()),
            )
            .expect("matched file rule resolves");
        assert_eq!(
            security_server.sid_to_security_context(file_sid).as_deref(),
            Some(b"system_u:object_r:fs_root_file_t:s0".as_slice())
        );

        // Filesystems without any `genfscon` or `fs_use` rules receive `None` labeling.
        let unknown_label = security_server
            .resolve_fs_label("unknown_fs_type".into(), &FileSystemMountOptions::default())
            .expect("resolve unknown fs label");
        assert_eq!(unknown_label.sid, InitialSid::Unlabeled.into());
        assert_eq!(unknown_label.scheme, FileSystemLabelingScheme::None);
    }
}
