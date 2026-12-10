# Developing `tools/devshell/fx_cli` (`AGENTS.md`)

This guide is for **engineers and coding agents modifying
`tools/devshell/fx_cli/`**. Follow the repository root
[`AGENTS.md`](../../../AGENTS.md) for standard Fuchsia formatting, linting,
build, test, and CIPD prebuilt rules. For end-user `fx` usage and devshell
command authoring, see [`//docs/development/build/fx.md`](../../../docs/development/build/fx.md)
and [`//tools/devshell/README.md`](../README.md).

## Package & Ownership Map

-   [`__init__.py`](__init__.py): Package docstring marker for `fx_cli`.
-   [`main.py`](main.py): Front door invoked by [`scripts/fx`](../../../scripts/fx)
    when `FX_PYTHON_CLI != 0`; parses global flags, validates host/sandbox
    state, dispatches built-ins, `fx vendor <vendor> <cmd>`, registered tools,
    legacy scripts, and `fx fx-reentry`, runs `-i` iterative loops, and wraps
    command execution with metrics.
-   [`locator.py`](locator.py): 5-level vendor-first command resolver
    (`resolve_command`), `CommandKind` / `ResolutionMode` enums, and `PATH`
    isolation (`compute_isolated_path`).
-   [`builder.py`](builder.py): Bazel host-tool builder, lockfile/source stamp
    verifier (`compute_stamp_hash`, `sources.manifest`), `.build_lock`
    coordinator, and atomic stager into `out/_fx_host_tools/` (with `.shared/`
    deduplication and `report_build_error`).
-   [`registry.py`](registry.py): Schema validator, merger, and CLI (`list`,
    `add`, `remove`, `check`) for `fx_host_tools.json` registries.
-   [`metrics.py`](metrics.py): Unified stdlib-JSON metrics configuration,
    sanitization, event builder, and detached background uploader.
-   [`metadata.py`](metadata.py): Dependency-free readers and formatters for
    shared help text, `BUILTIN_DOCS`, legacy `###` / `####` headers,
    `fx-optional-features.sh`, `platform.sh` (`PREBUILT_ALL_PATHS`), and agent
    environment variables.
-   [`suggestions.py`](suggestions.py): Subcommand discovery and typo
    suggestions when command resolution returns `NOT_FOUND`.
-   [`helpdoc.py`](helpdoc.py): Standalone Markdown/TOC reference generator
    with stdlib `tarfile` archiving and Ninja depfile emission.
-   [`test_utils.py`](test_utils.py): Shared helpers for `fx_cli` unit tests.
-   [`fx_builtins/README.md`](fx_builtins/README.md): Cohesive subpackage
    holding all Python `@builtin` subcommands.
-   [`BUILD.bazel`](BUILD.bazel): Bazel build and test definitions
    (`host_py_test`, `fx_script_host_tool`, `:runtime_files`), discovered
    via `//tools:bazel_tests`.
-   External touchpoints: [`tools/devshell/helpdoc`](../helpdoc) (standalone
    Python entrypoint backed by `helpdoc.py`), [`scripts/fx`](../../../scripts/fx)
    (outer shell wrapper, `fx-reentry` fast-path/bash fallback, and legacy
    fallback), [`tools/devshell/lib/vars.sh`](../lib/vars.sh) (`_fx-metrics-run`
    direct Python metrics helper and `fx-command-run`/`fx-command-exec`
    routing via `fx fx-reentry`), [`tools/devshell/build`](../build) (invoked
    directly by `builder.py` for host-tool builds), and
    `tools/devshell/fx_host_tools.json` (core declarative tool registry).

## Engineering Constraints & Invariants

1.  **No monolithic `fx_builtins.py` resurrection**:
    -   Implement built-ins as cohesive submodules under `fx_builtins/`,
        register handlers with `@common.builtin(...)`, and re-export public
        symbols in [`fx_builtins/__init__.py`](fx_builtins/__init__.py).
    -   Keep `ensure_prebuilts` internal to
        [`fx_builtins/common.py`](fx_builtins/common.py) and omit `__all__`
        from `fx_builtins/__init__.py`.
2.  **Isolated `PATH` and bundled `runtime_tools`**:
    -   Migrated commands run with `FX_INJECT_PREBUILT_PATHS=0` and consume
        bundled dependencies declared via Bazel `fx_host_tool` /
        `fx_script_host_tool` `runtime_tools` (`FX_RUNTIME_TOOLS_DIR`) rather
        than ambient `PREBUILT_ALL_PATHS`.
3.  **Zero `__pycache__` writes in the source tree**:
    -   Standalone entrypoints such as [`tools/devshell/helpdoc`](../helpdoc)
        must set `sys.dont_write_bytecode = True` (and pass `-B` on re-exec).
        `scripts/fx` redirects bytecode via `PYTHONPYCACHEPREFIX` under `out/`.
