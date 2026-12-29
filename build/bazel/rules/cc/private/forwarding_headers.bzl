# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Rule for exposing headers under an include prefix in coverage builds."""

load("@bazel_skylib//lib:paths.bzl", "paths")
load("@rules_cc//cc/common:cc_common.bzl", "cc_common")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")

visibility([
    "//build/bazel/rules/cc/private",
    "//build/bazel/rules/cc/tests/...",
])

def _forwarding_headers_impl(ctx):
    # As in `cc_library()`, an absolute `strip_include_prefix` is relative to the
    # repository root. `paths.join()` drops the package in that case.
    strip_prefix = paths.join(ctx.label.package, ctx.attr.strip_include_prefix).lstrip("/")
    include_dir = ctx.label.name

    exposed_headers = []
    for header in ctx.files.hdrs:
        exposed_path = paths.join(
            ctx.attr.include_prefix,
            paths.relativize(header.short_path, strip_prefix),
        )
        exposed_header = ctx.actions.declare_file(paths.join(include_dir, exposed_path))

        if header.is_source:
            ctx.actions.write(
                output = exposed_header,
                content = '#include "{}"\n'.format(header.path),
            )
        else:
            # Generated headers have no checkout path to preserve.
            ctx.actions.symlink(
                output = exposed_header,
                target_file = header,
            )
        exposed_headers.append(exposed_header)

    return [
        DefaultInfo(files = depset(exposed_headers)),
        CcInfo(
            compilation_context = cc_common.create_compilation_context(
                headers = depset(exposed_headers + ctx.files.hdrs),
                includes = depset([
                    paths.join(ctx.bin_dir.path, ctx.label.package, include_dir),
                ]),
                # The forwarding headers include paths relative to the execroot.
                quote_includes = depset(["."]),
            ),
        ),
    ]

forwarding_headers = rule(
    doc = """Exposes headers under an include prefix without hiding their source paths.

    `cc_library(include_prefix = ...)` exposes headers through symlinks under
    `bazel-out/`. Clang matches `-fprofile-list` against the path it opened and
    records that path in the coverage mapping, so checked-in headers reached
    through these symlinks are neither instrumented nor reported at their
    checkout paths.

    For each checked-in header, this rule writes a header that includes the
    original by its checkout path instead. Generated headers are still symlinked.
    """,
    implementation = _forwarding_headers_impl,
    attrs = {
        "hdrs": attr.label_list(
            doc = "The headers to expose.",
            allow_files = True,
            mandatory = True,
        ),
        "include_prefix": attr.string(
            doc = "Same as `cc_library(include_prefix = ...)`.",
            mandatory = True,
        ),
        "strip_include_prefix": attr.string(
            doc = "Same as `cc_library(strip_include_prefix = ...)`.",
        ),
    },
    provides = [CcInfo],
)
