# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/starlark.star."""

load("//scripts/shac/starlark.star", "_buildifier_lint")

def _warning(
        category,
        message,
        line = 1,
        col = 1,
        end_line = None,
        end_col = 10,
        actionable = True):
    entry = {
        "category": category,
        "message": message,
        "start": {"line": line, "column": col},
        "end": {"line": line if end_line == None else end_line, "column": end_col},
    }
    if actionable != None:
        entry["actionable"] = actionable
    return entry

def _run_lint(files, buildifier_files, retcode = 4):
    return testing.run(
        _buildifier_lint,
        files = files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    "-lint=warn",
                    "-format=json",
                    "-mode=check",
                    testing.any_args,
                ],
                retcode = retcode,
                stdout = json.encode({"files": buildifier_files}),
            ),
        ],
    )

def test_buildifier_lint_other_paths():
    filepath = "build/bazel/foo.bzl"
    res = _run_lint(
        files = {filepath: ""},
        buildifier_files = [{
            "filename": filepath,
            "warnings": [
                _warning("load", "unused load", line = 2, col = 1, end_line = 2, end_col = 20),
                _warning("module-docstring", "no module docstring", line = 1, col = 1, end_line = 1, end_col = 1),
                _warning("function-docstring-args", "undocumented arg", line = 5, col = 5, end_line = 5, end_col = 12),
                _warning("make-location", "deprecated location", line = 8, col = 10, end_line = 8, end_col = 25),
                _warning("unused-variable", "unused var", line = 10, col = 5, end_line = 10, end_col = 8),
            ],
        }],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            filepath = filepath,
            message = "unused load",
            line = 2,
            col = 1,
            end_line = 2,
            end_col = 20,
        ),
        testing.finding(
            level = "notice",
            filepath = filepath,
            message = "no module docstring",
            line = 1,
            col = 1,
            end_line = 1,
            end_col = 1,
        ),
        testing.finding(
            level = "notice",
            filepath = filepath,
            message = "undocumented arg",
            line = 5,
            col = 5,
            end_line = 5,
            end_col = 12,
        ),
        testing.finding(
            level = "warning",
            filepath = filepath,
            message = "deprecated location",
            line = 8,
            col = 10,
            end_line = 8,
            end_col = 25,
        ),
        testing.finding(
            level = "warning",
            filepath = filepath,
            message = "unused var",
            line = 10,
            col = 5,
            end_line = 10,
            end_col = 8,
        ),
    ))

def test_buildifier_lint_bazel_sdk_actionable_errors():
    bzl_path = "build/bazel_sdk/bazel_rules_fuchsia/foo.bzl"
    build_path = "build/bazel_sdk/tests/BUILD.bazel"
    res = _run_lint(
        files = {
            bzl_path: "",
            build_path: "",
        },
        buildifier_files = [
            {
                "filename": bzl_path,
                "warnings": [
                    _warning("make-location", "deprecated location", line = 12, col = 5, end_line = 12, end_col = 30),
                    # Omitting "actionable" defaults to True.
                    _warning("return-value", "missing return", line = 20, col = 1, end_line = 22, end_col = 10, actionable = None),
                    _warning("module-docstring", "no module docstring", line = 1, col = 1, end_line = 1, end_col = 1),
                    _warning("function-docstring", "no function docstring", line = 15, col = 1, end_line = 15, end_col = 10),
                ],
            },
            {
                "filename": build_path,
                "warnings": [
                    _warning("native-cc-library", "load cc_library", line = 4, col = 1, end_line = 4, end_col = 15),
                ],
            },
        ],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            filepath = bzl_path,
            message = "deprecated location",
            line = 12,
            col = 5,
            end_line = 12,
            end_col = 30,
        ),
        testing.finding(
            level = "error",
            filepath = bzl_path,
            message = "missing return",
            line = 20,
            col = 1,
            end_line = 22,
            end_col = 10,
        ),
        testing.finding(
            level = "error",
            filepath = bzl_path,
            message = "no module docstring",
            line = 1,
            col = 1,
            end_line = 1,
            end_col = 1,
        ),
        testing.finding(
            level = "error",
            filepath = bzl_path,
            message = "no function docstring",
            line = 15,
            col = 1,
            end_line = 15,
            end_col = 10,
        ),
        testing.finding(
            level = "error",
            filepath = build_path,
            message = "load cc_library",
            line = 4,
            col = 1,
            end_line = 4,
            end_col = 15,
        ),
    ))

def test_buildifier_lint_bazel_sdk_non_actionable():
    filepath = "build/bazel_sdk/bazel_rules_fuchsia/foo.bzl"
    res = _run_lint(
        files = {filepath: ""},
        buildifier_files = [{
            "filename": filepath,
            "warnings": [
                _warning("make-location", "non-actionable warning", line = 3, actionable = False),
                _warning("function-docstring", "non-actionable docstring", line = 6, actionable = False),
                _warning("load", "unused load", line = 1, actionable = False),
            ],
        }],
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            filepath = filepath,
            message = "non-actionable warning",
            line = 3,
            col = 1,
            end_line = 3,
            end_col = 10,
        ),
        testing.finding(
            level = "notice",
            filepath = filepath,
            message = "non-actionable docstring",
            line = 6,
            col = 1,
            end_line = 6,
            end_col = 10,
        ),
        testing.finding(
            level = "error",
            filepath = filepath,
            message = "unused load",
            line = 1,
            col = 1,
            end_line = 1,
            end_col = 10,
        ),
    ))

def test_buildifier_lint_ignored_files_skip_exec():
    # No exec mocks, so this fails if buildifier is invoked.
    res = testing.run(
        _buildifier_lint,
        files = {
            "third_party/foo/BUILD.bazel": "",
            "README.md": "",
        },
    )
    asserts.eq(res.findings, ())

def test_buildifier_lint_empty_output():
    res = testing.run(
        _buildifier_lint,
        files = {"build/bazel_sdk/foo.bzl": ""},
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    "-lint=warn",
                    "-format=json",
                    "-mode=check",
                    testing.any_args,
                ],
                retcode = 0,
                stdout = "",
            ),
        ],
    )
    asserts.eq(res.findings, ())
