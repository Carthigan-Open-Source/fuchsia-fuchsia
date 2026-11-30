#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
#
# IMPORTANT: This script should not depend on any Bazel workspace setup
# or specific environment. Only depend on standard Python3 modules
# and assume a minimum of Python3.8 is being used.

"""Generate the final version of @rules_fuchsia for OOT projects.

This script does the following:

- Copy //build/bazel_sdk/bazel_rules_fuchsia to ${output_dir}

- Change all instances of `@fuchsia_rules_common//` to `//fuchsia_rules_common/`
  in the copied Bazel files from the previous step.

- Copy //build/bazel_sdk/fuchsia_rules_common to ${output_dir}/fuchsia_rules_common

- Strip in-tree `# LINT.IfChange` / `# LINT.ThenChange` comment directives from
  exported files so out-of-tree consumers do not hit broken cross-repo IFTTT
  references.

- Modify ${output_dir}/MODULE.bazel to remove section between markers
  '# BEGIN_FUCHSIA_IN_TREE_ONLY' and '# END_FUCHSIA_IN_TREE_ONLY'

This should ensure that the resulting output directory is a self-contained version of
@rules_fuchsia that can be used as-is in out-of-tree Bazel projects.
"""

import argparse
import os
import re
import shutil
import subprocess
import sys
from pathlib import Path

_SCRIPT_DIR = os.path.dirname(__file__)

_EXCLUDED_DIR_NAMES = frozenset({".agents", "skills"})
_EXCLUDED_FILE_NAMES = frozenset({"README.md"})
_BAZEL_FILE_SUFFIXES = (".bzl", ".bazel")
_IFTTT_STRIP_SUFFIXES = (
    ".bzl",
    ".bazel",
    ".bzlmod",
    ".gn",
    ".py",
    ".sh",
    ".template",
    ".tmpl",
)
_LINT_IFTTT_RE = re.compile(
    r"^[ \t]*#[ \t]*LINT\.(?:IfChange|ThenChange)\b(?:[ \t]*\((?P<rest>.*))?"
)


def copy_tree(from_dir: Path, to_dir: Path) -> set[Path]:
    """Copy a directory tree into another one, returns set of inputs.

    Excludes `.agents/` and `skills/` directories as well as `README.md` files,
    which are for in-tree development and should not be exported to
    `@rules_fuchsia`.
    """
    result: set[Path] = set()
    for root, dirnames, filenames in os.walk(from_dir):
        dirnames[:] = [d for d in dirnames if d not in _EXCLUDED_DIR_NAMES]
        for filename in filenames:
            if filename in _EXCLUDED_FILE_NAMES:
                continue
            src_path = Path(root) / filename
            dst_path = to_dir / os.path.relpath(src_path, from_dir)
            dst_path.parent.mkdir(parents=True, exist_ok=True)
            result.add(src_path)
            shutil.copy2(src_path, dst_path)
    return result


def remove_marked_section_lines(
    content: str, start_marker: str, end_marker: str
) -> str:
    """Remove all lines in |content| between those containing |start_marker| and |end_marker|."""
    lines: list[str] = []
    found_omitted_section = False
    in_omitted_section = False
    # Split strictly on '\n' rather than str.splitlines() to avoid splitting on
    # Unicode line separators (e.g. U+2028/U+2029) inside comment lines.
    for line in content.split("\n"):
        if in_omitted_section:
            if end_marker in line:
                in_omitted_section = False
        else:
            if start_marker in line:
                in_omitted_section = True
                found_omitted_section = True
            else:
                lines.append(line)

    assert (
        found_omitted_section
    ), f"\n\nMissing [{start_marker}] marker from:\n{content}\n"
    assert (
        not in_omitted_section
    ), f"\n\nMissing [{end_marker}] marker from:\n{content}\n"

    return "\n".join(lines)


def _strip_ifttt_directives(content: str, filepath: Path) -> str:
    """Remove `# LINT.IfChange` and `# LINT.ThenChange` comment directives."""
    # Split strictly on '\n' rather than str.splitlines() so Unicode line
    # separators (e.g. U+2028/U+2029) or bare '\r' inside a comment cannot
    # split a directive comment line into uncommented code.
    kept_lines: list[str] = []
    in_multiline_directive = False
    for line in content.split("\n"):
        if in_multiline_directive:
            if not line.lstrip(" \t").startswith("#"):
                raise ValueError(
                    f"Unterminated multiline LINT directive in {filepath}"
                )
            if ")" in line:
                in_multiline_directive = False
            continue

        if (match := _LINT_IFTTT_RE.match(line)) is not None:
            args_rest = match.group("rest")
            if args_rest is not None and ")" not in args_rest:
                in_multiline_directive = True
            continue

        kept_lines.append(line)

    if in_multiline_directive:
        raise ValueError(f"Unterminated multiline LINT directive in {filepath}")

    return "\n".join(kept_lines)


