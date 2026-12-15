#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""ResultStore profile dataclass, loaders, and subcommand CLI."""

import dataclasses
import functools
import os
import sys
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from build.python.modules.serialization import serialization
from build.scripts import service_profile

DEFAULT_RS_SERVICE = "grpcs://resultstore.googleapis.com:443"
DEFAULT_CAS_SERVICE = "grpcs://remotebuildexecution.googleapis.com:443"
DEFAULT_BES_BACKEND = "grpcs://buildeventservice.googleapis.com:443"
DEFAULT_RS_ENDPOINT = service_profile.parse_grpc_uri(
    DEFAULT_RS_SERVICE, field_name="rs_service"
)
DEFAULT_CAS_ENDPOINT = service_profile.parse_grpc_uri(
    DEFAULT_CAS_SERVICE, field_name="cas_service"
)
DEFAULT_BES_ENDPOINT = service_profile.parse_grpc_uri(
    DEFAULT_BES_BACKEND, field_name="bes_backend"
)
DEFAULT_GOOGLE_AUTH_SCOPES = "https://www.googleapis.com/auth/cloud-platform"

# Environment variables used for serialization and child process communication.
# RS_* variables directly influence rsclient's rsproxy tool (names cannot be changed).
_ENV_RS_INSTANCE = "RS_rs_instance"
_ENV_CAS_INSTANCE = "RS_cas_instance"
_ENV_RESULTS_URL = "RS_results_url"
_ENV_RSPROXY_RS_SERVICE = "RS_rs_service"
_ENV_RSPROXY_CAS_SERVICE = "RS_cas_service"
_ENV_RSPROXY_SERVICE_NO_SECURITY = "RS_service_no_security"
_ENV_RSPROXY_TLS_CA_CERT = "RS_tls_ca_cert"

# FX_BUILD_INTERNAL_* variables are internal to Fuchsia build orchestration scripts.
# Preserves the profile's logical gRPC URIs even when RS_rs_service /
# RS_cas_service are overridden to local unix:// proxy sockets by main_build.py.
_ENV_RS_SERVICE_URI = "FX_BUILD_INTERNAL_RS_SERVICE"
_ENV_CAS_SERVICE_URI = "FX_BUILD_INTERNAL_RS_CAS_SERVICE"
_ENV_BES_BACKEND_URI = "FX_BUILD_INTERNAL_RS_BES_BACKEND"
_ENV_RS_TLS_SERVER_NAME = "FX_BUILD_INTERNAL_RS_TLS_SERVER_NAME"
_ENV_CAS_TLS_SERVER_NAME = "FX_BUILD_INTERNAL_RS_CAS_TLS_SERVER_NAME"
_ENV_TLS_CA_CERT = "FX_BUILD_INTERNAL_RS_TLS_CA_CERT"
_ENV_GOOGLE_AUTH_SCOPES = "FX_BUILD_INTERNAL_RS_GOOGLE_AUTH_SCOPES"
_ENV_AUTH_TYPE = "FX_BUILD_INTERNAL_RS_AUTH_TYPE"
# Internal serialization key for passing the resolved profile name to child
# processes without setting the user override variable ENV_PROFILE_NAME.
_ENV_INTERNAL_PROFILE_NAME = "FX_BUILD_INTERNAL_RS_PROFILE_NAME"
# Lets users pick a ResultStore profile for one command. Unlike the variables
# above, this is not set by to_env_dict(), matching rbe_profile.ENV_PROFILE_NAME.
ENV_PROFILE_NAME = "FX_BUILD_RS_PROFILE"

# Environment variable controlling ResultStore enablement in Ninja build wrappers.
ENV_RESULTSTORE_NINJA = "FX_INTERNAL_RESULTSTORE_NINJA"

