// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// TODO(https://fxbug.dev/294069602): need validation after deserialization.

use crate::bitmap::{Bitmap, BitmapV65};
use crate::checksum::{Checksum, Checksums, ChecksumsV38};
use crate::serialized_types::{Migrate, migrate_nodefault, migrate_to_version};
use bit_vec::BitVec;
use fprint::TypeFingerprint;
use serde::{Deserialize, Serialize};
use static_assertions::const_assert_eq;

/// The mode the extent is operating in. This changes how writes work to this region of the file.
pub type ExtentMode = ExtentModeV65;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ExtentModeV65 {
    /// This extent doesn't have defined write semantics. The writer chooses how to handle the data
    /// here. Notable uses of this are things which have their own separate checksum mechanism,
    /// like the journal file and blobs.
    Raw,
    /// This extent uses copy-on-write semantics. We store the post-encryption checksums for data
    /// validation. New writes to this logical range are written to new extents.
    Cow(ChecksumsV38),
    /// This extent uses overwrite semantics. The bitmap keeps track of blocks which have been
    /// written to at least once. Blocks which haven't been written to at least once are logically
    /// zero, so the bitmap needs to be accounted for while reading. While this extent exists, new
    /// writes to this logical range will go to the same on-disk location.
    OverwritePartial(BitmapV65),
    /// This extent uses overwrite semantics. Every block in this extent has been written to at
    /// least once, so we don't store the block bitmap anymore. While this extent exists, new
    /// writes to this logical range will go to the same on-disk location.
    Overwrite,
}

#[derive(Migrate, Debug, Clone, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[migrate_to_version(ExtentModeV65)]
#[migrate_nodefault]
pub enum ExtentModeV38 {
    Raw,
    Cow(ChecksumsV38),
    OverwritePartial(BitVec),
    Overwrite,
}

#[cfg(fuzz)]
impl<'a> arbitrary::Arbitrary<'a> for ExtentModeV38 {
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(match u.int_in_range(0..=3)? {
            0 => ExtentModeV38::Raw,
            1 => ExtentModeV38::Cow(u.arbitrary()?),
            2 => {
                let mut bv = BitVec::from_bytes(u.arbitrary()?);
                if !bv.is_empty() {
                    let trim = u.int_in_range(0..=7)?;
                    bv.truncate(bv.len() - trim);
                }
                ExtentModeV38::OverwritePartial(bv)
            }
            3 => ExtentModeV38::Overwrite,
            _ => unreachable!(),
        })
    }
}

/// ExtentValue is the payload for an extent in the object store, which describes where the extent
/// is physically located.
pub type ExtentValue = ExtentValueV65;

/// When barriers are disabled, each block's checksum (`Checksum`) is written to the journal twice:
/// once in the object store's `ExtentMode::Cow(Checksums)` mutation and once in
/// `JournalRecord::DataChecksums`. Because `Checksums` uses `zerocopy_serialization`, each
/// checksum is serialized as raw uncompressed bytes (`std::mem::size_of::<Checksum>()`).
pub const JOURNAL_CHECKSUM_BYTES_PER_BLOCK: usize = 2 * std::mem::size_of::<Checksum>();
const_assert_eq!(JOURNAL_CHECKSUM_BYTES_PER_BLOCK, 16);

// LINT.IfChange
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ExtentValueV65 {
    /// Indicates a deleted extent; that is, the logical range described by the extent key is
    /// considered to be deleted.
    None,
    /// The location of the extent and other related information.  `key_id` identifies which of the
    /// object's keys should be used.  Unencrypted files should use 0 (which can also be used for
    /// encrypted files).  `mode` describes the write pattern for this extent.
    Some { device_offset: u64, mode: ExtentModeV65, key_id: u64 },
}

#[derive(Migrate, Debug, Clone, Serialize, Deserialize, PartialEq, TypeFingerprint)]
#[migrate_to_version(ExtentValueV65)]
#[migrate_nodefault]
#[cfg_attr(fuzz, derive(arbitrary::Arbitrary))]
pub enum ExtentValueV38 {
    None,
    Some { device_offset: u64, mode: ExtentModeV38, key_id: u64 },
}

