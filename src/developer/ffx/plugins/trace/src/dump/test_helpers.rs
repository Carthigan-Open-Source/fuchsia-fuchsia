// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Shared FXT record builders and compression/temp-file helpers for unit tests.

use flate2::Compression as GzipLevel;
use flate2::write::GzEncoder;
use fxt::bitfields::{
    BlobRecordHeader, BlobType, ProviderEventMetadataRecordHeader, ProviderEventType,
    ProviderInfoMetadataRecordHeader, ProviderSectionMetadataRecordHeader, StringRefHeader,
};
use std::io::Write;
use std::path::PathBuf;

pub const STARNIX_PROVIDER_ID: u32 = 7;
pub const STARNIX_NAME: &str = "starnix_kernel.cm";

/// Tag of `Trace.packet` (field 1, wire type LEN) in the joined Perfetto stream.
const PACKET_TAG: u8 = 0x0A;

pub fn words_bytes(words: &[u64]) -> Vec<u8> {
    words.iter().flat_map(|word| word.to_le_bytes()).collect()
}

pub fn pad(data: &[u8]) -> Vec<u8> {
    let mut padded = data.to_vec();
    padded.resize(data.len().div_ceil(8) * 8, 0);
    padded
}

pub fn magic() -> Vec<u8> {
    fxt::FXT_MAGIC_BYTES.to_vec()
}

/// A trace with the magic number, `starnix_kernel.cm` provider info and section,
/// followed by `records`.
pub fn provider_trace(records: &[Vec<u8>]) -> Vec<u8> {
    let mut data = magic();
    data.extend(provider_info(STARNIX_PROVIDER_ID, STARNIX_NAME));
    data.extend(provider_section(STARNIX_PROVIDER_ID));
    for record in records {
        data.extend_from_slice(record);
    }
    data
}

/// A one-word record of reserved type 15, which can't be parsed.
pub fn invalid_record() -> Vec<u8> {
    words_bytes(&[(1 << 4) | 15])
}

/// Metadata record (type 0), provider info (metadata type 1).
pub fn provider_info(provider_id: u32, name: &str) -> Vec<u8> {
    let body = pad(name.as_bytes());
    let mut header = ProviderInfoMetadataRecordHeader::default();
    header
        .set_record_size((1 + body.len() / 8) as u16)
        .set_provider_id(provider_id)
        .set_name_len(name.len() as u8);
    [header.bits().to_le_bytes().to_vec(), body].concat()
}

/// Metadata record (type 0), provider section (metadata type 2).
pub fn provider_section(provider_id: u32) -> Vec<u8> {
    let mut header = ProviderSectionMetadataRecordHeader::default();
    header.set_record_size(1).set_provider_id(provider_id);
    header.bits().to_le_bytes().to_vec()
}

/// Metadata record (type 0), provider event (metadata type 3), buffer overflow.
pub fn buffer_full(provider_id: u32) -> Vec<u8> {
    let mut header = ProviderEventMetadataRecordHeader::default();
    header
        .set_record_size(1)
        .set_provider_id(provider_id)
        .set_event_type(ProviderEventType::BufferOverflow);
    header.bits().to_le_bytes().to_vec()
}

/// A Perfetto blob with an inline `name` (an index ref if `name` is empty).
/// With `omit_name`, the header declares the name but the record lacks its bytes.
pub fn named_perfetto_blob(payload: &[u8], name: &[u8], omit_name: bool) -> Vec<u8> {
    let name_ref =
        if name.is_empty() { 1 } else { StringRefHeader::inline(name.len() as u16).bits() };
    let name_bytes = if omit_name { Vec::new() } else { pad(name) };
    let body = [name_bytes, pad(payload)].concat();
    let mut header = BlobRecordHeader::default();
    header
        .set_record_size((1 + body.len() / 8) as u16)
        .set_name_ref(name_ref)
        .set_blob_size(payload.len() as u16)
        .set_blob_type(BlobType::Perfetto);
    [header.bits().to_le_bytes().to_vec(), body].concat()
}

pub fn perfetto_blob(payload: &[u8]) -> Vec<u8> {
    named_perfetto_blob(payload, b"", false)
}

/// A `Trace.packet` frame with a `size`-byte payload.
pub fn packet(size: usize) -> Vec<u8> {
    let mut frame = vec![PACKET_TAG];
    let mut value = size;
    loop {
        let byte = (value & 0x7F) as u8;
        value >>= 7;
        frame.push(byte | if value != 0 { 0x80 } else { 0 });
        if value == 0 {
            break;
        }
    }
    frame.resize(frame.len() + size, b'x');
    frame
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut encoder = GzEncoder::new(Vec::new(), GzipLevel::default());
    encoder.write_all(data).unwrap();
    encoder.finish().unwrap()
}

pub fn zstd(data: &[u8]) -> Vec<u8> {
    zstd::encode_all(data, 0).unwrap()
}

pub fn write_temp(dir: &tempfile::TempDir, name: &str, contents: &[u8]) -> PathBuf {
    let path = dir.path().join(name);
    std::fs::write(&path, contents).unwrap();
    path
}

/// Writes `provider_trace(records)` to `trace.fxt` in `dir` and returns its
/// path.
pub fn write_trace(dir: &tempfile::TempDir, records: &[Vec<u8>]) -> String {
    write_temp(dir, "trace.fxt", &provider_trace(records)).to_str().unwrap().to_owned()
}

/// Event types for `event`.
pub const INSTANT: u8 = 0;
pub const DURATION_BEGIN: u8 = 2;

/// An event record of `event_type` with an inline process, thread, category
/// and name.
pub fn event(event_type: u8, category: &str, name: &str) -> Vec<u8> {
    let mut header = fxt::event::EventHeader::empty();
    header.set_event_type(event_type);
    header.set_category_ref(StringRefHeader::inline(category.len() as u16).bits());
    header.set_name_ref(StringRefHeader::inline(name.len() as u16).bits());
    let words = fxt::fxt_builder::FxtBuilder::new(header)
        // Timestamp, process koid and thread koid.
        .atom(1u64.to_le_bytes())
        .atom(2u64.to_le_bytes())
        .atom(3u64.to_le_bytes())
        .atom(category)
        .atom(name)
        .build();
    words_bytes(&words)
}

/// Records the parser returns: two `kernel:ipc` duration begins for `Open`,
/// one for `Read`, a `ChannelMessage` one (which `fidl` ignores), a `gfx`
/// instant and a buffer-full event.
pub fn fixture_records() -> Vec<Vec<u8>> {
    vec![
        event(DURATION_BEGIN, "kernel:ipc", "Open"),
        event(DURATION_BEGIN, "kernel:ipc", "Read"),
        event(DURATION_BEGIN, "kernel:ipc", "Open"),
        event(DURATION_BEGIN, "kernel:ipc", "ChannelMessage"),
        event(INSTANT, "gfx", "Present"),
        buffer_full(STARNIX_PROVIDER_ID),
    ]
}
