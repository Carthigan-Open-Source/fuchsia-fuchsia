// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::blob_metadata::{BlobMetadata, BlobMetadataV53, BlobMetadataV64, BlobMetadataV66};
use crate::lsm_tree::{
    PersistentLayerHeader, PersistentLayerHeaderV39, PersistentLayerInfo, PersistentLayerInfoV39,
};
use crate::object_store::allocator::{
    AllocatorInfo, AllocatorInfoV32, AllocatorKey, AllocatorKeyV32, AllocatorValue,
    AllocatorValueV32,
};
use crate::object_store::journal::super_block::{
    SuperBlockHeader, SuperBlockHeaderV32, SuperBlockHeaderV61, SuperBlockRecord,
    SuperBlockRecordV56, SuperBlockRecordV59, SuperBlockRecordV62, SuperBlockRecordV63,
    SuperBlockRecordV65, SuperBlockRecordV66, SuperBlockRecordV68, SuperBlockRecordV69,
    SuperBlockRecordV70, SuperBlockRecordV71,
};
use crate::object_store::journal::{
    JournalRecord, JournalRecordV56, JournalRecordV57, JournalRecordV59, JournalRecordV60,
    JournalRecordV61, JournalRecordV62, JournalRecordV63, JournalRecordV65, JournalRecordV66,
    JournalRecordV68, JournalRecordV69, JournalRecordV70, JournalRecordV71,
};
use crate::object_store::object_record::{
    FsverityMetadata, FsverityMetadataV50, ObjectKey, ObjectKeyV54, ObjectKeyV63, ObjectKeyV68,
    ObjectKeyV71, ObjectValue, ObjectValueV56, ObjectValueV59, ObjectValueV62, ObjectValueV65,
    ObjectValueV66, ObjectValueV68, ObjectValueV69, ObjectValueV70,
};
use crate::object_store::transaction::{
    Mutation, MutationV56, MutationV57, MutationV59, MutationV61, MutationV62, MutationV63,
    MutationV65, MutationV66, MutationV68, MutationV69, MutationV70, MutationV71,
};
use crate::object_store::{
    EncryptedMutations, EncryptedMutationsV49, EncryptedTransaction, EncryptedTransactionV57,
    EncryptedTransactionV59, EncryptedTransactionV61, EncryptedTransactionV62,
    EncryptedTransactionV63, EncryptedTransactionV65, EncryptedTransactionV66,
    EncryptedTransactionV68, EncryptedTransactionV69, EncryptedTransactionV70,
    EncryptedTransactionV71, StoreInfo, StoreInfoV52, StoreInfoV69,
};
use crate::serialized_types::{Version, Versioned, VersionedLatest, versioned_type};
use std::collections::BTreeMap;

/// The latest version of on-disk filesystem format.
///
/// If all layer files are compacted the the journal flushed, and super-block
/// both rewritten, all versions should match this value.
///
/// If making a breaking change, please see EARLIEST_SUPPORTED_VERSION (below).
///
/// IMPORTANT: When changing this (major or minor), update the list of possible versions at
/// https://cs.opensource.google/fuchsia/fuchsia/+/main:third_party/cobalt_config/fuchsia/local_storage/versions.txt.
pub const LATEST_VERSION: Version = Version { major: 71, minor: 0 };

/// The last version of the filesystem where keys in layer files used the old serialization format
/// (prior to SerializeKey and delta encoding).
pub const OLD_KEY_SERIALIZATION_VERSION: Version = Version { major: 57, minor: 0 };

/// The earliest supported version of the on-disk filesystem format.
///
/// When a breaking change is made:
/// 1) LATEST_VERSION should have it's major component increased (see above).
/// 2) EARLIEST_SUPPORTED_VERSION should be set to the new LATEST_VERSION.
/// 3) The SuperBlockHeader version (below) should also be set to the new LATEST_VERSION.
///
/// Also check the constant version numbers above and below for any code cleanup that can happen.
pub const EARLIEST_SUPPORTED_VERSION: Version = Version { major: 56, minor: 0 };

// From this version forward, the journal encryption uses AES-256-XTS instead of Chacha20, as well
// as chunking the mutations together for a transaction.
pub const AES_JOURNAL_ENCRYPTION_VERSION: Version = Version { major: 57, minor: 0 };

