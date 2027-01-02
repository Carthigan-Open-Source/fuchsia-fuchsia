# Variant Features (`//build/bazel/config/variant_features/`)

This directory exposes active Fuchsia build variants and instrumentation modes
(ASAN, HWASan, UBSan, TSan, Coverage, Profile, ThinLTO, Fuzzer, Heapdump, etc.)
to `select()` expressions and Starlark rules as cycle-free Bazel
`feature_flag()` and `config_setting()` targets.

## Why `feature()` Targets Instead of `build_setting()` Targets?

In GN, build variants work by mutating the toolchain definition (`toolchain_variant.tags`
and `toolchain_variant.configs` in `//build/config/BUILDCONFIG.gn`), and individual
targets can check tag membership:

```gn
# Holds true if "instrumented" appears in toolchain_variant.tags
_is_instrumented =
    toolchain_variant.tags + [ "instrumented" ] - [ "instrumented" ] !=
    toolchain_variant.tags

config("foo") {
  if (_is_instrumented) {
    rustflags = [ "..." ]
  }
}
```

In Bazel, toolchain variants are intentionally modeled using Bazel toolchain
`feature()`s (enabled globally, per-target via `features = [...]`, or across
subtrees via Starlark feature transitions) rather than independent Skylib
`build_setting()` (`bool_flag()`) targets, for several reasons:

1. **Per-target and transitive disabling**: Toolchain `feature()`s support two
   distinct mechanisms depending on whether flags come from `cc_toolchain` or
   from `select()` over `variant_features/`:
   - **Target-local `features = [...]`**: Disables `cc_toolchain` features for
     a single target via `cc_common.configure_features()` (for example,
     `features = ["-clang_sanitizer", "-instrumented"]` in
     `sanitizer_default_options`). Because `features = [...]` does not
     transition the build configuration or populate `ctx.disabled_features` on
     dependencies, it does **not** flip `select()` conditions on
     `variant_features/`.
   - **Command-line `--features` and Starlark transitions**: Transitions that
     rewrite `//command_line_option:features` (such as
     `exclude_toolchain_tags`, `disable_instrumentation`, and
     `transitive_features` in `@fuchsia_rules_common//:transition_utils.bzl`,
     or `//src/starnix/containers/linux_resource.bzl`) update both
     `cc_toolchain` and `feature_flag()` / `select()` evaluation across the
     entire dependency subtree.
2. **Single source of truth between toolchain and flags**: Both the Clang
   toolchain (`sanitizer.bzl`, `toolchain_utils.bzl`) and `build_flags()`
   `select()` predicates read from the same active feature set, guaranteeing
   compiler/linker behavior (such as dynamic-linker `ld.so.1` paths) stays
   synchronized with build flag selections.
3. **Cycle-free evaluation**: Standard `cc_toolchain` feature queries cannot be
   used inside `select()` expressions on default `build_flags()` targets without
   creating a dependency cycle (`default_build_flags` -> `cc_toolchain` ->
   `default_build_flags`). `feature_flag()` inspects `ctx.features`,
   `ctx.disabled_features`, and
   `@fuchsia_rules_common//build_flags:enabled_features` directly without
   depending on `cc_toolchain`.

## Scope: `variant_features/` vs. General `cc_toolchain` Features

This package **only** contains the 20 build-variant and instrumentation features
listed in `SUPPORTED_VARIANT_FEATURES` in
`//build/bazel_sdk/fuchsia_rules_common/build_flags/variant_defs.bzl`.

General `cc_toolchain` features in
`//build/bazel_sdk/bazel_rules_fuchsia/common/toolchains/clang/toolchain_utils.bzl`
(such as `ml_inliner`, `no_dotd_file`, `pic`, `opt`, `dbg`,
`clang_driver_mode_cxx`, `runtime_library_search_directories`, or
`generate_linkmap`) are intentionally excluded here--even if forwarded through
`enabled_features` (like `ml_inliner` in `bazel_args.gni`)--because they are
not toolchain build variants.

## Special Naming: `"thinlto"` vs. `"thin_lto"`

Upstream Bazel, `@rules_cc`, `@rules_rust`, and `@rules_go` reserve the feature
name `"thin_lto"` (**with an underscore**) for Bazel's built-in distributed
ThinLTO pipeline, which triggers hardcoded `lto_indexing` and `lto_backend`
actions and altered bitcode outputs in `@rules_cc`.

Fuchsia intentionally names its feature `"thinlto"` (**without an underscore**)
so enabling ThinLTO applies Fuchsia's own `build_flags()` and linker-driven
ThinLTO options without triggering upstream Bazel's ThinLTO-indexing paths.

