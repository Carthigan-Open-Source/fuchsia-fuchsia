---
name: fx-host-tool
description: >
  Authors, packages, registers, and tests fx subcommand host tools using Bazel
  fx_host_tool or fx_script_host_tool rules and fx registry
  (fx_host_tools.json). Use when creating a new fx command, migrating a legacy
  tools/devshell script or .fx wrapper into the host tool registry, adding
  CIPD runtime dependencies to an fx tool, registering a vendor fx command, or
  writing hermetic host_py_test coverage for a registered fx tool. Don't use
  for migrating standalone GN build tools to Bazel bazel_host_tool without fx
  registration, migrating general build assets to cipd_prebuilt, or running
  existing fx commands.
---

# Authoring and registering fx host tools

Fuchsia registers `fx` subcommands in `fx_host_tools.json` and builds Bazel
targets on demand into `out/_fx_host_tools/` with hermetic runtimes and isolated
`PATH`. Use this workflow to create new `fx` tools or migrate legacy devshell
scripts.

## Choosing an authoring mode

Pick the simplest mode that satisfies your tool's runtime dependencies:

| Mode | Registry field | Use when | Needs Bazel build |
| --- | --- | --- | --- |
| Direct checkout script | `"script"` | Standalone `.sh` or `.py` script with no Bazel `deps`, `data`, or `runtime_tools` (runs even before `fx set`). | No |
| Bazel script bundle | `"target"` (`fx_script_host_tool`) | `.py` or `.sh` script needing `py_library` `deps`, `data` runfiles, CIPD `runtime_tools`, or nested `fx_host_tool` targets. | Yes (on demand) |
| Compiled or CIPD binary | `"target"` (`fx_host_tool`) | Rust, C++, Go, or Python binary target (`*_binary_host_tool`, `idk_rustc_binary_host_tool`, `sh_binary`) or `cipd_prebuilt_file`. | Yes (on demand) |

Do not add new legacy scripts directly under `//tools/devshell/<cmd>` or new
`.fx` metadata wrapper files. Place new tool packages in the owning subsystem
directory (for example `//tools/<tool>/` or
`//tools/devshell/host_tools/<tool>/`).

## Packaging with Bazel

Load the host tool rules from `//build/bazel/rules/host:defs.bzl` (which
re-exports `fx_host_tool`, `fx_script_host_tool`, `cc_binary_host_tool`,
`go_binary_host_tool`, `py_binary_host_tool`, and `rustc_binary_host_tool`) and
declare `package(default_applicable_licenses = ["//:license"])`. Note that
`go_binary_host_tool` and `py_binary_host_tool` require passing
`target_compatible_with = HOST_OS_CONSTRAINTS` explicitly (loaded from
`//build/bazel/platforms:constraints.bzl`), whereas `cc_binary_host_tool` and
`rustc_binary_host_tool` default to it.

### Compiled binaries and CIPD prebuilts

Wrap an executable target or `cipd_prebuilt_file` with `fx_host_tool`:

```starlark
load("//build/bazel/rules/host:defs.bzl", "fx_host_tool", "rustc_binary_host_tool")

rustc_binary_host_tool(
    name = "my_tool",
    srcs = ["src/main.rs"],
    edition = "2024",
)

fx_host_tool(
    name = "fx_my_tool",
    binary = ":my_tool",
    tool_name = "my-tool",
    visibility = ["//visibility:private"],
)
```

- Set `tool_name` whenever the Bazel target name differs from the desired
  launcher name. When `tool_name != name`, outputs are emitted under
  `<pkg>/<name>/<tool_name>` and `<pkg>/<name>/<tool_name>.runtime_dir`; when
  omitted (or equal to `name`), outputs sit directly at `<pkg>/<name>` and
  `<pkg>/<name>.runtime_dir`.
- Never pass another `fx_host_tool` to `binary`; compose `fx_host_tool` targets
  via `runtime_tools = [...]` instead.

### Scripts with Bazel dependencies or runtime tools

Wrap a `.py` or `.sh` entry script with `fx_script_host_tool`:

```starlark
load("//build/bazel/rules/host:defs.bzl", "fx_script_host_tool")

fx_script_host_tool(
    name = "my-script",
    runtime_tools = ["//build/prebuilt/third_party/jq"],
    script = "my_script.sh",
    visibility = ["//tools/devshell:__subpackages__"],
)
```

- `script` must end with `.py` or `.sh`. For `.py`, `fx_script_host_tool`
  synthesizes a private `py_binary` with `imports = ["."]`, `srcs`, `deps`, and
  `data`. For `.sh`, `srcs` and `deps` are bundled into `data` runfiles.
- Declare CIPD dependencies using centralized packages under `//build/prebuilt/`
  mirroring `//prebuilt/...` (such as `//build/prebuilt/third_party/gn`,
  `//build/prebuilt/third_party/jq`, `//build/prebuilt/tools/shac`, and
  `//build/prebuilt/third_party/clang`). When adding a new CIPD prebuilt, create
  a mirrored package under `//build/prebuilt/<path>/BUILD.bazel` (for example,
  `//build/prebuilt/third_party/foo/BUILD.bazel`) using
  `//build/bazel/rules:cipd_prebuilt.bzl` with narrow `visibility`. Never
  hardcode `//prebuilt/...` paths in scripts or build files (enforced by SHAC
  `check_no_new_direct_prebuilts`).