/// From this version forward, `allocated_size` is stored on `ObjectKeyData::AllocatedSize` and
/// pending graveyard trim state is stored on `ObjectKeyData::GraveyardTrimEntry`.
///
/// Once `EARLIEST_SUPPORTED_VERSION >= ALLOCATED_SIZE_SPLIT_VERSION`:
/// - `SplitLegacyAllocatedSizeIter` (`src/object_store/flush.rs`) and all `legacy_allocated_size`
///   fallback paths (`get_allocated_size`, `txn_get_allocated_size`, fsck fallback, etc.) can be
///   removed.
///
/// Once `EARLIEST_SUPPORTED_VERSION > ALLOCATED_SIZE_SPLIT_VERSION` (after a follow-up format bump
/// that drops/migrates `ObjectValue::Trim`, since `major_iter` does not rewrite pre-V68
/// `GraveyardEntry -> ObjectValue::Trim` records to `GraveyardTrimEntry`):
/// - Legacy `GraveyardEntry` + `ObjectValue::Trim` read/reap/remove compatibility paths can be
///   removed (including the `graveyard_entry().is_none()` check in `trim_before_grow` and
///   `Graveyard::trim`).
///
/// Note: `legacy_allocated_size` and `ObjectValue::Trim` cannot be deleted in-place from
/// `ObjectValueV68` while V68 images remain supported (removing `ObjectValue::Trim` shifts the
/// serialized enum discriminants of subsequent variants). Dropping them from the serialized format
/// requires a follow-up `ObjectValue` version bump whose migration strips both, followed by bumping
/// `EARLIEST_SUPPORTED_VERSION` past V68.
pub const ALLOCATED_SIZE_SPLIT_VERSION: Version = Version { major: 68, minor: 0 };

// From this version forward, Fxfs uses two independent 256-bit keys (derived by the Crypt service)
// for AES-256-XTS encryption across files, layers, and journal mutations.
pub const TWO_KEY_XTS_VERSION: Version = Version { major: 69, minor: 0 };

/// This trait prevents types from showing up in `versioned_types` multiple times. `versioned_types`
/// implements this trait for every type passed to it. If a type is listed multiple times then this
/// trait will be implemented for the type multiple times which will fail to compile.
#[allow(dead_code)]
trait UniqueVersionForType {}

trait HasVersion {
    const VERSION: u32;
}

macro_rules! versioned_types {
    ( $( $name:ident { $latest:literal.. => $latest_type:ty $(, $major:literal.. => $type:ty )* $(,)? } )+ ) => {
        $(
            static_assertions::assert_type_eq_all!($name, $latest_type);

            versioned_type! {
                $latest.. => $latest_type,
                $( $major.. => $type ),*
            }

            impl UniqueVersionForType for $latest_type {}
            $( impl UniqueVersionForType for $type {} )*

            impl HasVersion for $latest_type {
                const VERSION: u32 = $latest;
            }

        )+

        pub fn get_type_fingerprints(version: Version) -> BTreeMap<String, String> {
            let mut map = BTreeMap::new();
            $(
                let fingerprint = {
                    let mut fp = None;
                    const FINGERPRINTS: &[(u32, fn() -> String)] = &[
                        ($latest, <$latest_type as fprint::TypeFingerprint>::fingerprint),
                        $( ($major, <$type as fprint::TypeFingerprint>::fingerprint) ),*
                    ];
                    for (major, type_fp) in FINGERPRINTS {
                        if version.major >= *major {
                            fp = Some(type_fp());
                            break;
                        }
                    }
                    fp
                };
                if let Some(fp) = fingerprint {
                    map.insert(stringify!($name).to_string(), fp.to_string());
                }
            )+
            map
        }
    };
}

