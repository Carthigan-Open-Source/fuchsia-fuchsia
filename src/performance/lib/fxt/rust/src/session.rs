// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::error::ParseWarning;
use crate::init::{InitRecord, Ticks};
use crate::metadata::{
    MetadataRecord, Provider, ProviderEventMetadataRecord, ProviderInfoMetadataRecord,
    ProviderSectionMetadataRecord, TraceInfoMetadataRecord,
};
use crate::string::{RawByteStringRef, StringRecord, StringRef};
use crate::thread::{ProcessKoid, ProcessRef, ThreadKoid, ThreadRecord, ThreadRef};
use crate::{ParseError, ParsedWithOriginalBytes, RawTraceRecord, TraceRecord};
use bstr::ByteSlice;
use flyweights::{FlyByteStr, FlyStr};
use fuchsia_sync::Mutex;
use futures::{AsyncRead, AsyncReadExt, SinkExt, Stream};
use std::collections::BTreeMap;
use std::num::{NonZeroU8, NonZeroU16};

pub fn parse_full_session<'a>(
    buf: &'a [u8],
) -> Result<(Vec<TraceRecord>, Vec<ParseWarning>), ParseError> {
    let mut parser = SessionParser::new(std::io::Cursor::new(buf));
    let mut records = vec![];
    while let Some(record) = parser.next() {
        records.push(record?);
    }
    Ok((records, parser.take_warnings()))
}

#[derive(Debug, PartialEq, Eq)]
enum ReaderState {
    Active,
    Eof,
    Stopped,
}

#[derive(Debug)]
pub struct SessionParser<R> {
    buffer: Vec<u8>,
    /// Number of valid, unread bytes at the front of `buffer`.
    valid_len: usize,
    reader: R,
    resolver: ResolveCtx,
    state: ReaderState,
    have_seen_magic_number: bool,
    parsed_bytes: Vec<u8>,
    record_range: std::ops::Range<usize>,
    /// Number of bytes of the session consumed so far, including skipped records.
    offset: u64,
}

impl<R: std::io::Read> SessionParser<R> {
    pub fn new(reader: R) -> Self {
        Self::from_reader(reader)
    }
}

impl<R> SessionParser<R> {
    fn from_reader(reader: R) -> Self {
        Self {
            buffer: vec![],
            valid_len: 0,
            reader,
            resolver: ResolveCtx::new(),
            state: ReaderState::Active,
            have_seen_magic_number: false,
            parsed_bytes: vec![],
            record_range: Default::default(),
            offset: 0,
        }
    }

    pub fn take_warnings(&self) -> Vec<ParseWarning> {
        self.resolver.take_warnings()
    }

    /// Returns the bytes consumed by the last call to `next()`. If that call returned an error for
    /// a record that was skipped, this includes the skipped record.
    pub fn parsed_bytes(&self) -> &[u8] {
        return &self.parsed_bytes;
    }

    pub fn record_range(&self) -> std::ops::Range<usize> {
        self.record_range.clone()
    }

    fn consume_buffer(&mut self, len: usize) {
        // Remember which bytes within self.parsed_bytes represent the record we're parsing.
        self.record_range = self.parsed_bytes.len()..self.parsed_bytes.len() + len;
        self.parsed_bytes.extend(&self.buffer[..len]);
        self.offset += len as u64;
        self.buffer.copy_within(len..self.valid_len, 0);
        self.valid_len -= len;
    }

    fn parse_next(&mut self) -> ParseOutcome {
        match RawTraceRecord::parse(&self.buffer[..self.valid_len]) {
            Ok((_rem, ParsedWithOriginalBytes { parsed: raw_record, bytes })) => {
                let parsed_len = bytes.len();

                // Make sure the first record we encounter is the magic number record.
                if raw_record.is_magic_number() {
                    self.have_seen_magic_number = true;
                }
                let resolve_res = if self.have_seen_magic_number {
                    // Resolve the record to end our borrow on the buffer before rotating it.
                    TraceRecord::resolve(&mut self.resolver, raw_record)
                } else {
                    Err(ParseError::MissingMagicNumber)
                };
                self.consume_buffer(parsed_len);

                match resolve_res {
                    // Updated resolution state but don't have any logical records to return,
                    // try again.
                    Ok(None) => ParseOutcome::Continue,
                    Ok(Some(resolved)) => ParseOutcome::GotRecord(resolved),
                    Err(e) => ParseOutcome::Error(e),
                }
            }
            Err(nom::Err::Error(e) | nom::Err::Failure(e)) => {
                // Skip the bad record using the size from its header so that the next record can
                // still be parsed.
                match RawTraceRecord::size_bytes(&self.buffer[..self.valid_len]) {
                    Ok(size_bytes) if size_bytes > 0 && size_bytes <= self.valid_len => {
                        self.consume_buffer(size_bytes);
                        ParseOutcome::Error(e)
                    }
                    // Without a usable size there's no way to find where the next record starts.
                    _ => ParseOutcome::Error(self.stop(e)),
                }
            }
            Err(nom::Err::Incomplete(needed)) => {
                ParseOutcome::NeedMoreBytes(match needed {
                    // Fall back to asking for the max trace record size if we don't know
                    // how much we want.
                    nom::Needed::Unknown => 32768,
                    nom::Needed::Size(n) => n.into(),
                })
            }
        }
    }

    /// Stops parsing and returns the final error, which reports how far into the session parsing
    /// got.
    fn stop(&mut self, cause: ParseError) -> ParseError {
        self.buffer = vec![];
        self.valid_len = 0;
        self.state = ReaderState::Stopped;
        ParseError::Stopped { parsed_bytes: self.offset, cause: Box::new(cause) }
    }
}

enum ParseOutcome {
    GotRecord(TraceRecord),
    Continue,
    Error(ParseError),
    NeedMoreBytes(usize),
}

