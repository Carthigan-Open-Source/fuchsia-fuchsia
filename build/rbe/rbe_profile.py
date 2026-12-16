#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""RBE profile dataclass, loaders, and subcommand CLI."""

import dataclasses
import fnmatch
import functools
import json
import os
import pathlib
import posixpath
import sys
from collections.abc import Mapping
from typing import Any

from build.python.modules.serialization import serialization
from build.scripts import service_profile

DEFAULT_RBE_SERVICE = "grpcs://remotebuildexecution.googleapis.com:443"
DEFAULT_RBE_ENDPOINT = service_profile.parse_grpc_uri(
    DEFAULT_RBE_SERVICE, field_name="rbe_service"
)

# Environment variables used for serialization and child process communication.
# RBE_instance, RBE_service, RBE_cas_service, RBE_service_no_security,
# RBE_tls_server_name, and RBE_compression_threshold are read directly by
# reclient's reproxy tool to select endpoints, transport security, and compression.
_ENV_RBE_INSTANCE = "RBE_instance"
_ENV_RECLIENT_SERVICE = "RBE_service"
_ENV_RECLIENT_CAS_SERVICE = "RBE_cas_service"
_ENV_RECLIENT_SERVICE_NO_SECURITY = "RBE_service_no_security"
_ENV_RECLIENT_TLS_CA_CERT = "RBE_tls_ca_cert"
_ENV_RECLIENT_TLS_SERVER_NAME = "RBE_tls_server_name"
_ENV_RECLIENT_COMPRESSION_THRESHOLD = "RBE_compression_threshold"
# Preserves the profile's logical gRPC URIs even when RBE_service is overridden
# to a local unix:// proxy socket by main_build.py.
_ENV_RBE_SERVICE_URI = "FX_BUILD_INTERNAL_RBE_SERVICE"
_ENV_CAS_SERVICE_URI = "FX_BUILD_INTERNAL_RBE_CAS_SERVICE"
_ENV_TLS_CA_CERT = "FX_BUILD_INTERNAL_RBE_TLS_CA_CERT"
_ENV_TLS_SERVER_NAME = "FX_BUILD_INTERNAL_RBE_TLS_SERVER_NAME"
_ENV_EXEC_ROOT = "FX_BUILD_INTERNAL_RBE_REMOTE_EXEC_ROOT"
_ENV_CONTAINER_IMAGE = "FX_BUILD_INTERNAL_RBE_CONTAINER_IMAGE"
_ENV_OS_FAMILY = "FX_BUILD_INTERNAL_RBE_OS_FAMILY"
_ENV_WORKER_POOLS = "FX_BUILD_INTERNAL_RBE_WORKER_POOLS"
_ENV_AUTH_TYPE = "FX_BUILD_INTERNAL_RBE_AUTH_TYPE"
# Unlike ENV_PROFILE_NAME, this isn't in the @fuchsia_build_config repository
# rule's `environ`, so exporting it to builds doesn't make Bazel re-run that
# rule.
_ENV_INTERNAL_PROFILE_NAME = "FX_BUILD_INTERNAL_RBE_PROFILE_NAME"
# Lets users pick a profile for one command. Unlike the variables above, it's
# not set by to_env_dict(), because the @fuchsia_build_config repository rule
# re-runs whenever its value changes between Bazel commands.
ENV_PROFILE_NAME = "FX_BUILD_RBE_PROFILE"
# RBE_platform is read directly by reclient's rewrapper tool to select default platform properties.
_ENV_RBE_PLATFORM = "RBE_platform"

