# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Shared LUCI environment variable names and helpers for build scripts.

Can also be executed directly as a `LUCI_AUTH_CREDENTIAL_HELPER` backed by the
GCE VM metadata server (see `gce_credential_helper()`).
"""

import argparse
import contextlib
import http.client
import json
import os
import shlex
import shutil
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Callable, Iterator, Mapping, Sequence
from pathlib import Path
from typing import IO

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

# GCE metadata server defaults for machine-credential LUCI/CIPD auth.
_GCE_METADATA_HOST_ENV = "GCE_METADATA_HOST"
_DEFAULT_GCE_METADATA_HOST = "metadata.google.internal"
_GCE_DEFAULT_TIMEOUT_SECS = 10.0
_GCE_PROBE_TIMEOUT_SECS = 2.0
_GCE_PROBE_SCOPE = "https://www.googleapis.com/auth/userinfo.email"
_GCE_DEFAULT_EXPIRES_IN_SECS = 300
_GCE_TOKEN_PATH = "/computeMetadata/v1/instance/service-accounts/default/token"

_DAYS = ("Mon", "Tue", "Wed", "Thu", "Fri", "Sat", "Sun")
_MONTHS = (
    "Jan",
    "Feb",
    "Mar",
    "Apr",
    "May",
    "Jun",
    "Jul",
    "Aug",
    "Sep",
    "Oct",
    "Nov",
    "Dec",
)
_GCE_REQUEST_ERRORS = (
    urllib.error.URLError,
    http.client.HTTPException,
    TimeoutError,
    OSError,
)


class _GceMetadataError(RuntimeError):
    """Raised when the GCE metadata server cannot provide a valid response."""


class _NoRedirectHandler(urllib.request.HTTPRedirectHandler):
    """Rejects redirects so non-GCE responders cannot spoof metadata."""

    def redirect_request(
        self,
        req: urllib.request.Request,
        fp: IO[bytes],
        code: int,
        msg: str,
        headers: http.client.HTTPMessage,
        newurl: str,
    ) -> urllib.request.Request | None:
        del req, fp, msg, headers, newurl
        raise _GceMetadataError(
            f"Unexpected HTTP redirect ({code}) from GCE metadata server"
        )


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


def _format_unix_date(epoch_secs: float) -> str:
    """Formats a UTC Unix timestamp using Go's `time.UnixDate` layout.

    LUCI's `credhelper` protocol requires `"Mon Jan _2 15:04:05 MST 2006"`
    (space-padded single-digit day, English weekday/month abbreviations).
    """
    tm = time.gmtime(epoch_secs)
    return (
        f"{_DAYS[tm.tm_wday]} {_MONTHS[tm.tm_mon - 1]} "
        f"{tm.tm_mday:2d} {tm.tm_hour:02d}:{tm.tm_min:02d}:{tm.tm_sec:02d} "
        f"UTC {tm.tm_year:04d}"
    )


def _parse_scopes(raw_scopes: Sequence[str]) -> list[str]:
    """Splits comma/whitespace-separated scope strings and deduplicates."""
    seen: set[str] = set()
    scopes: list[str] = []
    for entry in raw_scopes:
        for part in entry.replace(",", " ").split():
            if part and part not in seen:
                seen.add(part)
                scopes.append(part)
    return scopes


def _gce_metadata_base_url(host: str | None) -> str:
    raw_host = (
        host
        if host is not None
        else os.environ.get(_GCE_METADATA_HOST_ENV, _DEFAULT_GCE_METADATA_HOST)
    )
    normalized = raw_host.strip().rstrip("/")
    if not normalized:
        normalized = _DEFAULT_GCE_METADATA_HOST
    if not normalized.startswith(("http://", "https://")):
        normalized = f"http://{normalized}"
    return normalized


def _gce_metadata_get(host: str | None, path: str, timeout: float) -> bytes:
    """Performs a direct, no-redirect GET against the GCE metadata server."""
    url = f"{_gce_metadata_base_url(host)}{path}"
    req = urllib.request.Request(url, headers={"Metadata-Flavor": "Google"})
    opener = urllib.request.build_opener(
        urllib.request.ProxyHandler({}),
        _NoRedirectHandler(),
    )
    with opener.open(req, timeout=timeout) as resp:
        if resp.headers.get("Metadata-Flavor") != "Google":
            raise _GceMetadataError(
                "GCE metadata response missing 'Metadata-Flavor: Google' header"
            )
        return bytes(resp.read())


def _fetch_gce_metadata_token(
    host: str | None = None,
    scopes: Sequence[str] = (),
    timeout: float = _GCE_DEFAULT_TIMEOUT_SECS,
    now: Callable[[], float] = time.time,
) -> dict[str, str]:
    """Fetches an OAuth2 token from GCE metadata in LUCI credhelper format."""
    try:
        raw: bytes | None = None
        if scopes:
            query = urllib.parse.urlencode({"scopes": ",".join(scopes)})
            try:
                raw = _gce_metadata_get(
                    host, f"{_GCE_TOKEN_PATH}?{query}", timeout=timeout
                )
            except urllib.error.HTTPError as err:
                if err.code not in (400, 404):
                    raise
        if raw is None:
            raw = _gce_metadata_get(host, _GCE_TOKEN_PATH, timeout=timeout)
    except urllib.error.HTTPError as err:
        raise _GceMetadataError(
            f"GCE metadata token request failed (HTTP {err.code}): {err}"
        ) from err
    except _GCE_REQUEST_ERRORS as err:
        raise _GceMetadataError(
            f"GCE metadata token request failed: {err}"
        ) from err

    try:
        payload = json.loads(raw.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as err:
        raise _GceMetadataError(
            f"GCE metadata returned invalid JSON: {err}"
        ) from err

    if not isinstance(payload, dict):
        raise _GceMetadataError("GCE metadata response is not a JSON object")

    token = payload.get("access_token")
    if not isinstance(token, str) or not token:
        raise _GceMetadataError("GCE metadata response missing 'access_token'")

    raw_expires_in = payload.get("expires_in", _GCE_DEFAULT_EXPIRES_IN_SECS)
    if isinstance(raw_expires_in, bool) or not isinstance(
        raw_expires_in, (int, float)
    ):
        expires_in = float(_GCE_DEFAULT_EXPIRES_IN_SECS)
    else:
        expires_in = max(0.0, float(raw_expires_in))

    return {
        "token": token,
        "expiry": _format_unix_date(now() + expires_in),
    }


def has_gce_metadata_credentials(
    host: str | None = None,
    timeout: float = _GCE_PROBE_TIMEOUT_SECS,
) -> bool:
    """Returns True if GCE metadata can mint a CIPD-compatible OAuth token."""
    try:
        _fetch_gce_metadata_token(
            host=host,
            scopes=(_GCE_PROBE_SCOPE,),
            timeout=timeout,
        )
        return True
    except _GceMetadataError:
        return False


@contextlib.contextmanager
def gce_credential_helper() -> Iterator[str]:
    """Yields a temporary executable LUCI credential helper backed by GCE."""
    py_bin = os.path.abspath(sys.executable)
    script_path = os.path.abspath(__file__)
    with tempfile.TemporaryDirectory(prefix="luci-gce-cred-") as tmp_dir:
        os.chmod(tmp_dir, 0o700)
        wrapper = Path(tmp_dir) / "gce-cred-helper"
        wrapper.write_text(
            "#!/bin/sh\n"
            f"exec {shlex.quote(py_bin)} -S {shlex.quote(script_path)}"
            ' "$@"\n',
            encoding="utf-8",
        )
        wrapper.chmod(0o700)
        yield str(wrapper)


def main(argv: Sequence[str] | None = None) -> int:
    """CLI entrypoint implementing the `LUCI_AUTH_CREDENTIAL_HELPER` protocol."""
    parser = argparse.ArgumentParser(
        description=(
            "LUCI_AUTH_CREDENTIAL_HELPER bridge to the GCE metadata server."
        ),
        allow_abbrev=False,
    )
    parser.add_argument(
        "-scopes",
        "--scopes",
        dest="scopes",
        action="append",
        default=[],
        help="Comma- or whitespace-separated OAuth2 scopes.",
    )
    args = parser.parse_args(argv)
    try:
        scopes = _parse_scopes(args.scopes)
        result = _fetch_gce_metadata_token(scopes=scopes)
        print(json.dumps(result))
        return 0
    except _GceMetadataError as err:
        print(f"luci gce-cred-helper: {err}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
