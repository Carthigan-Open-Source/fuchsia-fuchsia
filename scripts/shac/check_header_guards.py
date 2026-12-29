#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Script to check C and C++ file header guards.

This script accepts a list of file or directory arguments. If a given
path is a file, it runs the checker on it. If the path is a directory,
it runs the checker on all .h files in that directory.

Supports:
  --fix: Updates header guards in-place using atomic file writes.
  --emit: Prints the corrected file content to stdout without writing to disk
          (used by SHAC formatters running in read-only sandboxes).
  --root: Sets the repository root against which relative paths are resolved.
"""

import argparse
import collections
import dataclasses
import json
import os
import pathlib
import re
import shutil
import sys
import tempfile
from collections.abc import Collection, Sequence

# Prefixes that are stripped or adjusted to form canonical header guards.
_SYSROOT_PREFIXES = frozenset({"ZIRCON_THIRD_PARTY_ULIB_MUSL_INCLUDE"})
_SYSROOT_PREFIX_PATTERN = re.compile(
    "^(" + "|".join(sorted(_SYSROOT_PREFIXES)) + ")_"
)

_PUBLIC_PREFIXES = frozenset(
    {
        "ZIRCON_SYSTEM_PUBLIC",
        "ZIRCON_SYSTEM_ULIB_.*_INCLUDE",
        "SDK(_.*_INCLUDE)?",
    }
)
_PUBLIC_PREFIX_PATTERN = re.compile(
    "^(" + "|".join(sorted(_PUBLIC_PREFIXES)) + ")_"
)

_PRAGMA_ONCE_PATTERN = re.compile(r"^\s*#\s*pragma\s+once\b")
_DISALLOWED_HEADER_CHARACTERS = re.compile(r"[^A-Z0-9_]")
_IFNDEF_PATTERN = re.compile(r"^\s*#\s*ifndef\s+(\S+)")
_DEFINE_PATTERN = re.compile(r"^\s*#\s*define\s+(\S+)")
_ENDIF_PATTERN = re.compile(r"^\s*#\s*endif\b")


class HeaderGuardError(Exception):
    """Base exception for header guard errors."""

    def __init__(self, message: str, *, line: int | None = None) -> None:
        super().__init__(message)
        self.line = line


class HeaderGuardFixError(HeaderGuardError, ValueError):
    """Raised when file content cannot be safely fixed."""


@dataclasses.dataclass(frozen=True)
class _HeaderGuardEdit:
    """A single shac-compatible edit targeting a file span or whole file."""

    replacement: str
    line: int | None = None
    col: int | None = None
    end_line: int | None = None
    end_col: int | None = None

    def to_dict(self) -> dict[str, object]:
        result: dict[str, object] = {"replacement": self.replacement}
        if self.line is not None:
            result["line"] = self.line
        if self.col is not None:
            result["col"] = self.col
        if self.end_line is not None:
            result["end_line"] = self.end_line
        if self.end_col is not None:
            result["end_col"] = self.end_col
        return result


@dataclasses.dataclass(frozen=True)
class _HeaderGuardFix:
    """Line-anchored header guard finding with surgical non-overlapping edits."""

    edits: tuple[_HeaderGuardEdit, ...]
    line: int | None = None
    end_line: int | None = None


def _split_lf_lines(content: str) -> list[str]:
    """Splits content after each '\\n', matching shac's line numbering."""
    if not content:
        return []
    parts = content.split("\n")
    lines = [p + "\n" for p in parts[:-1]]
    if parts[-1]:
        lines.append(parts[-1])
    return lines


def _fix_touches_non_utf8_lines(
    fix: _HeaderGuardFix,
    raw_bytes: bytes,
) -> bool:
    """Reports whether any edit replaces or inserts on an existing non-UTF-8 line."""
    if not raw_bytes:
        return False
    raw_lines = raw_bytes.split(b"\n")
    if not raw_lines[-1]:
        raw_lines.pop()
    num_lines = len(raw_lines)
    for edit in fix.edits:
        if edit.line is None:
            try:
                raw_bytes.decode("utf-8")
            except UnicodeDecodeError:
                return True
            continue
        end_line = edit.end_line if edit.end_line is not None else edit.line
        for line_num in range(edit.line, min(end_line, num_lines) + 1):
            try:
                raw_lines[line_num - 1].decode("utf-8")
            except UnicodeDecodeError:
                return True
    return False


