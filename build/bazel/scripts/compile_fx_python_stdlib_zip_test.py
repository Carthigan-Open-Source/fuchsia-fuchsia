#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import hashlib
import importlib.util
import os
import pathlib
import subprocess
import sys
import tempfile
import unittest
import zipfile
import zipimport
from collections.abc import Mapping

# Ensure repository root is on sys.path when running standalone.
_REPO_ROOT = pathlib.Path(__file__).resolve().parents[3]
if str(_REPO_ROOT) not in sys.path:
    sys.path.insert(0, str(_REPO_ROOT))

from build.bazel.scripts import compile_fx_python_stdlib_zip


def _write_test_zip(path: pathlib.Path, entries: Mapping[str, bytes]) -> None:
    with zipfile.ZipFile(path, "w", compression=zipfile.ZIP_STORED) as zf:
        for name, data in entries.items():
            zf.writestr(zipfile.ZipInfo(name), data)


class CompileFxPythonStdlibZipTest(unittest.TestCase):
    def test_compiles_py_to_unchecked_hash_pyc_and_strips_unused_dirs(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            in_zip = tmp_path / "lib_python.zip"
            out_zip = tmp_path / "fx_python_stdlib.zip"

            _write_test_zip(
                in_zip,
                {
                    "demo_mod.py": b"ANSWER = 42\ndef get_answer() -> int:\n    return ANSWER\n",
                    "pkg/__init__.py": b"VALUE = 'ok'\n",
                    "pkg/sub.py": b"def greet() -> str:\n    return 'hi'\n",
                    "pkg/data.json": b'{"k": "v"}\n',
                    "lib-dynload/_ssl.so": b"\x7fELF" * 100,
                    "site-packages/pip/__init__.py": b"X = 1\n",
                    "ensurepip/_bundled/pip.whl": b"wheel-bytes",
                    "__pycache__/stale.cpython-314.pyc": b"stale",
                    "old.pyc": b"stale-pyc",
                },
            )

            compile_fx_python_stdlib_zip.compile_stdlib_zip(in_zip, out_zip)
            self.assertTrue(out_zip.is_file())

            with zipfile.ZipFile(out_zip, "r") as zf:
                names = set(zf.namelist())
                self.assertIn("demo_mod.py", names)
                self.assertIn("demo_mod.pyc", names)
                self.assertIn("pkg/__init__.py", names)
                self.assertIn("pkg/__init__.pyc", names)
                self.assertIn("pkg/sub.py", names)
                self.assertIn("pkg/sub.pyc", names)
                self.assertIn("pkg/data.json", names)

                self.assertFalse(
                    any(n.startswith("lib-dynload/") for n in names)
                )
                self.assertFalse(
                    any(n.startswith("site-packages/") for n in names)
                )
                self.assertFalse(any(n.startswith("ensurepip/") for n in names))
                self.assertFalse(any("__pycache__" in n for n in names))
                self.assertNotIn("old.pyc", names)

                # Verify stored (uncompressed), fixed 1980 mtime, and PEP 552
                # unchecked-hash header (bit 0 = hash-based, bit 1 = unchecked).
                for info in zf.infolist():
                    self.assertEqual(info.compress_type, zipfile.ZIP_STORED)
                    self.assertEqual(info.date_time, (1980, 1, 1, 0, 0, 0))

                pyc_bytes = zf.read("demo_mod.pyc")
                self.assertEqual(pyc_bytes[:4], importlib.util.MAGIC_NUMBER)
                flags = int.from_bytes(pyc_bytes[4:8], "little")
                self.assertEqual(flags, 0b01)

            # Verify CPython zipimport loads the compiled bytecode cleanly.
            importer = zipimport.zipimporter(str(out_zip))
            code = importer.get_code("demo_mod")
            self.assertIsNotNone(code)
            ns: dict[str, object] = {}
            exec(code, ns)
            self.assertEqual(ns["ANSWER"], 42)
            self.assertTrue(importer.is_package("pkg"))

    def test_retains_uncompilable_py_without_failing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            in_zip = tmp_path / "lib_python.zip"
            out_zip = tmp_path / "fx_python_stdlib.zip"

            _write_test_zip(
                in_zip,
                {
                    "good.py": b"OK = True\n",
                    "bad_syntax.py": b"def broken(:\n    pass\n",
                },
            )

            compile_fx_python_stdlib_zip.compile_stdlib_zip(in_zip, out_zip)
            with zipfile.ZipFile(out_zip, "r") as zf:
                names = set(zf.namelist())
                self.assertIn("good.py", names)
                self.assertIn("good.pyc", names)
                self.assertIn("bad_syntax.py", names)
                self.assertNotIn("bad_syntax.pyc", names)

    def test_output_is_byte_for_byte_deterministic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            in_zip = tmp_path / "lib_python.zip"
            out_a = tmp_path / "out_a.zip"
            out_b = tmp_path / "out_b.zip"

            _write_test_zip(
                in_zip,
                {
                    "b.py": b"B = 2\n",
                    "a.py": b"A = 1\n",
                    "pkg/c.py": b"C = 3\n",
                },
            )

            rc_a = compile_fx_python_stdlib_zip.main(
                (f"--input-zip={in_zip}", f"--output-zip={out_a}")
            )
            rc_b = compile_fx_python_stdlib_zip.main(
                (f"--input-zip={in_zip}", f"--output-zip={out_b}")
            )
            self.assertEqual(rc_a, 0)
            self.assertEqual(rc_b, 0)
            self.assertEqual(
                hashlib.sha256(out_a.read_bytes()).hexdigest(),
                hashlib.sha256(out_b.read_bytes()).hexdigest(),
            )

    def test_compiles_with_optimize_zero_under_pythonoptimize(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            tmp_path = pathlib.Path(tmp)
            in_zip = tmp_path / "lib_python.zip"
            out_default = tmp_path / "out_default.zip"
            out_optimized_env = tmp_path / "out_optimized_env.zip"

            _write_test_zip(
                in_zip,
                {
                    "guarded.py": (
                        b'"""Keep docstring."""\n'
                        b"def check():\n"
                        b'    assert False, "must run"\n'
                    ),
                },
            )

            compile_fx_python_stdlib_zip.compile_stdlib_zip(in_zip, out_default)

            script_path = pathlib.Path(
                compile_fx_python_stdlib_zip.__file__
            ).resolve()
            subprocess.run(
                (
                    sys.executable,
                    "-OO",
                    str(script_path),
                    f"--input-zip={in_zip}",
                    f"--output-zip={out_optimized_env}",
                ),
                env=os.environ | {"PYTHONOPTIMIZE": "2"},
                check=True,
                text=True,
            )

            self.assertEqual(
                out_optimized_env.read_bytes(),
                out_default.read_bytes(),
            )

            importer = zipimport.zipimporter(str(out_optimized_env))
            code = importer.get_code("guarded")
            self.assertIsNotNone(code)
            namespace: dict[str, object] = {}
            exec(code, namespace)
            self.assertEqual(namespace["__doc__"], "Keep docstring.")
            check = namespace["check"]
            assert callable(check)
            with self.assertRaisesRegex(AssertionError, "must run"):
                check()


if __name__ == "__main__":
    unittest.main()