/// Maximum serialized size of a varint-encoded `u64` in bincode (`0xFF` tag byte + 8-byte `u64`).
const MAX_VARINT_U64_SIZE: usize = 1 + std::mem::size_of::<u64>();
const_assert_eq!(MAX_VARINT_U64_SIZE, 9);

/// Maximum serialized size of an `ObjectKey::extent` record:
/// `object_id` (u64) + `ObjectKeyData::Attribute` tag (1) + `AttributeId` (u64)
/// + `AttributeKey::Extent` tag (1) + `Extent(Range<u64>)` (2 * u64).
pub(crate) const MAX_EXTENT_KEY_SERIALIZED_SIZE: usize = MAX_VARINT_U64_SIZE // object_id
    + 1 // ObjectKeyData::Attribute discriminant
    + MAX_VARINT_U64_SIZE // attribute_id
    + 1 // AttributeKey::Extent discriminant
    + 2 * MAX_VARINT_U64_SIZE; // Extent(Range<u64>)
const_assert_eq!(MAX_EXTENT_KEY_SERIALIZED_SIZE, 38);

/// Maximum serialized size of an `ObjectValue::Extent(ExtentValue::Some)` record (excluding the
/// per-block checksum bytes):
/// `ObjectValue::Extent` tag (1) + `ExtentValue::Some` tag (1) + `device_offset` (u64)
/// + `ExtentMode::Cow` tag (1) + `Checksums` byte-slice length (u64) + `key_id` (u64).
pub(crate) const MAX_EXTENT_VALUE_SERIALIZED_SIZE: usize = 1 // ObjectValue::Extent discriminant
    + 1 // ExtentValue::Some discriminant
    + MAX_VARINT_U64_SIZE // device_offset
    + 1 // ExtentMode::Cow discriminant
    + MAX_VARINT_U64_SIZE // Checksums byte-slice length
    + MAX_VARINT_U64_SIZE; // key_id
const_assert_eq!(MAX_EXTENT_VALUE_SERIALIZED_SIZE, 30);

/// Maximum serialized size of a `JournalRecord::Mutation` wrapping an
/// `AllocatorMutation::Allocate` (or `Deallocate`) record:
/// `JournalRecord::Mutation` tag (1) + `allocator_object_id` (u64) + `Mutation::Allocator` tag (1)
/// + `AllocatorMutation::Allocate` tag (1) + `device_range: Range<u64>` (2 * u64)
/// + `owner_object_id` (u64).
const MAX_ALLOCATOR_JOURNAL_RECORD_SERIALIZED_SIZE: usize = 1 // JournalRecord::Mutation tag
    + MAX_VARINT_U64_SIZE // allocator_object_id
    + 1 // Mutation::Allocator discriminant
    + 1 // AllocatorMutation::Allocate discriminant
    + 2 * MAX_VARINT_U64_SIZE // device_range: Range<u64>
    + MAX_VARINT_U64_SIZE; // owner_object_id
const_assert_eq!(MAX_ALLOCATOR_JOURNAL_RECORD_SERIALIZED_SIZE, 39);

