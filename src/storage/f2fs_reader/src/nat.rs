// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::superblock::{BLOCK_SIZE, BLOCKS_PER_SEGMENT};
use anyhow::{Error, anyhow, ensure};
use std::collections::HashMap;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout, Unaligned};

/// A mapping from logical node ID to block address.
#[repr(C, packed)]
#[derive(
    Copy,
    Clone,
    Default,
    Debug,
    Eq,
    PartialEq,
    Immutable,
    Unaligned,
    KnownLayout,
    FromBytes,
    IntoBytes,
)]
pub struct RawNatEntry {
    pub version: u8,
    pub ino: u32,
    pub block_addr: u32,
}

/// The number of NAT entries that fit in a single (4kb) block.
pub const NAT_ENTRY_PER_BLOCK: usize = BLOCK_SIZE / std::mem::size_of::<RawNatEntry>(); // 455

/// The "Node Address Table" provides a mapping from logical node ID to physical block address.
/// It boils down to an A/B segment and a bitmap (from the checkpoint) to select which to use.
/// The `nat_journal` is an additional small mapping of NAT updates that haven't yet been flushed.
pub struct Nat {
    /// Start block address of NAT on the device.
    nat_blkaddr: u32,
    /// Total number of blocks in the NAT region (`segment_count_nat * BLOCKS_PER_SEGMENT`).
    nat_block_count: u32,
    /// There are two possible NAT locations for a given entry.
    /// These are in segment 2*n and 2*n+1.
    /// The bitmap tells us which one is valid.
    nat_bitmap: Vec<u8>,
    /// Copied from the summary block of the 'HotData' segment.
    /// This contains recent changes that trump what is on disk.
    pub nat_journal: HashMap<u32, RawNatEntry>,
}

impl Nat {
    pub fn new(
        nat_blkaddr: u32,
        segment_count_nat: u32,
        nat_bitmap: Vec<u8>,
        nat_journal: HashMap<u32, RawNatEntry>,
    ) -> Self {
        let nat_block_count = segment_count_nat.saturating_mul(BLOCKS_PER_SEGMENT as u32);
        Self { nat_blkaddr, nat_block_count, nat_bitmap, nat_journal }
    }

    /// Returns the block address containing `nid`.
    pub fn get_nat_block_for_entry(&self, nid: u32) -> Result<u32, Error> {
        // 9 bytes per entry so 455 entries per 4kB block.
        let nat_block_ix = nid as usize / NAT_ENTRY_PER_BLOCK;
        // If bitmap bit is true, we read from odd segment, otherwise even.
        ensure!(
            nat_block_ix / 8 < self.nat_bitmap.len(),
            "Got request for nid {nid} which is beyond the bitmap size of {}",
            self.nat_bitmap.len()
        );
        let pair_index = nat_block_ix / BLOCKS_PER_SEGMENT;
        let block_in_seg = nat_block_ix % BLOCKS_PER_SEGMENT;
        let use_odd_segment =
            (self.nat_bitmap[nat_block_ix / 8] << (nat_block_ix % 8)) & 0x80 == 0x80;
        let seg_offset = pair_index
            .checked_mul(2)
            .and_then(|s| s.checked_add(usize::from(use_odd_segment)))
            .ok_or_else(|| anyhow!("NAT segment offset overflow for nid {nid}"))?;
        let rel_block: u32 = seg_offset
            .checked_mul(BLOCKS_PER_SEGMENT)
            .and_then(|b| b.checked_add(block_in_seg))
            .and_then(|b| u32::try_from(b).ok())
            .ok_or_else(|| anyhow!("NAT block offset overflow for nid {nid}"))?;
        ensure!(
            rel_block < self.nat_block_count,
            "NAT block offset {rel_block} for nid {nid} exceeds NAT region ({} blocks)",
            self.nat_block_count
        );
        self.nat_blkaddr
            .checked_add(rel_block)
            .ok_or_else(|| anyhow!("NAT block address overflow for nid {nid}"))
    }

    /// Returns the maximum addressable node ID (inclusive), bounded by both the NAT bitmap
    /// capacity and the NAT segment region size (excluding `nat_journal`). Returns 0 if no NAT
    /// blocks are addressable.
    pub fn max_nid(&self) -> u32 {
        let bitmap_blocks = (self.nat_bitmap.len() as u64).saturating_mul(8);
        // NAT uses A/B segment pairs, so half of the NAT segments are active at any time.
        let region_blocks = (self.nat_block_count as u64 / (2 * BLOCKS_PER_SEGMENT as u64))
            .saturating_mul(BLOCKS_PER_SEGMENT as u64);
        let usable_blocks = bitmap_blocks.min(region_blocks);
        let total_entries = usable_blocks.saturating_mul(NAT_ENTRY_PER_BLOCK as u64);
        total_entries.saturating_sub(1).min(u32::MAX as u64) as u32
    }

