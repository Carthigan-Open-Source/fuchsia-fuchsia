# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/rust.star."""

load("//scripts/shac/rust.star", "_clippy")

def _clippy_tool_files():
    tools = []
    files = {}
    for os in ["linux", "mac"]:
        for cpu in ["x64", "arm64"]:
            path = "host_%s/clippy-reporter" % cpu
            tools.append({
                "label": "//tools/staticanalysis/clippy-reporter:clippy-reporter",
                "name": "clippy-reporter",
                "os": os,
                "cpu": cpu,
                "path": path,
            })
            files["out/default/" + path] = testing.file(affected = False)
    files["out/default/tool_paths.json"] = testing.file(
        content = json.encode(tools),
        affected = False,
    )
    return files

def _run_clippy(files, findings = ()):
    return testing.run(
        _clippy,
        files = _clippy_tool_files() | files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    "-checkout-dir",
                    testing.root,
                    "-build-dir",
                    testing.root + "/out/default",
                    "-files-json",
                    testing.any_args,
                ],
                stdout = json.encode(findings),
            ),
        ],
    )

def test_clippy_no_rust_files():
    # No exec_mocks: fails if clippy-reporter is invoked.
    res = testing.run(
        _clippy,
        files = _clippy_tool_files() | {
            "README.md": "# Title\n",
        },
    )
    asserts.eq(res.findings, ())

def test_clippy_single_edit_outside_primary_span():
    res = _run_clippy(
        files = {
            "src/foo.rs": "pub fn f(mut a: i32) -> i32 {\n    a\n}\n",
        },
        findings = [
            {
                "category": "Clippy/warning/unused_mut",
                "message": "variable does not need to be mutable\n\nhelp: remove this `mut`",
                "path": "src/foo.rs",
                "line": 1,
                "end_line": 1,
                "col": 14,
                "end_col": 15,
                "replacements": None,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 1,
                        "col": 10,
                        "end_col": 14,
                        "replacement": "",
                    },
                ],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "variable does not need to be mutable\n\nhelp: remove this `mut`",
                filepath = "src/foo.rs",
                line = 1,
                end_line = 1,
                col = 14,
                end_col = 15,
                edits = (
                    shac.edit("", line = 1, end_line = 1, col = 10, end_col = 14),
                ),
            ),
        ),
    )
    asserts.eq(res.files["src/foo.rs"], "pub fn f(a: i32) -> i32 {\n    a\n}\n")

def test_clippy_multi_edit_same_line_insertion_and_deletion():
    res = _run_clippy(
        files = {
            "src/foo.rs": 'pub fn f(s: &str) -> String {\n    format!("{}", s)\n}\n',
        },
        findings = [
            {
                "category": "Clippy/warning/uninlined_format_args",
                "message": "variables can be used directly in the `format!` string",
                "path": "src/foo.rs",
                "line": 2,
                "end_line": 2,
                "col": 5,
                "end_col": 21,
                "replacements": None,
                "edits": [
                    {
                        "line": 2,
                        "end_line": 2,
                        "col": 15,
                        "end_col": 15,
                        "replacement": "s",
                    },
                    {
                        "line": 2,
                        "end_line": 2,
                        "col": 17,
                        "end_col": 20,
                        "replacement": "",
                    },
                ],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "variables can be used directly in the `format!` string",
                filepath = "src/foo.rs",
                line = 2,
                end_line = 2,
                col = 5,
                end_col = 21,
                edits = (
                    shac.edit("s", line = 2, end_line = 2, col = 15, end_col = 15),
                    shac.edit("", line = 2, end_line = 2, col = 17, end_col = 20),
                ),
            ),
        ),
    )
    asserts.eq(res.files["src/foo.rs"], 'pub fn f(s: &str) -> String {\n    format!("{s}")\n}\n')

def test_clippy_multi_edit_multiline():
    src = "\n".join([
        "pub fn f(a: bool, b: bool) -> i32 {",
        "    if a {",
        "        if b {",
        "            return 1;",
        "        }",
        "    }",
        "    0",
        "}",
        "",
    ])
    res = _run_clippy(
        files = {"src/foo.rs": src},
        findings = [
            {
                "category": "Clippy/warning/collapsible_if",
                "message": "this `if` statement can be collapsed\n\nhelp: collapse nested if block",
                "path": "src/foo.rs",
                "line": 2,
                "end_line": 6,
                "col": 5,
                "end_col": 6,
                "replacements": None,
                "edits": [
                    {"line": 2, "end_line": 2, "col": 9, "end_col": 11, "replacement": ""},
                    {"line": 3, "end_line": 3, "col": 9, "end_col": 11, "replacement": "&&"},
                    {"line": 5, "end_line": 6, "col": 10, "end_col": 6, "replacement": ""},
                ],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "this `if` statement can be collapsed\n\nhelp: collapse nested if block",
                filepath = "src/foo.rs",
                line = 2,
                end_line = 6,
                col = 5,
                end_col = 6,
                edits = (
                    shac.edit("", line = 2, end_line = 2, col = 9, end_col = 11),
                    shac.edit("&&", line = 3, end_line = 3, col = 9, end_col = 11),
                    shac.edit("", line = 5, end_line = 6, col = 10, end_col = 6),
                ),
            ),
        ),
    )
    asserts.eq(
        res.files["src/foo.rs"],
        "\n".join([
            "pub fn f(a: bool, b: bool) -> i32 {",
            "    if a",
            "        && b {",
            "            return 1;",
            "        }",
            "    0",
            "}",
            "",
        ]),
    )

