// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
use crate::util::{U32_SIZE, checked_lcm, convert_log_err};
use bytes::Bytes;
use core::iter::Iterator;
use sparse::reader::SparseReader;
use std::cmp::min;
use std::io::{Read, Seek, SeekFrom};
use std::num::{NonZeroU64, NonZeroUsize};
use std::ops::{Deref, Range};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;
use zerocopy::{FromBytes, Immutable, IntoBytes};

struct BytesVec<T>(Vec<T>);

impl<T> AsRef<[u8]> for BytesVec<T>
where
    T: IntoBytes,
    [T]: Immutable,
{
    fn as_ref(&self) -> &[u8] {
        self.0.as_slice().as_bytes()
    }
}

/// Owned byte buffer guaranteed to contain at least one byte.
///
/// # Invariants
/// - `!self.0.is_empty()` holds for all values.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NonEmptyBytes(Bytes);

impl NonEmptyBytes {
    /// Wraps `bytes`, returning `None` if it is empty.
    #[must_use]
    pub fn new(bytes: Bytes) -> Option<Self> {
        (!bytes.is_empty()).then_some(Self(bytes))
    }

    /// Returns the non-zero byte length of this buffer.
    #[must_use]
    pub fn len(&self) -> NonZeroUsize {
        // Invariant: `self.0` is non-empty.
        NonZeroUsize::new(self.0.len()).expect("NonEmptyBytes invariant violated")
    }

    /// Returns the non-zero byte length of this buffer as a `NonZeroU64`.
    #[must_use]
    pub fn len_u64(&self) -> NonZeroU64 {
        // `usize` is at most 64 bits wide on all supported hosts, and `self.0` is non-empty.
        NonZeroU64::new(self.0.len() as u64).expect("NonEmptyBytes invariant violated")
    }

    /// Returns the underlying bytes as a slice.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.0.as_ref()
    }
}

impl Deref for NonEmptyBytes {
    type Target = [u8];

    fn deref(&self) -> &Self::Target {
        self.as_bytes()
    }
}

impl AsRef<[u8]> for NonEmptyBytes {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

/// Initial adaptive `Flash` chunk cap (`4 MiB`) for fast target storage startup.
pub const STREAM_INITIAL_CHUNK_BYTES: u64 = 4 * 1024 * 1024;
/// Upper bound (`64 MiB`) for adaptive `Flash` chunk growth on high-speed links.
pub const STREAM_MAX_ADAPTIVE_CHUNK_BYTES: u64 = 64 * 1024 * 1024;
/// Transfer duration below which the adaptive schedule doubles the chunk cap.
pub const STREAM_TARGET_CHUNK_DURATION: Duration = Duration::from_millis(400);

/// Extra spare capacity for `Take::read_to_end`'s 32-byte EOF probe to avoid reallocation.
const READ_TO_END_PROBE_SLACK: usize = 32;

/// Clamps `raw_cap` to `max_download_bytes` and rounds down to a non-zero multiple of `align_bytes`.
#[must_use]
pub const fn align_chunk_cap(
    raw_cap: u64,
    max_download_bytes: u64,
    align_bytes: u64,
) -> NonZeroU64 {
    let align = if align_bytes == 0 { 1 } else { align_bytes };
    let result = if max_download_bytes < align {
        let bounded = if raw_cap < max_download_bytes { raw_cap } else { max_download_bytes };
        if bounded == 0 { 1 } else { bounded }
    } else {
        let max_aligned = max_download_bytes - (max_download_bytes % align);
        let clamped = if raw_cap < max_aligned { raw_cap } else { max_aligned };
        if clamped < align { align } else { clamped - (clamped % align) }
    };
    NonZeroU64::new(result).expect("align_chunk_cap always produces a non-zero value")
}

#[derive(Debug)]
enum ScheduleMode {
    Uncapped,
    Adaptive { current_cap_bytes: AtomicU64, max_cap_bytes: u64, target_chunk_duration: Duration },
}

/// Shared, thread-safe `StreamOp::Flash` chunk size schedule across a streaming flash session.
/// Cloning shares the atomic ramp state across partitions and uploader feedback.
#[derive(Clone, Debug)]
pub struct StreamChunkSchedule(Arc<ScheduleMode>);

impl Default for StreamChunkSchedule {
    fn default() -> Self {
        Self::default_adaptive()
    }
}

impl StreamChunkSchedule {
    /// Duration-adaptive schedule ramping from `4 MiB` up to `64 MiB` (`< 400 ms` per chunk).
    #[must_use]
    pub fn default_adaptive() -> Self {
        Self::with_adaptive_bounds(
            STREAM_INITIAL_CHUNK_BYTES,
            STREAM_MAX_ADAPTIVE_CHUNK_BYTES,
            STREAM_TARGET_CHUNK_DURATION,
        )
    }

    /// Disables chunk capping so `Flash` chunks may grow up to `max_download_bytes`.
    #[must_use]
    pub fn uncapped() -> Self {
        Self(Arc::new(ScheduleMode::Uncapped))
    }

    /// Custom adaptive schedule starting at `initial_bytes` and doubling up to `max_bytes`.
    #[must_use]
    pub fn with_adaptive_bounds(
        initial_bytes: u64,
        max_bytes: u64,
        target_chunk_duration: Duration,
    ) -> Self {
        let max_cap_bytes = max_bytes.max(1);
        let initial_cap = initial_bytes.clamp(1, max_cap_bytes);
        Self(Arc::new(ScheduleMode::Adaptive {
            current_cap_bytes: AtomicU64::new(initial_cap),
            max_cap_bytes,
            target_chunk_duration,
        }))
    }

    /// Adaptive schedule capped at `max_chunk_bytes` (`0` selects [`Self::uncapped`]).
    #[must_use]
    pub fn with_max_chunk_bytes(max_chunk_bytes: u64) -> Self {
        if max_chunk_bytes == 0 {
            return Self::uncapped();
        }
        Self::with_adaptive_bounds(
            STREAM_INITIAL_CHUNK_BYTES.min(max_chunk_bytes),
            max_chunk_bytes,
            STREAM_TARGET_CHUNK_DURATION,
        )
    }

    /// Constructs a session schedule from an optional max chunk cap override (`Some(0)` disables
    /// capping; `None` defaults to adaptive when `async_enabled` is true, or uncapped otherwise).
    #[must_use]
    pub fn for_session(max_chunk_bytes: Option<u64>, async_enabled: bool) -> Self {
        match max_chunk_bytes {
            Some(max_bytes) => Self::with_max_chunk_bytes(max_bytes),
            None if async_enabled => Self::default_adaptive(),
            None => Self::uncapped(),
        }
    }

    /// Returns the current unaligned adaptive cap in bytes, or `None` when uncapped.
    #[must_use]
    pub fn current_cap_bytes(&self) -> Option<u64> {
        match self.0.as_ref() {
            ScheduleMode::Uncapped => None,
            ScheduleMode::Adaptive { current_cap_bytes, .. } => {
                Some(current_cap_bytes.load(Ordering::Relaxed))
            }
        }
    }

    /// Records a completed `Flash` upload; doubles the shared cap when `elapsed < target`.
    pub fn observe_flash_transfer(&self, chunk_bytes: u64, elapsed: Duration) {
        if let ScheduleMode::Adaptive { current_cap_bytes, max_cap_bytes, target_chunk_duration } =
            self.0.as_ref()
            && elapsed < *target_chunk_duration
        {
            let candidate = chunk_bytes.saturating_mul(2).min(*max_cap_bytes);
            current_cap_bytes.fetch_max(candidate, Ordering::Relaxed);
        }
    }

