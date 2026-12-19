// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::dump::trace_input::read_trace_file_sniffed;
use anyhow::{Context, Result, anyhow};
use errors::ffx_bail;
use ffx_config::EnvironmentContext;
use ffx_tracing::FidlLibraries;
use fxt::{ArgValue, RawArg, RawArgValue, RawEventRecord, SessionParser, StringRef, TraceRecord};
use log::warn;
use std::collections::{BTreeMap, HashMap};
use std::io::BufWriter;
use std::path::Path;
use termion::{color, style};
use zerocopy::IntoBytes;

static ORDINAL_ARG_NAME: &str = "ordinal";
static BYTES_ARG_NAME: &str = "bytes";
static HANDLES_ARG_NAME: &str = "handles";

/// An iterator over trace files that yields each record in both parsed and raw form.
struct TraceIterator<R> {
    parser: SessionParser<R>,
}

impl<R: std::io::Read> TraceIterator<R> {
    fn new(reader: R) -> Self {
        Self { parser: SessionParser::new(reader) }
    }
}

impl<'a> TraceIterator<std::io::Cursor<&'a [u8]>> {
    fn from_bytes(bytes: &'a [u8]) -> Self {
        TraceIterator::new(std::io::Cursor::new(bytes))
    }
}

impl<R: std::io::Read> Iterator for TraceIterator<R> {
    type Item = (Result<TraceRecord, fxt::ParseError>, Vec<u8>, std::ops::Range<usize>);

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(record) = self.parser.next() {
            let parsed_bytes = self.parser.parsed_bytes().to_owned();
            Some((record, parsed_bytes, self.parser.record_range()))
        } else {
            None
        }
    }
}

/// Change a raw serialized flow event (begin or end) into a flow step.
fn flow_event_into_flow_step(bytes: &[u8], flow_id: u64) -> Result<Vec<u64>> {
    let (_, mut parsed) = fxt::RawEventRecord::parse(bytes)?;
    parsed.set_flow_step_payload(flow_id);
    parsed.serialize().map_err(|e| anyhow!(e))
}

enum RecordBytes {
    Raw(Vec<u8>),
    Serialized(Vec<u64>),
}

impl RecordBytes {
    fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Raw(bytes) => bytes,
            Self::Serialized(words) => words.as_slice().as_bytes(),
        }
    }
}

/// Parse a trace session and call a function for each trace record that is an event record.
/// The function takes the parsed event record and its raw bytes and returns the original bytes
/// or serialized words.
/// This allows the function to examine the event record and modify it if needed.
///
/// If parsing stops early (`ParseError::Stopped`), the remaining unparsed bytes are appended
/// unchanged and a warning is returned.
fn process_event_records<F: FnMut(fxt::EventRecord, Vec<u8>) -> RecordBytes>(
    input: &[u8],
    mut process: F,
) -> Result<(Vec<u8>, Option<String>)> {
    let mut output = Vec::with_capacity(input.len());
    let mut stopped_warning = None;
    for r in TraceIterator::from_bytes(input) {
        match r {
            (Ok(TraceRecord::Event(event_record)), parsed_bytes, record_range) => {
                assert_eq!(record_range.end, parsed_bytes.len());
                output.extend_from_slice(&parsed_bytes[..record_range.start]);
                let record = if record_range.start == 0 {
                    parsed_bytes
                } else {
                    parsed_bytes[record_range].to_vec()
                };
                output.extend_from_slice(process(event_record, record).as_bytes());
            }
            (Err(fxt::ParseError::Stopped { parsed_bytes: offset, cause }), parsed_bytes, _) => {
                output.extend_from_slice(&parsed_bytes);
                let tail_start = usize::try_from(offset).unwrap_or(input.len()).min(input.len());
                let tail = &input[tail_start..];
                output.extend_from_slice(tail);
                stopped_warning = Some(format!(
                    "{}WARNING: stopped processing trace after {offset} bytes ({cause}); \
                     preserving {} trailing byte(s) unmodified{}",
                    color::Fg(color::Yellow),
                    tail.len(),
                    style::Reset
                ));
            }
            (_, parsed_bytes, _) => output.extend_from_slice(&parsed_bytes),
        }
    }
    Ok((output, stopped_warning))
}

