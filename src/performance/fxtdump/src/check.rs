// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Raw-record checks for FXT traces.
//!
//! trace_processor's FXT importer drops several kinds of data without
//! recording a loss: provider buffer-full events, Perfetto blobs whose inline
//! name or payload runs past the record, Perfetto packets that are cut off or
//! misframed in the joined blob stream, and large records whose size doesn't
//! fit in 12 bits. This module walks the FXT records by their headers alone
//! (without decoding record bodies) and reports each of these as a
//! [`CheckReport`].

use fxt::bitfields::{
    BlobRecordHeader, BlobType, LargeRecordHeader, MetadataRecordHeader, MetadataType,
    ProviderEventMetadataRecordHeader, ProviderEventType, ProviderInfoMetadataRecordHeader,
    ProviderSectionMetadataRecordHeader, RecordHeader, RecordType, StringRefHeader,
};
use serde::ser::{Serialize, SerializeStruct, Serializer};
use std::collections::HashMap;

/// Version of the JSON report layout. Bump it when fields change meaning.
pub const SCHEMA_VERSION: u32 = 1;

const WORD_BYTES: u64 = 8;

/// Normal records store their size in 12 bits. trace_processor reads every
/// record size from these bits, including large records.
const MAX_NORMAL_RECORD_WORDS: u64 = 0xFFF;

/// Tag of `Trace.packet` (field 1, wire type LEN) in the joined Perfetto
/// stream.
const PACKET_TAG: u8 = 0x0A;

/// Starnix perfetto_consumer splits each packet into blobs of at most this
/// many bytes (`MAX_BLOB_PAYLOAD_SIZE` in packet_forwarder.rs), so a shorter
/// blob ends a packet and the next blob starts one.
const MAX_BLOB_PAYLOAD_BYTES: u64 = 4096;

/// Limit on how many corrupt stream offsets the report lists.
const MAX_LISTED_OFFSETS: usize = 20;

/// Protobuf varints are at most 10 bytes; the 10th byte holds bit 63 only.
const VARINT_LAST_BYTE_SHIFT: u32 = 63;
const VARINT_SHIFT_STEP: u32 = 7;
const VARINT_PAYLOAD_MASK: u8 = 0x7F;
const VARINT_CONTINUATION_BIT: u8 = 0x80;

/// Overall result of a check, from best to worst.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum Verdict {
    /// No data loss was found.
    Clean,
    /// The trace loads, but some data is lost or misparsed.
    Truncated,
    /// The trace can't be used: it can't be read, has no magic number, or
    /// lacks an expected provider.
    Unusable,
}

impl Verdict {
    /// The name used in the JSON and text output.
    pub fn as_str(&self) -> &'static str {
        match self {
            Verdict::Clean => "CLEAN",
            Verdict::Truncated => "TRUNCATED",
            Verdict::Unusable => "UNUSABLE",
        }
    }
}

impl std::fmt::Display for Verdict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Framing state of the joined Perfetto blob stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum StreamStatus {
    /// The trace has no Perfetto blobs.
    Absent,
    /// Every frame is well formed.
    Ok,
    /// A frame has a bad tag, a bad varint, or a length that runs past a
    /// later packet start.
    Corrupt,
    /// The last packet is cut off.
    Trailing,
}

impl StreamStatus {
    /// The name used in the JSON and text output.
    pub fn as_str(&self) -> &'static str {
        match self {
            StreamStatus::Absent => "ABSENT",
            StreamStatus::Ok => "OK",
            StreamStatus::Corrupt => "CORRUPT",
            StreamStatus::Trailing => "TRAILING",
        }
    }
}

impl std::fmt::Display for StreamStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Records and buffer-full events seen for one trace provider.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize)]
pub struct ProviderStats {
    provider_id: u32,
    name: String,
    records: u64,
    bytes: u64,
    buffer_full_events: u64,
}

impl ProviderStats {
    fn new(provider_id: u32) -> Self {
        Self { provider_id, ..Default::default() }
    }

    pub fn provider_id(&self) -> u32 {
        self.provider_id
    }

    /// The provider name, or "" if no provider info record named it.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Number of non-metadata records in this provider's sections.
    pub fn records(&self) -> u64 {
        self.records
    }

    /// Total size of this provider's non-metadata records.
    pub fn bytes(&self) -> u64 {
        self.bytes
    }