    /// Returns the aligned byte limit for the next `StreamOp::Flash` chunk.
    pub fn next_flash_chunk_bytes(&self, max_download_bytes: u64, align_bytes: u64) -> NonZeroU64 {
        let raw_cap = self.current_cap_bytes().unwrap_or(max_download_bytes);
        align_chunk_cap(raw_cap, max_download_bytes, align_bytes)
    }
}

// Streaming flash is an optional protocol used to reduce bandwidth,
// break up images that are too large for the device download buffer,
// and leverage device async I/O to speed partition flashing.
//
// Terminology used for the data structures in this module:
// * A `StreamCommandList` is a list of commands that describe how to write a
//   partition image to the target partition. These commands are independent and
//   idempotent.
// * A `StreamCommand` is a range within the target partition and a description
//   of what the device should do within that range to generate data to write.
// * A `StreamOp` is a description of the bytes defining the owning `StreamCommand`:
//   either a single repeated 32 bit integer, or arbitrary data with a CRC32 checksum.
//
// `Chunk` and `Payload` correspond to `StreamCommand` and `StreamOp` but are
// used as intermediate structures while processing the partition image into operations.
#[derive(Debug, PartialEq)]
pub enum StreamOp {
    Flash { data: NonEmptyBytes, crc32: u32 },
    Fill { val: u32, length_bytes: NonZeroU64 },
}

impl StreamOp {
    fn from_data(data: NonEmptyBytes) -> Self {
        let crc32 = crc32fast::hash(&data);
        Self::Flash { data, crc32 }
    }

    fn from_fill(val: u32, length_bytes: NonZeroU64) -> Self {
        Self::Fill { val, length_bytes }
    }
}

#[derive(Debug, PartialEq)]
pub struct StreamCommand {
    pub offset_bytes: u64,
    pub op: StreamOp,
}

impl StreamCommand {
    fn from_fill(val: u32, offset_bytes: u64, length_bytes: NonZeroU64) -> Self {
        Self { offset_bytes, op: StreamOp::from_fill(val, length_bytes) }
    }

    fn from_data(data: NonEmptyBytes, offset_bytes: u64) -> Self {
        Self { offset_bytes, op: StreamOp::from_data(data) }
    }

    /// Returns the non-zero number of bytes that the command writes to the partition.
    pub fn length_bytes(&self) -> NonZeroU64 {
        match &self.op {
            StreamOp::Flash { data, .. } => data.len_u64(),
            StreamOp::Fill { length_bytes, .. } => *length_bytes,
        }
    }
}

struct Chunk {
    offset_bytes: u64,
    length_bytes: NonZeroU64,
    payload: Payload,
}

struct ChunkError;

impl TryFrom<sparse::Chunk> for Chunk {
    type Error = ChunkError;