/// Process a trace file.
/// Optionally symbolize and apply a category check.
///
/// Input compression (zstd or gzip) is detected strictly by magic bytes, and
/// any written output preserves the input compression format.
pub fn process_trace_file(
    trace_file: impl AsRef<Path>,
    outfile: impl AsRef<Path>,
    symbolize: bool,
    retain_raw_fidl: bool,
    category_check: Option<Vec<String>>,
    context: &EnvironmentContext,
) -> Result<Vec<String>> {
    let mut warning_list = Vec::new();

    let mut symbolizer = if symbolize {
        let libs = match FidlLibraries::from_context(context) {
            Ok(libs) => libs,
            Err(err) => {
                // Fall back to an empty symbolization map, but warn the user.
                warning_list.push(format!(
                    "{}WARNING: FIDL ordinals not loaded: {:?}{}",
                    color::Fg(color::Yellow),
                    err,
                    style::Reset
                ));
                FidlLibraries::default()
            }
        };

        Some(Symbolizer::new(libs))
    } else {
        None
    };
    let mut category_counter = if let Some(input_categories) = category_check {
        Some(CategoryCounter::new(input_categories))
    } else {
        None
    };

    let trace_file = trace_file.as_ref();
    let outfile = outfile.as_ref();

    // Read the trace into memory, decompressing if magic bytes indicate zstd or gzip.
    let (mut trace, compression) = read_trace_file_sniffed(trace_file)?;

    // Process all of the event records.
    let mut modified = false;
    let stopped_warning;
    (trace, stopped_warning) = process_event_records(&trace, |event_record, parsed_bytes| {
        // This closure runs over every event record.

        // Count the event categories.
        if let Some(category_counter) = &mut category_counter {
            category_counter.increment_category(&event_record.category);
        }

        // Symbolize FIDL IPC traces.
        if let Some(symbolizer) = &mut symbolizer {
            if let Some(symbolized_bytes) =
                symbolizer.symbolize_event_record(&event_record, &parsed_bytes)
            {
                modified = true;
                RecordBytes::Serialized(symbolized_bytes)
            } else {
                RecordBytes::Raw(parsed_bytes)
            }
        } else {
            RecordBytes::Raw(parsed_bytes)
        }
    })?;
    if let Some(warning) = stopped_warning {
        warning_list.push(warning);
    }

    // Check that the categories which were specified were actually captured.
    if let Some(category_counter) = &mut category_counter {
        if trace.is_empty() {
            ffx_bail!(
                "{}WARNING: The trace file is empty. Please verify that the input categories are valid. Input categories are: {:?}.{}",
                color::Fg(color::Yellow),
                category_counter.input_categories,
                style::Reset
            );
        }
        let invalid_category_list = category_counter.get_invalid_category_list();
        if !invalid_category_list.is_empty() {
            warning_list.push(format!(
                "{}WARNING: Categories {:?} were manually specified, but not found in the resulting trace. Check the spelling of your categories or the status of your trace provider{}",
                color::Fg(color::Yellow),
                invalid_category_list,
                style::Reset
            ));
        }
    }

    // Fix-up two-way method traces so that the round-trips are a single flow.
    // For channel_call the kernel takes care of this, for async IPC we do it now.
    if let Some(symbolizer) = symbolizer {
        // We can ignore any flows that have steps because the kernel's already taken care of it.
        let mut flow_state: BTreeMap<u64, Option<CallState>> = BTreeMap::from_iter(
            symbolizer.flow_has_steps.iter().filter_map(|(flow_id, has_steps)| {
                if *has_steps { None } else { Some((*flow_id, None)) }
            }),
        );

        // If there are flows to fix up then run through the trace again:
        if !flow_state.is_empty() {
            (trace, _) = process_event_records(&trace, |event_record, parsed_bytes| {
                let mut record = RecordBytes::Raw(parsed_bytes);
                // If this is a flow event...
                if let Some((flow_id, flow_stage)) = event_flow_info(&event_record) {
                    // If this is a flow event for a flow we care about...
                    if event_record.category.as_str() != "kernel:ipc" {
                        return record;
                    }
                    if let Some(call_state) = flow_state.get_mut(&flow_id) {
                        // Flows with steps should have been excluded above...
                        assert_ne!(flow_stage, FlowStage::Step,);

                        let call_state = call_state.get_or_insert_with(||
                            // Guess the initial state...
                            if flow_stage == FlowStage::Begin { CallState::WriteRequest } else { CallState::ReadResponse }
                        );

                        if matches!(call_state, CallState::ReadRequest | CallState::WriteResponse) {
                            // These should turn into FlowStep records.
                            record = RecordBytes::Serialized(
                                flow_event_into_flow_step(record.as_bytes(), flow_id)
                                    .expect("modifying flow event"),
                            );
                        }
                        *call_state = call_state.next();
                    }
                }
                if !retain_raw_fidl {
                    // Find which arguments are for "ordinal", "bytes" and "handles".
                    let remove_args: Vec<usize> = event_record
                        .args
                        .iter()
                        .enumerate()
                        .filter_map(|(i, arg)| {
                            if arg.name == ORDINAL_ARG_NAME
                                || arg.name == BYTES_ARG_NAME
                                || arg.name == HANDLES_ARG_NAME
                            {
                                Some(i)
                            } else {
                                None
                            }
                        })
                        .collect();
                    if !remove_args.is_empty() {
                        let (_, mut parsed) = fxt::RawEventRecord::parse(record.as_bytes())
                            .expect("Removing raw FIDL-related args");
                        for i in remove_args.iter().rev() {
                            parsed.args.remove(*i);
                        }
                        record = RecordBytes::Serialized(
                            parsed.serialize().expect("serializing modified record"),
                        );
                    }
                }
                record
            })?;
        }
    }

    // Write the trace if there's a different output path specified or if the processing actually modified the trace.
    if trace_file != outfile || modified {
        const WRITE_BUFFER_SIZE: usize = 128 * 1024;
        let file = std::fs::File::create(outfile)
            .with_context(|| format!("Failed to create output trace {}", outfile.display()))?;
        let writer = BufWriter::with_capacity(WRITE_BUFFER_SIZE, file);
        compression
            .encode_to(writer, &trace)
            .with_context(|| format!("Failed to write trace to {}", outfile.display()))?;
    }
    Ok(warning_list)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CallState {
    WriteRequest,
    ReadRequest,
    WriteResponse,
    ReadResponse,
}
impl CallState {
    fn next(&self) -> Self {
        use CallState::*;
        match self {
            WriteRequest => ReadRequest,
            ReadRequest => WriteResponse,
            WriteResponse => ReadResponse,
            ReadResponse => WriteRequest,
        }
    }
}

/// Determine if this flow id is for a message with a txid.
/// See: //zircon/kernel/object/channel_dispatcher.cc
fn is_two_way_message(flow_id: u64) -> bool {
    (flow_id >> 31) & 1 == 1
}

#[derive(PartialEq, Debug, Eq)]
enum FlowStage {
    Begin,
    Step,
    End,
}

/// Extract the flow id and stage from an event record, if it holds a flow event.
fn event_flow_info(event_record: &fxt::EventRecord) -> Option<(u64, FlowStage)> {
    use FlowStage::*;
    match event_record.payload {
        fxt::EventPayload::FlowBegin { id } => Some((id, Begin)),
        fxt::EventPayload::FlowStep { id } => Some((id, Step)),
        fxt::EventPayload::FlowEnd { id } => Some((id, End)),
        _ => None,
    }
}

/// Look for a named argument to an event record.
fn event_record_arg_value<'a>(
    event_record: &'a fxt::EventRecord,
    arg_name: &str,
) -> Option<&'a ArgValue> {
    for arg in &event_record.args {
        if arg.name == arg_name {
            return Some(&arg.value);
        }
    }
    None
}

