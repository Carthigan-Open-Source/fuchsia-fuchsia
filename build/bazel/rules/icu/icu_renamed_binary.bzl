# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_renamed_binary() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
    "make_fuchsia_unstripped_binary_info",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

def _icu_renamed_binary_rule_impl(ctx):
    binary = ctx.attr.binary
    if FuchsiaUnstrippedBinariesInfo not in binary:
        fail("Expected %s to provide FuchsiaUnstrippedBinariesInfo (from icu_executable)" % binary.label)
    orig_bins = binary[FuchsiaUnstrippedBinariesInfo].binaries
    if not orig_bins:
        fail("Expected at least 1 unstripped binary in %s" % binary.label)
    unstripped_file = orig_bins[0].unstripped_file
    unstripped_binaries = [
        make_fuchsia_unstripped_binary_info(
            dest = ctx.attr.dest,
            unstripped_file = unstripped_file,
        ),
    ] + list(orig_bins[1:])

    providers = [
        DefaultInfo(files = depset([unstripped_file])),
        FuchsiaUnstrippedBinariesInfo(binaries = unstripped_binaries),
    ]
    if FuchsiaDebugSymbolInfo in binary:
        providers.append(binary[FuchsiaDebugSymbolInfo])
    if FuchsiaPackageResourcesInfo in binary:
        providers.append(binary[FuchsiaPackageResourcesInfo])
    return providers

_icu_renamed_binary = rule(
    doc = "Rewrites the primary package destination path of an ICU packaged binary while preserving its shared libraries.",
    implementation = _icu_renamed_binary_rule_impl,
    attrs = {
        "binary": attr.label(
            doc = "Packaged binary target providing `FuchsiaUnstrippedBinariesInfo`.",
            mandatory = True,
            cfg = "target",
        ),
        "dest": attr.string(
            doc = "Package destination path for the primary binary.",
            mandatory = True,
        ),
    },
)

def _icu_renamed_binary_impl(
        name,
        visibility,
        binary,
        dest,
        gn_source,  # buildifier: disable=unused-variable - For GN conversion only.
        **kwargs):
    flavored_vis = icu_flavored_visibility(visibility)

    for icu_flavor in icu_flavors:
        _icu_renamed_binary(
            name = icu_flavored_name(name, icu_flavor),
            binary = icu_flavored_label(binary, icu_flavor),
            dest = dest,
            visibility = flavored_vis,
            **kwargs
        )

    _icu_renamed_binary(
        name = name,
        binary = binary,
        dest = dest,
        visibility = visibility,
        **kwargs
    )

icu_renamed_binary = macro(
    doc = """Installs an ICU-flavored `icu_executable()` binary at `dest`.

    Bazel counterpart of `icu_renamed_binary()` in
    `//build/icu/icu_renamed_binary.gni`. Only `icu_executable()` sources are
    supported: GN `icu_renamed_binary()` expects `<source>.icu_<flavor>_<commit>`
    outputs, but GN `icu_rustc_binary()` writes
    `<output_name>_icu_<flavor>_<commit>`.
    """,
    implementation = _icu_renamed_binary_impl,
    inherit_attrs = _icu_renamed_binary,
    attrs = {
        "binary": attr.label(
            doc = "The `icu_executable()` target to install.",
            mandatory = True,
            configurable = False,
        ),
        "dest": attr.string(
            doc = 'Package destination path (for example, `"bin/intl_services"`).',
            mandatory = True,
            configurable = False,
        ),
        "gn_source": attr.string(
            doc = "Optional GN `$root_out_dir/<name>` override when `binary` is in another package with a custom GN `output_name` (unused in Bazel).",
            default = "",
            configurable = False,
        ),
    },
)
