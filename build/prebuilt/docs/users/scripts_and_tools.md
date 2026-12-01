# Using Prebuilts in Scripts and Host Tools

Never add hardcoded raw `//prebuilt/...`, relative `prebuilt/...`, or
`${PREBUILT_...}` paths to Python, Bash, or compiled host tools. Raw checkout
paths break in on-demand prebuilt workspaces and fail SHAC's
`check_no_new_direct_prebuilts` presubmit check.

Choose the pattern below that matches how your script or tool is invoked.

## Quick Pattern Selection

-   **Build action script or host test (`.py`, `.sh`)**: Accept the prebuilt
    binary or asset path as a CLI argument (or environment variable) and wire
    the centralized `//build/prebuilt/...` target from `BUILD.bazel` or
    `BUILD.gn`.
-   **New `fx` subcommand or repeatable developer script**: Package the script
    with `fx_script_host_tool` (or `fx_host_tool` for a compiled or CIPD
    binary), declare `runtime_tools = ["//build/prebuilt/..."]`, register it
    via `fx registry add`, and execute `"${FX_RUNTIME_TOOLS_DIR}/<tool>"`.
-   **Existing legacy `tools/devshell/` script**: Declare prebuilt dependencies
    in `#### PREBUILTS=` headers (or `#### EXECUTABLE=` for legacy `.fx`
    wrappers) and resolve them via `get_prebuilts_from_metadata` without adding
    `${PREBUILT_...}` to the script body, or migrate to `fx_script_host_tool`.
    Do not add new legacy scripts directly under `tools/devshell/`.
-   **Standalone ad-hoc checkout helper (outside `fx` and builds)**: Prefer
    promoting repeatable helpers to `fx_script_host_tool`. If a checked-in
    script must run directly from the checkout, accept an explicit tool path
    override (for example, `--tool` or an environment variable) rather than
    hardcoding `prebuilt/...` paths inside the script (which fails SHAC).
    Callers can ensure the package is fetched via
    `.jiri_root/bin/jiri fetch-package` before invoking the script.

## 1. Build-Action Scripts and Host Tests

Keep build and test scripts completely decoupled from checkout layout: the
script should never construct a path under `prebuilt/` itself.

### Script Side (Python Example)

```python
import argparse
import pathlib
import subprocess


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--tool", type=pathlib.Path, required=True)
    parser.add_argument("--input", type=pathlib.Path)
    parser.add_argument("--output", type=pathlib.Path)
    args = parser.parse_args()

    cmd = [str(args.tool)]
    if args.input is not None:
        cmd.append(str(args.input))
    if args.output is not None:
        cmd.extend(["-o", str(args.output)])
    subprocess.run(cmd, check=True)
    return 0
```

### Wiring from Bazel

For `host_py_test`, pass test arguments via `test_args` (not `args`, which
`host_py_test` rejects) and runtime inputs via `test_data` (not `data`). Set
`main_callable = "main"` when calling a `def main() -> int:` entry point
(omitting `main_callable` defaults to `"unittest.main"`). Because Fuchsia host
test wrappers change directory into `<test>.runtime_dir` while staging plain
`test_data` runfiles under `<entry_point>.runfiles/_main/<short_path>`, choose
one of two patterns instead of `$(rootpath ...)`:

-   **Plain CWD-relative path (files only, matches the `argparse` script
    above)**: Wrap a `cipd_prebuilt_file` with `host_test_data_files` (from
    `//build/bazel/rules/host_tests:host_test_data.bzl`) so it is staged at a
    known path relative to `<test>.runtime_dir`. (`host_test_data_files` and
    `host_test_data_map` accept files only, not `cipd_prebuilt_directory`.)

    ```starlark
    load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
    load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")
    load("//build/bazel/rules/host_tests:host_test_data.bzl", "host_test_data_files")

    host_test_data_files(
        name = "my_tool_data",
        testonly = True,
        srcs = ["//build/prebuilt/third_party/my_tool:my_tool"],
        dest_dir = "tools",
        target_compatible_with = HOST_OS_CONSTRAINTS,
    )

    host_py_test(
        name = "my_script_test",
        srcs = ["my_script_test.py"],
        main = "my_script_test.py",
        main_callable = "main",
        target_compatible_with = HOST_OS_CONSTRAINTS,
        test_args = ["--tool=tools/my_tool"],
        test_data = [":my_tool_data"],
    )
    ```

