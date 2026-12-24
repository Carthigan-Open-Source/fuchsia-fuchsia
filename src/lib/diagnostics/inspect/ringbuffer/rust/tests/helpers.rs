// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared Inspect and `BlobProperty` reading helpers for ring buffer integration and stress tests.

use fuchsia_inspect::hierarchy::Property;
use fuchsia_inspect::reader::snapshot::Snapshot;
use fuchsia_inspect::{Inspector, reader};

#[cfg(target_os = "fuchsia")]
use fuchsia_inspect::reader::ReaderError;

/// Reads the full Inspect hierarchy from `inspector`, traverses `path` from the root node, and
/// returns the raw byte payload of the `Property::Bytes` named `name`.
///
/// Because [`fuchsia_inspect::reader::read`] strips the 32-byte `"BLOB"` header and any trailing
/// VMO page-alignment padding automatically, the returned bytes start directly at the `"RB01"`
/// header and can be passed straight to [`crate::RingBufferReader::new`].
///
/// Panics if `inspector` cannot be read, any child segment in `path` is missing, or `name` is not
/// a `Property::Bytes`.
pub(crate) async fn read_property_bytes(
    inspector: &Inspector,
    path: &[&str],
    name: &str,
) -> Vec<u8> {
    let hierarchy = reader::read(inspector).await.expect("read inspector hierarchy");
    let node = hierarchy
        .get_child_by_path(path)
        .unwrap_or_else(|| panic!("missing child node at {path:?}"));
    match node.get_property(name) {
        Some(Property::Bytes(_, bytes)) => bytes.clone(),
        other => panic!("expected Bytes property {name:?} at {path:?}, got {other:?}"),
    }
}

/// Takes a deep copy of the blob VMO identified by `link_name` on Fuchsia and extracts its raw
/// `"RB01"` payload (stripping the 32-byte `"BLOB"` header and trailing VMO page padding).
///
/// Propagates [`fuchsia_inspect::Error`] from [`Inspector::copy_blob_vmo`] (for example,
/// `ExpectedLockState(false)` when a writer or another reader currently holds the blob lock), and
/// panics if a successfully copied blob fails `"BLOB"` header parsing.
#[cfg(target_os = "fuchsia")]
pub(crate) fn try_read_copied_payload(
    inspector: &Inspector,
    link_name: &str,
) -> Result<Vec<u8>, fuchsia_inspect::Error> {
    let copied_vmo = inspector.copy_blob_vmo(link_name)?;
    let copied_blob = Snapshot::try_from_blob_vmo(&copied_vmo).expect("valid copied blob VMO");
    Ok(copied_blob.into_blob_payload().expect("valid blob payload"))
}

/// Takes a deep byte copy of the blob identified by `link_name` on host targets and extracts its
/// raw `"RB01"` payload (stripping the 32-byte `"BLOB"` header).
///
/// Propagates [`fuchsia_inspect::Error`] from [`Inspector::copy_blob_vmo_data`] (for example,
/// `ExpectedLockState(false)` when a writer or another reader currently holds the blob lock), and
/// panics if a successfully copied blob fails `"BLOB"` header parsing.
#[cfg(not(target_os = "fuchsia"))]
pub(crate) fn try_read_copied_payload(
    inspector: &Inspector,
    link_name: &str,
) -> Result<Vec<u8>, fuchsia_inspect::Error> {
    let raw_bytes = inspector.copy_blob_vmo_data(link_name)?.into_vec();
    let copied_blob = Snapshot::try_from_blob_vmo(&raw_bytes).expect("valid copied blob bytes");
    Ok(copied_blob.into_blob_payload().expect("valid blob payload"))
}

/// Attempts a deep-copy read of the blob identified by `link_name` via [`try_read_copied_payload`].
///
/// Returns `Some(payload)` on success, returns `None` if the backing blob lock is currently held
/// (`ExpectedLockState(false)`) so stress readers can yield and retry, and panics on any other
/// unexpected Inspect error.
pub(crate) fn read_copied_payload_if_unlocked(
    inspector: &Inspector,
    link_name: &str,
) -> Option<Vec<u8>> {
    match try_read_copied_payload(inspector, link_name) {
        Ok(bytes) => Some(bytes),
        Err(fuchsia_inspect::Error::ExpectedLockState(false)) => None,
        Err(other) => panic!("unexpected copied blob read error: {other:?}"),
    }
}

/// Attempts a frozen Copy-on-Write VMO read of the blob identified by `link_name` via
/// [`Inspector::frozen_blob_vmo_copy`], stripping the 32-byte `"BLOB"` header and page padding.
///
/// Returns `Some(payload)` on success, returns `None` if the backing blob lock is currently held
/// (`ExpectedLockState(false)`) so stress readers can yield and retry, and panics on any other
/// unexpected Inspect error or invalid `"BLOB"` header.
#[cfg(target_os = "fuchsia")]
pub(crate) fn read_frozen_payload_if_unlocked(
    inspector: &Inspector,
    link_name: &str,
) -> Option<Vec<u8>> {
    match inspector.frozen_blob_vmo_copy(link_name) {
        Ok(vmo) => {
            let blob = Snapshot::try_from_blob_vmo(&vmo).expect("frozen CoW blob VMO must parse");
            Some(blob.into_blob_payload().expect("valid frozen blob payload"))
        }
        Err(fuchsia_inspect::Error::ExpectedLockState(false)) => None,
        Err(other) => panic!("unexpected frozen_blob_vmo_copy error: {other:?}"),
    }
}

/// Policy for handling transient `BAD_STATE` errors during live seqlock VMO reads when another
/// thread may concurrently call [`Inspector::frozen_blob_vmo_copy`].
#[cfg(target_os = "fuchsia")]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SeqlockFreezePolicy {
    /// Panic on `ReaderError::Vmo(zx::Status::BAD_STATE)`.
    PanicOnFreeze,
    /// Treat `ReaderError::Vmo(zx::Status::BAD_STATE)` as a retryable transient error (`None`).
    RetryOnFreeze,
}

/// Unwraps the result of a live seqlock read (`Snapshot::try_from_blob_vmo` on a duplicated live
/// blob VMO) into its raw `"RB01"` payload bytes.
///
/// Returns `Some(payload)` when a consistent read succeeds, returns `None` when concurrent writes
/// exhaust seqlock retries (`ReaderError::InconsistentSnapshot`) or (under
/// [`SeqlockFreezePolicy::RetryOnFreeze`]) when a concurrent [`Inspector::frozen_blob_vmo_copy`]
/// transiently marks the live parent VMO frozen (`ReaderError::Vmo(zx::Status::BAD_STATE)`), and
/// panics on any other error.
#[cfg(target_os = "fuchsia")]
pub(crate) fn extract_seqlock_payload(
    result: Result<Snapshot, ReaderError>,
    freeze_policy: SeqlockFreezePolicy,
) -> Option<Vec<u8>> {
    match result {
        Ok(blob) => Some(blob.into_blob_payload().expect("valid live blob payload")),
        Err(ReaderError::InconsistentSnapshot) => None,
        // `frozen_blob_vmo_copy` briefly marks the live parent VMO frozen while creating a CoW
        // child; a concurrent live seqlock reader observing that window gets `BAD_STATE`.
        Err(ReaderError::Vmo(zx::Status::BAD_STATE))
            if freeze_policy == SeqlockFreezePolicy::RetryOnFreeze =>
        {
            None
        }
        Err(other) => panic!("unexpected live seqlock read error: {other:?}"),
    }
}