# All profile-derived environment variables cleared by strip_env() /
# apply_profile_override() so ambient serialized state cannot shadow a new
# profile selection.
_SERIALIZED_ENV_VARS = frozenset(
    {
        _ENV_RBE_INSTANCE,
        _ENV_RECLIENT_SERVICE,
        _ENV_RECLIENT_CAS_SERVICE,
        _ENV_RECLIENT_SERVICE_NO_SECURITY,
        _ENV_RECLIENT_TLS_CA_CERT,
        _ENV_RECLIENT_TLS_SERVER_NAME,
        _ENV_RECLIENT_COMPRESSION_THRESHOLD,
        _ENV_RBE_SERVICE_URI,
        _ENV_CAS_SERVICE_URI,
        _ENV_TLS_CA_CERT,
        _ENV_TLS_SERVER_NAME,
        _ENV_EXEC_ROOT,
        _ENV_CONTAINER_IMAGE,
        _ENV_OS_FAMILY,
        _ENV_WORKER_POOLS,
        _ENV_AUTH_TYPE,
        _ENV_INTERNAL_PROFILE_NAME,
        _ENV_RBE_PLATFORM,
    }
)

# Internal FX_BUILD_INTERNAL_* variables uniquely emitted by to_env_dict().
# Used to detect a serialized profile environment without misinterpreting
# standalone tool-native RBE_* overrides (e.g. RBE_instance).
_INTERNAL_SERIALIZED_ENV_VARS = frozenset(
    v for v in _SERIALIZED_ENV_VARS if v.startswith("FX_BUILD_INTERNAL_")
)

# Mandatory pool entries that must be present in worker_pools.
_REQUIRED_WORKER_POOLS = frozenset({"default", "large"})

# Path relative to fuchsia directory for RBE profiles directory
_PROFILES_DIR = pathlib.Path("build/rbe/profiles")

# Path relative to fuchsia directory for the active sticky RBE profile JSON config.
_CONFIG_PATH = pathlib.Path(".fx/config/rbe_profile.json")

type JSONObject = service_profile.JSONObject


def _has_glob_magic(part: str) -> bool:
    """Returns True if a path segment contains fnmatch wildcard characters."""
    return any(c in "*?[]" for c in part)


def _normalize_posix_abspath(
    path: pathlib.PurePosixPath,
) -> pathlib.PurePosixPath:
    """Lexically normalizes '.' and '..' segments in an absolute POSIX path."""
    return pathlib.PurePosixPath(posixpath.normpath(str(path)))


def _validate_remote_exec_root(
    root: pathlib.PurePosixPath,
) -> pathlib.PurePosixPath:
    """Validates and normalizes an RbeProfile remote_exec_root path/pattern.

    Args:
        root: Configured remote execution workspace root path or fixed-depth
            single-segment glob pattern.

    Returns:
        Lexically normalized PurePosixPath.

    Raises:
        ValueError: If `root` is not an absolute single-slash POSIX path,
            contains `..` segments, or contains recursive `**` wildcards.
    """
    if not root.is_absolute() or root.parts[0] != "/":
        raise ValueError(
            f"remote_exec_root must be an absolute path, got '{root}'"
        )
    exec_root_parts = root.parts[1:]
    if ".." in exec_root_parts:
        raise ValueError(
            f"remote_exec_root must not contain '..' segments, got '{root}'"
        )
    if any("**" in part for part in exec_root_parts):
        raise ValueError(
            "remote_exec_root does not support recursive '**' wildcards "
            f"(only fixed-depth single-segment globs are allowed), got '{root}'"
        )
    return _normalize_posix_abspath(root)


def _parse_optional_int(raw: str | None, env_var: str) -> int | None:
    """Parses an optional integer environment value."""
    if raw is None or raw == "":
        return None
    try:
        return int(raw)
    except ValueError as err:
        raise ValueError(f"{env_var} must be an integer, got '{raw}'") from err


def _validate_compression_threshold(value: object) -> None:
    """Validates an optional compression_threshold before/during dataclass init."""
    if value is not None and (
        isinstance(value, bool) or not isinstance(value, int)
    ):
        raise ValueError(
            "compression_threshold must be an integer, got "
            f"{type(value).__name__}: {value!r}"
        )


