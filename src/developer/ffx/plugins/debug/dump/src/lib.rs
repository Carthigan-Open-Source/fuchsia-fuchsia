// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use fdomain_client::fidl::Proxy;
use fdomain_fuchsia_debugger as fdebugger;
use ffx_debug_dump_args::DumpCommand;
use ffx_writer::SimpleWriter;
use fho::{FfxContext as _, FfxMain, FfxTool, user_error};
use futures::io::AsyncReadExt as _;
use moniker::Moniker;
use std::io::{BufWriter, Write as _};
use std::path::{Path, PathBuf};
use target_holders::moniker;
use zx_status::Status;

const DUMP_STREAM_BUFFER_SIZE: usize = 64 * 1024;
const MAX_FILENAME_BYTES: usize = 255;
const DEFAULT_OUTPUT_PREFIX: &str = "core.";
const DEFAULT_OUTPUT_SUFFIX: &str = ".zst";
const MAX_SANITIZED_TARGET_LEN: usize =
    MAX_FILENAME_BYTES - DEFAULT_OUTPUT_PREFIX.len() - DEFAULT_OUTPUT_SUFFIX.len();

#[derive(FfxTool)]
pub struct DumpTool {
    #[command]
    cmd: DumpCommand,
    #[with(moniker("/core/debugger"))]
    launcher_proxy: fdebugger::LauncherProxy,
}

fho::embedded_plugin!(DumpTool);

impl FfxMain for DumpTool {
    type Writer = SimpleWriter;
    type Error = ::fho::Error;

    async fn main(self, mut writer: Self::Writer) -> fho::Result<()> {
        let target_label = self.cmd.target.trim().to_string();
        let dump_target = parse_target(&target_label)?;

        let cwd = std::env::current_dir().ok();
        let (output, parent_dir) =
            resolve_output_path(self.cmd.output.as_deref(), &dump_target, cwd.as_deref())?;

        // Launch the agent before creating a staging file so launch failures
        // leave the filesystem untouched.
        let agent_proxy = launch_agent(&self.launcher_proxy).await?;

        let temp_file = tempfile::NamedTempFile::new_in(&parent_dir).with_user_message(|| {
            format!("Failed to create staging file in {}", parent_dir.display())
        })?;
        // Keep `NamedTempFile` owned on the async task so any error from
        // `try_join!` unlinks the staging file synchronously before exit, even
        // if an `unblock` write closure is still finishing on a blocking thread.
        let write_file =
            temp_file.as_file().try_clone().user_message("Failed to clone staging file handle")?;

        // Run DebugAgent.Dump concurrently with draining the socket into the
        // staging file, and persist it to `output` only after both succeed so a
        // failed dump never truncates or deletes a pre-existing file.
        let (socket_rx, socket_tx) = self.launcher_proxy.domain().create_stream_socket();
        let dump_fidl = async {
            agent_proxy
                .dump(&dump_target, &fdebugger::DumpOptions::default(), socket_tx)
                .await
                .with_user_message(|| {
                    format!("FIDL error calling DebugAgent.Dump({target_label})")
                })?
                .map_err(|err| user_error!("{}", format_dump_error(&target_label, err)))
        };
        let drain_socket = drain_to_file(socket_rx, write_file, &target_label);

        let ((), ()) = futures::try_join!(dump_fidl, drain_socket)?;
        temp_file
            .persist(&output)
            .with_user_message(|| format!("Failed to save dump to {}", output.display()))?;

        writeln!(writer, "Core dump of {target_label} written to {}", output.display())?;
        writeln!(writer, "Load it with `zxdb --core {}`.", output.display())?;
        Ok(())
    }
}

/// Starts a new debug_agent through Launcher.Launch with default options.
async fn launch_agent(
    launcher_proxy: &fdebugger::LauncherProxy,
) -> fho::Result<fdebugger::DebugAgentProxy> {
    let (agent_proxy, agent_server) =
        launcher_proxy.domain().create_proxy::<fdebugger::DebugAgentMarker>();
    launcher_proxy
        .launch(agent_server, &fdebugger::LaunchOptions::default())
        .await
        .user_message("FIDL error calling Launcher.Launch")?
        .map_err(|raw| user_error!("Launcher.Launch failed: {}", Status::err_from_raw(raw)))?;
    Ok(agent_proxy)
}

