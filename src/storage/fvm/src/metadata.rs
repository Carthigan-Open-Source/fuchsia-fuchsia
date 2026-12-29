// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::mapping::Mapping;
use anyhow::{Context, Error, anyhow, ensure};
use log::warn;
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Formatter;
use uuid::Uuid;
use zerocopy::{FromBytes, Immutable, IntoBytes, KnownLayout};
use zx_status::Status;

// See //src/storage/fvm/format.h for a detailed description of the FVM format.

pub const MAGIC: u64 = 0x54524150204d5646;
pub const MAJOR_VERSION: u64 = 1;
pub const MINOR_VERSION: u64 = 1;

// Whilst this is the block size that FVM uses to round up certain structures, FVM still supports
// I/O at a smaller size than this (it will pass along the block size from the underlying device).
pub const BLOCK_SIZE: u64 = 8192;

// This is the maximum slice count which means the maximum slice offset is one less than this. Even
// though the format seems like it would support more than this, the legacy driver had this as the
// max so we will continue to as well.
pub const MAX_SLICE_COUNT: u64 = 1u64 << 31;

// Matches C++ `kSliceEntryVSliceMax = (1ull << 32) - 1` (`src/storage/fvm/format.cc`), leaving
// bits 48..63 of `SliceEntry` reserved. Valid virtual slice indices satisfy `vslice < MAX_VSLICE`
// (exclusive upper bound), which also accommodates `zxcrypt` volumes whose `extend` shifts by +1
// up to `MAX_SLICE_COUNT + 1`.
pub const MAX_VSLICE: u64 = (1u64 << 32) - 1;

pub const MAX_PARTITIONS: u64 = 1024;

pub const DEFAULT_SLICE_SIZE: u64 = 32768;

/// A raw unverified struct for the Header.
#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, KnownLayout, FromBytes, IntoBytes, Immutable)]
pub struct HeaderRaw {
    pub magic: u64,
    pub major_version: u64,
    pub pslice_count: u64,
    pub slice_size: u64,
    pub fvm_partition_size: u64,
    pub vpartition_table_size: u64,
    pub allocation_table_size: u64,
    pub generation: u64,
    pub hash: [u8; 32],
    pub oldest_minor_version: u64,
}

impl HeaderRaw {
    /// Returns the offset of the metadata copy for `slot` (`0` = primary, `1` = secondary).
    pub fn offset_for_slot(&self, slot: u8) -> Result<u64, Error> {
        match slot {
            0 => Ok(0),
            1 => BLOCK_SIZE
                .checked_add(self.vpartition_table_size)
                .and_then(|n| n.checked_add(self.allocation_table_size))
                .ok_or_else(|| anyhow!("Overflow in offset_for_slot")),
            _ => unreachable!(),
        }
    }

    /// Returns the byte offset where the data area starts (after both metadata slots).
    pub fn data_start(&self) -> Result<u64, Error> {
        self.offset_for_slot(1)?.checked_mul(2).ok_or_else(|| anyhow!("Overflow in data_start"))
    }
}

/// Incremental SHA-256 verifier for an FVM metadata copy (header block + active table bytes).
pub struct MetadataHashVerifier {
    hasher: Sha256,
    expected: [u8; 32],
}

impl MetadataHashVerifier {
    pub fn new(header: HeaderRaw, header_block: &[u8]) -> Result<Self, Error> {
        ensure!(header_block.len() >= BLOCK_SIZE as usize, "Header block too small");
        let mut hasher = Sha256::new();
        let mut header_copy = header;
        header_copy.hash = [0; 32];
        hasher.update(header_copy.as_bytes());
        hasher.update(&header_block[std::mem::size_of::<HeaderRaw>()..BLOCK_SIZE as usize]);
        Ok(Self { hasher, expected: header.hash })
    }

    pub fn update(&mut self, bytes: &[u8]) {
        self.hasher.update(bytes);
    }

    pub fn finish(self) -> Result<(), Error> {
        if self.hasher.finalize().as_slice() != self.expected {
            return Err(Status::IO_DATA_INTEGRITY).context("Hash mismatch");
        }
        Ok(())
    }
}

#[repr(C)]
#[derive(Clone, Copy, Eq, PartialEq, KnownLayout, FromBytes, IntoBytes, Immutable)]
pub struct PartitionEntry {
    pub type_guid: [u8; 16],
    pub guid: [u8; 16],
    pub slices: u32,
    pub flags: u32,
    pub name: [u8; 24],
}

