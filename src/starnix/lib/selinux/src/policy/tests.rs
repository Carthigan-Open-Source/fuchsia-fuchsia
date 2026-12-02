// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use super::*;
use crate::kernel::PolicyIndex;
use crate::{FileClass, InitialSid, assert_no_alloc};
use anyhow::Context as _;
use serde::Deserialize;

fn parse_and_validate(policy_bytes: &[u8]) -> Policy {
    let policy = Policy::parse(policy_bytes).expect("parse policy");
    policy.validate().expect("validate policy");
    policy
}

/// Returns whether the input types are explicitly granted `permission` via an `allow [...];`
/// policy statement.
///
/// # Panics
///
/// If supplied with type Ids not previously obtained from the [`Policy`] itself; validation
/// ensures that all such Ids have corresponding definitions.
/// If either of `target_class` or `permission` cannot be resolved in the policy.
fn is_explicitly_allowed(
    policy: &Policy,
    source_type: TypeId,
    target_type: TypeId,
    target_class: &str,
    permission: &str,
) -> bool {
    let classes = policy.classes();
    let class = classes.get_by_name(target_class.as_bytes()).expect("class not found");
    let permission_id =
        policy.find_permission_id_by_name(class, permission).expect("permission not found");
    let permission_bit = AccessVector::from(permission_id);
    let access_decision =
        assert_no_alloc(|| policy.compute_explicitly_allowed(source_type, target_type, class));
    permission_bit == access_decision.allow & permission_bit
}

#[derive(Debug, Deserialize)]
struct Expectations {
    expected_policy_version: u32,
    expected_handle_unknown: LocalHandleUnknown,
}

#[derive(Debug, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
enum LocalHandleUnknown {
    Deny,
    Reject,
    Allow,
}

impl PartialEq<HandleUnknown> for LocalHandleUnknown {
    fn eq(&self, other: &HandleUnknown) -> bool {
        match self {
            LocalHandleUnknown::Deny => *other == HandleUnknown::Deny,
            LocalHandleUnknown::Reject => *other == HandleUnknown::Reject,
            LocalHandleUnknown::Allow => *other == HandleUnknown::Allow,
        }
    }
}

/// Given a vector of integer (u8) values, returns a bitmap in which the set bits correspond to
/// the indices of the provided values.
fn xperms_bitmap_from_elements(elements: &[u8]) -> XpermsBitmap {
    let mut bitmap = [0u64; 4];
    for element in elements {
        let block_index = (*element as usize) / 64;
        let bit_index = (*element as usize) % 64;
        bitmap[block_index] |= 1u64 << bit_index;
    }
    XpermsBitmap::new(bitmap)
}

#[test]
fn known_policies() {
    let policies_and_expectations = [
        [
            b"testdata/policies/emulator".to_vec(),
            include_bytes!("../../testdata/policies/emulator").to_vec(),
            include_bytes!("../../testdata/expectations/emulator").to_vec(),
        ],
        [
            b"testdata/policies/selinux_testsuite".to_vec(),
            include_bytes!("../../testdata/policies/selinux_testsuite").to_vec(),
            include_bytes!("../../testdata/expectations/selinux_testsuite").to_vec(),
        ],
    ];

    for [policy_path, policy_bytes, expectations_bytes] in policies_and_expectations {
        let expectations = serde_json5::from_reader::<_, Expectations>(&mut std::io::Cursor::new(
            expectations_bytes,
        ))
        .expect("deserialize expectations");

        let policy = Policy::parse(&policy_bytes).expect("parse policy");
        policy
            .validate()
            .with_context(|| {
                format!("policy path: {:?}", std::str::from_utf8(policy_path.as_slice()).unwrap())
            })
            .expect("validate policy");

        assert_eq!(expectations.expected_policy_version, policy.version.get());
        assert_eq!(expectations.expected_handle_unknown, policy.handle_unknown());

        // Returned policy bytes must be identical to input policy bytes.
        let mut binary_policy = Vec::new();
        policy.serialize(&mut binary_policy).expect("serialize policy");
        assert_eq!(policy_bytes, binary_policy);
    }
}

#[test]
fn policy_lookup() {
    let policy_bytes = include_bytes!("../../testdata/policies/selinux_testsuite");
    let policy = parse_and_validate(policy_bytes);

    let unconfined_t = policy.types().get_by_name(b"unconfined_t").expect("look up type").id();

    assert!(is_explicitly_allowed(&policy, unconfined_t, unconfined_t, "process", "fork"));
}

#[test]
fn initial_contexts() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/multiple_levels_and_categories_policy");
    let policy = parse_and_validate(policy_bytes);

    let kernel_context = policy.initial_context(InitialSid::Kernel);
    assert_eq!(
        policy.serialize_security_context(kernel_context),
        b"user0:object_r:type0:s0:c0-s1:c0.c2,c4"
    );
}

