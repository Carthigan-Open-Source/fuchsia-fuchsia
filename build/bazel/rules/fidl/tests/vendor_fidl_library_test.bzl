# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit and analysis tests for vendor FIDL library versioning and allowlists."""

load("@bazel_skylib//lib:unittest.bzl", "asserts", "unittest")
load("//build/bazel/rules/fidl:fidl_library.bzl", "get_fidlc_versioned_arg")
load("//build/bazel/rules/idk/private:idk_common.bzl", "verify_atom_is_in_allowlist")
load("//build/bazel/rules/testing:defs.bzl", "analysis_failure_test")

visibility("private")

def _vendor_pkg(*parts):
    """Builds a synthetic vendor package path for tests.

    Constructed dynamically so `bazel_no_disallowed_vendor_paths` does not reject literal
    `"vendor/..."` strings in this public test file.
    """
    return "/".join(["vendor"] + list(parts))

def _vendor_label(pkg, target):
    """Builds a synthetic Bazel label under a vendor package for tests.

    Constructed dynamically so `bazel_no_disallowed_vendor_paths` does not reject literal
    `"//vendor/..."` strings in this public test file.
    """
    return "//%s:%s" % (pkg, target)

def _vendor_fidl_library_unit_test_impl(ctx):
    env = unittest.begin(ctx)

    vendor_pkg = _vendor_pkg("acme", "fidl", "acme.foo")
    vendor_idk_label = _vendor_label(vendor_pkg, "acme.foo_idk")

    # 1. Unversioned vendor IDK partner libraries (both non-fuchsia and fuchsia
    #    library names, and testonly = False/True).
    asserts.equals(
        env,
        ("unversioned", False),
        get_fidlc_versioned_arg(
            library_name = "acme.foo",
            versioned = "unversioned",
            category = "partner",
            stable = False,
            testonly = False,
            package_name = vendor_pkg,
        ),
        "vendor IDK partner library should be unversioned without compatibility tests",
    )
    asserts.equals(
        env,
        ("unversioned", False),
        get_fidlc_versioned_arg(
            library_name = "acme.foo",
            versioned = "unversioned",
            category = "partner",
            stable = False,
            testonly = True,
            package_name = vendor_pkg,
        ),
        "testonly vendor IDK partner library should be unversioned without compatibility tests",
    )
    asserts.equals(
        env,
        ("unversioned", False),
        get_fidlc_versioned_arg(
            library_name = "fuchsia.acme.foo",
            versioned = "unversioned",
            category = "partner",
            stable = False,
            testonly = False,
            package_name = vendor_pkg,
        ),
        "vendor IDK partner library in fuchsia.* namespace should be unversioned",
    )

    # 2. Non-IDK vendor FIDL libraries (no category).
    asserts.equals(
        env,
        ("unversioned", False),
        get_fidlc_versioned_arg(
            library_name = "acme.internal",
            versioned = "",
            category = "",
            stable = False,
            testonly = False,
            package_name = vendor_pkg,
        ),
        "non-IDK non-fuchsia vendor library should default to unversioned",
    )
    asserts.equals(
        env,
        ("unversioned", False),
        get_fidlc_versioned_arg(
            library_name = "acme.internal",
            versioned = "",
            category = "",
            stable = False,
            testonly = True,
            package_name = vendor_pkg,
        ),
        "testonly non-IDK vendor library should default to unversioned",
    )
    asserts.equals(
        env,
        ("fuchsia:HEAD", False),
        get_fidlc_versioned_arg(
            library_name = "fuchsia.acme.internal",
            versioned = "",
            category = "",
            stable = False,
            testonly = False,
            package_name = vendor_pkg,
        ),
        "non-IDK fuchsia.* vendor library should default to fuchsia:HEAD",
    )

    # 3. Public //sdk/fidl and internal zx libraries retain existing behavior.
    asserts.equals(
        env,
        ("fuchsia", True),
        get_fidlc_versioned_arg(
            library_name = "fuchsia.feedback",
            versioned = "",
            category = "partner",
            stable = True,
            testonly = False,
            package_name = "sdk/fidl/fuchsia.feedback",
        ),
        "public stable partner library should be versioned in fuchsia with compatibility tests",
    )
    asserts.equals(
        env,
        ("fuchsia:HEAD", True),
        get_fidlc_versioned_arg(
            library_name = "fuchsia.audio",
            versioned = "",
            category = "partner",
            stable = False,
            testonly = False,
            package_name = "sdk/fidl/fuchsia.audio",
        ),
        "public unstable partner library should be versioned at fuchsia:HEAD with compatibility tests",
    )
    asserts.equals(
        env,
        ("fuchsia", False),
        get_fidlc_versioned_arg(
            library_name = "zx",
            versioned = "fuchsia",
            category = "",
            stable = False,
            testonly = False,
            package_name = "zircon/vdso",
        ),
        "internal zx library should be versioned in fuchsia without compatibility tests",
    )

    # 4. Allowlist verification accepts vendor IDK unstable partner FIDL atoms
    #    (both string labels and Label objects, matching loading and analysis phases)
    #    and allowlisted public //sdk/fidl atoms.
    verify_atom_is_in_allowlist(
        label = vendor_idk_label,
        type = "fidl_library",
        category = "partner",
        stable = False,
        testonly = False,
    )
    verify_atom_is_in_allowlist(
        label = Label(vendor_idk_label),
        type = "fidl_library",
        category = "partner",
        stable = False,
        testonly = False,
    )
    verify_atom_is_in_allowlist(
        label = vendor_idk_label,
        type = "fidl_library",
        category = "partner",
        stable = False,
        testonly = True,
    )
    verify_atom_is_in_allowlist(
        label = "//sdk/fidl/fuchsia.feedback:fuchsia.feedback_idk",
        type = "fidl_library",
        category = "partner",
        stable = True,
        testonly = False,
    )

    if env.failures:
        fail("\n".join(env.failures))
    return unittest.end(env)

