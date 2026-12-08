// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

//! Library that obtains and prints information about all processes of a running fuchsia device.

mod fuchsia_map;
mod processes_data;
mod write_human_readable_output;

use anyhow::{Context, Result};

use fdomain_fuchsia_buildinfo::{BuildInfo, ProviderProxy};
use fdomain_fuchsia_process_explorer::{
    ProcessExplorerGetStackTraceRequest, ProcessExplorerKillTaskRequest, ProcessExplorerProxy,
    QueryProxy,
};
use ffx_config::EnvironmentContext;
use ffx_process_args::{Args, ProcessCommand, Task};
use ffx_writer::{MachineWriter, ToolIO as _};
use fho::{FfxMain, FfxTool};
use fuchsia_map::json;
use futures::AsyncReadExt;
use processes_data::{processed, raw};
use safe_string::TermSafe;
use std::collections::HashSet;
use std::io::{BufRead, BufReader, Write};
use std::process::{Command, Stdio};
use target_holders::moniker;
use write_human_readable_output::{
    pretty_print_invalid_koids, pretty_print_processes_data, pretty_print_processes_name_and_koid,
};
use zx_status::Status;
use zx_types::zx_koid_t;

const BARRIER: &str = "<ffx symbolizer>\n";

pub(crate) type Writer = MachineWriter<processed::ProcessesData>;

#[derive(FfxTool)]
pub struct ProcessTool {
    #[with(moniker("/core/process_explorer"))]
    query_proxy: QueryProxy,
    #[with(moniker("/core/process_explorer"))]
    explorer_proxy: ProcessExplorerProxy,
    #[with(moniker("/core/build-info"))]
    provider_proxy: ProviderProxy,
    #[command]
    cmd: ProcessCommand,
    context: EnvironmentContext,

    task_writer: MachineWriter<raw::TasksData>,
}

fho::embedded_plugin!(ProcessTool);

impl FfxMain for ProcessTool {
    type Writer = Writer;

    type Error = ::fho::Error;

    async fn main(self, writer: Writer) -> fho::Result<()> {
        self.handle_cmd(writer).await.map_err(Into::into)
    }
}

impl ProcessTool {
    async fn handle_cmd(self, writer: Writer) -> Result<()> {
        // We handle the tree subcommand before the other subcommands because it uses a different
        // JSON blob. There's no sense in transferring the process data JSON blob for the tree
        // subcommand because we'll just throw away that data.
        if let Args::Tree(arg) = &self.cmd.arg {
            return tree_subcommand(self.query_proxy, self.task_writer, arg.threads).await;
        }

        let processes_data = get_processes_data(self.query_proxy).await?;
        let output = processed::ProcessesData::from(processes_data);

        let build_info = self.provider_proxy.get_build_info().await?;

        match self.cmd.arg {
            Args::List(arg) => list_subcommand(writer, output, arg.verbose),
            Args::Filter(arg) => filter_subcommand(writer, output, arg.process_koids),
            Args::GenerateFuchsiaMap(_) => {
                generate_fuchsia_map_subcommand(writer, build_info, output)
            }
            Args::Kill(arg) => kill_subcommand(writer, self.explorer_proxy, arg.task_to_kill).await,
            Args::StackTrace(arg) => {
                stack_trace_subcommand(writer, &self.context, self.explorer_proxy, arg.task).await
            }
            Args::Tree(_) => unreachable!(), // Handled above.
        }
    }
}

/// Returns a buffer containing the data obtained via the QueryProxyInterface.
async fn get_raw_data(
    query_proxy: impl fdomain_fuchsia_process_explorer::QueryProxyInterface
    + fdomain_client::fidl::Proxy,
) -> Result<Vec<u8>> {
    // Create a socket.
    let (rx, tx) = query_proxy.domain().create_stream_socket();

    // Send one end of the socket to the remote device.
    query_proxy.write_json_processes_data(tx)?;

    // Read all the bytes sent from the other end of the socket.
    let mut rx_async = rx;
    let mut buffer = Vec::new();
    rx_async.read_to_end(&mut buffer).await?;

    Ok(buffer)
}

