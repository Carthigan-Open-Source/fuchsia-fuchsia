// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

mod legacy;
#[cfg(test)]
pub use legacy::{DirTypeV54, ObjectKeyDataV54, ObjectKindV54};
pub use legacy::{
    DirTypeV59, EncryptionKeyV56, EncryptionKeyV69, EncryptionKeysV56, EncryptionKeysV69,
    FscryptDirInfoV59, ObjectAttributesV49, ObjectItemV56, ObjectItemV59, ObjectItemV62,
    ObjectItemV63, ObjectItemV65, ObjectItemV66, ObjectItemV68, ObjectItemV69, ObjectItemV70,
    ObjectKeyDataV63, ObjectKeyDataV68, ObjectKeyV54, ObjectKeyV63, ObjectKeyV68, ObjectKindV59,
    ObjectKindV62, ObjectValueV56, ObjectValueV59, ObjectValueV62, ObjectValueV65, ObjectValueV66,
    ObjectValueV68, ObjectValueV69,
};

// TODO(https://fxbug.dev/294069602): need validation after deserialization.
use crate::checksum::{Checksum, Checksums};
use crate::errors::FxfsError;
use crate::log::error;
use crate::lsm_tree::persistent_layer::PER_DATA_BLOCK_HEADER_SIZE;
use crate::lsm_tree::types::{
    Coalesce, FuzzyHash, Item, ItemRef, LayerKey, MergeType, OrdLowerBound, OrdUpperBound,
    SortByU64, Value,
};
use crate::object_store::ProjectId;
use crate::object_store::extent::{Extent, ExtentPartitionIterator};
use crate::object_store::extent_record::{
    ExtentMode, ExtentValue, ExtentValueV38, ExtentValueV65, MAX_EXTENT_KEY_SERIALIZED_SIZE,
    MAX_EXTENT_VALUE_SERIALIZED_SIZE,
};
use crate::serialized_types::{DEFAULT_MAX_SERIALIZED_RECORD_SIZE, Versioned};
use anyhow::{Error, ensure};
use fprint::TypeFingerprint;
use fxfs_crypto::{WrappedKey, WrappingKeyId};
use fxfs_macros::SerializeKey;
use fxfs_unicode::CasefoldString;
use serde::{Deserialize, Serialize};
use static_assertions::const_assert_eq;
use std::collections::BTreeMap;
use std::default::Default;
use std::hash::Hash;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// ObjectDescriptor is the set of possible records in the object store.
pub type ObjectDescriptor = ObjectDescriptorV32;

#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectDescriptorV32 {
    /// A file (in the generic sense; i.e. an object with some attributes).
    File,
    /// A directory (in the generic sense; i.e. an object with children).
    Directory,
    /// A volume, which is the root of a distinct object store containing Files and Directories.
    Volume,
    /// A symbolic link.
    Symlink,
}

/// For specifying what property of the project is being addressed.
pub type ProjectProperty = ProjectPropertyV32;

#[derive(
    Clone,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    TypeFingerprint,
    SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ProjectPropertyV32 {
    /// The configured limit for the project.
    Limit,
    /// The currently tracked usage for the project.
    Usage,
}

pub type PosixOwner = PosixOwnerV63;

/// Identifies a POSIX owner that storage usage is attributed to.
#[derive(
    Clone,
    Copy,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    TypeFingerprint,
    SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum PosixOwnerV63 {
    User(u32),
    Group(u32),
}

pub type ObjectKeyData = ObjectKeyDataV71;

