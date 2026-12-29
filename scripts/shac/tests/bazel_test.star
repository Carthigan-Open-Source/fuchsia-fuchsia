# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/bazel.star."""

load(
    "//scripts/shac/bazel.star",
    "_ALL_BAZEL_FILES",
    "_BUILD_AND_BZL_FILES",
    "_BUILD_FILES",
    "_bazel_no_glob",
    "_bazel_no_missing_default_licenses",
    "_bazel_no_recursive_glob",
    "_bazel_no_repo_rules_canonical_names",
    "_make_bazel_lint_check",
    "_run_bazel_lint_check",
    "_zircon_public_headers_sync",
)

# Real checks loaded for use in bazel_lint framework tests below.
load(
    "//scripts/shac/bazel.star",
    "_bazel_no_public_target_visibility",
    "_bazel_no_root_package_labels",
    "_bazel_no_sdk_references_in_platform",
    "_bazel_no_unwrapped_upstream_rule_uses",
)  # buildifier: disable=same-origin-load

_ALLOWLISTS = testing.file(
    content = json.encode({
        "ignored_files": ["ignored/BUILD.bazel"],
        "ignored_prefixes": ["third_party"],
    }),
    affected = False,
)

_LICENSES_MSG = "BUILD.bazel files must include `default_applicable_licenses = [\"//:license\"]` within a `package()` call to set the default file-level license."

def test_no_missing_default_licenses_missing():
    res = testing.run(_bazel_no_missing_default_licenses, files = {
        "build/bazel/shac/bazel_no_missing_default_licenses.json": _ALLOWLISTS,
        "foo/BUILD.bazel": "filegroup(name = \"foo\")\n",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _LICENSES_MSG,
            filepath = "foo/BUILD.bazel",
        ),
    ))

def test_no_missing_default_licenses_in_other_call():
    res = testing.run(_bazel_no_missing_default_licenses, files = {
        "build/bazel/shac/bazel_no_missing_default_licenses.json": _ALLOWLISTS,
        "foo/BUILD.bazel": "filegroup(default_applicable_licenses = [\"//:license\"])\n",
    })
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = _LICENSES_MSG,
            filepath = "foo/BUILD.bazel",
        ),
    ))

def test_no_missing_default_licenses_present():
    res = testing.run(_bazel_no_missing_default_licenses, files = {
        "build/bazel/shac/bazel_no_missing_default_licenses.json": _ALLOWLISTS,
        "foo/BUILD.bazel": "package(\n    default_applicable_licenses = [\"//:license\"],\n)\n",
    })
    asserts.eq(res.findings, ())

def test_no_missing_default_licenses_ignored():
    res = testing.run(_bazel_no_missing_default_licenses, files = {
        "build/bazel/shac/bazel_no_missing_default_licenses.json": _ALLOWLISTS,
        "ignored/BUILD.bazel": "",
        "third_party/foo/BUILD.bazel": "",
        # Matches the prefix as a string, but not as a directory.
        "third_party_foo/BUILD.bazel": "",
    })
    asserts.eq(
        [f.filepath for f in res.findings],
        ["third_party_foo/BUILD.bazel"],
    )

def test_no_repo_rules_canonical_names():
    res = testing.run(_bazel_no_repo_rules_canonical_names, files = {
        "foo.bzl": "x = 1\ny = \"@@+_repo_rules3+internal_sdk//:foo\"\n",
        "foo.py": "LABEL = \"@@+_repo_rules+internal_sdk//:foo\"\n",
        # Other file types aren't checked.
        "foo.md": "@@+_repo_rules3+internal_sdk\n",
    })
    asserts.eq(
        [(f.filepath, f.level, f.line, f.col, f.end_col) for f in res.findings],
        [("foo.bzl", "error", 2, 9, 22), ("foo.py", "error", 1, 13, 25)],
    )

def test_no_repo_rules_canonical_names_apparent_name():
    res = testing.run(_bazel_no_repo_rules_canonical_names, files = {
        "BUILD.bazel": "x = \"@internal_sdk//:foo\"\n",
    })
    asserts.eq(res.findings, ())

def _glob_allowlist(*files):
    return testing.file(
        content = json.indent(json.encode({"allowed_paths": list(files)}), indent = "    ") + "\n",
        affected = False,
    )

def test_no_glob():
    res = testing.run(_bazel_no_glob, files = {
        "build/bazel/shac/bazel_no_glob.json": _glob_allowlist(),
        "foo/BUILD.bazel": "x = 1\nfilegroup(srcs = glob([\"*.txt\"]))\n",
        "foo/defs.bzl": "def f():\n    return native.glob([\"*.txt\"])\n",
    })
    asserts.eq(
        [(f.filepath, f.level, f.line, f.col, f.end_col) for f in res.findings],
        [("foo/BUILD.bazel", "error", 2, 18, 23), ("foo/defs.bzl", "error", 2, 19, 24)],
    )

def test_no_glob_allowed():
    res = testing.run(_bazel_no_glob, files = {
        "build/bazel/shac/bazel_no_glob.json": _glob_allowlist(
            "allowed/BUILD.bazel",
            "allowed_dir/",
        ),
        # Allowlisted files may keep using glob(), even in changed lines.
        "allowed/BUILD.bazel": "filegroup(srcs = glob([\"*\"]))\n",
        # So may any file under an allowlisted directory, including new ones.
        "allowed_dir/new/BUILD.bazel": "filegroup(srcs = glob([\"*\"]))\n",
        # Comments and similarly named functions aren't flagged.
        "foo/BUILD.bazel": "# Don't use glob() here.\nmy_glob(srcs = [])\n",
        # Upstream third-party code isn't checked.
        "third_party/foo/BUILD.bazel": "filegroup(srcs = glob([\"*\"]))\n",
        "src/third_party/bar/BUILD.bazel": "filegroup(srcs = glob([\"*\"]))\n",
        # Other file types aren't checked.
        "foo/check.star": "ctx.scm.affected_files(glob = [\"*.bazel\"])\nglob([])\n",
    })
    asserts.eq(res.findings, ())