versioned_types! {
    AllocatorInfo {
        32.. => AllocatorInfoV32,
    }
    AllocatorKey {
        32.. => AllocatorKeyV32,
    }
    AllocatorValue {
        32.. => AllocatorValueV32,
    }
    EncryptedMutations {
        49.. => EncryptedMutationsV49,
    }
    EncryptedTransaction {
        71.. => EncryptedTransactionV71,
        70.. => EncryptedTransactionV70,
        69.. => EncryptedTransactionV69,
        68.. => EncryptedTransactionV68,
        66.. => EncryptedTransactionV66,
        65.. => EncryptedTransactionV65,
        63.. => EncryptedTransactionV63,
        62.. => EncryptedTransactionV62,
        61.. => EncryptedTransactionV61,
        59.. => EncryptedTransactionV59,
        57.. => EncryptedTransactionV57,
    }
    FsverityMetadata {
        50.. => FsverityMetadataV50,
    }
    JournalRecord {
        71.. => JournalRecordV71,
        70.. => JournalRecordV70,
        69.. => JournalRecordV69,
        68.. => JournalRecordV68,
        66.. => JournalRecordV66,
        65.. => JournalRecordV65,
        63.. => JournalRecordV63,
        62.. => JournalRecordV62,
        61.. => JournalRecordV61,
        60.. => JournalRecordV60,
        59.. => JournalRecordV59,
        57.. => JournalRecordV57,
        56.. => JournalRecordV56,
    }
    Mutation {
        71.. => MutationV71,
        70.. => MutationV70,
        69.. => MutationV69,
        68.. => MutationV68,
        66.. => MutationV66,
        65.. => MutationV65,
        63.. => MutationV63,
        62.. => MutationV62,
        61.. => MutationV61,
        59.. => MutationV59,
        57.. => MutationV57,
        56.. => MutationV56,
    }
    ObjectKey {
        71.. => ObjectKeyV71,
        68.. => ObjectKeyV68,
        63.. => ObjectKeyV63,
        54.. => ObjectKeyV54,
    }
    ObjectValue {
        70.. => ObjectValueV70,
        69.. => ObjectValueV69,
        68.. => ObjectValueV68,
        66.. => ObjectValueV66,
        65.. => ObjectValueV65,
        62.. => ObjectValueV62,
        59.. => ObjectValueV59,
        56.. => ObjectValueV56,
    }
    PersistentLayerHeader {
        39.. => PersistentLayerHeaderV39,
    }
    PersistentLayerInfo {
        39.. => PersistentLayerInfoV39,
    }
    StoreInfo {
        69.. => StoreInfoV69,
        52.. => StoreInfoV52,
    }
    SuperBlockHeader {
        61.. => SuperBlockHeaderV61,
        32.. => SuperBlockHeaderV32,
    }
    SuperBlockRecord {
        71.. => SuperBlockRecordV71,
        70.. => SuperBlockRecordV70,
        69.. => SuperBlockRecordV69,
        68.. => SuperBlockRecordV68,
        66.. => SuperBlockRecordV66,
        65.. => SuperBlockRecordV65,
        63.. => SuperBlockRecordV63,
        62.. => SuperBlockRecordV62,
        59.. => SuperBlockRecordV59,
        56.. => SuperBlockRecordV56,
    }
    // Blobs are immutable and their metadata attribute is never rewritten during compaction, so
    // older BlobMetadata versions must not be removed when EARLIEST_SUPPORTED_VERSION is bumped.
    BlobMetadata {
        66.. => BlobMetadataV66,
        64.. => BlobMetadataV64,
        53.. => BlobMetadataV53,
    }
}

// EncryptedTransaction is actually inside the Mutation type, but obscured by a layer of
// encryption. This ensures that when the EncryptedTransaction type is incremented, so is the
// Mutation and thus any types above that.
static_assertions::const_assert!(
    <EncryptedTransaction as HasVersion>::VERSION <= <Mutation as HasVersion>::VERSION
);

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_get_type_fingerprints() {
        let latest = get_type_fingerprints(LATEST_VERSION);
        assert!(!latest.is_empty());
        assert!(latest.contains_key("JournalRecord"));
        assert!(latest.contains_key("Mutation"));
        assert!(latest.contains_key("ObjectKey"));

        let earliest = get_type_fingerprints(EARLIEST_SUPPORTED_VERSION);
        assert!(!earliest.is_empty());
        assert!(earliest.contains_key("JournalRecord"));
        assert!(!earliest.contains_key("EncryptedTransaction"));

        let too_old = get_type_fingerprints(Version { major: 1, minor: 0 });
        assert!(too_old.is_empty());
    }
}
