// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

pub mod format;
pub mod metadata;

use crate::metadata::{SuperDeviceRange, SuperMetadata, round_up_to_alignment};
use anyhow::{Error, anyhow, bail, ensure};
use async_trait::async_trait;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::sync::Arc;
use storage_device::buffer::{BufferRef, MutableBufferRef};
use storage_device::buffer_allocator::BufferFuture;
use storage_device::{Device, ReadOptions, WriteOptions};

/// Struct to help interpret the deserialized "super" image.
pub struct SuperParser {
    super_metadata: SuperMetadata,
    metadata_used_regions: BTreeSet<SuperDeviceRange>,
    device: Arc<dyn Device>,
}

impl SuperParser {
    pub async fn new(device: Arc<dyn Device>) -> Result<Self, Error> {
        let super_metadata = SuperMetadata::load_from_device(device.as_ref()).await?;

        let mut metadata_used_regions = BTreeSet::new();
        metadata_used_regions.insert(SuperDeviceRange(
            format::PARTITION_RESERVED_BYTES as u64..format::RESERVED_AND_GEOMETRIES_SIZE,
        ));

        for (i, metadata_slot) in super_metadata.metadata_slots.iter().enumerate() {
            let size = metadata_slot.header().header_size as u64
                + metadata_slot.header().tables_size as u64;
            let aligned_size = round_up_to_alignment(size, device.block_size() as u64)?;

            let primary_offset = super_metadata.geometry.get_primary_metadata_offset(i as u32)?;
            let primary_end = primary_offset
                .checked_add(aligned_size)
                .ok_or_else(|| anyhow!("primary metadata region end overflow"))?;
            metadata_used_regions.insert(SuperDeviceRange(primary_offset..primary_end));

            let backup_offset = super_metadata.geometry.get_backup_metadata_offset(i as u32)?;
            let backup_end = backup_offset
                .checked_add(aligned_size)
                .ok_or_else(|| anyhow!("backup metadata region end overflow"))?;
            metadata_used_regions.insert(SuperDeviceRange(backup_offset..backup_end));
        }

        Ok(Self {
            super_metadata,
            metadata_used_regions: into_merged_regions(metadata_used_regions),
            device: device.clone(),
        })
    }

    pub fn super_metadata(&self) -> &SuperMetadata {
        &self.super_metadata
    }

    /// Returns a vector of the used metadata regions in-order, as a half-open Range(start..end).
    pub fn metadata_used_regions_in_bytes(&self) -> Vec<Range<u64>> {
        self.metadata_used_regions.iter().map(|r| (**r).clone()).collect()
    }

    /// Returns a vector of the non-empty physical partition regions in-order, as a half-open
    /// `Range(start..end)`. Only non-empty `TARGET_TYPE_LINEAR` extents are included;
    /// `TARGET_TYPE_ZERO` extents (which have no physical backing on disk) and zero-length linear
    /// extents are omitted.
    pub fn partition_used_regions_in_bytes(&self) -> Result<Vec<Range<u64>>, Error> {
        let mut partition_used_regions = BTreeSet::new();
        for metadata_slot in &self.super_metadata.metadata_slots {
            partition_used_regions.append(&mut metadata_slot.get_all_used_extents_as_byte_range()?);
        }
        Ok(into_merged_regions(partition_used_regions).into_iter().map(|r| r.into()).collect())
    }

    /// Get a partition within super. Must specify the name of the sub-partition and which slot from
    /// super to read from.
    pub fn get_sub_partition(
        &self,
        name: &str,
        slot_index: usize,
    ) -> Result<SuperPartitionDevice, Error> {
        let metadata_slot = self
            .super_metadata
            .metadata_slots
            .get(slot_index)
            .ok_or_else(|| anyhow!("Invalid metadata slot index {slot_index}"))?;
        let extents = metadata_slot.extents_for_partition(name)?;
        ensure!(
            self.block_size() % self.device.block_size() == 0,
            "block size ({}) must be a multiple of device block size ({}).",
            self.block_size(),
            self.device.block_size(),
        );
        SuperPartitionDevice::from_metadata_extents(self.device.clone(), extents)
    }

    fn block_size(&self) -> u32 {
        self.super_metadata.block_size()
    }
}

fn into_merged_regions(mut regions: BTreeSet<SuperDeviceRange>) -> BTreeSet<SuperDeviceRange> {
    let mut merged_used_regions = BTreeSet::new();
    // BTreeSet will pop the regions in order (the ranges are sorted by the start of the range
    // first followed by the end).
    let mut current = regions.pop_first();
    if let Some(current_region) = &mut current {
        while let Some(next_region) = regions.pop_first() {
            if (*next_region).start > (*current_region).end {
                // This region is disjoint and it comes after `current_region`.
                merged_used_regions.insert(current_region.clone());
                *current_region = next_region;
            } else {
                // There is an overlap of regions - the start of this region is within the
                // current region. Update the end if needed.
                if (*next_region).end > (*current_region).end {
                    (*current_region).end = (*next_region).end;
                }
            }
        }
        // Insert the remaining region.
        merged_used_regions.insert(current_region.clone());
    }
    merged_used_regions
}

enum LogicalExtent {
    Linear(SuperDeviceRange),
    Zero(u64),
}

#[derive(Clone)]
pub struct SuperPartitionDevice {
    device: Arc<dyn Device>,
    // Stores mapping of the (inclusive) end of the logical range to the physical range (which is
    // a half-open bounded range. So for `x` in the range (start..end), start <= x < end).
    // Logical gaps (and trailing bytes up to `logical_size_in_bytes`) represent `TARGET_TYPE_ZERO`
    // extents and read back as zeroes.
    extents_map: BTreeMap<u64, SuperDeviceRange>,
    logical_size_in_bytes: u64,
    partition_size_in_bytes: u64,
}

impl SuperPartitionDevice {
    pub fn new(
        device: Arc<dyn Device>,
        extent_locations: Vec<SuperDeviceRange>,
    ) -> Result<Self, Error> {
        Self::from_logical_extents(
            device,
            extent_locations.into_iter().map(|r| Ok(LogicalExtent::Linear(r))),
        )
    }

    fn from_metadata_extents(
        device: Arc<dyn Device>,
        extents: &[format::MetadataExtent],
    ) -> Result<Self, Error> {
        Self::from_logical_extents(
            device,
            extents.iter().map(|extent| match extent.as_byte_range()? {
                Some(range) => Ok(LogicalExtent::Linear(range)),
                None => Ok(LogicalExtent::Zero(extent.length_in_bytes()?)),
            }),
        )
    }

    fn from_logical_extents(
        device: Arc<dyn Device>,
        extents: impl IntoIterator<Item = Result<LogicalExtent, Error>>,
    ) -> Result<Self, Error> {
        let mut extent_map = BTreeMap::new();
        let mut cursor: u64 = 0;
        for extent in extents {
            match extent? {
                LogicalExtent::Linear(physical_range) => {
                    let size = physical_range
                        .end
                        .checked_sub(physical_range.start)
                        .ok_or_else(|| anyhow!("invalid extent range: {:?}", physical_range.0))?;
                    if size == 0 {
                        continue;
                    }
                    cursor = cursor.checked_add(size).ok_or_else(|| {
                        anyhow!("overflow occurred when calculating partition size")
                    })?;
                    // Subtract 1 to get the inclusive end of the logical range.
                    extent_map.insert(cursor - 1, physical_range);
                }
                LogicalExtent::Zero(size) => {
                    cursor = cursor.checked_add(size).ok_or_else(|| {
                        anyhow!("overflow occurred when calculating partition size")
                    })?;
                }
            }
        }
        let partition_size_in_bytes = round_up_to_alignment(cursor, device.block_size() as u64)?;
        Ok(Self {
            device,
            extents_map: extent_map,
            logical_size_in_bytes: cursor,
            partition_size_in_bytes,
        })
    }