def test_no_glob_stale_allowlist():
    res = testing.run(_bazel_no_glob, files = {
        "build/bazel/shac/bazel_no_glob.json": _glob_allowlist(
            "clean/BUILD.bazel",
            "clean_dir/",
            "deleted/BUILD.bazel",
            "unaffected/BUILD.bazel",
            "unaffected_dir/",
        ),
        "clean/BUILD.bazel": "# Used to call glob().\nfilegroup(srcs = [\"a\"])\n",
        "clean_dir/a/BUILD.bazel": "filegroup(srcs = [\"a\"])\n",
        # Only Bazel files count toward a directory entry.
        "clean_dir/a/check.star": "glob([])\n",
        # A directory entry is fine as long as any file under it uses glob().
        "unaffected_dir/a/BUILD.bazel": testing.file(
            content = "filegroup(srcs = [\"a\"])\n",
            affected = False,
        ),
        "unaffected_dir/b/defs.bzl": testing.file(
            content = "def f():\n    return native.glob([\"*\"])\n",
            affected = False,
        ),
        # Unaffected allowlisted files are still checked for staleness.
        "unaffected/BUILD.bazel": testing.file(
            content = "filegroup(srcs = glob([\"*\"]))\n",
            affected = False,
        ),
    })
    asserts.eq(
        [(f.filepath, f.line, f.message) for f in res.findings],
        [
            (
                "build/bazel/shac/bazel_no_glob.json",
                3,
                "clean/BUILD.bazel no longer uses `glob()`; remove it from the allowlist.",
            ),
            (
                "build/bazel/shac/bazel_no_glob.json",
                4,
                "clean_dir/ contains no Bazel files that use `glob()`; remove it from the allowlist.",
            ),
            (
                "build/bazel/shac/bazel_no_glob.json",
                5,
                "deleted/BUILD.bazel doesn't exist; remove it from the allowlist.",
            ),
        ],
    )

def _recursive_glob_allowlist(*files):
    return testing.file(
        content = json.indent(json.encode({"allowed_paths": list(files)}), indent = "    ") + "\n",
        affected = False,
    )

def test_no_recursive_glob():
    res = testing.run(_bazel_no_recursive_glob, files = {
        "build/bazel/shac/bazel_no_recursive_glob.json": _recursive_glob_allowlist(),
        "foo/BUILD.bazel": """filegroup(srcs = glob(["*.txt"]))
filegroup(srcs = glob(["a/**/*.txt"]))
""",
        # Patterns outside glob() calls and in single quotes are caught too.
        "foo/defs.bzl": """def f(root):
    return ['{}/**'.format(root)]
""",
    })
    asserts.eq(
        [(f.filepath, f.level, f.line, f.col, f.end_col) for f in res.findings],
        [("foo/BUILD.bazel", "error", 2, 24, 36), ("foo/defs.bzl", "error", 2, 13, 20)],
    )

def test_no_recursive_glob_allowed():
    res = testing.run(_bazel_no_recursive_glob, files = {
        "build/bazel/shac/bazel_no_recursive_glob.json": _recursive_glob_allowlist(
            "allowed/BUILD.bazel",
            "allowed_dir/",
        ),
        "allowed/BUILD.bazel": "filegroup(srcs = glob([\"**\"]))\n",
        "allowed_dir/new/BUILD.bazel": "filegroup(srcs = glob([\"**\"]))\n",
        # kwargs unpacking, Markdown bold text, and comments aren't recursive
        # globs, even next to other strings.
        "foo/defs.bzl": """def f(**kwargs):
    g(name = "a", **kwargs, tags = ["b"])
    x = "it's" + y(**kwargs) + 'z'
    doc = "**Deprecated**: use bar."  # Not glob(["**"]).
""",
        "third_party/foo/BUILD.bazel": "filegroup(srcs = glob([\"**\"]))\n",
    })
    asserts.eq(res.findings, ())

def test_no_recursive_glob_stale_allowlist():
    res = testing.run(_bazel_no_recursive_glob, files = {
        "build/bazel/shac/bazel_no_recursive_glob.json": _recursive_glob_allowlist(
            "clean/BUILD.bazel",
            "unaffected/BUILD.bazel",
        ),
        "clean/BUILD.bazel": "filegroup(srcs = glob([\"*\"]))\n",
        "unaffected/BUILD.bazel": testing.file(
            content = "filegroup(srcs = glob([\"**\"]))\n",
            affected = False,
        ),
    })
    asserts.eq(
        [(f.filepath, f.line, f.message) for f in res.findings],
        [(
            "build/bazel/shac/bazel_no_recursive_glob.json",
            3,
            "clean/BUILD.bazel no longer uses recursive glob patterns; remove it from the allowlist.",
        )],
    )

# The bazel_lint framework tests use a real registered check and sample
# violation content to verify framework-level behaviors in _make_bazel_lint_check
# (such as file glob exclusions and allowlists).
# They use a constant for the file contents and override the allowlist to ensure
# the tests are actually testing the paths.
_FRAMEWORK_TEST_CHECK_NAME = "bazel_no_root_package_labels"
_FRAMEWORK_TEST_CHECK = _bazel_no_root_package_labels
_FRAMEWORK_TEST_CHECK_ALLOWLIST = (
    "build/bazel/shac/allowlists/%s.json" % _FRAMEWORK_TEST_CHECK_NAME
)
_FRAMEWORK_TEST_EMPTY_ALLOWLIST = testing.file(
    content = json.encode({"entries": []}),
    affected = False,
)
_FRAMEWORK_TEST_VIOLATION = 'x = "//:foo/bar"\n'

