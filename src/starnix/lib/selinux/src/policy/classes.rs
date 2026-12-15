// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use std::num::NonZeroU16;

use fuchsia_rcu::RcuDroppable;
use selinux_policy_derive::{HasName, HasPolicyId, Parse, Serialize, Validate};

use super::Policy;
use super::access_vector::AccessVector;
use super::constraints::Constraint;
use super::error::{ParseError, SerializeError, ValidateError};
use super::id_type::IdType;
use super::indexed::IdAndNameIndexed;
use super::parser::{Array, PolicyCursor, PolicyWriter};
use super::permissions::Permission;
use super::traits::{Parse, PolicyId, Serialize, Validate};

/// Tag type for type safety of policy class identifiers.
#[derive(Copy, Clone, Debug, Hash, Eq, PartialEq, RcuDroppable)]
pub struct ClassTag;

/// Identifies a class within a policy.
pub type ClassId = IdType<NonZeroU16, ClassTag>;

#[derive(Parse, Serialize)]
struct BinaryClassMetadata {
    key_length: u32,
    common_key_length: u32,
    id: u32,
    /// Included in the policy to allow allocation of index structures to be optimized.
    permission_primary_names_count: u32,
    permission_count: u32,
    constraint_count: u32,
}

/// Rule for computing default user, role, or type when creating an object of a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Parse, Serialize, Validate)]
#[policy(wire_type = u32)]
pub enum ClassDefault {
    Unspecified = 0,
    Source = 1,
    Target = 2,
}

/// Rule for computing default MLS range when creating an object of a class.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Parse, Serialize, Validate)]
#[policy(wire_type = u32)]
pub enum ClassDefaultRange {
    Unspecified = 0,
    SourceLow = 1,
    SourceHigh = 2,
    SourceLowHigh = 3,
    TargetLow = 4,
    TargetHigh = 5,
    TargetLowHigh = 6,
    /// The new range is the intersection of the source and target ranges: the greatest of the
    /// two low levels, and the least of the two high levels.
    Glblub = 7,
}

/// Set of rules for computing default security context fields for a class.
#[derive(Clone, Copy, Debug, Parse, Serialize, Validate)]
pub struct ClassDefaults {
    default_user: ClassDefault,
    default_role: ClassDefault,
    default_range: ClassDefaultRange,
    default_type: ClassDefault,
}

impl ClassDefaults {
    pub fn user(&self) -> ClassDefault {
        self.default_user
    }

    pub fn role(&self) -> ClassDefault {
        self.default_role
    }

    pub fn range(&self) -> ClassDefaultRange {
        self.default_range
    }

    pub fn type_(&self) -> ClassDefault {
        self.default_type
    }
}

/// Parsed SELinux object class definition, including permissions and constraints.
#[derive(Clone, Debug, HasName, HasPolicyId)]
pub struct Class {
    id: ClassId,
    name: Box<[u8]>,
    common_name: Box<[u8]>,
    /// Included in the policy to allow allocation of index structures to be optimized.
    permission_primary_names_count: u32,
    permissions: IdAndNameIndexed<Box<[Permission]>>,
    constraints: Box<[Constraint]>,
    validate_transitions: Array<Constraint>,
    defaults: ClassDefaults,
}

impl Class {
    /// Name of the `common` from which this class inherits.
    ///
    /// For example, `common file { common_file_perm }` and
    /// `class file inherits file { file_perm }` yields a `Class` object
    /// for `file` with `self.common_name() == b"file"`.
    pub(super) fn common_name(&self) -> &[u8] {
        &self.common_name
    }

    pub(super) fn permissions(&self) -> &IdAndNameIndexed<Box<[Permission]>> {
        &self.permissions
    }

    pub(super) fn constraints(&self) -> &[Constraint] {
        &self.constraints
    }

    pub(super) fn validate_transitions(&self) -> &[Constraint] {
        &self.validate_transitions
    }

    pub(super) fn defaults(&self) -> &ClassDefaults {
        &self.defaults
    }
}

