// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! A snapshot represents all the loaded blocks of the VMO in a way that we can reconstruct the
//! implicit tree.

use crate::Inspector;
use crate::reader::LinkValue;
use crate::reader::error::ReaderError;
use crate::reader::readable_tree::SnapshotSource;
use crate::writer::blob_buffer::BLOB_HEADER_SIZE_BYTES;
use diagnostics_hierarchy::{ArrayContent, Property};
use inspect_format::{
    Array, Block, BlockAccessorExt, BlockContainer, BlockIndex, BlockType, Bool, Buffer, Container,
    CopyBytes, Double, Extent, Int, Link, Name, PropertyFormat, ReadBytes, StringRef, Uint,
    Unknown, ValueBlockKind, constants, utils,
};
use std::cmp;

pub use crate::reader::tree_reader::SnapshotTree;

/// Enables to scan all the blocks in a given buffer.
#[derive(Debug)]
pub struct Snapshot {
    /// The buffer read from an Inspect VMO.
    buffer: BackingBuffer,
    /// Logical byte length of the snapshot within `buffer` (always `<= buffer.len()`).
    ///
    /// For frozen mappings whose header `vmo_size` is not page-aligned, `buffer` is mapped up to
    /// the next page boundary while `len` bounds block access to the exact header `vmo_size`.
    len: usize,
}

/// A scanned block.
pub type ScannedBlock<'a, K> = Block<&'a BackingBuffer, K>;

const SNAPSHOT_TRIES: u64 = 1024;

impl Snapshot {
    fn from_buffer(buffer: BackingBuffer) -> Self {
        let len = buffer.len();
        Snapshot { buffer, len }
    }

