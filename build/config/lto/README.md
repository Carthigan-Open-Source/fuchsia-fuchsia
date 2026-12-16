# Link-Time Optimization (LTO) & RBE Worker Selection in Fuchsia

This document explains how Link-Time Optimization (LTO) and ThinLTO are configured
and executed across Fuchsia's build systems (GN and Bazel), and how link actions
are routed to larger Remote Build Execution (RBE) worker pools when LTO is active.

---

## 1. Overview: LTO and ThinLTO

Link-Time Optimization allows the compiler and linker to perform whole-program
optimizations across translation unit boundaries. In Fuchsia, two flavors are
supported:

- **Full LTO** (`-flto`, Rust: `-Clto=fat`): The compiler emits LLVM bitcode into
  object files (`.o`, `.rlib`). During final linking, the linker aggregates all
  transitive bitcode into a single monolithic LLVM compilation and optimization
  pipeline before emitting machine code. This achieves maximal optimization but
  requires substantial memory and CPU time at link time.
- **ThinLTO** (`-flto=thin`, Rust: `-Clto=thin`): The compiler generates bitcode
  along with compact summary indexes. The linker performs global analysis on the
  summaries, then imports cross-module functions and optimizes and codegens each
  module in parallel across multiple worker threads.

### Activation Mechanisms

In Fuchsia, LTO/ThinLTO can be enabled in two ways:

1. **Toolchain Variants**:
   - Setting `select_variant = [ "lto" ]` or `select_variant = [ "thinlto" ]`
     (or targeting specific components with variant selectors) adds `"lto"` to
     `toolchain_variant.tags` (and `//build/config/lto:thinlto` to
     `toolchain_variant.configs` for ThinLTO).
   - In Bazel, `//build/bazel/config/bazel_args.gni` forwards the leaf feature
     in `--@fuchsia_rules_common//build_flags:enabled_features` (`"lto"` for
     full LTO, or `"thinlto"` for ThinLTO, spelled without an underscore so it
     does not trigger upstream Bazel's `"thin_lto"` distributed LTO indexing
     paths). `feature_flag()` derives `//build/bazel/config/variant_features:lto_true`
     when `"thinlto"` or `"cfi"` is active, alongside
     `//build/bazel/config/variant_features:thinlto_true`.

2. **Compilation Optimization Modes (`optimize`)**:
   - Global or per-toolchain `optimize` settings in `//build/config/BUILD.gn`
     (and forwarded to Bazel via `--//build/bazel/config/variables:optimize=<mode>`):
     - `moderate_lto`, `size_lto`, `speed_lto`: Enable full LTO for Clang and Rust.
     - `moderate_thinlto`, `size_thinlto`, `speed_thinlto`: Enable ThinLTO for Clang and Rust.
     - `size_thinlto_clang`: Enables ThinLTO for Clang binaries only (Rust uses standard optimization).

### Compatibility Guard: `lto-if-compatible` / `thinlto-if-compatible`

Both `BUILD.gn` and `BUILD.bazel` define `lto-if-compatible` and
`thinlto-if-compatible`. When an `optimize_*_lto` or `optimize_*_thinlto` mode is
selected, LTO is automatically disabled if the toolchain is instrumented
(sanitizers like ASan, MSan, UBSan, or coverage/profiling), because combining LTO
with compiler instrumentation can lead to incompatible compiler passes or
prohibitive link times and binary sizes.

---

## 2. GN Build Configuration (`BUILD.gn`)

The configurations in `//build/config/lto/BUILD.gn` define compiler and linker
flags:

- `lto`: Enables full LTO (`-flto`, `-Clto=fat`, `-Zdylib-lto`).
- `thinlto`: Composed of `thinlto-clang` and `thinlto-rust`.
- `thinlto-clang`: Passes `-flto=thin`, limits ThinLTO threads via
  `-Wl,--thinlto-jobs=${thinlto_jobs}`, sets `-Wl,--thinlto-cache-dir=${thinlto_cache_dir}`,
  and includes `//build/config/rbe:big_rbe_machine`.
- `thinlto-rust`: Passes `-Clto=thin`, sets `--thinlto-cache-dir=${thinlto_cache_dir}`,
  and includes `//build/config/rbe:big_rbe_machine`.
- `fat-lto-objects`: Generates object files containing both native code and LLVM
  bitcode (`-ffat-lto-objects`), enabling bitcode linking when LTO is active
  while allowing standard non-LTO links to succeed without recompilation.