def test_bazel_lint_framework_excluded_globs():
    # Uses a real registered check with violation content to verify that files
    # matching framework _EXCLUDED_GLOBS (!/third_party/**/src/** and
    # !/third_party/bazel_vendor/**) are excluded by _make_bazel_lint_check()
    # and never passed to the linter, while files not matching them are checked.
    # Provide an empty allowlist to isolate framework glob behavior from the
    # check's disk allowlist, ensuring that findings (or lack thereof) are
    # governed strictly by _EXCLUDED_GLOBS rather than an allowlist.
    res = testing.run(
        _FRAMEWORK_TEST_CHECK,
        files = {
            _FRAMEWORK_TEST_CHECK_ALLOWLIST: _FRAMEWORK_TEST_EMPTY_ALLOWLIST,
            # Files matching framework _EXCLUDED_GLOBS are excluded and produce no findings:
            "third_party/foo/src/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "third_party/bazel_vendor/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "third_party/bazel_vendor/foo/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            # Files that do not match _EXCLUDED_GLOBS are not excluded and produce findings:
            "third_party/foo/source/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "third_party/bazel/vendor/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
        },
    )
    asserts.eq(
        [(f.filepath, f.line) for f in res.findings],
        [
            ("third_party/bazel/vendor/BUILD.bazel", 1),
            ("third_party/foo/source/BUILD.bazel", 1),
        ],
    )

def test_bazel_lint_framework_ignored_unmatched_files():
    # Uses a real registered check (registered with applies_to_globs = _ALL_BAZEL_FILES)
    # to verify that files not matching the check's file globs (such as README.md
    # containing violation strings) are ignored by shac and not checked.
    res = testing.run(
        _FRAMEWORK_TEST_CHECK,
        files = {
            "README.md": _FRAMEWORK_TEST_VIOLATION,
        },
    )
    asserts.eq(res.findings, ())

def test_bazel_lint_framework_vendor_paths_not_excluded():
    # Tests that vendor paths are not excluded by default by _make_bazel_lint_check.
    # Provide an empty allowlist to isolate framework glob behavior from any
    # disk allowlist.
    res = testing.run(
        _FRAMEWORK_TEST_CHECK,
        files = {
            _FRAMEWORK_TEST_CHECK_ALLOWLIST: _FRAMEWORK_TEST_EMPTY_ALLOWLIST,
            "vendor/foo/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "vendor/foo/src/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "vendor/google/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "vendor/google/src/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
        },
    )
    asserts.eq(
        [(f.filepath, f.line) for f in res.findings],
        [
            ("vendor/foo/BUILD.bazel", 1),
            ("vendor/foo/src/BUILD.bazel", 1),
            ("vendor/google/BUILD.bazel", 1),
            ("vendor/google/src/BUILD.bazel", 1),
        ],
    )

def test_bazel_lint_framework_allowlist():
    allowlist = testing.file(
        content = json.encode({
            "entries": [
                {
                    "bug": "https://fxbug.dev/565897544",
                    "path_prefix": "allowlisted_dir/",
                },
                {
                    "bug": "https://fxbug.dev/565897544",
                    "path": "allowlisted_file/BUILD.bazel",
                },
                {
                    "bug": "https://fxbug.dev/565897544",
                    "path": "some_targets_allowlisted/BUILD.bazel",
                    "targets": ["allowed_target"],
                },
            ],
        }),
        affected = False,
    )
    res = testing.run(
        _bazel_no_public_target_visibility,
        files = {
            "build/bazel/shac/allowlists/bazel_no_public_target_visibility.json": allowlist,
            "allowlisted_dir/foo/BUILD.bazel": 'filegroup(name = "dir_target", visibility = ["//visibility:public"])\n',
            "allowlisted_file/BUILD.bazel": 'filegroup(name = "file_target", visibility = ["//visibility:public"])\n',
            "some_targets_allowlisted/BUILD.bazel": """
filegroup(
    name = "allowed_target",
    visibility = select({
        "//conditions:default": ["//visibility:public"],
    }),
)
filegroup(
    name = "unallowed_target",
    visibility = ["//visibility:public"],
)
exports_files(
    ["exports_files_does_not_define_a_target_so_not_allowlisted.txt"],
    visibility = ["//visibility:public"],
)
""",
        },
    )
    asserts.eq(
        [(f.filepath, f.line) for f in res.findings],
        [
            # `unallowed_target` is not in the allowlist entry's `targets` list:
            ("some_targets_allowlisted/BUILD.bazel", 10),
            # `exports_files()` has no `name` attribute and does not define a
            # target, so it is never covered by a target-scoped allowlist entry:
            ("some_targets_allowlisted/BUILD.bazel", 14),
        ],
    )

def test_bazel_lint_framework_no_unwrapped_upstream_rule_uses_mixed_targets_allowlist():
    allowlist = testing.file(
        content = json.encode({
            "entries": [
                {
                    "bug": "https://fxbug.dev/590557050",
                    "path": "mixed_allowlisted/BUILD.bazel",
                    "targets": ["allowed_headers"],
                },
                {
                    "bug": "https://fxbug.dev/590557050",
                    "path": "mixed_partially_allowlisted/BUILD.bazel",
                    "targets": ["allowed_headers"],
                },
            ],
        }),
        affected = False,
    )
    res = testing.run(
        _bazel_no_unwrapped_upstream_rule_uses,
        files = {
            "build/bazel/shac/allowlists/bazel_no_unwrapped_upstream_rule_uses.json": allowlist,
            "mixed_allowlisted/BUILD.bazel": """
load("@rules_cc//cc:cc_library.bzl", "cc_library")

cc_library(
    name = "sdk_impl",
    deps = ["@fuchsia_sdk//pkg/zx"],
)

cc_library(
    name = "allowed_headers",
    hdrs = ["foo.h"],
)
""",
            "mixed_partially_allowlisted/BUILD.bazel": """
load("@rules_cc//cc:cc_library.bzl", "cc_library")

cc_library(
    name = "sdk_impl",
    deps = ["@fuchsia_sdk//pkg/zx"],
)

cc_library(
    name = "allowed_headers",
    hdrs = ["foo.h"],
)

cc_library(
    name = "unallowed_lib",
    srcs = ["bar.cc"],
)
""",
        },
    )
    asserts.eq(
        [(f.filepath, f.line) for f in res.findings],
        [
            ("mixed_partially_allowlisted/BUILD.bazel", 2),
            ("mixed_partially_allowlisted/BUILD.bazel", 14),
        ],
    )

