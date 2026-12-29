# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for bazel_no_undiscovered_test_targets."""

load(
    "//scripts/shac/bazel.star",
    "_bazel_no_undiscovered_test_targets",
)
load("./base_test.star", "run_lint_test")

def _expected_msg(label, kind):
    return (
        "Test target `%s` (%s) is not covered by any ancestor `BUILD.gn` " % (label, kind) +
        "`bazel_test_suite()`. Add or update an ancestor `bazel_test_suite()` to " +
        'include it or remove it from `exclude_tests`, or tag it `"manual"` if it ' +
        "should not run automatically. See " +
        "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#connecting-to-gn."
    )

def _expected_dynamic_msg(pkg_label, kind):
    return (
        "Test target in `%s` (%s) is not covered by any ancestor `BUILD.gn` " % (pkg_label, kind) +
        "`bazel_test_suite()`. Add or update an ancestor `bazel_test_suite()` to " +
        'include it or remove it from `exclude_tests`, or tag it `"manual"` if it ' +
        "should not run automatically. See " +
        "https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#connecting-to-gn."
    )

_LOAD_HOST_TEST = 'load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")\n'
_VIOLATION = _LOAD_HOST_TEST + 'host_test(name = "uncovered_host_test", binary = ":test_bin")\n'

def _run_no_undiscovered_tests_test(files):
    return run_lint_test(
        _bazel_no_undiscovered_test_targets,
        "bazel_no_undiscovered_test_targets",
        files,
    )

def test_undiscovered_tests():
    res = _run_no_undiscovered_tests_test({
        # No ancestor BUILD.gn exists at all.
        "src/no_gn/BUILD.bazel": _VIOLATION,
        # Ancestor BUILD.gn has no bazel_test_suite() call.
        "src/empty_gn/BUILD.gn": 'group("tests") {\n  testonly = true\n}\n',
        "src/empty_gn/BUILD.bazel": _VIOLATION,
        # Ancestor suite pattern doesn't cover the package.
        "src/other_pkg/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/other_pkg/sub/..." ]
}
""",
        "src/other_pkg/BUILD.bazel": _VIOLATION,
        # Unconditional exclude_tests by label and by recursive pattern, plus
        # aliased loads and wrapper macros.
        "src/area/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/area/..." ]
  exclude_tests = [
    "//src/area/excluded_dir/...",
    "//src/area/sub:excluded_bootfs_test",
    "//src/area/sub:excluded_unittest_pkg",
  ]
}
""",
        "src/area/sub/unittest_wrapper.bzl": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
def custom_unittest_package(name, **kwargs):
    fx_test(name = name, **kwargs)
""",
        "src/area/sub/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load(":unittest_wrapper.bzl", "custom_unittest_package")
fx_bootfs_test(name = "excluded_bootfs_test", binary = ":bootfs_bin")
custom_unittest_package(name = "excluded_unittest_pkg", package = ":pkg")
""",
        # Stub wrapper .bzl files so lazy .bzl resolution can follow them in
        # the isolated virtual test root.
        "src/area/excluded_dir/py_test_wrapper.bzl": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
def custom_py_test(name, **kwargs):
    host_test(name = name, **kwargs)