-   **Runfiles lookup (works for both `cipd_prebuilt_file` and
    `cipd_prebuilt_directory`)**: Pass the prebuilt label directly in
    `test_data`, expand it in `test_args` with
    `"--tool=$(rlocationpath //build/prebuilt/third_party/my_tool:my_tool)"`,
    depend on `"@rules_python//python/runfiles"`, and resolve `args.tool` in
    Python with `runfiles.Create().Rlocation(...)`.

For a `genrule`, put the prebuilt target in `tools` and expand its path with
`$(execpath //build/prebuilt/...)` in `cmd`. For a `compiled_action`, its
singular `tool` attribute requires an executable built target (not a
`cipd_prebuilt_file`); pass any auxiliary prebuilt inputs in `srcs` and expand
them with `$(execpath //build/prebuilt/...)` in `args`.

### Wiring from GN

Depend on the centralized `cipd_prebuilt()` target, list
`${cipd_prebuilt_root}/prebuilt/...` in `inputs` (or `host_test_data.sources`),
and pass `rebase_path(..., root_build_dir)` in `args`. See
[Using Prebuilts in Bazel and GN Builds](build_targets.md#3-gn-targets) for a
full GN example.

## 2. New `fx` Subcommands and Developer Scripts

For any developer-facing `.py` or `.sh` script that shells out to a prebuilt
binary, package it with `fx_script_host_tool` and register it with
`fx registry`. See
[`//tools/devshell/.agents/skills/fx-host-tool/SKILL.md`](/tools/devshell/.agents/skills/fx-host-tool/SKILL.md)
for the complete packaging, registration, and hermetic test workflow.

### Declaring `runtime_tools` in `BUILD.bazel`

```starlark
load("//build/bazel/rules/host:defs.bzl", "fx_script_host_tool")

package(default_applicable_licenses = ["//:license"])

fx_script_host_tool(
    name = "my-helper",
    runtime_tools = ["//build/prebuilt/third_party/my_tool:my_tool"],
    script = "my_helper.sh",
    visibility = ["//tools/devshell:__subpackages__"],
)
```

For shared host tools still defined in the transitional
`//build/prebuilt/cipd/BUILD.bazel` package (such as `//build/prebuilt/cipd:jq`),
reference those labels until they migrate into mirrored
`//build/prebuilt/<path>` directories.

Register the tool so `fx my-helper` builds and stages its runtime tools on
demand:

```bash
fx registry add my-helper //tools/my_helper:my-helper \
  -c "Build" \
  -s "Short summary under 70 characters"
```

### Invoking Bundled Tools at Runtime

Registered tools execute with an isolated `PATH` (`FX_INJECT_PREBUILT_PATHS=0`)
and export `FX_RUNTIME_TOOLS_DIR` pointing to `<tool>.runtime_dir/.bin`.
Always invoke bundled prebuilts through `FX_RUNTIME_TOOLS_DIR` so the script
never accidentally picks up an unbundled host binary:

-   **Shell script (`.sh`)**:

    ```bash
    #!/bin/bash
    set -euo pipefail

    readonly tool="${FX_RUNTIME_TOOLS_DIR:?FX_RUNTIME_TOOLS_DIR must be set}/my_tool"
    exec "${tool}" "$@"
    ```

-   **Python script (`.py`)**:

    ```python
    import os
    import pathlib
    import subprocess
    import sys

    runtime_dir = os.environ.get("FX_RUNTIME_TOOLS_DIR")
    if not runtime_dir:
        raise RuntimeError("FX_RUNTIME_TOOLS_DIR must be set")
    tool = pathlib.Path(runtime_dir) / "my_tool"
    sys.exit(subprocess.call([str(tool), *sys.argv[1:]]))
    ```

-   **Python interpreter**: Do not hardcode `prebuilt/third_party/python3/...`.
    Bazel `fx_script_host_tool` packages `.py` entrypoints with the configured
    Python runtime automatically; standalone direct scripts should use the
    `#!/usr/bin/env fuchsia-vendored-python` shebang.

## 3. Existing Legacy `tools/devshell/` Scripts

Do not add new legacy scripts directly under `//tools/devshell/<cmd>` or new
`.fx` metadata wrappers. When maintaining an existing legacy devshell script,
note that SHAC's `check_no_new_direct_prebuilts` still counts `${PREBUILT_...}`
and `prebuilt/...` tokens on every non-comment line (including inside
`fx-ensure-prebuilt`), so adding a new `${PREBUILT_...}` reference in the
script body fails presubmit.

-   Declare prebuilt dependencies in the header metadata block (`#### PREBUILTS=`
    for shell scripts; `#### EXECUTABLE=` applies only to legacy `.fx` metadata
    wrappers) and resolve them via `get_prebuilts_from_metadata` into a local
    variable or array (avoiding `${PREBUILT_...}` tokens in the script body;
    see `//tools/devshell/contrib/download-cas-packages` for an in-tree
    example):

    ```bash
    #### PREBUILTS=${PREBUILT_JQ}
    ...
    mapfile -t _declared_prebuilts < <(get_prebuilts_from_metadata "${BASH_SOURCE[0]}")
    if [[ "${#_declared_prebuilts[@]}" -gt 0 ]]; then
      fx-ensure-prebuilt "${_declared_prebuilts[@]}"
    fi
    readonly jq_bin="${_declared_prebuilts[0]}"
    "${jq_bin}" "$@"
    ```

    `fx-ensure-prebuilt` is currently a validation and logging placeholder
    pending direct `jiri fetch-package` invocation. For new conditional
    prebuilt dependencies, migrate the command to `fx_script_host_tool`.

-   See [`//tools/devshell/README.md`](/tools/devshell/README.md) for the full
    legacy metadata reference.

## 4. Standalone Ad-Hoc Scripts Outside `fx`

If a developer helper script runs outside `fx` and outside GN/Bazel (for
example, a manual code-generation script invoked directly from the shell):

-   Prefer migrating it to a registered `fx_script_host_tool` whenever it is a
    repeatable developer workflow so its prebuilt dependencies are fetched and
    isolated automatically.
-   If it must stay standalone, accept an explicit tool path via a CLI flag
    (`--tool`) or environment variable rather than hardcoding `//prebuilt/...`.
    Callers can ensure a specific package is present via
    `.jiri_root/bin/jiri fetch-package <checkout-relative-prebuilt-path>` or
    build the corresponding `//build/prebuilt/...` target first.

## 5. Common Pitfalls

-   **Hardcoding `$FUCHSIA_DIR/prebuilt/...` or `Path(fuchsia_dir) / "prebuilt/..."`**:
    Triggers `check_no_new_direct_prebuilts` in SHAC and fails in checkouts
    where packages are fetched on demand.
-   **Calling a bare tool name on `PATH`**: In `fx_script_host_tool`, prefer
    `"${FX_RUNTIME_TOOLS_DIR}/<tool>"` over bare `<tool>` so tests and
    workstations fail loudly if `runtime_tools` is missing an entry instead of
    silently using a host-installed binary from `/usr/bin`.
-   **Ignoring host platform constraints**: Verify the CIPD package's
    `platforms="..."` attribute in `//manifests/` before assuming a binary
    exists on non-`linux-x64` hosts (such as `linux-arm64`).
-   **Testing with an unscrubbed environment**: In `host_py_test`, run your
    tool with a minimal `PATH` (such as `{"PATH": "/usr/bin:/bin"}`) to prove
    it relies only on declared `runtime_tools` or CLI arguments.
