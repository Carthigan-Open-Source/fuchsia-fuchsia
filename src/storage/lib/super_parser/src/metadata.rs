// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::format::{
    AdjustSlotSuffix, METADATA_GEOMETRY_MAGIC, METADATA_GEOMETRY_RESERVED_SIZE,
    METADATA_HEADER_MAGIC, METADATA_HEADER_V1_SIZE, METADATA_VERSION_FOR_EXPANDED_HEADER_MIN,
    MetadataBlockDevice, MetadataExtent, MetadataGeometry, MetadataHeader, MetadataPartition,
    MetadataPartitionGroup, MetadataTableDescriptor, PARTITION_RESERVED_BYTES,
    RESERVED_AND_GEOMETRIES_SIZE, ValidateTable,
};
use anyhow::{Error, anyhow, ensure};
use sha2::Digest;
use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::ops::{Deref, DerefMut, Range};
use storage_device::Device;
use zerocopy::{FromBytes, KnownLayout};

// Same as `std::ops::Range` but has support for `std::cmp::Ord` and `std::cmp::PartialOrd` (sort
// first by start of the range then by the end). Due to Rust's orphan rule, we cannot just implement
// these traits for std::ops::Range`. Define a struct containing Range so that we own the type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SuperDeviceRange(pub Range<u64>);