/// Implements FIDL method symbolization for IPC traces.
pub struct Symbolizer {
    libs: FidlLibraries,
    flow_has_steps: BTreeMap<u64, bool>,
}

impl Symbolizer {
    pub fn new(libs: FidlLibraries) -> Self {
        Self { libs, flow_has_steps: BTreeMap::new() }
    }

    /// Apply FIDL method name symbolization to an event record.
    /// If the record was modified then set the modified reference.
    fn symbolize_event_record(
        &mut self,
        event_record: &fxt::EventRecord,
        parsed_bytes: &[u8],
    ) -> Option<Vec<u64>> {
        if event_record.category.as_str() == "kernel:ipc" {
            // Count how many times we've seen flow begin, step and end for two-way messages.
            if let Some((flow_id, flow_stage)) = event_flow_info(&event_record) {
                if is_two_way_message(flow_id) {
                    // If we see a flow message make sure that we have an entry for its flow id.
                    let flow_has_steps = self.flow_has_steps.entry(flow_id).or_default();

                    // If it's a FlowStep message record that.
                    if flow_stage == FlowStage::Step {
                        *flow_has_steps = true;
                    }
                }
            }

            // Attach method names to DurationBegin events with ordinals.
            if let Some(ArgValue::Unsigned64(ordinal)) =
                event_record_arg_value(&event_record, ORDINAL_ARG_NAME)
            {
                let ordinal = *ordinal;

                let payload = if let Some(ArgValue::Blob(bytes)) =
                    event_record_arg_value(&event_record, BYTES_ARG_NAME)
                {
                    let handles = if let Some(ArgValue::Blob(handles)) =
                        event_record_arg_value(&event_record, HANDLES_ARG_NAME)
                    {
                        handles.to_owned()
                    } else {
                        vec![]
                    };
                    Some(self.libs.decode_message(ordinal, &bytes, &handles))
                } else {
                    None
                };

                if let Some(method_name) = self.libs.get(ordinal) {
                    return match symbolize_fidl_call(
                        &parsed_bytes,
                        ordinal,
                        &method_name,
                        payload,
                        false,
                    ) {
                        Ok(bytes) => Some(bytes),
                        Err(e) => {
                            warn!("Failed to symbolize fidl call: {:#}", e);
                            None
                        }
                    };
                }
            }
        }
        None
    }
}