(Note also that upstream `@rules_cc` treats `"coverage"` as a known feature name
that sets `BUILD_COVERAGE_ENABLED=1` in stamped C++ linkstamps, while Fuchsia's
Clang toolchain defines `"coverage"` explicitly in `toolchain_utils.bzl` to
provide `-fprofile-instr-generate`, `-fcoverage-mapping`, and
`coverage/ld.so.1`.)

## GN Flag Propagation (`bazel_args.gni` Workaround for `bazel#22453`)

Because passing multiple `--features=<name>` flags on the Bazel command line
triggers https://github.com/bazelbuild/bazel/issues/22453,
`//build/bazel/config/bazel_args.gni` does not emit `--features=...`. Instead,
it joins active feature names with commas into a single string list flag:

```text
--@fuchsia_rules_common//build_flags:enabled_features=<comma-separated-list>
```

Both `cc_toolchain` (when constructing its default-enabled `feature()`s in
`toolchain_utils.bzl` and `sanitizer.bzl`) and `feature_flag()` read this build
setting alongside `ctx.features` and `ctx.disabled_features`.

## Mapping from GN `toolchain_variant.tags` & `configs` to Bazel Features

The 20 Bazel variant features in `//build/bazel/config/variant_features/` are
**not** a 1:1 copy of `all_variant_tags` in
`//build/toolchain/variant_tags.gni`.

In GN, some variants are only distinguishable via `toolchain_variant.configs`
or tag combinations rather than a unique tag name (for instance, `lto` and
`thinlto` share `"lto"`, `profile` and `profile-rust` share `"profile"`, and
`profile-use` / `profile-use-rust` carry only `"instrumented"`), while some GN
variant tags bundle aggregate/implied features (for example, GN's `asan` and
`hwasan` variants also set `"lsan"` and `"instrumented"`, and `thinlto` also
sets `"lto"`).

### Supported Features (`SUPPORTED_VARIANT_FEATURES`)

| Bazel Feature | GN Source (`//build/bazel/config/bazel_args.gni`) | GN Variant(s) (`BUILDCONFIG.gn`) | Bazel Toolchain `feature()` |
| :--- | :--- | :--- | :--- |
| `asan` | `"asan"` in `tags` and `"hwasan"` not in `tags` | `asan`, `asan-ubsan`, `asan-sancov`, `asan-fuzzer`, `kasan`, `kasan-sancov` | `sanitizer.bzl` |
| `cfi` | `"cfi"` in `tags` | `lto-cfi`, `thinlto-cfi` | `sanitizer.bzl` |
| `coverage` | `"coverage_clang"` in `tags` and `//build/config/profile:coverage-cts` not in `configs` | `coverage` (covers both C/C++ and Rust) | `toolchain_utils.bzl` |
| `coverage-cts` | `//build/config/profile:coverage-cts` in `configs` | `coverage-cts` (has `"coverage_clang"` tag in GN) | `toolchain_utils.bzl` |
| `coverage-rust` | `"coverage_rust"` in `tags` and `"coverage_clang"` not in `tags` | `coverage-rust` (disambiguated from unified `coverage`) | `toolchain_utils.bzl` |
| `fuzzer` | `"fuzzer"` in `tags` | `asan-fuzzer`, `ubsan-fuzzer` | `sanitizer.bzl` |
| `heapdump` | `"heapdump"` in `tags` | `heapdump` | `toolchain_utils.bzl` |
| `hwasan` | `"hwasan"` in `tags` (suppresses `asan` and `lsan`) | `hwasan`, `hwasan-ubsan` (have `"lsan"` tag in GN) | `sanitizer.bzl` |
| `instrumented` | Derived by `feature_flag()` from active leaf features | All sanitizer, coverage, profile, profile-use, and heapdump variants | `toolchain_utils.bzl` (marker) |
| `lsan` | `"lsan"` in `tags` when neither `"asan"` nor `"hwasan"` is set (derived otherwise) | Standalone `"lsan"` (or implied by `asan*`, `hwasan*`) | `sanitizer.bzl` |
| `lto` | `"lto"` in `tags` when `thinlto` is not set (derived otherwise) | `lto`, `lto-cfi` (and implied by `thinlto`, `thinlto-cfi`) | `toolchain_utils.bzl` (marker) |
| `msan` | `"msan"` in `tags` | Reserved in Bazel; not currently in `variant_tags.gni` | `sanitizer.bzl` |
| `profile` | `//build/config/profile` in `configs` | `profile` (disambiguated from `profile-rust`, which shares `"profile"` tag) | `toolchain_utils.bzl` |
| `profile-rust` | `//build/config/profile:profile-rust` in `configs` and `//build/config/profile` not in `configs` | `profile-rust` (disambiguated from unified `profile`) | `toolchain_utils.bzl` |
| `profile-use` | `//build/config/profile:profile-use` in `configs` | `profile-use` (GN variant only sets `"instrumented"` tag) | `toolchain_utils.bzl` |
| `profile-use-rust` | `//build/config/profile:profile-use-rust` in `configs` | `profile-use-rust` (GN variant only sets `"instrumented"` tag) | `toolchain_utils.bzl` |
| `sancov` | `"sancov"` in `tags` | `ubsan-sancov`, `asan-sancov`, `kasan-sancov` | `sanitizer.bzl` |
| `thinlto` | `//build/config/lto:thinlto` in `configs` | `thinlto`, `thinlto-cfi` (GN sets `"lto"` tag alongside this config) | `toolchain_utils.bzl` (marker) |
| `tsan` | `"tsan"` in `tags` | `tsan` | `sanitizer.bzl` |
| `ubsan` | `"ubsan"` in `tags` | `ubsan`, `ubsan-sancov`, `ubsan-fuzzer`, `asan-ubsan`, `hwasan-ubsan`, `kubsan` | `sanitizer.bzl` |

