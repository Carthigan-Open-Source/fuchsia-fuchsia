#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Common configuration and flags for reclient tools (reproxy, remotetool)."""

from collections.abc import Iterator
from pathlib import Path

from build.rbe import cl_utils

_SCRIPT_DIR = Path(__file__).parent
_GCERT_AUTH_CFG: Path = _SCRIPT_DIR / "fuchsia-reproxy-gcertauth.cfg"


def cfg_path_to_flags(cfg_path: Path) -> list[str]:
    """Converts a reclient config file into command-line flags."""
    cfg_dict = cl_utils.read_config_file_lines(
        cfg_path.read_text().splitlines()
    )
    return [f"--{k}={v}" for k, v in cfg_dict.items()]


def gcert_auth_flags() -> list[str]:
    """Returns reclient command-line flags for LOAS (gcert) authentication."""
    return cfg_path_to_flags(_GCERT_AUTH_CFG)


def gce_auth_flags() -> list[str]:
    """Returns reclient command-line flags for GCE machine authentication."""
    return ["--use_gce_credentials=true"]


def adc_auth_flags() -> list[str]:
    """Returns reclient command-line flags for Application Default Credentials."""
    return ["--use_application_default_credentials=true"]


def _canonical_working_dir_components(
    subdir_components: Iterator[str],
) -> Iterator[str]:
    """Computes the path used by rewrapper --canonicalize_working_dir=true.

    The exact values returned are an implementation detail of reclient
    that is not reliable, so this should only be used as a last resort
    in workarounds.

    https://team.git.corp.google.com/foundry-x/re-client/+/refs/heads/master/internal/pkg/reproxy/action.go#177

    Args:
      subdir_components: a relative path like ('out', 'default', ...)

    Yields:
      Replacement path components like ('set_by_reclient', 'a', ...)
    """
    first = next(subdir_components, None)
    if first is None or first == "":
        return  # no components
    yield "set_by_reclient"
    for _ in subdir_components:
        yield "a"


def canonical_working_dir(build_subdir: Path) -> Path:
    return Path(*_canonical_working_dir_components(iter(build_subdir.parts)))
