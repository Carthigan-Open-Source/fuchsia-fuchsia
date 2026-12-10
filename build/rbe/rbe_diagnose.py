#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""RBE and BES connection diagnostic tool."""

import argparse
import contextlib
import dataclasses
import enum
import os
import shutil
import socket
import ssl
import subprocess
import sys
import time
from collections.abc import Generator, Mapping, Sequence
from pathlib import Path
from typing import NamedTuple

from build.auth import auth_env
from build.rbe import rbe_profile
from build.resultstore import rs_profile

_FUCHSIA_DIR = Path(__file__).resolve().parent.parent.parent

# ANSI colors for status reports
GREEN = "\033[92m"
YELLOW = "\033[93m"
RED = "\033[91m"
RESET = "\033[0m"
BOLD = "\033[1m"

# Warning Latency Thresholds (in seconds)
WARN_THRESHOLD_DNS = 0.5
WARN_THRESHOLD_TCP = 0.3
WARN_THRESHOLD_TLS = 0.5
WARN_THRESHOLD_GCLOUD = 1.5
WARN_THRESHOLD_CRED_HELPER = 1.0

# Timeout Durations (in seconds)
TIMEOUT_ENDPOINT = 5.0
TIMEOUT_GCLOUD = 5.0
TIMEOUT_CRED_HELPER = 5.0
TIMEOUT_LOAS = 3.0

# Default Google RBE & BES Endpoints
_GOOGLE_BES_ENDPOINTS = (
    "buildeventservice.googleapis.com",
    "resultstore.googleapis.com",
    "storage.googleapis.com",
)
ENDPOINTS = (
    "remotebuildexecution.googleapis.com",
    *_GOOGLE_BES_ENDPOINTS,
)

# Check once at load time if stdout is a TTY for colorization
IS_TTY = sys.stdout.isatty()


@dataclasses.dataclass(frozen=True)
class _EndpointSpec:
    """Configuration of an endpoint to diagnose."""

    host: str
    port: int = 443
    use_tls: bool = True
    ca_cert: Path | None = None
    tls_server_name: str | None = None


def _colorize(text: str, color_code: str) -> str:
    """Wraps text in ANSI escape code with an automatic reset if stdout is a TTY."""
    if not IS_TTY:
        return text
    return f"{color_code}{text}{RESET}"


class Status(enum.Enum):
    """Diagnostic check outcomes."""

    OK = "OK"
    WARN = "WARN"
    FAIL = "FAIL"

    def __str__(self) -> str:
        if self == Status.OK:
            return _colorize("[OK]", GREEN)
        elif self == Status.WARN:
            return _colorize("[WARN]", YELLOW)
        elif self == Status.FAIL:
            return _colorize("[FAIL]", RED)
        return f"[{self.value}]"


class DnsResult(NamedTuple):
    """Holds the resolved IP and its address family."""

    ip: str
    family: int


class LatencyTracker:
    """A simple container to hold the duration of a timed block."""

    def __init__(self) -> None:
        self.duration: float = 0.0


@contextlib.contextmanager
def _measure_latency() -> Generator[LatencyTracker, None, None]:
    tracker = LatencyTracker()
    start = time.perf_counter()
    try:
        yield tracker
    finally:
        tracker.duration = time.perf_counter() - start


def _print_status(
    status: Status, message: str, duration: float | None = None
) -> None:
    dur_str = f" in {duration:.3f}s" if duration is not None else ""
    print(f"{status} {message}{dur_str}")


def _diagnose_dns(host: str) -> DnsResult | None:
    """Diagnose DNS resolution for the host."""
    try:
        with _measure_latency() as dns:
            # Use getaddrinfo as it is modern and protocol-agnostic (IPv4 & IPv6)
            addr_info = socket.getaddrinfo(host, None)
            family = addr_info[0][0]
            ip = str(addr_info[0][4][0])
        if dns.duration > WARN_THRESHOLD_DNS:
            _print_status(
                Status.WARN,
                f"DNS resolution for {host} was slow: {ip}",
                dns.duration,
            )
        else:
            _print_status(Status.OK, f"DNS resolution: {ip}", dns.duration)
        return DnsResult(ip=ip, family=family)
    except (socket.gaierror, OSError) as e:
        _print_status(Status.FAIL, f"DNS resolution failed for {host}: {e}")
        return None


