#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Fuchsia-specific wrapper for rsclient's rsproxy tool."""

import argparse
import dataclasses
import enum
import os
import sys
from collections.abc import Iterable, Mapping, Sequence
from pathlib import Path
from typing import Literal

from build.auth import auth_env
from build.resultstore import related_invocations, rs_profile, rsclient

_SCRIPT_PATH = Path(__file__).resolve()
_SCRIPT_NAME = _SCRIPT_PATH.name
_SCRIPT_DIR = _SCRIPT_PATH.parent
_DEFAULT_FUCHSIA_DIR = _SCRIPT_DIR.parent.parent

LOGS_SUBDIR: str = "rsproxy_logs"
INFO_LOG_NAME: str = "rsproxy.INFO"
WARNING_LOG_NAME: str = "rsproxy.WARNING"

# Environment variables that directly influence rsclient's rsproxy tool.
# These names are defined by the upstream rsclient project and directly
# configure rsproxy daemon behavior and endpoints.
_ENV_LOG_DIR = "RS_log_dir"
_ENV_RSPROXY_CFG = "RSPROXY_CFG"
_ENV_RS_INSTANCE = "RS_rs_instance"
_ENV_CAS_INSTANCE = "RS_cas_instance"
_ENV_RS_SERVICE = "RS_rs_service"
_ENV_CAS_SERVICE = "RS_cas_service"
_ENV_SERVICE_NO_AUTH = "RS_service_no_auth"
_ENV_SERVICE_NO_SECURITY = "RS_service_no_security"
_ENV_TLS_CA_CERT = "RS_tls_ca_cert"
_ENV_USE_APPLICATION_DEFAULT_CREDENTIALS = (
    "RS_use_application_default_credentials"
)
_ENV_USE_GCE_CREDENTIALS = "RS_use_gce_credentials"
_ENV_CREDENTIALS_HELPER = "RS_credentials_helper"
_ENV_EXPERIMENTAL_CREDENTIALS_HELPER = "RS_experimental_credentials_helper"

_GCERTAUTH_CFG = _SCRIPT_DIR / "fuchsia-resultstore-gcertauth.cfg"
_DEFAULT_CFG = _SCRIPT_DIR / "fuchsia-resultstore.cfg"


def rsproxy_artifacts(log_dir: Path) -> dict[str, Path]:
    """Returns standard artifact paths produced in an rsproxy log directory."""
    return {
        "log_dir": log_dir,
    }


def _get_host_tag() -> str:
    """Returns the host platform-arch tag (e.g. linux-x64, mac-arm64)."""
    platform = (
        "linux"
        if sys.platform.startswith("linux")
        else "mac"
        if sys.platform == "darwin"
        else os.uname().sysname.lower()
    )
    arch = os.uname().machine
    if arch == "x86_64":
        arch = "x64"
    elif arch.startswith(("armv8", "aarch64")):
        arch = "arm64"
    return f"{platform}-{arch}"


def _is_resultstore_enabled(env: Mapping[str, str]) -> bool:
    """Determines whether ResultStore (rsproxy) is enabled for Ninja builds."""
    if rs_profile.ENV_RESULTSTORE_NINJA in env:
        return env[rs_profile.ENV_RESULTSTORE_NINJA] == "1"
    return bool(env.get(_ENV_RS_SERVICE))


def _is_jobstatus_enabled(env: Mapping[str, str]) -> bool:
    """Returns True if Buildminder JobStatus egress is active in `env`."""
    return bool(env.get(rsclient.ENV_JOBSTATUS_ADDR, "").strip())


class RsproxyMode(enum.Enum):
    """Execution mode for rsproxy_wrap."""

    DISABLED = "disabled"
    LOCAL_JOBSTATUS = "local_jobstatus"
    RESULTSTORE = "resultstore"


