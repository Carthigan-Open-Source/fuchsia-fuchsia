# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/dml.star."""

load("//scripts/shac/dml.star", "_dml_lint")

def _tool_paths(*names, built = True):
    # Lists each tool for every platform so the tests don't depend on the
    # host platform.
    tools = []
    files = {}
    for name in names:
        for os in ["linux", "mac"]:
            for cpu in ["x64", "arm64"]:
                path = "host_%s/%s" % (cpu, name)
                tools.append({
                    "label": "//src/devices/tools/dmlc:bin(//build/toolchain:host_%s)" % cpu,
                    "name": name,
                    "os": os,
                    "cpu": cpu,
                    "path": path,
                })
                if built:
                    files["out/default/" + path] = testing.file(affected = False)
    files["out/default/tool_paths.json"] = testing.file(content = json.encode(tools), affected = False)
    return files

def _run_dml_lint(files, findings = (), retcode = 0):
    def _handler(cmd):
        for i in range(len(cmd) - 1):
            if cmd[i] == "--output":
                testing.write_file(cmd[i + 1], json.encode(findings))
                break
        return testing.exec_result(retcode = retcode)

    return testing.run(
        _dml_lint,
        files = _tool_paths("dmlc") | files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [testing.any_args, "lint", "--format", "json", "--output", testing.any_args],
                handler = _handler,
            ),
        ],
    )

def test_dml_lint_clean():
    res = _run_dml_lint(
        files = {
            "meta/good.dml": '{ name: "good" }\n',
            "README.md": "",
        },
        findings = [],
        retcode = 0,
    )
    asserts.eq(res.findings, ())

def test_dml_lint_error_finding():
    res = _run_dml_lint(
        files = {
            "meta/bad.dml": '{\n    name: "bad",\n    program: {},\n}\n',
        },
        findings = [
            {
                "filepath": "meta/bad.dml",
                "rule": "empty-program",
                "level": "error",
                "message": "Empty 'program: {}' block is redundant and can be removed.",
                "line": 3,
                "col": 5,
                "end_line": 3,
                "end_col": 16,
            },
        ],
        retcode = 1,
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "error",
            message = "Empty 'program: {}' block is redundant and can be removed. [empty-program]",
            filepath = "meta/bad.dml",
            line = 3,
            col = 5,
            end_line = 3,
            end_col = 16,
        ),
    ))

def test_dml_lint_warning_finding():
    res = _run_dml_lint(
        files = {
            "meta/warn.dml": '{\n    name: "warn",\n    include_inspect: true,\n}\n',
        },
        findings = [
            {
                "filepath": "meta/warn.dml",
                "rule": "redundant-defaults-misc",
                "level": "warning",
                "message": "Redundant 'include_inspect: true'; 'inspect/client.shard.cml' is included by default.",
                "line": 3,
                "col": 5,
                "end_line": 3,
                "end_col": 26,
            },
        ],
        retcode = 0,
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = "Redundant 'include_inspect: true'; 'inspect/client.shard.cml' is included by default. [redundant-defaults-misc]",
            filepath = "meta/warn.dml",
            line = 3,
            col = 5,
            end_line = 3,
            end_col = 26,
        ),
    ))