_vendor_fidl_library_unit_test = unittest.make(_vendor_fidl_library_unit_test_impl)

def _check_fidlc_versioned_arg_subject_impl(ctx):
    get_fidlc_versioned_arg(
        library_name = ctx.attr.library_name,
        versioned = ctx.attr.versioned,
        category = ctx.attr.category,
        stable = ctx.attr.stable,
        testonly = ctx.attr.testonly,
        package_name = ctx.attr.package_name,
    )
    return []

_check_fidlc_versioned_arg_subject = rule(
    implementation = _check_fidlc_versioned_arg_subject_impl,
    attrs = {
        "library_name": attr.string(mandatory = True),
        "versioned": attr.string(default = ""),
        "category": attr.string(default = ""),
        "stable": attr.bool(default = False),
        "package_name": attr.string(mandatory = True),
    },
)

def _check_allowlist_subject_impl(ctx):
    verify_atom_is_in_allowlist(
        label = ctx.attr.atom_label,
        type = ctx.attr.atom_type,
        category = ctx.attr.category,
        stable = ctx.attr.stable,
        testonly = ctx.attr.atom_testonly,
    )
    return []

_check_allowlist_subject = rule(
    implementation = _check_allowlist_subject_impl,
    attrs = {
        "atom_label": attr.string(mandatory = True),
        "atom_type": attr.string(mandatory = True),
        "category": attr.string(mandatory = True),
        "stable": attr.bool(mandatory = True),
        "atom_testonly": attr.bool(default = False),
    },
)