- `lto-workarounds`: Applies linker flags to ensure proper PIC relocation models
  and TLS descriptor generation during LTO.
- `lto-rust-linker-plugin`: Enables `-Clinker-plugin-lto` for rlibs so LLVM bitcode
  is preserved for consumption by LLD.
- `lto-whole-program-devirtualization`: Enables `-fwhole-program-vtables` for
  self-contained binaries that do not expose external C++ ABI (e.g. host tools).

### GN RBE Worker Routing

Because ThinLTO and LTO link steps are multi-threaded and require significantly
more memory (frequently exceeding standard container memory limits), link actions
can run out of memory (OOM) on default RBE workers.

In GN:
- `thinlto-clang` and `thinlto-rust` include `//build/config/rbe:big_rbe_machine`.
- `//build/config/rbe:big_rbe_machine` appends `--remote-worker-pool=large` to
  `ldflags` (when `link_rbe_enable` is true) and `rustflags` (when `rust_rbe_enable` is true).
- Fuchsia's RBE wrapper scripts (`//build/rbe/cxx_link_remote_wrapper.py` and
  `//build/rbe/rustc_remote_wrapper.py`) wrap the tool invocations. The wrapper
  script intercepts `--remote-worker-pool=large`, strips it from the compiler/linker
  command line so the underlying compiler never sees it, and forwards
  `--platform=Pool=large_worker` to `rewrapper`.

---

## 3. Bazel Build Configuration (`BUILD.bazel`)

`//build/config/lto/BUILD.bazel` mirrors the GN configurations using `build_flags()`
and `compiler_build_flags()`.

### Key Differences from GN

1. **ThinLTO Cache Directory (`--thinlto-cache-dir`)**:
   Omitted in Bazel. In GN/Ninja, ThinLTO writes intermediate object files into an
   unmanaged directory outside Ninja's dependency tracking. This is incompatible
   with Bazel's hermetic sandboxing and remote execution, where all action inputs
   and outputs must be explicitly declared and tracked.
2. **`//build/config/rbe:big_rbe_machine`**:
   Omitted from Bazel compiler and linker build flags. In Bazel, remote actions do
   not run through Fuchsia's Python wrapper scripts (`cxx_link_remote_wrapper.py`).
   Passing `--remote-worker-pool=large` in `ldflags` or `rustflags` would result
   in an unknown flag error from `lld` or `rustc`.
   Instead, Bazel natively constructs the RBE `Platform` protobuf for each action
   by merging `exec_properties` defined on the action's **execution platform** and
   the **target** (see `PlatformUtils.getPlatformProto` in Bazel).

### Routing C++ Link Actions (`CppLink`) to Large RBE Workers in Bazel

In `@rules_cc`:
- C++ rules (`cc_binary`, `cc_test`, `cc_library` shared libraries, as well as
  SDK and third-party C++ rules) assign `CppLink` actions to the `"cpp_link"`
  execution group (`exec_group`).
- `CppCompile` actions and other actions run in the default execution group.

To route `CppLink` actions to large RBE workers:
1. In `//build/bazel/config/bazel_args.gni` (evaluated independently for the
   Fuchsia default toolchain and the host default toolchain), `_has_lto` is
   computed as `true` when `"lto"` is in `toolchain_variant.tags` or `optimize`
   is an LTO/ThinLTO mode. Its value is written as `has_lto` to
   `$BUILD_DIR/bazel_args/{fuchsia,host}.json`.
2. In `//build/bazel/scripts/workspace_utils.py`, `GnBuildArgs.generate_platforms_flags_bzl`
   reads `has_lto` from both JSON files and exports `fuchsia_has_lto` and `host_has_lto`
   as booleans in `@fuchsia_build_info//:platforms_flags.bzl` (with `False` default
   fallbacks in `//build/bazel/scripts/fake_build_info/platforms_flags.bzl` for
   `minimal_workspace.py` / `fx rbe auth`).