impl Deref for SuperDeviceRange {
    type Target = Range<u64>;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for SuperDeviceRange {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl From<Range<u64>> for SuperDeviceRange {
    fn from(range: Range<u64>) -> Self {
        Self(range)
    }
}

impl Into<Range<u64>> for SuperDeviceRange {
    fn into(self) -> Range<u64> {
        self.0
    }
}

impl Ord for SuperDeviceRange {
    fn cmp(&self, other: &Self) -> Ordering {
        self.start.cmp(&other.start).then(self.end.cmp(&other.end))
    }
}

impl PartialOrd for SuperDeviceRange {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

pub(crate) fn round_up_to_alignment(x: u64, alignment: u64) -> Result<u64, Error> {
    ensure!(alignment.count_ones() == 1, "alignment should be a power of 2");
    alignment
        .checked_mul(x.div_ceil(alignment))
        .ok_or_else(|| anyhow!("overflow occurred when rounding up to nearest alignment"))
}

const MAX_TRANSFER_BYTES: usize = 512 * 1024;
/// Upper bound on a single metadata slot (`header_size + tables_size`) read from a block device
/// before `tables_checksum` verification. Android `super` metadata slots are typically 64 KiB.
const MAX_METADATA_SLOT_SIZE: u32 = 1024 * 1024;

/// Reads `len` bytes from `device` starting at arbitrary byte `offset`, aligning the underlying
/// block-device transfers to `device.block_size()` and chunking reads to at most
/// `MAX_TRANSFER_BYTES` (or one device block if larger).
async fn read_device_bytes(device: &dyn Device, offset: u64, len: usize) -> Result<Vec<u8>, Error> {
    if len == 0 {
        return Ok(Vec::new());
    }
    let block_size = u64::from(device.block_size());
    ensure!(block_size > 0, "device block_size must be non-zero");
    let end =
        offset.checked_add(len as u64).ok_or_else(|| anyhow!("device read offset overflow"))?;
    ensure!(
        end <= device.size(),
        "device read [{offset}..{end}) exceeds device size {}",
        device.size()
    );

    let aligned_start = (offset / block_size) * block_size;
    let aligned_end = end
        .div_ceil(block_size)
        .checked_mul(block_size)
        .ok_or_else(|| anyhow!("aligned device read end overflow"))?;
    ensure!(
        aligned_end <= device.size(),
        "aligned device read [{aligned_start}..{aligned_end}) exceeds device size {}",
        device.size()
    );

    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|err| anyhow!("failed to allocate {len} bytes for device read: {err}"))?;
    out.resize(len, 0);

    let max_chunk_bytes = (MAX_TRANSFER_BYTES as u64 / block_size)
        .max(1)
        .checked_mul(block_size)
        .ok_or_else(|| anyhow!("device read chunk size overflow"))?;
    let chunk_buf_len = usize::try_from((aligned_end - aligned_start).min(max_chunk_bytes))
        .map_err(|_| anyhow!("aligned device read chunk length exceeds usize"))?;
    let mut buffer = device.allocate_buffer(chunk_buf_len).await;

    let mut pos = aligned_start;
    let mut out_offset = 0;
    while pos < aligned_end {
        let read_len = usize::try_from((aligned_end - pos).min(chunk_buf_len as u64))
            .map_err(|_| anyhow!("device read chunk length exceeds usize"))?;
        device.read(pos, buffer.subslice_mut(..read_len)).await?;
        let copy_start = offset.saturating_sub(pos) as usize;
        let copy_end = (end - pos).min(read_len as u64) as usize;
        let copy_len = copy_end - copy_start;
        buffer
            .subslice(copy_start..copy_end)
            .copy_to_slice(&mut out[out_offset..out_offset + copy_len]);
        out_offset += copy_len;
        pos += read_len as u64;
    }
    debug_assert_eq!(out_offset, len);
    Ok(out)
}

/// Struct to help interpret the deserialized "super" metadata region. "metadata" is an overloaded
/// term. The metadata region of "super" looks like the following:
///     +-----------------------------------+
///     | Reserved bytes                    |
///     +-----------------------------------+
///     | Geometry                          |
///     +-----------------------------------+
///     | Geometry Backup                   |
///     +-----------------------------------+
///     | Metadata                          |
///     |                                   |
///     |  * contains `metadata_slot_count` |
///     |    copies of the metadata         |
///     |                                   |
///     +-----------------------------------+
///     | Backup Metadata                   |
///     | ...                               |
///     +-----------------------------------+
/// The `Metadata` entry contains metadata for the partitions, extents, partition groups and block
/// devices. There may be multiple copies (known as "slots") of it. For example, an A/B device would
/// have 2 slots. To differentiate between the two "metadata" - the super metadata region will be
/// referred to as "SuperMetadata" and the latter metadata containing information on the partitios,
/// extents, etc. will be referred to as "Metadata".
#[derive(Debug)]
pub struct SuperMetadata {
    pub geometry: MetadataGeometry,
    pub metadata_slots: Vec<Metadata>,
}

impl SuperMetadata {
    pub async fn load_from_device(device: &dyn Device) -> Result<Self, Error> {
        let geometry = Self::load_metadata_geometry_from_device(device).await?;
        let slot_count = geometry.metadata_slot_count;

        let mut metadata_slots = Vec::new();
        for slot in 0..slot_count {
            metadata_slots.push(Metadata::load_from_device(device, &geometry, slot).await?);
        }

        Ok(Self { geometry, metadata_slots: metadata_slots })
    }

    pub fn block_size(&self) -> u32 {
        self.geometry.logical_block_size
    }

    /// Parses and validates a [`MetadataGeometry`] from the leading bytes of `bytes`.
    pub fn load_geometry_from_bytes(bytes: &[u8]) -> Result<MetadataGeometry, Error> {
        let (metadata_geometry, _) = MetadataGeometry::read_from_prefix(bytes)
            .map_err(|_| anyhow!("Failed to read metadata geometry"))?;
        metadata_geometry.validate()?;
        Ok(metadata_geometry)
    }

    fn classify_geometry_slot(
        read: Result<Vec<u8>, Error>,
        label: &str,
    ) -> Result<Option<MetadataGeometry>, Error> {
        let bytes = read.map_err(|err| anyhow!("{label} geometry read failed: {err:#}"))?;
        if bytes.starts_with(&METADATA_GEOMETRY_MAGIC.to_le_bytes()) {
            Self::load_geometry_from_bytes(&bytes).map(Some)
        } else {
            Ok(None)
        }
    }

    /// Probes `device` for Android `super` partition geometry at the primary (`4 KiB`) and backup
    /// (`8 KiB`) geometry offsets.
    ///
    /// Reads the primary and backup geometry slots independently so an unreadable primary slot
    /// still falls back to a valid backup copy.
    ///
    /// - Returns `Ok(Some(geometry))` if a valid primary or backup geometry is present.
    /// - Returns `Ok(None)` if the device is too small or both geometry slots read cleanly without
    ///   [`METADATA_GEOMETRY_MAGIC`].
    /// - Returns `Err(_)` if a geometry slot read fails (without the other slot yielding a valid
    ///   geometry) or if geometry magic is present but both copies fail validation.
    pub async fn probe_geometry_from_device(
        device: &dyn Device,
    ) -> Result<Option<MetadataGeometry>, Error> {
        if device.size() < RESERVED_AND_GEOMETRIES_SIZE {
            return Ok(None);
        }
        let geom_slot_len = METADATA_GEOMETRY_RESERVED_SIZE as usize;
        let primary_offset = PARTITION_RESERVED_BYTES as u64;
        let backup_offset = primary_offset + METADATA_GEOMETRY_RESERVED_SIZE as u64;

        let primary = Self::classify_geometry_slot(
            read_device_bytes(device, primary_offset, geom_slot_len).await,
            "primary",
        );
        if let Ok(Some(geometry)) = primary {
            return Ok(Some(geometry));
        }

        let backup = Self::classify_geometry_slot(
            read_device_bytes(device, backup_offset, geom_slot_len).await,
            "backup",
        );
        if let Ok(Some(geometry)) = backup {
            return Ok(Some(geometry));
        }

        match (primary, backup) {
            (Ok(None), Ok(None)) => Ok(None),
            (Err(p_err), Err(b_err)) => Err(anyhow!(
                "failed to load super geometry: primary ({p_err:#}); backup ({b_err:#})"
            )),
            (Err(err), Ok(None)) | (Ok(None), Err(err)) => {
                Err(anyhow!("failed to load super geometry (other copy absent): {err:#}"))
            }
            (Ok(Some(_)), _) | (_, Ok(Some(_))) => unreachable!(),
        }
    }

    // Load and validate geometry information from a block device that holds logical partitions.
    async fn load_metadata_geometry_from_device(
        device: &dyn Device,
    ) -> Result<MetadataGeometry, Error> {
        Self::probe_geometry_from_device(device)
            .await?
            .ok_or_else(|| anyhow!("No super partition metadata geometry found."))
    }
}

/// Struct to help interpret the deserialized metadata.
#[derive(Debug)]
pub struct Metadata {
    header: MetadataHeader,
    partitions: HashMap<String, MetadataPartition>,
    extents: Vec<MetadataExtent>,
    partition_groups: Vec<MetadataPartitionGroup>,
    block_devices: Vec<MetadataBlockDevice>,
}

impl Metadata {
    pub fn header(&self) -> &MetadataHeader {
        &self.header
    }

    pub fn partitions(&self) -> &HashMap<String, MetadataPartition> {
        &self.partitions
    }

    pub fn extents(&self) -> &[MetadataExtent] {
        &self.extents
    }

    pub fn partition_groups(&self) -> &[MetadataPartitionGroup] {
        &self.partition_groups
    }

    pub fn block_devices(&self) -> &[MetadataBlockDevice] {
        &self.block_devices
    }

    /// Parses and validates a [`MetadataHeader`] from the leading bytes of `bytes` (accepting both
    /// v1.0 128-byte and v1.2 256-byte headers).
    pub fn parse_header_from_bytes(bytes: &[u8]) -> Result<MetadataHeader, Error> {
        ensure!(
            bytes.len() >= METADATA_HEADER_V1_SIZE,
            "Metadata header buffer too small ({} < {METADATA_HEADER_V1_SIZE}).",
            bytes.len()
        );
        let mut hdr_buf = [0u8; std::mem::size_of::<MetadataHeader>()];
        let copy_len = bytes.len().min(hdr_buf.len());
        hdr_buf[..copy_len].copy_from_slice(&bytes[..copy_len]);
        let (mut metadata_header, _) = MetadataHeader::read_from_prefix(&hdr_buf)
            .map_err(|_| anyhow!("Failed to read metadata header"))?;
        ensure!(metadata_header.magic == METADATA_HEADER_MAGIC, "Invalid metadata header magic.");
        let required_len =
            if metadata_header.minor_version < METADATA_VERSION_FOR_EXPANDED_HEADER_MIN {
                METADATA_HEADER_V1_SIZE
            } else {
                std::mem::size_of::<MetadataHeader>()
            };
        ensure!(
            bytes.len() >= required_len,
            "Metadata buffer shorter than required header_size ({} < {required_len}).",
            bytes.len(),
        );
        // Validation will also check if the header is an older version, and if so, will zero the
        // fields in `MetadataHeader` that did not exist in the older version.
        metadata_header
            .validate()
            .map_err(|e| anyhow!("failed metadata header validation: {e}"))?;
        Ok(metadata_header)
    }

    /// Parses and validates a single metadata slot (header + SHA-256 verified tables) from `bytes`
    /// without checking physical `super` layout overlap (making it suitable for standalone image
    /// metadata blobs as well as in-band `super` slots).
    pub fn from_bytes(bytes: &[u8], geometry: &MetadataGeometry) -> Result<Self, Error> {
        let header = Self::parse_header_from_bytes(bytes)?;
        let header_and_tables_size = header
            .header_size
            .checked_add(header.tables_size)
            .ok_or_else(|| anyhow!("calculate header and tables size: arithmetic overflow"))?;
        ensure!(
            header_and_tables_size <= geometry.metadata_max_size,
            "Metadata slot size ({header_and_tables_size}) exceeds metadata_max_size ({}).",
            { geometry.metadata_max_size }
        );
        ensure!(
            header_and_tables_size <= MAX_METADATA_SLOT_SIZE,
            "Metadata slot size ({header_and_tables_size}) exceeds maximum supported size \
             ({MAX_METADATA_SLOT_SIZE})."
        );
        ensure!(
            bytes.len() >= header_and_tables_size as usize,
            "Metadata buffer too small ({} < {header_and_tables_size}).",
            bytes.len()
        );
        let tables_bytes =
            &bytes[header.header_size.try_into()?..header_and_tables_size.try_into()?];

        let computed_tables_checksum: [u8; 32] = sha2::Sha256::digest(tables_bytes).into();
        ensure!(
            computed_tables_checksum == header.tables_checksum,
            "Invalid metadata tables checksum"
        );

        let partitions: HashMap<String, MetadataPartition> =
            Self::parse_table::<MetadataPartition>(
                tables_bytes,
                header.partitions.offset,
                &header,
                &header.partitions,
            )?
            .into_iter()
            .map(|p| Ok((p.trimmed_name()?, p)))
            .collect::<Result<HashMap<_, _>, Error>>()?;
        let extents = Self::parse_table::<MetadataExtent>(
            tables_bytes,
            header.extents.offset,
            &header,
            &header.extents,
        )?;
        let partition_groups = Self::parse_table::<MetadataPartitionGroup>(
            tables_bytes,
            header.groups.offset,
            &header,
            &header.groups,
        )?;
        let block_devices = Self::parse_table::<MetadataBlockDevice>(
            tables_bytes,
            header.block_devices.offset,
            &header,
            &header.block_devices,
        )?;

        Ok(Self { header, partitions, extents, partition_groups, block_devices })
    }

    /// Caller should indicate which slot_number to read from. For example, for an A/B device, there
    /// will be two variants of metadata: "slot_a" is stored at slot 0 and "slot_b" is stored at
    /// slot 1. For devices where there slot count is 0, metadata will be stored at slot 0.
    pub async fn load_from_device(
        device: &dyn Device,
        geometry: &MetadataGeometry,
        slot_number: u32,
    ) -> Result<Self, Error> {
        ensure!(
            slot_number < geometry.metadata_slot_count,
            "Invalid slot number {slot_number} (slot count: {}).",
            { geometry.metadata_slot_count }
        );
        let mut metadata = match Self::load_metadata_from_device(
            device,
            geometry,
            geometry.get_primary_metadata_offset(slot_number)?,
        )
        .await
        {
            Ok(metadata) => metadata,
            Err(primary_err) => Self::load_metadata_from_device(
                device,
                geometry,
                geometry.get_backup_metadata_offset(slot_number)?,
            )
            .await
            .map_err(|backup_err| {
                anyhow!(
                    "failed to load metadata slot {slot_number}: primary ({primary_err:#}); \
                     backup ({backup_err:#})"
                )
            })?,
        };

        // Need to update names for slot suffix before returning metadata.
        metadata.adjust_for_slot_suffix(slot_number)?;

        // TODO(https://fxbug.dev/404952286): Check for unique partition name

        Ok(metadata)
    }

    // Returns the non-empty physical byte ranges of extents used by partitions.
    pub fn get_all_used_extents_as_byte_range(&self) -> Result<BTreeSet<SuperDeviceRange>, Error> {
        let mut used_regions = BTreeSet::new();
        for partition in self.partitions.keys() {
            let used_extents = self.extent_locations_for_partition(partition)?;
            used_regions.extend(used_extents.into_iter().flatten().filter(|r| !r.is_empty()));
        }
        Ok(used_regions)
    }

    /// Returns the raw metadata extents for a given partition in logical order.
    pub fn extents_for_partition(&self, partition_name: &str) -> Result<&[MetadataExtent], Error> {
        let partition_metadata = self
            .partitions
            .get(partition_name)
            .ok_or_else(|| anyhow!("Could not find partition with name {partition_name}"))?;
        let first_extent_index = partition_metadata.first_extent_index as usize;
        let end_extent_index = first_extent_index
            .checked_add(partition_metadata.num_extents as usize)
            .ok_or_else(|| anyhow!("failed to get extent index"))?;
        self.extents
            .get(first_extent_index..end_extent_index)
            .ok_or_else(|| anyhow!("partition extent range out of bounds"))
    }

    /// Returns the physical byte range for each extent of a given partition in logical order, or
    /// `None` for `TARGET_TYPE_ZERO` extents that have no physical backing on disk.
    pub fn extent_locations_for_partition(
        &self,
        partition_name: &str,
    ) -> Result<Vec<Option<SuperDeviceRange>>, Error> {
        self.extents_for_partition(partition_name)?
            .iter()
            .map(MetadataExtent::as_byte_range)
            .collect()
    }

    async fn load_metadata_from_device(
        device: &dyn Device,
        geometry: &MetadataGeometry,
        offset: u64,
    ) -> Result<Self, Error> {
        let header = Self::parse_metadata_header(device, offset).await?;

        let header_and_tables_size = header
            .header_size
            .checked_add(header.tables_size)
            .ok_or_else(|| anyhow!("calculate header and tables size: arithmetic overflow"))?;
        ensure!(
            header_and_tables_size <= geometry.metadata_max_size,
            "Metadata slot size ({header_and_tables_size}) exceeds metadata_max_size ({}).",
            { geometry.metadata_max_size }
        );
        ensure!(
            header_and_tables_size <= MAX_METADATA_SLOT_SIZE,
            "Metadata slot size ({header_and_tables_size}) exceeds maximum supported size \
             ({MAX_METADATA_SLOT_SIZE})."
        );

        let data = read_device_bytes(device, offset, header_and_tables_size.try_into()?).await?;
        let metadata = Self::from_bytes(&data, geometry)?;

        // Expect there to be at least one block device: "super".
        let super_device = metadata
            .block_devices
            .first()
            .ok_or_else(|| anyhow!("Metadata did not specify a super device."))?;
        let logical_partition_offset = super_device.get_first_logical_sector_in_bytes()?;
        let metadata_region = geometry.get_total_metadata_size()?;
        ensure!(
            metadata_region <= logical_partition_offset,
            "Logical partition metadata overlaps with logical partition contents."
        );

        Ok(metadata)
    }

    async fn parse_metadata_header(
        device: &dyn Device,
        offset: u64,
    ) -> Result<MetadataHeader, Error> {
        let available = device.size().saturating_sub(offset);
        let read_len = available.min(std::mem::size_of::<MetadataHeader>() as u64) as usize;
        let raw = read_device_bytes(device, offset, read_len).await?;
        Self::parse_header_from_bytes(&raw)
    }

    fn parse_table<T: ValidateTable + FromBytes + KnownLayout>(
        tables_bytes: &[u8],
        tables_offset: u32,
        metadata_header: &MetadataHeader,
        table_descriptor: &MetadataTableDescriptor,
    ) -> Result<Vec<T>, Error> {
        let mut entries = Vec::new();
        let entry_size = table_descriptor.entry_size;
        let num_entries = table_descriptor.num_entries;
        for index in 0..num_entries {
            let read_so_far = index
                .checked_mul(entry_size)
                .ok_or_else(|| anyhow!("calculate bytes read so far: arithmetic overflow"))?;
            let offset = tables_offset
                .checked_add(read_so_far)
                .ok_or_else(|| anyhow!("calculate table bytes offset: arithmetic overflow"))?;
            let (entry, _remainder) = T::read_from_prefix(&tables_bytes[offset.try_into()?..])
                .map_err(|e| anyhow!("Failed to read table: {e}"))?;
            entry.validate(metadata_header)?;
            entries.push(entry);
        }
        Ok(entries)
    }

    fn adjust_for_slot_suffix(&mut self, slot_number: u32) -> Result<(), Error> {
        let old_partition_names: Vec<String> =
            self.partitions.iter().map(|(k, _v)| k.clone()).collect();
        for old_partition_name in old_partition_names {
            // Unwrapping here should be fine as we know that the map contains this key.
            let mut partition_metadata = self.partitions.remove(&old_partition_name).unwrap();
            partition_metadata.adjust_for_slot_suffix(slot_number)?;
            partition_metadata.validate(&self.header)?;
            self.partitions
                .insert(partition_metadata.trimmed_name().unwrap(), partition_metadata.clone());
        }

        for block_device in &mut self.block_devices {
            block_device.adjust_for_slot_suffix(slot_number)?;
        }

        for partition_group in &mut self.partition_groups {
            partition_group.adjust_for_slot_suffix(slot_number)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use crate::format::{
        BlockDeviceFlags, METADATA_GEOMETRY_MAGIC, METADATA_HEADER_MAGIC, METADATA_MAJOR_VERSION,
        METADATA_VERSION_FOR_EXPANDED_HEADER_MIN, MetadataHeaderFlags, PartitionAttributes,
        PartitionGroupFlags, RESERVED_AND_GEOMETRIES_SIZE, SECTOR_SIZE, TARGET_TYPE_LINEAR,
    };

    use super::*;
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use storage_device::buffer_allocator::{BufferAllocator, BufferSource};
    use storage_device::fake_device::{FakeDevice, Op};
    use storage_units::BlockSize;
    use zerocopy::IntoBytes;

    const BLOCK_SIZE: u32 = 4096;
    const IMAGE_PATH: &str = "/pkg/data/simple_super.img.zstd";
    const IMAGE_METADATA_MAX_SIZE: u32 = 4096;

    fn open_image(path: &Path) -> Arc<FakeDevice> {
        // If image changes at the file path, need to update the `verify_*` functions below that
        // verifies the parser and the test const `IMAGE_METADATA_MAX_SIZE`.
        let file = std::fs::File::open(path).expect("open file failed");
        let image = zstd::Decoder::new(file).expect("decompress image failed");
        Arc::new(
            FakeDevice::from_image(image, BLOCK_SIZE).expect("create fake block device failed"),
        )
    }

    // Verify metadata geometry against the image at `IMAGE_PATH`.
    fn verify_geometry(geometry: &MetadataGeometry) -> Result<(), Error> {
        let max_size = geometry.metadata_max_size;
        let metadata_slot_count = geometry.metadata_slot_count;
        assert_eq!(max_size, IMAGE_METADATA_MAX_SIZE);
        assert_eq!(metadata_slot_count, 2);
        Ok(())
    }

    // Verify metadata header against the image at `IMAGE_PATH`.
    fn verify_header(metadata: &Metadata) -> Result<(), Error> {
        let header = metadata.header;
        let num_partition_entries = header.partitions.num_entries;
        let num_extent_entries = header.extents.num_entries;
        let flags = header.flags;
        assert_eq!(num_partition_entries, 2);
        assert_eq!(num_extent_entries, 2);
        assert!(flags.contains(MetadataHeaderFlags::VIRTUAL_AB_DEVICE));
        Ok(())
    }

    // Verify metadata partitions table against the image at `IMAGE_PATH`.
    fn verify_partitions_table(metadata: &Metadata, slot_number: usize) -> Result<(), Error> {
        let mut partitions = metadata.partitions.clone();
        let expected_partitions = match slot_number {
            0 => ["system_a".to_string(), "system_ext_a".to_string()],
            1 => ["system_b".to_string(), "system_ext_b".to_string()],
            _ => return Err(anyhow!("unexpected slot number: should be 0 or 1")),
        };
        for expected_partition in expected_partitions {
            let (name, partition_metadata) = partitions
                .remove_entry(&expected_partition)
                .ok_or_else(|| anyhow!("could not find {expected_partition}"))?;
            let attributes = partition_metadata.attributes;
            assert_eq!(attributes, PartitionAttributes::READONLY);
            // The slot suffix flag should be removed after parsing Metadata.
            let attributes = partition_metadata.attributes;
            assert!(!attributes.contains(PartitionAttributes::SLOT_SUFFIXED));
            // Check partition extent information
            let system_partition_extent_index = partition_metadata.first_extent_index;
            let extent_locations = metadata.extent_locations_for_partition(&name)?;
            if !name.contains("ext") {
                assert_eq!(system_partition_extent_index, 0);
                assert_eq!(extent_locations, [Some(SuperDeviceRange(1048576..1056768))]);
            } else {
                assert_eq!(system_partition_extent_index, 1);
                assert_eq!(extent_locations, [Some(SuperDeviceRange(2097152..2101248))]);
            }
            let system_partition_num_extents = partition_metadata.num_extents;
            assert_eq!(system_partition_num_extents, 1);
        }
        Ok(())
    }

    // Verify metadata extents table against the image at `IMAGE_PATH`.
    fn verify_extents_table(metadata: &Metadata) -> Result<(), Error> {
        // The simple super image has a "system" partition of size 8192 bytes. This extent entry
        // refers to the extent used by that partition.
        let num_sectors = metadata.extents[0].num_sectors;
        assert_eq!(num_sectors * SECTOR_SIZE as u64, 8192);

        // The simple super image has a "system_ext" partition of size 4096 bytes. This extent entry
        // refers to the extent used by that partition.
        let num_sectors = metadata.extents[1].num_sectors;
        assert_eq!(num_sectors * SECTOR_SIZE as u64, 4096);
        Ok(())
    }

    // Verify metadata partition groups table against the image at `IMAGE_PATH`.
    fn verify_partition_groups_table(metadata: &Metadata, slot_numer: usize) -> Result<(), Error> {
        // Expect to see two groups, "default" of unlimited maximum size and "example" of size 0.
        assert_eq!(metadata.partition_groups.len(), 2);

        // The default group does not have a slot suffix applied.
        let default_group = metadata.partition_groups[0];
        let name = String::from_utf8(default_group.name.to_vec())
            .expect("failed to convert partition group name to string");
        assert_eq!(name.trim_end_matches(|c| c == '\0'), "default".to_string());
        let maximum_size = default_group.maximum_size;
        assert_eq!(maximum_size, 0);

        let group = metadata.partition_groups[1];
        let name = String::from_utf8(group.name.to_vec())
            .expect("failed to convert partition group name to string");
        let expected_name = match slot_numer {
            0 => "example_a".to_string(),
            1 => "example_b".to_string(),
            _ => return Err(anyhow!("unexpected slot number: should be 0 or 1")),
        };
        assert_eq!(name.trim_end_matches(|c| c == '\0'), expected_name);
        let maximum_size = group.maximum_size;
        assert_eq!(maximum_size, 0);

        // The slot suffix flag should be removed after parsing Metadata.
        let group_flag = group.flags;
        assert!(!group_flag.contains(PartitionGroupFlags::SLOT_SUFFIXED));
        Ok(())
    }

    // Verify metadata block devices table against the image at `IMAGE_PATH`.
    fn verify_block_devices_table(metadata: &Metadata, slot_number: usize) -> Result<(), Error> {
        let block_devices = &metadata.block_devices;
        let partition_name = String::from_utf8(block_devices[0].partition_name.to_vec())
            .expect("failed to convert partition entry name to string");
        let expected_name = match slot_number {
            0 => "super_a".to_string(),
            1 => "super_b".to_string(),
            _ => return Err(anyhow!("unexpected slot number: should be 0 or 1")),
        };
        assert_eq!(partition_name.trim_end_matches(|c| c == '\0'), expected_name);
        let device_size = block_devices[0].size;
        assert_eq!(device_size, 4194304);
        let flag = block_devices[0].flags;
        assert!(!flag.contains(BlockDeviceFlags::SLOT_SUFFIXED));
        assert_eq!(block_devices[0].get_first_logical_sector_in_bytes()?, 1048576);
        Ok(())
    }

    fn verify_metadata(super_metadata: &SuperMetadata, slot_number: usize) -> Result<(), Error> {
        verify_geometry(&super_metadata.geometry).expect("incorrect geometry");
        let metadata_slot = &super_metadata.metadata_slots[slot_number];
        verify_header(metadata_slot).expect("incorrect header");
        verify_partitions_table(metadata_slot, slot_number).expect("incorrect partitions table");
        verify_extents_table(metadata_slot).expect("incorrect extents table");
        verify_partition_groups_table(metadata_slot, slot_number)
            .expect("incorrect partition groups table");
        verify_block_devices_table(metadata_slot, slot_number)
            .expect("incorrect block devices table");
        Ok(())
    }

    #[fuchsia::test]
    async fn test_loading_super_metadata() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        let super_metadata = SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect("failed to load super metadata");

        verify_metadata(&super_metadata, 0).expect("incorrect metadata");
        device.close().await.expect("failed to close device");
    }

    #[fuchsia::test]
    async fn test_loading_super_metadata_with_invalid_primary_geometry() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        // Corrupt the primary geometry bytes.
        {
            let offset =
                round_up_to_alignment(PARTITION_RESERVED_BYTES as u64, device.block_size() as u64)
                    .expect("failed to round to nearest block");
            let buf_len = round_up_to_alignment(
                METADATA_GEOMETRY_RESERVED_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            let mut buf = device.allocate_buffer(buf_len as usize).await;
            buf.fill(0xaa);
            device.write(offset, buf.as_ref()).await.expect("failed to write to device");
        }

        // Super metadata should still be able to loaded using the backup copy.
        let super_metadata = SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect("failed to load super metadata");
        verify_metadata(&super_metadata, 0).expect("incorrect metadata");
        device.close().await.expect("failed to close device");
    }

    #[fuchsia::test]
    async fn test_loading_super_metadata_with_invalid_primary_and_backup_geometry() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        // Corrupt the primary and backup geometry bytes.
        {
            let offset =
                round_up_to_alignment(PARTITION_RESERVED_BYTES as u64, device.block_size() as u64)
                    .expect("failed to round to nearest block");
            let buf_len = round_up_to_alignment(
                2 * METADATA_GEOMETRY_RESERVED_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            let mut buf = device.allocate_buffer(buf_len as usize).await;
            buf.fill(0xaa);
            device.write(offset, buf.as_ref()).await.expect("failed to write to device");
        }

        SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect_err("passed loading super metadata unexpectedly");
        device.close().await.expect("failed to close device");
    }

    #[fuchsia::test]
    async fn test_loading_metadata_slot_with_invalid_slot_number() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        let super_metadata = SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect("failed to load super metadata");
        let geometry = super_metadata.geometry;

        // This image has 2 metadata slots. Should not be able to read from a fifth slot.
        Metadata::load_from_device(device.as_ref(), &geometry, 5)
            .await
            .expect_err("passed loading metadata unexpectedly");
        device.close().await.expect("failed to close device");
    }

    #[fuchsia::test]
    async fn test_loading_super_metadata_with_invalid_primary_metadata() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        // Corrupt only the primary metadata bytes of both slots.
        {
            let offset = round_up_to_alignment(
                RESERVED_AND_GEOMETRIES_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            // The size of each metadata slots is `IMAGE_METADATA_MAX_SIZE`.
            let buf_len = round_up_to_alignment(
                2 * IMAGE_METADATA_MAX_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            let mut buf = device.allocate_buffer(buf_len as usize).await;
            buf.fill(0xaa);
            device.write(offset, buf.as_ref()).await.expect("failed to write to device");
        }

        let super_metadata = SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect("failed to load super metadata");
        verify_metadata(&super_metadata, 0).expect("incorrect metadata");
        verify_metadata(&super_metadata, 1).expect("incorrect metadata");
    }

    #[fuchsia::test]
    async fn test_loading_super_metadata_with_invalid_primary_and_backup_metadata() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));

        // Corrupt both the primary and backup metadata bytes.
        {
            let offset = round_up_to_alignment(
                RESERVED_AND_GEOMETRIES_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            let buf_len = round_up_to_alignment(
                4 * IMAGE_METADATA_MAX_SIZE as u64,
                device.block_size() as u64,
            )
            .expect("failed to round to nearest block");
            let mut buf = device.allocate_buffer(buf_len as usize).await;
            buf.fill(0xaa);
            device.write(offset, buf.as_ref()).await.expect("failed to write to device");
        }

        SuperMetadata::load_from_device(device.as_ref())
            .await
            .expect_err("passed loading super metadata unexpectedly");
        device.close().await.expect("failed to close device");
    }

    fn make_valid_geometry(slot_count: u32) -> MetadataGeometry {
        let mut geom = MetadataGeometry {
            magic: METADATA_GEOMETRY_MAGIC,
            struct_size: std::mem::size_of::<MetadataGeometry>() as u32,
            checksum: [0; 32],
            metadata_max_size: 4096,
            metadata_slot_count: slot_count,
            logical_block_size: 4096,
        };
        geom.checksum = geom.compute_checksum();
        geom
    }

    fn make_reordered_v1_2_slot_blob(first_logical_sector: u64) -> (MetadataHeader, Vec<u8>) {
        let mut bdev_name = [0u8; 36];
        bdev_name[..5].copy_from_slice(b"super");
        let bdev = MetadataBlockDevice {
            first_logical_sector,
            alignment: 4096,
            alignment_offset: 0,
            size: 1024 * 1024,
            partition_name: bdev_name,
            flags: BlockDeviceFlags::empty(),
        };
        let mut grp_name = [0u8; 36];
        grp_name[..7].copy_from_slice(b"default");
        let grp = MetadataPartitionGroup {
            name: grp_name,
            flags: PartitionGroupFlags::empty(),
            maximum_size: 0,
        };
        let mut part_name = [0u8; 36];
        part_name[..4].copy_from_slice(b"part");
        let part = MetadataPartition {
            name: part_name,
            attributes: PartitionAttributes::READONLY,
            first_extent_index: 0,
            num_extents: 1,
            group_index: 0,
        };
        let ext = MetadataExtent {
            num_sectors: 8,
            target_type: TARGET_TYPE_LINEAR,
            target_data: first_logical_sector.max(16),
            target_source: 0,
        };
        let mut tables = Vec::new();
        let b_off = tables.len() as u32;
        tables.extend_from_slice(bdev.as_bytes());
        let g_off = tables.len() as u32;
        tables.extend_from_slice(grp.as_bytes());
        let e_off = tables.len() as u32;
        tables.extend_from_slice(ext.as_bytes());
        let p_off = tables.len() as u32;
        tables.extend_from_slice(part.as_bytes());

        let mut hdr = MetadataHeader {
            magic: METADATA_HEADER_MAGIC,
            major_version: METADATA_MAJOR_VERSION,
            minor_version: METADATA_VERSION_FOR_EXPANDED_HEADER_MIN,
            header_size: std::mem::size_of::<MetadataHeader>() as u32,
            header_checksum: [0; 32],
            tables_size: tables.len() as u32,
            tables_checksum: sha2::Sha256::digest(&tables).into(),
            partitions: MetadataTableDescriptor {
                offset: p_off,
                num_entries: 1,
                entry_size: std::mem::size_of::<MetadataPartition>() as u32,
            },
            extents: MetadataTableDescriptor {
                offset: e_off,
                num_entries: 1,
                entry_size: std::mem::size_of::<MetadataExtent>() as u32,
            },
            groups: MetadataTableDescriptor {
                offset: g_off,
                num_entries: 1,
                entry_size: std::mem::size_of::<MetadataPartitionGroup>() as u32,
            },
            block_devices: MetadataTableDescriptor {
                offset: b_off,
                num_entries: 1,
                entry_size: std::mem::size_of::<MetadataBlockDevice>() as u32,
            },
            flags: MetadataHeaderFlags::empty(),
            reserved: [0; 124],
        };
        hdr.header_checksum = hdr.compute_checksum();
        let mut blob = Vec::new();
        blob.extend_from_slice(hdr.as_bytes());
        blob.extend_from_slice(&tables);
        (hdr, blob)
    }

    #[fuchsia::test]
    async fn test_from_bytes_v1_0_standalone() {
        let geom = make_valid_geometry(1);
        let parsed_geom = SuperMetadata::load_geometry_from_bytes(geom.as_bytes()).unwrap();
        let parsed_max_size = parsed_geom.metadata_max_size;
        assert_eq!(parsed_max_size, 4096);

        // Standalone v1.0 (128-byte) metadata with first_logical_sector = 0 and empty trailing
        // tables at offset == tables_size.
        let mut bdev_name = [0u8; 36];
        bdev_name[..8].copy_from_slice(b"userdata");
        let bdev = MetadataBlockDevice {
            first_logical_sector: 0,
            alignment: 4096,
            alignment_offset: 0,
            size: 1024 * 1024,
            partition_name: bdev_name,
            flags: BlockDeviceFlags::empty(),
        };
        let tables = bdev.as_bytes().to_vec();
        let trailing_offset = tables.len() as u32;

        let mut hdr_v1 = MetadataHeader {
            magic: METADATA_HEADER_MAGIC,
            major_version: METADATA_MAJOR_VERSION,
            minor_version: 0,
            header_size: METADATA_HEADER_V1_SIZE as u32,
            header_checksum: [0; 32],
            tables_size: tables.len() as u32,
            tables_checksum: sha2::Sha256::digest(&tables).into(),
            partitions: MetadataTableDescriptor {
                offset: trailing_offset,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataPartition>() as u32,
            },
            extents: MetadataTableDescriptor {
                offset: trailing_offset,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataExtent>() as u32,
            },
            groups: MetadataTableDescriptor {
                offset: trailing_offset,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataPartitionGroup>() as u32,
            },
            block_devices: MetadataTableDescriptor {
                offset: 0,
                num_entries: 1,
                entry_size: std::mem::size_of::<MetadataBlockDevice>() as u32,
            },
            flags: MetadataHeaderFlags::empty(),
            reserved: [0; 124],
        };
        hdr_v1.header_checksum = hdr_v1.compute_checksum();

        let mut v1_blob = Vec::new();
        v1_blob.extend_from_slice(&hdr_v1.as_bytes()[..METADATA_HEADER_V1_SIZE]);
        v1_blob.extend_from_slice(&tables);

        let parsed = Metadata::from_bytes(&v1_blob, &parsed_geom).expect("parse v1.0 standalone");
        assert_eq!(parsed.block_devices().len(), 1);
        assert_eq!(parsed.block_devices()[0].trimmed_name().unwrap(), "userdata");
        assert!(parsed.partitions().is_empty());
        assert!(parsed.extents().is_empty());
        assert!(parsed.partition_groups().is_empty());
    }

    #[fuchsia::test]
    async fn test_from_bytes_v1_2_reordered_descriptors() {
        let geom = make_valid_geometry(1);
        let (_, v2_blob) = make_reordered_v1_2_slot_blob(0);

        let parsed = Metadata::from_bytes(&v2_blob, &geom).expect("parse v1.2 reordered");
        assert!(parsed.partitions().contains_key("part"));
        assert_eq!(parsed.extents().len(), 1);
        assert_eq!(parsed.partition_groups().len(), 1);
        assert_eq!(parsed.partition_groups()[0].trimmed_name().unwrap(), "default");
        assert_eq!(parsed.block_devices()[0].trimmed_name().unwrap(), "super");
    }

    #[fuchsia::test]
    async fn test_from_bytes_validation_errors() {
        let geom = make_valid_geometry(1);
        let (hdr_v2, v2_blob) = make_reordered_v1_2_slot_blob(0);

        // Short v1.2 header buffer reports required header_size rather than checksum failure.
        let err = Metadata::parse_header_from_bytes(&v2_blob[..METADATA_HEADER_V1_SIZE])
            .expect_err("short v1.2 header must fail");
        assert!(err.to_string().contains("shorter than required header_size"), "got: {err:#}");

        // Out-of-bounds table descriptor (offset + size > tables_size) must be rejected.
        let mut bad_hdr = hdr_v2;
        bad_hdr.extents = MetadataTableDescriptor {
            offset: hdr_v2.tables_size.saturating_sub(8),
            num_entries: 1,
            entry_size: std::mem::size_of::<MetadataExtent>() as u32,
        };
        bad_hdr.header_checksum = bad_hdr.compute_checksum();
        let mut bad_blob = Vec::new();
        bad_blob.extend_from_slice(bad_hdr.as_bytes());
        bad_blob.extend_from_slice(&v2_blob[std::mem::size_of::<MetadataHeader>()..]);
        let err = Metadata::from_bytes(&bad_blob, &geom).expect_err("oob descriptor must fail");
        assert!(err.to_string().contains("Invalid table bounds"), "got: {err:#}");

        // Valid tables checksum, but header_size + tables_size > metadata_max_size must fail
        // specifically on the slot size check.
        let mut small_geom = geom;
        small_geom.metadata_max_size = SECTOR_SIZE;
        small_geom.checksum = small_geom.compute_checksum();
        let mut oversized_tables = v2_blob[std::mem::size_of::<MetadataHeader>()..].to_vec();
        oversized_tables.resize(SECTOR_SIZE as usize, 0);
        let mut oversized_hdr = hdr_v2;
        oversized_hdr.tables_size = oversized_tables.len() as u32;
        oversized_hdr.tables_checksum = sha2::Sha256::digest(&oversized_tables).into();
        oversized_hdr.header_checksum = oversized_hdr.compute_checksum();
        let mut oversized_blob = Vec::new();
        oversized_blob.extend_from_slice(oversized_hdr.as_bytes());
        oversized_blob.extend_from_slice(&oversized_tables);
        let err =
            Metadata::from_bytes(&oversized_blob, &small_geom).expect_err("oversized must fail");
        assert!(err.to_string().contains("exceeds metadata_max_size"), "got: {err:#}");

        // Truncated buffer must be rejected.
        let err = Metadata::from_bytes(&v2_blob[..v2_blob.len() - 1], &geom)
            .expect_err("truncated buffer must fail");
        assert!(err.to_string().contains("buffer too small"), "got: {err:#}");
    }

    #[fuchsia::test]
    async fn test_probe_geometry_from_device() {
        // Too-small device returns Ok(None).
        let tiny = FakeDevice::new(2, 4096);
        assert!(SuperMetadata::probe_geometry_from_device(&tiny).await.unwrap().is_none());

        // Blank device with no geometry magic returns Ok(None).
        let blank = FakeDevice::new(16, 4096);
        assert!(SuperMetadata::probe_geometry_from_device(&blank).await.unwrap().is_none());

        // Valid primary geometry returns Ok(Some(geom)).
        let geom = make_valid_geometry(2);
        let dev = FakeDevice::new(16, 4096);
        let mut buf = dev.allocate_buffer(4096).await;
        buf.fill(0);
        buf.subslice_mut(..geom.as_bytes().len()).copy_from_slice(geom.as_bytes());
        dev.write(PARTITION_RESERVED_BYTES as u64, buf.as_ref()).await.unwrap();
        let probed = SuperMetadata::probe_geometry_from_device(&dev).await.unwrap().unwrap();
        assert_eq!(probed.as_bytes(), geom.as_bytes());

        // Corrupt primary WITH magic and valid backup falls back to backup.
        let mut bad_geom = geom;
        bad_geom.checksum[0] ^= 0xff;
        buf.fill(0);
        buf.subslice_mut(..bad_geom.as_bytes().len()).copy_from_slice(bad_geom.as_bytes());
        dev.write(PARTITION_RESERVED_BYTES as u64, buf.as_ref()).await.unwrap();
        buf.fill(0);
        buf.subslice_mut(..geom.as_bytes().len()).copy_from_slice(geom.as_bytes());
        dev.write(
            PARTITION_RESERVED_BYTES as u64 + METADATA_GEOMETRY_RESERVED_SIZE as u64,
            buf.as_ref(),
        )
        .await
        .unwrap();
        let probed = SuperMetadata::probe_geometry_from_device(&dev).await.unwrap().unwrap();
        assert_eq!(probed.as_bytes(), geom.as_bytes());

        // Corrupt primary WITH magic and blank backup returns Err (never Ok(None)).
        buf.fill(0);
        dev.write(
            PARTITION_RESERVED_BYTES as u64 + METADATA_GEOMETRY_RESERVED_SIZE as u64,
            buf.as_ref(),
        )
        .await
        .unwrap();
        assert!(SuperMetadata::probe_geometry_from_device(&dev).await.is_err());

        // Block size larger than 4 KiB (8 KiB): primary geometry at offset 4096 must still be
        // read from byte 4096 (not rounded up to 8192).
        let large_bs = FakeDevice::new(8, 8192);
        let mut block0 = large_bs.allocate_buffer(8192).await;
        block0.fill(0);
        block0.subslice_mut(4096..4096 + geom.as_bytes().len()).copy_from_slice(geom.as_bytes());
        large_bs.write(0, block0.as_ref()).await.unwrap();
        let probed = SuperMetadata::probe_geometry_from_device(&large_bs).await.unwrap().unwrap();
        assert_eq!(probed.as_bytes(), geom.as_bytes());
    }

    #[fuchsia::test]
    async fn test_probe_geometry_primary_io_error_fallback_and_failure() {
        let geom = make_valid_geometry(2);

        // Primary read I/O error with a valid backup geometry falls back to backup.
        let mut dev = FakeDevice::new(16, 4096);
        let mut buf = dev.allocate_buffer(4096).await;
        buf.fill(0);
        buf.subslice_mut(..geom.as_bytes().len()).copy_from_slice(geom.as_bytes());
        dev.write(
            PARTITION_RESERVED_BYTES as u64 + METADATA_GEOMETRY_RESERVED_SIZE as u64,
            buf.as_ref(),
        )
        .await
        .unwrap();
        drop(buf);
        let read_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = read_calls.clone();
        dev.set_op_callback(move |op| {
            if matches!(op, Op::Read) && calls_clone.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(anyhow!("simulated primary geometry I/O error"));
            }
            Ok(())
        });
        let probed = SuperMetadata::probe_geometry_from_device(&dev).await.unwrap().unwrap();
        assert_eq!(probed.as_bytes(), geom.as_bytes());
        assert_eq!(read_calls.load(Ordering::Relaxed), 2);

        // Primary read I/O error with a blank backup must return Err (never Ok(None)).
        let mut blank_dev = FakeDevice::new(16, 4096);
        let read_calls = Arc::new(AtomicUsize::new(0));
        let calls_clone = read_calls.clone();
        blank_dev.set_op_callback(move |op| {
            if matches!(op, Op::Read) && calls_clone.fetch_add(1, Ordering::Relaxed) == 0 {
                return Err(anyhow!("simulated primary geometry I/O error"));
            }
            Ok(())
        });
        assert!(SuperMetadata::probe_geometry_from_device(&blank_dev).await.is_err());
    }

