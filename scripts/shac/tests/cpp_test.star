# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for the checks in //scripts/shac/cpp.star."""

load("//scripts/shac/common.star", "FORMATTER_MSG")
load("//scripts/shac/cpp.star", "_clang_tidy", "_cpp_angled_root_includes", "_header_guards")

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
                "edits": [
                    {
                        "line": 2,
                        "col": 10,
                        "end_line": 2,
                        "end_col": 11,
                        "replacement": "nullptr",
                    },
                ],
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
                edits = (
                    shac.edit(
                        "nullptr",
                        line = 2,
                        col = 10,
                        end_line = 2,
                        end_col = 11,
                    ),
                ),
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
    asserts.eq(
        res.files["src/foo/modified.cc"],
        "int* a = 0;\nint* b = nullptr;\nint* c = 0;\n",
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

def test_clang_tidy_multi_edit_distant_fixit():
    """Distant multi-edit FixIts apply atomically while filtering on the diagnostic line."""
    content = (
        "#include <string>\n" +
        "// pad\n" +
        "// pad\n" +
        "// pad\n" +
        "// pad\n" +
        "Foo(const std::string& s);\n"
    )
    diagnostics = [
        {
            "filepath": "src/foo/bar.cc",
            "line": 6,
            "col": 5,
            "end_line": 6,
            "end_col": 23,
            "message": "pass by value [modernize-pass-by-value]",
            "edits": [
                {
                    "line": 2,
                    "col": 1,
                    "end_line": 2,
                    "end_col": 1,
                    "replacement": "#include <utility>\n",
                },
                {
                    "line": 6,
                    "col": 5,
                    "end_line": 6,
                    "end_col": 23,
                    "replacement": "std::string",
                },
            ],
        },
    ]

    res = _run_clang_tidy(
        files = {
            "src/foo/bar.cc": testing.file(
                content = content,
                action = "M",
                affected_lines = [(6, "Foo(const std::string& s);")],
            ),
        },
        expected_files = ["src/foo/bar.cc"],
        diagnostics = diagnostics,
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "pass by value [modernize-pass-by-value]",
                filepath = "src/foo/bar.cc",
                line = 6,
                col = 5,
                end_line = 6,
                end_col = 23,
                edits = (
                    shac.edit(
                        "#include <utility>\n",
                        line = 2,
                        col = 1,
                        end_line = 2,
                        end_col = 1,
                    ),
                    shac.edit(
                        "std::string",
                        line = 6,
                        col = 5,
                        end_line = 6,
                        end_col = 23,
                    ),
                ),
            ),
        ),
    )
    asserts.eq(
        res.files["src/foo/bar.cc"],
        "#include <string>\n" +
        "#include <utility>\n" +
        "// pad\n" +
        "// pad\n" +
        "// pad\n" +
        "// pad\n" +
        "Foo(std::string s);\n",
    )

    # When only the distant edit line is affected (not the diagnostic line), the
    # finding is filtered out and no edits are applied.
    res_unaffected = _run_clang_tidy(
        files = {
            "src/foo/bar.cc": testing.file(
                content = content,
                action = "M",
                affected_lines = [(2, "// pad")],
            ),
        },
        expected_files = ["src/foo/bar.cc"],
        diagnostics = diagnostics,
    )
    asserts.eq(res_unaffected.findings, ())
    asserts.eq(res_unaffected.files["src/foo/bar.cc"], content)

