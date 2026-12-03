#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for `adb_keys_tar()` and `create_adb_keys_tar.py`."""

import pathlib
import subprocess
import sys
import tarfile
import tempfile
import unittest

import python.runfiles.runfiles as runfiles

_POPULATED_TAR_RLOCATION = (
    "_main/src/testing/end_to_end/honeydew/build/tests/populated_adb_keys.tar"
)
_SCRIPT_RLOCATION = (
    "_main/src/testing/end_to_end/honeydew/scripts/create_adb_keys_tar.py"
)


class AdbKeysTarTest(unittest.TestCase):
    def _resolve_runfile(self, rlocation: str) -> str:
        r = runfiles.Create()
        if r is None:
            self.fail("Cannot find runfiles")
        path = r.Rlocation(rlocation)
        if path is None:
            self.fail(f"Cannot find {rlocation} in runfiles")
        return str(path)

    def _run_script(
        self,
        input_dir: pathlib.Path,
        output_tar: pathlib.Path,
        depfile: pathlib.Path | None = None,
    ) -> subprocess.CompletedProcess[str]:
        cmd: tuple[str, ...] = (
            sys.executable,
            self._resolve_runfile(_SCRIPT_RLOCATION),
            "--input-dir",
            str(input_dir),
            "--output",
            str(output_tar),
        )
        if depfile is not None:
            cmd += ("--depfile", str(depfile))
        return subprocess.run(
            cmd,
            capture_output=True,
            text=True,
            check=False,
        )

    def test_populated_tar_contents_and_reproducibility(self) -> None:
        tar_path = self._resolve_runfile(_POPULATED_TAR_RLOCATION)
        with tarfile.open(tar_path, "r") as tar:
            members = tar.getmembers()
            self.assertSequenceEqual(
                tuple(m.name for m in members),
                ("nested_sub.adb_key", "top.adb_key"),
            )
            for member in members:
                self.assertEqual(member.uid, 0)
                self.assertEqual(member.gid, 0)
                self.assertEqual(member.uname, "")
                self.assertEqual(member.gname, "")
                self.assertEqual(member.mtime, 0)

            top_file = tar.extractfile("top.adb_key")
            nested_file = tar.extractfile("nested_sub.adb_key")
            self.assertIsNotNone(top_file)
            self.assertIsNotNone(nested_file)
            assert top_file is not None
            assert nested_file is not None
            self.assertEqual(top_file.read(), b"sample top adb key\n")
            self.assertEqual(nested_file.read(), b"sample nested adb key\n")

    def test_script_without_and_with_depfile(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            keys_dir = tmp_path / "keys"
            (keys_dir / "sub").mkdir(parents=True)
            (keys_dir / "a.adb_key").write_text("key-a\n")
            (keys_dir / "sub" / "b.adb_key").write_text("key-b\n")
            (keys_dir / "ignored.txt").write_text("ignore\n")

            out_no_dep = tmp_path / "no_dep.tar"
            completed_process = self._run_script(keys_dir, out_no_dep)
            self.assertEqual(
                completed_process.returncode, 0, completed_process.stderr
            )
            with tarfile.open(out_no_dep, "r") as tar:
                self.assertSequenceEqual(
                    tuple(tar.getnames()),
                    ("a.adb_key", "sub_b.adb_key"),
                )

            out_with_dep = tmp_path / "with_dep.tar"
            depfile = tmp_path / "deps" / "out.d"
            completed_process = self._run_script(
                keys_dir, out_with_dep, depfile=depfile
            )
            self.assertEqual(
                completed_process.returncode, 0, completed_process.stderr
            )
            self.assertTrue(depfile.exists())
            dep_text = depfile.read_text()
            self.assertIn("a.adb_key", dep_text)
            self.assertIn("b.adb_key", dep_text)

    def test_script_fails_on_empty_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            empty_dir = tmp_path / "empty"
            empty_dir.mkdir()
            out_tar = tmp_path / "out.tar"
            completed_process = self._run_script(empty_dir, out_tar)
            self.assertNotEqual(completed_process.returncode, 0)
            self.assertIn("No *.adb_key files found", completed_process.stderr)


if __name__ == "__main__":
    unittest.main()