""",
        "src/area/excluded_dir/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", custom_host_test = "host_test")
load(":py_test_wrapper.bzl", my_py_test = "custom_py_test")
custom_host_test(name = "excluded_by_dir_test", binary = ":bin")
my_py_test(name = "excluded_aliased_py_test", main = "test.py")
""",
        # GN list subtraction removes matching tests from `tests`.
        "src/subtract/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [
    "//src/subtract/kept/...",
    "//src/subtract/removed/...",
  ] - [ "//src/subtract/removed/..." ]
  tests += [ "//src/subtract/dropped/..." ]
  tests -= [ "//src/subtract/dropped/..." ]
}
""",
        "src/subtract/removed/BUILD.bazel": _VIOLATION,
        "src/subtract/dropped/BUILD.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _expected_msg("//src/area/excluded_dir:excluded_by_dir_test", "host"),
            filepath = "src/area/excluded_dir/BUILD.bazel",
            line = 4,
            col = 1,
            end_col = 65,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/area/excluded_dir:excluded_aliased_py_test", "host"),
            filepath = "src/area/excluded_dir/BUILD.bazel",
            line = 5,
            col = 1,
            end_col = 64,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/area/sub:excluded_bootfs_test", "bootfs"),
            filepath = "src/area/sub/BUILD.bazel",
            line = 4,
            col = 1,
            end_col = 70,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/area/sub:excluded_unittest_pkg", "device"),
            filepath = "src/area/sub/BUILD.bazel",
            line = 5,
            col = 1,
            end_col = 74,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/empty_gn:uncovered_host_test", "host"),
            filepath = "src/empty_gn/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 62,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/no_gn:uncovered_host_test", "host"),
            filepath = "src/no_gn/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 62,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/other_pkg:uncovered_host_test", "host"),
            filepath = "src/other_pkg/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 62,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/subtract/dropped:uncovered_host_test", "host"),
            filepath = "src/subtract/dropped/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 62,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/subtract/removed:uncovered_host_test", "host"),
            filepath = "src/subtract/removed/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 62,
        ),
    ))

def test_dynamic_target_names():
    res = _run_no_undiscovered_tests_test({
        # Recursive wildcard covers dynamically named tests.
        "src/dyn_covered/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/dyn_covered/..." ]
}
""",
        "src/dyn_covered/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
[host_test(name = "%s_test" % x, binary = ":bin") for x in ["a", "b"]]
""",
        # Explicit target pattern cannot cover dynamically named tests.
        "src/dyn_explicit/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/dyn_explicit:other_test" ]
}
""",
        "src/dyn_explicit/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
[
    host_test(name = "%s_test" % x, binary = ":bin")
    for x in ["a", "b"]
]
""",
        # Recursive exclude_tests excludes dynamically named tests.
        "src/dyn_excluded/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/dyn_excluded/..." ]
  exclude_tests = [ "//src/dyn_excluded/..." ]
}
""",
        "src/dyn_excluded/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
[fx_test(name = "%s_test" % x, package = ":pkg") for x in ["a", "b"]]
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _expected_dynamic_msg("//src/dyn_excluded", "device"),
            filepath = "src/dyn_excluded/BUILD.bazel",
            line = 3,
            col = 2,
            end_col = 49,
        ),
        testing.finding(
            level = "error",
            message = _expected_dynamic_msg("//src/dyn_explicit", "host"),
            filepath = "src/dyn_explicit/BUILD.bazel",
            line = 4,
            col = 5,
            end_col = 53,
        ),
    ))

def test_build_gn_only_edit_triggers_descendants():
    res = _run_no_undiscovered_tests_test({
        # Modified BUILD.gn triggers both same-dir and descendant BUILD.bazel files.
        "src/edited_gn/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/edited_gn/..." ]
  exclude_tests = [
    "//src/edited_gn:same_dir_excluded_test",
    "//src/edited_gn/child:newly_excluded_test",
  ]
}
""",
        "src/edited_gn/BUILD.bazel": testing.file(
            content = _LOAD_HOST_TEST + 'host_test(name = "same_dir_excluded_test", binary = ":bin")\n',
            affected = False,
        ),
        "src/edited_gn/child/BUILD.bazel": testing.file(
            content = _LOAD_HOST_TEST + 'host_test(name = "newly_excluded_test", binary = ":bin")\n',
            affected = False,
        ),
        # Co-editing BUILD.gn and an unrelated line of a descendant BUILD.bazel
        # reports the untouched test line as an error under full enforcement.
        "src/coedited/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/coedited/..." ]
  exclude_tests = [ "//src/coedited/child:coedited_excluded_test" ]
}
""",
        "src/coedited/child/BUILD.bazel": testing.file(
            content = _LOAD_HOST_TEST + """host_test(name = "coedited_excluded_test", binary = ":bin")
filegroup(name = "unrelated")
""",
            affected_lines = [(3, 'filegroup(name = "unrelated")')],
        ),
        # Deleted ancestor BUILD.gn leaves an untouched descendant BUILD.bazel undiscovered.
        "src/deleted_gn/BUILD.gn": testing.file(action = "D"),
        "src/deleted_gn/child/BUILD.bazel": testing.file(
            content = """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
fx_test(name = "undiscovered_after_gn_delete_test", package = ":pkg")
""",
            affected = False,
        ),
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _expected_msg("//src/coedited/child:coedited_excluded_test", "host"),
            filepath = "src/coedited/child/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 60,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/deleted_gn/child:undiscovered_after_gn_delete_test", "device"),
            filepath = "src/deleted_gn/child/BUILD.bazel",
            line = 3,
            col = 1,
            end_col = 70,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/edited_gn:same_dir_excluded_test", "host"),
            filepath = "src/edited_gn/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 60,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/edited_gn/child:newly_excluded_test", "host"),
            filepath = "src/edited_gn/child/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 57,
        ),
    ))

