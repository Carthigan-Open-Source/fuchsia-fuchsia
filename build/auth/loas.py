# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host interface for querying and refreshing corporate LOAS (gcert) credentials."""

import enum
import getpass
import os
import pathlib
import re
import shutil
import subprocess
import sys
from collections.abc import Mapping

_CREDENTIAL_PRINTER = pathlib.Path(
    "/google/bin/releases/prodsec/tools/credential_printer"
)

_BASENAME = pathlib.Path(__file__).name
# TODO(fangism): Add extension support to build/rbe/textpb.py for more robust
# parsing than regex.
_EMPTY_ACCT_RESTRICTIONS_RE = re.compile(r"\[AcctRestrictions\]:?\s*\{\s*\}")
_CORP_DEST_PERM_RE = re.compile(
    r"\[AcctRestrictions\]:?\s*\{\s*"
    r"destination_permissions:?\s*\{\s*type:\s*CORP\s*\}\s*\}"
)
_DEST_RESTRICTION_PROD_RE = re.compile(
    r"\[AcctRestrictions\]:?\s*\{\s*"
    r"destination_restriction:?\s*\{[\s\S]*?"
    r"destination_permissions:?\s*\{\s*type:\s*PROD\b"
)
_RESTRICTED_ROLE_RE = re.compile(r"\brestricted_role:\s*true\b")


class LoasError(Exception):
    """Raised when LOAS tools are unavailable or the host OS is unsupported."""


@enum.unique
class RestrictionType(str, enum.Enum):
    """LOAS certificate restriction classification."""

    UNRESTRICTED = "unrestricted"
    RESTRICTED = "restricted"

    def __str__(self) -> str:
        return self.value


def _msg(text: str) -> None:
    print(f"[{_BASENAME}] {text}", file=sys.stderr)


def _is_executable(path: pathlib.Path) -> bool:
    return path.exists() and os.access(path, os.X_OK)


def _require_linux(platform: str) -> None:
    # Fuchsia host builds only support Linux.
    if not platform.startswith("linux"):
        raise LoasError(f"Unhandled OS: {platform}")


def _loas2_credentials_file(
    user: str,
    platform: str = sys.platform,
) -> pathlib.Path:
    _require_linux(platform)
    return pathlib.Path(
        f"/run/credentials-cache/loas-{user}/cookies/{user}.loas2credentials"
    )


def _has_valid_loas_cert(
    gcertstatus_bin: str,
    env: Mapping[str, str],
    remaining: str | None = None,
) -> bool:
    args = (
        (gcertstatus_bin, "-check_ssh=false", f"--check_remaining={remaining}")
        if remaining is not None
        else (gcertstatus_bin, "-check_ssh=false")
    )
    status = subprocess.run(
        args,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
        env=env,
        check=False,
    )
    return status.returncode == 0


def _run_gcert(gcert_bin: str, env: Mapping[str, str]) -> bool:
    return subprocess.run((gcert_bin,), env=env, check=False).returncode == 0


def _can_run_credential_printer(
    cred_printer: pathlib.Path,
    env: Mapping[str, str],
) -> bool:
    try:
        probe = subprocess.run(
            (str(cred_printer),),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            env=env,
            check=False,
        )
    except OSError:
        return False
    return probe.returncode == 0


def _read_loas2_credentials(
    cred_printer: pathlib.Path,
    creds_file: pathlib.Path,
    env: Mapping[str, str],
) -> str | None:
    try:
        return subprocess.check_output(
            (str(cred_printer), str(creds_file)),
            text=True,
            stderr=subprocess.DEVNULL,
            env=env,
        )
    except (subprocess.CalledProcessError, OSError):
        return None


