#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Driver script for running clang-tidy in SHAC and parsing diagnostics.

Accepts repository-relative C/C++ source and header file paths, resolves
companion translation units for standalone modified headers, invokes clang-tidy
concurrently, and emits deduplicated JSON findings to stdout.
"""

import argparse
import bisect
import concurrent.futures
import json
import os
import pathlib
import re
import subprocess
import sys
import tempfile
from collections import abc
from typing import Any

import yaml

_CPP_EXTENSIONS = (".c", ".cc", ".cpp")
_HEADER_EXTENSIONS = (".h", ".hh", ".hpp")
_COMPANION_SUFFIXES = (".cc", ".cpp", ".c", "_test.cc", "_unittest.cc")


def _candidate_companion_stems(header: str) -> abc.Sequence[str]:
    """Returns candidate path stems (without extension) for a header's companion source."""
    posix = pathlib.PurePosixPath(header)
    stem = posix.stem
    parent = posix.parent
    base_stems = (
        str(parent / stem),
        str(parent / "src" / stem),
    )
    parts = posix.parts
    if "include" not in parts:
        return base_stems

    idx = parts.index("include")
    pkg_dir = (
        pathlib.PurePosixPath(*parts[:idx])
        if idx > 0
        else pathlib.PurePosixPath(".")
    )
    sub_parts = parts[idx + 1 : -1]
    include_stems = (
        (
            str(pkg_dir / stem),
            str(pkg_dir / "src" / stem),
            str(pkg_dir.joinpath("src", *sub_parts, stem)),
        )
        if sub_parts
        else (
            str(pkg_dir / stem),
            str(pkg_dir / "src" / stem),
        )
    )
    return (*base_stems, *include_stems)


def resolve_files_to_check(
    root: pathlib.Path,
    cpp_files: abc.Sequence[str],
    header_files: abc.Sequence[str],
) -> abc.Sequence[str]:
    """Determines compilation units to pass to clang-tidy."""
    if not header_files:
        return tuple(cpp_files)

    files_to_check = list(cpp_files)
    checked_set = set(files_to_check)
    for h in header_files:
        candidate_stems = _candidate_companion_stems(h)
        if any(
            (stem + ext) in checked_set
            for stem in candidate_stems
            for ext in _COMPANION_SUFFIXES
        ):
            continue

        target_to_run = next(
            (
                stem + ext
                for stem in candidate_stems
                for ext in _COMPANION_SUFFIXES
                if (root / (stem + ext)).is_file()
            ),
            h,
        )
        if target_to_run not in checked_set:
            checked_set.add(target_to_run)
            files_to_check.append(target_to_run)

    return tuple(files_to_check)


def build_base_cmd(
    clang_tidy_bin: str,
    build_dir: str,
    header_files: abc.Sequence[str],
) -> abc.Sequence[str]:
    """Constructs the base clang-tidy command."""
    header_flag = (
        f"--header-filter=(^|/)({'|'.join(re.escape(h) for h in header_files)})$"
        if header_files
        else "--header-filter="
    )
    return (
        clang_tidy_bin,
        "-p",
        build_dir,
        "-quiet",
        header_flag,
    )


def _resolve_matched_file(
    file_part: str,
    abs_to_target: abc.Mapping[str, str],
    norm_build_dir: str,
    scm_root: str,
) -> str | None:
    """Resolves a clang-tidy diagnostic path to a repository-relative path."""
    candidates = (
        (os.path.normpath(file_part),)
        if file_part.startswith("/")
        else (
            os.path.normpath(os.path.join(norm_build_dir, file_part)),
            os.path.normpath(os.path.join(scm_root, file_part)),
        )
    )
    for cand in candidates:
        if cand in abs_to_target:
            return abs_to_target[cand]
    return None