/// The key-specific payload of an [`ObjectKey`].
///
/// Each variant documents its valid [`ObjectValue`] pairings (enforced by `fsck::store_scanner`).
/// Unless noted otherwise, `ObjectValue::None` is also valid as a deletion/tombstone marker that is
/// dropped during major compaction.
#[derive(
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
pub enum ObjectKeyDataV71 {
    /// A generic, untyped object.  This must come first and sort before all other keys for a given
    /// object because it's also used as a tombstone and it needs to merge with all following keys.
    ///
    /// Values: `ObjectValue::Object` or `ObjectValue::None` (tombstones the entire `object_id`).
    Object,
    /// Encryption keys for an object (files, directories, and symlinks).
    ///
    /// Values: `ObjectValue::Keys` or `ObjectValue::None`.
    Keys,
    /// An attribute associated with an object.  It has a 64-bit ID.
    ///
    /// Values:
    /// - `AttributeKey::Attribute`: `ObjectValue::Attribute`, `ObjectValue::VerifiedAttribute`
    ///   (files only), `ObjectValue::BlobMetadataAttribute` (files only,
    ///   `AttributeId::BLOB_METADATA`), or `ObjectValue::None`.
    /// - `AttributeKey::Extent`: `ObjectValue::Extent` (`ExtentValue::None` is used instead of
    ///   `ObjectValue::None` as the deletion marker).
    Attribute(AttributeId, AttributeKeyV32),
    /// A child of a `DirType::Normal` directory.
    ///
    /// Values: `ObjectValue::Child` (`ObjectDescriptor::Volume` in root store only) or
    /// `ObjectValue::None`.
    Child {
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    /// A graveyard entry for an entire object (on the store's `graveyard_directory_object_id`
    /// only).
    ///
    /// Values: `ObjectValue::Some` (tombstone), legacy `< V68` `ObjectValue::Trim` (trim), or
    /// `ObjectValue::None`.
    GraveyardEntry { object_id: u64 },
    /// Project ID info. This should only be attached to the volume's root node. Used to address the
    /// configured limit and the usage tracking which are ordered after the `project_id` to provide
    /// locality of the two related values.
    ///
    /// Values: `ObjectValue::BytesAndNodes` (merged as additive deltas for `ProjectProperty::Usage`
    /// and dropped when zero) or `ObjectValue::None`.
    Project { project_id: ProjectId, property: ProjectPropertyV32 },
    /// An extended attribute associated with an object. It stores the name used for the extended
    /// attribute, which has a maximum size of 255 bytes enforced by fuchsia.io.
    ///
    /// Values: `ObjectValue::ExtendedAttribute` (`AttributeId` must be in
    /// `AttributeId::XATTR_RANGE_START..AttributeId::XATTR_RANGE_END`) or `ObjectValue::None`.
    ExtendedAttribute {
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    /// A graveyard entry for an attribute (on the store's `graveyard_directory_object_id` only).
    ///
    /// Values: `ObjectValue::Some` or `ObjectValue::None` (`ObjectValue::Trim` is invalid).
    GraveyardAttributeEntry { object_id: u64, attribute_id: AttributeId },
    /// A child of an encrypted directory.  We store the filename in its encrypted form.  hash_code
    /// is the hash of the casefolded human-readable name if a directory is also casefolded.  In
    /// some legacy cases, this is also used in non-casefolded cases, and in some of those cases the
    /// hash code can be 0.  Going forward, these cases are covered by `EncryptedChild` below.
    ///
    /// Values: `ObjectValue::Child` (`ObjectDescriptor::Volume` in root store only) or
    /// `ObjectValue::None`.
    EncryptedCasefoldChild(EncryptedCasefoldChild),
    /// Case-insensitive child of a `DirType::LegacyCasefold` directory (legacy).
    ///
    /// Values: `ObjectValue::Child` (`ObjectDescriptor::Volume` in root store only) or
    /// `ObjectValue::None`.
    LegacyCasefoldChild(CasefoldString),
    /// An encrypted child of a `DirType::Encrypted` directory that does not use case folding.
    ///
    /// Values: `ObjectValue::Child` (`ObjectDescriptor::Volume` in root store only) or
    /// `ObjectValue::None`.
    EncryptedChild(EncryptedChild),
    /// A child of a `DirType::Casefold` directory (i.e. case insensitive, case preserving names).
    ///
    /// Values: `ObjectValue::Child` (`ObjectDescriptor::Volume` in root store only) or
    /// `ObjectValue::None`.
    CasefoldChild {
        hash_code: u32,
        #[serde(with = "crate::zerocopy_serialization")]
        name: Vec<u8>,
    },
    /// Storage usage tracked for a POSIX user or group id.  Like `Project`, these records are only
    /// ever attached to the volume's root node, and their values are deltas that the merger sums.
    ///
    /// Values: `ObjectValue::BytesAndNodes` (merged as additive deltas and dropped when zero) or
    /// `ObjectValue::None`.
    PosixOwner { owner: PosixOwnerV63 },
    /// A graveyard entry tracking pending extent trimming for a shrunk live object (on the store's
    /// `graveyard_directory_object_id` only).
    ///
    /// With a remote volume, the server and client must manipulate completely disjoint sets of
    /// keys so their transactions can commit without colliding: the server drives trimming (because
    /// it manages data writeback and extent allocation), while the client drives unlinking and
    /// linking (via `GraveyardEntry`).
    ///
    /// Values: `ObjectValue::Some` or `ObjectValue::None` (`ObjectValue::Trim` is invalid).
    GraveyardTrimEntry { object_id: u64 },
    /// An object's `allocated_size` stored separately from `Object` (files, directories, and
    /// symlinks; not the graveyard).
    ///
    /// With a remote volume, the server and client must manipulate completely disjoint sets of
    /// keys so their transactions can commit without colliding: the server manages data writeback,
    /// extent allocation, and trimming (which update `allocated_size`), while the client owns
    /// `ObjectKeyData::Object` metadata (timestamps, refs, POSIX attributes, etc.).
    ///
    /// Values: `ObjectValue::AllocatedSize` or `ObjectValue::None`.
    AllocatedSize,
}

impl ObjectKeyData {
    /// Creates an ObjectKeyData for a ProjectUsage entry.
    pub fn project_usage(project_id: ProjectId) -> Self {
        Self::Project { project_id, property: ProjectProperty::Usage }
    }

    /// Creates an ObjectKeyData for a per-user or per-group usage entry.
    pub fn posix_owner_usage(owner: PosixOwner) -> Self {
        Self::PosixOwner { owner }
    }
}

#[derive(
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
pub struct EncryptedCasefoldChild {
    pub hash_code: u32,
    #[serde(with = "crate::zerocopy_serialization")]
    pub name: Vec<u8>,
}

#[derive(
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
pub struct EncryptedChild(#[serde(with = "crate::zerocopy_serialization")] pub Vec<u8>);

pub type AttributeKey = AttributeKeyV32;

// LINT.IfChange
#[derive(
    Clone,
    Debug,
    Eq,
    Hash,
    Ord,
    PartialEq,
    PartialOrd,
    Serialize,
    Deserialize,
    TypeFingerprint,
    SerializeKey,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum AttributeKeyV32 {
    // Order here is important: code expects Attribute to precede Extent.
    Attribute,
    Extent(Extent),
}

/// ObjectKey is a key in the object store.
pub type ObjectKey = ObjectKeyV71;

#[derive(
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
pub struct ObjectKeyV71 {
    /// The ID of the object referred to.
    pub object_id: u64,
    /// The type and data of the key.
    pub data: ObjectKeyDataV71,
}
// LINT.ThenChange(//src/storage/fxfs/src/object_store/extent_record.rs)

impl SortByU64 for ObjectKey {
    fn get_leading_u64(&self) -> u64 {
        self.object_id
    }
}

impl ObjectKey {
    /// Creates a generic ObjectKey.
    pub fn object(object_id: u64) -> Self {
        Self { object_id: object_id, data: ObjectKeyData::Object }
    }

    /// Creates an ObjectKey for an object's allocated size.
    pub fn allocated_size(object_id: u64) -> Self {
        Self { object_id, data: ObjectKeyData::AllocatedSize }
    }

    /// Creates an ObjectKey for encryption keys.
    pub fn keys(object_id: u64) -> Self {
        Self { object_id, data: ObjectKeyData::Keys }
    }

    /// Creates an ObjectKey for an attribute.
    pub fn attribute(object_id: u64, attribute_id: AttributeId, key: AttributeKey) -> Self {
        Self { object_id, data: ObjectKeyData::Attribute(attribute_id, key) }
    }

    /// Creates an ObjectKey for an extent.
    pub fn extent(object_id: u64, attribute_id: AttributeId, range: std::ops::Range<u64>) -> Self {
        Self {
            object_id,
            data: ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(Extent(range))),
        }
    }

    /// Creates an ObjectKey from an extent.
    pub fn from_extent(object_id: u64, attribute_id: AttributeId, extent: Extent) -> Self {
        Self {
            object_id,
            data: ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(extent)),
        }
    }

    /// Creates an ObjectKey for a UTF-8 child name.
    pub fn child(object_id: u64, name: &str, dir_type: DirType) -> Self {
        Self::try_child(object_id, name.as_bytes(), dir_type)
            .expect("valid UTF-8 name always succeeds")
    }

    /// Creates an ObjectKey for a raw byte child name, returning `None` if `dir_type` is
    /// [`DirType::LegacyCasefold`] and `name` is not valid UTF-8.
    ///
    /// # Panics
    ///
    /// Panics if `dir_type` is [`DirType::Encrypted`] or [`DirType::EncryptedCasefold`]; use
    /// [`ObjectKey::encrypted_child`] instead.
    pub fn try_child(object_id: u64, name: &[u8], dir_type: DirType) -> Option<Self> {
        match dir_type {
            DirType::Casefold => {
                let hash_code = fscrypt::direntry::casefold_tea_hash_filename_bytes(name);
                Some(Self {
                    object_id,
                    data: ObjectKeyData::CasefoldChild { hash_code, name: name.to_vec() },
                })
            }
            DirType::LegacyCasefold => Some(Self {
                object_id,
                data: ObjectKeyData::LegacyCasefoldChild(CasefoldString::new(
                    std::str::from_utf8(name).ok()?.to_string(),
                )),
            }),
            DirType::Normal => {
                Some(Self { object_id, data: ObjectKeyData::Child { name: name.to_vec() } })
            }
            DirType::Encrypted(_) | DirType::EncryptedCasefold(_) => {
                // These shouldn't be used directly; encrypted_child should be used instead.
                panic!("Encrypted modes require an encrypted name");
            }
        }
    }

    /// Creates an ObjectKey for an encrypted child.
    ///
    /// The hash_code is important here -- especially for fscrypt as it affects the
    /// name of locked files.
    ///
    /// For case-insensitive lookups in large encrypted directories, we lose the ability to binary
    /// search for an entry of interest because encryption breaks our sort order. In these cases
    /// we prefix records with a 32-bit hash based on the stable *casefolded* name. Hash collisions
    /// aside, this lets us jump straight to the entry of interest, if it exists.
    pub fn encrypted_child(object_id: u64, name: Vec<u8>, hash_code: Option<u32>) -> Self {
        if let Some(hash_code) = hash_code {
            Self {
                object_id,
                data: ObjectKeyData::EncryptedCasefoldChild(EncryptedCasefoldChild {
                    hash_code,
                    name,
                }),
            }
        } else {
            Self { object_id, data: ObjectKeyData::EncryptedChild(EncryptedChild(name)) }
        }
    }

    /// Creates a graveyard entry for an object.
    pub fn graveyard_entry(graveyard_object_id: u64, object_id: u64) -> Self {
        Self { object_id: graveyard_object_id, data: ObjectKeyData::GraveyardEntry { object_id } }
    }

    /// Creates a graveyard entry for an attribute.
    pub fn graveyard_attribute_entry(
        graveyard_object_id: u64,
        object_id: u64,
        attribute_id: AttributeId,
    ) -> Self {
        Self {
            object_id: graveyard_object_id,
            data: ObjectKeyData::GraveyardAttributeEntry { object_id, attribute_id },
        }
    }

    /// Creates a graveyard trim entry for an object with extents pending trim past EOF.
    pub fn graveyard_trim_entry(graveyard_object_id: u64, object_id: u64) -> Self {
        Self {
            object_id: graveyard_object_id,
            data: ObjectKeyData::GraveyardTrimEntry { object_id },
        }
    }

    /// Creates an ObjectKey for a ProjectLimit entry.
    pub fn project_limit(object_id: u64, project_id: ProjectId) -> Self {
        Self {
            object_id,
            data: ObjectKeyData::Project { project_id, property: ProjectProperty::Limit },
        }
    }

    /// Creates an ObjectKey for a ProjectUsage entry.
    pub fn project_usage(object_id: u64, project_id: ProjectId) -> Self {
        Self { object_id, data: ObjectKeyData::project_usage(project_id) }
    }

    /// Creates an ObjectKey for a per-user or per-group usage entry.
    pub fn posix_owner_usage(object_id: u64, owner: PosixOwner) -> Self {
        Self { object_id, data: ObjectKeyData::posix_owner_usage(owner) }
    }

    pub fn extended_attribute(object_id: u64, name: Vec<u8>) -> Self {
        Self { object_id, data: ObjectKeyData::ExtendedAttribute { name } }
    }

    /// Returns the merge key for this key; that is, a key which is <= this key and any
    /// other possibly overlapping key, under Ord. This would be used for the hint in |merge_into|.
    pub fn key_for_merge_into(&self) -> Self {
        if let Self {
            object_id,
            data: ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(e)),
        } = self
        {
            Self::attribute(*object_id, *attribute_id, AttributeKey::Extent(e.key_for_merge_into()))
        } else {
            self.clone()
        }
    }
}

impl OrdUpperBound for ObjectKey {
    fn cmp_upper_bound(&self, other: &ObjectKey) -> std::cmp::Ordering {
        self.object_id.cmp(&other.object_id).then_with(|| match (&self.data, &other.data) {
            (
                ObjectKeyData::Attribute(left_attr_id, AttributeKey::Extent(left_extent)),
                ObjectKeyData::Attribute(right_attr_id, AttributeKey::Extent(right_extent)),
            ) => left_attr_id.cmp(right_attr_id).then(left_extent.cmp_upper_bound(right_extent)),
            _ => self.data.cmp(&other.data),
        })
    }
}

impl OrdLowerBound for ObjectKey {
    fn cmp_lower_bound(&self, other: &ObjectKey) -> std::cmp::Ordering {
        self.object_id.cmp(&other.object_id).then_with(|| match (&self.data, &other.data) {
            (
                ObjectKeyData::Attribute(left_attr_id, AttributeKey::Extent(left_extent)),
                ObjectKeyData::Attribute(right_attr_id, AttributeKey::Extent(right_extent)),
            ) => left_attr_id.cmp(right_attr_id).then(left_extent.cmp_lower_bound(right_extent)),
            _ => self.data.cmp(&other.data),
        })
    }
}

impl LayerKey for ObjectKey {
    fn merge_type(&self) -> MergeType {
        // This listing is intentionally exhaustive to force folks to think about how certain
        // subsets of the keyspace are merged.
        match self.data {
            ObjectKeyData::Object
            | ObjectKeyData::AllocatedSize
            | ObjectKeyData::Keys
            | ObjectKeyData::Attribute(..)
            | ObjectKeyData::Child { .. }
            | ObjectKeyData::EncryptedChild(_)
            | ObjectKeyData::EncryptedCasefoldChild(_)
            | ObjectKeyData::CasefoldChild { .. }
            | ObjectKeyData::LegacyCasefoldChild(_)
            | ObjectKeyData::GraveyardEntry { .. }
            | ObjectKeyData::GraveyardAttributeEntry { .. }
            | ObjectKeyData::GraveyardTrimEntry { .. }
            | ObjectKeyData::Project { property: ProjectProperty::Limit, .. }
            | ObjectKeyData::ExtendedAttribute { .. } => MergeType::OptimizedMerge,
            ObjectKeyData::Project { property: ProjectProperty::Usage, .. }
            | ObjectKeyData::PosixOwner { .. } => MergeType::FullMerge,
        }
    }