def resolve_mode(env: Mapping[str, str]) -> RsproxyMode:
    """Resolves whether rsproxy is disabled, local-only JobStatus, or ResultStore."""
    if _is_resultstore_enabled(env):
        return RsproxyMode.RESULTSTORE
    if _is_jobstatus_enabled(env):
        return RsproxyMode.LOCAL_JOBSTATUS
    return RsproxyMode.DISABLED


def _extract_subbuild_base(command: Sequence[str]) -> str:
    """Extracts subbuild directory base name from -C ninja flags, or 'top'."""
    subbuild_dir: str | None = None
    prev_opt = False
    for arg in command:
        if prev_opt:
            subbuild_dir = arg
            prev_opt = False
        elif arg == "-C":
            prev_opt = True
        elif arg.startswith("-C"):
            subbuild_dir = arg[2:]

    if subbuild_dir:
        return Path(subbuild_dir).name
    return "top"


@dataclasses.dataclass(frozen=True)
class _WrappedCommand:
    """Encapsulates a composed command and its execution environment."""

    command: list[str]
    env: dict[str, str] = dataclasses.field(default_factory=dict)


@dataclasses.dataclass(frozen=True)
class _CliProxyFlags:
    """Summary of relevant CLI flags forwarded to rsproxy."""

    rs_service: str | None = None
    cas_service: str | None = None
    rs_tls_server_name: str | None = None
    cas_tls_server_name: str | None = None
    tls_ca_cert: str | None = None
    rs_instance: str | None = None
    cas_instance: str | None = None
    results_url: str | None = None


def _build_proxy_cli_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        add_help=False,
        allow_abbrev=False,
        exit_on_error=False,
    )
    for field in dataclasses.fields(_CliProxyFlags):
        parser.add_argument(
            f"--{field.name}", nargs="?", const="", default=None
        )
    return parser


_PROXY_CLI_PARSER = _build_proxy_cli_parser()


def _parse_proxy_cli_flags(opts: Sequence[str]) -> _CliProxyFlags:
    """Parses forwarded rsproxy CLI flags via argparse.parse_known_args."""
    parsed, _ = _PROXY_CLI_PARSER.parse_known_args(opts)
    return _CliProxyFlags(
        rs_service=parsed.rs_service,
        cas_service=parsed.cas_service,
        rs_tls_server_name=parsed.rs_tls_server_name,
        cas_tls_server_name=parsed.cas_tls_server_name,
        tls_ca_cert=parsed.tls_ca_cert,
        rs_instance=parsed.rs_instance,
        cas_instance=parsed.cas_instance,
        results_url=parsed.results_url,
    )


@dataclasses.dataclass(frozen=True)
class _EndpointOverrides:
    """Resolved per-endpoint unix-socket and non-unix override state."""

    rs_is_unix: bool = False
    cas_is_unix: bool = False
    rs_overridden: bool = False
    cas_overridden: bool = False

    @property
    def any_overridden(self) -> bool:
        return self.rs_overridden or self.cas_overridden


def _resolve_single_endpoint_override(
    *,
    cli_value: str | None,
    env_key: str,
    profile_host_port: str | None,
    env: Mapping[str, str],
) -> tuple[bool, bool]:
    """Returns `(is_unix_socket, is_non_unix_override)` for one endpoint."""
    if cli_value is not None:
        is_unix = cli_value.startswith("unix://")
        return is_unix, not is_unix
    if env_key not in env:
        return False, False
    effective = env[env_key]
    is_unix = effective.startswith("unix://")
    is_env_override = (
        profile_host_port is not None
        and not is_unix
        and effective.lower() != profile_host_port
    )
    return is_unix, is_env_override


