# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_rustc_library() symbolic macro definition."""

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
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

visibility(["//..."])

def _icu_rustc_library_impl(
        name,
        visibility,
        crate_name,
        deps,
        link_deps,
        rustc_env,
        icu_deps,
        icu_public_deps,
        icu_link_deps,
        **kwargs):
    extra_icu_deps = icu_deps + icu_public_deps
    flavored_crate_name = crate_name if crate_name else name.replace("-", "_")
    flavored_vis = icu_flavored_visibility(visibility)

    for icu_flavor in icu_flavors:
        flavored_env = (rustc_env if rustc_env != None else {}) | {
            "RUST_ICU_MAJOR_VERSION_NUMBER": icu_major_versions[icu_flavor],
        }
        rustc_library(
            name = icu_flavored_name(name, icu_flavor),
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
            visibility = flavored_vis,
            **kwargs
        )

    unflavored_env = (rustc_env if rustc_env != None else {}) | {
        "RUST_ICU_MAJOR_VERSION_NUMBER": icu_major_versions["default"],
    }
    unflavored_crate_kwargs = {"crate_name": crate_name} if crate_name else {}
    rustc_library(
        name = name,
        deps = icu_combine_deps(deps, extra_icu_deps),
        link_deps = icu_combine_deps(
            link_deps,
            [Label("//src/lib/icu:lib")] + icu_link_deps,
        ),
        rustc_env = unflavored_env,
        visibility = visibility,
        **(kwargs | unflavored_crate_kwargs)
    )

icu_rustc_library = macro(
    doc = """Defines an ICU flavor-aware Rust library via `rustc_library()`.

    Sets `RUST_ICU_MAJOR_VERSION_NUMBER` and links the matching `//src/lib/icu`
    native library for each flavor. Declare unit tests with standalone
    `rustc_test(crate = ":<name>")` or `host_rustc_test(crate = ":<name>")`.
    Bazel counterpart of `icu_rustc_library()` in
    `//build/icu/icu_rustc_library.gni`.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_link_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps` or `link_deps`: those are
    forwarded unchanged to every flavor (`//src/lib/icu:lib` is linked
    automatically).
    """,
    implementation = _icu_rustc_library_impl,
    inherit_attrs = rustc_library,
    attrs = {
        "crate_name": attr.string(
            doc = "Rust crate name (mapped to `name` in GN `icu_rustc_library()`).",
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
        "exclude_toolchain_tags": None,
        "disable_instrumentation": None,
    },
)
