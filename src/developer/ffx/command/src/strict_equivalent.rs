// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

use crate::MachineFormat;
use crate::ffx::FfxCommandLine;
use ffx_config::EnvironmentContext;
use std::fmt::Write;
use std::path::PathBuf;

/// Constructed strict-equivalent command line for a non-strict `ffx` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct StrictEquivalentCommand {
    /// Shell-quoted `ffx --strict ...` command line.
    pub(crate) command: String,
}

impl StrictEquivalentCommand {
    /// Formats the single `info`-level log line with a stable, grep-friendly prefix.
    pub(crate) fn format_log_line(&self) -> String {
        format!("Strict equivalent: {}", self.command)
    }
}

/// Builds a runnable `ffx --strict ...` equivalent command line from a non-strict invocation's
/// parsed CLI flags and `context`.
///
/// Returns `None` when already running under `--strict`.
pub(crate) fn build_strict_command(
    cmd: &FfxCommandLine,
    context: &EnvironmentContext,
) -> Option<StrictEquivalentCommand> {
    build_strict_command_with_log_file(cmd, context, ffx_config::logging::active_log_file())
}

fn build_strict_command_with_log_file(
    cmd: &FfxCommandLine,
    context: &EnvironmentContext,
    active_log_file: Option<PathBuf>,
) -> Option<StrictEquivalentCommand> {
    if cmd.global.strict || context.is_strict() {
        return None;
    }

    let mut tokens: Vec<String> = vec!["ffx".to_string(), "--strict".to_string()];

    let machine = match cmd.global.machine {
        Some(MachineFormat::Json) => "json",
        Some(MachineFormat::JsonPretty) => "json-pretty",
        Some(MachineFormat::Raw) | None => "raw",
    };
    tokens.push("--machine".to_string());
    tokens.push(machine.to_string());

    if cmd.global.verbose {
        tokens.push("-v".to_string());
    }
    if let Some(level) = &cmd.global.log_level {
        tokens.push("-l".to_string());
        tokens.push(level.clone());
    }
    if let Some(timeout) = cmd.global.timeout {
        tokens.push("--timeout".to_string());
        tokens.push(timeout.to_string());
    }
    if let Some(stamp) = &cmd.global.stamp {
        tokens.push("--stamp".to_string());
        tokens.push(stamp.clone());
    }

    let mut log_disabled =
        !context.get_unrecorded::<bool, _>(ffx_config::logging::LOG_ENABLED).unwrap_or(false);
    if !log_disabled {
        if let Some(raw_dest) = cmd
            .global
            .log_destination
            .as_ref()
            .and_then(ffx_config::logging::LogDestination::to_cli_arg)
        {
            tokens.push("-o".to_string());
            tokens.push(raw_dest);
        } else {
            let log_path = active_log_file.or_else(|| {
                context
                    .get_unrecorded::<PathBuf, _>(ffx_config::logging::LOG_DIR)
                    .ok()
                    .map(|dir| dir.join(ffx_config::logging::LOG_FILENAME))
            });
            if let Some(path) = log_path {
                tokens.push("-o".to_string());
                tokens.push(path.to_string_lossy().into_owned());
            } else {
                log_disabled = true;
            }
        }
    }
    if log_disabled {
        tokens.push("-c".to_string());
        tokens.push(format!("{}=false", ffx_config::logging::LOG_ENABLED));
    }

    tokens.extend(cmd.global.subcommand.iter().cloned());

    let command = tokens.iter().map(|t| shell_quote(t)).collect::<Vec<_>>().join(" ");
    Some(StrictEquivalentCommand { command })
}