def _diagnose_tcp(
    ip: str, port: int, family: int, timeout: float = TIMEOUT_ENDPOINT
) -> socket.socket | None:
    """Diagnose raw TCP socket connection to the IP and port."""
    sock: socket.socket | None = None
    try:
        sock = socket.socket(family, socket.SOCK_STREAM)
        sock.settimeout(timeout)
        with _measure_latency() as tcp:
            sock.connect((ip, port))
        if tcp.duration > WARN_THRESHOLD_TCP:
            _print_status(
                Status.WARN,
                f"TCP connection to {ip} was slow (high physical/VPN latency)",
                tcp.duration,
            )
        else:
            _print_status(
                Status.OK, f"TCP connection established to {ip}", tcp.duration
            )
        return sock
    except (socket.timeout, OSError) as e:
        _print_status(Status.FAIL, f"TCP connection failed to {ip}: {e}")
        if sock is not None:
            sock.close()
        return None


def _diagnose_tls(
    sock: socket.socket,
    host: str,
    ca_cert: Path | None = None,
    server_hostname: str | None = None,
) -> bool:
    """Diagnose TLS handshake overhead on the connected TCP socket.

    Returns:
        True if the TLS handshake succeeds, False otherwise.
    """
    try:
        context = ssl.create_default_context(
            cafile=str(ca_cert) if ca_cert is not None else None
        )
        with _measure_latency() as tls:
            ssl_sock = context.wrap_socket(
                sock,
                server_hostname=(
                    server_hostname if server_hostname is not None else host
                ),
            )
        if tls.duration > WARN_THRESHOLD_TLS:
            _print_status(
                Status.WARN,
                "TLS handshake was slow (possible proxy or severe physical roundtrip overhead)",
                tls.duration,
            )
        else:
            _print_status(Status.OK, "TLS handshake successful", tls.duration)
        ssl_sock.close()
        return True
    except (ssl.SSLError, socket.timeout, OSError) as e:
        _print_status(Status.FAIL, f"TLS handshake failed: {e}")
        sock.close()
        return False


def _diagnose_endpoint(
    host: str,
    port: int = 443,
    timeout: float = TIMEOUT_ENDPOINT,
    *,
    use_tls: bool = True,
    ca_cert: Path | None = None,
    tls_server_name: str | None = None,
) -> bool:
    """Diagnose DNS, TCP, and (when enabled) TLS connectivity to an endpoint.

    Returns:
        True if all checks pass, False otherwise.
    """
    sni_suffix = f" (SNI: {tls_server_name})" if tls_server_name else ""
    print(
        f"\nChecking connection to {_colorize(f'{host}:{port}', BOLD)}{sni_suffix}..."
    )

    dns_result = _diagnose_dns(host)
    if not dns_result:
        return False

    sock = _diagnose_tcp(dns_result.ip, port, dns_result.family, timeout)
    if not sock:
        return False

    if not use_tls:
        sock.close()
        _print_status(Status.OK, "Plaintext gRPC configured (TLS skipped)")
        return True

    return _diagnose_tls(
        sock, host, ca_cert=ca_cert, server_hostname=tls_server_name
    )


def _check_gcloud_auth() -> None:
    print("\nChecking local gcloud credential latency...")
    # Check if gcloud is on PATH
    gcloud_path = shutil.which("gcloud")
    if not gcloud_path:
        _print_status(
            Status.WARN,
            "gcloud CLI not found on PATH. RBE/BES might use alternative authentication.",
        )
        return

    # Measure latency of print-access-token
    try:
        # Avoid showing standard error outputs or stdout tokens
        with _measure_latency() as token_retrieval:
            subprocess.run(
                [
                    gcloud_path,
                    "auth",
                    "application-default",
                    "print-access-token",
                ],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=True,
                timeout=TIMEOUT_GCLOUD,
            )
        if token_retrieval.duration > WARN_THRESHOLD_GCLOUD:
            _print_status(
                Status.WARN,
                "gcloud token retrieval is slow",
                token_retrieval.duration,
            )
        else:
            _print_status(
                Status.OK,
                "gcloud credential retrieval (ADC)",
                token_retrieval.duration,
            )
    except subprocess.TimeoutExpired:
        _print_status(
            Status.FAIL,
            f"gcloud token retrieval timed out (>{TIMEOUT_GCLOUD}s)",
        )
    except (subprocess.CalledProcessError, OSError) as e:
        _print_status(Status.FAIL, f"gcloud token retrieval failed: {e}")


