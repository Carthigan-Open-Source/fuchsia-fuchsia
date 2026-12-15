# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/cpp.star."""

load("//scripts/shac/cpp.star", "_clang_tidy")

_VARS = {
    "fuchsia_dir": ".",
    "fuchsia_build_dir": "out/default",
}

def _run_clang_tidy(files, expected_files, diagnostics, vars = _VARS):
    return testing.run(
        _clang_tidy,
        vars = vars,
        files = files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    testing.root + "/scripts/shac/clang_tidy.py",
                    "--clang-tidy",
                    testing.any_args,
                    "--build-dir",
                    testing.root + "/out/default",
                    "--root",
                    testing.root,
                ] + expected_files,
                stdout = json.encode(diagnostics),
            ),
        ],
    )

def test_clang_tidy_filters_to_changed_lines():
    """Only line-anchored findings on changed lines are emitted in git-diff mode."""
    res = _run_clang_tidy(
        files = {
            "src/foo/modified.cc": testing.file(
                content = "int* a = 0;\nint* b = 0;\nint* c = 0;\n",
                action = "M",
                affected_lines = [(2, "int* b = 0;")],
            ),
            "src/foo/added.cc": testing.file(
                content = "int* x = 0;\n",
                action = "A",
            ),
        },
        expected_files = ["src/foo/added.cc", "src/foo/modified.cc"],
        diagnostics = [
            {
                "filepath": "src/foo/modified.cc",
                "line": 1,
                "col": 10,
                "message": "use nullptr [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/modified.cc",
                "line": 2,
                "col": 10,
                "end_line": 2,
                "end_col": 11,
                "replacements": ["nullptr"],
                "message": "use nullptr [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/modified.cc",
                "line": 3,
                "col": 10,
                "end_line": 3,
                "end_col": 11,
                "message": "use nullptr [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/added.cc",
                "line": 1,
                "col": 10,
                "end_line": 1,
                "end_col": 11,
                "message": "use nullptr [modernize-use-nullptr]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "use nullptr [modernize-use-nullptr]",
                filepath = "src/foo/modified.cc",
                line = 2,
                col = 10,
                end_line = 2,
                end_col = 11,
                replacements = ("nullptr",),
            ),
            testing.finding(
                level = "warning",
                message = "use nullptr [modernize-use-nullptr]",
                filepath = "src/foo/added.cc",
                line = 1,
                col = 10,
                end_line = 1,
                end_col = 11,
            ),
        ),
    )

def test_clang_tidy_modified_header_filters_to_changed_lines():
    """Modified headers filter findings to changed lines and ignore untouched companions."""
    res = _run_clang_tidy(
        files = {
            "src/foo/bar.h": testing.file(
                content = "#pragma once\nint* old_ptr = 0;\nint* new_ptr = 0;\n",
                action = "M",
                affected_lines = [(3, "int* new_ptr = 0;")],
            ),
            # Simulates `--all` where an untouched companion TU is also returned
            # by affected_files() with an empty action.
            "src/foo/bar.cc": testing.file(
                content = '#include "src/foo/bar.h"\n',
                action = "",
            ),
        },
        expected_files = ["src/foo/bar.h"],
        diagnostics = [
            {
                "filepath": "src/foo/bar.h",
                "line": 2,
                "col": 16,
                "message": "pre-existing header warning [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/bar.h",
                "line": 3,
                "col": 16,
                "message": "new header warning [modernize-use-nullptr]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "new header warning [modernize-use-nullptr]",
                filepath = "src/foo/bar.h",
                line = 3,
                col = 16,
            ),
        ),
    )

def test_clang_tidy_explicit_unmodified_files_emit_all_findings():
    """Explicit unmodified files (`action == ""`) emit all findings without diff filtering."""
    res = _run_clang_tidy(
        files = {
            "src/foo/bar.cc": testing.file(
                content = "int* a = 0;\nint* b = 0;\n",
                action = "",
            ),
            "src/foo/bar.h": testing.file(
                content = "int* h = 0;\n",
                action = "",
            ),
        },
        expected_files = ["src/foo/bar.cc", "src/foo/bar.h"],
        diagnostics = [
            {
                "filepath": "src/foo/bar.cc",
                "line": 1,
                "col": 10,
                "message": "cc warning 1 [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/bar.cc",
                "line": 2,
                "col": 10,
                "message": "cc warning 2 [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/bar.h",
                "line": 1,
                "col": 10,
                "message": "header warning [modernize-use-nullptr]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "cc warning 1 [modernize-use-nullptr]",
                filepath = "src/foo/bar.cc",
                line = 1,
                col = 10,
            ),
            testing.finding(
                level = "warning",
                message = "cc warning 2 [modernize-use-nullptr]",
                filepath = "src/foo/bar.cc",
                line = 2,
                col = 10,
            ),
            testing.finding(
                level = "warning",
                message = "header warning [modernize-use-nullptr]",
                filepath = "src/foo/bar.h",
                line = 1,
                col = 10,
            ),
        ),
    )

