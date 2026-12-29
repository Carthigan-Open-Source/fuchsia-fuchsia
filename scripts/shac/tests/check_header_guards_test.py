#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import collections
import io
import json
import pathlib
import sys
import tempfile
import unittest
from collections.abc import Collection
from unittest import mock

# Add parent directory to path so we can import check_header_guards
sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent.parent))

import check_header_guards


class TestCheckHeaderGuards(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = self.enterContext(tempfile.TemporaryDirectory())
        self.root = pathlib.Path(self.temp_dir)

    def test_header_guard_from_path_standard(self) -> None:
        path = self.root / "src" / "lib" / "foo" / "bar.h"
        guard = check_header_guards._header_guard_from_path(path, self.root)
        self.assertEqual(guard, "SRC_LIB_FOO_BAR_H_")

    def test_header_guard_from_path_special_chars(self) -> None:
        path = self.root / "src" / "foo-bar.baz" / "qux.h"
        guard = check_header_guards._header_guard_from_path(path, self.root)
        self.assertEqual(guard, "SRC_FOO_BAR_BAZ_QUX_H_")

    def test_header_guard_from_path_public_prefix(self) -> None:
        path = (
            self.root
            / "sdk"
            / "lib"
            / "fdio"
            / "include"
            / "lib"
            / "fdio"
            / "spawn.h"
        )
        guard = check_header_guards._header_guard_from_path(path, self.root)
        self.assertEqual(guard, "LIB_FDIO_SPAWN_H_")

    def test_header_guard_from_path_sysroot_prefix(self) -> None:
        path = (
            self.root
            / "zircon"
            / "third_party"
            / "ulib"
            / "musl"
            / "include"
            / "stdio.h"
        )
        guard = check_header_guards._header_guard_from_path(path, self.root)
        self.assertEqual(guard, "SYSROOT_STDIO_H_")

    def test_header_guard_from_path_outside_root(self) -> None:
        path = pathlib.Path("/other/path/outside/root.h")
        with self.assertRaises(check_header_guards.HeaderGuardError):
            check_header_guards._header_guard_from_path(path, self.root)

    def test_generate_fixed_content_empty(self) -> None:
        fixed = check_header_guards._generate_fixed_content("", "FOO_BAR_H_")
        expected = (
            "#ifndef FOO_BAR_H_\n#define FOO_BAR_H_\n\n#endif  // FOO_BAR_H_\n"
        )
        self.assertEqual(fixed, expected)

    def test_generate_fixed_content_pragma_once(self) -> None:
        content = "// Copyright notice\n\n#pragma once\n\nvoid foo();\n"
        fixed = check_header_guards._generate_fixed_content(
            content, "FOO_BAR_H_"
        )
        expected = (
            "// Copyright notice\n\n"
            "#ifndef FOO_BAR_H_\n#define FOO_BAR_H_\n\n"
            "void foo();\n\n"
            "#endif  // FOO_BAR_H_\n"
        )
        self.assertEqual(fixed, expected)

    def test_generate_fixed_content_multiple_pragma_once_raises(self) -> None:
        content = "#pragma once\n#pragma once\n"
        with self.assertRaises(check_header_guards.HeaderGuardFixError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")

    def test_generate_fixed_content_ifndef_after_endif_raises(self) -> None:
        content = "#endif\n#ifndef FOO_H_\n#define FOO_H_\n"
        with self.assertRaises(check_header_guards.HeaderGuardFixError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")
        with self.assertRaises(ValueError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")

    def test_generate_fixed_content_unmatched_ifndef_raises(self) -> None:
        content = "#ifndef FOO_H_\n#define FOO_H_\nvoid foo();\n"
        with self.assertRaises(check_header_guards.HeaderGuardFixError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")
        with self.assertRaises(ValueError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")

    def test_generate_fixed_content_unmatched_endif_raises(self) -> None:
        content = "void foo();\n#endif  // FOO_H_\n"
        with self.assertRaises(check_header_guards.HeaderGuardFixError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")
        with self.assertRaises(ValueError):
            check_header_guards._generate_fixed_content(content, "FOO_H_")

    def test_generate_fixed_content_replaces_outer_guards(self) -> None:
        content = (
            "// Header comment\n"
            "#ifndef OLD_GUARD_H_\n"
            "#define OLD_GUARD_H_\n\n"
            "#ifndef __cplusplus\n"
            "#define __cplusplus\n"
            "#endif\n\n"
            "#endif  // OLD_GUARD_H_\n"
        )
        fixed = check_header_guards._generate_fixed_content(
            content, "NEW_GUARD_H_"
        )
        expected = (
            "// Header comment\n"
            "#ifndef NEW_GUARD_H_\n"
            "#define NEW_GUARD_H_\n\n"
            "#ifndef __cplusplus\n"
            "#define __cplusplus\n"
            "#endif\n\n"
            "#endif  // NEW_GUARD_H_\n"
        )
        self.assertEqual(fixed, expected)

    def test_generate_fixed_content_insert_after_comment(self) -> None:
        content = (
            "// Leading license comment\n" "// line 2\n\n" "void function();\n"
        )
        fixed = check_header_guards._generate_fixed_content(
            content, "NEW_GUARD_H_"
        )
        expected = (
            "// Leading license comment\n"
            "// line 2\n\n"
            "#ifndef NEW_GUARD_H_\n#define NEW_GUARD_H_\n\n"
            "void function();\n\n"
            "#endif  // NEW_GUARD_H_\n"
        )
        self.assertEqual(fixed, expected)

    def test_check_file_valid_guard(self) -> None:
        h_file = self.root / "src" / "test.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text(
            "#ifndef SRC_TEST_H_\n#define SRC_TEST_H_\n\n#endif  // SRC_TEST_H_\n",
            encoding="utf-8",
        )
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        check_header_guards._check_file(
            h_file,
            self.root,
            fix_guards=False,
            emit=False,
            collision_tracker=tracker,
        )
        self.assertEqual(tracker["SRC_TEST_H_"], [h_file])

    def test_check_file_fix_atomic(self) -> None:
        h_file = self.root / "src" / "wrong.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text("#pragma once\nvoid foo();\n", encoding="utf-8")
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        with mock.patch.object(sys, "stdout", io.StringIO()):
            check_header_guards._check_file(
                h_file,
                self.root,
                fix_guards=True,
                emit=False,
                collision_tracker=tracker,
            )
        updated_content = h_file.read_text(encoding="utf-8")
        self.assertIn("#ifndef SRC_WRONG_H_", updated_content)
        self.assertIn("#define SRC_WRONG_H_", updated_content)
        self.assertIn("#endif  // SRC_WRONG_H_", updated_content)

    def test_check_collisions(self) -> None:
        tracker = {
            "GUARD_H_": [
                pathlib.Path("a/foo.h"),
                pathlib.Path("b/foo.h"),
            ]
        }
        with self.assertRaises(check_header_guards.HeaderGuardError):
            check_header_guards._check_collisions(tracker)

        tracker_no_collision = {"GUARD_H_": [pathlib.Path("a/foo.h")]}
        check_header_guards._check_collisions(tracker_no_collision)

    def test_generate_fixed_content_insert_after_block_comment(self) -> None:
        content = (
            "/*\n"
            " * Copyright 2026 The Fuchsia Authors.\n"
            " */\n\n"
            "void function();\n"
        )
        fixed = check_header_guards._generate_fixed_content(
            content, "NEW_GUARD_H_"
        )
        expected = (
            "/*\n"
            " * Copyright 2026 The Fuchsia Authors.\n"
            " */\n\n"
            "#ifndef NEW_GUARD_H_\n#define NEW_GUARD_H_\n\n"
            "void function();\n\n"
            "#endif  // NEW_GUARD_H_\n"
        )
        self.assertEqual(fixed, expected)

    def test_check_file_emit_stdout(self) -> None:
        h_file = self.root / "src" / "emit.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text("// Comment\n#pragma once\n", encoding="utf-8")
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)

        stdout_buf = io.StringIO()
        with mock.patch.object(sys, "stdout", stdout_buf):
            check_header_guards._check_file(
                h_file,
                self.root,
                fix_guards=False,
                emit=True,
                collision_tracker=tracker,
            )
        output = stdout_buf.getvalue()
        self.assertIn("#ifndef SRC_EMIT_H_", output)
        self.assertIn("#define SRC_EMIT_H_", output)
        self.assertIn("#endif  // SRC_EMIT_H_", output)

    def test_check_file_non_header(self) -> None:
        cc_file = self.root / "src" / "foo.cc"
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        check_header_guards._check_file(
            cc_file,
            self.root,
            fix_guards=False,
            emit=False,
            collision_tracker=tracker,
        )
        self.assertEqual(len(tracker), 0)

    def test_check_file_malformed_multiple_directives(self) -> None:
        h_file = self.root / "src" / "multi.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text(
            "#ifndef SRC_MULTI_H_\n#ifndef SRC_MULTI_H_\n#define SRC_MULTI_H_\n#endif  // SRC_MULTI_H_\n",
            encoding="utf-8",
        )
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        with self.assertRaises(check_header_guards.HeaderGuardError):
            check_header_guards._check_file(
                h_file,
                self.root,
                fix_guards=False,
                emit=False,
                collision_tracker=tracker,
            )

    def test_find_header_files_prunes_third_party_and_hidden(self) -> None:
        src_dir = self.root / "src"
        src_dir.mkdir(parents=True, exist_ok=True)
        good_h = src_dir / "good.h"
        good_h.write_text(
            "#ifndef SRC_GOOD_H_\n#define SRC_GOOD_H_\n\n#endif  // SRC_GOOD_H_\n",
            encoding="utf-8",
        )

        tp_dir = self.root / "third_party" / "ignored"
        tp_dir.mkdir(parents=True, exist_ok=True)
        (tp_dir / "bad.h").write_text("INVALID CONTENT", encoding="utf-8")

        git_dir = self.root / ".git" / "ignored"
        git_dir.mkdir(parents=True, exist_ok=True)
        (git_dir / "bad.h").write_text("INVALID CONTENT", encoding="utf-8")

        headers = check_header_guards._find_header_files(self.root)
        self.assertIsInstance(headers, Collection)
        self.assertEqual(tuple(headers), (good_h,))

    def test_main_cli_modes(self) -> None:
        invalid_h = self.root / "src" / "invalid.h"
        invalid_h.parent.mkdir(parents=True, exist_ok=True)
        invalid_h.write_text("bad content\n", encoding="utf-8")

        # In check mode without --fix or --emit on a file needing a fix
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                str(invalid_h),
            ],
        ), mock.patch.object(sys, "stderr", io.StringIO()):
            ret = check_header_guards.main()
            self.assertEqual(ret, 1)

        # In --fix mode
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                "--fix",
                str(invalid_h),
            ],
        ), mock.patch.object(sys, "stdout", io.StringIO()), mock.patch.object(
            sys, "stderr", io.StringIO()
        ):
            ret = check_header_guards.main()
            self.assertEqual(ret, 0)

        fixed_text = invalid_h.read_text(encoding="utf-8")
        self.assertIn("#ifndef SRC_INVALID_H_", fixed_text)

    def test_check_file_conflicting_pragma_and_guards(self) -> None:
        h_file = self.root / "src" / "conflict.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text(
            "#pragma once\n#ifndef SRC_CONFLICT_H_\n#define SRC_CONFLICT_H_\n#endif  // SRC_CONFLICT_H_\n",
            encoding="utf-8",
        )
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        with self.assertRaises(check_header_guards.HeaderGuardError):
            check_header_guards._check_file(
                h_file,
                self.root,
                fix_guards=False,
                emit=False,
                collision_tracker=tracker,
            )

    def test_check_file_missing_endif_comment(self) -> None:
        h_file = self.root / "src" / "missing_comment.h"
        h_file.parent.mkdir(parents=True, exist_ok=True)
        h_file.write_text(
            "#ifndef SRC_MISSING_COMMENT_H_\n#define SRC_MISSING_COMMENT_H_\n\n#endif\n",
            encoding="utf-8",
        )
        tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(list)
        with self.assertRaises(check_header_guards.HeaderGuardError):
            check_header_guards._check_file(
                h_file,
                self.root,
                fix_guards=False,
                emit=False,
                collision_tracker=tracker,
            )

    def test_main_cli_nonexistent_path(self) -> None:
        nonexistent = self.root / "src" / "does_not_exist.h"
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                str(nonexistent),
            ],
        ), mock.patch.object(sys, "stderr", io.StringIO()):
            ret = check_header_guards.main()
            self.assertEqual(ret, 1)

    def test_main_cli_json_mode(self) -> None:
        good_h = self.root / "src" / "good.h"
        good_h.parent.mkdir(parents=True, exist_ok=True)
        good_h.write_text(
            "#ifndef SRC_GOOD_H_\n#define SRC_GOOD_H_\n\n#endif  // SRC_GOOD_H_\n",
            encoding="utf-8",
        )
        pragma_h = self.root / "src" / "pragma.h"
        pragma_h.write_text("#pragma once\n", encoding="utf-8")
        broken_h = self.root / "src" / "broken.h"
        broken_h.write_text("#pragma once\n#pragma once\n", encoding="utf-8")

        stdout_buf = io.StringIO()
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                "--json",
                str(good_h),
                str(pragma_h),
                str(broken_h),
            ],
        ), mock.patch.object(sys, "stdout", stdout_buf):
            ret = check_header_guards.main()
            self.assertEqual(ret, 0)

        results = json.loads(stdout_buf.getvalue())
        self.assertEqual(
            results,
            [
                {
                    "path": str(pragma_h),
                    "line": 1,
                    "end_line": 1,
                    "edits": [
                        {
                            "line": 1,
                            "end_line": 1,
                            "replacement": (
                                "#ifndef SRC_PRAGMA_H_\n"
                                "#define SRC_PRAGMA_H_\n\n"
                                "#endif  // SRC_PRAGMA_H_\n"
                            ),
                        }
                    ],
                },
                {
                    "path": str(broken_h),
                    "error": f"{broken_h} contains multiple #pragma once",
                    "line": 2,
                },
            ],
        )

    def test_plan_header_guard_fix_empty_whole_file_fallback(self) -> None:
        fix = check_header_guards._plan_header_guard_fix("", "FOO_BAR_H_")
        self.assertIsNone(fix.line)
        self.assertIsNone(fix.end_line)
        self.assertEqual(
            [e.to_dict() for e in fix.edits],
            [
                {
                    "replacement": (
                        "#ifndef FOO_BAR_H_\n"
                        "#define FOO_BAR_H_\n\n"
                        "#endif  // FOO_BAR_H_\n"
                    )
                }
            ],
        )

    def test_plan_header_guard_fix_pragma_once_surgical_edits(self) -> None:
        content = "// Copyright notice\n\n#pragma once\n\nvoid foo();\n"
        fix = check_header_guards._plan_header_guard_fix(content, "FOO_BAR_H_")
        self.assertEqual(fix.line, 3)
        self.assertEqual(fix.end_line, 3)
        self.assertEqual(
            [e.to_dict() for e in fix.edits],
            [
                {
                    "line": 3,
                    "end_line": 3,
                    "replacement": "#ifndef FOO_BAR_H_\n#define FOO_BAR_H_\n",
                },
                {
                    "line": 6,
                    "col": 1,
                    "end_line": 6,
                    "end_col": 1,
                    "replacement": "\n#endif  // FOO_BAR_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(content, fix.edits),
            "// Copyright notice\n\n"
            "#ifndef FOO_BAR_H_\n#define FOO_BAR_H_\n\n"
            "void foo();\n\n"
            "#endif  // FOO_BAR_H_\n",
        )

    def test_plan_header_guard_fix_pragma_once_no_trailing_newline(
        self,
    ) -> None:
        content = "#pragma once\nvoid bar();"
        fix = check_header_guards._plan_header_guard_fix(content, "FOO_H_")
        self.assertEqual(fix.line, 1)
        self.assertEqual(fix.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix.edits],
            [
                {
                    "line": 1,
                    "end_line": 1,
                    "replacement": "#ifndef FOO_H_\n#define FOO_H_\n",
                },
                {
                    "line": 2,
                    "end_line": 2,
                    "replacement": "void bar();\n\n#endif  // FOO_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(content, fix.edits),
            "#ifndef FOO_H_\n#define FOO_H_\nvoid bar();\n\n#endif  // FOO_H_\n",
        )

    def test_plan_header_guard_fix_outer_guards_surgical_cases(self) -> None:
        # All three outer directives wrong (consecutive #ifndef/#define).
        content = (
            "// Header comment\n"
            "#ifndef OLD_GUARD_H_\n"
            "#define OLD_GUARD_H_\n\n"
            "#ifndef __cplusplus\n"
            "#define __cplusplus\n"
            "#endif\n\n"
            "#endif  // OLD_GUARD_H_\n"
        )
        fix = check_header_guards._plan_header_guard_fix(
            content, "NEW_GUARD_H_"
        )
        self.assertEqual(fix.line, 2)
        self.assertEqual(fix.end_line, 3)
        self.assertEqual(
            [e.to_dict() for e in fix.edits],
            [
                {
                    "line": 2,
                    "end_line": 3,
                    "replacement": "#ifndef NEW_GUARD_H_\n#define NEW_GUARD_H_\n",
                },
                {
                    "line": 9,
                    "end_line": 9,
                    "replacement": "#endif  // NEW_GUARD_H_\n",
                },
            ],
        )

        # Only #endif comment wrong: anchors directly on #endif with 1 edit.
        only_endif = (
            "#ifndef NEW_GUARD_H_\n"
            "#define NEW_GUARD_H_\n\n"
            "void foo();\n\n"
            "#endif\n"
        )
        fix_endif = check_header_guards._plan_header_guard_fix(
            only_endif, "NEW_GUARD_H_"
        )
        self.assertEqual(fix_endif.line, 6)
        self.assertEqual(fix_endif.end_line, 6)
        self.assertEqual(
            [e.to_dict() for e in fix_endif.edits],
            [
                {
                    "line": 6,
                    "end_line": 6,
                    "replacement": "#endif  // NEW_GUARD_H_\n",
                }
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(only_endif, fix_endif.edits),
            "#ifndef NEW_GUARD_H_\n"
            "#define NEW_GUARD_H_\n\n"
            "void foo();\n\n"
            "#endif  // NEW_GUARD_H_\n",
        )

        # Only #define wrong: anchors directly on #define with 1 edit.
        only_define = (
            "#ifndef NEW_GUARD_H_\n"
            "#define OLD_GUARD_H_\n\n"
            "#endif  // NEW_GUARD_H_\n"
        )
        fix_define = check_header_guards._plan_header_guard_fix(
            only_define, "NEW_GUARD_H_"
        )
        self.assertEqual(fix_define.line, 2)
        self.assertEqual(fix_define.end_line, 2)
        self.assertEqual(
            [e.to_dict() for e in fix_define.edits],
            [
                {
                    "line": 2,
                    "end_line": 2,
                    "replacement": "#define NEW_GUARD_H_\n",
                }
            ],
        )

        # Non-consecutive #ifndef and #define preserve intervening comment.
        separated = (
            "#ifndef OLD_GUARD_H_\n"
            "// keep me\n"
            "#define OLD_GUARD_H_\n"
            "#endif  // OLD_GUARD_H_\n"
        )
        fix_sep = check_header_guards._plan_header_guard_fix(
            separated, "NEW_GUARD_H_"
        )
        self.assertEqual(fix_sep.line, 1)
        self.assertEqual(fix_sep.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix_sep.edits],
            [
                {
                    "line": 1,
                    "end_line": 1,
                    "replacement": "#ifndef NEW_GUARD_H_\n",
                },
                {
                    "line": 3,
                    "end_line": 3,
                    "replacement": "#define NEW_GUARD_H_\n",
                },
                {
                    "line": 4,
                    "end_line": 4,
                    "replacement": "#endif  // NEW_GUARD_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(separated, fix_sep.edits),
            "#ifndef NEW_GUARD_H_\n"
            "// keep me\n"
            "#define NEW_GUARD_H_\n"
            "#endif  // NEW_GUARD_H_\n",
        )

        # Missing #define directly above #endif.
        missing_define = "#ifndef NEW_GUARD_H_\n#endif\n"
        fix_missing_define = check_header_guards._plan_header_guard_fix(
            missing_define, "NEW_GUARD_H_"
        )
        self.assertEqual(fix_missing_define.line, 1)
        self.assertEqual(fix_missing_define.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix_missing_define.edits],
            [
                {
                    "line": 1,
                    "end_line": 1,
                    "replacement": "#ifndef NEW_GUARD_H_\n#define NEW_GUARD_H_\n",
                },
                {
                    "line": 2,
                    "end_line": 2,
                    "replacement": "#endif  // NEW_GUARD_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(
                missing_define, fix_missing_define.edits
            ),
            "#ifndef NEW_GUARD_H_\n#define NEW_GUARD_H_\n#endif  // NEW_GUARD_H_\n",
        )

    def test_plan_header_guard_fix_missing_guard_and_comment_only(self) -> None:
        content = "// License\n\nvoid function();\n"
        fix = check_header_guards._plan_header_guard_fix(content, "FOO_H_")
        self.assertEqual(fix.line, 3)
        self.assertEqual(fix.end_line, 3)
        self.assertEqual(
            [e.to_dict() for e in fix.edits],
            [
                {
                    "line": 3,
                    "col": 1,
                    "end_line": 3,
                    "end_col": 1,
                    "replacement": "#ifndef FOO_H_\n#define FOO_H_\n\n",
                },
                {
                    "line": 4,
                    "col": 1,
                    "end_line": 4,
                    "end_col": 1,
                    "replacement": "\n#endif  // FOO_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(content, fix.edits),
            "// License\n\n#ifndef FOO_H_\n#define FOO_H_\n\n"
            "void function();\n\n#endif  // FOO_H_\n",
        )

        # Multi-line file without trailing newline: top col-1 insertion +
        # whole-line replacement on the last line.
        multiline_no_nl = "// License\nvoid a();\nvoid b();"
        fix_multiline = check_header_guards._plan_header_guard_fix(
            multiline_no_nl, "FOO_H_"
        )
        self.assertEqual(fix_multiline.line, 2)
        self.assertEqual(fix_multiline.end_line, 2)
        self.assertEqual(
            [e.to_dict() for e in fix_multiline.edits],
            [
                {
                    "line": 2,
                    "col": 1,
                    "end_line": 2,
                    "end_col": 1,
                    "replacement": "#ifndef FOO_H_\n#define FOO_H_\n\n",
                },
                {
                    "line": 3,
                    "end_line": 3,
                    "replacement": "void b();\n\n#endif  // FOO_H_\n",
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(
                multiline_no_nl, fix_multiline.edits
            ),
            "// License\n#ifndef FOO_H_\n#define FOO_H_\n\n"
            "void a();\nvoid b();\n\n#endif  // FOO_H_\n",
        )

        # Single code line at EOF without trailing newline: folded into one
        # whole-line edit so two edits do not collide on the same line.
        single_line = "void foo();"
        fix_single = check_header_guards._plan_header_guard_fix(
            single_line, "FOO_H_"
        )
        self.assertEqual(fix_single.line, 1)
        self.assertEqual(fix_single.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix_single.edits],
            [
                {
                    "line": 1,
                    "end_line": 1,
                    "replacement": (
                        "#ifndef FOO_H_\n#define FOO_H_\n\n"
                        "void foo();\n\n#endif  // FOO_H_\n"
                    ),
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(single_line, fix_single.edits),
            "#ifndef FOO_H_\n#define FOO_H_\n\nvoid foo();\n\n#endif  // FOO_H_\n",
        )

        comment_plus_single = "// Copyright\nvoid foo();"
        fix_comment_single = check_header_guards._plan_header_guard_fix(
            comment_plus_single, "FOO_H_"
        )
        self.assertEqual(fix_comment_single.line, 2)
        self.assertEqual(fix_comment_single.end_line, 2)
        self.assertEqual(
            [e.to_dict() for e in fix_comment_single.edits],
            [
                {
                    "line": 2,
                    "end_line": 2,
                    "replacement": (
                        "#ifndef FOO_H_\n#define FOO_H_\n\n"
                        "void foo();\n\n#endif  // FOO_H_\n"
                    ),
                },
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(
                comment_plus_single, fix_comment_single.edits
            ),
            "// Copyright\n#ifndef FOO_H_\n#define FOO_H_\n\n"
            "void foo();\n\n#endif  // FOO_H_\n",
        )

        # Comment-only file: single EOF edit (never two edits at same cursor).
        comment_only = "// Copyright\n"
        fix_comment = check_header_guards._plan_header_guard_fix(
            comment_only, "FOO_H_"
        )
        self.assertEqual(fix_comment.line, 1)
        self.assertEqual(fix_comment.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix_comment.edits],
            [
                {
                    "line": 2,
                    "col": 1,
                    "end_line": 2,
                    "end_col": 1,
                    "replacement": (
                        "#ifndef FOO_H_\n#define FOO_H_\n\n#endif  // FOO_H_\n"
                    ),
                }
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(comment_only, fix_comment.edits),
            "// Copyright\n#ifndef FOO_H_\n#define FOO_H_\n\n#endif  // FOO_H_\n",
        )

        comment_no_nl = "// Copyright"
        fix_comment_no_nl = check_header_guards._plan_header_guard_fix(
            comment_no_nl, "FOO_H_"
        )
        self.assertEqual(fix_comment_no_nl.line, 1)
        self.assertEqual(fix_comment_no_nl.end_line, 1)
        self.assertEqual(
            [e.to_dict() for e in fix_comment_no_nl.edits],
            [
                {
                    "line": 1,
                    "end_line": 1,
                    "replacement": (
                        "// Copyright\n"
                        "#ifndef FOO_H_\n#define FOO_H_\n\n#endif  // FOO_H_\n"
                    ),
                }
            ],
        )
        self.assertEqual(
            check_header_guards._apply_edits(
                comment_no_nl, fix_comment_no_nl.edits
            ),
            "// Copyright\n#ifndef FOO_H_\n#define FOO_H_\n\n#endif  // FOO_H_\n",
        )

    def test_plan_header_guard_fix_crlf_and_non_utf8_handling(
        self,
    ) -> None:
        crlf_content = "// Copyright\r\n#pragma once\r\nvoid foo();\r\n"
        fix_crlf = check_header_guards._plan_header_guard_fix(
            crlf_content, "FOO_H_"
        )
        self.assertEqual(fix_crlf.line, 2)
        self.assertEqual(fix_crlf.end_line, 2)
        self.assertEqual(
            check_header_guards._apply_edits(crlf_content, fix_crlf.edits),
            "// Copyright\r\n#ifndef FOO_H_\n#define FOO_H_\n"
            "void foo();\r\n\n#endif  // FOO_H_\n",
        )

        src_dir = self.root / "src"
        src_dir.mkdir(parents=True, exist_ok=True)

        # Non-UTF-8 on a line that would be replaced whole-line at EOF (no
        # trailing newline): --json omits edits and emits an error with line.
        eof_non_utf8 = src_dir / "eof_non_utf8.h"
        eof_non_utf8.write_bytes(b"#pragma once\n// caf\xe9")

        # Non-UTF-8 on top guard insertion line: --json omits edits so shac's
        # unexpanded col=1 insertion cannot delete the line in Gerrit.
        insert_non_utf8 = src_dir / "insert_non_utf8.h"
        insert_non_utf8.write_bytes(b"// header\nvoid caf\xe9();\n")

        # Non-UTF-8 on an edited guard directive line (#ifndef or #define):
        # --json omits edits.
        guard_non_utf8 = src_dir / "guard_non_utf8.h"
        guard_non_utf8.write_bytes(
            b"#ifndef OLD_\xe9_H_\n#define OLD_H_\n#endif  // OLD_H_\n"
        )
        define_non_utf8 = src_dir / "define_non_utf8.h"
        define_non_utf8.write_bytes(
            b"#ifndef OLD_H_\n#define OLD_\xe9_H_\n#endif  // OLD_H_\n"
        )

        # Valid header guard with a non-UTF-8 comment line produces no finding.
        valid_non_utf8 = src_dir / "valid_non_utf8.h"
        valid_non_utf8.write_bytes(
            b"#ifndef SRC_VALID_NON_UTF8_H_\n"
            b"#define SRC_VALID_NON_UTF8_H_\n"
            b"// caf\xe9\n"
            b"#endif  // SRC_VALID_NON_UTF8_H_\n"
        )

        # Untouched non-UTF-8 line with trailing newline: surgical edits still
        # succeed without modifying the non-UTF-8 line.
        untouched_comment = src_dir / "untouched_comment.h"
        untouched_comment.write_bytes(
            b"// caf\xe9\n#ifndef OLD_H_\n#define OLD_H_\n#endif  // OLD_H_\n"
        )
        untouched_pragma_body = src_dir / "untouched_pragma_body.h"
        untouched_pragma_body.write_bytes(b"#pragma once\n// caf\xe9\n")

        stdout_buf = io.StringIO()
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                "--json",
                str(eof_non_utf8),
                str(insert_non_utf8),
                str(guard_non_utf8),
                str(define_non_utf8),
                str(valid_non_utf8),
                str(untouched_comment),
                str(untouched_pragma_body),
            ],
        ), mock.patch.object(sys, "stdout", stdout_buf):
            self.assertEqual(check_header_guards.main(), 0)

        results = json.loads(stdout_buf.getvalue())
        self.assertEqual(len(results), 6)

        self.assertEqual(results[0]["path"], str(eof_non_utf8))
        self.assertEqual(results[0]["line"], 1)
        self.assertIn("non-UTF-8", results[0]["error"])
        self.assertNotIn("edits", results[0])

        self.assertEqual(results[1]["path"], str(insert_non_utf8))
        self.assertEqual(results[1]["line"], 2)
        self.assertIn("non-UTF-8", results[1]["error"])
        self.assertNotIn("edits", results[1])

        self.assertEqual(results[2]["path"], str(guard_non_utf8))
        self.assertEqual(results[2]["line"], 1)
        self.assertIn("non-UTF-8", results[2]["error"])
        self.assertNotIn("edits", results[2])

        self.assertEqual(results[3]["path"], str(define_non_utf8))
        self.assertEqual(results[3]["line"], 1)
        self.assertIn("non-UTF-8", results[3]["error"])
        self.assertNotIn("edits", results[3])

        self.assertEqual(
            results[4],
            {
                "path": str(untouched_comment),
                "line": 2,
                "end_line": 3,
                "edits": [
                    {
                        "line": 2,
                        "end_line": 3,
                        "replacement": (
                            "#ifndef SRC_UNTOUCHED_COMMENT_H_\n"
                            "#define SRC_UNTOUCHED_COMMENT_H_\n"
                        ),
                    },
                    {
                        "line": 4,
                        "end_line": 4,
                        "replacement": "#endif  // SRC_UNTOUCHED_COMMENT_H_\n",
                    },
                ],
            },
        )
        self.assertEqual(
            results[5],
            {
                "path": str(untouched_pragma_body),
                "line": 1,
                "end_line": 1,
                "edits": [
                    {
                        "line": 1,
                        "end_line": 1,
                        "replacement": (
                            "#ifndef SRC_UNTOUCHED_PRAGMA_BODY_H_\n"
                            "#define SRC_UNTOUCHED_PRAGMA_BODY_H_\n"
                        ),
                    },
                    {
                        "line": 3,
                        "col": 1,
                        "end_line": 3,
                        "end_col": 1,
                        "replacement": "\n#endif  // SRC_UNTOUCHED_PRAGMA_BODY_H_\n",
                    },
                ],
            },
        )

        # --emit remains functional on non-UTF-8 files (decoding with replace).
        emit_buf = io.StringIO()
        with mock.patch.object(sys, "stdout", emit_buf):
            check_header_guards._check_file(
                eof_non_utf8,
                self.root,
                fix_guards=False,
                emit=True,
            )
        self.assertIn("#ifndef SRC_EOF_NON_UTF8_H_", emit_buf.getvalue())
        self.assertIn("#endif  // SRC_EOF_NON_UTF8_H_", emit_buf.getvalue())

    def test_main_cli_json_mode_output_file_and_error_lines(self) -> None:
        empty_h = self.root / "src" / "empty.h"
        empty_h.parent.mkdir(parents=True, exist_ok=True)
        empty_h.write_text("", encoding="utf-8")

        unmatched_h = self.root / "src" / "unmatched.h"
        unmatched_h.write_text("// header\n#endif\n", encoding="utf-8")

        out_path = self.root / "out.json"
        with mock.patch.object(
            sys,
            "argv",
            [
                "check_header_guards.py",
                "--root",
                str(self.root),
                "--json",
                "--output",
                str(out_path),
                str(empty_h),
                str(unmatched_h),
            ],
        ):
            ret = check_header_guards.main()
            self.assertEqual(ret, 0)

        results = json.loads(out_path.read_text(encoding="utf-8"))
        self.assertEqual(
            results,
            [
                {
                    "path": str(empty_h),
                    "edits": [
                        {
                            "replacement": (
                                "#ifndef SRC_EMPTY_H_\n"
                                "#define SRC_EMPTY_H_\n\n"
                                "#endif  // SRC_EMPTY_H_\n"
                            )
                        }
                    ],
                },
                {
                    "path": str(unmatched_h),
                    "error": "Malformed header guard: unmatched #endif at line 2.",
                    "line": 2,
                },
            ],
        )


if __name__ == "__main__":
    unittest.main()