fn shell_quote(token: &str) -> String {
    if token.is_empty() {
        return "''".to_string();
    }
    let is_safe_unquoted = !token.starts_with('=')
        && token.bytes().all(|b| {
            b.is_ascii_alphanumeric()
                || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b'@' | b'+' | b'=' | b',' | b'%')
        });
    if is_safe_unquoted {
        return token.to_string();
    }
    if safe_string::contains_term_unsafe_characters(token) {
        let mut out = String::with_capacity(token.len() + 4);
        out.push_str("$'");
        for ch in token.chars() {
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("\\'"),
                c if safe_string::is_term_unsafe_character(c) => {
                    let mut buf = [0u8; 4];
                    for b in c.encode_utf8(&mut buf).as_bytes() {
                        let _ = write!(&mut out, "\\x{b:02x}");
                    }
                }
                c => out.push(c),
            }
        }
        out.push('\'');
        return out;
    }
    let mut out = String::with_capacity(token.len() + 2);
    out.push('\'');
    for ch in token.chars() {
        if ch == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ffx::{TargetNeed, check_strict_constraints};
    use ffx_config::environment::ExecutableKind;
    use std::collections::HashMap;
    use tempfile::tempdir;

    // Minimal POSIX single-quote / backslash-escape tokenizer for round-trip parsing checks.
    fn split_posix_args(cmd: &str) -> Vec<String> {
        let mut args = Vec::new();
        let mut current = String::new();
        let mut in_token = false;
        let mut chars = cmd.chars().peekable();
        while let Some(c) = chars.next() {
            match c {
                ' ' | '\t' if !in_token => {}
                ' ' | '\t' => {
                    args.push(std::mem::take(&mut current));
                    in_token = false;
                }
                '\\' => {
                    let next = chars.next().expect("dangling backslash in shell-quoted command");
                    in_token = true;
                    current.push(next);
                }
                '\'' => {
                    in_token = true;
                    let mut closed = false;
                    for sc in chars.by_ref() {
                        if sc == '\'' {
                            closed = true;
                            break;
                        }
                        current.push(sc);
                    }
                    assert!(closed, "unclosed single quote in shell-quoted command: {cmd}");
                }
                _ => {
                    in_token = true;
                    current.push(c);
                }
            }
        }
        if in_token {
            args.push(current);
        }
        args
    }

    #[fuchsia::test]
    fn test_build_strict_command_skips_when_already_strict() {
        let cmd = FfxCommandLine::new(
            None,
            &["ffx", "--strict", "--machine", "raw", "-o", "/dev/null", "target", "list"],
        )
        .unwrap();
        let ctx = cmd.global.load_context(ExecutableKind::Test).unwrap();
        assert!(build_strict_command(&cmd, &ctx).is_none());
    }

    #[fuchsia::test]
    fn test_build_strict_command_prefix_flag_translation_and_quoting() {
        let isolate_dir = tempdir().unwrap();
        let env_file = isolate_dir.path().join("env.json");
        let stamp_file = isolate_dir.path().join("stamp.txt");
        let log_file = isolate_dir.path().join("custom.log");
        let domain_root = tempdir().unwrap();
        std::fs::write(domain_root.path().join("fuchsia_env.toml"), b"[fuchsia]\n").unwrap();
        let env_root_str =
            domain_root.path().join("fuchsia_env.toml").to_string_lossy().to_string();

        // Lead with `ffx` even when invoked via `FFX_WRAPPER_INVOKE="fx ffx"` or `ffx-component`.
        for (wrapper, argv0) in [(Some("fx ffx"), "ffx"), (None, "/path/to/ffx-component")] {
            let args = vec![
                argv0.to_string(),
                "--isolate-dir".to_string(),
                isolate_dir.path().to_string_lossy().to_string(),
                "--env".to_string(),
                env_file.to_string_lossy().to_string(),
                "--env-root".to_string(),
                env_root_str.clone(),
                "--no-environment".to_string(),
                "--direct".to_string(),
                "-v".to_string(),
                "-l".to_string(),
                "debug".to_string(),
                "--timeout".to_string(),
                "5.5".to_string(),
                "--stamp".to_string(),
                stamp_file.to_string_lossy().to_string(),
                "-o".to_string(),
                log_file.to_string_lossy().to_string(),
                "echo".to_string(),
                "hello world".to_string(),
                "it's".to_string(),
                String::new(),
            ];
            let cmd = FfxCommandLine::new(wrapper, &args).unwrap();
            let ctx =
                cmd.global.load_context_with_env(ExecutableKind::Test, HashMap::new()).unwrap();

            let strict =
                build_strict_command_with_log_file(&cmd, &ctx, None).expect("build strict command");
            let parsed_argv = split_posix_args(&strict.command);
            assert_eq!(parsed_argv[0], "ffx");
            assert!(parsed_argv.contains(&"--strict".to_string()));
            for forbidden in [
                "fx ffx",
                "ffx-component",
                "--isolate-dir",
                "--env",
                "--env-root",
                "--no-environment",
                "--direct",
                "File:",
            ] {
                assert!(
                    !strict.command.contains(forbidden),
                    "unexpected {forbidden} in {}",
                    strict.command
                );
            }
            for expected in [
                "--machine raw",
                " -v ",
                "-l debug",
                "--timeout 5.5",
                &format!("--stamp {}", stamp_file.display()),
                &format!("-o {}", log_file.display()),
            ] {
                assert!(
                    strict.command.contains(expected),
                    "missing {expected} in {}",
                    strict.command
                );
            }
            assert!(strict.command.ends_with("echo 'hello world' 'it'\\''s' ''"));
            assert!(strict.format_log_line().starts_with("Strict equivalent: ffx --strict "));

            // Round-trip: parse emitted command and verify exact fields and strict constraints.
            let rt_cmd = FfxCommandLine::new(None, &parsed_argv).expect("round-trip parse");
            assert!(rt_cmd.global.strict);
            assert_eq!(rt_cmd.global.machine, Some(MachineFormat::Raw));
            assert!(rt_cmd.global.verbose);
            assert_eq!(rt_cmd.global.log_level.as_deref(), Some("debug"));
            assert_eq!(rt_cmd.global.timeout, Some(5.5));
            assert_eq!(rt_cmd.global.stamp.as_deref(), Some(stamp_file.to_string_lossy().as_ref()));
            assert_eq!(
                rt_cmd.global.log_destination,
                Some(ffx_config::logging::LogDestination::File(log_file.clone()))
            );
            assert_eq!(rt_cmd.global.subcommand, vec!["echo", "hello world", "it's", ""]);
            let rt_ctx =
                rt_cmd.global.load_context(ExecutableKind::Test).expect("round-trip strict ctx");
            check_strict_constraints(&rt_cmd.global, Some(&rt_ctx), TargetNeed::None).unwrap();
        }
        assert_eq!(shell_quote("key=value"), "key=value");
        assert_eq!(shell_quote("=zsh-cmd"), "'=zsh-cmd'");
        assert_eq!(shell_quote("line1\nline2\t'q'"), r#"$'line1\nline2\t\'q\''"#);
        assert_eq!(shell_quote("\x1b[31mred\x7f"), r#"$'\x1b[31mred\x7f'"#);
        assert_eq!(shell_quote("a\u{009b}b\u{202e}c"), r#"$'a\xc2\x9bb\xe2\x80\xaec'"#);
        assert!(!safe_string::contains_term_unsafe_characters(&shell_quote(
            "caf\u{00e9}\u{202e}\x1b[31m\r\n\x7f\u{009b}"
        )));
        assert_eq!(shell_quote("caf\u{00e9}"), "'caf\u{00e9}'");
    }

    #[fuchsia::test]
    fn test_build_strict_command_log_output_and_machine_modes() {
        let log_dir = tempdir().unwrap();

        // 1. Custom active log file (from subtool `log_basename()`) + explicit `--machine json`.
        let env = ffx_config::test_env()
            .runtime_config(ffx_config::logging::LOG_DIR, log_dir.path().to_str().unwrap())
            .build()
            .unwrap();
        let custom_log = log_dir.path().join("repo_devhost.log");
        let cmd =
            FfxCommandLine::new(None, &["ffx", "--machine", "json", "repo", "start"]).unwrap();
        let strict =
            build_strict_command_with_log_file(&cmd, &env.context, Some(custom_log.clone()))
                .unwrap();
        assert!(strict.command.contains("--machine json "));
        assert!(strict.command.contains(&format!("-o {}", custom_log.display())));

        // 2. Fallback to `<log.dir>/ffx.log` when active_log_file is None, plus `json-pretty`.
        let cmd2 =
            FfxCommandLine::new(None, &["ffx", "--machine", "json-pretty", "target", "list"])
                .unwrap();
        let strict2 = build_strict_command_with_log_file(&cmd2, &env.context, None).unwrap();
        assert!(
            strict2.command.contains(&format!("-o {}", log_dir.path().join("ffx.log").display()))
        );
        assert!(strict2.command.contains("--machine json-pretty "));

        // 3. Explicit `stdout` and `stderr` log destinations pass through as `-o stdout`/`-o stderr`.
        for dest in ["stdout", "stderr"] {
            let cmd_stdio =
                FfxCommandLine::new(None, &["ffx", "-o", dest, "target", "list"]).unwrap();
            let strict_stdio =
                build_strict_command_with_log_file(&cmd_stdio, &env.context, None).unwrap();
            assert!(
                strict_stdio.command.contains(&format!("-o {dest} ")),
                "missing -o {dest} in {}",
                strict_stdio.command
            );
            let rt_argv = split_posix_args(&strict_stdio.command);
            let rt_cmd = FfxCommandLine::new(None, &rt_argv).unwrap();
            let rt_ctx = rt_cmd.global.load_context(ExecutableKind::Test).unwrap();
            check_strict_constraints(&rt_cmd.global, Some(&rt_ctx), TargetNeed::None).unwrap();
        }

        // 4. Internal destinations (`Global`, `TestWriter`) fall back to active_log_file / log.dir.
        for internal in [
            ffx_config::logging::LogDestination::Global,
            ffx_config::logging::LogDestination::TestWriter,
        ] {
            let mut cmd_internal = FfxCommandLine::new(None, &["ffx", "target", "list"]).unwrap();
            cmd_internal.global.log_destination = Some(internal);
            let strict_internal = build_strict_command_with_log_file(
                &cmd_internal,
                &env.context,
                Some(custom_log.clone()),
            )
            .unwrap();
            assert!(
                strict_internal.command.contains(&format!("-o {}", custom_log.display())),
                "internal destination should fall back to active_log_file: {}",
                strict_internal.command
            );
            let rt_argv = split_posix_args(&strict_internal.command);
            let rt_cmd = FfxCommandLine::new(None, &rt_argv).unwrap();
            let rt_ctx = rt_cmd.global.load_context(ExecutableKind::Test).unwrap();
            check_strict_constraints(&rt_cmd.global, Some(&rt_ctx), TargetNeed::None).unwrap();
        }

        // 5. Logging enabled with neither active_log_file nor `log.dir` disables logging.
        let env_no_dir = ffx_config::EnvironmentContext::no_context(
            ExecutableKind::Test,
            ffx_config::ConfigMap::new(),
            None,
            true,
        )
        .unwrap();
        let cmd_no_dir = FfxCommandLine::new(None, &["ffx", "target", "list"]).unwrap();
        let strict_no_dir =
            build_strict_command_with_log_file(&cmd_no_dir, &env_no_dir, None).unwrap();
        assert!(!strict_no_dir.command.contains(" -o "));
        assert!(strict_no_dir.command.contains("-c log.enabled=false"));
        let rt_argv = split_posix_args(&strict_no_dir.command);
        let rt_cmd = FfxCommandLine::new(None, &rt_argv).unwrap();
        let rt_ctx = rt_cmd.global.load_context(ExecutableKind::Test).unwrap();
        check_strict_constraints(&rt_cmd.global, Some(&rt_ctx), TargetNeed::None).unwrap();

        // 6. Logging disabled omits `-o` and emits `-c log.enabled=false`.
        let env3 = ffx_config::test_env()
            .runtime_config(ffx_config::logging::LOG_ENABLED, false)
            .build()
            .unwrap();
        let cmd3 = FfxCommandLine::new(None, &["ffx", "-o", "/tmp/ignored.log", "target", "list"])
            .unwrap();
        let strict3 = build_strict_command_with_log_file(&cmd3, &env3.context, None).unwrap();
        assert!(!strict3.command.contains(" -o "));
        assert!(strict3.command.contains("-c log.enabled=false"));
        let rt_argv = split_posix_args(&strict3.command);
        let rt_cmd = FfxCommandLine::new(None, &rt_argv).unwrap();
        let rt_ctx = rt_cmd.global.load_context(ExecutableKind::Test).unwrap();
        check_strict_constraints(&rt_cmd.global, Some(&rt_ctx), TargetNeed::None).unwrap();
    }
}