// We use a macro here because it's difficult to abstract over sync vs. async for read callbacks.
macro_rules! fill_buffer {
    ($self:ident, $read_buf:ident, $needed:ident, $read_result:expr) => {{
        match $self.state {
            ReaderState::Stopped => return None,
            ReaderState::Eof => {
                // We already reached the end of the reader and still failed to parse, so
                // this iterator is done.
                if $self.valid_len == 0 {
                    return None;
                }
                // The leftover bytes are the start of a record that was cut off.
                return Some(Err($self.stop(ParseError::TruncatedRecord)));
            }
            ReaderState::Active => {
                // Cap per-read growth so a corrupted or truncated 32-bit large record header
                // cannot trigger a multi-gigabyte upfront allocation before EOF is observed.
                const MAX_READ_CHUNK: usize = 1024 * 1024;
                let target_len = $self.valid_len + $needed.min(MAX_READ_CHUNK);
                if $self.buffer.len() < target_len {
                    $self.buffer.resize(target_len, 0);
                }
                let $read_buf = &mut $self.buffer[$self.valid_len..target_len];
                let bytes_read = match $read_result {
                    Ok(b) => b,
                    Err(e) => return Some(Err(ParseError::Io(e))),
                };
                if bytes_read == 0 {
                    $self.state = ReaderState::Eof;
                }
                $self.valid_len += bytes_read;
            }
        }
    }};
}

impl<R: std::io::Read> Iterator for SessionParser<R> {
    type Item = Result<TraceRecord, ParseError>;
    fn next(&mut self) -> Option<Self::Item> {
        if self.state == ReaderState::Stopped {
            return None;
        }
        // Clear out previously parsed bytes
        self.parsed_bytes.clear();
        self.record_range = 0..0;
        loop {
            match self.parse_next() {
                ParseOutcome::GotRecord(r) => return Some(Ok(r)),
                ParseOutcome::Error(e) => return Some(Err(e)),
                ParseOutcome::Continue => continue,
                ParseOutcome::NeedMoreBytes(needed) => {
                    fill_buffer!(self, read_buf, needed, self.reader.read(read_buf));
                }
            }
        }
    }
}

impl<R: AsyncRead + Send + Unpin + 'static> SessionParser<R> {
    pub fn new_async(
        reader: R,
    ) -> (impl Stream<Item = Result<TraceRecord, ParseError>>, fuchsia_async::Task<Vec<ParseWarning>>)
    {
        // Bounce the records through a channel to avoid a Stream impl and all the pinning.
        let (mut send, recv) = futures::channel::mpsc::channel(1);
        let pump_task = fuchsia_async::Task::spawn(async move {
            let mut parser = Self::from_reader(reader);

            while let Some(next) = parser.next_async().await {
                if send.send(next).await.is_err() {
                    // The listener has disconnected, don't need to keep parsing.
                    break;
                }
            }

            parser.take_warnings()
        });

        (recv, pump_task)
    }

    pub async fn next_async(&mut self) -> Option<Result<TraceRecord, ParseError>> {
        if self.state == ReaderState::Stopped {
            return None;
        }
        // Clear out previously parsed bytes
        self.parsed_bytes.clear();
        self.record_range = 0..0;
        loop {
            match self.parse_next() {
                ParseOutcome::GotRecord(r) => return Some(Ok(r)),
                ParseOutcome::Error(e) => return Some(Err(e)),
                ParseOutcome::Continue => continue,
                ParseOutcome::NeedMoreBytes(needed) => {
                    fill_buffer!(self, read_buf, needed, self.reader.read(read_buf).await);
                }
            }
        }
    }
}

#[derive(Debug)]
pub(crate) struct ResolveCtx {
    ticks_per_second: u64,
    current_provider: Option<Provider>,
    providers: BTreeMap<u32, FlyStr>,
    strings: BTreeMap<u32, BTreeMap<NonZeroU16, FlyStr>>,
    threads: BTreeMap<NonZeroU8, (ProcessKoid, ThreadKoid)>,
    warnings: Mutex<Vec<ParseWarning>>,
}

impl ResolveCtx {
    pub fn new() -> Self {
        Self {
            ticks_per_second: 1,
            current_provider: None,
            providers: Default::default(),
            strings: Default::default(),
            threads: Default::default(),
            warnings: Default::default(),
        }
    }

    pub fn add_warning(&self, warning: ParseWarning) {
        self.warnings.lock().push(warning);
    }

    pub fn take_warnings(&self) -> Vec<ParseWarning> {
        let mut guard = self.warnings.lock();
        std::mem::replace(&mut *guard, Vec::new())
    }

    pub fn current_provider(&self) -> Option<Provider> {
        self.current_provider.clone()
    }

    pub fn get_provider(&mut self, id: u32) -> Result<Provider, ParseError> {
        let name = if let Some(name) = self.providers.get(&id).cloned() {
            name
        } else {
            self.add_warning(ParseWarning::UnknownProviderId(id));
            "<unknown>".into()
        };

        Ok(Provider { id, name })
    }

    pub fn on_metadata_record(
        &mut self,
        m: MetadataRecord,
    ) -> Result<Option<TraceRecord>, ParseError> {
        Ok(match m {
            // No action to take on the magic number.
            MetadataRecord::TraceInfo(TraceInfoMetadataRecord::MagicNumber) => None,

            MetadataRecord::ProviderInfo(ProviderInfoMetadataRecord { provider_id, name }) => {
                self.providers.insert(provider_id, name.clone());
                self.current_provider = Some(Provider { id: provider_id, name: name });
                None
            }
            MetadataRecord::ProviderSection(ProviderSectionMetadataRecord { provider_id }) => {
                let new_provider = self.get_provider(provider_id)?;
                self.current_provider = Some(new_provider);
                None
            }
            MetadataRecord::ProviderEvent(ProviderEventMetadataRecord { provider_id, event }) => {
                Some(TraceRecord::ProviderEvent {
                    provider: self.get_provider(provider_id)?,
                    event,
                })
            }
            MetadataRecord::Unknown { raw_type } => {
                self.add_warning(ParseWarning::UnknownMetadataRecordType(raw_type));
                None
            }
        })
    }

