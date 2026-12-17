// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::checksum::{Checksum, fletcher64_ptr};
use crate::errors::FxfsError;
use crate::object_handle::INVALID_OBJECT_ID;
use crate::range::RangeExt;
use anyhow::{Error, anyhow, ensure};
use std::collections::BTreeMap;
use std::ops::{Bound, Range};
use storage_device::Device;
use storage_units::BlockSize;

#[derive(Clone, Debug, Eq, PartialEq)]
enum ChecksumState {
    Unverified(Vec<Checksum>),
    Valid,
    Invalid,
}

impl ChecksumState {
    fn checksum(&mut self) -> Option<&mut Vec<Checksum>> {
        if let ChecksumState::Unverified(c) = self { Some(c) } else { None }
    }
}

#[derive(Clone, Debug)]
struct ChecksumEntry {
    // |start| is the journal_offset at which this range was written.
    start_journal_offset: u64,
    owner_object_id: u64,
    device_range: Range<u64>,
    // Holds checksums that cover |device_range| that should hold valid from
    // start_journal_offset..end_journal_offset.
    // |end_journal_offset| is the journal_offset at which the checksum range was deallocated.
    // |end_journal_offset| defaults to u64::MAX but may be lowered if a range is deallocated.
    checksums: Vec<(ChecksumState, /* end_journal_offset */ u64)>,
}

#[derive(Clone)]
pub struct ChecksumList {
    // The offset that is known to have been flushed to the device.  Any entries in the journal that
    // are prior to this point are ignored since there is no need to verify those checksums.
    flushed_offset: u64,

    // The filesystem block size; every checksum covers exactly one block.
    block_size: BlockSize,

    // The size of the underlying device in bytes.
    device_size: u64,

    // This is a list of checksums that we might need to verify, in journal order.
    checksum_entries: Vec<ChecksumEntry>,

    // Records a mapping from the *ending* offset of the device range, to the entry index.
    device_offset_to_checksum_entry: BTreeMap<u64, usize>,
}

impl ChecksumList {
    /// Creates a new `ChecksumList` covering `block_size`-byte chunks on a device of `device_size`
    /// bytes.  To satisfy [`Self::verify`], `block_size` must fit within the target `Device`'s
    /// maximum single transfer buffer allocation and be a multiple of its block size, and
    /// `device_size` must not exceed `device.size()`.
    pub fn new(flushed_offset: u64, block_size: BlockSize, device_size: u64) -> Self {
        ChecksumList {
            flushed_offset,
            block_size,
            device_size,
            checksum_entries: Vec::new(),
            device_offset_to_checksum_entry: BTreeMap::new(),
        }
    }

