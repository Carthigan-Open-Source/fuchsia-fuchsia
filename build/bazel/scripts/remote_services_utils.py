# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Functions to generate a remote_services.bazelrc file from a template and RBE config files.
"""

import os
import typing as T
from pathlib import Path

from build.bazel.scripts import bazel_invocation
from build.rbe import rbe_profile, rbe_settings
from build.resultstore import rs_profile

# The list of configuration files, relative to the FUCHSIA_DIR.
RBE_CONFIG_FILES = [
    "build/rbe/fuchsia-rewrapper.cfg",
    "build/rbe/fuchsia-reproxy.cfg",
]

# Location of template file.
RBE_TEMPLATE_FILE = "build/bazel/templates/template.remote_services.bazelrc"


def generate_rbe_config(
    fuchsia_dir: Path,
    config_files: T.Sequence[str] = RBE_CONFIG_FILES,
    environ: T.Mapping[str, str] | None = None,
    rbe_enabled: bool = True,
    rs_enabled: bool = True,
) -> tuple[dict[str, str], set[Path]]:
    """Read RBE and ResultStore configs and active profiles into a dictionary.

    Args:
        fuchsia_dir: Fuchsia source directory.
        config_files: An optional list of config file path strings, relative to
           fuchsia_dir.
        environ: Optional environment dictionary overrides.
        rbe_enabled: Whether RBE is enabled in this build context.
        rs_enabled: Whether ResultStore is enabled in this build context.
    Returns:
        A (config_dict, input_files) pair, where config_dict is a dictionary
        mapping configuration keys to values, and input_files is a set of
        input file Paths read by the function.
    """
    if environ is None:
        environ = dict(os.environ)

    input_files: set[Path] = set()
    config: dict[str, str] = {}
    for f in config_files:
        cfg_file = fuchsia_dir / f
        input_files.add(cfg_file)
        if cfg_file.is_file():
            for line in cfg_file.read_text().splitlines():
                stripped = line.strip()
                if not stripped or stripped.startswith("#"):
                    # skip empty and comment lines
                    continue
                key, sep, value = stripped.partition("=")
                if sep == "=":
                    config[key] = value

    # Resolve and load active profiles cleanly (transparently handling Option C bypass)
    rbe_prof = rbe_profile.load(fuchsia_dir, environ)
    rs_prof = rs_profile.load(fuchsia_dir, environ)

    # Track only the active on-disk configuration/profile files in the build system when enabled
    if rbe_enabled:
        rbe_paths = rbe_profile.resolve_paths(fuchsia_dir, environ)
        for path in rbe_paths.active_inputs:
            if path.is_file():
                input_files.add(path)
    if rs_enabled:
        rs_paths = rs_profile.resolve_paths(fuchsia_dir, environ)
        for path in rs_paths.active_inputs:
            if path.is_file():
                input_files.add(path)

    resolved_ca_cert = rbe_prof.resolve_tls_ca_cert(fuchsia_dir)
    resolved_rs_ca_cert = rs_prof.resolve_tls_ca_cert(fuchsia_dir)
    config["rbe_service"] = rbe_prof.rbe_service
    config["rbe_cas_service"] = rbe_prof.effective_cas_endpoint.uri
    config["rbe_tls_ca_cert"] = (
        str(resolved_ca_cert) if resolved_ca_cert is not None else ""
    )
    config["rbe_instance"] = rbe_prof.rbe_instance
    config["rbe_auth_type"] = rbe_prof.auth_type
    config["container_image"] = rbe_prof.container_image
    config["rs_bes_backend"] = rs_prof.bes_backend
    config["rs_tls_ca_cert"] = (
        str(resolved_rs_ca_cert) if resolved_rs_ca_cert is not None else ""
    )
    config["rs_google_auth_scopes"] = rs_prof.google_auth_scopes
    config["rs_instance"] = rs_prof.rs_instance
    config["rs_project"] = rs_prof.rs_project
    config["rs_auth_type"] = rs_prof.auth_type
    config["cas_instance"] = rs_prof.cas_instance
    config["results_url"] = rs_prof.results_url

    return (config, input_files)


def _optional_bazelrc_line(config: str, option: str | None) -> str:
    """Formats an optional bazelrc directive line, or empty string if absent."""
    if option is None:
        return ""
    return (
        bazel_invocation.build_config_option(
            config, bazel_invocation.quote_bazelrc_arg(option)
        )
        + "\n"
    )


def generate_rbe_template_substitutions(
    config_dict: dict[str, str], remote_download_outputs: str
) -> dict[str, str]:
    """Generate formatting arguments to expand the remote services template.

    Args:
        config_dict: The value returned by generate_rbe_config
        remote_download_outputs: Value for remote_download_outputs key.
    Returns:
        A dictionary used to expand template.remote_services.bazelrc.
    """
    # Expected format: comma-separated "key=value" strings.
    platform_values = config_dict.get("platform", "").split(",")
    platform_vars = {}
    for pv in platform_values:
        if not pv:
            continue
        k, _, v = pv.partition("=")
        platform_vars[k] = v

    rbe_service = config_dict.get(
        "rbe_service", rbe_profile.DEFAULT_RBE_SERVICE
    )
    remote_cache = config_dict.get("rbe_cas_service") or rbe_service
    rbe_tls_ca_cert = config_dict.get("rbe_tls_ca_cert", "")
    rbe_auth_type = config_dict.get("rbe_auth_type", "google")
    rs_auth_type = config_dict.get("rs_auth_type", "google")
    rs_bes_backend = config_dict.get(
        "rs_bes_backend", rs_profile.DEFAULT_BES_BACKEND
    )
    rs_tls_ca_cert = config_dict.get("rs_tls_ca_cert", "")
    rs_google_auth_scopes = config_dict.get(
        "rs_google_auth_scopes", rs_profile.DEFAULT_GOOGLE_AUTH_SCOPES
    )
    rs_project = config_dict["rs_project"]
    bes_common_options = (
        f"--google_auth_scopes={rs_google_auth_scopes}"
        if rs_auth_type == "google" and rs_google_auth_scopes
        else None,
        "--google_default_credentials=true"
        if rs_auth_type == "google"
        else None,
        f"--tls_certificate={rs_tls_ca_cert}" if rs_tls_ca_cert else None,
        f"--bes_instance_name={rs_project}" if rs_project else None,
        f"--bes_header=X-Goog-User-Project={rs_project}"
        if rs_project and rs_auth_type == "google"
        else None,
    )
    bes_common_extra_config = "".join(
        _optional_bazelrc_line("_bes_common", opt) for opt in bes_common_options
    )
    results_url = config_dict["results_url"]
    rs_bes_results_url_config = _optional_bazelrc_line(
        bazel_invocation.CONFIG_RESULTSTORE_COMMON,
        f"--bes_results_url={results_url}/" if results_url else None,
    )
    rs_instance = config_dict["rs_instance"]
    rs_remote_instance_name_config = _optional_bazelrc_line(
        bazel_invocation.CONFIG_RESULTSTORE_COMMON,
        f"--remote_instance_name={rs_instance}" if rs_instance else None,
    )

    return {
        "remote_download_outputs": remote_download_outputs,
        "remote_instance_name": config_dict["rbe_instance"],
        "remote_executor": rbe_service,
        "remote_cache": remote_cache,
        "rbe_remote_cache_override_config": _optional_bazelrc_line(
            bazel_invocation.CONFIG_REMOTE,
            f"--remote_cache={remote_cache}"
            if remote_cache != rbe_service
            else None,
        ),
        "rbe_tls_ca_cert_config": _optional_bazelrc_line(
            bazel_invocation.CONFIG_REMOTE_COMMON,
            f"--tls_certificate={rbe_tls_ca_cert}" if rbe_tls_ca_cert else None,
        ),
        "rbe_google_default_credentials_config": _optional_bazelrc_line(
            bazel_invocation.CONFIG_REMOTE_COMMON,
            "--google_default_credentials=true"
            if rbe_auth_type == "google"
            else None,
        ),
        "rs_bes_backend": rs_bes_backend,
        "bes_common_extra_config": bes_common_extra_config,
        "rs_bes_results_url_config": rs_bes_results_url_config,
        "rs_remote_instance_name_config": rs_remote_instance_name_config,
        "rs_instance": rs_instance,
        "cas_instance": config_dict["cas_instance"],
        "container_image": config_dict.get("container_image")
        or platform_vars.get("container-image", ""),
    }


def generate_remote_services_bazelrc(
    fuchsia_dir: Path,
    build_dir: Path,
    output_path: Path,
    download_outputs: str,
    environ: T.Mapping[str, str] | None = None,
    settings: rbe_settings.RbeSettings | None = None,
) -> set[Path]:
    """Generate the remote_services.bazelrc file.

    Args:
        fuchsia_dir: Fuchsia source directory.
        build_dir: Fuchsia build directory where rbe_settings.json resides.
        output_path: Output file location.
        download_outputs: Value for "remote_download_outputs".
        environ: Optional environment dictionary to query for overrides.
        settings: Optional RbeSettings instance for dependency injection in tests.

    Returns:
        A set of Path values for the input files read by this function.
    """
    if settings is None:
        try:
            settings = rbe_settings.load(build_dir)
        except ValueError as e:
            raise ValueError(
                f"Failed to generate remote services bazelrc because RBE settings "
                f"could not be loaded from build directory {build_dir}: {e}. "
                "Please make sure you have successfully run 'fx set' or 'gn gen' to "
                "populate the build directory."
            )

    rbe_enabled = settings.rbe_enabled
    rs_enabled = settings.rs_enabled

    rbe_config, rbe_inputs = generate_rbe_config(
        fuchsia_dir,
        environ=environ,
        rbe_enabled=rbe_enabled,
        rs_enabled=rs_enabled,
    )
    rbe_substitutions = generate_rbe_template_substitutions(
        rbe_config, download_outputs
    )

    rbe_template_path = fuchsia_dir / RBE_TEMPLATE_FILE
    rbe_inputs.add(rbe_template_path)
    rbe_template = rbe_template_path.read_text()

    remote_services_bazelrc = rbe_template.format(**rbe_substitutions)
    output_path.write_text(remote_services_bazelrc)

    return rbe_inputs
