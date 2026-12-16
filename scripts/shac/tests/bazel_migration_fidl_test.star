# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the check in //scripts/shac/bazel_migration_fidl.star."""

load(
    "//scripts/shac/bazel_migration_fidl.star",
    _check = "_fidl_gn2bazel_migration_check",
)

_VARS = {"fuchsia_dir": "."}

_VALID_BUILD_BAZEL = """\
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

load("//build/bazel/rules/fidl:fidl_library.bzl", "fidl_library")

package(default_applicable_licenses = ["//:license"])

fidl_library(
    name = "fuchsia.foo",
    srcs = ["foo.fidl"],
    api_area = "Unknown",
    category = "partner",
    stable = True,
    visibility = ["//src/foo:__subpackages__"],
)
"""

_VALID_BUILD_GN = """\
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import("//build/tools/bazel2gn/bazel_migration.gni")

fidl("fuchsia.foo") {
  sources = [ "foo.fidl" ]
  sdk_area = "Unknown"
  sdk_category = "partner"
  stable = true
  visibility = [
    ":*",
    "//src/foo/*",
  ]
}
"""

_CATEGORY_LISTS_WITH_FOO = """\
PARTNER_IDK_STABLE_FIDL_LIBRARY_ATOMS_LIST = [
    "//sdk/fidl/fuchsia.foo:fuchsia.foo_idk",
]
"""

_CATEGORY_LISTS_EMPTY = """\
PARTNER_IDK_STABLE_FIDL_LIBRARY_ATOMS_LIST = [
]
"""

def test_valid_sdk_fidl_migration():
    """Verifies a valid migrated //sdk/fidl/ library passes cleanly."""
    res = testing.run(
        _check,
        vars = _VARS,
        files = {
            "sdk/fidl/fuchsia.foo/BUILD.bazel": testing.file(
                content = _VALID_BUILD_BAZEL,
                action = "A",
            ),
            "sdk/fidl/fuchsia.foo/BUILD.gn": testing.file(
                content = _VALID_BUILD_GN,
                action = "M",
            ),
            "sdk/fidl/category_lists.bzl": testing.file(
                content = _CATEGORY_LISTS_WITH_FOO,
                affected = False,
            ),
        },
        exec_mocks = [
            testing.exec_mock(cmd = ["/bin/date", "+%Y %m"], stdout = "2026 12\n"),
        ],
    )
    asserts.eq(res.findings, ())

def test_sdk_fidl_missing_category_list_entry():
    """Verifies missing //sdk/fidl/category_lists.bzl entries are flagged."""
    res = testing.run(
        _check,
        vars = _VARS,
        files = {
            "sdk/fidl/fuchsia.foo/BUILD.bazel": testing.file(
                content = _VALID_BUILD_BAZEL,
                action = "M",
            ),
            "sdk/fidl/fuchsia.foo/BUILD.gn": testing.file(
                content = _VALID_BUILD_GN,
                action = "M",
            ),
            "sdk/fidl/category_lists.bzl": testing.file(
                content = _CATEGORY_LISTS_EMPTY,
                affected = False,
            ),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].level, "error")
    asserts.eq(res.findings[0].filepath, "sdk/fidl/fuchsia.foo/BUILD.bazel")
    asserts.contains(
        res.findings[0].message,
        "PARTNER_IDK_STABLE_FIDL_LIBRARY_ATOMS_LIST",
    )

def test_sdk_fidl_attribute_mismatch():
    """Verifies mismatched BUILD.bazel and BUILD.gn attributes are flagged."""
    gn_mismatch = _VALID_BUILD_GN.replace('sources = [ "foo.fidl" ]', 'sources = [ "bar.fidl" ]')
    res = testing.run(
        _check,
        vars = _VARS,
        files = {
            "sdk/fidl/fuchsia.foo/BUILD.bazel": testing.file(
                content = _VALID_BUILD_BAZEL,
                action = "M",
            ),
            "sdk/fidl/fuchsia.foo/BUILD.gn": testing.file(
                content = gn_mismatch,
                action = "M",
            ),
            "sdk/fidl/category_lists.bzl": testing.file(
                content = _CATEGORY_LISTS_WITH_FOO,
                affected = False,
            ),
        },
    )
    asserts.eq(len(res.findings), 1)
    asserts.eq(res.findings[0].level, "error")
    asserts.eq(res.findings[0].filepath, "sdk/fidl/fuchsia.foo/BUILD.bazel")
    asserts.contains(res.findings[0].message, "Attribute 'srcs'")

def test_non_sdk_fidl_ignored():
    """Verifies FIDL files outside //sdk/fidl/ are ignored."""
    res = testing.run(
        _check,
        vars = _VARS,
        files = {
            "src/foo/BUILD.bazel": testing.file(
                content = _VALID_BUILD_BAZEL,
                action = "M",
            ),
            "src/foo/BUILD.gn": testing.file(
                content = _VALID_BUILD_GN,
                action = "M",
            ),
        },
    )
    asserts.eq(res.findings, ())

def test_subrepo_sdk_fidl_ignored():
    """Verifies sub-repository sdk/fidl/ files are skipped without reading category_lists.bzl."""
    res = testing.run(
        _check,
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "sdk/fidl/acme.foo/BUILD.bazel": testing.file(
                content = _VALID_BUILD_BAZEL.replace("fuchsia.foo", "acme.foo"),
                action = "A",
            ),
            "sdk/fidl/acme.foo/BUILD.gn": testing.file(
                content = _VALID_BUILD_GN.replace("fuchsia.foo", "acme.foo"),
                action = "M",
            ),
        },
    )
    asserts.eq(res.findings, ())