4.  **Strict module layering**:
    -   Keep [`metrics.py`](metrics.py) completely decoupled from `fx_builtins/`;
        [`fx_builtins/metrics_cmd.py`](fx_builtins/metrics_cmd.py) is only the
        CLI wrapper for `fx metrics`.
    -   Keep [`metadata.py`](metadata.py) and [`registry.py`](registry.py)
        dependency-free within `fx_cli`.
    -   Keep [`helpdoc.py`](helpdoc.py) standalone without depending on
        `scripts/fx-help.awk`, `tools/devshell/lib/fx-cmd-locator.sh`, or
        `/usr/bin/column`.
5.  **Bazel test and type-check hygiene**:
    -   Wire every new module and test into [`BUILD.bazel`](BUILD.bazel)
        (`host_py_test` with explicit file lists and runfiles `data`, no
        `glob()`; targets are auto-discovered by `//tools:bazel_tests`).
    -   Keep all modules clean under Bazel `pyrefly_aspect` (enabled by
        `build/bazel/templates/template.bazelrc`) and SHAC checks.
6.  **Dual-mode `FX_PYTHON_CLI` parity**:
    -   While legacy shell fallbacks remain, preserve behavior and exit-code
        parity between `FX_PYTHON_CLI=1` and `FX_PYTHON_CLI=0` across self-tests
        and smoke checks.
7.  **Public open-source hygiene & documentation routing**:
    -   `tools/devshell/fx_cli/` is public open-source code. Never include
        internal URLs, private workspace paths, or private vendor subpaths;
        refer generically to `vendor/<vendor>/scripts/devshell/fx_host_tools.json`.
    -   Place end-user `fx` documentation in
        [`//docs/development/build/fx.md`](../../../docs/development/build/fx.md)
        (deployed to `fuchsia.dev`), keeping `tools/devshell/fx_cli/docs/` for
        internal ontology, architecture, and code-free design docs.
    -   Never use Markdown pipe tables under `tools/devshell/fx_cli/`; use
        bold lead-in bullet lists and plain ASCII punctuation.
    -   Update affected docs and the `## Documentation Index` below in the same
        CL whenever modules, built-ins, CLI flags, or architecture change.

## `fx_cli` Verification Targets

Run standard repository formatting and linting per root
[`AGENTS.md`](../../../AGENTS.md), plus these `fx_cli`-specific targets:

-   **Bazel host tests (includes `pyrefly_aspect` type-checking)**:

    ```bash
    fx bazel test --config=host //tools/devshell/fx_cli/...
    ```

-   **`//tools/...` Bazel host tests via `fx test`**:

    ```bash
    fx test --host //tools:bazel_tests
    ```

-   **Ninja docsgen action and devshell self-tests**:

    ```bash
    fx build //tools/docsgen:invoke_helpdoc
    fx self-test tools/devshell/tests/subcommands/fx_helpdoc_test \
      tools/devshell/tests/fx-internal/metrics_test \
      tools/devshell/tests/fx-internal/reentry_test \
      tools/devshell/tests/fx-internal/vars_test \
      tools/devshell/tests/subcommands/fx_build_test \
      tools/devshell/tests/subcommands/fx_host_tool_test \
      tools/devshell/tests/fx-internal/optional-features_test
    ```

    `tools/devshell/self-test` launches each test script under
    `/usr/bin/env -i` (stripping outer `FX_PYTHON_CLI`); dual-mode
    (`FX_PYTHON_CLI=1`/`0`) parity is verified inside individual test scripts
    that set `FX_PYTHON_CLI` per invocation (`fx_registered_host_tool_test`,
    `metrics_test`, `reentry_test`, `fx_host_tool_test`, and `main_test.py`).

## Documentation Index

-   [`README.md`](README.md): Entry point routing between using `fx` and
    developing `tools/devshell/fx_cli`.
-   [`AGENTS.md`](AGENTS.md): Package ownership map, engineering invariants,
    `fx_cli` verification targets, and documentation index.
-   [`docs/ontology.md`](docs/ontology.md): Canonical domain concepts and
    relationships for `fx_cli`.
-   [`docs/architecture.md`](docs/architecture.md): Module dependency DAG,
    runtime flows, and layer-by-layer documentation map.
-   [`docs/designs/0001_fx_cli_restructuring.md`](docs/designs/0001_fx_cli_restructuring.md):
    Code-free conceptual design (*what* and *why*) for restructuring `fx`
    around declarative host tools and a Python CLI.
-   [`fx_builtins/README.md`](fx_builtins/README.md): Subpackage layout,
    concern ownership, and testing guide for `fx_builtins/`.
