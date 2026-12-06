#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Utilities and options generator for Bazel build invocations."""

from collections.abc import Iterable, Mapping
from pathlib import Path

# Bazel configuration names matching template.remote_services.bazelrc.
# LINT.IfChange(bazel_remote_services_configs)
CONFIG_GCERTAUTH = "gcertauth"
CONFIG_REMOTE_ANALYSIS = "_remote_analysis"
CONFIG_REMOTE_COMMON = "_remote_common"
CONFIG_REMOTE = "remote"
CONFIG_REMOTE_CACHE_ONLY = "remote_cache_only"
CONFIG_RESULTSTORE_COMMON = "_resultstore"
CONFIG_RESULTSTORE = "resultstore"
CONFIG_RESULTSTORE_INFRA = "resultstore_infra"
CONFIG_SPONGE_INFRA = "sponge_infra"
# LINT.ThenChange(//build/bazel/templates/template.remote_services.bazelrc:bazel_remote_services_configs)

VALID_RESULTSTORE_CONFIGS = frozenset(
    {CONFIG_RESULTSTORE, CONFIG_RESULTSTORE_INFRA}
)

# Sockets and environment variable names used across orchestrator and wrappers.
# Consumed in main_build.py, generate_invocation_bazelrc.py, wrapper.bazel.sh,
# and bazel_launcher.sh.
ENV_BAZEL_RBE_SOCKET = "FX_INTERNAL_BAZEL_RBE_SOCKET_PATH"
ENV_BAZEL_BES_SOCKET = "FX_INTERNAL_BAZEL_BES_SOCKET_PATH"

ENV_RESULTSTORE_BAZEL = "FX_INTERNAL_RESULTSTORE_BAZEL"

ENV_BAZEL_DISK_CACHE = "FUCHSIA_BAZEL_DISK_CACHE"
ENV_BAZEL_DISK_CACHE_SIZE = "FUCHSIA_BAZEL_DISK_CACHE_SIZE"
# JVM startup options set by the host environment (e.g. -XX:UseAVX=2 for
# security mitigations). Forwarded through main_build.py and hermetic-env,
# then translated into Bazel --host_jvm_args flags in invocation.bazelrc.
ENV_JAVA_OPTIONS = "_JAVA_OPTIONS"

# Directory name for per-invocation Bazel log directories under FX_BUILD_LOGDIR or ninja build dir.
BAZEL_LOGS_DIRNAME = "bazel_logs"


def socket_env_vars(
    rbe_socket: Path | str | None = None,
    bes_socket: Path | str | None = None,
) -> dict[str, str]:
    """Generates the environment variables mapping CLI proxy sockets.

    Args:
        rbe_socket: Optional socket path for remote execution / CAS proxy.
        bes_socket: Optional socket path for buildeventservice proxy.
    """
    env: dict[str, str] = {}
    if rbe_socket:
        env[ENV_BAZEL_RBE_SOCKET] = str(rbe_socket)
    if bes_socket:
        env[ENV_BAZEL_BES_SOCKET] = str(bes_socket)
    return env


def _enabled_bazel_resultstore(resultstore_mode: str) -> bool:
    """Returns True if ResultStore reporting is enabled for Bazel."""
    return resultstore_mode in ("all", "bazel")


def resultstore_bazel_config(
    resultstore_mode: str,
    resultstore_auth_type: str,
    in_infra: bool = False,
) -> str | None:
    """Determines the Bazel ResultStore configuration mode name.

    Args:
        resultstore_mode: ResultStore reporting scope. Expected values:
          - "all": Publish both Ninja and Bazel events.
          - "bazel": Publish Bazel events only.
          - "ninja": Publish Ninja events only.
          - "none": ResultStore reporting is disabled.
        resultstore_auth_type: Authentication mechanism. Expected values:
          - "loas": Google corp LOAS authentication via credential helper.
          - "oauth": Developer OAuth token (ADC / gcloud).
          - "machine": Machine-to-machine service credentials.
          - "none": No authentication.
        in_infra: True if executing within infrastructure (e.g. Buildbucket bot).

    Returns:
        One of:
          - "resultstore": Local developer mode using LOAS and interactive auth.
          - "resultstore_infra": Machine/infra mode using GCE VM credentials.
          - None: ResultStore reporting is disabled for Bazel (mapped to "0" by
            callers like main_build.py to satisfy downstream wrapper.bazel.sh and
            devshell test conventions).
    """
    if not _enabled_bazel_resultstore(resultstore_mode):
        return None
    if resultstore_auth_type == "loas" and not in_infra:
        return CONFIG_RESULTSTORE
    return CONFIG_RESULTSTORE_INFRA


def quote_bazelrc_arg(arg: str) -> str:
    """Quotes and escapes a single argument for Bazel's .bazelrc tokenizer.

    Bazel's .bazelrc reader splits lines before tokenizing, treats unquoted
    `#` as a comment delimiter, splits unquoted whitespace, and interprets
    `\\` as an escape character even inside single quotes. Double-quoting and
    escaping `\\` and `"` preserves arbitrary single-line arguments safely.
    """
    if "\n" in arg or "\r" in arg:
        raise ValueError(f"Cannot encode newline in .bazelrc argument: {arg!r}")
    if not arg or any(ch.isspace() or ch in "#\"'\\" for ch in arg):
        escaped = arg.replace("\\", "\\\\").replace('"', '\\"')
        return f'"{escaped}"'
    return arg


def build_config_option(config: str, option: str) -> str:
    """Formats a bazelrc command that maps an option into a config definition."""
    return f"build:{config} {option}"


def generate_service_proxies_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Generates bazelrc lines for remote execution and BES proxy sockets."""
    rbe_socket = env.get(ENV_BAZEL_RBE_SOCKET)
    if rbe_socket:
        yield build_config_option(
            CONFIG_REMOTE_COMMON, f"--remote_proxy=unix://{rbe_socket}"
        )

    bes_socket = env.get(ENV_BAZEL_BES_SOCKET)
    if bes_socket:
        yield build_config_option(
            CONFIG_RESULTSTORE_COMMON, f"--bes_proxy=unix://{bes_socket}"
        )


def generate_auth_bazelrc(
    rbe_auth_type: str,
    resultstore_auth_type: str,
) -> Iterable[str]:
    """Generates bazelrc lines for authentication.

    Args:
        rbe_auth_type: Remote build execution auth mode ("loas", "oauth",
          "machine", or "none").
        resultstore_auth_type: ResultStore auth mode ("loas", "oauth",
          "machine", or "none").
    """
    if rbe_auth_type == "loas":
        yield build_config_option(
            CONFIG_REMOTE_COMMON, f"--config={CONFIG_GCERTAUTH}"
        )
    if resultstore_auth_type == "loas":
        yield build_config_option(
            CONFIG_RESULTSTORE_COMMON, f"--config={CONFIG_GCERTAUTH}"
        )
