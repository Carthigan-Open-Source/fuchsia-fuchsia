# Templates and schema reference for fx host tools

## Registry schema and validation rules

Core registrations live in `//tools/devshell/fx_host_tools.json`. Vendor
registrations live in `//vendor/<vendor>/scripts/devshell/fx_host_tools.json`.

### Allowed entry keys

Keys at both the top level and inside each command object must be sorted
alphabetically with 4-space JSON indentation (maintained automatically by
`fx registry add`).

| Key | Required | Format and constraints |
| --- | --- | --- |
| `category` | Recommended | Optional in `fx registry check` (defaults to `Other`); when set, must be one of the exact category strings listed below. |
| `summary` | Recommended | Optional in `fx registry check`; when set, must be a single non-empty line with no tabs or newlines (keep under 70 characters for `fx help` tables). |
| `target` | XOR `script` | Bazel label `//<pkg>:<target>` whose `<pkg>/BUILD.bazel` exists. |
| `script` | XOR `target` | Checkout path `//<path/to/script>` that exists on disk. |
| `contrib` | No | Boolean (`true` marks command as contrib; omit when `false`). |
| `deprecated` | No | Boolean (`true` marks command as deprecated; omit when `false`). |
| `inject_prebuilt_paths` | No | Boolean temporary migration bridge (`PREBUILT_ALL_PATHS`); omit for new tools. |

Command names must match `^[a-z0-9][a-z0-9_-]*$`. In vendor registries, every
entry's `target` or `script` must start with `//vendor/<vendor>/`.

### Valid categories

Use one of these exact strings (matching `Category` in
`//tools/devshell/fx_cli/registry.py`):

- `Build`
- `Configuration`
- `Device discovery`
- `Device management`
- `Documentation`
- `Other`
- `Run, inspect and debug` (intentionally omits the Oxford comma)
- `Software delivery`
- `Source tree`
- `Testing`
- `Unknown`

### Command lookup precedence

`fx` resolves subcommands in strict 5-level vendor-first order:

1.  Vendor registered (`//vendor/*/scripts/devshell/fx_host_tools.json`)
2.  Vendor legacy (`//vendor/*/scripts/devshell/{,contrib/}<cmd>{,.fx}`)
3.  Core registered (`//tools/devshell/fx_host_tools.json`)
4.  Core legacy (`//tools/devshell/{,contrib/}<cmd>{,.fx}`)
5.  Build output host tools (`$FUCHSIA_BUILD_DIR/host-tools/<cmd>`)

If two vendors register the same command name, `fx` fails and asks the user to
disambiguate with `fx vendor <vendor> <cmd>`.

### Caching and rebuild invalidation

For target-mode tools, `fx_host_tool` emits `sources.manifest` and
`packages.manifest` inside `<tool>.runtime_dir/` by walking transitive main-repo
dependencies (excluding `third_party/` and `prebuilt/`). Compiled targets (and
scripts whose `runtime_tools` include compiled targets) also write
`.always_build`. On warm runs, `fx` skips invoking Bazel when the stamp file,
recorded source hashes, `BUILD.bazel` packages, lockfiles, and staged symlinks
remain unchanged.

## Template 1: Compiled Rust tool and test

`BUILD.bazel` (modeled on `//tools/cmc/BUILD.bazel`):

```starlark
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host:defs.bzl", "fx_host_tool", "rustc_binary_host_tool")
load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")

package(default_applicable_licenses = ["//:license"])

rustc_binary_host_tool(
    name = "my_tool",
    srcs = ["src/main.rs"],
    edition = "2024",
    deps = [
        "//third_party/rust_crates/vendor:argh",
    ],
)

fx_host_tool(
    name = "fx_my_tool",
    binary = ":my_tool",
    tool_name = "my-tool",
    visibility = ["//visibility:private"],
)

host_py_test(
    name = "fx_my_tool_test",
    srcs = ["fx_my_tool_test.py"],
    data = [":fx_my_tool"],
    imports = ["."],
    target_compatible_with = HOST_OS_CONSTRAINTS,
    visibility = ["//tools:__subpackages__"],
)

test_suite(
    name = "host_tests",
    tests = [":fx_my_tool_test"],
    visibility = ["//tools:__subpackages__"],
)
```

`fx_my_tool_test.py`:

```python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os
import subprocess
import unittest
from pathlib import Path


def _find_tool_launcher() -> Path:
    # When tool_name != name, outputs live at <pkg>/<name>/<tool_name>.
    rel = "tools/my_tool/fx_my_tool/my-tool"
    candidates: list[Path] = []
    for env_var in ("TEST_SRCDIR", "RUNFILES_DIR"):
        base = os.environ.get(env_var)
        if base:
            candidates.append(Path(base) / "_main" / rel)
    candidates.extend((Path(rel), Path("_main") / rel))
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise FileNotFoundError(f"Could not find launcher in {candidates}")


class MyToolHostTests(unittest.TestCase):
    def test_help_with_scrubbed_path(self) -> None:
        launcher = _find_tool_launcher()
        for flag in ("-h", "--help"):
            with self.subTest(flag=flag):
                proc = subprocess.run(
                    (str(launcher), flag),
                    env={"PATH": "/usr/bin:/bin"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)

    def test_manifests_present(self) -> None:
        launcher = _find_tool_launcher()
        runtime_dir = launcher.parent / "my-tool.runtime_dir"
        self.assertTrue((runtime_dir / "sources.manifest").is_file())
        self.assertTrue((runtime_dir / "packages.manifest").is_file())


if __name__ == "__main__":
    unittest.main()
```

## Template 2: Shell script with CIPD runtime tools