@dataclasses.dataclass(frozen=True)
class RbeProfile:
    """Represents a validated Remote Build Execution (RBE) profile configuration.

    Attributes:
        rbe_instance: The RBE instance name. When `auth_type` is `"google"`,
            must match the GCP format `projects/{project_id}/instances/{instance_name}`
            (e.g., `projects/rbe-fuchsia-prod/instances/default`). Non-Google
            RBE backends (`auth_type != "google"`) may use any REAPI instance
            name (including `""` or `"default"`).
        remote_exec_root: The absolute root path (or fixed-depth single-segment
            glob pattern, such as `/tmp/buildbox-*` or `/`) of the execution
            workspace on remote workers (typically `/b/f/w`). Recursive `**`
            wildcards are not supported.
        container_image: The fully-qualified Docker container image URI for
            the baseline remote execution environment (e.g. `docker://gcr.io/...`).
            Individual actions can override this per-action (in GN/Ninja via
            `--platform=container-image=<uri>` and in Bazel via
            `exec_properties = {"container-image": "<uri>"}`).
            Note: If multiple named container environments are needed in the
            future (e.g. clang_tot, android_ndk, gpu), an optional
            `container_images: dict[str, str]` mapping abstract environment
            names to concrete URIs can be added to the profile schema.
        worker_pools: A dictionary mapping abstract worker pool names (e.g.,
            "default", "large") to concrete remote execution platform property
            strings formatted as "key=value" (e.g., "Pool=default",
            "Pool=large_worker"). In reclient/rewrapper, these are forwarded via
            `--platform=key=value`. In Bazel, these are parsed into
            `exec_properties = {"key": "value"}`. Both the property key (e.g.,
            "Pool") and property value are derived directly from this string.
        auth_type: Authentication mechanism ("google" or "none").
        rbe_service: The gRPC endpoint URI for the RBE service, using `grpcs://`
            (TLS, default port 443) or `grpc://` (plaintext, default port 80),
            such as `grpcs://remotebuildexecution.googleapis.com:443` or
            `grpc://localhost:50051`. Configures remote execution (and, when
            `cas_service` is omitted, remote action/CAS cache) endpoints in
            Bazel and reclient.
        cas_service: Optional separate gRPC endpoint URI for CAS/ActionCache
            (for split Execution vs. CAS deployments). Defaults to `rbe_service`
            when omitted and must use the same scheme (`grpcs://` or `grpc://`)
            as `rbe_service` because reclient shares a single `service_no_security`
            setting across both endpoints.
        tls_ca_cert: Optional path to a PEM-encoded TLS root CA certificate
            bundle for verifying self-signed or private-CA `grpcs://` RBE
            endpoints. May be absolute, `~`-prefixed, or relative to the
            Fuchsia checkout root; cannot be used with plaintext `grpc://`
            endpoints.
        tls_server_name: Optional TLS SNI / server certificate hostname override
            for `grpcs://` endpoints (for reclient and `fx rbe diagnose`, e.g.
            when connecting via IP address, port-forward, or proxy). Cannot be
            used with plaintext `grpc://` endpoints.
        compression_threshold: Optional Bytestream compression threshold in
            bytes for reclient (`RBE_compression_threshold`). Negative values
            (e.g. `-1`) disable compression; `None` defers to `fuchsia-reproxy.cfg`
            (or `reproxy-no-compress.cfg`).
    """

    rbe_instance: str
    remote_exec_root: pathlib.PurePosixPath
    container_image: str
    # LINT.IfChange(rbe_worker_pools)
    worker_pools: dict[str, str]
    # LINT.ThenChange(//build/bazel_sdk/bazel_rules_fuchsia/common/fuchsia_platform_build.bzl:rbe_worker_pools)
    profile_name: str
    os_family: str
    auth_type: str = service_profile.ProfileAuthType.GOOGLE
    rbe_service: str = DEFAULT_RBE_SERVICE
    cas_service: str | None = None
    tls_ca_cert: str | None = None
    tls_server_name: str | None = None
    compression_threshold: int | None = None

    def __post_init__(self) -> None:
        rbe_endpoint = service_profile.parse_grpc_uri(
            self.rbe_service,
            field_name="rbe_service",
            tls_server_name=self.tls_server_name,
        )
        object.__setattr__(self, "rbe_service", rbe_endpoint.uri)
        object.__setattr__(
            self, "tls_server_name", rbe_endpoint.tls_server_name
        )
        # Pre-populate the cached_property slots so serialization.py does not
        # see annotated fields while repeated accesses avoid re-parsing URIs.
        object.__setattr__(self, "rbe_endpoint", rbe_endpoint)
        if rbe_endpoint.no_security and self.uses_google_auth:
            raise ValueError(
                "Plaintext 'grpc://' rbe_service cannot be used when auth_type "
                "is 'google'; use 'grpcs://' or set auth_type to 'none'"
            )
        raw_cas_service = None if self.cas_service == "" else self.cas_service
        if raw_cas_service is not None:
            cas_endpoint = service_profile.parse_grpc_uri(
                raw_cas_service,
                field_name="cas_service",
                tls_server_name=self.tls_server_name,
            )
            if cas_endpoint.no_security != rbe_endpoint.no_security:
                raise ValueError(
                    "cas_service and rbe_service must use the same scheme "
                    "('grpcs://' or 'grpc://'), got "
                    f"cas_service='{self.cas_service}' and "
                    f"rbe_service='{self.rbe_service}'"
                )
            object.__setattr__(self, "cas_service", cas_endpoint.uri)
            object.__setattr__(self, "cas_endpoint", cas_endpoint)
        else:
            object.__setattr__(self, "cas_service", None)
            object.__setattr__(self, "cas_endpoint", None)
        object.__setattr__(
            self,
            "tls_ca_cert",
            service_profile.validate_tls_ca_cert(
                self.tls_ca_cert,
                allow_tls=rbe_endpoint.use_tls,
            ),
        )
        _validate_compression_threshold(self.compression_threshold)
        # Non-Google backends (auth_type != "google") may use any REAPI
        # instance name (including "", "main", or "default").
        if self.uses_google_auth and not self.rbe_instance.startswith(
            "projects/"
        ):
            raise ValueError(
                "rbe_instance must start with 'projects/' when auth_type is "
                "'google' (non-Google auth types allow any instance name), "
                f"got '{self.rbe_instance}'"
            )
        # object.__setattr__ is required to normalize fields on a frozen dataclass.
        object.__setattr__(
            self,
            "remote_exec_root",
            _validate_remote_exec_root(self.remote_exec_root),
        )
        missing_pools = _REQUIRED_WORKER_POOLS - set(self.worker_pools.keys())
        if missing_pools:
            raise ValueError(
                f"worker_pools is missing required pool entries: {sorted(missing_pools)}"
            )
        for pool_name, pool_spec in self.worker_pools.items():
            if not isinstance(pool_spec, str) or "=" not in pool_spec:
                raise ValueError(
                    f"worker_pools['{pool_name}'] must be a 'key=value' platform property string, got '{pool_spec}'"
                )

    @functools.cached_property
    def rbe_endpoint(self) -> service_profile.GrpcEndpoint:
        """Returns the normalized gRPC endpoint metadata for `rbe_service`."""
        return service_profile.parse_grpc_uri(
            self.rbe_service,
            field_name="rbe_service",
            tls_server_name=self.tls_server_name,
        )

    @functools.cached_property
    def cas_endpoint(self) -> service_profile.GrpcEndpoint | None:
        """Returns normalized gRPC endpoint metadata for `cas_service`, or None."""
        if self.cas_service is None:
            return None
        return service_profile.parse_grpc_uri(
            self.cas_service,
            field_name="cas_service",
            tls_server_name=self.tls_server_name,
        )

    @property
    def effective_cas_endpoint(self) -> service_profile.GrpcEndpoint:
        """Returns the effective CAS/ActionCache endpoint (defaults to `rbe_endpoint`)."""
        return (
            self.cas_endpoint
            if self.cas_endpoint is not None
            else self.rbe_endpoint
        )

    def resolve_tls_ca_cert(
        self, fuchsia_dir: pathlib.Path
    ) -> pathlib.Path | None:
        """Resolves `tls_ca_cert` against `~` and `fuchsia_dir` if configured."""
        return service_profile.resolve_tls_ca_cert(
            self.tls_ca_cert, fuchsia_dir
        )

    @property
    def remote_exec_root_has_wildcards(self) -> bool:
        """Returns True if remote_exec_root contains any glob wildcards."""
        return any(
            _has_glob_magic(part) for part in self.remote_exec_root.parts[1:]
        )

    def _remote_exec_root_suffix(
        self, path: pathlib.PurePath | str
    ) -> tuple[str, ...] | None:
        raw_path = pathlib.PurePosixPath(path)
        if not raw_path.is_absolute() or raw_path.parts[0] != "/":
            return None
        norm_path = _normalize_posix_abspath(raw_path)
        pattern_parts = self.remote_exec_root.parts[1:]
        actual_parts = norm_path.parts[1:]
        prefix_len = len(pattern_parts)
        if len(actual_parts) < prefix_len:
            return None
        if not all(
            fnmatch.fnmatchcase(actual, pat)
            for actual, pat in zip(actual_parts[:prefix_len], pattern_parts)
        ):
            return None
        return actual_parts[prefix_len:]

    def matches_remote_exec_root(
        self, actual_root: pathlib.PurePath | str
    ) -> bool:
        """Returns True if an observed worker root path matches remote_exec_root."""
        return self._remote_exec_root_suffix(actual_root) == ()

    def strip_remote_exec_root(
        self, path: pathlib.PurePath | str
    ) -> pathlib.PurePosixPath | None:
        """Strips the remote_exec_root prefix from an absolute descendant path.

        Returns the relative path under remote_exec_root if `path` is strictly
        inside a directory matching `remote_exec_root`, or None otherwise.
        """
        suffix = self._remote_exec_root_suffix(path)
        if not suffix:
            return None
        return pathlib.PurePosixPath(*suffix)

    def format_remote_exec_root_mismatch(
        self, actual_root: pathlib.PurePath | str
    ) -> str:
        """Formats an actionable error message when a worker root mismatches."""
        return (
            f"Remote worker execution root '{actual_root}' does not match "
            f"remote_exec_root '{self.remote_exec_root}' configured in RBE "
            f"profile '{self.profile_name}'.\n"
            'Update "remote_exec_root" in your RBE profile JSON '
            "(fixed-depth single-segment globs like '/tmp/buildbox-*' and '/' "
            "are supported; recursive '**' wildcards are not supported)."
        )

    @property
    def uses_google_auth(self) -> bool:
        """Returns True if this profile authenticates with Google Cloud."""
        return self.auth_type == service_profile.ProfileAuthType.GOOGLE

    @property
    def auth_disabled(self) -> bool:
        """Returns True if this profile explicitly disables authentication."""
        return self.auth_type == service_profile.ProfileAuthType.NONE

    @property
    def quota_project(self) -> str:
        """Extracts the GCP project ID from rbe_instance, or empty string if not found."""
        return service_profile.extract_gcp_project_id(self.rbe_instance)

    def to_env_dict(
        self, *, fuchsia_dir: pathlib.Path | None = None
    ) -> dict[str, str]:
        """Serializes properties to standard environment variables for subprocesses."""
        default_pool = self.worker_pools.get("default")
        if not default_pool:
            raise ValueError(
                "worker_pools must define a 'default' worker pool entry"
            )
        platform_spec = f"container-image={self.container_image},{default_pool}"
        env_dict = {
            _ENV_RBE_INSTANCE: self.rbe_instance,
            _ENV_RBE_SERVICE_URI: self.rbe_service,
            _ENV_RECLIENT_SERVICE: self.rbe_endpoint.host_port,
            _ENV_RECLIENT_SERVICE_NO_SECURITY: (
                "true" if self.rbe_endpoint.no_security else "false"
            ),
            _ENV_EXEC_ROOT: str(self.remote_exec_root),
            _ENV_CONTAINER_IMAGE: self.container_image,
            _ENV_OS_FAMILY: self.os_family,
            _ENV_WORKER_POOLS: json.dumps(self.worker_pools),
            _ENV_AUTH_TYPE: self.auth_type,
            _ENV_INTERNAL_PROFILE_NAME: self.profile_name,
            _ENV_RBE_PLATFORM: platform_spec,
        }
        if self.tls_ca_cert is not None:
            env_dict[_ENV_TLS_CA_CERT] = self.tls_ca_cert
            if fuchsia_dir is not None:
                resolved_ca_cert = self.resolve_tls_ca_cert(fuchsia_dir)
                if resolved_ca_cert is not None:
                    env_dict[_ENV_RECLIENT_TLS_CA_CERT] = str(resolved_ca_cert)
        if self.cas_endpoint is not None:
            env_dict[_ENV_CAS_SERVICE_URI] = self.cas_endpoint.uri
            env_dict[_ENV_RECLIENT_CAS_SERVICE] = self.cas_endpoint.host_port
        if self.tls_server_name is not None:
            env_dict[_ENV_TLS_SERVER_NAME] = self.tls_server_name
            env_dict[_ENV_RECLIENT_TLS_SERVER_NAME] = self.tls_server_name
        if self.compression_threshold is not None:
            env_dict[_ENV_RECLIENT_COMPRESSION_THRESHOLD] = str(
                self.compression_threshold
            )
        return env_dict

    @classmethod
    def from_dict(cls, data: JSONObject) -> "RbeProfile":
        """Creates an RbeProfile instance from a raw dictionary."""
        _validate_compression_threshold(data.get("compression_threshold"))
        try:
            return serialization.instance_from_dict(cls, data)
        except (KeyError, TypeError) as e:
            raise ValueError(
                f"Validation failed when parsing RbeProfile: {e}."
            ) from e

    @classmethod
    def from_env_dict(cls, environ: Mapping[str, str]) -> "RbeProfile":
        """Reconstructs an RbeProfile instance from environment variables."""
        if _ENV_RBE_INSTANCE not in environ:
            raise ValueError(
                f"{_ENV_RBE_INSTANCE} must be present in environment"
            )
        rbe_instance = environ[_ENV_RBE_INSTANCE]

        exec_root_str = environ.get(_ENV_EXEC_ROOT)
        if not exec_root_str or not exec_root_str.startswith("/"):
            raise ValueError(
                f"{_ENV_EXEC_ROOT} must be an absolute path in environment, got '{exec_root_str}'"
            )

        container_image = environ.get(_ENV_CONTAINER_IMAGE)
        if not container_image:
            raise ValueError(
                f"{_ENV_CONTAINER_IMAGE} must be present in environment"
            )

        os_family = environ.get(_ENV_OS_FAMILY)
        if not os_family:
            raise ValueError(f"{_ENV_OS_FAMILY} must be present in environment")

        worker_pools_raw = environ.get(_ENV_WORKER_POOLS, "{}")
        try:
            worker_pools = json.loads(worker_pools_raw)
        except json.JSONDecodeError as e:
            raise ValueError(
                f"Failed to decode worker pools JSON from environment: {e}"
            ) from e
        missing_pools = _REQUIRED_WORKER_POOLS - set(worker_pools.keys())
        if missing_pools:
            raise ValueError(
                f"worker_pools in environment is missing required pool entries: {sorted(missing_pools)}"
            )

        auth_type = environ.get(
            _ENV_AUTH_TYPE, service_profile.ProfileAuthType.GOOGLE
        )
        profile_name = environ.get(_ENV_INTERNAL_PROFILE_NAME, "default")
        rbe_service = environ.get(_ENV_RBE_SERVICE_URI, DEFAULT_RBE_SERVICE)
        cas_service = service_profile.optional_nonempty(
            environ, _ENV_CAS_SERVICE_URI
        )
        tls_ca_cert = service_profile.optional_nonempty(
            environ, _ENV_TLS_CA_CERT
        )
        tls_server_name = service_profile.optional_nonempty(
            environ, _ENV_TLS_SERVER_NAME
        )
        compression_threshold = _parse_optional_int(
            environ.get(_ENV_RECLIENT_COMPRESSION_THRESHOLD),
            _ENV_RECLIENT_COMPRESSION_THRESHOLD,
        )

        return cls(
            rbe_instance=rbe_instance,
            remote_exec_root=pathlib.PurePosixPath(exec_root_str),
            container_image=container_image,
            worker_pools=worker_pools,
            profile_name=profile_name,
            os_family=os_family,
            auth_type=auth_type,
            rbe_service=rbe_service,
            cas_service=cas_service,
            tls_ca_cert=tls_ca_cert,
            tls_server_name=tls_server_name,
            compression_threshold=compression_threshold,
        )


