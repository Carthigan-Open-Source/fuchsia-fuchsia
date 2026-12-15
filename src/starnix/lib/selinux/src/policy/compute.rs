// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::rules::{
    AccessRule, ExtendedPermissions, HasRuleKey, RuleKey, RuleKind,
    XPERMS_TYPE_IOCTL_PREFIX_AND_POSTFIXES, XPERMS_TYPE_IOCTL_PREFIXES, XPERMS_TYPE_NLMSG,
    XpermRule, XpermsBitmap,
};
use super::traits::{HasName, HasPolicyId};
use super::{
    AccessDecision, AccessVector, Class, ClassDefault, ClassDefaultRange, ClassId, FsUseType,
    GenfsConPath, MlsRange, OBJECT_R_ROLE_ID, PermissionId, Policy, PolicyCap, RoleId,
    SELINUX_AVD_FLAGS_PERMISSIVE, SecurityContext, TypeId,
};
use crate::{InitialSid, NullessByteStr};
use zerocopy::{Immutable, IntoBytes};

/// Kind of extended permission, corresponding to the base permission that triggers a check of an
/// extended permission.
#[derive(Copy, Clone, Debug, Eq, Hash, PartialEq, IntoBytes, Immutable)]
#[repr(u8)]
pub enum XpermsKind {
    Ioctl,
    Nlmsg,
}

/// Result of an extended permissions calculation between source and target domains for a specific
/// class, kind of extended permissions, and xperm prefix byte.
///
/// Decisions describe which 16-bit xperms are allowed, and whether xperms should be audit-logged
/// when allowed and when denied.
#[derive(Debug, Clone, PartialEq)]
pub struct XpermsAccessDecision {
    pub allow: XpermsBitmap,
    pub auditallow: XpermsBitmap,
    pub auditdeny: XpermsBitmap,
}

impl XpermsAccessDecision {
    #[cfg(test)]
    pub const DENY_ALL: Self = Self::allow(XpermsBitmap::NONE);
    #[cfg(test)]
    pub const ALLOW_ALL: Self = Self::allow(XpermsBitmap::ALL);

    /// Returns an [`XpermsAccessDecision`] with the specified extended permissions to `allow`, and
    /// default audit behaviour.
    pub const fn allow(allow: XpermsBitmap) -> Self {
        Self { allow, auditallow: XpermsBitmap::NONE, auditdeny: XpermsBitmap::ALL }
    }

    /// Returns the bitmap of extended permissions that should be audit-logged given
    /// [`Self::allow`], [`Self::auditallow`], and [`Self::auditdeny`].
    pub fn audit(&self) -> XpermsBitmap {
        (self.allow & self.auditallow) | (!self.allow & self.auditdeny)
    }
}

/// [`SecurityContext`] and [`FsUseType`] derived from an `fs_use_*` line of the policy.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FsUseLabelAndType<'a> {
    pub context: &'a SecurityContext,
    pub use_type: FsUseType,
}

impl Policy {
    /// Returns true if the specified capability is in the policy's enabled capabilities set.
    pub fn has_policycap(&self, policy_cap: PolicyCap) -> bool {
        self.policy_capabilities.contains(policy_cap)
    }

    /// Returns true if `bounded` is bounded by `parent`, directly or transitively.
    pub fn is_bounded_by(&self, bounded: TypeId, parent: TypeId) -> bool {
        let mut current = self.types.get_by_id(bounded).unwrap().bounded_by();
        while let Some(bound_id) = current {
            if bound_id == parent {
                return true;
            }
            current = self.types.get_by_id(bound_id).unwrap().bounded_by();
        }
        false
    }

    /// Returns true if the policy has marked the type/domain for permissive checks.
    #[inline]
    pub fn is_permissive(&self, type_: TypeId) -> bool {
        self.permissive_map.contains(type_)
    }

    /// Returns true if the policy has marked the type/domain as `neveraudit`.
    #[inline]
    pub fn is_neveraudit(&self, type_: TypeId) -> bool {
        self.neveraudit_map.contains(type_)
    }

    /// Returns the [`RoleId`] of the `"object_r"` role within the policy, for use when validating
    /// and computing Security Context fields.
    pub(super) fn object_role(&self) -> RoleId {
        OBJECT_R_ROLE_ID
    }