#[test]
fn explicit_allow_type_type() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/allow_a_t_b_t_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn no_explicit_allow_type_type() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/no_allow_a_t_b_t_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(!is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn explicit_allow_type_attr() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/allow_a_t_b_attr_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn no_explicit_allow_type_attr() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/no_allow_a_t_b_attr_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(!is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn explicit_allow_attr_attr() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/allow_a_attr_b_attr_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn no_explicit_allow_attr_attr() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/no_allow_a_attr_b_attr_class0_perm0_policy");
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();
    let b_t = policy.types().get_by_name(b"b_t").expect("look up type").id();

    assert!(!is_explicitly_allowed(&policy, a_t, b_t, "class0", "perm0"));
}

#[test]
fn compute_explicitly_allowed_multiple_attributes() {
    let policy_bytes = include_bytes!(
        "../../testdata/micro_policies/allow_a_t_a1_attr_class0_perm0_a2_attr_class0_perm1_policy"
    );
    let policy = parse_and_validate(policy_bytes);

    let a_t = policy.types().get_by_name(b"a_t").expect("look up type").id();

    let classes = policy.classes();
    let class = classes.get_by_name(b"class0").expect("class not found");
    let raw_access_vector =
        assert_no_alloc(|| policy.compute_explicitly_allowed(a_t, a_t, class)).allow.value();

    // Two separate attributes are each allowed one permission on `[attr] self:class0`. Both
    // attributes are associated with "a_t". No other `allow` statements appear in the policy
    // in relation to "a_t". Therefore, we expect exactly two 1's in the access vector for
    // query `("a_t", "a_t", "class0")`.
    assert_eq!(2, raw_access_vector.count_ones());
}

#[test]
fn compute_access_decision_with_constraints() {
    let policy_bytes =
        include_bytes!("../../testdata/micro_policies/allow_with_constraints_policy");
    let policy = parse_and_validate(policy_bytes);
    let file_class = policy.classes().get_by_name(b"file").expect("file class");

    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");

    let target_context_satisfied: SecurityContext = source_context.clone();
    let decision_satisfied = assert_no_alloc(|| {
        policy.compute_access_decision(&source_context, &target_context_satisfied, file_class)
    });
    // The class `file` has 4 permissions, 3 of which are explicitly
    // allowed for this target context. All of those permissions satisfy all
    // matching constraints.
    assert_eq!(decision_satisfied.allow, AccessVector::from(7));

    let target_context_unsatisfied: SecurityContext = policy
        .parse_security_context(b"user1:object_r:type0:s0:c0-s0:c0".into())
        .expect("create target security context failing some constraints");
    let decision_unsatisfied = assert_no_alloc(|| {
        policy.compute_access_decision(&source_context, &target_context_unsatisfied, file_class)
    });
    // Two of the explicitly-allowed permissions fail to satisfy a matching
    // constraint. Only 1 is allowed in the final access decision.
    assert_eq!(decision_unsatisfied.allow, AccessVector::from(4));
}

#[test]
fn compute_ioctl_access_decision_explicitly_allowed() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let file_class = policy.classes().get_by_name(b"file").expect("file class");

    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `file` class:
    //
    // `allowxperm type0 self:file ioctl { 0xabcd };`
    // `allowxperm type0 self:file ioctl { 0xabef };`
    // `allowxperm type0 self:file ioctl { 0x1000 - 0x10ff };`
    //
    // `auditallowxperm` rules for the `file` class:
    //
    // auditallowxperm type0 self:file ioctl { 0xabcd };
    // auditallowxperm type0 self:file ioctl { 0xabef };
    // auditallowxperm type0 self:file ioctl { 0x1000 - 0x10ff };
    //
    // `dontauditxperm` rules for the `file` class:
    //
    // dontauditxperm type0 self:file ioctl { 0xabcd };
    // dontauditxperm type0 self:file ioctl { 0xabef };
    // dontauditxperm type0 self:file ioctl { 0x1000 - 0x10ff };
    let decision_single = assert_no_alloc(|| {
        policy.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &source_context,
            &target_context_matched,
            file_class,
            0xab,
        )
    });

    let mut expected_auditdeny =
        xperms_bitmap_from_elements((0x0..=0xff).collect::<Vec<_>>().as_slice());
    expected_auditdeny -= xperms_bitmap_from_elements(&[0xcd, 0xef]);

    let expected_decision_single = XpermsAccessDecision {
        allow: xperms_bitmap_from_elements(&[0xcd, 0xef]),
        auditallow: xperms_bitmap_from_elements(&[0xcd, 0xef]),
        auditdeny: expected_auditdeny,
    };
    assert_eq!(decision_single, expected_decision_single);

    let decision_range = assert_no_alloc(|| {
        policy.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &source_context,
            &target_context_matched,
            file_class,
            0x10,
        )
    });
    let expected_decision_range = XpermsAccessDecision {
        allow: XpermsBitmap::ALL,
        auditallow: XpermsBitmap::ALL,
        auditdeny: XpermsBitmap::NONE,
    };
    assert_eq!(decision_range, expected_decision_range);
}

