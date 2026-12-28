// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! When types in `object_record` are versioned, legacy definitions and migration
//! implementations should be placed in this module.

use super::{
    AttributeId, AttributeKeyV32, BytesAndNodes, CasefoldString, ChildValue, ChildValueV32,
    DirTypeV70, EncryptedCasefoldChild, EncryptedChild, EncryptionKeyV70, EncryptionKeysV70,
    ExtendedAttributeValueV32, ExtentValueV38, ExtentValueV65, FscryptDirInfoV70,
    FscryptFilenamesModeV70, FscryptPolicyFlags, FsverityMetadataV50, Item, ObjectAttributesV68,
    ObjectKeyDataV71, ObjectKeyV71, ObjectKindV70, ObjectValueV70, PosixAttributesV32, ProjectId,
    ProjectPropertyV32, TimestampV49,
};
use crate::serialized_types::{Migrate, Versioned, migrate_nodefault, migrate_to_version};
use fprint::TypeFingerprint;
use fxfs_crypto::WrappingKeyId;
use fxfs_macros::SerializeKey;
use serde::de::Error as SerdeError;
use serde::{Deserialize, Deserializer, Serialize};

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct FscryptDirInfoV59 {
    wrapping_key_id: WrappingKeyId,
    flags: FscryptPolicyFlags,
}

impl From<WrappingKeyId> for FscryptDirInfoV59 {
    fn from(wrapping_key_id: WrappingKeyId) -> Self {
        Self { wrapping_key_id, flags: FscryptPolicyFlags::PAD_16 }
    }
}

impl From<FscryptDirInfoV59> for FscryptDirInfoV70 {
    fn from(old: FscryptDirInfoV59) -> Self {
        Self {
            wrapping_key_id: old.wrapping_key_id,
            flags: old.flags,
            filenames_mode: FscryptFilenamesModeV70::Aes256Cts,
        }
    }
}

#[derive(Migrate, Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[migrate_to_version(DirTypeV70)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum DirTypeV59 {
    Normal,
    Encrypted(FscryptDirInfoV59),
    LegacyCasefold,
    Casefold,
    EncryptedCasefold(FscryptDirInfoV59),
}

