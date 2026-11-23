// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Zero-copy parsing and serialization for the A/B slot metadata stored in Iris's `devinfo`
//! partition.
//!
//! Layout matches the Iris bootloader's `devinfo` A/B metadata definition.

use fidl_next_fuchsia_paver as fpaver;
use std::mem::offset_of;
use zerocopy::little_endian::U32;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// Name of the physical partition storing Iris A/B slot metadata.
pub const DEVINFO_PARTITION_NAME: &str = "devinfo";

/// Little-endian magic header (`"DEVI"`) at offset 0 of the `devinfo` partition.
pub const IRIS_DEVINFO_MAGIC: u32 = 0x4956_4544;

/// Byte offset of [`IrisAbData`] within the `devinfo` partition.
pub const IRIS_ABR_METADATA_OFFSET: usize = 48;

/// Byte size of [`IrisAbData`] (`2 * 4` bytes).
pub const IRIS_ABR_METADATA_SIZE: usize = 8;

/// Minimum prefix of the `devinfo` partition required to validate magic and parse [`IrisAbData`].
pub const IRIS_DEVINFO_HEADER_SIZE: usize = IRIS_ABR_METADATA_OFFSET + IRIS_ABR_METADATA_SIZE;

/// Maximum boot retry count assigned to a newly activated or pending slot on Iris.
pub const IRIS_MAX_RETRY_COUNT: u8 = 3;

const SLOT_FLAG_UNBOOTABLE: u8 = 1 << 0;
const SLOT_FLAG_SUCCESSFUL: u8 = 1 << 1;
const SLOT_FLAG_ACTIVE: u8 = 1 << 2;

/// Iris A/B slot index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SlotIndex {
    A = 0,
    B = 1,
}

impl TryFrom<fpaver::Configuration> for SlotIndex {
    type Error = zx::Status;

    /// Converts a `fuchsia.paver.Configuration` into an Iris A/B [`SlotIndex`], rejecting
    /// `Configuration::Recovery` with `zx::Status::INVALID_ARGS`.
    fn try_from(config: fpaver::Configuration) -> Result<Self, Self::Error> {
        match config {
            fpaver::Configuration::A => Ok(Self::A),
            fpaver::Configuration::B => Ok(Self::B),
            fpaver::Configuration::Recovery => Err(zx::Status::INVALID_ARGS),
        }
    }
}

impl From<SlotIndex> for fpaver::Configuration {
    /// Converts this slot index to the corresponding `fuchsia.paver.Configuration`.
    fn from(slot: SlotIndex) -> Self {
        match slot {
            SlotIndex::A => Self::A,
            SlotIndex::B => Self::B,
        }
    }
}

impl SlotIndex {
    /// Returns the opposite A/B slot.
    pub fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

/// Per-slot Iris `devinfo` A/B metadata (4 bytes).
///
/// Preserves `fastboot_ok` (bit 3), `bl1_bootable` (bit 4), reserved upper flag bits, and
/// `unused` bytes when reading and writing back to `devinfo`.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
#[repr(C)]
pub struct IrisSlotData {
    retry_count: u8,
    flags: u8,
    unused: [u8; 2],
}

impl IrisSlotData {
    /// Returns the remaining boot retry count for this slot.
    pub fn retry_count(&self) -> u8 {
        self.retry_count
    }

    /// Updates the remaining boot retry count for this slot, clamping to
    /// [`IRIS_MAX_RETRY_COUNT`].
    pub fn set_retry_count(&mut self, retry_count: u8) {
        self.retry_count = retry_count.min(IRIS_MAX_RETRY_COUNT);
    }

    /// Returns `true` if the `unbootable` flag (bit 0) is set.
    pub fn unbootable(&self) -> bool {
        (self.flags & SLOT_FLAG_UNBOOTABLE) != 0
    }

    /// Sets or clears the `unbootable` flag (bit 0).
    pub fn set_unbootable(&mut self, unbootable: bool) {
        if unbootable {
            self.flags |= SLOT_FLAG_UNBOOTABLE;
        } else {
            self.flags &= !SLOT_FLAG_UNBOOTABLE;
        }
    }

    /// Returns `true` if the `successful` flag (bit 1) is set.
    pub fn successful(&self) -> bool {
        (self.flags & SLOT_FLAG_SUCCESSFUL) != 0
    }

    /// Sets or clears the `successful` flag (bit 1).
    pub fn set_successful(&mut self, successful: bool) {
        if successful {
            self.flags |= SLOT_FLAG_SUCCESSFUL;
        } else {
            self.flags &= !SLOT_FLAG_SUCCESSFUL;
        }
    }

    /// Returns `true` if the `active` flag (bit 2) is set.
    pub fn active(&self) -> bool {
        (self.flags & SLOT_FLAG_ACTIVE) != 0
    }