impl std::fmt::Debug for PartitionEntry {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), std::fmt::Error> {
        f.debug_struct("PartitionEntry")
            .field("type_guid", &Uuid::from_bytes(self.type_guid))
            .field("guid", &Uuid::from_bytes(self.guid))
            .field("slices", &self.slices)
            .field("flags", &self.flags)
            .field("name", &self.name())
            .finish()
    }
}

impl PartitionEntry {
    pub fn is_allocated(&self) -> bool {
        self.slices > 0
    }

    pub fn name(&self) -> Cow<'_, str> {
        // Find the first NULL character.
        let end = self.name.iter().position(|c| *c == 0).unwrap_or(24);
        // TODO(https://fxbug.dev/357467643): Make sure names are unique and not empty.
        match std::str::from_utf8(&self.name[..end]) {
            Ok(name) => Cow::Borrowed(name),
            Err(_) => {
                let uuid = Uuid::from_bytes(self.guid);
                Cow::Owned(format!("{uuid}"))
            }
        }
    }
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Eq, PartialEq, KnownLayout, FromBytes, IntoBytes, Immutable)]
pub struct SliceEntry(pub u64);

impl SliceEntry {
    pub fn partition_index(&self) -> u16 {
        self.0 as u16
    }

    pub fn logical_slice(&self) -> u64 {
        self.0 >> 16
    }

