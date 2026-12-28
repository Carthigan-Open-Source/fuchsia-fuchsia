<!-- Copyright 2026 The Fuchsia Authors. All rights reserved. -->
<!-- Use of this source code is governed by a BSD-style license that can be -->
<!-- found in the LICENSE file. -->

# FFX Subtool Authoring & FHO Dependency Injection

This guide covers subtool directory layout, binary/library splitting, subtool suites (`SubtoolSuite`), FHO dependency injection, target connection holders, and configuration injection for `ffx` subtools.

## Directory Layout & Build Targets

* **External Subtools (`//src/developer/ffx/tools/`)**: Place new subtools under `//src/developer/ffx/tools/` (or in the owning team's subsystem directory with `file:/src/developer/ffx/OWNERS` included in `OWNERS`), built as standalone binaries using the `ffx_tool` GN template (`//src/developer/ffx/build/ffx_tool.gni`).
* **Avoid Built-in Plugins (`//src/developer/ffx/plugins/`)**: The `plugins/` directory is for legacy built-in commands compiled directly into the main `ffx` binary. Only add to `plugins/` if explicitly required.
* **Shared Libraries (`//src/developer/ffx/lib/`)**: Reusable domain logic, target connection handling, protocol wrappers, and configuration schemas belong in `lib/` crates rather than inside individual subtools.
* **Rust Edition**: Use `edition = "2024"` in all new `BUILD.gn` targets.

## Library + Thin Binary Split

Structure every subtool as a library crate (`rustc_library("lib")` with `with_unit_tests = true`) paired with a thin `ffx_tool` binary wrapper:

* **`src/main.rs`**: Minimal entry point invoking FHO:

  ```rust
  use ffx_tool_example::ExampleTool;

  #[fuchsia_async::run_singlethreaded]
  async fn main() {
      fho::execute_tool!(ExampleTool).await
  }
  ```

* **`src/lib.rs`**: Defines the `argh` command struct (`#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]`), the `#[derive(FfxTool)]` struct, the `FfxMain` implementation, and unit tests.

For the full `BUILD.gn` wiring and `ffx-echo` reference subtool, see `/docs/development/tools/ffx/development/subtools/getting-started.md`.

## FHO Dependency Injection (`//src/developer/ffx/lib/fho`)

Subtools use FHO (`FfxTool` and `FfxMain`) to declaratively inject environment context, target proxies, and configuration:

```rust
use argh::{ArgsInfo, FromArgs};
use fdomain_fuchsia_device::NameProviderProxy;
use ffx_writer::{ToolIO as _, VerifiedMachineWriter};
use fho::{FfxContext, FfxMain, FfxTool, Result};
use target_holders::moniker;

#[derive(ArgsInfo, FromArgs, Debug, PartialEq)]
#[argh(subcommand, name = "example", description = "example ffx subtool")]
pub struct ExampleCommand {}

#[derive(FfxTool)]
pub struct ExampleTool {
    #[command]
    cmd: ExampleCommand,
    #[with(moniker("/core/system-update"))]
    proxy: NameProviderProxy,
}
```

* **FDomain Bindings**: Target FIDL communication uses **FDomain** (`fdomain_client`) over direct SSH, VSOCK, or USB transports. In `BUILD.gn`, depend on the `*_rust_fdomain` target of a FIDL library (e.g., `//sdk/fidl/fuchsia.device:fuchsia.device_rust_fdomain`) and import the `fdomain_fuchsia_*` crate in Rust -- never legacy Overnet `*_rust` targets.
* **Native `async fn`**: `FfxMain::main` and `TryFromEnv::try_from_env` use native `async fn`. Do not annotate them with `#[async_trait]` or `#[async_trait(?Send)]`.

## Subtool Suites (`SubtoolSuite`)

For tools with multiple subcommands ("suites"), implement `fho::SubtoolSuite` directly on the top-level `argh` command struct (`ExampleCommand`) and invoke it from `src/main.rs` via `fho::execute_suite!(ExampleCommand).await`. Each leaf subcommand should be a normal `rustc_library("lib")` defining its own `#[derive(FfxTool)]` / `FfxMain` type, wrapped in `fho::Subtool::new::<T>(cmd)`:

```rust
use fho::{Subtool, SubtoolSuite};

impl SubtoolSuite for ExampleCommand {
    fn into_subtool(self) -> Subtool {
        match self.subcommand {
            ExampleSubCommand::One(cmd) => Subtool::new::<subtools::OneTool>(cmd),
            ExampleSubCommand::Two(cmd) => Subtool::new::<subtools::TwoTool>(cmd),
            // Nested suites delegate directly:
            // ExampleSubCommand::Nested(cmd) => cmd.into_subtool(),
        }
    }
}
```

See `//src/developer/ffx/tools/gce`, `//src/developer/ffx/plugins/product`, and `//src/developer/ffx/plugins/component` for working examples.

* **Do NOT use the legacy plugin-suite macro stack**: Avoid the `ffx_plugin(...)` GN template (`//src/developer/ffx/build/ffx_plugin.gni` with `plugin_deps = [...]`), which generates synthetic `_args`, `_sub_command`, and `_suite` crates (`fho_suite_main()`), as well as `#[ffx_command()]` (`ffx_core::ffx_command`) and `fho::embedded_plugin!(...)` (`//src/developer/ffx/lib/fho/src/adapters.rs`).
* **Prefer `SubtoolSuite` over a monolithic `#[derive(FfxTool)]` struct**: With `SubtoolSuite`, each subcommand keeps its own `FfxMain::Writer` (per-subcommand `--machine` and `--schema` support), its own inferred `TargetNeed` for `ffx --strict`, and deferred `FfxTool::from_env` until execution (so `--schema` and unmet `--strict` target constraints never trigger environment setup, target discovery, or `#[check(...)]`).
* **Nested suites**: Suites do not implement `FfxTool`, so delegate nested suites directly via `cmd.into_subtool()` (wrapping a nested suite in `Subtool::new::<...>()` is rejected at compile time).

## Target Connection Declarations & Holders (`//src/developer/ffx/lib/target/holders`)

* **Strict-Mode Target Requirements**: `#[derive(FfxTool)]` infers whether a tool needs `--target` in `ffx --strict` from its `TryFromEnv` / `TryFromEnvWith` fields (`None`, `Optional` for `Deferred<...>`, or `Required` for target holders/connectors). Tools that do not inject target holders automatically infer `TargetNeed::None` and do not need `#[target(None)]`. Use `#[target(None | Optional | Required)]` only to override inference (for example, when a tool resolves a target manually from `EnvironmentContext`).
* **Immediate Target Injection**: Use `#[with(moniker("..."))]` or `#[with(toolbox())]` on a FIDL proxy field (or inject `RemoteControlProxyHolder`, `NodenameHolder`, `SshAddrHolder`, `HostAddrHolder`) when every invocation of the tool needs the target.
* **Conditional / Lazy Target Injection (`fho::Deferred<T>`)**: When a tool has subcommands or code paths that may not require a target connection, wrap the proxy or holder in `fho::Deferred<T>` (or `#[with(fho::deferred(moniker("...")))]`) and `.await?` it only on the branch that needs it.
* **Resilient Multi-Shot Reconnection (`RetryConnector<T>`)**: For workflows that reboot or flash the target device and must reconnect across disconnects, use `RetryConnector<RemoteControlProxyHolder>` (`try_connect()` / `try_connect_indefinitely()`).

## Configuration Injection (`//src/developer/ffx/config`)

`EnvironmentContext` implements `TryFromEnv` and can be injected directly as a field on your `#[derive(FfxTool)]` struct instead of reading ambient global configuration state:

```rust
#[derive(FfxTool)]
pub struct ExampleTool {
    #[command]
    cmd: ExampleCommand,
    context: EnvironmentContext,
}
```

Use `self.context.get::<T, _>(KEY_CONST)` or `self.context.get_optional::<T, _>(KEY_CONST)` for direct typed lookups, `self.context.query(KEY_CONST)` (`ConfigQueryBuilder`) when specifying a `ConfigLevel` or `SelectMode`, or implement `ffx_config::TryFromEnvContext` for structured config-backed types. See [configuration.md](configuration.md) for the 5-level priority hierarchy and registered key catalog.