    fn try_from(val: sparse::Chunk) -> Result<Self, Self::Error> {
        match val {
            sparse::Chunk::Raw { start, size } => Ok(Self {
                offset_bytes: start,
                length_bytes: NonZeroU64::new(size).ok_or(ChunkError)?,
                payload: Payload::Flash,
            }),
            sparse::Chunk::Fill { start, size, value } => Ok(Self {
                offset_bytes: start,
                length_bytes: NonZeroU64::new(size).ok_or(ChunkError)?,
                payload: Payload::Fill(value),
            }),
            _ => Err(ChunkError),
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum Payload {
    Fill(u32),
    Flash,
}

impl Payload {
    fn from_segment(segment: &[u8]) -> Option<Self> {
        if segment.is_empty() {
            return None;
        }
        let data: &[u32] = <[u32]>::ref_from_bytes(segment)
            .unwrap_or_else(|_| panic!("Data segment length violation"));
        let (first, rest) = data.split_first()?;
        if rest.iter().all(|v| v == first) { Some(Self::Fill(*first)) } else { Some(Self::Flash) }
    }
}

impl Chunk {
    fn from_payload(offset_bytes: u64, length_bytes: NonZeroU64, payload: Payload) -> Self {
        Self { offset_bytes, length_bytes, payload }
    }

    fn from_data(offset_bytes: u64, length_bytes: NonZeroU64, data: &[u8]) -> Self {
        let range = byte_range(offset_bytes, length_bytes);
        let payload =
            Payload::from_segment(&data[range]).expect("non-empty segment must yield a Payload");
        Self::from_payload(offset_bytes, length_bytes, payload)
    }

    fn offset(&self) -> u64 {
        self.offset_bytes
    }

    fn end_offset(&self) -> u64 {
        self.offset_bytes.checked_add(self.length_bytes.get()).expect("Integer overflow")
    }

    fn len_bytes(&self) -> NonZeroU64 {
        self.length_bytes
    }

    fn byte_range(&self) -> Range<usize> {
        byte_range(self.offset_bytes, self.length_bytes)
    }

    fn with_extension(self, length: NonZeroU64) -> Self {
        let Self { offset_bytes, length_bytes, payload } = self;
        let extended = length_bytes.checked_add(length.get()).expect("Integer overflow");
        Self { offset_bytes, length_bytes: extended, payload }
    }
}

fn byte_range(offset_bytes: u64, length_bytes: NonZeroU64) -> Range<usize> {
    let start: usize = convert_log_err(offset_bytes).unwrap();
    let end: usize =
        convert_log_err(offset_bytes.checked_add(length_bytes.get()).expect("Integer overflow"))
            .unwrap();
    start..end
}

// Process the segment into the work-in-progress chunk.
// The current chunk is either expanded to include the new segment OR
// is wrapped up into a completed command, pushed to the command vector,
// and a new work-in-progress chunk is returned.
fn process_segment(
    data: &Bytes,
    segment_offset: u64,
    segment_len_bytes: NonZeroU64,
    max_download_bytes: u64,
    commands: &mut Vec<StreamCommand>,
    chunk: Chunk,
) -> Chunk {
    use Payload::*;

    let new_payload =
        Payload::from_segment(&data.as_ref()[byte_range(segment_offset, segment_len_bytes)])
            .expect("non-empty segment must yield a Payload");
    match (chunk.payload, new_payload) {
        // New payload is a flash or a fill with a different value
        (p1 @ Fill(val), p2) if p1 != p2 => {
            commands.push(StreamCommand::from_fill(val, chunk.offset(), chunk.len_bytes()));
            Chunk::from_payload(segment_offset, segment_len_bytes, new_payload)
        }
        (Flash, Fill(_)) => {
            let slice = NonEmptyBytes::new(data.slice(chunk.byte_range()))
                .expect("Chunk length is guaranteed non-zero");
            commands.push(StreamCommand::from_data(slice, chunk.offset()));
            Chunk::from_payload(segment_offset, segment_len_bytes, new_payload)
        }
        (Flash, Flash)
            if chunk
                .len_bytes()
                .get()
                .checked_add(segment_len_bytes.get())
                .expect("Integer overflow")
                > max_download_bytes =>
        {
            // Can't have a Flash segment longer than max_download_bytes.
            // Even though the following chunk is also raw data, we need to
            // split it up into multiple commands.
            let slice = NonEmptyBytes::new(data.slice(chunk.byte_range()))
                .expect("Chunk length is guaranteed non-zero");
            commands.push(StreamCommand::from_data(slice, chunk.offset()));
            Chunk::from_payload(segment_offset, segment_len_bytes, new_payload)
        }
        // Matching fill or under max size flash
        _ => chunk.with_extension(segment_len_bytes),
    }
}

// Sparse images are enough similar to streaming commands to be converted
// on the fly by the host.
//
// For the most part sparse images can be converted directly to a sequence of
// StreamCommand structs, but there's a catch: sparse files can be very large.
// To prevent excessive memory usage/OoM on the host, we construct an iterator
// that dynamically generates and yields StreamCommands from a sparse image, never
// allocating a buffer larger than the max download size at once.
pub struct SparseStreamIterator<R> {
    // The size of the image written to the target partition.
    expanded_size: u64,
    reader: R,
    chunks: std::vec::IntoIter<(Chunk, Option<u64>)>,
    // Used for splitting sparse raw chunks.
    // If Some, stores a tuple of bytes remaining in the chunk
    // and the offset in the expanded image.
    remaining_bytes_and_offset: Option<(NonZeroU64, u64)>,
    max_download_bytes: u64,
    align_bytes: u64,
    schedule: StreamChunkSchedule,
}

impl<R: Read + Seek> SparseStreamIterator<R> {
    pub fn new(max_download_bytes: u64, sparse_reader: SparseReader<R>) -> Self {
        Self::with_schedule(
            max_download_bytes,
            U32_SIZE,
            sparse_reader,
            StreamChunkSchedule::uncapped(),
        )
    }

    pub fn with_schedule(
        max_download_bytes: u64,
        segment_size_bytes: u64,
        sparse_reader: SparseReader<R>,
        schedule: StreamChunkSchedule,
    ) -> Self {
        let (reader, _, expanded_size, chunks, block_size) = sparse_reader.destruct();
        let seg_align = segment_size_bytes.max(U32_SIZE);
        let blk_align = u64::from(block_size).max(U32_SIZE);
        let align_bytes = checked_lcm(seg_align, blk_align)
            .filter(|&combined| max_download_bytes >= combined)
            .or_else(|| (max_download_bytes >= seg_align).then_some(seg_align))
            .unwrap_or(U32_SIZE);

        let mut merged_chunks: Vec<(Chunk, Option<u64>)> = vec![];
        for (chunk, idx) in chunks
            .into_iter()
            .filter_map(|(chunk, idx)| Chunk::try_from(chunk).ok().map(|c: Chunk| (c, idx)))
        {
            // Sparse image tools split long fills into several chunks, e.g. libsparse at 64 MiB.
            // A fill sends no data, so merge them to save commands.
            if let Some((last, _)) = merged_chunks.last_mut()
                && let (Payload::Fill(last_val), Payload::Fill(val)) = (last.payload, chunk.payload)
                && last_val == val
                && last.end_offset() == chunk.offset_bytes
                && let Some(merged_len) = last.length_bytes.checked_add(chunk.length_bytes.get())
            {
                last.length_bytes = merged_len;
                continue;
            }
            merged_chunks.push((chunk, idx));
        }
        Self {
            expanded_size,
            reader,
            chunks: merged_chunks.into_iter(),
            remaining_bytes_and_offset: None,
            max_download_bytes,
            align_bytes,
            schedule,
        }
    }

    pub fn get_expanded_size(&self) -> u64 {
        self.expanded_size
    }

    pub fn schedule(&self) -> &StreamChunkSchedule {
        &self.schedule
    }

    /// Returns `true` if the next `next()` call may allocate a `StreamOp::Flash` payload buffer.
    pub fn next_may_allocate_flash(&self) -> bool {
        self.remaining_bytes_and_offset.is_some()
            || matches!(
                self.chunks.as_slice().first(),
                Some((Chunk { payload: Payload::Flash, .. }, _))
            )
    }

    // Generate a stream flash command to handle a schedule-capped subchunk of
    // the current Flash segment or the remainder of the segment, whichever is smaller.
    // Stores metadata if there is any remaining data that needs to be handled.
    //
    // It is the caller's responsibility to call self.reader.seek() at the start of a
    // new Flash command. The reader cursor is preserved across calls,
    // so handling consecutive subchunks works out fine.
    fn handle_subchunk(
        &mut self,
        bytes_remaining: NonZeroU64,
        offset: u64,
    ) -> std::io::Result<StreamCommand> {
        let chunk_cap =
            self.schedule.next_flash_chunk_bytes(self.max_download_bytes, self.align_bytes);
        let buf_len = min(chunk_cap.get(), bytes_remaining.get());
        let buf_len_usize = usize::try_from(buf_len).map_err(std::io::Error::other)?;
        let mut buf = Vec::with_capacity(buf_len_usize.saturating_add(READ_TO_END_PROBE_SLACK));
        let bytes_read = (&mut self.reader).take(buf_len).read_to_end(&mut buf)?;
        if bytes_read != buf_len_usize {
            return Err(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                format!(
                    "truncated sparse raw chunk: expected {buf_len_usize} bytes, got {bytes_read}"
                ),
            ));
        }

        self.remaining_bytes_and_offset =
            NonZeroU64::new(bytes_remaining.get() - buf_len).map(|s| (s, offset + buf_len));

        let data = NonEmptyBytes::new(Bytes::from(buf))
            .expect("sparse raw subchunk length is guaranteed non-zero");
        Ok(StreamCommand::from_data(data, offset))
    }
}

impl<R: Read + Seek> Iterator for SparseStreamIterator<R> {
    // Reading the image may fail, e.g. if it is truncated.
    type Item = std::io::Result<StreamCommand>;

    // We need to handle exactly one case specially:
    // if a Raw chunk is larger than the max download size, then it gets split.
    // Fills are converted directly (adjacent fills of the same value are merged), CRC and DONTCARE
    // are filtered, and it's not a problem if we generate Flash commands that are smaller than
    // max_download_bytes. It's more trouble than it's worth to merge Flash commands.
    fn next(&mut self) -> Option<Self::Item> {
        let cmd = if let Some((remainder, offset)) = self.remaining_bytes_and_offset.take() {
            self.handle_subchunk(remainder, offset)
        } else {
            let (chunk, reader_offset) = self.chunks.next()?;
            match chunk.payload {
                Payload::Fill(val) => {
                    Ok(StreamCommand::from_fill(val, chunk.offset(), chunk.len_bytes()))
                }
                Payload::Flash => match reader_offset {
                    Some(reader_offset) => self
                        .reader
                        .seek(SeekFrom::Start(reader_offset))
                        .and_then(|_| self.handle_subchunk(chunk.len_bytes(), chunk.offset())),
                    None => Err(std::io::Error::new(
                        std::io::ErrorKind::InvalidData,
                        "raw sparse chunk without data offset",
                    )),
                },
            }
        };
        if cmd.is_err() {
            // Stops after an error.
            self.chunks = vec![].into_iter();
            self.remaining_bytes_and_offset = None;
        }
        Some(cmd)
    }
}

/// Default read buffer size (1 MiB) for scanning raw partition images.
const RAW_READ_BUF_BYTES: usize = 1024 * 1024;
/// Minimum initial allocation (64 KiB in 32-bit words) when accumulating a `Flash` command.
const INITIAL_FLASH_CAP_WORDS: usize = 16 * 1024;

enum PendingRawOp {
    Fill { val: u32, offset_bytes: u64, length_bytes: NonZeroU64 },
    Flash { offset_bytes: u64, max_words: usize, words: Vec<u32> },
}

impl PendingRawOp {
    fn into_command(self) -> StreamCommand {
        match self {
            Self::Fill { val, offset_bytes, length_bytes } => {
                StreamCommand::from_fill(val, offset_bytes, length_bytes)
            }
            Self::Flash { offset_bytes, words, .. } => {
                let data = NonEmptyBytes::new(Bytes::from_owner(BytesVec(words)))
                    .expect("pending Flash words are guaranteed non-empty");
                StreamCommand::from_data(data, offset_bytes)
            }
        }
    }
}

fn push_flash_words(words: &mut Vec<u32>, seg: &[u32], max_words: usize) {
    let needed = words.len() + seg.len();
    if needed > words.capacity() {
        let desired =
            (words.capacity().max(INITIAL_FLASH_CAP_WORDS / 2) * 2).max(needed).min(max_words);
        words.reserve_exact(desired - words.len());
    }
    words.extend_from_slice(seg);
}

fn new_flash_words(seg: &[u32], max_words: usize) -> Vec<u32> {
    let mut words = Vec::new();
    push_flash_words(&mut words, seg, max_words.max(seg.len()));
    words
}

/// Incrementally generates [`StreamCommand`]s from a raw (non-sparse) partition image reader,
/// bounding memory use to at most one scheduled chunk buffer plus a small read buffer.
pub struct RawStreamIterator<R> {
    reader: R,
    image_size_bytes: u64,
    offset_bytes: u64,
    max_download_bytes: u64,
    max_download_words: usize,
    segment_size_bytes: u64,
    first_segment_bytes: u64,
    schedule: StreamChunkSchedule,
    io_buf: Vec<u32>,
    io_pos_words: usize,
    io_len_words: usize,
    pending: Option<PendingRawOp>,
    done: bool,
}

impl<R: Read> RawStreamIterator<R> {
    pub fn new(
        reader: R,
        image_size_bytes: u64,
        max_download_bytes: u64,
        segment_size_bytes: u64,
        partition_start_byte: u64,
    ) -> std::io::Result<Self> {
        Self::with_schedule(
            reader,
            image_size_bytes,
            max_download_bytes,
            segment_size_bytes,
            partition_start_byte,
            StreamChunkSchedule::uncapped(),
        )
    }

    pub fn with_schedule(
        reader: R,
        image_size_bytes: u64,
        max_download_bytes: u64,
        segment_size_bytes: u64,
        partition_start_byte: u64,
        schedule: StreamChunkSchedule,
    ) -> std::io::Result<Self> {
        if image_size_bytes % U32_SIZE != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("raw image size {image_size_bytes} is not a multiple of {U32_SIZE}"),
            ));
        }
        if segment_size_bytes == 0 || segment_size_bytes % U32_SIZE != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("segment size {segment_size_bytes} is invalid"),
            ));
        }
        if max_download_bytes < segment_size_bytes || max_download_bytes % U32_SIZE != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("max download size {max_download_bytes} is invalid"),
            ));
        }
        if partition_start_byte % U32_SIZE != 0 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("partition start {partition_start_byte} is not a multiple of {U32_SIZE}"),
            ));
        }

        let segment_words =
            usize::try_from(segment_size_bytes / U32_SIZE).map_err(std::io::Error::other)?;
        let max_download_words =
            usize::try_from(max_download_bytes / U32_SIZE).map_err(std::io::Error::other)?;
        let rem = partition_start_byte % segment_size_bytes;
        let first_segment_bytes =
            if rem == 0 { segment_size_bytes } else { segment_size_bytes - rem };

        let target_io_words = (RAW_READ_BUF_BYTES / (U32_SIZE as usize)).max(segment_words);
        let io_words = match usize::try_from(image_size_bytes / U32_SIZE) {
            Ok(total_words) => total_words.min(target_io_words),
            Err(_) => target_io_words,
        };

        Ok(Self {
            reader,
            image_size_bytes,
            offset_bytes: 0,
            max_download_bytes,
            max_download_words,
            segment_size_bytes,
            first_segment_bytes,
            schedule,
            io_buf: vec![0u32; io_words],
            io_pos_words: 0,
            io_len_words: 0,
            pending: None,
            done: image_size_bytes == 0,
        })
    }

    pub fn schedule(&self) -> &StreamChunkSchedule {
        &self.schedule
    }

    /// Returns `true` when the next `next()` call may accumulate a full `StreamOp::Flash` buffer
    /// (both on cold start before reading segment 0 and whenever a `Flash` chunk is pending).
    pub fn next_may_allocate_flash(&self) -> bool {
        !self.done && !matches!(self.pending, Some(PendingRawOp::Fill { .. }))
    }

    fn next_flash_max_words(&self) -> usize {
        let chunk_bytes =
            self.schedule.next_flash_chunk_bytes(self.max_download_bytes, self.segment_size_bytes);
        usize::try_from(chunk_bytes.get() / U32_SIZE)
            .unwrap_or(self.max_download_words)
            .min(self.max_download_words)
            .max(1)
    }

    fn ensure_buffered_words(&mut self, seg_words: usize) -> std::io::Result<()> {
        let avail = self.io_len_words - self.io_pos_words;
        if avail < seg_words {
            if avail > 0 {
                self.io_buf.copy_within(self.io_pos_words..self.io_len_words, 0);
            }
            self.io_pos_words = 0;
            self.io_len_words = avail;
            let unread_words_u64 =
                (self.image_size_bytes - self.offset_bytes) / U32_SIZE - (avail as u64);
            let cap_free = self.io_buf.len() - avail;
            let to_read_words = match usize::try_from(unread_words_u64) {
                Ok(u) => u.min(cap_free),
                Err(_) => cap_free,
            };
            self.reader.read_exact(self.io_buf[avail..avail + to_read_words].as_mut_bytes())?;
            self.io_len_words = avail + to_read_words;
        }
        Ok(())
    }

    fn fail(&mut self, err: std::io::Error) -> std::io::Result<StreamCommand> {
        self.done = true;
        self.pending = None;
        self.io_buf = Vec::new();
        Err(err)
    }
}