    pub fn set(&mut self, partition_index: u16, logical_slice: u64) {
        self.0 = partition_index as u64 | logical_slice << 16;
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Metadata {
    /// The header is only placed inside this struct once the values inside have been verified to
    /// be sensible. The `hash` field of the header is not necessarily up to date and must be
    /// recomputed before writing.
    pub header: HeaderRaw,

    pub partitions: BTreeMap<u16, PartitionEntry>,
    pub allocations: Vec<SliceEntry>,
}

impl Metadata {
    /// Parses and validates the raw header block, returning the validated header and the combined
    /// byte length of the partition table and active allocation table needed to verify and decode
    /// the tables.
    pub fn validate_header(header_block: &[u8]) -> Result<(HeaderRaw, usize), Error> {
        let (header, _) = HeaderRaw::read_from_prefix(header_block)
            .map_err(|_| anyhow!("Block size too small"))?;
        ensure!(header.magic == MAGIC, "Magic mismatch");
        let slice_size = header.slice_size;
        ensure!(
            slice_size > 0 && slice_size % BLOCK_SIZE == 0,
            "Slice size ({slice_size}) not a non-zero multiple of {BLOCK_SIZE}"
        );

        let expected_partition_table_size =
            MAX_PARTITIONS * std::mem::size_of::<PartitionEntry>() as u64;
        ensure!(
            header.vpartition_table_size == expected_partition_table_size,
            "Bad vpartition table size"
        );

        let max_allocation_table_size = MAX_SLICE_COUNT * std::mem::size_of::<SliceEntry>() as u64;
        ensure!(
            header.allocation_table_size > 0
                && header.allocation_table_size <= max_allocation_table_size
                && header.allocation_table_size % BLOCK_SIZE == 0,
            "Bad allocation table size"
        );

        ensure!(header.pslice_count <= MAX_SLICE_COUNT, "pslice_count exceeds maximum");

        let allocation_size = (header.pslice_count + 1)
            .checked_mul(std::mem::size_of::<SliceEntry>() as u64)
            .and_then(|n| n.checked_next_multiple_of(BLOCK_SIZE))
            .and_then(|n| usize::try_from(n).ok())
            .ok_or_else(|| anyhow!("Bad pslice_count"))?;
        ensure!(
            header.allocation_table_size >= allocation_size as u64,
            "Allocation table size too small"
        );

        // Verify that all the calculations required will stay in-bounds.
        let data_size_needed = header
            .pslice_count
            .checked_mul(header.slice_size)
            .ok_or_else(|| anyhow!("Calculated data area size too large"))?;
        header
            .vpartition_table_size
            .checked_add(header.allocation_table_size)
            .and_then(|n| n.checked_add(BLOCK_SIZE))
            .and_then(|n| n.checked_mul(2))
            .and_then(|n| n.checked_add(data_size_needed))
            .ok_or_else(|| anyhow!("Required device size overflowed"))?;

        let tables_len = (header.vpartition_table_size as usize)
            .checked_add(allocation_size)
            .ok_or_else(|| anyhow!("Metadata table size overflow"))?;

        Ok((header, tables_len))
    }

    /// Validates, verifies the SHA-256 digest of, and decodes an FVM metadata copy from its
    /// header block (`BLOCK_SIZE` bytes) and immediately following table bytes.
    pub fn from_bytes(header_block: &[u8], tables: &[u8]) -> Result<Self, Error> {
        let (header, tables_len) = Self::validate_header(header_block)?;
        ensure!(header_block.len() >= BLOCK_SIZE as usize, "Header block too small");
        let part_table_size = header.vpartition_table_size as usize;
        ensure!(tables.len() >= tables_len, "Metadata tables buffer too small");

        let table_bytes = &tables[..tables_len];

        // Check the hash.
        let mut verifier = MetadataHashVerifier::new(header, header_block)?;
        verifier.update(table_bytes);
        verifier.finish()?;

        let mut header_copy = header;
        header_copy.hash = [0; 32];

        let partitions = table_bytes[..part_table_size]
            .chunks_exact(std::mem::size_of::<PartitionEntry>())
            .enumerate()
            .skip(1) // The first partition is unused.
            .filter_map(|(index, e)| {
                let partition = PartitionEntry::read_from_bytes(e)
                    .expect("chunk size equals size_of::<PartitionEntry>()");
                partition.is_allocated().then_some((index as u16, partition))
            })
            .collect();
        let allocations = table_bytes[part_table_size..tables_len]
            .chunks_exact(std::mem::size_of::<SliceEntry>())
            .skip(1) // The first slice entry is unused.
            .take(header.pslice_count as usize)
            .map(|e| {
                SliceEntry::read_from_bytes(e).expect("chunk size equals size_of::<SliceEntry>()")
            })
            .collect();

        Ok(Self { header: header_copy, partitions, allocations })
    }

    pub fn used_allocation_table_size(&self) -> usize {
        // These values are validated at construction time.
        ((self.header.pslice_count + 1) * std::mem::size_of::<SliceEntry>() as u64)
            .next_multiple_of(BLOCK_SIZE) as usize
    }

    /// Returns the total byte length written by `serialize_into`.
    pub fn serialized_len(&self) -> usize {
        (BLOCK_SIZE + self.header.vpartition_table_size) as usize
            + self.used_allocation_table_size()
    }

    /// Serializes this metadata copy (including its freshly computed SHA-256 hash) into `buffer`.
    pub fn serialize_into(&self, buffer: &mut [u8]) -> Result<(), Error> {
        let total_len = self.serialized_len();
        ensure!(buffer.len() >= total_len, "Metadata serialization buffer too small");
        let out = &mut buffer[..total_len];
        out.fill(0);

        let mut header = self.header;
        header.hash.fill(0);
        out[..std::mem::size_of::<HeaderRaw>()].copy_from_slice(header.as_bytes());

        // Write out the partitions.
        let part_entry_size = std::mem::size_of::<PartitionEntry>();
        let alloc_table_offset = (BLOCK_SIZE + self.header.vpartition_table_size) as usize;
        for (&index, partition) in &self.partitions {
            let start = BLOCK_SIZE as usize + part_entry_size * index as usize;
            let end = start + part_entry_size;
            ensure!(end <= alloc_table_offset, "Partition index {index} out of bounds");
            out[start..end].copy_from_slice(partition.as_bytes());
        }

        // Write out the allocation table. The first slice entry is unused.
        let slice_entry_size = std::mem::size_of::<SliceEntry>();
        let alloc_bytes = self.allocations.as_bytes();
        let alloc_start = alloc_table_offset + slice_entry_size;
        let alloc_end = alloc_start + alloc_bytes.len();
        ensure!(alloc_end <= total_len, "Allocation table entries exceed serialized length");
        out[alloc_start..alloc_end].copy_from_slice(alloc_bytes);

        // Compute the hash.
        let mut hasher = Sha256::new();
        hasher.update(&*out);
        header.hash.copy_from_slice(hasher.finalize().as_slice());
        out[..std::mem::size_of::<HeaderRaw>()].copy_from_slice(header.as_bytes());

        Ok(())
    }

    /// Returns the offset where the data starts.
    pub fn data_start(&self) -> u64 {
        // These values are validated at construction time.
        self.header.data_start().unwrap()
    }

    pub fn max_allocation_table_entries(&self) -> u64 {
        // The 0 indexed slice in the allocation table is unused, but is included in the table size
        // because it is still written to disk as an empty slice entry. When calculating the number
        // of available table entries we don't count it, hence subtracting 1.
        (self.header.allocation_table_size / std::mem::size_of::<SliceEntry>() as u64)
            .saturating_sub(1)
    }

    pub fn offset_for_slot(&self, slot: u8) -> u64 {
        // Unwrap because the values used should already be validated.
        self.header.offset_for_slot(slot).unwrap()
    }

    /// Allocates slices. NOTE: This will leave the metadata in an inconsistent state if this
    /// fails.
    pub fn allocate_slices(
        &mut self,
        partition_index: u16,
        mut logical_slice: u64,
        mut count: u64,
    ) -> Result<Vec<Mapping>, Status> {
        if count == 0 {
            return Ok(Vec::new());
        }
        if logical_slice.checked_add(count).is_none_or(|end| end > MAX_VSLICE) {
            return Err(Status::OUT_OF_RANGE);
        }
        let max_slice = self.header.pslice_count;
        let partition = self.partitions.get_mut(&partition_index).ok_or(Status::NOT_FOUND)?;
        partition.slices = partition
            .slices
            .checked_add(count.try_into().map_err(|_| Status::NO_SPACE)?)
            .ok_or(Status::NO_SPACE)?;
        let mut mappings = Vec::<Mapping>::new();
        for (physical_slice, allocation) in self.allocations.iter_mut().enumerate() {
            if physical_slice as u64 == max_slice {
                break;
            }

            if allocation.partition_index() == 0 {
                allocation.set(partition_index, logical_slice);
                let add_new_mapping = match mappings.last_mut() {
                    Some(mapping) if mapping.to + mapping.len() == physical_slice as u64 => {
                        mapping.from.end += 1;
                        false
                    }
                    _ => true,
                };
                if add_new_mapping {
                    mappings.push(Mapping {
                        from: logical_slice..logical_slice + 1,
                        to: physical_slice as u64,
                    });
                }
                logical_slice += 1;
                count -= 1;
                if count == 0 {
                    return Ok(mappings);
                }
            }
        }
        Err(Status::NO_SPACE)
    }

    pub fn set_pslice_count(&mut self, pslice_count: u64) -> Result<(), Error> {
        ensure!(pslice_count <= MAX_SLICE_COUNT, "pslice_count exceeds maximum");
        ensure!(
            pslice_count <= self.max_allocation_table_entries(),
            "pslice_count exceeds allocation table capacity"
        );
        let data_start = self.data_start();
        let slice_data_size = pslice_count
            .checked_mul(self.header.slice_size)
            .ok_or_else(|| anyhow!("Overflow in slice data size"))?;
        let fvm_partition_size = data_start
            .checked_add(slice_data_size)
            .ok_or_else(|| anyhow!("Overflow in fvm_partition_size"))?;
        self.header.pslice_count = pslice_count;
        self.header.fvm_partition_size = fvm_partition_size;
        self.allocations.resize(pslice_count as usize, SliceEntry(0));
        Ok(())
    }

    /// Chooses the active metadata slot between primary (`0`) and secondary (`1`) copies.
    pub fn pick(
        metadata_a: Result<Self, Error>,
        metadata_b: Result<Self, Error>,
    ) -> Option<(usize, Self)> {
        match (metadata_a, metadata_b) {
            (Ok(metadata_a), Ok(metadata_b)) => {
                if metadata_a.header.generation >= metadata_b.header.generation {
                    Some((0, metadata_a))
                } else {
                    Some((1, metadata_b))
                }
            }
            (Ok(metadata_a), Err(error)) => {
                warn!(error:?; "Bad metadata in slot 1, using slot 0");
                Some((0, metadata_a))
            }
            (Err(error), Ok(metadata_b)) => {
                warn!(error:?; "Bad metadata in slot 0, using slot 1");
                Some((1, metadata_b))
            }
            (Err(error_a), Err(error_b)) => {
                warn!(error_a:?; "Bad metadata in slot 0");
                warn!(error_b:?; "Bad metadata in slot 1");
                None
            }
        }
    }

    /// Builds per-partition logical-to-physical slice mappings from validated metadata and returns
    /// `(mappings_by_partition, assigned_slice_count)`.
    pub fn build_partition_mappings(
        &self,
        max_data_slices: u64,
    ) -> Result<(HashMap<u16, Vec<Mapping>>, u64), Error> {
        let mut partition_mappings: HashMap<u16, Vec<Mapping>> =
            self.partitions.keys().map(|&idx| (idx, Vec::new())).collect();
        let mut assigned_slice_count = 0u64;

        for (physical_slice, allocation) in self.allocations.iter().enumerate() {
            let partition_index = allocation.partition_index();
            let slice = allocation.logical_slice();
            if partition_index == 0 {
                // Entry is free.
                continue;
            }
            if !self.partitions.contains_key(&partition_index) {
                warn!("Slice entry points to free partition: 0x{:x?}", allocation.0);
                continue;
            }
            if physical_slice as u64 >= max_data_slices {
                return Err(Status::IO_DATA_INTEGRITY).context(format!(
                    "Volume has allocated slice {physical_slice} beyond end of disk \
                     ({max_data_slices})"
                ));
            }
            assigned_slice_count += 1;
            // unwrap safety: map is made from self.partitions right before this and we make
            // sure the key exists in that map.
            let mappings = partition_mappings.get_mut(&partition_index).unwrap();
            let mut bad_mapping = false;
            match mappings.binary_search_by(|m: &Mapping| m.from.start.cmp(&slice)) {
                Ok(_) => bad_mapping = true,
                Err(index) => {
                    let insert = if index > 0 {
                        // See if this can be merged with the previous entry.
                        let prev_mapping = &mut mappings[index - 1];
                        let end = prev_mapping.from.end;
                        if end == slice
                            && prev_mapping.to + prev_mapping.len() == physical_slice as u64
                        {
                            prev_mapping.from.end += 1;
                            false
                        } else if end <= slice {
                            true
                        } else {
                            bad_mapping = true;
                            false
                        }
                    } else {
                        true
                    };
                    if insert {
                        mappings.insert(
                            index,
                            Mapping { from: slice..slice + 1, to: physical_slice as u64 },
                        );
                    }
                }
            };
            if bad_mapping {
                warn!("Duplicate slice entry: 0x{:x?}", allocation.0);
            }
        }

        Ok((partition_mappings, assigned_slice_count))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mapping::MappingExt;

    fn make_sample_metadata(generation: u64, pslice_count: u64) -> Metadata {
        let vpartition_table_size = MAX_PARTITIONS * std::mem::size_of::<PartitionEntry>() as u64;
        let allocation_table_size = ((pslice_count + 1) * std::mem::size_of::<SliceEntry>() as u64)
            .next_multiple_of(BLOCK_SIZE);
        let mut name = [0u8; 24];
        name[..4].copy_from_slice(b"data");
        let mut partitions = BTreeMap::new();
        partitions.insert(
            1,
            PartitionEntry { type_guid: [1u8; 16], guid: [2u8; 16], slices: 2, flags: 0, name },
        );
        let mut allocations = vec![SliceEntry(0); pslice_count as usize];
        allocations[0].set(1, 0);
        allocations[1].set(1, 1);
        let header = HeaderRaw {
            magic: MAGIC,
            major_version: MAJOR_VERSION,
            pslice_count,
            slice_size: DEFAULT_SLICE_SIZE,
            fvm_partition_size: (BLOCK_SIZE + vpartition_table_size + allocation_table_size) * 2
                + pslice_count * DEFAULT_SLICE_SIZE,
            vpartition_table_size,
            allocation_table_size,
            generation,
            hash: [0u8; 32],
            oldest_minor_version: MINOR_VERSION,
        };
        Metadata { header, partitions, allocations }
    }

    #[test]
    fn test_serialize_and_parse_unaligned_roundtrip() {
        let metadata = make_sample_metadata(7, 16);
        let mut unaligned = vec![0u8; 1 + metadata.serialized_len()];
        metadata.serialize_into(&mut unaligned[1..]).expect("serialize_into failed");

        let (header_block, tables) = unaligned[1..].split_at(BLOCK_SIZE as usize);
        let parsed = Metadata::from_bytes(header_block, tables).expect("from_bytes failed");
        assert_eq!(parsed, metadata);

        let (mappings, assigned) =
            parsed.build_partition_mappings(16).expect("build_partition_mappings failed");
        assert_eq!(assigned, 2);
        assert_eq!(mappings[&1], vec![Mapping { from: 0..2, to: 0 }]);

        // Rejecting slices allocated past disk bounds.
        assert!(parsed.build_partition_mappings(1).is_err());

        // Detecting SHA-256 corruption.
        unaligned[1 + BLOCK_SIZE as usize + 64] ^= 0xff;
        let (header_block, tables) = unaligned[1..].split_at(BLOCK_SIZE as usize);
        assert!(Metadata::from_bytes(header_block, tables).is_err());
    }

    #[test]
    fn test_pick_metadata_prefers_higher_generation() {
        let older = make_sample_metadata(3, 8);
        let newer = make_sample_metadata(4, 8);
        let (slot, chosen) = Metadata::pick(Ok(older), Ok(newer.clone())).unwrap();
        assert_eq!(slot, 1);
        assert_eq!(chosen.header.generation, 4);
    }

    #[test]
    fn test_allocate_slices_and_insert_mappings() {
        let mut metadata = make_sample_metadata(1, 8);
        let (mut partition_mappings, _) = metadata.build_partition_mappings(8).unwrap();
        let new_mappings = metadata.allocate_slices(1, 2, 3).expect("allocate_slices failed");
        let mappings = partition_mappings.get_mut(&1).unwrap();
        mappings.insert_contiguous_mappings(new_mappings);
        assert_eq!(*mappings, vec![Mapping { from: 0..5, to: 0 }]);

        // Reject logical slice overflow and values exceeding the 32-bit SliceEntry vslice bound
        // (`vslice < MAX_VSLICE`), while permitting encrypted `zxcrypt` shifts up to
        // `MAX_SLICE_COUNT + 1` and the highest representable vslice (`MAX_VSLICE - 1`).
        assert_eq!(metadata.allocate_slices(1, u64::MAX, 1), Err(Status::OUT_OF_RANGE));
        assert_eq!(metadata.allocate_slices(1, MAX_VSLICE - 1, 2), Err(Status::OUT_OF_RANGE));
        assert_eq!(metadata.allocate_slices(1, MAX_VSLICE, 1), Err(Status::OUT_OF_RANGE));
        assert!(metadata.allocate_slices(1, MAX_SLICE_COUNT, 1).is_ok());
        assert!(metadata.allocate_slices(1, MAX_VSLICE - 1, 1).is_ok());
    }

    #[test]
    fn test_metadata_hash_verifier_streaming_and_data_start() {
        let metadata = make_sample_metadata(5, 16);
        let mut buf = vec![0u8; metadata.serialized_len()];
        metadata.serialize_into(&mut buf).expect("serialize_into failed");
        let (header_block, tables) = buf.split_at(BLOCK_SIZE as usize);
        let (header, tables_len) = Metadata::validate_header(header_block).unwrap();
        assert_eq!(header.data_start().unwrap(), metadata.data_start());

        let mut verifier = MetadataHashVerifier::new(header, header_block).unwrap();
        for chunk in tables[..tables_len].chunks(4096) {
            verifier.update(chunk);
        }
        verifier.finish().expect("chunked hash verification must succeed");

        let mut bad_verifier = MetadataHashVerifier::new(header, header_block).unwrap();
        let mut corrupted = tables[..tables_len].to_vec();
        corrupted[128] ^= 0x01;
        bad_verifier.update(&corrupted);
        assert!(bad_verifier.finish().is_err());
    }

    #[test]
    fn test_set_pslice_count_validates_capacity_and_is_atomic_on_overflow() {
        let mut metadata = make_sample_metadata(1, 8);
        let max_entries = metadata.max_allocation_table_entries();
        assert!(metadata.set_pslice_count(max_entries + 1).is_err());
        assert_eq!(metadata.header.pslice_count, 8);
        assert_eq!(metadata.allocations.len(), 8);

        // Overflow in data_start + pslice_count * slice_size must leave header intact.
        metadata.set_pslice_count(0).unwrap();
        metadata.header.slice_size = u64::MAX - (u64::MAX % BLOCK_SIZE);
        assert!(metadata.set_pslice_count(1).is_err());
        assert_eq!(metadata.header.pslice_count, 0);
        assert_eq!(metadata.allocations.len(), 0);
    }
}