    pub fn on_init_record(&mut self, InitRecord { ticks_per_second }: InitRecord) {
        self.ticks_per_second = ticks_per_second;
    }

    pub fn on_string_record(&mut self, s: StringRecord<'_>) {
        let Some(ref current_provider) = self.current_provider else {
            self.add_warning(ParseWarning::MissingProviderId);
            return;
        };
        if let Some(idx) = NonZeroU16::new(s.index) {
            self.strings.entry(current_provider.id).or_default().insert(idx, s.value.into());
        } else {
            self.add_warning(ParseWarning::RecordForZeroStringId);
        }
    }

    pub fn on_thread_record(&mut self, t: ThreadRecord) {
        self.threads.insert(t.index, (t.process_koid, t.thread_koid));
    }

    pub fn resolve_str(&self, s: StringRef<'_>) -> FlyStr {
        match s {
            StringRef::Empty => FlyStr::default(),
            StringRef::Inline(inline) => FlyStr::from(inline),
            StringRef::Index(id) => {
                let Some(ref current_provider) = self.current_provider else {
                    self.add_warning(ParseWarning::MissingProviderId);
                    return "<unknown>".into();
                };
                let Some(ref string_table) = self.strings.get(&current_provider.id) else {
                    self.add_warning(ParseWarning::UnknownStringId(id));
                    return "<unknown>".into();
                };
                if let Some(s) = string_table.get(&id).cloned() {
                    s
                } else {
                    self.add_warning(ParseWarning::UnknownStringId(id));
                    "<unknown>".into()
                }
            }
        }
    }

    pub(crate) fn resolve_bstr(&self, s: RawByteStringRef<'_>) -> FlyByteStr {
        match s {
            RawByteStringRef::Empty => FlyByteStr::default(),
            RawByteStringRef::Inline(inline) => FlyByteStr::new(inline.as_bytes()),
            RawByteStringRef::Index(id) => {
                let Some(ref current_provider) = self.current_provider else {
                    self.add_warning(ParseWarning::MissingProviderId);
                    return FlyByteStr::new(b"<unknown>");
                };
                let Some(ref string_table) = self.strings.get(&current_provider.id) else {
                    self.add_warning(ParseWarning::UnknownStringId(id));
                    return FlyByteStr::new(b"<unknown>");
                };
                if let Some(s) = string_table.get(&id).cloned() {
                    FlyByteStr::new(s.as_bytes())
                } else {
                    self.add_warning(ParseWarning::UnknownStringId(id));
                    FlyByteStr::new(b"<unknown>")
                }
            }
        }
    }

    pub fn resolve_process(&self, p: ProcessRef) -> ProcessKoid {
        match p {
            ProcessRef::Index(id) => {
                if let Some(process) = self.threads.get(&id).map(|(process, _thread)| *process) {
                    process
                } else {
                    self.add_warning(ParseWarning::UnknownProcessRef(p));
                    ProcessKoid(u64::MAX)
                }
            }
            ProcessRef::Inline(inline) => inline,
        }
    }

    pub fn resolve_thread(&self, t: ThreadRef) -> ThreadKoid {
        match t {
            ThreadRef::Index(id) => {
                if let Some(thread) = self.threads.get(&id).map(|(_process, thread)| *thread) {
                    thread
                } else {
                    self.add_warning(ParseWarning::UnknownThreadRef(t));
                    ThreadKoid(u64::MAX)
                }
            }
            ThreadRef::Inline(inline) => inline,
        }
    }

    pub fn resolve_ticks(&self, t: Ticks) -> i64 {
        t.scale(self.ticks_per_second)
    }
}

#[cfg(test)]
mod tests {
    use std::num::NonZero;

    use super::*;
    use crate::blob::BlobType;
    use crate::event::{EventPayload, EventRecord};
    use crate::fxt_builder::FxtBuilder;
    use crate::scheduling::{LegacyContextSwitchEvent, SchedulingRecord, ThreadState};
    use crate::{RawEventRecord, RawTraceRecord};
    use futures::{StreamExt, TryStreamExt};
    use zerocopy::IntoBytes;

    static SIMPLE_TRACE_FXT: &[u8] =
        include_bytes!("../../../../trace2json/test_data/simple_trace.fxt");

    #[test]
    fn test_parse_full_session() {
        let session = parse_full_session(SIMPLE_TRACE_FXT).unwrap();
        assert_eq!(session, expected_simple_trace_records());
    }

    #[fuchsia::test]
    async fn test_async_parse() {
        let (mut send_chunks, recv_chunks) = futures::channel::mpsc::unbounded();

        let parse_trace_session = fuchsia_async::Task::spawn(async move {
            let (records, parse_task) = SessionParser::new_async(recv_chunks.into_async_read());
            let records = records.map(|res| res.unwrap()).collect::<Vec<_>>().await;
            (records, parse_task.await)
        });

        // Send tiny chunks to shake out any incorrect streaming parser code.
        for chunk in SIMPLE_TRACE_FXT.chunks(1) {
            send_chunks.send(Ok(chunk)).await.unwrap();
        }
        drop(send_chunks);

        assert_eq!(parse_trace_session.await, expected_simple_trace_records());
    }