def has_serialized_profile_env(environ: Mapping[str, str]) -> bool:
    """Returns True if `environ` carries internal serialized profile variables."""
    return any(k in environ for k in _INTERNAL_SERIALIZED_ENV_VARS)


def load(
    fuchsia_dir: pathlib.Path,
    environ: Mapping[str, str],
    name: str | None = None,
) -> RbeProfile:
    """Loads the active RBE profile, prioritizing env variables over on-disk files."""
    if has_serialized_profile_env(environ) and name is None:
        return RbeProfile.from_env_dict(environ)

    try:
        return _MANAGER.load(fuchsia_dir, environ, name=name)
    except FileNotFoundError as e:
        raise ValueError(f"Unknown RBE profile '{name}': {e}") from e


def load_if_present(
    fuchsia_dir: pathlib.Path,
    environ: Mapping[str, str],
) -> RbeProfile | None:
    """Loads the active RBE profile, or returns None if no default profile exists.

    Still raises ValueError for malformed serialized environment variables,
    invalid profile JSON, or an unknown ENV_PROFILE_NAME override.
    """
    if has_serialized_profile_env(environ):
        return RbeProfile.from_env_dict(environ)

    try:
        return _MANAGER.load_if_present(fuchsia_dir, environ)
    except FileNotFoundError as e:
        raise ValueError(f"Unknown RBE profile: {e}") from e


