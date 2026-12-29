#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Merges SELinux policy fragments and optionally compiles them with checkpolicy.

Known limitations:
- Conditionals are supported, assuming standard formatting where `if (...) {`
  begins on the initial line and matching `}` closes the statement block.
"""

import argparse
import os
import re
import subprocess
import sys
import tempfile
from collections.abc import Collection, Sequence

# Merged policy files must not attempt to declare new initial SIDs, which have a fixed set of
# values and ordering that forms part of the ABI, defined by the Reference Policy.
_INITIAL_SID_REGEX = "sid[ \t\v]+[^ \t\v]+"
_INITIAL_SID_PATTERN = re.compile(f"^{_INITIAL_SID_REGEX}$")

# Lines in policy files that match these patterns must be grouped together in
# the order the patterns appear.
_ORDERED_POLICY_STATEMENT_REGEXS = (
    "class[ \t\v]+[^ \t\v]+",
    _INITIAL_SID_REGEX,
    "common[ \t\v]+[^ \t\v]+.*",
    "class[ \t\v]+[^ \t\v]+[ \t\v]+.*",
    "default_(user|role|type|range)[ \t\v]+[^ \t\v]+.*",
    "sensitivity[ \t\v]+[^ \t\v]+.*",
    "dominance[ \t\v]+[^ \t\v]+.*",
    "category[ \t\v]+[^ \t\v]+.*",
    "level[ \t\v]+[^ \t\v]+.*",
    "mlsconstrain[ \t\v]+[^ \t\v]+.*",
    "mlsvalidatetrans[ \t\v]+[^ \t\v]+.*",
    "policycap[ \t\v]+[^ \t\v]+.*",
    "attribute[ \t\v]+[^ \t\v]+.*",
    "bool[ \t\v]+[^ \t\v]+.*",
    "type[ \t\v]+[^ \t\v]+.*",
    "typealias[ \t\v]+[^ \t\v]+.*",
    "typeattribute[ \t\v]+[^ \t\v]+.*",
    "permissive[ \t\v]+[^ \t\v]+.*",
    "allow[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+.*",
    "neverallow[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+.*",
    "auditallow[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+.*",
    "dontaudit[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+.*",
    "allowxperm[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+[^ \t\v]+.*",
    "auditallowxperm[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+[^ \t\v]+.*",
    "dontauditxperm[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+[^ \t\v]+.*",
    "typebounds[ \t\v]+[^ \t\v]+.*",
    "type_transition[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+[^ \t\v]+",
    "type_member[ \t\v]+[^ \t\v]+.*",
    "type_change[ \t\v]+[^ \t\v]+.*",
    "type_transition[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v:]+([ \t\v]*:[ \t\v]*[^ \t\v]+)[ \t\v]+[^ \t\v]+[ \t\v]+.*",
    "range_transition[ \t\v]+[^ \t\v]+.*",
    r"if[ \t\v]*\(.*",
    "role[ \t\v]+[^ \t\v]+",
    "role[ \t\v]+[^ \t\v]+[ \t\v]+.*",
    "attribute_role[ \t\v]+[^ \t\v]+.*",
    "roleattribute[ \t\v]+[^ \t\v]+.*",
    "role_transition[ \t\v]+[^ \t\v]+.*$",
    "allow[ \t\v]+[^ \t\v]+[ \t\v]+[^ \t\v]+$",
    "user[ \t\v]+[^ \t\v]+.*$",
    "constrain[ \t\v]+[^ \t\v]+.*$",
    "validatetrans[ \t\v]+[^ \t\v]+.*$",
    "sid[ \t\v]+[^ \t\v]+[ \t\v]+.*$",
    "fs_use_xattr[ \t\v]+[^ \t\v]+.*$",
    "fs_use_trans[ \t\v]+[^ \t\v]+.*$",
    "fs_use_task[ \t\v]+[^ \t\v]+.*$",
    "genfscon[ \t\v]+[^ \t\v]+.*$",
    "portcon[ \t\v]+[^ \t\v]+.*$",
)

_ORDERED_POLICY_STATEMENT_PATTERNS = tuple(
    (regex, re.compile(f"^{regex}$", re.DOTALL))
    for regex in _ORDERED_POLICY_STATEMENT_REGEXS
)

# Regular expression for empty/comment-only lines to check that all meaningful
# lines matched a pattern.
_WHITESPACE_OR_COMMENT_PATTERN = re.compile("^[ \t]*(#.*)?$")


def extract_statements(content: str) -> list[str]:
    """Parses text policy content into a list of atomic statement strings.
    Multi-line `if (...) { ... } [else { ... }]` blocks are preserved intact as single entries,
    while standard policy statements are split line by line.

    For simplicity, we assume specific formatting of `if` statements in the policy files:
    1. The initial brace `{` is in the same line as the `if` statement, and
    2. Any `else` blocks start with the closing brace of the previous block.
    """
    statements = []
    current_block: list[str] = []
    brace_count = 0

    for line in content.splitlines():
        # Strip comments to count braces accurately.
        stripped = line.split("#", 1)[0].strip()

        if current_block:
            current_block.append(line)
            brace_count += stripped.count("{") - stripped.count("}")
            if brace_count <= 0:
                statements.append("\n".join(current_block))
                current_block = []
                brace_count = 0
        elif re.match(r"^if\s*\(", stripped) and "{" in stripped:
            brace_count = stripped.count("{") - stripped.count("}")
            if brace_count > 0:
                current_block.append(line)
            else:
                statements.append(line)
        else:
            statements.append(line)

    if current_block:
        statements.append("\n".join(current_block))

    return statements


def _filter_lines(
    lines: Collection[str], pattern: re.Pattern[str]
) -> Sequence[str]:
    return tuple(line for line in lines if pattern.match(line) is not None)


def _negative_filter_lines(
    lines: Collection[str], pattern: re.Pattern[str]
) -> Sequence[str]:
    return tuple(line for line in lines if pattern.match(line) is None)


def compile_text_policy_to_binary_policy(
    checkpolicy_executable_path: str,
    input_file_path: str,
    output_file_path: str,
    handle_unknown: str = "deny",
) -> None:
    """Compiles a text SELinux policy to a binary policy using checkpolicy.

    Captures stdout/stderr so expected libsepol warnings about unassigned
    initial SIDs do not spam build output on success, while still forwarding
    full diagnostics to stderr on failure.
    """
    cmd = [
        checkpolicy_executable_path,
        "--mls",  # Enable Multi-Level Security.
        "--sort",  # Sort ocontexts consistent with semanage behaviour.
        "--optimize",  # Optimize out redundant rules.
        "-c",
        "33",
        "--output",
        output_file_path,
        "--handle-unknown",
        handle_unknown,
        "-t",
        "selinux",
        input_file_path,
    ]
    result = subprocess.run(cmd, check=False, capture_output=True, text=True)
    if result.returncode != 0:
        if result.stdout:
            sys.stderr.write(result.stdout)
        if result.stderr:
            sys.stderr.write(result.stderr)
        raise subprocess.CalledProcessError(
            result.returncode,
            cmd,
            output=result.stdout,
            stderr=result.stderr,
        )


def merge_text_policies(
    initial_sids_path: str,
    input_file_paths: Sequence[str],
    output_file_path: str,
    handle_unknown: str = "deny",
) -> None:
    # Accumulate lines of input from all `input_file_paths` and sort them.
    unsorted_input_lines = set()
    for input_path in input_file_paths:
        with open(input_path, encoding="utf-8") as input_file:
            unsorted_input_lines.update(extract_statements(input_file.read()))
    input_lines = sorted(unsorted_input_lines)

    # Validate that no input lines attempted to create additional initial SIDs.
    if len(_filter_lines(input_lines, _INITIAL_SID_PATTERN)) != 0:
        raise ValueError("Policy attempts to define new initial SIDS")

    # Fetch the initial SIDs defined by the Reference Policy.
    with open(initial_sids_path, encoding="utf-8") as sids_file:
        initial_sids_lines = sids_file.read().splitlines()

    # Accumulate input lines grouped according to which statement pattern
    # they match. This step is required to ensure that `checkpolicy` will
    # compile the combined policy statements from all `input_file_paths`.
    policy_lines_from_input_files: list[str] = []
    for regex, matcher in _ORDERED_POLICY_STATEMENT_PATTERNS:
        matched_input_lines = _filter_lines(input_lines, matcher)

        if regex == _INITIAL_SID_REGEX:
            # Validate that no input lines attempted to create additional initial SIDs.
            if len(matched_input_lines) != 0:
                raise ValueError("Policy attempts to define new initial SIDS")

            # Put the SID definition lines in-place.
            matched_input_lines = _filter_lines(initial_sids_lines, matcher)

        policy_lines_from_input_files.extend(matched_input_lines)

    # Filter out empty or comment-only lines and count them. This will be
    # used to ensure that no meaningful lines are discarded when the policy
    # has been processed.
    expected_lines = frozenset(
        _negative_filter_lines(
            input_lines + initial_sids_lines, _WHITESPACE_OR_COMMENT_PATTERN
        )
    )
    expected_num_lines = len(expected_lines)

    # Ensure that no meaningful policy statements were discarded.
    actual_num_lines = len(policy_lines_from_input_files)
    if actual_num_lines != expected_num_lines:
        # If some statements were discarded, emit a diff to stderr and
        # `raise`.
        text_policy_set = frozenset(policy_lines_from_input_files)
        for found_but_unexpected_line in text_policy_set - expected_lines:
            print(f"< {found_but_unexpected_line}", file=sys.stderr)
        for expected_but_not_found_line in expected_lines - text_policy_set:
            print(f"> {expected_but_not_found_line}", file=sys.stderr)

        raise ValueError(
            f"Expected policy with {expected_num_lines} from {input_file_paths}, but filtered policy contains {actual_num_lines} lines"
        )

    with open(output_file_path, "w", encoding="utf-8") as output_file:
        # All policies must begin with a `# handle_unknown ...` clause. Tests
        # usually implement "default deny" and allow what is necessary.
        output_file.write(f"# handle_unknown {handle_unknown}\n")

        output_file.writelines(
            f"{line}\n" for line in policy_lines_from_input_files
        )


def parse_args(argv: Sequence[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(
        description="Merge SELinux policy fragments and optionally compile them."
    )
    parser.add_argument(
        "--source",
        help="Path to a standalone policy .conf file to compile directly.",
    )
    parser.add_argument(
        "--initial-sids",
        help="Path to initial_sids file (required when merging fragments).",
    )
    parser.add_argument(
        "--fragments-manifest",
        help="Path to manifest file containing list of fragment paths (one per line).",
    )
    parser.add_argument(
        "--inputs",
        nargs="*",
        default=[],
        help="Direct policy fragment files.",
    )
    parser.add_argument(
        "--checkpolicy",
        help="Path to checkpolicy binary. When set, compiles the policy to --output.",
    )
    parser.add_argument(
        "--output",
        required=True,
        help="Path to write the output (.conf, or binary policy if --checkpolicy is set).",
    )
    parser.add_argument(
        "--handle-unknown",
        default="deny",
        choices=["allow", "deny", "reject"],
        help="handle_unknown setting.",
    )
    parser.add_argument("--depfile", help="Path to write Ninja depfile.")
    args = parser.parse_args(argv)

    if args.source is not None:
        if args.initial_sids or args.fragments_manifest or args.inputs:
            parser.error(
                "--source cannot be combined with --initial-sids, "
                "--fragments-manifest, or --inputs"
            )
        if args.checkpolicy is None:
            parser.error("--source requires --checkpolicy")
    elif args.initial_sids is None:
        parser.error("--initial-sids is required unless --source is specified")

    return args


def _write_depfile(
    depfile_path: str, output_path: str, deps: Sequence[str]
) -> None:
    os.makedirs(os.path.dirname(os.path.abspath(depfile_path)), exist_ok=True)
    with open(depfile_path, "w", encoding="utf-8") as f:
        f.write(f"{output_path}: {' '.join(deps)}\n")


def main(argv: Sequence[str]) -> int:
    args = parse_args(argv)
    os.makedirs(os.path.dirname(os.path.abspath(args.output)), exist_ok=True)

    try:
        if args.source is not None:
            compile_text_policy_to_binary_policy(
                args.checkpolicy,
                args.source,
                args.output,
                handle_unknown=args.handle_unknown,
            )
            if args.depfile:
                _write_depfile(args.depfile, args.output, [args.source])
            return 0

        fragments = list(args.inputs)
        if args.fragments_manifest is not None:
            with open(args.fragments_manifest, encoding="utf-8") as f:
                for line in f:
                    path = line.strip()
                    if path:
                        fragments.append(path)

        if args.checkpolicy is not None:
            with tempfile.TemporaryDirectory() as tmpdir:
                merged_path = os.path.join(tmpdir, "policy.conf")
                merge_text_policies(
                    args.initial_sids,
                    fragments,
                    merged_path,
                    handle_unknown=args.handle_unknown,
                )
                compile_text_policy_to_binary_policy(
                    args.checkpolicy,
                    merged_path,
                    args.output,
                    handle_unknown=args.handle_unknown,
                )
        else:
            merge_text_policies(
                args.initial_sids,
                fragments,
                args.output,
                handle_unknown=args.handle_unknown,
            )

        if args.depfile:
            all_deps = [args.initial_sids] + sorted(set(fragments))
            _write_depfile(args.depfile, args.output, all_deps)
    except subprocess.CalledProcessError as e:
        return e.returncode

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