    /// Adds an extent that might need its checksum verifying.  Extents must be pushed in
    /// journal-offset order.
    pub fn push(
        &mut self,
        journal_offset: u64,
        owner_object_id: u64,
        mut device_range: Range<u64>,
        mut checksums: &[u64],
        first_write: bool,
    ) -> Result<(), Error> {
        let len = device_range
            .length()
            .ok()
            .filter(|&len| {
                len > 0
                    && self.block_size.is_aligned(&device_range)
                    && device_range.end <= self.device_size
            })
            .ok_or_else(|| {
                anyhow!(FxfsError::Inconsistent)
                    .context("Invalid device range for journal checksums")
            })?;
        let block_size = self.block_size.get();
        ensure!(
            (checksums.len() as u64).checked_mul(block_size) == Some(len),
            anyhow!(FxfsError::Inconsistent).context("Wrong number of checksums for device range"),
        );

        if journal_offset < self.flushed_offset {
            // Ignore anything that was prior to being flushed.
            return Ok(());
        }

        // Copy on write extents will always write to new device ranges. However, overwrite extents
        // will continue to write to the same device range repeatedly. On every write, a new
        // checksum is emitted for each block in the range.
        //
        // When replaying the journal, it's valid for any of the possible checksums to match,
        // because any or all of the future writes to the range may have gone through. The only
        // time that matters is when the first write to that block has happened during this replay,
        // since that's the only thing we can actually roll back. On the first write, we create the
        // checksum entry, and if any further checksums come in, we add them to the existing list.
        //
        // Fxfs currently doesn't support cloning, but if and when it does, this code may need to
        // be revisited.
        let mut gap_entries = Vec::new();
        // This won't panic on `device_range.start == u64::MAX`: `Bound::Excluded` avoids
        // `device_range.start + 1` overflow, and the range check above already guarantees
        // `device_range.start < device_range.end <= self.device_size`.
        let mut r = self
            .device_offset_to_checksum_entry
            .range((Bound::Excluded(device_range.start), Bound::Unbounded));
        while let Some((_, index)) = r.next() {
            let entry = &mut self.checksum_entries[*index];
            if entry.device_range.start >= device_range.end {
                break;
            }

            // Put the gap aside for later.
            let gap = device_range.start..entry.device_range.start;
            let gap_checksums = if gap.is_empty() {
                &[]
            } else {
                // This won't panic because validation above enforces block alignment and one
                // checksum per block, and `gap.end < device_range.end` so the split index is
                // strictly within `checksums`.
                let (head, tail) =
                    checksums.split_at(((gap.end - gap.start) / block_size) as usize);
                checksums = tail;
                head
            };

            if entry.owner_object_id == INVALID_OBJECT_ID {
                entry.owner_object_id = owner_object_id;
            } else {
                ensure!(
                    entry.owner_object_id == owner_object_id,
                    anyhow!(FxfsError::Inconsistent).context("Wrong owner object for device range"),
                );
            }

            let overlap = std::cmp::max(device_range.start, entry.device_range.start)
                ..std::cmp::min(device_range.end, entry.device_range.end);
            // These slices/splits won't panic because both `entry.device_range` and `device_range`
            // are validated to be block-aligned with one checksum per block, and `overlap` is a
            // subrange of both.
            let entry_checksums = &mut entry.checksums[((overlap.start - entry.device_range.start)
                / block_size) as usize
                ..((overlap.end - entry.device_range.start) / block_size) as usize];

            let (head, tail) = checksums.split_at(entry_checksums.len());
            checksums = tail;
            for ((checksum_state, _), new_checksum) in entry_checksums.iter_mut().zip(head.iter()) {
                checksum_state.checksum().unwrap().push(*new_checksum);
            }
            device_range.start = overlap.end;

            // Now that we no longer need entry, we can insert the gap into checksum_entries, but we
            // can't touch device_offset_to_checksum_entry until after the loop.
            if !gap.is_empty() && first_write {
                gap_entries.push((gap.end, self.checksum_entries.len()));
                self.checksum_entries.push(ChecksumEntry {
                    start_journal_offset: journal_offset,
                    owner_object_id,
                    device_range: gap,
                    checksums: gap_checksums
                        .iter()
                        .map(|c| (ChecksumState::Unverified(vec![*c]), u64::MAX))
                        .collect(),
                });
            }

            if device_range.is_empty() {
                break;
            }
        }

        // Add the gap entries we couldn't add earlier.
        self.device_offset_to_checksum_entry.extend(gap_entries);

        // Add any remainder.
        if !device_range.is_empty() && first_write {
            self.device_offset_to_checksum_entry
                .insert(device_range.end, self.checksum_entries.len());
            self.checksum_entries.push(ChecksumEntry {
                start_journal_offset: journal_offset,
                owner_object_id,
                device_range,
                checksums: checksums
                    .iter()
                    .map(|c| (ChecksumState::Unverified(vec![*c]), u64::MAX))
                    .collect(),
            });
        }

        Ok(())
    }

    /// Marks an extent as deallocated.  If this journal-offset ends up being replayed, it means
    /// that we can skip a previously queued checksum.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if `device_range` is non-empty and not aligned to `self.block_size`.
    /// Callers replaying untrusted journal entries must validate alignment first (e.g., via
    /// `Journal::validate_mutation`).
    pub fn mark_deallocated(&mut self, journal_offset: u64, mut device_range: Range<u64>) {
        if journal_offset < self.flushed_offset || device_range.is_empty() {
            // Ignore anything that was prior to being flushed or empty.
            return;
        }
        // Safe for journal replay because `Journal::validate_mutation` rejects unaligned
        // `AllocatorMutation::Deallocate` ranges before calling `update_checksum_list`.
        debug_assert!(self.block_size.is_aligned(&device_range));
        let block_size = self.block_size.get();
        let mut r = self
            .device_offset_to_checksum_entry
            .range((Bound::Excluded(device_range.start), Bound::Unbounded));
        while let Some((_, index)) = r.next() {
            let entry = &mut self.checksum_entries[*index];
            if entry.device_range.start >= device_range.end {
                break;
            }
            // Both `entry.device_range` (validated in `push`) and `device_range` (required by the
            // precondition above) are block-aligned with one checksum per block, so division by
            // `block_size` is exact and the `entry.checksums[..]` slices below cannot panic.
            let checksum_index_start = if device_range.start < entry.device_range.start {
                0
            } else {
                ((device_range.start - entry.device_range.start) / block_size) as usize
            };
            // Figure out the overlap.
            if entry.device_range.end >= device_range.end {
                let checksum_index_end =
                    ((device_range.end - entry.device_range.start) / block_size) as usize;
                // This entry covers the remainder.
                entry.checksums[checksum_index_start..checksum_index_end]
                    .iter_mut()
                    .for_each(|c| c.1 = std::cmp::min(c.1, journal_offset));
                break;
            }
            entry.checksums[checksum_index_start..]
                .iter_mut()
                .for_each(|c| c.1 = std::cmp::min(c.1, journal_offset));
            device_range.start = entry.device_range.end;
        }
    }