/// Returns data structured according to ProcessesData obtained via the `QueryProxyInterface`. Performs basic schema validation.
async fn get_processes_data(
    query_proxy: impl fdomain_fuchsia_process_explorer::QueryProxyInterface
    + fdomain_client::fidl::Proxy,
) -> Result<raw::ProcessesData> {
    let buffer = get_raw_data(query_proxy).await?;
    Ok(serde_json::from_slice(&buffer)?)
}

/// Returns data that contains information related to the processes contained in `koids`, and a vector containing any invalid koids (if any).
fn filter_by_process_koids(
    processes_data: processed::ProcessesData,
    koids: Vec<zx_koid_t>,
) -> (processed::ProcessesData, Vec<zx_koid_t>) {
    let koids_set: HashSet<zx_koid_t> = HashSet::from_iter(koids);
    let mut filtered_processes = Vec::new();
    let mut filtered_processes_koids: HashSet<zx_koid_t> = HashSet::new();

    for process in processes_data.processes {
        if koids_set.contains(&process.koid) {
            filtered_processes_koids.insert(process.koid);
            filtered_processes.push(process);
        }
    }

    let mut invalid_koids: Vec<zx_koid_t> = Vec::new();
    for koid in koids_set {
        if !filtered_processes_koids.contains(&koid) {
            invalid_koids.push(koid);
        }
    }

    (
        processed::ProcessesData {
            processes_count: filtered_processes.len(),
            processes: filtered_processes,
        },
        invalid_koids,
    )
}

fn list_subcommand(
    mut w: Writer,
    processes_data: processed::ProcessesData,
    verbose: bool,
) -> Result<()> {
    if verbose {
        if w.is_machine() {
            w.machine(&processes_data)?;
            Ok(())
        } else {
            pretty_print_processes_data(w, processes_data)
        }
    } else {
        pretty_print_processes_name_and_koid(w, processes_data)
    }
}

async fn get_tasks_data(
    query_proxy: impl fdomain_fuchsia_process_explorer::QueryProxyInterface
    + fdomain_client::fidl::Proxy,
) -> Result<raw::TasksData> {
    let (rx, tx) = query_proxy.domain().create_stream_socket();

    // Send one end of the socket to the remote device.
    query_proxy.write_json_task_hierarchy_data(tx)?;

    // Read all the bytes sent from the other end of the socket.
    let mut rx_async = rx;
    let mut buffer = Vec::new();
    rx_async.read_to_end(&mut buffer).await?;
    Ok(serde_json::from_slice(&buffer)?)
}

fn get_symbol_for_task_type(task_type: &str) -> &'static str {
    match task_type {
        "job" => "j",
        "process" => "p",
        "thread" => "t",
        _ => "?",
    }
}

async fn tree_subcommand(
    query_proxy: impl fdomain_fuchsia_process_explorer::QueryProxyInterface
    + fdomain_client::fidl::Proxy,
    mut w: MachineWriter<raw::TasksData>,
    threads: bool,
) -> Result<()> {
    let tasks_data = get_tasks_data(query_proxy).await?;

    if w.is_machine() {
        w.machine(&tasks_data)?;
    } else {
        for task in tasks_data.tasks {
            if !threads && task.task_type == "thread" {
                continue;
            }
            for _ in 0..task.depth {
                write!(w, "  ")?;
            }
            let symbol = get_symbol_for_task_type(&task.task_type);
            writeln!(w, "{}: {:<6} {}", symbol, task.koid, TermSafe::from_str_escaped(&task.name))?;
        }
    }

    Ok(())
}

fn filter_subcommand(
    w: Writer,
    processes_data: processed::ProcessesData,
    koids: Vec<zx_koid_t>,
) -> Result<()> {
    let (filtered_output, invalid_koids) = filter_by_process_koids(processes_data, koids);
    if invalid_koids.len() > 0 {
        pretty_print_invalid_koids(w, invalid_koids)
    } else {
        pretty_print_processes_data(w, filtered_output)
    }
}

fn generate_fuchsia_map_subcommand(
    mut w: Writer,
    build_info: BuildInfo,
    processes_data: processed::ProcessesData,
) -> Result<()> {
    let json = json::make_fuchsia_map_json(processes_data, build_info);
    serde_json::to_writer(&mut w, &json)?;
    Ok(())
}