#[test]
fn compute_ioctl_access_decision_denied() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy.classes().get_by_name(b"class_one_ioctl").expect("look up class_one_ioctl");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_one_ioctl` class:
    //
    // `allowxperm type0 self:class_one_ioctl ioctl { 0xabcd };`
    let decision_single = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xdb,
    );

    let expected_decision = XpermsAccessDecision {
        allow: XpermsBitmap::NONE,
        auditallow: XpermsBitmap::NONE,
        auditdeny: XpermsBitmap::ALL,
    };
    assert_eq!(decision_single, expected_decision);
}

#[test]
fn compute_ioctl_access_decision_unmatched() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let file_class = policy.classes().get_by_name(b"file").expect("file class");

    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");

    // No matching ioctl xperm-related statements for this target's type
    let target_context_unmatched: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type1:s0-s0".into())
        .expect("create source security context");

    for prefix in 0x0..=0xff {
        let decision = policy.compute_xperms_access_decision(
            XpermsKind::Ioctl,
            &source_context,
            &target_context_unmatched,
            file_class,
            prefix,
        );
        assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    }
}

#[test]
fn compute_ioctl_earlier_redundant_prefixful_not_coalesced_into_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_earlier_redundant_prefixful_not_coalesced_into_prefixless")
        .expect("look up class_earlier_redundant_prefixful_not_coalesced_into_prefixless");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_earlier_redundant_prefixful_not_coalesced_into_prefixless` class:
    //
    // `allowxperm type0 self:class_earlier_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0x8001-0x8002 };`
    // `allowxperm type0 self:class_earlier_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0x8000-0x80ff };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x7f,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x80,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x81,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_ioctl_later_redundant_prefixful_not_coalesced_into_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_later_redundant_prefixful_not_coalesced_into_prefixless")
        .expect("look up class_later_redundant_prefixful_not_coalesced_into_prefixless");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_later_redundant_prefixful_not_coalesced_into_prefixless` class:
    //
    // `allowxperm type0 self:class_later_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0x9000-0x90ff };`
    // `allowxperm type0 self:class_later_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0x90fd-0x90fe };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x8f,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x90,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x91,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_ioctl_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless")
        .expect(
            "look up class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless",
        );
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless` class:
    //
    // `allowxperm type0 self:class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0xa001-0xa002 };`
    // `allowxperm type0 self:class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0xa000-0xa03f 0xa040-0xa0ff };`
    // `allowxperm type0 self:class_earlier_and_later_redundant_prefixful_not_coalesced_into_prefixless ioctl { 0xa0fd-0xa0fe };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x9f,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xa0,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xa1,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_ioctl_prefixfuls_that_coalesce_to_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_prefixfuls_that_coalesce_to_prefixless")
        .expect("look up class_prefixfuls_that_coalesce_to_prefixless");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_prefixfuls_that_coalesce_to_prefixless` class:
    //
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless ioctl { 0xb000 0xb001 0xb002 };`
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless ioctl { 0xb003-0xb0fc };`
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless ioctl { 0xb0fd 0xb0fe 0xb0ff };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xaf,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xb0,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xb1,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_ioctl_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless")
        .expect("look up class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless` class:
    //
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless ioctl { 0xc000 0xc001 0xc002 0xc003 };`
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless ioctl { 0xc004-0xc0fb };`
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless ioctl { 0xc0fc 0xc0fd 0xc0fe 0xc0ff };`
    // `allowxperm type0 self:class_prefixfuls_that_coalesce_to_prefixless_just_before_prefixless ioctl { 0xc100-0xc1ff };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xbf,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xc0,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xc1,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xc2,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_ioctl_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless")
        .expect("look up class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless` class:
    //
    // `allowxperm type0 self:class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless ioctl { 0xd600-0xd6ff };`
    // `allowxperm type0 self:class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless ioctl { 0xd700 0xd701 0xd702 0xd703 };`
    // `allowxperm type0 self:class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless ioctl { 0xd704-0xd7fb };`
    // `allowxperm type0 self:class_prefixless_just_before_prefixfuls_that_coalesce_to_prefixless ioctl { 0xd7fc 0xd7fd 0xd7fe 0xd7ff };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xd5,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xd6,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xd7,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xd8,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

// As of 2025-12, the policy compiler generates allow rules in an unexpected order in the
// policy binary for this oddly-expressed policy text content (with one "prefixful" rule
// of type [`XPERMS_TYPE_IOCTL_PREFIX_AND_POSTFIXES`], then the "prefixless" rule of type
// `XPERMS_TYPE_IOCTL_PREFIXES`, and then two more rules of type
// `XPERMS_TYPE_IOCTL_PREFIX_AND_POSTFIXES`). These rules are still contiguous and without
// interruption by rules of other source-target-class-type quadruplets; it's just unexpected
// that the "prefixless" one falls in the middle of the "prefixful" ones rather than
// consistently at the beginning or the end of the "prefixful" ones. We don't directly test
// that our odd text content leads to this curious binary content, but we do test that we
// make correct access decisions.
#[test]
fn compute_ioctl_ridiculous_permission_ordering() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_ridiculous_permission_ordering")
        .expect("look up class_ridiculous_permission_ordering");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_ridiculous_permission_ordering` class:
    //
    // `allowxperm type0 self:class_ridiculous_permission_ordering ioctl { 0xfdfa-0xfdfd 0xf001 };`
    // `allowxperm type0 self:class_ridiculous_permission_ordering ioctl { 0x0080-0x00ff 0xfdfa-0xfdfd 0x0011-0x0017 0x0001 0x0001 0x0001 0xc000-0xcff2 0x0000 0x0011-0x0017 0x0001 0x0005-0x0015 0x0002-0x007f };`
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x00,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x01,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xbf,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xc0,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xce,
    );
    assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xcf,
    );
    assert_eq!(
        decision,
        XpermsAccessDecision {
            allow: xperms_bitmap_from_elements((0x0..=0xf2).collect::<Vec<_>>().as_slice()),
            auditallow: XpermsBitmap::NONE,
            auditdeny: XpermsBitmap::ALL,
        }
    );
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xd0,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xe9,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xf0,
    );
    assert_eq!(
        decision,
        XpermsAccessDecision {
            allow: xperms_bitmap_from_elements(&[0x01]),
            auditallow: XpermsBitmap::NONE,
            auditdeny: XpermsBitmap::ALL,
        }
    );
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xf1,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xfc,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xfd,
    );
    assert_eq!(
        decision,
        XpermsAccessDecision {
            allow: xperms_bitmap_from_elements((0xfa..=0xfd).collect::<Vec<_>>().as_slice()),
            auditallow: XpermsBitmap::NONE,
            auditdeny: XpermsBitmap::ALL,
        }
    );
    let decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0xfe,
    );
    assert_eq!(decision, XpermsAccessDecision::DENY_ALL);
}

#[test]
fn compute_nlmsg_access_decision_explicitly_allowed() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let netlink_class =
        policy.classes().get_by_name(b"netlink_route_socket").expect("netlink_route_socket class");

    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `netlink_route_socket` class:
    //
    // `allowxperm type0 self:netlink_route_socket nlmsg { 0xabcd };`
    // `allowxperm type0 self:netlink_route_socket nlmsg { 0xabef };`
    // `allowxperm type0 self:netlink_route_socket nlmsg { 0x1000 - 0x10ff };`
    //
    // `auditallowxperm` rules for the `netlink_route_socket` class:
    //
    // auditallowxperm type0 self:netlink_route_socket nlmsg { 0xabcd };
    // auditallowxperm type0 self:netlink_route_socket nlmsg { 0xabef };
    // auditallowxperm type0 self:netlink_route_socket nlmsg { 0x1000 - 0x10ff };
    //
    // `dontauditxperm` rules for the `netlink_route_socket` class:
    //
    // dontauditxperm type0 self:netlink_route_socket nlmsg { 0xabcd };
    // dontauditxperm type0 self:netlink_route_socket nlmsg { 0xabef };
    // dontauditxperm type0 self:netlink_route_socket nlmsg { 0x1000 - 0x10ff };
    let decision_single = assert_no_alloc(|| {
        policy.compute_xperms_access_decision(
            XpermsKind::Nlmsg,
            &source_context,
            &target_context_matched,
            netlink_class,
            0xab,
        )
    });

    let mut expected_auditdeny =
        xperms_bitmap_from_elements((0x0..=0xff).collect::<Vec<_>>().as_slice());
    expected_auditdeny -= xperms_bitmap_from_elements(&[0xcd, 0xef]);

    let expected_decision_single = XpermsAccessDecision {
        allow: xperms_bitmap_from_elements(&[0xcd, 0xef]),
        auditallow: xperms_bitmap_from_elements(&[0xcd, 0xef]),
        auditdeny: expected_auditdeny,
    };
    assert_eq!(decision_single, expected_decision_single);

    let decision_range = assert_no_alloc(|| {
        policy.compute_xperms_access_decision(
            XpermsKind::Nlmsg,
            &source_context,
            &target_context_matched,
            netlink_class,
            0x10,
        )
    });
    let expected_decision_range = XpermsAccessDecision {
        allow: XpermsBitmap::ALL,
        auditallow: XpermsBitmap::ALL,
        auditdeny: XpermsBitmap::NONE,
    };
    assert_eq!(decision_range, expected_decision_range);
}

#[test]
fn compute_nlmsg_access_decision_unmatched() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let netlink_class =
        policy.classes().get_by_name(b"netlink_route_socket").expect("netlink_route_socket class");

    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");

    // No matching nlmsg xperm-related statements for this target's type
    let target_context_unmatched: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type1:s0-s0".into())
        .expect("create source security context");

    for prefix in 0x0..=0xff {
        let decision = policy.compute_xperms_access_decision(
            XpermsKind::Nlmsg,
            &source_context,
            &target_context_unmatched,
            netlink_class,
            prefix,
        );
        assert_eq!(decision, XpermsAccessDecision::ALLOW_ALL);
    }
}

#[test]
fn compute_ioctl_grant_does_not_cause_nlmsg_deny() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_ioctl_grant_does_not_cause_nlmsg_deny")
        .expect("look up class_ioctl_grant_does_not_cause_nlmsg_deny");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_ioctl_grant_does_not_cause_nlmsg_deny` class:
    //
    // `allowxperm type0 self:class_ioctl_grant_does_not_cause_nlmsg_deny ioctl { 0x0002 };`
    let ioctl_decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x00,
    );
    assert_eq!(
        ioctl_decision,
        XpermsAccessDecision {
            allow: xperms_bitmap_from_elements(&[0x0002]),
            auditallow: XpermsBitmap::NONE,
            auditdeny: XpermsBitmap::ALL,
        }
    );
    let nlmsg_decision = policy.compute_xperms_access_decision(
        XpermsKind::Nlmsg,
        &source_context,
        &target_context_matched,
        class,
        0x00,
    );
    assert_eq!(nlmsg_decision, XpermsAccessDecision::ALLOW_ALL);
}

