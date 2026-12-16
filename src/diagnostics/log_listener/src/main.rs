// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#![warn(missing_docs)]

//! `log_listener` listens to messages from `fuchsia.logger.Log` and prints them to stdout and/or
//! writes them to disk.

mod logcat;

use anyhow::Error;
use fidl_fuchsia_diagnostics::{ArchiveAccessorMarker, LogSettingsMarker, StreamParameters};
use fidl_fuchsia_sys2::RealmQueryMarker;
use fuchsia_component::client::{connect_to_protocol, connect_to_protocol_at_path};
use log_command as log_utils;
use log_command::{
    DefaultLogFormatter, LogEntry, LogFormatter, Symbolize, Timestamp, WriterContainer,
};
use log_utils::{BootTimeAccessor, LogCommand, LogSubCommand};
use std::future::pending;
use std::io::Write;
use writer::{Format, JsonWriter};

/// Target-side symbolizer implementation.
/// Does nothing as no symbols are available on the target.
struct Symbolizer {}

impl Symbolizer {
    fn new() -> Self {
        Self {}
    }
}

impl Symbolize for Symbolizer {
    async fn symbolize(&self, entry: LogEntry) -> Option<LogEntry> {
        Some(entry)
    }
}

async fn open_log_socket(
    stream_mode: fidl_fuchsia_diagnostics::StreamMode,
    encoding: log_utils::LogEncoding,
) -> Result<zx::Socket, Error> {
    let (sender, receiver) = zx::Socket::create_stream();
    let proxy = connect_to_protocol::<ArchiveAccessorMarker>().unwrap();
    let format = match encoding {
        log_utils::LogEncoding::Json => fidl_fuchsia_diagnostics::Format::Json,
        log_utils::LogEncoding::Fxt => fidl_fuchsia_diagnostics::Format::Fxt,
    };
    proxy
        .stream_diagnostics_to_socket(
            &StreamParameters {
                data_type: Some(fidl_fuchsia_diagnostics::DataType::Logs),
                stream_mode: Some(stream_mode),
                format: Some(format),
                client_selector_configuration: Some(
                    fidl_fuchsia_diagnostics::ClientSelectorConfiguration::SelectAll(true),
                ),
                ..Default::default()
            },
            sender,
        )
        .await?;
    Ok(receiver)
}

async fn stream_logs<F>(
    receiver: zx::Socket,
    encoding: log_utils::LogEncoding,
    formatter: &mut F,
    program_name: &str,
) -> Result<(), Error>
where
    F: LogFormatter + BootTimeAccessor,
{
    let boot_ts = Timestamp::from_nanos(
        fuchsia_runtime::utc_time().into_nanos() - zx::BootInstant::get().into_nanos(),
    );
    formatter.set_boot_timestamp(boot_ts);
    let symbolizer = Symbolizer::new();
    match encoding {
        log_utils::LogEncoding::Json => {
            match log_utils::dump_logs_from_socket(
                flex_client::socket_to_async(receiver),
                formatter,
                &symbolizer,
                true,
            )
            .await
            {
                Err(e) if !e.is_broken_pipe() => {
                    eprintln!("Error in {program_name} reading logs from socket, exiting: {e:?}");
                    return Err(e.into());
                }
                _ => {}
            }
        }
        log_utils::LogEncoding::Fxt => {
            match log_utils::dump_fxt_logs_from_socket(
                flex_client::socket_to_async(receiver),
                formatter,
                &symbolizer,
                true,
            )
            .await
            {
                Err(e) if !e.is_broken_pipe() => {
                    eprintln!("Error in {program_name} reading logs from socket, exiting: {e:?}");
                    return Err(e.into());
                }
                _ => {}
            }
        }
    }

    match std::io::stdout().flush() {
        Err(e) if e.kind() != std::io::ErrorKind::BrokenPipe => {
            eprintln!("Error in {program_name} flushing stdout: {e:?}");
            return Err(e.into());
        }
        _ => {}
    }

    Ok(())
}

#[fuchsia::main]
async fn main() -> Result<(), Error> {
    if logcat::is_logcat_invocation() {
        let config = logcat::from_env();
        let receiver = open_log_socket(config.stream_mode(), log_utils::LogEncoding::Fxt).await?;
        let mut formatter = config.into_formatter(receiver.duplicate_handle(zx::Rights::INSPECT)?);
        return stream_logs(receiver, log_utils::LogEncoding::Fxt, &mut formatter, "logcat").await;
    }
    let realm_proxy =
        connect_to_protocol_at_path::<RealmQueryMarker>("/svc/fuchsia.sys2.RealmQuery.root")
            .unwrap();
    let log_settings = connect_to_protocol::<LogSettingsMarker>().unwrap();
    let mut cmd: LogCommand = argh::from_env();
    let stream_mode = if matches!(cmd.sub_command, Some(LogSubCommand::Dump(..))) {
        fidl_fuchsia_diagnostics::StreamMode::Snapshot
    } else {
        cmd.since()
            .map(|value| {
                if value.is_now {
                    fidl_fuchsia_diagnostics::StreamMode::Subscribe
                } else {
                    fidl_fuchsia_diagnostics::StreamMode::SnapshotThenSubscribe
                }
            })
            .unwrap_or(fidl_fuchsia_diagnostics::StreamMode::SnapshotThenSubscribe)
    };
    let receiver = open_log_socket(stream_mode, cmd.encoding()).await?;
    let mut formatter = DefaultLogFormatter::<JsonWriter<LogEntry>>::new_from_args(
        &cmd,
        JsonWriter::new(if cmd.json() { Some(Format::Json) } else { None }),
    )?;
    formatter.expand_monikers(&realm_proxy).await?;
    for warning in cmd.validate_cmd_flags_with_warnings()? {
        writeln!(formatter.writer().stderr(), "{warning}")?;
    }
    cmd.maybe_set_interest(&log_settings, &realm_proxy).await?;
    if let Some(LogSubCommand::SetSeverity(options)) = &cmd.sub_command {
        if options.no_persist {
            // Block forever.
            pending::<()>().await;
        } else {
            // Interest persisted, exit.
            return Ok(());
        }
    }
    stream_logs(receiver, cmd.encoding(), &mut formatter, "log_listener").await
}
