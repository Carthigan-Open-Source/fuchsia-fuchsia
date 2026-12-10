# Coverage Build Configuration - AI Agent Guidelines (`//build/config/profile`)

When modifying GN or Bazel test coverage configurations, toolchains, or debug symbol registration, read [`README.md`](./README.md) first for the end-to-end architecture and cross-tree file index, and enforce the following invariants.

## 1. Architectural Invariants

* **Keep `README.md` in Sync**: Whenever you change compiler/linker flags, variant plumbing, `-fprofile-list` handling, or debug symbol registration for GN or Bazel coverage, update [`README.md`](./README.md) in the same CL so the architecture reference reflects HEAD.
* **Unified Bazel Variant Flag Plumbing (`ST-<hash>` Consistency)**:
  * Variant features (`coverage`, `coverage-rust`, `profile`, `profile-rust`) are routed via `_build_args` in [`//build/bazel/config/bazel_args.gni`](../../bazel/config/bazel_args.gni) (`--@fuchsia_rules_common//build_flags:enabled_features`) into `@fuchsia_build_info//:platforms_flags.bzl` (`platform(flags = ...)`), inspected via `feature_flag()` targets in [`//build/bazel/config/variant_features/`](../../bazel/config/variant_features/BUILD.bazel), and applied via `build_flags()` in [`//build/config/profile/BUILD.bazel`](./BUILD.bazel) and `cc_toolchain` features in `toolchain_utils.bzl`.
  * Any flag that alters Bazel's Starlark transition configuration checksum (`ST-<hash>` in `bazel-out/<cpu>-<mode>-ST-<hash>/bin/`) must be identically active during `bazel cquery` (`fx gen`) and `bazel build` (`fx build`), or manifest paths in `bazel_test_packages.list` / `bazel_host_tests.debug_symbols.json` / `bazel_device_tests.debug_symbols.json` will mismatch built outputs.
* **RBE & Sandbox Action Hermeticity**:
  * Never pass a file path in a compiler or linker flag (such as `-fprofile-list=<file>` or `-Clink-arg=<file>.ld`) without also declaring that file as an explicit action input in the corresponding toolchain or filegroup (`clang_profile_compiler_files` / `clang_profile_linker_files` in [`BUILD.bazel`](./BUILD.bazel) and `rust_profile_files`).
* **Fail-Fast `.build-id` Completeness**:
  * [`ffx coverage`](../../../src/developer/ffx/plugins/coverage/src/lib.rs) fails fast if *any* binary ID present in *any* `.profraw` file is missing from `${FUCHSIA_BUILD_DIR}/.symbol-index.json` / `${FUCHSIA_BUILD_DIR}/.build-id/`. Ensure unstripped `.debug` binaries for both the main test executable and all in-tree instrumented shared libraries (`libfdio.so`, `libbackend_fuchsia_globals.so`, etc.) are materialized even under `--remote_download_minimal`.

## 2. Canonical Verification Targets & Commands

Verify coverage changes across both **C++** and **Rust** for local (`fx coverage`), full (`profile_source_files = ["//*"]`), and selective (`profile_source_files = ["//path/to/file"]`) configurations:

* **Bazel Target Package Tests (`fx_test()`)**:
  * **C++**: `//src/developer/build_info:build-info-unittest`, `//src/lib/files:files-tests`, `//src/lib/testing/predicates:predicates-lib-test`
  * **Rust**: `//src/lib/mapped-clock:mapped-clock-tests`, `//src/lib/detect-stall:detect-stall-unittests`, `//src/lib/async-utils:async-utils-tests`
* **Local Verification Commands**:
  ```bash
  # Enable both target and host coverage in args.gn:
  fx set core.x64 --variant coverage --variant host_coverage

  # Run local coverage on a Bazel target package test:
  fx coverage //src/lib/files:files-tests
  fx coverage //src/lib/mapped-clock:mapped-clock-tests
  ```