    /// Resolves the [`SecurityContext`] defined by this policy for the specified [`InitialSid`],
    /// falling back to [`InitialSid::Kernel`] for [`InitialSid::Init`] when the
    /// [`PolicyCap::UserspaceInitialContext`] capability is not enabled.
    pub(super) fn resolve_initial_context(&self, mut id: InitialSid) -> Option<&SecurityContext> {
        if id == InitialSid::Init && !self.has_policycap(PolicyCap::UserspaceInitialContext) {
            id = InitialSid::Kernel;
        }
        self.initial_sids.get_by_id(id)
    }

    /// Returns the [`SecurityContext`] defined by this policy for the specified [`InitialSid`].
    ///
    /// # Panics
    ///
    /// Panics if [`Self::validate`] has not verified that all required initial SIDs are present.
    pub fn initial_context(&self, id: InitialSid) -> &SecurityContext {
        self.resolve_initial_context(id).expect("initial SID must be present in validated policy")
    }

    /// Returns the set of permissions for the given class, including both the explicitly owned
    /// permissions and the inherited ones from common symbols. Each permission is a tuple of the
    /// [`PermissionId`] (in the scope of the given class) and the permission name.
    pub fn find_class_permissions_by_name(
        &self,
        class_name: &str,
    ) -> Result<Vec<(PermissionId, Vec<u8>)>, ()> {
        let class = self.classes.get_by_name(class_name.as_bytes()).ok_or(())?;
        let owned_permissions = class.permissions();

        let mut result: Vec<_> = owned_permissions
            .iter()
            .map(|permission| (permission.id(), permission.name().to_vec()))
            .collect();

        // common_name() is empty when the class doesn't inherit from a CommonSymbol.
        if class.common_name().is_empty() {
            return Ok(result);
        }

        let common_symbol_permissions =
            self.common_symbols.get_by_name(class.common_name()).ok_or(())?.permissions();

        result.extend(
            common_symbol_permissions
                .iter()
                .map(|permission| (permission.id(), permission.name().to_vec())),
        );

        Ok(result)
    }

    /// Returns the [`PermissionId`] of the specified permission for the specified security
    /// [`Class`], looking up the permission in the class's common symbol, if any.
    pub fn find_permission_id_by_name(&self, class: &Class, name: &str) -> Option<PermissionId> {
        let name = name.as_bytes();
        if let Some(permission) = class.permissions().get_by_name(name) {
            return Some(permission.id());
        }
        let common_name = class.common_name();
        if !common_name.is_empty() {
            let common_symbol = self.common_symbols.get_by_name(common_name)?;
            let permission = common_symbol.permissions().get_by_name(name)?;
            return Some(permission.id());
        }
        None
    }