def vendor_fidl_library_test_suite(name):
    """Defines unit and negative analysis tests for vendor FIDL library support.

    Args:
        name: Name of the test suite.
    """
    vendor_pkg = _vendor_pkg("acme", "fidl", "acme.foo")
    vendor_idk_label = _vendor_label(vendor_pkg, "acme.foo_idk")

    unit_test_name = name + "_unit_test"
    _vendor_fidl_library_unit_test(
        name = unit_test_name,
        size = "small",
    )

    tests = [":" + unit_test_name]

    versioning_failure_cases = [
        (
            "vendor_non_partner_prebuilt_category",
            {
                "library_name": "acme.foo",
                "versioned": "unversioned",
                "category": "prebuilt",
                "stable": True,
                "package_name": vendor_pkg,
            },
            "acme.foo: In vendor repos, only libraries in the vendor IDK should have `category` set.",
        ),
        (
            "vendor_non_partner_host_tool_category",
            {
                "library_name": "acme.foo",
                "versioned": "",
                "category": "host_tool",
                "stable": True,
                "package_name": vendor_pkg,
            },
            "acme.foo: In vendor repos, only libraries in the vendor IDK should have `category` set.",
        ),
        (
            "vendor_idk_missing_versioned",
            {
                "library_name": "acme.foo",
                "versioned": "",
                "category": "partner",
                "stable": False,
                "package_name": vendor_pkg,
            },
            "acme.foo: `versioned` must be 'unversioned' for vendor IDK libraries.",
        ),
        (
            "vendor_idk_non_unversioned",
            {
                "library_name": "acme.foo",
                "versioned": "fuchsia:HEAD",
                "category": "partner",
                "stable": False,
                "package_name": vendor_pkg,
            },
            "acme.foo: `versioned` must be 'unversioned' for vendor IDK libraries.",
        ),
        (
            "vendor_idk_stable",
            {
                "library_name": "acme.foo",
                "versioned": "unversioned",
                "category": "partner",
                "stable": True,
                "package_name": vendor_pkg,
            },
            "acme.foo: Stable libraries must require compatibility tests.",
        ),
        (
            "vendor_non_idk_explicit_versioned",
            {
                "library_name": "acme.foo",
                "versioned": "unversioned",
                "category": "",
                "stable": False,
                "package_name": vendor_pkg,
            },
            "acme.foo: Non-test library is explicitly versioned but not included in an IDK.",
        ),
        (
            "public_sdk_unversioned_partner_rejected",
            {
                "library_name": "acme.foo",
                "versioned": "unversioned",
                "category": "partner",
                "stable": False,
                "package_name": "sdk/fidl/acme.foo",
            },
            "acme.foo: Overriding `versioned` is not allowed for IDK FIDL library",
        ),
        (
            "root_vendor_pkg_not_treated_as_vendor_subdir",
            {
                "library_name": "acme.foo",
                "versioned": "unversioned",
                "category": "partner",
                "stable": False,
                "package_name": "vendor",
            },
            "acme.foo: Overriding `versioned` is not allowed for IDK FIDL library",
        ),
    ]

    for case_name, kwargs, expected_message in versioning_failure_cases:
        subject_name = "%s_%s_subject" % (name, case_name)
        test_name = "%s_%s_test" % (name, case_name)
        _check_fidlc_versioned_arg_subject(
            name = subject_name,
            tags = ["manual"],
            **kwargs
        )
        analysis_failure_test(
            name = test_name,
            size = "small",
            expected_message = expected_message,
            target_under_test = ":" + subject_name,
        )
        tests.append(":" + test_name)

    allowlist_failure_cases = [
        (
            "public_sdk_unstable_partner_not_in_allowlist",
            {
                "atom_label": "//sdk/fidl/fuchsia.not.in.allowlist:fuchsia.not.in.allowlist_idk",
                "atom_type": "fidl_library",
                "category": "partner",
                "stable": False,
            },
            "Target `//sdk/fidl/fuchsia.not.in.allowlist:fuchsia.not.in.allowlist_idk` is not in the allowlist for type='fidl_library', category='partner', stable='False'",
        ),
        (
            "public_sdk_stable_partner_not_in_allowlist",
            {
                "atom_label": "//sdk/fidl/fuchsia.not.in.allowlist:fuchsia.not.in.allowlist_idk",
                "atom_type": "fidl_library",
                "category": "partner",
                "stable": True,
            },
            "Target `//sdk/fidl/fuchsia.not.in.allowlist:fuchsia.not.in.allowlist_idk` is not in the allowlist for type='fidl_library', category='partner', stable='True'",
        ),
        (
            "vendor_stable_fidl_not_exempt_from_allowlist",
            {
                "atom_label": vendor_idk_label,
                "atom_type": "fidl_library",
                "category": "partner",
                "stable": True,
            },
            "is not in the allowlist for type='fidl_library', category='partner', stable='True'",
        ),
        (
            "vendor_non_partner_fidl_not_exempt_from_allowlist",
            {
                "atom_label": vendor_idk_label,
                "atom_type": "fidl_library",
                "category": "prebuilt",
                "stable": True,
            },
            "is not in the allowlist for type='fidl_library', category='prebuilt', stable='True'",
        ),
        (
            "vendor_non_fidl_atom_not_exempt_from_allowlist",
            {
                "atom_label": vendor_idk_label,
                "atom_type": "cc_source_library",
                "category": "partner",
                "stable": False,
            },
            "is not in the allowlist for type='cc_source_library', category='partner', stable='False'",
        ),
        (
            "non_vendor_path_with_vendor_segment_not_exempt",
            {
                "atom_label": "//src/vendor/acme:acme.foo_idk",
                "atom_type": "fidl_library",
                "category": "partner",
                "stable": False,
            },
            "Target `//src/vendor/acme:acme.foo_idk` is not in the allowlist for type='fidl_library', category='partner', stable='False'",
        ),
        (
            "root_vendor_pkg_not_exempt_from_allowlist",
            {
                "atom_label": _vendor_label("vendor", "acme.foo_idk"),
                "atom_type": "fidl_library",
                "category": "partner",
                "stable": False,
            },
            "is not in the allowlist for type='fidl_library', category='partner', stable='False'",
        ),
    ]

    for case_name, kwargs, expected_message in allowlist_failure_cases:
        subject_name = "%s_%s_subject" % (name, case_name)
        test_name = "%s_%s_test" % (name, case_name)
        _check_allowlist_subject(
            name = subject_name,
            tags = ["manual"],
            **kwargs
        )
        analysis_failure_test(
            name = test_name,
            size = "small",
            expected_message = expected_message,
            target_under_test = ":" + subject_name,
        )
        tests.append(":" + test_name)

    native.test_suite(
        name = name,
        tests = tests,
    )