    /// Returns all physical extents for this partition, in logical order.
    pub fn extents(&self) -> Vec<Range<u64>> {
        self.extents_map.values().map(|r| r.start..r.end).collect()
    }

    /// Returns the set of physical extents for a given logical range.
    /// The returned extents are physical byte ranges on the underlying device.
    /// Fails if the range contains sparse gaps or is out of bounds.
    pub fn get_extents_for_range(&self, range: Range<u64>) -> Result<Vec<Range<u64>>, Error> {
        let mut result = Vec::new();
        let mut current_logical = range.start;

        while current_logical < range.end {
            // Find the extent that covers `current_logical`.
            // `extents_map` keys are the *inclusive end* of the logical range.
            // So if we have extents [0, 100], [101, 200], keys are 100, 200.
            let mut range_iter = self.extents_map.range(current_logical..);
            if let Some((&logical_end_inclusive, physical_range)) = range_iter.next() {
                let extent_len = physical_range.end - physical_range.start;
                let logical_start = logical_end_inclusive + 1 - extent_len;

                // If `current_logical` < `logical_start`, it means there is a gap (hole)
                // or we are before the first extent.
                if current_logical < logical_start {
                    // We are in a hole before this extent. We don't support this.
                    bail!("get_extents_for_range() called over a sparse range.");
                }

                let intersection_start = current_logical;
                let intersection_end = std::cmp::min(range.end, logical_end_inclusive + 1);

                if intersection_start < intersection_end {
                    let offset_within_extent = intersection_start - logical_start;
                    let len = intersection_end - intersection_start;
                    let physical_start = physical_range.start + offset_within_extent;
                    result.push(physical_start..physical_start + len);
                    current_logical = intersection_end;
                } else {
                    bail!("bug in get_extents_for_range or extent_maps corrupt");
                }
            } else if current_logical < self.logical_size_in_bytes {
                bail!("get_extents_for_range() called over a sparse range.");
            } else {
                bail!("get_extents_for_range() tried to read past end of partition.");
            }
        }
        Ok(result)
    }
}

#[async_trait]
impl Device for SuperPartitionDevice {
    fn allocate_buffer(&self, size: usize) -> BufferFuture<'_> {
        self.device.allocate_buffer(size)
    }

    fn block_size(&self) -> u32 {
        self.device.block_size() as u32
    }

    fn block_count(&self) -> u64 {
        self.partition_size_in_bytes / self.block_size() as u64
    }

    async fn read_with_opts(
        &self,
        offset: u64,
        mut buffer: MutableBufferRef<'_>,
        _read_opts: ReadOptions,
    ) -> Result<(), Error> {
        let block_size = self.block_size() as u64;
        ensure!(offset % block_size == 0, "misaligned read at offset");
        ensure!(buffer.len() % block_size as usize == 0, "misaligned read for buffer length");
        if buffer.len() == 0 {
            return Ok(());
        }

        let end_offset = offset
            .checked_add(buffer.len() as u64)
            .ok_or_else(|| anyhow!("Offset {} with length {} overflows", offset, buffer.len()))?;
        ensure!(
            end_offset <= self.logical_size_in_bytes,
            "Offset {}..{} is out of bounds",
            offset,
            end_offset
        );

        // Read may have to be split across multiple sub-reads across different extents.
        let mut logical_cursor = offset;
        let mut buffer_offset = 0;

        // Find the first physical extent covering or following `logical_cursor`.
        let mut extents = self.extents_map.range(logical_cursor..).peekable();

        while buffer_offset < buffer.len() {
            let remaining = buffer.len() - buffer_offset;
            if let Some((&logical_range_inclusive_end, physical_range)) = extents.peek().copied() {
                let physical_start = physical_range.start;
                let extent_len = physical_range.end - physical_range.start;
                let logical_end = logical_range_inclusive_end + 1;
                let logical_start = logical_end - extent_len;

                if logical_cursor < logical_start {
                    // Logical gap (`TARGET_TYPE_ZERO` extent) before the next physical extent.
                    let zero_len =
                        std::cmp::min(logical_start - logical_cursor, remaining as u64) as usize;
                    buffer.reborrow().subslice_mut(buffer_offset..buffer_offset + zero_len).fill(0);
                    buffer_offset += zero_len;
                    logical_cursor += zero_len as u64;
                    continue;
                }

                let physical_cursor = physical_start + (logical_cursor - logical_start);
                let subbuffer_len =
                    std::cmp::min(logical_end - logical_cursor, remaining as u64) as usize;
                ensure!(physical_cursor % block_size == 0, "misaligned read at offset");
                ensure!(
                    buffer_offset % block_size as usize == 0,
                    "misaligned read for buffer offset"
                );
                ensure!(
                    subbuffer_len % block_size as usize == 0,
                    "misaligned read for buffer length"
                );
                self.device
                    .read(
                        physical_cursor,
                        buffer
                            .reborrow()
                            .subslice_mut(buffer_offset..buffer_offset + subbuffer_len),
                    )
                    .await?;
                buffer_offset += subbuffer_len;
                logical_cursor += subbuffer_len as u64;
                if logical_cursor >= logical_end {
                    extents.next();
                }
            } else {
                // Trailing `TARGET_TYPE_ZERO` extent up to `self.logical_size_in_bytes`
                // (bounds already verified above).
                buffer.reborrow().subslice_mut(buffer_offset..buffer_offset + remaining).fill(0);
                break;
            }
        }
        Ok(())
    }

    async fn close(&self) -> Result<(), Error> {
        Ok(())
    }

    fn is_read_only(&self) -> bool {
        true
    }

    fn supports_trim(&self) -> bool {
        false
    }

    async fn write_with_opts(
        &self,
        _offset: u64,
        _buffer: BufferRef<'_>,
        _write_opts: WriteOptions,
    ) -> Result<(), Error> {
        Err(anyhow!("read-only partition"))
    }

    async fn flush(&self) -> Result<(), Error> {
        Err(anyhow!("read-only partition"))
    }

    async fn trim(&self, _range: Range<u64>) -> Result<(), Error> {
        Err(anyhow!("read-only partition"))
    }
}

#[cfg(test)]
mod tests {
    use crate::{SuperDeviceRange, SuperParser, SuperPartitionDevice, into_merged_regions};
    use std::collections::BTreeSet;
    use std::path::Path;
    use std::sync::Arc;
    use storage_device::Device;
    use storage_device::fake_device::FakeDevice;
    use zerocopy::IntoBytes;