impl Parse for Class {
    fn parse(cursor: &mut PolicyCursor<'_>) -> Result<Self, ParseError> {
        let metadata = BinaryClassMetadata::parse(cursor)?;

        let id_val = metadata.id;
        let id = ClassId::from_u32(id_val).ok_or(ParseError::InvalidId { value: id_val })?;

        let name_len = metadata.key_length as usize;
        let name = Box::from(cursor.read_bytes(name_len)?);

        let common_name_len = metadata.common_key_length as usize;
        let common_name = Box::from(cursor.read_bytes(common_name_len)?);

        let permissions_count = metadata.permission_count as usize;
        let permissions = IdAndNameIndexed::new(
            cursor.parse_elements(permissions_count)?,
            AccessVector::MAX_PERMISSIONS,
        )?;

        let constraint_count = metadata.constraint_count as usize;
        let constraints = cursor.parse_elements(constraint_count)?;

        let validate_transitions = Array::<Constraint>::parse(cursor)?;
        let defaults = ClassDefaults::parse(cursor)?;

        Ok(Self {
            id,
            name,
            common_name,
            permission_primary_names_count: metadata.permission_primary_names_count,
            permissions,
            constraints,
            validate_transitions,
            defaults,
        })
    }
}

impl Serialize for Class {
    fn serialize(&self, writer: &mut PolicyWriter<'_>) -> Result<(), SerializeError> {
        let metadata = BinaryClassMetadata {
            key_length: self.name.len() as u32,
            common_key_length: self.common_name.len() as u32,
            id: self.id.as_u32(),
            permission_primary_names_count: self.permission_primary_names_count,
            permission_count: self.permissions.len() as u32,
            constraint_count: self.constraints.len() as u32,
        };
        metadata.serialize(writer)?;

        writer.write_bytes(&self.name);
        writer.write_bytes(&self.common_name);

        self.permissions.serialize(writer)?;
        self.constraints.serialize(writer)?;
        self.validate_transitions.serialize(writer)?;
        self.defaults.serialize(writer)?;
        Ok(())
    }
}

impl Validate for Class {
    fn validate(&self, policy: &Policy) -> Result<(), ValidateError> {
        self.permissions.validate(policy)?;
        self.constraints.validate(policy)?;
        if self.constraints.iter().any(Constraint::uses_task_context) {
            return Err(ValidateError::InvalidConstraintTermSequence);
        }
        self.validate_transitions.validate(policy)?;
        self.defaults.validate(policy)?;

        let mut common_permissions_count = 0;
        if !self.common_name.is_empty() {
            let common_symbol =
                policy.common_symbols.get_by_name(&self.common_name).ok_or_else(|| {
                    ValidateError::UndefinedCommonSymbol { name: self.common_name.as_ref().into() }
                })?;
            common_permissions_count = common_symbol.permissions().len();
        }

        let expected_at_most = self.permissions.len() + common_permissions_count;
        if self.permission_primary_names_count > expected_at_most as u32 {
            return Err(ValidateError::InvalidPrimaryNamesCount {
                expected_at_most: expected_at_most as u32,
                found: self.permission_primary_names_count,
            });
        }

        Ok(())
    }
}

impl Validate for ClassId {
    fn validate(&self, policy: &Policy) -> Result<(), ValidateError> {
        policy
            .classes
            .get_by_id(*self)
            .map(|_| ())
            .ok_or_else(|| ValidateError::UnknownId { kind: "class", id: self.as_u32() })
    }
}

#[cfg(test)]
mod tests {
    use super::{PolicyCursor, *};
    use crate::policy::metadata::PolicyVersion;
    use crate::policy::parser::PolicyWriter;
    use crate::policy::traits::{HasName, HasPolicyId};

    #[test]
    fn test_class_defaults_parse_and_serialize() {
        let data = [
            1, 0, 0, 0, // default_user = 1 (Source)
            2, 0, 0, 0, // default_role = 2 (Target)
            6, 0, 0, 0, // default_range = 6 (TargetLowHigh)
            1, 0, 0, 0, // default_type = 1 (Source)
        ];
        let mut cursor = PolicyCursor::new(&data);
        let defaults = ClassDefaults::parse(&mut cursor).unwrap();
        assert_eq!(defaults.user(), ClassDefault::Source);
        assert_eq!(defaults.role(), ClassDefault::Target);
        assert_eq!(defaults.range(), ClassDefaultRange::TargetLowHigh);
        assert_eq!(defaults.type_(), ClassDefault::Source);

        let mut writer = Vec::new();
        let mut policy_writer = PolicyWriter::new(PolicyVersion::V33, &mut writer);
        defaults.serialize(&mut policy_writer).unwrap();
        assert_eq!(writer, data);
    }

