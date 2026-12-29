<!-- Copyright 2026 The Fuchsia Authors. All rights reserved. -->
<!-- Use of this source code is governed by a BSD-style license that can be -->
<!-- found in the LICENSE file. -->

# FFX Error Handling Guide

This guide covers how `ffx` library crates and subtools construct, classify, and propagate errors using `thiserror` and `fho::Error` (`//src/developer/ffx/command/error`).

## Moratorium on `anyhow`

* **Do NOT use `anyhow` (`anyhow::Error`, `anyhow::Result`, `anyhow!`, `bail!`, `Context`) in new or refactored `ffx` code**, whether in subtools or library crates.
* **Why**: `anyhow` erases error types, prevents callers from programmatically matching on failure modes, and obscures the critical distinction between actionable user errors and internal tool bugs. When touching existing code that uses `anyhow`, migrate it to typed errors (`thiserror`) or `fho::Result` (`ffx_command_error::Result`) as appropriate.
* **What to use instead**:
  * **In library crates (`//src/developer/ffx/lib/*`)**: Define strongly-typed domain error enums using `#[derive(thiserror::Error, Debug)]`.
  * **In subtools (`//src/developer/ffx/tools/*`)**: Use `fho::Result<T>` and `fho::Error` (`ffx_command_error::Error`), converting library errors at the subtool boundary via `From` or `fho::FfxContext`.

## User Errors vs. Internal Bugs

`ffx` distinguishes between **Actionable User Errors** and **Unexpected Internal Bugs** via `fho::Error` (`ffx_command_error::Error`):

1. **User Errors (`Error::User`)**: Printed cleanly to `stderr` without stack traces. Use for bad CLI arguments, missing files, target unreachability, or anything the user can act on.
2. **Internal Bugs (`Error::Unexpected`)**: Prints a `BUG: An internal command error occurred.` banner with full error chain diagnostics and instructs the user where to file a bug.

## Best Practices for Error Propagation

* **Use `fho::FfxContext` instead of legacy `ffx_error!` / `ffx_bail!` or `anyhow` macros**:
  * Attach user-facing context with `.user_message("...")` or `.with_user_message(|| format!(...))`:

    ```rust
    let contents = std::fs::read_to_string(&path)
        .with_user_message(|| format!("Unable to read manifest at '{}'", path.display()))?;
    ```

  * Mark internal invariant failures with `.bug()` or `.bug_context("...")`:

    ```rust
    let parsed = parse_internal_state().bug_context("Internal state corrupted")?;
    ```

  * For early returns or standalone errors, use `fho::return_user_error!(...)`, `fho::user_error!(...)`, `fho::return_bug!(...)`, or `fho::bug!(...)`.
* **Actionable Error Messages**: State *what* failed first, followed by *how* the user can resolve it (e.g., `"Target connection failed. Run 'ffx target list' or 'ffx doctor' to verify device state."`).
* **Sanitize Untrusted Data in Error Chains**: `fho::Error`'s `Debug` delegates to `Display` without escaping, and `fho::Error`'s error-chain printers emit `Error::source()` directly. Escape untrusted strings at the origin or use a manual `From` impl omitting unescaped `source()`. See [terminal_output_security.md](terminal_output_security.md).