# Environment variables set by `fx` (tools/devshell/build, tools/devshell/lib/vars.sh)
# indicating whether ResultStore uploads are enabled for a build command.
_ENV_FX_RESULTSTORE_OVERRIDE = "FX_BUILD_RESULTSTORE_OVERRIDE"
_ENV_CONFIG_RESULTSTORE_ENABLED = "CONFIG_RESULTSTORE_ENABLED"
_DISABLED_RS_VALUES = frozenset({"none", "false", "0", "no"})

# All profile-derived environment variables cleared by strip_env() /
# apply_profile_override() so ambient serialized state cannot shadow a new
# profile selection.
_SERIALIZED_ENV_VARS = frozenset(
    {
        _ENV_RS_INSTANCE,
        _ENV_CAS_INSTANCE,
        _ENV_RESULTS_URL,
        _ENV_RSPROXY_RS_SERVICE,
        _ENV_RSPROXY_CAS_SERVICE,
        _ENV_RSPROXY_SERVICE_NO_SECURITY,
        _ENV_RSPROXY_TLS_CA_CERT,
        _ENV_RS_SERVICE_URI,
        _ENV_CAS_SERVICE_URI,
        _ENV_BES_BACKEND_URI,
        _ENV_RS_TLS_SERVER_NAME,
        _ENV_CAS_TLS_SERVER_NAME,
        _ENV_TLS_CA_CERT,
        _ENV_GOOGLE_AUTH_SCOPES,
        _ENV_AUTH_TYPE,
        _ENV_INTERNAL_PROFILE_NAME,
    }
)

# Internal FX_BUILD_INTERNAL_* variables uniquely emitted by to_env_dict().
# Used to detect a serialized profile environment without misinterpreting
# standalone tool-native RS_* overrides (e.g. RS_rs_instance).
_INTERNAL_SERIALIZED_ENV_VARS = frozenset(
    v for v in _SERIALIZED_ENV_VARS if v.startswith("FX_BUILD_INTERNAL_")
)

# Path relative to fuchsia directory for ResultStore profiles directory
_PROFILES_DIR = Path("build/resultstore/profiles")

# Path relative to fuchsia directory for the active sticky ResultStore profile JSON config.
_CONFIG_PATH = Path(".fx/config/rs_profile.json")

type JSONObject = service_profile.JSONObject