def test_partially_changed_file_enforces_all_lines():
    res = _run_no_undiscovered_tests_test({
        "src/partial/BUILD.bazel": testing.file(
            content = _LOAD_HOST_TEST + """host_test(name = "preexisting_undiscovered_test", binary = ":bin")
host_test(name = "added_undiscovered_test", binary = ":bin")
""",
            affected_lines = [(3, 'host_test(name = "added_undiscovered_test", binary = ":bin")')],
        ),
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _expected_msg("//src/partial:preexisting_undiscovered_test", "host"),
            filepath = "src/partial/BUILD.bazel",
            line = 2,
            col = 1,
            end_col = 67,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/partial:added_undiscovered_test", "host"),
            filepath = "src/partial/BUILD.bazel",
            line = 3,
            col = 1,
            end_col = 61,
        ),
    ))

def test_allowed_covered_tests():
    res = _run_no_undiscovered_tests_test({
        # Ancestor suite ignores conditional `if (is_asan)` exclusions and
        # conditional `tests -=`, handles `+` / `-` / `+=` / `-=` list ops, and
        # allows child suites to pick up tests excluded at the ancestor level.
        "src/area/BUILD.gn": """
# Comments with bazel_test_suite() { exclude_tests = ["//..."] } are ignored.
if (is_fuchsia) {
  bazel_test_suite("bazel_tests") {
    tests = [ "//src/area/..." ] + [ "//src/area/extra:extra_test" ]
    exclude_tests = [
      "//src/area/branch_pkg/...",
      "//src/area/host_pkg/...",
      "//src/area/sub:explicit_child_test",
      "//src/area/unexcluded:kept_test",
    ] - [ "//src/area/unexcluded:kept_test" ]
    exclude_tests += [ "//src/area/unexcluded:also_kept_test" ]
    exclude_tests -= [ "//src/area/unexcluded:also_kept_test" ]
    if (is_asan) {
      exclude_tests += [ "//src/area/asan_excluded/..." ]
      tests -= [ "//src/area/asan_removed:asan_removed_test" ]
    }
  }
}

bazel_test_suite("branch_suite") {
  if (is_asan) {
    tests = [ "//src/area/branch_pkg:if_test" ]
  } else if (is_host) {
    tests = [ "//src/area/branch_pkg:elif_test" ]
  } else {
    tests = [ "//src/area/branch_pkg:else_test" ]
  }
}

if (is_host) {
  bazel_test_suite("bazel_host_tests") {
    tests = [ "//src/area/host_pkg/..." ]
  }
}
""",
        "src/area/sub/BUILD.gn": """
bazel_test_suite("explicit_suite") {
  tests = [ "//src/area/sub:explicit_child_test" ]
}
""",
        "src/area/sub/wrappers.bzl": """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
def custom_unittest_package(name, **kwargs):
    fx_test(name = name, **kwargs)
""",
        "src/area/sub/BUILD.bazel": """
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
load(":wrappers.bzl", "custom_unittest_package")
fx_test(name = "explicit_child_test", package = ":pkg")
custom_unittest_package(name = "unit_pkg_test", package = ":pkg")
fx_bootfs_test(name = "bootfs_smoke_test", binary = ":bin")
""",
        "src/area/host_pkg/wrappers.bzl": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
def custom_host_test_wrapper(name, **kwargs):
    host_test(name = name, **kwargs)
""",
        "src/area/host_pkg/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load(":wrappers.bzl", "custom_host_test_wrapper")
host_test(name = "raw_host_test", binary = ":bin")
custom_host_test_wrapper(name = "wrapped_host_test", srcs = ["test.cc"])
""",
        "src/area/asan_excluded/BUILD.bazel": _LOAD_HOST_TEST + 'host_test(name = "asan_skipped_host_test", binary = ":bin")\n',
        "src/area/asan_removed/BUILD.bazel": _LOAD_HOST_TEST + 'host_test(name = "asan_removed_test", binary = ":bin")\n',
        "src/area/branch_pkg/BUILD.bazel": _LOAD_HOST_TEST + """host_test(name = "if_test", binary = ":bin")
host_test(name = "elif_test", binary = ":bin")
host_test(name = "else_test", binary = ":bin")
""",
        "src/area/unexcluded/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
host_test(name = "kept_test", binary = ":bin")
fx_test(name = "also_kept_test", package = ":pkg")
""",
    })
    asserts.eq(res.findings, ())

def test_root_build_gn_is_ignored():
    # `//BUILD.gn` cannot define `bazel_test_suite()`, so walking ancestors
    # stops below the root directory.
    res = _run_no_undiscovered_tests_test({
        "BUILD.gn": """
bazel_test_suite("illegal_root_suite") {
  tests = [ "//..." ]
}
""",
        "src/in_root/BUILD.bazel": _VIOLATION,
    })
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "error",
                message = _expected_msg("//src/in_root:uncovered_host_test", "host"),
                filepath = "src/in_root/BUILD.bazel",
                line = 2,
                col = 1,
                end_col = 62,
            ),
        ),
    )

def test_allowed_manual_and_non_runnable_targets():
    res = _run_no_undiscovered_tests_test({
        "src/unwired/wrappers.bzl": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
def custom_host_wrapper(name, **kwargs):
    host_test(name = name, **kwargs)
def lib_with_optional_test(name, with_host_unit_tests = False, **kwargs):
    if with_host_unit_tests:
        host_test(name = name + "_test", binary = ":" + name)
""",
        "src/unwired/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
load("//other/pkg:custom_defs.bzl", custom_collision_host_test = "host_test")
load(":wrappers.bzl", "custom_host_wrapper", "lib_with_optional_test")

host_test(
    name = "manual_host_test",
    binary = ":bin",
    tags = ["manual"],
)
custom_host_wrapper(
    name = "manual_wrapped_host_test",
    srcs = ["test.cc"],
    tags = ["manual"],
)
fx_test(
    name = "manual_concat_device_test",
    package = ":pkg",
    tags = ["no-sandbox"] + ["manual"],
)
fx_bootfs_test(
    name = "manual_multi_tag_bootfs_test",
    binary = ":bin",
    tags = ["exclusive", "manual"],
)
# Unmapped/local colliding rule names and non-test macros are not flagged.
custom_collision_host_test(name = "colliding_unmapped_name", binary = ":bin")
non_loaded_host_test(name = "unloaded_helper")
lib_with_optional_test(name = "legacy_lib", srcs = ["lib.rs"], with_host_unit_tests = True)
""",
    })
    asserts.eq(res.findings, ())

def test_policy_exempt_paths():
    res = _run_no_undiscovered_tests_test({
        "build/bazel_sdk/tests/fuchsia/foo/BUILD.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())

def test_ignored_file_types():
    res = _run_no_undiscovered_tests_test({
        "src/foo/defs.bzl": _VIOLATION,
        "MODULE.bazel": _VIOLATION,
        "REPO.bazel": _VIOLATION,
        "WORKSPACE.bazel": _VIOLATION,
        "third_party/foo/foo.BUILD.bazel": _VIOLATION,
    })
    asserts.eq(res.findings, ())

def test_test_kinds_coverage():
    res = _run_no_undiscovered_tests_test({
        "src/host_only/BUILD.gn": """
bazel_test_suite("host_tests") {
  tests = [ "//src/host_only/..." ]
  test_kinds = [ "host" ]
}
""",
        "src/host_only/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
host_test(name = "ok_host", binary = ":bin")
fx_test(name = "uncovered_device", package = ":pkg")
fx_bootfs_test(name = "uncovered_bootfs", binary = ":bin")
""",
        "src/no_bootfs/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/no_bootfs/..." ]
  test_kinds = [ "device", "host" ]
}
""",
        "src/no_bootfs/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
host_test(name = "ok_host", binary = ":bin")
fx_test(name = "ok_device", package = ":pkg")
fx_bootfs_test(name = "uncovered_bootfs", binary = ":bin")
""",
        # Conditional-only test_kinds keeps default kinds active too.
        "src/cond_kinds/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/cond_kinds/..." ]
  if (is_linux) {
    test_kinds = [ "host" ]
  }
}
""",
        "src/cond_kinds/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")
host_test(name = "covered_host", binary = ":bin")
fx_test(name = "covered_default_device", package = ":pkg")
""",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _expected_msg("//src/host_only:uncovered_device", "device"),
            filepath = "src/host_only/BUILD.bazel",
            line = 6,
            col = 1,
            end_col = 53,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/host_only:uncovered_bootfs", "bootfs"),
            filepath = "src/host_only/BUILD.bazel",
            line = 7,
            col = 1,
            end_col = 59,
        ),
        testing.finding(
            level = "error",
            message = _expected_msg("//src/no_bootfs:uncovered_bootfs", "bootfs"),
            filepath = "src/no_bootfs/BUILD.bazel",
            line = 7,
            col = 1,
            end_col = 59,
        ),
    ))