def _resolve_endpoint_overrides(
    profile: rs_profile.RsProfile | None,
    env: Mapping[str, str],
    cli_flags: _CliProxyFlags,
) -> _EndpointOverrides:
    """Computes unix-socket and non-unix override state for RS and CAS."""
    rs_is_unix, rs_overridden = _resolve_single_endpoint_override(
        cli_value=cli_flags.rs_service,
        env_key=_ENV_RS_SERVICE,
        profile_host_port=(
            profile.rs_endpoint.host_port if profile is not None else None
        ),
        env=env,
    )
    cas_is_unix, cas_overridden = _resolve_single_endpoint_override(
        cli_value=cli_flags.cas_service,
        env_key=_ENV_CAS_SERVICE,
        profile_host_port=(
            profile.cas_endpoint.host_port if profile is not None else None
        ),
        env=env,
    )
    return _EndpointOverrides(
        rs_is_unix=rs_is_unix,
        cas_is_unix=cas_is_unix,
        rs_overridden=rs_overridden,
        cas_overridden=cas_overridden,
    )


class _UnsetType(enum.Enum):
    TOKEN = enum.auto()


_UNSET = _UnsetType.TOKEN


def _resolve_auth_type(
    auth_type: auth_env.AuthType,
    use_machine_credentials: bool,
    env: Mapping[str, str],
    fuchsia_dir: Path,
    *,
    profile: rs_profile.RsProfile | None | Literal[_UnsetType.TOKEN] = _UNSET,
) -> auth_env.AuthType:
    """Resolves the effective auth type for rsproxy."""
    active_profile = (
        rs_profile.load_if_present(fuchsia_dir, env)
        if profile is _UNSET
        else profile
    )
    return auth_env.resolve_build_auth_type(
        auth_type=auth_type,
        use_machine_credentials=use_machine_credentials,
        env=env,
        fuchsia_dir=fuchsia_dir,
        service_env_var=auth_env.ENV_RS_AUTH_TYPE,
        profile_auth_type=(
            active_profile.auth_type if active_profile is not None else None
        ),
    )


def _is_service_no_security(
    profile: rs_profile.RsProfile | None,
    env: Mapping[str, str],
    overrides: _EndpointOverrides = _EndpointOverrides(),
) -> bool:
    """Returns True if rsproxy should dial plaintext gRPC without TLS."""
    if profile is not None:
        if overrides.any_overridden:
            return False
        return profile.rs_endpoint.no_security
    return env.get(_ENV_SERVICE_NO_SECURITY, "").lower() == "true"


def _format_rsproxy_prefix(
    fuchsia_dir: Path,
    *,
    rsproxy_options: Sequence[str],
    log_dir: Path | None = None,
    host_tag: str | None = None,
) -> Iterable[str]:
    """Yields rsproxy-wrap.sh command tokens for the given rsproxy options."""
    tag = host_tag or _get_host_tag()
    bin_dir = rsclient.bin_dir(fuchsia_dir, tag)
    proxy_wrap = bin_dir / rsclient.RSPROXY_WRAP_SH
    rsproxy_bin = bin_dir / rsclient.RSPROXY_BIN

    yield str(proxy_wrap)
    yield "--rsproxy"
    yield str(rsproxy_bin)

    if log_dir is not None:
        yield "--log-dir"
        yield str(log_dir)

    yield "--rsproxy_options"
    yield from rsproxy_options
    yield "--"


def _tls_sni_options(
    profile: rs_profile.RsProfile | None,
    env: Mapping[str, str],
    cli_flags: _CliProxyFlags,
) -> list[str]:
    """Returns TLS SNI override flags for rsproxy endpoints when needed."""
    overrides = _resolve_endpoint_overrides(profile, env, cli_flags)
    if _is_service_no_security(profile, env, overrides):
        return []

    # Pass explicit SNI overrides or target hostnames for unix:// proxies
    # so certificate verification matches the remote service, skipping any
    # endpoint whose service address or SNI was explicitly overridden.
    sni_targets = (
        (
            overrides.rs_is_unix,
            overrides.rs_overridden,
            cli_flags.rs_tls_server_name is not None,
            "--rs_tls_server_name",
            profile.rs_endpoint
            if profile is not None
            else rs_profile.DEFAULT_RS_ENDPOINT,
        ),
        (
            overrides.cas_is_unix,
            overrides.cas_overridden,
            cli_flags.cas_tls_server_name is not None,
            "--cas_tls_server_name",
            profile.cas_endpoint
            if profile is not None
            else rs_profile.DEFAULT_CAS_ENDPOINT,
        ),
    )
    options: list[str] = []
    for is_unix, is_overridden, cli_sni_set, flag, endpoint in sni_targets:
        if is_overridden or cli_sni_set:
            continue
        if endpoint.tls_server_name is not None or is_unix:
            options.append(f"{flag}={endpoint.effective_tls_server_name}")
    return options


