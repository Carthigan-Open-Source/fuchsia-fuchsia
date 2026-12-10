<!--* freshness: { reviewed: '2026-12-08' } *-->

# Zxdump Collector (`//src/developer/debug/zxdump_collector`)

This component serves a stub implementation of
`fuchsia.debugger.internal.ZxdumpCollector` (`#meta/zxdump_collector.cm`). At
this revision, the package builds standalone with no assembly wiring.

## Interface

- FIDL library: `fuchsia.debugger.internal`, defined in
  [//src/developer/debug/zxdump_collector/fidl](./fidl/zxdump_collector.fidl).
- `fuchsia.debugger.internal.ZxdumpCollector/Collect`: Exposed from `self` over
  the outgoing directory (`svc/fuchsia.debugger.internal.ZxdumpCollector`). At
  this revision, every request logs a warning and returns
  `CollectError::kInternalError`.
- Unknown flexible method ordinals: Handled by `handle_unknown_method`, which
  logs a warning with `metadata.method_ordinal` and keeps the connection open.

## Invariants

- **Least-privilege stub manifest**: The manifest includes only
  `syslog/client.shard.cml` (`fuchsia.logger.LogSink`) and declares no other
  `use` capabilities, structured configuration, or lifecycle hooks.
- **Single-threaded dispatcher & destruction order**: The server dispatches all
  client connections via `fidl::ServerBindingGroup` on a single-threaded
  `async::Loop`. `main()` constructs `loop`, `server`, and `outgoing` in that
  order so teardown stops new connections before destroying active bindings and
  shutting down the dispatcher.
- **Connection isolation & non-error logging**: Client disconnects close only
  the affected binding without exiting the component. Stub `Collect` and
  unknown-method logs use `WARNING` severity (never `ERROR`) so hermetic tests
  pass default log severity checks.
- **Dual Bazel/GN build definitions**: Never hand-edit `BUILD.gn` below the
  `BAZEL2GN SENTINEL` marker in this directory or `fidl/`. Update `BUILD.bazel`
  and run `fx bazel2gn -d src/developer/debug/zxdump_collector -d
  src/developer/debug/zxdump_collector/fidl`.

## Side Effects

- Emits syslog records tagged with `zxdump_collector` via
  `fuchsia.logger.LogSink`.
- Performs no kernel handle acquisition, process suspension, or dump capture at
  this stub revision.

## Verification

- `fx bazel build --config=fuchsia_platform //src/developer/debug/zxdump_collector:package`
- `fx test zxdump_collector_integration_tests`
