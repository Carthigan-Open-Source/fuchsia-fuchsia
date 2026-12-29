# C/C++ Rule Test Target Packages

This directory contains self-contained C/C++ library and binary packages used as
test fixtures by [`//build/bazel/rules/cc/tests`](../BUILD.bazel) and
[`//build/bazel/rules/packages/tests`](/build/bazel/rules/packages/tests/BUILD.bazel).
Keeping each library in its own Bazel package with a distinct `include/<name>/`
directory exercises cross-package header and `includes` propagation across
`deps` and `implementation_deps`.

## Directories

* [`fx_shlib/`](./fx_shlib/): Composite shared library (`libfx_shlib.so`)
  defined with `private:fx_cc_shared_library.bzl`, exercising `srcs` (including
  an internal header and a separate unreferenced translation unit), `hdrs`,
  `includes`, `defines`, `local_defines`, `build_flags`, a linker version
  script via `user_link_flags` and `additional_linker_inputs`, `allow_use_in_gn = True`,
  public `deps`, and private `implementation_deps`.
* [`fx_shlib_consumer/`](./fx_shlib_consumer/): Executable (`fx_cc_binary`) that
  depends on `fx_shlib` and calls its exported, unreferenced-TU, and inline
  functions.
* [`include_prefix_lib/`](./include_prefix_lib/): Header-only `fx_cc_library()`
  targets that use `include_prefix`, with checked-in and generated headers, and
  a library that includes those headers.
* [`leaf_shlib/`](./leaf_shlib/): Standalone shared library (`libleaf_shlib.so`)
  imported with `built_cc_shared_library_import()`. Reached by `top_shlib` only
  through `mid_shlib`'s private `implementation_deps` so tests can verify that
  private transitive headers and link inputs do not leak while runtime `.so`
  runfiles still propagate.
* [`mid_shlib/`](./mid_shlib/): Shared library (`libmid_shlib.so`) imported with
  `built_cc_shared_library_import()` that depends on `leaf_shlib` via private
  `implementation_deps`.
* [`shared_lib/`](./shared_lib/): Standalone shared library (`libshared_lib.so`)
  imported with `built_cc_shared_library_import()`. Reusable as a simple shared
  library fixture and depended on by `top_shlib` in public `deps` to verify
  public header and link-input forwarding.
* [`shlib_consumer/`](./shlib_consumer/): Executable (`fx_cc_binary`) that
  depends on `top_shlib` and calls both its exported and inline functions.
* [`static_lib/`](./static_lib/): Standalone `fx_cc_library()` (`static_lib`)
  with `defines`, `linkopts`, and `additional_linker_inputs`. Reusable as a
  simple static/source library fixture and depended on by `top_shlib` in public
  `deps` to verify that public headers, `defines`, and `includes` propagate
  while static archives, `linkopts`, and `additional_linker_inputs` are
  filtered from `top_shlib`'s `linking_context`.
* [`top_shlib/`](./top_shlib/): Composite shared library (`libtop_shlib.so`)
  imported with `built_cc_shared_library_import()`, combining public `deps`
  (`shared_lib`, `static_lib`, and `//src/zircon/lib/zircon`), private
  `implementation_deps` (`mid_shlib` -> `leaf_shlib`), `defines`,
  `aspect_hints`, and an internal header (`include/top_shlib/internal.h`)
  included by `include/top_shlib/top_shlib.h`.
* [`zx_lib/`](./zx_lib/): Build-only test targets exercising
  `fx_cc_shared_library_zx()`, `fx_cc_source_library_zx()`, and
  `fx_cc_static_library_zx()`.