def _local_jobstatus_prefix(
    fuchsia_dir: Path,
    env: Mapping[str, str],
    *,
    log_dir: Path | None = None,
    override_proxy_options: Sequence[str] = (),
    host_tag: str | None = None,
) -> Iterable[str]:
    """Yields rsproxy prefix tokens for local-only Buildminder JobStatus bridging.

    Omits cloud auth, TLS SNI, and artifact upload flags, and appends
    `--service_no_auth=true` after `override_proxy_options` so rsproxy acts
    purely as a local JobStatus bridge without leaking `RS_*` auth variables
    into the wrapped build's environment.
    """
    lineage = related_invocations.ParentLineage.from_environ(env)
    rsproxy_options = [
        "--project_id=fuchsia",
        *lineage.to_proxy_cli_options(),
        *override_proxy_options,
        "--service_no_auth=true",
    ]
    return _format_rsproxy_prefix(
        fuchsia_dir,
        rsproxy_options=rsproxy_options,
        log_dir=log_dir,
        host_tag=host_tag,
    )


def _generate_rsproxy_prefix(
    fuchsia_dir: Path,
    env: Mapping[str, str],
    *,
    resolved_auth: auth_env.AuthType,
    profile: rs_profile.RsProfile | None,
    log_dir: Path | None = None,
    override_proxy_options: Sequence[str] = (),
    cli_flags: _CliProxyFlags | None = None,
    pre_build_uploads: Sequence[Path | str] = (),
    post_build_uploads: Sequence[Path | str] = (),
    host_tag: str | None = None,
) -> Iterable[str]:
    """Yields command tokens for the rsproxy wrapper prefix up to and including '--'.

    Args:
        fuchsia_dir: Root directory of the Fuchsia checkout.
        env: Environment mapping inspected for proxy sockets, TLS security
            fallback, and Buildminder parent lineage variables.
        resolved_auth: Pre-resolved `AuthType` controlling `--cfg` and
            `--credentials_helper` options.
        profile: Active `RsProfile`, or `None` when none is configured.
        log_dir: Optional directory passed via `--log-dir` for rsproxy logs.
        override_proxy_options: Extra flags appended after generated
            `--rsproxy_options` arguments.
        cli_flags: Pre-parsed summary of `override_proxy_options` (computed
            automatically when omitted).
        pre_build_uploads: File paths forwarded via `--pre_build_uploads`.
        post_build_uploads: File paths forwarded via `--post_build_uploads`.
        host_tag: Optional host platform-arch tag (defaults to auto-detected
            host tag).

    Yields:
        Command-line tokens starting with `rsproxy-wrap.sh` and ending with
        `--`, ready to prepend to the wrapped command.
    """
    tag = host_tag or _get_host_tag()
    rsproxy_options = ["--project_id=fuchsia"]

    if resolved_auth == auth_env.AuthType.LOAS:
        credshelper = auth_env.reclient_credshelper_path(fuchsia_dir, tag)
        rsproxy_options.extend(
            [
                f"--cfg={_GCERTAUTH_CFG}",
                f"--credentials_helper={credshelper}",
            ]
        )
    elif resolved_auth == auth_env.AuthType.OAUTH:
        rsproxy_options.append(f"--cfg={_DEFAULT_CFG}")

    effective_cli_flags = (
        cli_flags
        if cli_flags is not None
        else _parse_proxy_cli_flags(override_proxy_options)
    )
    rsproxy_options.extend(_tls_sni_options(profile, env, effective_cli_flags))

    for upload in pre_build_uploads:
        rsproxy_options.extend(["--pre_build_uploads", str(upload)])
    for upload in post_build_uploads:
        rsproxy_options.extend(["--post_build_uploads", str(upload)])

    # Lineage options: Forward parent build and action lineage for Buildminder.
    lineage = related_invocations.ParentLineage.from_environ(env)
    rsproxy_options.extend(lineage.to_proxy_cli_options())
    rsproxy_options.extend(override_proxy_options)

    return _format_rsproxy_prefix(
        fuchsia_dir,
        rsproxy_options=rsproxy_options,
        log_dir=log_dir,
        host_tag=tag,
    )