/// Maximum serialized journal overhead per range in `multi_write_internal` (excluding the
/// per-block checksum payload, which is accounted for by `JOURNAL_CHECKSUM_BYTES_PER_BLOCK`, and
/// assuming one contiguous allocation per range):
/// - `JournalRecord::Mutation` (object store extent): tag (1) + `store_object_id` (u64)
///   + `Mutation::ObjectStore` tag (1) + `MAX_EXTENT_KEY_SERIALIZED_SIZE`
///   + `MAX_EXTENT_VALUE_SERIALIZED_SIZE` + `Item::sequence` (u64) + `Operation::Merge` tag (1).
/// - `JournalRecord::DataChecksums`: tag (1) + `device_range: Range<u64>` (2 * u64)
///   + `Checksums` byte-slice length (u64) + `first_write` (bool, 1).
/// - `JournalRecord::Mutation` (allocator): `MAX_ALLOCATOR_JOURNAL_RECORD_SERIALIZED_SIZE`.
pub const MAX_JOURNAL_BYTES_PER_RANGE: usize = (1 // JournalRecord::Mutation discriminant
    + MAX_VARINT_U64_SIZE // store_object_id
    + 1 // Mutation::ObjectStore discriminant
    + MAX_EXTENT_KEY_SERIALIZED_SIZE
    + MAX_EXTENT_VALUE_SERIALIZED_SIZE
    + MAX_VARINT_U64_SIZE // Item::sequence
    + 1) // Operation::Merge discriminant
    + (1 // JournalRecord::DataChecksums discriminant
    + 2 * MAX_VARINT_U64_SIZE // device_range: Range<u64>
    + MAX_VARINT_U64_SIZE // Checksums byte-slice length
    + 1) // first_write: bool
    + MAX_ALLOCATOR_JOURNAL_RECORD_SERIALIZED_SIZE;
const_assert_eq!(MAX_JOURNAL_BYTES_PER_RANGE, 157);
// LINT.ThenChange(//src/storage/fxfs/src/object_store/object_record.rs, //src/storage/fxfs/src/object_store/transaction.rs)

impl ExtentValue {
    pub fn new(device_offset: u64, mode: ExtentMode, key_id: u64) -> ExtentValue {
        ExtentValue::Some { device_offset, mode, key_id }
    }

    pub fn new_raw(device_offset: u64, key_id: u64) -> ExtentValue {
        Self::new(device_offset, ExtentMode::Raw, key_id)
    }

    /// Creates an ExtentValue with a checksum
    pub fn with_checksum(device_offset: u64, checksums: Checksums, key_id: u64) -> ExtentValue {
        Self::new(device_offset, ExtentMode::Cow(checksums), key_id)
    }

    /// Creates an ExtentValue for an overwrite range with no blocks written to yet.
    pub fn blank_overwrite_extent(
        device_offset: u64,
        num_blocks: usize,
        key_id: u64,
    ) -> ExtentValue {
        Self::new(
            device_offset,
            ExtentMode::OverwritePartial(Bitmap::from_elem(num_blocks, false)),
            key_id,
        )
    }

    /// Creates an ExtentValue for an overwrite range with all the blocks initialized.
    pub fn initialized_overwrite_extent(device_offset: u64, key_id: u64) -> ExtentValue {
        Self::new(device_offset, ExtentMode::Overwrite, key_id)
    }

    /// Creates an ObjectValue for a deletion of an object extent.
    pub fn deleted_extent() -> ExtentValue {
        ExtentValue::None
    }

    pub fn is_deleted(&self) -> bool {
        if let ExtentValue::None = self { true } else { false }
    }

    /// Returns a new ExtentValue offset by `amount`.  Both `amount` and `extent_len` must be
    /// multiples of the underlying block size.
    pub fn offset_by(&self, amount: u64, extent_len: u64) -> Self {
        match self {
            ExtentValue::None => Self::deleted_extent(),
            ExtentValue::Some { device_offset, mode, key_id } => {
                let mode = match mode {
                    ExtentMode::Raw => ExtentMode::Raw,
                    ExtentMode::Cow(checksums) => {
                        if checksums.len() > 0 {
                            let index = (amount / (extent_len / checksums.len() as u64)) as usize;
                            ExtentMode::Cow(checksums.offset_by(index))
                        } else {
                            ExtentMode::Cow(Checksums::fletcher(Vec::new()))
                        }
                    }
                    ExtentMode::Overwrite => ExtentMode::Overwrite,
                    ExtentMode::OverwritePartial(bitmap) => {
                        debug_assert!(!bitmap.is_empty());
                        let index = (amount / (extent_len / bitmap.len() as u64)) as usize;
                        if index < bitmap.len() && bitmap.all_in_range(index..bitmap.len()) {
                            ExtentMode::Overwrite
                        } else {
                            ExtentMode::OverwritePartial(bitmap.slice(index..bitmap.len()))
                        }
                    }
                };
                ExtentValue::Some { device_offset: device_offset + amount, mode, key_id: *key_id }
            }
        }
    }