impl<R: Read> Iterator for RawStreamIterator<R> {
    type Item = std::io::Result<StreamCommand>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.done {
            return None;
        }

        while self.offset_bytes < self.image_size_bytes {
            let remaining = self.image_size_bytes - self.offset_bytes;
            let target_seg_bytes = if self.offset_bytes == 0 {
                self.first_segment_bytes
            } else {
                self.segment_size_bytes
            };
            let seg_len_bytes = NonZeroU64::new(min(target_seg_bytes, remaining))
                .expect("raw segment length is guaranteed non-zero");
            let seg_words_len = match usize::try_from(seg_len_bytes.get() / U32_SIZE) {
                Ok(n) => n,
                Err(e) => return Some(self.fail(std::io::Error::other(e))),
            };

            if let Err(e) = self.ensure_buffered_words(seg_words_len) {
                return Some(self.fail(e));
            }

            let seg_offset = self.offset_bytes;
            let seg_words = &self.io_buf[self.io_pos_words..self.io_pos_words + seg_words_len];
            self.io_pos_words += seg_words_len;
            self.offset_bytes += seg_len_bytes.get();

            let (&first_word, rest_words) =
                seg_words.split_first().expect("raw segment has at least one u32 word");
            let new_payload = if rest_words.iter().all(|&w| w == first_word) {
                Payload::Fill(first_word)
            } else {
                Payload::Flash
            };

            match (self.pending.take(), new_payload) {
                (None, Payload::Fill(val)) => {
                    self.pending = Some(PendingRawOp::Fill {
                        val,
                        offset_bytes: seg_offset,
                        length_bytes: seg_len_bytes,
                    });
                }
                (None, Payload::Flash) => {
                    let max_words = self.next_flash_max_words();
                    self.pending = Some(PendingRawOp::Flash {
                        offset_bytes: seg_offset,
                        max_words,
                        words: new_flash_words(seg_words, max_words),
                    });
                }
                (
                    Some(PendingRawOp::Fill { val: v1, offset_bytes, length_bytes }),
                    Payload::Fill(v2),
                ) if v1 == v2 => {
                    self.pending = Some(PendingRawOp::Fill {
                        val: v1,
                        offset_bytes,
                        length_bytes: length_bytes
                            .checked_add(seg_len_bytes.get())
                            .expect("Integer overflow"),
                    });
                }
                (Some(prev @ PendingRawOp::Fill { .. }), Payload::Fill(val)) => {
                    self.pending = Some(PendingRawOp::Fill {
                        val,
                        offset_bytes: seg_offset,
                        length_bytes: seg_len_bytes,
                    });
                    return Some(Ok(prev.into_command()));
                }
                (Some(prev @ PendingRawOp::Fill { .. }), Payload::Flash) => {
                    let max_words = self.next_flash_max_words();
                    self.pending = Some(PendingRawOp::Flash {
                        offset_bytes: seg_offset,
                        max_words,
                        words: new_flash_words(seg_words, max_words),
                    });
                    return Some(Ok(prev.into_command()));
                }
                (Some(prev @ PendingRawOp::Flash { .. }), Payload::Fill(val)) => {
                    self.pending = Some(PendingRawOp::Fill {
                        val,
                        offset_bytes: seg_offset,
                        length_bytes: seg_len_bytes,
                    });
                    return Some(Ok(prev.into_command()));
                }
                (
                    Some(PendingRawOp::Flash { offset_bytes, max_words, mut words }),
                    Payload::Flash,
                ) => {
                    if words.len().checked_add(seg_words.len()).expect("Integer overflow")
                        > max_words
                    {
                        let emitted =
                            PendingRawOp::Flash { offset_bytes, max_words, words }.into_command();
                        let next_max_words = self.next_flash_max_words();
                        self.pending = Some(PendingRawOp::Flash {
                            offset_bytes: seg_offset,
                            max_words: next_max_words,
                            words: new_flash_words(seg_words, next_max_words),
                        });
                        return Some(Ok(emitted));
                    }
                    push_flash_words(&mut words, seg_words, max_words);
                    self.pending = Some(PendingRawOp::Flash { offset_bytes, max_words, words });
                }
            }
        }

        self.done = true;
        self.io_buf = Vec::new();
        self.pending.take().map(|op| Ok(op.into_command()))
    }
}

