# Using Prebuilts in Bazel and GN Builds

This guide explains how to consume an existing CIPD prebuilt from a Bazel or GN
target and how to add a new centralized target under `//build/prebuilt/`. For
scripts, host tests, and `fx` subcommands that execute prebuilt binaries, see
[Using Prebuilts in Scripts and Host Tools](scripts_and_tools.md).

## 1. Check for an Existing Centralized Package First

Before declaring any new `cipd_prebuilt*` rule, check whether a centralized
package already exists under `//build/prebuilt/<path>` mirroring
`//prebuilt/<path>` (for example,
[`//build/prebuilt/third_party/pyrefly/BUILD.bazel`](/build/prebuilt/third_party/pyrefly/BUILD.bazel),
[`//build/prebuilt/third_party/jq/BUILD.bazel`](/build/prebuilt/third_party/jq/BUILD.bazel),
or
[`//build/prebuilt/connectivity/bluetooth/bt-host/BUILD.gn`](/build/prebuilt/connectivity/bluetooth/bt-host/BUILD.gn)).

-   **If a target already exists**: Depend on that label directly and add your
    consumer package to its `visibility` list if needed.
-   **If no target exists yet**: For public prebuilts, create a mirrored
    package under `//build/prebuilt/<path>/BUILD.bazel` and/or `BUILD.gn`. Do
    not scatter duplicate `cipd_prebuilt*()` rules inside `//src/` or
    `//tools/`. For private vendor prebuilts, keep `cipd_prebuilt*()` targets
    in the corresponding vendor repository (never add private vendor paths
    under public `//build/prebuilt/`).

## 2. Bazel Targets

### Declaring a Centralized Bazel Prebuilt

Create `//build/prebuilt/<path>/BUILD.bazel` mirroring `//prebuilt/<path>`.

-   **Single file (`cipd_prebuilt_file`)**:

    ```starlark
    # Copyright 2026 The Fuchsia Authors. All rights reserved.
    # Use of this source code is governed by a BSD-style license that can be
    # found in the LICENSE file.

    load("@fuchsia_build_config//:defs.bzl", "build_config")
    load("//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")
    load("//build/bazel/rules:cipd_prebuilt.bzl", "cipd_prebuilt_file")

    package(default_applicable_licenses = ["//:license"])

    cipd_prebuilt_file(
        name = "my_tool",
        path = "//prebuilt/third_party/my_tool/%s/bin/my_tool" % build_config.host_tag,
        target_compatible_with = HOST_OS_CONSTRAINTS,
        visibility = ["//tools/my_consumer:__pkg__"],
    )
    ```

-   **Directory tree (`cipd_prebuilt_directory`)**:

    ```starlark
    load("//build/bazel/rules:cipd_prebuilt.bzl", "cipd_prebuilt_directory")

    package(default_applicable_licenses = ["//:license"])

    cipd_prebuilt_directory(
        name = "assets",
        path = "//prebuilt/third_party/my_assets",
        visibility = ["//src/my_consumer:__pkg__"],
    )
    ```

-   **Key Bazel authoring rules**:
    -   **License header**: Every `BUILD.bazel` under `//build/prebuilt/` must
        include `package(default_applicable_licenses = ["//:license"])`. If a
        prebuilt carries its own license file, load `license()` from
        `@rules_license//rules:license.bzl`, fetch the license file with a
        separate `cipd_prebuilt_file(name = "license_text", applicable_licenses = [], path = "//prebuilt/.../LICENSE")`
        target, define `license(name = "license", package_name = "...", license_text = ":license_text", ...)`,
        and attach `applicable_licenses = [":license"]` to the prebuilt asset
        targets.
    -   **Narrow visibility**: Scope `visibility` to the exact consumer
        package(s). Never use `"//visibility:public"`. Non-third-party consumer
        packages must keep `package(default_applicable_licenses = ["//:license"])`
        to satisfy SHAC's `bazel_no_missing_default_licenses` check (attaching
        target-level `applicable_licenses` where needed). Only allowlisted
        third-party packages in `//build/bazel/shac/bazel_no_missing_default_licenses.json` may
        override `package(default_applicable_licenses = ...)`; when such a
        package invokes a Bazel symbolic macro (such as `resource` or
        `fuchsia_package_resource`), the `license()` target must also be
        visible to the macro's declaring package (for example,
        `//build/bazel/rules/packages:__pkg__` or
        `@fuchsia_rules_common//packages:__pkg__`).
    -   **Platform constraints**: Check the package's `platforms="..."` entry in
        `//manifests/` and set `target_compatible_with` accordingly: use
        `HOST_OS_CONSTRAINTS` or `["@platforms//os:linux"]` for multi-arch
        Linux (`linux-amd64,linux-arm64`) packages, and
        `["@platforms//cpu:x86_64", "@platforms//os:linux"]` for
        `linux-amd64`-only packages.
    -   **Shared directory prefixes**: If multiple `cipd_prebuilt_file` targets
        in one package reference files inside a shared CIPD directory or would
        collide on output paths, set the `out` attribute explicitly.
    -   **Explicit targets**: Avoid top-level `[... for ...]` list
        comprehensions in `BUILD.bazel` files, and never `load()` `.bzl` files
        from `//src/`.

