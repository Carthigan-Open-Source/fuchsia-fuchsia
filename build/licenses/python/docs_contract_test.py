#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contract tests verifying //build/licenses documentation against live code."""

import argparse
import ast
import pathlib
import posixpath
import re
import sys
import unittest
from collections.abc import Set

_MIN_DOC_COUNT = 8
_PIPE_TABLE_RE = re.compile(r"^\s*\|.*\|\s*$", re.MULTILINE)
_GRID_TABLE_RE = re.compile(r"^\s*\+[-=+]+\+\s*$", re.MULTILINE)
_MARKDOWN_LINK_RE = re.compile(r"\[[^\]]+\]\(([^)#]+)(?:#[^)]*)?\)")
_INLINE_FLAG_RE = re.compile(r"`(--[a-z][a-z0-9-]*)`")
_CLI_FLAGS_HEADING = "**CLI flags (`generated_licenses_spdx_tool.py`)**:"

_DOCS_ROOT_OVERRIDE: pathlib.Path | None = None


def _find_package_root() -> pathlib.Path:
    if _DOCS_ROOT_OVERRIDE is not None:
        return _DOCS_ROOT_OVERRIDE
    candidates = (
        pathlib.Path(__file__).resolve().parent.parent,
        pathlib.Path("build/licenses"),
        pathlib.Path("."),
    )
    for candidate in candidates:
        if (candidate / "AGENTS.md").is_file():
            return candidate
    raise AssertionError(
        "Could not locate build/licenses package root containing AGENTS.md"
    )


def _extract_documentation_index(agents_doc: str) -> str:
    heading = "## Documentation Index"
    start = agents_doc.find(heading)
    if start == -1:
        raise AssertionError(
            "AGENTS.md missing '## Documentation Index' section"
        )
    section = agents_doc[start + len(heading) :]
    next_heading = section.find("\n## ")
    return section if next_heading == -1 else section[:next_heading]


def _extract_tool_flags(tool_path: pathlib.Path) -> Set[str]:
    tree = ast.parse(tool_path.read_text(encoding="utf-8"), str(tool_path))
    flags = set()
    for node in ast.walk(tree):
        if (
            isinstance(node, ast.Call)
            and isinstance(node.func, ast.Attribute)
            and node.func.attr == "add_argument"
        ):
            for arg in node.args:
                if isinstance(arg, ast.Constant) and isinstance(arg.value, str):
                    if arg.value.startswith("--"):
                        flags.add(arg.value)
    return frozenset(flags)


def _extract_documented_tool_flags(python_readme: str) -> Set[str]:
    lines = python_readme.splitlines()
    start_idx: int | None = None
    for idx, line in enumerate(lines):
        if _CLI_FLAGS_HEADING in line:
            start_idx = idx + 1
            break
    if start_idx is None:
        raise AssertionError(
            f"python/README.md missing {_CLI_FLAGS_HEADING!r} section"
        )
    block_lines = []
    for line in lines[start_idx:]:
        if line.startswith("-   ") or line.startswith("## "):
            break
        block_lines.append(line)
    return frozenset(_INLINE_FLAG_RE.findall("\n".join(block_lines)))


class DocsContractTest(unittest.TestCase):
    def test_docs_no_markdown_tables_and_indexed(self) -> None:
        root = _find_package_root()
        agents_doc = (root / "AGENTS.md").read_text(encoding="utf-8")
        index_section = _extract_documentation_index(agents_doc)

        md_files = sorted(root.rglob("*.md"))
        self.assertGreaterEqual(
            len(md_files),
            _MIN_DOC_COUNT,
            f"Expected at least {_MIN_DOC_COUNT} Markdown files under {root}",
        )

        for md_path in md_files:
            rel_path = md_path.relative_to(root).as_posix()
            doc = md_path.read_text(encoding="utf-8")
            self.assertTrue(doc.strip(), f"{rel_path} is empty")
            self.assertIsNone(
                _PIPE_TABLE_RE.search(doc),
                f"{rel_path} contains forbidden Markdown pipe table",
            )
            self.assertIsNone(
                _GRID_TABLE_RE.search(doc),
                f"{rel_path} contains forbidden Markdown grid table",
            )
            self.assertNotIn(
                "\u2013",
                doc,
                f"{rel_path} contains Unicode en-dash; use plain ASCII",
            )
            self.assertNotIn(
                "\u2014",
                doc,
                f"{rel_path} contains Unicode em-dash; use plain ASCII",
            )
            self.assertIn(
                f"({rel_path})",
                index_section,
                f"AGENTS.md Documentation Index missing link to {rel_path}",
            )

        for match in _MARKDOWN_LINK_RE.finditer(index_section):
            target = match.group(1).strip()
            if (
                not target
                or target.startswith("/")
                or target.startswith("http://")
                or target.startswith("https://")
                or not target.endswith(".md")
            ):
                continue
            normalized = posixpath.normpath(target)
            if normalized.startswith(".."):
                continue
            self.assertTrue(
                (root / normalized).is_file(),
                f"AGENTS.md Documentation Index links missing doc {target!r} "
                "(add new docs to docs_contract_test_data in python/BUILD.gn)",
            )

    def test_python_readme_documents_real_cli_flags(self) -> None:
        root = _find_package_root()
        live_flags = _extract_tool_flags(
            root / "python" / "generated_licenses_spdx_tool.py"
        )
        self.assertTrue(
            live_flags, "Expected at least one CLI flag on tool parser"
        )
        python_readme = (root / "python" / "README.md").read_text(
            encoding="utf-8"
        )
        documented_flags = _extract_documented_tool_flags(python_readme)
        self.assertEqual(
            documented_flags,
            live_flags,
            "python/README.md CLI flags drifted from generated_licenses_spdx_tool.py",
        )


def main() -> None:
    global _DOCS_ROOT_OVERRIDE
    parser = argparse.ArgumentParser(add_help=False)
    parser.add_argument("--docs-root", type=pathlib.Path)
    parsed, remaining = parser.parse_known_args()
    if parsed.docs_root is not None:
        _DOCS_ROOT_OVERRIDE = parsed.docs_root
    unittest.main(argv=[sys.argv[0], *remaining])


if __name__ == "__main__":
    main()