def _check_bazel_cred_helper() -> None:
    cred_helper = Path(
        "/google/src/head/depot/google3/devtools/blaze/bazel/credhelper/credhelper"
    )
    # We do NOT call cred_helper.exists() because it can block if CitC is hung.
    # Instead, we execute the helper directly with a timeout. If it is not found
    # (e.g. non-corp environment), we silently return.
    try:
        # Running the helper without arguments usually prints help/errors out quickly
        with _measure_latency() as helper_run:
            subprocess.run(
                [str(cred_helper)],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                timeout=TIMEOUT_CRED_HELPER,
            )
    except FileNotFoundError:
        # Silently return since we're in a non-corp environment or CitC is not used
        return
    except subprocess.TimeoutExpired:
        print("\nChecking Bazel Credential Helper latency...")
        _print_status(
            Status.FAIL,
            f"Access to Bazel credential helper on CitC/SrcFS timed out (>{TIMEOUT_CRED_HELPER}s). CitC/SrcFS mount might be dead.",
        )
        return
    except OSError as e:
        print("\nChecking Bazel Credential Helper latency...")
        _print_status(
            Status.FAIL, f"Failed to execute Bazel credential helper: {e}"
        )
        return

    # If it ran successfully, print the health metrics
    print("\nChecking Bazel Credential Helper latency...")
    if helper_run.duration > WARN_THRESHOLD_CRED_HELPER:
        _print_status(
            Status.WARN,
            f"Access to Bazel credential helper on CitC/SrcFS is slow ({cred_helper})",
            helper_run.duration,
        )
        print(
            "  This can cause Bazel's Capabilities check or credential retrieval to timeout."
        )
        print(
            "  We recommend checking SrcFS/CitC mount health or warming the cache by running:"
        )
        print(f"    ls -l {cred_helper}")
    else:
        _print_status(
            Status.OK,
            "Bazel credential helper startup time",
            helper_run.duration,
        )


def _check_loas_cert() -> bool:
    """Check if a valid LOAS certificate is present and active.

    Returns:
        True if a valid LOAS certificate is active, False otherwise.
    """
    # Skip LOAS check entirely if gcertstatus is not on PATH (non-corp or non-FTE)
    gcertstatus_path = shutil.which("gcertstatus")
    if not gcertstatus_path:
        return False

    print("\nChecking LOAS certificate latency...")
    try:
        with _measure_latency() as loas_check:
            subprocess.run(
                (gcertstatus_path, "-format=loas2", "-check_ssh=false"),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
                check=True,
                timeout=TIMEOUT_LOAS,
            )
        _print_status(
            Status.OK, "LOAS certificate valid and active", loas_check.duration
        )
        return True
    except subprocess.CalledProcessError:
        # gcertstatus exits with non-zero if LOAS is expired or missing
        _print_status(
            Status.WARN, "LOAS certificate is expired, invalid, or missing."
        )
        return False
    except subprocess.TimeoutExpired:
        _print_status(Status.FAIL, f"LOAS check timed out (>{TIMEOUT_LOAS}s)")
        return False


def _load_active_rs_profile(
    fuchsia_dir: Path, env: Mapping[str, str]
) -> rs_profile.RsProfile | None:
    if not rs_profile.is_fx_resultstore_enabled(env):
        return None
    return rs_profile.load_if_present(fuchsia_dir, env)


def _uses_google_resultstore(fuchsia_dir: Path, env: Mapping[str, str]) -> bool:
    rs_prof = _load_active_rs_profile(fuchsia_dir, env)
    return rs_prof is not None and rs_prof.auth_type == "google"


def _resolve_endpoints(
    fuchsia_dir: Path, env: Mapping[str, str]
) -> Sequence[_EndpointSpec]:
    """Resolves the RBE and BES endpoints to diagnose."""
    prof = rbe_profile.load_if_present(fuchsia_dir, env)
    if prof is None:
        return tuple(_EndpointSpec(host=host) for host in ENDPOINTS)

    endpoints: list[_EndpointSpec] = []
    seen: set[_EndpointSpec] = set()

    def _add_endpoint(spec: _EndpointSpec) -> None:
        if spec not in seen:
            endpoints.append(spec)
            seen.add(spec)

    resolved_ca_cert = prof.resolve_tls_ca_cert(fuchsia_dir)
    for ep in (prof.rbe_endpoint, prof.effective_cas_endpoint):
        _add_endpoint(
            _EndpointSpec(
                host=ep.host,
                port=ep.port,
                use_tls=ep.use_tls,
                ca_cert=resolved_ca_cert if ep.use_tls else None,
                tls_server_name=ep.tls_server_name,
            )
        )

    rs_prof = _load_active_rs_profile(fuchsia_dir, env)
    if rs_prof is not None:
        rs_ca_cert = rs_prof.resolve_tls_ca_cert(fuchsia_dir)
        for ep in (
            rs_prof.bes_endpoint,
            rs_prof.rs_endpoint,
            rs_prof.cas_endpoint,
        ):
            _add_endpoint(
                _EndpointSpec(
                    host=ep.host,
                    port=ep.port,
                    use_tls=ep.use_tls,
                    ca_cert=rs_ca_cert if ep.use_tls else None,
                    tls_server_name=ep.tls_server_name,
                )
            )

    if prof.auth_type == "google" or (
        rs_prof is not None and rs_prof.auth_type == "google"
    ):
        covered_host_ports = {(ep.host, ep.port) for ep in endpoints}
        for host in _GOOGLE_BES_ENDPOINTS:
            if (host, 443) not in covered_host_ports:
                _add_endpoint(_EndpointSpec(host=host, port=443))
    return tuple(endpoints)