3. In `//build/bazel/platforms/BUILD.bazel`:
   ```python
   load("@fuchsia_build_info//:platforms_flags.bzl", "fuchsia_has_lto", "host_has_lto", "platform_flags_map")

   _RUST_EXEC_GROUPS = [
       "rustc",
       "rustdoc",
   ]

   _linux_x64_exec_properties = (
       build_config.rbe_remote_exec_properties |
       {
           group + "." + k: v
           for group in _RUST_EXEC_GROUPS
           for k, v in build_config.rbe_large_exec_properties.items()
       } |
       (
           {
               "cpp_link." + k: v
               for k, v in build_config.rbe_large_exec_properties.items()
           } if (fuchsia_has_lto or host_has_lto) else {}
       )
   )

   platform(
       name = "linux_x64",
       ...
       exec_properties = _linux_x64_exec_properties,
   )
   ```
   Prefixing execution property keys with `"cpp_link."` (e.g. `"cpp_link.Pool": "large_worker"`)
   instructs Bazel to apply those properties specifically to actions in the `"cpp_link"`
   execution group, routing `CppLink` actions to the large RBE worker pool while keeping
   `CppCompile` and other default-group actions on standard workers.

### Routing Rust Actions to Large RBE Workers in Bazel

Upstream `@rules_rust` does not define explicit execution groups, so Fuchsia carries a local
vendor patch (`//build/bazel/vendor_patches/rules_rust-0.74.0/0008-rules_rust-exec-groups.patch`)
that mirrors `@rules_cc`'s `"cpp_link"` pattern by defining:
- `"rustc"` on all `rust_*` compilation rules (used by `Rustc` and `RustcMetadata` actions),
- `"rust_clippy"` on `rust_clippy_aspect` (used by `Clippy` actions), and
- `"rustdoc"` on `rust_doc` and `rust_doc_test` (used by `Rustdoc` and `RustdocTestCompile` actions).

`//build/bazel/platforms:linux_x64` routes the `"rustc"` and `"rustdoc"` execution groups to
`build_config.rbe_large_exec_properties` unconditionally, covering first-party Fuchsia wrappers,
raw `@rules_rust` targets, and vendored third-party crates (`//third_party/rust_crates/vendor/**`)
across both host and Fuchsia builds.

`"rust_clippy"` is intentionally **not** routed to large workers: `Clippy` actions only emit
metadata (no codegen, LTO, or linking), so they stay on the default RBE worker pool. This
matches GN, where `//build/rust/clippy_wrapper.py` drops `--remote-*` pseudo-flags such as
`--remote-worker-pool=large`.

In addition, Fuchsia's in-tree linked Rust wrapper macros (`rustc_binary`, `rustc_test`,
`rustc_dylib`, `rustc_cdylib`, `rustc_staticlib`, `rustc_proc_macro`, and `generate_unit_tests`)
still call `with_fuchsia_rust_link_exec_properties()` in `//build/bazel/rules/rust/common.bzl`
gated on `//build/config/lto:rust_lto_enabled`, which ensures LTO link actions stay on large
workers even if global `"rustc"` routing on `:linux_x64` is ever narrowed.

### Limitations and Trade-offs

This design is intentionally kept simple to facilitate review, ensure stability, and
avoid complex build-graph interactions (such as the `ActionConflictException` that
arises when registering multiple execution platforms with distinct labels for host
and Fuchsia targets). However, it introduces one key trade-off:

1. **Fuchsia / Host Coupling on the Execution Platform**:
   Bazel reads `exec_properties` from the **execution platform**
   (`--host_platform=//build/bazel/platforms:host`, resolving to
   `//build/bazel/platforms:linux_x64`), rather than the **target platform**
   (`--platforms=...`). Furthermore, Bazel evaluates registered execution platforms
   in a constant empty configuration, meaning `select()` expressions on build flags
   cannot be used dynamically within `platform(exec_properties = ...)`.

   Because `:linux_x64` executes actions for both Fuchsia targets and host tools,
   execution-group routing on `:linux_x64` applies uniformly across both Fuchsia and
   host builds (for `cpp_link` whenever `fuchsia_has_lto or host_has_lto` is true, and
   unconditionally for `rustc` and `rustdoc`).

---

## 4. Disabling LTO for Host, Proc-Macro, and Exec Targets

Build-time tools (host tools, Rust `proc-macro` crates, and Bazel `exec`-transitioned
dependencies) avoid default LTO/ThinLTO for three reasons:

- **Link latency and worker memory**: Linking build tools with whole-program LTO slows
  down incremental builds and risks RBE worker OOMs on standard workers.
- **Proc-macro dynamic loading**: Prebuilt `rustc` `dlopen`s compiled proc-macro shared
  libraries during host compilation; emitting LLVM bitcode or mismatched LTO/sanitizer
  state breaks host plugin loading.
