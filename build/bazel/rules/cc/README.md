# Fuchsia Platform C/C++ Bazel Rules and Macros

This directory contains Fuchsia-specific C/C++ wrapper macros, rules, and
providers for platform builds.

See [Use Fuchsia-specific wrappers](/docs/development/languages/bazel/style/common.md#use-fuchsia-specific-wrappers)
for general usage guidance. For Zircon libraries (`zx_library()` in GN), see
[`fx_cc_shared_library_zx.bzl`](./fx_cc_shared_library_zx.bzl),
[`fx_cc_source_library_zx.bzl`](./fx_cc_source_library_zx.bzl), and
[`fx_cc_static_library_zx.bzl`](./fx_cc_static_library_zx.bzl).

## Contents

* [`fx_cc_binary.bzl`](./fx_cc_binary.bzl): Defines `fx_cc_binary()`, Fuchsia's
  wrapper macro for `@rules_cc`'s `cc_binary()`.
* [`fx_cc_test_binary.bzl`](./fx_cc_test_binary.bzl): Defines `fx_cc_test_binary()`,
  Fuchsia's wrapper macro for standalone C++ test executables.
* [`fx_cc_library.bzl`](./fx_cc_library.bzl): Defines `fx_cc_library()`,
  Fuchsia's wrapper macro for `@rules_cc`'s `cc_library()`.
* [`fx_cc_library_headers.bzl`](./fx_cc_library_headers.bzl): Defines
  `fx_cc_library_headers()`, a macro for defining a set of public headers for a
  C++ library.
* [`fx_cc_shared_library.bzl`](./fx_cc_shared_library.bzl): Defines
  `fx_cc_shared_library()`, Fuchsia's macro for defining a C++ shared library
  usable directly in C++ `deps` and Rust `link_deps`.
* [`fx_cc_shared_library_no_import.bzl`](./fx_cc_shared_library_no_import.bzl):
  Defines `fx_cc_shared_library_no_import()` for shared libraries (such as
  drivers) that are only referenced as files and not depended on by targets
  requiring `CcInfo`.
* [`fx_cc_shared_library_zx.bzl`](./fx_cc_shared_library_zx.bzl): Defines
  `fx_cc_shared_library_zx()` for Zircon C++ shared libraries (`zx_library()`
  in GN).
* [`fx_cc_source_library_zx.bzl`](./fx_cc_source_library_zx.bzl): Defines
  `fx_cc_source_library_zx()` for Zircon C++ source libraries (`zx_library()`
  in GN).
* [`fx_cc_static_library_zx.bzl`](./fx_cc_static_library_zx.bzl): Defines
  `fx_cc_static_library_zx()` for Zircon C++ static libraries (`zx_library()`
  in GN).
* [`imported_symbols.bzl`](./imported_symbols.bzl): Defines
  `extract_imported_symbols()` and `verify_imported_symbols()` for checking
  imported dynamic symbols of shared libraries against an allowlist.
* [`providers.bzl`](./providers.bzl): Defines C++ library providers (such as
  `PrebuiltLibraryInfo`).
* [`shared_library.bzl`](./shared_library.bzl): Defines rules and macros for
  shared library ABI verification (`verify_public_symbols()`) and `.ifs` link
  stub generation (`link_stub_from_ifs_file()`, `cc_link_stub_from_ifs_file()`).

### Private (`private/`)

* [`private/built_cc_shared_library_import.bzl`](./private/built_cc_shared_library_import.bzl):
  Defines `built_cc_shared_library_import()`, a macro that imports a
  Bazel-built `fx_cc_shared_library_only()` via `cc_import()` and augments its
  `CcInfo` and `DefaultInfo` providers using the underlying `fx_cc_library()`.
* [`private/forwarding_headers.bzl`](./private/forwarding_headers.bzl): Defines
  `forwarding_headers()`, which `fx_cc_library()` uses in coverage builds to
  expose headers under `include_prefix` without hiding their checkout paths.
* [`private/fx_cc_binary.bzl`](./private/fx_cc_binary.bzl): Defines
  `fx_cc_binary()`, Fuchsia's wrapper macro for `@rules_cc`'s `cc_binary()`
  (re-exported by [`fx_cc_binary.bzl`](./fx_cc_binary.bzl)).
* [`private/fx_cc_library.bzl`](./private/fx_cc_library.bzl): Defines
  `fx_cc_library()`, Fuchsia's wrapper macro for `@rules_cc`'s `cc_library()`
  (re-exported by [`fx_cc_library.bzl`](./fx_cc_library.bzl)).
* [`private/fx_cc_shared_library.bzl`](./private/fx_cc_shared_library.bzl):
  Defines `fx_cc_shared_library()` (a complete C++ shared library that can be
  referenced in the `deps` and `link_deps` of other targets, plus optional
  `shared_library_gn_outputs()` support when `allow_use_in_gn = True`) and
  `fx_cc_shared_library_no_import()` (for shared libraries such as drivers that
  are only referenced as files and not depended on by targets requiring
  `CcInfo`).
* [`private/fx_cc_shared_library_only.bzl`](./private/fx_cc_shared_library_only.bzl):
  Defines `fx_cc_shared_library_only()`, Fuchsia's wrapper macro for
  `@rules_cc`'s `cc_shared_library()`.
* [`private/shared_library_name.bzl`](./private/shared_library_name.bzl):
  Defines `get_shared_library_name_and_soname()`, a helper for computing output
  `.so` filenames and `DT_SONAME` values.
* [`private/zx_library_utils.bzl`](./private/zx_library_utils.bzl): Defines
  internal helper functions and attributes for Zircon C++ library macros.

## Build Flags and Transitions

The C++ macros support unified build flags and variant transitions:

- `build_flags` and `disable_build_flags`: Applied to compiler and linker invocations
  using `@fuchsia_rules_common//build_flags:cc.bzl`.
- `transitive_features`: A list of feature strings to force-enable across the entire
  dependency subtree using `cc_apply_transitive_features`.
- `exclude_toolchain_tags`: A list of variant tag strings to disable across the dependency
  subtree (e.g. `exclude_toolchain_tags = ["asan", "coverage"]`).
- `disable_instrumentation`: Boolean shorthand equivalent to `exclude_toolchain_tags = ["instrumented"]`.
- `TransitionedBinaryInfo`: Packaged output provider when a binary is wrapped in a
  transition, consumed by `fx_package` and packaging rules to extract the transitioned ELF.

## Adding a New Wrapper Macro or Rule

When adding a new Fuchsia wrapper macro or rule equivalent for an upstream
`@rules_cc` symbol (for example, `fx_cc_shared_library()` for
`cc_shared_library()`):

1. **Follow Fuchsia naming and style guidelines**:
   * See [Wrapping built-in and common rules, macros, and functions](/docs/development/languages/bazel/style/rules_macros.md#wrapping-built-in-and-common-rules-macros-and-functions).
   * Prefix the wrapper name with `fx_` (never `fuchsia_`), define its
     implementation in `//build/bazel/rules/cc/private/<wrapper_name>.bzl` (so
     it is covered by the `bazel_no_unwrapped_upstream_rule_uses` policy exemption), and
     re-export it from `//build/bazel/rules/cc/<wrapper_name>.bzl`.
2. **Register the wrapper in the `bazel_no_unwrapped_upstream_rule_uses` SHAC check**:
   * Add an entry to `_WRAPPED_RULES` in
     [`//scripts/shac/bazel_lint/checks/no_unwrapped_upstream_rule_uses.py`](/scripts/shac/bazel_lint/checks/no_unwrapped_upstream_rule_uses.py)
     mapping the upstream `@rules_cc//` symbol to the new wrapper symbol and
     module label.
3. **Add unit tests for the SHAC check**:
   * Update [`//scripts/shac/bazel_lint/checks/tests/no_unwrapped_upstream_rule_uses_test.star`](/scripts/shac/bazel_lint/checks/tests/no_unwrapped_upstream_rule_uses_test.star)
     to verify that loading or calling the upstream symbol (including aliased
     loads and `native.*` calls) is flagged as an error, and that loading and
     calling the new wrapper is allowed.
4. **Migrate or allowlist pre-existing uses**:
   * Run `fx host-tool shac check --only bazel_no_unwrapped_upstream_rule_uses --all` across
     the repository.
   * Migrate existing in-tree uses to the new wrapper where feasible, or add
     remaining pre-existing violations to
     [`//build/bazel/shac/allowlists/bazel_no_unwrapped_upstream_rule_uses.json`](/build/bazel/shac/allowlists/bazel_no_unwrapped_upstream_rule_uses.json)
     under `https://fxbug.dev/570203009`, following the sorting and formatting
     rules in
     [`//build/bazel/shac/allowlists/README.md`](/build/bazel/shac/allowlists/README.md).
5. **Update documentation**:
   * Update [`//docs/development/languages/bazel/style/common.md`](/docs/development/languages/bazel/style/common.md#use-fuchsia-specific-wrappers)
     if the new wrapper introduces a new naming pattern or module path.
   * Update [`//docs/development/languages/bazel/style/rules_macros.md`](/docs/development/languages/bazel/style/rules_macros.md#wrapping-built-in-and-common-rules-macros-and-functions)
     if the new wrapper introduces a new naming convention or exception.
   * Document the new `.bzl` file and symbol in the [Contents](#contents)
     section above.
6. **Verify tests and checks**:
   * Run `fx test --host @//scripts/shac/bazel_lint/checks/tests:no_unwrapped_upstream_rule_uses_test`.
   * Run `fx host-tool shac check --only bazel_no_unwrapped_upstream_rule_uses --all`.
   * Run `fx doc-checker`.
