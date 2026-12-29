# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""GN build graph analysis for skipping unaffected builds."""

import enum
import json
import logging
import pathlib
import subprocess
import tempfile
from collections.abc import Mapping, Sequence

from tools.integration.fint import common

_logger = logging.getLogger(__name__)


class _AnalyzeStatus(enum.StrEnum):
    """Valid values for the 'status' field of `gn analyze` output."""

    AFFECTED = "Found dependency"
    NOT_AFFECTED = "No dependency"
    UNKNOWN_AFFECTED = "Found dependency (all)"


# Directory prefixes whose files cannot be accurately analyzed by `gn analyze`.
_SKIP_ANALYSIS_ALLOWLIST: tuple[str, ...] = ("third_party/",)

# File extensions supported by `gn analyze`.
_SUPPORTED_EXTENSIONS: frozenset[str] = frozenset(
    {
        ".c",
        ".cc",
        ".cmake",
        ".cpp",
        ".dart",
        ".fidl",
        ".gn",
        ".gni",
        ".go",
        ".golden",
        ".md",
        ".pb",
        ".png",
        ".proto",
        ".py",
        ".rs",
        ".rst",
        ".sh",
        ".template",
        ".tmpl",
        ".yaml",
    }
)


def _is_supported_path(path: str) -> bool:
    """Return whether path is outside directories skipped by `gn analyze`."""
    return not path.startswith(_SKIP_ANALYSIS_ALLOWLIST)


def _is_supported_file_type(path: str) -> bool:
    """Return whether path has a filename/extension supported by `gn analyze`."""
    file_path = pathlib.Path(path)
    return (
        file_path.name == "OWNERS" or file_path.suffix in _SUPPORTED_EXTENSIONS
    )


def _can_analyze_files(changed_files: Sequence[str]) -> bool:
    """Return whether all changed_files can be analyzed by `gn analyze`."""
    for path in changed_files:
        if not _is_supported_path(path) or not _is_supported_file_type(path):
            _logger.debug(
                'Build graph analysis is not supported for file "%s"', path
            )
            return False
    return True


def _format_file_paths(paths: Sequence[str]) -> list[str]:
    """Convert checkout-relative file paths into GN root-relative '//...' form."""
    return [f"//{path}" for path in paths]


def should_build(
    build_dir: str,
    checkout_dir: str,
    host: common.HostProperties,
    changed_files: Sequence[str],
    *,
    env: Mapping[str, str] | None = None,
) -> bool:
    """Run `gn analyze` to determine if changed_files affect the build graph."""
    gn_path = str(pathlib.Path(checkout_dir) / host.gn_relative_path)
    if not _can_analyze_files(changed_files):
        return True

    analyze_input: dict[str, list[str]] = {
        "files": _format_file_paths(changed_files),
        "test_targets": [],
        "additional_compile_targets": ["all"],
    }

    with tempfile.TemporaryDirectory(prefix="gn-analyze") as analyze_dir:
        analyze_root = pathlib.Path(analyze_dir)
        input_path = analyze_root / "input.json"
        output_path = analyze_root / "output.json"
        input_path.write_text(json.dumps(analyze_input), encoding="utf-8")
        _logger.debug("gn analyze input: %s", analyze_input)

        cmd = [
            gn_path,
            "analyze",
            build_dir,
            str(input_path),
            str(output_path),
            f"--root={checkout_dir}",
        ]
        subprocess.run(cmd, stdout=subprocess.DEVNULL, env=env, check=True)

        try:
            analyze_output = json.loads(output_path.read_text(encoding="utf-8"))
        except (OSError, json.JSONDecodeError) as err:
            raise RuntimeError(
                f"failed to read gn analyze output: {err}"
            ) from err
        _logger.debug("gn analyze output: %s", analyze_output)

    if not isinstance(analyze_output, dict):
        raise RuntimeError(
            "gn analyze output must be a JSON object, "
            f"got {type(analyze_output).__name__}"
        )

    error_msg = analyze_output.get("error", "")
    if error_msg:
        raise RuntimeError(f'gn analyze error: "{error_msg}"')

    status = analyze_output.get("status", "")
    if status in (_AnalyzeStatus.AFFECTED, _AnalyzeStatus.UNKNOWN_AFFECTED):
        return True
    if status == _AnalyzeStatus.NOT_AFFECTED:
        return False
    raise RuntimeError(f"gn analyze produced unrecognized status: {status}")