    #[fuchsia::test]
    async fn test_load_from_device_unaligned_8k_blocks_and_slot_bounds() {
        // With 8 KiB device blocks, primary geometry (offset 4096) and primary slot 0 metadata
        // (offset 12288) are both unaligned to the device block size.
        let geom = make_valid_geometry(1);
        let total_meta_bytes = geom.get_total_metadata_size().unwrap();
        let first_logical_sector = total_meta_bytes.div_ceil(SECTOR_SIZE as u64);
        let (_, slot0_blob) = make_reordered_v1_2_slot_blob(first_logical_sector);

        let mut image = vec![0u8; 8 * 8192];
        let geom_off = PARTITION_RESERVED_BYTES as usize;
        image[geom_off..geom_off + geom.as_bytes().len()].copy_from_slice(geom.as_bytes());
        let slot0_off = geom.get_primary_metadata_offset(0).unwrap() as usize;
        assert_ne!(slot0_off % 8192, 0);
        image[slot0_off..slot0_off + slot0_blob.len()].copy_from_slice(&slot0_blob);

        let dev = FakeDevice::from_vec(image, 8192);
        let loaded = SuperMetadata::load_from_device(&dev).await.expect("load on 8 KiB device");
        assert_eq!(loaded.metadata_slots.len(), 1);
        assert!(loaded.metadata_slots[0].partitions().contains_key("part"));

        // Out-of-range slot_number must fail immediately on the slot bounds check.
        let err = Metadata::load_from_device(&dev, &geom, 1)
            .await
            .expect_err("slot_number >= metadata_slot_count must fail");
        assert!(err.to_string().contains("Invalid slot number"), "got: {err:#}");
    }

