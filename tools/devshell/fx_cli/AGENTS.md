# Developing `tools/devshell/fx_cli` (`AGENTS.md`)

This guide is for **engineers and coding agents modifying
`tools/devshell/fx_cli/`**. Follow root [`AGENTS.md`](../../../AGENTS.md) for
standard Fuchsia formatting, linting, build, test, and CIPD prebuilt rules. For
end-user `fx` usage and devshell command authoring, see
[`//docs/development/build/fx.md`](../../../docs/development/build/fx.md) and
[`//tools/devshell/README.md`](../README.md).

## Finding Docs & Code

Start at [`README.md`](README.md) for the canonical map of docs, designs,
top-level modules, external touchpoints, and packages. Read
[`docs/architecture.md`](docs/architecture.md) for the module dependency DAG
and runtime flows, and [`fx_builtins/README.md`](fx_builtins/README.md) before
editing built-in subcommands.

## Engineering Principles

1.  **Keep `fx_builtins/` modular**: Implement built-ins as cohesive
    `@common.builtin(...)` submodules re-exported in
    [`fx_builtins/__init__.py`](fx_builtins/__init__.py) (omitting `__all__`,
    keeping `ensure_prebuilts` internal to `common.py`); never resurrect
    monolithic `fx_builtins.py`.
2.  **Preserve strict module layering**: Keep [`metadata.py`](metadata.py) and
    [`registry.py`](registry.py) dependency-free within `fx_cli`; keep
    [`metrics.py`](metrics.py) decoupled from `fx_builtins/`; keep
    [`helpdoc.py`](helpdoc.py) standalone without `scripts/fx-help.awk`,
    `fx-cmd-locator.sh`, or `/usr/bin/column`.
3.  **Runtime isolation, hygiene & Bazel parity**: Keep
    `FX_INJECT_PREBUILT_PATHS=0` with Bazel `runtime_tools`
    (`FX_RUNTIME_TOOLS_DIR`), zero `__pycache__` writes in the source tree,
    `FX_PYTHON_CLI=1`/`0` parity while shell fallbacks remain, and explicit
    [`BUILD.bazel`](BUILD.bazel) targets (no `glob()`) clean under
    `pyrefly_aspect` and SHAC.
4.  **Public hygiene & doc routing**: Keep `tools/devshell/fx_cli/` strictly
    open-source (zero internal URLs or private vendor paths) and free of
    Markdown pipe tables; route end-user docs to
    [`//docs/development/build/fx.md`](../../../docs/development/build/fx.md)
    and synchronize affected `README.md`, `docs/`, and `fx_builtins/README.md`
    in the same CL (only edit `AGENTS.md` when an invariant or verification
    rule changes).

## Verification

```bash
fx bazel test --config=host //tools/devshell/fx_cli/...
fx test --host //tools:bazel_tests
fx build //tools/docsgen:invoke_helpdoc
```

Also run affected `fx self-test` scripts when changing shell wrappers or
reentry; `self-test` launches tests under `/usr/bin/env -i`, so dual-mode
`FX_PYTHON_CLI` parity lives in test scripts that set it per invocation.