### Consuming a Bazel Prebuilt

Reference the centralized label in `tools`, `srcs`, or `test_data` depending on
the consumer rule:

-   **Build actions (`genrule`, `compiled_action`)**: Pass `$(execpath //build/prebuilt/...)`
    on the command line (using `tools` in `genrule`, or `srcs` in
    `compiled_action`):

    ```starlark
    genrule(
        name = "generate_output",
        srcs = ["input.json"],
        outs = ["output.json"],
        cmd = "$(execpath //build/prebuilt/third_party/my_tool:my_tool) $< > $@",
        tools = ["//build/prebuilt/third_party/my_tool:my_tool"],
    )
    ```

-   **C++ and Rust targets**: Expose prebuilt headers via `hdrs` / `includes`
    in C++ rules, and pass prebuilt asset paths to Rust compilation or tests
    via `rustc_env` paired with `compile_data` or `data`.
-   **Host tests**: Use `host_test_data_files()` / `host_test_data_map()` for
    working-directory-relative paths in `host_test` / `host_py_test`, or pass
    `$(rlocationpath //build/prebuilt/...)` when resolving runfiles via a
    runfiles library (see
    [Using Prebuilts in Scripts and Host Tools](scripts_and_tools.md)).
-   **Starlark custom rules**: `cipd_prebuilt_file` returns
    `DefaultInfo(files = ...)` without setting `DefaultInfo(executable = ...)`,
    so setting `executable = True` on `attr.label` fails Bazel analysis.
    Instead, declare `attr.label(..., allow_single_file = True, cfg = "exec")`
    for host tools (or `allow_single_file = True` for data assets) and pass
    `ctx.file._tool` directly to `ctx.actions.run(executable = ctx.file._tool, ...)`
    (see `_dtc` in `//build/bazel/rules/devicetree/dts_common.bzl` or `_pyrefly`
    in `//build/bazel/aspects/pyrefly.bzl`).

## 3. GN Targets

### Declaring a Centralized GN Prebuilt

Create `//build/prebuilt/<path>/BUILD.gn` mirroring `//prebuilt/<path>`:

```gn
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import("//build/prebuilt/cipd_prebuilt.gni")

cipd_prebuilt("my_tool") {
  paths = [ "//prebuilt/third_party/my_tool/${host_platform}/bin/my_tool" ]
  visibility = [ "//tools/my_consumer:*" ]
}
```

-   **Multiple files**: `paths` accepts a list of one or more `//prebuilt/...`
    paths (without trailing slashes).
-   **Toolchain behavior**: `cipd_prebuilt()` fetches and stages only in
    `default_toolchain` and exposes a forwarding `group()` in all other
    toolchains, so downstream targets can depend on it from any toolchain
    without duplicating fetches.
