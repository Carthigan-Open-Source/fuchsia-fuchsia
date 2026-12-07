// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! `ffx trace dump data`, `category-stats` and `fidl`: walk the records of a
//! trace file.
//!
//! Each command returns its results, or passes them to a callback as it reads
//! the trace, and leaves the output format to the caller. Parse errors that
//! don't stop a command are passed to the callback as warnings.

use fxt::profiler::ProfilerRecord;
use fxt::session::SessionParser;
use prettytable::{Table, row};
use serde::Serialize;
use std::collections::HashMap;
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, BufReader, Write};

/// An error that stops a command.
#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// The trace file couldn't be opened or read.
    #[error("{path}: {source}")]
    Read {
        path: String,
        #[source]
        source: io::Error,
    },
    /// With `strict`, a record that couldn't be parsed.
    #[error("invalid record at offset {offset:#010x}: {message}")]
    InvalidRecord { offset: usize, message: String },
    /// A callback failed to write output, to stdout or stderr.
    #[error(transparent)]
    Output(io::Error),
}

/// One record of the trace, as `dump` reports it.
#[derive(Debug)]
pub struct DumpRecord<'a> {
    /// Offset of the record in the trace, in bytes.
    pub offset: usize,
    /// The record's `Debug` text.
    pub record: &'a str,
}

/// What `dump` found at one position of the trace.
#[derive(Debug)]
pub enum DumpEvent<'a> {
    Record(DumpRecord<'a>),
    /// A record that couldn't be parsed and was skipped.
    Warning(&'a str),
}

/// The count and total size of the records in a category, or of those with
/// one event name in a category.
#[derive(Debug, Default, PartialEq, Serialize)]
pub struct Stats {
    /// The category or event name.
    pub name: String,
    pub count: usize,
    pub size_bytes: usize,
    /// The stats of each event name in a category, largest first. Only
    /// filled in by `category_stats` with `detailed`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub names: Vec<Stats>,
}

/// How many times one FIDL message was sent.
#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct FidlMessageCount {
    pub name: String,
    pub count: usize,
}

/// Calls `visit` with each record of the trace at `input`, or the error for
/// a record that couldn't be parsed. `visit` also gets the record's offset
/// and the number of bytes parsed to reach it, which includes any metadata
/// records skipped before it. A read error stops the walk.
fn walk<F>(input: &str, mut visit: F) -> Result<(), Error>
where
    F: FnMut(usize, usize, Result<fxt::TraceRecord, fxt::ParseError>) -> Result<(), Error>,
{
    let file =
        File::open(input).map_err(|source| Error::Read { path: input.to_owned(), source })?;
    let mut reader = BufReader::new(file);
    let mut fxt = SessionParser::new(&mut reader);
    // Offset of the bytes that earlier calls to `next()` parsed.
    let mut chunk_offset = 0;
    while let Some(record) = fxt.next() {
        let parsed_len = fxt.parsed_bytes().len();
        let offset = match record {
            // The parser doesn't stop at a read error, so going on would
            // fail the same way forever, e.g. when `input` is a directory.
            Err(fxt::ParseError::Io(source)) => {
                return Err(Error::Read { path: input.to_owned(), source });
            }
            // A stopped parser didn't consume the failed record, so it starts
            // after the parsed bytes. `record_range()` would still name the
            // last metadata record skipped before it.
            Err(fxt::ParseError::Stopped { .. }) => chunk_offset + parsed_len,
            _ => chunk_offset + fxt.record_range().start,
        };
        visit(offset, parsed_len, record)?;
        chunk_offset += parsed_len;
    }
    Ok(())
}