#[derive(Migrate, Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[migrate_to_version(ObjectKindV70)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectKindV62 {
    File {
        refs: u64,
    },
    Directory {
        sub_dirs: u64,
        dir_type: DirTypeV59,
    },
    Graveyard,
    Symlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    EncryptedSymlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    NonInlineSymlink {
        refs: u64,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum EncryptionKeyV69 {
    LegacyFxfs(#[serde(deserialize_with = "reject_legacy_key")] fxfs_crypto::FxfsKey),
    FscryptInoLblk32File { key_identifier: [u8; 16] },
    FscryptInoLblk32Dir { key_identifier: [u8; 16], nonce: [u8; 16] },
    FxfsSingleKey(fxfs_crypto::FxfsKey),
    FscryptInoLblk64File { key_identifier: [u8; 16] },
    FscryptInoLblk64Dir { key_identifier: [u8; 16], nonce: [u8; 16] },
    Fxfs(fxfs_crypto::FxfsKey),
}

impl From<EncryptionKeyV69> for EncryptionKeyV70 {
    fn from(old: EncryptionKeyV69) -> Self {
        match old {
            EncryptionKeyV69::LegacyFxfs(key) => EncryptionKeyV70::LegacyFxfs(key),
            EncryptionKeyV69::FscryptInoLblk32File { key_identifier } => {
                EncryptionKeyV70::FscryptInoLblk32File { key_identifier }
            }
            EncryptionKeyV69::FscryptInoLblk32Dir { key_identifier, nonce } => {
                EncryptionKeyV70::FscryptInoLblk32Dir { key_identifier, nonce }
            }
            EncryptionKeyV69::FxfsSingleKey(key) => EncryptionKeyV70::FxfsSingleKey(key),
            EncryptionKeyV69::FscryptInoLblk64File { key_identifier } => {
                EncryptionKeyV70::FscryptInoLblk64File { key_identifier }
            }
            EncryptionKeyV69::FscryptInoLblk64Dir { key_identifier, nonce } => {
                EncryptionKeyV70::FscryptInoLblk64Dir { key_identifier, nonce }
            }
            EncryptionKeyV69::Fxfs(key) => EncryptionKeyV70::Fxfs(key),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct EncryptionKeysV69(Vec<(u64, EncryptionKeyV69)>);

impl From<EncryptionKeysV69> for EncryptionKeysV70 {
    fn from(old: EncryptionKeysV69) -> Self {
        Self(old.0.into_iter().map(|(id, key)| (id, key.into())).collect())
    }
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV70)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV69 {
    None,
    Some,
    Object { kind: ObjectKindV62, attributes: ObjectAttributesV68, legacy_allocated_size: u64 },
    Keys(EncryptionKeysV69),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV65),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
    BlobMetadataAttribute { size: u64, uncompressed_size: u64 },
    AllocatedSize(u64),
}

pub type ObjectItemV69 = Item<ObjectKeyV68, ObjectValueV69>;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum DirTypeV54 {
    Normal,
    Encrypted(WrappingKeyId),
    LegacyCasefold,
    Casefold,
    EncryptedCasefold(WrappingKeyId),
}

impl From<DirTypeV54> for DirTypeV59 {
    fn from(old: DirTypeV54) -> Self {
        match old {
            DirTypeV54::Normal => DirTypeV59::Normal,
            DirTypeV54::Encrypted(wrapping_key_id) => DirTypeV59::Encrypted(wrapping_key_id.into()),
            DirTypeV54::LegacyCasefold => DirTypeV59::LegacyCasefold,
            DirTypeV54::Casefold => DirTypeV59::Casefold,
            DirTypeV54::EncryptedCasefold(wrapping_key_id) => {
                DirTypeV59::EncryptedCasefold(wrapping_key_id.into())
            }
        }
    }
}

#[derive(Migrate, Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[migrate_to_version(ObjectKindV62)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectKindV59 {
    File {
        refs: u64,
    },
    Directory {
        sub_dirs: u64,
        dir_type: DirTypeV59,
    },
    Graveyard,
    Symlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    EncryptedSymlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
}

#[derive(Migrate, Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[migrate_to_version(ObjectKindV59)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectKindV54 {
    File {
        refs: u64,
    },
    Directory {
        sub_dirs: u64,
        dir_type: DirTypeV54,
    },
    Graveyard,
    Symlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    EncryptedSymlink {
        refs: u64,
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
}

fn reject_legacy_key<'de, D: Deserializer<'de>>(_: D) -> Result<fxfs_crypto::FxfsKey, D::Error> {
    Err(SerdeError::custom("LegacyFxfs keys are no longer supported"))
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum EncryptionKeyV56 {
    LegacyFxfs(#[serde(deserialize_with = "reject_legacy_key")] fxfs_crypto::FxfsKey),
    FscryptInoLblk32File { key_identifier: [u8; 16] },
    FscryptInoLblk32Dir { key_identifier: [u8; 16], nonce: [u8; 16] },
    Fxfs(fxfs_crypto::FxfsKey),
}

impl From<EncryptionKeyV56> for EncryptionKeyV59 {
    fn from(old: EncryptionKeyV56) -> Self {
        match old {
            EncryptionKeyV56::LegacyFxfs(key) => EncryptionKeyV59::LegacyFxfs(key),
            EncryptionKeyV56::FscryptInoLblk32File { key_identifier } => {
                EncryptionKeyV59::FscryptInoLblk32File { key_identifier }
            }
            EncryptionKeyV56::FscryptInoLblk32Dir { key_identifier, nonce } => {
                EncryptionKeyV59::FscryptInoLblk32Dir { key_identifier, nonce }
            }
            EncryptionKeyV56::Fxfs(key) => EncryptionKeyV59::Fxfs(key),
        }
    }
}

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct EncryptionKeysV56(Vec<(u64, EncryptionKeyV56)>);

#[cfg(test)]
impl EncryptionKeysV56 {
    pub fn new(keys: Vec<(u64, EncryptionKeyV56)>) -> Self {
        Self(keys)
    }
}

impl From<EncryptionKeysV56> for EncryptionKeysV59 {
    fn from(old: EncryptionKeysV56) -> Self {
        Self(old.0.into_iter().map(|(id, key)| (id, key.into())).collect())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum EncryptionKeyV59 {
    LegacyFxfs(#[serde(deserialize_with = "reject_legacy_key")] fxfs_crypto::FxfsKey),
    FscryptInoLblk32File { key_identifier: [u8; 16] },
    FscryptInoLblk32Dir { key_identifier: [u8; 16], nonce: [u8; 16] },
    Fxfs(fxfs_crypto::FxfsKey),
    FscryptInoLblk64File { key_identifier: [u8; 16] },
    FscryptInoLblk64Dir { key_identifier: [u8; 16], nonce: [u8; 16] },
}

impl From<EncryptionKeyV59> for EncryptionKeyV69 {
    fn from(old: EncryptionKeyV59) -> Self {
        match old {
            EncryptionKeyV59::LegacyFxfs(key) => EncryptionKeyV69::LegacyFxfs(key),
            EncryptionKeyV59::FscryptInoLblk32File { key_identifier } => {
                EncryptionKeyV69::FscryptInoLblk32File { key_identifier }
            }
            EncryptionKeyV59::FscryptInoLblk32Dir { key_identifier, nonce } => {
                EncryptionKeyV69::FscryptInoLblk32Dir { key_identifier, nonce }
            }
            EncryptionKeyV59::Fxfs(key) => EncryptionKeyV69::FxfsSingleKey(key),
            EncryptionKeyV59::FscryptInoLblk64File { key_identifier } => {
                EncryptionKeyV69::FscryptInoLblk64File { key_identifier }
            }
            EncryptionKeyV59::FscryptInoLblk64Dir { key_identifier, nonce } => {
                EncryptionKeyV69::FscryptInoLblk64Dir { key_identifier, nonce }
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct EncryptionKeysV59(Vec<(u64, EncryptionKeyV59)>);

impl From<EncryptionKeysV59> for EncryptionKeysV69 {
    fn from(old: EncryptionKeysV59) -> Self {
        Self(old.0.into_iter().map(|(id, key)| (id, key.into())).collect())
    }
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV69)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV68 {
    None,
    Some,
    Object { kind: ObjectKindV62, attributes: ObjectAttributesV68, legacy_allocated_size: u64 },
    Keys(EncryptionKeysV59),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV65),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
    BlobMetadataAttribute { size: u64, uncompressed_size: u64 },
    AllocatedSize(u64),
}

#[derive(
    Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyDataV71)]
pub enum ObjectKeyDataV68 {
    Object,
    Keys,
    Attribute(AttributeId, AttributeKeyV32),
    Child {
        name: String,
    },
    GraveyardEntry {
        object_id: u64,
    },
    Project {
        project_id: ProjectId,
        property: ProjectPropertyV32,
    },
    ExtendedAttribute {
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    GraveyardAttributeEntry {
        object_id: u64,
        attribute_id: AttributeId,
    },
    EncryptedCasefoldChild(EncryptedCasefoldChild),
    LegacyCasefoldChild(CasefoldString),
    EncryptedChild(EncryptedChild),
    CasefoldChild {
        hash_code: u32,
        name: String,
    },
    PosixOwner {
        owner: super::PosixOwnerV63,
    },
    GraveyardTrimEntry {
        object_id: u64,
    },
    AllocatedSize,
}

#[derive(
    Migrate,
    Clone,
    Debug,
    PartialEq,
    Serialize,
    Deserialize,
    SerializeKey,
    TypeFingerprint,
    Versioned,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyV71)]
#[migrate_nodefault]
pub struct ObjectKeyV68 {
    object_id: u64,
    data: ObjectKeyDataV68,
}

pub type ObjectItemV70 = Item<ObjectKeyV68, super::ObjectValueV70>;

impl From<ObjectItemV70> for super::ObjectItemV71 {
    fn from(item: ObjectItemV70) -> Self {
        Self { key: item.key.into(), value: item.value }
    }
}

pub type ObjectItemV68 = Item<ObjectKeyV68, ObjectValueV68>;

impl From<ObjectItemV68> for ObjectItemV69 {
    fn from(item: ObjectItemV68) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

impl From<ObjectItemV69> for ObjectItemV70 {
    fn from(item: ObjectItemV69) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV66 {
    None,
    Some,
    Object { kind: ObjectKindV62, attributes: ObjectAttributesV49 },
    Keys(EncryptionKeysV59),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV65),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
    BlobMetadataAttribute { size: u64, uncompressed_size: u64 },
}

impl From<ObjectValueV66> for ObjectValueV68 {
    fn from(old: ObjectValueV66) -> Self {
        match old {
            ObjectValueV66::None => ObjectValueV68::None,
            ObjectValueV66::Some => ObjectValueV68::Some,
            ObjectValueV66::Object { kind, attributes } => ObjectValueV68::Object {
                kind,
                attributes: ObjectAttributesV68 {
                    creation_time: attributes.creation_time,
                    modification_time: attributes.modification_time,
                    project_id: attributes.project_id,
                    posix_attributes: attributes.posix_attributes,
                    access_time: attributes.access_time,
                    change_time: attributes.change_time,
                },
                legacy_allocated_size: attributes.allocated_size,
            },
            ObjectValueV66::Keys(keys) => ObjectValueV68::Keys(keys),
            ObjectValueV66::Attribute { size, has_overwrite_extents } => {
                ObjectValueV68::Attribute { size, has_overwrite_extents }
            }
            ObjectValueV66::Extent(extent) => ObjectValueV68::Extent(extent),
            ObjectValueV66::Child(child) => ObjectValueV68::Child(child),
            ObjectValueV66::Trim => ObjectValueV68::Trim,
            ObjectValueV66::BytesAndNodes(bn) => ObjectValueV68::BytesAndNodes(bn),
            ObjectValueV66::ExtendedAttribute(xattr) => ObjectValueV68::ExtendedAttribute(xattr),
            ObjectValueV66::VerifiedAttribute { size, fsverity_metadata } => {
                ObjectValueV68::VerifiedAttribute { size, fsverity_metadata }
            }
            ObjectValueV66::BlobMetadataAttribute { size, uncompressed_size } => {
                ObjectValueV68::BlobMetadataAttribute { size, uncompressed_size }
            }
        }
    }
}

pub type ObjectItemV66 = Item<ObjectKeyV63, ObjectValueV66>;

impl From<ObjectItemV66> for ObjectItemV68 {
    fn from(item: ObjectItemV66) -> Self {
        Self { key: item.key.into(), value: item.value.into() }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectAttributesV49 {
    pub creation_time: TimestampV49,
    pub modification_time: TimestampV49,
    #[serde(with = "crate::object_store::project_id::optional_project_id")]
    pub project_id: Option<ProjectId>,
    pub posix_attributes: Option<PosixAttributesV32>,
    pub allocated_size: u64,
    pub access_time: TimestampV49,
    pub change_time: TimestampV49,
}

#[derive(Migrate, Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV66)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV65 {
    None,
    Some,
    Object { kind: ObjectKindV62, attributes: ObjectAttributesV49 },
    Keys(EncryptionKeysV59),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV65),
    Child(ChildValueV32),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
}

pub type ObjectItemV65 = Item<ObjectKeyV63, ObjectValueV65>;

impl From<ObjectItemV65> for ObjectItemV66 {
    fn from(item: ObjectItemV65) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

#[derive(
    Migrate,
    Clone,
    Debug,
    Eq,
    Hash,
    PartialEq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TypeFingerprint,
    SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyDataV68)]
pub enum ObjectKeyDataV63 {
    Object,
    Keys,
    Attribute(AttributeId, AttributeKeyV32),
    Child {
        name: String,
    },
    GraveyardEntry {
        object_id: u64,
    },
    Project {
        project_id: ProjectId,
        property: ProjectPropertyV32,
    },
    ExtendedAttribute {
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    GraveyardAttributeEntry {
        object_id: u64,
        attribute_id: AttributeId,
    },
    EncryptedCasefoldChild(EncryptedCasefoldChild),
    LegacyCasefoldChild(CasefoldString),
    EncryptedChild(EncryptedChild),
    CasefoldChild {
        hash_code: u32,
        name: String,
    },
    PosixOwner {
        owner: super::PosixOwnerV63,
    },
}

#[derive(
    Migrate,
    Clone,
    Debug,
    Eq,
    Ord,
    Hash,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    SerializeKey,
    TypeFingerprint,
    Versioned,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyV68)]
#[migrate_nodefault]
pub struct ObjectKeyV63 {
    pub object_id: u64,
    pub data: ObjectKeyDataV63,
}
#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV65)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV62 {
    None,
    Some,
    Object { kind: ObjectKindV62, attributes: ObjectAttributesV49 },
    Keys(EncryptionKeysV59),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV38),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
}

pub type ObjectItemV63 = Item<ObjectKeyV63, ObjectValueV62>;

impl From<ObjectItemV63> for ObjectItemV65 {
    fn from(item: ObjectItemV63) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV62)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV59 {
    None,
    Some,
    Object { kind: ObjectKindV59, attributes: ObjectAttributesV49 },
    Keys(EncryptionKeysV59),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV38),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
}

pub type ObjectItemV59 = Item<ObjectKeyV54, ObjectValueV59>;

impl From<ObjectItemV59> for ObjectItemV62 {
    fn from(item: ObjectItemV59) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

#[derive(Migrate, Clone, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[migrate_to_version(ObjectValueV59)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV56 {
    None,
    Some,
    Object { kind: ObjectKindV54, attributes: ObjectAttributesV49 },
    Keys(EncryptionKeysV56),
    Attribute { size: u64, has_overwrite_extents: bool },
    Extent(ExtentValueV38),
    Child(ChildValue),
    Trim,
    BytesAndNodes(BytesAndNodes),
    ExtendedAttribute(ExtendedAttributeValueV32),
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
}

pub type ObjectItemV56 = Item<ObjectKeyV54, ObjectValueV56>;

impl From<ObjectItemV56> for ObjectItemV59 {
    fn from(item: ObjectItemV56) -> Self {
        Self { key: item.key, value: item.value.into() }
    }
}

pub type ObjectItemV62 = Item<ObjectKeyV54, ObjectValueV62>;

impl From<ObjectItemV62> for ObjectItemV63 {
    fn from(item: ObjectItemV62) -> Self {
        Self { key: item.key.into(), value: item.value }
    }
}

#[derive(
    Migrate,
    Clone,
    Debug,
    Eq,
    Hash,
    PartialEq,
    PartialOrd,
    Ord,
    Serialize,
    Deserialize,
    TypeFingerprint,
    SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyDataV63)]
pub enum ObjectKeyDataV54 {
    Object,
    Keys,
    Attribute(AttributeId, AttributeKeyV32),
    Child {
        name: String,
    },
    GraveyardEntry {
        object_id: u64,
    },
    Project {
        project_id: ProjectId,
        property: ProjectPropertyV32,
    },
    ExtendedAttribute {
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    GraveyardAttributeEntry {
        object_id: u64,
        attribute_id: AttributeId,
    },
    EncryptedCasefoldChild(EncryptedCasefoldChild),
    LegacyCasefoldChild(CasefoldString),
    EncryptedChild(EncryptedChild),
    CasefoldChild {
        hash_code: u32,
        name: String,
    },
}

#[derive(
    Migrate,
    Clone,
    Debug,
    Eq,
    Ord,
    Hash,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    SerializeKey,
    TypeFingerprint,
    Versioned,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[migrate_to_version(ObjectKeyV63)]
#[migrate_nodefault]
pub struct ObjectKeyV54 {
    pub object_id: u64,
    pub data: ObjectKeyDataV54,
}

#[cfg(test)]
mod tests {
    use super::{
        DirTypeV59, EncryptionKeyV59, EncryptionKeyV69, EncryptionKeysV59, EncryptionKeysV69,
        FscryptDirInfoV59, ObjectAttributesV68, ObjectKindV62, ObjectValueV68, ObjectValueV69,
    };
    use crate::object_store::object_record::{
        DirType, EncryptionKeys, FscryptDirInfo, FscryptFilenamesMode, FscryptPolicyFlags,
        ObjectKind, ObjectValue,
    };
    use crate::serialized_types::{Version, Versioned, VersionedLatest};
    use fxfs_crypto::{EncryptionKey, FXFS_WRAPPED_KEY_SIZE, FxfsKey, WrappedKeyBytes};

    fn key() -> FxfsKey {
        FxfsKey { wrapping_key_id: [1; 16], key: WrappedKeyBytes([2; FXFS_WRAPPED_KEY_SIZE]) }
    }

    fn decode_v68_keys(keys: Vec<(u64, EncryptionKeyV59)>) -> anyhow::Result<ObjectValue> {
        let mut buf = Vec::new();
        ObjectValueV68::Keys(EncryptionKeysV59(keys))
            .serialize_into(&mut buf)
            .expect("serialize failed");
        ObjectValue::deserialize_from_version(
            &mut std::io::Cursor::new(&buf),
            Version { major: 68, minor: 0 },
        )
    }

    // Pre-v69 keys keep their type when migrated, except for `Fxfs` keys, which were used for
    // single-key AES-256-XTS and so become `FxfsSingleKey`.
    #[fuchsia::test]
    fn test_v68_encryption_keys_migration() {
        let key_identifier = [3; 16];
        let nonce = [4; 16];
        assert_eq!(
            decode_v68_keys(vec![
                (0, EncryptionKeyV59::Fxfs(key())),
                (1, EncryptionKeyV59::FscryptInoLblk32File { key_identifier }),
                (2, EncryptionKeyV59::FscryptInoLblk32Dir { key_identifier, nonce }),
                (3, EncryptionKeyV59::FscryptInoLblk64File { key_identifier }),
                (4, EncryptionKeyV59::FscryptInoLblk64Dir { key_identifier, nonce }),
            ])
            .expect("deserialize failed"),
            ObjectValue::Keys(EncryptionKeys::from(vec![
                (0, EncryptionKey::FxfsSingleKey(key())),
                (1, EncryptionKey::FscryptInoLblk32File { key_identifier }),
                (2, EncryptionKey::FscryptInoLblk32Dir { key_identifier, nonce }),
                (3, EncryptionKey::FscryptInoLblk64File { key_identifier }),
                (4, EncryptionKey::FscryptInoLblk64Dir { key_identifier, nonce }),
            ]))
        );
    }

    #[fuchsia::test]
    fn test_v68_legacy_fxfs_key_decoding_fails() {
        assert!(decode_v68_keys(vec![(0, EncryptionKeyV59::LegacyFxfs(key()))]).is_err());
    }

    #[fuchsia::test]
    fn test_v69_fscrypt_dir_and_key_migration() {
        let wrapping_key_id = [7; 16];
        let nonce = [8; 16];
        let flags = FscryptPolicyFlags::PAD_8 | FscryptPolicyFlags::IV_INO_LBLK_64;

        for (legacy_dir_type, expected_dir_type) in [
            (
                DirTypeV59::Encrypted(FscryptDirInfoV59 { wrapping_key_id, flags }),
                DirType::Encrypted(FscryptDirInfo {
                    wrapping_key_id,
                    flags,
                    filenames_mode: FscryptFilenamesMode::Aes256Cts,
                }),
            ),
            (
                DirTypeV59::EncryptedCasefold(FscryptDirInfoV59 { wrapping_key_id, flags }),
                DirType::EncryptedCasefold(FscryptDirInfo {
                    wrapping_key_id,
                    flags,
                    filenames_mode: FscryptFilenamesMode::Aes256Cts,
                }),
            ),
        ] {
            let mut buf = Vec::new();
            ObjectValueV69::Object {
                kind: ObjectKindV62::Directory { sub_dirs: 0, dir_type: legacy_dir_type },
                attributes: ObjectAttributesV68::default(),
                legacy_allocated_size: 0,
            }
            .serialize_into(&mut buf)
            .expect("serialize v69 dir failed");
            let decoded = ObjectValue::deserialize_from_version(
                &mut std::io::Cursor::new(&buf),
                Version { major: 69, minor: 0 },
            )
            .expect("deserialize v69 dir failed");
            match decoded {
                ObjectValue::Object { kind: ObjectKind::Directory { dir_type, .. }, .. } => {
                    assert_eq!(dir_type, expected_dir_type);
                }
                other => panic!("unexpected ObjectValue: {other:?}"),
            }
        }

        let mut key_buf = Vec::new();
        ObjectValueV69::Keys(EncryptionKeysV69(vec![
            (0, EncryptionKeyV69::Fxfs(key())),
            (1, EncryptionKeyV69::FxfsSingleKey(key())),
            (2, EncryptionKeyV69::FscryptInoLblk32File { key_identifier: wrapping_key_id }),
            (3, EncryptionKeyV69::FscryptInoLblk32Dir { key_identifier: wrapping_key_id, nonce }),
            (4, EncryptionKeyV69::FscryptInoLblk64File { key_identifier: wrapping_key_id }),
            (5, EncryptionKeyV69::FscryptInoLblk64Dir { key_identifier: wrapping_key_id, nonce }),
        ]))
        .serialize_into(&mut key_buf)
        .expect("serialize v69 keys failed");
        assert_eq!(
            ObjectValue::deserialize_from_version(
                &mut std::io::Cursor::new(&key_buf),
                Version { major: 69, minor: 0 },
            )
            .expect("deserialize v69 keys failed"),
            ObjectValue::Keys(EncryptionKeys::from(vec![
                (0, EncryptionKey::Fxfs(key())),
                (1, EncryptionKey::FxfsSingleKey(key())),
                (2, EncryptionKey::FscryptInoLblk32File { key_identifier: wrapping_key_id }),
                (3, EncryptionKey::FscryptInoLblk32Dir { key_identifier: wrapping_key_id, nonce }),
                (4, EncryptionKey::FscryptInoLblk64File { key_identifier: wrapping_key_id }),
                (5, EncryptionKey::FscryptInoLblk64Dir { key_identifier: wrapping_key_id, nonce }),
            ]))
        );
    }
}
