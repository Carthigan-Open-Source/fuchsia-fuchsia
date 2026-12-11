# `build/licenses` User Guide

`//build/licenses` provides the GN templates used to attach license files to GN
targets and generate target-graph SPDX JSON documents during a Fuchsia build.

-   For **Bazel** targets, use
    [`//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`](/build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl)
    instead.
-   For **repository-wide license scanning** or policy exceptions, use
    [`fx check-licenses`](/tools/check-licenses/docs/users/overview.md).
-   For **single-file `README.fuchsia` editing and validation**, use
    [`fx readme_fuchsia`](/tools/readme_fuchsia/docs/users/cli.md).

## 1. Declaring a `license()` Target

Import `//build/licenses/license.gni` and define a `license()` target with both
required parameters (`public_package_name` and non-empty `license_files`, which
may include plain text files or nested `.spdx.json` documents):

```gn
import("//build/licenses/license.gni")

license("zlib_license") {
  public_package_name = "zlib"
  license_files = [ "LICENSE" ]
}
```

-   **Generated or staged `license_files`**: `license()` also accepts optional
    `deps`, `testonly`, and `visibility`. Any third-party or `cipd_prebuilt()`
    generator target listed in `deps` must set
    `applicable_licenses = [ "//build/licenses:no_license" ]` to avoid
    recursive license lookup or GN cycles (for on-demand CIPD prebuilts, prefer
    `cipd_prebuilt_license()` in `//build/prebuilt/cipd_prebuilt.gni`).

## 2. Attaching `applicable_licenses`

Attach license labels to individual GN targets or at file scope inside a
`BUILD.gn`:

```gn
source_set("zlib") {
  applicable_licenses = [ ":zlib_license" ]
  sources = [ "zlib.c" ]
}
```

-   **Custom GN templates**: If you author a custom template wrapping a built-in
    GN target, explicitly forward `applicable_licenses`:

    ```gn
    forward_variables_from(invoker, [ "applicable_licenses" ])
    ```

-   **Sentinel targets**:
    -   `//build/licenses:fuchsia_license`: Marks first-party Fuchsia code
        explicitly (used, for example, inside `third_party/rust_crates/BUILD.gn`
        for in-tree crates). Non-third-party targets without
        `applicable_licenses` already default to `//LICENSE` (`"Fuchsia"`).
    -   `//build/licenses:no_license`: Suppresses license checks on targets
        wrongly classified as third-party (for example, private code under a
        legacy `third_party/` path or internal metadata targets). Never use
        `no_license` to hide an unattributed open-source dependency.

## 3. Generating an SPDX Document

```gn
import("//build/licenses/generated_licenses_spdx.gni")

generated_licenses_spdx("my_licenses_spdx") {
  target = ":my_target"
  output = "${target_out_dir}/my_licenses.spdx.json"
  spdx_root_package_name = "My Target"

  # Optional parameters:
  # additional_licenses = [ ":extra_license" ]
  # include_host_tools = false
  # debug_hints = false
  # ignore_collection_errors = false
  # generate_stub = false
  # log_level = "WARN"
}
```

-   **Stub vs. real SPDX output**: By default, the GN build arg
    `generate_licenses_spdx_stubs` is `true`, so `generated_licenses_spdx`
    writes a fast placeholder SPDX JSON. To generate real attribution data, set
    `generate_licenses_spdx_stubs = false` in `args.gn` (or pass
    `generate_stub = false` on a specific target such as a golden test).
-   **Excluding host tools**: By default `include_host_tools = false`, which
    stops the GN metadata walk at `applicable_licenses_host_barrier` so build
    tools are omitted from shipped product notices.

## 4. Resolving Collection Errors

When `Collector` fails, it groups errors by `CollectorErrorKind`:

-   **`THIRD_PARTY_TARGET_WITHOUT_APPLICABLE_LICENSES`** /
    **`THIRD_PARTY_RESOURCE_WITHOUT_LICENSE`**: Add `applicable_licenses` on the
    target (or provide a valid `README.fuchsia` in place or under
    `//tools/check-licenses/assets/readmes/`, or the matching vendor overlay's
    `tools/check-licenses/assets/readmes/`). For legacy private non-third-party
    targets, use `//build/licenses:no_license`.
-   **`LICENSE_FILE_IN_README_NOT_FOUND`** / **`NO_LICENSE_FILE_IN_README`** /
    **`NO_PACKAGE_NAME_IN_README`**: Fix `Name:` or `License File:` entries in
    the target's `README.fuchsia`. Ensure each `License File:` appears on its
    own line (the Python parser does not split comma-separated paths).
-   **`THIRD_PARTY_GOLIB_WITHOUT_LICENSES`**: Ensure a `LICENSE`, `COPYRIGHT`,
    or `NOTICE` file exists under `//third_party/golibs/vendor/<pkg>` (or an
    ancestor segment), or declare an explicit `license()` target.
-   **`APPLICABLE_LICENSE_REFERENCE_DOES_NOT_EXIST`**: The label listed in
    `applicable_licenses` did not emit `license` metadata; verify it is a
    `license()` target (not a plain `group()`).
-   Pass `debug_hints = true` on `generated_licenses_spdx` to embed `_hint`
    metadata showing which GN targets contributed each collected license.