    #[test]
    fn test_minimal_class_parse_and_serialize() {
        let data = [
            // BinaryClassMetadata
            4, 0, 0, 0, // key_length = 4
            0, 0, 0, 0, // common_key_length = 0
            1, 0, 0, 0, // id = 1
            0, 0, 0, 0, // permission_primary_names_count = 0
            0, 0, 0, 0, // permission_count = 0
            0, 0, 0, 0, // constraint_count = 0
            116, 101, 115, 116, // name: "test"
            0, 0, 0, 0, // validate_transitions (Array count = 0)
            // defaults (all Unspecified = 0)
            0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
        ];
        let mut cursor = PolicyCursor::new(&data);
        let class = Class::parse(&mut cursor).unwrap();
        assert_eq!(class.id(), ClassId::from_u32(1).unwrap());
        assert_eq!(class.name(), b"test");
        assert!(class.common_name().is_empty());
        assert!(class.permissions().is_empty());
        assert!(class.constraints().is_empty());
        assert!(class.validate_transitions().is_empty());

        let mut writer = Vec::new();
        let mut policy_writer = PolicyWriter::new(PolicyVersion::V33, &mut writer);
        class.serialize(&mut policy_writer).unwrap();
        assert_eq!(writer, data);
    }

    #[test]
    fn test_class_validate_transitions_and_task_context_rules() {
        let policy = Policy::parse_and_validate(include_bytes!(
            "../../testdata/policies/prebuilt/minimal_policy"
        ));

        // Build a single-term Constraint referencing `u3 == { user 1 }` (TASK_FLAG | USER).
        let u3_constraint = [
            0u32, // permissions = 0
            1,    // nexpr = 1
            5,    // NAME_EXPR
            0x11, // TASK_FLAG (0x10) | USER (0x1)
            1,    // EQ
            // IdSet containing user ID 1
            64, 64, 1, 0, 1, 0, // empty ConstraintSets (7 u32s)
            64, 0, 0, 64, 0, 0, 0,
        ];
        let build_class = |constraints: &[&[u32]], validate_transitions: &[&[u32]]| {
            let mut buf = Vec::new();
            let write_u32s = |buf: &mut Vec<u8>, words: &[u32]| {
                buf.extend(words.iter().flat_map(|w| w.to_le_bytes()));
            };
            write_u32s(&mut buf, &[4, 0, 1, 0, 0, constraints.len() as u32]);
            buf.extend_from_slice(b"test");
            for constraint in constraints {
                write_u32s(&mut buf, constraint);
            }
            write_u32s(&mut buf, &[validate_transitions.len() as u32]);
            for vt in validate_transitions {
                write_u32s(&mut buf, vt);
            }
            write_u32s(&mut buf, &[0, 0, 0, 0]); // defaults
            buf
        };

        // 1. Valid: `u3` in `validate_transitions` passes parse, serialize round-trip, and validate.
        let class_bytes = build_class(&[], &[&u3_constraint]);
        let mut cursor = PolicyCursor::new(&class_bytes);
        let class = Class::parse(&mut cursor).unwrap();
        assert_eq!(class.validate_transitions().len(), 1);
        assert!(class.validate(&policy).is_ok());

        let mut serialized = Vec::new();
        let mut writer = PolicyWriter::new(PolicyVersion::V33, &mut serialized);
        class.serialize(&mut writer).unwrap();
        assert_eq!(serialized, class_bytes);

        // 2. Invalid: `u3` in regular `constraints` is rejected by `Class::validate`.
        let bad_constraint_class = build_class(&[&u3_constraint], &[]);
        let mut cursor = PolicyCursor::new(&bad_constraint_class);
        let class = Class::parse(&mut cursor).unwrap();
        assert_eq!(class.validate(&policy), Err(ValidateError::InvalidConstraintTermSequence));

        // 3. Invalid: malformed postfix expression in `validate_transitions` is rejected.
        let bad_vt_stack_class = build_class(&[], &[&[0, 1, 1, 0, 0]]); // perms=0, nexpr=1, NOT
        let mut cursor = PolicyCursor::new(&bad_vt_stack_class);
        let class = Class::parse(&mut cursor).unwrap();
        assert_eq!(class.validate(&policy), Err(ValidateError::InvalidConstraintTermSequence));
    }
}