    /// Returns an iterator that returns all the Blocks in the buffer.
    pub fn scan(&self) -> BlockIterator<'_> {
        BlockIterator::from_buffer_with_length(&self.buffer, self.len)
    }

    /// Gets the block at the given |index|.
    pub fn get_block(&self, index: BlockIndex) -> Result<ScannedBlock<'_, Unknown>, ReaderError> {
        let offset = index.offset();
        if self.len.saturating_sub(offset) < constants::MIN_ORDER_SIZE {
            return Err(ReaderError::GetBlock(index));
        }
        let block = self.buffer.block_at(index);
        if self.len - offset < utils::order_to_size(block.order()) {
            return Err(ReaderError::GetBlock(index));
        }
        Ok(block)
    }

    // =========================================================================
    // Generic snapshot helpers (shared by regular "INSP" VMOs and "BLOB" VMOs)
    //
    // `try_once_*` methods perform a single snapshot attempt and return
    // `Err(ReaderError::InconsistentSnapshot)` immediately if the VMO header is
    // locked or modified concurrently during the read.
    //
    // `try_from_*` methods retry `try_once_*` up to `SNAPSHOT_TRIES` (1024)
    // times to obtain a consistent snapshot under concurrent writer activity.
    // =========================================================================

    /// Performs a single attempt to take a consistent snapshot of `source` with
    /// the given `expected_magic` header word (`"INSP"` or `"BLOB"`), without retrying.
    pub(crate) fn try_once_with_magic_and_callback<F>(
        source: &SnapshotSource,
        expected_magic: u32,
        max_vmo_size: Option<usize>,
        read_callback: &mut F,
    ) -> Result<Snapshot, ReaderError>
    where
        F: FnMut(),
    {
        // Read the generation count one time
        let mut header_bytes: [u8; 32] = [0; 32];
        source.copy_bytes(&mut header_bytes);
        let Some(header_block) = Block::parse_header_with_magic(&header_bytes, expected_magic)
        else {
            return Err(ReaderError::InvalidVmo);
        };
        let Some(generation) = header_block.unlocked_generation_count() else {
            return Err(ReaderError::InconsistentSnapshot);
        };
        // `"BLOB"` headers are always V2 (`HEADER_ORDER`) and must carry a `vmo_size`; only legacy
        // V1 `"INSP"` headers (`order == 0`) omit `vmo_size`.
        let header_vmo_size = header_block.vmo_size()?;
        if expected_magic == constants::BLOB_HEADER_MAGIC_NUMBER && header_vmo_size.is_none() {
            // BLOB VMOs are the only VMOs not subject to a max size in Inspect.
            // Regular INSP VMOs have a set MAX_VMO_SIZE.
            return Err(ReaderError::InvalidVmo);
        }

        if header_block.is_frozen() {
            #[cfg(target_os = "fuchsia")]
            {
                let info = source.info().map_err(ReaderError::Vmo)?;
                if !info.flags.contains(zx::VmoInfoFlags::IMMUTABLE) {
                    return Err(ReaderError::Vmo(zx::Status::BAD_STATE));
                }
            }
            // Clamp the frozen mapping to the page-aligned `header_vmo_size` (bounded by
            // `max_vmo_size`) so sparse VMOs do not map or fault unallocated trailing pages,
            // while setting `len` to the exact `header_vmo_size` to match the copy path.
            // Rounding up to `PAGE_SIZE_BYTES` satisfies `Container::read_only_with_max_size`
            // on Fuchsia (including for non-page-aligned `"BLOB"` logical sizes).
            let aligned_header_size = header_vmo_size.and_then(|size| {
                (size as usize).checked_next_multiple_of(constants::PAGE_SIZE_BYTES)
            });
            let frozen_max_size = match (aligned_header_size, max_vmo_size) {
                (Some(aligned), Some(max_size)) => Some(cmp::min(aligned, max_size)),
                (Some(aligned), None) => Some(aligned),
                (None, max_size) => max_size,
            };
            if let Ok(buffer) = BackingBuffer::try_from_with_max_size(source, frozen_max_size) {
                let len = match header_vmo_size {
                    Some(size) => cmp::min(buffer.len(), size as usize),
                    None => buffer.len(),
                };
                return Ok(Snapshot { buffer, len });
            }
        }

        // Read the buffer
        let mut vmo_size = if let Some(vmo_size) = header_vmo_size {
            cmp::min(vmo_size as usize, source.len())
        } else {
            source.len()
        };
        if let Some(max_size) = max_vmo_size {
            vmo_size = cmp::min(vmo_size, max_size);
        }
        let mut buffer = vec![0u8; vmo_size];
        source.copy_bytes(&mut buffer);
        if cfg!(test) {
            read_callback();
        }

        // Read the generation count one more time to ensure the previous buffer read is
        // consistent. It's safe to unwrap this time, we already checked we can read 32 bytes from
        // the slice.
        source.copy_bytes(&mut header_bytes);
        match header_generation_count_with_magic(&header_bytes, expected_magic) {
            None => Err(ReaderError::InconsistentSnapshot),
            Some(new_generation) if new_generation != generation => {
                Err(ReaderError::InconsistentSnapshot)
            }
            Some(_) => Ok(Snapshot::from_buffer(BackingBuffer::from(buffer))),
        }
    }

    /// Tries to take a consistent snapshot of `source` with the given `expected_magic`
    /// header word, retrying up to `SNAPSHOT_TRIES` times if concurrent writes are detected.
    pub(crate) fn try_from_with_magic_and_callback<F>(
        source: &SnapshotSource,
        expected_magic: u32,
        max_vmo_size: Option<usize>,
        mut read_callback: F,
    ) -> Result<Snapshot, ReaderError>
    where
        F: FnMut(),
    {
        let mut i = 0;
        loop {
            match Snapshot::try_once_with_magic_and_callback(
                source,
                expected_magic,
                max_vmo_size,
                &mut read_callback,
            ) {
                Ok(snapshot) => return Ok(snapshot),
                Err(e) => {
                    if i >= SNAPSHOT_TRIES {
                        return Err(e);
                    }
                }
            };
            i += 1;
        }
    }

    // =========================================================================
    // Regular Inspect VMO ("INSP" header) snapshot methods
    //
    // Regular Inspect VMOs begin with an "INSP" (`HEADER_MAGIC_NUMBER`) header
    // block followed by a buddy-allocated hierarchy of 16-byte blocks. Because
    // block indices are 24-bit values, regular Inspect VMOs are capped at
    // `constants::MAX_VMO_SIZE`. See also the `TryFrom` implementations below.
    // =========================================================================

    /// Try to take a consistent snapshot of the given regular Inspect VMO once,
    /// without retrying if a concurrent write is in progress.
    ///
    /// Returns a Snapshot on success or an Error if a consistent snapshot could not be taken.
    pub fn try_once_from_vmo(source: &SnapshotSource) -> Result<Snapshot, ReaderError> {
        Snapshot::try_once_with_callback(source, &mut || {})
    }

    /// Single-attempt helper for regular Inspect VMOs ("INSP" header), used by tests
    /// to inject a callback between reading the buffer and re-verifying the header.
    fn try_once_with_callback<F>(
        source: &SnapshotSource,
        read_callback: &mut F,
    ) -> Result<Snapshot, ReaderError>
    where
        F: FnMut(),
    {
        Snapshot::try_once_with_magic_and_callback(
            source,
            constants::HEADER_MAGIC_NUMBER,
            Some(constants::MAX_VMO_SIZE),
            read_callback,
        )
    }

    /// Multi-attempt helper for regular Inspect VMOs ("INSP" header) that retries
    /// up to `SNAPSHOT_TRIES` times; backs `Snapshot::try_from`.
    fn try_from_with_callback<F>(
        source: &SnapshotSource,
        read_callback: F,
    ) -> Result<Snapshot, ReaderError>
    where
        F: FnMut(),
    {
        Snapshot::try_from_with_magic_and_callback(
            source,
            constants::HEADER_MAGIC_NUMBER,
            Some(constants::MAX_VMO_SIZE),
            read_callback,
        )
    }

    // =========================================================================
    // Blob VMO ("BLOB" header) snapshot methods
    //
    // Blob VMOs (`BlobProperty`) share the same 32-byte header block format and
    // seqlock/CoW synchronization protocol as regular Inspect VMOs, but use the
    // "BLOB" (`BLOB_HEADER_MAGIC_NUMBER`) magic word and store raw, contiguous
    // payload bytes immediately after the 32-byte header rather than 16-byte
    // Inspect blocks. Because they do not use 24-bit block indices, their size
    // is not capped at `constants::MAX_VMO_SIZE` (`max_vmo_size = None`).
    // =========================================================================

    /// Try to take a consistent snapshot of the given Blob VMO once, without
    /// retrying if a concurrent write is in progress.
    ///
    /// Returns a Snapshot on success or an Error if a consistent snapshot could not be taken.
    pub fn try_once_from_blob_vmo(source: &SnapshotSource) -> Result<Snapshot, ReaderError> {
        Snapshot::try_once_with_magic_and_callback(
            source,
            constants::BLOB_HEADER_MAGIC_NUMBER,
            None,
            &mut || {},
        )
    }

    /// Try to take a consistent snapshot of the given Blob VMO, retrying up to
    /// `SNAPSHOT_TRIES` times if concurrent writes are detected.
    ///
    /// Returns a Snapshot on success or an Error if a consistent snapshot could not be taken.
    pub fn try_from_blob_vmo(source: &SnapshotSource) -> Result<Snapshot, ReaderError> {
        Snapshot::try_from_with_magic_and_callback(
            source,
            constants::BLOB_HEADER_MAGIC_NUMBER,
            None,
            || {},
        )
    }

    /// Returns the raw payload byte slice stored after the 32-byte `"BLOB"` header in a blob
    /// [`Snapshot`], excluding both the header and any trailing page-alignment padding bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ReaderError::InvalidVmo`] if this snapshot does not start with a valid 32-byte
    /// `"BLOB"` header whose `vmo_size` is between 32 bytes and the backing buffer's length.
    pub fn blob_payload(&self) -> Result<&[u8], ReaderError> {
        let payload_len = self.blob_payload_len()?;
        if payload_len == 0 {
            return Ok(&[]);
        }
        self.buffer.get_slice_at(BLOB_HEADER_SIZE_BYTES, payload_len).ok_or(ReaderError::InvalidVmo)
    }

    /// Consumes this blob [`Snapshot`] and returns its raw payload bytes as a `Vec<u8>`,
    /// stripping the 32-byte `"BLOB"` header and any trailing page-alignment padding bytes.
    ///
    /// # Errors
    ///
    /// Returns [`ReaderError::InvalidVmo`] if this snapshot does not start with a valid 32-byte
    /// `"BLOB"` header whose `vmo_size` is between 32 bytes and the backing buffer's length.
    pub fn into_blob_payload(self) -> Result<Vec<u8>, ReaderError> {
        let payload_len = self.blob_payload_len()?;
        if payload_len == 0 {
            return Ok(Vec::new());
        }
        match self.buffer {
            // `BackingBuffer::Bytes` is always an owned heap copy taken during snapshotting (never
            // backed by the original VMO or caller slice), and `into_blob_payload` consumes `self`
            // by value, so stripping the header in place avoids a second heap allocation without
            // mutating the underlying source VMO.
            BackingBuffer::Bytes(mut bytes) => {
                bytes.drain(..BLOB_HEADER_SIZE_BYTES);
                bytes.truncate(payload_len);
                Ok(bytes)
            }
            BackingBuffer::Container(container) => container
                .get_slice_at(BLOB_HEADER_SIZE_BYTES, payload_len)
                .map(|slice| slice.to_vec())
                .ok_or(ReaderError::InvalidVmo),
        }
    }

    fn blob_payload_len(&self) -> Result<usize, ReaderError> {
        if self.len < BLOB_HEADER_SIZE_BYTES {
            return Err(ReaderError::InvalidVmo);
        }
        let header = Block::parse_blob_header(&self.buffer).ok_or(ReaderError::InvalidVmo)?;
        let vmo_size = header.vmo_size()?.ok_or(ReaderError::InvalidVmo)? as usize;
        if vmo_size > self.len {
            return Err(ReaderError::InvalidVmo);
        }
        vmo_size.checked_sub(BLOB_HEADER_SIZE_BYTES).ok_or(ReaderError::InvalidVmo)
    }

    pub(crate) fn get_name(&self, index: BlockIndex) -> Option<String> {
        let block = self.get_block(index).ok()?;
        match block.block_type()? {
            BlockType::Name => self.load_name(block.cast::<Name>().unwrap()),
            BlockType::StringReference => {
                self.load_string_reference(block.cast::<StringRef>().unwrap()).ok()
            }
            _ => None,
        }
    }

    pub(crate) fn load_name(&self, block: ScannedBlock<'_, Name>) -> Option<String> {
        block.contents().ok().map(|s| s.to_string())
    }

    pub(crate) fn load_string_reference(
        &self,
        block: ScannedBlock<'_, StringRef>,
    ) -> Result<String, ReaderError> {
        let mut data = block.inline_data()?.to_vec();
        let total_length = block.total_length();
        if total_length <= data.len() {
            return Ok(String::from_utf8_lossy(&data[..total_length]).to_string());
        }

        let extent_index = block.next_extent();
        let still_to_read_length = total_length - data.len();
        data.append(&mut self.read_extents(still_to_read_length, extent_index)?);

        Ok(String::from_utf8_lossy(&data).to_string())
    }

    pub(crate) fn parse_primitive_property<'a, K>(
        &self,
        block: ScannedBlock<'a, K>,
    ) -> Result<Property, ReaderError>
    where
        ScannedBlock<'a, K>: MakePrimitiveProperty,
        K: ValueBlockKind,
    {
        let name_index = block.name_index();
        let name = self.get_name(name_index).ok_or(ReaderError::ParseName(name_index))?;
        Ok(block.make_property(name))
    }

    pub(crate) fn parse_array_property(
        &self,
        block: ScannedBlock<'_, Array<Unknown>>,
    ) -> Result<Property, ReaderError> {
        let name_index = block.name_index();
        let name = self.get_name(name_index).ok_or(ReaderError::ParseName(name_index))?;
        let array_slots = block.slots();
        // Safety: So long as the array is valid, array_capacity will return a valid value.
        let capacity = block.capacity().ok_or(ReaderError::InvalidVmo)?;
        if capacity < array_slots {
            return Err(ReaderError::AttemptedToReadTooManyArraySlots(block.index()));
        }
        let value_indexes = 0..array_slots;
        let format = block.format().ok_or(ReaderError::InvalidVmo)?;
        let parsed_property = match block.entry_type() {
            Some(BlockType::IntValue) => {
                let block = block.cast_array_unchecked::<Int>();
                let values = value_indexes
                    .map(|i| block.get(i).ok_or(ReaderError::InvalidVmo))
                    .collect::<Result<Vec<i64>, _>>()?;
                Property::IntArray(
                    name,
                    // Safety: if the block is an array, it must have an array format.
                    // We have already verified it is an array.
                    ArrayContent::new(values, format)?,
                )
            }
            Some(BlockType::UintValue) => {
                let block = block.cast_array_unchecked::<Uint>();
                let values = value_indexes
                    .map(|i| block.get(i).ok_or(ReaderError::InvalidVmo))
                    .collect::<Result<Vec<u64>, _>>()?;
                Property::UintArray(
                    name,
                    // Safety: if the block is an array, it must have an array format.
                    // We have already verified it is an array.
                    ArrayContent::new(values, format)?,
                )
            }
            Some(BlockType::DoubleValue) => {
                let block = block.cast_array_unchecked::<Double>();
                let values = value_indexes
                    .map(|i| block.get(i).ok_or(ReaderError::InvalidVmo))
                    .collect::<Result<Vec<f64>, _>>()?;
                Property::DoubleArray(
                    name,
                    // Safety: if the block is an array, it must have an array format.
                    // We have already verified it is an array.
                    ArrayContent::new(values, format)?,
                )
            }
            Some(BlockType::StringReference) => {
                let block = block.cast_array_unchecked::<StringRef>();
                let values = value_indexes
                    .map(|value_index| {
                        let string_idx = block
                            .get_string_index_at(value_index)
                            .ok_or(ReaderError::InvalidVmo)?;
                        // default initialize unset values -- 0 index is never a string, it is always
                        // the header block
                        if string_idx == BlockIndex::EMPTY {
                            return Ok(String::new());
                        }

                        let ref_block = self
                            .get_block(string_idx)?
                            .cast::<StringRef>()
                            .ok_or(ReaderError::InvalidVmo)?;
                        self.load_string_reference(ref_block)
                    })
                    .collect::<Result<Vec<String>, _>>()?;
                Property::StringList(name, values)
            }
            _ => return Err(ReaderError::UnexpectedArrayEntryFormat(block.entry_type_raw())),
        };
        Ok(parsed_property)
    }

    pub(crate) fn parse_property(
        &self,
        block: ScannedBlock<'_, Buffer>,
    ) -> Result<Property, ReaderError> {
        let name_index = block.name_index();
        let name = self.get_name(name_index).ok_or(ReaderError::ParseName(name_index))?;
        let data_index = block.extent_index();
        match block.format().ok_or(ReaderError::InvalidVmo)? {
            PropertyFormat::String => {
                let total_length = block.total_length();
                let buffer = self.read_extents(total_length, data_index)?;
                Ok(Property::String(name, String::from_utf8_lossy(&buffer).to_string()))
            }
            PropertyFormat::Bytes => {
                let total_length = block.total_length();
                let buffer = self.read_extents(total_length, data_index)?;
                Ok(Property::Bytes(name, buffer))
            }
            PropertyFormat::StringReference => {
                let data_head = self
                    .get_block(data_index)?
                    .cast::<StringRef>()
                    .ok_or(ReaderError::InvalidVmo)?;
                Ok(Property::String(name, self.load_string_reference(data_head)?))
            }
        }
    }

    pub(crate) fn parse_link(
        &self,
        block: ScannedBlock<'_, Link>,
    ) -> Result<LinkValue, ReaderError> {
        let name_index = block.name_index();
        let name = self.get_name(name_index).ok_or(ReaderError::ParseName(name_index))?;
        let link_content_index = block.content_index();
        let content =
            self.get_name(link_content_index).ok_or(ReaderError::ParseName(link_content_index))?;
        let disposition = block.link_node_disposition().ok_or(ReaderError::InvalidVmo)?;
        Ok(LinkValue { name, content, disposition })
    }

    // Incrementally add the contents of each extent in the extent linked list
    // until we reach the last extent or the maximum expected length.
    pub(crate) fn read_extents(
        &self,
        total_length: usize,
        first_extent: BlockIndex,
    ) -> Result<Vec<u8>, ReaderError> {
        if total_length > self.len {
            return Err(ReaderError::InvalidVmo);
        }
        let mut buffer = vec![0u8; total_length];
        let mut offset = 0;
        let mut extent_index = first_extent;
        while extent_index != BlockIndex::EMPTY && offset < total_length {
            let extent = self
                .get_block(extent_index)
                .and_then(|b| b.cast::<Extent>().ok_or(ReaderError::InvalidVmo))?;
            let content = extent.contents()?;
            if content.is_empty() {
                break;
            }
            let extent_length = cmp::min(total_length - offset, content.len());
            buffer[offset..offset + extent_length].copy_from_slice(&content[..extent_length]);
            offset += extent_length;
            extent_index = extent.next_extent();
        }

        Ok(buffer)
    }

    // Used for snapshot tests.
    #[cfg(test)]
    pub fn build(bytes: &[u8]) -> Self {
        Snapshot::from_buffer(BackingBuffer::from(bytes.to_vec()))
    }
}