/// Formats a `DebugAgent.Dump` error into an actionable user message.
fn format_dump_error(target_label: &str, err: fdebugger::DumpError) -> String {
    match err {
        fdebugger::DumpError::NotFound => {
            format!("No running process or job matched '{target_label}'.")
        }
        fdebugger::DumpError::AmbiguousTarget => format!(
            "Target '{target_label}' matched multiple running tasks. \
             Specify a koid or an exact '/'-prefixed moniker."
        ),
        fdebugger::DumpError::InvalidArgs => {
            format!("Target '{target_label}' was rejected by debug_agent as invalid.")
        }
        fdebugger::DumpError::BadHandle => format!(
            "Failed to obtain a kernel handle for '{target_label}'. \
             The process or job may have exited."
        ),
        fdebugger::DumpError::BadState => format!(
            "debug_agent is not in a state to dump '{target_label}'. \
             Check `ffx log` for target-side details."
        ),
        fdebugger::DumpError::NotSupported => {
            "Dump collection is not supported by the target debug_agent \
             (the target build may be too old)."
                .to_string()
        }
        fdebugger::DumpError::InternalError => format!(
            "Internal error in debug_agent while dumping '{target_label}'. \
             Check `ffx log` for target-side details."
        ),
        fdebugger::DumpErrorUnknown!() => {
            format!("Failed to dump '{target_label}': unknown error ({err:?}).")
        }
    }
}

/// Streams every byte from `socket_rx` into `file`, offloading disk writes
/// so the single-threaded executor stays responsive to FIDL traffic.
async fn drain_to_file(
    socket_rx: fdomain_client::Socket,
    file: std::fs::File,
    target_label: &str,
) -> fho::Result<()> {
    let (mut reader, _writer) = socket_rx
        .stream()
        .with_user_message(|| format!("Failed to start dump stream for {target_label}"))?;
    let mut writer = BufWriter::with_capacity(DUMP_STREAM_BUFFER_SIZE, file);
    let mut buf = vec![0u8; DUMP_STREAM_BUFFER_SIZE];
    loop {
        let n = reader
            .read(&mut buf)
            .await
            .with_user_message(|| format!("Error reading dump stream for {target_label}"))?;
        if n == 0 {
            break;
        }
        (writer, buf) = fuchsia_async::unblock(move || -> std::io::Result<_> {
            writer.write_all(&buf[..n])?;
            Ok((writer, buf))
        })
        .await
        .user_message("Failed to write dump staging file")?;
    }
    fuchsia_async::unblock(move || -> std::io::Result<()> {
        writer.flush()?;
        Ok(())
    })
    .await
    .user_message("Failed to flush dump staging file")?;
    Ok(())
}

/// Parses the positional target argument into a `DumpTarget`.
/// Pure decimal or 0x-prefixed hex digits parse as a `DumpTarget::Koid`.
/// Everything else is a component `DumpTarget::Filter` that resolves to the component's job.
fn parse_target(target: &str) -> fho::Result<fdebugger::DumpTarget> {
    let target = target.trim();
    if target.is_empty() {
        return Err(user_error!("A koid, component moniker or component URL is required."));
    }
    let parsed_koid =
        if let Some(hex) = target.strip_prefix("0x").or_else(|| target.strip_prefix("0X")) {
            if !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                Some(
                    u64::from_str_radix(hex, 16)
                        .map_err(|_| user_error!("Koid {target:?} overflows u64."))?,
                )
            } else {
                None
            }
        } else if target.bytes().all(|b| b.is_ascii_digit()) {
            Some(target.parse::<u64>().map_err(|_| user_error!("Koid {target:?} overflows u64."))?)
        } else {
            None
        };
    match parsed_koid {
        Some(0) => Err(user_error!("Koid 0 is not a valid process or job.")),
        Some(koid) => Ok(fdebugger::DumpTarget::Koid(koid)),
        None => {
            let (pattern, filter_type) = if target.contains("://") {
                (target.to_string(), fdebugger::FilterType::Url)
            } else {
                let is_exact = target.starts_with('/') || target.starts_with("./");
                let moniker = Moniker::parse_str(target)
                    .with_user_message(|| format!("Invalid target moniker {target:?}"))?;
                if moniker.is_root() {
                    return Err(user_error!(
                        "A koid, component moniker or component URL is required."
                    ));
                }
                let filter_type = if is_exact {
                    fdebugger::FilterType::Moniker
                } else {
                    fdebugger::FilterType::MonikerSuffix
                };
                (moniker.to_string(), filter_type)
            };
            // Component filters (moniker or URL) identify a component instance.
            // `job_only: true` resolves the filter to the component's top-level
            // job rather than enumerating individual processes under it.
            Ok(fdebugger::DumpTarget::Filter(fdebugger::Filter {
                pattern,
                type_: filter_type,
                options: fdebugger::FilterOptions { job_only: Some(true), ..Default::default() },
            }))
        }
    }
}