    fn next_key(&self) -> Option<Self> {
        match &self.data {
            ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent)) => {
                // This key comes before (or is equal to) any extent starting at or after the
                // end of `self`. Searching for its `next_key` finds extents that end after
                // the end of `self`.
                Some(ObjectKey {
                    object_id: self.object_id,
                    data: ObjectKeyData::Attribute(
                        *attr_id,
                        AttributeKey::Extent(Extent::search_key_from_offset(extent.end)),
                    ),
                })
            }
            _ => None,
        }
    }

    fn search_key(&self) -> Option<Self> {
        if let Self {
            object_id,
            data: ObjectKeyData::Attribute(attribute_id, AttributeKey::Extent(e)),
        } = self
        {
            Some(Self::attribute(*object_id, *attribute_id, AttributeKey::Extent(e.search_key())))
        } else {
            None
        }
    }

    fn is_search_key(&self) -> bool {
        match self {
            Self { data: ObjectKeyData::Attribute(_, AttributeKey::Extent(e)), .. } => {
                e.is_search_key()
            }
            _ => true,
        }
    }

    fn overlaps(&self, other: &Self) -> bool {
        if self.object_id != other.object_id {
            return false;
        }
        match (&self.data, &other.data) {
            (
                ObjectKeyData::Attribute(left_attr_id, AttributeKey::Extent(left_key)),
                ObjectKeyData::Attribute(right_attr_id, AttributeKey::Extent(right_key)),
            ) if *left_attr_id == *right_attr_id => left_key.overlaps(right_key),
            (a, b) => a == b,
        }
    }
}

impl Coalesce<ObjectValue> for ObjectKey {
    fn may_coalesce(item: ItemRef<'_, Self, ObjectValue>) -> bool {
        matches!(
            (&item.key.data, item.value),
            (
                ObjectKeyData::Attribute(_, AttributeKey::Extent(_)),
                ObjectValue::Extent(
                    ExtentValue::None
                        | ExtentValue::Some {
                            mode: ExtentMode::Raw | ExtentMode::Overwrite | ExtentMode::Cow(_),
                            ..
                        }
                ),
            )
        )
    }

    fn coalesce(
        left: ItemRef<'_, Self, ObjectValue>,
        right: ItemRef<'_, Self, ObjectValue>,
    ) -> Result<Option<Item<Self, ObjectValue>>, Error> {
        if left.key.object_id != right.key.object_id {
            return Ok(None);
        }
        let (
            ObjectKeyData::Attribute(left_attr_id, AttributeKey::Extent(left_extent)),
            ObjectKeyData::Attribute(right_attr_id, AttributeKey::Extent(right_extent)),
        ) = (&left.key.data, &right.key.data)
        else {
            return Ok(None);
        };
        if left_attr_id != right_attr_id {
            return Ok(None);
        }
        ensure!(left_extent.end <= right_extent.start, FxfsError::Inconsistent);
        if left_extent.start >= left_extent.end
            || right_extent.start >= right_extent.end
            || left_extent.end < right_extent.start
        {
            return Ok(None);
        }
        // Do not coalesce across `FuzzyHash` bucket boundaries (`EXTENT_HASH_BUCKET_SIZE` = 1 MiB):
        // - `BloomFilterWriter` is sized from `layer_set.sum_len()`, which budgets ~1 hash per
        //   record, and `fsck` skips Bloom-filter verification on `RangeKeyTooLarge` extents.
        // - Keeping deletions within a single bucket in `merge_into` preserves per-bucket
        //   `minor_iter` tombstone elision before `CoalescingIterator` runs.
        if Extent(left_extent.start..right_extent.end).fuzzy_hash_partition().len() > 1 {
            return Ok(None);
        }
        match (left.value, right.value) {
            (ObjectValue::Extent(ExtentValue::None), ObjectValue::Extent(ExtentValue::None)) => {
                Ok(Some(Item::new(
                    ObjectKey::extent(
                        left.key.object_id,
                        *left_attr_id,
                        left_extent.start..right_extent.end,
                    ),
                    ObjectValue::deleted_extent(),
                )))
            }
            // Coalesce physically contiguous `Raw`, `Overwrite`, and `Cow` extents sharing the
            // same `key_id`. `Cow` coalescing requires matching per-block checksum granularity and
            // caps the concatenated checksum count so the serialized record fits within a single
            // layer block and `DEFAULT_MAX_SERIALIZED_RECORD_SIZE`. `OverwritePartial` extents are
            // left separate to avoid concatenating/re-aligning arbitrary block bitmaps.
            (
                ObjectValue::Extent(ExtentValue::Some {
                    device_offset: left_dev,
                    mode: left_mode,
                    key_id: left_key_id,
                }),
                ObjectValue::Extent(ExtentValue::Some {
                    device_offset: right_dev,
                    mode: right_mode,
                    key_id: right_key_id,
                }),
            ) if left_key_id == right_key_id
                && left_extent
                    .end
                    .checked_sub(left_extent.start)
                    .and_then(|len| left_dev.checked_add(len))
                    == Some(*right_dev) =>
            {
                let merged_mode = match (left_mode, right_mode) {
                    (ExtentMode::Raw, ExtentMode::Raw) => ExtentMode::Raw,
                    (ExtentMode::Overwrite, ExtentMode::Overwrite) => ExtentMode::Overwrite,
                    (ExtentMode::Cow(left_sums), ExtentMode::Cow(right_sums)) => {
                        if !left_sums.is_valid() || !right_sums.is_valid() {
                            return Ok(None);
                        }
                        let left_count = left_sums.len() as u64;
                        let right_count = right_sums.len() as u64;
                        if left_count == 0 && right_count == 0 {
                            ExtentMode::Cow(Checksums::fletcher(Vec::new()))
                        } else if left_count > 0 && right_count > 0 {
                            let left_len = left_extent.end - left_extent.start;
                            let right_len = right_extent.end - right_extent.start;
                            if left_len % left_count != 0 || right_len % right_count != 0 {
                                return Ok(None);
                            }
                            let bytes_per_checksum = left_len / left_count;
                            if bytes_per_checksum != right_len / right_count {
                                return Ok(None);
                            }
                            // Cap concatenated checksums so the serialized extent fits within both
                            // `DEFAULT_MAX_SERIALIZED_RECORD_SIZE` and a single `PersistentLayer`
                            // block. Using `bytes_per_checksum` as a stand-in for the layer
                            // `block_size` assumes both equal the filesystem block size.
                            // `PersistentLayer` does not serialize sequence numbers and omits a
                            // seek-table entry for the first item in a block; `+ 1` accounts for
                            // the `> block_size - 1` flush threshold in
                            // `PersistentLayerWriter::write`.
                            const RECORD_OVERHEAD_BYTES: u64 = (MAX_EXTENT_KEY_SERIALIZED_SIZE
                                + MAX_EXTENT_VALUE_SERIALIZED_SIZE
                                + PER_DATA_BLOCK_HEADER_SIZE
                                + 1)
                                as u64;
                            let max_checksums = bytes_per_checksum
                                .min(DEFAULT_MAX_SERIALIZED_RECORD_SIZE)
                                .saturating_sub(RECORD_OVERHEAD_BYTES)
                                / std::mem::size_of::<Checksum>() as u64;
                            if left_count
                                .checked_add(right_count)
                                .is_none_or(|total| total > max_checksums)
                            {
                                return Ok(None);
                            }
                            ExtentMode::Cow(left_sums.concat(right_sums))
                        } else {
                            return Ok(None);
                        }
                    }
                    _ => return Ok(None),
                };
                Ok(Some(Item::new(
                    ObjectKey::extent(
                        left.key.object_id,
                        *left_attr_id,
                        left_extent.start..right_extent.end,
                    ),
                    ObjectValue::Extent(ExtentValue::new(*left_dev, merged_mode, *left_key_id)),
                )))
            }
            _ => Ok(None),
        }
    }
}

pub enum ObjectKeyFuzzyHashIterator {
    Extent(/* object_id */ u64, AttributeId, ExtentPartitionIterator),
    NotExtent(/* hash */ Option<u64>),
}

impl Iterator for ObjectKeyFuzzyHashIterator {
    type Item = u64;

    fn next(&mut self) -> Option<Self::Item> {
        match self {
            Self::Extent(oid, attr_id, extent_keys) => extent_keys.next().map(|range| {
                let key = ObjectKey::extent(*oid, *attr_id, range);
                crate::stable_hash::stable_hash(key)
            }),
            Self::NotExtent(hash) => hash.take(),
        }
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        match self {
            Self::Extent(_, _, extent_keys) => extent_keys.size_hint(),
            Self::NotExtent(hash) => {
                let len = if hash.is_some() { 1 } else { 0 };
                (len, Some(len))
            }
        }
    }
}

impl ExactSizeIterator for ObjectKeyFuzzyHashIterator {}

impl FuzzyHash for ObjectKey {
    fn fuzzy_hash(&self) -> impl ExactSizeIterator<Item = u64> {
        match &self.data {
            ObjectKeyData::Attribute(attr_id, AttributeKey::Extent(extent)) => {
                ObjectKeyFuzzyHashIterator::Extent(
                    self.object_id,
                    *attr_id,
                    extent.fuzzy_hash_partition(),
                )
            }
            _ => {
                let hash = crate::stable_hash::stable_hash(self);
                ObjectKeyFuzzyHashIterator::NotExtent(Some(hash))
            }
        }
    }

    fn is_range_key(&self) -> bool {
        match &self.data {
            ObjectKeyData::Attribute(_, AttributeKey::Extent(_)) => true,
            _ => false,
        }
    }
}

/// UNIX epoch based timestamp in the UTC timezone.
pub type Timestamp = TimestampV49;

#[derive(
    Copy,
    Clone,
    Debug,
    Default,
    Eq,
    PartialEq,
    Ord,
    PartialOrd,
    Serialize,
    Deserialize,
    TypeFingerprint,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct TimestampV49 {
    nanos: u64,
}

impl Timestamp {
    const NSEC_PER_SEC: u64 = 1_000_000_000;

    pub fn now() -> Self {
        SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or(Duration::ZERO).into()
    }