/// Generate a list of streaming flash commands.
/// Takes a partition image, the max download size the device supports,
/// the streaming segment size, and the partition offset from the start of the device.
///
/// Note: `data` is a boxed slice of u32, but all other parameters are denominated in bytes.
/// The passed data is denominated in u32 to allow aligned value checking for making
/// Fill commands, which describe a repeated 32-bit integer.
/// Other operations on the data treats it as a byte array due to limitations of the
/// Bytes structure.
pub fn generate_command_list(
    data: Box<[u32]>,
    max_download_bytes: u64,
    segment_size_bytes: u64,
    partition_start_byte: u64,
) -> Vec<StreamCommand> {
    if data.is_empty() {
        return vec![];
    }
    let data = Bytes::from_owner(BytesVec(data.into_vec()));
    let prefix_bytes =
        partition_start_byte.next_multiple_of(segment_size_bytes) - partition_start_byte;

    let data_len: u64 = convert_log_err(data.len()).unwrap();
    let prefix_bytes = if prefix_bytes == 0 { segment_size_bytes } else { prefix_bytes };
    // The first chunk primes the process_segment sequence
    // and handles a possible unaligned prefix.
    let first_len =
        NonZeroU64::new(min(prefix_bytes, data_len)).expect("non-empty data has non-zero prefix");
    let mut chunk = Chunk::from_data(0, first_len, &data);

    let mut commands = vec![];
    for (segment_offset, segment_len_bytes) in (prefix_bytes..data_len)
        .step_by(convert_log_err(segment_size_bytes).unwrap())
        .map(|start| {
            let len = NonZeroU64::new(min(segment_size_bytes, data_len - start))
                .expect("segment length is guaranteed non-zero");
            (start, len)
        })
    {
        chunk = process_segment(
            &data,
            segment_offset,
            segment_len_bytes,
            max_download_bytes,
            &mut commands,
            chunk,
        );
    }

    let final_command = match chunk.payload {
        Payload::Fill(val) => StreamCommand::from_fill(val, chunk.offset(), chunk.len_bytes()),
        Payload::Flash => {
            let slice = NonEmptyBytes::new(data.slice(chunk.byte_range()))
                .expect("Chunk length is guaranteed non-zero");
            StreamCommand::from_data(slice, chunk.offset())
        }
    };
    commands.push(final_command);

    commands
}

#[cfg(test)]
mod test {
    use core::ops::{Deref, DerefMut};
    use std::io::Write;

    use sparse::builder::{DataSource, SparseImageBuilder};

    use super::*;
    use crate::util::{U32_SIZE, multi_chain};

    struct BytesBox<T>(Box<[T]>);

    impl<T> AsRef<[u8]> for BytesBox<T>
    where
        T: IntoBytes,
        [T]: Immutable,
    {
        fn as_ref(&self) -> &[u8] {
            self.0.as_bytes()
        }
    }

    fn non_empty(bytes: Bytes) -> NonEmptyBytes {
        NonEmptyBytes::new(bytes).expect("test bytes must be non-empty")
    }

    fn nz(val: u64) -> NonZeroU64 {
        NonZeroU64::new(val).expect("test length must be non-zero")
    }

    #[fuchsia::test]
    fn test_non_empty_bytes_rejects_empty() {
        assert!(NonEmptyBytes::new(Bytes::new()).is_none());
        let buf = NonEmptyBytes::new(Bytes::from_static(b"fastboot")).unwrap();
        assert_eq!(buf.len().get(), 8);
        assert_eq!(buf.len_u64().get(), 8);
        assert_eq!(buf.as_bytes(), b"fastboot");
        assert_eq!(&*buf, b"fastboot");
        assert_eq!(buf.as_ref(), b"fastboot");
    }

    #[fuchsia::test]
    fn test_payload_unaligned_empty_segment() {
        let data = Bytes::from_owner(BytesBox(vec![0u32].into_boxed_slice()));
        let empty = data.slice(1..1);
        assert!(empty.is_empty());
        assert!(!empty.as_ptr().cast::<u32>().is_aligned());
        assert!(Payload::from_segment(empty.as_ref()).is_none());
    }

    #[fuchsia::test]
    fn test_payload_word_patterns() {
        for (words, expected) in [
            (vec![0u32], Payload::Fill(0)),
            (vec![0x1234_5678; 3], Payload::Fill(0x1234_5678)),
            (vec![u32::MAX; 2], Payload::Fill(u32::MAX)),
            (vec![1, 2], Payload::Flash),
        ] {
            let data = Bytes::from_owner(BytesBox(words.into_boxed_slice()));
            assert!(Payload::from_segment(data.as_ref()) == Some(expected));
        }
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_basic() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;
        let flash_data = 0u32..SEGMENT_SIZE_WORDS;
        let fill_data = std::iter::repeat(0u32).take(SEGMENT_SIZE_WORDS as usize);
        let data = multi_chain!(
            flash_data.clone(),
            fill_data.clone(),
            fill_data.clone(),
            fill_data.clone(),
            flash_data.clone(),
        )
        .collect::<Vec<_>>()
        .into_boxed_slice();

        let command_list =
            generate_command_list(data, 1 << 32, u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE, 0);

        let cmd_data = non_empty(Bytes::from_owner(BytesBox(
            Vec::from_iter(flash_data.clone()).into_boxed_slice(),
        )));
        assert_eq!(
            command_list,
            [
                StreamCommand::from_data(cmd_data.clone(), 0),
                StreamCommand::from_fill(0, 4096, nz(3 * 4096)),
                StreamCommand::from_data(cmd_data.clone(), 16384),
            ]
        );
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_different_fill() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;
        let fill_zero = std::iter::repeat(0u32).take(SEGMENT_SIZE_WORDS as usize);
        let fill_one = std::iter::repeat(1u32).take(SEGMENT_SIZE_WORDS as usize);

        let data = multi_chain!(
            fill_zero.clone(),
            fill_zero.clone(),
            fill_one.clone(),
            fill_one.clone(),
            fill_zero.clone(),
            fill_one.clone(),
            fill_one.clone(),
            fill_one.clone(),
            fill_one.clone(),
            fill_zero.clone(),
            fill_zero.clone(),
        )
        .collect::<Vec<_>>()
        .into_boxed_slice();

        let command_list =
            generate_command_list(data, 1 << 32, u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE, 0);

        assert_eq!(
            command_list,
            [
                StreamCommand::from_fill(0, 0, nz(8192)),
                StreamCommand::from_fill(1, 8192, nz(8192)),
                StreamCommand::from_fill(0, 16384, nz(4096)),
                StreamCommand::from_fill(1, 20480, nz(16384)),
                StreamCommand::from_fill(0, 36864, nz(8192)),
            ]
        );
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_split_flash() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;

        let flash_data = 0..SEGMENT_SIZE_WORDS;
        let data = multi_chain!(
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
        )
        .collect::<Vec<_>>()
        .into_boxed_slice();

        let command_list = generate_command_list(
            data,
            u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE * 2,
            u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE,
            0,
        );

        let command_data = non_empty(Bytes::from_owner(BytesBox(
            multi_chain!(flash_data.clone(), flash_data.clone())
                .collect::<Vec<_>>()
                .into_boxed_slice(),
        )));
        assert_eq!(
            command_list,
            [
                StreamCommand::from_data(command_data.clone(), 0),
                StreamCommand::from_data(command_data.clone(), 8192),
                StreamCommand::from_data(command_data.clone(), 16384),
                StreamCommand::from_data(command_data.clone(), 24576),
            ]
        );
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_unaligned_prefix() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;

        let flash_data = 0..SEGMENT_SIZE_WORDS;
        let data = multi_chain!(
            0..(SEGMENT_SIZE_WORDS / 2),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
            flash_data.clone(),
        )
        .collect::<Vec<_>>();

        let command_list = generate_command_list(
            data.clone().into_boxed_slice(),
            1 << 32,
            u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE,
            u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE / 2,
        );

        assert_eq!(
            command_list,
            [StreamCommand::from_data(
                non_empty(Bytes::from_owner(BytesBox(data.clone().into_boxed_slice()))),
                0
            )]
        );
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_trailing_suffix() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;

        let fill_zero = std::iter::repeat(0u32).take(SEGMENT_SIZE_WORDS as usize);
        let flash_data = 0..(SEGMENT_SIZE_WORDS / 2);
        let data = multi_chain!(
            fill_zero.clone(),
            fill_zero.clone(),
            fill_zero.clone(),
            fill_zero.clone(),
            flash_data.clone(),
        )
        .collect::<Vec<_>>()
        .into_boxed_slice();

        let command_list =
            generate_command_list(data, 1 << 32, u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE, 0);

        assert_eq!(
            command_list,
            [
                StreamCommand::from_fill(0, 0, nz(16384)),
                StreamCommand::from_data(
                    non_empty(Bytes::from_owner(BytesBox(
                        flash_data.collect::<Vec<_>>().into_boxed_slice()
                    ))),
                    16384
                )
            ]
        );
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_tiny_image() {
        const SEGMENT_SIZE_WORDS: u32 = 1024;

        let data = vec![0u32; 8].into_boxed_slice();
        let command_list =
            generate_command_list(data, 1 << 32, u64::from(SEGMENT_SIZE_WORDS) * U32_SIZE, 0);

        assert_eq!(command_list, [StreamCommand::from_fill(0, 0, nz(32))]);
    }

    struct MemFile<B> {
        data: B,
        cursor: usize,
    }

    impl<B> MemFile<B> {
        fn new(data: B) -> Self {
            Self { data, cursor: 0 }
        }
    }

    impl<B: Deref<Target = [u8]>> Seek for MemFile<B> {
        fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
            let new_cursor = match pos {
                SeekFrom::End(v) => {
                    i64::try_from(self.data.len()).map(|e| e + v).and_then(u64::try_from).unwrap()
                }
                SeekFrom::Start(v) => v,
                SeekFrom::Current(v) => {
                    i64::try_from(self.cursor).map(|c| c + v).and_then(u64::try_from).unwrap()
                }
            };
            self.cursor = min(new_cursor.try_into().unwrap(), self.data.len());
            Ok(self.cursor.try_into().unwrap())
        }
    }

