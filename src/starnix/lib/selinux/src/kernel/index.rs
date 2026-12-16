// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::permissions::{FileClass, KernelClass, KernelPermission, ProcessPermission};
use super::{KernelAccessDecision, ObjectClass};
use crate::NullessByteStr;
use crate::policy::{
    AccessDecision, AccessVector, Class, ClassId, HandleUnknown, HasPolicyId as _, PermissionId,
    Policy, PolicyCap, SELINUX_AVD_FLAGS_PERMISSIVE, SecurityContext, XpermsAccessDecision,
    XpermsBitmap, XpermsKind,
};

use fuchsia_rcu::RcuDroppable;
use std::ops::Deref;

// SAFETY: `Policy` contains only plain data and heap-allocated slices/tables with no custom `Drop`
// logic, so it is safe to drop asynchronously on the RCU reclamation thread.
unsafe impl RcuDroppable for Policy {}

/// Array of [`PermissionId`] values for each of a kernel security class' permissions.
type KernelPermissionIdsArray = [Option<PermissionId>; 32];

/// Cached `process` class identifier and permission bitmask for `transition` and `dyntransition`
/// checks across different roles.
#[derive(Clone, Debug, RcuDroppable)]
struct ProcessTransitionPermissions {
    class: ClassId,
    permissions: AccessVector,
}

/// Index for facilitating fast lookup of common abstractions inside parsed binary policy data
/// structures. Typically, data is indexed by an enum that describes a well-known value and the
/// index stores the ID or offset of the data in the binary policy to avoid scanning a collection to
/// find an element that contains a matching string. For example, the policy contains a collection
/// of classes that are identified by string names included in each collection entry. However,
/// `policy_index.class(KernelClass::Process.into()).unwrap()` yields the [`Class`] entry in the
/// policy's collection of classes without scanning by name.
#[derive(Clone, Debug, RcuDroppable)]
pub(crate) struct PolicyIndex {
    /// Index mapping [`KernelClass`]es to their corresponding [`ClassId`]s in the associated
    /// policy's classes collection.
    classes: [Option<ClassId>; KernelClass::VARIANTS.len()],
    /// Index mapping kernel class permissions to their policy-specific [`AccessVector`] bit index.
    permissions: [KernelPermissionIdsArray; KernelClass::VARIANTS.len()],
    /// Cached `process` class ID and `transition`/`dyntransition` permission bitmask, if defined by
    /// the policy.
    process_transition_permissions: Option<ProcessTransitionPermissions>,
    /// Parsed binary policy.
    policy: Policy,
}

impl PolicyIndex {
    /// Constructs a [`PolicyIndex`] that indexes over well-known policy elements.
    ///
    /// [`Class`]es and permissions used by the kernel are amongst the indexed elements.
    /// The policy's `handle_unknown()` configuration determines whether the policy can be loaded
    /// even if it omits classes or permissions expected by the kernel, and whether to allow or
    /// deny those permissions if so.
    pub fn new(policy: Policy) -> Result<Self, anyhow::Error> {
        let policy_classes = policy.classes();

        let mut classes = [None; KernelClass::VARIANTS.len()];
        let mut permissions = [KernelPermissionIdsArray::default(); KernelClass::VARIANTS.len()];

        // Accumulate classes and permissions indexed by kernel class and permission enums. If the
        // policy defines that unknown classes or permissions should cause rejection then return an
        // error describing the missing element.
        for known_class in KernelClass::VARIANTS {
            match policy_classes.get_by_name(known_class.name().as_bytes()) {
                Some(class) => {
                    let class_index = *known_class as usize;
                    classes[class_index] = Some(class.id());
                    let class_permissions = &mut permissions[class_index];
                    for permission in known_class.permissions() {
                        if let Some(permission_id) =
                            policy.find_permission_id_by_name(class, permission.name())
                        {
                            class_permissions[permission.id() as usize] = Some(permission_id);
                        } else if policy.handle_unknown() == HandleUnknown::Reject {
                            return Err(anyhow::anyhow!(
                                "missing permission {:?}:{:?}",
                                known_class.name(),
                                permission.name(),
                            ));
                        }
                    }
                }
                None => {
                    if policy.handle_unknown() == HandleUnknown::Reject {
                        return Err(anyhow::anyhow!("missing object class {:?}", known_class));
                    }
                }
            }
        }

        let mut index = Self { classes, permissions, process_transition_permissions: None, policy };
        index.process_transition_permissions =
            index.classes[KernelClass::Process as usize].map(|class| {
                let mut permissions = AccessVector::NONE;
                if let Some(transition) =
                    index.kernel_permission_to_access_vector(ProcessPermission::Transition)
                {
                    permissions |= transition;
                }
                if let Some(dyntransition) =
                    index.kernel_permission_to_access_vector(ProcessPermission::DynTransition)
                {
                    permissions |= dyntransition;
                }
                ProcessTransitionPermissions { class, permissions }
            });

        Ok(index)
    }

