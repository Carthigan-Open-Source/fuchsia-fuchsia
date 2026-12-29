# `ffx` Development Guide for AI Agents

Follow these always-on invariants when writing, refactoring, or reviewing code under `//src/developer/ffx` (or external subtools depending on `fho`/`fdomain`). Read the task-specific guide before editing:

| Task | Reference |
| :--- | :--- |
| Subtool scaffold, suites (`SubtoolSuite`), FHO DI, target holders | [docs/subtools.md](docs/subtools.md) |
| Machine output, `VerifiedMachineWriter`, goldens | [docs/json-machine-schemas.md](docs/json-machine-schemas.md) |
| Error handling (`thiserror`, `fho::Error`, `FfxContext`) | [docs/error_handling.md](docs/error_handling.md) |
| Config priority levels & registered keys | [docs/configuration.md](docs/configuration.md) |
| Unit tests, fake proxies, Python helpers, E2E | [docs/testing.md](docs/testing.md) |
| Terminal output security & `safe_string` APIs | [docs/terminal_output_security.md](docs/terminal_output_security.md), [lib/safe_string/src/lib.rs](lib/safe_string/src/lib.rs) |

---

## 1. Subtool Architecture & Code Organization

* **External subtools (`tools/`) over built-ins (`plugins/`)**: Place new subtools in `//src/developer/ffx/tools/` (or the owning team's directory with `file:/src/developer/ffx/OWNERS` in `OWNERS`) using the `ffx_tool` GN template (`//src/developer/ffx/build/ffx_tool.gni`). Avoid adding new commands to legacy `//src/developer/ffx/plugins/` unless explicitly required.
* **Shared libraries in `lib/`**: Reusable domain logic, target handling, protocol wrappers, and config schemas belong in `//src/developer/ffx/lib/`.
* **Split `lib.rs` and `main.rs`**: Build each subtool as `rustc_library("lib")` (`with_unit_tests = true`, defining the `argh` `ArgsInfo`+`FromArgs` command, `#[derive(FfxTool)]`, `FfxMain`, and tests) paired with a minimal `ffx_tool` `src/main.rs` calling `fho::execute_tool!(Tool).await`.
* **Subtool suites (`SubtoolSuite`)**: For multi-subcommand tools, implement `fho::SubtoolSuite` directly on the top-level `argh` command struct (returning `fho::Subtool::new::<T>(cmd)` for leaf tools, delegating nested suites via `cmd.into_subtool()`, and running via `fho::execute_suite!(MyCommand).await`). Never use the legacy `ffx_plugin` GN template (`plugin_deps`), `#[ffx_command()]`, or `fho::embedded_plugin!` for new suites (see [docs/subtools.md](docs/subtools.md)).
* **Rust edition**: Use `edition = "2024"` in all new `BUILD.gn` targets.

---

## 2. Daemonless Architecture & FDomain

`ffx` uses a **daemonless, direct-connection architecture**.

* **No `ffx-daemon` (`DaemonProxy`)**: Never introduce dependencies on `DaemonProxy`, `fidl_fuchsia_developer_ffx::DaemonProxy`, or `daemon.*` config keys.
* **No legacy Host FIDL (`fuchsia.developer.ffx`) for target/discovery state**: Never use `fidl_fuchsia_developer_ffx::TargetInfo` or `TargetProxy`. Use native Rust types from `//src/developer/ffx/lib/discovery` (`TargetHandle`, `TargetEvent`), `//src/developer/ffx/lib/target` (`TargetInfo`, `TargetInfoQuery`), and `//src/developer/ffx/lib/mdns_discovery` (`MdnsTargetInfo`).
* **Use FDomain (`*_rust_fdomain`), not Overnet (`*_rust`)**: Target FIDL runs over FDomain (`fdomain_client`) across SSH, VSOCK, or USB. Depend on `*_rust_fdomain` targets in `BUILD.gn` and import `fdomain_fuchsia_*` in Rust.

---

## 3. FHO (`//src/developer/ffx/lib/fho`) & Target Holders

* **Strict-mode target inference**: `#[derive(FfxTool)]` infers `--target` requirements for `ffx --strict` from `TryFromEnv` / `TryFromEnvWith` fields (`None`, `Optional` for `Deferred<...>`, `Required` for target holders/connectors). Do not add redundant `#[target(None)]`; use `#[target(None | Optional | Required)]` only to override inference (e.g., manual target resolution from `EnvironmentContext`).
* **Holder selection (`//src/developer/ffx/lib/target/holders`)**:
  * **Immediate**: `#[with(moniker("..."))]`, `#[with(toolbox())]`, or `RemoteControlProxyHolder` / `NodenameHolder` / `SshAddrHolder` / `HostAddrHolder` when every invocation needs a target.
  * **Conditional / lazy**: Wrap in `fho::Deferred<T>` (or `#[with(fho::deferred(moniker("...")))]`) and `.await?` only on branches needing the target.
  * **Reboot / flash reconnection**: Use `RetryConnector<RemoteControlProxyHolder>` (`try_connect()` / `try_connect_indefinitely()`).

---

## 4. Structured Output & Writers (`//src/developer/ffx/lib/writer`)

Never use `println!` or `eprintln!`; always write through the `Writer` passed to `FfxMain::main`.

* **Default to dual output (`VerifiedMachineWriter<T>`)**: Support both `--machine json` / `json-pretty` (`T: Serialize + schemars::JsonSchema`) and human-readable text (`writer.item(&output)`, `writer.machine_or*`, or explicit `if writer.is_machine() { writer.machine(...)? } else { writer.line(...)? }`).
* **Valid exceptions**: Use `SimpleWriter` for interactive/TUI tools (e.g., `component explore`, `debug connect`), raw stream/filter tools (unless record-schema'd), or file-extraction tools. Action-only tools silent on human success (e.g., `target reboot`) must still emit `--machine` output via `writer.machine(...)`.
* **Pitfalls to avoid**:
  * Never call *only* `writer.machine(&output)` in data-reporting tools (no-op in human mode).
  * Never call *only* `writer.line(...)` / `writeln!(writer, ...)` on `VerifiedMachineWriter` (ignored in `--machine` mode).
  * Never use `MachineWriter<String>` or `MachineWriter<serde_json::Value>` (untyped contract; use `SimpleWriter` instead).
  * Never print unsanitized untrusted strings to human output (see [Section 9](#9-terminal-output-security-srcdeveloperffxlibsafe_string)).
* **Golden checks**: Changes to CLI flags (`ArgsInfo`) or machine schemas (`JsonSchema`) must update `//src/developer/ffx/tests/cli-goldens` and `//src/developer/ffx/tests/mw-goldens` respectively.

---

## 5. Error Handling (`//src/developer/ffx/command/error`)

* **Moratorium on `anyhow`**: Never use `anyhow` (`anyhow::Error`, `Result`, `anyhow!`, `bail!`, `Context`) in new or refactored `ffx` libs or subtools; migrate touched `anyhow` code to typed errors (`thiserror`) or `fho::Result`.
  * **Libraries (`lib/*`)**: Define strongly-typed enums with `#[derive(thiserror::Error, Debug)]`.
  * **Subtools (`tools/*`)**: Return `fho::Result<T>` (`ffx_command_error::Result`), converting library errors at the boundary via `From` or `fho::FfxContext`.
* **User errors vs. bugs**: `Error::User` prints cleanly to `stderr` (bad args, missing files, unreachable targets); `Error::Unexpected` prints a `BUG: An internal command error occurred.` banner with full error-chain diagnostics.
* **Propagation & messages**: Use `fho::FfxContext` (`.user_message`, `.with_user_message`, `.bug`, `.bug_context`) and `fho::{user_error!, return_user_error!, bug!, return_bug!}` instead of legacy `ffx_error!` / `ffx_bail!`. State *what* failed first, then *how* the user can resolve it.

---

## 6. Configuration (`//src/developer/ffx/config`)

* **Explicitly thread `EnvironmentContext`**: Never rely on ambient global config state when `EnvironmentContext` can be injected (`TryFromEnv`) or passed. Query via `get::<T, _>`, `get_optional::<T, _>`, `query(KEY)` (`ConfigQueryBuilder`), or `ffx_config::TryFromEnvContext`. (Priority hierarchy: `Runtime` > `User` > `Build` > `Global` > `Default`; see [docs/configuration.md](docs/configuration.md).)
* **No inline key strings**: Register shared keys in `//src/developer/ffx/config/src/keys.rs` (`ffx_config::keys::*`) or define a named module/crate `const` for subtool-local keys.
* **No magic default literals**: Never pass raw literals to `.unwrap_or(...)`; define a named `const` and/or register the default in `//src/developer/ffx/data/config.json`.
* **Support `ffx --strict`**: Do not assume user or build config files exist; check `EnvironmentContext::is_strict()` and ensure required settings resolve via CLI flags or `-c` runtime overrides.

---

## 7. Testing Guidelines

* **Always use `#[fuchsia::test]`**: Use `#[fuchsia::test]` for both sync and `async` unit tests; never use `#[fuchsia_async::run_singlethreaded(test)]`, `#[fasync::run_singlethreaded(test)]`, `#[tokio::test]`, or bare `#[test]`.
* **Confine `#[cfg(test)]` to `mod test` / `mod tests`**: Never annotate individual functions, methods, fields, imports, or `impl`s in production modules with `#[cfg(test)]`. Place test helpers inside the child `#[cfg(test)] mod test(s)` module, a crate-level `#[cfg(test)] mod test_utils`, or a `testonly = true` crate.
* **Unit-test both JSON and human output**: Use `fdomain_local::local_client_empty()`, `target_holders::fake_proxy` (or `fake_async_proxy`), and `TestBuffers` with `VerifiedMachineWriter::new_test` to verify `Some(Format::Json)` (via `verify_schema`) and `None` (human output) without an emulator.
* **Isolated config & GN wiring**: Use `ffx_config::test_init()` for config tests; add `group("tests")` (`:lib_test($host_toolchain)`) to `BUILD.gn` and wire it into the parent `tests` group. Use `//src/developer/ffx/lib/e2e_emu` (`IsolatedEmulator`) + `//src/developer/ffx/lib/isolate` for E2E tests.
* **No inline Python scripts in Rust strings**: Place Python test helpers in `test_data/<script>.py` starting with `#!/usr/bin/env python3` and `# allow-non-vendored-python`, declare them in GN `inputs`, embed with `include_str!`, write to `TempDir` (`0o755`), and pass dynamic parameters via CLI/env (full recipe in [docs/testing.md](docs/testing.md)).

---

## 8. Rust Async Trait Conventions

* **Ban `async_trait`**: Never use `#[async_trait]`, `#[async_trait(?Send)]`, or add `//third_party/rust_crates:async-trait` to `BUILD.gn` in `ffx` libs or subtools.
* **Use native `async fn` in traits** (including `FfxMain`, `TryFromEnv`, and static-dispatch traits). If dynamic dispatch (`Box<dyn Trait>`) is strictly required, return an explicit boxed future (`Pin<Box<dyn Future<...> + ...>>`, `LocalBoxFuture`, or `BoxFuture`).

---

## 9. Terminal Output Security (`//src/developer/ffx/lib/safe_string`)

* **Treat all external strings as untrusted**: Nodenames, serials, task/VMO names, monikers, Inspect/trace/test names, FIDL values, mDNS/DNS/USB/Fastboot/SSH/HTTP data, target specifiers, and IPv6 scope IDs can contain C0 (`U+0000..=U+001F`), DEL (`U+007F`), C1 (`U+0080..=U+009F`), or Unicode `Bidi_Control` (`U+061C`, `U+200E..=U+200F`, `U+202A..=U+202E`, `U+2066..=U+2069`) escape-injection sequences.
* **Escape at the display boundary only**: Depend on `//src/developer/ffx/lib/safe_string:lib`. Keep domain structs, target matching, and `--machine json` outputs raw/lossless; escape inside `Display`, `#[error(...)]`, or non-machine `writer` paths via `TermSafe::display_escaped*` (streaming, zero-alloc), `TermSafe::from_str_escaped` / `from_cow_escaped` (owned), or `TermSafe::escape_cow`.
* **Critical pitfalls**:
  * **Pretty-printed JSON to terminal**: `serde_json` emits DEL, C1, and `Bidi_Control` verbatim. Never pass JSON through `TermSafe` (invalid JSON `\u{...}`); use `safe_string::escape_json_control_chars` / `EscapedJson`.
  * **Hot logs (`log::debug!` / `trace!`)**: `ffx` sets `log::max_level()` to `Trace` globally and filters lazily. Use `{:?}` for strings or `safe_string::DebugEscaped::new(&val)` with `{}` (not `{:?}`) instead of eager `TermSafe::from_str_escaped`.
  * **Raw `Debug` & `Error::source()` chains**: `anyhow::Error` and `fho::Error` `Debug` do not escape, and `thiserror` `#[from]` exposes unescaped inner errors via `Error::source()` (emitted by `fho::Error`). Escape at the origin or use a manual `From` impl omitting unescaped `source()`.
  * **Multi-line errors**: Use `safe_string::EscapedMultiline` / `escape_multiline`, or `*_with_separator(..., "\n\t")` to indent continuation lines against column-0 forgery.
* **Test escaping explicitly**: Add `#[fuchsia::test]` cases with C0, ESC (`\x1b[31m`), `\r`, `\n`, DEL (`\x7f`), C1 (`\u{009b}`), and BiDi (`\u{202e}`) asserting clean human output, intact printable UTF-8, and lossless `--machine json`.