def _eof_append_edit(
    lines: Sequence[str],
    text: str,
) -> _HeaderGuardEdit:
    """Builds an edit appending text at the end of a non-empty file."""
    if lines[-1].endswith("\n"):
        eof_line = len(lines) + 1
        return _HeaderGuardEdit(
            replacement=text,
            line=eof_line,
            col=1,
            end_line=eof_line,
            end_col=1,
        )
    # Replace the last line whole-line instead of computing an end-of-line
    # byte column or relying on shac's zero-length insertion expansion (which
    # leaves lines ending in '\r' unexpanded for Gerrit).
    return _HeaderGuardEdit(
        replacement=lines[-1] + "\n" + text,
        line=len(lines),
        end_line=len(lines),
    )


def _apply_edits(content: str, edits: Sequence[_HeaderGuardEdit]) -> str:
    """Applies sorted non-overlapping edits using shac's line/col semantics."""
    if not edits:
        return content

    # Match Go's strings.SplitAfter(content, "\n"): a trailing "\n" produces a
    # trailing "" sentinel element for EOF insertions.
    parts = content.split("\n")
    lines = [p + "\n" for p in parts[:-1]] + [parts[-1]]

    for edit in reversed(edits):
        if edit.line is None:
            return edit.replacement
        start_line = edit.line
        end_line = edit.end_line if edit.end_line is not None else start_line
        start_col = edit.col if edit.col is not None else 1
        start_bytes = lines[start_line - 1].encode("utf-8")
        end_bytes = lines[end_line - 1].encode("utf-8")
        end_col = (
            edit.end_col if edit.end_col is not None else len(end_bytes) + 1
        )

        prefix = start_bytes[: start_col - 1].decode("utf-8")
        suffix = end_bytes[end_col - 1 :].decode("utf-8")
        repl_parts = edit.replacement.split("\n")
        repl_lines = [p + "\n" for p in repl_parts[:-1]] + [repl_parts[-1]]
        repl_lines[0] = prefix + repl_lines[0]
        repl_lines[-1] = repl_lines[-1] + suffix
        lines[start_line - 1 : end_line] = repl_lines

    return "".join(lines)


def _adjust_for_location(header_guard: str) -> str:
    """Remove internal location prefixes from public and sysroot headers."""
    return _SYSROOT_PREFIX_PATTERN.sub(
        "SYSROOT_",
        _PUBLIC_PREFIX_PATTERN.sub("", header_guard, 1),
        1,
    )


def _header_guard_from_path(path: pathlib.Path, root: pathlib.Path) -> str:
    """Compute the canonical header guard from the file path relative to root."""
    try:
        relative_path = path.resolve().relative_to(root.resolve())
    except ValueError as e:
        # Avoid crashing on path resolution mismatches; provide clear diagnostic.
        raise HeaderGuardError(
            f"Path '{path}' is not within root '{root}'"
        ) from e

    upper_path = str(relative_path).upper()
    return _adjust_for_location(
        f"{_DISALLOWED_HEADER_CHARACTERS.sub('_', upper_path)}_"
    )


