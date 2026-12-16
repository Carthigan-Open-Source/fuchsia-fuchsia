#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for lean_source_audit_cli."""

import contextlib
import io
import os
import pathlib
import tempfile
import unittest
from unittest import mock

import lean_source_audit_cli


class LeanSourceAuditCliTest(unittest.TestCase):
    def test_passes_clean_spec_and_proof_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            spec = root / "Spec.lean"
            proof = root / "Proof.lean"
            spec.write_text("def x : Nat := 1\n", encoding="utf-8")
            proof.write_text("theorem t : True := trivial\n", encoding="utf-8")
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = lean_source_audit_cli.main(
                    ["--spec-file", str(spec), "--proof-file", str(proof)]
                )
            self.assertEqual(rc, 0)
            self.assertIn(
                "Lean source audit passed (1 spec, 1 proof files).",
                buf.getvalue(),
            )

    def test_accepts_spec_only_or_proof_only(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            spec = root / "Spec.lean"
            proof = root / "Proof.lean"
            spec.write_text("def x : Nat := 1\n", encoding="utf-8")
            proof.write_text("theorem t : True := trivial\n", encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                self.assertEqual(
                    lean_source_audit_cli.main(["--spec-file", str(spec)]), 0
                )
                self.assertEqual(
                    lean_source_audit_cli.main(["--proof-file", str(proof)]), 0
                )

    def test_rejects_empty_invocation(self) -> None:
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                lean_source_audit_cli.parse_args([])

    def test_rejects_missing_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            missing = pathlib.Path(tmp) / "missing_spec.lean"
            with self.assertRaisesRegex(ValueError, "does not exist"):
                lean_source_audit_cli.main(["--spec-file", str(missing)])

    def test_rejects_forbidden_constructs_in_spec_and_proof(self) -> None:
        tokens: tuple[str, ...] = ("sorry", "axiom", "partial", "native_decide")
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            f = root / "Bad.lean"
            for tok in tokens:
                f.write_text(f"def ok : Nat := 0\n{tok}\n", encoding="utf-8")
                with self.subTest(role="spec", token=tok):
                    with self.assertRaisesRegex(ValueError, f"`{tok}`.*:2`"):
                        lean_source_audit_cli.main(["--spec-file", str(f)])
                with self.subTest(role="proof", token=tok):
                    with self.assertRaisesRegex(ValueError, f"`{tok}`.*:2`"):
                        lean_source_audit_cli.main(["--proof-file", str(f)])

    def test_resolves_runfiles_paths_from_env_vars(self) -> None:
        for env_var in ("RUNFILES_DIR", "TEST_SRCDIR"):
            with self.subTest(env_var=env_var):
                with tempfile.TemporaryDirectory() as tmp:
                    rf_root = pathlib.Path(tmp)
                    rel = "src/pkg/spec/Bad.lean"
                    target = rf_root / "_main" / rel
                    target.parent.mkdir(parents=True)
                    target.write_text("axiom bad : False\n", encoding="utf-8")
                    env = {
                        "RUNFILES_DIR": "",
                        "TEST_SRCDIR": "",
                        env_var: str(rf_root),
                    }
                    with mock.patch.dict(os.environ, env, clear=False):
                        with self.assertRaisesRegex(
                            ValueError,
                            r"Forbidden construct `axiom` found in "
                            r"`src/pkg/spec/Bad\.lean:1`\.",
                        ):
                            lean_source_audit_cli.main(["--spec-file", rel])


if __name__ == "__main__":
    unittest.main()
