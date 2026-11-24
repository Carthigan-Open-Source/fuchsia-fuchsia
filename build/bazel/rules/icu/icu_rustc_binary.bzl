# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_rustc_binary() symbolic macro definition."""

load(
    "@fuchsia_icu_config//:constants.bzl",
    "icu_flavors",
    "icu_major_versions",
)
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")
load("//build/bazel/rules/rust:rustc_binary.bzl", "rustc_binary")

visibility(["//..."])

def _icu_rustc_binary_impl(
        name,
        visibility,
        crate_name,
        output_name,
        deps,
        link_deps,
        rustc_env,
        icu_deps,
        icu_public_deps,
        icu_link_deps,
        testonly,
        tags,
        target_compatible_with,
        **kwargs):
    extra_icu_deps = icu_deps + icu_public_deps
    packaged_binary_name = output_name or crate_name or name
    flavored_crate_name = crate_name if crate_name else (output_name or name).replace("-", "_")
    flavored_vis = icu_flavored_visibility(visibility)

    for icu_flavor in icu_flavors:
        flavored_name = icu_flavored_name(name, icu_flavor)
        flavored_bin_name = flavored_name + ".bin"
        flavored_env = (rustc_env if rustc_env != None else {}) | {
            "RUST_ICU_MAJOR_VERSION_NUMBER": icu_major_versions[icu_flavor],
        }
        rustc_binary(
            name = flavored_bin_name,
            crate_name = flavored_crate_name,
            deps = icu_combine_deps(
                deps,
                [icu_flavored_label(d, icu_flavor) for d in extra_icu_deps],
                icu_flavor = icu_flavor,
            ),
            link_deps = icu_combine_deps(
                link_deps,
                [icu_flavored_label(d, icu_flavor) for d in icu_link_deps],
                icu_flavor = icu_flavor,
                add_icu_lib = True,
            ),
            rustc_env = flavored_env,
            testonly = testonly,
            tags = tags,
            target_compatible_with = target_compatible_with,
            visibility = ["//visibility:private"],
            **kwargs
        )
        fx_packaged_binary(
            name = flavored_name,
            binary = ":" + flavored_bin_name,
            binary_name = packaged_binary_name,
            testonly = testonly,
            tags = tags,
            target_compatible_with = target_compatible_with,
            visibility = flavored_vis,
        )

    unflavored_bin_name = name + ".bin"
    unflavored_env = (rustc_env if rustc_env != None else {}) | {
        "RUST_ICU_MAJOR_VERSION_NUMBER": icu_major_versions["default"],
    }
    rustc_binary(
        name = unflavored_bin_name,
        crate_name = flavored_crate_name,
        deps = icu_combine_deps(deps, extra_icu_deps),
        link_deps = icu_combine_deps(
            link_deps,
            [Label("//src/lib/icu:lib")] + icu_link_deps,
        ),
        rustc_env = unflavored_env,
        testonly = testonly,
        tags = tags,
        target_compatible_with = target_compatible_with,
        # Allow same-package `rustc_test(crate = ":<name>.bin")` targets.
        visibility = [Label("//{}:__pkg__".format(native.package_name()))],
        **kwargs
    )
    fx_packaged_binary(
        name = name,
        binary = ":" + unflavored_bin_name,
        binary_name = packaged_binary_name,
        testonly = testonly,
        tags = tags,
        target_compatible_with = target_compatible_with,
        visibility = visibility,
    )

icu_rustc_binary = macro(
    doc = """Defines an ICU flavor-aware packaged Rust binary (`rustc_binary` + `fx_packaged_binary`).

    Sets `RUST_ICU_MAJOR_VERSION_NUMBER`, links the matching `//src/lib/icu`
    native library, and packages the binary at
    `bin/<output_name or crate_name or name>`.
    Declare unit tests with `rustc_test(crate = ":<name>.bin")`.
    Bazel counterpart of `icu_rustc_binary()` in
    `//build/icu/icu_rustc_binary.gni`.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_link_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps` or `link_deps`: those are
    forwarded unchanged to every flavor (`//src/lib/icu:lib` is linked
    automatically).
    """,
    implementation = _icu_rustc_binary_impl,
    inherit_attrs = rustc_binary,
    attrs = {
        "crate_name": attr.string(
            doc = "Rust crate name.",
            default = "",
            configurable = False,
        ),
        # `output_name` is the only naming attribute (GN only accepts `output_name`).
        "binary_name": None,
        "output_name": attr.string(
            doc = "Optional binary name installed in `bin/` (and forwarded to GN `output_name`).",
            default = "",
            configurable = False,
        ),
        "icu_deps": attr.label_list(
            doc = "ICU-flavored Rust crate dependencies.",
            default = [],
            configurable = False,
        ),
        "icu_public_deps": attr.label_list(
            doc = "Public ICU-flavored Rust crate dependencies.",
            default = [],
            configurable = False,
        ),
        "icu_link_deps": attr.label_list(
            doc = "ICU-flavored native link dependencies (mapped to `icu_non_rust_deps` in GN).",
            default = [],
            configurable = False,
        ),
        # Deprecated implicit test generation is disallowed on new macros (https://fxbug.dev/572570591).
        "with_unit_tests": None,
        "with_host_unit_tests": None,
        "test_deps": None,
    },
)