fn symbolize_fidl_call<'a>(
    bytes: &[u8],
    ordinal: u64,
    method: &'a str,
    payload: Option<String>,
    _preserve_raw_message: bool,
) -> anyhow::Result<Vec<u64>> {
    let (_, mut raw_event_record) =
        RawEventRecord::parse(bytes).context("Unable to parse event record")?;
    raw_event_record.name = StringRef::Inline(method);
    let mut new_args = vec![];
    for arg in &raw_event_record.args {
        if let &RawArgValue::Unsigned64(arg_value) = &arg.value {
            if arg_value == ordinal {
                let symbolized_arg = RawArg {
                    name: StringRef::Inline("method"),
                    value: RawArgValue::String(StringRef::Inline(method)),
                };
                new_args.push(symbolized_arg);
            }
        }
        new_args.push(arg.clone());
    }
    if let Some(payload) = payload.as_ref() {
        new_args.push(RawArg {
            name: StringRef::Inline("payload"),
            value: RawArgValue::String(StringRef::Inline(payload)),
        });
    }

    raw_event_record.args = new_args;
    Ok(raw_event_record.serialize()?)
}

pub struct CategoryCounter {
    category_counter: HashMap<String, usize>,
    input_categories: Vec<String>,
    wildcard_categories: Vec<String>,
}

impl CategoryCounter {
    pub fn new(input_categories: Vec<String>) -> Self {
        let mut category_counter = HashMap::new();
        let mut wildcard_categories = Vec::new();
        for category in &input_categories {
            // Skip categories starting with '#' since they represent groups.
            // We don't check them because it's not explicitly specified.
            if !category.starts_with("#") {
                category_counter.insert(category.clone(), 0);
            }
            // Handle wildcard categories.
            if category.ends_with("*") {
                wildcard_categories.push(category.clone());
            }
        }
        // "kernel:meta" and "kernel:sched" produces metadata which doesn't contain a category, so
        // we ignore them.
        category_counter.remove("kernel:meta");
        category_counter.remove("kernel:sched");
        // "starnix:atrace..." and "starnix:perfetto:..." categories deliver their data in Perfetto
        // blobs rather than as FXT events with a category, so the category check would always
        // fail for them. The same holds for a prefix wildcard ("<prefix>*") that can only select
        // those categories: its prefix must itself be a prefix of the blob namespace
        // ("starnix:perfetto:" or "starnix:atrace:"), and be at least as long as the lower bound
        // below. Shorter prefixes can also select categories that produce FXT events (e.g.
        // "starnix:p*" matches "starnix:pager"), so they stay verified. No such category starts
        // with "starnix:a" today, but "starnix:a*" stays verified for the same reason. Bare
        // "starnix:perfetto" is not a wildcard and selects nothing, so it stays verified too.
        let is_wildcard_into = |k: &str, lower_bound: &str, namespace: &str| {
            k.strip_suffix('*').is_some_and(|prefix| {
                prefix.starts_with(lower_bound) && namespace.starts_with(prefix)
            })
        };
        let is_delivered_via_perfetto_blob = |k: &str| {
            k.starts_with("starnix:atrace")
                || k.starts_with("starnix:perfetto:")
                || is_wildcard_into(k, "starnix:pe", "starnix:perfetto:")
                || is_wildcard_into(k, "starnix:at", "starnix:atrace:")
        };
        category_counter.retain(|k, _| !is_delivered_via_perfetto_blob(k));
        wildcard_categories.retain(|k| !is_delivered_via_perfetto_blob(k));
        Self { category_counter, input_categories, wildcard_categories }
    }