For full `BUILD.bazel`, script, Python, and `host_py_test` templates, see the
[templates and schema reference](references/templates_and_schema.md).

## Runtime contract and common pitfalls

- **Isolated PATH by default:** Registered tools run with
  `FX_INJECT_PREBUILT_PATHS=0` (without `PREBUILT_ALL_PATHS`). When
  `runtime_tools` is non-empty, the launcher exports
  `FX_RUNTIME_TOOLS_DIR="<runtime_dir>/.bin"` and prepends it to `PATH`. Invoke
  bundled tools via `"${FX_RUNTIME_TOOLS_DIR}/<tool>"` so scripts never fall
  back to an unbundled host binary. Reserve `--inject-prebuilt-paths` strictly
  as a temporary migration bridge for legacy scripts.
- **No `vars.sh` dependency:** Keep Bazel-packaged tools self-contained instead
  of sourcing `tools/devshell/lib/vars.sh`. Resolve `FUCHSIA_DIR` from the
  environment (or walk up looking for `.fx-root` or `.jiri_root`) and resolve
  the build directory from `FUCHSIA_BUILD_DIR`, `_FX_BUILD_DIR`,
  `FUCHSIA_BUILD_DIR_FROM_FX`, or `$FUCHSIA_DIR/.fx-build-dir` (stripping any
  leading `//`). The launcher automatically restores the caller's working
  directory (`BUILD_WORKING_DIRECTORY`) and exports `RUNFILES_DIR` when runfiles
  exist.
- **Required `-h` and `--help` flags:** Every registered command must handle
  `-h` and `--help` with exit code 0. `fx help <cmd>` invokes the direct script
  or already-staged binary with `--help` (and falls back to the registry summary
  before first build). In direct scripts, include `## ` comment lines so `fx
  helpdoc` can extract usage documentation cleanly.
- **Pyrefly checks and module naming:** Bazel runs `pyrefly_aspect` on Python
  targets. Fix type errors instead of adding `tags = ["no-pyrefly"]`, and never
  name a module `builtins.py` inside a Bazel package (it shadows standard
  library `builtins` during type checking).
- **Direct script permissions:** Non-Python direct checkout scripts (such as
  `.sh`) must be executable (`chmod +x`). Direct `.py` scripts are invoked with
  vendored Python automatically and should start with `#!/usr/bin/env
  fuchsia-vendored-python`.

## Registering with fx registry

Always manage `fx_host_tools.json` through `fx registry` rather than hand
editing, so 4-space JSON formatting and alphabetical key sorting stay valid for
SHAC.

Register a Bazel `fx_host_tool` or `fx_script_host_tool` target:

```posix-terminal
fx registry add my-tool //tools/my_tool:fx_my_tool \
  -c "Build" \
  -s "Short one-line summary under 70 characters"
```

Register a standalone direct checkout script:

```posix-terminal
fx registry add my-script --script //tools/my_script/my_script.sh \
  -c "Source tree" \
  -s "Short one-line summary under 70 characters"
```

Common `fx registry` options and subcommands:

- `--vendor <vendor>`: Operate on
  `//vendor/<vendor>/scripts/devshell/fx_host_tools.json`. Every vendor entry's
  `target` or `script` must start with `//vendor/<vendor>/`.
- `--contrib` / `--deprecated`: Mark command metadata for `fx help` and `fx
  helpdoc`.
- `-f` / `--force`: Update an existing registry entry in place.
- `fx registry list`, `fx registry remove <name>`, and `fx registry check`:
  Inspect, delete, and validate entries across all discovered registries.

Categories must match the exact strings enforced by `fx registry check` (note
that `"Run, inspect and debug"` intentionally omits an Oxford comma). See the
[templates and schema reference](references/templates_and_schema.md) for the
full category list, schema rules, and vendor precedence order.

### Migrating a legacy devshell command

When migrating an existing command from `//tools/devshell/<cmd>` or
`//tools/devshell/contrib/<cmd>` (see
[`tools/devshell/migration/README.md`](../../../migration/README.md) for the
full migration workflow and rename-history rules):

1.  For a 1:1 script migration (`fx_script_host_tool` or `"script"` mode), move
    the legacy script with `git mv` instead of deleting and recreating it so Git
    preserves rename history. Keep the cutover CL strictly to `git mv` plus
    minimal `fx_script_host_tool` wiring; put `--dry-run`, portability rewrites,
    new helpers (including `vars.sh` replacements), refactors, and behavior
    fixes in a separate prep or follow-on CL.
    - For short scripts where even minimal `fx_script_host_tool` wiring edits
      drop similarity below Git's default 50% threshold, land a pure `git mv`
      (`R100`) commit/CL first (without leaving a stub or symlink at the old
      path; remove its `legacy_commands_allowlist.json` entry, rename any
      `direct_prebuilt_allowlist.json` key, and temporarily register it via `fx
      registry add --script`), then apply cutover edits and switch to the Bazel
      target with `fx registry add -f` in a follow-on commit/CL.
    - Thin wrapper replacements are exempt when there is no 1:1 moved script
      (for example, deleting a `.fx` wrapper or thin forwarding script and
      pointing `fx_host_tool` at an existing compiled binary or
      `cipd_prebuilt_file`, or `fx_script_host_tool` at an existing script in
      place).
