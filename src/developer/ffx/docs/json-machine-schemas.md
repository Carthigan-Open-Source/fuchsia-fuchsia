<!-- Copyright 2026 The Fuchsia Authors. All rights reserved. -->
<!-- Use of this source code is governed by a BSD-style license that can be -->
<!-- found in the LICENSE file. -->

# FFX Structured Output & Machine JSON Schemas

This guide covers how `ffx` subtools emit structured machine-readable JSON alongside human-readable terminal output while enforcing compile-time schema contracts.

## Overview

Never use `println!` or `eprintln!` for tool output. Always write through the `Writer` passed to `FfxMain::main`.

When creating a new subtool, prefer supporting **both** structured machine output (`ffx --machine json` / `ffx --machine json-pretty`) and human-readable terminal output:

* **Machine output** (`VerifiedMachineWriter<T>` with `schemars::JsonSchema`) lets scripts, test harnesses, IDE integrations, and automated tools consume results reliably with a compile-time schema contract.
* **Human-readable output** ensures developers running `ffx <subtool>` interactively get clear, readable text rather than empty output or raw JSON dumps.

## Default Pattern: `VerifiedMachineWriter<T>`

Define a strongly typed output struct or enum deriving `Serialize` and `schemars::JsonSchema`, implement `std::fmt::Display` with terminal escaping at the display boundary, and emit via `VerifiedMachineWriter<T>`:

```rust
use safe_string::TermSafe;
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Debug, Serialize, JsonSchema, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum ExampleOutput {
    Success { device_name: String },
    Error { message: String },
}

impl std::fmt::Display for ExampleOutput {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Success { device_name } => {
                write!(f, "Device: {}", TermSafe::display_escaped(device_name))
            }
            Self::Error { message } => {
                write!(f, "Error: {}", TermSafe::display_escaped(message))
            }
        }
    }
}

impl FfxMain for ExampleTool {
    type Writer = VerifiedMachineWriter<ExampleOutput>;

    async fn main(self, mut writer: Self::Writer) -> Result<()> {
        let name = self.proxy.get_device_name().await.user_message("Failed to query device")?;
        let output = ExampleOutput::Success { device_name: name };
        // Emits JSON when `--machine` is passed, or `Display` text in human mode:
        writer.item(&output)?;
        Ok(())
    }
}
```

## Choosing the Right `VerifiedMachineWriter` Method

* **`writer.item(&output)`**: Best when your output type implements `std::fmt::Display`. Automatically emits structured JSON in `--machine` mode and the `Display` representation in human mode.
* **`writer.machine_or(&output, human_text)` / `writer.machine_or_else(&output, || ...)`**: Emits structured JSON in `--machine` mode and the provided string/closure output in human mode without requiring `Display` on `T`.
* **Branching on `writer.is_machine()`**: When human output requires multi-line formatting, tables, or streaming progress, handle both branches explicitly:
  * Call `writer.machine(&output)?` when `writer.is_machine()` is `true`.
  * Call `writer.line(...)` or `writeln!(writer, ...)` when `writer.is_machine()` is `false`.

## Exceptions to Dual-Output

While supporting both machine and human-readable output is the default expectation for new subtools, the following categories are valid exceptions:

* **Interactive-Only / Human-Only Tools**: Subtools that launch interactive shells, TUIs, or debuggers (e.g., `ffx component explore`, `ffx debug connect`) should use `SimpleWriter` (`SimpleWriter` automatically rejects `--machine json`).
* **Stream / Filter Tools**: Subtools that continuously filter or transform byte/text streams over stdio (e.g., `ffx debug symbolize`) should use `SimpleWriter` unless each streamed record has a well-defined JSON schema.
* **Commands with No Required Human Output**: Action-only commands that succeed silently in human mode (e.g., `ffx target reboot`) should still support `--machine` for automation by calling `writer.machine(&output)?` (such as `MachineWriter<()>` or a status enum with `VerifiedMachineWriter`) without emitting human stdout on success.
* **Artifact / Extraction Tools**: Subtools whose primary responsibility is writing extracted files to disk rather than reporting state to stdout (e.g., `ffx scrutiny extract blobfs`) may use `SimpleWriter` or emit a minimal status summary.

## Output Pitfalls to Avoid

* **Never call *only* `writer.machine(&output)` for data-reporting tools**: `writer.machine()` is a no-op when `--machine` is not set. Unless the command is intentionally silent on success (like `ffx target reboot`), calling only `writer.machine()` leaves interactive CLI users with unexpected blank output.
* **Never call *only* `writer.line(...)` or `writeln!(writer, ...)` on `VerifiedMachineWriter`**: Standard `Write` and `line()` calls on `VerifiedMachineWriter` are ignored in `--machine` mode, producing empty stdout for machine consumers.
* **Do not abuse `MachineWriter<String>` or `MachineWriter<serde_json::Value>`**: If a command genuinely has no structured output use case, use `SimpleWriter`. Using `MachineWriter<String>` or `serde_json::Value` creates an untyped contract.
* **Never print unsanitized untrusted strings to human output**: Always escape control and Unicode `Bidi_Control` characters at the terminal display boundary via `safe_string` helpers while keeping `--machine` JSON structs raw. See [terminal_output_security.md](terminal_output_security.md).

## Golden Schema Verification Gates

To prevent unintentional breaking changes, automated golden checks verify both CLI flags and machine output schemas:

* **CLI flags (`ArgsInfo`)**: Verified against `//src/developer/ffx/tests/cli-goldens`.
* **Machine output schemas (`JsonSchema`)**: Verified against `//src/developer/ffx/tests/mw-goldens`.

When you modify CLI arguments or machine output types, run the golden checks via `fx build --host //src/developer/ffx/tests/cli-goldens:tests //src/developer/ffx/tests/mw-goldens:tests` and update the golden files as instructed by the build failure output (or by setting `update_goldens = true` in `args.gn`).