    /// Number of buffer-full (buffer overflow) provider events.
    pub fn buffer_full_events(&self) -> u64 {
        self.buffer_full_events
    }
}

/// Statistics about Perfetto blobs and the stream that joins their payloads.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PerfettoStats {
    blobs: u64,
    malformed_blobs: u64,
    first_malformed_offset: Option<u64>,
    dropped_blobs: u64,
    payload_bytes: u64,
    packets: u64,
    corrupt_offsets: Vec<u64>,
    corruptions: u64,
    // After the first framing error the stream no longer splits into
    // `Trace.packet` frames, so trace_processor misparses everything after it
    // (it skips fields by wire type and stops only on an invalid one), even
    // though the check resyncs.
    bytes_after_first_corruption: u64,
    trailing_missing_bytes: u64,
}

impl PerfettoStats {
    pub fn status(&self) -> StreamStatus {
        // `blobs` also counts dropped blobs, so a trace whose Perfetto blobs
        // were all dropped is OK, not ABSENT.
        if self.blobs == 0 {
            StreamStatus::Absent
        } else if self.corruptions != 0 {
            StreamStatus::Corrupt
        } else if self.trailing_missing_bytes != 0 {
            StreamStatus::Trailing
        } else {
            StreamStatus::Ok
        }
    }

    /// Number of Perfetto blob records, including malformed and dropped ones.
    pub fn blobs(&self) -> u64 {
        self.blobs
    }

    /// Number of blobs whose record size doesn't match their header.
    pub fn malformed_blobs(&self) -> u64 {
        self.malformed_blobs
    }

    /// Trace offset of the first malformed Perfetto blob, if any.
    pub fn first_malformed_offset(&self) -> Option<u64> {
        self.first_malformed_offset
    }

    /// Number of blobs that trace_processor drops because the inline name or
    /// payload runs past the record.
    pub fn dropped_blobs(&self) -> u64 {
        self.dropped_blobs
    }

    /// Size of the joined stream.
    pub fn payload_bytes(&self) -> u64 {
        self.payload_bytes
    }

    /// Number of well-formed `Trace.packet` frames found.
    pub fn packets(&self) -> u64 {
        self.packets
    }

    /// Stream offsets of the first corruptions (at most 20).
    pub fn corrupt_offsets(&self) -> &[u64] {
        &self.corrupt_offsets
    }

    pub fn corruptions(&self) -> u64 {
        self.corruptions
    }

    pub fn bytes_after_first_corruption(&self) -> u64 {
        self.bytes_after_first_corruption
    }

    pub fn trailing_missing_bytes(&self) -> u64 {
        self.trailing_missing_bytes
    }
}

impl Serialize for PerfettoStats {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Derived `status` is serialized last to keep the JSON field layout stable.
        let mut state = serializer.serialize_struct("PerfettoStats", 11)?;
        state.serialize_field("blobs", &self.blobs)?;
        state.serialize_field("malformed_blobs", &self.malformed_blobs)?;
        state.serialize_field("first_malformed_offset", &self.first_malformed_offset)?;
        state.serialize_field("dropped_blobs", &self.dropped_blobs)?;
        state.serialize_field("payload_bytes", &self.payload_bytes)?;
        state.serialize_field("packets", &self.packets)?;
        state.serialize_field("corrupt_offsets", &self.corrupt_offsets)?;
        state.serialize_field("corruptions", &self.corruptions)?;
        state
            .serialize_field("bytes_after_first_corruption", &self.bytes_after_first_corruption)?;
        state.serialize_field("trailing_missing_bytes", &self.trailing_missing_bytes)?;
        state.serialize_field("status", &self.status())?;
        state.end()
    }
}

/// The result of checking one trace.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckReport {
    path: Option<String>,
    file_bytes: u64,
    parsed_bytes: u64,
    records: u64,
    magic_ok: bool,
    parse_error: Option<String>,
    /// In order of first appearance; JSON and text list them by size.
    providers: Vec<ProviderStats>,
    records_without_provider: u64,
    // Large records of 4096 words or more: trace_processor reads every record
    // size from header bits 4..15, so it misreads these and what follows.
    oversized_large_records: u64,
    first_oversized_large_record_offset: Option<u64>,
    perfetto: PerfettoStats,
    missing_providers: Vec<String>,
    verdict: Verdict,
    reasons: Vec<String>,
}