    pub const fn zero() -> Self {
        Self { nanos: 0 }
    }

    pub const fn from_nanos(nanos: u64) -> Self {
        Self { nanos }
    }

    pub fn from_secs_and_nanos(secs: u64, nanos: u32) -> Self {
        let Some(secs_in_nanos) = secs.checked_mul(Self::NSEC_PER_SEC) else {
            error!("Fxfs doesn't support dates past 2554-07-21");
            return Self { nanos: u64::MAX };
        };
        let Some(nanos) = secs_in_nanos.checked_add(nanos as u64) else {
            error!("Fxfs doesn't support dates past 2554-07-21");
            return Self { nanos: u64::MAX };
        };
        Self { nanos }
    }

    /// Returns the total number of nanoseconds represented by this `Timestamp` since the Unix
    /// epoch.
    pub fn as_nanos(&self) -> u64 {
        self.nanos
    }

    /// Returns the fractional nanoseconds represented by this `Timestamp`.
    pub fn subsec_nanos(&self) -> u32 {
        (self.nanos % Self::NSEC_PER_SEC) as u32
    }

    /// Returns the total number of whole seconds represented by this `Timestamp` since the Unix
    /// epoch.
    pub fn as_secs(&self) -> u64 {
        self.nanos / Self::NSEC_PER_SEC
    }
}

impl From<std::time::Duration> for Timestamp {
    fn from(duration: std::time::Duration) -> Self {
        Self::from_secs_and_nanos(duration.as_secs(), duration.subsec_nanos())
    }
}

impl From<Timestamp> for std::time::Duration {
    fn from(timestamp: Timestamp) -> std::time::Duration {
        Duration::from_nanos(timestamp.nanos)
    }
}

pub type ObjectKind = ObjectKindV70;
pub type DirType = DirTypeV70;

/// The default fscrypt policy flags implied for legacy fscrypt-encrypted nodes in Fxfs: 16-byte
/// filename padding (`PAD_16`).
///
/// Prior to persisting policy flags in `DirType`, Fxfs only recorded `WrappingKeyId` on disk, so
/// these are the fallback flags reported in `fuchsia.io/FscryptPolicy` for legacy encrypted
/// directories and files.
///
/// TODO(https://fxbug.dev/527952709): Remove this fallback once all encrypted nodes persist their
/// fscrypt policy flags on disk and legacy nodes without persisted flags are migrated.
pub const LEGACY_FSCRYPT_FLAGS: fidl_fuchsia_io::FscryptPolicyFlags =
    fidl_fuchsia_io::FscryptPolicyFlags::PAD_16;

/// Bitfield of fscrypt encryption policy flags persisted on disk in `DirType`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[repr(transparent)]
pub struct FscryptPolicyFlags(u8);

impl FscryptPolicyFlags {
    pub const PAD_8: Self = Self(0x01);
    pub const PAD_16: Self = Self(0x02);
    pub const DIRECT_KEY: Self = Self(0x04);
    pub const IV_INO_LBLK_64: Self = Self(0x08);
    pub const IV_INO_LBLK_32: Self = Self(0x10);
    pub const MODE_MASK: Self =
        Self(Self::DIRECT_KEY.0 | Self::IV_INO_LBLK_64.0 | Self::IV_INO_LBLK_32.0);
    pub const ALL: Self = Self(
        Self::PAD_8.0
            | Self::PAD_16.0
            | Self::DIRECT_KEY.0
            | Self::IV_INO_LBLK_64.0
            | Self::IV_INO_LBLK_32.0,
    );

    pub const fn empty() -> Self {
        Self(0)
    }

    pub const fn from_bits(bits: u8) -> Option<Self> {
        if (bits & !Self::ALL.0) == 0 { Some(Self(bits)) } else { None }
    }

    pub const fn from_bits_retain(bits: u8) -> Self {
        Self(bits)
    }

    pub const fn bits(&self) -> u8 {
        self.0
    }

    pub const fn contains(&self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn intersects(&self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }
}

#[cfg(fuzz)]
impl<'a> arbitrary::Arbitrary<'a> for FscryptPolicyFlags {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self(u.arbitrary::<u8>()? & Self::ALL.bits()))
    }
}

const_assert_eq!(
    FscryptPolicyFlags::PAD_8.bits(),
    fidl_fuchsia_io::FscryptPolicyFlags::PAD_8.bits()
);
const_assert_eq!(
    FscryptPolicyFlags::PAD_16.bits(),
    fidl_fuchsia_io::FscryptPolicyFlags::PAD_16.bits()
);
const_assert_eq!(
    FscryptPolicyFlags::DIRECT_KEY.bits(),
    fidl_fuchsia_io::FscryptPolicyFlags::DIRECT_KEY.bits()
);
const_assert_eq!(
    FscryptPolicyFlags::IV_INO_LBLK_64.bits(),
    fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64.bits()
);
const_assert_eq!(
    FscryptPolicyFlags::IV_INO_LBLK_32.bits(),
    fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32.bits()
);

impl core::ops::BitOr for FscryptPolicyFlags {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self::Output {
        Self(self.0 | rhs.0)
    }
}

impl core::ops::BitOrAssign for FscryptPolicyFlags {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl core::ops::BitAnd for FscryptPolicyFlags {
    type Output = Self;

    fn bitand(self, rhs: Self) -> Self::Output {
        Self(self.0 & rhs.0)
    }
}

impl core::ops::Not for FscryptPolicyFlags {
    type Output = Self;

    fn not(self) -> Self::Output {
        Self(!self.0)
    }
}

impl From<fidl_fuchsia_io::FscryptPolicyFlags> for FscryptPolicyFlags {
    fn from(flags: fidl_fuchsia_io::FscryptPolicyFlags) -> Self {
        Self(flags.bits())
    }
}

impl From<FscryptPolicyFlags> for fidl_fuchsia_io::FscryptPolicyFlags {
    fn from(flags: FscryptPolicyFlags) -> Self {
        Self::from_bits_retain(flags.bits())
    }
}

impl TryFrom<u8> for FscryptPolicyFlags {
    type Error = anyhow::Error;

    fn try_from(bits: u8) -> Result<Self, Self::Error> {
        Self::from_bits(bits)
            .ok_or_else(|| anyhow::anyhow!("Unrecognized fscrypt policy flags: {bits:#x}"))
    }
}

impl From<FscryptPolicyFlags> for u8 {
    fn from(flags: FscryptPolicyFlags) -> Self {
        flags.bits()
    }
}

impl TypeFingerprint for FscryptPolicyFlags {
    fn fingerprint() -> String {
        "u8".to_owned()
    }
}

/// Filename encryption mode persisted in `DirType` for encrypted directories.
pub type FscryptFilenamesMode = FscryptFilenamesModeV70;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum FscryptFilenamesModeV70 {
    #[default]
    Aes256Cts,
    Aes256Hctr2,
}

impl TryFrom<fidl_fuchsia_io::FscryptFilenamesMode> for FscryptFilenamesMode {
    type Error = FxfsError;

    fn try_from(mode: fidl_fuchsia_io::FscryptFilenamesMode) -> Result<Self, Self::Error> {
        match mode {
            fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts => Ok(Self::Aes256Cts),
            fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2 => Ok(Self::Aes256Hctr2),
            _ => Err(FxfsError::NotSupported),
        }
    }
}

impl From<FscryptFilenamesMode> for fidl_fuchsia_io::FscryptFilenamesMode {
    fn from(mode: FscryptFilenamesMode) -> Self {
        match mode {
            FscryptFilenamesMode::Aes256Cts => fidl_fuchsia_io::FscryptFilenamesMode::Aes256Cts,
            FscryptFilenamesMode::Aes256Hctr2 => fidl_fuchsia_io::FscryptFilenamesMode::Aes256Hctr2,
        }
    }
}

/// Fscrypt policy metadata persisted in `DirType` for encrypted directories.
pub type FscryptDirInfo = FscryptDirInfoV70;

#[derive(Clone, Copy, Debug, Default, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct FscryptDirInfoV70 {
    pub wrapping_key_id: WrappingKeyId,
    pub flags: FscryptPolicyFlags,
    pub filenames_mode: FscryptFilenamesModeV70,
}

impl FscryptDirInfo {
    pub fn new(wrapping_key_id: WrappingKeyId, flags: impl Into<FscryptPolicyFlags>) -> Self {
        Self {
            wrapping_key_id,
            flags: flags.into(),
            filenames_mode: FscryptFilenamesMode::Aes256Cts,
        }
    }
}

/// Prior to Fxfs v59, `DirType` only persisted the 16-byte `WrappingKeyId`, and all fscrypt
/// directories implicitly used 16-byte filename padding (`PAD_16`) and AES-256-CTS. When
/// migrating legacy records or constructing `FscryptDirInfo` from a bare `WrappingKeyId`, default
/// to `FscryptPolicyFlags::PAD_16` and `FscryptFilenamesMode::Aes256Cts`.
impl From<WrappingKeyId> for FscryptDirInfo {
    fn from(wrapping_key_id: WrappingKeyId) -> Self {
        Self {
            wrapping_key_id,
            flags: FscryptPolicyFlags::PAD_16,
            filenames_mode: FscryptFilenamesMode::Aes256Cts,
        }
    }
}

impl TryFrom<&fidl_fuchsia_io::FscryptPolicy> for FscryptDirInfo {
    type Error = FxfsError;

    fn try_from(policy: &fidl_fuchsia_io::FscryptPolicy) -> Result<Self, Self::Error> {
        let wrapping_key_id = policy.key_identifier.ok_or(FxfsError::InvalidArgs)?;
        let flags = match policy.flags {
            Some(flags) => {
                let flags =
                    FscryptPolicyFlags::from_bits(flags.bits()).ok_or(FxfsError::NotSupported)?;
                if (flags & FscryptPolicyFlags::MODE_MASK).bits().count_ones() > 1 {
                    return Err(FxfsError::InvalidArgs);
                }
                flags
            }
            None => FscryptPolicyFlags::empty(),
        };
        let filenames_mode = policy
            .filenames_mode
            .map(FscryptFilenamesMode::try_from)
            .transpose()?
            .unwrap_or(FscryptFilenamesMode::Aes256Cts);
        Ok(Self { wrapping_key_id, flags, filenames_mode })
    }
}