    use crate::format::{
        BlockDeviceFlags, METADATA_GEOMETRY_MAGIC, METADATA_HEADER_MAGIC, METADATA_MAJOR_VERSION,
        METADATA_VERSION_FOR_EXPANDED_HEADER_MIN, MetadataBlockDevice, MetadataExtent,
        MetadataGeometry, MetadataHeader, MetadataHeaderFlags, MetadataPartition,
        MetadataPartitionGroup, MetadataTableDescriptor, PARTITION_RESERVED_BYTES,
        PartitionAttributes, PartitionGroupFlags, RESERVED_AND_GEOMETRIES_SIZE, SECTOR_SIZE,
        TARGET_TYPE_LINEAR, TARGET_TYPE_ZERO,
    };
    use sha2::Digest;

    const BLOCK_SIZE: u32 = 4096;
    const IMAGE_PATH: &str = "/pkg/data/simple_super.img.zstd";

    fn open_image(path: &Path) -> Arc<FakeDevice> {
        let file = std::fs::File::open(path).expect("open file failed");
        let image = zstd::Decoder::new(file).expect("decompress image failed");
        Arc::new(
            FakeDevice::from_image(image, BLOCK_SIZE).expect("create fake block device failed"),
        )
    }

    #[fuchsia::test]
    async fn test_super_parser_get_used_regions() {
        let device = open_image(std::path::Path::new(IMAGE_PATH));
        let super_parser = SuperParser::new(device.clone()).await.expect("SuperParser::new failed");
        let metadata_used_regions = super_parser.metadata_used_regions_in_bytes();
        assert_eq!(metadata_used_regions, vec![(4096..28672)]);

        let partition_used_regions = super_parser
            .partition_used_regions_in_bytes()
            .expect("failed to get partition used regions");
        // This is the expected used region for this test super image. This may need to be updated
        // if the super image changes.
        assert_eq!(partition_used_regions, vec![(1048576..1056768), (2097152..2101248)]);
        device.close().await.expect("failed to close device");
    }

    #[fuchsia::test]
    async fn test_merging_regions() {
        let mut unmerged_regions = BTreeSet::new();
        // Case 1: two adjacent regions
        unmerged_regions.insert(SuperDeviceRange(0..1));
        unmerged_regions.insert(SuperDeviceRange(1..2));
        // Case 2: a fully overlapping region
        unmerged_regions.insert(SuperDeviceRange(0..2));
        // Case 3: a region contained within another
        unmerged_regions.insert(SuperDeviceRange(5..10));
        unmerged_regions.insert(SuperDeviceRange(7..8));
        // Case 4: partially overlapping region
        unmerged_regions.insert(SuperDeviceRange(15..20));
        unmerged_regions.insert(SuperDeviceRange(13..18));
        // Case 5: partially overlapping region (only the ends are different).
        unmerged_regions.insert(SuperDeviceRange(25..27));
        unmerged_regions.insert(SuperDeviceRange(25..30));

        let merged_regions: Vec<SuperDeviceRange> =
            into_merged_regions(unmerged_regions).into_iter().collect();
        assert_eq!(
            merged_regions,
            vec![
                SuperDeviceRange(0..2),
                SuperDeviceRange(5..10),
                SuperDeviceRange(13..20),
                SuperDeviceRange(25..30)
            ]
        );
    }

    #[fuchsia::test]
    async fn test_get_sub_partition() {
        let parent_device = open_image(std::path::Path::new(IMAGE_PATH));

        // The partition contains only zero in the simple test image, add some more interesting bits
        // to make sure we are reading the contents correctly.
        let super_parser =
            SuperParser::new(parent_device.clone()).await.expect("SuperParser::new failed");
        let used_regions = super_parser.partition_used_regions_in_bytes().expect("partitions");
        // We expect the used regions to contain [ region_of_metadata, logical_partitions... ]
        let start_of_first_partition = used_regions[0].start;
        let random_buffer: Vec<u8> = (0..8192).map(|_| rand::random_range(0..100)).collect();
        let mut modified_buffer = parent_device.allocate_buffer(8192).await;
        modified_buffer.copy_from_slice(&random_buffer);
        parent_device
            .write(start_of_first_partition, modified_buffer.as_ref())
            .await
            .expect("failed to write to device");

        let system_partition =
            super_parser.get_sub_partition("system_a", 0).expect("failed to load partition device");
        assert_eq!(system_partition.block_size(), 4096);
        assert_eq!(system_partition.block_count(), 2);
        // Verify the contents of this sub-partition
        let mut read_buffer = system_partition.allocate_buffer(8192).await;
        system_partition.read(0, read_buffer.as_mut()).await.expect("failed to read from device");
        assert_eq!(read_buffer.to_vec(), random_buffer);
        // Check that we can read from a non-0 offset
        let mut read_buffer = system_partition.allocate_buffer(4096).await;
        system_partition
            .read(4096, read_buffer.as_mut())
            .await
            .expect("failed to read from device");
        assert_eq!(read_buffer.to_vec(), random_buffer[4096..]);

        // Read the contents of the next partition. The simple test super image is set up such that
        // this should just be zeroes.
        let system_ext_partition = super_parser
            .get_sub_partition("system_ext_a", 0)
            .expect("failed to load partition device");

        assert_eq!(system_ext_partition.block_size(), 4096);
        assert_eq!(system_ext_partition.block_count(), 1);
        let mut read_buffer = system_ext_partition.allocate_buffer(4096).await;
        system_ext_partition
            .read(0, read_buffer.as_mut())
            .await
            .expect("failed to read from device");
        assert_eq!(read_buffer.to_vec(), [0; 4096]);
    }

    #[fuchsia::test]
    async fn test_misaligned_read_sub_partition_should_fail() {
        let parent_device = open_image(std::path::Path::new(IMAGE_PATH));

        let super_parser =
            SuperParser::new(parent_device.clone()).await.expect("SuperParser::new failed");

        let system_partition =
            super_parser.get_sub_partition("system_a", 0).expect("failed to load partition device");

        // Test reading when buffer is not a multiple of block size
        let mut read_buffer = system_partition.allocate_buffer(3).await;
        system_partition
            .read(0, read_buffer.as_mut())
            .await
            .expect_err("misaligned read from device passes unexpectedly");

        // Test reading from misaligned buffer
        let mut read_buffer = system_partition.allocate_buffer(4096).await;
        system_partition
            .read(7, read_buffer.as_mut())
            .await
            .expect_err("misaligned read from device passes unexpectedly");
    }

    #[fuchsia::test]
    async fn test_out_of_bounds_read_sub_partition_should_fail() {
        let parent_device = open_image(std::path::Path::new(IMAGE_PATH));

        let super_parser =
            SuperParser::new(parent_device.clone()).await.expect("SuperParser::new failed");

        let system_partition =
            super_parser.get_sub_partition("system_a", 0).expect("failed to load partition device");

        let block_size = system_partition.block_size() as usize;
        let block_count = system_partition.block_count() as usize;
        let out_of_bounds_len = (block_count + 1) * (block_size);

        // Test reading when buffer is out of bounds
        let mut read_buffer = system_partition.allocate_buffer(out_of_bounds_len).await;
        system_partition
            .read(0, read_buffer.as_mut())
            .await
            .expect_err("out of bounds read from device passes unexpectedly");

        // Test reading when reading from out of bounds
        let mut read_buffer = system_partition.allocate_buffer(4096).await;
        system_partition
            .read(out_of_bounds_len as u64, read_buffer.as_mut())
            .await
            .expect_err("out of bounds read from device passes unexpectedly");
    }

    const METADATA_MAX_SIZE: u32 = 65536;
    const METADATA_SLOT_COUNT: u32 = 2;