/// Validates and resolves the output file path and its staging parent directory.
fn resolve_output_path(
    explicit: Option<&str>,
    target: &fdebugger::DumpTarget,
    cwd: Option<&Path>,
) -> fho::Result<(PathBuf, PathBuf)> {
    let raw_output = match explicit {
        Some(path) => {
            if path.is_empty() {
                return Err(user_error!("Output path must not be empty."));
            }
            let p = Path::new(path);
            if path.ends_with(std::path::MAIN_SEPARATOR) || p.file_name().is_none() {
                return Err(user_error!(
                    "Output path '{path}' must be a file path, not a directory."
                ));
            }
            p.to_path_buf()
        }
        None => output_path(None, target),
    };
    let output = cwd.map(|dir| dir.join(&raw_output)).unwrap_or(raw_output);
    if output.is_dir() {
        return Err(user_error!(
            "Output path '{}' is a directory; specify a file path.",
            output.display()
        ));
    }
    if let Some(name) = output.file_name()
        && name.as_encoded_bytes().len() > MAX_FILENAME_BYTES
    {
        return Err(user_error!(
            "Output filename '{}' exceeds {MAX_FILENAME_BYTES} bytes.",
            name.to_string_lossy()
        ));
    }
    let parent_dir = match output.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent.to_path_buf(),
        _ => PathBuf::from("."),
    };
    Ok((output, parent_dir))
}