    /// If there is an `fs_use` statement for the given filesystem type, returns the associated
    /// [`SecurityContext`] and [`FsUseType`].
    pub fn fs_use_label_and_type(
        &self,
        fs_type: NullessByteStr<'_>,
    ) -> Option<FsUseLabelAndType<'_>> {
        self.object_contexts
            .fs_uses()
            .iter()
            .find(|fs_use| fs_use.fs_type() == fs_type.as_bytes())
            .map(|fs_use| FsUseLabelAndType {
                context: fs_use.context(),
                use_type: fs_use.behavior(),
            })
    }

    /// Returns an iterator over all `genfscon` [`GenfsConPath`] entries for the given filesystem
    /// type.
    fn genfscon_find_all<'a>(&'a self, fs_type: &[u8]) -> impl Iterator<Item = &'a GenfsConPath> {
        self.generic_fs_contexts
            .iter()
            .filter(move |entry| entry.fs_type() == fs_type)
            .flat_map(|entry| entry.paths().iter())
    }

    /// Returns whether the policy defines any `genfscon` statements for `fs_type`.
    pub fn has_genfscon_for_fs(&self, fs_type: NullessByteStr<'_>) -> bool {
        self.genfscon_find_all(fs_type.as_bytes()).next().is_some()
    }

    /// If there is a `genfscon` statement for the given filesystem type, returns the associated
    /// [`SecurityContext`], taking the `node_path` and optional `class` into account.
    /// Class-unspecified rules match any query `class`, while class-specific rules match only
    /// when `class` specifies that exact [`ClassId`] (so `None` matches only class-unspecified
    /// rules).
    pub fn genfscon_label_for_fs_and_path(
        &self,
        fs_type: NullessByteStr<'_>,
        node_path: NullessByteStr<'_>,
        class: Option<ClassId>,
    ) -> Option<&SecurityContext> {
        // All contexts listed in the policy for the file system type.
        let fs_contexts = self.genfscon_find_all(fs_type.as_bytes());

        // The correct match is the longest matching path among the ones given in the policy file,
        // preferring the first match in binary-policy order among equal-length matches. Without
        // `genfs_seclabel_wildcard`, partial paths are prefix-matched (e.g. "/abc/def" matches
        // "/abc/def/g/h/i" and "/abc/default"). With `genfs_seclabel_wildcard`, partial paths are
        // wildcard-matched against the full node path using `*` (zero or more bytes) and `?` (any
        // single byte); policy compilers append a trailing `*` to preserve prefix semantics.
        let use_wildcard = self.has_policycap(PolicyCap::GenfsSeclabelWildcard);
        let node_path_bytes = node_path.as_bytes();
        let mut result: Option<&GenfsConPath> = None;
        for fs_context in fs_contexts {
            // Class-unspecified rules match any query class; class-specific rules match only when
            // the query specifies the same class.
            let class_matches = fs_context.class().is_none_or(|other| Some(other) == class);
            if !class_matches {
                continue;
            }

            if result.is_none_or(|c| c.partial_path().len() < fs_context.partial_path().len()) {
                let matches = if use_wildcard {
                    wildcard_match(fs_context.partial_path(), node_path_bytes)
                } else {
                    node_path_bytes.starts_with(fs_context.partial_path())
                };
                if matches {
                    // The path matches, and it's the longest matching rule so far.
                    result = Some(fs_context);
                }
            }
        }

        // The returned SecurityContext must be valid with respect to the policy, since otherwise
        // we'd have rejected the policy load.
        Some(result?.context())
    }

    /// Returns the [`SecurityContext`] that should be applied to a newly created SELinux object
    /// according to `source` and `target`, as well as the new object's `class` and `name`.
    ///
    /// Computation follows the "create" algorithm for labeling newly created objects:
    /// - user is taken from the `source` by default, or `target` if specified by policy.
    /// - role, type and range are taken from the matching transition rules, if any.
    /// - role, type and range fall-back to the `source` or `target` values according to policy.
    ///
    /// Callers pass an empty slice (`&[]`) for `name` to express nameless transitions.
    /// When a non-empty `name` is provided, filename transition rules are checked first.
    /// If no transitions apply, and the policy does not explicitly specify defaults then the
    /// role, type and range values have defaults chosen based on the `class`:
    /// - For "process", and socket-like classes, role, type and range are taken from the `source`.
    /// - Otherwise role is "object_r", type is taken from `target` and range is set to the low
    ///   level of the `source` range.
    pub fn compute_create_context(
        &self,
        source: &SecurityContext,
        target: &SecurityContext,
        class: Option<&Class>,
        name: &[u8],
    ) -> SecurityContext {
        let override_type = if !name.is_empty() {
            class.and_then(|class| {
                self.filename_transitions.compute_filename_transition(
                    source.type_(),
                    target.type_(),
                    class.id(),
                    name,
                )
            })
        } else {
            None
        };
        self.compute_create_context_internal(source, target, class, override_type)
    }

    /// Internal implementation used by [`Self::compute_create_context`] to implement the policy
    /// transition calculations. If `override_type` is specified then the supplied value will be
    /// applied rather than a value being calculated based on the policy; this is used by
    /// [`Self::compute_create_context`] when a filename transition matches to shortcut the default
    /// `type_transition` lookup.
    fn compute_create_context_internal(
        &self,
        source: &SecurityContext,
        target: &SecurityContext,
        class: Option<&Class>,
        override_type: Option<TypeId>,
    ) -> SecurityContext {
        let Some(class) = class else {
            // If the class is not defined in the policy then there can be no transitions, nor
            // class-defined choice of defaults, so default to the non-process-or-socket behaviour.
            return SecurityContext::new(
                source.user(),
                self.object_role(),
                target.type_(),
                MlsRange::new(source.mls_range().low().clone(), /* high = */ None),
            );
        };

        let is_process_or_socket = class.name() == b"process" || class.common_name() == b"socket";
        let (unspecified_role, unspecified_type) = if is_process_or_socket {
            (source.role(), source.type_())
        } else {
            (self.object_role(), target.type_())
        };
        let defaults = class.defaults();

        let user = match defaults.user() {
            ClassDefault::Source => source.user(),
            ClassDefault::Target => target.user(),
            ClassDefault::Unspecified => source.user(),
        };

        let role = match self.role_transition_new_role(source.role(), target.type_(), class) {
            Some(new_role) => new_role,
            None => match defaults.role() {
                ClassDefault::Source => source.role(),
                ClassDefault::Target => target.role(),
                ClassDefault::Unspecified => unspecified_role,
            },
        };

        let type_ = override_type.unwrap_or_else(|| {
            let key = RuleKey::new(source.type_(), target.type_(), class.id());
            let transition = self
                .access_vector_rules
                .find_type_rules(source.type_(), target.type_(), class.id())
                .find(|rule| rule.kind() == RuleKind::TypeTransition)
                .or_else(|| {
                    self.conditional_nodes
                        .iter()
                        .flat_map(|node| node.active_rules().type_rules())
                        .find(|rule| rule.kind() == RuleKind::TypeTransition && rule.key() == key)
                })
                .map(|rule| rule.new_type());
            match transition {
                Some(new_type) => new_type,
                None => match defaults.type_() {
                    ClassDefault::Source => source.type_(),
                    ClassDefault::Target => target.type_(),
                    ClassDefault::Unspecified => unspecified_type,
                },
            }
        });

        let (source_range, target_range) = (source.mls_range(), target.mls_range());
        let mls_range = match self.range_transition_new_range(source.type_(), target.type_(), class)
        {
            Some(mls_range) => mls_range,
            None => match defaults.range() {
                ClassDefaultRange::SourceLow => {
                    MlsRange::new(source_range.low().clone(), /* high = */ None)
                }
                ClassDefaultRange::SourceHigh => {
                    MlsRange::new(source_range.effective_high().clone(), /* high = */ None)
                }
                ClassDefaultRange::SourceLowHigh => source_range.clone(),
                ClassDefaultRange::TargetLow => {
                    MlsRange::new(target_range.low().clone(), /* high = */ None)
                }
                ClassDefaultRange::TargetHigh => {
                    MlsRange::new(target_range.effective_high().clone(), /* high = */ None)
                }
                ClassDefaultRange::TargetLowHigh => target_range.clone(),
                ClassDefaultRange::Unspecified => {
                    if is_process_or_socket {
                        source_range.clone()
                    } else {
                        MlsRange::new(source_range.low().clone(), /* high = */ None)
                    }
                }
                ClassDefaultRange::Glblub => source_range.glblub(target_range),
            },
        };

        SecurityContext::new(user, role, type_, mls_range)
    }

    /// Computes the access granted to `source` on `target`, for the specified `class`. The result
    /// is a set of access vectors with bits set for each `class` permission, describing which
    /// permissions are allowed, and which should have access checks audit-logged when denied, or
    /// allowed.
    ///
    /// An [`AccessDecision`] is accumulated, starting from no permissions to be granted,
    /// nor audit-logged if allowed, and all permissions to be audit-logged if denied.
    /// Permissions that are explicitly `allow`ed, but that are subject to unsatisfied
    /// constraints, are removed from the allowed set. If `source` is bounded by a parent type,
    /// the allowed permissions are further intersected with those granted to the parent.
    pub fn compute_access_decision(
        &self,
        source: &SecurityContext,
        target: &SecurityContext,
        class: &Class,
    ) -> AccessDecision {
        let mut access_decision =
            self.compute_explicitly_allowed(source.type_(), target.type_(), class);
        access_decision.allow -= self.compute_denied_by_constraints(source, target, class);

        // If `source` is bounded by a `parent` type then bound the allowed permissions to those
        // granted to the parent on `target` (or on `target`'s parent type, if `target` is also
        // bounded).
        if let Some(parent_source_type) = self.types.get_by_id(source.type_()).unwrap().bounded_by()
        {
            let parent_source = SecurityContext::new(
                source.user(),
                source.role(),
                parent_source_type,
                source.mls_range().clone(),
            );
            let parent_target_type = self
                .types
                .get_by_id(target.type_())
                .unwrap()
                .bounded_by()
                .unwrap_or_else(|| target.type_());
            let parent_target = SecurityContext::new(
                target.user(),
                target.role(),
                parent_target_type,
                target.mls_range().clone(),
            );
            let parent_decision =
                self.compute_access_decision(&parent_source, &parent_target, class);
            access_decision.allow &= parent_decision.allow;
        }

        access_decision
    }

    /// Computes the access granted to `source` on `target`, for the specified `class`. The result
    /// is a set of access vectors with bits set for each `class` permission, describing which
    /// permissions are explicitly allowed, and which should have access checks audit-logged when
    /// denied, or allowed.
    pub(super) fn compute_explicitly_allowed(
        &self,
        source: TypeId,
        target: TypeId,
        class: &Class,
    ) -> AccessDecision {
        let mut computed_access_vector = AccessVector::NONE;
        let mut computed_audit_allow = AccessVector::NONE;
        let mut computed_audit_deny = AccessVector::ALL;

        let source_attributes = &self.type_attribute_maps[source];
        let target_attributes = &self.type_attribute_maps[target];

        let mut apply_rule = |rule: &AccessRule| match rule.kind() {
            RuleKind::Allow => computed_access_vector |= rule.access_vector(),
            RuleKind::AuditAllow => computed_audit_allow |= rule.access_vector(),
            RuleKind::DontAudit => computed_audit_deny &= rule.access_vector(),
            _ => {}
        };

        for source in source_attributes.iter() {
            for target in target_attributes.iter() {
                for rule in self.access_vector_rules.find_av_rules(source, target, class.id()) {
                    apply_rule(rule);
                }
            }
        }
        // Conditional branches typically contain only a small number of rules and binary policies
        // do not guarantee that rules sharing a key in a conditional list are contiguous, so scan
        // active conditional rules linearly rather than indexing them.
        for node in self.conditional_nodes.as_ref() {
            for rule in node.active_rules().av_rules() {
                if rule.key().matches(source_attributes, target_attributes, class.id()) {
                    apply_rule(rule);
                }
            }
        }

        if self.is_neveraudit(source) {
            computed_audit_allow = AccessVector::NONE;
            computed_audit_deny = AccessVector::NONE;
        }

        let mut flags = 0;
        if self.is_permissive(source) {
            flags |= SELINUX_AVD_FLAGS_PERMISSIVE;
        }
        AccessDecision {
            allow: computed_access_vector,
            auditallow: computed_audit_allow,
            auditdeny: computed_audit_deny,
            flags,
        }
    }

    /// Permissions are denied if they match at least one unsatisfied constraint.
    fn compute_denied_by_constraints(
        &self,
        source: &SecurityContext,
        target: &SecurityContext,
        class: &Class,
    ) -> AccessVector {
        let mut denied = AccessVector::NONE;
        for constraint in class.constraints() {
            if !constraint.evaluate(source, target, /* task = */ None, &self.roles) {
                denied |= constraint.access_vector();
            }
        }
        denied
    }

    /// Returns whether transitioning an object of `class` from `old` to `new` by `task` satisfies
    /// all `validatetrans` and `mlsvalidatetrans` constraints on `class`.
    pub fn validate_transition(
        &self,
        old: &SecurityContext,
        new: &SecurityContext,
        task: &SecurityContext,
        class: &Class,
    ) -> bool {
        class
            .validate_transitions()
            .iter()
            .all(|constraint| constraint.evaluate(old, new, Some(task), &self.roles))
    }

    /// Computes the access decision for a set of extended permissions of a given `kind` and with a
    /// given `prefix` byte, for a particular `source` and `target` context and `class`.
    ///
    /// Extended permission bitmaps are evaluated directly for `(source, target)` without applying
    /// `typebounds` filtering; only the base permission check (`ioctl` / `nlmsg`) performed by
    /// [`Self::compute_access_decision`] is bounded.
    pub fn compute_xperms_access_decision(
        &self,
        kind: XpermsKind,
        source: &SecurityContext,
        target: &SecurityContext,
        class: &Class,
        prefix: u8,
    ) -> XpermsAccessDecision {
        let mut explicit_allow: Option<XpermsBitmap> = None;
        let mut auditallow = XpermsBitmap::NONE;
        let mut auditdeny = XpermsBitmap::ALL;

        let xperms_types = match kind {
            XpermsKind::Ioctl => {
                [XPERMS_TYPE_IOCTL_PREFIX_AND_POSTFIXES, XPERMS_TYPE_IOCTL_PREFIXES].as_slice()
            }
            XpermsKind::Nlmsg => [XPERMS_TYPE_NLMSG].as_slice(),
        };
        let bitmap_if_prefix_matches = |prefix: u8, xperms: &ExtendedPermissions| match kind {
            XpermsKind::Ioctl => match xperms.xperms_type() {
                XPERMS_TYPE_IOCTL_PREFIX_AND_POSTFIXES => {
                    (xperms.xperms_optional_prefix() == prefix).then_some(*xperms.xperms_bitmap())
                }
                XPERMS_TYPE_IOCTL_PREFIXES => {
                    xperms.xperms_bitmap().contains(prefix).then_some(XpermsBitmap::ALL)
                }
                _ => None,
            },
            XpermsKind::Nlmsg => match xperms.xperms_type() {
                XPERMS_TYPE_NLMSG => {
                    (xperms.xperms_optional_prefix() == prefix).then_some(*xperms.xperms_bitmap())
                }
                _ => None,
            },
        };

        let source_attributes = &self.type_attribute_maps[source.type_()];
        let target_attributes = &self.type_attribute_maps[target.type_()];

        let mut apply_rule = |rule: &XpermRule| {
            let xperms = rule.extended_permissions();
            if rule.kind() == RuleKind::AllowXperm && xperms_types.contains(&xperms.xperms_type()) {
                explicit_allow.get_or_insert(XpermsBitmap::NONE);
            }

            if let Some(xperms_bitmap) = bitmap_if_prefix_matches(prefix, xperms) {
                match rule.kind() {
                    RuleKind::AllowXperm => {
                        (*explicit_allow.get_or_insert(XpermsBitmap::NONE)) |= xperms_bitmap;
                    }
                    RuleKind::AuditAllowXperm => auditallow |= xperms_bitmap,
                    RuleKind::DontAuditXperm => auditdeny -= xperms_bitmap,
                    _ => {}
                }
            }
        };

        for source in source_attributes.iter() {
            for target in target_attributes.iter() {
                for rule in self.access_vector_rules.find_xperm_rules(source, target, class.id()) {
                    apply_rule(rule);
                }
            }
        }
        for node in self.conditional_nodes.as_ref() {
            for rule in node.active_rules().xperm_rules() {
                if rule.key().matches(source_attributes, target_attributes, class.id()) {
                    apply_rule(rule);
                }
            }
        }
        if self.is_neveraudit(source.type_()) {
            auditallow = XpermsBitmap::NONE;
            auditdeny = XpermsBitmap::NONE;
        }
        let allow = explicit_allow.unwrap_or(XpermsBitmap::ALL);
        XpermsAccessDecision { allow, auditallow, auditdeny }
    }

    fn role_transition_new_role(
        &self,
        current_role: RoleId,
        type_: TypeId,
        class: &Class,
    ) -> Option<RoleId> {
        self.role_transitions
            .iter()
            .find(|role_transition| {
                role_transition.current_role() == current_role
                    && role_transition.type_() == type_
                    && role_transition.class() == class.id()
            })
            .map(|x| x.new_role())
    }

    /// Returns whether a transition from `source` to `new` is explicitly authorized by a role allow
    /// rule (`allow <source> <new>;`).
    pub fn role_transition_is_explicitly_allowed(&self, source: RoleId, new: RoleId) -> bool {
        self.role_allowlist
            .iter()
            .any(|role_allow| role_allow.source_role() == source && role_allow.new_role() == new)
    }

    fn range_transition_new_range(
        &self,
        source: TypeId,
        target: TypeId,
        class: &Class,
    ) -> Option<MlsRange> {
        for range_transition in self.range_transitions.iter() {
            if range_transition.source_type() == source
                && range_transition.target_type() == target
                && range_transition.target_class() == class.id()
            {
                return Some(range_transition.mls_range().clone());
            }
        }

        None
    }
}

