# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_group() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "merge_debug_symbol_infos",
)
load(
    "@fuchsia_rules_common//debug_symbols:providers.bzl",
    "FuchsiaDebugSymbolInfo",
    "FuchsiaUnstrippedBinariesInfo",
)
load(
    "@fuchsia_rules_common//packages:providers.bzl",
    "FuchsiaPackageResourcesInfo",
)
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_combine_deps",
    "icu_flavored_label",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

def _icu_group_impl(ctx):
    files = depset(transitive = [d[DefaultInfo].files for d in ctx.attr.deps])
    resources = []
    cc_infos = []
    unstripped_binaries = []
    has_debug_symbols = False
    for d in ctx.attr.deps:
        if FuchsiaPackageResourcesInfo in d:
            resources.extend(d[FuchsiaPackageResourcesInfo].resources)
        if CcInfo in d:
            cc_infos.append(d[CcInfo])
        if FuchsiaUnstrippedBinariesInfo in d:
            unstripped_binaries.extend(d[FuchsiaUnstrippedBinariesInfo].binaries)
        if FuchsiaDebugSymbolInfo in d:
            has_debug_symbols = True

    providers = [
        DefaultInfo(
            files = files,
            runfiles = ctx.runfiles(transitive_files = files),
        ),
    ]
    if resources:
        providers.append(FuchsiaPackageResourcesInfo(resources = resources))
    if cc_infos:
        providers.append(cc_common.merge_cc_infos(cc_infos = cc_infos))
    if unstripped_binaries:
        providers.append(FuchsiaUnstrippedBinariesInfo(binaries = unstripped_binaries))
    if has_debug_symbols:
        providers.append(merge_debug_symbol_infos(ctx.attr.deps))
    return providers

_icu_group = rule(
    doc = "Aggregates `DefaultInfo`, `CcInfo`, `FuchsiaPackageResourcesInfo`, and debug symbols across `deps`.",
    implementation = _icu_group_impl,
    attrs = {
        "deps": attr.label_list(doc = "Targets to aggregate."),
    },
)

def _icu_group_macro_impl(
        name,
        visibility,
        deps,
        public_deps,
        icu_deps,
        icu_public_deps,
        **kwargs):
    extra_icu_deps = icu_deps + icu_public_deps
    flavored_vis = icu_flavored_visibility(visibility)

    if deps != None and public_deps != None:
        combined_base = deps + public_deps
    elif deps != None:
        combined_base = deps
    else:
        combined_base = public_deps

    for icu_flavor in icu_flavors:
        flavored_icu_deps = [icu_flavored_label(d, icu_flavor) for d in extra_icu_deps]
        _icu_group(
            name = icu_flavored_name(name, icu_flavor),
            deps = icu_combine_deps(combined_base, flavored_icu_deps, icu_flavor = icu_flavor),
            visibility = flavored_vis,
            **kwargs
        )

    _icu_group(
        name = name,
        deps = icu_combine_deps(combined_base, extra_icu_deps),
        visibility = visibility,
        **kwargs
    )

icu_group = macro(
    doc = """Defines an ICU flavor-aware target group.

    Bazel counterpart of `icu_group()` in `//build/icu/icu_group.gni`.

    List `//src/lib/icu:*` dependencies in `icu_deps` or `icu_public_deps`
    (as in `//src/lib/icu/BUILD.gn`), not `deps` or `public_deps`: those are
    forwarded unchanged to every flavor. The legacy macro silently stripped
    `//src/lib/icu:*` labels from them.
    """,
    implementation = _icu_group_macro_impl,
    inherit_attrs = _icu_group,
    attrs = {
        "public_deps": attr.label_list(
            doc = "Public non-ICU dependencies.",
        ),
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
    },
)