    fn increment_category(&mut self, category: &str) {
        *self.category_counter.entry(category.to_string()).or_insert(0) += 1;

        // Handle wildcard categories.
        for wildcard_category in &self.wildcard_categories {
            if category.starts_with(&wildcard_category[..wildcard_category.len() - 1]) {
                *self.category_counter.entry(wildcard_category.clone()).or_insert(0) += 1;
            }
        }

        // The "kernel" category is a special meta category that enables all "kernel:*" categories.
        // If we see any "kernel:" category, also consider "kernel" to be seen.
        if category.starts_with("kernel:") {
            *self.category_counter.entry("kernel".into()).or_insert(0) += 1;
        }
    }

    fn get_invalid_category_list(&self) -> Vec<String> {
        self.category_counter
            .iter()
            .filter(|&(_, &count)| count == 0)
            .map(|(category, _)| category.clone())
            .collect()
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::dump::test_helpers::{INSTANT, event, gzip, write_temp, zstd};
    use crate::dump::trace_input::Compression;

    #[test]
    fn process_event_records_preserves_raw_bytes_and_appends_serialized_words() {
        use fxt::event::EventHeader;
        use fxt::fxt_builder::FxtBuilder;

        // SessionParser requires the FXT magic record before event records.
        let magic = [0x10, 0x00, 0x04, 0x46, 0x78, 0x54, 0x16, 0x00];
        let mut header = EventHeader::empty();
        header.set_event_type(0); // Instant event
        header.set_thread_ref(1);
        let event = FxtBuilder::new(header).atom(42u64.to_le_bytes()).build();
        let mut trace = magic.to_vec();
        trace.extend_from_slice(event.as_bytes());

        let (unchanged, warning) =
            process_event_records(&trace, |_, bytes| RecordBytes::Raw(bytes))
                .expect("processing raw event");
        assert_eq!(unchanged, trace);
        assert!(warning.is_none());

        let mut visited = false;
        let (rewritten, warning) = process_event_records(&trace, |_, bytes| {
            visited = true;
            let (_, mut event) = RawEventRecord::parse(&bytes).expect("parsing event");
            event.name = StringRef::Inline("renamed");
            RecordBytes::Serialized(event.serialize().expect("serializing event"))
        })
        .expect("processing serialized event");
        assert!(visited);
        assert!(warning.is_none());
        assert_eq!(&rewritten[..magic.len()], &magic);
        let (_, event) = RawEventRecord::parse(&rewritten[magic.len()..]).unwrap();
        assert_eq!(event.name, StringRef::Inline("renamed"));
    }

    #[fuchsia::test]
    async fn test_process_event_records_preserves_tail_on_stopped() {
        use fxt::event::EventHeader;
        use fxt::fxt_builder::FxtBuilder;

        let magic = [0x10, 0x00, 0x04, 0x46, 0x78, 0x54, 0x16, 0x00];
        let mut header = EventHeader::empty();
        header.set_event_type(0); // Instant event
        header.set_thread_ref(1);
        let event = FxtBuilder::new(header).atom(42u64.to_le_bytes()).build();
        let zero_word = [0u8; 8];
        let trailing = [0xAAu8; 16];

        let mut trace = magic.to_vec();
        trace.extend_from_slice(event.as_bytes());
        trace.extend_from_slice(&zero_word);
        trace.extend_from_slice(&trailing);

        let (output, warning) = process_event_records(&trace, |_, bytes| RecordBytes::Raw(bytes))
            .expect("stopped trace should preserve tail");
        assert_eq!(output, trace);
        let warning = warning.expect("should warn when parsing stops early");
        assert!(warning.contains("stopped processing trace"), "unexpected warning: {warning}");
        assert!(warning.contains("24 trailing byte(s)"), "unexpected warning: {warning}");
    }

    #[fuchsia::test]
    async fn test_verify_missing() {
        let mut counter =
            CategoryCounter::new(vec!["some".into(), "other".into(), "categories".into()]);
        counter.increment_category("some");
        counter.increment_category("other");
        let missing = counter.get_invalid_category_list();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0], "categories");
    }

    #[fuchsia::test]
    async fn test_verify_kernel_category() {
        let mut counter = CategoryCounter::new(vec![
            "kernel".into(),
            "some".into(),
            "other".into(),
            "categories".into(),
        ]);
        counter.increment_category("some");
        counter.increment_category("other");
        counter.increment_category("categories");
        counter.increment_category("kernel:ipc");
        assert!(counter.get_invalid_category_list().is_empty());
    }

    #[fuchsia::test]
    async fn test_verify_kernel_meta() {
        // Kernel:meta and kernel:sched don't produce events with categories, so we should ignore
        // them.
        let mut counter = CategoryCounter::new(vec!["kernel:meta".into(), "kernel:sched".into()]);
        counter.increment_category("some");
        counter.increment_category("other");
        counter.increment_category("categories");
        assert!(counter.get_invalid_category_list().is_empty());
    }

    #[fuchsia::test]
    async fn test_verify_starnix_atrace() {
        // starnix:atrace* and starnix:perfetto:* (or starnix:perfetto*) deliver events via Perfetto
        // blobs, so we ignore them and their subcategories, while bare starnix:perfetto is not a
        // valid category.
        let mut counter = CategoryCounter::new(vec![
            "starnix:atrace".into(),
            "starnix:atrace*".into(),
            "starnix:atrace:*".into(),
            "starnix:atrace:am".into(),
            "starnix:atrace:apps".into(),
            "starnix:perfetto".into(),
            "starnix:perfetto*".into(),
            "starnix:perfetto:*".into(),
            "starnix:perfetto:track_event".into(),
            "starnix:perfetto:surfaceflinger".into(),
            "unmatched:category".into(),
        ]);
        counter.increment_category("some");
        counter.increment_category("other");
        counter.increment_category("categories");
        let mut missing = counter.get_invalid_category_list();
        missing.sort();
        assert_eq!(missing, vec!["starnix:perfetto", "unmatched:category"]);
    }

    #[fuchsia::test]
    async fn test_verify_starnix_blob_wildcards() {
        // A wildcard that can only select starnix:perfetto:... or starnix:atrace:... categories
        // delivers its data in Perfetto blobs, so it is not verified. Shorter prefixes also
        // select categories that produce FXT events, so they are still verified, and so are
        // wildcards that match neither namespace ("starnix:atx*", "starnix:pex*").
        let mut counter = CategoryCounter::new(vec![
            "starnix*".into(),
            "starnix:*".into(),
            "starnix:a*".into(),
            "starnix:at*".into(),
            "starnix:atr*".into(),
            "starnix:atx*".into(),
            "starnix:p*".into(),
            "starnix:pe*".into(),
            "starnix:perf*".into(),
            "starnix:pex*".into(),
        ]);
        counter.increment_category("some");
        counter.increment_category("other");
        counter.increment_category("categories");
        let mut missing = counter.get_invalid_category_list();
        missing.sort();
        assert_eq!(
            missing,
            vec![
                "starnix*",
                "starnix:*",
                "starnix:a*",
                "starnix:atx*",
                "starnix:p*",
                "starnix:pex*"
            ]
        );

        // The verified wildcards are satisfied by events they match. "starnix:a_test" is a
        // made-up category.
        counter.increment_category("starnix:pager");
        counter.increment_category("starnix:a_test");
        let mut missing = counter.get_invalid_category_list();
        missing.sort();
        assert_eq!(missing, vec!["starnix:atx*", "starnix:pex*"]);
    }

    #[fuchsia::test]
    async fn test_verify_wildcard_categories() {
        let mut counter = CategoryCounter::new(vec![
            "starnix:*".into(),
            "some:*".into(),
            "other:category".into(),
        ]);
        counter.increment_category("starnix:atrace");
        counter.increment_category("some:ipc");
        let missing = counter.get_invalid_category_list();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0], "other:category");
    }

    const FAKE_FIDL_ORDINAL: u64 = 12345678;
    const FAKE_FIDL_METHOD: &str = "fake_protocol_name.fake_method_name";

    fn setup_fidl_test_env(dir: &tempfile::TempDir) -> ffx_config::TestEnv {
        let ir_json = serde_json::json!({
            "name": "fake.library",
            "platform": "",
            "available": {},
            "experiments": [],
            "library_dependencies": [],
            "bits_declarations": [],
            "const_declarations": [],
            "enum_declarations": [],
            "experimental_resource_declarations": [],
            "service_declarations": [],
            "struct_declarations": [],
            "external_struct_declarations": [],
            "table_declarations": [],
            "union_declarations": [],
            "alias_declarations": [],
            "new_type_declarations": [],
            "declaration_order": [],
            "declarations": {
                "fake_protocol_name": "protocol",
            },
            "protocol_declarations": [
                {
                    "name": "fake_protocol_name",
                    "methods": [
                        {
                            "ordinal": FAKE_FIDL_ORDINAL,
                            "name": "fake_method_name",
                            "is_composed": false,
                            "strict": false,
                            "has_request": true,
                            "has_response": true,
                        },
                    ],
                    "composed_protocols": [],
                    "deprecated": [],
                },
            ],
        });
        std::fs::write(dir.path().join("fake.fidl.json"), ir_json.to_string()).unwrap();
        std::fs::write(dir.path().join("all_fidl_json.txt"), "fake.fidl.json\n").unwrap();
        ffx_config::test_env().in_tree(dir.path()).build().unwrap()
    }

    fn build_event_trace(category: &str, name: &str, ordinal: Option<u64>) -> Vec<u8> {
        let base_event = event(INSTANT, category, name);
        let event_bytes = if let Some(ordinal) = ordinal {
            let (_, mut raw) = RawEventRecord::parse(&base_event).expect("parse base event");
            raw.args.push(RawArg {
                name: StringRef::Inline(ORDINAL_ARG_NAME),
                value: RawArgValue::Unsigned64(ordinal),
            });
            raw.serialize().expect("serialize event").as_slice().as_bytes().to_vec()
        } else {
            base_event
        };
        let mut trace = fxt::FXT_MAGIC_BYTES.to_vec();
        trace.extend_from_slice(&event_bytes);
        trace
    }

    fn encode_trace(raw: &[u8], compression: Compression) -> Vec<u8> {
        match compression {
            Compression::None => raw.to_vec(),
            Compression::Zstd => zstd(raw),
            Compression::Gzip => gzip(raw),
        }
    }

    fn assert_contains_symbolized_method(fxt_bytes: &[u8]) {
        let mut found = false;
        for record in SessionParser::new(std::io::Cursor::new(fxt_bytes)) {
            if let Ok(TraceRecord::Event(event)) = record {
                if event.name == FAKE_FIDL_METHOD {
                    let has_method_arg = event.args.iter().any(|arg| {
                        arg.name == "method"
                            && matches!(&arg.value, ArgValue::String(s) if s == FAKE_FIDL_METHOD)
                    });
                    assert!(has_method_arg, "expected 'method' arg in symbolized event: {event:?}");
                    found = true;
                }
            }
        }
        assert!(found, "did not find symbolized event {FAKE_FIDL_METHOD:?}");
    }

    #[fuchsia::test]
    fn process_trace_file_symbolizes_preserving_compression() {
        let cases = [
            // (input_name, outfile_name, compression)
            ("trace.fxt", None, Compression::None),
            ("trace.fxt", Some("out.fxt"), Compression::None),
            // Raw FXT with a `.zst` filename is sniffed as uncompressed and stays uncompressed.
            ("raw.fxt.zst", None, Compression::None),
            ("trace.fxt.zst", None, Compression::Zstd),
            ("trace.fxt.zst", Some("out.fxt"), Compression::Zstd),
            ("sniffed.fxt", None, Compression::Zstd),
            ("sniffed.fxt", Some("out.fxt"), Compression::Zstd),
            ("trace.fxt.gz", None, Compression::Gzip),
            ("trace.fxt.gz", Some("out.fxt"), Compression::Gzip),
        ];

        let raw_trace = build_event_trace("kernel:ipc", "ChannelWrite", Some(FAKE_FIDL_ORDINAL));
        for (input_name, outfile_name, compression) in cases {
            let dir = tempfile::tempdir().unwrap();
            let env = setup_fidl_test_env(&dir);
            let in_path = write_temp(&dir, input_name, &encode_trace(&raw_trace, compression));
            let out_path = match outfile_name {
                Some(name) => dir.path().join(name),
                None => in_path.clone(),
            };

            let warnings =
                process_trace_file(&in_path, &out_path, true, false, None, &env.context).unwrap();
            assert!(
                warnings.is_empty(),
                "case ({input_name}, {outfile_name:?}): unexpected warnings: {warnings:?}"
            );

            let (decoded, actual_compression) = read_trace_file_sniffed(&out_path).unwrap();
            assert_eq!(actual_compression, compression, "case ({input_name}, {outfile_name:?})");
            assert_ne!(decoded, raw_trace, "case ({input_name}, {outfile_name:?})");
            assert_contains_symbolized_method(&decoded);
        }
    }

    #[fuchsia::test]
    fn process_trace_file_unmodified_writes_to_different_outfile() {
        let dir = tempfile::tempdir().unwrap();
        let env = setup_fidl_test_env(&dir);
        let raw_trace = build_event_trace("gfx", "Present", None);

        for (input_name, outfile_name, compression) in [
            ("trace.fxt.zst", "copy.fxt.zst", Compression::Zstd),
            ("trace.fxt", "copy.fxt", Compression::None),
        ] {
            let in_path = write_temp(&dir, input_name, &encode_trace(&raw_trace, compression));
            let out_path = dir.path().join(outfile_name);
            let warnings =
                process_trace_file(&in_path, &out_path, true, false, None, &env.context).unwrap();
            assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

            let (decoded, actual_compression) = read_trace_file_sniffed(&out_path).unwrap();
            assert_eq!(actual_compression, compression);
            assert_eq!(decoded, raw_trace);
        }
    }

    #[fuchsia::test]
    fn process_trace_file_unmodified_zst_in_place_leaves_file_untouched() {
        let dir = tempfile::tempdir().unwrap();
        let env = setup_fidl_test_env(&dir);
        let raw_trace = build_event_trace("gfx", "Present", None);
        // Compress as two frames so rewriting as a single zstd frame would change the file bytes.
        let (first, second) = raw_trace.split_at(fxt::FXT_MAGIC_BYTES.len());
        let mut original_compressed = zstd(first);
        original_compressed.extend(zstd(second));
        let path = write_temp(&dir, "trace.fxt.zst", &original_compressed);

        let warnings = process_trace_file(&path, &path, true, false, None, &env.context).unwrap();
        assert!(warnings.is_empty(), "unexpected warnings: {warnings:?}");

        assert_eq!(std::fs::read(&path).unwrap(), original_compressed);
        let (decoded, compression) = read_trace_file_sniffed(&path).unwrap();
        assert_eq!(compression, Compression::Zstd);
        assert_eq!(decoded, raw_trace);
    }

    #[fuchsia::test]
    fn process_trace_file_corrupt_compressed_returns_error() {
        let dir = tempfile::tempdir().unwrap();
        let env = setup_fidl_test_env(&dir);

        let mut bad_zstd = vec![0x28, 0xB5, 0x2F, 0xFD];
        bad_zstd.extend_from_slice(b"corrupt zstd payload");
        let zstd_path = write_temp(&dir, "corrupt.fxt.zst", &bad_zstd);
        let err = process_trace_file(&zstd_path, &zstd_path, true, false, None, &env.context)
            .unwrap_err();
        assert!(err.to_string().contains("bad zstd data"), "unexpected error: {err:#}");
        assert_eq!(std::fs::read(&zstd_path).unwrap(), bad_zstd);

        let mut bad_gzip = vec![0x1F, 0x8B];
        bad_gzip.extend_from_slice(b"corrupt gzip payload");
        let gzip_path = write_temp(&dir, "corrupt.fxt.gz", &bad_gzip);
        let err = process_trace_file(&gzip_path, &gzip_path, true, false, None, &env.context)
            .unwrap_err();
        assert!(err.to_string().contains("bad gzip data"), "unexpected error: {err:#}");
        assert_eq!(std::fs::read(&gzip_path).unwrap(), bad_gzip);
    }
}