def fake(**overrides: Any) -> RbeProfile:
    """Factory helper generating valid in-memory RbeProfile instances for tests."""
    defaults: dict[str, Any] = {
        "rbe_instance": "projects/fake-project/instances/fake-instance",
        "remote_exec_root": pathlib.PurePosixPath("/fake/root"),
        "container_image": "docker://gcr.io/fake/image",
        "worker_pools": {
            "default": "Pool=fake-default-pool",
            "large": "Pool=fake-large-pool",
        },
        "profile_name": "fake-profile",
        "os_family": "fake-os",
        "auth_type": "fake-auth",
        "rbe_service": DEFAULT_RBE_SERVICE,
        "cas_service": None,
        "tls_ca_cert": None,
        "tls_server_name": None,
        "compression_threshold": None,
    }
    valid_keys = frozenset(defaults.keys())
    for k in overrides:
        if k not in valid_keys:
            raise ValueError(
                f"Unknown override '{k}'. Expected one of {sorted(valid_keys)}"
            )
    defaults.update(overrides)
    if isinstance(defaults["remote_exec_root"], (str, pathlib.PurePath)):
        defaults["remote_exec_root"] = pathlib.PurePosixPath(
            defaults["remote_exec_root"]
        )
    return RbeProfile(**defaults)


_SPEC = service_profile.ServiceProfileSpec(
    service_name="rbe",
    env_profile_var=ENV_PROFILE_NAME,
    profiles_relpath=_PROFILES_DIR,
    config_relpath=_CONFIG_PATH,
    description="Manage RBE (Remote Build Execution) configuration profiles.",
    serialized_env_vars=_SERIALIZED_ENV_VARS,
)

_MANAGER = service_profile.ServiceProfileManager(RbeProfile, _SPEC)

resolve_paths = _MANAGER.resolve_paths
has_profile = _MANAGER.has_profile
strip_env = _MANAGER.strip_env
apply_profile_override = _MANAGER.apply_profile_override
main = _MANAGER.main


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