    #[fuchsia::test]
    fn session_with_unknown_record_in_middle() {
        let mut session = vec![];

        // Add the magic record from the simple trace before we add our bogus record so we don't
        // error on an invalid first record.
        session.extend(&SIMPLE_TRACE_FXT[..8]);

        // Add our bogus record with an unknown type, expecting to skip over it.
        let mut header = crate::BaseTraceHeader::empty();
        header.set_raw_type(14); // not currently a valid ordinal
        let record = FxtBuilder::new(header).atom(&(0u8..27u8).collect::<Vec<u8>>()).build();
        session.extend_from_slice(record.as_bytes());

        // Add the rest of the simple trace.
        session.extend(&SIMPLE_TRACE_FXT[8..]);

        let (observed_parsed, observed_warnings) = parse_full_session(&session).unwrap();
        let (expected_parsed, expected_warnings) =
            (expected_simple_trace_records().0, vec![ParseWarning::UnknownTraceRecordType(14)]);
        assert_eq!(observed_parsed, expected_parsed);
        assert_eq!(observed_warnings, expected_warnings);
    }

    #[fuchsia::test]
    fn session_with_non_utf8_kernel_object_name() {
        let mut session = vec![];
        session.extend(&SIMPLE_TRACE_FXT[..8]);

        let mut header = crate::objects::KernelObjHeader::empty();
        header.set_kernel_obj_type(zx_types::ZX_OBJ_TYPE_PROCESS);
        let name_bytes = b"binder:936_D\xff\xff\xff";
        header.set_name_ref(fxt_layout::StringRefHeader::inline(name_bytes.len() as u16).bits());
        header.set_num_args(0);

        let kobj_record =
            FxtBuilder::new(header).atom(1234u64.to_le_bytes()).atom(name_bytes).build();
        session.extend_from_slice(kobj_record.as_bytes());

        let mut parser = SessionParser::new(std::io::Cursor::new(session));
        let mut records = vec![];
        while let Some(record) = parser.next() {
            if let Ok(r) = record {
                records.push(r);
            }
        }
        let kobj = records
            .iter()
            .find_map(|r| match r {
                TraceRecord::KernelObj(kobj) => Some(kobj),
                _ => None,
            })
            .expect("expected KernelObj record in parsed records");
        assert_eq!(kobj.name, FlyByteStr::new(b"binder:936_D\xff\xff\xff"));
        assert_eq!(kobj.timestamp, None);
    }

    #[fuchsia::test]
    fn session_with_timestamped_kernel_object() {
        let mut session = vec![];
        session.extend(&SIMPLE_TRACE_FXT[..8]);

        // Init record: 2_000_000_000 ticks/sec (2 ticks per ns).
        let init_record = FxtBuilder::new(crate::init::InitHeader::empty())
            .atom(2_000_000_000u64.to_le_bytes())
            .build();
        session.extend_from_slice(init_record.as_bytes());

        // Timestamped kernel object record (1000 ticks => 500 ns).
        let mut ts_header = crate::objects::KernelObjHeader::empty();
        ts_header.set_kernel_obj_type(zx_types::ZX_OBJ_TYPE_PROCESS);
        let ts_name = b"renamed_proc";
        ts_header.set_name_ref(fxt_layout::StringRefHeader::inline(ts_name.len() as u16).bits());
        ts_header.set_num_args(0);
        ts_header.set_has_timestamp(1);
        let ts_kobj = FxtBuilder::new(ts_header)
            .atom(42u64.to_le_bytes())
            .atom(ts_name)
            .atom(1000u64.to_le_bytes())
            .build();
        session.extend_from_slice(ts_kobj.as_bytes());

        // Untimestamped kernel object record.
        let mut legacy_header = crate::objects::KernelObjHeader::empty();
        legacy_header.set_kernel_obj_type(zx_types::ZX_OBJ_TYPE_PROCESS);
        let legacy_name = b"legacy_proc";
        legacy_header
            .set_name_ref(fxt_layout::StringRefHeader::inline(legacy_name.len() as u16).bits());
        legacy_header.set_num_args(0);
        let legacy_kobj =
            FxtBuilder::new(legacy_header).atom(43u64.to_le_bytes()).atom(legacy_name).build();
        session.extend_from_slice(legacy_kobj.as_bytes());

        let (records, warnings) = parse_full_session(&session).unwrap();
        assert!(warnings.is_empty());
        assert_eq!(
            records,
            vec![
                TraceRecord::KernelObj(crate::KernelObjRecord {
                    provider: None,
                    koid: 42,
                    ty: crate::objects::KernelObjType::Process,
                    name: FlyByteStr::new(b"renamed_proc"),
                    args: vec![],
                    timestamp: Some(500),
                }),
                TraceRecord::KernelObj(crate::KernelObjRecord {
                    provider: None,
                    koid: 43,
                    ty: crate::objects::KernelObjType::Process,
                    name: FlyByteStr::new(b"legacy_proc"),
                    args: vec![],
                    timestamp: None,
                }),
            ]
        );
    }

    #[fuchsia::test]
    fn session_with_invalid_record_in_middle() {
        let mut session = vec![];
        // Add the magic record from the simple trace before we add our bogus record so we don't
        // error on an invalid first record.
        session.extend(&SIMPLE_TRACE_FXT[..8]);
        // A record with 0 size is invalid according to FXT spec
        let invalid_record = vec![0u8; 8];
        session.extend(invalid_record);
        session.extend(&SIMPLE_TRACE_FXT[8..]);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        // A zero size gives no way to find the next record, so parsing stops with an error that
        // reports how much of the session was parsed.
        let error = parser.next().expect("should return an error").unwrap_err();
        assert_stopped(error, 8, |cause| matches!(cause, ParseError::InvalidSize));
        assert!(parser.next().is_none());
        assert!(parser.next().is_none());
    }