    /// Sets or clears the `active` flag (bit 2).
    pub fn set_active(&mut self, active: bool) {
        if active {
            self.flags |= SLOT_FLAG_ACTIVE;
        } else {
            self.flags &= !SLOT_FLAG_ACTIVE;
        }
    }

    /// Returns `true` if this slot can be booted (not marked `unbootable`, and either marked
    /// `successful` or has at least one retry remaining).
    pub fn is_bootable(&self) -> bool {
        !self.unbootable() && (self.successful() || self.retry_count > 0)
    }
}

/// Iris `devinfo` A/B slot metadata pair (8 bytes at offset 48 in `devinfo`).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    FromBytes,
    IntoBytes,
    Immutable,
    KnownLayout,
    Unaligned,
)]
#[repr(C)]
pub struct IrisAbData {
    slots: [IrisSlotData; 2],
}

/// Prefix of the `devinfo` partition covering the magic word and [`IrisAbData`] at offset 48.
#[derive(FromBytes, Immutable, KnownLayout, Unaligned)]
#[repr(C)]
struct IrisDevinfoHeader {
    magic: U32,
    _reserved: [u8; IRIS_ABR_METADATA_OFFSET - size_of::<U32>()],
    ab_data: IrisAbData,
}

const _: () = {
    assert!(size_of::<IrisSlotData>() == 4);
    assert!(size_of::<IrisAbData>() == IRIS_ABR_METADATA_SIZE);
    assert!(size_of::<IrisDevinfoHeader>() == IRIS_DEVINFO_HEADER_SIZE);
    assert!(offset_of!(IrisDevinfoHeader, ab_data) == IRIS_ABR_METADATA_OFFSET);
};

impl IrisAbData {
    /// Validates the `devinfo` magic header at offset 0 and parses [`IrisAbData`] at
    /// [`IRIS_ABR_METADATA_OFFSET`].
    ///
    /// Returns:
    /// - `Err(zx::Status::BUFFER_TOO_SMALL)` if `header_bytes` is shorter than
    ///   [`IRIS_DEVINFO_HEADER_SIZE`].
    /// - `Err(zx::Status::BAD_STATE)` if the magic header does not match [`IRIS_DEVINFO_MAGIC`].
    pub fn parse_header(header_bytes: &[u8]) -> Result<Self, zx::Status> {
        let Ok((header, _)) = IrisDevinfoHeader::ref_from_prefix(header_bytes) else {
            return Err(zx::Status::BUFFER_TOO_SMALL);
        };
        // TODO(https://fxbug.dev/512994030): Remove this check once we have a way to initialize
        // the devinfo partition.
        if header.magic.get() != IRIS_DEVINFO_MAGIC {
            return Err(zx::Status::BAD_STATE);
        }
        Ok(header.ab_data)
    }

    /// Returns a shared reference to the slot metadata for `slot_index`.
    pub fn slot(&self, slot_index: SlotIndex) -> &IrisSlotData {
        &self.slots[slot_index as usize]
    }

    /// Returns a mutable reference to the slot metadata for `slot_index`.
    pub fn slot_mut(&mut self, slot_index: SlotIndex) -> &mut IrisSlotData {
        &mut self.slots[slot_index as usize]
    }

    /// Returns the slot indicated by the raw on-disk `active` flag, defaulting to `SlotIndex::A`
    /// unless only slot B has `active` set.
    ///
    /// Intentionally inspects the raw `active` bit regardless of whether the slot is bootable,
    /// matching `fuchsia.paver.BootManager.QueryConfigurationLastSetActive` semantics.
    pub fn last_set_active_slot(&self) -> SlotIndex {
        if self.slot(SlotIndex::B).active() && !self.slot(SlotIndex::A).active() {
            SlotIndex::B
        } else {
            SlotIndex::A
        }
    }

    /// Returns the active bootable slot (`A` or `B`), or `None` if both slots are unbootable.
    pub fn active_bootable_slot(&self) -> Option<SlotIndex> {
        match (self.slot(SlotIndex::A).is_bootable(), self.slot(SlotIndex::B).is_bootable()) {
            (true, true) => Some(self.last_set_active_slot()),
            (true, false) => Some(SlotIndex::A),
            (false, true) => Some(SlotIndex::B),
            (false, false) => None,
        }
    }