    /// Marks all extents belonging to `owner_object_id` as deallocated at `journal_offset`.
    /// If this journal-offset ends up being replayed, it means that we can skip previously queued
    /// checksums for this owner.
    ///
    /// # Panics
    ///
    /// Panics if `owner_object_id == INVALID_OBJECT_ID`.
    pub fn mark_for_deletion(&mut self, journal_offset: u64, owner_object_id: u64) {
        assert_ne!(owner_object_id, INVALID_OBJECT_ID);
        if journal_offset < self.flushed_offset {
            return;
        }
        for entry in &mut self.checksum_entries {
            if entry.owner_object_id == owner_object_id {
                for (_, end_journal_offset) in &mut entry.checksums {
                    *end_journal_offset = std::cmp::min(*end_journal_offset, journal_offset);
                }
            }
        }
    }

    /// Verifies the checksums in the list.  `journal_offset` should indicate the last journal
    /// offset read and verify will return the journal offset that it is safe to replay up to.
    /// `flushed_offset` indicates the offset that we know to have been flushed and so we don't need
    /// to perform verification.
    ///
    /// # Panics
    ///
    /// When the list is non-empty, panics if `self.block_size` (passed to [`Self::new`]) exceeds
    /// `device`'s maximum single transfer buffer allocation size or is not a multiple of
    /// `device.block_size()`, or if `device.size() < self.device_size`.
    pub async fn verify(
        &mut self,
        device: &dyn Device,
        mut journal_offset: u64,
    ) -> Result<u64, Error> {
        if self.checksum_entries.is_empty() {
            return Ok(journal_offset);
        }
        let block_size = self.block_size.get() as usize;
        // This won't panic on corrupt journal entries: `push` enforces one checksum per
        // `self.block_size`, so we always allocate a single filesystem block (passed to `new`,
        // required to fit within `device`'s transfer buffer limit) instead of an untrusted size
        // derived from a journal record.
        let mut buf = device.allocate_buffer(block_size).await;
        'try_again: loop {
            for e in &mut self.checksum_entries {
                if e.start_journal_offset >= journal_offset {
                    break;
                }
                let mut offset = e.device_range.start;
                for (checksum_state, dependency) in e.checksums.iter_mut() {
                    // We only need to verify the checksum if we know the dependency isn't going to
                    // be replayed and we can skip verifications that we know were done on the
                    // previous iteration of the loop.
                    if *dependency >= journal_offset {
                        if let Some(checksums) = checksum_state.checksum() {
                            // This won't panic or read out of bounds because `push` validates that
                            // `e.device_range` is aligned to `self.block_size` and ends at or
                            // before `self.device_size` (<= `device.size()`).
                            device.read(offset, buf.subslice_mut(0..block_size)).await?;
                            let found_checksum =
                                fletcher64_ptr(buf.subslice(0..block_size).as_ptr_slice(), 0);
                            if checksums
                                .iter()
                                .find(|&&checksum| checksum == found_checksum)
                                .is_some()
                            {
                                *checksum_state = ChecksumState::Valid;
                            } else {
                                *checksum_state = ChecksumState::Invalid;
                            }
                        }
                        if *checksum_state == ChecksumState::Invalid {
                            // Verification failed, so we need to reset the journal_offset to
                            // before this entry and try again.
                            journal_offset = e.start_journal_offset;
                            continue 'try_again;
                        }
                    }
                    offset += self.block_size.get();
                }
            }
            return Ok(journal_offset);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChecksumList, INVALID_OBJECT_ID};
    use crate::checksum::fletcher64;
    use crate::errors::FxfsError;
    use storage_device::Device;
    use storage_device::fake_device::FakeDevice;
    use storage_units::BlockSize;

    fn make_list(flushed_offset: u64, device: &dyn Device) -> ChecksumList {
        ChecksumList::new(flushed_offset, BlockSize::SIZE_512B, device.size())
    }

    #[fuchsia::test]
    async fn test_verify() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(2048).await;
        let mut list = make_list(0, &device);