    #[fuchsia::test]
    fn session_with_incomplete_trailing_record() {
        let mut session = SIMPLE_TRACE_FXT.to_vec();

        // Make a 2 word header with some arbitrary values.
        let category = "test_category";
        let name = "test_instant";
        let mut header = crate::event::EventHeader::empty();
        header.set_category_ref(fxt_layout::StringRefHeader::inline(category.len() as u16).bits());
        header.set_name_ref(fxt_layout::StringRefHeader::inline(name.len() as u16).bits());
        header.set_event_type(crate::event::INSTANT_EVENT_TYPE);

        let mut final_record = FxtBuilder::new(header)
            .atom(2048u64.to_le_bytes()) // timestamp
            .atom(512u64.to_le_bytes()) // process
            .atom(513u64.to_le_bytes()) // thread
            .atom(category)
            .atom(name)
            .build()
            .as_bytes()
            .to_vec();
        let byte_to_make_valid = final_record.pop().unwrap();

        for byte in final_record {
            session.push(byte);

            // Every complete record is returned, followed by one error for the truncated one.
            let mut parser = SessionParser::new(std::io::Cursor::new(&session));
            let mut records = vec![];
            let error = loop {
                match parser.next().expect("should end with an error") {
                    Ok(record) => records.push(record),
                    Err(e) => break e,
                }
            };
            assert_eq!(records, expected_simple_trace_records().0);
            assert_stopped(error, SIMPLE_TRACE_FXT.len() as u64, |cause| {
                matches!(cause, ParseError::TruncatedRecord)
            });
            assert!(parser.next().is_none());

            assert_stopped(
                parse_full_session(&session).unwrap_err(),
                SIMPLE_TRACE_FXT.len() as u64,
                |cause| matches!(cause, ParseError::TruncatedRecord),
            );
        }

        let (mut expected_with_final_record, expected_warnings) = expected_simple_trace_records();
        expected_with_final_record.push(TraceRecord::Event(EventRecord {
            provider: Some(Provider { id: 1, name: "test_provider".into() }),
            timestamp: 85333,
            process: ProcessKoid(512),
            thread: ThreadKoid(513),
            category: category.into(),
            name: name.into(),
            args: vec![],
            payload: EventPayload::Instant,
        }));

        session.push(byte_to_make_valid);
        assert_eq!(
            parse_full_session(&session).unwrap(),
            (expected_with_final_record, expected_warnings)
        );
    }

    /// Returns a blob record whose inline name claims to be longer than the whole record.
    fn blob_with_name_past_end_of_record() -> Vec<u8> {
        let mut header = crate::blob::BlobHeader::empty();
        header.set_name_ref(fxt_layout::StringRefHeader::inline(100).bits());
        header.set_payload_len(0);
        header.set_blob_format_type(BlobType::Perfetto.into());
        FxtBuilder::new(header).atom(b"name").build().as_bytes().to_vec()
    }

    /// Returns the magic number record, then `bad_record`, then the rest of the simple trace.
    fn simple_trace_with_record_after_magic(bad_record: &[u8]) -> Vec<u8> {
        let mut session = SIMPLE_TRACE_FXT[..8].to_vec();
        session.extend_from_slice(bad_record);
        session.extend_from_slice(&SIMPLE_TRACE_FXT[8..]);
        session
    }

    /// Asserts that `error` is `ParseError::Stopped` with the given byte count, a `source()`
    /// implementation, and a cause that satisfies `check_cause`.
    fn assert_stopped(
        error: ParseError,
        expected_parsed_bytes: u64,
        check_cause: impl FnOnce(&ParseError) -> bool,
    ) {
        assert!(std::error::Error::source(&error).is_some(), "Stopped should expose #[source]");
        match error {
            ParseError::Stopped { parsed_bytes, cause } => {
                assert_eq!(parsed_bytes, expected_parsed_bytes);
                assert!(check_cause(&cause), "unexpected cause: {cause:?}");
            }
            other => panic!("expected ParseError::Stopped, got {other:?}"),
        }
    }

    #[fuchsia::test]
    fn malformed_blob_in_middle_is_skipped() {
        let bad_record = blob_with_name_past_end_of_record();
        let session = simple_trace_with_record_after_magic(&bad_record);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let error = parser.next().expect("should return an error").unwrap_err();
        assert!(matches!(error, ParseError::InvalidSize), "unexpected error: {error:?}");
        // The magic number record and the skipped record were both consumed by this call.
        assert_eq!(&parser.parsed_bytes()[..8], &SIMPLE_TRACE_FXT[..8]);
        assert_eq!(&parser.parsed_bytes()[8..], &bad_record[..]);
        assert_eq!(parser.record_range(), 8..8 + bad_record.len());

        let records = parser.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(records, expected_simple_trace_records().0);
    }

    #[fuchsia::test]
    fn skipped_record_counts_toward_parsed_bytes_when_stopped() {
        let bad_record = blob_with_name_past_end_of_record();
        let mut bad_records = bad_record.clone();
        bad_records.extend_from_slice(&[0u8; 8]);
        let session = simple_trace_with_record_after_magic(&bad_records);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let error = parser.next().expect("should return an error").unwrap_err();
        assert!(matches!(error, ParseError::InvalidSize), "unexpected error: {error:?}");

        // The zero-size record stops parsing right after the magic number and the skipped record.
        let error = parser.next().expect("should return an error").unwrap_err();
        let expected_parsed_bytes = 8 + bad_record.len() as u64;
        assert_eq!(expected_parsed_bytes, 24);
        assert_stopped(error, expected_parsed_bytes, |cause| {
            matches!(cause, ParseError::InvalidSize)
        });
        assert!(parser.next().is_none());
    }

    #[fuchsia::test]
    fn skipped_record_is_returned_in_parsed_bytes() {
        // Put the bad record right after a record that is returned on its own, so that the call
        // returning the error consumes only the bad record.
        let bad_record = blob_with_name_past_end_of_record();
        let mut session = SIMPLE_TRACE_FXT.to_vec();
        session.extend_from_slice(&bad_record);
        session.extend_from_slice(&SIMPLE_TRACE_FXT[8..]);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let mut records = vec![];
        let mut errors = 0;
        while let Some(record) = parser.next() {
            match record {
                Ok(record) => records.push(record),
                Err(e) => {
                    assert!(matches!(e, ParseError::InvalidSize), "unexpected error: {e:?}");
                    assert_eq!(parser.parsed_bytes(), &bad_record[..]);
                    assert_eq!(parser.record_range(), 0..bad_record.len());
                    errors += 1;
                }
            }
        }
        assert_eq!(errors, 1);
        let expected = expected_simple_trace_records().0;
        assert_eq!(records, [expected.clone(), expected].concat());
    }

