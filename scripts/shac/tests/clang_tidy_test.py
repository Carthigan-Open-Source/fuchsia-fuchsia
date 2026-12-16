#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import io
import json
import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

# Add parent directory to path so we can import clang_tidy
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))

import clang_tidy


class TestClangTidy(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = self.enterContext(tempfile.TemporaryDirectory())
        self.root = pathlib.Path(self.temp_dir)

    def test_resolve_files_to_check_source_only(self) -> None:
        files = clang_tidy.resolve_files_to_check(
            self.root, ["src/foo/bar.cc"], []
        )
        self.assertEqual(files, ("src/foo/bar.cc",))

    def test_resolve_files_to_check_header_already_covered(self) -> None:
        files = clang_tidy.resolve_files_to_check(
            self.root, ["src/foo/bar.cc"], ["src/foo/bar.h"]
        )
        self.assertEqual(files, ("src/foo/bar.cc",))

    def test_resolve_files_to_check_header_companion_on_disk(self) -> None:
        companion_path = self.root / "src" / "foo" / "bar_test.cc"
        companion_path.parent.mkdir(parents=True, exist_ok=True)
        companion_path.write_text("// test\n")

        files = clang_tidy.resolve_files_to_check(
            self.root, [], ["src/foo/bar.h"]
        )
        self.assertEqual(files, ("src/foo/bar_test.cc",))

    def test_resolve_files_to_check_header_companion_in_sibling_src(
        self,
    ) -> None:
        companion_path = self.root / "src" / "pkg" / "src" / "widget.cc"
        companion_path.parent.mkdir(parents=True, exist_ok=True)
        companion_path.write_text("// impl\n")

        files = clang_tidy.resolve_files_to_check(
            self.root, [], ["src/pkg/include/lib/pkg/widget.h"]
        )
        self.assertEqual(files, ("src/pkg/src/widget.cc",))

    def test_resolve_files_to_check_ignores_unrelated_directory_same_stem(
        self,
    ) -> None:
        unrelated = self.root / "src" / "other" / "types.cc"
        unrelated.parent.mkdir(parents=True, exist_ok=True)
        unrelated.write_text("// unrelated\n")

        files = clang_tidy.resolve_files_to_check(
            self.root, [], ["src/foo/include/types.h"]
        )
        self.assertEqual(files, ("src/foo/include/types.h",))

    def test_resolve_files_to_check_standalone_header_fallback(self) -> None:
        files = clang_tidy.resolve_files_to_check(
            self.root, [], ["src/foo/standalone.h"]
        )
        self.assertEqual(files, ("src/foo/standalone.h",))

    def test_build_base_cmd_without_headers(self) -> None:
        cmd = clang_tidy.build_base_cmd("/bin/clang-tidy", "/out/default", [])
        self.assertEqual(
            cmd,
            (
                "/bin/clang-tidy",
                "-p",
                "/out/default",
                "-quiet",
                "--header-filter=",
            ),
        )

    def test_build_base_cmd_with_headers_escapes_regex(self) -> None:
        cmd = clang_tidy.build_base_cmd(
            "/bin/clang-tidy",
            "/out/default",
            ["src/foo/bar.h", "src/foo/c++_utils.h"],
        )
        self.assertEqual(
            cmd,
            (
                "/bin/clang-tidy",
                "-p",
                "/out/default",
                "-quiet",
                r"--header-filter=(^|/)(src/foo/bar\.h|src/foo/c\+\+_utils\.h)$",
            ),
        )

    def test_parse_clang_tidy_fixes_deduplicates_and_filters(self) -> None:
        bar_h = self.root / "src" / "foo" / "bar.h"
        bar_h.parent.mkdir(parents=True, exist_ok=True)
        bar_h.write_text("int* p = 0;\n")
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.write_text("// file\n")

        doc1 = (
            "---\n"
            f"MainSourceFile: '{bar_cc}'\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-nullptr\n"
            "    DiagnosticMessage:\n"
            "      Message: use nullptr\n"
            "      FilePath: '../../src/foo/bar.h'\n"
            "      FileOffset: 9\n"
            "      Replacements:\n"
            "        - FilePath: '../../src/foo/bar.h'\n"
            "          Offset: 9\n"
            "          Length: 1\n"
            "          ReplacementText: nullptr\n"
            "  - DiagnosticName: misc-file-check\n"
            "    DiagnosticMessage:\n"
            "      Message: file-level warning\n"
            "      FilePath: '../../src/foo/bar.cc'\n"
            "  - DiagnosticName: misc-unused\n"
            "    DiagnosticMessage:\n"
            "      Message: ignored\n"
            "      FilePath: '../../src/unrelated/other.h'\n"
            "      FileOffset: 0\n"
        )
        doc2 = (
            "---\n"
            f"MainSourceFile: '{bar_h}'\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-nullptr\n"
            "    DiagnosticMessage:\n"
            "      Message: use nullptr\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 9\n"
            "      Replacements:\n"
            "        - FilePath: '../../src/foo/bar.h'\n"
            "          Offset: 9\n"
            "          Length: 1\n"
            "          ReplacementText: nullptr\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc1, doc2],
            affected_targets=["src/foo/bar.cc", "src/foo/bar.h"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "use nullptr [modernize-use-nullptr]",
                    "filepath": "src/foo/bar.h",
                    "line": 1,
                    "col": 10,
                    "end_line": 1,
                    "end_col": 11,
                    "replacements": ["nullptr"],
                },
                {
                    "message": "file-level warning [misc-file-check]",
                    "filepath": "src/foo/bar.cc",
                },
            ),
        )

    def test_parse_clang_tidy_fixes_merges_multi_replacements(self) -> None:
        bar_h = self.root / "src" / "foo" / "bar.h"
        bar_h.parent.mkdir(parents=True, exist_ok=True)
        bar_h.write_text("  virtual void Foo();\n")

        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-override\n"
            "    DiagnosticMessage:\n"
            "      Message: prefer using 'override'\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 15\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 2\n"
            "          Length: 8\n"
            "          ReplacementText: ''\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 20\n"
            "          Length: 0\n"
            "          ReplacementText: ' override'\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.h"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "prefer using 'override' [modernize-use-override]",
                    "filepath": "src/foo/bar.h",
                    "line": 1,
                    "col": 3,
                    "end_line": 1,
                    "end_col": 21,
                    "replacements": ["void Foo() override"],
                },
            ),
        )

    def test_parse_clang_tidy_fixes_uses_diagnostic_range_and_char_fallback(
        self,
    ) -> None:
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_text("uint32_t x = 1u << 31;\n// 🚨\n")

        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: bugprone-signed-bitwise\n"
            "    DiagnosticMessage:\n"
            "      Message: signed bitwise\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 19\n"
            "      Replacements: []\n"
            "      Ranges:\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          FileOffset: 19\n"
            "          Length: 2\n"
            "  - DiagnosticName: misc-no-range\n"
            "    DiagnosticMessage:\n"
            "      Message: point diagnostic\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 26\n"
            "      Replacements: []\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "signed bitwise [bugprone-signed-bitwise]",
                    "filepath": "src/foo/bar.cc",
                    "line": 1,
                    "col": 20,
                    "end_line": 1,
                    "end_col": 22,
                },
                {
                    "message": "point diagnostic [misc-no-range]",
                    "filepath": "src/foo/bar.cc",
                    "line": 2,
                    "col": 4,
                    "end_line": 2,
                    # 🚨 is 4 UTF-8 bytes, so end_col advances past the full codepoint.
                    "end_col": 8,
                },
            ),
        )

    def test_parse_clang_tidy_fixes_skips_cross_file_replacements(self) -> None:
        bar_h = self.root / "src" / "foo" / "bar.h"
        bar_h.parent.mkdir(parents=True, exist_ok=True)
        bar_h.write_text("void Foo();\n")
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.write_text("void Foo() {}\n")

        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: readability-identifier-naming\n"
            "    DiagnosticMessage:\n"
            "      Message: rename Foo\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 5\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 5\n"
            "          Length: 3\n"
            "          ReplacementText: Bar\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 5\n"
            "          Length: 3\n"
            "          ReplacementText: Bar\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.h", "src/foo/bar.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "rename Foo [readability-identifier-naming]",
                    "filepath": "src/foo/bar.h",
                    "line": 1,
                    "col": 6,
                    "end_line": 1,
                    "end_col": 7,
                },
            ),
        )

    def test_parse_clang_tidy_fixes_skips_distant_and_overlapping_replacements(
        self,
    ) -> None:
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        # 10 lines so an #include insertion on line 1 is far from the edit on line 10.
        lines = (
            ["#include <string>\n"]
            + ["// pad\n"] * 8
            + ["Foo(std::string s);\n"]
        )
        content = "".join(lines)
        bar_cc.write_text(content)
        ctor_offset = content.index("std::string")

        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-pass-by-value\n"
            "    DiagnosticMessage:\n"
            "      Message: pass by value\n"
            f"      FilePath: '{bar_cc}'\n"
            f"      FileOffset: {ctor_offset + 5}\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 18\n"
            "          Length: 0\n"
            "          ReplacementText: '#include <utility>\\n'\n"
            f"        - FilePath: '{bar_cc}'\n"
            f"          Offset: {ctor_offset}\n"
            "          Length: 11\n"
            "          ReplacementText: 'std::string'\n"
            "      Ranges:\n"
            f"        - FilePath: '{bar_cc}'\n"
            f"          FileOffset: {ctor_offset}\n"
            "          Length: 11\n"
            "  - DiagnosticName: misc-overlapping\n"
            "    DiagnosticMessage:\n"
            "      Message: overlapping fix\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 0\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 0\n"
            "          Length: 4\n"
            "          ReplacementText: 'a'\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 2\n"
            "          Length: 4\n"
            "          ReplacementText: 'b'\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "pass by value [modernize-pass-by-value]",
                    "filepath": "src/foo/bar.cc",
                    "line": 10,
                    "col": 5,
                    "end_line": 10,
                    "end_col": 16,
                },
                {
                    "message": "overlapping fix [misc-overlapping]",
                    "filepath": "src/foo/bar.cc",
                    "line": 1,
                    "col": 1,
                    "end_line": 1,
                    "end_col": 2,
                },
            ),
        )

    def test_parse_clang_tidy_fixes_insertion_and_newline_deletion(
        self,
    ) -> None:
        bar_h = self.root / "src" / "foo" / "bar.h"
        bar_h.parent.mkdir(parents=True, exist_ok=True)
        bar_h.write_text("Foo(int x);\nunused;\n")

        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: google-explicit-constructor\n"
            "    DiagnosticMessage:\n"
            "      Message: mark explicit\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 0\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 0\n"
            "          Length: 0\n"
            "          ReplacementText: 'explicit '\n"
            "  - DiagnosticName: misc-remove-line\n"
            "    DiagnosticMessage:\n"
            "      Message: remove unused line\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 12\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 12\n"
            "          Length: 8\n"
            "          ReplacementText: ''\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.h"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "mark explicit [google-explicit-constructor]",
                    "filepath": "src/foo/bar.h",
                    "line": 1,
                    "col": 1,
                    "end_line": 1,
                    "end_col": 1,
                    "replacements": ["explicit "],
                },
                {
                    "message": "remove unused line [misc-remove-line]",
                    "filepath": "src/foo/bar.h",
                    "line": 2,
                    "col": 1,
                    "end_line": 3,
                    "end_col": 1,
                    "replacements": [""],
                },
            ),
        )

    def test_parse_clang_tidy_fixes_discards_tu_with_diagnostic_error(
        self,
    ) -> None:
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_text("void Run() {}\n")
        clean_cc = self.root / "src" / "foo" / "clean.cc"
        clean_cc.write_text("int* p = 0;\n")

        failed_doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: clang-diagnostic-error\n"
            "    DiagnosticMessage:\n"
            "      Message: \"'fidl/foo/cpp/fidl.h' file not found\"\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 0\n"
            "  - DiagnosticName: readability-convert-member-functions-to-static\n"
            "    DiagnosticMessage:\n"
            "      Message: method 'Run' can be made static\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 5\n"
        )
        clean_doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-nullptr\n"
            "    DiagnosticMessage:\n"
            "      Message: use nullptr\n"
            f"      FilePath: '{clean_cc}'\n"
            "      FileOffset: 9\n"
            "      Replacements:\n"
            f"        - FilePath: '{clean_cc}'\n"
            "          Offset: 9\n"
            "          Length: 1\n"
            "          ReplacementText: nullptr\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[failed_doc, clean_doc],
            affected_targets=["src/foo/bar.cc", "src/foo/clean.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "use nullptr [modernize-use-nullptr]",
                    "filepath": "src/foo/clean.cc",
                    "line": 1,
                    "col": 10,
                    "end_line": 1,
                    "end_col": 11,
                    "replacements": ["nullptr"],
                },
            ),
        )

    def test_main_missing_compile_commands(self) -> None:
        out = io.StringIO()
        with mock.patch("sys.stdout", out):
            rc = clang_tidy.main(
                [
                    "--clang-tidy",
                    "/bin/clang-tidy",
                    "--build-dir",
                    str(self.root / "out" / "missing"),
                    "--root",
                    str(self.root),
                    "src/foo/bar.cc",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out.getvalue()), [])

    def test_main_runs_clang_tidy_and_outputs_json(self) -> None:
        build_dir = self.root / "out" / "default"
        build_dir.mkdir(parents=True)
        (build_dir / "compile_commands.json").write_text("[]")
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_text("int* p = 0;\n")

        def _fake_run(
            cmd: tuple[str, ...], **kwargs: object
        ) -> subprocess.CompletedProcess[str]:
            fixes_arg = next(a for a in cmd if a.startswith("--export-fixes="))
            fixes_path = pathlib.Path(fixes_arg.split("=", 1)[1])
            fixes_path.write_text(
                "---\n"
                "Diagnostics:\n"
                "  - DiagnosticName: modernize-use-nullptr\n"
                "    DiagnosticMessage:\n"
                "      Message: use nullptr\n"
                "      FilePath: '../../src/foo/bar.cc'\n"
                "      FileOffset: 9\n"
                "      Replacements:\n"
                "        - FilePath: '../../src/foo/bar.cc'\n"
                "          Offset: 9\n"
                "          Length: 1\n"
                "          ReplacementText: nullptr\n"
            )
            return subprocess.CompletedProcess(
                args=cmd, returncode=0, stdout="", stderr=""
            )

        out = io.StringIO()
        with (
            mock.patch("subprocess.run", side_effect=_fake_run) as mock_run,
            mock.patch("sys.stdout", out),
        ):
            rc = clang_tidy.main(
                [
                    "--clang-tidy",
                    "/bin/clang-tidy",
                    "--build-dir",
                    str(build_dir),
                    "--root",
                    str(self.root),
                    "src/foo/bar.cc",
                ]
            )
        self.assertEqual(rc, 0)
        mock_run.assert_called_once()
        self.assertEqual(mock_run.call_args.kwargs["cwd"], str(self.root))
        self.assertEqual(
            json.loads(out.getvalue()),
            [
                {
                    "message": "use nullptr [modernize-use-nullptr]",
                    "filepath": "src/foo/bar.cc",
                    "line": 1,
                    "col": 10,
                    "end_line": 1,
                    "end_col": 11,
                    "replacements": ["nullptr"],
                }
            ],
        )

    def test_main_logs_stderr_when_tu_skipped_on_diagnostic_error(self) -> None:
        build_dir = self.root / "out" / "default"
        build_dir.mkdir(parents=True)
        (build_dir / "compile_commands.json").write_text("[]")
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_text("int* p = 0;\n")

        fake_stdout = (
            "../../src/foo/bar.h:1:10: error: 'fidl.h' file not found [clang-diagnostic-error]\n"
            "../../src/foo/bar.cc:1:10: warning: use nullptr [modernize-use-nullptr]\n"
        )

        def _fake_run(
            cmd: tuple[str, ...], **kwargs: object
        ) -> subprocess.CompletedProcess[str]:
            # Export a valid, otherwise-reportable fix so the test fails if
            # main() stops discarding fixes from TUs with compile errors.
            fixes_arg = next(a for a in cmd if a.startswith("--export-fixes="))
            pathlib.Path(fixes_arg.split("=", 1)[1]).write_text(
                "---\n"
                "Diagnostics:\n"
                "  - DiagnosticName: modernize-use-nullptr\n"
                "    DiagnosticMessage:\n"
                "      Message: use nullptr\n"
                "      FilePath: '../../src/foo/bar.cc'\n"
                "      FileOffset: 9\n"
                "      Replacements:\n"
                "        - FilePath: '../../src/foo/bar.cc'\n"
                "          Offset: 9\n"
                "          Length: 1\n"
                "          ReplacementText: nullptr\n"
            )
            return subprocess.CompletedProcess(
                args=cmd, returncode=1, stdout=fake_stdout, stderr=""
            )

        out = io.StringIO()
        err = io.StringIO()
        with (
            mock.patch("subprocess.run", side_effect=_fake_run),
            mock.patch("sys.stdout", out),
            mock.patch("sys.stderr", err),
        ):
            rc = clang_tidy.main(
                [
                    "--clang-tidy",
                    "/bin/clang-tidy",
                    "--build-dir",
                    str(build_dir),
                    "--root",
                    str(self.root),
                    "src/foo/bar.cc",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out.getvalue()), [])
        self.assertIn("Skipped 1 file ", err.getvalue())

    def test_parse_clang_tidy_fixes_keeps_yaml_11_boolean_words_as_strings(
        self,
    ) -> None:
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_text("x = on == true;\ny = no == true;\n")

        # clang-tidy leaves YAML 1.1 boolean words unquoted in ReplacementText.
        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: readability-simplify-boolean-expr\n"
            "    DiagnosticMessage:\n"
            "      Message: redundant boolean literal\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 4\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 4\n"
            "          Length: 10\n"
            "          ReplacementText: on\n"
            "  - DiagnosticName: readability-simplify-boolean-expr\n"
            "    DiagnosticMessage:\n"
            "      Message: redundant boolean literal\n"
            f"      FilePath: '{bar_cc}'\n"
            "      FileOffset: 20\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_cc}'\n"
            "          Offset: 20\n"
            "          Length: 10\n"
            "          ReplacementText: no\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            [f.get("replacements") for f in findings],
            [["on"], ["no"]],
        )

    def test_parse_clang_tidy_fixes_skips_fixes_not_covering_diagnostic_line(
        self,
    ) -> None:
        bar_h = self.root / "src" / "foo" / "bar.h"
        bar_h.parent.mkdir(parents=True, exist_ok=True)
        bar_h.write_text("  virtual void Foo(\n      int x);\n")

        # The diagnostic points at line 1, but the FixIt only edits line 2, so
        # suggesting it would move the finding off the diagnostic's line.
        doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-override\n"
            "    DiagnosticMessage:\n"
            "      Message: prefer using 'override'\n"
            f"      FilePath: '{bar_h}'\n"
            "      FileOffset: 15\n"
            "      Replacements:\n"
            f"        - FilePath: '{bar_h}'\n"
            "          Offset: 32\n"
            "          Length: 0\n"
            "          ReplacementText: ' override'\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[doc],
            affected_targets=["src/foo/bar.h"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "prefer using 'override' [modernize-use-override]",
                    "filepath": "src/foo/bar.h",
                    "line": 1,
                    "col": 16,
                    "end_line": 1,
                    "end_col": 17,
                },
            ),
        )

    def test_parse_clang_tidy_fixes_ignores_malformed_yaml(self) -> None:
        clean_cc = self.root / "src" / "foo" / "clean.cc"
        clean_cc.parent.mkdir(parents=True, exist_ok=True)
        clean_cc.write_text("int* p = 0;\n")

        malformed_doc = "---\nDiagnostics:\n  - [unterminated\n"
        clean_doc = (
            "---\n"
            "Diagnostics:\n"
            "  - DiagnosticName: modernize-use-nullptr\n"
            "    DiagnosticMessage:\n"
            "      Message: use nullptr\n"
            f"      FilePath: '{clean_cc}'\n"
            "      FileOffset: 9\n"
            "      Replacements:\n"
            f"        - FilePath: '{clean_cc}'\n"
            "          Offset: 9\n"
            "          Length: 1\n"
            "          ReplacementText: nullptr\n"
        )
        findings = clang_tidy.parse_clang_tidy_fixes(
            fixes_docs=[malformed_doc, clean_doc],
            affected_targets=["src/foo/clean.cc"],
            build_dir=str(self.root / "out" / "default"),
            scm_root=str(self.root),
        )
        self.assertEqual(
            findings,
            (
                {
                    "message": "use nullptr [modernize-use-nullptr]",
                    "filepath": "src/foo/clean.cc",
                    "line": 1,
                    "col": 10,
                    "end_line": 1,
                    "end_col": 11,
                    "replacements": ["nullptr"],
                },
            ),
        )

    def test_main_skips_non_utf8_fixes_yaml(self) -> None:
        build_dir = self.root / "out" / "default"
        build_dir.mkdir(parents=True)
        (build_dir / "compile_commands.json").write_text("[]")
        bar_cc = self.root / "src" / "foo" / "bar.cc"
        bar_cc.parent.mkdir(parents=True, exist_ok=True)
        bar_cc.write_bytes(b"// caf\xe9\nint* p = 0;\n")

        def _fake_run(
            cmd: tuple[str, ...], **kwargs: object
        ) -> subprocess.CompletedProcess[str]:
            self.assertEqual(kwargs.get("errors"), "replace")
            fixes_arg = next(a for a in cmd if a.startswith("--export-fixes="))
            fixes_path = pathlib.Path(fixes_arg.split("=", 1)[1])
            fixes_path.write_bytes(b"---\n# caf\xe9\n")
            return subprocess.CompletedProcess(
                args=cmd, returncode=0, stdout="", stderr=""
            )

        out = io.StringIO()
        with (
            mock.patch("subprocess.run", side_effect=_fake_run),
            mock.patch("sys.stdout", out),
        ):
            rc = clang_tidy.main(
                [
                    "--clang-tidy",
                    "/bin/clang-tidy",
                    "--build-dir",
                    str(build_dir),
                    "--root",
                    str(self.root),
                    "src/foo/bar.cc",
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(json.loads(out.getvalue()), [])


if __name__ == "__main__":
    unittest.main()