- **Selective opt-out ergonomics**: Individual targets still expect
  `configs -= [ "//build/config:default_optimize" ]` (GN) or
  `disable_build_flags = [ "//build/config:default_optimize" ]` (Bazel) to drop
  default optimization cleanly without leaving fallback non-LTO optimization flags active.

### GN: Host Toolchains and `rust_proc_macro`

1. **Host tools use `host_optimize`**:
   In `//build/config/compiler.gni`, host toolchains (`is_host || toolchain_environment == "linux"`)
   evaluate `compilation_settings.host_optimize` from `//build/config/compilation_modes.gni`
   rather than `fuchsia_optimize`. For example, `balanced` and `release` modes set
   `fuchsia_optimize = "size_thinlto_clang"` / `"size_lto"` while keeping `host_optimize = "size"`.
   Host toolchains also ignore Fuchsia-only `select_variant` rules unless explicitly targeted.
2. **Rust proc-macros (`default_rust_proc_macro_configs` and `//build/rust/rustc_macro.gni`)**:
   - `//build/config/BUILD.gn` defines `//build/config:default_optimize_without_lto`, which
     strips `_lto`, `_thinlto`, and `_thinlto_clang` suffixes from `optimize` and forwards to
     the matching `:optimize_*` config. This keeps non-LTO compiler optimization and sibling
     configs intact (which GN's flat `configs -= [...]` cannot do inside nested `default_optimize`).
   - `default_rust_proc_macro_configs` (`//build/config/BUILDCONFIG.gn`) iterates
     `default_shared_library_configs` in order, replacing `//build/config:default_optimize`
     in-place with `//build/config:default_optimize_without_lto` and dropping top-level
     `//build/config/lto{,:lto,:thinlto}` entries so relative flag precedence is preserved.
   - `set_defaults("rustc_macro")` intentionally keeps `default_shared_library_configs` so
     build files can write `configs -= [ "//build/config:default_optimize" ]`;
     `//build/rust/rustc_macro.gni` then replays the same in-place swap late on
     `invoker.configs`.

### Bazel: Host Platform, `rustc_proc_macro`, and `exec` Targets

1. **Host vs. `exec` configurations**:
   Unlike GN's separate `host_toolchain` evaluation of `host_optimize`, Bazel passes the
   top-level Fuchsia `optimize` build setting (`--//build/bazel/config/variables:optimize=<mode>`)
   and variant `--features` across Bazel's `exec` transition (`-exec-` output configs). As a
   result, evaluating `//build/config:default_optimize` directly inside an `exec` Rust action
   during a Fuchsia LTO/ThinLTO build would otherwise inherit Fuchsia's LTO optimization mode.
2. **Late swap in `@fuchsia_rules_common//build_flags`**:
   - `//build/bazel/config:bazel_default_configs_json` (`//build/bazel/config/BUILD.gn`)
     exports `rust_proc_macro` by filtering `default_shared_library_configs` to drop
     top-level `//build/config/lto{,:lto,:thinlto}` and shared-library/executable extras while
     retaining `//build/config:default_optimize`, alongside `non_lto_optimize_source`
     (`//build/config:default_optimize`) and `non_lto_optimize_target`
     (`//build/config:default_optimize_without_lto`).
   - `//build/bazel/scripts/bazel_build_flags.py` emits these on `build_flags_toolchain_instance`
     as `rust_proc_macro_build_flags`, `rust_non_lto_optimize_source`, and
     `rust_non_lto_optimize_target` (carried on `DefaultBuildFlagsSetInfo`).
   - Rust toolchain and target rules in `@fuchsia_rules_common//build_flags` call
     `apply_rust_non_lto_optimize_swap()` (`//build/bazel_sdk/fuchsia_rules_common/build_flags/toolchain.bzl`)
     on `proc-macro` and `exec` targets *after* `disable_build_flags` has already pruned
     disabled defaults (see `//build/bazel_sdk/fuchsia_rules_common/build_flags/README.md`).
3. **Variant-feature opt-out on `rustc_proc_macro`**:
   `rustc_proc_macro()` (`//build/bazel/rules/rust/rustc_proc_macro.bzl`) also unconditionally
   applies a Starlark transition with `exclude_toolchain_tags = ["lto"]` and
   `disable_instrumentation = True`, stripping variant `--features` (`lto`, `thinlto`, and
   sanitizers/coverage) across the proc-macro and its dependency subtree even when `select_variant`
   enables them globally.