class _LineIndex:
    """Maps 0-based byte offsets to 1-based (line, byte_col) pairs."""

    def __init__(self, content: bytes) -> None:
        self.content = content
        starts = [0]
        pos = 0
        while (nl := content.find(b"\n", pos)) != -1:
            starts.append(nl + 1)
            pos = nl + 1
        self._starts = starts

    def line_col(self, offset: int) -> tuple[int, int]:
        clamped = max(0, min(offset, len(self.content)))
        line_idx = bisect.bisect_right(self._starts, clamped) - 1
        return (line_idx + 1, clamped - self._starts[line_idx] + 1)

    def line_bounds(self, line: int) -> tuple[int, int]:
        """Returns [start, end) byte offsets for a 1-based line number."""
        start = self._starts[line - 1]
        end = (
            self._starts[line]
            if line < len(self._starts)
            else len(self.content)
        )
        return (start, end)


def _parse_offset(value: object) -> int | None:
    """Parses a non-negative integer YAML scalar loaded by yaml.BaseLoader."""
    if isinstance(value, str) and value.isascii() and value.isdigit():
        return int(value)
    return None


def _is_utf8_continuation(content: bytes, offset: int) -> bool:
    return offset < len(content) and (content[offset] & 0xC0) == 0x80


def _next_char_offset(content: bytes, offset: int) -> int:
    if offset >= len(content) or content[offset : offset + 1] == b"\n":
        return offset
    end = offset + 1
    # Advance past UTF-8 continuation bytes so end_col never lands mid-codepoint.
    while _is_utf8_continuation(content, end):
        end += 1
    return end


def _extract_edits(
    raw_replacements: Any,
    matched_file: str,
    index: _LineIndex,
    abs_to_target: abc.Mapping[str, str],
    build_dir: str,
    scm_root: str,
) -> list[dict[str, object]] | None:
    """Extracts validated same-file non-overlapping clang-tidy Replacements as edits."""
    if not isinstance(raw_replacements, abc.Sequence) or isinstance(
        raw_replacements, (str, bytes)
    ):
        return None
    if not raw_replacements:
        return None

    content = index.content
    parsed: list[tuple[int, int, str]] = []
    for repl in raw_replacements:
        if not isinstance(repl, dict):
            return None
        repl_file = _resolve_matched_file(
            str(repl.get("FilePath", "")),
            abs_to_target,
            build_dir,
            scm_root,
        )
        # shac findings only support edits within a single file.
        if repl_file != matched_file:
            return None
        offset = _parse_offset(repl.get("Offset"))
        length = _parse_offset(repl.get("Length"))
        text = repl.get("ReplacementText")
        if (
            offset is None
            or length is None
            or not isinstance(text, str)
            or offset + length > len(content)
        ):
            return None
        end = offset + length
        if _is_utf8_continuation(content, offset) or _is_utf8_continuation(
            content, end
        ):
            return None
        try:
            encoded = text.encode("utf-8")
        except UnicodeEncodeError:
            return None
        if encoded == content[offset:end]:
            continue
        parsed.append((offset, length, text))

    if not parsed:
        return None

    parsed.sort(key=lambda r: (r[0], r[1], r[2]))
    prev_end = -1
    prev_empty = False
    edits: list[dict[str, object]] = []
    for offset, length, text in parsed:
        # Reject overlapping edits and two zero-length insertions at the same
        # cursor, matching shac's edit overlap validation.
        if offset < prev_end or (
            length == 0 and prev_empty and offset == prev_end
        ):
            return None
        end = offset + length
        start_line, start_col = index.line_col(offset)
        end_line, end_col = index.line_col(end)
        # Ensure all touched lines are valid UTF-8 so SARIF column conversion
        # and zero-length insertion expansion never encounter invalid UTF-8 bytes.
        span_start, _ = index.line_bounds(start_line)
        span_end = (
            end
            if end_col == 1 and end_line > start_line
            else index.line_bounds(end_line)[1]
        )
        try:
            content[span_start:span_end].decode("utf-8")
        except UnicodeDecodeError:
            return None
        edits.append(
            {
                "line": start_line,
                "col": start_col,
                "end_line": end_line,
                "end_col": end_col,
                "replacement": text,
            }
        )
        prev_end = end
        prev_empty = length == 0

    return edits