def test_bazel_lint_framework_unchanged_lines_warning_only():
    check = _make_bazel_lint_check(
        _FRAMEWORK_TEST_CHECK_NAME,
        applies_to_globs = _ALL_BAZEL_FILES,
        enforcement = "unchanged_lines_warning_only",
    )
    res = testing.run(
        check,
        files = {
            _FRAMEWORK_TEST_CHECK_ALLOWLIST: _FRAMEWORK_TEST_EMPTY_ALLOWLIST,
            "deletion_only/BUILD.bazel": testing.file(
                content = _FRAMEWORK_TEST_VIOLATION,
                affected_lines = [],
            ),
            "multiline_changed/BUILD.bazel": testing.file(
                content = """
x = (
    "//:foo/"
    "bar"
)
""",
                affected_lines = [(4, '    "bar"')],
            ),
            "multiline_unchanged/BUILD.bazel": testing.file(
                content = """
x = (
    "//:foo/"
    "bar"
)
y = 1
""",
                affected_lines = [(6, "y = 1")],
            ),
            "partially_changed/BUILD.bazel": testing.file(
                content = """
x = "//:foo/bar"
y = "//:baz/qux"
""",
                affected_lines = [(3, 'y = "//:baz/qux"')],
            ),
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line, f.end_line) for f in res.findings],
        [
            # Modified file with only deleted lines (`affected_lines = []`):
            # findings on remaining unchanged lines are downgraded to warning.
            ("deletion_only/BUILD.bazel", "warning", 1, 1),
            # Multi-line finding (lines 3-4) where line 4 was modified:
            # overlaps a changed line, so it remains an error.
            ("multiline_changed/BUILD.bazel", "error", 3, 4),
            # Multi-line finding (lines 3-4) where only line 6 was modified:
            # does not overlap any changed line, so it is downgraded to warning.
            ("multiline_unchanged/BUILD.bazel", "warning", 3, 4),
            # Unchanged line 2 is downgraded to warning, while modified line 3
            # remains an error.
            ("partially_changed/BUILD.bazel", "warning", 2, 2),
            ("partially_changed/BUILD.bazel", "error", 3, 3),
        ],
    )

def test_bazel_lint_framework_unchanged_lines_warning_only_file_level_finding():
    check = _make_bazel_lint_check(
        _FRAMEWORK_TEST_CHECK_NAME,
        applies_to_globs = _ALL_BAZEL_FILES,
        enforcement = "unchanged_lines_warning_only",
    )
    res = testing.run(
        check,
        files = {
            "deleted_lines/BUILD.bazel": testing.file(
                content = 'package(default_applicable_licenses = ["//:license"])\n',
                affected_lines = [],
            ),
            "untouched/BUILD.bazel": testing.file(
                content = 'package(default_applicable_licenses = ["//:license"])\n',
                affected = False,
            ),
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    "--check",
                    _FRAMEWORK_TEST_CHECK_NAME,
                    "--root",
                    testing.root,
                    "--json",
                    "deleted_lines/BUILD.bazel",
                ],
                retcode = 42,
                stdout = json.encode([
                    {
                        "filepath": "deleted_lines/BUILD.bazel",
                        "level": "error",
                        "message": "Missing required target.",
                    },
                    {
                        "filepath": "deleted_lines/BUILD.bazel",
                        "level": "error",
                        "line": 1,
                        "col": 1,
                        "end_col": 10,
                        "message": "Unchanged line finding should be downgraded to warning.",
                    },
                ]),
            ),
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "error",
                message = "Missing required target.",
                filepath = "deleted_lines/BUILD.bazel",
            ),
            testing.finding(
                level = "warning",
                message = "Unchanged line finding should be downgraded to warning.",
                filepath = "deleted_lines/BUILD.bazel",
                line = 1,
                col = 1,
                end_col = 10,
            ),
        ),
    )