    #[fuchsia::test]
    fn large_record_that_fails_to_parse_is_skipped_by_32_bit_size() {
        const SIZE_WORDS: usize = 0x1000;
        let mut header = crate::blob::LargeBlobHeader::empty();
        header.set_large_record_type(1); // Large blob without metadata.
        header.set_blob_format_type(BlobType::Data.into());
        header.set_size_words(SIZE_WORDS as u32);
        let header_word = u64::from_le_bytes(crate::header::TraceHeader::to_le_bytes(&header));
        // A 12-bit size field would read as zero for this record.
        assert_eq!(header_word & 0xFFF0, 0);

        let mut words = vec![0u64; SIZE_WORDS];
        words[0] = header_word;
        words[1] = 0; // Format header: empty category and name.
        words[2] = (SIZE_WORDS * 8) as u64; // Blob size is larger than the record.
        let bad_record = words.as_bytes();

        let session = simple_trace_with_record_after_magic(bad_record);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let error = parser.next().expect("should return an error").unwrap_err();
        assert!(matches!(error, ParseError::InvalidSize), "unexpected error: {error:?}");
        assert_eq!(&parser.parsed_bytes()[8..], bad_record);

        let records = parser.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(records, expected_simple_trace_records().0);
    }

    #[fuchsia::test]
    fn truncated_large_record_header_stops_without_large_allocation() {
        let mut header = crate::blob::LargeBlobHeader::empty();
        header.set_large_record_type(1);
        header.set_blob_format_type(BlobType::Data.into());
        header.set_size_words(u32::MAX);
        let header_bytes = crate::header::TraceHeader::to_le_bytes(&header);

        let mut session = SIMPLE_TRACE_FXT[..8].to_vec();
        session.extend_from_slice(&header_bytes);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let error = parser.next().expect("should return an error").unwrap_err();
        assert_stopped(error, 8, |cause| matches!(cause, ParseError::TruncatedRecord));
        assert!(parser.next().is_none());
    }

    #[fuchsia::test]
    fn records_before_magic_number_are_errors() {
        let mut header = crate::event::EventHeader::empty();
        header.set_thread_ref(1);
        let event = FxtBuilder::new(header).atom(42u64.to_le_bytes()).build();
        let event = event.as_bytes();
        let mut session = event.to_vec();
        session.extend_from_slice(SIMPLE_TRACE_FXT);
        let mut parser = SessionParser::new(std::io::Cursor::new(session));

        let error = parser.next().expect("should return an error").unwrap_err();
        assert!(matches!(error, ParseError::MissingMagicNumber), "unexpected error: {error:?}");
        assert_eq!(parser.parsed_bytes(), event);

        // The record before the magic number is consumed, so parsing continues after it.
        let records = parser.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(records, expected_simple_trace_records().0);
    }