impl CheckReport {
    fn new(path: Option<&str>, file_bytes: u64) -> Self {
        Self {
            path: path.map(str::to_owned),
            file_bytes,
            parsed_bytes: 0,
            records: 0,
            magic_ok: false,
            parse_error: None,
            providers: Vec::new(),
            records_without_provider: 0,
            oversized_large_records: 0,
            first_oversized_large_record_offset: None,
            perfetto: PerfettoStats::default(),
            missing_providers: Vec::new(),
            verdict: Verdict::Clean,
            reasons: Vec::new(),
        }
    }

    /// Returns an UNUSABLE report for a trace that can't be read or
    /// decompressed. `reason` is the only reason; every count is zero.
    ///
    /// No other check runs, so the report has no "no FXT magic number" reason
    /// and no missing providers.
    pub fn unusable(path: &str, reason: impl Into<String>) -> Self {
        let mut report = Self::new(Some(path), 0);
        report.verdict = Verdict::Unusable;
        report.reasons.push(reason.into());
        report
    }

    /// The trace path as given, "-" for stdin, or `None` for in-memory data.
    pub fn path(&self) -> Option<&str> {
        self.path.as_deref()
    }

    pub fn verdict(&self) -> Verdict {
        self.verdict
    }

    /// One human-readable reason per finding, worst first by check order.
    pub fn reasons(&self) -> &[String] {
        &self.reasons
    }

    /// Size of the (decompressed) trace.
    pub fn file_bytes(&self) -> u64 {
        self.file_bytes
    }

    /// Bytes walked before the end of the trace or the first parse error.
    pub fn parsed_bytes(&self) -> u64 {
        self.parsed_bytes
    }

    /// Records walked, including metadata records.
    pub fn records(&self) -> u64 {
        self.records
    }

    pub fn magic_ok(&self) -> bool {
        self.magic_ok
    }

    /// Why the walk stopped early, if it did.
    pub fn parse_error(&self) -> Option<&str> {
        self.parse_error.as_deref()
    }

    /// Non-metadata records seen before any provider info or section record.
    pub fn records_without_provider(&self) -> u64 {
        self.records_without_provider
    }

    pub fn oversized_large_records(&self) -> u64 {
        self.oversized_large_records
    }

    /// Expected providers that the trace lacks, in the order given.
    pub fn missing_providers(&self) -> &[String] {
        &self.missing_providers
    }

    pub fn perfetto(&self) -> &PerfettoStats {
        &self.perfetto
    }

    /// Providers by bytes, largest first. Ties keep the order in which the
    /// providers first appeared in the trace.
    pub fn providers_by_bytes(&self) -> Vec<&ProviderStats> {
        let mut providers: Vec<&ProviderStats> = self.providers.iter().collect();
        // `sort_by` is stable, which keeps ties in first-appearance order.
        providers.sort_by(|a, b| b.bytes.cmp(&a.bytes));
        providers
    }

    /// Renders the report as pretty-printed JSON (2-space indent), without a
    /// trailing newline.
    pub fn to_json_string(&self) -> String {
        // Serializing plain structs, strings and integers to a String can't
        // fail.
        serde_json::to_string_pretty(self).expect("CheckReport is always serializable")
    }