def test_dml_lint_unchanged_lines_downgraded_to_warning():
    res = _run_dml_lint(
        files = {
            "meta/partial.dml": testing.file(
                content = '{\n    name: "partial",\n    program: {},\n    bind: {},\n}\n',
                action = "M",
                affected_lines = [(4, "    bind: {},")],
            ),
            "meta/untouched.dml": testing.file(
                content = '{\n    name: "untouched",\n    program: {},\n}\n',
                action = "",
            ),
            "meta/deletion_only.dml": testing.file(
                content = '{\n    name: "deletion_only",\n    program: {},\n}\n',
                action = "M",
                affected_lines = [],
            ),
        },
        findings = [
            # Unchanged line in modified file: downgraded to warning.
            {
                "filepath": "meta/partial.dml",
                "rule": "empty-program",
                "level": "error",
                "message": "Unchanged line error.",
                "line": 3,
                "col": 5,
                "end_line": 3,
                "end_col": 16,
            },
            # Changed line in modified file: stays error.
            {
                "filepath": "meta/partial.dml",
                "rule": "empty-bind",
                "level": "error",
                "message": "Changed line error.",
                "line": 4,
                "col": 5,
                "end_line": 4,
                "end_col": 13,
            },
            # Multi-line span overlapping changed line 4: stays error.
            {
                "filepath": "meta/partial.dml",
                "rule": "multiline-overlap",
                "level": "error",
                "message": "Overlapping multiline error.",
                "line": 3,
                "col": 5,
                "end_line": 4,
                "end_col": 13,
            },
            # Multi-line span on unchanged lines 1-2: downgraded to warning.
            {
                "filepath": "meta/partial.dml",
                "rule": "multiline-unchanged",
                "level": "error",
                "message": "Unchanged multiline error.",
                "line": 1,
                "col": 1,
                "end_line": 2,
                "end_col": 21,
            },
            # Warning on changed line: stays warning.
            {
                "filepath": "meta/partial.dml",
                "rule": "warn-rule",
                "level": "warning",
                "message": "Changed line warning.",
                "line": 4,
                "col": 5,
                "end_line": 4,
                "end_col": 13,
            },
            # Line-level error on untouched file (`shac check --all`): downgraded to warning.
            {
                "filepath": "meta/untouched.dml",
                "rule": "empty-program",
                "level": "error",
                "message": "Untouched file line error.",
                "line": 3,
                "col": 5,
                "end_line": 3,
                "end_col": 16,
            },
            # File-level error on untouched file (`action == ""`): downgraded to warning.
            {
                "filepath": "meta/untouched.dml",
                "rule": "file-level-rule",
                "level": "error",
                "message": "Untouched file-level error.",
            },
            # File-level error on modified file with only deletions (`action == "M"`): stays error.
            {
                "filepath": "meta/deletion_only.dml",
                "rule": "file-level-rule",
                "level": "error",
                "message": "Modified file-level error.",
            },
            # Line-level error on deletion-only modified file: downgraded to warning.
            {
                "filepath": "meta/deletion_only.dml",
                "rule": "empty-program",
                "level": "error",
                "message": "Deletion-only unchanged line error.",
                "line": 3,
                "col": 5,
                "end_line": 3,
                "end_col": 16,
            },
        ],
        retcode = 1,
    )
    asserts.eq(res.findings, (
        testing.finding(
            level = "warning",
            message = "Unchanged line error. [empty-program]",
            filepath = "meta/partial.dml",
            line = 3,
            col = 5,
            end_line = 3,
            end_col = 16,
        ),
        testing.finding(
            level = "error",
            message = "Changed line error. [empty-bind]",
            filepath = "meta/partial.dml",
            line = 4,
            col = 5,
            end_line = 4,
            end_col = 13,
        ),
        testing.finding(
            level = "error",
            message = "Overlapping multiline error. [multiline-overlap]",
            filepath = "meta/partial.dml",
            line = 3,
            col = 5,
            end_line = 4,
            end_col = 13,
        ),
        testing.finding(
            level = "warning",
            message = "Unchanged multiline error. [multiline-unchanged]",
            filepath = "meta/partial.dml",
            line = 1,
            col = 1,
            end_line = 2,
            end_col = 21,
        ),
        testing.finding(
            level = "warning",
            message = "Changed line warning. [warn-rule]",
            filepath = "meta/partial.dml",
            line = 4,
            col = 5,
            end_line = 4,
            end_col = 13,
        ),
        testing.finding(
            level = "warning",
            message = "Untouched file line error. [empty-program]",
            filepath = "meta/untouched.dml",
            line = 3,
            col = 5,
            end_line = 3,
            end_col = 16,
        ),
        testing.finding(
            level = "warning",
            message = "Untouched file-level error. [file-level-rule]",
            filepath = "meta/untouched.dml",
        ),
        testing.finding(
            level = "error",
            message = "Modified file-level error. [file-level-rule]",
            filepath = "meta/deletion_only.dml",
        ),
        testing.finding(
            level = "warning",
            message = "Deletion-only unchanged line error. [empty-program]",
            filepath = "meta/deletion_only.dml",
            line = 3,
            col = 5,
            end_line = 3,
            end_col = 16,
        ),
    ))

def test_dml_lint_no_dml_files():
    # No exec_mocks: fails if dmlc is invoked.
    res = testing.run(
        _dml_lint,
        files = _tool_paths("dmlc", built = False) | {
            "README.md": "",
        },
    )
    asserts.eq(res.findings, ())

def test_dml_lint_unbuilt_tool():
    asserts.fails(
        lambda: testing.run(
            _dml_lint,
            files = _tool_paths("dmlc", built = False) | {
                "meta/foo.dml": '{ name: "foo" }\n',
            },
        ),
        "Tool 'dmlc' has not been built yet.",
    )

def test_dml_lint_missing_tool():
    asserts.fails(
        lambda: testing.run(
            _dml_lint,
            files = _tool_paths("not-dmlc") | {
                "meta/foo.dml": '{ name: "foo" }\n',
            },
        ),
        "no such tool in tool_paths.json: dmlc",
    )