def _clear_serialized_endpoint_env(
    env: dict[str, str],
    profile: rs_profile.RsProfile,
    *,
    fuchsia_dir: Path | None,
    cli_flags: _CliProxyFlags,
) -> None:
    """Clears endpoint RS_* vars that still match serialized profile values."""
    profile_defaults: dict[str, str] = {}
    if cli_flags.rs_service is not None:
        profile_defaults[_ENV_RS_SERVICE] = profile.rs_endpoint.host_port
    if cli_flags.cas_service is not None:
        profile_defaults[_ENV_CAS_SERVICE] = profile.cas_endpoint.host_port
    if fuchsia_dir is not None and _ENV_TLS_CA_CERT in env:
        resolved_ca_cert = profile.resolve_tls_ca_cert(fuchsia_dir)
        if resolved_ca_cert is not None:
            profile_defaults[_ENV_TLS_CA_CERT] = str(resolved_ca_cert)

    for env_var, profile_value in profile_defaults.items():
        if env.get(env_var) == profile_value:
            env.pop(env_var, None)


def _apply_endpoint_env(
    env: dict[str, str],
    *,
    base_env: Mapping[str, str],
    profile: rs_profile.RsProfile | None,
    fuchsia_dir: Path | None,
    cli_flags: _CliProxyFlags,
) -> None:
    """Applies profile and override endpoint/TLS settings to `env`."""

    def set_default(env_var: str, cli_value: str | None, value: str) -> None:
        if cli_value is None:
            env.setdefault(env_var, value)

    overrides = _resolve_endpoint_overrides(profile, base_env, cli_flags)

    if profile is not None:
        set_default(
            _ENV_RS_INSTANCE, cli_flags.rs_instance, profile.rs_instance
        )
        set_default(
            _ENV_CAS_INSTANCE, cli_flags.cas_instance, profile.cas_instance
        )
        set_default(
            related_invocations.ENV_RESULTS_URL,
            cli_flags.results_url,
            profile.results_url,
        )
        set_default(
            _ENV_RS_SERVICE, cli_flags.rs_service, profile.rs_endpoint.host_port
        )
        set_default(
            _ENV_CAS_SERVICE,
            cli_flags.cas_service,
            profile.cas_endpoint.host_port,
        )

        if overrides.any_overridden:
            # Clear stale RS_service_no_security=true and matching serialized
            # profile endpoint vars so active-profile settings do not bleed onto
            # the overridden non-unix service.
            env.pop(_ENV_SERVICE_NO_SECURITY, None)
            if rs_profile.has_serialized_profile_env(base_env):
                _clear_serialized_endpoint_env(
                    env,
                    profile,
                    fuchsia_dir=fuchsia_dir,
                    cli_flags=cli_flags,
                )
            return

    if _is_service_no_security(profile, base_env, overrides):
        env[_ENV_SERVICE_NO_SECURITY] = "true"
        env.pop(_ENV_TLS_CA_CERT, None)
        return

    # Clear any stale RS_service_no_security=true from the caller's
    # environment so a TLS-enabled profile enforces TLS.
    env.pop(_ENV_SERVICE_NO_SECURITY, None)
    if (
        profile is not None
        and fuchsia_dir is not None
        and _ENV_TLS_CA_CERT not in env
        and cli_flags.tls_ca_cert is None
    ):
        resolved_ca_cert = profile.resolve_tls_ca_cert(fuchsia_dir)
        if resolved_ca_cert is not None:
            env[_ENV_TLS_CA_CERT] = str(resolved_ca_cert)