/// Calls `on_event` with the `Debug` text of each record in the trace at
/// `input`, and with a warning for each record that can't be parsed. With
/// `strict`, the first such record stops the dump with
/// `Error::InvalidRecord` instead.
pub fn dump(
    input: &str,
    strict: bool,
    mut on_event: impl FnMut(DumpEvent<'_>) -> io::Result<()>,
) -> Result<(), Error> {
    // Reused for each record's text, so a dump allocates it once.
    let mut text = String::new();
    walk(input, |offset, _, record| {
        text.clear();
        let event = match record {
            Ok(trace_record) => {
                // Writing to a `String` can't fail.
                let _ = write!(text, "{trace_record:?}");
                DumpEvent::Record(DumpRecord { offset, record: &text })
            }
            Err(parse_err) if strict => {
                return Err(Error::InvalidRecord { offset, message: format!("{parse_err}") });
            }
            Err(parse_err) => {
                let _ = write!(text, "{parse_err}");
                DumpEvent::Warning(&text)
            }
        };
        on_event(event).map_err(Error::Output)
    })
}

/// Returns the (category, name) that `category_stats` counts a record under.
fn record_category(trace_record: &fxt::TraceRecord) -> (&str, &str) {
    match trace_record {
        fxt::TraceRecord::Event(event_record) => {
            (event_record.category.as_str(), event_record.name.as_str())
        }
        fxt::TraceRecord::Scheduling(_scheduling_record) => ("kernel_sched", "kernel:sched"),
        fxt::TraceRecord::Blob(blob_record) => {
            (blob_record.name.as_str(), blob_record.name.as_str())
        }
        fxt::TraceRecord::LargeBlob(large_blob_record) => {
            (large_blob_record.category.as_str(), large_blob_record.name.as_str())
        }
        fxt::TraceRecord::KernelObj(_kernel_obj_record) => ("kernel:meta", "kernel:meta"),
        fxt::TraceRecord::UserspaceObj(_user_obj_record) => ("user:meta", "user:meta"),
        fxt::TraceRecord::Log(_log_record) => ("log", "log"),
        fxt::TraceRecord::ProviderEvent { .. } => ("metadata", "metadata"),
        fxt::TraceRecord::Profiler(profiler_record) => {
            let name = match profiler_record {
                ProfilerRecord::Module(_) => "profiler:module",
                ProfilerRecord::Mapping(_) => "profiler:mmap",
                ProfilerRecord::Backtrace(_) => "profiler:backtrace",
            };
            ("profiler", name)
        }
    }
}

/// Updates the entry for `key` with `update`, inserting a default one first
/// if needed. Unlike `entry()`, it only allocates an owned key for a new
/// entry.
fn update_entry<V: Default>(map: &mut HashMap<String, V>, key: &str, update: impl FnOnce(&mut V)) {
    match map.get_mut(key) {
        Some(value) => update(value),
        None => {
            let mut value = V::default();
            update(&mut value);
            map.insert(key.to_owned(), value);
        }
    }
}

/// Sorts `stats` largest first, breaking ties by name, and keeps the first
/// `limit`.
fn sort_largest_first(stats: &mut Vec<Stats>, limit: usize) {
    stats.sort_by(|a, b| b.size_bytes.cmp(&a.size_bytes).then_with(|| a.name.cmp(&b.name)));
    stats.truncate(limit);
}

/// Returns the stats of each category in the trace at `input`, largest
/// first. With `detailed`, also fills in the stats of each event name in
/// each category. `limit` keeps only the largest categories and names. Calls
/// `on_warning` for each record that can't be parsed.
pub fn category_stats(
    input: &str,
    detailed: bool,
    limit: Option<usize>,
    mut on_warning: impl FnMut(&str) -> io::Result<()>,
) -> Result<Vec<Stats>, Error> {
    let mut by_category = HashMap::<String, HashMap<String, Stats>>::new();
    walk(input, |_, parsed_len, record| {
        match record {
            Ok(trace_record) => {
                let (category, name) = record_category(&trace_record);
                update_entry(&mut by_category, category, |by_name| {
                    update_entry(by_name, name, |stats| {
                        stats.count += 1;
                        stats.size_bytes += parsed_len;
                    })
                });
            }
            Err(parse_err) => on_warning(&format!("{parse_err}")).map_err(Error::Output)?,
        }
        Ok(())
    })?;

    let limit = limit.unwrap_or(usize::MAX);
    let mut categories: Vec<_> = by_category
        .into_iter()
        .map(|(category, by_name)| {
            let mut stats = Stats { name: category, ..Default::default() };
            for (name, name_stats) in by_name {
                stats.count += name_stats.count;
                stats.size_bytes += name_stats.size_bytes;
                if detailed {
                    stats.names.push(Stats { name, ..name_stats });
                }
            }
            sort_largest_first(&mut stats.names, limit);
            stats
        })
        .collect();
    sort_largest_first(&mut categories, limit);
    Ok(categories)
}

fn format_size(size: usize) -> String {
    if size > 1024 { format!("{} KiB", size / 1024) } else { format!("{} bytes", size) }
}

/// Writes `stats` as tables. With `detailed`, writes one table per category
/// with a row per event name; otherwise one table with a row per category.
pub fn write_category_stats(
    stats: &[Stats],
    detailed: bool,
    out: &mut impl Write,
) -> io::Result<()> {
    if detailed {
        for category in stats {
            let mut table = Table::new();
            table.add_row(row![
                format!("Name (Category: {})", category.name),
                format!("Size  (Total: {})", format_size(category.size_bytes)),
                format!("Count (Total: {})", category.count)
            ]);
            for name in &category.names {
                table.add_row(row![name.name, format_size(name.size_bytes), name.count]);
            }
            table.print(out)?;
        }
    } else {
        let mut table = Table::new();
        table.add_row(row!["Category", "Size", "Count"]);
        for category in stats {
            table.add_row(row![category.name, format_size(category.size_bytes), category.count]);
        }
        table.print(out)?;
    }
    Ok(())
}

/// Returns the number of times each FIDL message was sent in the trace at
/// `input`, least frequent first. Calls `on_warning` for each record that
/// can't be parsed.
pub fn fidl_messages(
    input: &str,
    mut on_warning: impl FnMut(&str) -> io::Result<()>,
) -> Result<Vec<FidlMessageCount>, Error> {
    let mut name_counts = HashMap::<String, usize>::new();
    walk(input, |_, _, record| {
        match record {
            Ok(fxt::TraceRecord::Event(fxt::EventRecord {
                payload: fxt::EventPayload::DurationBegin,
                category,
                name,
                ..
            })) => {
                if category == "kernel:ipc" && name != "ChannelMessage" {
                    update_entry(&mut name_counts, name.as_str(), |count| *count += 1);
                }
            }
            Ok(_) => {}
            Err(parse_err) => on_warning(&format!("{parse_err}")).map_err(Error::Output)?,
        }
        Ok(())
    })?;

    let mut counts: Vec<_> =
        name_counts.into_iter().map(|(name, count)| FidlMessageCount { name, count }).collect();
    counts.sort_by(|a, b| a.count.cmp(&b.count).then_with(|| a.name.cmp(&b.name)));
    Ok(counts)
}

/// Writes one `<count> <name>` line per entry of `counts`.
pub fn write_fidl_messages(counts: &[FidlMessageCount], out: &mut impl Write) -> io::Result<()> {
    for FidlMessageCount { name, count } in counts {
        writeln!(out, "{} {}", count, name)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::dump::test_helpers::{
        INSTANT, event, fixture_records, invalid_record, provider_trace, words_bytes, write_trace,
    };
    use fxt::profiler::{BacktraceRecord, MappingRecord, ModuleRecord};
    use fxt::{ProcessKoid, ThreadKoid};

    /// Owned copy of a `DumpEvent`.
    #[derive(Debug, PartialEq)]
    enum Event {
        Record { offset: usize, text: String },
        Warning(String),
    }

    fn collect_dump(path: &str, strict: bool) -> (Result<(), Error>, Vec<Event>) {
        let mut events = Vec::new();
        let result = dump(path, strict, |event| {
            events.push(match event {
                DumpEvent::Record(record) => {
                    Event::Record { offset: record.offset, text: record.record.to_owned() }
                }
                DumpEvent::Warning(warning) => Event::Warning(warning.to_owned()),
            });
            Ok(())
        });
        (result, events)
    }

    #[test]
    fn dump_reports_each_record_at_its_offset() {
        let dir = tempfile::tempdir().unwrap();
        let records = fixture_records();
        let path = write_trace(&dir, &records);
        let (result, events) = collect_dump(&path, true);
        result.unwrap();
        assert_eq!(events.len(), records.len(), "{events:?}");
        // The first record follows the magic number, provider info and
        // provider section records, and each record follows the one before.
        let mut expected_offset = provider_trace(&[]).len();
        for (event, record) in events.iter().zip(&records) {
            match event {
                Event::Record { offset, .. } => assert_eq!(*offset, expected_offset, "{events:?}"),
                Event::Warning(_) => panic!("{events:?}"),
            }
            expected_offset += record.len();
        }
        let Event::Record { text, .. } = &events[1] else { unreachable!() };
        assert!(text.starts_with("Event(EventRecord {"), "{text}");
        assert!(text.contains(r#"name: "Read""#), "{text}");
    }

    #[test]
    fn dump_warns_about_invalid_records_and_continues() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_trace(
            &dir,
            &[event(INSTANT, "gfx", "A"), invalid_record(), event(INSTANT, "gfx", "B")],
        );
        let (result, events) = collect_dump(&path, false);
        result.unwrap();
        assert_eq!(events.len(), 3, "{events:?}");
        assert!(matches!(&events[0], Event::Record { text, .. } if text.contains(r#""A""#)));
        assert!(matches!(&events[1], Event::Warning(_)), "{events:?}");
        assert!(matches!(&events[2], Event::Record { text, .. } if text.contains(r#""B""#)));
    }

    #[test]
    fn strict_dump_stops_at_invalid_record() {
        let dir = tempfile::tempdir().unwrap();
        let first = event(INSTANT, "gfx", "A");
        let path = write_trace(&dir, &[first.clone(), invalid_record(), first.clone()]);
        let (result, events) = collect_dump(&path, true);
        assert_eq!(events.len(), 1, "{events:?}");
        match result {
            Err(Error::InvalidRecord { offset, .. }) => {
                assert_eq!(offset, provider_trace(&[]).len() + first.len())
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn strict_dump_reports_offset_of_record_that_stops_the_parser() {
        // The parser skips the provider metadata records and then stops
        // without consuming the bad record, which starts right after them.
        let mut truncated = event(INSTANT, "gfx", "A");
        truncated.truncate(truncated.len() - 8);
        let zero_size_event = words_bytes(&[4]);
        for bad_record in [truncated, zero_size_event] {
            let dir = tempfile::tempdir().unwrap();
            let path = write_trace(&dir, &[bad_record]);
            let (result, events) = collect_dump(&path, true);
            assert!(events.is_empty(), "{events:?}");
            match result {
                Err(Error::InvalidRecord { offset, .. }) => {
                    assert_eq!(offset, provider_trace(&[]).len())
                }
                other => panic!("{other:?}"),
            }
        }
    }

    #[test]
    fn dump_stops_when_callback_fails() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_trace(&dir, &fixture_records());
        let mut calls = 0;
        let result = dump(&path, false, |_| {
            calls += 1;
            Err(io::ErrorKind::BrokenPipe.into())
        });
        assert!(
            matches!(&result, Err(Error::Output(e)) if e.kind() == io::ErrorKind::BrokenPipe),
            "{result:?}"
        );
        assert_eq!(calls, 1);
    }

    #[test]
    fn category_stats_counts_and_sorts_categories() {
        let dir = tempfile::tempdir().unwrap();
        let mut records = fixture_records();
        records.push(invalid_record());
        let path = write_trace(&dir, &records);
        let mut warnings = Vec::new();
        let stats = category_stats(&path, false, None, |warning| {
            warnings.push(warning.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let summary: Vec<_> = stats.iter().map(|s| (s.name.as_str(), s.count)).collect();
        assert_eq!(summary, [("kernel:ipc", 4), ("gfx", 1), ("metadata", 1)], "{stats:?}");
        assert!(stats.iter().all(|s| s.names.is_empty()), "{stats:?}");
    }

    #[test]
    fn detailed_category_stats_lists_names_within_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_trace(&dir, &fixture_records());
        let stats = category_stats(&path, true, Some(1), |_| Ok(())).unwrap();
        assert_eq!(stats.len(), 1, "{stats:?}");
        assert_eq!(stats[0].name, "kernel:ipc");
        assert_eq!(stats[0].count, 4);
        // `Open` has two records, so it is the largest name.
        let names: Vec<_> = stats[0].names.iter().map(|n| (n.name.as_str(), n.count)).collect();
        assert_eq!(names, [("Open", 2)]);
    }

    #[test]
    fn sort_largest_first_breaks_ties_by_name_then_truncates() {
        let stats =
            |name: &str, size_bytes| Stats { name: name.into(), size_bytes, ..Default::default() };
        let mut all = vec![stats("b", 8), stats("c", 16), stats("a", 8)];
        sort_largest_first(&mut all, 2);
        let names: Vec<_> = all.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(names, ["c", "a"]);
    }

    #[test]
    fn fidl_messages_counts_ipc_duration_begins() {
        let dir = tempfile::tempdir().unwrap();
        let mut records = fixture_records();
        records.push(invalid_record());
        let path = write_trace(&dir, &records);
        let mut warnings = Vec::new();
        let counts = fidl_messages(&path, |warning| {
            warnings.push(warning.to_owned());
            Ok(())
        })
        .unwrap();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert_eq!(
            counts,
            [
                FidlMessageCount { name: "Read".into(), count: 1 },
                FidlMessageCount { name: "Open".into(), count: 2 },
            ]
        );
    }

    #[test]
    fn missing_file_or_directory_is_a_read_error() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing.fxt");
        for path in [missing.to_str().unwrap(), dir.path().to_str().unwrap()] {
            for result in [
                dump(path, false, |_| Ok(())),
                category_stats(path, false, None, |_| Ok(())).map(|_| ()),
                fidl_messages(path, |_| Ok(())).map(|_| ()),
            ] {
                match result {
                    Err(error @ Error::Read { .. }) => {
                        assert!(error.to_string().starts_with(path), "{error}")
                    }
                    other => panic!("{path}: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn profiler_records_have_a_category() {
        let process = ProcessKoid(1);
        let thread = ThreadKoid(2);
        let module = ProfilerRecord::Module(ModuleRecord {
            timestamp: 0,
            process,
            thread,
            module_id: 3,
            name: "libc.so".into(),
            build_id: vec![0xAB],
        });
        let mapping = ProfilerRecord::Mapping(MappingRecord {
            timestamp: 0,
            process,
            thread,
            module_id: 3,
            start_addr: 0x1000,
            range: 0x2000,
            vaddr: 0,
            flags: 0b101,
        });
        let backtrace = ProfilerRecord::Backtrace(BacktraceRecord {
            timestamp: 0,
            process,
            thread,
            num_records: 1,
            data: vec![0x1234],
        });
        for (record, name) in [
            (module, "profiler:module"),
            (mapping, "profiler:mmap"),
            (backtrace, "profiler:backtrace"),
        ] {
            assert_eq!(record_category(&fxt::TraceRecord::Profiler(record)), ("profiler", name));
        }
    }
}