def test_bazel_lint_framework_descendant_trigger_globs():
    for enforcement, expected_level in (
        ("all", "error"),
        ("unchanged_lines_warning_only", "warning"),
    ):
        check = _make_bazel_lint_check(
            _FRAMEWORK_TEST_CHECK_NAME,
            applies_to_globs = ["BUILD.bazel"],
            descendant_trigger_globs = ["BUILD.gn"],
            enforcement = enforcement,
        )
        res = testing.run(
            check,
            files = {
                "src/foo/BUILD.gn": 'bazel_test_suite("bazel_tests") { tests = [] }\n',
                "src/foo/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/foo/defs.bzl": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/foo/sub/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/bar/BUILD.gn": 'bazel_test_suite("bazel_tests") { tests = [] }\n',
                "src/bar/sub/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION + "y = 1\n",
                    affected_lines = [(2, "y = 1")],
                ),
                "src/untouched/BUILD.gn": testing.file(
                    content = 'bazel_test_suite("bazel_tests") { tests = [] }\n',
                    affected = False,
                ),
                "src/untouched/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
            },
            exec_mocks = [
                testing.exec_mock(
                    cmd = [
                        testing.any_args,
                        "--check",
                        _FRAMEWORK_TEST_CHECK_NAME,
                        "--root",
                        testing.root,
                        "--json",
                        "src/bar/sub/BUILD.bazel",
                        "src/foo/BUILD.bazel",
                        "src/foo/sub/BUILD.bazel",
                    ],
                    retcode = 42,
                    stdout = json.encode([
                        {
                            "filepath": "src/bar/sub/BUILD.bazel",
                            "level": "error",
                            "line": 1,
                            "col": 1,
                            "end_col": 10,
                            "message": "Co-edited BUILD.gn + BUILD.bazel finding.",
                        },
                        {
                            "filepath": "src/foo/BUILD.bazel",
                            "level": "error",
                            "line": 1,
                            "col": 1,
                            "end_col": 10,
                            "message": "Same-dir BUILD.gn finding.",
                        },
                        {
                            "filepath": "src/foo/sub/BUILD.bazel",
                            "level": "error",
                            "line": 1,
                            "col": 1,
                            "end_col": 10,
                            "message": "Descendant BUILD.gn finding.",
                        },
                    ]),
                ),
            ],
        )
        asserts.eq(
            [(f.filepath, f.level, f.line) for f in res.findings],
            [
                ("src/bar/sub/BUILD.bazel", expected_level, 1),
                ("src/foo/BUILD.bazel", expected_level, 1),
                ("src/foo/sub/BUILD.bazel", expected_level, 1),
            ],
        )

def test_bazel_lint_framework_sibling_trigger_globs():
    for enforcement, expected_level in (
        ("all", "error"),
        ("unchanged_lines_warning_only", "warning"),
    ):
        check = _make_bazel_lint_check(
            _FRAMEWORK_TEST_CHECK_NAME,
            applies_to_globs = ["BUILD.bazel"],
            sibling_trigger_globs = ["BUILD.gn"],
            enforcement = enforcement,
        )
        res = testing.run(
            check,
            files = {
                "BUILD.gn": testing.file(action = "D"),
                "BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/foo/BUILD.gn": testing.file(action = "D"),
                "src/foo/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/foo/sub/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
                "src/untouched/BUILD.gn": testing.file(
                    content = 'group("tests") {}\n',
                    affected = False,
                ),
                "src/untouched/BUILD.bazel": testing.file(
                    content = _FRAMEWORK_TEST_VIOLATION,
                    affected = False,
                ),
            },
            exec_mocks = [
                testing.exec_mock(
                    cmd = [
                        testing.any_args,
                        "--check",
                        _FRAMEWORK_TEST_CHECK_NAME,
                        "--root",
                        testing.root,
                        "--json",
                        "BUILD.bazel",
                        "src/foo/BUILD.bazel",
                    ],
                    retcode = 42,
                    stdout = json.encode([
                        {
                            "filepath": "BUILD.bazel",
                            "level": "error",
                            "line": 1,
                            "col": 1,
                            "end_col": 10,
                            "message": "Root BUILD.gn finding.",
                        },
                        {
                            "filepath": "src/foo/BUILD.bazel",
                            "level": "error",
                            "line": 1,
                            "col": 1,
                            "end_col": 10,
                            "message": "Sibling BUILD.gn finding.",
                        },
                    ]),
                ),
            ],
        )
        asserts.eq(
            [(f.filepath, f.level, f.line) for f in res.findings],
            [
                ("BUILD.bazel", expected_level, 1),
                ("src/foo/BUILD.bazel", expected_level, 1),
            ],
        )

def _make_zircon_public_bazel(hdrs):
    lines = ['    "%s",' % h for h in hdrs]
    return (
        "fx_cc_library(\n" +
        '    name = "public_non_fuchsia",\n' +
        "    hdrs = [\n" +
        "\n".join(lines) +
        "\n    ],\n" +
        ")\n"
    )

def _make_zircon_public_gn(hdrs):
    lines = ['    "%s",' % h for h in hdrs]
    return (
        'basic_source_set("public") {\n' +
        "  public = [\n" +
        "\n".join(lines) +
        "\n  ]\n" +
        "}\n"
    )

def test_zircon_public_headers_sync_ok():
    hdrs = [
        "zircon/syscalls/clock.h",
        "zircon/syscalls/gen/cdecls.inc",
        "zircon/types.h",
    ]
    res = testing.run(_zircon_public_headers_sync, files = {
        "zircon/system/public/BUILD.bazel": _make_zircon_public_bazel(hdrs),
        "zircon/system/public/BUILD.gn": _make_zircon_public_gn(hdrs),
        "zircon/system/public/zircon/assert.h": "// symlink\n",
        "zircon/system/public/zircon/OWNERS": "owner@example.com\n",
        "zircon/system/public/zircon/types.h": "",
        "zircon/system/public/zircon/syscalls/clock.h": "",
        "zircon/system/public/zircon/syscalls/gen/cdecls.inc": "",
    })
    asserts.eq(res.findings, ())

def test_zircon_public_headers_sync_missing_and_forbidden():
    res = testing.run(_zircon_public_headers_sync, files = {
        "zircon/system/public/BUILD.bazel": _make_zircon_public_bazel([
            "zircon/assert.h",
            "zircon/types.h",
        ]),
        "zircon/system/public/BUILD.gn": _make_zircon_public_gn([
            "zircon/types.h",
        ]),
        "zircon/system/public/zircon/assert.h": "// symlink\n",
        "zircon/system/public/zircon/types.h": "",
        "zircon/system/public/zircon/new.h": "",
    })
    asserts.eq(
        [(f.filepath, f.level, f.message) for f in res.findings],
        [
            (
                "zircon/system/public/BUILD.bazel",
                "error",
                "Excluded symlink header(s) must not be listed in `hdrs`: zircon/assert.h (owned by //sdk/lib/zircon-assert).",
            ),
            (
                "zircon/system/public/BUILD.bazel",
                "error",
                "Header(s) under zircon/system/public/zircon/ are missing from `hdrs`: zircon/new.h",
            ),
            (
                "zircon/system/public/BUILD.gn",
                "error",
                "Header(s) under zircon/system/public/zircon/ are missing from `public`: zircon/new.h",
            ),
        ],
    )