    fn set_verdict(&mut self) {
        let mut unusable = false;
        let mut truncated = false;
        if !self.magic_ok {
            unusable = true;
            self.reasons.push("no FXT magic number at offset 0".to_owned());
        }
        if !self.missing_providers.is_empty() {
            unusable = true;
            self.reasons.push(format!("providers missing: {}", self.missing_providers.join(", ")));
        }
        if let Some(parse_error) = &self.parse_error {
            truncated = true;
            self.reasons.push(format!(
                "FXT parse error ({parse_error}); {} bytes unread",
                self.file_bytes.saturating_sub(self.parsed_bytes)
            ));
        }
        if self.oversized_large_records != 0 {
            truncated = true;
            let offset = self.first_oversized_large_record_offset.unwrap_or_default();
            self.reasons.push(format!(
                "{} large record(s) of 32 KiB or more, which trace_processor misreads; it \
                 misparses the trace from offset {offset}",
                self.oversized_large_records
            ));
        }
        // Providers in order of first appearance, not by size.
        for provider in &self.providers {
            if provider.buffer_full_events != 0 {
                truncated = true;
                let name = if provider.name.is_empty() {
                    provider.provider_id.to_string()
                } else {
                    provider.name.clone()
                };
                self.reasons.push(format!(
                    "provider '{name}' buffer filled {} time(s); records dropped",
                    provider.buffer_full_events
                ));
            }
        }
        let perfetto = &self.perfetto;
        if perfetto.malformed_blobs != 0 {
            truncated = true;
            self.reasons.push(format!(
                "{} of {} Perfetto blobs are malformed ({} dropped by trace_processor)",
                perfetto.malformed_blobs, perfetto.blobs, perfetto.dropped_blobs
            ));
        }
        match perfetto.status() {
            StreamStatus::Corrupt => {
                truncated = true;
                let first = perfetto.corrupt_offsets.first().copied().unwrap_or_default();
                self.reasons.push(format!(
                    "Perfetto stream corrupt {} time(s), first at stream offset {first}; \
                     trace_processor misparses the {} bytes after it",
                    perfetto.corruptions, perfetto.bytes_after_first_corruption
                ));
            }
            StreamStatus::Trailing => {
                truncated = true;
                self.reasons.push(format!(
                    "last Perfetto packet cut off ({} bytes missing)",
                    perfetto.trailing_missing_bytes
                ));
            }
            StreamStatus::Absent | StreamStatus::Ok => {}
        }
        self.verdict = if unusable {
            Verdict::Unusable
        } else if truncated {
            Verdict::Truncated
        } else {
            Verdict::Clean
        };
    }
}

impl Serialize for CheckReport {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        // Emit fields in fixed schema order, with `providers` sorted by byte size.
        let mut state = serializer.serialize_struct("CheckReport", 15)?;
        state.serialize_field("path", &self.path)?;
        state.serialize_field("schema_version", &SCHEMA_VERSION)?;
        state.serialize_field("verdict", &self.verdict)?;
        state.serialize_field("reasons", &self.reasons)?;
        state.serialize_field("file_bytes", &self.file_bytes)?;
        state.serialize_field("parsed_bytes", &self.parsed_bytes)?;
        state.serialize_field("records", &self.records)?;
        state.serialize_field("magic_ok", &self.magic_ok)?;
        state.serialize_field("parse_error", &self.parse_error)?;
        state.serialize_field("records_without_provider", &self.records_without_provider)?;
        state.serialize_field("oversized_large_records", &self.oversized_large_records)?;
        state.serialize_field(
            "first_oversized_large_record_offset",
            &self.first_oversized_large_record_offset,
        )?;
        state.serialize_field("missing_providers", &self.missing_providers)?;
        state.serialize_field("providers", &self.providers_by_bytes())?;
        state.serialize_field("perfetto", &self.perfetto)?;
        state.end()
    }
}

/// Reads the little-endian word at `offset`, if all 8 bytes are present.
fn read_word(data: &[u8], offset: usize) -> Option<u64> {
    let end = offset.checked_add(WORD_BYTES as usize)?;
    let bytes: [u8; 8] = data.get(offset..end)?.try_into().ok()?;
    Some(u64::from_le_bytes(bytes))
}

/// Rounds a byte count up to whole 8-byte words.
fn words(num_bytes: u64) -> u64 {
    num_bytes.div_ceil(WORD_BYTES)
}

/// State of the record walk in [`check_bytes`].
struct Walker<'a> {
    data: &'a [u8],
    report: CheckReport,
    /// Index into `report.providers` by provider id.
    provider_index: HashMap<u32, usize>,
    /// Index into `report.providers` of the provider whose section is open.
    current_provider: Option<usize>,
    /// Non-empty Perfetto blob payloads kept by trace_processor, in order.
    chunks: Vec<&'a [u8]>,
    /// Total byte length across `chunks`.
    stream_len: usize,
    /// Offsets in the joined Perfetto stream where a packet must start.
    packet_starts: Vec<usize>,
    /// Whether the last kept blob was short, so the next blob starts a packet.
    previous_blob_ended_packet: bool,
}

impl<'a> Walker<'a> {
    fn new(data: &'a [u8], path: Option<&str>) -> Self {
        Self {
            data,
            report: CheckReport::new(path, data.len() as u64),
            provider_index: HashMap::new(),
            current_provider: None,
            chunks: Vec::new(),
            stream_len: 0,
            packet_starts: Vec::new(),
            previous_blob_ended_packet: true,
        }
    }