def main() -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawTextHelpFormatter
    )
    parser.add_argument(
        "--output-dir", required=True, type=Path, help="Output directory path."
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        help="Fuchsia source directory (auto-detected).",
    )
    parser.add_argument(
        "--buildifier",
        type=Path,
        help="Path to host buildifier tool, if available.",
    )
    parser.add_argument(
        "--stamp", type=Path, help="Optional output stamp path."
    )
    parser.add_argument(
        "--depfile", type=Path, help="Ninja output depfile path."
    )
    args = parser.parse_args()

    fuchsia_dir = args.fuchsia_dir
    if not fuchsia_dir:
        fuchsia_dir = Path(_SCRIPT_DIR, "../../..")

    output_dir = args.output_dir.resolve()
    if output_dir.exists():
        shutil.rmtree(output_dir)

    # Step 1: copy bazel_rules_fuchsia to output_dir
    depfile_inputs: set[Path] = copy_tree(
        fuchsia_dir / "build/bazel_sdk/bazel_rules_fuchsia", output_dir
    )

    # Step 2: copy fuchsia_rules_common to output_dir/fuchsia_rules_common
    depfile_inputs |= copy_tree(
        fuchsia_dir / "build/bazel_sdk/fuchsia_rules_common",
        output_dir / "fuchsia_rules_common",
    )

    # Step 3: Substitute @fuchsia_rules_common// with @rules_fuchsia//fuchsia_rules_common/
    # in Bazel files and strip in-tree LINT.IfChange/LINT.ThenChange directives.
    modified_bazel_files: list[Path] = []
    for rootdir, _dirnames, filenames in os.walk(output_dir):
        for filename in filenames:
            is_bazel_file = filename.endswith(_BAZEL_FILE_SUFFIXES)
            if not is_bazel_file and not filename.endswith(
                _IFTTT_STRIP_SUFFIXES
            ):
                continue
            filepath = Path(rootdir) / filename
            with filepath.open("r", encoding="utf-8", newline="") as f:
                original_content = f.read()
            content = original_content
            if is_bazel_file and "@fuchsia_rules_common" in content:
                content = content.replace(
                    "@fuchsia_rules_common//:",
                    "@rules_fuchsia//fuchsia_rules_common:",
                ).replace(
                    "@fuchsia_rules_common//",
                    "@rules_fuchsia//fuchsia_rules_common/",
                )
            if "LINT." in content:
                content = _strip_ifttt_directives(content, filepath)
            if content != original_content:
                with filepath.open("w", encoding="utf-8", newline="") as f:
                    f.write(content)
                if is_bazel_file:
                    modified_bazel_files.append(filepath)

    # Step 4: modify MODULE.bazel to remove specific segment.
    module_bazel_path = output_dir / "MODULE.bazel"
    with module_bazel_path.open("r", encoding="utf-8", newline="") as f:
        module_bazel_content = f.read()
    with module_bazel_path.open("w", encoding="utf-8", newline="") as f:
        f.write(
            remove_marked_section_lines(
                module_bazel_content,
                "BEGIN_FUCHSIA_IN_TREE_ONLY",
                "END_FUCHSIA_IN_TREE_ONLY",
            )
        )
    if module_bazel_path not in modified_bazel_files:
        modified_bazel_files.append(module_bazel_path)

    # Step 5: Reformat modified Bazel files using buildifier, if available.
    if args.buildifier and modified_bazel_files:
        subprocess.run(
            [str(args.buildifier.resolve()), "-mode=fix", "-lint=off"]
            + [str(p) for p in sorted(modified_bazel_files)],
            check=True,
        )

    if args.depfile:
        assert args.stamp, "--depfile requires --stamp path."
        args.depfile.parent.mkdir(parents=True, exist_ok=True)
        inputs = sorted([str(p) for p in depfile_inputs])
        args.depfile.write_text(f"{args.stamp}: {' '.join(inputs)}\n")

    if args.stamp:
        args.stamp.parent.mkdir(parents=True, exist_ok=True)
        args.stamp.write_text("")

    return 0


if __name__ == "__main__":
    sys.exit(main())