def test_zircon_public_headers_sync_deleted_header():
    hdrs = ["zircon/old.h", "zircon/types.h"]
    res = testing.run(_zircon_public_headers_sync, files = {
        "zircon/system/public/BUILD.bazel": testing.file(
            content = _make_zircon_public_bazel(hdrs),
            affected = False,
        ),
        "zircon/system/public/BUILD.gn": testing.file(
            content = _make_zircon_public_gn(hdrs),
            affected = False,
        ),
        "zircon/system/public/zircon/types.h": testing.file(content = "", affected = False),
        "zircon/system/public/zircon/old.h": testing.file(action = "D"),
    })
    asserts.eq(
        [(f.filepath, f.level, f.message) for f in res.findings],
        [
            (
                "zircon/system/public/BUILD.bazel",
                "error",
                "Header(s) listed in `hdrs` do not exist under zircon/system/public/zircon/: zircon/old.h",
            ),
            (
                "zircon/system/public/BUILD.gn",
                "error",
                "Header(s) listed in `public` do not exist under zircon/system/public/zircon/: zircon/old.h",
            ),
        ],
    )

def test_zircon_public_headers_sync_skips_unrelated():
    res = testing.run(_zircon_public_headers_sync, files = {
        "zircon/system/public/BUILD.bazel": testing.file(
            content = _make_zircon_public_bazel([]),
            affected = False,
        ),
        "zircon/system/public/BUILD.gn": testing.file(
            content = _make_zircon_public_gn([]),
            affected = False,
        ),
        "zircon/system/public/zircon/types.h": testing.file(content = "", affected = False),
        "src/other/foo.cc": "// unrelated\n",
    })
    asserts.eq(res.findings, ())

def _subrepo_lint_check(check_name, applies_to_globs):
    def _impl(ctx):
        _run_bazel_lint_check(ctx, check_name, applies_to_globs = applies_to_globs)

    return shac.check(_impl, name = check_name, formatter = False)

def test_bazel_lint_framework_subrepo_enabled():
    # Registered checks run in non-fuchsia.git sub-repositories using
    # `<repo root>/build/bazel/shac/allowlists/<check>.json`.
    allowlist = testing.file(
        content = json.encode({
            "entries": [
                {
                    "bug": "https://fxbug.dev/590557050",
                    "path": "allowlisted/BUILD.bazel",
                },
            ],
        }),
        affected = False,
    )
    res = testing.run(
        _FRAMEWORK_TEST_CHECK,
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            _FRAMEWORK_TEST_CHECK_ALLOWLIST: allowlist,
            "allowlisted/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
            "pkg/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
        },
    )
    asserts.eq(
        [(f.filepath, f.line) for f in res.findings],
        [
            ("pkg/BUILD.bazel", 1),
        ],
    )

def test_bazel_lint_framework_subrepo_cli_flags():
    # Verify _run_bazel_lint_check passes --fuchsia-dir and --subrepo-prefix
    # when running inside a sub-repository.
    res = testing.run(
        _subrepo_lint_check(_FRAMEWORK_TEST_CHECK_NAME, _ALL_BAZEL_FILES),
        subdir = "vendor/google",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "pkg/BUILD.bazel": _FRAMEWORK_TEST_VIOLATION,
        },
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    "--check",
                    _FRAMEWORK_TEST_CHECK_NAME,
                    "--root",
                    testing.root,
                    "--fuchsia-dir",
                    testing.root + "/../..",
                    "--subrepo-prefix",
                    "vendor/google",
                    "--json",
                    "pkg/BUILD.bazel",
                ],
                retcode = 0,
                stdout = "[]",
            ),
        ],
    )
    asserts.eq(res.findings, ())

def test_bazel_lint_subrepo_loads_default_allowlist_and_skips_workspace_exemptions():
    """Tests that subrepos load default allowlists and skip fuchsia.git exemptions.

    In a subrepo without `--allowlists-dir`, `main.py` loads
    `<root>/build/bazel/shac/allowlists/<check>.json`, while workspace-root
    `policy_exempt_globs` like `build/config/**` in `bazel_no_public_target_visibility`
    must not match subrepo-relative directories.
    """
    allowlist = testing.file(
        content = json.encode({
            "entries": [
                {
                    "bug": "https://fxbug.dev/590557050",
                    "path": "allowlisted/BUILD.bazel",
                },
            ],
        }),
        affected = False,
    )
    res = testing.run(
        _subrepo_lint_check("bazel_no_public_target_visibility", _ALL_BAZEL_FILES),
        subdir = "vendor/google",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "build/bazel/shac/allowlists/bazel_no_public_target_visibility.json": allowlist,
            "allowlisted/BUILD.bazel": 'filegroup(name = "allowlisted", visibility = ["//visibility:public"])\n',
            "build/config/BUILD.bazel": 'filegroup(name = "not_exempt", visibility = ["//visibility:public"])\n',
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [
            ("build/config/BUILD.bazel", "error", 1),
        ],
    )