def test_clang_tidy_file_level_finding_always_emitted():
    """File-level findings without a line number are emitted even on deletion-only edits."""
    res = _run_clang_tidy(
        files = {
            "src/foo/modified.cc": testing.file(
                content = "int x = 1;\nint y = 2;\n",
                action = "M",
                affected_lines = [(2, "int y = 2;")],
            ),
            "src/foo/deletion_only.cc": testing.file(
                content = "int* old = 0;\n",
                action = "M",
                affected_lines = [],
            ),
        },
        expected_files = ["src/foo/deletion_only.cc", "src/foo/modified.cc"],
        diagnostics = [
            {
                "filepath": "src/foo/modified.cc",
                "message": "file-level warning on modified [misc-file-check]",
            },
            {
                "filepath": "src/foo/deletion_only.cc",
                "message": "file-level warning on deletion-only [misc-file-check]",
            },
            {
                "filepath": "src/foo/deletion_only.cc",
                "line": 1,
                "col": 12,
                "message": "unchanged line warning [modernize-use-nullptr]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "file-level warning on modified [misc-file-check]",
                filepath = "src/foo/modified.cc",
            ),
            testing.finding(
                level = "warning",
                message = "file-level warning on deletion-only [misc-file-check]",
                filepath = "src/foo/deletion_only.cc",
            ),
        ),
    )

def test_clang_tidy_all_mode_modified_file_emits_all_lines():
    """When affected_lines() spans the whole file (e.g. `--all`), all lines emit."""
    res = _run_clang_tidy(
        files = {
            # Omitting `affected_lines` makes `meta.affected_lines()` return all
            # lines of the file, matching `shac check --all <modified.cc>`.
            "src/foo/modified.cc": testing.file(
                content = "int* a = 0;\nint* b = 0;\n",
                action = "M",
            ),
        },
        expected_files = ["src/foo/modified.cc"],
        diagnostics = [
            {
                "filepath": "src/foo/modified.cc",
                "line": 1,
                "col": 10,
                "message": "pre-existing warning [modernize-use-nullptr]",
            },
            {
                "filepath": "src/foo/modified.cc",
                "line": 2,
                "col": 10,
                "message": "new warning [modernize-use-nullptr]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "pre-existing warning [modernize-use-nullptr]",
                filepath = "src/foo/modified.cc",
                line = 1,
                col = 10,
            ),
            testing.finding(
                level = "warning",
                message = "new warning [modernize-use-nullptr]",
                filepath = "src/foo/modified.cc",
                line = 2,
                col = 10,
            ),
        ),
    )

def test_clang_tidy_skips_when_irrelevant_or_missing_build_dir():
    """Non-C++ files and missing fuchsia_build_dir skip clang-tidy execution."""

    # No exec_mocks: fails if clang_tidy.py is invoked.
    res_non_cpp = testing.run(
        _clang_tidy,
        vars = _VARS,
        files = {"README.md": "hello\n"},
    )
    asserts.eq(res_non_cpp.findings, ())

    res_no_build_dir = testing.run(
        _clang_tidy,
        vars = {"fuchsia_dir": ".", "fuchsia_build_dir": ""},
        files = {"src/foo/bar.cc": testing.file("int* a = 0;\n", action = "M")},
    )
    asserts.eq(res_no_build_dir.findings, ())

def test_clang_tidy_multiline_span_filtering():
    """Multi-line spans emit iff any covered line is affected, excluding end_col == 1."""
    res = _run_clang_tidy(
        files = {
            "src/foo/bar.cc": testing.file(
                content = "line1\nline2\nline3\n",
                action = "M",
                affected_lines = [(2, "line2")],
            ),
        },
        expected_files = ["src/foo/bar.cc"],
        diagnostics = [
            # Half-open span ending at col 1 of line 2 only covers line 1.
            {
                "filepath": "src/foo/bar.cc",
                "line": 1,
                "col": 1,
                "end_line": 2,
                "end_col": 1,
                "message": "only covers line 1 [misc-line1]",
            },
            # Span ending at col 4 of line 2 overlaps affected line 2.
            {
                "filepath": "src/foo/bar.cc",
                "line": 1,
                "col": 1,
                "end_line": 2,
                "end_col": 4,
                "message": "covers line 1 and 2 [misc-line12]",
            },
        ],
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "covers line 1 and 2 [misc-line12]",
                filepath = "src/foo/bar.cc",
                line = 1,
                col = 1,
                end_line = 2,
                end_col = 4,
            ),
        ),
    )