@dataclasses.dataclass(frozen=True)
class RsProfile:
    """Represents a validated ResultStore/BES profile configuration."""

    rs_instance: str
    cas_instance: str
    results_url: str
    profile_name: str
    auth_type: str = service_profile.ProfileAuthType.GOOGLE
    rs_service: str = DEFAULT_RS_SERVICE
    cas_service: str = DEFAULT_CAS_SERVICE
    bes_backend: str = DEFAULT_BES_BACKEND
    rs_tls_server_name: str | None = None
    cas_tls_server_name: str | None = None
    tls_ca_cert: str | None = None
    google_auth_scopes: str = DEFAULT_GOOGLE_AUTH_SCOPES

    def __post_init__(self) -> None:
        # object.__setattr__ is required to normalize fields on a frozen dataclass.
        object.__setattr__(self, "results_url", self.results_url.rstrip("/"))

        rs_endpoint = service_profile.parse_grpc_uri(
            self.rs_service,
            field_name="rs_service",
            tls_server_name=self.rs_tls_server_name,
            tls_server_name_field="rs_tls_server_name",
        )
        cas_endpoint = service_profile.parse_grpc_uri(
            self.cas_service,
            field_name="cas_service",
            tls_server_name=self.cas_tls_server_name,
            tls_server_name_field="cas_tls_server_name",
        )
        bes_endpoint = service_profile.parse_grpc_uri(
            self.bes_backend,
            field_name="bes_backend",
        )
        object.__setattr__(self, "rs_service", rs_endpoint.uri)
        object.__setattr__(self, "cas_service", cas_endpoint.uri)
        object.__setattr__(self, "bes_backend", bes_endpoint.uri)
        object.__setattr__(
            self, "rs_tls_server_name", rs_endpoint.tls_server_name
        )
        object.__setattr__(
            self, "cas_tls_server_name", cas_endpoint.tls_server_name
        )
        # Pre-populate the cached_property slots so serialization.py does not
        # see annotated fields while repeated accesses avoid re-parsing URIs.
        object.__setattr__(self, "rs_endpoint", rs_endpoint)
        object.__setattr__(self, "cas_endpoint", cas_endpoint)
        object.__setattr__(self, "bes_endpoint", bes_endpoint)

        if cas_endpoint.no_security != rs_endpoint.no_security:
            raise ValueError(
                "cas_service and rs_service must use the same scheme "
                "('grpcs://' or 'grpc://'), got "
                f"cas_service='{self.cas_service}' and "
                f"rs_service='{self.rs_service}'"
            )
        if (
            rs_endpoint.no_security
            or cas_endpoint.no_security
            or bes_endpoint.no_security
        ) and self.uses_google_auth:
            raise ValueError(
                "Plaintext 'grpc://' ResultStore/BES endpoints cannot be used "
                "when auth_type is 'google'; use 'grpcs://' or set auth_type "
                "to 'none'"
            )

        object.__setattr__(
            self,
            "tls_ca_cert",
            service_profile.validate_tls_ca_cert(
                self.tls_ca_cert,
                allow_tls=rs_endpoint.use_tls and bes_endpoint.use_tls,
            ),
        )

        if any(c.isspace() for c in self.google_auth_scopes):
            raise ValueError(
                "google_auth_scopes must not contain whitespace, "
                f"got '{self.google_auth_scopes}'"
            )

    @functools.cached_property
    def rs_endpoint(self) -> service_profile.GrpcEndpoint:
        """Returns the normalized gRPC endpoint metadata for `rs_service`."""
        return service_profile.parse_grpc_uri(
            self.rs_service,
            field_name="rs_service",
            tls_server_name=self.rs_tls_server_name,
            tls_server_name_field="rs_tls_server_name",
        )

    @functools.cached_property
    def cas_endpoint(self) -> service_profile.GrpcEndpoint:
        """Returns the normalized gRPC endpoint metadata for `cas_service`."""
        return service_profile.parse_grpc_uri(
            self.cas_service,
            field_name="cas_service",
            tls_server_name=self.cas_tls_server_name,
            tls_server_name_field="cas_tls_server_name",
        )

    @functools.cached_property
    def bes_endpoint(self) -> service_profile.GrpcEndpoint:
        """Returns the normalized gRPC endpoint metadata for `bes_backend`."""
        return service_profile.parse_grpc_uri(
            self.bes_backend,
            field_name="bes_backend",
        )

    def resolve_tls_ca_cert(self, fuchsia_dir: Path) -> Path | None:
        """Resolves `tls_ca_cert` against `~` and `fuchsia_dir` if configured."""
        return service_profile.resolve_tls_ca_cert(
            self.tls_ca_cert, fuchsia_dir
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
    def rs_project(self) -> str:
        """Extracts the project ID from rs_instance, or empty string if not found."""
        return service_profile.extract_gcp_project_id(self.rs_instance)

    @property
    def quota_project(self) -> str:
        """Returns the GCP quota project ID for this ResultStore profile."""
        return self.rs_project

    def to_env_dict(self, *, fuchsia_dir: Path | None = None) -> dict[str, str]:
        """Serializes properties to standard environment variables for subprocesses."""
        env_dict = {
            _ENV_RS_INSTANCE: self.rs_instance,
            _ENV_CAS_INSTANCE: self.cas_instance,
            _ENV_RESULTS_URL: self.results_url,
            _ENV_RSPROXY_RS_SERVICE: self.rs_endpoint.host_port,
            _ENV_RSPROXY_CAS_SERVICE: self.cas_endpoint.host_port,
            _ENV_RSPROXY_SERVICE_NO_SECURITY: (
                "true" if self.rs_endpoint.no_security else "false"
            ),
            _ENV_RS_SERVICE_URI: self.rs_service,
            _ENV_CAS_SERVICE_URI: self.cas_service,
            _ENV_BES_BACKEND_URI: self.bes_backend,
            _ENV_GOOGLE_AUTH_SCOPES: self.google_auth_scopes,
            _ENV_AUTH_TYPE: self.auth_type,
            _ENV_INTERNAL_PROFILE_NAME: self.profile_name,
        }
        if self.tls_ca_cert is not None:
            env_dict[_ENV_TLS_CA_CERT] = self.tls_ca_cert
            if fuchsia_dir is not None:
                resolved_ca_cert = self.resolve_tls_ca_cert(fuchsia_dir)
                if resolved_ca_cert is not None:
                    env_dict[_ENV_RSPROXY_TLS_CA_CERT] = str(resolved_ca_cert)
        if self.rs_tls_server_name is not None:
            env_dict[_ENV_RS_TLS_SERVER_NAME] = self.rs_tls_server_name
        if self.cas_tls_server_name is not None:
            env_dict[_ENV_CAS_TLS_SERVER_NAME] = self.cas_tls_server_name
        return env_dict

    @classmethod
    def from_dict(cls, data: JSONObject) -> "RsProfile":
        """Creates an RsProfile instance from a raw dictionary."""
        try:
            return serialization.instance_from_dict(cls, data)
        except (KeyError, TypeError) as e:
            raise ValueError(
                f"Validation failed when parsing RsProfile: {e}."
            ) from e

    @classmethod
    def from_env_dict(cls, environ: Mapping[str, str]) -> "RsProfile":
        """Reconstructs an RsProfile instance from environment variables."""
        if _ENV_RS_INSTANCE not in environ:
            raise ValueError(
                f"{_ENV_RS_INSTANCE} must be present in environment"
            )
        if _ENV_CAS_INSTANCE not in environ:
            raise ValueError(
                f"{_ENV_CAS_INSTANCE} must be present in environment"
            )
        if _ENV_RESULTS_URL not in environ:
            raise ValueError(
                f"{_ENV_RESULTS_URL} must be present in environment"
            )
        rs_instance = environ[_ENV_RS_INSTANCE]
        cas_instance = environ[_ENV_CAS_INSTANCE]
        results_url = environ[_ENV_RESULTS_URL]
        auth_type = environ.get(
            _ENV_AUTH_TYPE, service_profile.ProfileAuthType.GOOGLE
        )
        profile_name = environ.get(_ENV_INTERNAL_PROFILE_NAME, "default")
        rs_service = environ.get(_ENV_RS_SERVICE_URI, DEFAULT_RS_SERVICE)
        cas_service = environ.get(_ENV_CAS_SERVICE_URI, DEFAULT_CAS_SERVICE)
        bes_backend = environ.get(_ENV_BES_BACKEND_URI, DEFAULT_BES_BACKEND)
        rs_tls_server_name = service_profile.optional_nonempty(
            environ, _ENV_RS_TLS_SERVER_NAME
        )
        cas_tls_server_name = service_profile.optional_nonempty(
            environ, _ENV_CAS_TLS_SERVER_NAME
        )
        tls_ca_cert = service_profile.optional_nonempty(
            environ, _ENV_TLS_CA_CERT
        )
        google_auth_scopes = environ.get(
            _ENV_GOOGLE_AUTH_SCOPES, DEFAULT_GOOGLE_AUTH_SCOPES
        )
        return cls(
            rs_instance=rs_instance,
            cas_instance=cas_instance,
            results_url=results_url,
            profile_name=profile_name,
            auth_type=auth_type,
            rs_service=rs_service,
            cas_service=cas_service,
            bes_backend=bes_backend,
            rs_tls_server_name=rs_tls_server_name,
            cas_tls_server_name=cas_tls_server_name,
            tls_ca_cert=tls_ca_cert,
            google_auth_scopes=google_auth_scopes,
        )


def _has_serialized_profile_env(environ: Mapping[str, str]) -> bool:
    """Returns True if `environ` carries serialized profile variables.

    Recognizes either any internal FX_BUILD_INTERNAL_RS_* variable or the
    complete RS_* triple required by from_env_dict(), so a standalone
    RS_rs_instance override does not break on-disk profile loading.
    """
    return any(k in environ for k in _INTERNAL_SERIALIZED_ENV_VARS) or (
        _ENV_RS_INSTANCE in environ
        and _ENV_CAS_INSTANCE in environ
        and _ENV_RESULTS_URL in environ
    )


def load(
    fuchsia_dir: Path,
    environ: Mapping[str, str],
    name: str | None = None,
) -> RsProfile:
    """Loads the active ResultStore profile, prioritizing env variables over on-disk files."""
    if _has_serialized_profile_env(environ) and name is None:
        return RsProfile.from_env_dict(environ)

    try:
        return _MANAGER.load(fuchsia_dir, environ, name=name)
    except FileNotFoundError as e:
        raise ValueError(f"Unknown ResultStore profile '{name}': {e}") from e


def load_if_present(
    fuchsia_dir: Path,
    environ: Mapping[str, str],
) -> RsProfile | None:
    """Loads the active ResultStore profile, or returns None if no default profile exists.

    Still raises ValueError for malformed serialized environment variables,
    invalid profile JSON, or an unknown ENV_PROFILE_NAME override.
    """
    if _has_serialized_profile_env(environ):
        return RsProfile.from_env_dict(environ)

    try:
        return _MANAGER.load_if_present(fuchsia_dir, environ)
    except FileNotFoundError as e:
        raise ValueError(f"Unknown ResultStore profile: {e}") from e


def fake(**overrides: Any) -> RsProfile:
    """Factory helper generating valid in-memory RsProfile instances for tests."""
    defaults: dict[str, Any] = {
        "rs_instance": "projects/fake-project/instances/fake-rs",
        "cas_instance": "projects/fake-project/instances/fake-cas",
        "results_url": "http://fake-results-url",
        "profile_name": "fake-profile",
        "auth_type": "fake-auth",
        "rs_service": DEFAULT_RS_SERVICE,
        "cas_service": DEFAULT_CAS_SERVICE,
        "bes_backend": DEFAULT_BES_BACKEND,
        "rs_tls_server_name": None,
        "cas_tls_server_name": None,
        "tls_ca_cert": None,
        "google_auth_scopes": DEFAULT_GOOGLE_AUTH_SCOPES,
    }
    valid_keys = frozenset(defaults.keys())
    for k in overrides:
        if k not in valid_keys:
            raise ValueError(
                f"Unknown override '{k}'. Expected one of {sorted(valid_keys)}"
            )
    defaults.update(overrides)
    return RsProfile(**defaults)


def is_fx_resultstore_enabled(environ: Mapping[str, str]) -> bool:
    """Returns True if ResultStore is enabled in an `fx` command environment."""
    rs_mode = (
        environ.get(_ENV_FX_RESULTSTORE_OVERRIDE, "").strip()
        or environ.get(_ENV_CONFIG_RESULTSTORE_ENABLED, "").strip()
        or "none"
    ).lower()
    return rs_mode not in _DISABLED_RS_VALUES


_SPEC = service_profile.ServiceProfileSpec(
    service_name="resultstore",
    env_profile_var=ENV_PROFILE_NAME,
    profiles_relpath=_PROFILES_DIR,
    config_relpath=_CONFIG_PATH,
    description="Manage ResultStore configuration profiles.",
    serialized_env_vars=_SERIALIZED_ENV_VARS,
)

_MANAGER = service_profile.ServiceProfileManager(RsProfile, _SPEC)

resolve_paths = _MANAGER.resolve_paths
has_profile = _MANAGER.has_profile
strip_env = _MANAGER.strip_env
apply_profile_override = _MANAGER.apply_profile_override
main = _MANAGER.main


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