2.  Register the replacement via `fx registry add`, and remove the legacy path
    from `legacy_commands_allowlist.json` in the same CL that moves or deletes
    it.
3.  Update `tools/devshell/OWNERS` if it had per-file rules for removed files.
4.  If your migration eliminated legacy direct `//prebuilt` references, remove
    or decrement the corresponding entry in
    `build/prebuilt/on_demand_migration/shac/direct_prebuilt_allowlist.json`.
5.  For 1:1 script moves, verify rename detection at Git's default threshold
    before uploading and before marking ready for review: confirm `git diff -M
    --summary origin/main..HEAD` (or `git show -M --summary <move-commit>` for a
    stacked pure-move CL) reports a rename, `git log --follow --oneline
    --name-status -n 5 -- <new-path>` traces back to the legacy script path, and
    Gerrit's revision files JSON (e.g. `files --json`, or the Gerrit UI) shows
    `"status": "R"` with `old_path` set.

## Writing hermetic host tests

Add a `host_py_test` (from `//build/bazel/rules/host_tests:host_py_test.bzl`)
with `data = [":<fx_host_tool_target>"]`, `imports = ["."]`, and
`target_compatible_with = HOST_OS_CONSTRAINTS`:

1.  Locate the launcher from `TEST_SRCDIR` or `RUNFILES_DIR`: `Path(base) /
    "_main" / "<pkg>/<name>"` (or `"<pkg>/<name>/<tool_name>"` when `tool_name
    != name`).
2.  Run the launcher with a scrubbed environment (`{"PATH": "/usr/bin:/bin"}`)
    to prove it does not depend on ambient prebuilt or host tools.
3.  If the tool uses `runtime_tools`, verify `<tool>.runtime_dir/.bin/<dep>` is
    executable and confirm a poisoned stub binary earlier on `PATH` is ignored.
4.  Verify `-h` and `--help` exit 0 with expected usage text.
5.  For compiled tools, verify `<tool>.runtime_dir/sources.manifest` and
    `packages.manifest` list key main-repo source files and `BUILD.bazel`
    packages.
6.  Add the `host_py_test` target to `//tools/devshell/host_tools:host_tests`
    (for devshell tools, matching `get_main_pb_path` and `get_src_dir`), or wire
    it into a package `test_suite(name = "host_tests", ...)` referenced by
    `//tools:host_tests` (for general tools under `//tools/<tool>/`).

## Verification loop and debugging

Run the full Build, Lint, and Test loop before committing:

```posix-terminal
fx registry check
fx bazel test --config=host //path/to/pkg:<test_target>
FX_OUTPUT_REGISTRY_ACTIONS=1 fx <cmd> --help
FX_OUTPUT_REGISTRY_ACTIONS=1 fx --no-build <cmd> --help
fx help <cmd>
fx format-code
fx lint
```

- When changing devshell host tools or registry entries, also run `fx bazel test
  --config=host //tools/devshell/host_tools:host_tests` and `fx self-test
  subcommands/fx_helpdoc_test` (plus `fx self-test
  fx-internal/fx_registered_host_tool_test` if touching dispatch or registry
  logic).
- `fx format-code` and `fx lint` must be run from the git repository root of
  your edits (`//` or `//vendor/<vendor>`). `fx lint` executes SHAC
  `check_fx_host_tools_registry` and `check_no_new_direct_prebuilts`.
- Do not write scratch logs or temporary files into the Fuchsia checkout; write
  diagnostics to `/tmp` or the conversation scratch directory.

### Debugging staging and cache invalidation

- Target-mode tools stage to `out/_fx_host_tools/<cmd>` and
  `out/_fx_host_tools/<cmd>.runtime_dir/` (or
  `out/_fx_host_tools/vendor/<vendor>/...`), with stamps in
  `out/_fx_host_tools/.stamps/` and Bazel failure logs in
  `out/_fx_host_tools/.bazel_logs/`.
- Pass global `fx` flags before the subcommand name: `fx --build <cmd>` forces a
  rebuild; `fx --no-build <cmd>` skips building and uses the staged binary.
- Prefix invocations with `FX_OUTPUT_REGISTRY_ACTIONS=1` to inspect why `fx`
  rebuilt or skipped building a tool.

### Self-review and commit handoff

Before committing, run a deep self-review using [review] (`deep` mode) and
format your commit message with [fuchsia-commit-message-auditor][cma]. Ask the
user for confirmation before running `jiri upload` or `git push`.

[review]: ../../../../../.agents/skills/review/SKILL.md
[cma]: ../../../../../.agents/skills/fuchsia-commit-message-auditor/SKILL.md