def test_bazel_lint_subrepo_vendor_paths():
    # Under vendor/acme, workspace_path starts with `vendor/`, so
    # bazel_no_disallowed_vendor_paths's `vendor/**` policy exemption applies.
    res = testing.run(
        _subrepo_lint_check("bazel_no_disallowed_vendor_paths", _ALL_BAZEL_FILES),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "BUILD.bazel": 'filegroup(name = "root", visibility = ["//vendor/acme/foo:__pkg__"])\n',
            "boards/BUILD.bazel": 'filegroup(name = "board", deps = ["//vendor/acme/bar:lib", "//vendor/other/baz:bin"])\n',
        },
    )
    asserts.eq(res.findings, ())

    # A non-vendor subrepo is NOT exempted by `vendor/**` and still flags
    # private vendor subpaths with findings relative to the subrepo root.
    res = testing.run(
        _subrepo_lint_check("bazel_no_disallowed_vendor_paths", _ALL_BAZEL_FILES),
        subdir = "src/other_repo",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "foo/BUILD.bazel": 'filegroup(name = "bad", visibility = ["//vendor/acme/private:__pkg__"])\n',
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [("foo/BUILD.bazel", "error", 1)],
    )

def test_bazel_lint_subrepo_fx_test_unique_package():
    # Subrepo prefix is included when comparing same-package labels so
    # `:shared_package` matches `//vendor/acme/pkg:shared_package` (and in
    # the subrepo root `BUILD.bazel`, `//vendor/acme:shared_package` matches
    # `:shared_package` while `//:shared_package` does not).
    res = testing.run(
        _subrepo_lint_check("bazel_fx_test_unique_package", _BUILD_FILES),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "pkg/BUILD.bazel": """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "abs_test", package = "//vendor/acme/pkg:shared_package")
fx_test(name = "canonical_test", package = "@@//vendor/acme/pkg:shared_package")
""",
            "shared_package/BUILD.bazel": """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "shorthand_test", package = "//vendor/acme/shared_package")
""",
            "BUILD.bazel": """
fx_test(name = "first_test", package = ":shared_package")
fx_test(name = "subrepo_root_test", package = "//vendor/acme:shared_package")
fx_test(name = "workspace_root_test", package = "//:shared_package")
""",
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [
            ("BUILD.bazel", "error", 3),
            ("pkg/BUILD.bazel", "error", 3),
            ("pkg/BUILD.bazel", "error", 4),
            ("shared_package/BUILD.bazel", "error", 3),
        ],
    )

def test_bazel_lint_subrepo_load_visibility():
    # Workspace-root exemptions like `build/bazel/rules/` in
    # `bazel_load_visibility` must not exempt subrepo-relative directories.
    res = testing.run(
        _subrepo_lint_check("bazel_load_visibility", ["*.bzl"]),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "build/bazel/rules/defs.bzl": 'visibility(["//..."])\n',
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [("build/bazel/rules/defs.bzl", "warning", 1)],
    )

def test_bazel_lint_subrepo_root_package_labels():
    # Workspace-root external repo exemptions like
    # `build/bazel/update-rustc-third-party/BUILD.bazel` must not exempt
    # subrepo-relative files, while workspace-root exports (`//:fuchsia_build_generated/`)
    # remain allowed.
    res = testing.run(
        _subrepo_lint_check("bazel_no_root_package_labels", _ALL_BAZEL_FILES),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "build/bazel/update-rustc-third-party/BUILD.bazel": """
filegroup(
    name = "test",
    srcs = [
        "//:rust_toolchain/bin/rustc",
        "//:fuchsia_build_generated/foo",
    ],
)
""",
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [("build/bazel/update-rustc-third-party/BUILD.bazel", "error", 5)],
    )

def test_bazel_lint_subrepo_migration_bazel2gn_overwrites():
    # `//...` dep labels resolve BUILD.bazel against --fuchsia-dir (not --root),
    # while `:target` labels resolve against the same package under --root.
    res = testing.run(
        _subrepo_lint_check("bazel_migration_bazel2gn_overwrites", _BUILD_AND_BZL_FILES),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "bar/BUILD.bazel": """
fx_packaged_binary(
    name = "my_bin_packaged",
)
fx_packaged_binary(
    name = "local_bin_packaged",
)
cc_library(
    name = "uses_local",
    deps = [
        ":local_bin_packaged",  # @bazel2gn:path_overwrite::local_bin
    ],
)
""",
            "foo/BUILD.bazel": """
cc_library(
    name = "uses_deps",
    deps = [
        "//vendor/acme/bar:my_bin_packaged",  # @bazel2gn:path_overwrite://vendor/acme/bar:my_bin
        "//bar:my_bin_packaged",  # @bazel2gn:path_overwrite://bar:my_bin
    ],
)
""",
        },
    )

    # `//vendor/acme/bar:my_bin_packaged` and `:local_bin_packaged` resolve
    # to fx_packaged_binary() and are exempt; `//bar:my_bin_packaged` does not
    # exist at the Fuchsia workspace root and is flagged.
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [("foo/BUILD.bazel", "error", 6)],
    )