    /// Returns the policy entry for a class identified either by its well-known kernel object
    /// class enum value, or its policy-defined Id.
    pub fn class(&self, object_class: ObjectClass) -> Option<&Class> {
        let class_id = match object_class {
            ObjectClass::Kernel(kernel_class) => self.classes[kernel_class as usize]?,
            ObjectClass::ClassId(class_id) => class_id,
        };
        self.policy.classes().get_by_id(class_id)
    }

    /// Returns the policy [`AccessVector`] for a well-known kernel object class permission.
    pub(crate) fn kernel_permission_to_access_vector(
        &self,
        permission: impl Into<KernelPermission>,
    ) -> Option<AccessVector> {
        let permission = permission.into();
        let class_index = permission.class() as usize;
        let permission_index = permission.id() as usize;
        let permission_id = self.permissions[class_index][permission_index]?;
        Some(permission_id.into())
    }

    /// Returns the [`SecurityContext`] that should be applied to a newly created SELinux object
    /// according to `source_context` and `target_context`, as well as the new object's
    /// `object_class` and `name`.
    pub fn compute_create_context(
        &self,
        source_context: &SecurityContext,
        target_context: &SecurityContext,
        object_class: impl Into<ObjectClass>,
        name: &[u8],
    ) -> SecurityContext {
        // TODO: https://fxbug.dev/574857992 - For `KernelClass`es, apply the kernel's notion
        // of whether the class is "process", or socket-like when `target_class` is `None`?
        let target_class = self.class(object_class.into());
        self.policy.compute_create_context(source_context, target_context, target_class, name)
    }

    /// Computes the access decision for `source_context` and `target_context` on `object_class`.
    ///
    /// For the `process` class, cross-role `transition` and `dyntransition` permissions are removed
    /// unless the role transition is explicitly allowed by policy.
    pub fn compute_access_decision(
        &self,
        source_context: &SecurityContext,
        target_context: &SecurityContext,
        object_class: impl Into<ObjectClass>,
    ) -> AccessDecision {
        if let Some(target_class) = self.class(object_class.into()) {
            let mut decision =
                self.policy.compute_access_decision(source_context, target_context, target_class);

            // Process domain transitions ("transition" and "dyntransition") across different roles
            // require explicit authorization in policy via a role allow rule ("allow old_role
            // new_role;").
            if let Some(ref process_transition) = self.process_transition_permissions
                && target_class.id() == process_transition.class
                && source_context.role() != target_context.role()
                && (decision.allow & process_transition.permissions) != AccessVector::NONE
                && !self.policy.role_transition_is_explicitly_allowed(
                    source_context.role(),
                    target_context.role(),
                )
            {
                decision.allow -= process_transition.permissions;
            }

            decision
        } else {
            let mut decision = AccessDecision::allow(AccessVector::NONE);
            if self.policy.is_neveraudit(source_context.type_()) {
                decision.auditdeny = AccessVector::NONE;
            }
            if self.policy.is_permissive(source_context.type_()) {
                decision.flags |= SELINUX_AVD_FLAGS_PERMISSIVE;
            }
            decision
        }
    }

    /// Returns whether transitioning an object of `object_class` from `old_context` to
    /// `new_context` by `task_context` satisfies all `validatetrans` and `mlsvalidatetrans`
    /// constraints, or `None` if `object_class` is not defined by the policy.
    pub fn validate_transition(
        &self,
        old_context: &SecurityContext,
        new_context: &SecurityContext,
        task_context: &SecurityContext,
        object_class: impl Into<ObjectClass>,
    ) -> Option<bool> {
        let target_class = self.class(object_class.into())?;
        Some(self.policy.validate_transition(old_context, new_context, task_context, target_class))
    }