def _rsproxy_env(
    base_env: Mapping[str, str],
    log_dir: Path | None = None,
    auth_type: auth_env.AuthType = auth_env.AuthType.AUTO,
    python_dir: Path | None = None,
    *,
    profile: rs_profile.RsProfile | None = None,
    fuchsia_dir: Path | None = None,
    cli_flags: _CliProxyFlags = _CliProxyFlags(),
) -> dict[str, str]:
    """Curates environment variables needed for rsproxy execution."""
    env = dict(base_env)

    if auth_type == auth_env.AuthType.NONE:
        # service_no_auth=true is required for TLS (grpcs://) backends with no
        # authentication; plaintext grpc:// implies it via service_no_security.
        env[_ENV_SERVICE_NO_AUTH] = "true"
        env[_ENV_USE_APPLICATION_DEFAULT_CREDENTIALS] = "false"
        env[_ENV_USE_GCE_CREDENTIALS] = "false"
        env[_ENV_CREDENTIALS_HELPER] = ""
        env[_ENV_EXPERIMENTAL_CREDENTIALS_HELPER] = ""
    elif auth_type == auth_env.AuthType.MACHINE:
        env.pop(_ENV_SERVICE_NO_AUTH, None)
        env[_ENV_USE_APPLICATION_DEFAULT_CREDENTIALS] = "false"
        env[_ENV_USE_GCE_CREDENTIALS] = "true"
        env[_ENV_CREDENTIALS_HELPER] = ""
        env[_ENV_EXPERIMENTAL_CREDENTIALS_HELPER] = ""
    else:
        env.pop(_ENV_SERVICE_NO_AUTH, None)
        env.pop(_ENV_USE_APPLICATION_DEFAULT_CREDENTIALS, None)
        env.pop(_ENV_USE_GCE_CREDENTIALS, None)
        env.pop(_ENV_CREDENTIALS_HELPER, None)
        env.pop(_ENV_EXPERIMENTAL_CREDENTIALS_HELPER, None)

    _apply_endpoint_env(
        env,
        base_env=base_env,
        profile=profile,
        fuchsia_dir=fuchsia_dir,
        cli_flags=cli_flags,
    )

    if log_dir is not None:
        env[_ENV_LOG_DIR] = str(log_dir)

    # Workaround: avoid DNS lookup of "localhost" for GCE metadata host.
    gce_meta_host = env.get("GCE_METADATA_HOST")
    if gce_meta_host:
        env["GCE_METADATA_HOST"] = gce_meta_host.replace(
            "localhost", "127.0.0.1"
        )

    # Ensure python3 bindir is in PATH for mkfifo and sleep in rsproxy-wrap.sh.
    py_bindir = str(python_dir or Path(sys.executable).parent)
    current_path = env.get("PATH", "")
    env["PATH"] = f"{py_bindir}:{current_path}" if current_path else py_bindir

    return env


