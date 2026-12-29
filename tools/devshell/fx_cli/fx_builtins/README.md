# `fx_builtins` Package

`fx_builtins` implements all Python-native `fx` built-in subcommands as
cohesive, single-purpose submodules instead of a monolithic script. It sits at
Layer 2 of the `fx_cli` dependency graph; see
[`../docs/architecture.md`](../docs/architecture.md) for overall system flows
and [`../AGENTS.md`](../AGENTS.md) for package-wide engineering constraints.

## Package Structure & Dependencies

-   [`__init__.py`](__init__.py): Imports every built-in submodule so its
    `@common.builtin(...)` decorator registers into `BUILTINS`, and re-exports
    public symbols for callers (`BUILTINS`, `BuiltinCommand`,
    `LegacyExecError`, `LegacyExecResolution`, `OptionalFeature`,
    `SHORT_USAGE`, `builtin`, `dispatch_subcommand`, `emit_lookup_log`,
    `exec_subprocess`, `run_subprocess`, platform/path/build-dir helpers, and
    all `run_*` handlers). Intentionally omits `__all__` and keeps
    `ensure_prebuilts` internal to `common.py`.
-   [`common.py`](common.py): Shared built-in registry (`BUILTINS`,
    `BuiltinCommand`, `@builtin`), diagnostic printers (`fx_info`, `fx_warn`,
    `fx_error`), subprocess runners (`exec_subprocess` for FD-preserving process
    replacement with `ENOEXEC` bash fallback and `run_subprocess` with signal
    forwarding), shared non-builtin subcommand dispatcher
    (`dispatch_subcommand`, `emit_lookup_log`), categorized command formatter
    (`format_categorized_commands`), `build/regenerator` runner
    (`run_regenerator`), `ensure_prebuilts`, `metadata` re-exports
    (`compute_platform_vars`, `compute_prebuilt_all_paths`, `is_text_file`),
    and legacy `.fx` / script resolution (`resolve_legacy_exec_from_path`).
    Imports `builder`, `locator`, `metadata`, `registry` (`platform.sh` /
    `PREBUILT_ALL_PATHS` parsing lives in `../metadata.py`).
-   [`help.py`](help.py): Implements `fx help` (`run_help`, `SHORT_USAGE`),
    covering short usage, `fx help --full` categorized listings (deduplicating
    registered backing scripts and built-ins), and per-command help lookup.
    Imports `.common`, `builder`, `locator`, `metadata`, `registry`.
-   [`host_tool.py`](host_tool.py): Implements `fx host-tool`
    (`run_host_tool`), supporting `--no-build`, `--build`, and `--print` with
    registry-first Bazel resolution and `$FUCHSIA_BUILD_DIR/tool_paths.json` GN
    fallback. Imports `.common`, `builder`, `locator`, `metadata`, `registry`.
-   [`metrics_cmd.py`](metrics_cmd.py): Implements `fx metrics`
    (`run_metrics`), handling internal-host checks, `-h`/`--help`, bare
    collected-info output, `status`/`enable`/`disable`, and `--log=<file>`.
    Named `metrics_cmd.py` to avoid shadowing sibling `../metrics.py`. Imports
    `.common`, `metadata`, `metrics`.
-   [`set_cmd.py`](set_cmd.py): Thin `fx set` built-in entrypoint (`run_set`).
    Lazily imports Layer 0/1 helpers ([`../set_args.py`](../set_args.py),
    [`../set_prewarm.py`](../set_prewarm.py), [`../set_rbe.py`](../set_rbe.py))
    and `tools.integration.fint.{common,set_lib}` (plus generated
    `*_pb2` protos) inside `run_set` after `--help` and host checks so
    unrelated `fx` commands and `fx set --help` incur zero startup overhead.
    Handles `--main-pb` two-pass resolution, `--no-change-env`, in-process
    `use`, and `rbe preflight`.
-   [`use.py`](use.py): Implements `fx use` (`run_use`), validating and
    switching `.fx-build-dir`, invoking `build/regenerator`, updating symlinks,
    checking default target warnings, and supporting interactive TUI selection.
    Imports `.common`, `metadata`.
-   [`vendor.py`](vendor.py): Implements `fx vendor` (`run_vendor`), rendering
    categorized vendor listings deduplicated against vendor
    `fx_host_tools.json` + backing scripts (failing closed on `RegistryError`),
    validating empty vendor names, and delegating direct `<vendor> <cmd>`
    execution to `common.dispatch_subcommand`. Imports `.common`, `metadata`,
    `registry`.
