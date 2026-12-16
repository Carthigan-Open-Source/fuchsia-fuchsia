# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Verifies that end-to-end test libraries do not depend on Mobly."""

import ast
import importlib.resources
import importlib.resources.abc
import io
import pathlib
import tempfile
import textwrap
import unittest
import zipfile
from collections.abc import Sequence

import libs


def _find_mobly_import_lines(source: str) -> Sequence[int]:
    """Returns the line numbers of direct mobly imports in source."""
    lines = []
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            names = tuple(alias.name for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.level == 0:
            names = (node.module or "",)
        else:
            continue
        for name in names:
            if name == "mobly" or name.startswith("mobly."):
                lines.append(node.lineno)
                break
    return tuple(sorted(lines))


def _python_sources(
    directory: importlib.resources.abc.Traversable, prefix: str = ""
) -> Sequence[tuple[str, str]]:
    """Returns (path, source) for each non-test .py file under directory.

    Recurses into subdirectories, skipping "tests"; paths are relative to
    the top-level directory. Walking files instead of
    importing modules includes namespace subpackages (without __init__.py),
    and reports a mobly import even though mobly is not importable here.
    """
    sources: list[tuple[str, str]] = []
    for entry in sorted(directory.iterdir(), key=lambda e: e.name):
        path = prefix + entry.name
        # Unit tests (like this one in libs/tests/) may use Mobly. Honeydew's
        # check in honeydew/tests/unit_tests/architecture_test.py also skips
        # "tests".
        if entry.is_dir() and entry.name != "tests":
            sources.extend(_python_sources(entry, path + "/"))
        elif entry.name.endswith(".py"):
            sources.append((path, entry.read_text()))
    return tuple(sources)


class NoMoblyImportsTest(unittest.TestCase):
    def test_no_mobly_imports(self) -> None:
        """Verifies libs modules do not import mobly.

        These libraries are shared by Mobly and non-Mobly code, so they must
        stay test-framework agnostic.
        """
        # files() handles both source trees and GN's .pyz archives.
        sources = _python_sources(importlib.resources.files(libs))
        self.assertGreater(len(sources), 1, "No libs sources found.")

        for path, source in sources:
            with self.subTest(path=path):
                self.assertSequenceEqual(
                    _find_mobly_import_lines(source),
                    (),
                    "libs modules must not import mobly; use native Python "
                    "(e.g. logging) or libs.errors instead.",
                )

    def test_python_sources(self) -> None:
        """Verifies the recursive walk over a directory and a zip archive."""
        files = {
            "__init__.py": "a = 1",
            "dir0/mod.py": "b = 2",  # Namespace subpackage: no __init__.py.
            "dir1/__init__.py": "",
            "dir1/dir2/mod.py": "c = 3",
            "tests/mod_test.py": "skipped",
            "data.txt": "skipped",
        }
        expected = (
            ("__init__.py", "a = 1"),
            ("dir0/mod.py", "b = 2"),
            ("dir1/__init__.py", ""),
            ("dir1/dir2/mod.py", "c = 3"),
        )

        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            for name, content in files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(content)
            self.assertSequenceEqual(_python_sources(root), expected)

        # GN packages host tests and their libraries into a .pyz (zip)
        # archive (build/python/package_python_binary.py), where files()
        # returns a zipfile.Path.
        buffer = io.BytesIO()
        with zipfile.ZipFile(buffer, "w") as archive:
            for name, content in files.items():
                archive.writestr(name, content)
        with zipfile.ZipFile(buffer) as archive:
            self.assertSequenceEqual(
                _python_sources(zipfile.Path(archive)), expected
            )

    def test_find_mobly_import_lines(self) -> None:
        """Verifies only real mobly imports are matched."""
        sample = textwrap.dedent(
            '''\
            """
            import mobly
            """
            # from mobly import signals
            import mobly_utils
            from . import mobly
            import mobly
            from mobly.controllers import android_device


            def connect() -> None:
                from mobly import asserts
            '''
        )
        self.assertSequenceEqual(_find_mobly_import_lines(sample), (7, 8, 12))


if __name__ == "__main__":
    unittest.main()
