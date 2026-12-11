#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Report progress and validate legacy fx command migration allowlists."""

import argparse
import json
import sys
from pathlib import Path
from typing import Any

_NON_COMMAND_BASENAMES = frozenset({"BUILD", "LICENSE", "OWNERS", "README"})


def discover_legacy_commands(repo_root: Path, devshell_dir: str) -> set[str]:
    """Return repo-relative paths of all legacy fx commands under devshell_dir."""
    found: set[str] = set()
    for subdir in (devshell_dir, f"{devshell_dir}/contrib"):
        dir_path = repo_root / subdir
        if not dir_path.is_dir():
            continue
        for entry in dir_path.iterdir():
            if not entry.is_file():
                continue
            is_fx = entry.name.endswith(".fx")
            is_legacy_cmd = (
                "." not in entry.name
                and entry.name not in _NON_COMMAND_BASENAMES
            )
            if is_fx or is_legacy_cmd:
                found.add(entry.relative_to(repo_root).as_posix())
    return found


def load_json_object(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict):
        raise ValueError(f"Expected top-level JSON object in {path}")
    return data


def summarize_repo(
    label: str,
    repo_root: Path,
    devshell_dir: str,
) -> tuple[str, list[str]]:
    """Summarize migration status and return any allowlist drift errors."""
    allowlist_path = (
        repo_root
        / devshell_dir
        / "migration"
        / "legacy_commands_allowlist.json"
    )
    registry_path = repo_root / devshell_dir / "fx_host_tools.json"

    errors: list[str] = []
    if not allowlist_path.is_file():
        return (
            f"{label}: allowlist not found at {allowlist_path}",
            [f"Missing allowlist: {allowlist_path}"],
        )

    allowlist = load_json_object(allowlist_path)
    actual = discover_legacy_commands(repo_root, devshell_dir)
    allowlisted = set(allowlist.keys())

    missing_from_allowlist = sorted(actual - allowlisted)
    stale_in_allowlist = sorted(allowlisted - actual)
    for path in missing_from_allowlist:
        errors.append(f"{label}: untracked legacy command {path}")
    for path in stale_in_allowlist:
        errors.append(f"{label}: stale allowlist entry {path}")

    registered_count = 0
    if registry_path.is_file():
        registered_count = len(load_json_object(registry_path))

    bootstrap_only = sum(
        1
        for meta in allowlist.values()
        if isinstance(meta, dict) and meta.get("bootstrap_script_only")
    )
    fx_cli_builtins = sum(
        1
        for meta in allowlist.values()
        if isinstance(meta, dict) and meta.get("fx_cli_builtin")
    )

    summary = (
        f"{label}: {len(allowlisted)} legacy remaining "
        f"({bootstrap_only} bootstrap_script_only, "
        f"{fx_cli_builtins} fx_cli_builtin), "
        f"{registered_count} registered in fx_host_tools.json"
    )
    return summary, errors


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Summarize fx host tool migration progress."
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        default=Path(__file__).resolve().parents[3],
        help="Path to the Fuchsia checkout root.",
    )
    parser.add_argument(
        "--check",
        action="store_true",
        help="Exit non-zero if any allowlist is out of sync with disk.",
    )
    args = parser.parse_args(argv)

    fuchsia_dir = args.fuchsia_dir.resolve()
    repos: list[tuple[str, Path, str]] = [
        ("fuchsia.git", fuchsia_dir, "tools/devshell"),
    ]
    vendor_google = fuchsia_dir / "vendor" / "google"
    if (
        vendor_google
        / "scripts"
        / "devshell"
        / "migration"
        / "legacy_commands_allowlist.json"
    ).is_file():
        repos.append(("vendor/google", vendor_google, "scripts/devshell"))

    all_errors: list[str] = []
    for label, root, devshell_dir in repos:
        summary, errors = summarize_repo(label, root, devshell_dir)
        print(summary)
        all_errors.extend(errors)

    if all_errors:
        for err in all_errors:
            print(f"ERROR: {err}", file=sys.stderr)
        if args.check:
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