def _plan_header_guard_fix(
    content: str,
    expected_guard: str,
) -> _HeaderGuardFix:
    """Plans line-anchored surgical edits to fix header guards in content.

    Unlike blanket line-by-line regex replacements, this targets only the outer
    guard directives (first #ifndef/#define and final closing #endif), avoiding
    internal preprocessor checks such as '#ifndef __cplusplus' or feature macros.

    Raises:
        HeaderGuardFixError: If the header is malformed and cannot be safely fixed.
    """
    lines = _split_lf_lines(content)
    if not lines:
        return _HeaderGuardFix(
            edits=(
                _HeaderGuardEdit(
                    replacement=(
                        f"#ifndef {expected_guard}\n"
                        f"#define {expected_guard}\n\n"
                        f"#endif  // {expected_guard}\n"
                    )
                ),
            )
        )

    pragma_indices = tuple(
        index
        for index, line in enumerate(lines)
        if _PRAGMA_ONCE_PATTERN.match(line) is not None
    )
    if len(pragma_indices) > 1:
        # Multiple #pragma once indicates a malformed header that should not be auto-fixed.
        raise HeaderGuardFixError(
            "Multiple #pragma once directives indicate a malformed header that should not be auto-fixed.",
            line=pragma_indices[1] + 1,
        )

    # Convert #pragma once into standard Google/Fuchsia include guards.
    if pragma_indices:
        pragma_index = pragma_indices[0]
        pragma_line = pragma_index + 1
        if pragma_index == len(lines) - 1:
            return _HeaderGuardFix(
                line=pragma_line,
                end_line=pragma_line,
                edits=(
                    _HeaderGuardEdit(
                        replacement=(
                            f"#ifndef {expected_guard}\n"
                            f"#define {expected_guard}\n\n"
                            f"#endif  // {expected_guard}\n"
                        ),
                        line=pragma_line,
                        end_line=pragma_line,
                    ),
                ),
            )
        return _HeaderGuardFix(
            line=pragma_line,
            end_line=pragma_line,
            edits=(
                _HeaderGuardEdit(
                    replacement=(
                        f"#ifndef {expected_guard}\n#define {expected_guard}\n"
                    ),
                    line=pragma_line,
                    end_line=pragma_line,
                ),
                _eof_append_edit(
                    lines,
                    f"\n#endif  // {expected_guard}\n",
                ),
            ),
        )

    # Find the outer guard: first #ifndef and last #endif
    first_ifndef_index = None
    first_ifndef_macro = None
    for index, line in enumerate(lines):
        if (ifndef_match := _IFNDEF_PATTERN.match(line)) is not None:
            first_ifndef_index = index
            first_ifndef_macro = ifndef_match.group(1)
            break

    last_endif_index = None
    for index in range(len(lines) - 1, -1, -1):
        if _ENDIF_PATTERN.match(lines[index]) is not None:
            last_endif_index = index
            break

    if first_ifndef_index is not None and last_endif_index is not None:
        if first_ifndef_index >= last_endif_index:
            raise HeaderGuardFixError(
                f"Malformed header guard: #ifndef at line {first_ifndef_index + 1} "
                f"appears after #endif at line {last_endif_index + 1}.",
                line=first_ifndef_index + 1,
            )
        # Find matching or immediately following #define
        define_index = None
        for index in range(first_ifndef_index + 1, last_endif_index):
            if (
                define_match := _DEFINE_PATTERN.match(lines[index])
            ) is not None:
                if define_match.group(1) == first_ifndef_macro:
                    define_index = index
                    break
                if define_index is None:
                    define_index = index

        want_ifndef = f"#ifndef {expected_guard}\n"
        want_define = f"#define {expected_guard}\n"
        want_endif = f"#endif  // {expected_guard}\n"
        ifndef_line = first_ifndef_index + 1
        endif_line = last_endif_index + 1

        edits: list[_HeaderGuardEdit] = []
        if define_index is None:
            edits.append(
                _HeaderGuardEdit(
                    replacement=want_ifndef + want_define,
                    line=ifndef_line,
                    end_line=ifndef_line,
                )
            )
        else:
            define_line = define_index + 1
            ifndef_changed = lines[first_ifndef_index] != want_ifndef
            define_changed = lines[define_index] != want_define
            if (
                ifndef_changed
                and define_changed
                and define_index == first_ifndef_index + 1
            ):
                edits.append(
                    _HeaderGuardEdit(
                        replacement=want_ifndef + want_define,
                        line=ifndef_line,
                        end_line=define_line,
                    )
                )
            else:
                if ifndef_changed:
                    edits.append(
                        _HeaderGuardEdit(
                            replacement=want_ifndef,
                            line=ifndef_line,
                            end_line=ifndef_line,
                        )
                    )
                if define_changed:
                    edits.append(
                        _HeaderGuardEdit(
                            replacement=want_define,
                            line=define_line,
                            end_line=define_line,
                        )
                    )

        if lines[last_endif_index] != want_endif:
            edits.append(
                _HeaderGuardEdit(
                    replacement=want_endif,
                    line=endif_line,
                    end_line=endif_line,
                )
            )

        if not edits:
            return _HeaderGuardFix(edits=())
        return _HeaderGuardFix(
            line=edits[0].line,
            end_line=edits[0].end_line,
            edits=tuple(edits),
        )

    if first_ifndef_index is not None:
        raise HeaderGuardFixError(
            f"Malformed header guard: unmatched #ifndef at line {first_ifndef_index + 1}.",
            line=first_ifndef_index + 1,
        )

    if last_endif_index is not None:
        raise HeaderGuardFixError(
            f"Malformed header guard: unmatched #endif at line {last_endif_index + 1}.",
            line=last_endif_index + 1,
        )

    # If no existing header guard directives were found, insert at the top
    # after any leading license / block comments.
    insert_index = 0
    in_block_comment = False
    for index, line in enumerate(lines):
        stripped = line.strip()
        if in_block_comment:
            if "*/" in stripped:
                in_block_comment = False
            insert_index = index + 1
        elif stripped.startswith("/*"):
            if "*/" not in stripped:
                in_block_comment = True
            insert_index = index + 1
        elif stripped.startswith("//") or not stripped:
            insert_index = index + 1
        else:
            break

    if insert_index == len(lines):
        anchor_line = len(lines)
        return _HeaderGuardFix(
            line=anchor_line,
            end_line=anchor_line,
            edits=(
                _eof_append_edit(
                    lines,
                    (
                        f"#ifndef {expected_guard}\n"
                        f"#define {expected_guard}\n\n"
                        f"#endif  // {expected_guard}\n"
                    ),
                ),
            ),
        )

    insert_line = insert_index + 1
    if insert_index == len(lines) - 1 and not lines[-1].endswith("\n"):
        # Fold a single trailing code line without a newline into one whole-line
        # edit so two edits do not collide on the same line.
        return _HeaderGuardFix(
            line=insert_line,
            end_line=insert_line,
            edits=(
                _HeaderGuardEdit(
                    replacement=(
                        f"#ifndef {expected_guard}\n"
                        f"#define {expected_guard}\n\n"
                        f"{lines[-1]}\n\n"
                        f"#endif  // {expected_guard}\n"
                    ),
                    line=insert_line,
                    end_line=insert_line,
                ),
            ),
        )

    return _HeaderGuardFix(
        line=insert_line,
        end_line=insert_line,
        edits=(
            _HeaderGuardEdit(
                replacement=(
                    f"#ifndef {expected_guard}\n#define {expected_guard}\n\n"
                ),
                line=insert_line,
                col=1,
                end_line=insert_line,
                end_col=1,
            ),
            _eof_append_edit(
                lines,
                f"\n#endif  // {expected_guard}\n",
            ),
        ),
    )