def _find_diagnostic_range(
    raw_ranges: Any,
    matched_file: str,
    file_offset: int,
    content_len: int,
    abs_to_target: abc.Mapping[str, str],
    build_dir: str,
    scm_root: str,
) -> tuple[int, int] | None:
    if not isinstance(raw_ranges, abc.Sequence) or isinstance(
        raw_ranges, (str, bytes)
    ):
        return None
    for r in raw_ranges:
        if not isinstance(r, dict):
            continue
        range_file = _resolve_matched_file(
            str(r.get("FilePath", "")),
            abs_to_target,
            build_dir,
            scm_root,
        )
        offset = _parse_offset(r.get("FileOffset"))
        length = _parse_offset(r.get("Length"))
        if (
            range_file == matched_file
            and offset is not None
            and length is not None
            and length > 0
            and offset <= file_offset < offset + length
            and offset + length <= content_len
        ):
            return (offset, offset + length)
    return None


def parse_clang_tidy_fixes(
    fixes_docs: abc.Sequence[str],
    affected_targets: abc.Sequence[str],
    build_dir: str,
    scm_root: str,
) -> abc.Sequence[dict[str, object]]:
    """Parses clang-tidy --export-fixes YAML strings into deduplicated findings."""
    norm_scm_root = os.path.normpath(scm_root)
    norm_build_dir = os.path.normpath(build_dir)
    abs_to_target = {
        os.path.normpath(os.path.join(norm_scm_root, t)): t
        for t in affected_targets
    }

    line_indices: dict[str, _LineIndex] = {}

    def _get_line_index(relpath: str) -> _LineIndex | None:
        if relpath not in line_indices:
            full_path = os.path.join(norm_scm_root, relpath)
            try:
                content = pathlib.Path(full_path).read_bytes()
            except FileNotFoundError:
                return None
            line_indices[relpath] = _LineIndex(content)
        return line_indices[relpath]

    emitted: set[tuple[object, ...]] = set()
    findings: list[dict[str, object]] = []

    for doc_text in fixes_docs:
        if not doc_text:
            continue
        try:
            # clang-tidy emits YAML 1.2 and leaves YAML 1.1 boolean words like
            # `on` unquoted in ReplacementText, which safe_load would turn into
            # Python bools. BaseLoader keeps every scalar a string.
            parsed = yaml.load(doc_text, Loader=yaml.BaseLoader)
        except yaml.YAMLError:
            continue
        if not isinstance(parsed, dict):
            continue
        diagnostics = parsed.get("Diagnostics") or []
        if any(
            isinstance(d, dict)
            and d.get("DiagnosticName") == "clang-diagnostic-error"
            for d in diagnostics
        ):
            continue

        for diag in diagnostics:
            if not isinstance(diag, dict):
                continue
            diag_name = diag.get("DiagnosticName", "")
            diag_msg = diag.get("DiagnosticMessage")
            if not isinstance(diag_msg, dict):
                continue

            diag_build_dir = os.path.normpath(
                str(diag.get("BuildDirectory") or norm_build_dir)
            )
            file_part = str(diag_msg.get("FilePath", ""))
            matched_file = _resolve_matched_file(
                file_part,
                abs_to_target,
                diag_build_dir,
                norm_scm_root,
            )
            if not matched_file:
                continue

            raw_message = str(diag_msg.get("Message", ""))
            msg = f"{raw_message} [{diag_name}]" if diag_name else raw_message
            file_offset = _parse_offset(diag_msg.get("FileOffset"))
            index = _get_line_index(matched_file)

            if file_offset is not None and index is not None:
                diag_range = _find_diagnostic_range(
                    diag_msg.get("Ranges") or (),
                    matched_file,
                    file_offset,
                    len(index.content),
                    abs_to_target,
                    diag_build_dir,
                    norm_scm_root,
                )
                if diag_range is not None:
                    start_offset, end_offset = diag_range
                else:
                    start_offset = file_offset
                    end_offset = _next_char_offset(index.content, file_offset)

                edits = _extract_edits(
                    diag_msg.get("Replacements") or (),
                    matched_file,
                    index,
                    abs_to_target,
                    diag_build_dir,
                    norm_scm_root,
                )

                line_num, col_num = index.line_col(start_offset)
                end_line, end_col = index.line_col(end_offset)
                edits_key = (
                    tuple(
                        (
                            e["line"],
                            e["col"],
                            e["end_line"],
                            e["end_col"],
                            e["replacement"],
                        )
                        for e in edits
                    )
                    if edits
                    else ()
                )
                key: tuple[object, ...] = (
                    matched_file,
                    line_num,
                    col_num,
                    end_line,
                    end_col,
                    msg,
                    edits_key,
                )
                if key not in emitted:
                    emitted.add(key)
                    finding: dict[str, object] = {
                        "message": msg,
                        "filepath": matched_file,
                        "line": line_num,
                        "col": col_num,
                        "end_line": end_line,
                        "end_col": end_col,
                    }
                    if edits:
                        finding["edits"] = edits
                    findings.append(finding)
            else:
                key = (matched_file, 0, 0, 0, 0, msg, ())
                if key not in emitted:
                    emitted.add(key)
                    findings.append(
                        {
                            "message": msg,
                            "filepath": matched_file,
                        }
                    )

    return tuple(findings)


