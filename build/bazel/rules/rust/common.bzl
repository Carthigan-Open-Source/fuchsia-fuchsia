# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("@fuchsia_build_info//:args.bzl", "rust_cap_lints")
load(
    "@fuchsia_rules_common//build_flags:rust.bzl",
    "wrap_rust_macro_args_with_build_flags",
)
load("//build/bazel/rbe:rbe.bzl", "RBE_USE_LARGE_WORKER")

# Default build_flags() applied to Fuchsia Rust executables and unit tests.
# Kept separate from `//build/config/fuchsia:maybe_scudo_default_options` so
# opting out of Scudo does not drop sanitizer/heapdump executable runtime deps.
DEFAULT_RUST_EXECUTABLE_BUILD_FLAGS = [
    Label("//build/config/fuchsia:maybe_scudo_default_options"),
    Label("//build/config:default_variant_executable_deps"),
]

def with_fuchsia_rustc_flags(rustc_flags):
    """Add a list of Fuchsia-specific rustc flags to input rustc_flags."""
    return (rustc_flags or []) + [
        # --cap-lints can't be overridden once set, see https://rust-lang.github.io/rfcs/1193-cap-lints.html.
        #
        # As a result, we avoid setting this on the toolchain directly, which will affect
        # third-party rust-crates.
        "--cap-lints={}".format(rust_cap_lints),
    ]

def with_fuchsia_rust_stdlib_link_deps(link_deps):
    """Add native libraries needed by the Rust standard library to link_deps.

    Must only be used for targets that are linked, i.e. executables, tests and
    dylibs, see //build/bazel/rules/rust:fdio_for_rust_stdlib.
    """
    return (link_deps or []) + select({
        "@platforms//os:fuchsia": ["//build/bazel/rules/rust:fdio_for_rust_stdlib"],
        "//conditions:default": [],
    })

def with_fuchsia_rust_link_exec_properties(exec_properties):
    """Add RBE large worker exec_properties for linked Rust targets when LTO is enabled.

    Must only be used for targets that are linked, i.e. executables, tests,
    dylibs, and proc-macros. Unlike @rules_cc, which assigns CppLink actions
    to a separate "cpp_link" exec_group, @rules_rust (as patched in
    //build/bazel/vendor_patches/rules_rust-0.74.0) runs compilation and LTO
    linking in a single Rustc action in the shared "rustc" execution group
    rather than a separate "rust_link" group. :linux_x64 already routes the
    "rustc" group to large workers; this keeps LTO link actions on large
    workers even if that global routing is narrowed. See
    //build/config/lto/README.md for details.
    """
    lto_exec_properties = select({
        "//build/config/lto:rust_lto_enabled": RBE_USE_LARGE_WORKER,
        "//conditions:default": {},
    })
    if exec_properties:
        return lto_exec_properties | exec_properties
    return lto_exec_properties

def with_fuchsia_rust_test_aspect_hints(aspect_hints):
    """Add the Fuchsia Rust test runner shard to aspect_hints."""
    return (aspect_hints or []) + ["//src/sys/test_runners/rust:default"]

def with_fuchsia_rust_tags(tags, disable_clippy):
    """Add "noclippy" to tags when disable_clippy is True."""
    if not disable_clippy:
        return tags
    tags = list(tags or [])
    if "noclippy" not in tags:
        tags.append("noclippy")
    return tags

def wrap_fuchsia_rust_executable_build_flags(
        *,
        kwargs,
        name,
        rust_rule_name,
        build_flags,
        disable_build_flags = None,
        wrapped_crate = None):
    """Wrap macro kwargs with Fuchsia default build_flags() for Rust executables and tests.

    Args:
      kwargs: Keyword-argument dictionary from the wrapping Rust macro.
      name: Target name of the Rust executable or test rule.
      rust_rule_name: Underlying `@rules_rust` rule name (e.g. `"rust_binary"`, `"rust_test"`).
      build_flags: List of per-target `build_flags()` labels.
      disable_build_flags: Optional list of `build_flags()` labels to exclude.
      wrapped_crate: Optional crate label wrapped by a generated unit-test target.

    Returns:
      Updated keyword-argument dictionary with default and per-target build flags wired.
    """
    return wrap_rust_macro_args_with_build_flags(
        kwargs = kwargs,
        name = name,
        rust_rule_name = rust_rule_name,
        build_flags = build_flags,
        disable_build_flags = disable_build_flags,
        target_type = "rust_executable",
        default_build_flags = DEFAULT_RUST_EXECUTABLE_BUILD_FLAGS,
        fast_path_link_dep = Label("//build/bazel/rules/rust:default_rust_executable_link_deps"),
        wrapped_crate = wrapped_crate,
    )