    /// Returns the index of the provider with this id, adding it if needed.
    fn provider(&mut self, provider_id: u32) -> usize {
        let providers = &mut self.report.providers;
        *self.provider_index.entry(provider_id).or_insert_with(|| {
            providers.push(ProviderStats::new(provider_id));
            providers.len() - 1
        })
    }

    /// Walks every record. Stops at the first record whose size is zero or
    /// runs past the end of the data, since nothing reliable is left to skip
    /// by.
    fn walk_records(&mut self) {
        let data = self.data;
        let end = data.len();
        let mut pos: usize = 0;
        while let Some(header) = read_word(data, pos) {
            let record_type = RecordHeader::from(header).try_record_type();
            let size_words: u64 = match record_type {
                Ok(RecordType::LargeBlob) => LargeRecordHeader::from(header).record_size().into(),
                _ => RecordHeader::from(header).record_size().into(),
            };
            // At most 2^32 words for large records, so this can't overflow.
            let size = size_words * WORD_BYTES;
            let remaining = (end - pos) as u64;
            if size == 0 || size > remaining {
                let record_type_bits = match record_type {
                    Ok(record_type) => record_type as u8,
                    Err(invalid) => invalid.0,
                };
                self.report.parse_error = Some(format!(
                    "bad record size {size} (type {record_type_bits}) at offset {pos}"
                ));
                break;
            }
            // `size <= remaining`, so it fits in usize and `pos + size <= end`.
            let size_usize = size as usize;

            // Counted before the provider info name check below, so a record
            // whose name overruns it is still counted although the walk stops
            // at its offset.
            self.report.records += 1;
            if matches!(record_type, Ok(RecordType::LargeBlob))
                && size_words > MAX_NORMAL_RECORD_WORDS
            {
                self.report.oversized_large_records += 1;
                self.report.first_oversized_large_record_offset.get_or_insert(pos as u64);
            }

            if matches!(record_type, Ok(RecordType::Metadata)) {
                if let Err(error) = self.add_metadata_record(header, pos, size) {
                    self.report.parse_error = Some(error);
                    break;
                }
            } else if let Some(index) = self.current_provider {
                let provider = &mut self.report.providers[index];
                provider.records += 1;
                provider.bytes += size;
            } else {
                self.report.records_without_provider += 1;
            }

            // Perfetto blobs are joined even when no provider section is open,
            // although trace_processor drops records without a provider. Large
            // (type 15) blobs are never Perfetto blobs.
            if matches!(record_type, Ok(RecordType::Blob))
                && matches!(BlobRecordHeader::from(header).try_blob_type(), Ok(BlobType::Perfetto))
            {
                self.add_perfetto_blob(header, pos, size_words);
            }
            pos += size_usize;
        }

        self.report.parsed_bytes = pos as u64;
        if self.report.parse_error.is_none() && pos != end {
            // 1 to 7 trailing bytes after the last whole word are reported as a parse error.
            self.report.parse_error = Some(format!("{} trailing bytes at offset {pos}", end - pos));
        }
    }

    /// Tracks provider info, provider section and provider event records.
    /// Returns an error message if a provider name overruns its record.
    /// Metadata records never count toward a provider's records.
    fn add_metadata_record(&mut self, header: u64, pos: usize, size: u64) -> Result<(), String> {
        match MetadataRecordHeader::from(header).try_metadata_type() {
            Ok(MetadataType::ProviderInfo) => {
                let info = ProviderInfoMetadataRecordHeader::from(header);
                let name_len = u64::from(info.name_len());
                if WORD_BYTES + name_len > size {
                    return Err(format!(
                        "provider info name ({name_len} bytes) overruns its {size}-byte record \
                         at offset {pos}"
                    ));
                }
                let name_start = pos + WORD_BYTES as usize;
                let name_bytes =
                    self.data.get(name_start..name_start + name_len as usize).unwrap_or_default();
                // Invalid UTF-8 becomes U+FFFD, like Python's "replace".
                let name = String::from_utf8_lossy(name_bytes).into_owned();
                let index = self.provider(info.provider_id());
                self.report.providers[index].name = name;
                self.current_provider = Some(index);
            }
            Ok(MetadataType::ProviderSection) => {
                let section = ProviderSectionMetadataRecordHeader::from(header);
                // Unlike trace_processor, an unknown provider id creates an
                // unnamed provider that the following records count toward.
                self.current_provider = Some(self.provider(section.provider_id()));
            }
            Ok(MetadataType::ProviderEvent) => {
                let event = ProviderEventMetadataRecordHeader::from(header);
                if matches!(event.try_event_type(), Ok(ProviderEventType::BufferOverflow)) {
                    let index = self.provider(event.provider_id());
                    self.report.providers[index].buffer_full_events += 1;
                }
            }
            Ok(MetadataType::TraceInfo) | Err(_) => {}
        }
        Ok(())
    }