def _diagnose_endpoints(
    fuchsia_dir: Path,
    env: Mapping[str, str],
) -> bool:
    """Diagnose connection latency to configured RBE/BES endpoints.

    Returns:
        True if all endpoint checks pass, False otherwise.
    """
    specs = _resolve_endpoints(fuchsia_dir, env)
    # tuple() to force-evaluate all without short-circuit
    return all(
        tuple(
            _diagnose_endpoint(
                spec.host,
                spec.port,
                use_tls=spec.use_tls,
                ca_cert=spec.ca_cert,
                tls_server_name=spec.tls_server_name,
            )
            for spec in specs
        )
    )


def _resolve_diagnose_auth_type(
    loas_valid: bool,
    env: Mapping[str, str],
    fuchsia_dir: Path,
) -> auth_env.AuthType | None:
    if not (
        loas_valid
        or auth_env.rbe_auth_type(env) != auth_env.AuthType.NONE
        or auth_env.cached_auth_type(fuchsia_dir) is not None
        or shutil.which("gcertstatus") is None
    ):
        return None
    try:
        return auth_env.resolve_build_auth_type(
            env=env, fuchsia_dir=fuchsia_dir
        )
    except (RuntimeError, ValueError):
        return None


def _diagnose_credentials(
    env: Mapping[str, str],
    *,
    fuchsia_dir: Path = _FUCHSIA_DIR,
) -> None:
    """Diagnose credential retrieval latency."""
    prof = rbe_profile.load_if_present(fuchsia_dir, env)
    if (
        prof is not None
        and prof.auth_type == "none"
        and not _uses_google_resultstore(fuchsia_dir, env)
    ):
        print("\nChecking RBE profile authentication...")
        _print_status(
            Status.OK,
            f"Profile '{prof.profile_name}' uses auth_type='none' "
            "(Google credential checks skipped)",
        )
        return

    loas_valid = _check_loas_cert()
    auth_type = _resolve_diagnose_auth_type(
        loas_valid, env=env, fuchsia_dir=fuchsia_dir
    )

    if auth_type == auth_env.AuthType.OAUTH or (
        auth_type is None and shutil.which("gcertstatus") is None
    ):
        _check_gcloud_auth()
    if auth_type in (auth_env.AuthType.LOAS, None):
        _check_bazel_cred_helper()


def _arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        prog="fx rbe diagnose",
        description=__doc__,
        allow_abbrev=False,
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        default=_FUCHSIA_DIR,
        help="Path to the Fuchsia source checkout root.",
    )
    parser.add_argument(
        "-p",
        "--profile",
        dest="override_profile",
        default=None,
        help="Diagnose endpoints and auth for a specific RBE profile.",
    )
    return parser


def apply_profile_override(
    fuchsia_dir: Path,
    env: Mapping[str, str],
    override_profile: str | None,
) -> dict[str, str]:
    """Applies `-p/--profile` to `env` without breaking RBE-only profiles."""
    if override_profile is None:
        return dict(env)
    rbe_env = rbe_profile.apply_profile_override(env, override_profile)
    if rs_profile.has_profile(fuchsia_dir, override_profile):
        return rs_profile.apply_profile_override(rbe_env, override_profile)
    return rbe_env


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parsed = _arg_parser().parse_args(argv)
    try:
        active_env = apply_profile_override(
            parsed.fuchsia_dir, env, parsed.override_profile
        )
        if parsed.override_profile is not None:
            rbe_profile.load(
                parsed.fuchsia_dir,
                active_env,
                name=parsed.override_profile,
            )
        print(f"{_colorize('=== Fuchsia RBE & BES Diagnostic Tool ===', BOLD)}")
        endpoints_success = _diagnose_endpoints(
            fuchsia_dir=parsed.fuchsia_dir, env=active_env
        )
        _diagnose_credentials(env=active_env, fuchsia_dir=parsed.fuchsia_dir)
    except ValueError as err:
        print(f"{Status.FAIL} {err}", file=sys.stderr)
        return 1

    print(f"\n{_colorize('=== Diagnostic Completed ===', BOLD)}")
    if endpoints_success:
        print(
            f"Connection tests to all RBE/BES endpoints {_colorize('PASSED', GREEN)}."
        )
    else:
        print(
            f"One or more connection tests {_colorize('FAILED', RED)}. Please check your network or VPN configuration."
        )
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
