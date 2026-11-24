# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""third_party_icu_headers() symbolic macro definition."""

load("@fuchsia_icu_config//:constants.bzl", "icu_flavors")
load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")
load(
    "//build/bazel/rules/icu:icu_names.bzl",
    "icu_flavored_name",
    "icu_flavored_visibility",
)

visibility(["//..."])

def _generate_icu_header_impl(ctx):
    out = ctx.outputs.out
    lines = [
        "#ifndef FUCHSIA_ICU_VARIANT",
        '#error "Expected FUCHSIA_ICU_VARIANT to be defined."',
        "#elif FUCHSIA_ICU_VARIANT == 0",
    ]
    for h in ctx.attr.headers:
        lines.append('#include "%s"' % h.replace("third_party/icu/", "third_party/icu/default/"))
    lines.append("#elif FUCHSIA_ICU_VARIANT == 2")
    for h in ctx.attr.headers:
        lines.append('#include "%s"' % h.replace("third_party/icu/", "third_party/icu/latest/"))
    lines.append("#elif FUCHSIA_ICU_VARIANT == 3")
    for h in ctx.attr.headers:
        lines.append('#include "%s"' % h.replace("third_party/icu/", "third_party/icu/default/"))
    lines.extend([
        "#else",
        '#error "Unexpected FUCHSIA_ICU_VARIANT value."',
        "#endif",
        "",
    ])
    ctx.actions.write(
        output = out,
        content = "\n".join(lines),
    )
    return [DefaultInfo(files = depset([out]))]

_generate_icu_header = rule(
    doc = "Generates a C++ header dispatching `#include`s based on `FUCHSIA_ICU_VARIANT`.",
    implementation = _generate_icu_header_impl,
    attrs = {
        "headers": attr.string_list(
            doc = 'ICU header paths starting with `"third_party/icu/"`.',
            mandatory = True,
            allow_empty = False,
        ),
        "out": attr.output(
            doc = "Generated `.h` output file.",
            mandatory = True,
        ),
    },
)

def _third_party_icu_headers_impl(
        name,
        visibility,
        headers,
        icu_assembly,  # buildifier: disable=unused-variable - For GN conversion only.
        testonly,
        target_compatible_with,
        tags,
        **kwargs):
    gen_name = "%s_gen" % name
    header_out = "%s.h" % name

    _generate_icu_header(
        name = gen_name,
        headers = headers,
        out = header_out,
        testonly = testonly,
        target_compatible_with = target_compatible_with,
        tags = tags,
        visibility = ["//visibility:private"],
        **kwargs
    )

    flavored_vis = icu_flavored_visibility(visibility)
    for icu_flavor in icu_flavors:
        variant_num = "0" if icu_flavor == "default" else "2"
        fx_cc_library(
            name = icu_flavored_name(name, icu_flavor),
            hdrs = [":%s" % header_out],
            defines = ["FUCHSIA_ICU_VARIANT=%s" % variant_num],
            deps = [Label("//src/lib/icu:icu_%s" % icu_flavor)],
            testonly = testonly,
            target_compatible_with = target_compatible_with,
            tags = tags,
            visibility = flavored_vis,
        )

    fx_cc_library(
        name = name,
        hdrs = [":%s" % header_out],
        defines = ["FUCHSIA_ICU_VARIANT=3"],
        deps = [
            Label("//src/lib/icu:data"),
            Label("//src/lib/icu:lib"),
        ],
        testonly = testonly,
        target_compatible_with = target_compatible_with,
        tags = tags,
        visibility = visibility,
    )

third_party_icu_headers = macro(
    doc = """Generates a C++ header wrapper dispatching to the configured ICU flavor's headers.

    Bazel counterpart of `third_party_icu_headers()` in
    `//build/icu/third_party_icu_headers.gni`.
    """,
    implementation = _third_party_icu_headers_impl,
    inherit_attrs = _generate_icu_header,
    attrs = {
        "headers": attr.string_list(
            doc = 'ICU headers to include, prefixed with `"third_party/icu/"`.',
            mandatory = True,
            allow_empty = False,
            configurable = False,
        ),
        "icu_assembly": attr.bool(
            doc = "Forwarded to GN `third_party_icu_headers()` by `bazel2gn`.",
            default = False,
            configurable = False,
        ),
        "out": None,
    },
)