impl From<FscryptDirInfo> for fidl_fuchsia_io::FscryptPolicy {
    fn from(info: FscryptDirInfo) -> Self {
        fidl_fuchsia_io::FscryptPolicy {
            key_identifier: Some(info.wrapping_key_id),
            flags: Some(info.flags.into()),
            filenames_mode: Some(info.filenames_mode.into()),
            ..Default::default()
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum DirTypeV70 {
    Normal,
    Encrypted(FscryptDirInfoV70),
    LegacyCasefold,
    Casefold,
    EncryptedCasefold(FscryptDirInfoV70),
}

impl DirType {
    pub fn is_casefold(&self) -> bool {
        matches!(self, DirType::LegacyCasefold | DirType::Casefold | DirType::EncryptedCasefold(_))
    }

    pub fn is_encrypted(&self) -> bool {
        matches!(self, DirType::Encrypted(_) | DirType::EncryptedCasefold(_))
    }

    pub fn with_encryption(self, info: FscryptDirInfo) -> Self {
        match self {
            DirType::Normal => DirType::Encrypted(info),
            DirType::Casefold => DirType::EncryptedCasefold(info),
            _ => self,
        }
    }

    pub fn with_casefold(self, val: bool) -> Self {
        match (val, self) {
            (true, DirType::Encrypted(info) | DirType::EncryptedCasefold(info)) => {
                DirType::EncryptedCasefold(info)
            }
            (true, _) => DirType::Casefold,
            (false, DirType::Encrypted(info) | DirType::EncryptedCasefold(info)) => {
                DirType::Encrypted(info)
            }
            (false, _) => DirType::Normal,
        }
    }

    pub fn wrapping_key_id(&self) -> Option<WrappingKeyId> {
        match self {
            DirType::Encrypted(info) | DirType::EncryptedCasefold(info) => {
                Some(info.wrapping_key_id)
            }
            _ => None,
        }
    }

    pub fn fscrypt_info(&self) -> Option<FscryptDirInfo> {
        match self {
            DirType::Encrypted(info) | DirType::EncryptedCasefold(info) => Some(*info),
            _ => None,
        }
    }

    pub fn fscrypt_policy(&self) -> Option<fidl_fuchsia_io::FscryptPolicy> {
        self.fscrypt_info().map(Into::into)
    }
}

impl Default for DirType {
    fn default() -> Self {
        DirType::Normal
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectKindV70 {
    File {
        /// The number of references to this file.
        refs: u64,
    },
    Directory {
        /// The number of sub-directories in this directory.
        sub_dirs: u64,
        /// The type of directory (encryption, casefolding, etc.)
        dir_type: DirTypeV70,
    },
    Graveyard,
    Symlink {
        /// The number of references to this symbolic link.
        refs: u64,
        /// `link` is the target of the link and has no meaning within Fxfs; clients are free to
        /// interpret it however they like.
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    EncryptedSymlink {
        /// The number of references to this symbolic link.
        refs: u64,
        /// `link` is the target of the link and has no meaning within Fxfs; clients are free to
        /// interpret it however they like.
        /// `link` is stored here in encrypted form, encrypted with the symlink's key using the
        /// volume's data key.
        #[serde(with = "crate::zerocopy_serialization")]
        link: Box<[u8]>,
    },
    NonInlineSymlink {
        /// The number of references to this symbolic link.
        refs: u64,
    },
}

/// This consists of POSIX attributes that are not used in Fxfs but it may be meaningful to some
/// clients to have the ability to to set and retrieve these values.
pub type PosixAttributes = PosixAttributesV32;

#[derive(Clone, Debug, Copy, Default, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct PosixAttributesV32 {
    /// The mode bits associated with this object
    pub mode: u32,
    /// User ID of owner
    pub uid: u32,
    /// Group ID of owner
    pub gid: u32,
    /// Device ID
    pub rdev: u64,
}

/// Object-level attributes.  Note that these are not the same as "attributes" in the
/// ObjectValue::Attribute sense, which refers to an arbitrary data payload associated with an
/// object.  This naming collision is unfortunate.
pub type ObjectAttributes = ObjectAttributesV68;

#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ObjectAttributesV68 {
    /// The timestamp at which the object was created (i.e. crtime).
    pub creation_time: TimestampV49,
    /// The timestamp at which the object's data was last modified (i.e. mtime).
    pub modification_time: TimestampV49,
    /// The project id to associate this object's resource usage with.
    #[serde(with = "crate::object_store::project_id::optional_project_id")]
    pub project_id: Option<ProjectId>,
    /// Mode, uid, gid, and rdev
    pub posix_attributes: Option<PosixAttributesV32>,
    /// The timestamp at which the object was last read (i.e. atime).
    pub access_time: TimestampV49,
    /// The timestamp at which the object's status was last modified (i.e. ctime).
    pub change_time: TimestampV49,
}

pub type ExtendedAttributeValue = ExtendedAttributeValueV32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ExtendedAttributeValueV32 {
    /// The extended attribute value is stored directly in this object. If the value is above a
    /// certain size, it should be stored as an attribute with extents instead.
    Inline(#[serde(with = "crate::zerocopy_serialization")] Vec<u8>),
    /// The extended attribute value is stored as an attribute with extents. The attribute id
    /// should be chosen to be within the range of 64-512.
    AttributeId(AttributeId),
}

/// Id and descriptor for a child entry.
pub type ChildValue = ChildValueV32;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint, Versioned)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct ChildValueV32 {
    /// The ID of the child object.
    pub object_id: u64,
    /// Describes the type of the child.
    pub object_descriptor: ObjectDescriptorV32,
}

pub type RootDigest = RootDigestV33;

#[derive(
    Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd, Serialize, Deserialize, TypeFingerprint,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum RootDigestV33 {
    Sha256([u8; 32]),
    Sha512(#[serde(with = "crate::zerocopy_serialization")] Vec<u8>),
}

pub type FsverityMetadata = FsverityMetadataV50;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, TypeFingerprint, Versioned)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum FsverityMetadataV50 {
    /// The root hash and salt.
    Internal(RootDigestV33, #[serde(with = "crate::zerocopy_serialization")] Vec<u8>),
    /// The root hash and salt are in a descriptor inside the merkle attribute.
    F2fs(std::ops::Range<u64>),
}

pub type EncryptionKey = EncryptionKeyV70;
pub type EncryptionKeyV70 = fxfs_crypto::EncryptionKey;

pub type EncryptionKeys = EncryptionKeysV70;

#[derive(Clone, Default, Debug, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct EncryptionKeysV70(pub(super) Vec<(u64, EncryptionKeyV70)>);

impl EncryptionKeys {
    pub fn get(&self, id: u64) -> Option<&EncryptionKey> {
        self.0.iter().find_map(|(i, key)| (*i == id).then_some(key))
    }

    pub fn insert(&mut self, id: u64, key: EncryptionKey) {
        self.0.push((id, key))
    }

    pub fn remove(&mut self, id: u64) -> Option<EncryptionKey> {
        if let Some(ix) = self.0.iter().position(|(k, _)| *k == id) {
            Some(self.0.remove(ix).1)
        } else {
            None
        }
    }
}

impl From<EncryptionKeys> for BTreeMap<u64, WrappedKey> {
    fn from(keys: EncryptionKeys) -> Self {
        keys.0.into_iter().map(|(id, key)| (id, key.into())).collect()
    }
}

impl From<Vec<(u64, EncryptionKey)>> for EncryptionKeys {
    fn from(value: Vec<(u64, EncryptionKey)>) -> Self {
        Self(value)
    }
}

impl std::ops::Deref for EncryptionKeys {
    type Target = Vec<(u64, EncryptionKey)>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

/// ObjectValue is the value of an item in the object store.
/// Note that the tree stores deltas on objects, so these values describe deltas. Unless specified
/// otherwise, a value indicates an insert/replace mutation.
///
/// See the variants of [`ObjectKeyDataV68`] for the valid `(ObjectKeyData, ObjectValue)` pairings.
pub type ObjectValue = ObjectValueV70;
impl Value for ObjectValue {
    const DELETED_MARKER: Self = Self::None;
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, TypeFingerprint, Versioned)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ObjectValueV70 {
    /// Some keys have no value (this often indicates a tombstone of some sort).  Records with this
    /// value are always filtered when a major compaction is performed, so the meaning must be the
    /// same as if the item was not present.
    None,
    /// Some keys have no value but need to differentiate between a present value and no value
    /// (None) i.e. their value is really a boolean: None => false, Some => true.
    Some,
    /// The value for an ObjectKey::Object record.
    Object {
        kind: ObjectKindV70,
        attributes: ObjectAttributesV68,
        /// Legacy pre-V68 `allocated_size` carried over across 1-to-1 deserialization migration.
        /// Newly created V68+ objects set `0`; superseded whenever `ObjectKeyData::AllocatedSize`
        /// is present (and cleared when major compaction splits it out).
        ///
        /// See `ALLOCATED_SIZE_SPLIT_VERSION`: runtime fallback paths can be removed once
        /// `EARLIEST_SUPPORTED_VERSION >= ALLOCATED_SIZE_SPLIT_VERSION`, and this field can be
        /// dropped in a follow-up `ObjectValue` version bump.
        legacy_allocated_size: u64,
    },
    /// Specifies encryption keys to use for an object.
    Keys(EncryptionKeysV70),
    /// An attribute associated with an object. |size| is the size of the attribute in bytes.
    Attribute { size: u64, has_overwrite_extents: bool },
    /// An extent associated with an object.
    Extent(ExtentValueV65),
    /// A child of an object.
    Child(ChildValue),
    /// Legacy (< V68) graveyard trim value retained for reading pre-V68 images; V68+ writes
    /// record pending trims on `ObjectKeyData::GraveyardTrimEntry` with `ObjectValue::Some`.
    ///
    /// See `ALLOCATED_SIZE_SPLIT_VERSION`: compatibility handling must remain until
    /// `EARLIEST_SUPPORTED_VERSION > ALLOCATED_SIZE_SPLIT_VERSION` (unless `major_iter` also
    /// migrates `ObjectValue::Trim`), and this variant can be dropped in a follow-up `ObjectValue`
    /// version bump (cannot be deleted in-place without shifting subsequent variant discriminants).
    Trim,
    /// Byte and node counts used for project ID limits/usage (`ObjectKeyData::Project`) and POSIX
    /// user/group usage (`ObjectKeyData::PosixOwner`).
    BytesAndNodes(BytesAndNodes),
    /// A value for an extended attribute. Either inline or a redirection to an attribute with
    /// extents.
    ExtendedAttribute(ExtendedAttributeValueV32),
    /// An attribute associated with a verified file object. |size| is the size of the attribute
    /// in bytes.
    VerifiedAttribute { size: u64, fsverity_metadata: FsverityMetadataV50 },
    /// A `BLOB_METADATA` attribute. `size` is the size of the attribute in bytes;
    /// `uncompressed_size` is the blob's uncompressed size in bytes.
    BlobMetadataAttribute { size: u64, uncompressed_size: u64 },
    /// The value for an `ObjectKey::allocated_size` record: the number of bytes allocated to all
    /// extents across all attributes for this object.
    AllocatedSize(u64),
}

/// Storage for a pair of related byte and node values.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub struct BytesAndNodes {
    pub bytes: i64,
    pub nodes: i64,
}

impl BytesAndNodes {
    pub fn is_zero(&self) -> bool {
        self.bytes == 0 && self.nodes == 0
    }
}

impl std::ops::Add for BytesAndNodes {
    type Output = Self;
    fn add(self, rhs: Self) -> Self {
        Self {
            bytes: self.bytes.saturating_add(rhs.bytes),
            nodes: self.nodes.saturating_add(rhs.nodes),
        }
    }
}

impl std::ops::AddAssign for BytesAndNodes {
    fn add_assign(&mut self, rhs: Self) {
        *self = *self + rhs;
    }
}

impl From<BytesAndNodes> for ObjectValue {
    fn from(value: BytesAndNodes) -> Self {
        ObjectValue::BytesAndNodes(value)
    }
}

impl ObjectValue {
    /// Creates an ObjectValue for a file object.
    pub fn file(
        refs: u64,
        creation_time: Timestamp,
        modification_time: Timestamp,
        access_time: Timestamp,
        change_time: Timestamp,
        project_id: Option<ProjectId>,
        posix_attributes: Option<PosixAttributes>,
    ) -> ObjectValue {
        ObjectValue::Object {
            kind: ObjectKind::File { refs },
            attributes: ObjectAttributes {
                creation_time,
                modification_time,
                project_id,
                posix_attributes,
                access_time,
                change_time,
            },
            legacy_allocated_size: 0,
        }
    }
    pub fn keys(encryption_keys: EncryptionKeys) -> ObjectValue {
        ObjectValue::Keys(encryption_keys)
    }
    /// Creates an ObjectValue for an object attribute.
    pub fn attribute(size: u64, has_overwrite_extents: bool) -> ObjectValue {
        ObjectValue::Attribute { size, has_overwrite_extents }
    }
    /// Creates an ObjectValue for an object attribute of a verified file.
    pub fn verified_attribute(size: u64, fsverity_metadata: FsverityMetadata) -> ObjectValue {
        ObjectValue::VerifiedAttribute { size, fsverity_metadata }
    }
    /// Creates an ObjectValue for a `BLOB_METADATA` attribute.
    pub fn blob_metadata_attribute(size: u64, uncompressed_size: u64) -> ObjectValue {
        ObjectValue::BlobMetadataAttribute { size, uncompressed_size }
    }
    /// Creates an ObjectValue for an insertion/replacement of an object extent.
    pub fn extent(device_offset: u64, key_id: u64) -> ObjectValue {
        ObjectValue::Extent(ExtentValue::new_raw(device_offset, key_id))
    }
    /// Creates an ObjectValue for a deletion of an object extent.
    pub fn deleted_extent() -> ObjectValue {
        ObjectValue::Extent(ExtentValue::deleted_extent())
    }
    /// Creates an ObjectValue for an object child.
    pub fn child(object_id: u64, object_descriptor: ObjectDescriptor) -> ObjectValue {
        ObjectValue::Child(ChildValue { object_id, object_descriptor })
    }
    /// Creates an ObjectValue for an object symlink.
    pub fn symlink(
        link: impl Into<Box<[u8]>>,
        creation_time: Timestamp,
        modification_time: Timestamp,
        project_id: Option<ProjectId>,
    ) -> ObjectValue {
        ObjectValue::Object {
            kind: ObjectKind::Symlink { refs: 1, link: link.into() },
            attributes: ObjectAttributes {
                creation_time,
                modification_time,
                project_id,
                ..Default::default()
            },
            legacy_allocated_size: 0,
        }
    }
    /// Creates an ObjectValue for an encrypted symlink object.
    pub fn encrypted_symlink(
        link: impl Into<Box<[u8]>>,
        creation_time: Timestamp,
        modification_time: Timestamp,
        project_id: Option<ProjectId>,
    ) -> ObjectValue {
        ObjectValue::Object {
            kind: ObjectKind::EncryptedSymlink { refs: 1, link: link.into() },
            attributes: ObjectAttributes {
                creation_time,
                modification_time,
                project_id,
                ..Default::default()
            },
            legacy_allocated_size: 0,
        }
    }
    /// Creates an ObjectValue for a non-inline symlink object whose target is stored in
    /// `AttributeId::DATA`.
    pub fn non_inline_symlink(
        creation_time: Timestamp,
        modification_time: Timestamp,
        project_id: Option<ProjectId>,
    ) -> ObjectValue {
        ObjectValue::Object {
            kind: ObjectKind::NonInlineSymlink { refs: 1 },
            attributes: ObjectAttributes {
                creation_time,
                modification_time,
                project_id,
                ..Default::default()
            },
            legacy_allocated_size: 0,
        }
    }
    pub fn inline_extended_attribute(value: impl Into<Vec<u8>>) -> ObjectValue {
        ObjectValue::ExtendedAttribute(ExtendedAttributeValue::Inline(value.into()))
    }
    pub fn extended_attribute(attribute_id: AttributeId) -> ObjectValue {
        ObjectValue::ExtendedAttribute(ExtendedAttributeValue::AttributeId(attribute_id))
    }
}

pub type ObjectItem = ObjectItemV71;

pub type ObjectItemV71 = Item<ObjectKeyV71, ObjectValueV70>;

impl ObjectItem {
    pub fn is_tombstone(&self) -> bool {
        matches!(
            self,
            Item {
                key: ObjectKey { data: ObjectKeyData::Object, .. },
                value: ObjectValue::None,
                ..
            }
        )
    }
}

// If the given item describes an extent, unwraps it and returns the extent key/value.
impl<'a> From<ItemRef<'a, ObjectKey, ObjectValue>>
    for Option<(/*object-id*/ u64, AttributeId, &'a Extent, &'a ExtentValue)>
{
    fn from(item: ItemRef<'a, ObjectKey, ObjectValue>) -> Self {
        match item {
            ItemRef {
                key:
                    ObjectKey {
                        object_id,
                        data:
                            ObjectKeyData::Attribute(
                                attribute_id, //
                                AttributeKey::Extent(extent_key),
                            ),
                    },
                value: ObjectValue::Extent(extent_value),
                ..
            } => Some((*object_id, *attribute_id, extent_key, extent_value)),
            _ => None,
        }
    }
}

pub type FxfsKey = FxfsKeyV49;
pub type FxfsKeyV49 = fxfs_crypto::FxfsKey;

#[derive(
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Debug,
    Serialize,
    Deserialize,
    Hash,
    SerializeKey,
    TypeFingerprint,
)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
#[repr(transparent)]
pub struct AttributeId(pub u64);

impl AttributeId {
    /// The common case for extents which cover the data payload of an object.
    pub const DATA: Self = Self(0);

    /// Contains a serialized and versioned `BlobMetadata` struct. Use [`BlobMetadata::read_from`]
    /// and [`BlobMetadata::write_to`] to access this attribute.
    pub const BLOB_METADATA: Self = Self(3);

    // Attribute ID 1 was previously used for unversioned blob metadata (`BLOB_MERKLE`).

    /// For fsverity files in Fxfs, we store the merkle tree of the verified file at a well-known
    /// attribute.
    pub const FSVERITY_MERKLE: Self = Self(2);

    /// For storing an associated profile of paging activity.
    pub const PROFILE_RECORDING: Self = Self(4);

    /// The range of fxfs attribute IDs which are reserved for extended attribute values. Whenever a
    /// new attribute is needed, the first unused ID will be chosen from this range. It's
    /// technically safe to change these values, but it has potential consequences - they are only
    /// used during ID selection, so any existing extended attributes keep their IDs, which means
    /// any past or present selected range here could potentially have used attributes unless they
    /// are explicitly migrated, which isn't currently done.
    pub const XATTR_RANGE_START: Self = Self(64);
    pub const XATTR_RANGE_END: Self = Self(512);

    /// A semantic alias for the `0` attribute ID, indicating that it is being used as a starting
    /// point to iterate over all attributes rather than specifically looking up the primary data
    /// attribute [`AttributeId::DATA`].
    pub const SORTED_START: Self = Self(0);

    /// An attribute ID to use in tests when no particular ID is necessary.
    #[cfg(test)]
    pub const TEST_ID: Self = Self(u64::MAX - 1000);

    pub const fn raw(self) -> u64 {
        self.0
    }

    /// Returns the current id + 1.
    pub const fn next(self) -> Self {
        Self(self.0 + 1)
    }

    /// Returns the current id + 1, or `None` if `self` is `u64::MAX`.
    pub const fn checked_next(self) -> Option<Self> {
        match self.0.checked_add(1) {
            Some(next) => Some(Self(next)),
            None => None,
        }
    }

    /// Returns true if the attribute ID is within the range of extended attributes.
    pub const fn is_xattr(self) -> bool {
        self.0 >= Self::XATTR_RANGE_START.0 && self.0 < Self::XATTR_RANGE_END.0
    }
}

impl log::kv::ToValue for AttributeId {
    fn to_value(&self) -> log::kv::Value<'_> {
        log::kv::Value::from(self.0)
    }
}

impl std::fmt::Display for AttributeId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(&self.0, f)
    }
}

#[cfg(test)]
mod tests {
    use super::{
        AttributeId, AttributeKey, DirType, EncryptionKey, EncryptionKeyV56, FscryptDirInfo,
        FscryptFilenamesMode, FscryptPolicyFlags, ObjectKey, ObjectValue, PosixOwner, TimestampV49,
    };
    use crate::errors::FxfsError;
    use crate::lsm_tree::types::{
        Coalesce as _, FuzzyHash as _, Item, LayerKey, OrdLowerBound as _, OrdUpperBound as _,
    };
    use crate::object_store::ProjectId;
    use crate::object_store::extent::MIN_BLOCK_SIZE;
    use crate::object_store::extent_record::ExtentValue;
    use fxfs_crypto::{FXFS_WRAPPED_KEY_SIZE, FxfsKey, WrappedKeyBytes};
    use std::cmp::Ordering;
    use std::ops::Add;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    const MIB: u64 = 1024 * 1024;

