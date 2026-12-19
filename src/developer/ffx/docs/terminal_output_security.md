<!-- Copyright 2026 The Fuchsia Authors. All rights reserved. -->
<!-- Use of this source code is governed by a BSD-style license that can be -->
<!-- found in the LICENSE file. -->

# FFX Terminal Output Security (`//src/developer/ffx/lib/safe_string`)

All untrusted or externally sourced strings **must** be escaped before being rendered to human-readable terminal output, `stderr` error messages, or log files. Printing raw control characters (C0 `U+0000..=U+001F`, DEL `U+007F`, and C1 `U+0080..=U+009F`) or Unicode `Bidi_Control` characters (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`) allows ANSI/CSI/OSC escape sequence injection, terminal state manipulation, bidirectional text reordering, and multi-line output forgery.

## Treat Target, Network, and External Strings as Untrusted

Assume any value not originating from a static literal can contain control or BiDi characters, including:

* **Target-reported values**: nodenames, serial numbers, process/task/VMO names, component monikers, Inspect payloads, trace provider/category names and descriptions, test case names, window/surface titles, and decoded FIDL values.
* **Network and transport data**: mDNS/DNS labels, Fastboot replies and `getvar` values, USB descriptors, remote SSH banners and `stderr`, and HTTP response bodies.
* **External metadata**: untrusted config/environment values, target specifiers, and IPv6 scope IDs echoed in diagnostics or errors.

## Standardize on `//src/developer/ffx/lib/safe_string` at the Display Boundary

Depend on `//src/developer/ffx/lib/safe_string:lib` and escape at formatting time using `safe_string`'s central helpers (see [lib/safe_string/src/lib.rs](../lib/safe_string/src/lib.rs)), which escape control and Unicode `Bidi_Control` characters via `char::escape_default` while preserving printable UTF-8 and ZWJ emoji sequences:

| Helper | Return / Behavior | When to Use |
| :--- | :--- | :--- |
| `TermSafe::display_escaped(s)` / `display_escaped_bytes(bytes)` / `display_escaped_value(val)` | Streaming `Display` adapter (zero-alloc) | Inside `std::fmt::Display`, `writeln!`, or `#[error(...)]` to stream unpadded escaped output directly to the formatter |
| `TermSafe::from_str_escaped(...)` / `from_cow_escaped(...)` | Owned `TermSafe` wrapper | Returning an owned `TermSafe` from display helpers so the type system prevents passing escaped text back to target lookup or execution APIs |
| `TermSafe::escape_cow(...)` | `Cow<'_, str>` | Callback signatures requiring `Fn(&str) -> Cow<'_, str>` with zero-copy borrowing on clean inputs |
| `safe_string::escape_json_control_chars(...)` / `EscapedJson::new(...)` | RFC 8259 `\uXXXX` escapes | Pretty-printed JSON written to a terminal |
| `safe_string::DebugEscaped::new(&val)` | Lazy `Display` adapter using `Debug` escaping | Hot `log::debug!` / `log::trace!` paths for `T: Display` whose `Display` writes raw bytes |
| `safe_string::EscapedMultiline::new(...)` / `escape_multiline(...)` / `*_with_separator(..., "\n\t")` | Preserves or indents `'\n'` | Multi-line errors where intentional line breaks must be kept and continuation lines indented |

## Keep Domain State and `--machine json` Lossless

Retain raw, unescaped strings in struct fields, `Serialize` outputs, equality checks, and target-matching/connection APIs. Escape only inside `std::fmt::Display`, `#[error(...)]`, or non-machine `writer.line(...)` branches.

## Specific Pitfalls

### Pretty-Printed JSON Written to a Terminal

`serde_json` escapes C0 (`U+0000..=U+001F`) but emits DEL (`U+007F`), C1 (`U+0080..=U+009F`), and Unicode `Bidi_Control` characters verbatim per RFC 8259. Do **not** pass JSON text through `TermSafe::from_str_escaped` (Rust's `\u{...}` syntax is invalid JSON); use `safe_string::escape_json_control_chars(...)` (or `safe_string::EscapedJson::new(...)`) to encode terminal-unsafe characters as valid RFC 8259 `\uXXXX` UTF-16 escape sequences and neutralize bare `'\r'` outside strings.

### Hot Logs (`log::debug!` / `log::trace!`)

`ffx` sets `log::max_level()` to `Trace` globally and filters lazily inside `FfxLog::log`. Inside `log::debug!` / `log::trace!`, prefer Rust `{:?}` formatting for strings (which is zero-allocation and also escapes `"` and `\` to prevent quote breakout) or `safe_string::DebugEscaped::new(&val)` formatted with `{}` (not `{:?}`) for `T: Display` types whose `Display` writes raw bytes rather than calling `TermSafe::from_str_escaped` eagerly on every packet.

### Non-Escaping `Debug` and `Error::source()` Chains

* `anyhow::Error` and `fho::Error` `Debug` delegate to `Display` without escaping, and some protocol types implement `Debug` manually without escaping (e.g., `fastboot::reply::Reply`).
* Using `thiserror`'s `#[from]` on an unescaped inner error exposes it via `Error::source()`, which `fho::Error`'s error-chain printers emit directly (bypassing the outer `Display`). Escape at the origin when possible, or use a manual `From` impl that omits the unescaped `source()`.

### Multi-Line Errors

Use `safe_string::EscapedMultiline::new(...)` (streaming) or `safe_string::escape_multiline(...)` (`Cow<'_, str>`) when preserving intentional `'\n'` breaks, or `safe_string::EscapedMultiline::with_separator(..., "\n\t")` / `safe_string::escape_multiline_with_separator(..., "\n\t")` to indent continuation lines so untrusted lines cannot forge column-0 status markers.

## Escaping Test Requirements

Include `#[fuchsia::test]` coverage with:
* C0 controls and ESC (`\x1b[31m`)
* `\r` and `\n`
* DEL (`\x7f`)
* C1 controls (`\u{009b}`)
* Unicode `Bidi_Control` characters (`\u{202e}`)

Verify that human output contains no unexpected raw terminal-unsafe characters, printable UTF-8 stays intact, and `--machine json` remains lossless.