async fn kill_subcommand(
    mut w: Writer,
    explorer_proxy: ProcessExplorerProxy,
    task: Task,
) -> Result<()> {
    let arg = match task {
        Task::Koid(koid) => ProcessExplorerKillTaskRequest::Koid(koid),
        Task::ProcessName(name) => ProcessExplorerKillTaskRequest::ProcessName(name),
    };
    match explorer_proxy.kill_task(&arg).await?.map_err(Status::err_from_raw) {
        Ok(koid) => {
            writeln!(w, "Successfully killed task: {}", koid)?;
            Ok(())
        }
        Err(Status::NOT_FOUND) => {
            writeln!(w, "Failed to find process")?;
            Ok(())
        }
        Err(e) => {
            writeln!(w, "Failed to kill process with error {:?}", e)?;
            Err(e.into())
        }
    }
}

async fn stack_trace_subcommand(
    mut w: Writer,
    ctx: &EnvironmentContext,
    explorer_proxy: ProcessExplorerProxy,
    task: Task,
) -> Result<()> {
    let arg = match task {
        Task::Koid(koid) => ProcessExplorerGetStackTraceRequest::Koid(koid),
        Task::ProcessName(name) => ProcessExplorerGetStackTraceRequest::ProcessName(name),
    };
    match explorer_proxy.get_stack_trace(&arg).await?.map_err(Status::err_from_raw) {
        Ok(stack_trace) => {
            write_symbolized_stack_traces(w, ctx, stack_trace)?;
            Ok(())
        }
        Err(Status::NOT_FOUND) => {
            writeln!(w, "Failed to find process")?;
            Ok(())
        }
        Err(e) => {
            writeln!(w, "Failed to get stack trace for process with error {:?}", e)?;
            Err(e.into())
        }
    }
}