def test_clippy_multiple_alternative_replacements():
    src = "pub fn f(p: &String) {\n    let _ = &*p;\n}\n"
    res = _run_clippy(
        files = {"src/foo.rs": src},
        findings = [
            {
                "category": "Clippy/warning/borrow_deref_ref",
                "message": "deref on an immutable reference",
                "path": "src/foo.rs",
                "line": 2,
                "end_line": 2,
                "col": 13,
                "end_col": 16,
                "replacements": ["p", "&**p"],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "deref on an immutable reference",
                filepath = "src/foo.rs",
                line = 2,
                end_line = 2,
                col = 13,
                end_col = 16,
                replacements = ("p", "&**p"),
            ),
        ),
    )

    # Multiple alternative replacements are not auto-applied.
    asserts.eq(res.files["src/foo.rs"], src)

def test_clippy_finding_without_edits_or_replacements():
    src = "pub fn f() {}\n"
    res = _run_clippy(
        files = {"src/foo.rs": src},
        findings = [
            {
                "category": "Clippy/warning/some_lint",
                "message": "something is wrong",
                "path": "src/foo.rs",
                "line": 1,
                "end_line": 1,
                "col": 1,
                "end_col": 7,
                "replacements": None,
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "something is wrong",
                filepath = "src/foo.rs",
                line = 1,
                end_line = 1,
                col = 1,
                end_col = 7,
            ),
        ),
    )
    asserts.eq(res.files["src/foo.rs"], src)

def test_clippy_zero_width_and_invalid_primary_span():
    res = _run_clippy(
        files = {
            "src/foo.rs": "let x = 1;\nlet y = 2;\n",
        },
        findings = [
            {
                "category": "Clippy/warning/zero_width",
                "message": "zero-width primary span",
                "path": "src/foo.rs",
                "line": 1,
                "end_line": 1,
                "col": 5,
                "end_col": 5,
                "replacements": None,
            },
            {
                "category": "Clippy/warning/bad_cols",
                "message": "reversed primary span columns",
                "path": "src/foo.rs",
                "line": 2,
                "end_line": 2,
                "col": 10,
                "end_col": 5,
                "replacements": None,
                "edits": [
                    {
                        "line": 2,
                        "end_line": 2,
                        "col": 9,
                        "end_col": 10,
                        "replacement": "3",
                    },
                ],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "zero-width primary span",
                filepath = "src/foo.rs",
                line = 1,
                end_line = 1,
                col = 5,
                end_col = 5,
            ),
            testing.finding(
                level = "warning",
                message = "reversed primary span columns",
                filepath = "src/foo.rs",
                line = 2,
                end_line = 2,
                col = 10,
                edits = (
                    shac.edit("3", line = 2, end_line = 2, col = 9, end_col = 10),
                ),
            ),
        ),
    )
    asserts.eq(res.files["src/foo.rs"], "let x = 1;\nlet y = 3;\n")

def test_clippy_multibyte_utf8_byte_offsets():
    res = _run_clippy(
        files = {
            "src/foo.rs": 'let _y = "🚨"; let _z = 1u32 as u32;\n',
        },
        findings = [
            {
                "category": "Clippy/warning/unnecessary_cast",
                "message": "casting integer literal to `u32` is unnecessary\n\nhelp: try: `1_u32`",
                "path": "src/foo.rs",
                "line": 1,
                "end_line": 1,
                "col": 27,
                "end_col": 38,
                "replacements": None,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 1,
                        "col": 27,
                        "end_col": 38,
                        "replacement": "1_u32",
                    },
                ],
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "casting integer literal to `u32` is unnecessary\n\nhelp: try: `1_u32`",
                filepath = "src/foo.rs",
                line = 1,
                end_line = 1,
                col = 27,
                end_col = 38,
                edits = (
                    shac.edit("1_u32", line = 1, end_line = 1, col = 27, end_col = 38),
                ),
            ),
        ),
    )
    asserts.eq(res.files["src/foo.rs"], 'let _y = "🚨"; let _z = 1_u32;\n')
