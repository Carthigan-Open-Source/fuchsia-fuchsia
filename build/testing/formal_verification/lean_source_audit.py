# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Static Lean 4 source scanner for forbidden constructs.

Scans specification and proof `.lean` files for soundness-breaking constructs
(`axiom`, `opaque`, `unsafe`, `implemented_by`, `extern`, `native_decide`,
`partial`, and `sorry`-family placeholders) after replacing Lean line comments,
nested block comments, and string literals with whitespace while preserving
newlines for accurate line-number reporting.
"""

import os
import pathlib
import re
from collections.abc import Collection, Sequence

_SPEC_FORBIDDEN_CONSTRUCT_RE = re.compile(
    r"(?<![A-Za-z0-9_.'])(?:axiom|opaque|unsafe|implemented_by|extern|"
    r"native_decide|partial|admit|sorry|sorryAx|debug_sorry)(?![A-Za-z0-9_'])"
)

_PROOF_FORBIDDEN_CONSTRUCT_RE = re.compile(
    r"(?<![A-Za-z0-9_.'])(?:axiom|opaque|unsafe|implemented_by|extern|"
    r"native_decide|partial)(?![A-Za-z0-9_'])"
)

_PROOF_SORRY_CONSTRUCT_RE = re.compile(
    r"(?<![A-Za-z0-9_.'])(?:admit|sorry|sorryAx|debug_sorry)(?![A-Za-z0-9_'])"
)


def strip_lean_comments_and_strings(source: str) -> str:
    """Replaces Lean comments (`-- ...`, nested `/- ... -/`) and string literals with spaces, preserving newlines."""
    out: list[str] = []
    i = 0
    n = len(source)
    block_depth = 0
    in_line_comment = False
    in_string = False

    while i < n:
        ch = source[i]
        nxt = source[i + 1] if i + 1 < n else ""

        if in_line_comment:
            if ch == "\n":
                in_line_comment = False
                out.append("\n")
            else:
                out.append(" ")
            i += 1
            continue

        if block_depth > 0:
            if ch == "/" and nxt == "-":
                block_depth += 1
                out.append("  ")
                i += 2
            elif ch == "-" and nxt == "/":
                block_depth -= 1
                out.append("  ")
                i += 2
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue

        if in_string:
            if ch == "\\" and i + 1 < n:
                out.append("\n" if nxt == "\n" else "  ")
                i += 2
            elif ch == '"':
                in_string = False
                out.append(" ")
                i += 1
            elif ch == "\n":
                out.append("\n")
                i += 1
            else:
                out.append(" ")
                i += 1
            continue

        if ch == "/" and nxt == "-":
            block_depth = 1
            out.append("  ")
            i += 2
        elif ch == "-" and nxt == "-":
            in_line_comment = True
            out.append("  ")
            i += 2
        elif ch == '"':
            in_string = True
            out.append(" ")
            i += 1
        else:
            out.append(ch)
            i += 1

    return "".join(out)


def check_lean_files(
    spec_files: Collection[tuple[str, pathlib.Path]],
    proof_files: Collection[tuple[str, pathlib.Path]],
    allow_sorry: bool = False,
) -> None:
    """Scans `(display_path, path)` pairs for forbidden Lean constructs."""
    for rel_path, lean_file in spec_files:
        stripped = strip_lean_comments_and_strings(
            lean_file.read_text(encoding="utf-8")
        )
        m = _SPEC_FORBIDDEN_CONSTRUCT_RE.search(stripped)
        if m:
            line_no = stripped[: m.start()].count("\n") + 1
            raise ValueError(
                f"Forbidden construct `{m.group(0)}` found in "
                f"`{rel_path}:{line_no}`."
            )

    for rel_path, lean_file in proof_files:
        stripped = strip_lean_comments_and_strings(
            lean_file.read_text(encoding="utf-8")
        )
        m = _PROOF_FORBIDDEN_CONSTRUCT_RE.search(stripped)
        if m:
            line_no = stripped[: m.start()].count("\n") + 1
            raise ValueError(
                f"Forbidden construct `{m.group(0)}` found in "
                f"`{rel_path}:{line_no}`."
            )
        if not allow_sorry:
            m_sorry = _PROOF_SORRY_CONSTRUCT_RE.search(stripped)
            if m_sorry:
                line_no = stripped[: m_sorry.start()].count("\n") + 1
                raise ValueError(
                    f"Forbidden `{m_sorry.group(0)}` found in "
                    f"`{rel_path}:{line_no}`."
                )


def check_forbidden_lean_source_files(
    spec_paths: Sequence[pathlib.Path],
    proof_paths: Sequence[pathlib.Path],
    allow_sorry: bool = False,
) -> None:
    """Rejects forbidden Lean constructs directly in source spec and proof paths."""
    check_lean_files(
        spec_files=tuple((str(p), p) for p in spec_paths),
        proof_files=tuple((str(p), p) for p in proof_paths),
        allow_sorry=allow_sorry,
    )


def logical_abspath(path: pathlib.Path) -> pathlib.Path:
    """Returns a lexical absolute path without dereferencing symlinks."""
    return pathlib.Path(os.path.abspath(str(path)))


def resolve_runfiles_path(
    raw_path: str,
    *,
    script_file: str,
    runfiles_dir_name: str,
) -> pathlib.Path:
    """Resolves a workspace or Bazel runfiles path without dereferencing symlinks."""
    path = pathlib.Path(raw_path)
    if path.exists():
        return logical_abspath(path)
    if path.is_absolute():
        return path

    candidates: list[pathlib.Path] = []
    for env_var in ("RUNFILES_DIR", "TEST_SRCDIR"):
        if runfiles_root := os.environ.get(env_var):
            candidates.append(pathlib.Path(runfiles_root) / "_main" / raw_path)
            candidates.append(pathlib.Path(runfiles_root) / raw_path)

    script_logical = logical_abspath(pathlib.Path(script_file))
    if len(script_logical.parents) >= 4:
        candidates.append(script_logical.parents[3] / raw_path)
    candidates.append(
        pathlib.Path(f"{runfiles_dir_name}.runfiles/_main") / raw_path
    )

    for candidate in candidates:
        if candidate.exists():
            return logical_abspath(candidate)
    return logical_abspath(path)