    // Smoke test to ensure hash stability for Fxfs objects.
    // If this test fails, the hash algorithm changed, and that won't do -- Fxfs relies on stable
    // hash values, and existing images will appear to be corrupt if they change (see
    // https://fxbug.dev/419133532).
    #[test]
    fn test_hash_stability() {
        // Persistent layer bloom filters are skipped on older versions (we can't downgrade keys to
        // hash them, and older layers are compacted away after upgrade), so we only care about
        // hash stability for the latest ObjectKey version.  If key hashing intentionally changes
        // as part of a LATEST_VERSION bump, regenerate the expected hashes below.
        assert_eq!(
            &ObjectKey::object(100).fuzzy_hash().collect::<Vec<_>>()[..],
            &[5931462324302496567]
        );
        assert_eq!(
            &ObjectKey::extent(1, AttributeId::DATA, 0..2 * 1024 * 1024)
                .fuzzy_hash()
                .collect::<Vec<_>>()[..],
            &[5251403548286073836, 9248183239202234216]
        );
    }

    #[test]
    fn test_fuzzy_hash_len() {
        let key = ObjectKey::object(100);
        let mut iter = key.fuzzy_hash();
        assert_eq!(iter.len(), 1);
        assert_eq!(iter.size_hint(), (1, Some(1)));
        assert!(iter.next().is_some());
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.size_hint(), (0, Some(0)));
        assert_eq!(iter.next(), None);

