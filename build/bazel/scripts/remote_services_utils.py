# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Functions to generate remote_services.bazelrc from a template and profiles."""

from collections.abc import Mapping
from pathlib import Path

from build.bazel.scripts import bazel_invocation
from build.rbe import rbe_profile, rbe_settings
from build.resultstore import rs_profile

# Location of template file, relative to FUCHSIA_DIR.
RBE_TEMPLATE_FILE = "build/bazel/templates/template.remote_services.bazelrc"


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
    rbe_prof: rbe_profile.RbeProfile,
    rs_prof: rs_profile.RsProfile,
    remote_download_outputs: str,
    *,
    fuchsia_dir: Path,
) -> dict[str, str]:
    """Generates formatting arguments to expand template.remote_services.bazelrc.

    Args:
        rbe_prof: Active RBE profile.
        rs_prof: Active ResultStore/BES profile.
        remote_download_outputs: Value for `remote_download_outputs`.
        fuchsia_dir: Fuchsia source directory for resolving relative CA paths.

    Returns:
        A dictionary used to expand template.remote_services.bazelrc.
    """
    rbe_service = rbe_prof.rbe_service
    remote_cache = rbe_prof.effective_cas_endpoint.uri
    rbe_tls_ca_cert = rbe_prof.resolve_tls_ca_cert(fuchsia_dir)
    rs_tls_ca_cert = rs_prof.resolve_tls_ca_cert(fuchsia_dir)
    rs_project = rs_prof.rs_project
    rs_is_google = rs_prof.uses_google_auth

    bes_common_options = (
        f"--google_auth_scopes={rs_prof.google_auth_scopes}"
        if rs_is_google and rs_prof.google_auth_scopes
        else None,
        "--google_default_credentials=true" if rs_is_google else None,
        f"--tls_certificate={rs_tls_ca_cert}"
        if rs_tls_ca_cert is not None
        else None,
        f"--bes_instance_name={rs_project}" if rs_project else None,
        f"--bes_header=X-Goog-User-Project={rs_project}"
        if rs_project and rs_is_google
        else None,
    )
    bes_common_extra_config = "".join(
        _optional_bazelrc_line("_bes_common", opt) for opt in bes_common_options
    )
    rs_bes_results_url_config = _optional_bazelrc_line(
        bazel_invocation.CONFIG_RESULTSTORE_COMMON,
        f"--bes_results_url={rs_prof.results_url}/"
        if rs_prof.results_url
        else None,
    )
    rs_remote_instance_name_config = _optional_bazelrc_line(
        bazel_invocation.CONFIG_RESULTSTORE_COMMON,
        f"--remote_instance_name={rs_prof.rs_instance}"
        if rs_prof.rs_instance
        else None,
    )

    return {
        "remote_download_outputs": remote_download_outputs,
        "remote_instance_name": rbe_prof.rbe_instance,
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
            f"--tls_certificate={rbe_tls_ca_cert}"
            if rbe_tls_ca_cert is not None
            else None,
        ),
        "rbe_google_default_credentials_config": _optional_bazelrc_line(
            bazel_invocation.CONFIG_REMOTE_COMMON,
            "--google_default_credentials=true"
            if rbe_prof.uses_google_auth
            else None,
        ),
        "rs_bes_backend": rs_prof.bes_backend,
        "bes_common_extra_config": bes_common_extra_config,
        "rs_bes_results_url_config": rs_bes_results_url_config,
        "rs_remote_instance_name_config": rs_remote_instance_name_config,
    }


def generate_remote_services_bazelrc(
    fuchsia_dir: Path,
    output_path: Path,
    download_outputs: str,
    environ: Mapping[str, str],
    settings: rbe_settings.RbeSettings,
) -> set[Path]:
    """Generate the remote_services.bazelrc file.

    Args:
        fuchsia_dir: Fuchsia source directory.
        output_path: Output file location.
        download_outputs: Value for "remote_download_outputs".
        environ: Environment dictionary to query for profile overrides.
        settings: Loaded RbeSettings describing enabled remote services.

    Returns:
        A set of Path values for the input files read by this function.
    """
    rbe_prof = rbe_profile.load(fuchsia_dir, environ)
    rs_prof = rs_profile.load(fuchsia_dir, environ)

    # Track only the active on-disk profile files in the build system when enabled.
    input_files: set[Path] = set()
    if settings.rbe_enabled:
        rbe_paths = rbe_profile.resolve_paths(fuchsia_dir, environ)
        input_files.update(p for p in rbe_paths.active_inputs if p.is_file())
    if settings.rs_enabled:
        rs_paths = rs_profile.resolve_paths(fuchsia_dir, environ)
        input_files.update(p for p in rs_paths.active_inputs if p.is_file())

    rbe_substitutions = generate_rbe_template_substitutions(
        rbe_prof,
        rs_prof,
        download_outputs,
        fuchsia_dir=fuchsia_dir,
    )

    rbe_template_path = fuchsia_dir / RBE_TEMPLATE_FILE
    input_files.add(rbe_template_path)
    rbe_template = rbe_template_path.read_text()

    remote_services_bazelrc = rbe_template.format(**rbe_substitutions)
    output_path.write_text(remote_services_bazelrc)

    return input_files
