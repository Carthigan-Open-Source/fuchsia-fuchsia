# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Verifies that end-to-end libraries do not depend on Mobly.

These libraries are shared by Mobly and non-Mobly code, so they must stay
test-framework agnostic.
"""

import ast
import importlib.util
import pathlib
import tempfile
import textwrap
import types
import unittest
from collections.abc import Iterator, Mapping, Sequence

# Top-level packages to check, including their subpackages.
_PACKAGES = ("driver_stress_lib", "honeydew", "libs")

# Modules mapped to the exact `mobly.*` targets they may import:
# - Prefer native Python `assert`, standard Python exceptions, or the
#   library's own errors (e.g. Honeydew errors or `libs.errors`) instead of
#   `mobly.asserts` or `mobly.signals`.
# - Never import or pass Mobly testbed configs, controller objects, or
#   `user_params` into library code (keep those in `mobly_controller` or test
#   cases).
# - Reserve `_MOBLY_IMPORT_ALLOWLIST` strictly for unavoidable integration
#   points (such as propagating `mobly.signals.TestSignal` in core retry
#   helpers so test aborts/timeouts are not swallowed, or adapting a
#   Mobly-coupled third-party snippet client like `snippet_uiautomator`).
# TODO(https://fxbug.dev/588605323): Empty the Honeydew entries.
_MOBLY_IMPORT_ALLOWLIST = types.MappingProxyType(
    {
        "honeydew.affordances.ui_navigation.ui_navigation": frozenset(
            {
                "mobly.controllers.android_device",
                "mobly.controllers.android_device_lib.adb",
                "mobly.utils",
            }
        ),
        "honeydew.utils.common": frozenset({"mobly.signals"}),
        "honeydew.utils.control_flows": frozenset({"mobly.signals"}),
    }
)


def _iter_mobly_imports(source: str) -> Iterator[tuple[int, str]]:
    for node in ast.walk(ast.parse(source)):
        if isinstance(node, ast.Import):
            for alias in node.names:
                if alias.name == "mobly" or alias.name.startswith("mobly."):
                    yield (node.lineno, alias.name)
        elif (
            isinstance(node, ast.ImportFrom)
            and node.level == 0
            and node.module is not None
            and (node.module == "mobly" or node.module.startswith("mobly."))
        ):
            for alias in node.names:
                yield (node.lineno, f"{node.module}.{alias.name}")


def _find_mobly_imports(source: str) -> Sequence[tuple[int, str]]:
    """Returns sorted (line, target) pairs for direct mobly imports in source.

    `import mobly.utils` yields "mobly.utils", and
    `from mobly import signals` yields "mobly.signals".
    """
    return tuple(sorted(_iter_mobly_imports(source)))


def _python_sources(directory: pathlib.Path) -> Mapping[str, str]:
    """Maps the relative path of each non-test .py file to its source.

    Skips "tests" directories, since unit tests may use Mobly. Walking files
    instead of importing modules includes namespace subpackages (without
    __init__.py), and reports a mobly import even though mobly is not
    importable here.
    """
    return {
        path.relative_to(directory).as_posix(): path.read_text(encoding="utf-8")
        for path in sorted(directory.rglob("*.py"))
        if "tests" not in path.relative_to(directory).parts[:-1]
    }


def _module_name(package: str, path: str) -> str:
    parts = path.removesuffix(".py").split("/")
    if parts[-1] == "__init__":
        parts.pop()
    return ".".join((package, *parts))


def _mobly_imports_by_module(
    package: str,
) -> Mapping[str, Sequence[tuple[int, str]]]:
    # find_spec() locates the package without running its __init__.py, which
    # for Honeydew would import device classes, ffx and Fuchsia Controller.
    spec = importlib.util.find_spec(package)
    assert spec is not None and spec.submodule_search_locations is not None
    # A regular package has exactly one directory.
    (location,) = spec.submodule_search_locations
    return {
        _module_name(package, path): _find_mobly_imports(source)
        for path, source in _python_sources(pathlib.Path(location)).items()
    }


def _check(
    imports_by_module: Mapping[str, Sequence[tuple[int, str]]],
    allowlist: Mapping[str, frozenset[str]],
) -> tuple[Sequence[tuple[str, int, str]], Sequence[tuple[str, str]]]:
    """Returns (violations, stale allowlist entries)."""
    violations = tuple(
        (module_name, lineno, target)
        for module_name, imports in imports_by_module.items()
        for lineno, target in imports
        if target not in allowlist.get(module_name, frozenset())
    )
    imported = {
        (module_name, target)
        for module_name, imports in imports_by_module.items()
        for _, target in imports
    }
    stale = tuple(
        sorted(
            (module_name, target)
            for module_name, targets in allowlist.items()
            for target in targets
            if (module_name, target) not in imported
        )
    )
    return violations, stale


class NoMoblyImportsTest(unittest.TestCase):
    def test_no_mobly_imports(self) -> None:
        """Verifies library modules do not import mobly directly."""
        imports_by_module: dict[str, Sequence[tuple[int, str]]] = {}
        for package in _PACKAGES:
            package_imports = _mobly_imports_by_module(package)
            self.assertGreater(
                len(package_imports), 1, f"No {package} sources found."
            )
            imports_by_module.update(package_imports)

        violations, stale = _check(imports_by_module, _MOBLY_IMPORT_ALLOWLIST)
        self.assertSequenceEqual(
            violations,
            (),
            "End-to-end library modules must not import mobly. If a mobly "
            "import is genuinely unavoidable (see the criteria on "
            "`_MOBLY_IMPORT_ALLOWLIST`), add the `(module, target)` entry to "
            "`_MOBLY_IMPORT_ALLOWLIST` in "
            "src/testing/end_to_end/tests/no_mobly_imports_test.py.",
        )
        self.assertSequenceEqual(
            stale,
            (),
            "Entries in _MOBLY_IMPORT_ALLOWLIST are no longer imported and "
            "should be removed.",
        )

    def test_check(self) -> None:
        """Verifies violations and stale entries against an allowlist."""
        imports_by_module = {
            "pkg.a": ((1, "mobly.signals"), (2, "mobly.utils")),
            "pkg.b": (),
        }
        allowlist = {
            "pkg.a": frozenset({"mobly.signals"}),
            "pkg.b": frozenset({"mobly.asserts"}),
        }
        self.assertEqual(
            _check(imports_by_module, allowlist),
            (
                (("pkg.a", 2, "mobly.utils"),),
                (("pkg.b", "mobly.asserts"),),
            ),
        )

    def test_python_sources(self) -> None:
        """Verifies the recursive walk and the derived module names."""
        files = {
            "__init__.py": "a = 1",
            "dir0/mod.py": "b = 2",  # Namespace subpackage: no __init__.py.
            "dir1/__init__.py": "",
            "dir1/dir2/mod.py": "c = 3",
            "tests/mod_test.py": "skipped",
            "dir1/tests/mod_test.py": "skipped",
            "data.txt": "skipped",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            for name, content in files.items():
                (root / name).parent.mkdir(parents=True, exist_ok=True)
                (root / name).write_text(content)
            sources = _python_sources(root)

        self.assertEqual(
            sources,
            {
                "__init__.py": "a = 1",
                "dir0/mod.py": "b = 2",
                "dir1/__init__.py": "",
                "dir1/dir2/mod.py": "c = 3",
            },
        )
        self.assertEqual(
            [_module_name("pkg", path) for path in sources],
            ["pkg", "pkg.dir0.mod", "pkg.dir1", "pkg.dir1.dir2.mod"],
        )

    def test_find_mobly_imports(self) -> None:
        """Verifies mobly targets are extracted and literals are ignored."""
        sample = textwrap.dedent(
            '''\
            r"""
            import mobly
            """
            # from mobly import signals
            EXAMPLE = """
            from mobly import signals
            """
            import mobly_utils
            from . import mobly
            from .mobly import signals
            import mobly
            import os, mobly.utils as mobly_utils
            from mobly.controllers import android_device as mobly_android_device


            def connect() -> None:
                from mobly import signals, asserts
            '''
        )
        self.assertSequenceEqual(
            _find_mobly_imports(sample),
            (
                (11, "mobly"),
                (12, "mobly.utils"),
                (13, "mobly.controllers.android_device"),
                (17, "mobly.asserts"),
                (17, "mobly.signals"),
            ),
        )


if __name__ == "__main__":
    unittest.main()