def test_clang_tidy_adjacent_line_fixit_and_affected_line_filtering():
    """FixIts on another line emit iff the diagnostic line is affected."""
    content = "  virtual void Foo(\n      int x);\n"
    diagnostics = [
        {
            "filepath": "src/foo/bar.h",
            "line": 1,
            "col": 16,
            "end_line": 1,
            "end_col": 17,
            "message": "prefer using 'override' [modernize-use-override]",
            "edits": [
                {
                    "line": 2,
                    "col": 13,
                    "end_line": 2,
                    "end_col": 13,
                    "replacement": " override",
                },
            ],
        },
    ]

    # Diagnostic line 1 is affected: finding emits and line 2 edit applies.
    res = _run_clang_tidy(
        files = {
            "src/foo/bar.h": testing.file(
                content = content,
                action = "M",
                affected_lines = [(1, "  virtual void Foo(")],
            ),
        },
        expected_files = ["src/foo/bar.h"],
        diagnostics = diagnostics,
    )
    asserts.eq(
        res.findings,
        (
            testing.finding(
                level = "warning",
                message = "prefer using 'override' [modernize-use-override]",
                filepath = "src/foo/bar.h",
                line = 1,
                col = 16,
                end_line = 1,
                end_col = 17,
                edits = (
                    shac.edit(
                        " override",
                        line = 2,
                        col = 13,
                        end_line = 2,
                        end_col = 13,
                    ),
                ),
            ),
        ),
    )
    asserts.eq(
        res.files["src/foo/bar.h"],
        "  virtual void Foo(\n      int x) override;\n",
    )

    # Only edit line 2 is affected (not diagnostic line 1): filtered out.
    res_filtered = _run_clang_tidy(
        files = {
            "src/foo/bar.h": testing.file(
                content = content,
                action = "M",
                affected_lines = [(2, "      int x);")],
            ),
        },
        expected_files = ["src/foo/bar.h"],
        diagnostics = diagnostics,
    )
    asserts.eq(res_filtered.findings, ())
    asserts.eq(res_filtered.files["src/foo/bar.h"], content)

def test_clang_tidy_zero_length_insertions_and_utf8_byte_columns():
    """Zero-length insertions (including EOF) and UTF-8 byte columns apply cleanly."""
    res = _run_clang_tidy(
        files = {
            "src/foo/bar.cc": testing.file(
                content = "// \U0001f6a8 x\nFoo(int a);\n",
                action = "A",
            ),
        },
        expected_files = ["src/foo/bar.cc"],
        diagnostics = [
            {
                "filepath": "src/foo/bar.cc",
                "line": 1,
                "col": 9,
                "end_line": 1,
                "end_col": 10,
                "message": "rename x [misc-utf8]",
                "edits": [
                    {
                        "line": 1,
                        "col": 9,
                        "end_line": 1,
                        "end_col": 10,
                        "replacement": "y",
                    },
                ],
            },
            {
                "filepath": "src/foo/bar.cc",
                "line": 2,
                "col": 1,
                "end_line": 2,
                "end_col": 2,
                "message": "mark explicit [google-explicit-constructor]",
                "edits": [
                    {
                        "line": 2,
                        "col": 1,
                        "end_line": 2,
                        "end_col": 1,
                        "replacement": "explicit ",
                    },
                    {
                        "line": 3,
                        "col": 1,
                        "end_line": 3,
                        "end_col": 1,
                        "replacement": "// eof\n",
                    },
                ],
            },
        ],
    )
    asserts.eq(
        res.files["src/foo/bar.cc"],
        "// \U0001f6a8 y\nexplicit Foo(int a);\n// eof\n",
    )

def _run_angled_root_includes(files):
    return testing.run(_cpp_angled_root_includes, files = files)

def _flagged_angled_root_includes(res):
    """Returns (filepath, line, message prefix) for each finding."""
    return [(f.filepath, f.line, f.message.split(" is included ")[0]) for f in res.findings]

def test_cpp_angled_root_includes_flags_root_prefixed():
    """Flags `#include <...>` directives starting at checkout root directories."""
    res = _run_angled_root_includes({
        "src/foo/foo.cc": "\n".join([
            "#include <src/lib/fxl/macros.h>",
            "#include <sdk/lib/syslog/cpp/macros.h>",
            "#include <zircon/system/public/zircon/syscalls.h>",
            "#include <zircon/kernel/lib/ktl/include/ktl/algorithm.h>",
            "#include <third_party/pigweed/src/pw_bluetooth/public/pw_bluetooth/hci_h4.emb.h>",
            "#include <vendor/google/foo.h>",
            "#  include   <examples/fidl/foo.h>",
            "",
        ]),
    })
    asserts.eq(_flagged_angled_root_includes(res), [
        ("src/foo/foo.cc", 1, "`<src/lib/fxl/macros.h>`"),
        ("src/foo/foo.cc", 2, "`<sdk/lib/syslog/cpp/macros.h>`"),
        ("src/foo/foo.cc", 3, "`<zircon/system/public/zircon/syscalls.h>`"),
        ("src/foo/foo.cc", 4, "`<zircon/kernel/lib/ktl/include/ktl/algorithm.h>`"),
        ("src/foo/foo.cc", 5, "`<third_party/pigweed/src/pw_bluetooth/public/pw_bluetooth/hci_h4.emb.h>`"),
        ("src/foo/foo.cc", 6, "`<vendor/google/foo.h>`"),
        ("src/foo/foo.cc", 7, "`<examples/fidl/foo.h>`"),
    ])
    for f in res.findings:
        asserts.eq(f.level, "error")