def _local_jobstatus_env(
    base_env: Mapping[str, str],
    log_dir: Path | None,
) -> dict[str, str]:
    """Curates environment variables for local-only rsproxy JobStatus bridging.

    Blanks out ResultStore and CAS service endpoints and pops RSPROXY_CFG and
    RS_* auth/TLS overrides so rsproxy only forwards Ninja events to
    Buildminder via JOBSTATUS_ADDR without running config credential
    resolution or overriding besproxy's CLI auth flags in child Bazel
    invocations. Preserves serialized RsProfile metadata (RS_rs_instance,
    RS_cas_instance, RS_results_url, FX_BUILD_INTERNAL_RS_*) when ResultStore
    is enabled for Bazel only.
    """
    env = dict(base_env)
    env[_ENV_RS_SERVICE] = ""
    env[_ENV_CAS_SERVICE] = ""
    # Default RS_results_url to "" when unset so rsninja.py neither loads
    # RsProfile from disk nor raises while RSPROXY_FIFO is active. In
    # resultstore=bazel builds, preserve the serialized RS_results_url so child
    # Bazel invocations still reconstruct RsProfile (trading off a
    # RESULTSTORE_PARENT_BUILD_LINK pointing to an un-uploaded Ninja invocation
    # from rsninja.py so Buildminder retains RESULTSTORE_PARENT_BUILD_ID for
    # failure folding).
    env.setdefault(related_invocations.ENV_RESULTS_URL, "")
    # Pop RSPROXY_CFG (which upstream rsproxy-wrap.sh injects via --cfg when
    # non-empty) and RS_* auth/TLS overrides so ambient config files or auth
    # settings do not trigger credential resolution/validation in rsproxy or
    # override besproxy CLI auth flags in child Bazel invocations.
    for var in (
        _ENV_RSPROXY_CFG,
        _ENV_SERVICE_NO_AUTH,
        _ENV_USE_APPLICATION_DEFAULT_CREDENTIALS,
        _ENV_USE_GCE_CREDENTIALS,
        _ENV_CREDENTIALS_HELPER,
        _ENV_EXPERIMENTAL_CREDENTIALS_HELPER,
        _ENV_SERVICE_NO_SECURITY,
        _ENV_TLS_CA_CERT,
    ):
        env.pop(var, None)

    if log_dir is not None:
        env[_ENV_LOG_DIR] = str(log_dir)

    # Ensure python3 bindir is in PATH for mkfifo and sleep in rsproxy-wrap.sh.
    py_bindir = str(Path(sys.executable).parent)
    current_path = env.get("PATH", "")
    env["PATH"] = f"{py_bindir}:{current_path}" if current_path else py_bindir

    return env


def _compose_rsproxy_command(
    command: Sequence[str],
    fuchsia_dir: Path,
    env: Mapping[str, str],
    log_dir: Path | None = None,
    auth_type: auth_env.AuthType = auth_env.AuthType.AUTO,
    use_machine_credentials: bool = False,
    override_proxy_options: Sequence[str] = (),
    pre_build_uploads: Sequence[Path | str] = (),
    post_build_uploads: Sequence[Path | str] = (),
    host_tag: str | None = None,
) -> _WrappedCommand:
    """Composes the rsproxy wrapper command line and environment."""
    mode = resolve_mode(env)

    # If neither ResultStore uploads nor Buildminder JobStatus egress is active,
    # run the original command directly without rsproxy.
    if mode is RsproxyMode.DISABLED:
        return _WrappedCommand(command=list(command), env=dict(env))

    # Setup log dir and subbuild nesting if needed.
    subbuild_base = _extract_subbuild_base(command)
    effective_log_dir = log_dir
    if effective_log_dir is None and _ENV_LOG_DIR in env:
        effective_log_dir = Path(env[_ENV_LOG_DIR]) / subbuild_base

    if effective_log_dir is not None:
        effective_log_dir.mkdir(parents=True, exist_ok=True)

    if mode is RsproxyMode.LOCAL_JOBSTATUS:
        prefix = list(
            _local_jobstatus_prefix(
                fuchsia_dir=fuchsia_dir,
                env=env,
                log_dir=effective_log_dir,
                override_proxy_options=override_proxy_options,
                host_tag=host_tag,
            )
        )
        curated_env = _local_jobstatus_env(
            base_env=env,
            log_dir=effective_log_dir,
        )
        return _WrappedCommand(command=prefix + list(command), env=curated_env)

    profile = rs_profile.load_if_present(fuchsia_dir, env)
    resolved_auth = _resolve_auth_type(
        auth_type=auth_type,
        use_machine_credentials=use_machine_credentials,
        env=env,
        fuchsia_dir=fuchsia_dir,
        profile=profile,
    )
    cli_flags = _parse_proxy_cli_flags(override_proxy_options)

    prefix = list(
        _generate_rsproxy_prefix(
            fuchsia_dir=fuchsia_dir,
            env=env,
            resolved_auth=resolved_auth,
            profile=profile,
            log_dir=effective_log_dir,
            override_proxy_options=override_proxy_options,
            cli_flags=cli_flags,
            pre_build_uploads=pre_build_uploads,
            post_build_uploads=post_build_uploads,
            host_tag=host_tag,
        )
    )

    curated_env = _rsproxy_env(
        base_env=env,
        log_dir=effective_log_dir,
        auth_type=resolved_auth,
        profile=profile,
        fuchsia_dir=fuchsia_dir,
        cli_flags=cli_flags,
    )

    return _WrappedCommand(command=prefix + list(command), env=curated_env)