    /// Mirrors how trace_processor reads a Perfetto blob: it skips the inline
    /// name, then drops the whole blob if the payload runs past the record.
    /// Otherwise the payload is appended to the joined stream.
    fn add_perfetto_blob(&mut self, header: u64, pos: usize, size_words: u64) {
        let stats = &mut self.report.perfetto;
        stats.blobs += 1;
        let blob = BlobRecordHeader::from(header);
        let name_ref = StringRefHeader::from(blob.name_ref());
        // Index refs, including the empty ref 0, have no name bytes.
        let name_len = if name_ref.is_inline() { u64::from(name_ref.id_or_len()) } else { 0 };
        let blob_size = u64::from(blob.blob_size());
        if 1 + words(name_len) + words(blob_size) != size_words {
            stats.malformed_blobs += 1;
            stats.first_malformed_offset.get_or_insert(pos as u64);
        }
        // Relative to the record start; all terms are small (< 2^17 bytes).
        let payload_start = WORD_BYTES + words(name_len) * WORD_BYTES;
        let payload_end = payload_start + blob_size;
        if payload_end > size_words * WORD_BYTES {
            stats.dropped_blobs += 1;
            // A dropped blob may be the first chunk of a packet, so the next
            // blob can't be trusted to start one.
            self.previous_blob_ended_packet = false;
            return;
        }
        // The payload lies within the record, which lies within `data`.
        let payload = self
            .data
            .get(pos + payload_start as usize..pos + payload_end as usize)
            .unwrap_or_default();
        if !payload.is_empty() {
            if self.previous_blob_ended_packet {
                self.packet_starts.push(self.stream_len);
            }
            self.chunks.push(payload);
            self.stream_len += payload.len();
        }
        stats.payload_bytes += blob_size;
        self.previous_blob_ended_packet = blob_size < MAX_BLOB_PAYLOAD_BYTES;
    }

    fn finish(mut self, expect_providers: &[impl AsRef<str>]) -> CheckReport {
        check_perfetto_stream(
            &self.chunks,
            self.stream_len,
            &self.packet_starts,
            &mut self.report.perfetto,
        );
        let report = &mut self.report;
        report.missing_providers = expect_providers
            .iter()
            .map(AsRef::as_ref)
            .filter(|expected| !report.providers.iter().any(|p| p.name == *expected))
            .map(str::to_owned)
            .collect();
        report.set_verdict();
        self.report
    }
}

/// Monotonic cursor over concatenated non-empty byte slices.
#[derive(Clone, Copy)]
struct StreamCursor<'a> {
    chunks: &'a [&'a [u8]],
    chunk_idx: usize,
    in_chunk: usize,
    offset: usize,
}

impl<'a> StreamCursor<'a> {
    fn new(chunks: &'a [&'a [u8]]) -> Self {
        Self { chunks, chunk_idx: 0, in_chunk: 0, offset: 0 }
    }

    fn offset(&self) -> usize {
        self.offset
    }

    /// Returns the byte at the current position and advances by 1, or `None` at EOF.
    fn next_byte(&mut self) -> Option<u8> {
        let chunk = *self.chunks.get(self.chunk_idx)?;
        let byte = chunk[self.in_chunk];
        self.in_chunk += 1;
        self.offset += 1;
        if self.in_chunk == chunk.len() {
            self.chunk_idx += 1;
            self.in_chunk = 0;
        }
        Some(byte)
    }

    /// Advances the cursor forward by `delta` bytes (clamping at EOF).
    fn advance(&mut self, mut delta: usize) {
        while delta > 0 {
            let Some(chunk) = self.chunks.get(self.chunk_idx) else {
                break;
            };
            let left_in_chunk = chunk.len() - self.in_chunk;
            if delta < left_in_chunk {
                self.in_chunk += delta;
                self.offset += delta;
                return;
            }
            delta -= left_in_chunk;
            self.offset += left_in_chunk;
            self.chunk_idx += 1;
            self.in_chunk = 0;
        }
    }
}