/// Parses the HEADER block with `expected_magic` and returns its generation count
/// if the header is valid and unlocked (even generation count).
fn header_generation_count_with_magic<T: ReadBytes>(bytes: &T, expected_magic: u32) -> Option<u64> {
    Block::parse_header_with_magic(bytes, expected_magic)?.unlocked_generation_count()
}

/// Reads the given bytes as a regular Inspect VMO ("INSP") HEADER block and returns the
/// generation count if the header is valid and nobody is writing to it.
fn header_generation_count<T: ReadBytes>(bytes: &T) -> Option<u64> {
    header_generation_count_with_magic(bytes, constants::HEADER_MAGIC_NUMBER)
}

// =============================================================================
// `TryFrom` implementations for regular Inspect VMOs ("INSP" header)
// =============================================================================

/// Construct a snapshot of a regular Inspect VMO from a byte vector.
impl TryFrom<Vec<u8>> for Snapshot {
    type Error = ReaderError;

    fn try_from(bytes: Vec<u8>) -> Result<Self, Self::Error> {
        if header_generation_count(&bytes).is_some() {
            Ok(Snapshot::from_buffer(BackingBuffer::from(bytes)))
        } else {
            Err(ReaderError::MissingHeaderOrLocked)
        }
    }
}

impl TryFrom<&Inspector> for Snapshot {
    type Error = ReaderError;