def _parse_args(
    argv: Sequence[str],
) -> tuple[argparse.Namespace, list[str], list[str]]:
    parser = argparse.ArgumentParser(
        description=__doc__,
        usage="%(prog)s [options] -- command [args...]",
    )
    parser.add_argument(
        "--fuchsia-dir",
        type=Path,
        default=_DEFAULT_FUCHSIA_DIR,
        help="Path to the Fuchsia checkout root.",
    )
    parser.add_argument(
        "--log-dir",
        type=Path,
        default=None,
        help="Directory where rsproxy logs should be saved.",
    )
    parser.add_argument(
        "--auth-type",
        type=str,
        default=auth_env.AuthType.AUTO.value,
        help="Authentication method (loas, oauth, machine, none, auto).",
    )
    parser.add_argument(
        "--use-machine-credentials",
        action="store_true",
        help="Use GCE machine credentials unconditionally.",
    )
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Print verbose execution details.",
    )
    parser.add_argument(
        "--pre_build_uploads",
        action="append",
        default=[],
        help="Files to upload prior to build execution.",
    )
    parser.add_argument(
        "--post_build_uploads",
        action="append",
        default=[],
        help="Files to upload after build completion.",
    )

    args_list = list(argv)
    wrapped_command: list[str]
    if "--" in args_list:
        sep_idx = args_list.index("--")
        opt_args = args_list[:sep_idx]
        wrapped_command = args_list[sep_idx + 1 :]
    else:
        opt_args = args_list
        wrapped_command = []

    parsed_args, extra_proxy_opts = parser.parse_known_args(opt_args)
    return parsed_args, extra_proxy_opts, wrapped_command


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    args, extra_proxy_opts, wrapped_command = _parse_args(list(argv))

    if not wrapped_command:
        sys.stderr.write(
            f"{_SCRIPT_NAME}: error: A command must be specified after '--'.\n"
        )
        return 2

    wrapped = _compose_rsproxy_command(
        command=wrapped_command,
        fuchsia_dir=args.fuchsia_dir,
        env=env,
        log_dir=args.log_dir,
        auth_type=auth_env.AuthType(args.auth_type),
        use_machine_credentials=args.use_machine_credentials,
        override_proxy_options=extra_proxy_opts,
        pre_build_uploads=args.pre_build_uploads,
        post_build_uploads=args.post_build_uploads,
    )

    if args.verbose:
        sys.stderr.write(f"[{_SCRIPT_NAME}] Executing: {wrapped.command}\n")

    os.execvpe(wrapped.command[0], wrapped.command, wrapped.env)
    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