-   [`workspace.py`](workspace.py): Implements workspace inspection built-ins:
    `fx get-src-dir` (`run_get_src_dir`), `fx get-build-dir`
    (`run_get_build_dir`), `fx registry` (`run_registry`), `fx list-boards`
    (`run_list_boards`), and `fx list-products` (`run_list_products`). Imports
    `.common`, `metadata`, `registry`.
-   **Inbound callers**: [`../main.py`](../main.py),
    [`../suggestions.py`](../suggestions.py), `../fx_builtins_test.py`,
    `../main_test.py`, `../set_cmd_test.py`, and `../suggestions_test.py`.
-   **Allowed dependencies**: Submodules may depend on `.common` and Layer 0/1
    modules (`metadata`, `registry`, `locator`, `builder`, `metrics`,
    `set_args`, `set_prewarm`, `set_rbe`), plus lazy `tools.integration.fint`
    imports inside `set_cmd.py`, never on Layer 3 modules (`main`,
    `suggestions`) or sibling built-in submodules.

## Component Internals & Concerns

Every built-in handler is decorated with `@common.builtin("<name>")`, pulling
its default category, summary, and help text from `metadata.BUILTIN_DOCS` so
`fx help`, `fx vendor`, `fx metrics`, and `tools/devshell/helpdoc` stay in sync
from one source of truth. The 10 registered built-ins are: `get-build-dir`,
`get-src-dir`, `help`, `host-tool`, `list-boards`, `list-products`, `metrics`,
`registry`, `use`, and `vendor`.

Every handler accepts injectable `stdout` and `stderr` streams plus optional
`build_dir_override` so unit tests run hermetically in-process without mutating
global process descriptors. `BuiltinCommand.can_handle` allows a built-in to
selectively decline an invocation so `main.py` can fall back to `scripts/fx` if
needed.

### Which Concerns Live Here vs. Elsewhere

-   **`metrics_cmd.py` vs. [`../metrics.py`](../metrics.py)**:
    `metrics_cmd.py` owns only the interactive `fx metrics` CLI (`status`,
    `enable`, `disable`, ANSI formatting, `--log` syntax checks, and help text).
    Analytics config parsing, UUID management, sanitization, event payload
    construction, and detached background uploads live exclusively in
    `../metrics.py`, which must never import `fx_builtins`.
-   **`help.py` and `vendor.py` vs. [`../metadata.py`](../metadata.py) and
    [`../helpdoc.py`](../helpdoc.py)**:
    `help.py` and `vendor.py` own interactive terminal listing and dispatch.
    Dependency-free help constants (`HELP_HEADER`, `HELP_OPTIONS`,
    `BUILTIN_DOCS`), `###`/`####` legacy metadata parsing, and text extraction
    live in `../metadata.py` so `../helpdoc.py` can generate reference docs
    without importing `fx_builtins`.
-   **`host_tool.py` and `vendor.py` vs. [`../builder.py`](../builder.py) and
    [`../locator.py`](../locator.py)**:
    `host_tool.py` owns `fx host-tool` flag parsing (`--print`, `--no-build`,
    `--build`), non-TTY prompts, and GN `tool_paths.json` fallback; `vendor.py`
    owns `fx vendor` help/listing and delegates `<vendor> <cmd>` execution to
    `common.dispatch_subcommand` (the same shared dispatcher invoked by
    `../main.py`). 5-level resolution and `PATH` isolation live in
    `../locator.py`; Bazel invocation, `.build_lock` coordination, stamp
    verification, atomic staging, and `report_build_error` live in
    `../builder.py`.
-   **`use.py` vs. `build/regenerator` and external reentry**:
    `use.py` owns `.fx-build-dir` selection, TUI chooser invocation, and
    default-target diagnostics, while delegating build-graph regeneration and
    symlink updates to `build/regenerator` via `common.run_regenerator`.
    General `fx fx-reentry` routing and `-f` shell-function delegation live in
    `../main.py` and `scripts/fx-reentry`.

## Testing

-   **Bazel host tests (including `pyrefly_aspect` type-checking)**:

    ```bash
    fx bazel test --config=host \
      //tools/devshell/fx_cli:fx_builtins_test \
      //tools/devshell/fx_cli:main_test \
      //tools/devshell/fx_cli:set_cmd_test \
      //tools/devshell/fx_cli:suggestions_test
    ```

-   **`//tools/...` Bazel host tests via `fx test`**:

    ```bash
    fx test --host //tools:bazel_tests
    ```