-   **Licensing**: When a GN prebuilt ships its own license file (or nested
    `.spdx.json` document), declare `cipd_prebuilt_license("license")` (from
    `//build/prebuilt/cipd_prebuilt.gni`) with `public_package_name` and
    `paths = [ "//prebuilt/.../<LICENSE>" ]` (plus optional
    `extra_license_files` for checked-in `NOTICE.fuchsia` files outside
    `//prebuilt/`), and attach `applicable_licenses = [ ":license" ]` on the
    prebuilt targets. For multi-architecture packages, declare separate
    per-architecture `cipd_prebuilt_license()` targets so builds only fetch the
    active architecture. Prefer `cipd_prebuilt_license()` over wiring
    `license()` and `cipd_prebuilt()` manually; any `cipd_prebuilt()` or other
    generator target listed in a `license()` target's `deps` must set
    `applicable_licenses = [ "//build/licenses:no_license" ]` because SPDX
    metadata collection walks `license()` `deps` and file-scoped
    `applicable_licenses` applies to sibling targets (omitting `no_license`
    causes recursive license lookup errors or GN dependency cycles).

### Consuming a GN Prebuilt

Downstream GN targets must do **both** of the following:

1.  Import `//build/prebuilt/cipd_prebuilt.gni` to bring `cipd_prebuilt_root`
    into scope.
2.  Add the centralized target to `deps` **and** reference the staged output
    path `${cipd_prebuilt_root}/prebuilt/...` in `inputs` / `sources` and
    `args` (never raw `//prebuilt/...`).

```gn
import("//build/prebuilt/cipd_prebuilt.gni")

action("generate_output") {
  script = "generate.py"
  deps = [ "//build/prebuilt/third_party/my_tool" ]
  _tool = "${cipd_prebuilt_root}/prebuilt/third_party/my_tool/${host_platform}/bin/my_tool"
  inputs = [
    _tool,
    "input.json",
  ]
  outputs = [ "$target_gen_dir/output.json" ]
  args = [
    "--tool",
    rebase_path(_tool, root_build_dir),
    "--input",
    rebase_path("input.json", root_build_dir),
    "--output",
    rebase_path(outputs[0], root_build_dir),
  ]
}
```

-   **C++ and Rust targets**: For C++ headers staged by `cipd_prebuilt()`, add
    the target to `deps` and add `${cipd_prebuilt_root}/prebuilt/...` to
    `include_dirs`. For Rust targets reading staged assets at compile time, add
    the target to `deps`, list the staged path in `inputs`, and pass it via
    `rustenv`.
-   **Host-platform guards**: If a CIPD package in `//manifests/` is restricted
    to `platforms="linux-amd64"`, guard the GN dependency with
    `if (host_os == "linux" && host_cpu == "x64")` so non-`linux-x64` host
    builds (such as `linux-arm64`) do not fail.
-   **`host_test_data()`**: Passing `${cipd_prebuilt_root}/prebuilt/...` in
    `sources` alongside `deps = [ "//build/prebuilt/..." ]` records the staged
    path in `test_runtime_deps` for isolated test execution (pass the staged
    path to the test via `rustenv`, args, or env vars rather than reading
    `//prebuilt/...` directly).

## 4. Dual-Built (`bazel2gn`) Directories

When a directory maintains both `BUILD.bazel` and `BUILD.gn`, `bazel2gn` does
not automatically translate `cipd_prebuilt*()` rules or `${cipd_prebuilt_root}`
paths:

1.  Annotate Bazel targets that depend on `//build/prebuilt/...` with
    `# @bazel2gn:skip` when they cannot be translated cleanly. (Avoid adding
    new `# @bazel2gn:*_overwrite:` annotations, which SHAC's
    `bazel_migration_bazel2gn_overwrites` check rejects unless approved by
    `//build/bazel/BAZEL_OWNERS` and allowlisted with a tracking bug.)
2.  Place `import("//build/prebuilt/cipd_prebuilt.gni")` and the paired
    hand-written GN targets above `## BAZEL2GN SENTINEL` in `BUILD.gn`.
3.  Re-sync generated GN targets and verify all SHAC checks:

```bash
fx bazel2gn -d path/to/dir
fx lint
```

## 5. After Migrating Legacy Direct References

If your change removes raw `//prebuilt/...` paths from files already recorded
in `build/prebuilt/on_demand_migration/shac/direct_prebuilt_allowlist.json`,
ratchet down the baseline counts:

```bash
./scripts/fuchsia-vendored-python \
  build/prebuilt/on_demand_migration/scripts/ratchet/ratchet.py \
  --update-allowlists
fx format-code
fx lint
```