    /// Returns a new ExtentValue after shrinking the extent from |original_len| to |new_len|.
    pub fn shrunk(&self, original_len: u64, new_len: u64) -> Self {
        match self {
            ExtentValue::None => Self::deleted_extent(),
            ExtentValue::Some { device_offset, mode, key_id } => {
                let mode = match mode {
                    ExtentMode::Raw => ExtentMode::Raw,
                    ExtentMode::Cow(checksums) => {
                        if checksums.len() > 0 {
                            let len = (new_len / (original_len / checksums.len() as u64)) as usize;
                            ExtentMode::Cow(checksums.shrunk(len))
                        } else {
                            ExtentMode::Cow(Checksums::fletcher(Vec::new()))
                        }
                    }
                    ExtentMode::Overwrite => ExtentMode::Overwrite,
                    ExtentMode::OverwritePartial(bitmap) => {
                        debug_assert!(!bitmap.is_empty());
                        let len = (new_len / (original_len / bitmap.len() as u64)) as usize;
                        if len > 0 && bitmap.all_in_range(0..len) {
                            ExtentMode::Overwrite
                        } else {
                            ExtentMode::OverwritePartial(bitmap.slice(0..len))
                        }
                    }
                };
                ExtentValue::Some { device_offset: *device_offset, mode, key_id: *key_id }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ExtentMode, ExtentModeV38, ExtentValue, ExtentValueV38};
    use crate::bitmap::Bitmap;
    use crate::checksum::Checksums;
    use crate::lsm_tree::types::Item;
    use crate::object_store::journal::{JournalRecord, JournalRecordV56};
    use crate::object_store::object_record::{
        AttributeKey, ObjectKey, ObjectKeyDataV54, ObjectKeyV54, ObjectValue, ObjectValueV56,
        ObjectValueV62,
    };
    use crate::object_store::transaction::{
        Mutation, MutationV56, ObjectStoreMutationV56, Operation,
    };
    use crate::object_store::{AttributeId, Extent, VOLUME_DATA_KEY_ID};
    use crate::serialized_types::{
        EARLIEST_SUPPORTED_VERSION, LATEST_VERSION, Version, Versioned, VersionedLatest,
    };
    use bit_vec::BitVec;

    #[test]
    fn extent_value_offset_by() {
        assert_eq!(ExtentValue::None.offset_by(1024, 2048), ExtentValue::None);
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).offset_by(0, 2048),
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).offset_by(1024, 2048),
            ExtentValue::new_raw(2048, VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).offset_by(2048, 2048),
            ExtentValue::new_raw(3072, VOLUME_DATA_KEY_ID)
        );

        let make_checksums = |range: std::ops::Range<u64>| Checksums::fletcher(range.collect());

        // In these tests we are making block size 256.
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .offset_by(0, 2048),
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .offset_by(1024, 2048),
            ExtentValue::with_checksum(2048, make_checksums(4..8), VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .offset_by(2048, 2048),
            ExtentValue::with_checksum(3072, Checksums::fletcher(Vec::new()), VOLUME_DATA_KEY_ID)
        );

        // Takes a place to switch from zeros to ones. The goal is to make sure there is exactly
        // one zero and then only ones where we expect offset to slice.
        let make_bitmap = |cut: usize, length: usize| {
            ExtentMode::OverwritePartial((0..length).map(|i| i >= cut).collect())
        };
        let make_extent =
            |device_offset, mode| ExtentValue::Some { device_offset, mode, key_id: 0 };

