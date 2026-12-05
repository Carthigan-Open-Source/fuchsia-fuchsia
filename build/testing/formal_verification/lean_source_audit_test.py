#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for lean_source_audit."""

import pathlib
import tempfile
import unittest

import lean_source_audit


class LeanSourceAuditTest(unittest.TestCase):
    def test_strip_lean_comments_and_strings_preserves_newlines_and_nesting(
        self,
    ) -> None:
        src = (
            "-- axiom line comment\n"
            "def ok : Nat := /- outer /- sorry -/ partial -/ 1\n"
            'def s : String := "opaque \\"unsafe\\"\nnative_decide"\n'
            "sorry/- -/trivial\n"
        )
        stripped = lean_source_audit.strip_lean_comments_and_strings(src)
        self.assertEqual(stripped.count("\n"), src.count("\n"))
        self.assertNotIn("axiom", stripped)
        self.assertNotIn("partial", stripped)
        self.assertNotIn("opaque", stripped)
        self.assertNotIn("unsafe", stripped)
        self.assertNotIn("native_decide", stripped)
        self.assertIn("def ok : Nat :=", stripped)
        # Adjacent block comment must become spaces, not glue identifiers.
        self.assertIn("sorry     trivial", stripped)

    def test_check_forbidden_lean_source_files_accepts_clean_and_qualified(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            spec = root / "Spec.lean"
            proof = root / "Proof.lean"
            spec.write_text(
                "-- sorry axiom partial\n"
                'def msg : String := "unsafe opaque"\n'
                "def my_axiom : Nat := 1\n"
                "def axiom_name : Nat := 2\n"
                "def Foo.sorry : Nat := 3\n"
                "def Bar.partial : Nat := 4\n"
                "def sorry' : Nat := 5\n",
                encoding="utf-8",
            )
            proof.write_text(
                "theorem ok : True := trivial\n#print axioms ok\n",
                encoding="utf-8",
            )
            lean_source_audit.check_forbidden_lean_source_files([spec], [proof])

    def test_check_forbidden_lean_source_files_rejects_all_spec_constructs(
        self,
    ) -> None:
        spec_tokens: tuple[str, ...] = (
            "axiom",
            "opaque",
            "unsafe",
            "implemented_by",
            "extern",
            "native_decide",
            "partial",
            "admit",
            "sorry",
            "sorryAx",
            "debug_sorry",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            spec = root / "Spec.lean"
            for tok in spec_tokens:
                with self.subTest(token=tok):
                    spec.write_text(
                        f"def x : Nat := 1\n{tok} bad\n",
                        encoding="utf-8",
                    )
                    with self.assertRaisesRegex(
                        ValueError,
                        rf"Forbidden construct `{tok}` found in `.*:2`\.",
                    ):
                        lean_source_audit.check_forbidden_lean_source_files(
                            [spec], [], allow_sorry=True
                        )

    def test_check_forbidden_lean_source_files_proof_constructs_and_allow_sorry(
        self,
    ) -> None:
        always_forbidden: tuple[str, ...] = (
            "axiom",
            "opaque",
            "unsafe",
            "implemented_by",
            "extern",
            "native_decide",
            "partial",
        )
        sorry_tokens: tuple[str, ...] = (
            "admit",
            "sorry",
            "sorryAx",
            "debug_sorry",
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            proof = root / "Proof.lean"
            for tok in always_forbidden:
                with self.subTest(always_forbidden=tok):
                    proof.write_text(f"{tok} bad\n", encoding="utf-8")
                    with self.assertRaisesRegex(
                        ValueError,
                        rf"Forbidden construct `{tok}` found in `.*:1`\.",
                    ):
                        lean_source_audit.check_forbidden_lean_source_files(
                            [], [proof], allow_sorry=True
                        )
            for tok in sorry_tokens:
                with self.subTest(sorry_token=tok):
                    proof.write_text(
                        f"theorem t : True := by\n  {tok}\n",
                        encoding="utf-8",
                    )
                    with self.assertRaisesRegex(
                        ValueError,
                        rf"Forbidden `{tok}` found in `.*:2`\.",
                    ):
                        lean_source_audit.check_forbidden_lean_source_files(
                            [], [proof], allow_sorry=False
                        )
                    lean_source_audit.check_forbidden_lean_source_files(
                        [], [proof], allow_sorry=True
                    )

    def test_check_lean_files_reports_display_path_and_exact_line_number(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            spec = pathlib.Path(tmp) / "File.lean"
            spec.write_text(
                "/- line 1\n   line 2\n   line 3 -/\nsorry\n",
                encoding="utf-8",
            )
            with self.assertRaisesRegex(
                ValueError,
                r"Forbidden construct `sorry` found in `spec/Sub/File\.lean:4`\.",
            ):
                lean_source_audit.check_lean_files(
                    spec_files=[("spec/Sub/File.lean", spec)],
                    proof_files=[],
                )

    def test_missing_file_raises(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = pathlib.Path(tmp) / "lean_source_audit_missing.lean"
            with self.assertRaises(FileNotFoundError):
                lean_source_audit.check_forbidden_lean_source_files(
                    [missing], []
                )


if __name__ == "__main__":
    unittest.main()