/// The output path: the explicit one, or `core.<target>.zst` in the current directory.
fn output_path(explicit: Option<&str>, target: &fdebugger::DumpTarget) -> PathBuf {
    match explicit {
        Some(path) => PathBuf::from(path),
        None => match target {
            fdebugger::DumpTarget::Koid(koid) => {
                PathBuf::from(format!("{DEFAULT_OUTPUT_PREFIX}{koid}{DEFAULT_OUTPUT_SUFFIX}"))
            }
            fdebugger::DumpTarget::Filter(filter) => {
                let sanitized: String = filter
                    .pattern
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .take(MAX_SANITIZED_TARGET_LEN)
                    .collect();
                PathBuf::from(format!("{DEFAULT_OUTPUT_PREFIX}{sanitized}{DEFAULT_OUTPUT_SUFFIX}"))
            }
            fdebugger::DumpTargetUnknown!() => PathBuf::from("core.dump.zst"),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job_filter(pattern: &str, type_: fdebugger::FilterType) -> fdebugger::DumpTarget {
        fdebugger::DumpTarget::Filter(fdebugger::Filter {
            pattern: pattern.to_string(),
            type_,
            options: fdebugger::FilterOptions { job_only: Some(true), ..Default::default() },
        })
    }

    #[fuchsia::test]
    fn parse_target_koids() {
        assert_eq!(parse_target("1234").unwrap(), fdebugger::DumpTarget::Koid(1234));
        assert_eq!(parse_target(" 1234 ").unwrap(), fdebugger::DumpTarget::Koid(1234));
        assert_eq!(parse_target("0x4d2").unwrap(), fdebugger::DumpTarget::Koid(1234));
        assert_eq!(parse_target("0X4D2").unwrap(), fdebugger::DumpTarget::Koid(1234));
        assert_eq!(
            parse_target("18446744073709551615").unwrap(),
            fdebugger::DumpTarget::Koid(18446744073709551615)
        );
    }

    #[fuchsia::test]
    fn parse_target_components() {
        assert_eq!(
            parse_target("/core/ffx-laboratory:foo").unwrap(),
            job_filter("core/ffx-laboratory:foo", fdebugger::FilterType::Moniker)
        );
        assert_eq!(
            parse_target("core/foo").unwrap(),
            job_filter("core/foo", fdebugger::FilterType::MonikerSuffix)
        );
        assert_eq!(
            parse_target("fuchsia-pkg://fuchsia.com/p#meta/c.cm").unwrap(),
            job_filter("fuchsia-pkg://fuchsia.com/p#meta/c.cm", fdebugger::FilterType::Url)
        );
        assert_eq!(
            parse_target("12ab").unwrap(),
            job_filter("12ab", fdebugger::FilterType::MonikerSuffix)
        );
        assert_eq!(
            parse_target("0xzz").unwrap(),
            job_filter("0xzz", fdebugger::FilterType::MonikerSuffix)
        );
    }

    #[fuchsia::test]
    fn parse_target_rejects_invalid_and_overflow() {
        assert!(parse_target("").is_err());
        assert!(parse_target("   ").is_err());
        assert!(parse_target("0").is_err());
        assert!(parse_target("0x0").is_err());
        assert!(parse_target("+1234").is_err());
        assert!(parse_target("0x+1234").is_err());
        assert!(parse_target("18446744073709551616").is_err());
        assert!(parse_target("0x10000000000000000").is_err());
        assert!(parse_target("/").is_err());
        assert!(parse_target(".").is_err());
        assert!(parse_target("./").is_err());
        assert!(parse_target("core//foo").is_err());
    }

    #[fuchsia::test]
    fn default_output_names() {
        assert_eq!(
            output_path(None, &fdebugger::DumpTarget::Koid(1234)),
            PathBuf::from("core.1234.zst")
        );
        assert_eq!(
            output_path(None, &parse_target("/core/ffx-laboratory:foo").unwrap()),
            PathBuf::from("core.core_ffx-laboratory_foo.zst")
        );
        assert_eq!(
            output_path(Some("/tmp/x.bin"), &fdebugger::DumpTarget::Koid(1234)),
            PathBuf::from("/tmp/x.bin")
        );
        let long_pattern = format!("core/{}", "a".repeat(300));
        let long_out =
            output_path(None, &job_filter(&long_pattern, fdebugger::FilterType::Moniker));
        let long_name = long_out.file_name().unwrap().to_str().unwrap();
        assert_eq!(long_name.len(), MAX_FILENAME_BYTES);
        assert!(long_name.starts_with(DEFAULT_OUTPUT_PREFIX));
        assert!(long_name.ends_with(DEFAULT_OUTPUT_SUFFIX));
    }

    #[fuchsia::test]
    fn resolve_output_path_validates_and_handles_missing_cwd() {
        let target = fdebugger::DumpTarget::Koid(1234);
        let dir = tempfile::tempdir().unwrap();

        assert!(resolve_output_path(Some(""), &target, Some(dir.path())).is_err());
        assert!(resolve_output_path(Some("."), &target, Some(dir.path())).is_err());
        assert!(resolve_output_path(Some("/"), &target, Some(dir.path())).is_err());
        assert!(resolve_output_path(Some("subdir/"), &target, Some(dir.path())).is_err());
        assert!(
            resolve_output_path(Some(dir.path().to_str().unwrap()), &target, Some(dir.path()))
                .is_err()
        );
        let too_long = "x".repeat(MAX_FILENAME_BYTES + 1);
        assert!(resolve_output_path(Some(&too_long), &target, Some(dir.path())).is_err());

        // Bare filename when current_dir() is unavailable must resolve parent_dir to ".".
        let (out, parent) = resolve_output_path(None, &target, None).unwrap();
        assert_eq!(out, PathBuf::from("core.1234.zst"));
        assert_eq!(parent, PathBuf::from("."));
    }

    #[fuchsia::test]
    fn format_dump_error_messages() {
        assert!(
            format_dump_error("foo", fdebugger::DumpError::NotFound).contains("No running process")
        );
        assert!(
            format_dump_error("foo", fdebugger::DumpError::AmbiguousTarget)
                .contains("'/'-prefixed moniker")
        );
        assert!(format_dump_error("foo", fdebugger::DumpError::InvalidArgs).contains("invalid"));
        assert!(
            format_dump_error("foo", fdebugger::DumpError::BadHandle).contains("kernel handle")
        );
        assert!(format_dump_error("foo", fdebugger::DumpError::BadState).contains("ffx log"));
        assert!(
            format_dump_error("foo", fdebugger::DumpError::NotSupported).contains("not supported")
        );
        assert!(format_dump_error("foo", fdebugger::DumpError::InternalError).contains("ffx log"));
    }

    #[fuchsia::test]
    async fn dump_tool_rejects_invalid_output_before_launching_agent() {
        let client = fdomain_local::local_client_empty();
        let launcher_proxy = target_holders::fake_proxy(client, move |req| {
            panic!("Launcher should not be called for invalid --output: {req:?}");
        });

        let dir = tempfile::tempdir().unwrap();
        let tool = DumpTool {
            cmd: DumpCommand {
                target: "42".to_string(),
                output: Some(dir.path().to_str().unwrap().to_string()),
            },
            launcher_proxy,
        };
        let buffers = ffx_writer::TestBuffers::default();
        let writer = SimpleWriter::new_test(&buffers);
        assert!(tool.main(writer).await.is_err());
    }

    #[fuchsia::test]
    async fn dump_tool_streams_bytes_to_output_file() {
        use futures::StreamExt as _;
        use futures::io::AsyncWriteExt as _;

        let scope = fuchsia_async::Scope::new();
        let scope_handle = scope.to_handle();
        let client = fdomain_local::local_client_empty();
        let launcher_proxy = target_holders::fake_proxy(client, move |req| match req {
            fdebugger::LauncherRequest::Launch { agent, options, responder } => {
                assert_eq!(options, fdebugger::LaunchOptions::default());
                responder.send(Ok(())).unwrap();
                let mut stream = agent.into_stream();
                scope_handle.spawn_local(async move {
                    if let Some(Ok(fdebugger::DebugAgentRequest::Dump {
                        target,
                        options,
                        mut socket,
                        responder,
                    })) = stream.next().await
                    {
                        assert_eq!(target, fdebugger::DumpTarget::Koid(42));
                        assert_eq!(options, fdebugger::DumpOptions::default());
                        socket.write_all(b"zxdump-payload").await.unwrap();
                        drop(socket);
                        responder.send(Ok(())).unwrap();
                    }
                });
            }
            other => panic!("unexpected Launcher request: {other:?}"),
        });

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("out.zst");
        let tool = DumpTool {
            cmd: DumpCommand {
                target: "42".to_string(),
                output: Some(out_path.to_str().unwrap().to_string()),
            },
            launcher_proxy,
        };
        let buffers = ffx_writer::TestBuffers::default();
        let writer = SimpleWriter::new_test(&buffers);
        tool.main(writer).await.unwrap();
        scope.join().await;

        assert_eq!(std::fs::read(&out_path).unwrap(), b"zxdump-payload");
        assert!(buffers.into_stdout_str().contains("written to"));
    }

    #[fuchsia::test]
    async fn dump_tool_preserves_existing_file_on_dump_error() {
        use futures::StreamExt as _;

        let scope = fuchsia_async::Scope::new();
        let scope_handle = scope.to_handle();
        let client = fdomain_local::local_client_empty();
        let launcher_proxy = target_holders::fake_proxy(client, move |req| match req {
            fdebugger::LauncherRequest::Launch { agent, responder, .. } => {
                responder.send(Ok(())).unwrap();
                let mut stream = agent.into_stream();
                scope_handle.spawn_local(async move {
                    if let Some(Ok(fdebugger::DebugAgentRequest::Dump {
                        socket, responder, ..
                    })) = stream.next().await
                    {
                        drop(socket);
                        responder.send(Err(fdebugger::DumpError::NotFound)).unwrap();
                    }
                });
            }
            other => panic!("unexpected Launcher request: {other:?}"),
        });

        let dir = tempfile::tempdir().unwrap();
        let out_path = dir.path().join("existing.zst");
        std::fs::write(&out_path, b"keep-me").unwrap();
        let tool = DumpTool {
            cmd: DumpCommand {
                target: "99".to_string(),
                output: Some(out_path.to_str().unwrap().to_string()),
            },
            launcher_proxy,
        };
        let buffers = ffx_writer::TestBuffers::default();
        let writer = SimpleWriter::new_test(&buffers);
        assert!(tool.main(writer).await.is_err());
        scope.join().await;
        assert_eq!(std::fs::read(&out_path).unwrap(), b"keep-me");
        // Verify no staging temp files were left behind in the output directory.
        let entries: Vec<_> =
            std::fs::read_dir(dir.path()).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(entries, vec![std::ffi::OsString::from("existing.zst")]);
    }
}