    // To force metadata to span multiple blocks, we need to add enough partitions.
    // Each partition entry is 52 bytes.
    // Metadata header is 256 bytes.
    // Block size is 4096 bytes.
    // To exceed one block: 256 + (N * 52) > 4096 => N > 73.
    const NUM_PARTITIONS_TO_FILL_BLOCK: usize = 74;

    fn create_geometry() -> MetadataGeometry {
        let mut geometry = MetadataGeometry {
            magic: METADATA_GEOMETRY_MAGIC,
            struct_size: std::mem::size_of::<MetadataGeometry>() as u32,
            checksum: [0; 32],
            metadata_max_size: METADATA_MAX_SIZE,
            metadata_slot_count: METADATA_SLOT_COUNT,
            logical_block_size: 4096,
        };
        geometry.checksum = geometry.compute_checksum();
        geometry
    }

    fn create_metadata_header(tables_size: u32) -> MetadataHeader {
        let mut header = MetadataHeader {
            magic: METADATA_HEADER_MAGIC,
            major_version: METADATA_MAJOR_VERSION,
            minor_version: METADATA_VERSION_FOR_EXPANDED_HEADER_MIN,
            header_size: std::mem::size_of::<MetadataHeader>() as u32,
            header_checksum: [0; 32],
            tables_size,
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
        header.header_checksum = header.compute_checksum();
        header
    }

    struct MetadataBuilder {
        partitions: Vec<MetadataPartition>,
        extents: Vec<MetadataExtent>,
        groups: Vec<MetadataPartitionGroup>,
        block_devices: Vec<MetadataBlockDevice>,
    }

    impl MetadataBuilder {
        fn new() -> Self {
            Self {
                partitions: Vec::new(),
                extents: Vec::new(),
                groups: Vec::new(),
                block_devices: Vec::new(),
            }
        }

        fn add_partition(&mut self, name: &str, attributes: PartitionAttributes, group_index: u32) {
            let mut name_bytes = [0; 36];
            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
            self.partitions.push(MetadataPartition {
                name: name_bytes,
                attributes,
                first_extent_index: self.extents.len() as u32,
                num_extents: 0,
                group_index,
            });
        }

        fn add_extent(&mut self, num_sectors: u64, target_data: u64, target_source: u32) {
            self.extents.push(MetadataExtent {
                num_sectors,
                target_type: TARGET_TYPE_LINEAR,
                target_data,
                target_source,
            });
            if let Some(partition) = self.partitions.last_mut() {
                partition.num_extents += 1;
            }
        }

        fn add_zero_extent(&mut self, num_sectors: u64) {
            self.extents.push(MetadataExtent {
                num_sectors,
                target_type: TARGET_TYPE_ZERO,
                target_data: 0,
                target_source: 0,
            });
            if let Some(partition) = self.partitions.last_mut() {
                partition.num_extents += 1;
            }
        }

        fn add_group(&mut self, name: &str, maximum_size: u64) {
            let mut name_bytes = [0; 36];
            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
            self.groups.push(MetadataPartitionGroup {
                name: name_bytes,
                flags: PartitionGroupFlags::empty(),
                maximum_size,
            });
        }

        fn add_block_device(&mut self, name: &str, size: u64, first_logical_sector: u64) {
            let mut name_bytes = [0; 36];
            name_bytes[..name.len()].copy_from_slice(name.as_bytes());
            self.block_devices.push(MetadataBlockDevice {
                first_logical_sector,
                alignment: 1024 * 1024,
                alignment_offset: 0,
                size,
                partition_name: name_bytes,
                flags: BlockDeviceFlags::empty(),
            });
        }

        fn build(self) -> (MetadataHeader, Vec<u8>) {
            let partitions_size = self.partitions.len() * std::mem::size_of::<MetadataPartition>();
            let extents_size = self.extents.len() * std::mem::size_of::<MetadataExtent>();
            let groups_size = self.groups.len() * std::mem::size_of::<MetadataPartitionGroup>();
            let block_devices_size =
                self.block_devices.len() * std::mem::size_of::<MetadataBlockDevice>();

            let tables_size = partitions_size + extents_size + groups_size + block_devices_size;

            let mut tables = Vec::new();
            for p in &self.partitions {
                tables.extend_from_slice(p.as_bytes());
            }
            for e in &self.extents {
                tables.extend_from_slice(e.as_bytes());
            }
            for g in &self.groups {
                tables.extend_from_slice(g.as_bytes());
            }
            for b in &self.block_devices {
                tables.extend_from_slice(b.as_bytes());
            }

            let mut header = create_metadata_header(tables_size as u32);
            header.partitions.num_entries = self.partitions.len() as u32;
            header.extents.offset = partitions_size as u32;
            header.extents.num_entries = self.extents.len() as u32;
            header.groups.offset = (partitions_size + extents_size) as u32;
            header.groups.num_entries = self.groups.len() as u32;
            header.block_devices.offset = (partitions_size + extents_size + groups_size) as u32;
            header.block_devices.num_entries = self.block_devices.len() as u32;

            header.tables_checksum = sha2::Sha256::digest(&tables).into();
            header.header_checksum = header.compute_checksum();

            (header, tables)
        }
    }

    async fn write_metadata_to_device(
        device: &dyn Device,
        geometry: &MetadataGeometry,
        builder: MetadataBuilder,
        slot: u32,
    ) {
        let (header, tables) = builder.build();
        let offset = geometry.get_primary_metadata_offset(slot).unwrap();

        let mut buffer = device.allocate_buffer(geometry.metadata_max_size as usize).await;
        buffer.as_mut_ptr_slice().write(header);
        let header_len = std::mem::size_of::<MetadataHeader>();
        buffer.subslice_mut(header_len..header_len + tables.len()).copy_from_slice(&tables);

        device.write(offset, buffer.as_ref()).await.expect("failed to write metadata");
    }

    #[fuchsia::test]
    async fn test_complex_layout() {
        let device = Arc::new(FakeDevice::new(10 * 1024, BLOCK_SIZE));

        // Write geometry
        let geometry = create_geometry();
        let mut buffer = device.allocate_buffer(BLOCK_SIZE as usize).await;
        buffer.as_mut_ptr_slice().write(geometry);
        device
            .write(PARTITION_RESERVED_BYTES as u64, buffer.as_ref())
            .await
            .expect("failed to write geometry");

        let first_logical_sector = (RESERVED_AND_GEOMETRIES_SIZE
            + (METADATA_MAX_SIZE * METADATA_SLOT_COUNT * 2) as u64)
            / SECTOR_SIZE as u64;

        // Slot 0:
        // - system_a: [sector 2048, length 2048], [sector 8192, length 2048]
        // - vendor_a: [sector 4096, length 2048]
        let mut builder_0 = MetadataBuilder::new();
        builder_0.add_block_device("super", 10 * 1024 * 1024, first_logical_sector);
        builder_0.add_group("default", 0);
        builder_0.add_partition("system_a", PartitionAttributes::empty(), 0);
        builder_0.add_extent(2048, 2048, 0);
        builder_0.add_extent(2048, 8192, 0);
        builder_0.add_partition("vendor_a", PartitionAttributes::empty(), 0);
        builder_0.add_extent(2048, 4096, 0);
        builder_0.add_extent(2048, 4096, 0);

        // Add many partitions to force metadata to span multiple blocks.
        for i in 0..NUM_PARTITIONS_TO_FILL_BLOCK {
            builder_0.add_partition(&format!("dummy_a_{}", i), PartitionAttributes::empty(), 0);
            builder_0.add_extent(1, 10000 + i as u64, 0);
        }

        write_metadata_to_device(device.as_ref(), &geometry, builder_0, 0).await;

        // Slot 1:
        // - system_b: [sector 2048, length 2048], [sector 6144, length 2048]
        // - vendor_b: [sector 4096, length 2048]
        let mut builder_1 = MetadataBuilder::new();
        builder_1.add_block_device("super", 10 * 1024 * 1024, first_logical_sector);
        builder_1.add_group("default", 0);
        builder_1.add_partition("system_b", PartitionAttributes::empty(), 0);
        builder_1.add_extent(2048, 2048, 0);
        builder_1.add_extent(2048, 6144, 0);
        builder_1.add_partition("vendor_b", PartitionAttributes::empty(), 0);
        builder_1.add_extent(2048, 4096, 0);
        builder_1.add_extent(2048, 4096, 0);

        // Add many partitions to force metadata to span multiple blocks.
        for i in 0..NUM_PARTITIONS_TO_FILL_BLOCK {
            builder_1.add_partition(&format!("dummy_b_{}", i), PartitionAttributes::empty(), 0);
            builder_1.add_extent(1, 20000 + i as u64, 0);
        }

        write_metadata_to_device(device.as_ref(), &geometry, builder_1, 1).await;

        let super_parser = SuperParser::new(device.clone()).await.expect("SuperParser::new failed");

        // Verify metadata_used_regions
        let metadata_used_regions = super_parser.metadata_used_regions_in_bytes();
        // Calculate expected metadata size and round up to block size.
        let header_size = std::mem::size_of::<MetadataHeader>();
        let partition_entry_size = std::mem::size_of::<MetadataPartition>();
        let extent_entry_size = std::mem::size_of::<MetadataExtent>();
        let group_entry_size = std::mem::size_of::<MetadataPartitionGroup>();
        let block_device_entry_size = std::mem::size_of::<MetadataBlockDevice>();

        // Base entries: 2 partitions, 3 extents, 1 group, 1 block device
        // Added entries: NUM_PARTITIONS_TO_FILL_BLOCK partitions, NUM_PARTITIONS_TO_FILL_BLOCK extents
        let num_partitions = 2 + NUM_PARTITIONS_TO_FILL_BLOCK;
        let num_extents = 3 + NUM_PARTITIONS_TO_FILL_BLOCK;
        let tables_size = num_partitions * partition_entry_size
            + num_extents * extent_entry_size
            + 1 * group_entry_size
            + 1 * block_device_entry_size;
        let total_metadata_size = header_size + tables_size;

        // Round up to block size
        let metadata_blocks =
            (total_metadata_size as u64 + BLOCK_SIZE as u64 - 1) / BLOCK_SIZE as u64;
        let metadata_size_aligned = metadata_blocks * BLOCK_SIZE as u64;

        assert!(metadata_size_aligned > BLOCK_SIZE as u64);

        let expected_metadata_regions = vec![
            // Geometry
            SuperDeviceRange(PARTITION_RESERVED_BYTES as u64..RESERVED_AND_GEOMETRIES_SIZE),
            // Primary metadata slot 0
            SuperDeviceRange(12288..12288 + metadata_size_aligned),
            // Primary metadata slot 1
            SuperDeviceRange(77824..77824 + metadata_size_aligned),
            // Backup metadata slot 0
            SuperDeviceRange(143360..143360 + metadata_size_aligned),
            // Backup metadata slot 1
            SuperDeviceRange(208896..208896 + metadata_size_aligned),
        ];
        assert_eq!(
            metadata_used_regions,
            into_merged_regions(expected_metadata_regions.into_iter().collect())
                .iter()
                .map(|r| r.0.clone())
                .collect::<Vec<_>>()
        );

        // Verify partition_used_regions (union of extents from both slots)
        let partition_used_regions = super_parser
            .partition_used_regions_in_bytes()
            .expect("failed to get partition used regions");

        // 2048 sectors = 1048576 bytes
        // 4096 sectors = 2097152 bytes
        // 6144 sectors = 3145728 bytes
        // 8192 sectors = 4194304 bytes
        // Length 2048 sectors = 1048576 bytes

        // Slot 0 extents:
        // - [1048576, 2097152)
        // - [4194304, 5242880)
        // - [2097152, 3145728)

        // Slot 1 extents:
        // - [1048576, 2097152)
        // - [3145728, 4194304)
        // - [2097152, 3145728)

        // Union:
        // - [1048576, 3145728)
        // - [3145728, 4194304)
        // - [4194304, 5242880)
        // Merged: [1048576, 5242880)

        // Dummy extents:
        // Slot 0: [5120000, 5120000 + 512 * 74) = [5120000, 5157888)
        // Slot 1: [10240000, 10240000 + 512 * 74) = [10240000, 10277888)

        // Union:
        // - [1048576, 5242880) (from base partitions)
        // - [5120000, 5157888) (dummy slot 0)
        // - [10240000, 10277888) (dummy slot 1)

        // Merged:
        // - [1048576, 5242880) U [5120000, 5157888) = [1048576, 5242880) (placeholder slot 0 is inside)
        // - [10240000, 10277888)

        let expected_partition_regions =
            vec![SuperDeviceRange(1048576..5242880), SuperDeviceRange(10240000..10277888)];
        assert_eq!(
            partition_used_regions,
            expected_partition_regions.iter().map(|r| r.0.clone()).collect::<Vec<_>>()
        );
    }

    #[fuchsia::test]
    async fn test_get_extents() {
        let parent_device = open_image(std::path::Path::new(IMAGE_PATH));
        let super_parser =
            SuperParser::new(parent_device.clone()).await.expect("SuperParser::new failed");

        let system_partition =
            super_parser.get_sub_partition("system_a", 0).expect("failed to load partition device");

        // Let's test `system_a` for a subset.
        let extents = system_partition.get_extents_for_range(0..4096).expect("valid range");
        assert_eq!(extents, vec![1048576..1052672]);

        let extents = system_partition.get_extents_for_range(0..8192).expect("valid range");
        assert_eq!(extents, vec![1048576..1056768]);

        // Partial
        let extents = system_partition.get_extents_for_range(100..4200).expect("valid range");
        // Should range from 1048576 + 100 .. 1048576 + 4200
        assert_eq!(extents, vec![1048676..1052776]);

        // Out of bounds
        system_partition
            .get_extents_for_range(8000..9000)
            .expect_err("should return error for sparse/oob");

        // Completely out of bounds
        system_partition
            .get_extents_for_range(9000..10000)
            .expect_err("should return error for oob");

        // Test a fragmented partition.
        // We can't build a "super" partition but we can fake up a SuperPartitionDevice for this.
        let device = Arc::new(FakeDevice::new(5000, 4096));
        let extent_locations = vec![
            SuperDeviceRange(1000..2000), // 1000 bytes
            SuperDeviceRange(5000..5500), // 500 bytes
            SuperDeviceRange(4000..4500), // 500 bytes
        ];
        let partition =
            SuperPartitionDevice::new(device.clone(), extent_locations).expect("new failed");

        // Test spanning
        let extents = partition.get_extents_for_range(500..1500).expect("valid spanning range");
        // Should be [1500..2000, 5000..5500]
        assert_eq!(extents, vec![1500..2000, 5000..5500]);

        // Test spanning exact boundaries
        let extents = partition.get_extents_for_range(1000..2000).expect("valid range");
        assert_eq!(extents, vec![5000..5500, 4000..4500]);

        let extents = partition.get_extents_for_range(999..1001).expect("valid range");
        assert_eq!(extents, vec![1999..2000, 5000..5001]);

        // Test crossing from second to third extent (out of order)
        let extents = partition.get_extents_for_range(1400..1600).expect("valid range");
        assert_eq!(extents, vec![5400..5500, 4000..4100]);
    }

    async fn write_pattern(device: &dyn Device, offset: u64, data: &[u8]) {
        let mut buf = device.allocate_buffer(data.len()).await;
        buf.copy_from_slice(data);
        device.write(offset, buf.as_ref()).await.expect("failed to write pattern");
    }

    fn make_block_pattern(num_blocks: usize, seed: u8) -> Vec<u8> {
        let mut data = vec![0u8; num_blocks * BLOCK_SIZE as usize];
        for (block_idx, chunk) in data.chunks_exact_mut(BLOCK_SIZE as usize).enumerate() {
            let tag = seed.wrapping_add(block_idx as u8);
            for (i, byte) in chunk.iter_mut().enumerate() {
                *byte = tag.wrapping_add((i & 0xff) as u8);
            }
        }
        data
    }

    async fn init_test_super_device(num_blocks: u64) -> (Arc<FakeDevice>, MetadataGeometry, u64) {
        let device = Arc::new(FakeDevice::new(num_blocks, BLOCK_SIZE));
        let geometry = create_geometry();
        {
            let mut geom_buf = device.allocate_buffer(BLOCK_SIZE as usize).await;
            geom_buf.as_mut_ptr_slice().write(geometry);
            device
                .write(PARTITION_RESERVED_BYTES as u64, geom_buf.as_ref())
                .await
                .expect("failed to write geometry");
        }

        let first_logical_sector = (RESERVED_AND_GEOMETRIES_SIZE
            + (METADATA_MAX_SIZE * METADATA_SLOT_COUNT * 2) as u64)
            / SECTOR_SIZE as u64;
        (device, geometry, first_logical_sector)
    }

    #[fuchsia::test]
    async fn test_out_of_order_extents_end_to_end() {
        let (device, geometry, first_logical_sector) = init_test_super_device(4096).await;
        let sector_size = SECTOR_SIZE as u64;
        let block_size = BLOCK_SIZE as u64;

        // Slot 0 has two out-of-order partitions:
        // - `system_a`: physically adjacent out-of-order extents matching the shape
        //   [1000..2000, 500..1000, 2000..3000] scaled by 2 sectors (all 4 KiB-aligned and past
        //   the metadata region): [2000..4000, 1000..2000, 4000..6000] sectors.
        // - `vendor_a`: non-contiguous out-of-order extents with gaps between physical regions:
        //   [8000..8024, 6400..6416, 9600..9632] sectors (3, 2, and 4 blocks).
        let mut builder_0 = MetadataBuilder::new();
        builder_0.add_block_device("super", device.size(), first_logical_sector);
        builder_0.add_group("default", 0);
        builder_0.add_partition("system_a", PartitionAttributes::READONLY, 0);
        builder_0.add_extent(2000, 2000, 0); // logical 0..1_024_000   -> phys 1_024_000..2_048_000
        builder_0.add_extent(1000, 1000, 0); // logical 1_024_000..1_536_000 -> phys 512_000..1_024_000
        builder_0.add_extent(2000, 4000, 0); // logical 1_536_000..2_560_000 -> phys 2_048_000..3_072_000

        builder_0.add_partition("vendor_a", PartitionAttributes::READONLY, 0);
        builder_0.add_extent(24, 8000, 0); // logical 0..12_288        -> phys 4_096_000..4_108_288
        builder_0.add_extent(16, 6400, 0); // logical 12_288..20_480   -> phys 3_276_800..3_284_992
        builder_0.add_extent(32, 9600, 0); // logical 20_480..36_864   -> phys 4_915_200..4_931_584
        write_metadata_to_device(device.as_ref(), &geometry, builder_0, 0).await;

        // Slot 1 metadata (required because `METADATA_SLOT_COUNT == 2`).
        let mut builder_1 = MetadataBuilder::new();
        builder_1.add_block_device("super", device.size(), first_logical_sector);
        builder_1.add_group("default", 0);
        write_metadata_to_device(device.as_ref(), &geometry, builder_1, 1).await;

        // Write distinct deterministic patterns to each physical extent of `system_a`.
        let sys_ext0 = make_block_pattern(250, 0x10);
        let sys_ext1 = make_block_pattern(125, 0x50);
        let sys_ext2 = make_block_pattern(250, 0x90);
        write_pattern(device.as_ref(), 2000 * sector_size, &sys_ext0).await;
        write_pattern(device.as_ref(), 1000 * sector_size, &sys_ext1).await;
        write_pattern(device.as_ref(), 4000 * sector_size, &sys_ext2).await;
        let expected_system: Vec<u8> =
            [sys_ext0.as_slice(), sys_ext1.as_slice(), sys_ext2.as_slice()].concat();

        // Write distinct deterministic patterns to each physical extent of `vendor_a`.
        let ven_ext0 = make_block_pattern(3, 0xa0);
        let ven_ext1 = make_block_pattern(2, 0xc0);
        let ven_ext2 = make_block_pattern(4, 0xe0);
        write_pattern(device.as_ref(), 8000 * sector_size, &ven_ext0).await;
        write_pattern(device.as_ref(), 6400 * sector_size, &ven_ext1).await;
        write_pattern(device.as_ref(), 9600 * sector_size, &ven_ext2).await;
        let expected_vendor: Vec<u8> =
            [ven_ext0.as_slice(), ven_ext1.as_slice(), ven_ext2.as_slice()].concat();

        let super_parser = SuperParser::new(device.clone()).await.expect("SuperParser::new failed");

        // `partition_used_regions_in_bytes` merges the physically adjacent extents of `system_a`
        // while keeping the disjoint extents of `vendor_a` sorted in physical order.
        assert_eq!(
            super_parser.partition_used_regions_in_bytes().expect("partition_used_regions"),
            vec![
                512_000..3_072_000,
                3_276_800..3_284_992,
                4_096_000..4_108_288,
                4_915_200..4_931_584,
            ]
        );

        // Verify `system_a`: full read, boundary-spanning reads, and logical extent ordering.
        let system = super_parser.get_sub_partition("system_a", 0).expect("get system_a");
        assert_eq!(system.block_count(), 625);
        assert_eq!(
            system.extents(),
            vec![1_024_000..2_048_000, 512_000..1_024_000, 2_048_000..3_072_000]
        );
        assert_eq!(
            system
                .get_extents_for_range(1_024_000 - block_size..1_536_000 + block_size)
                .expect("spanning all 3 extents"),
            vec![
                2_048_000 - block_size..2_048_000,
                512_000..1_024_000,
                2_048_000..2_048_000 + block_size,
            ]
        );

        let mut full_buf = system.allocate_buffer(expected_system.len()).await;
        system.read(0, full_buf.as_mut()).await.expect("full system_a read");
        assert_eq!(full_buf.to_vec(), expected_system);

        // Boundary-spanning read across extent 0 -> extent 1 (physical offset jumps backwards).
        let boundary_01 = 1_024_000 - block_size;
        let mut span_buf = system.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        system.read(boundary_01, span_buf.as_mut()).await.expect("boundary 0->1 read");
        assert_eq!(
            span_buf.to_vec(),
            expected_system[boundary_01 as usize..boundary_01 as usize + 2 * BLOCK_SIZE as usize]
        );

        // Boundary-spanning read across extent 1 -> extent 2 (physical offset jumps forwards).
        let boundary_12 = 1_536_000 - block_size;
        system.read(boundary_12, span_buf.as_mut()).await.expect("boundary 1->2 read");
        assert_eq!(
            span_buf.to_vec(),
            expected_system[boundary_12 as usize..boundary_12 as usize + 2 * BLOCK_SIZE as usize]
        );

        // Verify `vendor_a`: non-contiguous out-of-order extents with a read spanning all 3.
        let vendor = super_parser.get_sub_partition("vendor_a", 0).expect("get vendor_a");
        assert_eq!(vendor.block_count(), 9);
        assert_eq!(
            vendor.extents(),
            vec![4_096_000..4_108_288, 3_276_800..3_284_992, 4_915_200..4_931_584]
        );

        let mut ven_full = vendor.allocate_buffer(expected_vendor.len()).await;
        vendor.read(0, ven_full.as_mut()).await.expect("full vendor_a read");
        assert_eq!(ven_full.to_vec(), expected_vendor);

        // Read 4 blocks starting at block 2: spans last block of extent 0, all 2 blocks of
        // extent 1, and first block of extent 2.
        let ven_span_offset = 2 * block_size;
        let ven_span_len = 4 * BLOCK_SIZE as usize;
        let mut ven_span = vendor.allocate_buffer(ven_span_len).await;
        vendor.read(ven_span_offset, ven_span.as_mut()).await.expect("vendor_a 3-extent span");
        assert_eq!(
            ven_span.to_vec(),
            expected_vendor[ven_span_offset as usize..ven_span_offset as usize + ven_span_len]
        );
    }

    #[fuchsia::test]
    async fn test_zero_length_extents() {
        let device = Arc::new(FakeDevice::new(16, BLOCK_SIZE));
        let block0 = make_block_pattern(1, 0x11);
        let block1 = make_block_pattern(1, 0x22);
        write_pattern(device.as_ref(), 0, &block0).await;
        write_pattern(device.as_ref(), BLOCK_SIZE as u64, &block1).await;

        // A single zero-length extent must not underflow `cursor - 1`.
        let empty = SuperPartitionDevice::new(device.clone(), vec![SuperDeviceRange(1000..1000)])
            .expect("zero-length extent should succeed");
        assert_eq!(empty.block_count(), 0);
        assert!(empty.extents().is_empty());
        assert!(empty.get_extents_for_range(0..0).expect("empty range").is_empty());
        empty.get_extents_for_range(0..BLOCK_SIZE as u64).expect_err("read past empty should fail");
        let mut buf = empty.allocate_buffer(BLOCK_SIZE as usize).await;
        empty.read(0, buf.as_mut()).await.expect_err("read past empty partition should fail");

        // Leading, middle, and trailing zero-length extents must neither underflow nor overwrite
        // neighboring extents.
        let mixed = SuperPartitionDevice::new(
            device.clone(),
            vec![
                SuperDeviceRange(1000..1000),
                SuperDeviceRange(BLOCK_SIZE as u64..2 * BLOCK_SIZE as u64),
                SuperDeviceRange(9000..9000),
                SuperDeviceRange(0..BLOCK_SIZE as u64),
                SuperDeviceRange(12000..12000),
            ],
        )
        .expect("mixed zero-length extents should succeed");
        assert_eq!(mixed.block_count(), 2);
        assert_eq!(
            mixed.extents(),
            vec![BLOCK_SIZE as u64..2 * BLOCK_SIZE as u64, 0..BLOCK_SIZE as u64]
        );
        assert_eq!(
            mixed.get_extents_for_range(0..2 * BLOCK_SIZE as u64).expect("valid range"),
            vec![BLOCK_SIZE as u64..2 * BLOCK_SIZE as u64, 0..BLOCK_SIZE as u64]
        );
        let mut read_buf = mixed.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        mixed.read(0, read_buf.as_mut()).await.expect("read mixed extents");
        assert_eq!(read_buf.to_vec(), [block1.as_slice(), block0.as_slice()].concat());

        // An inverted physical range must return an error rather than underflow.
        assert!(
            SuperPartitionDevice::new(
                device.clone(),
                vec![SuperDeviceRange(std::ops::Range { start: 2000, end: 1000 })]
            )
            .is_err()
        );
    }

    #[fuchsia::test]
    async fn test_target_type_zero_extents_end_to_end() {
        let (device, geometry, first_logical_sector) = init_test_super_device(2048).await;
        let sector_size = SECTOR_SIZE as u64;
        let block_size = BLOCK_SIZE as u64;

        // Poison reserved bytes at physical offset 0..4096 to verify `TARGET_TYPE_ZERO` extents
        // never read from physical offset 0.
        write_pattern(device.as_ref(), 0, &[0xee; BLOCK_SIZE as usize]).await;

        // Slot 0:
        // - `mixed_a`: linear (1 block at sector 2000), zero (1 block), zero (0 sectors),
        //   zero-length linear (0 sectors at sector 3000), out-of-order linear (1 block at sector
        //   1000), trailing zero (1 block).
        // - `leading_zero_a`: leading zero (1 block), then linear (1 block at sector 2000).
        // - `subblock_zero_a`: 1-sector zero extent followed by a 1-block linear extent, and a
        //   7-sector trailing zero extent so total size is 2 blocks (buffer_offset misaligned).
        // - `zeros_only_a`: 2 blocks of `TARGET_TYPE_ZERO`.
        // - `empty_a`: partition with 0 extents.
        let mut builder_0 = MetadataBuilder::new();
        builder_0.add_block_device("super", device.size(), first_logical_sector);
        builder_0.add_group("default", 0);
        builder_0.add_partition("mixed_a", PartitionAttributes::READONLY, 0);
        builder_0.add_extent(8, 2000, 0);
        builder_0.add_zero_extent(8);
        builder_0.add_zero_extent(0);
        builder_0.add_extent(0, 3000, 0);
        builder_0.add_extent(8, 1000, 0);
        builder_0.add_zero_extent(8);

        builder_0.add_partition("leading_zero_a", PartitionAttributes::READONLY, 0);
        builder_0.add_zero_extent(8);
        builder_0.add_extent(8, 2000, 0);

        builder_0.add_partition("subblock_zero_a", PartitionAttributes::READONLY, 0);
        builder_0.add_zero_extent(1);
        builder_0.add_extent(8, 2000, 0);
        builder_0.add_zero_extent(7);

        builder_0.add_partition("zeros_only_a", PartitionAttributes::READONLY, 0);
        builder_0.add_zero_extent(16);

        builder_0.add_partition("empty_a", PartitionAttributes::READONLY, 0);
        write_metadata_to_device(device.as_ref(), &geometry, builder_0, 0).await;

        let mut builder_1 = MetadataBuilder::new();
        builder_1.add_block_device("super", device.size(), first_logical_sector);
        builder_1.add_group("default", 0);
        write_metadata_to_device(device.as_ref(), &geometry, builder_1, 1).await;

        let lin0 = make_block_pattern(1, 0x33);
        let lin1 = make_block_pattern(1, 0x77);
        write_pattern(device.as_ref(), 2000 * sector_size, &lin0).await;
        write_pattern(device.as_ref(), 1000 * sector_size, &lin1).await;

        let super_parser = SuperParser::new(device.clone()).await.expect("SuperParser::new failed");

        // Verify `extents_for_partition` and `extent_locations_for_partition`.
        let slot0 = &super_parser.super_metadata().metadata_slots[0];
        assert!(slot0.extents_for_partition("empty_a").expect("empty_a extents").is_empty());
        assert!(slot0.extents_for_partition("missing_a").is_err());
        assert_eq!(
            slot0.extent_locations_for_partition("mixed_a").expect("mixed_a extent locations"),
            vec![
                Some(SuperDeviceRange(1_024_000..1_028_096)),
                None,
                None,
                Some(SuperDeviceRange(1_536_000..1_536_000)),
                Some(SuperDeviceRange(512_000..516_096)),
                None,
            ]
        );
        assert_eq!(
            slot0
                .extent_locations_for_partition("zeros_only_a")
                .expect("zeros_only_a extent locations"),
            vec![None]
        );

        // `TARGET_TYPE_ZERO` extents (`None`) and zero-length linear extents are omitted from
        // `partition_used_regions_in_bytes`.
        assert_eq!(
            super_parser.partition_used_regions_in_bytes().expect("partition_used_regions"),
            vec![512_000..516_096, 1_024_000..1_028_096]
        );

        let mixed = super_parser.get_sub_partition("mixed_a", 0).expect("get mixed_a");
        assert_eq!(mixed.block_count(), 4);
        assert_eq!(mixed.extents(), vec![1_024_000..1_028_096, 512_000..516_096]);

        // Pre-fill buffer with non-zero bytes to prove `TARGET_TYPE_ZERO` actively zeroes it.
        let mut read_buf = mixed.allocate_buffer(4 * BLOCK_SIZE as usize).await;
        read_buf.fill(0xaa);
        mixed.read(0, read_buf.as_mut()).await.expect("read mixed_a");
        let zero_block = [0u8; BLOCK_SIZE as usize];
        let expected_mixed =
            [lin0.as_slice(), zero_block.as_slice(), lin1.as_slice(), zero_block.as_slice()]
                .concat();
        assert_eq!(read_buf.to_vec(), expected_mixed);

        // Read starting inside the middle zero extent and spanning into the second linear extent.
        let mut mid_buf = mixed.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        mid_buf.fill(0xcc);
        mixed.read(block_size, mid_buf.as_mut()).await.expect("read starting at middle zero");
        assert_eq!(mid_buf.to_vec(), [zero_block.as_slice(), lin1.as_slice()].concat());

        // `get_extents_for_range` succeeds on linear extents and rejects middle/trailing zero gaps.
        assert_eq!(
            mixed.get_extents_for_range(0..block_size).expect("linear extent 0"),
            vec![1_024_000..1_028_096]
        );
        assert_eq!(
            mixed.get_extents_for_range(2 * block_size..3 * block_size).expect("linear extent 1"),
            vec![512_000..516_096]
        );
        mixed
            .get_extents_for_range(block_size..2 * block_size)
            .expect_err("middle zero extent should fail as sparse");
        mixed
            .get_extents_for_range(3 * block_size..4 * block_size)
            .expect_err("trailing zero extent should fail as sparse");
        mixed
            .get_extents_for_range(4 * block_size..5 * block_size)
            .expect_err("past-end range should fail");

        // Leading `TARGET_TYPE_ZERO` extent followed by a linear extent.
        let leading =
            super_parser.get_sub_partition("leading_zero_a", 0).expect("get leading_zero_a");
        assert_eq!(leading.block_count(), 2);
        let mut leading_buf = leading.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        leading_buf.fill(0xdd);
        leading.read(0, leading_buf.as_mut()).await.expect("read leading_zero_a");
        assert_eq!(leading_buf.to_vec(), [zero_block.as_slice(), lin0.as_slice()].concat());
        leading
            .get_extents_for_range(0..block_size)
            .expect_err("leading zero extent should fail as sparse");

        // Sub-block `TARGET_TYPE_ZERO` extent before a block-aligned linear extent must be rejected
        // because the sub-read's `buffer_offset` is not block-aligned.
        let subblock =
            super_parser.get_sub_partition("subblock_zero_a", 0).expect("get subblock_zero_a");
        let mut subblock_buf = subblock.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        subblock
            .read(0, subblock_buf.as_mut())
            .await
            .expect_err("sub-block zero extent before linear extent should fail alignment");

        let zeros_only =
            super_parser.get_sub_partition("zeros_only_a", 0).expect("get zeros_only_a");
        assert_eq!(zeros_only.block_count(), 2);
        assert!(zeros_only.extents().is_empty());
        let mut zero_buf = zeros_only.allocate_buffer(2 * BLOCK_SIZE as usize).await;
        zero_buf.fill(0xbb);
        zeros_only.read(0, zero_buf.as_mut()).await.expect("read zeros_only_a");
        assert_eq!(zero_buf.to_vec(), vec![0u8; 2 * BLOCK_SIZE as usize]);
        zeros_only
            .get_extents_for_range(0..block_size)
            .expect_err("zeros_only range should fail as sparse");
    }

    #[fuchsia::test]
    async fn test_get_sub_partition_rejects_unaligned_logical_block_size_and_bad_slot() {
        let device = Arc::new(FakeDevice::new(512, BLOCK_SIZE));
        let mut geometry = create_geometry();
        geometry.metadata_slot_count = 1;
        geometry.logical_block_size = SECTOR_SIZE;
        geometry.checksum = geometry.compute_checksum();
        {
            let mut geom_buf = device.allocate_buffer(BLOCK_SIZE as usize).await;
            geom_buf.as_mut_ptr_slice().write(geometry);
            device
                .write(PARTITION_RESERVED_BYTES as u64, geom_buf.as_ref())
                .await
                .expect("failed to write geometry");
        }

        let first_logical_sector =
            (RESERVED_AND_GEOMETRIES_SIZE + (METADATA_MAX_SIZE * 2) as u64) / SECTOR_SIZE as u64;
        let mut builder = MetadataBuilder::new();
        builder.add_block_device("super", device.size(), first_logical_sector);
        builder.add_group("default", 0);
        builder.add_partition("system_a", PartitionAttributes::READONLY, 0);
        builder.add_extent(8, first_logical_sector, 0);
        write_metadata_to_device(device.as_ref(), &geometry, builder, 0).await;

        let super_parser = SuperParser::new(device).await.expect("SuperParser::new failed");
        let err = super_parser
            .get_sub_partition("system_a", 0)
            .err()
            .expect("logical_block_size not a multiple of device block_size must return Err");
        assert!(
            err.to_string().contains("must be a multiple of device block size"),
            "got: {err:#}"
        );

        let slot_err = super_parser
            .get_sub_partition("system_a", 1)
            .err()
            .expect("out-of-range slot_index must return Err");
        assert!(slot_err.to_string().contains("Invalid metadata slot index"), "got: {slot_err:#}");
    }
}
