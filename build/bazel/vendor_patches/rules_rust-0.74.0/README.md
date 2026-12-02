# Fuchsia patches for `rules_rust` 0.74.0

Tracking bug for upstreaming these patches: https://fxbug.dev/592463777.

## Patch overview

- `0001-rules_rust-add-riscv64gc-unknown-fuchsia-triple.patch`: Adds the
  `riscv64gc-unknown-fuchsia` target triple mapping.
- `0002-rules_rust-pass-through-toolchain-allow-features.patch`: Allows
  `rust_toolchain` / flags to pass `-Zallow-features=...` through when
  `require_explicit_unstable_features` is enabled.
- `0003-rules_rust-fail-on-cc-library-in-deps.patch`: Rejects direct C++
  dependencies in `deps` where Fuchsia requires `link_deps`.
- `0005-rules_rust-toolchain-build-flags.patch`: Adds exec vs. non-exec
  crate-type flags, feature-gated `default_*` toolchain flags/env,
  `File`-backed response-file attributes (`default_rustc_flags_files`,
  `rustc_flags_files`), `rustc_build_flags_target` integration with 5-level
  `rustc_env` precedence, `lint_config` ordering in Clippy, forwarding-wrapper
  and `CrateGroupInfo` support in Clippy and `rust-analyzer`, `rustdoc`
  `--remap-path-scope` / `--remap-path-prefix` filtering, and
  `//rust/runfiles` lint cleanups.
- `0006-rules_rust-exempt-build-flags.patch`: Temporary patch (dropped in
  https://fxrev.dev/1991901) ignoring `.rust_compile.build_flags` in
  `transform_sources()`.
- `0007-rules_rust-cap-lints-for-internal-crates.patch`: Appends
  `--cap-lints=allow` for internal `@rules_rust` crates while leaving
  first-party crates enforcing lints.
- `0008-rules_rust-exec-groups.patch`: Adds `rustc`, `rust_clippy`, and
  `rustdoc` execution groups so Rust actions can route to the large RBE pool.

## Guide for rebasing / upgrading `rules_rust`

When updating vendored `rules_rust` to a newer upstream version, re-apply the
patches in numeric order and audit both conflict hunks **and any newly added
upstream code paths** against the invariants below:

1. **`find_cc_toolchain()` call sites:** Every compilation/lint/doc action that
   accepts `crate_info` (`rustc.bzl`, `rustdoc.bzl`, `clippy.bzl`, and any new
   action rules) must append `toolchain.extra_rustc_flags_feature` to
   `extra_disabled_features` whenever `crate_info.disable_extra_rustc_flags` is
   `True`. Otherwise wrapped `rust_test` / `rustdoc` targets inherit Rust flag
   opt-outs while still receiving unpruned `cc_toolchain` default link flags.
2. **New `rust_toolchain` flag/env attributes:** Classify new toolchain flag or
   env attributes as either unconditional (`extra_*`, `env`: always applied) or
   feature-gated defaults (`default_*`: omitted when `extra_rustc_flags_feature`
   is disabled). Keep exec vs. non-exec crate-type flags strictly separated.
3. **`rustc_env` 5-level precedence & `CrateInfo.own_rustc_env`:** Preserve the
   lowest-to-highest order in `construct_arguments()`:
   1. Unconditional `toolchain.env`
   2. `toolchain.default_rustc_env` (when enabled) or
      `build_flags_default_rustc_env` (when opted out)
   3. `build_flags_rustc_env`
   4. Target `rustc_env`
   5. CLI `//rust/settings:extra_rustc_env` / `extra_exec_rustc_env`
   Ensure `CrateInfo.own_rustc_env` stores only target-authored `rustc_env` so
   wrapped `rust_test` can re-evaluate tiers 1-3 cleanly.
4. **Flag ordering around `rust_flags` (`lint_config`):** Keep
   `default_rustc_flags_files` before `collect_extra_rustc_flags()` and
   `rust_flags` (`lint_config`), and keep `rustc_flags_files` + `rustc_flags`
   after `rust_flags`, in both `rustc.bzl` and `clippy.bzl`. Use `Args.add_all`
   with `File` objects (`format_each = "@%s"`) so RBE path mapping stays intact.
5. **Wrapped `rust_test(crate = ...)` merging (`rust.bzl`):**
   - `rustc_build_flags_target` replaces the crate's `build_flags` target
     outputs (wrappers pre-merge and filter them) while preserving user-authored
     `rustc_flags_files` / `rustc_env_files` (and the crate's default overrides
     when the test's `rustc_build_flags_target` is target-only).
   - `replace_crate_rustc_flags_files = True` drops crate files/env *and* does
     not inherit `crate_disable_extra_rustc_flags`.
6. **Forwarding wrappers & `CrateGroupInfo` (`clippy.bzl`, `lint_test.bzl`,
   `rust_analyzer.bzl`):** Any new wrapper rule attribute or aspect must walk
   1:1 forwarding attributes (`actual`, `shared_library`, `crate`), accept
   `CrateGroupInfo` / single-element `RustAnalyzerGroupInfo`, avoid registering
   duplicate Clippy actions on outer wrappers, and preserve inner `source_srcs`
   and resolved `target` in `RustAnalyzerInfo`.
7. **`process_wrapper` & `rustdoc` flag filtering:** Verify `--remap-path-scope`
   and `--remap-path-prefix` stripping still stops at `--`, handles nested
   `@param_file` arguments, and uses per-PID temp paths.

## Verification

After rebasing or updating patches, regenerate the `.patch` files so they apply
cleanly in order to unmodified upstream `rules_rust` and run:

```sh
fx bazel test --config=host \
  //build/bazel/rules/rust/tests/rules_rust_flags/... \
  //build/bazel/rules/rust/tests:dylib_link_boundary_tests \
  //build/bazel/rules/build_flags/tests/build_flags/...
fx bazel test --config=fuchsia_platform \
  //build/bazel/rules/rust/tests/rules_rust_flags:analysis_tests
```
