# `fx` Commands to Bazel `fx_host_tool` Migration

This directory tracks and governs the migration of legacy `fx` subcommands under
`tools/devshell/` (and `vendor/google/scripts/devshell/`) to Bazel
`fx_host_tool` / `fx_script_host_tool` targets registered in
`fx_host_tools.json` (tracked under https://fxbug.dev/578684348).

For authoring, packaging, registration, and testing mechanics, see
[`tools/devshell/.agents/skills/fx-host-tool/SKILL.md`](../.agents/skills/fx-host-tool/SKILL.md)
and [`build/prebuilt/docs/users/scripts_and_tools.md`](../../../build/prebuilt/docs/users/scripts_and_tools.md).

## Inventory & Progress Tracking

Each repository maintains a minimal, machine-readable allowlist that acts as
both the progress tracker and the SHAC presubmit ratchet input:

- **Core (`fuchsia.git`):** `tools/devshell/migration/legacy_commands_allowlist.json`
- **Vendor (`vendor/google`):** `vendor/google/scripts/devshell/migration/legacy_commands_allowlist.json`

Check live progress across both repositories:

```posix-terminal
python3 tools/devshell/migration/status.py
```

**Bootstrap invariant:** Commands that run without a build directory or are
required to invoke Bazel itself (`build`, `go`, `rbe`, `set`, and `sync`)
cannot be Bazel-built `target` entries because `fx` builds registered tools
through `fx build`. They are marked `"bootstrap_script_only": true` and should
be registered as `"script"` entries in `fx_host_tools.json`.

**Native `fx_cli` built-ins:** Seven legacy scripts (`get-build-dir`,
`host-tool`, `list-boards`, `list-products`, `metrics`, `use`, and `vendor`)
are already implemented natively in `tools/devshell/fx_cli/` and dispatched
ahead of `fx_host_tools.json`. They are marked `"fx_cli_builtin": true` and
should be retired once legacy bash fallback callers are removed rather than
wrapped as `fx_host_tool` targets.

## Presubmit Guards (SHAC)

`scripts/shac/fx_host_tools.star` enforces the following rules in both
`fuchsia.git` and `vendor/google`:

1. **No new legacy commands:** Adding a new executable or `.fx` file under
   `tools/devshell/` or `vendor/google/scripts/devshell/` (including `contrib/`)
   is blocked. Package new commands with `fx_host_tool` / `fx_script_host_tool`
   and register them with `fx registry add`.
2. **Strict allowlist shrink:** Deleting a legacy command requires removing its
   entry from `legacy_commands_allowlist.json` in the same CL.
3. **`BUILD.gn` migration guard:** Editing a dedicated `BUILD.gn` file mapped
   via `"gn_build_file"` in `legacy_commands_allowlist.json` is blocked unless
   the legacy command is being migrated/removed in the same CL. Normal bugfixes
   to legacy shell/Python scripts remain allowed.
4. **Escape hatch:** For small, urgent fixes to a mapped `BUILD.gn` during the
   migration (or `fx bazel2gn` syncs), add `Skip-Fx-Migration-Check: <reason>`
   at column 0 in the commit message to bypass the `BUILD.gn` guard.

## Per-Command Migration Workflow (Two-CL Parity Gate)

Every `fx_host_tool` and `fx_script_host_tool` target accepts `verify_args`
(defaulting to `[]` and rejecting `-h` / `--help`) and auto-generates a
hermetic `<name>_verify_test` target that runs `--help` and `verify_args` under
a scrubbed `PATH`, isolated `TMPDIR`, poisoned `runtime_tools` stubs, and a
minimal temp checkout and build directory fixture.

1. **CL 1 - Pre-migration readiness (skip if `verify_args` already works):**
   - For mutating/device/network commands, add `--dry-run` (and unit/script
     test coverage) to the legacy command so it resolves config, build dir,
     device, and runtime tools, prints planned actions deterministically to
     stdout, and exits `0` without side effects. Then pass
     `verify_args = ["--dry-run"]` explicitly in CL 2.
   - For read-only commands, keep the default `verify_args = []`.
   - For pass-through wrappers (`gn`, `jq`, `ninja`, etc.), use a minimal
     non-help invocation such as `["--version"]` or `["--null-input", "."]`.
   - Do not edit `legacy_commands_allowlist.json` in CL 1; only CL 2 removes
     the entry when the legacy file is deleted.
2. **CL 2 - Atomic Bazel cutover (single CL):**
   - Package the command with `fx_host_tool(..., verify_args = [...])` or
     `fx_script_host_tool(..., verify_args = [...])`, declaring CIPD
     `runtime_tools` under `//build/prebuilt/...`.
   - Register the command via `fx registry add`.
   - Diff legacy vs. staged launcher output for `verify_args` before deleting
     the legacy script or `.fx` wrapper.
   - Remove the command from `legacy_commands_allowlist.json` (and
     `direct_prebuilt_allowlist.json` if present) in the same CL.
   - Confirm `<name>_verify_test` is covered by a `bazel_test_suite` so it runs
     in CQ (`//tools/...`, `//build/...`, and `//scripts/...` are already
     auto-discovered via `bazel_test_suite("bazel_tests")`; for packages in
     `//vendor/google/...` or outside those trees, add or update a
     `bazel_test_suite` in the corresponding `BUILD.gn` if not already covered).
   - Run `fx bazel test --config=host //<pkg>:<name>_verify_test`,
     `fx registry check`, `fx format-code`, and `fx lint` (plus `fx lint-terms`
     in internal `vendor/google` checkouts).

## Batch Execution & Feedback Loop

When executing this migration in automated or coordinated batches:

1. **Pilot batch + human review gate (first 4-5 commands):**
   - Migrate one representative command from each archetype first: a mutating
     shell script (`--dry-run`), a Python script with CIPD deps, a pass-through
     `.fx` wrapper, and a vendor command.
   - After the pilot CLs land, pause for human review of Gerrit feedback,
     `verify_args` ergonomics, and warm-latency results before fanning out.
2. **Batch reflection loop (do not edit docs per CL):**
   - Individual migration CLs must not edit this `README.md` or `SKILL.md`
     per command (to avoid merge conflicts and doc churn).
   - Collect brief per-CL observations (recurring review comments, rule gaps,
     tricky deps) and run a periodic reflection pass after the pilot batch and
     every ~3-5 landed CLs to land one clean improvement CL for `README.md`,
     `SKILL.md`, or `fx_host_tool.bzl`.
3. **WIP cap & prerequisite batching:**
   - Cap concurrent open CLs at 3-5 per repository.
   - When a command needs a missing centralized CIPD target, land the
     `//build/prebuilt/...` target as a prerequisite CL first.
4. **Skip & escalate criteria:**
   - Skip `bootstrap_script_only` commands (`build`, `go`, `rbe`, `set`, `sync`)
     for Bazel target migration (register them in `"script"` mode instead), and
     skip `fx_cli_builtin` commands (`get-build-dir`, `host-tool`,
     `list-boards`, `list-products`, `metrics`, `use`, `vendor`), which should
     be retired once legacy bash fallback callers are removed.
   - Escalate for human review when a command appears dead/unmaintained
     (candidate for deletion) or hits platform-only CIPD constraints (e.g.,
     `linux-amd64`-only prebuilts).
   - Reference `Bug: 578684348` in commit messages and prioritize commands in
     `build/prebuilt/on_demand_migration/shac/direct_prebuilt_allowlist.json`
     first (Wave 1), followed by remaining core/vendor commands (Wave 2) and
     contrib commands (Wave 3).