    /// Computes the extended permissions access decision for `source_context` and `target_context`
    /// on `object_class` for the given `xperms_kind` and `xperms_prefix`.
    pub fn compute_xperms_access_decision(
        &self,
        xperms_kind: XpermsKind,
        source_context: &SecurityContext,
        target_context: &SecurityContext,
        object_class: impl Into<ObjectClass>,
        xperms_prefix: u8,
    ) -> XpermsAccessDecision {
        if let Some(target_class) = self.class(object_class.into()) {
            self.policy.compute_xperms_access_decision(
                xperms_kind,
                source_context,
                target_context,
                target_class,
                xperms_prefix,
            )
        } else {
            let mut decision = XpermsAccessDecision::allow(
                if self.policy.handle_unknown() == HandleUnknown::Allow {
                    XpermsBitmap::ALL
                } else {
                    XpermsBitmap::NONE
                },
            );
            if self.policy.is_neveraudit(source_context.type_()) {
                decision.auditdeny = XpermsBitmap::NONE;
            }
            decision
        }
    }

    /// Returns whether the policy defines any `genfscon` statements for `fs_type`.
    pub fn has_genfscon_for_fs(&self, fs_type: NullessByteStr<'_>) -> bool {
        self.policy.has_genfscon_for_fs(fs_type)
    }

    /// If there is a `genfscon` statement for the given filesystem type, returns the associated
    /// [`SecurityContext`], taking the `node_path` and `class` into account.
    pub fn genfscon_label_for_fs_and_path(
        &self,
        fs_type: NullessByteStr<'_>,
        node_path: NullessByteStr<'_>,
        class: FileClass,
    ) -> Option<&SecurityContext> {
        let node_path = if class == FileClass::LnkFile
            && !self.policy.has_policycap(PolicyCap::GenfsSeclabelSymlinks)
        {
            // Symlinks receive the filesystem root label by default, rather than a label dependent on
            // the `node_path`. Path based labels may be enabled with the "genfs_seclabel_symlinks"
            // policy capability.
            "/".into()
        } else {
            node_path
        };

        let class_id = self.class(class.into()).map(|class| class.id());
        self.policy.genfscon_label_for_fs_and_path(fs_type, node_path, class_id)
    }

    /// Updates the active values of the specified conditional booleans and re-evaluates which
    /// conditional rules are active in the policy. Any boolean names not defined in the policy are
    /// ignored.
    pub fn update_conditional_booleans(
        &mut self,
        booleans: impl IntoIterator<Item = (impl AsRef<[u8]>, bool)>,
    ) {
        self.policy.update_conditional_booleans(booleans);
    }

    /// Translates the given [`AccessDecision`] to a [`KernelAccessDecision`].
    ///
    /// The loaded policy's "handle unknown" configuration determines how `permissions`
    /// entries not explicitly defined by the policy are handled. Allow-unknown will
    /// result in unknown `permissions` being allowed, while they are denied (and audited)
    /// if the policy uses deny-unknown.
    pub(crate) fn access_decision_to_kernel_access_decision(
        &self,
        source_context: &SecurityContext,
        class: KernelClass,
        access_decision: AccessDecision,
    ) -> KernelAccessDecision {
        let mut kernel_allow;
        let mut kernel_audit;
        // Set the default values of the bits as appropriate for the policy's handle_unknown value.
        // Bits corresponding to policy-known permissions will be overwritten.
        if self.policy.handle_unknown() == HandleUnknown::Allow {
            // If we allow unknown permissions, a bit will be by default allowed and not audited.
            kernel_allow = u32::MAX;
            kernel_audit = 0u32;
        } else {
            // Otherwise, a bit is by default denied, and audited unless the source domain is
            // `neveraudit`.
            kernel_allow = 0u32;
            kernel_audit =
                if self.policy.is_neveraudit(source_context.type_()) { 0u32 } else { u32::MAX };
        }

        let decision_allow = access_decision.allow;
        let decision_audit = access_decision.audit();
        for (id, permission_id) in self.permissions[class as usize].iter().enumerate() {
            if let Some(permission_id) = permission_id {
                // If the permission is known, set the corresponding bit according to
                // `decision_allow` and `decision_audit`.
                let permission_access_vector = AccessVector::from(*permission_id);
                let bit = 1 << id;
                let allow = decision_allow & permission_access_vector == permission_access_vector;
                let audit = decision_audit & permission_access_vector == permission_access_vector;
                kernel_allow = (kernel_allow & !bit) | ((allow as u32) << id);
                kernel_audit = (kernel_audit & !bit) | ((audit as u32) << id);
            }
        }
        KernelAccessDecision {
            allow: AccessVector::from(kernel_allow),
            audit: AccessVector::from(kernel_audit),
            flags: access_decision.flags,
        }
    }
}

impl Deref for PolicyIndex {
    type Target = Policy;

