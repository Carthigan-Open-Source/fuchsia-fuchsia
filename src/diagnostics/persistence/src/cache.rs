// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Files kept in the cache directory, and their rotation at startup.

use anyhow::Error;
use log::info;
use serde::{Deserialize, Serialize};
use std::path::Path;

/// The Inspect snapshot: JSON (`InspectFormat::Json`) compressed as a single RFC 1950 zlib
/// stream (`Compression::ZlibRfc1950`).
pub(crate) const ACTIVE_FILE_NAME: &str = "active.json.zlib";
pub(crate) const ACTIVE_TMP_FILE_NAME: &str = "active.json.zlib.tmp";
pub(crate) const METADATA_FILE_NAME: &str = "metadata.json";
pub(crate) const METADATA_TMP_FILE_NAME: &str = "metadata.json.tmp";

/// When a snapshot was taken. Stored next to the snapshot as JSON.
#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub(crate) struct Metadata {
    pub monotonic_timestamp: i64,
    pub boot_timestamp: i64,
    pub utc_timestamp_ns: Option<i64>,
}

/// Moves the snapshot in `<cache_dir>/active` to `<cache_dir>/previous_boot`, replacing what was
/// stored there. The snapshot is moved only if both its data and its metadata file exist; any
/// other file left in `active` is removed.
pub(crate) fn rotate_active_to_previous_boot(cache_dir: &Path) -> Result<(), Error> {
    let active_dir = cache_dir.join("active");
    let previous_boot_dir = cache_dir.join("previous_boot");

    std::fs::create_dir_all(&active_dir)?;
    std::fs::create_dir_all(&previous_boot_dir)?;

    let active_file = active_dir.join(ACTIVE_FILE_NAME);
    let active_meta = active_dir.join(METADATA_FILE_NAME);
    let active_exists = active_file.exists();
    let meta_exists = active_meta.exists();

    info!(active_exists, meta_exists; "Rotating active data to previous boot");

    // Clean previous_boot directory first
    for entry in std::fs::read_dir(&previous_boot_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }

    // Only rotate a complete snapshot. Anything else left in the active directory, such as an
    // uncompressed `active.json` written by an older version, is removed below.
    if active_exists && meta_exists {
        std::fs::rename(&active_file, previous_boot_dir.join(ACTIVE_FILE_NAME))?;
        std::fs::rename(&active_meta, previous_boot_dir.join(METADATA_FILE_NAME))?;
    }

    // Ensure active directory is clean
    for entry in std::fs::read_dir(&active_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.is_file() {
            let _ = std::fs::remove_file(path);
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn test_metadata_serde() {
        let meta = Metadata {
            monotonic_timestamp: 1000,
            boot_timestamp: 2000,
            utc_timestamp_ns: Some(3000),
        };

        let serialized = serde_json::to_vec(&meta).unwrap();
        let deserialized: Metadata = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(meta, deserialized);
    }

    #[test]
    fn test_metadata_serde_without_utc() {
        let meta =
            Metadata { monotonic_timestamp: 1000, boot_timestamp: 2000, utc_timestamp_ns: None };

        let serialized = serde_json::to_vec(&meta).unwrap();
        let deserialized: Metadata = serde_json::from_slice(&serialized).unwrap();
        assert_eq!(meta, deserialized);
    }

    #[test]
    fn test_rotation() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        let previous_boot_dir = cache_dir.join("previous_boot");

        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::write(active_dir.join(ACTIVE_FILE_NAME), b"active_data").unwrap();
        std::fs::write(active_dir.join(METADATA_FILE_NAME), b"meta_data").unwrap();

        rotate_active_to_previous_boot(cache_dir).unwrap();

        assert!(!active_dir.join(ACTIVE_FILE_NAME).exists());
        assert!(!active_dir.join(METADATA_FILE_NAME).exists());
        assert_eq!(
            std::fs::read(previous_boot_dir.join(ACTIVE_FILE_NAME)).unwrap(),
            b"active_data"
        );
        assert_eq!(
            std::fs::read(previous_boot_dir.join(METADATA_FILE_NAME)).unwrap(),
            b"meta_data"
        );
    }

    #[test]
    fn test_rotation_cleans_non_clean_active_dir() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        let previous_boot_dir = cache_dir.join("previous_boot");

        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::write(active_dir.join(ACTIVE_FILE_NAME), b"active_data").unwrap();
        std::fs::write(active_dir.join(METADATA_FILE_NAME), b"meta_data").unwrap();
        // Add leftover temporary or stray files in active dir
        std::fs::write(active_dir.join(ACTIVE_TMP_FILE_NAME), b"tmp_active_data").unwrap();
        std::fs::write(active_dir.join(METADATA_TMP_FILE_NAME), b"tmp_meta_data").unwrap();
        std::fs::write(active_dir.join("stray.txt"), b"stray_data").unwrap();

        rotate_active_to_previous_boot(cache_dir).unwrap();

        // Active files should be rotated to previous_boot
        assert_eq!(
            std::fs::read(previous_boot_dir.join(ACTIVE_FILE_NAME)).unwrap(),
            b"active_data"
        );
        assert_eq!(
            std::fs::read(previous_boot_dir.join(METADATA_FILE_NAME)).unwrap(),
            b"meta_data"
        );
        // Stray files should not be in previous_boot
        assert!(!previous_boot_dir.join(ACTIVE_TMP_FILE_NAME).exists());
        assert!(!previous_boot_dir.join(METADATA_TMP_FILE_NAME).exists());
        assert!(!previous_boot_dir.join("stray.txt").exists());

        // Ensure active directory was completely cleaned
        assert_eq!(std::fs::read_dir(&active_dir).unwrap().count(), 0);
    }

    #[test]
    fn test_rotation_clears_stale_previous_boot_when_active_empty() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        let previous_boot_dir = cache_dir.join("previous_boot");

        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::create_dir_all(&previous_boot_dir).unwrap();

        // Populate previous_boot with stale data from Boot N-2
        std::fs::write(previous_boot_dir.join(ACTIVE_FILE_NAME), b"stale_active_data").unwrap();
        std::fs::write(previous_boot_dir.join(METADATA_FILE_NAME), b"stale_meta_data").unwrap();

        // Active directory is empty (Boot N-1 captured no data)
        rotate_active_to_previous_boot(cache_dir).unwrap();

        // previous_boot directory MUST be cleared, not retaining stale Boot N-2 data
        assert!(!previous_boot_dir.join(ACTIVE_FILE_NAME).exists());
        assert!(!previous_boot_dir.join(METADATA_FILE_NAME).exists());
    }

    #[test]
    fn test_rotation_discards_legacy_uncompressed_active_json() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        let previous_boot_dir = cache_dir.join("previous_boot");

        // Files left behind by a version that stored uncompressed JSON.
        std::fs::create_dir_all(&active_dir).unwrap();
        std::fs::write(active_dir.join("active.json"), b"[]").unwrap();
        std::fs::write(active_dir.join(METADATA_FILE_NAME), b"meta_data").unwrap();

        rotate_active_to_previous_boot(cache_dir).unwrap();

        assert_eq!(std::fs::read_dir(&active_dir).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&previous_boot_dir).unwrap().count(), 0);
    }

    #[test]
    fn test_rotation_requires_complete_snapshot() {
        let _ = std::fs::create_dir_all("/cache");
        let temp_dir = TempDir::new_in("/cache").unwrap();
        let cache_dir = temp_dir.path();
        let active_dir = cache_dir.join("active");
        let previous_boot_dir = cache_dir.join("previous_boot");
        std::fs::create_dir_all(&active_dir).unwrap();

        std::fs::write(active_dir.join(ACTIVE_FILE_NAME), b"active_data").unwrap();
        rotate_active_to_previous_boot(cache_dir).unwrap();
        assert_eq!(std::fs::read_dir(&active_dir).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&previous_boot_dir).unwrap().count(), 0);

        std::fs::write(active_dir.join(METADATA_FILE_NAME), b"meta_data").unwrap();
        rotate_active_to_previous_boot(cache_dir).unwrap();
        assert_eq!(std::fs::read_dir(&active_dir).unwrap().count(), 0);
        assert_eq!(std::fs::read_dir(&previous_boot_dir).unwrap().count(), 0);
    }
}
