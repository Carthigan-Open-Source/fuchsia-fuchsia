# `build_flags()` Bazel rules in the Fuchsia build

## Overview

The definitions in this directory implement the `build_flags()` Bazel rule,
used to implement the equivalent of GN `config()` items, i.e. targets that
carry groups of compiler / linker flags, that can be applied to their
direct dependents, but also used to define the default toolchain flags
used by C++ and Rust actions.

Build flags are used to solve different problems in a consistent way:

- A way to define *default* C++ and Rust toolchain flags that is
  consistent with the GN `config()`-based definitions used in
  `//build/config/BUILDCONFIG.gn`.

- A way for Bazel targets to specify compiler and linker overrides
  in a way similar to GN `config()`s. This makes porting existing Fuchsia
  GN targets to Bazel considerably easier.

- A way for C++ and Rust Bazel targets to specify exclusion of certain
  flags, even if they are part of the toolchain defaults. For example if
  one wants to force a target to always be compiled in "debug" mode, even
  if the default is "release".

There are several subtle differences between Bazel `build_flags()`
and GN `config()`s that are documented below.

## C++ Examples

### Target overrides

Here's an example where two `build_flags()` targets are defined. They
store groups of flags through Bazel providers, and do not build
anything:

```py
# From //src/build_flags/BUILD.bazel
build_flags(
    name = "optimize_size",
    cflags = [ "-Os" ],
)

build_flags(
   name = "thinlto",
   cflags = [ "-flto=thin" ],
   ldflags = [ "-flto=thin" ],
   rustflags = [ "-Clto=thin" ],
)
```

They can be used to define compiler and linker overrides for individual
target definition, for example:

```py
# From //src/foo/BUILD.bazel
load("//build/bazel/rules/cc/fx_cc_binary.bzl", "fx_cc_binary")

fx_cc_binary(
    name = "bin1",
    srcs = [ "main.cc" ],
    build_flags = [
      "//src/build_flags:optimize_size",
      "//src/build_flags:thinlto",
    ]
)
```

Where `fx_cc_binary()` is a special wrapper macro that generates a
`cc_binary()` with the right final flags, based on the labels to
`build_flags()` targets that appear as the `build_flags` value.

This is conceptually equivalent to a definition like:

```py
cc_binary(
    name = "bin1",
    srcs = [ "main.cc" ],
    copts = [ "-Os", "-flto=thin" ],
    linkopts = [ "-flto=thin" ],
)
```

However, the implementation is very different (see "Implementation Details"
section below for details).

IMPORTANT: The `build_flags` overrides only affect the current target,
not its dependencies. They also do not affect dependents (with one exception
for `ldflags`, see the "Configs vs Build Flags" section below).

This matches the use of non-public `config()` labels in a GN target
definition which would look like:

```py
config("optimize_size") {
  cflags = [ "-Os" ]
}

config("thinlto") {
  cflags = [ "-flto=thin" ]
  ldflags = cflags   # see note below
  rustflags = [ "-Clto=thin" ]
}

executable("bin1") {
  sources = [ "main.cc" ]
  configs += [
    ":optimize_size",
    ":thinlto",
  ]
}
```

Notice that `ldflags = cflags` is a valid expression in GN,
but not in Bazel, where each attribute definition is really
a function call 'parameter=argument` expression.

### Excluding default toolchain flags

In GN, each binary target type has its own list of GN `config()` that are
applied by default to all target definitions of that type. These are set
by calling `set_defaults()` in `//build/config/BUILDCONFIG.gn`.

This list appears as `configs` in GN target definitions, and can be changed
directly within it. For example here's how to ensure that a given target
gets always compiled in debug mode, independent of the `args.gn` values.

```py
# For this example, assume //build/config:{release,balanced,debug} is used by
# default based on the content of args.gn

executable(
    name = "bin2",
    srcs = [ "main2.c" ]
    configs += [ "//build/config:debug" ]
    configs += [ "//build/config:release", "//build/config:balanced" ]
    configs -= [ "//build/config:release", "//build/config:balanced" ]
)
```

This can look confusing but can be explained:

- At the start of the target definition, `configs` is pre-populated with
  the list of `config()`s that apply to all `executable()` targets in the
  current GN toolchain. In a typical build, this would include one of
  `//build/config:{release,balanced,debug}`, based on the content of
  `args.gn`.

- The `configs += [ "//build/config:debug" ]` appends the `debug` config
  label unconditionally. Since labels in `configs` are de-duplicated
  automatically by GN when resolving the graph, this does nothing
  if `configs` already includes this label.

- The next two lines are used to remove the `release` and `balanced`
  labels from `configs` conditionally. One line to add both the `release`
  and `balanced` flags, and another line to remove *all instances* of
  these flags from `configs`. The first is needed to avoid a GN error
  if `configs` doesn't include one of the values.

The end result is that no `release` or `balanced` label will persist in
`configs`, and one or two instances of `debug` might be in it, which will
be deduplicated automatically anyway.

The corresponding example in Bazel is much simpler and uses the
`disable_build_flags` attribute as in:

```py
fx_cc_binary(
    name = "bin2",
    srcs = [ "main2.cc" ],

    # Always compile this binary in debug mode, even
    # if the current args.gn selects "release" or "balanced"
    build_flags = [ "//build/config:debug" ],
    disable_build_flags = [
        "//build/config:release",
        "//build/config:balanced",
    ],
)
```

With Bazel `build_flags()`, the default list is not available to target
definitions, so instead, `disable_build_flags` can be used to pass a list
of labels that MUST be omitted from the final build flags.