    fn deref(&self) -> &Self::Target {
        &self.policy
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::assert_no_alloc;

    fn parse_and_index(policy_bytes: &[u8]) -> PolicyIndex {
        let policy = Policy::parse(policy_bytes).expect("parse policy");
        policy.validate().expect("validate policy");
        PolicyIndex::new(policy).expect("build policy index")
    }

    #[test]
    fn compute_access_decision_role_transition() {
        let policy_bytes =
            include_bytes!("../../testdata/policies/prebuilt/role_transition_policy");
        let index = parse_and_index(policy_bytes);
        let process_class = index.classes().get_by_name(b"process").expect("process class");
        let source = index
            .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
            .expect("valid source security context");
        let target = index
            .parse_security_context(b"source_u:transition_r:target_t:s0:c0".into())
            .expect("valid target security context");

        assert_ne!(
            assert_no_alloc(|| index.compute_access_decision(
                &source,
                &target,
                KernelClass::Process
            ))
            .allow,
            AccessVector::NONE
        );
        assert_ne!(
            assert_no_alloc(|| index.compute_access_decision(&source, &target, process_class.id()))
                .allow,
            AccessVector::NONE
        );
    }

    #[test]
    fn compute_access_decision_role_transition_not_allowed() {
        let policy_bytes =
            include_bytes!("../../testdata/policies/prebuilt/role_transition_not_allowed_policy");
        let index = parse_and_index(policy_bytes);
        let process_class = index.classes().get_by_name(b"process").expect("process class");
        let source = index
            .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
            .expect("valid source security context");
        let target = index
            .parse_security_context(b"source_u:transition_r:target_t:s0:c0".into())
            .expect("valid target security context");

        assert_eq!(
            assert_no_alloc(|| index.compute_access_decision(
                &source,
                &target,
                KernelClass::Process
            ))
            .allow,
            AccessVector::NONE
        );
        assert_eq!(
            assert_no_alloc(|| index.compute_access_decision(&source, &target, process_class.id()))
                .allow,
            AccessVector::NONE
        );
    }

    #[test]
    fn compute_access_decision_neveraudit() {
        let policy_bytes =
            include_bytes!("../../testdata/policies/prebuilt/handle_unknown_policy-deny");
        let mut policy = Policy::parse_and_validate(policy_bytes);
        let context = policy
            .parse_security_context(b"user0:object_r:type0:s0".into())
            .expect("valid security context");
        let baseline_index = PolicyIndex::new(policy.clone()).expect("build baseline policy index");
        policy.set_neveraudit([context.type_()]);

        let mut v35_bytes = Vec::new();
        policy.serialize(&mut v35_bytes).expect("serialize v35 policy");
        let policy = Policy::parse_and_validate(&v35_bytes);
        let index = PolicyIndex::new(policy).expect("build policy index");

        // Known class ("dir") with both known and unknown permissions: auditallow and auditdeny
        // are cleared, and `access_decision_to_kernel_access_decision` suppresses auditing for
        // both known and unknown permissions.
        let dir_decision =
            assert_no_alloc(|| index.compute_access_decision(&context, &context, FileClass::Dir));
        assert_eq!(dir_decision.auditallow, AccessVector::NONE);
        assert_eq!(dir_decision.auditdeny, AccessVector::NONE);
        let kernel_dir_decision = assert_no_alloc(|| {
            index.access_decision_to_kernel_access_decision(
                &context,
                FileClass::Dir.into(),
                dir_decision,
            )
        });
        assert_eq!(kernel_dir_decision.audit, AccessVector::NONE);

        // If a non-`neveraudit` decision has `auditdeny == AccessVector::NONE` (e.g. from
        // `dontaudit` rules clearing all defined permissions), unknown permissions on the class
        // are still audited under `handle_unknown = deny`.
        let mut dontaudit_all_decision = AccessDecision::allow(AccessVector::NONE);
        dontaudit_all_decision.auditdeny = AccessVector::NONE;
        let kernel_dontaudit_decision = baseline_index.access_decision_to_kernel_access_decision(
            &context,
            FileClass::Dir.into(),
            dontaudit_all_decision,
        );
        assert_ne!(kernel_dontaudit_decision.audit, AccessVector::NONE);

        let dir_xperms = index.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &context,
            &context,
            FileClass::Dir,
            /* xperms_prefix = */ 0x12,
        );
        assert_eq!(dir_xperms.auditallow, XpermsBitmap::NONE);
        assert_eq!(dir_xperms.auditdeny, XpermsBitmap::NONE);

        // Unknown class ("process"): fallback decisions also suppress auditing.
        let process_decision =
            index.compute_access_decision(&context, &context, KernelClass::Process);
        assert_eq!(process_decision.auditallow, AccessVector::NONE);
        assert_eq!(process_decision.auditdeny, AccessVector::NONE);
        let kernel_process_decision = index.access_decision_to_kernel_access_decision(
            &context,
            KernelClass::Process,
            process_decision,
        );
        assert_eq!(kernel_process_decision.audit, AccessVector::NONE);

        let process_xperms = index.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &context,
            &context,
            KernelClass::Process,
            /* xperms_prefix = */ 0x12,
        );
        assert_eq!(process_xperms.allow, XpermsBitmap::NONE);
        assert_eq!(process_xperms.auditallow, XpermsBitmap::NONE);
        assert_eq!(process_xperms.auditdeny, XpermsBitmap::NONE);

