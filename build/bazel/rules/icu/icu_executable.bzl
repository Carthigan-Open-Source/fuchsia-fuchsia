# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_executable() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load("//build/bazel/rules/cc:fx_cc_binary.bzl", "fx_cc_binary")
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)
load("//build/bazel/rules/packages:fx_packaged_binary.bzl", "fx_packaged_binary")

visibility(["//..."])

def _icu_executable_impl(
        name,
        visibility,
        deps,
        icu_deps,
        icu_public_deps,
        output_name,
        testonly,
        tags,
        target_compatible_with,
        **kwargs):
    extra_icu_deps = icu_deps + icu_public_deps
    packaged_binary_name = output_name or name
    flavored_vis = icu_flavored_visibility(visibility)

    for icu_flavor in icu_flavors:
        flavored_name = icu_flavored_name(name, icu_flavor)
        flavored_bin_name = flavored_name + ".bin"
        flavored_icu_deps = [icu_flavored_label(d, icu_flavor) for d in extra_icu_deps]
        fx_cc_binary(
            name = flavored_bin_name,
            deps = icu_combine_deps(
                deps,
                flavored_icu_deps,
                icu_flavor = icu_flavor,
                add_icu_lib = bool(extra_icu_deps),
            ),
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
    fx_cc_binary(
        name = unflavored_bin_name,
        deps = icu_combine_deps(deps, extra_icu_deps),
        testonly = testonly,
        tags = tags,
        target_compatible_with = target_compatible_with,
        visibility = ["//visibility:private"],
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

icu_executable = macro(
    doc = """Defines an ICU flavor-aware packaged C++ binary (`fx_cc_binary` + `fx_packaged_binary`).

    Bazel counterpart of `icu_executable()` in `//build/icu/icu_executable.gni`.
    Generates an unflavored target `<name>` and `<name>.icu_<flavor>_<commit>`
    for each configured ICU flavor, installing the binary at
    `bin/<output_name or name>` when included in an `icu_fuchsia_component()`.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_public_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps`: `deps` is forwarded
    unchanged to every flavor. The legacy macro silently stripped
    `//src/lib/icu:*` labels from `deps`.
    """,
    implementation = _icu_executable_impl,
    inherit_attrs = fx_cc_binary,
    attrs = {
        "icu_deps": attr.label_list(
            doc = "ICU-flavored dependencies.",
            default = [],
            configurable = False,
        ),
        "icu_public_deps": attr.label_list(
            doc = "Public ICU-flavored dependencies.",
            default = [],
            configurable = False,
        ),
        "output_name": attr.string(
            doc = "Optional binary name installed in `bin/` (and forwarded to GN `output_name`).",
            default = "",
            configurable = False,
        ),
        # `output_name` is the only naming attribute (and maps to GN `output_name`).
        "gn_output_name": None,
        "aspect_hints": attr.label_list(
            doc = "Hints for aspects.",
        ),
    },
)