def ensure_loas(
    *,
    force: bool = False,
    remaining: str = "2h",
    env: Mapping[str, str] | None = None,
) -> None:
    """Ensures valid LOAS credentials, running interactive gcert if needed.

    Args:
        force: Whether to force re-authentication regardless of current status.
        remaining: Minimum remaining certificate validity required, formatted as
            a gcertstatus duration string (e.g., "2h" or "30m").
        env: Environment variables map to use, or None for os.environ.

    Raises:
        LoasError: If gcert is missing or authentication fails.
    """
    active_env = os.environ if env is None else env
    path_env = active_env.get("PATH")
    if (
        not force
        and (gcertstatus_bin := shutil.which("gcertstatus", path=path_env))
        is not None
        and _has_valid_loas_cert(
            gcertstatus_bin, active_env, remaining=remaining
        )
    ):
        return
    gcert_bin = shutil.which("gcert", path=path_env)
    if gcert_bin is None:
        raise LoasError("gcert not found.")
    if not _run_gcert(gcert_bin, active_env):
        raise LoasError("Failed to authenticate with gcert.")


def _classify_loas2(output: str) -> RestrictionType:
    """Classifies LOAS2 restrictions from gcertstatus (or credential_printer) output text."""
    if _RESTRICTED_ROLE_RE.search(output) is not None:
        return RestrictionType.RESTRICTED
    if (
        _EMPTY_ACCT_RESTRICTIONS_RE.search(output) is not None
        or _CORP_DEST_PERM_RE.search(output) is not None
        or _DEST_RESTRICTION_PROD_RE.search(output) is not None
    ):
        return RestrictionType.UNRESTRICTED
    return RestrictionType.RESTRICTED


def _run_gcertstatus_loas2(
    gcertstatus_bin: str,
    env: Mapping[str, str],
) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        (gcertstatus_bin, "-format=loas2", "-check_ssh=false"),
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
        env=env,
        check=False,
    )


def check_loas_restrictions(
    env: Mapping[str, str] | None = None,
    cred_printer: pathlib.Path = _CREDENTIAL_PRINTER,
    verbose: bool = False,
    platform: str = sys.platform,
) -> RestrictionType:
    """Determines whether the host environment can get unrestricted LOAS credentials."""
    _require_linux(platform)
    active_env = os.environ if env is None else env
    path_env = active_env.get("PATH")

    gcert_bin = shutil.which("gcert", path=path_env)
    if gcert_bin is None:
        raise LoasError("gcert not found.")
    gcertstatus_bin = shutil.which("gcertstatus", path=path_env)
    if gcertstatus_bin is None:
        raise LoasError("gcertstatus not found.")

    # Check status and query LOAS2 metadata in a single call; renew if expired.
    status = _run_gcertstatus_loas2(gcertstatus_bin, active_env)
    if status.returncode != 0:
        if not _run_gcert(gcert_bin, active_env):
            if verbose:
                _msg("Failed to renew LOAS2 certificate.")
            return RestrictionType.RESTRICTED
        status = _run_gcertstatus_loas2(gcertstatus_bin, active_env)

    if status.returncode == 0 and status.stdout.strip():
        if verbose:
            _msg("Inspected LOAS2 restrictions via gcertstatus -format=loas2.")
        return _classify_loas2(status.stdout)

    if not _is_executable(cred_printer):
        if verbose:
            _msg(
                f"Unable to access {cred_printer}.  See go/binfs-glinux-workstations."
            )
        return RestrictionType.RESTRICTED

    if not _can_run_credential_printer(cred_printer, active_env):
        return RestrictionType.RESTRICTED

    user = active_env.get("USER")
    if not user:
        try:
            user = getpass.getuser()
        except (KeyError, OSError):
            return RestrictionType.RESTRICTED

    creds_file = _loas2_credentials_file(user, platform=platform)
    if verbose:
        _msg(f"Examining credentials file: {creds_file}")

    output = _read_loas2_credentials(cred_printer, creds_file, active_env)
    if output is None:
        return RestrictionType.RESTRICTED

    return _classify_loas2(output)