`BUILD.bazel` (modeled on
`//tools/devshell/host_tools/get_main_pb_path/BUILD.bazel`):

```starlark
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host:defs.bzl", "fx_script_host_tool")
load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")

package(default_applicable_licenses = ["//:license"])

fx_script_host_tool(
    name = "my-script",
    runtime_tools = ["//build/prebuilt/cipd:jq"],
    script = "my_script.sh",
    visibility = ["//tools/devshell:__subpackages__"],
)

host_py_test(
    name = "my_script_test",
    srcs = ["my_script_test.py"],
    data = [":my-script"],
    imports = ["."],
    target_compatible_with = HOST_OS_CONSTRAINTS,
    visibility = ["//tools:__subpackages__"],
)
```

Self-contained shell script preamble (`my_script.sh`, no `vars.sh`):

```bash
#!/bin/bash
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

## usage: fx my-script [args...]
##
## Short description of what the command does.

set -euo pipefail

if [[ "${1:-}" == "-h" || "${1:-}" == "--help" ]]; then
  sed -n -e 's/^## //p' -e 's/^##$//p' "$0"
  exit 0
fi

if [[ -z "${FUCHSIA_DIR:-}" ]]; then
  _dir="$(cd "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")" >/dev/null 2>&1 && pwd || pwd)"
  while [[ "${_dir}" != "/" ]]; do
    if [[ -f "${_dir}/.fx-root" || -d "${_dir}/.jiri_root" ]]; then
      FUCHSIA_DIR="${_dir}"
      break
    fi
    _dir="$(dirname "${_dir}")"
  done
  unset _dir
fi

rel_build_dir="${FUCHSIA_BUILD_DIR:-${_FX_BUILD_DIR:-${FUCHSIA_BUILD_DIR_FROM_FX:-}}}"
if [[ -z "${rel_build_dir}" && -n "${FUCHSIA_DIR:-}" && -f "${FUCHSIA_DIR}/.fx-build-dir" ]]; then
  rel_build_dir="$(tr -d '\r\n' < "${FUCHSIA_DIR}/.fx-build-dir")"
fi
rel_build_dir="${rel_build_dir#//}"
if [[ -z "${rel_build_dir}" ]]; then
  echo >&2 "ERROR: Cannot find build directory; run \"fx set\" first."
  exit 1
fi
if [[ "${rel_build_dir}" == /* ]]; then
  FUCHSIA_BUILD_DIR="${rel_build_dir}"
elif [[ -n "${FUCHSIA_DIR:-}" ]]; then
  FUCHSIA_BUILD_DIR="${FUCHSIA_DIR}/${rel_build_dir}"
else
  echo >&2 "ERROR: FUCHSIA_DIR is unset and build directory is relative: ${rel_build_dir}"
  exit 1
fi

if [[ -z "${FX_RUNTIME_TOOLS_DIR:-}" || ! -x "${FX_RUNTIME_TOOLS_DIR}/jq" ]]; then
  echo >&2 "ERROR: Missing bundled jq runtime tool in FX_RUNTIME_TOOLS_DIR."
  exit 1
fi
readonly jq_bin="${FX_RUNTIME_TOOLS_DIR}/jq"
```

## Template 3: Python script with library deps

`BUILD.bazel`:

```starlark
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("@rules_python//python:defs.bzl", "py_library")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load("//build/bazel/rules/host:defs.bzl", "fx_script_host_tool")
load("//build/bazel/rules/host_tests:host_py_test.bzl", "host_py_test")

package(default_applicable_licenses = ["//:license"])

py_library(
    name = "helpers",
    srcs = ["helpers.py"],
    imports = ["."],
    target_compatible_with = HOST_OS_CONSTRAINTS,
)

fx_script_host_tool(
    name = "my-py-tool",
    deps = [":helpers"],
    runtime_tools = ["//build/prebuilt/cipd:gn"],
    script = "my_py_tool.py",
    visibility = ["//tools/devshell:__subpackages__"],
)

host_py_test(
    name = "my_py_tool_test",
    srcs = ["my_py_tool_test.py"],
    data = [":my-py-tool"],
    imports = ["."],
    target_compatible_with = HOST_OS_CONSTRAINTS,
    visibility = ["//tools:__subpackages__"],
)
```

## Template 4: Adding a centralized CIPD tool

If your tool needs a CIPD prebuilt not yet exported under `//build/prebuilt/`
(including the transitional targets still in `//build/prebuilt/cipd/BUILD.bazel`),
add a new mirrored package under `//build/prebuilt/<path>/BUILD.bazel` (for
example, `//build/prebuilt/third_party/my_prebuilt/BUILD.bazel`) instead of
adding to `//build/prebuilt/cipd/BUILD.bazel` or referencing `//prebuilt/...`
directly:

```starlark
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("@fuchsia_build_config//:defs.bzl", "build_config")
load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
load(
    "//build/bazel/rules:cipd_prebuilt.bzl",
    "cipd_prebuilt_directory",
    "cipd_prebuilt_file",
)

package(default_applicable_licenses = ["//:license"])

cipd_prebuilt_file(
    name = "my_prebuilt",
    path = "//prebuilt/third_party/my_prebuilt/%s/bin/my_prebuilt" % build_config.host_tag,
    target_compatible_with = HOST_OS_CONSTRAINTS,
    visibility = ["//tools/my_tool:__pkg__"],
)
```

Use `cipd_prebuilt_directory` when a prebuilt package contains multiple
executables or shared libraries under a `bin/` directory; `fx_host_tool`
automatically symlinks every executable inside that directory (or its `bin/`
subdirectory) into `FX_RUNTIME_TOOLS_DIR`.
