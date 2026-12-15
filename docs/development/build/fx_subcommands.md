# Authoring and registering fx subcommands

`fx` registers modern subcommands declaratively in `fx_host_tools.json` and
packages compiled binaries and script dependencies with Bazel (`fx_host_tool`
and `fx_script_host_tool`) into relocatable, isolated runtimes staged under
`out/_fx_host_tools/`.

Use this guide when creating a new `fx` subcommand, adding Chrome
Infrastructure Package Deployment (CIPD) prebuilt dependencies to a command, or
migrating a legacy `//tools/devshell/` script or `.fx` wrapper onto the
host-tool registry. For daily `fx` usage and global options, see
[fx workflows][fx-workflows].

* [Choose an authoring mode](#choose-an-authoring-mode)
* [Package host tools with Bazel](#package-host-tools-with-bazel)
* [Runtime environment and centralized prebuilts](#runtime-and-prebuilts)
* [Declarative registry (fx_host_tools.json)](#declarative-registry)
* [Manage entries with fx registry](#fx-registry-cli)
* [Migrate a legacy devshell command](#migrate-legacy-command)
* [Test and verify your subcommand](#test-and-verify)

## Choose an authoring mode {#choose-an-authoring-mode}

Pick the simplest mode that satisfies your command's runtime dependencies:

*   **Direct checkout script (`"script"` in `fx_host_tools.json`)**: Best for a
    standalone `.sh` or `.py` script with no Bazel `deps`, `data` runfiles, or
    `runtime_tools`. Runs directly from the checkout with no Bazel build step
    (including before `fx set`).
*   **Bazel script bundle (`"target"` with `fx_script_host_tool`)**: Best for a
    `.py` or `.sh` script that needs `py_library` `deps`, `data` runfiles, CIPD
    `runtime_tools`, or other `fx_host_tool` binaries. Built on demand by Bazel
    and staged under `out/_fx_host_tools/`.
*   **Compiled or CIPD binary (`"target"` with `fx_host_tool`)**: Best for Rust,
    C++, Go, Python, or shell executable targets (`rustc_binary_host_tool`,
    `cc_binary_host_tool`, `go_binary_host_tool`, `py_binary_host_tool`,
    `idk_rustc_binary_host_tool`, or `sh_binary`) and centralized
    `cipd_prebuilt_file` binaries. Built on demand by Bazel and staged under
    `out/_fx_host_tools/`.

You can still place scripts and tools under `//tools/devshell/` (for example,
`//tools/devshell/host_tools/<tool>/` or a registered script), as long as they
are registered in `fx_host_tools.json`. The key change is that tools no longer
need to live in `//tools/devshell/`; you can place them directly in the owning
subsystem directory (such as `//tools/<tool>/`). Support for `<cmd>.fx` wrapper
files and unregistered top-level legacy scripts is being removed, so do not add
new `.fx` files or unregistered scripts.

## Package host tools with Bazel {#package-host-tools-with-bazel}

* [Wrap compiled or CIPD binaries with fx_host_tool](#wrap-binaries)
* [Wrap Python or shell scripts with fx_script_host_tool](#wrap-scripts)
* [Co-locate fx_host_tool with GN bazel_host_tool()](#colocate-with-gn)

Load host-tool rules from
[`//build/bazel/rules/host:defs.bzl`][host-defs-bzl], which re-exports
`fx_host_tool`, `fx_script_host_tool`, `cc_binary_host_tool`,
`go_binary_host_tool`, `py_binary_host_tool`, and `rustc_binary_host_tool`.
Every `BUILD.bazel` file must also declare
`package(default_applicable_licenses = ["//:license"])`.

Note: `go_binary_host_tool` and `py_binary_host_tool` require passing
`target_compatible_with = HOST_OS_CONSTRAINTS` explicitly (loaded from
`//build/bazel/platforms:constraints.bzl`), whereas `cc_binary_host_tool` and
`rustc_binary_host_tool` apply `HOST_OS_CONSTRAINTS` by default.

### Wrap compiled or CIPD binaries with fx_host_tool {#wrap-binaries}

Use `fx_host_tool` to wrap an executable target or a `cipd_prebuilt_file` into a
relocatable launcher plus `<tool_name>.runtime_dir/` TreeArtifact:

```starlark
load("//build/bazel/rules/host:defs.bzl", "fx_host_tool", "rustc_binary_host_tool")

package(default_applicable_licenses = ["//:license"])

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

Key `fx_host_tool` attributes (defined in
[`//build/bazel/rules/host/fx_host_tool.bzl`][fx-host-tool-bzl]):

*   `binary` (required): Executable target or single-file binary (such as a
    `*_binary_host_tool` target or a `cipd_prebuilt_file`). Do not pass another
    `fx_host_tool` to `binary`; compose nested `fx_host_tool` targets through
    `runtime_tools` instead.
*   `tool_name` (optional): Output launcher filename; defaults to `name`. When
    `tool_name != name`, Bazel places outputs under `<pkg>/<name>/<tool_name>`
    and `<pkg>/<name>/<tool_name>.runtime_dir/`; when equal or omitted, outputs
    sit directly at `<pkg>/<name>` and `<pkg>/<name>.runtime_dir/`.
*   `data` (optional): Extra runtime data files or targets staged in runfiles.
*   `runtime_tools` (optional): Executable targets, centralized
    `cipd_prebuilt_file` / `cipd_prebuilt_directory` targets, or other
    `fx_host_tool` targets bundled into `<tool_name>.runtime_dir/.bin/` and
    exposed via `FX_RUNTIME_TOOLS_DIR`.

### Wrap Python or shell scripts with fx_script_host_tool {#wrap-scripts}

Use `fx_script_host_tool` when a `.py` or `.sh` script depends on `py_library`
targets, `data` runfiles, or `runtime_tools` (modeled on
[`//tools/devshell/host_tools/get_main_pb_path/BUILD.bazel`][pb-path]):

```starlark
load("//build/bazel/rules/host:defs.bzl", "fx_script_host_tool")

package(default_applicable_licenses = ["//:license"])

fx_script_host_tool(
    name = "my-script",
    runtime_tools = ["//build/prebuilt/third_party/jq"],
    script = "my_script.sh",
    visibility = ["//tools/devshell:__subpackages__"],
)
```

*   `script` must end with `.py` or `.sh`.
*   For `.py` entry scripts, `fx_script_host_tool` synthesizes a private
    `py_binary` with `imports = ["."]`, `srcs`, `deps`, and `data`.
*   For `.sh` entry scripts, additional `srcs` and `deps` are bundled into
    `data` runfiles.
*   Both `fx_host_tool` and `fx_script_host_tool` emit `sources.manifest` and
    `packages.manifest` inside `<tool_name>.runtime_dir/` when main-repo source
    files and packages exist (an `fx_host_tool` wrapping only a prebuilt binary
    may omit `sources.manifest`), so warm `fx` invocations can validate source
    freshness without starting Bazel.

### Co-locate fx_host_tool with GN bazel_host_tool() {#colocate-with-gn}

When a compiled host tool is consumed both by `fx` users and by GN build actions
or SDK rules (for example, [`//tools/cmc/BUILD.bazel`][cmc-build-bazel] and
[`//tools/cmc/BUILD.gn`][cmc-build-gn]):

1.  Define the underlying binary target once in `BUILD.bazel` (such as
    `rustc_binary_host_tool` or `idk_rustc_binary_host_tool`).
2.  Add a sibling `fx_host_tool` target in the same `BUILD.bazel` wrapping
    `binary = ":<tool>"` and register that target in `fx_host_tools.json`.
3.  In `BUILD.gn`, bridge the same underlying Bazel binary into GN using
    `bazel_host_tool()` from
    [`//build/bazel/bazel_host_tool.gni`][bazel-host-tool-gni] instead of
    maintaining a duplicate GN binary definition.

## Runtime environment and centralized prebuilts {#runtime-and-prebuilts}

Registered tools run inside a clean, self-contained runtime contract:

*   **Isolated `PATH` (`FX_INJECT_PREBUILT_PATHS=0`)**: By default, `fx` strips
    legacy `PREBUILT_ALL_PATHS` entries and any inherited `.runtime_dir/.bin`
    segments from `PATH` before executing a registered command. Reserve
    `"inject_prebuilt_paths": true` (`--inject-prebuilt-paths`) strictly as a
    temporary migration bridge for legacy scripts.
*   **Bundled `runtime_tools` and `FX_RUNTIME_TOOLS_DIR`**: When a target
    declares `runtime_tools`, its generated launcher exports
    `FX_RUNTIME_TOOLS_DIR="<tool>.runtime_dir/.bin"` and prepends it to `PATH`.
    Invoke bundled helper binaries explicitly through `FX_RUNTIME_TOOLS_DIR` so
    scripts never fall back to unbundled host tools or trigger cascading `fx`
    reentry builds:

    ```bash
    if [[ -z "${FX_RUNTIME_TOOLS_DIR:-}" || ! -x "${FX_RUNTIME_TOOLS_DIR}/jq" ]]; then
      echo >&2 "ERROR: Missing bundled jq runtime tool in FX_RUNTIME_TOOLS_DIR."
      exit 1
    fi
    readonly jq_bin="${FX_RUNTIME_TOOLS_DIR}/jq"
    ```

*   **Centralized `//build/prebuilt/` targets (no raw `//prebuilt/...` paths)**:
    Never hardcode `//prebuilt/...`, relative `prebuilt/...`, or
    `${PREBUILT_...}` paths in scripts or build files. Scalable Hermetic
    Analysis and Checks (SHAC) enforces this via
    `check_no_new_direct_prebuilts`. Depend on centralized
    `cipd_prebuilt_file` or `cipd_prebuilt_directory` targets under
    `//build/prebuilt/<path>` (such as `//build/prebuilt/third_party/jq`,
    `//build/prebuilt/third_party/gn`, or `//build/prebuilt/tools/shac`). For
    full rules and patterns, see
    [Using Prebuilts in Scripts and Host Tools][prebuilt-scripts-and-tools].
*   **Self-contained scripts (avoid `vars.sh`)**: Do not source
    `//tools/devshell/lib/vars.sh` in new Bazel-packaged or direct registered
    scripts. Resolve `FUCHSIA_DIR` from the environment (or by walking parent
    directories for `.fx-root` or `.jiri_root`) and resolve the build directory
    from `FUCHSIA_BUILD_DIR`, `_FX_BUILD_DIR`, `FUCHSIA_BUILD_DIR_FROM_FX`, or
    `$FUCHSIA_DIR/.fx-build-dir` (stripping any leading `//`). The generated
    launcher preserves the caller's working directory and exports `RUNFILES_DIR`
    when runfiles exist.
*   **Required `-h` and `--help` handling**: Every registered command must exit
    `0` for `-h` and `--help`. `fx help <command>` runs the direct script or
    already-staged binary with `--help` (falling back to the registry summary
    before the first build). In direct checkout scripts, include `## ` comment
    lines so `fx helpdoc` can extract full usage text. Non-Python direct scripts
    must be executable (`chmod +x`); direct `.py` scripts are executed under
    vendored Python automatically.

## Declarative registry (fx_host_tools.json) {#declarative-registry}

* [Command lookup precedence](#command-lookup-precedence)
* [Registry schema and validation rules](#registry-schema)

Registered subcommands are declared in:

*   **Core registry**:
    [`//tools/devshell/fx_host_tools.json`][fx-host-tools-json]
*   **Vendor registries**:
    `//vendor/<vendor>/scripts/devshell/fx_host_tools.json`

### Command lookup precedence {#command-lookup-precedence}

For non-built-in subcommands, `fx` resolves commands in strict 5-level
vendor-first precedence (implemented in
[`//tools/devshell/fx_cli/locator.py`][fx-locator-py]):

1.  Vendor registered (`//vendor/*/scripts/devshell/fx_host_tools.json`)
2.  Vendor legacy scripts and `.fx` files
    (`//vendor/*/scripts/devshell/{,contrib/}<cmd>{,.fx}`)
3.  Core registered (`//tools/devshell/fx_host_tools.json`)
4.  Core legacy scripts and `.fx` files
    (`//tools/devshell/{,contrib/}<cmd>{,.fx}`)
5.  Unregistered build output host tools (`$FUCHSIA_BUILD_DIR/host-tools/<cmd>`)

If two vendor registries register the same command name, `fx` stops with an
error and asks you to disambiguate via `fx vendor <vendor> <command>`.

### Registry schema and validation rules {#registry-schema}

[`//tools/devshell/fx_cli/registry.py`][fx-registry-py] implements schema
validation, and SHAC's `check_fx_host_tools_registry` check enforces it
automatically in presubmit. Sort keys at both the top level and inside each
entry alphabetically with 4-space JSON indentation (`fx registry add` handles
this automatically).

Each command name must match `^[a-z0-9][a-z0-9_-]*$`. In a vendor registry,
every entry's `target` or `script` must start with `//vendor/<vendor>/`.

Allowed keys per command object:

*   `target` (mutually exclusive with `script`): Bazel label `//<pkg>:<target>`
    whose `<pkg>/BUILD.bazel` exists on disk.
*   `script` (mutually exclusive with `target`): Checkout-relative script path
    `//<path/to/script>` that exists on disk.
*   `category` (recommended; defaults to `"Other"`): Must be one of the exact
    category strings below.
*   `summary` (recommended): Single non-empty line with no tabs or newlines
    (keep under 70 characters so `fx help --full` stays readable).
*   `contrib` (optional boolean): Set to `true` for contributed commands; omit
    when `false`.
*   `deprecated` (optional boolean): Set to `true` to hide deprecated commands
    from default `fx help` listings; omit when `false`.
*   `inject_prebuilt_paths` (optional boolean): Temporary migration bridge to
    keep `PREBUILT_ALL_PATHS` injection enabled; omit for new tools.

Valid `category` strings (exact match required):

*   `Build`
*   `Configuration`
*   `Device discovery`
*   `Device management`
*   `Documentation`
*   `Other`
*   `Run, inspect and debug` (intentionally omits an Oxford comma)
*   `Software delivery`
*   `Source tree`
*   `Testing`
*   `Unknown`

## Manage entries with fx registry {#fx-registry-cli}

* [Register a command (fx registry add)](#fx-registry-add)
* [List, validate, and remove entries](#fx-registry-list-check-remove)

Always update `fx_host_tools.json` through `fx registry` rather than hand
editing so formatting, key ordering, and schema checks stay valid.

Common options accepted by all `fx registry` subcommands:

*   `--vendor <vendor>`: Operate on
    `//vendor/<vendor>/scripts/devshell/fx_host_tools.json`.
*   `--registry-file <path>`: Operate on an explicit registry JSON path.
*   `--fuchsia-dir <path>`: Override the Fuchsia checkout root.

### Register a command (fx registry add) {#fx-registry-add}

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

Additional `fx registry add` flags:

*   `-c` / `--category <category>`: Help category string.
*   `-s` / `--summary <text>`: One-line summary for `fx help --full` and
    `fx registry list`.
*   `--contrib`: Mark the command as contrib.
*   `--deprecated`: Mark the command as deprecated.
*   `--inject-prebuilt-paths`: Temporary migration bridge to retain
    `PREBUILT_ALL_PATHS` injection.
*   `-f` / `--force`: Overwrite an existing entry with the same name.

### List, validate, and remove entries {#fx-registry-list-check-remove}

*   **List registered commands**:

    ```posix-terminal
    fx registry list [pattern] [-p|--pattern REGEX] [-i|--ignore-case] \
      [-c|--category CATEGORY] [--format table|json|names|zsh|help-tsv] \
      [--json] [--hide-contrib]
    ```

    Running `fx registry` with no subcommand is equivalent to
    `fx registry list`.

*   **Validate registries** (schema, key sorting, vendor prefixes, and on-disk
    targets/scripts):

    ```posix-terminal
    fx registry check [file ...]
    ```

    When no files are passed, `fx registry check` validates the core registry
    and all discovered vendor registries.

*   **Remove an entry** (`remove` or alias `rm`):

    ```posix-terminal
    fx registry remove my-tool
    ```

## Migrate a legacy devshell command {#migrate-legacy-command}

Legacy scripts under `//tools/devshell/` and `//tools/devshell/contrib/` (and
`.fx` metadata wrappers backed by GN `tool_paths.json` or `${PREBUILT_*}`
paths) are documented in [`//tools/devshell/README.md`][devshell-readme]. To
migrate a legacy command onto the host-tool registry:

1.  **Eliminate `vars.sh` and ambient prebuilts**: Package the binary or script
    with `fx_host_tool` or `fx_script_host_tool` (declaring CIPD helpers via
    `//build/prebuilt/...` in `runtime_tools`), or point `"script"` mode at a
    dependency-free script in the owning package or under `//tools/devshell/`.
    Replace `fx host-tool` reentry or `tool_paths.json` assumptions with bundled
    `runtime_tools` and `FX_RUNTIME_TOOLS_DIR`.
2.  **Register the replacement**: Run `fx registry add` (passing `--contrib` if
    the command lived in `contrib/`) and verify with `fx registry check`.
3.  **Delete obsolete legacy files**: Remove any `<cmd>.fx` wrapper file and any
    replaced `//tools/devshell/<cmd>` script (if the command moved or was
    replaced by a Bazel target), and update per-file entries in
    `//tools/devshell/OWNERS` if applicable.
4.  **Update direct-prebuilt allowlists if applicable**: If your migration
    removed legacy direct `//prebuilt/...` references tracked by SHAC's
    ratchet, regenerate `direct_prebuilt_allowlist.json` as described in
    [Direct Prebuilt Reference Ratchet][prebuilt-ratchet]:

    ```posix-terminal
    ./build/prebuilt/on_demand_migration/scripts/ratchet/ratchet.py \
      --update-allowlists
    ```

## Test and verify your subcommand {#test-and-verify}

Add a hermetic `host_py_test` (from
`//build/bazel/rules/host_tests:host_py_test.bzl`) with
`srcs = ["<test>.py"]` (listing the `main` file, which defaults to
`<name>.py`), `data = [":<fx_host_tool_target>"]`, and `imports = ["."]`
(`target_compatible_with` defaults to `HOST_OS_CONSTRAINTS`; see
[`//tools/devshell/host_tools/get_main_pb_path/BUILD.bazel`][pb-path] and
[`//tools/cmc/BUILD.bazel`][cmc-build-bazel] for examples):

*   Invoke the staged launcher from `TEST_SRCDIR` or `RUNFILES_DIR` with a
    scrubbed `PATH` (`{"PATH": "/usr/bin:/bin"}`) to prove the tool does not
    depend on ambient host or prebuilt binaries.
*   Verify `-h` and `--help` exit `0` with expected usage text.
*   If the tool declares `runtime_tools`, verify `<tool>.runtime_dir/.bin/<dep>`
    is executable and that a shadowed binary earlier in `PATH` is ignored.
*   For tools with main-repo sources or packages (whether packaged with
    `fx_host_tool` or `fx_script_host_tool`), verify
    `<tool>.runtime_dir/sources.manifest` and `packages.manifest` are present
    (an `fx_host_tool` wrapping only a prebuilt binary may not emit
    `sources.manifest`).

Run the verification loop before uploading your change:

```posix-terminal
fx registry check
fx bazel test --config=host //path/to/pkg:<test_target>
FX_OUTPUT_REGISTRY_ACTIONS=1 fx <cmd> --help
FX_OUTPUT_REGISTRY_ACTIONS=1 fx --no-build <cmd> --help
fx help <cmd>
fx format-code
fx lint
```

Note: Bazel runs Pyrefly type checking on Python targets (`host_py_test` and
`fx_script_host_tool`). Fix type errors rather than adding
`tags = ["no-pyrefly"]`, and avoid naming a module `builtins.py` inside a Bazel
package because it shadows Python's standard library `builtins` module.

<!-- Reference links -->

[bazel-host-tool-gni]: /build/bazel/bazel_host_tool.gni
[cmc-build-bazel]: /tools/cmc/BUILD.bazel
[cmc-build-gn]: /tools/cmc/BUILD.gn
[devshell-readme]: /tools/devshell/README.md
[fx-host-tool-bzl]: /build/bazel/rules/host/fx_host_tool.bzl
[fx-host-tools-json]: /tools/devshell/fx_host_tools.json
[fx-locator-py]: /tools/devshell/fx_cli/locator.py
[fx-registry-py]: /tools/devshell/fx_cli/registry.py
[fx-workflows]: /docs/development/build/fx.md
[host-defs-bzl]: /build/bazel/rules/host/defs.bzl
[pb-path]: /tools/devshell/host_tools/get_main_pb_path/BUILD.bazel
[prebuilt-ratchet]: /build/prebuilt/on_demand_migration/scripts/ratchet/README.md
[prebuilt-scripts-and-tools]: /build/prebuilt/docs/users/scripts_and_tools.md