/// Records a corruption at stream offset `at` and returns the position to
/// resync at: the first packet start after `at`, or `None` if there is none.
fn record_corruption(
    stats: &mut PerfettoStats,
    packet_starts: &[usize],
    end: usize,
    at: usize,
    next_start: &mut usize,
) -> Option<usize> {
    if stats.corruptions == 0 {
        stats.bytes_after_first_corruption = (end - at) as u64;
    }
    stats.corruptions += 1;
    if stats.corrupt_offsets.len() < MAX_LISTED_OFFSETS {
        stats.corrupt_offsets.push(at as u64);
    }
    while packet_starts.get(*next_start).is_some_and(|&start| start <= at) {
        *next_start += 1;
    }
    packet_starts.get(*next_start).copied()
}

/// Walks the joined Perfetto blob payloads as `Trace.packet` frames
/// (`0x0a <varint length> <bytes>`).
///
/// After a framing error, this resumes at the next blob known to start a
/// packet (one that follows a short blob), only to count further damage.
/// trace_processor itself doesn't resync: it misparses the bytes after the
/// error.
fn check_perfetto_stream(
    chunks: &[&[u8]],
    end: usize,
    packet_starts: &[usize],
    stats: &mut PerfettoStats,
) {
    let mut pos = StreamCursor::new(chunks);
    // Index of the first packet start that the walk hasn't passed.
    let mut next_start: usize = 0;

    loop {
        let start = pos.offset();
        let mut cursor = pos;
        let Some(tag) = cursor.next_byte() else {
            return;
        };
        if tag != PACKET_TAG {
            match record_corruption(stats, packet_starts, end, start, &mut next_start) {
                Some(resync) => {
                    pos.advance(resync - start);
                    continue;
                }
                None => return,
            }
        }

        let mut length: u64 = 0;
        let mut shift: u32 = 0;
        let mut bad_frame = false;
        loop {
            let Some(byte) = cursor.next_byte() else {
                // A varint cut off by the end of the stream: the last packet
                // is cut off, even if later packet starts exist.
                stats.trailing_missing_bytes = 1;
                return;
            };
            if shift == VARINT_LAST_BYTE_SHIFT && byte > 1 {
                // More than 64 bits.
                bad_frame = true;
                break;
            }
            length |= u64::from(byte & VARINT_PAYLOAD_MASK) << shift;
            shift += VARINT_SHIFT_STEP;
            if byte & VARINT_CONTINUATION_BIT == 0 {
                break;
            }
        }

        // Advance `next_start` to the first known packet start strictly after `start`.
        while packet_starts.get(next_start).is_some_and(|&s| s <= start) {
            next_start += 1;
        }
        let next_packet_start = packet_starts.get(next_start).copied();

        // `cursor.offset() <= end` here. Compare against what is left instead
        // of computing `cursor.offset() + length`, which can overflow.
        let available = (end - cursor.offset()) as u64;
        if !bad_frame {
            if let Some(boundary) = next_packet_start {
                // A frame cannot extend past a subsequent known packet start
                // (e.g. after a dropped continuation blob or corrupted length).
                if cursor.offset() > boundary || length > (boundary - cursor.offset()) as u64 {
                    bad_frame = true;
                }
            } else if length > available {
                // Can be set after an earlier corruption and resync, so it is
                // non-zero under CORRUPT too.
                stats.trailing_missing_bytes = length - available;
                return;
            }
        }
        if bad_frame {
            match record_corruption(stats, packet_starts, end, start, &mut next_start) {
                Some(resync) => {
                    pos.advance(resync - start);
                    continue;
                }
                None => return,
            }
        }
        stats.packets += 1;
        // `length <= available`, so this stays within the stream.
        cursor.advance(length as usize);
        pos = cursor;
    }
}

/// Checks the raw FXT records in `data` (an uncompressed trace).
///
/// `path` is only copied into the report. `expect_providers` lists provider
/// names that must appear; missing ones make the verdict UNUSABLE.
///
/// This never panics, whatever `data` holds.
pub fn check_bytes(
    data: &[u8],
    path: Option<&str>,
    expect_providers: &[impl AsRef<str>],
) -> CheckReport {
    let mut walker = Walker::new(data, path);
    // The magic number record is also a valid metadata record (trace info),
    // so the walk starts at offset 0 either way and counts it.
    walker.report.magic_ok = fxt::is_magic(data);
    walker.walk_records();
    walker.finish(expect_providers)
}

#[cfg(test)]
mod tests;
