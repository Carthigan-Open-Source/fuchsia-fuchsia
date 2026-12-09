# Bazel Fuzzing Rules

This directory provides Fuchsia Bazel macros for building and packaging Fuchsia
and host library fuzzers:

- `cc_fuzzer()` (`cc_fuzzer.bzl`): C/C++ fuzzer binary (`cpp_fuzzer()` /
  `fuchsia_library_fuzzer()` / `host_library_fuzzer()` in GN).
- `rustc_fuzzer()` (`rustc_fuzzer.bzl`): Rust fuzzer binary (`rustc_fuzzer()`
  in GN).
- `fuzzer_component()` (`fuzzer_component.bzl`): Fuchsia fuzzer test component
  (`fuchsia_fuzzer_component()` in GN).
- `fuzzer_package()` (`fuzzer_package.bzl`): Fuchsia fuzzer package and
  smoke-test target (`fuchsia_fuzzer_package()` in GN).

## Architecture: Bazel Smoke Tests + `bazel2gn` Instrumented Fuzzers

Fuchsia fuzzers operate in two modes depending on build variant selection:

1. **Uninstrumented smoke tests (Bazel + default GN builds)**:
   - On Fuchsia (`--config=fuchsia_platform`), `cc_fuzzer()` and
     `rustc_fuzzer()` link Clang's `libclang_rt.fuzzer.a` directly without
     requiring sanitizer shared libraries, install the fuzzer binary under
     `test/{output_name}`, and bundle `//src/sys/fuzzing/libfuzzer:engine-bin`
     (`bin/libfuzzer_engine`) plus expected manifest includes.
   - `fuzzer_package()` packages `cpp_fuzzer_components` and
     `rust_fuzzer_components` via `fx_package()` and exposes each component to
     `fx test` and CQ via `fx_test()` (with `max_log_severity = "ERROR"` by
     default, matching `fuchsia_fuzzer_package()`).
   - On host (`--config=host`), `:{name}_bin` links
     `//src/lib/fuzzing/cpp:fuzzer_test` to produce a standalone GoogleTest
     executable that exercises `LLVMFuzzerTestOneInput` on empty/seed inputs and
     can be wrapped with `host_test(binary = ":{name}_bin")`.

2. **Sanitizer- and coverage-instrumented fuzzers (`bazel2gn` -> GN)**:
   - Per-target fuzzer sanitizer and SanitizerCoverage instrumentation
     (`asan-fuzzer` and `ubsan-fuzzer`, selected via
     `variant_selector_target_type = "fuzzer_engine"` and discovered by
     `ffx fuzz` / ClusterFuzz via `build_rule = "fuchsia_fuzzer_package"`) is
     still owned by the GN toolchain variants.
   - `bazel2gn` converts `cc_fuzzer()`, `rustc_fuzzer()`,
     `fuzzer_component()`, and `fuzzer_package()` into their GN counterparts
     (`cpp_fuzzer()`, `rustc_fuzzer()`, `fuchsia_fuzzer_component()`, and
     `fuchsia_fuzzer_package()` with a `-gn` package name suffix to avoid
     package repository collisions during dual-build migration).

## Current Scope and Known Gaps (Not Yet Native Bazel Fuzzing)

These macros are currently intended for `bazel2gn` migration and dual-building
(smoke tests only), **not** native fuzzing in Bazel. The following critical
fuzzing features are not yet implemented in Bazel, so fuzzers are not expected
to run as instrumented fuzzers natively from Bazel yet:

- **Per-target fuzzer variant transitions:** Compiler, sanitizer, and
  linker flags (`-fsanitize=fuzzer-no-link`,
  `FUZZING_BUILD_MODE_UNSAFE_FOR_PRODUCTION`, `-fsanitize=fuzzer`, Rust
  sanitizer/SanitizerCoverage flags, and sanitizer/fuzzer runtime deps) are
  applied when `fuzzer` variants (`asan-fuzzer`, `ubsan-fuzzer`) are enabled
  globally via `select_variant`, but automatic per-target fuzzer variant
  transitions are still GN-only (https://fxbug.dev/447095455).
- **`tests.json` discovery metadata:** `bazel_tests_utils.py` currently emits
  `build_rule = "fx_test"` rather than `"fuchsia_fuzzer_package"`, which
  `ffx fuzz` and ClusterFuzz rely on for fuzzer discovery.
- **ClusterFuzz and host fuzzer export:** ClusterFuzz offline base-package
  integration (`fuzzer_packages.gni`, https://fxbug.dev/590211961) and host
  fuzzer `fx host-tool` export are still handled via GN.

## Example

```python
load("//build/bazel/rules/fuzzing:cc_fuzzer.bzl", "cc_fuzzer")
load("//build/bazel/rules/fuzzing:fuzzer_component.bzl", "fuzzer_component")
load("//build/bazel/rules/fuzzing:fuzzer_package.bzl", "fuzzer_package")
load("//build/bazel/rules/fuzzing:rustc_fuzzer.bzl", "rustc_fuzzer")

cc_fuzzer(
    name = "my-cpp-fuzzer",
    srcs = ["fuzz.cc"],
    deps = [":my_cpp_lib"],
)

fuzzer_component(
    name = "my-cpp-fuzzer-component",
    manifest = "meta/my-cpp-fuzzer.cml",
    deps = [":my-cpp-fuzzer"],
)

rustc_fuzzer(
    name = "my_rust_fuzzer",
    srcs = ["src/fuzzer.rs"],
    crate_root = "src/fuzzer.rs",
    edition = "2024",
    proc_macro_deps = ["//src/lib/fuzzing/rust:fuzz"],
    deps = [":my_rust_lib"],
)

fuzzer_component(
    name = "my-rust-fuzzer-component",
    manifest = "meta/my_rust_fuzzer.cml",
    deps = [":my_rust_fuzzer"],
)

fuzzer_package(
    name = "my-fuzzers",
    cpp_fuzzer_components = [":my-cpp-fuzzer-component"],
    rust_fuzzer_components = [":my-rust-fuzzer-component"],
)
```