    fn try_from(inspector: &Inspector) -> Result<Self, Self::Error> {
        let handle = inspector.get_storage_handle();
        let storage = handle.as_ref().ok_or(ReaderError::NoOpInspector)?;
        Snapshot::try_from_with_callback(storage, || {})
    }
}

#[cfg(target_os = "fuchsia")]
impl TryFrom<&zx::Vmo> for Snapshot {
    type Error = ReaderError;

    fn try_from(vmo: &zx::Vmo) -> Result<Self, Self::Error> {
        Snapshot::try_from_with_callback(vmo, || {})
    }
}

#[cfg(not(target_os = "fuchsia"))]
impl TryFrom<&Vec<u8>> for Snapshot {
    type Error = ReaderError;

    fn try_from(buffer: &Vec<u8>) -> Result<Self, Self::Error> {
        Snapshot::try_from_with_callback(buffer, || {})
    }
}

/// Iterates over a byte array containing Inspect API blocks and returns the
/// blocks in order.
pub struct BlockIterator<'a> {
    /// Current offset at which the iterator is reading.
    offset: usize,

    /// Upper byte bound for scanning within `container`.
    len: usize,

    /// The bytes being read.
    container: &'a BackingBuffer,
}

impl<'a> BlockIterator<'a> {
    fn from_buffer_with_length(container: &'a BackingBuffer, len: usize) -> Self {
        BlockIterator { offset: 0, len: cmp::min(len, container.len()), container }
    }
}

impl<'a> From<&'a BackingBuffer> for BlockIterator<'a> {
    fn from(container: &'a BackingBuffer) -> Self {
        Self::from_buffer_with_length(container, container.len())
    }
}

impl<'a> Iterator for BlockIterator<'a> {
    type Item = ScannedBlock<'a, Unknown>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.len.saturating_sub(self.offset) < constants::MIN_ORDER_SIZE {
            return None;
        }
        let index = BlockIndex::from_offset(self.offset);
        let block = self.container.block_at(index);
        let size = utils::order_to_size(block.order());
        if self.len - self.offset < size {
            return None;
        }
        self.offset += size;
        Some(block)
    }
}

#[derive(Debug)]
pub enum BackingBuffer {
    Bytes(Vec<u8>),
    Container(Container),
}

impl BackingBuffer {
    pub fn try_from_with_max_size(
        source: &SnapshotSource,
        max_size: Option<usize>,
    ) -> Result<Self, ReaderError> {
        #[cfg(target_os = "fuchsia")]
        let container = Container::read_only_with_max_size(source, max_size)?;
        #[cfg(not(target_os = "fuchsia"))]
        let container = Container::read_only_with_max_size(source, max_size);
        Ok(BackingBuffer::Container(container))
    }
}

impl From<Vec<u8>> for BackingBuffer {
    fn from(v: Vec<u8>) -> Self {
        BackingBuffer::Bytes(v)
    }
}

impl ReadBytes for BackingBuffer {
    fn get_slice_at(&self, offset: usize, size: usize) -> Option<&[u8]> {
        match &self {
            BackingBuffer::Container(m) => m.get_slice_at(offset, size),
            BackingBuffer::Bytes(b) => b.get_slice_at(offset, size),
        }
    }
}

impl BlockContainer for BackingBuffer {
    type Data = Self;
    type ShareableData = ();

    fn len(&self) -> usize {
        match &self {
            BackingBuffer::Container(m) => m.len(),
            BackingBuffer::Bytes(v) => v.len(),
        }
    }
}

pub(crate) trait MakePrimitiveProperty {
    fn make_property(&self, name: String) -> Property;
}

impl MakePrimitiveProperty for ScannedBlock<'_, Int> {
    fn make_property(&self, name: String) -> Property {
        Property::Int(name, self.value())
    }
}

impl MakePrimitiveProperty for ScannedBlock<'_, Uint> {
    fn make_property(&self, name: String) -> Property {
        Property::Uint(name, self.value())
    }
}

impl MakePrimitiveProperty for ScannedBlock<'_, Double> {
    fn make_property(&self, name: String) -> Property {
        Property::Double(name, self.value())
    }
}