Note on composite GN variants: Variants such as `asan-ubsan`, `asan-sancov`,
`asan-fuzzer`, `ubsan-sancov`, `ubsan-fuzzer`, `hwasan-ubsan`, `lto-cfi`, and
`thinlto-cfi` are automatically represented by enabling the union of their
leaf Bazel features (e.g. `asan-ubsan` enables `asan` and `ubsan`, from which
`feature_flag()` derives `lsan` and `instrumented`; `thinlto-cfi` enables
`thinlto` and `cfi`, from which `feature_flag()` derives `lto`).

### Composite Feature Evaluation

`bazel_args.gni` emits only leaf features so single-leaf disable transitions
(`["-thinlto"]`, `["-asan"]`) cannot leave stale aggregate features active.
`feature_flag()` derives composite features dynamically:

- **`instrumented`**: Evaluates to `True` when `instrumented` is enabled
  directly or when any leaf feature in `INSTRUMENTED_TAG_FEATURES` (`asan`,
  `coverage`, `coverage-cts`, `coverage-rust`, `fuzzer`, `heapdump`, `hwasan`,
  `lsan`, `msan`, `profile`, `profile-rust`, `profile-use`, `profile-use-rust`,
  `sancov`, `tsan`, `ubsan`) is active, unless `instrumented` itself is in
  `ctx.disabled_features`.
- **`lto`**: Evaluates to `True` when `lto` is enabled directly or when
  `thinlto` or `cfi` is active, unless `lto` itself is in
  `ctx.disabled_features`.
- **`lsan`**: Evaluates to `True` when `lsan` is enabled directly or when
  `asan` or `hwasan` is active, unless `lsan` itself is in
  `ctx.disabled_features`.

### `variant_features/` vs. `exclude_toolchain_tags`

While `variant_features/` only defines `feature_flag()` targets for the 20
user-facing Bazel variant features, targets such as `fx_cc_*` and `rustc_*`
still support GN property and constraint tags in `exclude_toolchain_tags = [...]`
(including `"instrumented"`, `"instrumentation-runtime"`,
`"needs-writable-globals"`, `"debugdata"`, `"replaces-allocator"`,
`"uses-shadow"`, etc.).

