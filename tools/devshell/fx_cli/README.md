# `tools/devshell/fx_cli`

`tools/devshell/fx_cli` is the Python CLI front door, command locator, Bazel
host-tool builder/stager, metrics engine, built-in subcommand package, and
standalone reference-doc generator for `fx`.

## Using fx

-   [`fx` Workflows](../../../docs/development/build/fx.md): End-user guide for
    setting up and running `fx` (published to `fuchsia.dev`).
-   [Devshell Reference](../README.md): Authoring, migrating, and testing
    devshell subcommands and metadata headers.

## Developing fx_cli

-   [Engineering Principles (`AGENTS.md`)](AGENTS.md): Enforceable invariants,
    layering rules, and verification commands for modifying `fx_cli`.
-   [Ontology & Conceptual Model](docs/ontology.md): Canonical definitions for
    dispatch tiers, registries, host-tool bundles, staging, stamps, locks,
    prebuilt isolation, metrics, and `helpdoc`.
-   [System Architecture](docs/architecture.md): Module dependency DAG,
    end-to-end runtime flows, and layer-by-layer documentation map.

## Design Documents (docs/designs/)

-   [`0001_fx_cli_restructuring.md`](docs/designs/0001_fx_cli_restructuring.md):
    Code-free conceptual design (*what* and *why*) behind registry-driven host
    tools, isolated runtimes, and the Python CLI transition.

## Modules & Packages

-   [`fx_builtins/README.md`](fx_builtins/README.md): Subpackage layout,
    concern boundaries, and unit tests for Python `@builtin` subcommands.
-   [`__init__.py`](__init__.py): Package docstring marker for `fx_cli`.
-   [`main.py`](main.py): Front door parsing global flags, handling
    `fx fx-reentry`, running `-i` loops, and dispatching commands with metrics.
-   [`locator.py`](locator.py): 5-level vendor-first resolver
    (`resolve_command`) and `PATH` isolation (`compute_isolated_path`).
-   [`builder.py`](builder.py): Bazel host-tool builder, stamp and
    `sources.manifest` verifier, `.build_lock` coordinator, and atomic
    `out/_fx_host_tools/` stager.
-   [`registry.py`](registry.py): Schema validator, merger, and `fx registry`
    CLI (`list`, `add`, `remove`, `check`) for `fx_host_tools.json`.
-   [`metrics.py`](metrics.py): Stdlib-JSON metrics config, sanitization, event
    builder, and detached background uploader.
-   [`set_args.py`](set_args.py) and [`set_prewarm.py`](set_prewarm.py)
    (Layer 1), [`set_rbe.py`](set_rbe.py) (Layer 0): Helpers lazily imported by
    `fx_builtins/set_cmd.py` for `fx set` argument parsing and `fint.Static`
    construction, prewarm config/provider execution, and RBE/ccache/xattr
    probing (`user.ping`, `git remote -v` RBE access check).
-   [`metadata.py`](metadata.py): Dependency-free readers and formatters for
    help text, `BUILTIN_DOCS`, legacy headers, optional features,
    `platform.sh`, and agent vars.
-   [`suggestions.py`](suggestions.py): Subcommand discovery and typo
    suggestions when resolution returns `NOT_FOUND`.
-   [`helpdoc.py`](helpdoc.py): Standalone Markdown/TOC reference generator,
    deterministic `.tar.gz` packager, and Ninja depfile emitter.
-   [`test_utils.py`](test_utils.py): Shared fixtures and helpers for unit
    tests.
-   [`BUILD.bazel`](BUILD.bazel): Bazel build/test rules (`host_py_test`,
    `fx_script_host_tool`, `:runtime_files`), discovered via
    `//tools:bazel_tests`.

### External Entrypoints & Touchpoints

-   [`scripts/fx`](../../../scripts/fx): Outer shell wrapper, `fx-reentry`
    fast-path/bash fallback, and legacy shell dispatcher.
-   [`tools/devshell/helpdoc`](../helpdoc): Standalone Python entrypoint backed
    by `helpdoc.py`.
-   [`tools/devshell/build`](../build): Invoked directly by `builder.py` for
    host-tool Bazel builds.
-   [`tools/devshell/lib/vars.sh`](../lib/vars.sh): `_fx-metrics-run` direct
    Python metrics helper and `fx-command-run`/`fx-command-exec` reentry.
-   [`tools/devshell/fx_host_tools.json`](../fx_host_tools.json): Core
    declarative host-tool registry.
-   [`tools/devshell/fx_bash_test.bzl`](../fx_bash_test.bzl): Shared
    `fx_bash_test` macro and `//tools/devshell:fx_bash_test_runtime` bundle
    staging `:runtime_files`, transitive `//build/scripts:lock_utils`
    `default_runfiles`, devshell shell libraries, `jq.fx`, and test framework
    helpers for `//tools/devshell` and `//vendor/...` Bash tests.
-   [`tools/devshell/tests/lib/fuchsia-mock.sh`](../tests/lib/fuchsia-mock.sh):
    Bash integration test helpers (`btf::add_fx_cli_deps`,
    `btf::link_host_python3`, `btf::mock_metrics` / `.fx/metrics.mock`) shared
    across `//tools/devshell:fx_script_tests` and vendor Bash tests, kept in
    sync with `:runtime_files` via `//tools/devshell:fx_cli_deps_parity_test`.
