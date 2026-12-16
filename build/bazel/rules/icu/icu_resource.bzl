# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""icu_resource() symbolic macro definition."""

load(
    "@fuchsia_icu_config//:constants.bzl",
    "icu_flavors",
    "icu_major_versions",
)
load(
    "@fuchsia_rules_common//packages:resources.bzl",
    "common_resource",
)
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

_MAJOR_VERSION_PLACEHOLDER = "||icu_major_version_number||"
_ICU_CONFIG_REPO = Label("@fuchsia_icu_config//:constants.bzl").repo_name

def _rewrite_flavor_source(src_label, icu_flavor):
    if src_label == None:
        return None
    if src_label.repo_name == _ICU_CONFIG_REPO and src_label.package == "default":
        return Label("@fuchsia_icu_config//%s:%s" % (icu_flavor, src_label.name))
    return src_label

def _replace_version(text, major_version):
    if not text:
        return text
    return text.replace(_MAJOR_VERSION_PLACEHOLDER, major_version)

def _icu_resource_impl(
        name,
        visibility,
        src,
        dest,
        sources,
        srcs,
        outputs,
        deps,  # buildifier: disable=unused-variable - For GN conversion only.
        **kwargs):
    if sources and srcs:
        fail("icu_resource() cannot specify both `sources` and `srcs`")
    input_sources = sources if sources else srcs

    flavored_vis = icu_flavored_visibility(visibility)
    for icu_flavor in icu_flavors:
        major_ver = icu_major_versions[icu_flavor]
        flavored_sources = [_rewrite_flavor_source(s, icu_flavor) for s in input_sources] if input_sources else None
        flavored_outputs = [_replace_version(o, major_ver) for o in outputs] if outputs else None
        common_resource(
            name = icu_flavored_name(name, icu_flavor),
            src = _rewrite_flavor_source(src, icu_flavor),
            dest = _replace_version(dest, major_ver) if dest else None,
            sources = flavored_sources,
            outputs = flavored_outputs,
            visibility = flavored_vis,
            **kwargs
        )

    default_major_ver = icu_major_versions["default"]
    default_outputs = [_replace_version(o, default_major_ver) for o in outputs] if outputs else None
    common_resource(
        name = name,
        src = src,
        dest = _replace_version(dest, default_major_ver) if dest else None,
        sources = input_sources if input_sources else None,
        outputs = default_outputs,
        visibility = visibility,
        **kwargs
    )

icu_resource = macro(
    doc = """Defines an ICU flavor-aware package resource via `common_resource()`.

    Substitutes `||icu_major_version_number||` in `outputs` / `dest` with each
    configured ICU flavor's major version number, and rewrites
    `@fuchsia_icu_config//default:<file>` inputs to the matching flavor.
    Bazel counterpart of `icu_resource()` in `//build/icu/icu_resource.gni`.
    """,
    implementation = _icu_resource_impl,
    inherit_attrs = common_resource,
    attrs = {
        "src": attr.label(
            doc = "Single resource source file.",
            allow_single_file = True,
            configurable = False,
        ),
        "dest": attr.string(
            doc = "Destination path inside the package for `src`.",
            default = "",
            configurable = False,
        ),
        "sources": attr.label_list(
            doc = "Resource source files (used with `outputs`).",
            allow_files = True,
            default = [],
            configurable = False,
        ),
        "srcs": attr.label_list(
            doc = "Alias for `sources`.",
            allow_files = True,
            default = [],
            configurable = False,
        ),
        "outputs": attr.string_list(
            doc = "Destination paths inside the package (supports `||icu_major_version_number||`).",
            default = [],
            configurable = False,
        ),
        "deps": attr.label_list(
            doc = "Optional targets producing `sources` (forwarded by `bazel2gn`).",
            default = [],
            configurable = False,
        ),
    },
)