        let allow_unknown_policy = Policy::parse_and_validate(include_bytes!(
            "../../testdata/policies/prebuilt/handle_unknown_policy-allow"
        ));
        let allow_unknown_context = allow_unknown_policy
            .parse_security_context(b"user0:object_r:type0:s0".into())
            .expect("valid security context");
        let allow_unknown_index =
            PolicyIndex::new(allow_unknown_policy).expect("build policy index");
        let allow_unknown_xperms = allow_unknown_index.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &allow_unknown_context,
            &allow_unknown_context,
            KernelClass::Process,
            /* xperms_prefix = */ 0x12,
        );
        assert_eq!(allow_unknown_xperms.allow, XpermsBitmap::ALL);
        assert_eq!(allow_unknown_xperms.audit(), XpermsBitmap::NONE);

        // `handle_unknown_policy` has no `auditallow` or xperm rules; also verify against policies
        // with non-empty `auditallow` and `auditallowxperm` bitmaps before `set_neveraudit`.
        let mut audit_policy = Policy::parse_and_validate(include_bytes!(
            "../../testdata/micro_policies/security_server_tests_policy"
        ));
        let audit_context = audit_policy
            .parse_security_context(b"user0:object_r:test_audit_t:s0".into())
            .expect("valid test_audit_t security context");
        let baseline_index = PolicyIndex::new(audit_policy.clone()).expect("build policy index");
        let baseline_decision = baseline_index.compute_access_decision(
            &audit_context,
            &audit_context,
            KernelClass::Process,
        );
        assert_ne!(baseline_decision.auditallow, AccessVector::NONE);
        assert_ne!(baseline_decision.auditdeny, AccessVector::NONE);
        assert_ne!(baseline_decision.audit(), AccessVector::NONE);

        audit_policy.set_neveraudit([audit_context.type_()]);
        let audit_index = PolicyIndex::new(audit_policy).expect("build v35 policy index");
        let suppressed_decision = audit_index.compute_access_decision(
            &audit_context,
            &audit_context,
            KernelClass::Process,
        );
        assert_eq!(suppressed_decision.auditallow, AccessVector::NONE);
        assert_eq!(suppressed_decision.auditdeny, AccessVector::NONE);
        assert_eq!(suppressed_decision.audit(), AccessVector::NONE);

        let mut xperm_policy = Policy::parse_and_validate(include_bytes!(
            "../../testdata/micro_policies/allowxperm_policy"
        ));
        let xperm_context = xperm_policy
            .parse_security_context(b"user0:object_r:type0:s0".into())
            .expect("valid type0 security context");
        let baseline_xperm_index =
            PolicyIndex::new(xperm_policy.clone()).expect("build xperm policy index");
        let baseline_xperms = baseline_xperm_index.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &xperm_context,
            &xperm_context,
            KernelClass::File,
            /* xperms_prefix = */ 0xab,
        );
        assert_ne!(baseline_xperms.auditallow, XpermsBitmap::NONE);
        assert_ne!(baseline_xperms.auditdeny, XpermsBitmap::NONE);
        assert_ne!(baseline_xperms.audit(), XpermsBitmap::NONE);

        xperm_policy.set_neveraudit([xperm_context.type_()]);
        let xperm_index = PolicyIndex::new(xperm_policy).expect("build v35 xperm policy index");
        let suppressed_xperms = xperm_index.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &xperm_context,
            &xperm_context,
            KernelClass::File,
            /* xperms_prefix = */ 0xab,
        );
        assert_eq!(suppressed_xperms.auditallow, XpermsBitmap::NONE);
        assert_eq!(suppressed_xperms.auditdeny, XpermsBitmap::NONE);
        assert_eq!(suppressed_xperms.audit(), XpermsBitmap::NONE);
    }
}