def test_cpp_angled_root_includes_finding_hints():
    """Emits prefix-specific remediation hints and exact column spans."""
    res = _run_angled_root_includes({
        "foo.cc": "\n".join([
            "#include <sdk/lib/syslog/cpp/macros.h>",
            "#include <src/lib/fxl/macros.h>",
            "#include <zircon/system/ulib/foo/foo.h>",
            "#include <third_party/foo/bar.h>",
            "",
        ]),
    })
    asserts.eq(len(res.findings), 4)
    asserts.true(
        "include `<lib/syslog/cpp/macros.h>` instead" in res.findings[0].message,
        res.findings[0].message,
    )
    asserts.true(
        "cpp-style.md#includes" in res.findings[0].message,
        res.findings[0].message,
    )
    asserts.true(
        'Use `"src/lib/fxl/macros.h"` instead.' in res.findings[1].message,
        res.findings[1].message,
    )
    asserts.eq(res.findings[1].col, 1)
    asserts.eq(res.findings[1].end_col, len("#include <src/lib/fxl/macros.h>") + 1)
    asserts.true(
        "`<zircon/...>` or `<lib/...>`" in res.findings[2].message,
        res.findings[2].message,
    )
    asserts.true(
        "`<gtest/gtest.h>`" in res.findings[3].message,
        res.findings[3].message,
    )

def test_cpp_angled_root_includes_allows_valid_includes():
    """Allows system, global, library, canonical third-party, and quoted includes."""
    res = _run_angled_root_includes({
        "src/foo/foo.cc": "\n".join([
            "#include <lib/zx/vmo.h>",
            "#include <zircon/syscalls.h>",
            "#include <zircon/hw/gpt.h>",
            "#include <fidl/fuchsia.io/cpp/wire.h>",
            "#include <fuchsia/io/cpp/fidl.h>",
            "#include <examples/foo/bar/cpp/fidl.h>",
            "#include <examples/foo/bar/cpp/fidl_test_base.h>",
            "#include <gtest/gtest.h>",
            "#include <ktl/algorithm.h>",
            "#include <string>",
            '#include "src/lib/fxl/macros.h"',
            '#include "third_party/skia/include/core/SkPaint.h"',
            '#include "sdk/lib/foo/generated.h"',
            "// #include <src/lib/fxl/macros.h> in a comment is fine",
            "",
        ]),
    })
    asserts.eq(res.findings, ())

def test_cpp_angled_root_includes_checks_all_cpp_extensions():
    """Covers every configured C/C++/ObjC/assembly extension and skips others."""
    files = {}
    for ext in ["c", "cc", "cpp", "cxx", "h", "hh", "hpp", "inc", "inl", "m", "mm", "S"]:
        files["src/foo/foo." + ext] = "#include <src/foo/bar.h>\n"
    files["src/foo/foo.rs"] = "#include <src/foo/bar.h>\n"
    files["src/foo/foo.cc.template"] = "#include <src/foo/bar.h>\n"
    res = _run_angled_root_includes(files)
    asserts.eq(len(res.findings), 12)

def test_cpp_angled_root_includes_ignored_paths():
    """Skips top-level third_party, goldens, banjo tests, and IDK validation data."""
    res = _run_angled_root_includes({
        "third_party/foo/foo.cc": "#include <third_party/foo/bar.h>\n",
        "src/foo/goldens/foo.h": "#include <src/foo/bar.h>\n",
        "src/devices/tools/fidlgen_banjo/tests/foo.h": "#include <src/foo/bar.h>\n",
        "build/bazel/fuchsia_idk/validation_data/foo.h": "#include <src/foo/bar.h>\n",
        "build/sdk/generate_prebuild_idk/validation_data/foo.h": "#include <src/foo/bar.h>\n",
    })
    asserts.eq(res.findings, ())