    /// Returns the offset within the block containing 'nid'.
    pub fn get_nat_block_offset_for_entry(&self, nid: u32) -> usize {
        (nid as usize % NAT_ENTRY_PER_BLOCK) * std::mem::size_of::<RawNatEntry>()
    }
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct Summary {
    pub nid: u32,
    pub version: u8,
    pub ofs_in_node: u16,
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct SummaryFooter {
    pub entry_type: u8,
    /// Unused in Linux F2FS (zeroed in `reset_curseg` and never populated or checked on read).
    pub check_sum: u32,
}

#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct NatJournalEntry {
    pub ino: u32,
    pub entry: RawNatEntry,
}

const SUM_ENTRY_SIZE: usize = std::mem::size_of::<Summary>() * 512;
const N_NATS_SIZE: usize = 2;
const NAT_JOURNAL_SIZE: usize =
    BLOCK_SIZE - SUM_ENTRY_SIZE - N_NATS_SIZE - std::mem::size_of::<SummaryFooter>();
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct NatJournal {
    pub entries: [NatJournalEntry; NAT_JOURNAL_SIZE / std::mem::size_of::<NatJournalEntry>()],
    _reserved: [u8; NAT_JOURNAL_SIZE % std::mem::size_of::<NatJournalEntry>()],
}

/// SummaryBlock contains additional NAT entries to apply.
#[repr(C, packed)]
#[derive(Copy, Clone, Debug, Immutable, KnownLayout, FromBytes, IntoBytes, Unaligned)]
pub struct SummaryBlock {
    pub entries: [Summary; 512],
    pub n_nats: u16,
    pub nat_journal: NatJournal,
    pub footer: SummaryFooter,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[fuchsia::test]
    fn test_nat_block_for_entry_valid_and_bounds() {
        let mut bitmap = vec![0u8; 64];
        // Set bit 0 (odd segment for nat_block_ix == 0).
        bitmap[0] = 0x80;
        let nat = Nat::new(2560, 2, bitmap, HashMap::new());
        assert_eq!(nat.get_nat_block_for_entry(3).unwrap(), 2560 + BLOCKS_PER_SEGMENT as u32);
        assert_eq!(nat.get_nat_block_for_entry(NAT_ENTRY_PER_BLOCK as u32).unwrap(), 2561);

        // Bitmap larger than segment_count_nat must still be bounded by nat_block_count.
        let oversized_bitmap = vec![0u8; 128];
        let nat = Nat::new(2560, 2, oversized_bitmap, HashMap::new());
        assert!(
            nat.get_nat_block_for_entry((BLOCKS_PER_SEGMENT * NAT_ENTRY_PER_BLOCK) as u32).is_err()
        );

        // Address wraparound near u32::MAX must fail rather than wrapping to block 0.
        let wrapping_nat = Nat::new(0xFFFF_FF00, 2, vec![0u8; 64], HashMap::new());
        assert!(wrapping_nat.get_nat_block_for_entry((256 * NAT_ENTRY_PER_BLOCK) as u32).is_err());
    }

    #[fuchsia::test]
    fn test_nat_max_nid() {
        let expected_two_seg = (BLOCKS_PER_SEGMENT * NAT_ENTRY_PER_BLOCK - 1) as u32;

        // Standard 2-segment NAT (1 active segment = 512 blocks = 64 bitmap bytes).
        let nat = Nat::new(2560, 2, vec![0u8; 64], HashMap::new());
        assert_eq!(nat.max_nid(), expected_two_seg);
        assert!(nat.get_nat_block_for_entry(nat.max_nid()).is_ok());
        assert!(nat.get_nat_block_for_entry(nat.max_nid() + 1).is_err());

        // Oversized bitmap must still be bounded by segment_count_nat.
        let oversized = Nat::new(2560, 2, vec![0u8; 128], HashMap::new());
        assert_eq!(oversized.max_nid(), expected_two_seg);
        assert!(oversized.get_nat_block_for_entry(oversized.max_nid()).is_ok());
        assert!(oversized.get_nat_block_for_entry(oversized.max_nid() + 1).is_err());

        // Undersized bitmap must bound max_nid below segment_count_nat.
        let undersized = Nat::new(2560, 4, vec![0u8; 64], HashMap::new());
        assert_eq!(undersized.max_nid(), expected_two_seg);
        assert!(undersized.get_nat_block_for_entry(undersized.max_nid()).is_ok());
        assert!(undersized.get_nat_block_for_entry(undersized.max_nid() + 1).is_err());

        // Empty bitmap yields 0 without underflow.
        let empty = Nat::new(2560, 2, vec![], HashMap::new());
        assert_eq!(empty.max_nid(), 0);
    }
}
