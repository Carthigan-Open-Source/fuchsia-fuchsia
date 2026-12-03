# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Starlark unit and analysis tests for `zx_library_utils.bzl`."""

load("@bazel_skylib//lib:unittest.bzl", "analysistest", "asserts", "unittest")
load("@rules_cc//cc/common:cc_info.bzl", "CcInfo")
load("//build/bazel/rules/cc:zx_library_utils.bzl", "apply_common_zx_library_modifications")

visibility("private")

def _zx_library_utils_unit_test_impl(ctx):
    env = unittest.begin(ctx)

    # 1. `:headers` and `:<lib>.headers` in `deps` + `.as-needed` or direct
    # target in `implementation_deps` keeps `deps` and drops `implementation_deps`.
    rewritten_overlap = apply_common_zx_library_modifications({
        "deps": [
            Label("//zircon/system/ulib/foo:headers"),
            Label("//zircon/system/ulib/bar:bar.headers"),
            Label("//zircon/system/ulib/qux:qux"),
        ],
        "implementation_deps": [
            Label("//zircon/system/ulib/foo:foo.as-needed"),
            Label("//zircon/system/ulib/bar:bar"),
            Label("//zircon/system/ulib/qux:qux.as-needed"),
            Label("//zircon/system/ulib/priv:priv.as-needed"),
        ],
        "defines": ["EXISTING_DEFINE"],
    })
    asserts.equals(
        env,
        [
            Label("//zircon/system/ulib/foo"),
            Label("//zircon/system/ulib/bar:bar"),
            Label("//zircon/system/ulib/qux:qux"),
        ],
        rewritten_overlap["deps"],
        "public deps should retain converted header targets",
    )
    asserts.equals(
        env,
        [Label("//zircon/system/ulib/priv:priv")],
        rewritten_overlap["implementation_deps"],
        "implementation_deps should drop rewritten overlaps covered by public deps",
    )
    asserts.equals(
        env,
        ["EXISTING_DEFINE", "_ALL_SOURCE"],
        rewritten_overlap["defines"],
        "defines should append _ALL_SOURCE",
    )

    # Handle `None` for optional attributes without platform dep keys.
    none_attrs = apply_common_zx_library_modifications({
        "deps": None,
        "implementation_deps": None,
        "defines": None,
    })
    asserts.equals(env, None, none_attrs["deps"])
    asserts.equals(env, None, none_attrs["implementation_deps"])
    asserts.equals(env, ["_ALL_SOURCE"], none_attrs["defines"])

    # 2. Raw duplicate targets in public + private deps are preserved so
    # downstream duplicate detection still fails.
    raw_duplicates = apply_common_zx_library_modifications({
        "deps": [Label("//pkg/a:a")],
        "fuchsia_deps": [
            Label("//pkg/b:b"),
            Label("//pkg/c:c"),
        ],
        "non_fuchsia_deps": [Label("//pkg/c:c")],
        "implementation_deps": [
            Label("//pkg/a:a"),
            Label("//pkg/c:c"),
        ],
        "fuchsia_implementation_deps": [Label("//pkg/b:b")],
        "defines": [],
    })
    asserts.equals(env, [Label("//pkg/a:a")], raw_duplicates["deps"])
    asserts.equals(
        env,
        [Label("//pkg/a:a"), Label("//pkg/c:c")],
        raw_duplicates["implementation_deps"],
        "raw duplicates in deps and dual-platform public deps should stay in implementation_deps",
    )
    asserts.equals(
        env,
        [Label("//pkg/b:b")],
        raw_duplicates["fuchsia_implementation_deps"],
        "raw duplicates in fuchsia_deps should stay in fuchsia_implementation_deps",
    )

    # 3a. Single-platform `:headers` in `fuchsia_deps` or `non_fuchsia_deps`
    # keeps both the platform public dep and unconditional `implementation_deps`
    # (so the other platform still links the target while public headers are not
    # demoted).
    single_platform_headers = apply_common_zx_library_modifications({
        "deps": [],
        "fuchsia_deps": [Label("//pkg/f:f.headers")],
        "non_fuchsia_deps": [Label("//pkg/nf:nf.headers")],
        "implementation_deps": [
            Label("//pkg/f:f.as-needed"),
            Label("//pkg/nf:nf"),
        ],
        "defines": [],
    })
    asserts.equals(
        env,
        [Label("//pkg/f:f")],
        single_platform_headers["fuchsia_deps"],
        "fuchsia_deps :headers should not be dropped against implementation_deps",
    )
    asserts.equals(
        env,
        [Label("//pkg/nf:nf"), Label("//zircon/system/public")],
        single_platform_headers["non_fuchsia_deps"],
        "non_fuchsia_deps :headers should not be dropped against implementation_deps",
    )
    asserts.equals(
        env,
        [Label("//pkg/f:f"), Label("//pkg/nf:nf")],
        single_platform_headers["implementation_deps"],
        "implementation_deps should retain targets not covered publicly on both platforms",
    )

    # 3b. Dual-platform public coverage (`fuchsia_deps` ∩ `non_fuchsia_deps`)
    # drops rewritten overlaps from `implementation_deps`, and
    # `fuchsia_implementation_deps` drops rewritten overlaps against
    # `deps` + `fuchsia_deps`.
    platform_dedup = apply_common_zx_library_modifications({
        "deps": [Label("//pkg/common:headers")],
        "fuchsia_deps": [
            Label("//pkg/both_f:both_f.headers"),
            Label("//pkg/both_nf:both_nf"),
            Label("//pkg/both_as_needed:both_as_needed"),
            Label("//pkg/f_only:f_only.headers"),
            Label("//pkg/f_raw:f_raw"),
        ],
        "non_fuchsia_deps": [
            Label("//pkg/both_f:both_f"),
            Label("//pkg/both_nf:both_nf.headers"),
            Label("//pkg/both_as_needed:both_as_needed"),
        ],
        "implementation_deps": [
            Label("//pkg/both_f:both_f"),
            Label("//pkg/both_nf:both_nf"),
            Label("//pkg/both_as_needed:both_as_needed.as-needed"),
        ],
        "fuchsia_implementation_deps": [
            Label("//pkg/common:common"),
            Label("//pkg/f_only:f_only"),
            Label("//pkg/f_raw:f_raw.as-needed"),
            Label("//pkg/f_priv:f_priv.as-needed"),
        ],
        "defines": [],
    })
    asserts.equals(
        env,
        [],
        platform_dedup["implementation_deps"],
        "implementation_deps should drop rewritten overlaps covered on both platforms",
    )
    asserts.equals(
        env,
        [Label("//pkg/f_priv:f_priv")],
        platform_dedup["fuchsia_implementation_deps"],
        "fuchsia_implementation_deps should drop rewritten overlaps covered by deps + fuchsia_deps",
    )

    # 4. `//zircon/system/public` is automatically appended to `non_fuchsia_deps`
    # unless already present in `deps` or `non_fuchsia_deps`.
    asserts.equals(
        env,
        [Label("//zircon/system/public")],
        none_attrs["non_fuchsia_deps"],
        "non_fuchsia_deps should include //zircon/system/public when omitted",
    )
    explicit_non_fuchsia_public = apply_common_zx_library_modifications({
        "deps": [],
        "non_fuchsia_deps": [Label("//zircon/system/public")],
        "implementation_deps": [],
        "defines": [],
    })
    asserts.equals(
        env,
        [Label("//zircon/system/public")],
        explicit_non_fuchsia_public["non_fuchsia_deps"],
        "non_fuchsia_deps should not duplicate an explicit //zircon/system/public",
    )
    explicit_deps_public = apply_common_zx_library_modifications({
        "deps": [Label("//zircon/system/public:headers")],
        "non_fuchsia_deps": [],
        "implementation_deps": [],
        "defines": [],
    })
    asserts.equals(
        env,
        [],
        explicit_deps_public["non_fuchsia_deps"],
        "non_fuchsia_deps should not add //zircon/system/public when already in deps",
    )

    if env.failures:
        fail("\n".join(env.failures))
    return unittest.end(env)

zx_library_utils_unit_test = unittest.make(
    _zx_library_utils_unit_test_impl,
    doc = "Unit tests for `apply_common_zx_library_modifications()`.",
)

def _zx_public_headers_propagation_test_impl(ctx):
    env = analysistest.begin(ctx)
    target = analysistest.target_under_test(env)
    header_paths = [
        hdr.short_path
        for hdr in target[CcInfo].compilation_context.headers.to_list()
    ]
    matched = [
        p
        for p in header_paths
        if p.endswith(ctx.attr.expected_header_suffix)
    ]
    asserts.true(
        env,
        len(matched) > 0,
        "Expected CcInfo headers of {} to contain suffix '{}', got: {}".format(
            target.label,
            ctx.attr.expected_header_suffix,
            header_paths,
        ),
    )
    if env.failures:
        fail("\n".join(env.failures))
    return analysistest.end(env)

zx_public_headers_propagation_test = analysistest.make(
    _zx_public_headers_propagation_test_impl,
    doc = "Verifies that a zx library target propagates an expected public header via `CcInfo`.",
    attrs = {
        "expected_header_suffix": attr.string(mandatory = True),
    },
)