def test_cpp_angled_root_includes_nested_third_party_is_checked():
    """Checks first-party drivers living under nested third_party/ directories."""
    res = _run_angled_root_includes({
        "src/connectivity/foo/third_party/bar/bar.cc": "#include <src/foo/bar.h>\n",
        "zircon/third_party/ulib/foo/foo.cc": "#include <zircon/system/ulib/foo/foo.h>\n",
    })
    asserts.eq(len(res.findings), 2)

def test_cpp_angled_root_includes_only_affected_lines():
    """Ignores root-prefixed angled includes on unaffected lines."""
    res = _run_angled_root_includes({
        "foo.cc": testing.file(
            content = '#include <src/foo/bar.h>\n#include "src/foo/baz.h"\n',
            affected_lines = [(2, '#include "src/foo/baz.h"')],
        ),
    })
    asserts.eq(res.findings, ())

def _run_header_guards(files, expected_headers, results, vars = _VARS):
    def _handler(cmd):
        for i in range(len(cmd) - 1):
            if cmd[i] == "--output":
                testing.write_file(cmd[i + 1], json.encode(results))
                break
        return testing.exec_result(retcode = 0)

    return testing.run(
        _header_guards,
        vars = vars,
        files = files,
        exec_mocks = [
            testing.exec_mock(
                cmd = [
                    testing.any_args,
                    testing.root + "/scripts/shac/check_header_guards.py",
                    "--root",
                    testing.root,
                    "--json",
                    "--output",
                    testing.any_args,
                ] + expected_headers,
                handler = _handler,
            ),
        ],
    )

def test_header_guards_edits_and_rename_copy_anchoring():
    """Maps line, column, and whole-file edits, omitting line on renames/copies."""
    res = _run_header_guards(
        files = {
            "src/foo/bar.h": testing.file(
                content = "#pragma once\nvoid foo();\n",
                action = "M",
            ),
            "src/foo/empty.h": testing.file(
                content = "",
                action = "A",
            ),
            "src/foo/renamed.h": testing.file(
                content = "#ifndef OLD_H_\n#define OLD_H_\n#endif  // OLD_H_\n",
                action = "R",
            ),
            "src/foo/copied.h": testing.file(
                content = "#ifndef OLD_H_\n#define OLD_H_\n#endif  // OLD_H_\n",
                action = "C",
            ),
        },
        expected_headers = [
            "src/foo/bar.h",
            "src/foo/copied.h",
            "src/foo/empty.h",
            "src/foo/renamed.h",
        ],
        results = [
            {
                "path": "src/foo/bar.h",
                "line": 1,
                "end_line": 1,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 1,
                        "replacement": "#ifndef SRC_FOO_BAR_H_\n#define SRC_FOO_BAR_H_\n",
                    },
                    {
                        "line": 3,
                        "col": 1,
                        "end_line": 3,
                        "end_col": 1,
                        "replacement": "\n#endif  // SRC_FOO_BAR_H_\n",
                    },
                ],
            },
            {
                "path": "src/foo/empty.h",
                "edits": [
                    {"replacement": "#ifndef SRC_FOO_EMPTY_H_\n#define SRC_FOO_EMPTY_H_\n\n#endif  // SRC_FOO_EMPTY_H_\n"},
                ],
            },
            {
                "path": "src/foo/renamed.h",
                "line": 1,
                "end_line": 2,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 2,
                        "replacement": "#ifndef SRC_FOO_RENAMED_H_\n#define SRC_FOO_RENAMED_H_\n",
                    },
                    {
                        "line": 3,
                        "end_line": 3,
                        "replacement": "#endif  // SRC_FOO_RENAMED_H_\n",
                    },
                ],
            },
            {
                "path": "src/foo/copied.h",
                "line": 1,
                "end_line": 2,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 2,
                        "replacement": "#ifndef SRC_FOO_COPIED_H_\n#define SRC_FOO_COPIED_H_\n",
                    },
                    {
                        "line": 3,
                        "end_line": 3,
                        "replacement": "#endif  // SRC_FOO_COPIED_H_\n",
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
                message = FORMATTER_MSG,
                filepath = "src/foo/bar.h",
                line = 1,
                end_line = 1,
                edits = (
                    shac.edit("#ifndef SRC_FOO_BAR_H_\n#define SRC_FOO_BAR_H_\n", line = 1, end_line = 1),
                    shac.edit("\n#endif  // SRC_FOO_BAR_H_\n", line = 3, col = 1, end_line = 3, end_col = 1),
                ),
            ),
            testing.finding(
                level = "warning",
                message = FORMATTER_MSG,
                filepath = "src/foo/empty.h",
                edits = (
                    shac.edit("#ifndef SRC_FOO_EMPTY_H_\n#define SRC_FOO_EMPTY_H_\n\n#endif  // SRC_FOO_EMPTY_H_\n"),
                ),
            ),
            testing.finding(
                level = "warning",
                message = FORMATTER_MSG,
                filepath = "src/foo/renamed.h",
                edits = (
                    shac.edit("#ifndef SRC_FOO_RENAMED_H_\n#define SRC_FOO_RENAMED_H_\n", line = 1, end_line = 2),
                    shac.edit("#endif  // SRC_FOO_RENAMED_H_\n", line = 3, end_line = 3),
                ),
            ),
            testing.finding(
                level = "warning",
                message = FORMATTER_MSG,
                filepath = "src/foo/copied.h",
                edits = (
                    shac.edit("#ifndef SRC_FOO_COPIED_H_\n#define SRC_FOO_COPIED_H_\n", line = 1, end_line = 2),
                    shac.edit("#endif  // SRC_FOO_COPIED_H_\n", line = 3, end_line = 3),
                ),
            ),
        ),
    )
    asserts.eq(
        res.files["src/foo/bar.h"],
        "#ifndef SRC_FOO_BAR_H_\n#define SRC_FOO_BAR_H_\nvoid foo();\n\n#endif  // SRC_FOO_BAR_H_\n",
    )
    asserts.eq(
        res.files["src/foo/empty.h"],
        "#ifndef SRC_FOO_EMPTY_H_\n#define SRC_FOO_EMPTY_H_\n\n#endif  // SRC_FOO_EMPTY_H_\n",
    )
    asserts.eq(
        res.files["src/foo/renamed.h"],
        "#ifndef SRC_FOO_RENAMED_H_\n#define SRC_FOO_RENAMED_H_\n#endif  // SRC_FOO_RENAMED_H_\n",
    )
    asserts.eq(
        res.files["src/foo/copied.h"],
        "#ifndef SRC_FOO_COPIED_H_\n#define SRC_FOO_COPIED_H_\n#endif  // SRC_FOO_COPIED_H_\n",
    )