/// Matches `text` against a `genfscon` wildcard `pattern`, where `*` matches zero or more bytes
/// (including `/`) and `?` matches any single byte. All other bytes are matched literally.
///
/// Uses an iterative two-pointer algorithm in O(1) space and O(pattern.len() * text.len())
/// worst-case time, avoiding recursion and exponential backtracking.
fn wildcard_match(pattern: &[u8], text: &[u8]) -> bool {
    let mut pattern_idx = 0;
    let mut text_idx = 0;
    // Stores `(next_pattern_idx, star_text_idx)` for the most recently encountered `*`.
    let mut last_star: Option<(usize, usize)> = None;

    while text_idx < text.len() {
        match pattern.get(pattern_idx) {
            Some(&b'*') => {
                // Fast path: a trailing `*` matches the remainder of `text`.
                if pattern_idx + 1 == pattern.len() {
                    return true;
                }
                pattern_idx += 1;
                last_star = Some((pattern_idx, text_idx));
            }
            Some(&b) if b == b'?' || b == text[text_idx] => {
                pattern_idx += 1;
                text_idx += 1;
            }
            _ => {
                let Some((next_pattern_idx, star_text_idx)) = last_star else {
                    return false;
                };
                let next_text_idx = star_text_idx + 1;
                last_star = Some((next_pattern_idx, next_text_idx));
                pattern_idx = next_pattern_idx;
                text_idx = next_text_idx;
            }
        }
    }

    pattern[pattern_idx..].iter().all(|&b| b == b'*')
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::metadata::PolicyVersion;
    use crate::policy::parser::{PolicyCursor, PolicyWriter};
    use crate::policy::traits::{Parse, Serialize, Validate};
    use crate::policy::types::{Type, TypeKind, Types};
    use std::num::NonZeroU16;

    #[test]
    fn test_is_bounded_by_single_and_multi_hop() {
        let mut policy =
            Policy::parse(include_bytes!("../../testdata/policies/prebuilt/minimal_policy"))
                .unwrap();

        let a_id = TypeId::new(NonZeroU16::new(1).unwrap());
        let b_id = TypeId::new(NonZeroU16::new(2).unwrap());
        let c_id = TypeId::new(NonZeroU16::new(3).unwrap());
        let d_id = TypeId::new(NonZeroU16::new(4).unwrap());

        // Construct hierarchy: C -> B -> A, and unrelated D.
        let mut bytes = Vec::new();
        let mut writer = PolicyWriter::new(PolicyVersion::V33, &mut bytes);
        4u32.serialize(&mut writer).unwrap();
        4u32.serialize(&mut writer).unwrap();
        for (id, name, bounds) in [
            (a_id, b"a_t".as_slice(), None),
            (b_id, b"b_t".as_slice(), Some(a_id)),
            (c_id, b"c_t".as_slice(), Some(b_id)),
            (d_id, b"d_t".as_slice(), None),
        ] {
            Type::new_for_test(id, name, TypeKind::Type, bounds).serialize(&mut writer).unwrap();
        }
        let mut cursor = PolicyCursor::new(&bytes);
        let types = Types::parse(&mut cursor).unwrap();
        types.validate(&policy).unwrap();
        policy.types = types;

        crate::assert_no_alloc(|| {
            // Direct (single-hop) bounds.
            assert!(policy.is_bounded_by(b_id, a_id));
            assert!(policy.is_bounded_by(c_id, b_id));

            // Transitive (multi-hop) bounds: C -> B -> A.
            assert!(policy.is_bounded_by(c_id, a_id));

            // Reflexive, reverse, and unrelated pairs are not bounded.
            assert!(!policy.is_bounded_by(a_id, a_id));
            assert!(!policy.is_bounded_by(b_id, b_id));
            assert!(!policy.is_bounded_by(a_id, b_id));
            assert!(!policy.is_bounded_by(a_id, c_id));
            assert!(!policy.is_bounded_by(b_id, c_id));
            assert!(!policy.is_bounded_by(c_id, d_id));
            assert!(!policy.is_bounded_by(d_id, a_id));
        });
    }

    #[test]
    fn test_wildcard_match_basic() {
        // Empty pattern and empty text.
        assert!(wildcard_match(b"", b""));
        assert!(!wildcard_match(b"", b"a"));
        assert!(!wildcard_match(b"a", b""));
        assert!(wildcard_match(b"*", b""));
        assert!(wildcard_match(b"***", b""));
        assert!(!wildcard_match(b"?", b""));

        // Exact literals (without trailing `*`).
        assert!(wildcard_match(b"/a/b", b"/a/b"));
        assert!(!wildcard_match(b"/a/b", b"/a/bc"));
        assert!(!wildcard_match(b"/a/b", b"/a/b/c"));

        // Trailing `*` (prefix preservation).
        assert!(wildcard_match(b"/*", b"/"));
        assert!(wildcard_match(b"/*", b"/a/b/c"));
        assert!(!wildcard_match(b"/*", b"a"));
        assert!(wildcard_match(b"/prefix*", b"/prefix"));
        assert!(wildcard_match(b"/prefix*", b"/prefix/child"));
        assert!(wildcard_match(b"/prefix*", b"/prefix_sibling"));

        // `*` matches zero or more bytes including `/`.
        assert!(wildcard_match(b"/devices/*wakeup*", b"/devices/wakeup"));
        assert!(wildcard_match(b"/devices/*wakeup*", b"/devices/platform/foo/wakeup/wakeup0"));
        assert!(!wildcard_match(b"/devices/*wakeup*", b"/devices/platform/foo/other"));

        // Multi-byte partial literal matches after `*` that must backtrack.
        assert!(wildcard_match(b"*abc", b"ababc"));
        assert!(wildcard_match(b"*abc*", b"aababcx"));
        assert!(!wildcard_match(b"*abc", b"ababd"));

        // `?` matches any single byte including `/`.
        assert!(wildcard_match(b"/a?b*", b"/axb"));
        assert!(wildcard_match(b"/a?b*", b"/a/b"));
        assert!(wildcard_match(b"/a?b*", b"/a1b/c"));
        assert!(!wildcard_match(b"/a?b*", b"/ab"));
        assert!(!wildcard_match(b"/a?b*", b"/axxb"));

        // Trailing `?` (including backtracking from `*` after reaching end of pattern).
        assert!(wildcard_match(b"*?", b"abc"));
        assert!(!wildcard_match(b"*?", b""));
        assert!(wildcard_match(b"/a?", b"/ax"));
        assert!(!wildcard_match(b"/a?", b"/axy"));

        // Consecutive `*` and `*?*`.
        assert!(wildcard_match(b"/a**b*", b"/ab"));
        assert!(wildcard_match(b"/a**b*", b"/a/x/y/b/z"));
        assert!(!wildcard_match(b"/a*?*b*", b"/ab"));
        assert!(wildcard_match(b"/a*?*b*", b"/axb"));
        assert!(wildcard_match(b"/a*?*b*", b"/axxxb"));

        // Non-wildcard metacharacters (`[`, `]`, `\`) are matched literally.
        assert!(!wildcard_match(b"/d[0-9]*", b"/d5"));
        assert!(wildcard_match(b"/d[0-9]*", b"/d[0-9]"));
        assert!(!wildcard_match(b"/a\\?b*", b"/a?b"));
        assert!(wildcard_match(b"/a\\?b*", b"/a\\?b"));
        assert!(wildcard_match(b"/a\\?b*", b"/a\\xb"));

        // Wildcards in `pattern` can match literal `*` and `?` bytes in `text`.
        assert!(wildcard_match(b"/a*b", b"/a*b"));
        assert!(wildcard_match(b"/a?b", b"/a?b"));

        // `*` and `?` in `text` are literal bytes, not wildcards.
        assert!(!wildcard_match(b"/axb*", b"/a*b"));
        assert!(!wildcard_match(b"/axb*", b"/a?b"));
    }

    #[test]
    fn test_wildcard_match_non_utf8() {
        assert!(wildcard_match(b"/\xff*\xfe*", b"/\xff\x80\x81\xfe"));
        assert!(wildcard_match(b"/\xff?\xfe*", b"/\xff\x80\xfe/tail"));
        assert!(!wildcard_match(b"/\xff?\xfe*", b"/\xff\xfe"));
    }

    #[test]
    fn test_wildcard_match_no_exponential_backtracking() {
        // Pathological pattern that causes exponential blowup in naive recursive matchers.
        let mut pattern = b"*a".repeat(30);
        pattern.push(b'b');
        let text = vec![b'a'; 100];
        assert!(!wildcard_match(&pattern, &text));

        let mut matching_text = vec![b'a'; 100];
        matching_text.push(b'b');
        assert!(wildcard_match(&pattern, &matching_text));
    }

    #[test]
    fn test_genfscon_class_none_ignores_class_specific_rules() {
        let policy =
            Policy::parse(include_bytes!("../../testdata/policies/prebuilt/genfscon_policy"))
                .unwrap();

        let dir_class = policy.classes().get_by_name(b"dir").unwrap().id();
        let file_class = policy.classes().get_by_name(b"file").unwrap().id();
        let dir_ctx =
            policy.parse_security_context(b"system_u:object_r:fs_root_dir_t:s0".into()).unwrap();
        let file_ctx =
            policy.parse_security_context(b"system_u:object_r:fs_root_file_t:s0".into()).unwrap();

        // `fs_root_dir_and_file` defines only class-specific `/` rules (`-d` and `--`), so a
        // `None` query class must not match either rule.
        assert_eq!(
            policy.genfscon_label_for_fs_and_path("fs_root_dir_and_file".into(), "/".into(), None),
            None
        );
        assert_eq!(
            policy.genfscon_label_for_fs_and_path(
                "fs_root_dir_and_file".into(),
                "/".into(),
                Some(dir_class)
            ),
            Some(&dir_ctx)
        );
        assert_eq!(
            policy.genfscon_label_for_fs_and_path(
                "fs_root_dir_and_file".into(),
                "/".into(),
                Some(file_class)
            ),
            Some(&file_ctx)
        );
    }
}