def _generate_fixed_content(content: str, expected_guard: str) -> str:
    """Generates the corrected file content with standard header guards."""
    plan = _plan_header_guard_fix(content, expected_guard)
    return _apply_edits(content, plan.edits)


def _write_atomically(path: pathlib.Path, content: str) -> None:
    """Writes content to a tempfile in the target directory and renames atomically.

    This prevents file corruption if the process crashes or is interrupted mid-write.
    """
    temp_file_path = None
    try:
        with tempfile.NamedTemporaryFile(
            "w",
            encoding="utf-8",
            dir=path.parent,
            delete=False,
        ) as temp_file:
            temp_file_path = pathlib.Path(temp_file.name)
            temp_file.write(content)
        shutil.copymode(path, temp_file_path)
        temp_file_path.replace(path)
    finally:
        if temp_file_path is not None and temp_file_path.exists():
            temp_file_path.unlink()


def _check_file(
    path: pathlib.Path,
    root: pathlib.Path,
    fix_guards: bool,
    emit: bool,
    collision_tracker: dict[str, list[pathlib.Path]] | None = None,
    return_fix: bool = False,
) -> _HeaderGuardFix | None:
    """Check or format the header guard for a given header file."""
    if path.suffix != ".h":
        return None

    expected_guard = _header_guard_from_path(path, root)
    if collision_tracker is not None:
        collision_tracker[expected_guard].append(path)

    try:
        raw_bytes = path.read_bytes()
    except OSError as e:
        raise HeaderGuardError(f"Error reading {path}: {e}") from e

    has_non_utf8 = False
    try:
        content = raw_bytes.decode("utf-8")
    except UnicodeDecodeError:
        has_non_utf8 = True
        content = raw_bytes.decode("utf-8", errors="replace")
    lf_lines = _split_lf_lines(content)

    # Directives matching the expected guard
    ifndef_re = re.compile(rf"^#ifndef\s+{re.escape(expected_guard)}$")
    define_re = re.compile(rf"^#define\s+{re.escape(expected_guard)}$")
    endif_re = re.compile(
        rf"^#endif\s+(?://\s*|/\*\s*){re.escape(expected_guard)}(?:\s*\*/)?\s*$"
    )

    pragma_once_line: int | None = None
    found_ifndef = False
    found_define = False
    found_endif = False

    for index, raw_line in enumerate(lf_lines):
        line = raw_line.rstrip("\r\n")
        line_num = index + 1
        if _PRAGMA_ONCE_PATTERN.match(line) is not None:
            if pragma_once_line is not None:
                raise HeaderGuardError(
                    f"{path} contains multiple #pragma once",
                    line=line_num,
                )
            pragma_once_line = line_num

        if ifndef_re.match(line) is not None:
            if found_ifndef:
                raise HeaderGuardError(
                    f"{path} contains multiple ifndef header guards",
                    line=line_num,
                )
            found_ifndef = True

        if define_re.match(line) is not None:
            if found_define:
                raise HeaderGuardError(
                    f"{path} contains multiple define header guards",
                    line=line_num,
                )
            found_define = True

        if endif_re.match(line) is not None:
            if found_endif:
                raise HeaderGuardError(
                    f"{path} contains multiple endif header guards",
                    line=line_num,
                )
            found_endif = True

    if pragma_once_line is not None:
        if found_ifndef or found_define or found_endif:
            raise HeaderGuardError(
                f"{path} contains both #pragma once and header guards",
                line=pragma_once_line,
            )
        # If neither fixing nor emitting, #pragma once is accepted as valid.
        if not fix_guards and not emit and not return_fix:
            return None

    # Standard include guard match
    is_valid = found_ifndef and found_define and found_endif

    if is_valid:
        if emit:
            sys.stdout.write(content)
        return None

    # Guard needs fix or emission of corrected content.
    # In check mode, report the specific missing component.
    if not fix_guards and not emit and not return_fix:
        if not found_ifndef:
            raise HeaderGuardError(
                f"{path} missing #ifndef part of header guard (expected: {expected_guard})"
            )
        if not found_define:
            raise HeaderGuardError(
                f"{path} missing #define part of header guard (expected: {expected_guard})"
            )
        raise HeaderGuardError(
            f"{path} missing matching #endif comment (expected: #endif  // {expected_guard})"
        )

    if return_fix:
        fix = _plan_header_guard_fix(content, expected_guard)
        if not fix.edits:
            return None
        if has_non_utf8 and _fix_touches_non_utf8_lines(fix, raw_bytes):
            raise HeaderGuardError(
                f"{path} header guard needs fixing (expected: {expected_guard}), "
                "but automatic fix was omitted because a modified line contains "
                "non-UTF-8 bytes.",
                line=fix.line,
            )
        return fix

    # In fix or emit mode, generate the fixed content.
    fixed_content = _generate_fixed_content(content, expected_guard)

    if emit:
        sys.stdout.write(fixed_content)
        return None

    assert fix_guards
    try:
        _write_atomically(path, fixed_content)
        print(f"Fixed header guard in {path}")
    except OSError as e:
        raise HeaderGuardError(f"Error writing {path}: {e}") from e
    return None