`FEATURE_TO_IMPLIED_GN_TAGS` and `compute_active_gn_variant_tags()` in
`//build/bazel_sdk/fuchsia_rules_common/build_flags/variant_defs.bzl` map the
active set of Bazel variant features to the exact set of GN tags implied by
those variants in `//build/toolchain/variant_tags.gni` and
`//build/config/BUILDCONFIG.gn` (accounting for composite variants such as
`asan-ubsan` and `hwasan-ubsan`, which use the ASan/HWASan runtime rather than
standalone UBSan's `custom-runtime`). When any excluded tag matches,
`//build/bazel_sdk/fuchsia_rules_common/transition_utils.bzl` disables active
variant features (and auxiliary variant-coupled features such as
`no_coverage_clang`) across that target's subgraph.

### GN Tags Not Forwarded as Separate Bazel Features

Several tags in `//build/toolchain/variant_tags.gni` are intentionally omitted
from `variant_features/`:

- **GN variant selection / linker property tags**: `instrumentation-runtime`,
  `custom-runtime`, `needs-compiler-abi`, `needs-writable-globals`,
  `replaces-allocator`, `uses-shadow`, `uses-shlibs`, `debugdata`,
  `llvm-profdata`, `kernel-only`, `kernel-excluded`, `fuchsia-only`,
  `fuchsia-excluded`. These express GN toolchain-selection constraints or
  low-level properties rather than user-facing Bazel features.
- **`gcc`**: Zircon kernel GCC toolchains are GN-only; Bazel builds Clang only.
- **Disaggregated `coverage` and `profile` tags**: Rather than forwarding the
  generic `"coverage"` and `"profile"` GN tags raw, `bazel_args.gni` routes
  them to `"coverage"`, `"coverage-cts"`, `"coverage-rust"`, `"profile"`, and
  `"profile-rust"` based on `coverage_clang`, `coverage_rust`, and
  `toolchain_variant.configs`. Use `//build/bazel/config/select/is_coverage` and
  `//build/bazel/config/select/is_profile` when selecting on any coverage or
  any PGO collection mode.

## Package Layout

- **`//build/bazel/config/variant_features/BUILD.bazel`**:
  Iterates over `SUPPORTED_VARIANT_FEATURES` from
  `@fuchsia_rules_common//build_flags:variant_defs.bzl` to declare, for each
  feature `<feature>`, a `feature_flag()` (`:<feature>`) and matching
  `config_setting()` predicates (`:<feature>_true` and `:<feature>_false`),
  all with `visibility = ["//:__subpackages__"]`.

## Checklist: Adding a New Variant or Tag

When adding a new GN variant or variant tag that Bazel targets or `build_flags`
need to query:

1. **GN definition**: Add any new tag string to `all_variant_tags` in
   `//build/toolchain/variant_tags.gni` and define the variant in
   `known_variants` (`//build/config/BUILDCONFIG.gn`). Avoid choosing a Bazel
   feature name reserved by upstream Bazel (such as `"thin_lto"`).

2. **GN -> Bazel forwarding**: Update `//build/bazel/config/bazel_args.gni` to
   detect the tag in `toolchain_variant.tags` and/or config label in
   `toolchain_variant.configs` and append the leaf Bazel feature name to
   `_enabled_features`.

3. **Canonical metadata (`variant_defs.bzl`)**: Add the feature to
   `SUPPORTED_VARIANT_FEATURES`, `FEATURE_TO_IMPLIED_GN_TAGS`, and (if
   instrumented) `INSTRUMENTED_TAG_FEATURES` in
   `//build/bazel_sdk/fuchsia_rules_common/build_flags/variant_defs.bzl`.
   `//build/bazel/config/variant_features/BUILD.bazel` and
   `sanitizer_default_options.bzl` derive their targets from `variant_defs.bzl`
   automatically.

4. **Toolchain registration and variant flags**:
   - Ensure a `feature(name = "<feature>", ...)` is created in
     `//build/bazel_sdk/bazel_rules_fuchsia/common/toolchains/clang/sanitizer.bzl`
     or in `toolchain_utils.bzl` (`known_feature_names` validation fails
     analysis if `enabled_features` contains an unregistered feature name).
   - Declare a `build_flags()` target for any Rust compiler flags (plus an
     `extra_linker_flags()` target for executable runtime deps if needed) and
     wire it into `//build/config:default_variant_build_flags` (and
     `//build/config:default_variant_executable_deps`).

5. **Runtime sysroot registration (when applicable)**: If binaries built under
   the variant request a variant-specific runtime dynamic linker path
   (`<variant>/ld.so.1`), export the variant for Bazel packaging (see
   `//zircon/public/sysroot_sdk/README.md`):

   - **GN sysroot export**: Add the variant to the `sysroot_variants`
     `LINT.IfChange` group in `//sdk/lib/c/sysroot_entries.gni` and follow
     its `LINT.ThenChange` targets.

   - **Bazel sysroot & runtime packaging**: Add the variant to
     `CLANG_RUNTIME_FEATURE_FLAGS`, `DYNAMIC_LINKER_OVERRIDE_FEATURES`, and
     the `sysroot_variants` `LINT.IfChange` group (`CLANG_RUNTIME_VARIANTS`)
     in `//build/bazel_sdk/fuchsia_rules_common/build_flags/variant_defs.bzl`,
     and follow its `LINT.ThenChange` targets.

## Usage Example

```starlark
load("@fuchsia_rules_common//build_flags:build_flags.bzl", "build_flags")

build_flags(
    name = "foo",
    rustflags = select({
        "//build/bazel/config/variant_features:instrumented_true": ["-Cpasses=..."],
        "//conditions:default": [],
    }),
    visibility = ["//:__subpackages__"],
)
```