    /// Ensures the `active` bit in `devinfo` matches the active bootable slot (defaulting to
    /// [`SlotIndex::A`] if neither slot is bootable) and returns that slot index for UFS
    /// `bBootLunEn`.
    pub fn sync_active_slot(&mut self) -> SlotIndex {
        let active_slot = self.active_bootable_slot().unwrap_or(SlotIndex::A);
        self.slot_mut(active_slot).set_active(true);
        self.slot_mut(active_slot.other()).set_active(false);
        active_slot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SLOT_FLAG_FASTBOOT_OK: u8 = 1 << 3;
    const SLOT_FLAG_BL1_BOOTABLE: u8 = 1 << 4;
    const SLOT_FLAG_RESERVED_UPPER: u8 = 0b1110_0000;

    fn make_slot(
        retry_count: u8,
        unbootable: bool,
        successful: bool,
        active: bool,
    ) -> IrisSlotData {
        let mut slot = IrisSlotData::default();
        slot.set_retry_count(retry_count);
        slot.set_unbootable(unbootable);
        slot.set_successful(successful);
        slot.set_active(active);
        slot
    }

    #[fuchsia::test]
    fn test_slot_index_conversions() {
        assert_eq!(SlotIndex::try_from(fpaver::Configuration::A), Ok(SlotIndex::A));
        assert_eq!(SlotIndex::try_from(fpaver::Configuration::B), Ok(SlotIndex::B));
        assert_eq!(
            SlotIndex::try_from(fpaver::Configuration::Recovery),
            Err(zx::Status::INVALID_ARGS)
        );
        assert_eq!(fpaver::Configuration::from(SlotIndex::A), fpaver::Configuration::A);
        assert_eq!(fpaver::Configuration::from(SlotIndex::B), fpaver::Configuration::B);
        assert_eq!(SlotIndex::A.other(), SlotIndex::B);
        assert_eq!(SlotIndex::B.other(), SlotIndex::A);
    }

    #[fuchsia::test]
    fn test_slot_data_roundtrip_preserves_unknown_bits_and_unused_bytes() {
        let preserved_flags =
            SLOT_FLAG_FASTBOOT_OK | SLOT_FLAG_BL1_BOOTABLE | SLOT_FLAG_RESERVED_UPPER;
        let raw = [2, preserved_flags | SLOT_FLAG_ACTIVE, 0x5a, 0xa5];
        let mut slot = IrisSlotData::read_from_bytes(&raw).expect("4-byte slot");

        assert_eq!(slot.retry_count(), 2);
        assert!(!slot.unbootable());
        assert!(!slot.successful());
        assert!(slot.active());

        // Toggle every known field and verify preserved bits and unused bytes are untouched, and
        // verify out-of-range retry counts clamp to IRIS_MAX_RETRY_COUNT.
        slot.set_retry_count(IRIS_MAX_RETRY_COUNT + 5);
        assert_eq!(slot.retry_count(), IRIS_MAX_RETRY_COUNT);
        slot.set_active(false);
        slot.set_successful(true);
        slot.set_unbootable(true);
        assert_eq!(
            slot.as_bytes(),
            &[
                IRIS_MAX_RETRY_COUNT,
                preserved_flags | SLOT_FLAG_SUCCESSFUL | SLOT_FLAG_UNBOOTABLE,
                0x5a,
                0xa5,
            ]
        );

        slot.set_unbootable(false);
        slot.set_successful(false);
        slot.set_active(true);
        assert_eq!(
            slot.as_bytes(),
            &[IRIS_MAX_RETRY_COUNT, preserved_flags | SLOT_FLAG_ACTIVE, 0x5a, 0xa5]
        );
    }

    #[fuchsia::test]
    fn test_slot_data_is_bootable() {
        // Unbootable flag always overrides successful and retry_count.
        assert!(!make_slot(3, true, true, true).is_bootable());
        assert!(!make_slot(3, true, false, true).is_bootable());
        assert!(!make_slot(0, true, true, false).is_bootable());

        // Not unbootable: bootable iff successful or retry_count > 0.
        assert!(make_slot(0, false, true, false).is_bootable());
        assert!(make_slot(1, false, false, false).is_bootable());
        assert!(make_slot(3, false, true, true).is_bootable());
        assert!(!make_slot(0, false, false, true).is_bootable());
    }

    #[fuchsia::test]
    fn test_ab_data_parse_header_magic_validation() {
        // Buffers shorter than IRIS_DEVINFO_HEADER_SIZE are rejected.
        assert_eq!(
            IrisAbData::parse_header(&[0u8; IRIS_DEVINFO_HEADER_SIZE - 1]),
            Err(zx::Status::BUFFER_TOO_SMALL)
        );

        let mut header_bytes = [0u8; IRIS_DEVINFO_HEADER_SIZE];
        let raw_ab = [
            3,
            SLOT_FLAG_ACTIVE | SLOT_FLAG_FASTBOOT_OK,
            0x11,
            0x22,
            0,
            SLOT_FLAG_SUCCESSFUL,
            0x33,
            0x44,
        ];
        header_bytes[IRIS_ABR_METADATA_OFFSET..].copy_from_slice(&raw_ab);

        // Zeroed magic is rejected.
        assert_eq!(IrisAbData::parse_header(&header_bytes), Err(zx::Status::BAD_STATE));

        // Non-matching magic is rejected.
        header_bytes[..4].copy_from_slice(b"BAD!");
        assert_eq!(IrisAbData::parse_header(&header_bytes), Err(zx::Status::BAD_STATE));

        // Valid "DEVI" magic parses offset 48..56 accurately and round-trips identically (including
        // when given a larger buffer than IRIS_DEVINFO_HEADER_SIZE).
        header_bytes[..4].copy_from_slice(b"DEVI");
        let parsed = IrisAbData::parse_header(&header_bytes).expect("valid devinfo header");
        assert_eq!(parsed.as_bytes(), &raw_ab);
        assert_eq!(parsed.slot(SlotIndex::A).retry_count(), 3);
        assert!(parsed.slot(SlotIndex::A).active());
        assert!(parsed.slot(SlotIndex::B).successful());

        let mut oversized = [0u8; IRIS_DEVINFO_HEADER_SIZE + 16];
        oversized[..IRIS_DEVINFO_HEADER_SIZE].copy_from_slice(&header_bytes);
        assert_eq!(IrisAbData::parse_header(&oversized), Ok(parsed));
    }

    #[fuchsia::test]
    fn test_ab_data_active_bootable_slot_and_sync() {
        // Both bootable, B exclusively active -> B.
        let mut ab = IrisAbData {
            slots: [make_slot(0, false, true, false), make_slot(3, false, false, true)],
        };
        assert_eq!(ab.active_bootable_slot(), Some(SlotIndex::B));
        assert_eq!(ab.last_set_active_slot(), SlotIndex::B);
        assert_eq!(ab.sync_active_slot(), SlotIndex::B);
        assert!(!ab.slot(SlotIndex::A).active());
        assert!(ab.slot(SlotIndex::B).active());

        // Both bootable, both marked active (malformed) -> defaults to A and clears B's active bit.
        let mut both_active = IrisAbData {
            slots: [make_slot(0, false, true, true), make_slot(0, false, true, true)],
        };
        assert_eq!(both_active.active_bootable_slot(), Some(SlotIndex::A));
        assert_eq!(both_active.last_set_active_slot(), SlotIndex::A);
        assert_eq!(both_active.sync_active_slot(), SlotIndex::A);
        assert!(both_active.slot(SlotIndex::A).active());
        assert!(!both_active.slot(SlotIndex::B).active());

        // Both bootable, neither active -> defaults to A and sets A active.
        let mut neither_active = IrisAbData {
            slots: [make_slot(1, false, false, false), make_slot(1, false, false, false)],
        };
        assert_eq!(neither_active.active_bootable_slot(), Some(SlotIndex::A));
        assert_eq!(neither_active.sync_active_slot(), SlotIndex::A);
        assert!(neither_active.slot(SlotIndex::A).active());
        assert!(!neither_active.slot(SlotIndex::B).active());

        // Only B bootable while A still holds the active bit -> falls back to B and moves active.
        let mut only_b = IrisAbData {
            slots: [make_slot(0, true, false, true), make_slot(0, false, true, false)],
        };
        assert_eq!(only_b.active_bootable_slot(), Some(SlotIndex::B));
        assert_eq!(only_b.sync_active_slot(), SlotIndex::B);
        assert!(!only_b.slot(SlotIndex::A).active());
        assert!(only_b.slot(SlotIndex::B).active());

        // Only A bootable while B still holds the active bit -> falls back to A and moves active.
        let mut only_a = IrisAbData {
            slots: [make_slot(0, false, true, false), make_slot(0, true, false, true)],
        };
        assert_eq!(only_a.active_bootable_slot(), Some(SlotIndex::A));
        assert_eq!(only_a.sync_active_slot(), SlotIndex::A);
        assert!(only_a.slot(SlotIndex::A).active());
        assert!(!only_a.slot(SlotIndex::B).active());

        // Neither bootable while B still holds active -> active_bootable_slot is None,
        // last_set_active_slot still reports B, and sync_active_slot defaults to A.
        let mut none_bootable = IrisAbData {
            slots: [make_slot(0, true, false, false), make_slot(0, false, false, true)],
        };
        assert_eq!(none_bootable.active_bootable_slot(), None);
        assert_eq!(none_bootable.last_set_active_slot(), SlotIndex::B);
        assert_eq!(none_bootable.sync_active_slot(), SlotIndex::A);
        assert!(none_bootable.slot(SlotIndex::A).active());
        assert!(!none_bootable.slot(SlotIndex::B).active());
    }
}