    #[fuchsia::test]
    async fn test_read_device_bytes_chunked_and_oversized_slot_rejected() {
        // Use a transfer allocator strictly smaller than the slot being read to prove
        // `read_device_bytes` chunks transfers instead of panicking in `BufferAllocator`.
        let allocator = Arc::new(BufferAllocator::new(
            BlockSize::new(512).unwrap(),
            BufferSource::new(MAX_TRANSFER_BYTES),
        ));
        let dev = FakeDevice::with_allocator(8 * 1024 * 1024 / 4096, 4096, allocator);

        // Multi-chunk unaligned read spanning more than `MAX_TRANSFER_BYTES`.
        let payload_len = MAX_TRANSFER_BYTES + 12345;
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        let unaligned_offset = 500u64;
        dev.write_bytes(unaligned_offset, &payload);
        let read_back = read_device_bytes(&dev, unaligned_offset, payload_len)
            .await
            .expect("chunked unaligned read should succeed");
        assert_eq!(read_back, payload);

        // A metadata slot claiming `header_size + tables_size > MAX_METADATA_SLOT_SIZE` must be
        // rejected cleanly before reading/allocating the oversized slot.
        let oversized_max = MAX_METADATA_SLOT_SIZE + 1024 * 1024;
        let mut geom = MetadataGeometry {
            magic: METADATA_GEOMETRY_MAGIC,
            struct_size: std::mem::size_of::<MetadataGeometry>() as u32,
            checksum: [0; 32],
            metadata_max_size: oversized_max,
            metadata_slot_count: 1,
            logical_block_size: 4096,
        };
        geom.checksum = geom.compute_checksum();

        let mut hdr = MetadataHeader {
            magic: METADATA_HEADER_MAGIC,
            major_version: METADATA_MAJOR_VERSION,
            minor_version: METADATA_VERSION_FOR_EXPANDED_HEADER_MIN,
            header_size: std::mem::size_of::<MetadataHeader>() as u32,
            header_checksum: [0; 32],
            tables_size: MAX_METADATA_SLOT_SIZE,
            tables_checksum: [0; 32],
            partitions: MetadataTableDescriptor {
                offset: 0,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataPartition>() as u32,
            },
            extents: MetadataTableDescriptor {
                offset: 0,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataExtent>() as u32,
            },
            groups: MetadataTableDescriptor {
                offset: 0,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataPartitionGroup>() as u32,
            },
            block_devices: MetadataTableDescriptor {
                offset: 0,
                num_entries: 0,
                entry_size: std::mem::size_of::<MetadataBlockDevice>() as u32,
            },
            flags: MetadataHeaderFlags::empty(),
            reserved: [0; 124],
        };
        hdr.header_checksum = hdr.compute_checksum();

        dev.write_bytes(PARTITION_RESERVED_BYTES as u64, geom.as_bytes());
        let slot0_off = geom.get_primary_metadata_offset(0).unwrap();
        dev.write_bytes(slot0_off, hdr.as_bytes());

        let err = SuperMetadata::load_from_device(&dev)
            .await
            .expect_err("oversized metadata slot must be rejected");
        assert!(err.to_string().contains("exceeds maximum supported size"), "got: {err:#}");
    }
}