def _find_header_files(
    dir_path: pathlib.Path,
) -> Collection[pathlib.Path]:
    """Finds all .h files in dir_path, pruning hidden and third_party directories."""
    headers = []
    for current_root, dirs, files in os.walk(dir_path):
        # Prune dot directories (e.g. .git) and third_party directories
        dirs[:] = [
            d for d in dirs if not d.startswith(".") and d != "third_party"
        ]
        for file_name in files:
            if file_name.endswith(".h"):
                headers.append(pathlib.Path(current_root) / file_name)
    return tuple(headers)


def _check_collisions(
    collision_tracker: dict[str, list[pathlib.Path]],
) -> None:
    """Checks whether multiple files share the same computed header guard."""
    collision_messages = []
    for header_guard, paths in collision_tracker.items():
        if len(paths) > 1:
            formatted_paths = "\n".join(f"    {path}" for path in paths)
            collision_messages.append(
                f"Multiple files could use {header_guard} as a header guard:\n{formatted_paths}"
            )
    if collision_messages:
        raise HeaderGuardError("\n".join(collision_messages))


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Check and fix C/C++ header guards."
    )
    parser.add_argument(
        "--fix",
        help="Correct wrong header guards in-place atomically.",
        action="store_true",
    )
    parser.add_argument(
        "--emit",
        help="Emit corrected file content to stdout without modifying disk.",
        action="store_true",
    )
    parser.add_argument(
        "--json",
        help="Emit JSON array of findings/edits to stdout without modifying disk.",
        action="store_true",
    )
    parser.add_argument(
        "--output",
        type=pathlib.Path,
        help="With --json, write the JSON array to this file instead of stdout.",
    )
    parser.add_argument(
        "--root",
        help="Root of the repository or checkout to calculate relative guards against.",
    )
    parser.add_argument(
        "paths",
        nargs="*",
        help="Files or directories to check/fix.",
    )

    args = parser.parse_args()

    default_root = pathlib.Path(__file__).resolve().parents[2]
    root = (
        pathlib.Path(args.root).resolve()
        if args.root
        else pathlib.Path(os.environ.get("FUCHSIA_DIR", default_root)).resolve()
    )

    if args.json:
        results: list[dict[str, object]] = []
        for path_arg in args.paths:
            path = pathlib.Path(path_arg)
            if not path.is_file():
                results.append(
                    {
                        "path": path_arg,
                        "error": f"Path does not exist: {path_arg}",
                    }
                )
                continue
            try:
                fix = _check_file(
                    path,
                    root,
                    fix_guards=False,
                    emit=False,
                    return_fix=True,
                )
                if fix is not None:
                    item: dict[str, object] = {
                        "path": path_arg,
                        "edits": [edit.to_dict() for edit in fix.edits],
                    }
                    if fix.line is not None:
                        item["line"] = fix.line
                    if fix.end_line is not None:
                        item["end_line"] = fix.end_line
                    results.append(item)
            except HeaderGuardError as e:
                error_item: dict[str, object] = {
                    "path": path_arg,
                    "error": str(e),
                }
                if e.line is not None:
                    error_item["line"] = e.line
                results.append(error_item)
        # Large batches of findings can exceed shac's limit on the size of a
        # subprocess's stdout, so allow writing JSON to a file instead.
        if args.output:
            args.output.write_text(json.dumps(results), encoding="utf-8")
        else:
            print(json.dumps(results))
        return 0

    collision_tracker: dict[str, list[pathlib.Path]] = collections.defaultdict(
        list
    )
    all_ok = True
    paths_to_check: list[pathlib.Path] = []

    for path_arg in args.paths:
        resolved_path = pathlib.Path(path_arg).resolve()
        if resolved_path.is_dir():
            paths_to_check.extend(_find_header_files(resolved_path))
        elif resolved_path.is_file():
            paths_to_check.append(resolved_path)
        else:
            print(f"Path does not exist: {resolved_path}", file=sys.stderr)
            all_ok = False

    for path in paths_to_check:
        try:
            _check_file(
                path,
                root,
                fix_guards=args.fix,
                emit=args.emit,
                collision_tracker=collision_tracker,
            )
        except HeaderGuardError as e:
            print(e, file=sys.stderr)
            all_ok = False

    try:
        _check_collisions(collision_tracker)
    except HeaderGuardError as e:
        print(e, file=sys.stderr)
        all_ok = False

    return 0 if all_ok else 1


if __name__ == "__main__":
    sys.exit(main())