#[test]
fn compute_nlmsg_grant_does_not_cause_ioctl_deny() {
    let policy_bytes = include_bytes!("../../testdata/micro_policies/allowxperm_policy");
    let policy = parse_and_validate(policy_bytes);
    let class = policy
        .classes()
        .get_by_name(b"class_nlmsg_grant_does_not_cause_ioctl_deny")
        .expect("look up class_nlmsg_grant_does_not_cause_ioctl_deny");
    let source_context: SecurityContext = policy
        .parse_security_context(b"user0:object_r:type0:s0-s0".into())
        .expect("create source security context");
    let target_context_matched: SecurityContext = source_context.clone();

    // `allowxperm` rules for the `class_nlmsg_grant_does_not_cause_ioctl_deny` class:
    //
    // `allowxperm type0 self:class_nlmsg_grant_does_not_cause_ioctl_deny nlmsg { 0x0003 };`
    let nlmsg_decision = policy.compute_xperms_access_decision(
        XpermsKind::Nlmsg,
        &source_context,
        &target_context_matched,
        class,
        0x00,
    );
    assert_eq!(
        nlmsg_decision,
        XpermsAccessDecision {
            allow: xperms_bitmap_from_elements(&[0x0003]),
            auditallow: XpermsBitmap::NONE,
            auditdeny: XpermsBitmap::ALL,
        }
    );
    let ioctl_decision = policy.compute_xperms_access_decision(
        XpermsKind::Ioctl,
        &source_context,
        &target_context_matched,
        class,
        0x00,
    );
    assert_eq!(ioctl_decision, XpermsAccessDecision::ALLOW_ALL);
}