        assert_eq!(
            make_extent(1024, make_bitmap(1, 8)).offset_by(0, 2048),
            make_extent(1024, make_bitmap(1, 8))
        );
        assert_eq!(
            make_extent(1024, make_bitmap(5, 8)).offset_by(1024, 2048),
            make_extent(2048, make_bitmap(1, 4))
        );
        assert_eq!(
            make_extent(1024, make_bitmap(4, 8)).offset_by(1024, 2048),
            make_extent(2048, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, make_bitmap(0, 8)).offset_by(2048, 2048),
            make_extent(3072, ExtentMode::OverwritePartial(Bitmap::default()))
        );

        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).offset_by(0, 2048),
            make_extent(1024, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).offset_by(1024, 2048),
            make_extent(2048, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).offset_by(2048, 2048),
            make_extent(3072, ExtentMode::Overwrite)
        );
    }

    #[test]
    fn extent_value_shrunk() {
        assert_eq!(ExtentValue::None.shrunk(2048, 1024), ExtentValue::None);
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).shrunk(2048, 2048),
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).shrunk(2048, 1024),
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID).shrunk(2048, 0),
            ExtentValue::new_raw(1024, VOLUME_DATA_KEY_ID)
        );

        let make_checksums = |range: std::ops::Range<u64>| Checksums::fletcher(range.collect());

        // In these tests we are making block size 256.
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .shrunk(2048, 2048),
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .shrunk(2048, 1024),
            ExtentValue::with_checksum(1024, make_checksums(0..4), VOLUME_DATA_KEY_ID)
        );
        assert_eq!(
            ExtentValue::with_checksum(1024, make_checksums(0..8), VOLUME_DATA_KEY_ID)
                .shrunk(2048, 0),
            ExtentValue::with_checksum(1024, Checksums::fletcher(Vec::new()), VOLUME_DATA_KEY_ID)
        );

        // Takes a place to switch from zeros to ones. The goal is to make sure there is exactly
        // one zero and then only ones where we expect offset to slice.
        let make_bitmap = |cut: usize, length: usize| {
            ExtentMode::OverwritePartial((0..length).map(|i| i >= cut).collect())
        };
        let make_extent =
            |device_offset, mode| ExtentValue::Some { device_offset, mode, key_id: 0 };

        assert_eq!(
            make_extent(1024, make_bitmap(1, 8)).shrunk(2048, 2048),
            make_extent(1024, make_bitmap(1, 8))
        );
        assert_eq!(
            make_extent(1024, make_bitmap(3, 8)).shrunk(2048, 1024),
            make_extent(1024, make_bitmap(3, 4))
        );
        assert_eq!(
            make_extent(1024, ExtentMode::OverwritePartial((0..8).map(|i| i < 4).collect()))
                .shrunk(2048, 1024),
            make_extent(1024, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, make_bitmap(0, 8)).shrunk(2048, 0),
            make_extent(1024, ExtentMode::OverwritePartial(Bitmap::default()))
        );

        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).shrunk(2048, 2048),
            make_extent(1024, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).shrunk(2048, 1024),
            make_extent(1024, ExtentMode::Overwrite)
        );
        assert_eq!(
            make_extent(1024, ExtentMode::Overwrite).shrunk(2048, 0),
            make_extent(1024, ExtentMode::Overwrite)
        );
    }

    #[test]
    fn overwrite_partial_constant_serialized_size() {
        for nbits in [0usize, 1, 7, 8, 9, 10, 31, 32, 33, 448] {
            let blank = Bitmap::from_elem(nbits, false);
            let mut high_bits = Bitmap::from_elem(nbits, false);
            for w in 0..(nbits.div_ceil(32)) {
                let last_bit = std::cmp::min((w + 1) * 32, nbits) - 1;
                high_bits.set(last_bit, true);
            }
            let alternating: Bitmap = (0..nbits).map(|i| i % 2 == 1).collect();

            let mut expected_len = None;
            for bitmap in [blank, high_bits, alternating] {
                let value = ObjectValue::Extent(ExtentValue::new(
                    0x1_0000_0000,
                    ExtentMode::OverwritePartial(bitmap),
                    VOLUME_DATA_KEY_ID,
                ));
                let mut buf = Vec::new();
                value.serialize_into(&mut buf).expect("serialize_into failed");
                let actual = buf.len();
                if let Some(len) = expected_len {
                    assert_eq!(
                        actual, len,
                        "serialized size changed for nbits={nbits}: expected {len}, got {actual}"
                    );
                } else {
                    expected_len = Some(actual);
                }
                let decoded = ObjectValue::deserialize_from(&mut &buf[..], LATEST_VERSION)
                    .expect("deserialize_from failed");
                assert_eq!(decoded, value);
            }
        }
    }

    #[test]
    fn extent_value_v38_migration() {
        let mut legacy_bitmap = BitVec::from_elem(448, false);
        for w in 0..14 {
            legacy_bitmap.set(w * 32 + 31, true);
        }
        let legacy = ObjectValueV62::Extent(ExtentValueV38::Some {
            device_offset: 8192,
            mode: ExtentModeV38::OverwritePartial(legacy_bitmap.clone()),
            key_id: 1,
        });
        let mut legacy_buf = Vec::new();
        legacy.serialize_into(&mut legacy_buf).expect("serialize legacy V62 failed");

        let migrated = ObjectValue::deserialize_from_version(
            &mut &legacy_buf[..],
            Version { major: 64, minor: 0 },
        )
        .expect("migrate V64 -> V65 failed");
        let expected = ObjectValue::Extent(ExtentValue::Some {
            device_offset: 8192,
            mode: ExtentMode::OverwritePartial(Bitmap::from(legacy_bitmap)),
            key_id: 1,
        });
        assert_eq!(migrated, expected);

        let mut latest_buf = Vec::new();
        migrated.serialize_into(&mut latest_buf).expect("serialize V65 failed");
        // V38 encodes 14 u32 words with bit 31 set as 1 + 14 * 5 + 3 (nbits=448) = 74 bytes;
        // V65 encodes 1 + 56 raw bytes + 1 (unused_bits) = 58 bytes (16 bytes smaller).
        assert_eq!(legacy_buf.len() - latest_buf.len(), 16);

        // Also exercise cascading V56 -> V65 migration through a top-level JournalRecord with a
        // non-byte-aligned 10-bit OverwritePartial bitmap.
        let mut unaligned_bv = BitVec::from_elem(10, false);
        unaligned_bv.set(0, true);
        unaligned_bv.set(8, true);
        unaligned_bv.set(9, true);
        let key_v54 = ObjectKeyV54 {
            object_id: 42,
            data: ObjectKeyDataV54::Attribute(
                AttributeId::DATA,
                AttributeKey::Extent(Extent(0..40960)),
            ),
        };
        let legacy_record = JournalRecordV56::Mutation {
            object_id: 7,
            mutation: MutationV56::ObjectStore(ObjectStoreMutationV56 {
                item: Item::new(
                    key_v54,
                    ObjectValueV56::Extent(ExtentValueV38::Some {
                        device_offset: 16384,
                        mode: ExtentModeV38::OverwritePartial(unaligned_bv.clone()),
                        key_id: 0,
                    }),
                ),
                op: Operation::Merge,
            }),
        };
        let mut v56_buf = Vec::new();
        legacy_record.serialize_into(&mut v56_buf).expect("serialize legacy V56 journal record");

        let migrated_record =
            JournalRecord::deserialize_from_version(&mut &v56_buf[..], EARLIEST_SUPPORTED_VERSION)
                .expect("migrate V56 -> V65 journal record failed");
        match migrated_record {
            JournalRecord::Mutation { object_id: 7, mutation: Mutation::ObjectStore(m) } => {
                assert_eq!(m.item.key, ObjectKey::extent(42, AttributeId::DATA, 0..40960));
                assert_eq!(
                    m.item.value,
                    ObjectValue::Extent(ExtentValue::Some {
                        device_offset: 16384,
                        mode: ExtentMode::OverwritePartial(Bitmap::from(unaligned_bv)),
                        key_id: 0,
                    })
                );
            }
            other => panic!("unexpected migrated journal record: {other:?}"),
        }
    }
}
