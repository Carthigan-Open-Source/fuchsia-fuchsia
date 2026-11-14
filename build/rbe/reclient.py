#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Common configuration and flags for reclient tools (reproxy, remotetool)."""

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