#[test]
fn compute_create_context_minimal() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/minimal_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:object_r:target_t:s0:c0".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn new_security_context_minimal() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/minimal_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let process_class = policy.classes().get_by_name(b"process").expect("process class");
    let actual = policy.compute_create_context(&source, &target, Some(process_class), &[]);

    assert_eq!(source, actual);
}

#[test]
fn compute_create_context_class_defaults() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/class_defaults_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c0-s1:c0.c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"target_u:source_r:source_t:s1:c0-s1:c0.c1".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn new_security_context_class_defaults() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/class_defaults_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c0-s1:c0.c1".into())
        .expect("valid target security context");

    let process_class = policy.classes().get_by_name(b"process").expect("process class");
    let actual = policy.compute_create_context(&source, &target, Some(process_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"target_u:source_r:source_t:s1:c0-s1:c0.c1".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn compute_create_context_role_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/role_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:transition_r:target_t:s0:c0".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn new_security_context_role_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/role_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let process_class = policy.classes().get_by_name(b"process").expect("process class");
    let actual = policy.compute_create_context(&source, &target, Some(process_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:transition_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn compute_create_context_role_transition_not_allowed() {
    let policy_bytes =
        include_bytes!("../../testdata/policies/prebuilt/role_transition_not_allowed_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:transition_r:target_t:s0:c0".into())
        .expect("valid expected security context");

    // Role-allow rules are not checked during `compute_create_context()`; they are checked
    // during `PolicyIndex::compute_access_decision()` on the "process" class.
    assert_eq!(expected, actual);
    assert!(policy.validate_security_context(&actual).is_ok());
}

#[test]
fn compute_create_context_type_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/type_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:object_r:transition_t:s0:c0".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn new_security_context_type_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/type_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let process_class = policy.classes().get_by_name(b"process").expect("process class");
    let actual = policy.compute_create_context(&source, &target, Some(process_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:source_r:transition_t:s0:c0-s2:c0.c1".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn compute_create_context_range_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/range_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let file_class = policy.classes().get_by_name(b"file").expect("file class");
    let actual = policy.compute_create_context(&source, &target, Some(file_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:object_r:target_t:s1:c1-s2:c1.c2".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn new_security_context_range_transition() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/range_transition_policy");
    let policy = parse_and_validate(policy_bytes);
    let source = policy
        .parse_security_context(b"source_u:source_r:source_t:s0:c0-s2:c0.c1".into())
        .expect("valid source security context");
    let target = policy
        .parse_security_context(b"target_u:target_r:target_t:s1:c1".into())
        .expect("valid target security context");

    let process_class = policy.classes().get_by_name(b"process").expect("process class");
    let actual = policy.compute_create_context(&source, &target, Some(process_class), &[]);
    let expected: SecurityContext = policy
        .parse_security_context(b"source_u:source_r:source_t:s1:c1-s2:c1.c2".into())
        .expect("valid expected security context");

    assert_eq!(expected, actual);
}

#[test]
fn access_vector_formats() {
    assert_eq!(format!("{:x}", AccessVector::NONE), "0");
    assert_eq!(format!("{:x}", AccessVector::ALL), "ffffffff");
    assert_eq!(format!("{:?}", AccessVector::NONE), "AccessVector(00000000)");
    assert_eq!(format!("{:?}", AccessVector::ALL), "AccessVector(ffffffff)");
}

#[test]
fn policy_genfscon_root_path() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/genfscon_policy");
    let policy = parse_and_validate(policy_bytes);

    assert!(policy.has_genfscon_for_fs("fs_with_path_rules".into()));
    assert!(policy.has_genfscon_for_fs("fs_2_with_path_rules".into()));
    assert!(!policy.has_genfscon_for_fs("unknown_fs".into()));

    {
        let context = policy.genfscon_label_for_fs_and_path(
            "fs_with_path_rules".into(),
            "/".into(),
            /* class_id = */ None,
        );
        assert_eq!(
            policy.serialize_security_context(&context.unwrap()),
            b"system_u:object_r:fs_with_path_rules_t:s0"
        );
    }
    {
        let context = policy.genfscon_label_for_fs_and_path(
            "fs_2_with_path_rules".into(),
            "/".into(),
            /* class_id = */ None,
        );
        assert_eq!(
            policy.serialize_security_context(&context.unwrap()),
            b"system_u:object_r:fs_2_with_path_rules_t:s0"
        );
    }
}

#[test]
fn policy_genfscon_subpaths() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/genfscon_policy");
    let policy = parse_and_validate(policy_bytes);

    let path_label_expectations = [
        // Matching paths defined in the policy:
        //    /a1/    -> fs_with_path_rules_a1_t
        //    /a1/b/c -> fs_with_path_rules_a1_b_c_t
        ("/a1/", "system_u:object_r:fs_with_path_rules_a1_t:s0"),
        ("/a1/b", "system_u:object_r:fs_with_path_rules_a1_t:s0"),
        ("/a1/b/c", "system_u:object_r:fs_with_path_rules_a1_b_c_t:s0"),
        // Matching paths defined in the policy:
        //    /a2/b    -> fs_with_path_rules_a2_b_t
        ("/a2/", "system_u:object_r:fs_with_path_rules_t:s0"),
        ("/a2/b/c/d", "system_u:object_r:fs_with_path_rules_a2_b_t:s0"),
        // Matching paths defined in the policy:
        //    /a3    -> fs_with_path_rules_a3_t
        ("/a3/b/c/d", "system_u:object_r:fs_with_path_rules_a3_t:s0"),
    ];
    for (path, expected_label) in path_label_expectations {
        let context = policy.genfscon_label_for_fs_and_path(
            "fs_with_path_rules".into(),
            path.into(),
            /* class_id = */ None,
        );
        assert_eq!(policy.serialize_security_context(&context.unwrap()), expected_label.as_bytes());
    }
}

#[test]
fn policy_genfscon_mixed_order() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/genfscon_policy");
    let policy = parse_and_validate(policy_bytes);

    let path_label_expectations = [
        ("/", "system_u:object_r:fs_mixed_order_t:s0"),
        ("/a", "system_u:object_r:fs_mixed_order_a_t:s0"),
        ("/a/a", "system_u:object_r:fs_mixed_order_a_a_t:s0"),
        ("/a/b", "system_u:object_r:fs_mixed_order_a_b_t:s0"),
        ("/a/b/c", "system_u:object_r:fs_mixed_order_a_b_t:s0"),
    ];
    for (path, expected_label) in path_label_expectations {
        let context = policy.genfscon_label_for_fs_and_path(
            "fs_mixed_order".into(),
            path.into(),
            /* class_id = */ None,
        );
        assert_eq!(policy.serialize_security_context(&context.unwrap()), expected_label.as_bytes());
    }
}

#[test]
fn policy_genfscon_literal_wildcards_without_policycap() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/genfscon_policy");
    let policy = parse_and_validate(policy_bytes);
    assert!(!policy.has_policycap(PolicyCap::GenfsSeclabelWildcard));

    let path_label_expectations = [
        ("/", "system_u:object_r:fs_literal_wildcards_t:s0"),
        ("/ab", "system_u:object_r:fs_literal_wildcards_t:s0"),
        ("/axb", "system_u:object_r:fs_literal_wildcards_t:s0"),
        ("/a*b", "system_u:object_r:fs_literal_wildcards_star_t:s0"),
        ("/a*b/child", "system_u:object_r:fs_literal_wildcards_star_t:s0"),
        ("/cxd", "system_u:object_r:fs_literal_wildcards_t:s0"),
        ("/c?d", "system_u:object_r:fs_literal_wildcards_qmark_t:s0"),
        ("/c?d/child", "system_u:object_r:fs_literal_wildcards_qmark_t:s0"),
    ];
    for (path, expected_label) in path_label_expectations {
        let context = policy.genfscon_label_for_fs_and_path(
            "fs_literal_wildcards".into(),
            path.into(),
            /* class_id = */ None,
        );
        assert_eq!(
            policy.serialize_security_context(&context.unwrap()),
            expected_label.as_bytes(),
            "path={path}"
        );
    }
}

#[test]
fn policy_genfscon_wildcard() {
    let policy_bytes = include_bytes!("../../testdata/policies/prebuilt/genfscon_wildcard_policy");
    let policy = parse_and_validate(policy_bytes);
    assert!(policy.has_policycap(PolicyCap::GenfsSeclabelWildcard));

    // Confirm a compiled root rule (suffixed with trailing `*` by `checkpolicy` when
    // `genfs_seclabel_wildcard` is set) matches both `/` and unmatched descendant paths.
    for path in ["/", "/unmatched"] {
        let context = assert_no_alloc(|| {
            policy.genfscon_label_for_fs_and_path(
                "fs_wc".into(),
                path.into(),
                /* class_id = */ None,
            )
        })
        .unwrap();
        assert_eq!(
            policy.serialize_security_context(context),
            b"system_u:object_r:fs_wc_root_t:s0",
            "path={path}"
        );
    }

    // Verify class-specific wildcard rules and symlink behavior via PolicyIndex.
    let mut policy_with_symlinks = policy.clone();
    policy_with_symlinks.policy_capabilities = PolicyCapSet::from_ids([
        PolicyCap::GenfsSeclabelWildcard,
        PolicyCap::GenfsSeclabelSymlinks,
    ]);

    let index = PolicyIndex::new(policy).expect("build policy index");
    let dir_ctx = assert_no_alloc(|| {
        index.genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/typed/mynode".into(),
            Some(FileClass::Dir.into()),
        )
    })
    .unwrap();
    assert_eq!(
        index.serialize_security_context(dir_ctx),
        b"system_u:object_r:fs_wc_typed_dir_t:s0"
    );
    let file_ctx = assert_no_alloc(|| {
        index.genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/typed/mynode/leaf".into(),
            Some(FileClass::File.into()),
        )
    })
    .unwrap();
    assert_eq!(
        index.serialize_security_context(file_ctx),
        b"system_u:object_r:fs_wc_typed_file_t:s0"
    );
    // An unmatched non-symlink class skips class-specific wildcard rules and falls back to root.
    let fifo_ctx = index
        .genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/typed/mynode".into(),
            Some(FileClass::FifoFile.into()),
        )
        .unwrap();
    assert_eq!(index.serialize_security_context(fifo_ctx), b"system_u:object_r:fs_wc_root_t:s0");
    // Without `genfs_seclabel_symlinks`, symlinks receive the root label (`/*` matches `/`).
    let lnk_ctx = index
        .genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/typed/mynode".into(),
            Some(FileClass::LnkFile.into()),
        )
        .unwrap();
    assert_eq!(index.serialize_security_context(lnk_ctx), b"system_u:object_r:fs_wc_root_t:s0");

    // With both `genfs_seclabel_wildcard` and `genfs_seclabel_symlinks` enabled, symlink
    // wildcard rules match by path and fall back to root when unmatched.
    let symlinks_index =
        PolicyIndex::new(policy_with_symlinks).expect("build policy index with symlinks");
    let matched_lnk_ctx = symlinks_index
        .genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/typed/mynode".into(),
            Some(FileClass::LnkFile.into()),
        )
        .unwrap();
    assert_eq!(
        symlinks_index.serialize_security_context(matched_lnk_ctx),
        b"system_u:object_r:fs_wc_typed_lnk_t:s0"
    );
    let unmatched_lnk_ctx = symlinks_index
        .genfscon_label_for_fs_and_path(
            "fs_wc".into(),
            "/unmatched".into(),
            Some(FileClass::LnkFile.into()),
        )
        .unwrap();
    assert_eq!(
        symlinks_index.serialize_security_context(unmatched_lnk_ctx),
        b"system_u:object_r:fs_wc_root_t:s0"
    );
}