Note that `disable_build_flags` is applied after `build_flags`, so any label that
appears in both lists will *not* be in the final result.

## Rust examples

The `rustc_xxx()` rules from `//build/bazel/rules/rust:...` have been
updated to support `build_flags` labels similar to the C++ `fx_cc_xxx()`.
E.g.:

```py
build_flags(
    name = "extra_rust_flags",
    rustflags = [ .... ],
)

rustc_binary(
    name = "rust_bin1",
    ...
    build_flags = [ ":extra_rust_flags" ],
)
```

Both `build_flags` and `disable_build_flags` are supported for Rust targets,
matching the semantics of C++ targets:

- `disable_build_flags`: Any label specified in `disable_build_flags` is pruned
  from the final build flags list (including default flags provided by the toolchain).

- Non-configurable attributes (`select()`): Like `build_flags`,
  `disable_build_flags` on Rust targets is currently non-configurable
  (`configurable = False`; see https://fxbug.dev/516778625). Place `select()`
  expressions inside the `build_flags()` definition instead:

  ```py
  build_flags(
      name = "extra_fuchsia_rust_flags",
      rustflags = select({
        "@platforms//os:fuchsia": [ ... ],
        "//conditions:default": [],
      }),
  )

  rustc_binary(
      name = "rust_bin1",
      ...
      build_flags = [ ":extra_fuchsia_rust_flags" ],
  )
  ```

- Flag propagation: `_final_rust_build_flags` resolves `build_flags` and
  `disable_build_flags` into a single `rustc_build_flags_target` exposing
  `OutputGroupInfo` response files (`rust_default_compile` applied before
  `lint_config` and `rust_compile` applied after `lint_config`) together with
  `TemplateVariableInfo` (`RUSTC_*_FLAGS_CFGS` and `RUSTC_*_ENV_JSON`), which
  `@rules_rust` stages directly into compilation actions.

- Extra link inputs and dependencies: When `build_flags()` definitions include
  `extra_linker_flags` (such as link scripts or runtime C++ libraries via `link_deps`
  or `executable_link_deps`), `CcInfo(linking_context = ...)` is forwarded to the
  linking action for Rust binaries, tests, and shared libraries (`cdylib` and `dylib`).

- Fast-path `default_build_flags` restriction: Targets without `build_flags` or
  `disable_build_flags` use toolchain defaults directly without generating
  response or env files. Consequently, macro-provided `default_build_flags` on
  the fast path is only supported on linking rules (`rust_executable` and
  `rust_shared_library`) and must only set link-time input/dependency attributes
  (`link_inputs`, `link_deps`, `executable_link_deps`), not `rustflags`,
  `rustenv`, or `lib_dirs` (`ldflags` is C++-only and ignored by Rust rules).

# Configs vs Build Flags

This section documents the subtle differences between GN `config()`s and
Bazel `build_flags()` definitions, as they are important when porting existing
GN target definitions to the Bazel graph.

These differences come from implementation limitations, as it is impossible
to support all GN features in Bazel.

## No `public_configs` and `all_dependent_configs` support.

In GN, a target can set its `public_configs` argument to a list of labels that
will apply to its *direct dependents*. Similarly, `all_dependent_configs` will
apply a list of config labels to *all transitive dependents* of the current
target.

These are not supported with `build_flag()` due to vast differences on how
Bazel and GN operate. Fortunately, most uses of `public_configs` in the Fuchsia
GN graph are limited to a few special cases:

### Header include search path

Adding an `include_dirs` directory to all dependents for C++ library target.
This looks like:

```py
# //src/foo/BUILD.gn
config("foo.config") {
  include_dirs = [ "include" ]   # For //src/foo/include
}

source_set("foo") {
  ...
  public_configs = [ ":foo.config" ]
}
```

And is used to ensure that `//src/foo/include` will be in the include search
path of all dependent libraries that want to access `foo`'s headers.

In Bazel, this comes *for free*, as the `includes` in the C++ library's
definition is automatically propagated to dependents, as in:

```py
cc_library(
    name = "foo",
    includes = [ "include" ],
    ...
)
```

To add an include path specific to the target itself, use
`copts = [ "-I<path>" ]` instead where `<path>` is relative to the Bazel
execroot (e.g. `-Isrc/foo/include`).

### Macro definitions for public headers

Adding a `defines` macro to all dependents of a C++ library target. This is
similar:

```py
config("bar.config") {
  defines = [ "ENABLE_BAR=1" ],
}

source_set("bar") {
  public_configs = [ ":bar.config" ]
  ...
}
```

In Bazel, the `defines` attribute of a `cc_library()` target is also
propagated automatically to dependents. Targets can use `local_defines`
instead to define macros that only affect the target itself, or use
`copts = [ "-DENABLE_BAR=1" ]`.

```py
cc_library(
  name = "bar",
  defines = [ "ENABLE_BAR=1" ],
)
```

### Adding compiler flags to disable warnings

This is seldom used for third-party libraries whose public headers trigger
many compiler warnings, and which come with a Fuchsia-maintained `BUILD.gn`.

```py
# From //third_party/tink-cc/BUILD.gn

# Used as a public_config() for most Tink libraries.
config("tink_config") {
  cflags = [
    "-Wno-ignored-qualifiers",

    # The tink library uses absl headers containing deprecated API usage.
    "-Wno-deprecated-declarations",

    # The tink library uses absl headers with implicit copy constructors.
    "-Wno-deprecated-copy",

    # The tink library does not restrict extra semicolon.
    "-Wno-extra-semi",
  ]
  ...
}
```

There is *no direct way* to support this in Bazel, the alternatives are:

- Fix the headers (requiring either upgrading the library, or forking it).

- Define a `build_flags()` target to hold the flags then use it in dependents,
  e.g.:

  ```py
  # From //third_party/tink-cc/BUILD.bazel
  load("@fuchsia_rules_common//build_flags:build_flags.bzl")

  # These build flags are required to use the public Tink library headers
  # to silence annoying compiler warnings.
  build_flags(
      name = "tink_public_header_flags",
      cflags = [
          "-Wno-ignored-qualifiers",

          # The tink library uses absl headers containing deprecated API usage.
          "-Wno-deprecated-declarations",

          # The tink library uses absl headers with implicit copy constructors.
          "-Wno-deprecated-copy",

          # The tink library does not restrict extra semicolon.
          "-Wno-extra-semi",
      ],
  )
  ```

  Then

  ```py
  # From //src/using/tink/BUILD.bazel
  load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

  fx_cc_library(
      name = "foo",
      ...
      build_flags = [ "//third_party/tink-cc:tink_public_header_flags" ],
      deps = [ "//third_party/tink-cc:tink" ],
  )
  ```

## No support for `asmflags`

Bazel doesn't allow its C++ rules to specify assembler-specific flags at all.
If you really need them, you will need to split your targets and use standard
`copts` (or `build_flags()` with `cflags`) to specify them.

## Linker inputs and library dependencies (`extra_linker_flags`)

In GN, `config()` arguments such as `inputs` or `libs` are sometimes used to specify
extra linker inputs (such as linker scripts) or library dependencies. Additionally,
GN `variant()` targets define `executable_deps` for dependencies (like sanitizer default
options or instrumentation autobind) that must only be linked into executables.

The `build_flags()` and `compiler_build_flags()` rules intentionally do *not* support
`inputs` or `libs` attributes. Compiler-side action inputs are not supported by build flags.

However, for linker-specific requirements, the `extra_linker_flags()` rule is provided in
`@fuchsia_rules_common//build_flags:extra_linker_flags.bzl`:

```py
extra_linker_flags(
    name = "custom_linker_script",
    ldflags = [ "-Wl,-T,$(location script.ld)" ],
    link_inputs = [ "script.ld" ],
    link_deps = [ ":custom_runtime_lib" ],
    executable_link_deps = [ ":executable_only_options" ],
)
```

`extra_linker_flags()` only accepts `ldflags`, `link_inputs` (files needed in the linker sandbox),
`link_deps` (targets providing `CcInfo` to link into all linking targets, executables and shared
libraries), and `executable_link_deps` (targets providing `CcInfo` to link into executables only).
It provides `BuildFlagsInfo`, which allows it to be used directly in `build_flags = [...]` on
`fx_cc_*()` targets, or referenced in `subflags = [...]` of `build_flags()` and `compiler_build_flags()`
targets.

Keeping this functionality in a dedicated `extra_linker_flags()` rule ensures that linker inputs
and library dependencies are seldom used, easy to search for in the codebase, and isolated from
general compiler flags.

## No support for `cflags_objc`, `cflags_objcc` or `swiftflags`

The Fuchsia build does not use these GN features anyway.

## No support for `precompiled_header` and `precompiled_source`

The Fuchsia build does not use these GN features anyway.

## A note on `visibility` and `testonly`

Supported as expected in Bazel as they do in GN, i.e. they apply to the
`build_flags()` target definition itself, and their values are not applied
to their dependents.

# Implementation details

## Adding overrides to a `cc_binary()` target

Let's get back to the original example definition:

```py
# From //src/foo/BUILD.bazel
load("//build/bazel/rules/cc/fx_cc_binary.bzl", "fx_cc_binary")

fx_cc_binary(
    name = "bin1",
    srcs = [ "main.cc" ],
    build_flags = [
      "//src/build_flags:optimize_size",
      "//src/build_flags:thinlto",
    ]
)
```

Due to the fact that `fx_cc_binary()` must be a macro, and cannot
access the values of `build_flags()` dependencies when it is
evaluated, it instead generates several targets, that include
response files for the compiler and linker actions, and a final
definition that looks like this:

```py
... some details omitted for now.

_generate_final_build_flags(
    name = "bin1.final_build_flags",
    build_flags = [
      "//src/build_flags:optimize_size",
      "//src/build_flags:thinlto",
    ],
    target_type = "executable",
    ...
)

_cc_response_file_rule(
    name = "bin1.cc_compile.build_flags",
    action_kind = "cc_binary",
    final_build_flags = [ ":bin1.final_build_flags" ],
    ...
)

_cc_response_file_rule(
    name = "bin1.cc_link.build_flags",
    action_kind = "cc_link",
    final_build_flags = [ ":bin1.final_build_flags" ],
    ...
)

cc_binary(
    name = "bin1",
    srcs = [ "main.cc" ],
    copts = [ "@$(location :bin1.cc_compile.build_flags)" ],
    linkopts = [ "@$(location :bin1.cc_link.build_flags)" ],
    deps = [
        ":bin1.cc_compile.build_flags",
        ":bin1.final_build_flags",
    ],
    additional_linker_inputs = [
        ":bin1.cc_link.build_flags",
        ":bin1.final_build_flags",
    ],
    features = [ "-fuchsia_default_build_flags" ],
)
```

Where:

- `bin1.final_build_flags` is a target that computes the final set
  of `build_flags()` labels that apply to a given target, and makes
  it available as a provider. This target provides `BuildFlagsListInfo`,
  `DefaultInfo(files = link_inputs)`, and `CcInfo(linking_context = ...)`.
  When added to `additional_linker_inputs` and `deps`, any `link_inputs`,
  `link_deps`, and (for executables) `executable_link_deps` collected from
  `extra_linker_flags()` targets are forwarded to the linking action. Note the use
  of `target_type = "executable"` to match the generation of an executable binary.

- `bin1.cc_compile.build_flags` is a target that generates a
  response file for the compiler action, computed by processing the list
  of labels computed by `bin1.final_build_flags` to only keep the flags
  used by the C++ compiler action. In this case, it will contain
  *all the default compiler flags* (from the toolchain), one per line,
  followed by `-Os` and `-flto`.

- `bin1.cc_link.build_flags` is a target generating a linker
  response file, also from the `bin1.final_build_flags` value. Its content
  is *all default linker flags* followed by `-flto`.

- `copts` in `bin1` contains an `@<path>` command-line argument
  that tells the compiler to use the content of
  `bin1.cc_compile.build_flags` to read arguments, this is
  how the `build_flags()` compiler flags are injected into
  the action.

- `deps` ensures that the artifact is part of the action's
  sandbox when its command is run.

- `linkopts` in `bin1` contains another `@<path>` argument
  to use the output of `bin1.cc_link.build_flags` to read
  linker arguments.

- `additional_linker_inputs` ensures that the artifact is
  part of the action's sandbox when its command is run.
  Due to the way Bazel C++ rules work, adding it to `deps`
  cannot work.

- `features` tells the C++ toolchain to *not* inject the
  default flags in the command-line, as these are already
  included in the response files.

The end result is that the command-line for the compiler
will look like:

```shell
..../clang/bin/clang++ \
     .... \
     @bazel-bin/k8-fastbuild/bin/src/bin1.cxx_compile.build_flags
```

But *in the end* the compiler will see a set of flags corresponding
to the equivalent definition:

```py
cc_binary(
    name = "bin1",
    srcs = [ "main.cc" ],
    copts = [ "-Os", "-flto=thin" ],
    linkopts = [ "-flto=thin" ],
)
```

## Supporting `cc_shared_library()` targets

`fx_cc_shared_library_only()` (which `fx_cc_shared_library()` and
`fx_cc_shared_library_no_import()` delegate linking to) wraps `@rules_cc`'s
`cc_shared_library()`, which cannot use the `deps`-based wiring shown above for
`cc_binary()`:

1. `cc_shared_library()` does not compile sources of its own (`copts`,
   `cxxopts`, and `conlyopts` do not exist) and accepts custom linker arguments
   through `user_link_flags` rather than `linkopts`.
2. `cc_shared_library()` enforces shared-library ownership and export boundaries
   across `deps` (`exports_filter`, `dynamic_deps`, and single-static-link
   checks across shared-library graphs). Attaching a synthetic helper target
   such as `:<name>.final_build_flags` to `deps` is rejected or distorts the
   target's export graph.

Because `fx_cc_shared_library()` and `fx_cc_shared_library_no_import()` compile
`srcs`, `deps`, and `implementation_deps` in an internal `fx_cc_library()`
target and link the `.so` via `fx_cc_shared_library_only()` (with
`fx_cc_shared_library()` then exposing the built `.so` via
`built_cc_shared_library_import()`), they pass `build_flags` and
`disable_build_flags` to both the internal `fx_cc_library()` (which uses the
`deps`-based `cc_library()` wiring) and `fx_cc_shared_library_only()`. On the
`cc_shared_library()` link target, `wrap_cc_macro_args_with_build_flags()` passes
the link response file through `user_link_flags` and attaches both helper
targets to `additional_linker_inputs`:

```py
_final_cc_build_flags(
    name = "shlib1.final_build_flags",
    build_flags = [...],
    target_type = "cxx_shared_library",
    include_link_deps = True,
    existing_deps = [...],
    existing_dynamic_deps = [...],
)

_cc_response_file_internal(
    name = "shlib1.cc_link.build_flags",
    action_kind = "cc_link",
    final_build_flags = ":shlib1.final_build_flags",
)

cc_shared_library(
    name = "shlib1",
    deps = [...],
    dynamic_deps = [...],
    user_link_flags = ["@$(location :shlib1.cc_link.build_flags)"],
    additional_linker_inputs = [
        ":shlib1.cc_link.build_flags",
        ":shlib1.final_build_flags",
    ],
    features = ["-fuchsia_default_build_flags"],
)
```

Not being able to attach `:<name>.final_build_flags` to `deps` has four direct
consequences across the `build_flags()` implementation:

- **Serializing `link_deps` into the link response file (`include_link_deps`,
  `extra_cpp_link_items`, `extra_cpp_link_flags`)**:
  `additional_linker_inputs` only stages `DefaultInfo.files` into the linker
  sandbox and ignores `CcInfo(linking_context = ...)`. When
  `include_link_deps = True`:
  - `_final_cc_build_flags` adds library artifacts (including object-only
    `LibraryToLink.pic_objects`) and `additional_inputs` from
    `BuildFlagsInfo.link_deps` to `DefaultInfo.files` so
    `additional_linker_inputs` stages them into the sandbox. This is gated on
    `include_link_deps` so `cc_binary()` (which also lists
    `:<name>.final_build_flags` in `additional_linker_inputs` for `link_inputs`)
    does not stage unused PIC static archives alongside the non-PIC archives it
    links via `deps`. Note that unlike `dynamic_deps`,
    `additional_linker_inputs` does not merge `data_runfiles` on
    `cc_shared_library()`, so runtime shared-library dependencies still belong
    in `dynamic_deps`.
  - `_cc_response_file_internal` writes those library paths (wrapped in
    `-Wl,--whole-archive` / `-Wl,--no-whole-archive` when `alwayslink = True`,
    assuming Fuchsia's in-tree ELF/`ld.lld` toolchains on `@platforms//os:fuchsia`
    and `@platforms//os:linux`) and `user_link_flags` directly into
    `:<name>.cc_link.build_flags`.
  - `BuildFlagsListInfo` exposes two representations of those arguments:
    `extra_cpp_link_items` (mixing `str` flags and `File` objects written via
    `Args.add_all()` so Bazel preserves execution-time RBE path mapping) and
    `extra_cpp_link_flags` (`list[str]` paths used by
    `_cc_response_file_internal` to populate `ResponseFileContentInfo`, and by
    analysis tests). Static command reconstruction in `bazel_build_args.py`
    queries `ResponseFileContentInfo` via `expand_build_args_json.cquery`.

- **Manual `deps` / `dynamic_deps` deduplication (`existing_deps`,
  `existing_dynamic_deps`)**:
  Because `include_link_deps = True` injects libraries via `user_link_flags`
  outside `cc_shared_library()`'s native linker graph, Bazel cannot
  automatically deduplicate them against libraries already linked through `deps`
  or exported by `dynamic_deps`. `_final_cc_build_flags` therefore inspects
  `existing_deps` (`CcInfo`) and `existing_dynamic_deps`
  (`CcSharedLibraryInfo`, including transitive `dynamic_deps` and `exports`) in
  `_compute_link_deps_flags()` to skip already-linked owners and library files,
  avoiding duplicate-symbol errors or statically re-bundling symbols provided by
  a dynamic dependency. Note that `CcSharedLibraryInfo.link_once_static_libs`
  (libraries privately linked into an upstream `dynamic_deps` DSO rather than
  exported) is intentionally neither skipped nor rejected: `link_deps` models
  per-DSO hidden runtime support archives (matching GN's
  `toolchain_variant.link_deps`) that each shared library must link for itself
  without requiring `linkable_more_than_once` tags; stateful libraries with
  static initializers or ODR requirements belong in `deps` / `dynamic_deps`,
  not `build_flags(link_deps = ...)`.

- **Explicit PIC static archive validation**:
  Native `cc_shared_library()` linking automatically selects
  `pic_static_library` and rejects non-PIC-only archives. When serializing
  `link_deps` manually in `_compute_link_deps_flags()`, the rule must explicitly
  prefer `pic_static_library` (before `interface_library`, `dynamic_library`,
  and `pic_objects`) and fail analysis if a `link_deps` target only provides a
  non-PIC `static_library` or non-PIC object-only `LibraryToLink.objects`.

- **Aspect inspection via `additional_linker_inputs`
  (`collect_build_flags_labels_aspect`)**:
  Because `cc_shared_library()` has no `:<name>.final_build_flags` entry in
  `deps`, `collect_build_flags_labels_aspect` in `aspects.bzl` checks `deps`
  first (covering `cc_library()` and `cc_binary()`, where
  `:<name>.final_build_flags` is attached unconditionally) and falls back to
  `additional_linker_inputs` for `cc_shared_library()`.

## Adding overrides to a `rustc_binary()` target

Rust targets use the same `build_flags` and `disable_build_flags` attributes
via `wrap_rust_macro_args_with_build_flags()` in
`@fuchsia_rules_common//build_flags:rust.bzl`, using two execution paths to
avoid generating per-target response files in the common case:

### Fast path vs. slow path

- **Fast path (neither `build_flags` nor `disable_build_flags` is set)**:
  `rust_toolchain_with_build_flags()` populates `rust_toolchain`'s gated
  `default_rustc_flags_for_crate_types`,
  `default_exec_rustc_flags_for_crate_types`, and `default_rustc_env` directly
  from `@fuchsia_rules_common//build_flags:toolchain_type` (using
  `rust_proc_macro_build_flags` and `apply_rust_non_lto_optimize_swap()` for
  both `proc-macro` and `exec` targets; see
  [Non-LTO optimization for proc-macro and exec targets](#non-lto-optimization-for-proc-macro-and-exec-targets)).
  Executable and shared-library targets attach a shared target via
  `fast_path_link_dep` (such as
  `//build/bazel/rules/rust:default_rust_executable_link_deps` or
  `//build/bazel/rules/rust:default_rust_shared_library_link_deps`) to
  `link_deps`, falling back to a per-target `<name>.final_build_flags` when
  `fast_path_link_dep` is omitted. Standalone `rust_test(crate = ...)` targets
  take the slow path below (replacing defaults only when `disable_build_flags`
  is set on the test or inherited from the wrapped crate; debug-symbol
  collection mirrors this via `crate_build_flags_dep_map`, see
  `//build/bazel/debug_symbols/README.md`). No per-target response or env
  files are generated for other fast-path targets.

  Prefer `rustc_flags` (fast path) over `build_flags` (slow path) for
  target-local literal flags (such as `--cfg=...`), which also sync to GN
  `rustflags` via `bazel2gn`. Use `build_flags` for reusable or shared config
  targets (`//build/config/...`, synced by `bazel2gn` as GN `configs`),
  `select()`-conditional flag bundles, `lib_dirs`, or `link_deps` /
  `executable_link_deps`.

- **Slow path (`build_flags`, `disable_build_flags`, or `rust_test(crate = ...)` is set)**:

  A single `_final_rust_build_flags` helper target (`<name>.final_build_flags`)
  is emitted and wired via `rustc_build_flags_target`. It directly writes any
  needed response files (`<name>.rust_default_compile.build_flags` and
  `<name>.rust_compile.build_flags`) into `OutputGroupInfo`, exports `--cfg`
  metadata and JSON-encoded `rustenv` dicts via `TemplateVariableInfo`, and
  exposes exact emitted response-file contents via `ResponseFileContentInfo`:

  - When only `build_flags` is set (`disable_build_flags` is empty), toolchain
    defaults stay on the fast path (no `features = ["-fuchsia_default_build_flags"]`
    and no default response file); `_final_rust_build_flags` emits only
    `<name>.rust_compile.build_flags` (when non-empty) and target `rustenv`.
  - When `disable_build_flags` is non-empty (or a wrapped crate on
    `rust_test(crate = ...)` disabled defaults), defaults are disabled via
    `features = ["-fuchsia_default_build_flags"]` and replaced by surviving
    defaults emitted in `<name>.rust_default_compile.build_flags` and
    `RUSTC_DEFAULT_ENV_JSON`. For example:

  ```py
  # From //src/foo/BUILD.bazel
  load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")

  rustc_binary(
      name = "bin1",
      srcs = ["src/main.rs"],
      build_flags = ["//src/build_flags:thinlto"],
      disable_build_flags = ["//build/config:werror"],
  )
  ```

  `wrap_rust_macro_args_with_build_flags()` expands this into:

  ```py
  _final_rust_build_flags(
      name = "bin1.final_build_flags",
      default_build_flags = ["//build/config/fuchsia:maybe_scudo_default_options"],
      build_flags = ["//src/build_flags:thinlto"],
      disable_build_flags = ["//build/config:werror"],
      emit_default_flags = True,
      emit_target_flags = True,
      target_type = "rust_executable",
  )

  rust_binary(
      name = "bin1",
      srcs = ["src/main.rs"],
      features = ["-fuchsia_default_build_flags"],
      rustc_build_flags_target = ":bin1.final_build_flags",
      link_deps = [":bin1.final_build_flags"],
  )
  ```

### Non-LTO optimization for proc-macro and exec targets

Bazel `exec` (`-exec-` configuration) and `rust_proc_macro` targets inherit
top-level `optimize` build settings (`--//build/bazel/config/variables:optimize`),
which select LTO/ThinLTO on Fuchsia builds. Instead of storing an already-swapped
non-LTO target in `rust_proc_macro_build_flags`, `rust_proc_macro_infos` retains
the canonical optimization target (`rust_non_lto_optimize_source_label`, i.e.,
`//build/config:default_optimize`, with top-level `//build/config/lto*` and
variant configs omitted), and `apply_rust_non_lto_optimize_swap()` substitutes
`rust_non_lto_optimize_target_info` (`//build/config:default_optimize_without_lto`)
late:

- **Why swap late:** Existing targets write
  `disable_build_flags = ["//build/config:default_optimize"]` to opt out of
  default optimization (e.g., to use `optimize_speed` or
  `default_optimize_without_lto`). Pruning `disable_build_flags` before running
  `apply_rust_non_lto_optimize_swap()` guarantees that disabling
  `default_optimize` removes optimization cleanly without substituting
  `default_optimize_without_lto`, while an explicit per-target
  `default_optimize_without_lto` in `build_flags` is retained. Conversely,
  if `default_optimize_without_lto` itself is listed in `disable_build_flags`,
  the swap strips `default_optimize` as well so LTO flags cannot re-enter.
- **Consumers:** `apply_rust_non_lto_optimize_swap()` runs at all three
  resolution points for `proc-macro` and `exec` configurations:
  1. `_rust_toolchain_with_build_flags_impl()` in `toolchain.bzl` (fast path).
  2. `_final_rust_build_flags_impl()` in `rust.bzl` (slow path, passing
     `disabled_labels` before deduplicating crate and target `build_flags`).
  3. `_collect_build_flags_labels_aspect_impl()` in `aspects.bzl` (fast-path
     label inspection).

See `//build/config/lto/README.md` ("Disabling LTO for Host, Proc-Macro, and
Exec Targets") for the full GN and Bazel design (including `host_optimize`,
`default_rust_proc_macro_configs`, and `rustc_macro.gni`).

### Why Rust cannot use `@$(location ...)` in `rustc_flags` (RBE path mapping)

Unlike `cc_binary()`, which passes `@$(location :bin1.cc_compile.build_flags)`
in `copts`, `@rules_rust` enables remote build path mapping when
`--experimental_output_paths=strip` is active by setting
`execution_requirements = {"supports-path-mapping": ""}` on compilation
actions. Path mapping replaces configuration-specific output prefixes (including
`-ST-<hash>` transition hashes) with a canonical `bazel-out/cfg/...` prefix so
transitioned targets can share RBE cache hits.

- If a target passed `rustc_flags = ["@$(location :bin1.rust_compile.build_flags)"]`,
  `$(location ...)` would expand during analysis to a plain string containing
  the unmapped configuration directory, for example:
  `@bazel-out/fuchsia_platform_x64-opt-ST-1111aaaa/bin/src/foo/bin1.rust_compile.build_flags`.
  Bazel's `Args` cannot rewrite string arguments to
  `@bazel-out/cfg/bin/src/foo/bin1.rust_compile.build_flags` when staging a
  path-mapped RBE sandbox, so `@rules_rust`'s `has_location_expansion()` check
  disables `supports-path-mapping`, sacrificing cross-transition RBE cache hits.
- Passing `File` artifacts through `rustc_build_flags_target` (or
  `default_rustc_flags_files` / `rustc_flags_files`) lets `@rules_rust` stage
  them directly as action inputs and emit them with
  `rustc_flags.add_all(..., format_each = "@%s")`. This defers path formatting
  to execution time so Bazel rewrites both the staged input file path and the
  `@%s` command-line argument, keeping `supports-path-mapping` enabled.
- A dedicated `rustc_build_flags_target` also propagates response files, cfgs,
  and env cleanly through `CrateInfo` to `rust_test(crate = ...)` and `rustdoc`
  actions, and lets `_final_rust_build_flags` expose response files via
  `OutputGroupInfo` (`rust_default_compile`, `rust_compile`), `--cfg` entries
  via `TemplateVariableInfo` (`RUSTC_DEFAULT_FLAGS_CFGS`,
  `RUSTC_TARGET_FLAGS_CFGS`), and `rustenv` maps via `TemplateVariableInfo`
  (`RUSTC_DEFAULT_ENV_JSON`, `RUSTC_TARGET_ENV_JSON`) so `@rules_rust`'s
  `_collect_cfgs` and `rust-analyzer` observe `build_flags` settings directly.

### Why two response-file attributes exist (`default_rustc_flags_files` vs. `rustc_flags_files`)

`rustc` evaluates lint flags (`-Dwarnings`, `-W...`, `-A...`) with last-wins
precedence. `@rules_rust` emits compilation flags in five stages around
`lint_config` (`rust_flags`):

1. `default_rustc_flags_files`: surviving default `build_flags()`, emitted
   *before* `collect_extra_rustc_flags()` and `lint_config` only when defaults
   are replaced.
2. `collect_extra_rustc_flags()`: toolchain `default_*` defaults (omitted when
   `-fuchsia_default_build_flags` is set on `disable_build_flags` / wrapped
   `rust_test` targets), followed by unconditional toolchain `extra_*` flags
   and command-line `//rust/settings:extra_rustc_flags`.
3. `rust_flags`: `lint_config` (`//build/config/rust/lints:*`) and `--test`.
4. `rustc_flags_files`: target-specific `build_flags()`, emitted *after*
   `lint_config`.
5. `rustc_flags`: explicit string flags authored on the target.

Because default flags include `-Dwarnings` (from `//build/config:werror`),
emitting surviving defaults in `default_rustc_flags_files` before
`collect_extra_rustc_flags()` and `lint_config` allows command-line flags,
unconditional toolchain `extra_*` flags, and target lint allowances in
`lint_config` to override default warnings, while emitting target `build_flags`
in `rustc_flags_files` after `lint_config` allows per-target `build_flags` to
override `lint_config` and still be overridden by explicit target `rustc_flags`.

### Separating gated defaults from unconditional toolchain flags

Adding `features = ["-fuchsia_default_build_flags"]` triggers
`extra_rustc_flags_feature` on `rust_toolchain`, which omits
`toolchain.default_rustc_flags_for_crate_types`,
`toolchain.default_exec_rustc_flags_for_crate_types`, and
`toolchain.default_rustc_env`. Whenever `extra_rustc_flags_feature` is set on
`rust_toolchain`, `@rules_rust` also unconditionally disables it on
`cc_toolchain` in `find_cc_toolchain()` so fast-path Rust links do not inherit
or duplicate C++ `ldflags` (such as `-Wl,-rpath=$ORIGIN/`). Unconditional non-`build_flags()` ABI/platform
settings configured on `rust_toolchain` / `rust_toolchain_with_build_flags`
in `build/bazel/toolchains/rust/rust.BUILD.bazel` (including
`-Clink-arg=-Wno-unused-command-line-argument`, `-Cdefault-linker-libraries`,
`-Clink-arg=-fno-exceptions`, API-level `--cfg` flags, `toolchain.extra_*`,
and `toolchain.env` (`RUST_BACKTRACE=1`)) remain active unconditionally on all
targets without requiring a second toolchain type or re-serialization into
response/env files.

## Default `build_flags()` labels

The list of default `build_flags()` labels to use for C++ and Rust artifacts is
determined using the following scheme:

- A Bazel toolchain type (`@fuchsia_rules_common//build_flags:toolchain_type`)
  is defined to expose lists of default flags for both C++ and Rust target types
  (common, proc-macro, executable, and shared library artifacts).

  Instances of this toolchain type provide a provider that exposes lists of
  `BuildFlagsInfo` targets:

  ```python
  DefaultBuildFlagsSetInfo = provider(
      fields = {
          "cxx_common_infos": "(list[BuildFlagsInfo]) ...",
          "cxx_shared_library_infos": "(list[BuildFlagsInfo]) ...",
          "cxx_executable_infos": "(list[BuildFlagsInfo]) ...",
          "rust_common_infos": "(list[BuildFlagsInfo]) ...",
          "rust_proc_macro_infos": "(list[BuildFlagsInfo]) ...",
          "rust_non_lto_optimize_source_label": "(Label | None) ...",
          "rust_non_lto_optimize_target_info": "(BuildFlagsInfo | None) ...",
          "rust_shared_library_infos": "(list[BuildFlagsInfo]) ...",
          "rust_executable_infos": "(list[BuildFlagsInfo]) ...",
          "rust_exec_excluded_flags": "(list[string]) ...",
      },
  )
  ```

- `//build/bazel/config:bazel_default_configs_json` generates
  `bazel_default_configs/{fuchsia,host}.json`, which contain the base default
  GN config labels evaluated in non-variant toolchains.
- During workspace generation, `workspace_utils.py` (via `bazel_build_flags.py`)
  reads those files and generates `@fuchsia_build_info//default_build_flags/BUILD.bazel`
  containing the toolchain instances.
- Variant flags and executable link dependencies are exported via:
  - `//build/config:default_variant_build_flags`: Appended to default flags to supply
    build flags (such as Rust variant flags and LTO flags) for active variants.
  - `//build/config:default_variant_executable_deps`: Supplies executable link
    dependencies (e.g., sanitizer default-options libraries and heapdump's
    `autobind`) for executable targets.

- The `_generate_final_build_flags()` rule, implemented in `build_flags.bzl`,
  depends on it, as an *optional* `toolchains` value. If available, it
  computes the default list of build flags for the current `target_type`
  value, adds the `build_flags` values, remove duplicates, then removes those
  values from `disable_build_flags`. The final result is stored in a provider
  exposed by the target.

- The `_cc_response_file_rule()` rule, uses these final values and the
  current `action_kind` value to compute C++ compiler / linker flags.

- The actual toolchain instance definitions are generated by `fx gen`
  in `@fuchsia_build_info//default_build_flags/BUILD.bazel`, and they
  look like the following:

  ```py
  # From @fuchsia_build_info//default_build_flags:BUILD.bazel

  load(
      "@fuchsia_rules_common//build_flags:toolchain.bzl",
      "build_flags_toolchain_instance"
  )

  # Default build_flags() for Fuchsia toolchains.
  build_flags_toolchain_instance(
      name = "fuchsia_default_build_flags_instance",
      cxx_common_build_flags = [ ... ],
      cxx_executable_build_flags = [ ... ],
      cxx_shared_library_build_flags = [ ... ],
      rust_common_build_flags = [ ... ],
      rust_proc_macro_build_flags = [ ... ],
      rust_non_lto_optimize_source = "@@//build/config:default_optimize",
      rust_non_lto_optimize_target = "@@//build/config:default_optimize_without_lto",
      rust_executable_build_flags = [ ... ],
      rust_shared_library_build_flags = [ ... ],
  )

  toolchain(
      name = "fuchsia_default_build_flags",
      toolchain = ":fuchsia_default_build_flags_instance",
      toolchain_type = "@fuchsia_rules_common:toolchain_type",
      target_compatible_with = [ "@platforms//os:fuchsia" ],
  )

  # Default build_flags() for host toolchains.
  build_flags_toolchain_instance(
      name = "host_default_build_flags_instance",
      cxx_common_build_flags = [ ... ],
      cxx_executable_build_flags = [ ... ],
      cxx_shared_library_build_flags = [ ... ],
      rust_common_build_flags = [ ... ],
      rust_proc_macro_build_flags = [ ... ],
      rust_non_lto_optimize_source = "@@//build/config:default_optimize",
      rust_non_lto_optimize_target = "@@//build/config:default_optimize_without_lto",
      rust_executable_build_flags = [ ... ],
      rust_shared_library_build_flags = [ ... ],
  )

  toolchain(
      name = "host_default_build_flags",
      toolchain = ":host_default_build_flags_instance",
      toolchain_type = "@fuchsia_rules_common:toolchain_type",
      target_compatible_with = [ "@platforms//os:linux" ],
  )
  ```

- These toolchain instances are registered in `toplevel.MODULE.bazel`
  with:

  ```py
  register_toolchains("@fuchsia_build_info//default_build_flags:all")
  ```

The values for `{common,executable,shared_library}_build_flags` in
the toolchain instance definitions above are generated from the GN
build configuration. More specifically:

- The set of default `config()` labels for Fuchsia and host GN toolchains
  (a.k.a. Bazel platforms) are written by a new `//build/config/BUILD.gn`
  target at `gn gen` time, then consumed by `//build/regenerator.py` which
  generates the content of `@fuchsia_build_info`.

- For each default `config()` label, the script checks whether there is
  a corresponding Bazel `build_flags()` definition with the same label.
  If it exists, its Bazel label is added to the output of the corresponding
  `*_build_flags` list.

  If the corresponding Bazel target doesn't exist, the `config()` label
  is written to a separate list of `missing_configs` that appears in a
  comment at the end of `@fuchsia_build_info//default_build_flags/BUILD.bazel`.

This scheme has several benefits:

- It allows introducing `build_flags()` equivalents to GN `config()`s
  progressively, instead of requiring all definitions to be available
  immediately.

- It doesn't care about how the `build_flags()` target are written or
  maintained (in particular to keep them in sync with their GN counterparts).

Initially, the default `build_flags()` will likely be written manually,
with `LINT` checks to ensure consistency with the GN definitions, however
tooling will be introduced later to make this process much easier (exact
details not discussed in the current document).

## Variant Build Flags and Feature Flags

- **`feature_flag()`** (`@fuchsia_rules_common//build_flags:feature_flag.bzl`):
  Declares a cycle-free build setting reflecting whether a toolchain feature
  is enabled via `--features=<name>`, `transitive_features`, or `enabled_features`.
  Because it does not depend on `cc_toolchain`, it can be safely referenced
  by default build flags without circular dependencies.