def test_header_guards_errors_and_ignored_paths():
    """Emits error findings (omitting line on renames/copies) and skips ignored paths."""
    res_ignored = testing.run(
        _header_guards,
        vars = _VARS,
        files = {
            "src/foo/bar.cc": "int x;\n",
            "third_party/foo/bar.h": "#pragma once\n",
            "src/foo/goldens/bar.h": "#pragma once\n",
        },
    )
    asserts.eq(res_ignored.findings, ())

    res_err = _run_header_guards(
        files = {
            "src/foo/broken.h": testing.file(content = "#pragma once\n#pragma once\n", action = "M"),
            "src/foo/unreadable.h": testing.file(content = "", action = "M"),
            "src/foo/renamed_err.h": testing.file(content = "#pragma once\n#pragma once\n", action = "R"),
            "src/foo/copied_err.h": testing.file(content = "#pragma once\n#pragma once\n", action = "C"),
        },
        expected_headers = [
            "src/foo/broken.h",
            "src/foo/copied_err.h",
            "src/foo/renamed_err.h",
            "src/foo/unreadable.h",
        ],
        results = [
            {"path": "src/foo/broken.h", "error": "multiple #pragma once", "line": 2},
            {"path": "src/foo/unreadable.h", "error": "Error reading src/foo/unreadable.h"},
            {"path": "src/foo/renamed_err.h", "error": "multiple #pragma once", "line": 2},
            {"path": "src/foo/copied_err.h", "error": "multiple #pragma once", "line": 2},
        ],
    )
    asserts.eq(
        res_err.findings,
        (
            testing.finding(
                level = "warning",
                message = "multiple #pragma once",
                filepath = "src/foo/broken.h",
                line = 2,
            ),
            testing.finding(
                level = "warning",
                message = "Error reading src/foo/unreadable.h",
                filepath = "src/foo/unreadable.h",
            ),
            testing.finding(
                level = "warning",
                message = "multiple #pragma once",
                filepath = "src/foo/renamed_err.h",
            ),
            testing.finding(
                level = "warning",
                message = "multiple #pragma once",
                filepath = "src/foo/copied_err.h",
            ),
        ),
    )