def test_e2e_test_kinds_coverage():
    res = _run_no_undiscovered_tests_test({
        "src/e2e_area/e2e_wrapper.bzl": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")
def my_e2e_test(name, tags = [], **kwargs):
    host_test(name = name, tags = tags + [E2E_TAG], **kwargs)
""",
        # Default test_kinds does not cover E2E tests.
        "src/e2e_area/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/e2e_area/..." ]
}
""",
        "src/e2e_area/uncovered/BUILD.bazel": """
load("//src/e2e_area:e2e_wrapper.bzl", "my_e2e_test")
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")
my_e2e_test(name = "uncovered_e2e", binary = ":bin")
host_test(name = "uncovered_tagged_e2e", binary = ":bin", tags = ["fuchsia:e2e"])
host_test(name = "uncovered_sym_e2e", binary = ":bin", tags = [E2E_TAG])
host_test(name = "covered_host", binary = ":bin")
""",
        # Dedicated E2E suite covers E2E tests.
        "src/e2e_area/covered/BUILD.gn": """
bazel_test_suite("e2e_tests") {
  tests = [ "//src/e2e_area/covered/..." ]
  test_kinds = [ "e2e" ]
}
""",
        "src/e2e_area/covered/BUILD.bazel": """
load("//src/e2e_area:e2e_wrapper.bzl", "my_e2e_test")
my_e2e_test(name = "covered_e2e", binary = ":bin")
""",
        # Conditional-only test_kinds keeps default kinds active too.
        "src/cond_kinds/BUILD.gn": """
bazel_test_suite("bazel_tests") {
  tests = [ "//src/cond_kinds/..." ]
  if (is_linux) {
    test_kinds = [ "e2e" ]
  }
}
""",
        "src/cond_kinds/BUILD.bazel": """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
host_test(name = "covered_default_host", binary = ":bin")
host_test(name = "covered_cond_e2e", binary = ":bin", tags = ["fuchsia:e2e"])
""",
    })
    e2e_msg = lambda label: (
        "Test target `%s` (e2e) is not covered by any ancestor `BUILD.gn` " % label +
        '`bazel_test_suite()` (E2E tests require `"e2e"` in `test_kinds`). Add or ' +
        "update an ancestor `bazel_test_suite()` to include it or remove it from " +
        '`exclude_tests`, or tag it `"manual"` if it should not run automatically. ' +
        "See https://fuchsia.dev/fuchsia-src/development/languages/bazel/style/tests#connecting-to-gn."
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = e2e_msg("//src/e2e_area/uncovered:uncovered_e2e"),
            filepath = "src/e2e_area/uncovered/BUILD.bazel",
            line = 5,
            col = 1,
            end_col = 53,
        ),
        testing.finding(
            level = "error",
            message = e2e_msg("//src/e2e_area/uncovered:uncovered_tagged_e2e"),
            filepath = "src/e2e_area/uncovered/BUILD.bazel",
            line = 6,
            col = 1,
            end_col = 82,
        ),
        testing.finding(
            level = "error",
            message = e2e_msg("//src/e2e_area/uncovered:uncovered_sym_e2e"),
            filepath = "src/e2e_area/uncovered/BUILD.bazel",
            line = 7,
            col = 1,
            end_col = 73,
        ),
    ))