impl MakePrimitiveProperty for ScannedBlock<'_, Bool> {
    fn make_property(&self, name: String) -> Property {
        Property::Bool(name, self.value())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Error;
    use assert_matches::assert_matches;
    use inspect_format::{BlockAccessorMutExt, Header, WriteBytes};

    const PAGE_SIZE: u32 = constants::PAGE_SIZE_BYTES as u32;
    const MAX_VMO_SIZE: u32 = constants::MAX_VMO_SIZE as u32;
    const BLOB_HEADER_SIZE: u32 = BLOB_HEADER_SIZE_BYTES as u32;

    #[cfg(target_os = "fuchsia")]
    macro_rules! get_snapshot {
        ($container:ident, $storage:expr, $callback:expr) => {
            Snapshot::try_from_with_callback(&$storage, $callback)
        };
    }

    #[cfg(not(target_os = "fuchsia"))]
    macro_rules! get_snapshot {
        ($container:ident, $storage:expr, $callback:expr) => {{
            let _storage = $storage;
            let slice = $container.get_slice($container.len()).unwrap().to_vec();
            Snapshot::try_from_with_callback(&slice, $callback)
        }};
    }

    #[cfg(target_os = "fuchsia")]
    macro_rules! get_source {
        ($container:ident, $storage:expr) => {
            $storage
        };
    }

    #[cfg(not(target_os = "fuchsia"))]
    macro_rules! get_source {
        ($container:ident, $storage:expr) => {{
            let _storage = $storage;
            $container.get_slice($container.len()).unwrap().to_vec()
        }};
    }

    #[fuchsia::test]
    fn test_string_reference_short_total_length() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;

        let mut str_block = Block::free(&mut container, 2.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_string_reference();
        str_block.write_inline(b"hello");
        str_block.set_total_length(0);

        let snapshot = get_snapshot!(container, storage, || {})?;
        let name = snapshot.get_name(2.into());
        assert_eq!(name, Some("".to_string()));

        Ok(())
    }

    #[fuchsia::test]
    fn scan() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        let _ = Block::free(&mut container, 2.into(), 2, BlockIndex::EMPTY)?
            .become_reserved()
            .become_extent(6.into());
        let _ = Block::free(&mut container, 6.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(1, 3.into(), 4.into());

        let snapshot = get_snapshot!(container, storage, || {})?;

        // Scan blocks
        let mut blocks = snapshot.scan();

        let block = blocks.next().unwrap().cast::<Header>().unwrap();
        assert_eq!(block.block_type(), Some(BlockType::Header));
        assert_eq!(*block.index(), 0);
        assert_eq!(block.order(), constants::HEADER_ORDER);
        assert_eq!(block.magic_number(), constants::HEADER_MAGIC_NUMBER);
        assert_eq!(block.version(), constants::HEADER_VERSION_NUMBER);

        let block = blocks.next().unwrap().cast::<Extent>().unwrap();
        assert_eq!(block.block_type(), Some(BlockType::Extent));
        assert_eq!(*block.index(), 2);
        assert_eq!(block.order(), 2);
        assert_eq!(*block.next_extent(), 6);

        let block = blocks.next().unwrap().cast::<Int>().unwrap();
        assert_eq!(block.block_type(), Some(BlockType::IntValue));
        assert_eq!(*block.index(), 6);
        assert_eq!(block.order(), 0);
        assert_eq!(*block.name_index(), 3);
        assert_eq!(*block.parent_index(), 4);
        assert_eq!(block.value(), 1);

        assert!(blocks.all(|b| b.block_type() == Some(BlockType::Free)));

        // Verify get_block
        assert_eq!(snapshot.get_block(0.into()).unwrap().block_type(), Some(BlockType::Header));
        assert_eq!(snapshot.get_block(2.into()).unwrap().block_type(), Some(BlockType::Extent));
        assert_eq!(snapshot.get_block(6.into()).unwrap().block_type(), Some(BlockType::IntValue));
        assert_eq!(snapshot.get_block(7.into()).unwrap().block_type(), Some(BlockType::Free));
        let bad_index = BlockIndex::from(4096);
        assert_matches!(
            snapshot.get_block(bad_index),
            Err(ReaderError::GetBlock(index)) if index == bad_index
        );

        Ok(())
    }

    #[fuchsia::test]
    fn scan_bad_header() -> Result<(), Error> {
        let (mut container, storage) = Container::read_and_write(4096).unwrap();

        // create a header block with an invalid version number
        container.copy_from_slice(&[
            0x00, /* order/reserved */
            0x02, /* type */
            0xff, /* invalid version number */
            b'I', b'N', b'S', b'P',
        ]);
        assert!(get_snapshot!(container, storage, || {}).is_err());
        Ok(())
    }

    #[fuchsia::test]
    fn invalid_type() -> Result<(), Error> {
        let (mut container, storage) = Container::read_and_write(4096).unwrap();
        container.copy_from_slice(&[0x00, 0xff, 0x01]);
        assert!(get_snapshot!(container, storage, || {}).is_err());
        Ok(())
    }

    #[fuchsia::test]
    fn invalid_order() -> Result<(), Error> {
        let (mut container, storage) = Container::read_and_write(4096).unwrap();
        container.copy_from_slice(&[0xff, 0xff]);
        assert!(get_snapshot!(container, storage, || {}).is_err());
        Ok(())
    }

    #[fuchsia::test]
    fn invalid_pending_write() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let mut header = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        header.lock();
        let mut full_copy_performed = false;
        assert!(
            get_snapshot!(container, storage, || {
                full_copy_performed = true;
            })
            .is_err()
        );
        assert!(!full_copy_performed);
        Ok(())
    }

    #[fuchsia::test]
    fn invalid_magic_number() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let mut header = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        header.set_magic(3);
        assert!(get_snapshot!(container, storage, || {}).is_err());
        Ok(())
    }

    #[fuchsia::test]
    fn invalid_generation_count() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        let result = get_snapshot!(container, storage, || {
            let mut header = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER);
            header.lock();
            header.unlock();
        });
        #[cfg(target_os = "fuchsia")]
        assert!(result.is_err());
        // When in the host, we don't have underlying shared memory, so this can't fail as we
        // had already cloned the underlying vector.
        #[cfg(not(target_os = "fuchsia"))]
        assert!(result.is_ok());
        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_from_few_bytes() {
        let values = (0u8..16).collect::<Vec<u8>>();
        assert!(Snapshot::try_from(values.clone()).is_err());
        assert!(Snapshot::try_from(values).is_err());
        assert!(Snapshot::try_from(vec![]).is_err());
        assert!(Snapshot::try_from(vec![0u8, 1, 2, 3, 4]).is_err());
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, parent_storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        container.copy_from_slice_at(8, &[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        let snapshot;
        #[cfg(target_os = "fuchsia")]
        {
            let storage = parent_storage.create_child(
                zx::VmoChildOptions::SNAPSHOT | zx::VmoChildOptions::NO_WRITE,
                0,
                size as u64,
            )?;
            snapshot = get_snapshot!(container, storage, || {})?;
        };
        #[cfg(not(target_os = "fuchsia"))]
        {
            // Silence unused variable warning, which happens to be set to a unit value.
            #[allow(clippy::let_unit_value)]
            let _ = parent_storage;
            snapshot = get_snapshot!(container, (), || {})?
        };
        assert!(matches!(snapshot.buffer, BackingBuffer::Container(_)));

        let (mut container2, storage2) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container2,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        container2.copy_from_slice_at(8, &[2u8; 8]);
        let snapshot = get_snapshot!(container2, storage2, || {})?;
        assert!(matches!(snapshot.buffer, BackingBuffer::Bytes(_)));

        Ok(())
    }

    // Check that snapshot fails if the VMO is frozen but not immutable.
    // This test is only valid on Fuchsia, where VMOs can be used.
    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    fn snapshot_frozen_mutable_vmo_fails() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        container.copy_from_slice_at(8, &[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        assert_matches!(
            get_snapshot!(container, storage, || {}),
            Err(ReaderError::Vmo(zx::Status::BAD_STATE))
        );

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_vmo_with_unused_space() -> Result<(), Error> {
        let size = 4 * constants::PAGE_SIZE_BYTES;
        let (mut container, storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(PAGE_SIZE)?;

        let snapshot = get_snapshot!(container, storage, || {})?;
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_vmo_with_header_size_larger_than_vmo_size() -> Result<(), Error> {
        let size = constants::PAGE_SIZE_BYTES;
        let (mut container, storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(MAX_VMO_SIZE)?;

        let snapshot = get_snapshot!(container, storage, || {})?;
        assert_eq!(snapshot.buffer.len(), size);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_vmo_with_very_large_vmo() -> Result<(), Error> {
        let size: u32 = 2 * MAX_VMO_SIZE;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;

        let snapshot = get_snapshot!(container, storage, || {})?;
        assert_eq!(snapshot.buffer.len(), constants::MAX_VMO_SIZE);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_with_very_large_vmo() -> Result<(), Error> {
        let size: u32 = 2 * MAX_VMO_SIZE;
        let (mut container, parent_storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;
        container.copy_from_slice_at(8, &[0xFE, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);

        let snapshot;
        #[cfg(target_os = "fuchsia")]
        {
            let storage = parent_storage.create_child(
                zx::VmoChildOptions::SNAPSHOT | zx::VmoChildOptions::NO_WRITE,
                0,
                size as u64,
            )?;
            snapshot = get_snapshot!(container, storage, || {})?;
        };
        #[cfg(not(target_os = "fuchsia"))]
        {
            // Silence unused variable warning, which happens to be set to a unit value.
            #[allow(clippy::let_unit_value)]
            let _ = parent_storage;
            snapshot = get_snapshot!(container, (), || {})?;
        };
        assert!(matches!(snapshot.buffer, BackingBuffer::Container(_)));
        assert_eq!(snapshot.buffer.len(), constants::MAX_VMO_SIZE);

        Ok(())
    }

    #[cfg(target_os = "fuchsia")]
    fn get_frozen_source(
        _container: &Container,
        parent_storage: &zx::Vmo,
        size: usize,
    ) -> Result<SnapshotSource, Error> {
        Ok(parent_storage.create_child(
            zx::VmoChildOptions::SNAPSHOT | zx::VmoChildOptions::NO_WRITE,
            0,
            size as u64,
        )?)
    }

    #[cfg(not(target_os = "fuchsia"))]
    fn get_frozen_source(
        container: &Container,
        _parent_storage: &(),
        size: usize,
    ) -> Result<SnapshotSource, Error> {
        Ok(container.get_slice(size).unwrap().to_vec())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_does_not_read_blocks_past_stated_header_size() -> Result<(), Error> {
        let size = 4 * constants::PAGE_SIZE_BYTES;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(PAGE_SIZE)?;
        let out_of_range = BlockIndex::from_offset(constants::PAGE_SIZE_BYTES);
        let _ = Block::free(&mut container, out_of_range, 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(99, 0.into(), 0.into());
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);
        assert_eq!(snapshot.len, constants::PAGE_SIZE_BYTES);
        assert!(snapshot.scan().all(|b| b.index().offset() < constants::PAGE_SIZE_BYTES));
        assert_matches!(
            snapshot.get_block(out_of_range),
            Err(ReaderError::GetBlock(index)) if index == out_of_range
        );

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_bounds_reads_to_non_page_aligned_header_size() -> Result<(), Error> {
        // Because VMO mappings must be page-aligned, a 48-byte header `vmo_size` in a 2-page VMO
        // still maps 1 full page (4096 bytes), but `scan()`, `get_block()`, and `read_extents()`
        // must stop at byte 48 (including block 2 at 32..48, excluding block 3 at 48..64).
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let header_vmo_size: u32 = 48;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(header_vmo_size)?;
        let _ = Block::free(&mut container, 2.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(1, 0.into(), 0.into());
        let _ = Block::free(&mut container, 3.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(2, 0.into(), 0.into());
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);
        assert_eq!(snapshot.len, header_vmo_size as usize);
        let indices: Vec<u32> = snapshot.scan().map(|b| *b.index()).collect();
        assert_eq!(indices, vec![0, 2]);
        assert!(snapshot.get_block(2.into()).is_ok());
        assert_matches!(
            snapshot.get_block(3.into()),
            Err(ReaderError::GetBlock(index)) if *index == 3
        );
        assert_matches!(snapshot.read_extents(49, 2.into()), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_rejects_block_straddling_unaligned_header_size() -> Result<(), Error> {
        // Header size 52 is not divisible by 16: block 2 (32..48) fits, while block 3 (48..64)
        // starts before byte 52 but extends past it and must be rejected by both `scan()` and
        // `get_block()`.
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let header_vmo_size: u32 = 52;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(header_vmo_size)?;
        let _ = Block::free(&mut container, 2.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(1, 0.into(), 0.into());
        let _ = Block::free(&mut container, 3.into(), 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_int_value(2, 0.into(), 0.into());
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);
        assert_eq!(snapshot.len, header_vmo_size as usize);
        let indices: Vec<u32> = snapshot.scan().map(|b| *b.index()).collect();
        assert_eq!(indices, vec![0, 2]);
        assert!(snapshot.get_block(2.into()).is_ok());
        assert_matches!(
            snapshot.get_block(3.into()),
            Err(ReaderError::GetBlock(index)) if *index == 3
        );

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_rejects_multi_order_block_straddling_header_size() -> Result<(), Error> {
        // An order-1 (32-byte) block at index 2 (32..64) has >= MIN_ORDER_SIZE bytes before byte
        // 48, but its full size extends past `header_vmo_size` and must be rejected.
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let header_vmo_size: u32 = 48;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(header_vmo_size)?;
        let _ = Block::free(&mut container, 2.into(), 1, BlockIndex::EMPTY)?
            .become_reserved()
            .become_extent(BlockIndex::EMPTY);
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);
        assert_eq!(snapshot.len, header_vmo_size as usize);
        let indices: Vec<u32> = snapshot.scan().map(|b| *b.index()).collect();
        assert_eq!(indices, vec![0]);
        assert_matches!(
            snapshot.get_block(2.into()),
            Err(ReaderError::GetBlock(index)) if *index == 2
        );

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_clamps_oversized_header_size_to_vmo_size() -> Result<(), Error> {
        let size = constants::PAGE_SIZE_BYTES;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(MAX_VMO_SIZE)?;
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), size);
        assert_eq!(snapshot.len, size);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_with_zero_header_size_produces_empty_snapshot() -> Result<(), Error> {
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(0)?;
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        // On Fuchsia, mapping a 0-byte VMO fails with `INVALID_ARGS` and falls back to the copy
        // path (`BackingBuffer::Bytes`); on host, `portable::Container` allows an empty slice.
        #[cfg(target_os = "fuchsia")]
        assert_matches!(snapshot.buffer, BackingBuffer::Bytes(_));
        #[cfg(not(target_os = "fuchsia"))]
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), 0);
        assert_eq!(snapshot.len, 0);
        assert!(snapshot.scan().next().is_none());

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_vmo_without_header_size_maps_full_vmo() -> Result<(), Error> {
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let (mut container, parent_storage) = Container::read_and_write(size).unwrap();
        let mut header = Block::free(&mut container, BlockIndex::HEADER, 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_inspect_header(PAGE_SIZE)?;
        header.set_order(0)?;
        let _ = header.freeze();

        let source = get_frozen_source(&container, &parent_storage, size)?;
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), size);
        assert_eq!(snapshot.len, size);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_blob_vmo_maps_only_pages_needed_for_header_size() -> Result<(), Error> {
        let allocated_size = 4 * constants::PAGE_SIZE_BYTES;
        let payload = b"hello";
        let logical_size: u32 = BLOB_HEADER_SIZE + payload.len() as u32;
        let (mut container, parent_storage) = Container::read_and_write(allocated_size).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(logical_size)?;
        container.copy_from_slice_at(BLOB_HEADER_SIZE_BYTES, payload);
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        let source = get_frozen_source(&container, &parent_storage, allocated_size)?;
        let snapshot = Snapshot::try_from_blob_vmo(&source)?;
        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), constants::PAGE_SIZE_BYTES);
        assert_eq!(snapshot.len, logical_size as usize);
        assert_eq!(snapshot.blob_payload()?, payload);

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_vmo_with_header_without_size_info() -> Result<(), Error> {
        let size = 2 * constants::PAGE_SIZE_BYTES;
        let (mut container, storage) = Container::read_and_write(size).unwrap();
        let mut header = Block::free(&mut container, BlockIndex::HEADER, 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_inspect_header(PAGE_SIZE)?;
        header.set_order(0)?;

        let snapshot = get_snapshot!(container, storage, || {})?;
        assert_eq!(snapshot.buffer.len(), size);

        Ok(())
    }

    #[fuchsia::test]
    fn valid_main_vmo_does_not_snapshot_with_blob_vmo_method() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(size)?;

        let source = get_source!(container, storage);
        assert!(Snapshot::try_once_from_vmo(&source).is_ok());
        assert!(Snapshot::try_from(&source).is_ok());

        assert_matches!(Snapshot::try_once_from_blob_vmo(&source), Err(ReaderError::InvalidVmo));
        assert_matches!(Snapshot::try_from_blob_vmo(&source), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[fuchsia::test]
    fn valid_blob_vmo_does_not_snapshot_with_main_vmo_method() -> Result<(), Error> {
        let size: u32 = 4096;
        let (mut container, storage) = Container::read_and_write(size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(size)?;

        let source = get_source!(container, storage);
        assert!(Snapshot::try_once_from_blob_vmo(&source).is_ok());
        assert!(Snapshot::try_from_blob_vmo(&source).is_ok());

        assert_matches!(Snapshot::try_once_from_vmo(&source), Err(ReaderError::InvalidVmo));
        assert_matches!(Snapshot::try_from(&source), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[cfg(target_os = "fuchsia")]
    #[fuchsia::test]
    fn blob_payload_strips_header_and_page_padding() -> Result<(), Error> {
        let allocated_size = constants::PAGE_SIZE_BYTES;
        let payload = b"non_aligned_payload";
        let logical_size: u32 = BLOB_HEADER_SIZE + payload.len() as u32;
        let (mut container, parent_storage) = Container::read_and_write(allocated_size).unwrap();

        // Fill the entire 4 KiB page with sentinel bytes first so any leaked padding is caught.
        container.get_slice_mut_at(0, allocated_size).unwrap().fill(0xAA);
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(logical_size)?;
        container.copy_from_slice_at(BLOB_HEADER_SIZE_BYTES, payload);

        // Capture the full underlying bytes before calling `into_blob_payload` so we can verify
        // the source VMO (header, payload, and padding) is never modified.
        let expected_unfrozen_raw = container.get_slice_at(0, allocated_size).unwrap().to_vec();

        // 1. Unfrozen snapshot (`BackingBuffer::Bytes`).
        let unfrozen_snapshot = Snapshot::try_from_blob_vmo(&parent_storage)?;
        assert_matches!(unfrozen_snapshot.buffer, BackingBuffer::Bytes(_));
        assert_eq!(unfrozen_snapshot.blob_payload()?, payload);
        assert_eq!(unfrozen_snapshot.into_blob_payload()?, payload);
        assert_eq!(container.get_slice_at(0, allocated_size).unwrap(), &expected_unfrozen_raw[..]);

        // 2. Frozen CoW snapshot (`BackingBuffer::Container`, whose `.len()` is 4096).
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();
        let expected_frozen_raw = container.get_slice_at(0, allocated_size).unwrap().to_vec();
        let frozen_source = parent_storage.create_child(
            zx::VmoChildOptions::SNAPSHOT | zx::VmoChildOptions::NO_WRITE,
            0,
            allocated_size as u64,
        )?;
        let frozen_snapshot = Snapshot::try_from_blob_vmo(&frozen_source)?;
        assert_matches!(frozen_snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(frozen_snapshot.blob_payload()?, payload);
        assert_eq!(frozen_snapshot.into_blob_payload()?, payload);
        let mut actual_frozen_raw = vec![0u8; allocated_size];
        frozen_source.read(&mut actual_frozen_raw, 0)?;
        assert_eq!(actual_frozen_raw, expected_frozen_raw);
        assert_eq!(container.get_slice_at(0, allocated_size).unwrap(), &expected_frozen_raw[..]);

        Ok(())
    }

    #[cfg(not(target_os = "fuchsia"))]
    #[fuchsia::test]
    fn blob_payload_strips_header() -> Result<(), Error> {
        // Notice that on non-fuchsia targets we do not allocate padding bytes because of page
        // alignment, so all the logic from the test above that deals with page alignment
        // padding has been dropped for clarity.
        let payload = b"payload";
        let size: u32 = BLOB_HEADER_SIZE + payload.len() as u32;
        let (mut container, ()) = Container::read_and_write(size as usize).unwrap();

        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(size)?;
        container.copy_from_slice_at(BLOB_HEADER_SIZE_BYTES, payload);

        // 1. Unfrozen snapshot (`BackingBuffer::Bytes`).
        let unfrozen_source = container.get_slice(container.len()).unwrap().to_vec();
        let expected_unfrozen_raw = unfrozen_source.clone();
        let unfrozen_snapshot = Snapshot::try_from_blob_vmo(&unfrozen_source)?;
        assert_matches!(unfrozen_snapshot.buffer, BackingBuffer::Bytes(_));
        assert_eq!(unfrozen_snapshot.blob_payload()?, payload);
        assert_eq!(unfrozen_snapshot.into_blob_payload()?, payload);
        assert_eq!(unfrozen_source, expected_unfrozen_raw);

        // 2. Frozen snapshot (`BackingBuffer::Container`).
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();
        let frozen_source = container.get_slice(container.len()).unwrap().to_vec();
        let expected_frozen_raw = frozen_source.clone();
        let frozen_snapshot = Snapshot::try_from_blob_vmo(&frozen_source)?;
        assert_matches!(frozen_snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(frozen_snapshot.blob_payload()?, payload);
        assert_eq!(frozen_snapshot.into_blob_payload()?, payload);
        assert_eq!(frozen_source, expected_frozen_raw);

        Ok(())
    }

    #[fuchsia::test]
    fn blob_payload_empty() -> Result<(), Error> {
        let (mut container, storage) =
            Container::read_and_write(constants::PAGE_SIZE_BYTES).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(BLOB_HEADER_SIZE)?;
        let source = get_source!(container, storage);
        let snapshot = Snapshot::try_from_blob_vmo(&source)?;
        assert!(snapshot.blob_payload()?.is_empty());
        assert!(snapshot.into_blob_payload()?.is_empty());

        Ok(())
    }

    #[fuchsia::test]
    fn blob_payload_rejects_inspect_header() -> Result<(), Error> {
        let (mut container, storage) =
            Container::read_and_write(constants::PAGE_SIZE_BYTES).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_inspect_header(PAGE_SIZE)?;
        let source = get_source!(container, storage);
        let snapshot = Snapshot::try_from(&source)?;
        assert_matches!(snapshot.blob_payload(), Err(ReaderError::InvalidVmo));
        assert_matches!(snapshot.into_blob_payload(), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[fuchsia::test]
    fn blob_payload_rejects_vmo_size_smaller_than_header() -> Result<(), Error> {
        let (mut container, storage) =
            Container::read_and_write(constants::PAGE_SIZE_BYTES).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(16)?;
        let source = get_source!(container, storage);
        let snapshot = Snapshot::try_from_blob_vmo(&source)?;
        assert_matches!(snapshot.blob_payload(), Err(ReaderError::InvalidVmo));
        assert_matches!(snapshot.into_blob_payload(), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[fuchsia::test]
    fn snapshot_frozen_blob_vmo_does_not_clamp_to_max_vmo_size() -> Result<(), Error> {
        let allocated_size: u32 = MAX_VMO_SIZE + PAGE_SIZE;
        let tail = b"beyond_max_vmo_size";
        let (mut container, parent_storage) =
            Container::read_and_write(allocated_size as usize).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(allocated_size)?;
        container.copy_from_slice_at(allocated_size as usize - tail.len(), tail);
        let _ = container.block_at_unchecked_mut::<Header>(BlockIndex::HEADER).freeze();

        #[cfg(target_os = "fuchsia")]
        let snapshot = {
            let frozen_source = parent_storage.create_child(
                zx::VmoChildOptions::SNAPSHOT | zx::VmoChildOptions::NO_WRITE,
                0,
                allocated_size as u64,
            )?;
            Snapshot::try_from_blob_vmo(&frozen_source)?
        };
        #[cfg(not(target_os = "fuchsia"))]
        let snapshot = {
            #[allow(clippy::let_unit_value)]
            let _ = parent_storage;
            let frozen_source = container.get_slice(container.len()).unwrap().to_vec();
            Snapshot::try_from_blob_vmo(&frozen_source)?
        };

        assert_matches!(snapshot.buffer, BackingBuffer::Container(_));
        assert_eq!(snapshot.buffer.len(), allocated_size as usize);
        let payload = snapshot.blob_payload()?;
        assert_eq!(&payload[payload.len() - tail.len()..], tail);

        Ok(())
    }

    #[fuchsia::test]
    fn blob_snapshot_rejects_header_without_size_info() -> Result<(), Error> {
        let (mut container, storage) =
            Container::read_and_write(constants::PAGE_SIZE_BYTES).unwrap();
        let mut header = Block::free(&mut container, BlockIndex::HEADER, 0, BlockIndex::EMPTY)?
            .become_reserved()
            .become_blob_header(PAGE_SIZE)?;
        header.set_order(0)?;

        let source = get_source!(container, storage);
        assert_matches!(Snapshot::try_from_blob_vmo(&source), Err(ReaderError::InvalidVmo));

        Ok(())
    }

    #[fuchsia::test]
    fn blob_payload_rejects_vmo_size_larger_than_buffer() -> Result<(), Error> {
        let (mut container, storage) =
            Container::read_and_write(constants::PAGE_SIZE_BYTES).unwrap();
        let _ = Block::free(
            &mut container,
            BlockIndex::HEADER,
            constants::HEADER_ORDER,
            BlockIndex::EMPTY,
        )?
        .become_reserved()
        .become_blob_header(2 * PAGE_SIZE)?;
        let source = get_source!(container, storage);
        let snapshot = Snapshot::try_from_blob_vmo(&source)?;
        assert_matches!(snapshot.blob_payload(), Err(ReaderError::InvalidVmo));
        assert_matches!(snapshot.into_blob_payload(), Err(ReaderError::InvalidVmo));

        Ok(())
    }
}