    impl<B: Deref<Target = [u8]>> Read for MemFile<B> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if let Some(remaining_data) = self.data.len().checked_sub(self.cursor) {
                let data_length = min(buf.len(), remaining_data);
                (&mut buf[..data_length])
                    .copy_from_slice(&self.data[self.cursor..self.cursor + data_length]);
                self.cursor += data_length;
                Ok(data_length)
            } else {
                Ok(0)
            }
        }
    }

    impl<B: DerefMut<Target = [u8]>> Write for MemFile<B> {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            if let Some(remaining_buffer) = self.data.len().checked_sub(self.cursor) {
                let data_length = min(buf.len(), remaining_buffer);
                (&mut self.data[self.cursor..self.cursor + data_length])
                    .copy_from_slice(&buf[..data_length]);
                self.cursor += data_length;
                Ok(data_length)
            } else {
                Ok(0)
            }
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[fuchsia::test()]
    fn test_stream_command_generation_sparse_basic() {
        let raw = (0u8..255).cycle().take(4096);
        let data = multi_chain!(raw.clone(), raw.clone(), raw.clone(), raw.clone())
            .collect::<Vec<_>>()
            .into_boxed_slice();
        let short_data = raw.clone().collect::<Vec<_>>().into_boxed_slice();

        let builder = SparseImageBuilder::new()
            // Basic raw data
            .add_source(DataSource::Buffer(data.clone()))
            // Skip/DONTCARE gets filtered
            .add_source(DataSource::Skip(16384))
            // Basic fill
            .add_source(DataSource::Fill(0, 4096))
            // Second basic raw data
            .add_source(DataSource::Buffer(data.clone()))
            // Spacer
            .add_source(DataSource::Fill(0, 4096))
            // Raw data smaller than max download
            .add_source(DataSource::Buffer(short_data.clone()));
        let mut sparse_image_file =
            MemFile::new(vec![0u8; builder.built_size().try_into().unwrap()]);
        builder.build(&mut sparse_image_file).unwrap();
        sparse_image_file.seek(SeekFrom::Start(0)).unwrap();

        let sparse_reader = SparseReader::new(sparse_image_file).unwrap();
        let commands = SparseStreamIterator::new(8192, sparse_reader)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();

        let data_helper = non_empty(Bytes::from_owner(
            data[0..8192].iter().copied().collect::<Vec<_>>().into_boxed_slice(),
        ));
        assert_eq!(
            commands,
            [
                StreamCommand::from_data(data_helper.clone(), 0),
                StreamCommand::from_data(data_helper.clone(), 8192),
                StreamCommand::from_fill(0, 32768, nz(16384)),
                StreamCommand::from_data(data_helper.clone(), 49152),
                StreamCommand::from_data(data_helper.clone(), 57344),
                StreamCommand::from_fill(0, 65536, nz(16384)),
                StreamCommand::from_data(non_empty(Bytes::from_owner(short_data)), 81920),
            ]
        );
    }

    #[fuchsia::test]
    fn test_stream_command_generation_empty_image() {
        let command_list = generate_command_list(Box::new([]), 1 << 32, 4096, 0);
        assert!(command_list.is_empty());

        let skip_only_sparse = sparse_image(vec![DataSource::Skip(4096)]);
        let sparse_cmds = SparseStreamIterator::new(1 << 20, skip_only_sparse)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert!(sparse_cmds.is_empty());

        let empty_raw = RawStreamIterator::new(MemFile::new(&[][..]), 0, 4096, 4096, 0)
            .unwrap()
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();
        assert!(empty_raw.is_empty());
    }

    /// Builds a sparse image from `sources` and returns a reader for it.
    fn sparse_image(sources: Vec<DataSource>) -> SparseReader<MemFile<Vec<u8>>> {
        let builder = sources.into_iter().fold(SparseImageBuilder::new(), |b, s| b.add_source(s));
        let mut file = MemFile::new(vec![0u8; builder.built_size().try_into().unwrap()]);
        builder.build(&mut file).unwrap();
        file.seek(SeekFrom::Start(0)).unwrap();
        SparseReader::new(file).unwrap()
    }

    #[fuchsia::test]
    fn test_stream_command_generation_sparse_merges_adjacent_fills() {
        let data = (0u8..255).cycle().take(4096).collect::<Vec<_>>().into_boxed_slice();
        let sparse_reader = sparse_image(vec![
            DataSource::Buffer(data.clone()),
            // Adjacent fills of the same value become one command.
            DataSource::Fill(0, 1024),
            DataSource::Fill(0, 2048),
            // A fill of another value does not merge.
            DataSource::Fill(7, 1024),
            // Fills separated by data or skipped ranges do not merge.
            DataSource::Skip(4096),
            DataSource::Fill(7, 1024),
            DataSource::Buffer(data.clone()),
            DataSource::Fill(7, 1024),
        ]);
        let commands = SparseStreamIterator::new(1 << 20, sparse_reader)
            .collect::<std::io::Result<Vec<_>>>()
            .unwrap();

        let data = non_empty(Bytes::from_owner(data));
        assert_eq!(
            commands,
            [
                StreamCommand::from_data(data.clone(), 0),
                StreamCommand::from_fill(0, 4096, nz(12288)),
                StreamCommand::from_fill(7, 16384, nz(4096)),
                StreamCommand::from_fill(7, 24576, nz(4096)),
                StreamCommand::from_data(data.clone(), 28672),
                StreamCommand::from_fill(7, 32768, nz(4096)),
            ]
        );
        assert_eq!(
            commands.iter().map(|c| c.length_bytes().get()).collect::<Vec<_>>(),
            [4096, 12288, 4096, 4096, 4096, 4096]
        );
    }

    #[fuchsia::test]
    fn test_stream_command_generation_sparse_truncated_image() {
        let data = (0u8..255).cycle().take(8192).collect::<Vec<_>>().into_boxed_slice();
        let builder = SparseImageBuilder::new().add_source(DataSource::Buffer(data));
        let mut image = vec![0u8; builder.built_size().try_into().unwrap()];
        builder.build(&mut MemFile::new(&mut image[..])).unwrap();
        image.truncate(image.len() - 100);
        let sparse_reader = SparseReader::new(MemFile::new(image)).unwrap();

        let mut commands = SparseStreamIterator::new(1 << 20, sparse_reader);
        assert!(commands.next().unwrap().is_err(), "the truncated data fails to read");
        assert!(commands.next().is_none(), "no commands after an error");
    }

    #[fuchsia::test]
    fn test_stream_command_generation_sparse_truncated_subchunk_stops_before_trailing_chunks() {
        struct LimitedReader<R> {
            inner: R,
            remaining_bytes: std::rc::Rc<std::cell::Cell<usize>>,
        }

        impl<R: Read> Read for LimitedReader<R> {
            fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
                let rem = self.remaining_bytes.get();
                if rem == 0 {
                    return Ok(0);
                }
                let max = buf.len().min(rem);
                let n = self.inner.read(&mut buf[..max])?;
                self.remaining_bytes.set(rem - n);
                Ok(n)
            }
        }

        impl<R: Seek> Seek for LimitedReader<R> {
            fn seek(&mut self, pos: SeekFrom) -> std::io::Result<u64> {
                self.inner.seek(pos)
            }
        }

        let data = (0u8..255).cycle().take(8192).collect::<Vec<_>>().into_boxed_slice();
        let builder = SparseImageBuilder::new()
            .add_source(DataSource::Buffer(data))
            .add_source(DataSource::Fill(7, 1024));
        let mut image = vec![0u8; builder.built_size().try_into().unwrap()];
        builder.build(&mut MemFile::new(&mut image[..])).unwrap();

        let remaining_bytes = std::rc::Rc::new(std::cell::Cell::new(usize::MAX));
        let sparse_reader = SparseReader::new(LimitedReader {
            inner: MemFile::new(image),
            remaining_bytes: remaining_bytes.clone(),
        })
        .unwrap();

        // Allow the first 4096-byte subchunk to succeed, then hit EOF 100 bytes into the second.
        remaining_bytes.set(4096 + 100);
        let mut commands = SparseStreamIterator::new(4096, sparse_reader);
        assert!(commands.next().unwrap().is_ok(), "first 4096-byte subchunk succeeds");
        assert!(commands.next().unwrap().is_err(), "truncated second subchunk fails");
        assert!(
            commands.next().is_none(),
            "iterator must fuse after a subchunk error rather than yielding trailing chunks"
        );
    }

    #[fuchsia::test]
    fn test_sparse_zero_size_chunk_filtered() {
        assert!(Chunk::try_from(sparse::Chunk::Raw { start: 0, size: 0 }).is_err());
        assert!(Chunk::try_from(sparse::Chunk::Fill { start: 0, size: 0, value: 0 }).is_err());
    }

    fn assert_raw_stream_matches_generate(
        words: &[u32],
        max_download_bytes: u64,
        segment_size_bytes: u64,
        partition_start_byte: u64,
    ) {
        let expected = generate_command_list(
            words.to_vec().into_boxed_slice(),
            max_download_bytes,
            segment_size_bytes,
            partition_start_byte,
        );
        let bytes = words.as_bytes();
        let actual = RawStreamIterator::new(
            MemFile::new(bytes),
            bytes.len() as u64,
            max_download_bytes,
            segment_size_bytes,
            partition_start_byte,
        )
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
        assert_eq!(actual, expected);
    }

    #[fuchsia::test]
    fn test_raw_stream_iterator_parity_across_windows_and_fills() {
        const SEG_WORDS: usize = 256; // 1 KiB segment
        let seg_bytes = (SEG_WORDS as u64) * U32_SIZE;
        let flash_a = (0..SEG_WORDS as u32).map(|i| i.wrapping_mul(31).wrapping_add(7));
        let flash_b = (0..SEG_WORDS as u32).map(|i| i ^ 0xdead_beef);
        let fill_zero = std::iter::repeat_n(0u32, SEG_WORDS * 5);
        let fill_ones = std::iter::repeat_n(u32::MAX, SEG_WORDS * 3);
        let tail = 100u32..(100 + (SEG_WORDS as u32) / 2);

        let words: Vec<u32> = multi_chain!(
            flash_a.clone(),
            flash_b.clone(),
            flash_a.clone(),
            fill_zero,
            fill_ones,
            flash_b,
            flash_a,
            tail,
        )
        .collect();

        for max_dl in [seg_bytes, seg_bytes * 2, seg_bytes * 3, 1 << 20] {
            for start in [0, seg_bytes / 2, seg_bytes - U32_SIZE, seg_bytes * 3 + 8] {
                assert_raw_stream_matches_generate(&words, max_dl, seg_bytes, start);
            }
        }
    }

    #[fuchsia::test]
    fn test_raw_stream_iterator_crosses_internal_io_buffer() {
        // Exceed RAW_READ_BUF_BYTES (1 MiB) so multiple refills occur across both Fill and Flash.
        let words_per_seg = 128usize; // 512-byte segments (matches GBL block size)
        let seg_bytes = (words_per_seg as u64) * U32_SIZE;
        let fill_words = (RAW_READ_BUF_BYTES / 4) + words_per_seg * 5;
        let flash_words = (RAW_READ_BUF_BYTES / 4) + words_per_seg * 3;
        let mut words = vec![0u32; fill_words];
        words.extend((0..flash_words as u32).map(|i| i.wrapping_add(1)));
        words.extend(std::iter::repeat_n(0x5a5a_5a5au32, fill_words));

        assert_raw_stream_matches_generate(&words, 512 * 1024, seg_bytes, 512 + 128);
        assert_raw_stream_matches_generate(&words, 4 * 1024 * 1024, seg_bytes, 0);
    }

    #[fuchsia::test]
    fn test_raw_stream_iterator_empty_and_tiny() {
        assert_raw_stream_matches_generate(&[], 4096, 4096, 0);
        assert_raw_stream_matches_generate(&[0u32; 8], 4096, 4096, 0);
        assert_raw_stream_matches_generate(&[1, 2, 3, 4], 4096, 4096, 12);
    }

    #[fuchsia::test]
    fn test_raw_stream_iterator_truncated_reader_stops_after_error() {
        let data = vec![0x11u8; 4096];
        // Declare 8192 bytes on a 4096-byte reader.
        let mut iter =
            RawStreamIterator::new(MemFile::new(&data[..]), 8192, 8192, 4096, 0).unwrap();
        assert!(iter.next().unwrap().is_err(), "truncated raw image must return an error");
        assert!(iter.next().is_none(), "iterator must terminate after an error");
    }

    #[fuchsia::test]
    fn test_stream_chunk_schedule_adaptive_uncapped_for_session_and_sharing() {
        const MIB: u64 = 1024 * 1024;
        const MAX_DL: u64 = 252 * MIB;

        // Slow link: 4 MiB (175ms) -> 8 MiB (350ms) -> 16 MiB (400ms holds); tiny/stale chunks
        // never bump or shrink the cap.
        let slow = StreamChunkSchedule::default_adaptive();
        assert_eq!(slow.next_flash_chunk_bytes(MAX_DL, 4096).get(), 4 * MIB);
        slow.observe_flash_transfer(4096, Duration::from_millis(1));
        assert_eq!(slow.current_cap_bytes(), Some(4 * MIB));
        slow.observe_flash_transfer(4 * MIB, Duration::from_millis(175));
        assert_eq!(slow.next_flash_chunk_bytes(MAX_DL, 4096).get(), 8 * MIB);
        slow.observe_flash_transfer(8 * MIB, Duration::from_millis(350));
        assert_eq!(slow.next_flash_chunk_bytes(MAX_DL, 4096).get(), 16 * MIB);
        slow.observe_flash_transfer(16 * MIB, Duration::from_millis(400));
        slow.observe_flash_transfer(4 * MIB, Duration::from_millis(50));
        assert_eq!(slow.next_flash_chunk_bytes(MAX_DL, 4096).get(), 16 * MIB);

        // Fast link: ramps 4 -> 8 -> 16 -> 32 -> 64 MiB and clamps at 64 MiB.
        let fast = StreamChunkSchedule::default_adaptive();
        for expected in [4 * MIB, 8 * MIB, 16 * MIB, 32 * MIB, 64 * MIB, 64 * MIB] {
            assert_eq!(fast.next_flash_chunk_bytes(MAX_DL, 4096).get(), expected);
            fast.observe_flash_transfer(expected, Duration::from_millis(50));
        }

        // Uncapped & `for_session` overrides (sync defaults uncapped, async defaults adaptive).
        let uncapped = StreamChunkSchedule::uncapped();
        assert_eq!(uncapped.current_cap_bytes(), None);
        uncapped.observe_flash_transfer(4 * MIB, Duration::from_millis(1));
        assert_eq!(uncapped.next_flash_chunk_bytes(MAX_DL, 4096).get(), MAX_DL);
        assert_eq!(StreamChunkSchedule::for_session(None, false).current_cap_bytes(), None);
        assert_eq!(StreamChunkSchedule::for_session(None, true).current_cap_bytes(), Some(4 * MIB));
        assert_eq!(StreamChunkSchedule::for_session(Some(0), true).current_cap_bytes(), None);
        let custom_32m = StreamChunkSchedule::for_session(Some(32 * MIB), false);
        for expected in [4 * MIB, 8 * MIB, 16 * MIB, 32 * MIB, 32 * MIB] {
            assert_eq!(custom_32m.next_flash_chunk_bytes(MAX_DL, 4096).get(), expected);
            custom_32m.observe_flash_transfer(expected, Duration::from_millis(10));
        }
        assert_eq!(
            StreamChunkSchedule::for_session(Some(2 * MIB), true)
                .next_flash_chunk_bytes(MAX_DL, 4096)
                .get(),
            2 * MIB
        );

        // Alignment & shared cross-partition state.
        assert_eq!(align_chunk_cap(4096, 65_536, 16_384).get(), 16_384);
        let odd = StreamChunkSchedule::default_adaptive();
        let c0 = odd.next_flash_chunk_bytes(MAX_DL, 12_288).get();
        odd.observe_flash_transfer(c0, Duration::from_millis(50));
        assert_eq!((c0, odd.next_flash_chunk_bytes(MAX_DL, 12_288).get()), (4_190_208, 8_380_416));

        let part_a =
            StreamChunkSchedule::with_adaptive_bounds(4096, 16_384, Duration::from_millis(400));
        let part_b = part_a.clone();
        part_a.observe_flash_transfer(4096, Duration::from_millis(10));
        assert_eq!(part_b.next_flash_chunk_bytes(MAX_DL, 4096).get(), 8192);
        part_b.observe_flash_transfer(8192, Duration::from_millis(10));
        assert_eq!(part_a.next_flash_chunk_bytes(MAX_DL, 4096).get(), 16_384);
    }

    #[fuchsia::test]
    fn test_stream_iterators_default_uncapped_and_adaptive_with_schedule() {
        const MIB: u64 = 1024 * 1024;
        const SIX_MIB_WORDS: usize = (6 * MIB as usize) / 4;

        let raw_words: Vec<u32> = (0..SIX_MIB_WORDS as u32).collect();
        let raw_bytes = raw_words.as_bytes();
        let raw_uncapped = RawStreamIterator::new(
            MemFile::new(raw_bytes),
            raw_bytes.len() as u64,
            16 * MIB,
            4096,
            0,
        )
        .unwrap();
        assert_eq!(raw_uncapped.schedule().current_cap_bytes(), None);
        let uncapped_cmds = raw_uncapped.collect::<std::io::Result<Vec<_>>>().unwrap();
        assert_eq!(uncapped_cmds.len(), 1);
        assert_eq!(uncapped_cmds[0].length_bytes().get(), 6 * MIB);

        let raw_adaptive = RawStreamIterator::with_schedule(
            MemFile::new(raw_bytes),
            raw_bytes.len() as u64,
            16 * MIB,
            4096,
            0,
            StreamChunkSchedule::default_adaptive(),
        )
        .unwrap();
        assert_eq!(raw_adaptive.schedule().current_cap_bytes(), Some(4 * MIB));
        let adaptive_cmds = raw_adaptive.collect::<std::io::Result<Vec<_>>>().unwrap();
        assert_eq!(
            adaptive_cmds.iter().map(|c| c.length_bytes().get()).collect::<Vec<_>>(),
            vec![4 * MIB, 2 * MIB]
        );

        let sparse_buf: Box<[u8]> = vec![0x5au8; 6 * MIB as usize].into_boxed_slice();
        let sparse_uncapped = SparseStreamIterator::new(
            16 * MIB,
            sparse_image(vec![DataSource::Buffer(sparse_buf.clone())]),
        );
        assert_eq!(sparse_uncapped.schedule().current_cap_bytes(), None);
        let sparse_uncapped_cmds = sparse_uncapped.collect::<std::io::Result<Vec<_>>>().unwrap();
        assert_eq!(sparse_uncapped_cmds.len(), 1);
        assert_eq!(sparse_uncapped_cmds[0].length_bytes().get(), 6 * MIB);

        let sparse_adaptive = SparseStreamIterator::with_schedule(
            16 * MIB,
            4096,
            sparse_image(vec![DataSource::Buffer(sparse_buf)]),
            StreamChunkSchedule::default_adaptive(),
        );
        assert_eq!(sparse_adaptive.schedule().current_cap_bytes(), Some(4 * MIB));
        let sparse_adaptive_cmds = sparse_adaptive.collect::<std::io::Result<Vec<_>>>().unwrap();
        assert_eq!(
            sparse_adaptive_cmds.iter().map(|c| c.length_bytes().get()).collect::<Vec<_>>(),
            vec![4 * MIB, 2 * MIB]
        );
    }

    #[fuchsia::test]
    fn test_stream_iterators_adaptive_ramp_lcm_alignment_and_flash_hint() {
        const MAX_DL: u64 = 252 * 1024 * 1024;

        // RawStreamIterator: cold-start hint == true, Fill doesn't consume ramp, adaptive growth.
        let mut raw_words = vec![0u32; 512]; // 2 KiB leading Fill(0)
        raw_words.extend((0..10_240u32).map(|i| i.wrapping_mul(2_654_435_761) + 1));
        let raw_sched =
            StreamChunkSchedule::with_adaptive_bounds(4096, 16_384, Duration::from_millis(400));
        let mut raw_iter = RawStreamIterator::with_schedule(
            MemFile::new(raw_words.as_bytes()),
            (raw_words.len() * 4) as u64,
            MAX_DL,
            1024,
            0,
            raw_sched.clone(),
        )
        .unwrap();
        assert!(raw_iter.next_may_allocate_flash());
        assert_eq!(raw_iter.next().unwrap().unwrap(), StreamCommand::from_fill(0, 0, nz(2048)));
        assert!(raw_iter.next_may_allocate_flash());
        let (mut raw_sizes, mut rebuilt_raw) = (Vec::new(), Vec::new());
        for cmd in &mut raw_iter {
            let StreamOp::Flash { data, crc32 } = cmd.unwrap().op else { panic!("expected Flash") };
            assert_eq!(crc32, crc32fast::hash(&data));
            raw_sizes.push(data.len_u64().get());
            rebuilt_raw.extend_from_slice(&data);
            raw_sched.observe_flash_transfer(data.len_u64().get(), Duration::from_millis(10));
        }
        assert!(!raw_iter.next_may_allocate_flash());
        assert_eq!(raw_sizes, vec![4096, 4096, 8192, 8192, 16_384]);
        assert_eq!(rebuilt_raw.as_slice(), raw_words[512..].as_bytes());

        // SparseStreamIterator: uninit Vec reads, Fill hint, and lcm(6144, 4096) == 12_288.
        let raw_32k: Box<[u8]> =
            (0..32_768usize).map(|i| ((i * 7 + (i >> 8)) & 0xff) as u8).collect();
        let reader =
            sparse_image(vec![DataSource::Fill(0, 1024), DataSource::Buffer(raw_32k.clone())]);
        let sched =
            StreamChunkSchedule::with_adaptive_bounds(16_384, 16_384, Duration::from_millis(400));
        let mut sparse_iter = SparseStreamIterator::with_schedule(MAX_DL, 6144, reader, sched);
        assert!(!sparse_iter.next_may_allocate_flash());
        assert_eq!(sparse_iter.next().unwrap().unwrap(), StreamCommand::from_fill(0, 0, nz(4096)));
        assert!(sparse_iter.next_may_allocate_flash());
        let cmds = (&mut sparse_iter).collect::<std::io::Result<Vec<_>>>().unwrap();
        assert_eq!(
            cmds.iter().map(|c| c.length_bytes().get()).collect::<Vec<_>>(),
            vec![12_288, 12_288, 8192]
        );
        let rebuilt: Vec<u8> = cmds
            .iter()
            .flat_map(|c| match &c.op {
                StreamOp::Flash { data, crc32 } => {
                    assert_eq!(*crc32, crc32fast::hash(data));
                    data.as_ref()
                }
                _ => panic!("expected Flash"),
            })
            .copied()
            .collect();
        assert_eq!(rebuilt.as_slice(), &raw_32k[..]);

        // Overflowing LCM must fall back cleanly to `seg_align` (never saturating to `u64::MAX`).
        let huge_seg = u64::MAX - 3;
        let overflow_iter = SparseStreamIterator::with_schedule(
            u64::MAX,
            huge_seg,
            sparse_image(vec![DataSource::Skip(4096)]),
            StreamChunkSchedule::uncapped(),
        );
        assert_eq!(overflow_iter.align_bytes, huge_seg);
    }
}
