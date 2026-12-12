# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared LUCI environment variable names and helpers for build scripts."""

import os
import shutil
from collections.abc import Mapping

# LUCI infrastructure / Buildbucket / Swarming environment variables.
_ENV_BUILDBUCKET_ID = "BUILDBUCKET_ID"
_ENV_BUILDBUCKET_BUILDER = "BUILDBUCKET_BUILDER"
_ENV_SWARMING_TASK_ID = "SWARMING_TASK_ID"

# LUCI authentication environment variables.
ENV_LUCI_AUTH_CREDENTIAL_HELPER = "LUCI_AUTH_CREDENTIAL_HELPER"
_ENV_LUCI_CONTEXT = "LUCI_CONTEXT"

# Grouped environment variable tuples for subprocess allowlists.
INFRA_ENV_VARS = (
    _ENV_BUILDBUCKET_ID,
    _ENV_BUILDBUCKET_BUILDER,
    _ENV_SWARMING_TASK_ID,
)
AUTH_ENV_VARS = (
    ENV_LUCI_AUTH_CREDENTIAL_HELPER,
    _ENV_LUCI_CONTEXT,
)

# Workstation SSO credential helper binary consumed by LUCI / CIPD tools.
_SSO_CRED_HELPER_BIN = "sso-cred-helper"


def _non_empty_env(env: Mapping[str, str], name: str) -> str | None:
    value = env.get(name)
    return value if value else None


def buildbucket_id(env: Mapping[str, str]) -> str | None:
    """Returns the non-empty Buildbucket ID from `env`, or None if unset."""
    return _non_empty_env(env, _ENV_BUILDBUCKET_ID)


def buildbucket_builder(env: Mapping[str, str]) -> str | None:
    """Returns the non-empty Buildbucket builder name from `env`, or None."""
    return _non_empty_env(env, _ENV_BUILDBUCKET_BUILDER)


def is_buildbucket_env(env: Mapping[str, str]) -> bool:
    """Returns True if `BUILDBUCKET_ID` is non-empty in `env`."""
    return buildbucket_id(env) is not None


def is_infra_env(env: Mapping[str, str]) -> bool:
    """Returns True if `env` has a non-empty Buildbucket or Swarming ID."""
    return (
        is_buildbucket_env(env)
        or _non_empty_env(env, _ENV_SWARMING_TASK_ID) is not None
    )


def display_info(env: Mapping[str, str]) -> str:
    """Formats detected LUCI infrastructure environment variables for logging."""
    return (
        f"{_ENV_BUILDBUCKET_ID}={env.get(_ENV_BUILDBUCKET_ID, '')}, "
        f"{_ENV_SWARMING_TASK_ID}={env.get(_ENV_SWARMING_TASK_ID, '')}"
    )


def detect_credential_helper(env: Mapping[str, str]) -> str | None:
    """Auto-detects `sso-cred-helper` when no LUCI auth env vars are present.

    Returns None when `LUCI_AUTH_CREDENTIAL_HELPER` is already in `env` (even if
    empty to explicitly disable it), when `LUCI_CONTEXT` is non-empty (such as
    on LUCI bots), or when `sso-cred-helper` is not found on `PATH`.
    """
    if (
        ENV_LUCI_AUTH_CREDENTIAL_HELPER in env
        or _non_empty_env(env, _ENV_LUCI_CONTEXT) is not None
    ):
        return None
    path_env = env.get("PATH")
    search_path = path_env if path_env else os.defpath
    return shutil.which(_SSO_CRED_HELPER_BIN, path=search_path)