        buffer.as_mut().subslice_mut(0..512).copy_from_slice(&[1; 512]);
        buffer.as_mut().subslice_mut(512..1024).copy_from_slice(&[2; 512]);
        buffer.as_mut().subslice_mut(1024..1536).copy_from_slice(&[3; 512]);
        buffer.as_mut().subslice_mut(1536..2048).copy_from_slice(&[4; 512]);
        device.write(512, buffer.as_ref()).await.expect("write failed");
        list.push(
            1,
            1,
            512..2048,
            &[fletcher64(&[1; 512], 0), fletcher64(&[2; 512], 0), fletcher64(&[3; 512], 0)],
            true,
        )
        .unwrap();

        // All entries should pass.
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 10);

        // Corrupt the middle of the three 512 byte blocks.
        buffer.as_mut().subslice_mut(512..513).copy_from_slice(&[0]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        // Verification should fail now.
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 1);

        // Mark the middle block as deallocated and then it should pass again.
        list.mark_deallocated(2, 1024..1536);
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 10);

        // Add another entry followed by a deallocation.
        list.push(3, 1, 2048..2560, &[fletcher64(&[4; 512], 0)], true).unwrap();
        list.mark_deallocated(4, 1536..2048);

        // All entries should validate.
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 10);

        // Now corrupt the block at 2048.
        buffer.as_mut().subslice_mut(1536..1537).copy_from_slice(&[0]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        // This should only validate up to journal offset 3.
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 3);

        // Corrupt the block that was marked as deallocated in #4.
        buffer.as_mut().subslice_mut(1024..1025).copy_from_slice(&[0]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        // The deallocation in #4 should be ignored and so validation should only succeed up
        // to offset 1.
        assert_eq!(list.verify(&device, 10).await.expect("verify failed"), 1);
    }

    #[fuchsia::test]
    async fn test_verify_entry_prior_to_flushed_offset_is_ignored() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(2048).await;
        let mut list = make_list(2, &device);

        buffer.as_mut().subslice_mut(0..512).copy_from_slice(&[1; 512]);
        buffer.as_mut().subslice_mut(512..1024).copy_from_slice(&[2; 512]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        // This entry has the wrong checksum will fail, but it should be ignored anyway because it
        // is prior to the flushed offset.
        list.push(1, 1, 512..1024, &[fletcher64(&[2; 512], 0)], true).unwrap();

        list.push(2, 1, 1024..1536, &[fletcher64(&[2; 512], 0)], true).unwrap();

        assert_eq!(list.verify(&device, 10).await.expect("verify failed"), 10);
    }

    #[fuchsia::test]
    async fn test_deallocate_overlap() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(512).await;
        let mut list = make_list(1, &device);

        buffer.copy_from_slice(&[2; 512]);
        device.write(2560, buffer.as_ref()).await.expect("write failed");

        list.push(2, 1, 512..1024, &[fletcher64(&[1; 512], 0)], true).unwrap();
        list.mark_deallocated(3, 0..1024);
        list.push(4, 1, 2048..3072, &[fletcher64(&[2; 512], 0); 2], true).unwrap();
        list.mark_deallocated(5, 1536..2560);

        assert_eq!(list.verify(&device, 10).await.expect("verify failed"), 10);
    }

    #[fuchsia::test]
    async fn test_different_chunk_size() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(1024).await;
        let mut list = make_list(1, &device);

        buffer.copy_from_slice(&[2; 1024]);
        device.write(1024, buffer.as_ref()).await.expect("write failed");

        let c0 = fletcher64(&[0; 512], 0);
        let c2 = fletcher64(&[2; 512], 0);

        list.push(1, 1, 1024..2048, &[c2, c2], true).unwrap();

        list.push(2, 1, 1024..2048, &[c0], false)
            .expect_err("Expected failure due to different chunk size");

        // Different owner object.
        list.push(3, 2, 1024..2048, &[c2, c2], false)
            .expect_err("Expected failure due to different owner object");
        list.push(3, INVALID_OBJECT_ID, 1024..2048, &[c2, c2], false)
            .expect_err("Expected failure due to INVALID_OBJECT_ID after valid owner");

        assert_eq!(list.verify(&device, 2).await.expect("verify failed"), 2);

        // An entry pushed with INVALID_OBJECT_ID (migrated from V59) can be overlapped by a V59
        // or V60 entry, which adopts the new owner_object_id.
        let mut list = make_list(1, &device);
        list.push(1, INVALID_OBJECT_ID, 1024..2048, &[c2, c2], true).unwrap();
        list.push(2, INVALID_OBJECT_ID, 1024..2048, &[c2, c2], false).unwrap();
        list.push(3, 1, 1024..2048, &[c2, c2], false).unwrap();
        list.push(4, 2, 1024..2048, &[c2, c2], false)
            .expect_err("Expected failure due to different owner object");
    }

    #[fuchsia::test]
    async fn test_drop_unneeded_checksums_after_first_write() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(1024).await;
        let mut list = make_list(1, &device);

        buffer.copy_from_slice(&[2; 1024]);
        device.write(1024, buffer.as_ref()).await.expect("write failed");

        let c1 = fletcher64(&[1; 512], 0);
        let c2 = fletcher64(&[2; 512], 0);

        list.push(1, 1, 1024..2048, &[c2, c2], true).unwrap();
        list.push(2, 1, 0..1024, &[c2, c1], false).unwrap();
        assert_eq!(list.verify(&device, 2).await.expect("verify failed"), 2);
    }

    #[fuchsia::test]
    async fn test_overlapping_checksums() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(1024).await;
        let mut list = make_list(1, &device);

        buffer.copy_from_slice(&[2; 1024]);
        device.write(1024, buffer.as_ref()).await.expect("write failed");

        let c1 = fletcher64(&[1; 512], 0);
        let c2 = fletcher64(&[2; 512], 0);

        list.push(1, 1, 1024..2048, &[c2, c2], true).unwrap();

        list.push(2, 1, 512..2560, &[c1, c1, c1, c1], false).unwrap();
        assert_eq!(list.verify(&device, 2).await.expect("verify failed"), 2);

        // Changing the data to ones should be fine now because the other checksums will match.
        buffer.copy_from_slice(&[1; 1024]);
        device.write(1024, buffer.as_ref()).await.expect("write failed");
        assert_eq!(list.verify(&device, 4).await.expect("verify failed"), 4);
    }

    #[fuchsia::test]
    async fn test_mark_for_deletion() {
        let device = FakeDevice::new(2048, 512);
        let mut buffer = device.allocate_buffer(1024).await;
        let mut list = make_list(1, &device);

        buffer.copy_from_slice(&[1; 1024]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        let c1 = fletcher64(&[1; 512], 0);
        list.push(2, 10, 512..1024, &[c1], true).unwrap();
        list.push(3, 20, 1024..1536, &[c1], true).unwrap();

        // Overwrite owner 10's block on disk (simulating reuse after a flush + MarkForDeletion).
        buffer.as_mut().subslice_mut(0..512).copy_from_slice(&[9; 512]);
        device.write(512, buffer.as_ref()).await.expect("write failed");

        // Without mark_for_deletion, verification stops at offset 2.
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 2);

        // Once owner 10 is marked for deletion at offset 4, replay up to 10 succeeds.
        list.mark_for_deletion(4, 10);
        assert_eq!(list.clone().verify(&device, 10).await.expect("verify failed"), 10);

        // If a later entry (owner 20 at offset 3) fails verification, journal_offset rolls back to
        // 3 (< 4), so owner 10's deletion at 4 is not replayed and verification rolls back to 2.
        buffer.as_mut().subslice_mut(512..1024).copy_from_slice(&[9; 512]);
        device.write(512, buffer.as_ref()).await.expect("write failed");
        assert_eq!(list.verify(&device, 10).await.expect("verify failed"), 2);
    }

    #[fuchsia::test]
    async fn test_push_invalid_inputs() {
        let device = FakeDevice::new(2048, 512);
        let device_size = device.size();
        let mut list = make_list(1, &device);

        #[allow(clippy::reversed_empty_ranges)]
        let bad_cases: &[(std::ops::Range<u64>, &[u64])] = &[
            (u64::MAX..u64::MAX, &[0]),
            (512..512, &[0]),
            (512..512, &[]),
            (1024..512, &[0]),
            (1..513, &[0]),
            (512..1000, &[0]),
            (device_size..device_size + 512, &[0]),
            (0..device_size + 512, &[0]),
            (0..0x1000_0000_0000, &[0]),
            (512..1024, &[]),
            (512..1536, &[0]),
            (512..1024, &[0, 0]),
        ];
        for (range, checksums) in bad_cases {
            let err = list.push(2, 1, range.clone(), checksums, true).err().unwrap_or_else(|| {
                panic!("expected error for range={range:?} checksums={checksums:?}")
            });
            assert!(FxfsError::Inconsistent.matches(&err), "unexpected error: {err:?}");
        }

        // Empty list verifies without allocating.
        assert_eq!(list.verify(&device, 10).await.expect("verify failed"), 10);
    }
}