def main(argv: abc.Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--clang-tidy", required=True, help="Path to clang-tidy"
    )
    parser.add_argument("--build-dir", required=True, help="Build directory")
    parser.add_argument("--root", required=True, help="SCM root directory")
    parser.add_argument(
        "files", nargs="*", help="Affected C/C++ source and header files"
    )
    args = parser.parse_args(argv)

    compile_commands = pathlib.Path(args.build_dir) / "compile_commands.json"
    if not compile_commands.is_file():
        print(json.dumps([]))
        return 0

    cpp_files = tuple(f for f in args.files if f.endswith(_CPP_EXTENSIONS))
    header_files = tuple(
        f for f in args.files if f.endswith(_HEADER_EXTENSIONS)
    )
    if not cpp_files and not header_files:
        print(json.dumps([]))
        return 0

    root_path = pathlib.Path(args.root)
    files_to_check = resolve_files_to_check(root_path, cpp_files, header_files)
    base_cmd = build_base_cmd(args.clang_tidy, args.build_dir, header_files)

    with tempfile.TemporaryDirectory() as fixes_dir:
        fixes_root = pathlib.Path(fixes_dir)

        def _run_one(item: tuple[int, str]) -> tuple[str, str]:
            idx, filepath = item
            fixes_path = fixes_root / f"{idx}.yaml"
            proc = subprocess.run(
                (*base_cmd, f"--export-fixes={fixes_path}", filepath),
                cwd=args.root,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                errors="replace",
                check=False,
            )
            try:
                fixes_text = fixes_path.read_text(encoding="utf-8")
            except (FileNotFoundError, UnicodeDecodeError):
                # Skip unreadable YAML rather than decoding with replacement
                # characters that could corrupt ReplacementText.
                fixes_text = ""
            return (proc.stdout, fixes_text)

        with concurrent.futures.ThreadPoolExecutor() as executor:
            results = tuple(executor.map(_run_one, enumerate(files_to_check)))

    skipped_count = 0
    valid_fixes: list[str] = []
    for stdout, fixes_text in results:
        # Check stdout in addition to parse_clang_tidy_fixes()'s YAML check
        # because clang-tidy may abort before writing --export-fixes on compile
        # errors.
        if stdout and "[clang-diagnostic-error]" in stdout:
            skipped_count += 1
            continue
        if fixes_text:
            valid_fixes.append(fixes_text)

    if skipped_count:
        unit = "file" if skipped_count == 1 else "files"
        print(
            f"Skipped {skipped_count} {unit} due to compilation errors "
            "(missing generated headers or unbuilt targets); "
            "run 'fx build' for full clang-tidy analysis.",
            file=sys.stderr,
        )

    findings = parse_clang_tidy_fixes(
        fixes_docs=valid_fixes,
        affected_targets=(*cpp_files, *header_files),
        build_dir=args.build_dir,
        scm_root=args.root,
    )
    print(json.dumps(findings))
    return 0


if __name__ == "__main__":
    sys.exit(main())