        let key = ObjectKey::extent(1, AttributeId::DATA, 0..2 * 1024 * 1024);
        let mut iter = key.fuzzy_hash();
        assert_eq!(iter.len(), 2);
        assert_eq!(iter.size_hint(), (2, Some(2)));
        assert!(iter.next().is_some());
        assert_eq!(iter.len(), 1);
        assert_eq!(iter.size_hint(), (1, Some(1)));
        assert!(iter.next().is_some());
        assert_eq!(iter.len(), 0);
        assert_eq!(iter.size_hint(), (0, Some(0)));
        assert_eq!(iter.next(), None);
    }

    #[test]
    fn test_next_key() {
        assert_eq!(
            ObjectKey::extent(1, AttributeId::TEST_ID, 25 * MIN_BLOCK_SIZE..100 * MIN_BLOCK_SIZE)
                .next_key()
                .unwrap(),
            ObjectKey::extent(1, AttributeId::TEST_ID, 100 * MIN_BLOCK_SIZE..101 * MIN_BLOCK_SIZE)
        );
        assert_eq!(ObjectKey::object(100).next_key(), None);
    }

    #[test]
    fn test_range_key() {
        const ATTR_ID: AttributeId = AttributeId::TEST_ID;
        // Make sure we disallow using extent keys with point queries. Other object keys should
        // still be allowed with point queries.
        assert!(ObjectKey::extent(1, ATTR_ID, 0..2 * 1024 * 1024).is_range_key());
        assert!(!ObjectKey::object(100).is_range_key());

        assert_eq!(ObjectKey::object(1).overlaps(&ObjectKey::object(1)), true);
        assert_eq!(ObjectKey::object(1).overlaps(&ObjectKey::object(2)), false);
        assert_eq!(ObjectKey::extent(1, ATTR_ID, 0..100).overlaps(&ObjectKey::object(1)), false);
        assert_eq!(ObjectKey::object(1).overlaps(&ObjectKey::extent(1, ATTR_ID, 0..100)), false);
        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 0..100).overlaps(&ObjectKey::extent(2, ATTR_ID, 0..100)),
            false
        );
        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 0..100).overlaps(&ObjectKey::extent(
                1,
                ATTR_ID.next(),
                0..100
            )),
            false
        );
        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 0..100).overlaps(&ObjectKey::extent(1, ATTR_ID, 0..100)),
            true
        );

        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 0..50).overlaps(&ObjectKey::extent(1, ATTR_ID, 49..100)),
            true
        );
        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 49..100).overlaps(&ObjectKey::extent(1, ATTR_ID, 0..50)),
            true
        );

        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 0..50).overlaps(&ObjectKey::extent(1, ATTR_ID, 50..100)),
            false
        );
        assert_eq!(
            ObjectKey::extent(1, ATTR_ID, 50..100).overlaps(&ObjectKey::extent(1, ATTR_ID, 0..50)),
            false
        );
    }

    #[test]
    fn test_object_key_ordering() {
        let p1 = ProjectId::new(1).unwrap();

        // ObjectKeyData::Object must sort before every other key for the same object_id because it
        // doubles as a tombstone that merges with all following keys for that object.
        let obj = ObjectKey::object(10);
        let other_keys_same_obj = [
            ObjectKey::keys(10),
            ObjectKey::attribute(10, AttributeId::DATA, AttributeKey::Attribute),
            ObjectKey::extent(10, AttributeId::DATA, 0..512),
            ObjectKey::child(10, "a", DirType::Normal),
            ObjectKey::graveyard_entry(10, 1),
            ObjectKey::project_limit(10, p1),
            ObjectKey::project_usage(10, p1),
            ObjectKey::extended_attribute(10, b"x".to_vec()),
            ObjectKey::graveyard_attribute_entry(10, 1, AttributeId::DATA),
            ObjectKey::encrypted_child(10, vec![1], Some(0)),
            ObjectKey::child(10, "a", DirType::LegacyCasefold),
            ObjectKey::encrypted_child(10, vec![1], None),
            ObjectKey::child(10, "a", DirType::Casefold),
            ObjectKey::posix_owner_usage(10, PosixOwner::User(0)),
            ObjectKey::posix_owner_usage(10, PosixOwner::Group(0)),
            ObjectKey::graveyard_trim_entry(10, 1),
            ObjectKey::allocated_size(10),
        ];
        for key in &other_keys_same_obj {
            assert!(obj < *key, "{obj:?} must sort before {key:?}");
            assert_eq!(obj.cmp_upper_bound(key), Ordering::Less);
            assert_eq!(obj.cmp_lower_bound(key), Ordering::Less);
        }

        // AttributeKey::Attribute must precede AttributeKey::Extent for the same attribute_id.
        let attr_meta = ObjectKey::attribute(10, AttributeId::DATA, AttributeKey::Attribute);
        let attr_extent = ObjectKey::extent(10, AttributeId::DATA, 0..512);
        assert!(attr_meta < attr_extent);
        assert_eq!(attr_meta.cmp_upper_bound(&attr_extent), Ordering::Less);
        assert_eq!(attr_meta.cmp_lower_bound(&attr_extent), Ordering::Less);

        // OrdUpperBound vs OrdLowerBound for overlapping extents on the same (object_id, attr_id).
        let wide = ObjectKey::extent(10, AttributeId::DATA, 0..1024);
        let short_same_end = ObjectKey::extent(10, AttributeId::DATA, 512..1024);
        let later_end = ObjectKey::extent(10, AttributeId::DATA, 512..2048);

        // Upper-bound ordering compares `end` ascending, tie-breaking by `start` descending.
        assert_eq!(short_same_end.cmp_upper_bound(&wide), Ordering::Less);
        assert_eq!(wide.cmp_upper_bound(&later_end), Ordering::Less);
        assert_eq!(short_same_end.cmp_upper_bound(&later_end), Ordering::Less);

        // Lower-bound ordering compares `start` only.
        assert_eq!(wide.cmp_lower_bound(&short_same_end), Ordering::Less);
        assert_eq!(short_same_end.cmp_lower_bound(&later_end), Ordering::Equal);

        // Different object_id or attribute_id takes precedence over extent bounds.
        let next_attr = ObjectKey::extent(10, AttributeId::DATA.next(), 0..512);
        let next_obj = ObjectKey::extent(11, AttributeId::DATA, 0..512);
        assert_eq!(later_end.cmp_upper_bound(&next_attr), Ordering::Less);
        assert_eq!(later_end.cmp_lower_bound(&next_attr), Ordering::Less);
        assert_eq!(next_attr.cmp_upper_bound(&next_obj), Ordering::Less);
        assert_eq!(next_attr.cmp_lower_bound(&next_obj), Ordering::Less);
    }

    #[test]
    fn test_coalesce_extents() {
        // Adjacent deleted extents within a single 1 MiB FuzzyHash bucket coalesce, including up to
        // the exact bucket boundary.
        let left_del = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, 0..512),
            ObjectValue::deleted_extent(),
        );
        let right_del = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, 512..MIB),
            ObjectValue::deleted_extent(),
        );
        assert_eq!(
            ObjectKey::coalesce(left_del.as_item_ref(), right_del.as_item_ref()).unwrap(),
            Some(Item::new(
                ObjectKey::extent(1, AttributeId::DATA, 0..MIB),
                ObjectValue::deleted_extent(),
            ))
        );

        // Adjacent Raw extents with matching key_id and contiguous device_offset coalesce.
        let left_raw = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, 0..1024),
            ObjectValue::extent(4096, 2),
        );
        let right_raw = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
            ObjectValue::extent(5120, 2),
        );
        assert_eq!(
            ObjectKey::coalesce(left_raw.as_item_ref(), right_raw.as_item_ref()).unwrap(),
            Some(Item::new(
                ObjectKey::extent(1, AttributeId::DATA, 0..2048),
                ObjectValue::extent(4096, 2),
            ))
        );

        // Adjacent Overwrite extents with matching key_id and contiguous device_offset coalesce.
        let left_ow = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, MIB..MIB + 1024),
            ObjectValue::Extent(ExtentValue::initialized_overwrite_extent(8192, 3)),
        );
        let right_ow = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, MIB + 1024..2 * MIB),
            ObjectValue::Extent(ExtentValue::initialized_overwrite_extent(9216, 3)),
        );
        assert_eq!(
            ObjectKey::coalesce(left_ow.as_item_ref(), right_ow.as_item_ref()).unwrap(),
            Some(Item::new(
                ObjectKey::extent(1, AttributeId::DATA, MIB..2 * MIB),
                ObjectValue::Extent(ExtentValue::initialized_overwrite_extent(8192, 3)),
            ))
        );

        // Must not coalesce across a 1 MiB FuzzyHash bucket boundary.
        let before_boundary = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, MIB - 512..MIB),
            ObjectValue::deleted_extent(),
        );
        let after_boundary = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, MIB..MIB + 512),
            ObjectValue::deleted_extent(),
        );
        assert_eq!(
            ObjectKey::coalesce(before_boundary.as_item_ref(), after_boundary.as_item_ref())
                .unwrap(),
            None
        );

        let non_coalescing_pairs = [
            // Different object_id.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(2, AttributeId::DATA, 1024..2048),
                    ObjectValue::extent(5120, 2),
                ),
            ),
            // Different attribute_id.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA.next(), 1024..2048),
                    ObjectValue::extent(5120, 2),
                ),
            ),
            // Non-extent key.
            (Item::new(ObjectKey::object(1), ObjectValue::None), right_raw.clone()),
            // Logical range gap with contiguous device offsets.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 2048..3072),
                    ObjectValue::extent(5120, 2),
                ),
            ),
            // Zero-length left extent with compatible Raw value and matching device_offset.
            (
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..1024),
                    ObjectValue::extent(5120, 2),
                ),
                right_raw.clone(),
            ),
            // Zero-length right extent with compatible Raw value and matching device_offset.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..1024),
                    ObjectValue::extent(5120, 2),
                ),
            ),
            // Mismatched extent modes (Raw vs Overwrite).
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
                    ObjectValue::Extent(ExtentValue::initialized_overwrite_extent(5120, 2)),
                ),
            ),
            // OverwritePartial extents carry per-block bitmaps and do not coalesce.
            (
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 0..1024),
                    ObjectValue::Extent(ExtentValue::blank_overwrite_extent(4096, 2, 2)),
                ),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
                    ObjectValue::Extent(ExtentValue::blank_overwrite_extent(5120, 2, 2)),
                ),
            ),
            // Mismatched key_id.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
                    ObjectValue::extent(5120, 99),
                ),
            ),
            // Non-contiguous device_offset.
            (
                left_raw.clone(),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
                    ObjectValue::extent(8192, 2),
                ),
            ),
            // device_offset addition overflow (wraps to 512 without checked_add).
            (
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 0..1024),
                    ObjectValue::extent(u64::MAX - 511, 2),
                ),
                Item::new(
                    ObjectKey::extent(1, AttributeId::DATA, 1024..2048),
                    ObjectValue::extent(512, 2),
                ),
            ),
        ];
        for (left, right) in &non_coalescing_pairs {
            assert_eq!(
                ObjectKey::coalesce(left.as_item_ref(), right.as_item_ref()).unwrap(),
                None,
                "unexpected coalesce of {left:?} and {right:?}"
            );
        }

        // Overlapping extents violate LSM stream invariants and return FxfsError::Inconsistent.
        let overlap_right = Item::new(
            ObjectKey::extent(1, AttributeId::DATA, 512..1536),
            ObjectValue::extent(4608, 2),
        );
        let err = ObjectKey::coalesce(left_raw.as_item_ref(), overlap_right.as_item_ref())
            .expect_err("overlapping extents must fail coalescing");
        assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
    }

    #[test]
    fn test_timestamp() {
        fn compare_time(std_time: Duration) {
            let ts_time: TimestampV49 = std_time.into();
            assert_eq!(<TimestampV49 as Into<Duration>>::into(ts_time), std_time);
            assert_eq!(ts_time.subsec_nanos(), std_time.subsec_nanos());
            assert_eq!(ts_time.as_secs(), std_time.as_secs());
            assert_eq!(ts_time.as_nanos() as u128, std_time.as_nanos());
        }
        compare_time(Duration::from_nanos(0));
        compare_time(Duration::from_nanos(u64::MAX));
        compare_time(SystemTime::now().duration_since(UNIX_EPOCH).unwrap());

        let ts: TimestampV49 = Duration::from_secs(u64::MAX - 1).into();
        assert_eq!(ts.nanos, u64::MAX);

        let ts: TimestampV49 = (Duration::from_nanos(u64::MAX).add(Duration::from_nanos(1))).into();
        assert_eq!(ts.nanos, u64::MAX);
    }

    #[test]
    fn test_legacy_fxfs_key_decoding_fails() {
        let fxfs_key =
            FxfsKey { wrapping_key_id: [1; 16], key: WrappedKeyBytes([2; FXFS_WRAPPED_KEY_SIZE]) };

        let key = EncryptionKey::LegacyFxfs(fxfs_key.clone());
        let mut buf = Vec::new();
        bincode::serialize_into(&mut buf, &key).expect("serialize succeeds");
        assert!(bincode::deserialize::<EncryptionKey>(&buf).is_err());

        let key_v56 = EncryptionKeyV56::LegacyFxfs(fxfs_key);
        let mut buf_v56 = Vec::new();
        bincode::serialize_into(&mut buf_v56, &key_v56).expect("serialize succeeds");
        assert!(bincode::deserialize::<EncryptionKeyV56>(&buf_v56).is_err());
    }

    #[test]
    fn test_bytes_and_nodes_saturating_add() {
        use super::BytesAndNodes;

        let max = BytesAndNodes { bytes: i64::MAX, nodes: i64::MAX };
        let one = BytesAndNodes { bytes: 1, nodes: 1 };
        assert_eq!(max + one, max);
        let mut assigned = max;
        assigned += one;
        assert_eq!(assigned, max);

        let min = BytesAndNodes { bytes: i64::MIN, nodes: i64::MIN };
        let neg_one = BytesAndNodes { bytes: -1, nodes: -1 };
        assert_eq!(min + neg_one, min);
        let mut assigned_min = min;
        assigned_min += neg_one;
        assert_eq!(assigned_min, min);

        let a = BytesAndNodes { bytes: 100, nodes: -5 };
        let b = BytesAndNodes { bytes: -40, nodes: 12 };
        assert_eq!(a + b, BytesAndNodes { bytes: 60, nodes: 7 });
    }

    #[test]
    fn test_fscrypt_dir_info_try_from_policy() {
        let key_id = [0x42; 16];
        let minimal =
            fidl_fuchsia_io::FscryptPolicy { key_identifier: Some(key_id), ..Default::default() };
        assert_eq!(
            FscryptDirInfo::try_from(&minimal).expect("minimal policy should succeed"),
            FscryptDirInfo {
                wrapping_key_id: key_id,
                flags: FscryptPolicyFlags::empty(),
                filenames_mode: FscryptFilenamesMode::Aes256Cts,
            }
        );

        let missing_key = fidl_fuchsia_io::FscryptPolicy {
            flags: Some(fidl_fuchsia_io::FscryptPolicyFlags::PAD_16),
            ..Default::default()
        };
        assert!(matches!(FscryptDirInfo::try_from(&missing_key), Err(FxfsError::InvalidArgs)));

        let unknown_mode = fidl_fuchsia_io::FscryptPolicy {
            key_identifier: Some(key_id),
            flags: Some(
                fidl_fuchsia_io::FscryptPolicyFlags::PAD_16
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64,
            ),
            filenames_mode: Some(
                fidl_fuchsia_io::FscryptFilenamesMode::from_primitive_allow_unknown(99),
            ),
            ..Default::default()
        };
        assert!(matches!(FscryptDirInfo::try_from(&unknown_mode), Err(FxfsError::NotSupported)));

        let unknown_flags = fidl_fuchsia_io::FscryptPolicy {
            key_identifier: Some(key_id),
            flags: Some(fidl_fuchsia_io::FscryptPolicyFlags::from_bits_retain(0x80)),
            ..Default::default()
        };
        assert!(matches!(FscryptDirInfo::try_from(&unknown_flags), Err(FxfsError::NotSupported)));

        let conflicting_flags = fidl_fuchsia_io::FscryptPolicy {
            key_identifier: Some(key_id),
            flags: Some(
                fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_64
                    | fidl_fuchsia_io::FscryptPolicyFlags::IV_INO_LBLK_32,
            ),
            ..Default::default()
        };
        assert!(matches!(
            FscryptDirInfo::try_from(&conflicting_flags),
            Err(FxfsError::InvalidArgs)
        ));
    }
}