fn set_type_bounds_for_test(policy: &mut Policy, child: &[u8], parent: Option<&[u8]>) -> TypeId {
    let parent_id = parent.map(|name| policy.types.get_by_name(name).unwrap().id());
    let child_id = policy.types.get_by_name(child).unwrap().id();
    policy.types.set_bounds_for_test(child_id, parent_id);
    child_id
}

fn is_allowed_by_access_decision(
    policy: &Policy,
    source_type: TypeId,
    target_type: TypeId,
    target_class: &str,
    permission: &str,
) -> bool {
    let base = policy.initial_context(InitialSid::Kernel);
    let source =
        SecurityContext::new(base.user(), base.role(), source_type, base.mls_range().clone());
    let target =
        SecurityContext::new(base.user(), base.role(), target_type, base.mls_range().clone());
    let class = policy.classes().get_by_name(target_class.as_bytes()).expect("class not found");
    let permission_id =
        policy.find_permission_id_by_name(class, permission).expect("permission not found");
    let permission_bit = AccessVector::from(permission_id);
    let access_decision = policy.compute_access_decision(&source, &target, class);
    permission_bit == access_decision.allow & permission_bit
}

#[test]
fn typebounds_query_time_enforcement_for_unvalidated_binary_policies() {
    // Case 1: Child has `allow` permissions that exceed its `typebounds` parent.
    let security_server_policy_bytes =
        include_bytes!("../../testdata/micro_policies/security_server_tests_policy");
    let mut policy = parse_and_validate(security_server_policy_bytes);
    let type0_id = set_type_bounds_for_test(&mut policy, b"type0", Some(b"unconfined_t"));
    assert!(!is_allowed_by_access_decision(&policy, type0_id, type0_id, "process", "fork"));
    assert!(!is_allowed_by_access_decision(&policy, type0_id, type0_id, "class0", "perm0"));

    // Case 2: Paired `(parent_s, child_t)` is allowed without `(parent_s, parent_t)`, which
    // `checkpolicy` refuses to compile. `(child_s, child_t)` must still be denied because it is
    // bounded by `(parent_s, parent_t)`, while standalone `(parent_s, child_t)` remains allowed.
    let composite_policy_bytes =
        include_bytes!("../../testdata/policies/prebuilt/with_unlabeled_access_domain_policy");
    let mut policy = parse_and_validate(composite_policy_bytes);
    let child_s = set_type_bounds_for_test(&mut policy, b"allowed_t", Some(b"unconfined_t"));
    let parent_s = policy.types().get_by_name(b"unconfined_t").unwrap().id();
    let child_t = set_type_bounds_for_test(&mut policy, b"unlabeled_t", Some(b"devnull_t"));
    assert!(is_allowed_by_access_decision(&policy, parent_s, child_t, "process", "getsched"));
    assert!(!is_allowed_by_access_decision(&policy, child_s, child_t, "process", "getsched"));
}
