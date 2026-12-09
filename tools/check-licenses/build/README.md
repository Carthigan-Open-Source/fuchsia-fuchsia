# `build/` - GN Templates Guide

`//tools/check-licenses/build/` provides the `project_json` GN template
wrapping `check-licenses-gen-project-json`. For Fuchsia's active build-time GN
SPDX collection templates (`license()`, `generated_licenses_spdx()`), use
[`//build/licenses/`](/build/licenses/README.md) instead.

## Package Structure & Dependencies

-   **`BUILD.gn`**: Defines manual targets
    `project_json("always_generate_project_json")` and
    `project_json("generate_project_json")`.
-   **`project_json.gni`**: Defines `template("project_json")` wrapping
    `//tools/check-licenses/util/cmd/gn/generate_project_json:check-licenses-gen-project-json`
    with `hermetic_deps = false` and `check_for_output_dir_leaks = false`
    (listed in `//build/BUILD.gn`'s `non_hermetic_deps` visibility allowlist).

## Component Internals & Concerns

-   **Current in-tree callers**: Only `//tools/check-licenses/build/BUILD.gn`
    invokes `project_json()`.
-   **`project_json.gni` docblock caveat**: Header comments retain legacy
    parameter notes that `project_json` does not consume.

## Which Concerns Live Here vs. Elsewhere

-   **Active GN build-time license declaration and SPDX generation belong in
    `//build/licenses/`**.
-   **Active GN-to-Bazel SPDX aggregation belongs in
    `//build/bazel/licenses/BUILD.gn`**.
-   **Active Bazel SDK licensing rules belong in
    `//build/bazel_sdk/bazel_rules_fuchsia/fuchsia/licenses.bzl`**.

## Testing

Verify the underlying GN helper library behavior with:

```bash
fx bazel test --config=host //tools/check-licenses/util:util_test
```