    struct FailOnceReader<'a> {
        data: &'a [u8],
        pos: usize,
        fail_at: usize,
        failed: bool,
    }

    impl std::io::Read for FailOnceReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if !self.failed && self.pos >= self.fail_at {
                self.failed = true;
                return Err(std::io::Error::other("transient read error"));
            }
            let end =
                if !self.failed { self.fail_at.min(self.data.len()) } else { self.data.len() };
            let available = &self.data[self.pos..end];
            let to_copy = available.len().min(buf.len());
            buf[..to_copy].copy_from_slice(&available[..to_copy]);
            self.pos += to_copy;
            Ok(to_copy)
        }
    }

    impl futures::AsyncRead for FailOnceReader<'_> {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _cx: &mut std::task::Context<'_>,
            buf: &mut [u8],
        ) -> std::task::Poll<std::io::Result<usize>> {
            std::task::Poll::Ready(std::io::Read::read(self.get_mut(), buf))
        }
    }

    #[fuchsia::test]
    fn sync_reader_io_error_does_not_corrupt_buffer() {
        // Test both at a record boundary (8, right after the magic number) and mid-record (12,
        // with 4 buffered prefix bytes that must survive the transient error).
        for fail_at in [8, 12] {
            let reader = FailOnceReader { data: SIMPLE_TRACE_FXT, pos: 0, fail_at, failed: false };
            let mut parser = SessionParser::new(reader);

            let error = parser.next().expect("should return an error").unwrap_err();
            assert!(matches!(error, ParseError::Io(_)), "fail_at={fail_at}: {error:?}");

            // Continuing after a transient I/O error must not see artificial zero bytes or lose
            // buffered prefix bytes.
            let records = parser.collect::<Result<Vec<_>, _>>().unwrap();
            assert_eq!(records, expected_simple_trace_records().0, "fail_at={fail_at}");
        }
    }

    /// Parses `session` with `SessionParser::new_async`, feeding it a few bytes at a time.
    async fn parse_async(session: Vec<u8>) -> Vec<Result<TraceRecord, ParseError>> {
        let (mut send_chunks, recv_chunks) = futures::channel::mpsc::unbounded();
        let (records, parse_task) = SessionParser::new_async(recv_chunks.into_async_read());
        for chunk in session.chunks(3) {
            send_chunks.send(Ok(chunk.to_vec())).await.unwrap();
        }
        drop(send_chunks);
        let records = records.collect::<Vec<_>>().await;
        assert_eq!(parse_task.await, vec![]);
        records
    }

    #[fuchsia::test]
    async fn async_malformed_blob_in_middle_is_skipped() {
        let session = simple_trace_with_record_after_magic(&blob_with_name_past_end_of_record());
        let mut results = parse_async(session).await.into_iter();

        let error = results.next().expect("should return an error").unwrap_err();
        assert!(matches!(error, ParseError::InvalidSize), "unexpected error: {error:?}");
        let records = results.collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(records, expected_simple_trace_records().0);
    }

    #[fuchsia::test]
    async fn async_zero_size_record_stops_parsing() {
        let session = simple_trace_with_record_after_magic(&[0u8; 8]);
        let mut results = parse_async(session).await.into_iter();

        let error = results.next().expect("should return an error").unwrap_err();
        assert_stopped(error, 8, |cause| matches!(cause, ParseError::InvalidSize));
        assert!(results.next().is_none());
    }

    #[fuchsia::test]
    async fn async_zero_size_record_stops_without_waiting_for_eof() {
        let (mut send_chunks, recv_chunks) = futures::channel::mpsc::unbounded();
        let (mut records, parse_task) = SessionParser::new_async(recv_chunks.into_async_read());

        send_chunks.send(Ok(SIMPLE_TRACE_FXT[..8].to_vec())).await.unwrap();
        send_chunks.send(Ok(vec![0u8; 8])).await.unwrap();

        // Keep `send_chunks` open: the parser must report `Stopped` and end the stream without
        // waiting for the writer to close.
        let error = records.next().await.expect("should return an error").unwrap_err();
        assert_stopped(error, 8, |cause| matches!(cause, ParseError::InvalidSize));
        assert!(records.next().await.is_none());
        assert_eq!(parse_task.await, vec![]);
        drop(send_chunks);
    }

    #[fuchsia::test]
    async fn async_reader_io_error_does_not_corrupt_buffer() {
        for fail_at in [8, 12] {
            let reader = FailOnceReader { data: SIMPLE_TRACE_FXT, pos: 0, fail_at, failed: false };
            let (records, parse_task) = SessionParser::new_async(reader);

            let mut results = records.collect::<Vec<_>>().await.into_iter();
            let error = results.next().expect("should return an error").unwrap_err();
            assert!(matches!(error, ParseError::Io(_)), "fail_at={fail_at}: {error:?}");
            let parsed = results.collect::<Result<Vec<_>, _>>().unwrap();
            assert_eq!(parsed, expected_simple_trace_records().0, "fail_at={fail_at}");
            assert_eq!(parse_task.await, vec![]);
        }
    }

    #[fuchsia::test]
    async fn async_next_is_cancel_safe_mid_record() {
        use futures::FutureExt;

        let (mut send_chunks, recv_chunks) = futures::channel::mpsc::unbounded();
        let mut parser = SessionParser::from_reader(recv_chunks.into_async_read());

        // Deliver the 8-byte magic record plus 4 bytes of the next record, then cancel
        // `next_async()` while it is suspended waiting for the rest of that record.
        send_chunks.send(Ok(SIMPLE_TRACE_FXT[..12].to_vec())).await.unwrap();
        assert!(parser.next_async().now_or_never().is_none(), "should be pending mid-record");

        // Feed the remaining bytes and verify resuming `next_async()` parses cleanly without
        // zero-byte corruption.
        send_chunks.send(Ok(SIMPLE_TRACE_FXT[12..].to_vec())).await.unwrap();
        drop(send_chunks);

        let mut records = vec![];
        while let Some(res) = parser.next_async().await {
            records.push(res.unwrap());
        }
        assert_eq!(records, expected_simple_trace_records().0);
    }

    #[fuchsia::test]
    async fn async_truncated_trailing_record_stops_parsing() {
        let mut session = SIMPLE_TRACE_FXT.to_vec();
        // The header of a two word event record, without the second word.
        session.extend_from_slice(&((2u64 << 4) | 4).to_le_bytes());
        let mut results = parse_async(session).await;

        let error = results.pop().expect("should return results").unwrap_err();
        let records = results.into_iter().collect::<Result<Vec<_>, _>>().unwrap();
        assert_eq!(records, expected_simple_trace_records().0);
        assert_stopped(error, SIMPLE_TRACE_FXT.len() as u64, |cause| {
            matches!(cause, ParseError::TruncatedRecord)
        });
    }

    fn expected_simple_trace_records() -> (Vec<TraceRecord>, Vec<ParseWarning>) {
        (
            vec![
                TraceRecord::Scheduling(SchedulingRecord::LegacyContextSwitch(
                    LegacyContextSwitchEvent {
                        provider: Some(Provider { id: 1, name: "test_provider".into() }),
                        timestamp: 41,
                        cpu_id: 0,
                        outgoing_thread_state: ThreadState::Suspended,
                        outgoing_process: ProcessKoid(4660),
                        outgoing_thread: ThreadKoid(17185),
                        outgoing_thread_priority: 0,
                        incoming_process: ProcessKoid(1000),
                        incoming_thread: ThreadKoid(1001),
                        incoming_thread_priority: 20,
                    },
                )),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 0,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationBegin,
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 110000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "complete_inline".into(),
                    args: vec![],
                    payload: EventPayload::DurationComplete { end_timestamp: 150000000 },
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 200000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_inline".into(),
                    args: vec![],
                    payload: EventPayload::DurationBegin,
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 450000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_inline".into(),
                    args: vec![],
                    payload: EventPayload::DurationEnd,
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 100000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "complete_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationComplete { end_timestamp: 500000000 },
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 500000208,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "async".into(),
                    args: vec![],
                    payload: EventPayload::AsyncBegin { id: 1 },
                }),
                TraceRecord::Scheduling(SchedulingRecord::LegacyContextSwitch(
                    LegacyContextSwitchEvent {
                        provider: Some(Provider { id: 1, name: "test_provider".into() }),
                        timestamp: 500000416,
                        cpu_id: 0,
                        outgoing_thread_state: ThreadState::Suspended,
                        outgoing_process: ProcessKoid(1000),
                        outgoing_thread: ThreadKoid(1001),
                        outgoing_thread_priority: 20,
                        incoming_process: ProcessKoid(1000),
                        incoming_thread: ThreadKoid(1002),
                        incoming_thread_priority: 20,
                    },
                )),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 500000458,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1002),
                    category: "test".into(),
                    name: "complete_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationComplete { end_timestamp: 600000000 },
                }),
                TraceRecord::Scheduling(SchedulingRecord::LegacyContextSwitch(
                    LegacyContextSwitchEvent {
                        provider: Some(Provider { id: 1, name: "test_provider".into() }),
                        timestamp: 600010666,
                        cpu_id: 0,
                        outgoing_thread_state: ThreadState::Suspended,
                        outgoing_process: ProcessKoid(1000),
                        outgoing_thread: ThreadKoid(1002),
                        outgoing_thread_priority: 20,
                        incoming_process: ProcessKoid(1000),
                        incoming_thread: ThreadKoid(1001),
                        incoming_thread_priority: 20,
                    },
                )),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 600016000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "async".into(),
                    args: vec![],
                    payload: EventPayload::AsyncEnd { id: 1 },
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 630000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationBegin,
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 950000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationEnd,
                }),
                TraceRecord::Event(EventRecord {
                    provider: Some(Provider { id: 1, name: "test_provider".into() }),
                    timestamp: 1000000000,
                    process: ProcessKoid(1000),
                    thread: ThreadKoid(1001),
                    category: "test".into(),
                    name: "begin_end_ref".into(),
                    args: vec![],
                    payload: EventPayload::DurationEnd,
                }),
                TraceRecord::Scheduling(SchedulingRecord::LegacyContextSwitch(
                    LegacyContextSwitchEvent {
                        provider: Some(Provider { id: 1, name: "test_provider".into() }),
                        timestamp: 1000000666,
                        cpu_id: 0,
                        outgoing_thread_state: ThreadState::Suspended,
                        outgoing_process: ProcessKoid(1000),
                        outgoing_thread: ThreadKoid(1001),
                        outgoing_thread_priority: 20,
                        incoming_process: ProcessKoid(4660),
                        incoming_thread: ThreadKoid(17185),
                        incoming_thread_priority: 0,
                    },
                )),
            ],
            // There should be no warnings produced from these tests.
            vec![],
        )
    }

    #[fuchsia::test]
    fn per_provider_strings() {
        let raw_records = vec![
            RawTraceRecord::Metadata(MetadataRecord::ProviderSection(
                ProviderSectionMetadataRecord { provider_id: 1 },
            )),
            // Ensure that if we define the same string index multiple times, it's
            // disambiguated per provider
            RawTraceRecord::String(StringRecord { index: 1, value: "cat_1_1" }),
            RawTraceRecord::String(StringRecord { index: 2, value: "name_1_2" }),
            RawTraceRecord::Event(RawEventRecord {
                event_type: 0, // Instant
                ticks: Ticks(1),
                process: ProcessRef::Inline(ProcessKoid(1)),
                thread: ThreadRef::Inline(ThreadKoid(2)),
                category: StringRef::Index(NonZero::new(1).unwrap()),
                name: StringRef::Index(NonZero::new(2).unwrap()),
                args: vec![],
                payload: EventPayload::Instant,
            }),
            RawTraceRecord::Metadata(MetadataRecord::ProviderSection(
                ProviderSectionMetadataRecord { provider_id: 2 },
            )),
            RawTraceRecord::String(StringRecord { index: 1, value: "cat_2_1" }),
            RawTraceRecord::String(StringRecord { index: 2, value: "name_2_2" }),
            RawTraceRecord::Event(RawEventRecord {
                event_type: 0, // Instant
                ticks: Ticks(2),
                process: ProcessRef::Inline(ProcessKoid(3)),
                thread: ThreadRef::Inline(ThreadKoid(4)),
                category: StringRef::Index(NonZero::new(1).unwrap()),
                name: StringRef::Index(NonZero::new(2).unwrap()),
                args: vec![],
                payload: EventPayload::Instant,
            }),
            // Back to the first provider
            RawTraceRecord::Metadata(MetadataRecord::ProviderSection(
                ProviderSectionMetadataRecord { provider_id: 1 },
            )),
            RawTraceRecord::Event(RawEventRecord {
                event_type: 0, // Instant
                ticks: Ticks(3),
                process: ProcessRef::Inline(ProcessKoid(1)),
                thread: ThreadRef::Inline(ThreadKoid(2)),
                category: StringRef::Index(NonZero::new(1).unwrap()),
                name: StringRef::Index(NonZero::new(2).unwrap()),
                args: vec![],
                payload: EventPayload::Instant,
            }),
        ];
        let mut resolve_ctx = ResolveCtx::new();
        let resolved: Vec<_> =
            raw_records.into_iter().map(|r| TraceRecord::resolve(&mut resolve_ctx, r)).collect();
        let event1 = resolved[3]
            .as_ref()
            .expect("Failed to parse")
            .as_ref()
            .expect("Expected ResolvedRecord");
        let event2 = resolved[7]
            .as_ref()
            .expect("Failed to parse")
            .as_ref()
            .expect("Expected ResolvedRecord");
        let event3 = resolved[9]
            .as_ref()
            .expect("Failed to parse")
            .as_ref()
            .expect("Expected ResolvedRecord");
        match event1 {
            TraceRecord::Event(event_record) => {
                assert_eq!(event_record.category, "cat_1_1");
                assert_eq!(event_record.name, "name_1_2");
            }
            _ => assert!(false),
        };
        match event2 {
            TraceRecord::Event(event_record) => {
                assert_eq!(event_record.category, "cat_2_1");
                assert_eq!(event_record.name, "name_2_2");
            }
            _ => assert!(false),
        };
        match event3 {
            TraceRecord::Event(event_record) => {
                assert_eq!(event_record.category, "cat_1_1");
                assert_eq!(event_record.name, "name_1_2");
            }
            _ => assert!(false),
        };
    }
}