def test_bazel_lint_subrepo_package_default_visibility():
    # Inside vendor/acme, `//vendor/acme:__subpackages__` and
    # `//vendor:__subpackages__` are broad repo-wide visibility (error), while
    # `//vendor/acme:__pkg__`, `//vendor/acme/boards:__subpackages__`, and
    # narrower subtrees remain warnings.
    res = testing.run(
        _subrepo_lint_check("bazel_package_default_visibility", _BUILD_FILES),
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "broad_subrepo/BUILD.bazel": 'package(default_visibility = ["//vendor/acme:__subpackages__"])\n',
            "broad_canonical/BUILD.bazel": 'package(default_visibility = ["@@//vendor/acme:__subpackages__"])\n',
            "broad_ancestor/BUILD.bazel": 'package(default_visibility = ["//vendor:__subpackages__"])\n',
            "narrow_pkg/BUILD.bazel": 'package(default_visibility = ["//vendor/acme:__pkg__"])\n',
            "narrow_top_dir/BUILD.bazel": 'package(default_visibility = ["//vendor/acme/boards:__subpackages__"])\n',
            "narrow_subtree/BUILD.bazel": 'package(default_visibility = ["//vendor/acme/products/foo:__subpackages__"])\n',
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [
            ("broad_ancestor/BUILD.bazel", "error", 1),
            ("broad_canonical/BUILD.bazel", "error", 1),
            ("broad_subrepo/BUILD.bazel", "error", 1),
            ("narrow_pkg/BUILD.bazel", "warning", 1),
            ("narrow_subtree/BUILD.bazel", "warning", 1),
            ("narrow_top_dir/BUILD.bazel", "warning", 1),
        ],
    )

    # Inside vendor/google, `//vendor/google:__subpackages__` (which is in
    # ALLOWED_VENDOR_TARGET_VISIBILITY_LABELS) is still treated as broad
    # repo-wide visibility (error) rather than exempted.
    res = testing.run(
        _subrepo_lint_check("bazel_package_default_visibility", _BUILD_FILES),
        subdir = "vendor/google",
        vars = {"fuchsia_dir": "../.."},
        files = {
            "broad_subrepo/BUILD.bazel": 'package(default_visibility = ["//vendor/google:__subpackages__"])\n',
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in res.findings],
        [("broad_subrepo/BUILD.bazel", "error", 1)],
    )

def test_bazel_lint_framework_subrepo_enforcement():
    """Tests that subrepo_enforcement overrides enforcement only in subrepos."""
    check = _make_bazel_lint_check(
        _FRAMEWORK_TEST_CHECK_NAME,
        applies_to_globs = _ALL_BAZEL_FILES,
        enforcement = "all",
        subrepo_enforcement = "unchanged_lines_warning_only",
    )
    files = {
        _FRAMEWORK_TEST_CHECK_ALLOWLIST: _FRAMEWORK_TEST_EMPTY_ALLOWLIST,
        "deletion_only/BUILD.bazel": testing.file(
            content = _FRAMEWORK_TEST_VIOLATION,
            affected_lines = [],
        ),
        "partially_changed/BUILD.bazel": testing.file(
            content = """
x = "//:foo/bar"
y = "//:baz/qux"
""",
            affected_lines = [(3, 'y = "//:baz/qux"')],
        ),
        "untouched_all_mode/BUILD.bazel": testing.file(
            content = _FRAMEWORK_TEST_VIOLATION,
            action = "",
            affected_lines = [],
        ),
    }

    # Workspace root ignores subrepo_enforcement and keeps all findings as errors.
    root_res = testing.run(check, files = files)
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in root_res.findings],
        [
            ("deletion_only/BUILD.bazel", "error", 1),
            ("partially_changed/BUILD.bazel", "error", 2),
            ("partially_changed/BUILD.bazel", "error", 3),
            ("untouched_all_mode/BUILD.bazel", "error", 1),
        ],
    )

    # Sub-repository applies subrepo_enforcement = "unchanged_lines_warning_only":
    # unchanged lines and untouched files downgrade to warnings, while modified
    # violating lines stay errors.
    subrepo_res = testing.run(
        check,
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = files,
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in subrepo_res.findings],
        [
            ("deletion_only/BUILD.bazel", "warning", 1),
            ("partially_changed/BUILD.bazel", "warning", 2),
            ("partially_changed/BUILD.bazel", "error", 3),
            ("untouched_all_mode/BUILD.bazel", "warning", 1),
        ],
    )

def test_bazel_lint_framework_invalid_subrepo_enforcement():
    """Tests that invalid subrepo_enforcement values fail validation."""
    asserts.fails(
        lambda: _make_bazel_lint_check(
            _FRAMEWORK_TEST_CHECK_NAME,
            applies_to_globs = _ALL_BAZEL_FILES,
            subrepo_enforcement = "invalid_mode",
        ),
        "Unsupported subrepo_enforcement mode: invalid_mode",
    )

def test_bazel_lint_subrepo_no_sdk_references_in_platform_enforcement():
    """Tests bazel_no_sdk_references_in_platform enforces all on root and changed lines in subrepos."""
    files = {
        "partially_changed/BUILD.bazel": testing.file(
            content = """
cc_library(
    name = "lib",
    deps = [
        "@fuchsia_sdk//pkg/existing",
        "@fuchsia_sdk//pkg/added",
    ],
)
""",
            affected_lines = [(6, '        "@fuchsia_sdk//pkg/added",')],
        ),
        "untouched_all_mode/BUILD.bazel": testing.file(
            content = 'cc_library(name = "untouched", deps = ["@fuchsia_sdk//pkg/old"])\n',
            action = "",
            affected_lines = [],
        ),
    }

    root_res = testing.run(
        _bazel_no_sdk_references_in_platform,
        files = files | {
            "build/bazel/shac/allowlists/bazel_no_sdk_references_in_platform.json": _FRAMEWORK_TEST_EMPTY_ALLOWLIST,
        },
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in root_res.findings],
        [
            ("partially_changed/BUILD.bazel", "error", 5),
            ("partially_changed/BUILD.bazel", "error", 6),
            ("untouched_all_mode/BUILD.bazel", "error", 1),
        ],
    )

    subrepo_res = testing.run(
        _bazel_no_sdk_references_in_platform,
        subdir = "vendor/acme",
        vars = {"fuchsia_dir": "../.."},
        files = files,
    )
    asserts.eq(
        [(f.filepath, f.level, f.line) for f in subrepo_res.findings],
        [
            ("partially_changed/BUILD.bazel", "warning", 5),
            ("partially_changed/BUILD.bazel", "error", 6),
            ("untouched_all_mode/BUILD.bazel", "warning", 1),
        ],
    )