fn write_symbolized_stack_traces(
    mut w: Writer,
    ctx: &EnvironmentContext,
    stack_trace: String,
) -> Result<()> {
    if let Err(e) = symbol_index::ensure_symbol_index_registered(ctx) {
        log::warn!("ensure_symbol_index_registered failed, error was: {:#?}", e);
    }

    let path =
        ffx_config::get_host_tool(ctx, "symbolizer").context("getting symbolizer binary path")?;
    let mut cmd = Command::new(path)
        .args(vec![
            "--symbol-server",
            "gs://fuchsia-artifacts/debug",
            "--symbol-server",
            "gs://fuchsia-artifacts-internal/debug",
            "--symbol-server",
            "gs://fuchsia-artifacts-release/debug",
        ])
        .stdout(Stdio::piped())
        .stdin(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .context("Spawning symbolizer")?;
    let mut stdin = cmd.stdin.take().context("missing stdin")?;
    let mut stdout = BufReader::new(cmd.stdout.take().context("missing stdout")?);

    stdin.write_all(stack_trace.as_bytes())?;
    stdin.write_all(BARRIER.as_bytes())?;

    let saw_barrier = copy_symbolized_lines(&mut stdout, &mut w)?;
    drop(stdin);
    let status = cmd.wait().context("waiting for symbolizer")?;
    if !saw_barrier {
        anyhow::bail!("symbolizer exited before completing output (status: {status})");
    }
    Ok(())
}

/// Copies lines from `reader` into `writer`, escaping terminal control characters until `BARRIER`
/// is encountered. Returns `Ok(true)` if `BARRIER` was seen, or `Ok(false)` on premature EOF.
///
/// Uses raw byte reads with lossy UTF-8 decoding so corrupt non-UTF-8 symbolizer output does not
/// abort or truncate remaining frames, while propagating genuine I/O errors.
fn copy_symbolized_lines<R: BufRead, W: Write>(reader: &mut R, writer: &mut W) -> Result<bool> {
    let mut stdout_buf = Vec::new();
    loop {
        stdout_buf.clear();
        let bytes_read =
            reader.read_until(b'\n', &mut stdout_buf).context("reading from symbolizer stdout")?;
        if bytes_read == 0 {
            return Ok(false);
        }
        let line = String::from_utf8_lossy(&stdout_buf);
        if line.as_ref() == BARRIER {
            return Ok(true);
        }
        write_escaped_line(writer, &line)?;
    }
}

/// Writes a single line read via `BufRead::read_line`, escaping all terminal control characters
/// via [`TermSafe::from_str_escaped`] while preserving only a single trailing `'\n'` terminator
/// (embedded `'\n'`, `'\r'`, and other control characters remain escaped).
fn write_escaped_line<W: Write>(w: &mut W, line: &str) -> std::io::Result<()> {
    if let Some(body) = line.strip_suffix('\n') {
        writeln!(w, "{}", TermSafe::from_str_escaped(body))
    } else {
        write!(w, "{}", TermSafe::from_str_escaped(line))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use target_holders::fake_proxy;

    use std::sync::LazyLock;
    static EXPECTED_PROCESSES_DATA: LazyLock<raw::ProcessesData> =
        LazyLock::new(|| raw::ProcessesData {
            processes: vec![
                raw::Process {
                    koid: 1,
                    name: "process1".to_string(),
                    objects: vec![
                        raw::KernelObject {
                            object_type: 4,
                            koid: 78,
                            related_koid: 79,
                            peer_owner_koid: 2,
                        },
                        raw::KernelObject {
                            object_type: 4,
                            koid: 52,
                            related_koid: 53,
                            peer_owner_koid: 0,
                        },
                        raw::KernelObject {
                            object_type: 17,
                            koid: 36,
                            related_koid: 0,
                            peer_owner_koid: 0,
                        },
                    ],
                },
                raw::Process {
                    koid: 2,
                    name: "process2".to_string(),
                    objects: vec![
                        raw::KernelObject {
                            object_type: 19,
                            koid: 28,
                            related_koid: 0,
                            peer_owner_koid: 0,
                        },
                        raw::KernelObject {
                            object_type: 14,
                            koid: 95,
                            related_koid: 96,
                            peer_owner_koid: 0,
                        },
                        raw::KernelObject {
                            object_type: 4,
                            koid: 79,
                            related_koid: 78,
                            peer_owner_koid: 1,
                        },
                    ],
                },
            ],
        });
    static DATA_WRITTEN_BY_PROCESS_EXPLORER: LazyLock<Vec<u8>> =
        LazyLock::new(|| serde_json::to_vec(&*EXPECTED_PROCESSES_DATA).unwrap());

    use fdomain_fuchsia_process_explorer::QueryRequest;

    /// Returns a fake query service that writes `EXPECTED_PROCESSES_DATA` serialized to JSON to the socket when `WriteJsonProcessesData` is called.
    fn setup_fake_query_svc(client: std::sync::Arc<fdomain_client::Client>) -> QueryProxy {
        fake_proxy(client, |request| match request {
            QueryRequest::WriteJsonProcessesData { socket, .. } => {
                fuchsia_async::Task::local(async move {
                    socket
                        .fdomain_write_all(&serde_json::to_vec(&*EXPECTED_PROCESSES_DATA).unwrap())
                        .await
                        .unwrap();
                })
                .detach();
            }
            QueryRequest::WriteJsonTaskHierarchyData { .. } => {
                unreachable!();
            }
            _ => unreachable!(),
        })
    }

    /// Tests that `get_raw_data` properly reads data from the process explorer query service.
    #[fuchsia::test]
    async fn get_raw_data_test() {
        let client = fdomain_local::local_client_empty();
        let query_proxy = setup_fake_query_svc(client);
        let raw_data = get_raw_data(query_proxy).await.expect("failed to get raw data");
        assert_eq!(raw_data, *DATA_WRITTEN_BY_PROCESS_EXPLORER);
    }

    /// Tests that `get_processes_data` properly reads and parses data from the query service.
    #[fuchsia::test]
    async fn get_processes_data_test() {
        let client = fdomain_local::local_client_empty();
        let query_proxy = setup_fake_query_svc(client);
        let processes_data =
            get_processes_data(query_proxy).await.expect("failed to get processes_data");
        assert_eq!(processes_data, *EXPECTED_PROCESSES_DATA);
    }

    #[fuchsia::test]
    async fn tree_subcommand_escapes_human_and_preserves_json() {
        let raw_name = "evil\x1b[31m\nfake\r\u{009b}2J\x7f-日本語";
        let tasks = raw::TasksData {
            tasks: vec![raw::Task {
                depth: 1,
                koid: 42,
                parent_koid: 1,
                task_type: "process".to_string(),
                name: raw_name.to_string(),
            }],
        };
        let payload = serde_json::to_vec(&tasks).unwrap();
        let scope = fuchsia_async::Scope::new();
        let make_proxy = |scope: &fuchsia_async::Scope, data: Vec<u8>| -> QueryProxy {
            let client = fdomain_local::local_client_empty();
            let handle = scope.to_handle();
            fake_proxy(client, move |request| match request {
                QueryRequest::WriteJsonTaskHierarchyData { socket, .. } => {
                    let bytes = data.clone();
                    handle.spawn_local(async move {
                        socket.fdomain_write_all(&bytes).await.unwrap();
                    });
                }
                _ => unreachable!(),
            })
        };

        let human_buf = ffx_writer::TestBuffers::default();
        let human_writer = MachineWriter::new_test(None, &human_buf);
        tree_subcommand(make_proxy(&scope, payload.clone()), human_writer, true)
            .await
            .expect("tree human output");
        pretty_assertions::assert_eq!(
            human_buf.into_stdout_str(),
            "  p: 42     evil\\u{1b}[31m\\nfake\\r\\u{9b}2J\\u{7f}-日本語\n"
        );

        let json_buf = ffx_writer::TestBuffers::default();
        let json_writer = MachineWriter::new_test(Some(ffx_writer::Format::Json), &json_buf);
        tree_subcommand(make_proxy(&scope, payload), json_writer, true)
            .await
            .expect("tree json output");
        let parsed: raw::TasksData =
            serde_json::from_str(&json_buf.into_stdout_str()).expect("valid tasks json");
        pretty_assertions::assert_eq!(parsed, tasks);
    }

    #[fuchsia::test]
    fn write_escaped_line_preserves_trailing_newline() {
        let mut out = Vec::new();
        write_escaped_line(&mut out, "frame\x1b[31m\r\x07\n").unwrap();
        write_escaped_line(&mut out, "a\nb\n").unwrap();
        write_escaped_line(&mut out, "\n").unwrap();
        write_escaped_line(&mut out, "").unwrap();
        write_escaped_line(&mut out, "clean-日本語\n").unwrap();
        write_escaped_line(&mut out, "tail\u{009b}H").unwrap();
        pretty_assertions::assert_eq!(
            String::from_utf8(out).unwrap(),
            "frame\\u{1b}[31m\\r\\u{7}\na\\nb\n\nclean-日本語\ntail\\u{9b}H"
        );
    }

    #[fuchsia::test]
    fn copy_symbolized_lines_handles_barrier_invalid_utf8_eof_and_io_error() {
        let mut input = Vec::new();
        input.extend_from_slice(b"frame0 \x1b[31m\n");
        input.extend_from_slice(b"bad-utf8 \xff\xfe\x07\n");
        input.extend_from_slice(BARRIER.as_bytes());
        input.extend_from_slice(b"ignored after barrier\n");
        let mut out = Vec::new();
        let saw_barrier =
            copy_symbolized_lines(&mut std::io::Cursor::new(&input), &mut out).unwrap();
        assert!(saw_barrier);
        pretty_assertions::assert_eq!(
            String::from_utf8(out).unwrap(),
            "frame0 \\u{1b}[31m\nbad-utf8 \u{fffd}\u{fffd}\\u{7}\n"
        );

        let mut eof_out = Vec::new();
        let saw_eof_barrier =
            copy_symbolized_lines(&mut std::io::Cursor::new(b"partial\x1b[2J\n"), &mut eof_out)
                .unwrap();
        assert!(!saw_eof_barrier);
        pretty_assertions::assert_eq!(String::from_utf8(eof_out).unwrap(), "partial\\u{1b}[2J\n");

        struct FailingReader;
        impl std::io::Read for FailingReader {
            fn read(&mut self, _buf: &mut [u8]) -> std::io::Result<usize> {
                Err(std::io::Error::new(std::io::ErrorKind::BrokenPipe, "pipe broken"))
            }
        }
        let mut err_reader = BufReader::new(FailingReader);
        let mut err_out = Vec::new();
        assert!(copy_symbolized_lines(&mut err_reader, &mut err_out).is_err());
    }
}
