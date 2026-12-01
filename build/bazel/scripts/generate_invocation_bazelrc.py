#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Generates an ephemeral bazelrc and environment wrapper for Bazel invocations."""

import argparse
import dataclasses
import os
import shlex
import sys
from collections.abc import Iterable, Iterator, Mapping, Sequence
from pathlib import Path

_DEFAULT_FUCHSIA_DIR = Path(__file__).resolve().parent.parent.parent.parent

from build.auth import auth_env
from build.bazel.scripts import bazel_invocation as bazel_inv
from build.rbe import casfs
from build.resultstore import related_invocations as rel_inv
from build.resultstore import rs_profile

build_config_option = bazel_inv.build_config_option


def startup_config_option(options: str) -> str:
    """Returns a bazelrc command for a startup option."""
    return f"startup {options}"


@dataclasses.dataclass(frozen=True)
class InvocationConfig:
    """Encapsulates the ephemeral configuration generated for a Bazel invocation.

    Attributes:
        bazelrc_lines: List of command-line and config options to write to
          invocation.bazelrc.
        child_env: Environment variables to propagate to child sub-builds and
          actions.
        invocation_id: Canonical invocation UUID established for this Bazel
          build.
    """

    bazelrc_lines: list[str]
    child_env: dict[str, str]
    invocation_id: str


def _metadata_option(key: str, value: str) -> str:
    """Returns the equivalent bazel option for passing metadata."""
    return f"--build_metadata={key}={value}"


def _service_proxies_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Generates bazelrc lines for remote execution and BES proxy sockets."""
    yield from bazel_inv.generate_service_proxies_bazelrc(env)
    if env.get(casfs.ENV_CASFS_VIRTUALIZE) == "1":
        yield startup_config_option(
            f"--unix_digest_hash_attribute_name={casfs.XATTR_RBE_ARI_BIN_HASH}"
        )
    yield from _jiri_prebuilt_bazelrc(env)


def _jiri_prebuilt_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Configure sandbox mounts for on-demand Jiri/CIPD prebuilts."""
    env_fuchsia_dir = env.get("FUCHSIA_DIR")
    fuchsia_dir = (
        Path(env_fuchsia_dir).resolve()
        if env_fuchsia_dir
        else _DEFAULT_FUCHSIA_DIR
    )
    for subdir in (".jiri_root", "prebuilt"):
        dir_path = fuchsia_dir / subdir
        if dir_path.is_dir():
            yield f"build --sandbox_add_mount_pair={dir_path}"
            yield f"build --sandbox_writable_path={dir_path}"

    # TODO(https://fxbug.dev/570715338): Mount the Jiri proxy socket directory
    # and forward its environment variable once jiri proxy is implemented.


def _auth_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Generates bazelrc lines for authentication (e.g. gcertauth)."""
    rbe_auth = auth_env.rbe_auth_type(env)
    rs_auth = auth_env.rs_auth_type(env)
    yield from bazel_inv.generate_auth_bazelrc(rbe_auth.value, rs_auth.value)


def _resultstore_config_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Generates bazelrc lines for ResultStore config mode (e.g. build --config=resultstore).

    Note: 'build --config=...' applies to build-like commands (build, test, run)
    and excludes query commands (query, cquery, aquery), which do not evaluate
    build configurations. The 'bazel vendor' maintenance command is also
    intentionally excluded because dependency vendoring is an offline developer
    workflow that does not emit build events or require build service integration.
    """
    rs_bazel = env.get(bazel_inv.ENV_RESULTSTORE_BAZEL, "")
    if not rs_bazel or rs_bazel == "0":
        return
    if rs_bazel in bazel_inv.VALID_RESULTSTORE_CONFIGS:
        yield f"build --config={rs_bazel}"
    else:
        valid_modes = " or ".join(
            repr(c) for c in sorted(bazel_inv.VALID_RESULTSTORE_CONFIGS)
        )
        raise ValueError(
            f"Invalid {bazel_inv.ENV_RESULTSTORE_BAZEL} value: {rs_bazel!r}. "
            f"Expected {valid_modes}."
        )


def _disk_cache_bazelrc(env: Mapping[str, str]) -> Iterable[str]:
    """Generates bazelrc lines for local disk cache configuration."""
    disk_cache = env.get(bazel_inv.ENV_BAZEL_DISK_CACHE, "").strip()
    if not disk_cache:
        return

    path = Path(disk_cache)
    if not path.is_absolute():
        sys.stderr.write(
            f"WARNING: {bazel_inv.ENV_BAZEL_DISK_CACHE} ignored (not absolute): {disk_cache}\n"
        )
        return

    yield f"build --disk_cache={path}"

    cache_size = env.get(bazel_inv.ENV_BAZEL_DISK_CACHE_SIZE, "").strip()
    if cache_size:
        yield f"build --experimental_disk_cache_gc_max_size={cache_size}"


def _quote_bazelrc_arg(arg: str) -> str:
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


def _java_options_bazelrc(env: Mapping[str, str]) -> Iterator[str]:
    """Translates _JAVA_OPTIONS into Bazel --host_jvm_args startup flags.

    Bazel's client unsets _JAVA_OPTIONS (along with JDK_JAVA_OPTIONS and
    JAVA_TOOL_OPTIONS) before spawning the server JVM, so options such as
    -XX:UseAVX=2 would otherwise never reach Bazel's embedded JRE.
    See https://fxbug.dev/590489784.
    """
    raw_options = env.get(bazel_inv.ENV_JAVA_OPTIONS, "")
    if not raw_options.strip():
        return
    try:
        tokens = shlex.split(raw_options)
    except ValueError as e:
        raise ValueError(
            f"Invalid {bazel_inv.ENV_JAVA_OPTIONS} value: {raw_options!r}: {e}"
        ) from e
    for token in tokens:
        yield startup_config_option(
            _quote_bazelrc_arg(f"--host_jvm_args={token}")
        )


def _log_options_bazelrc(log_dir: Path) -> Iterable[str]:
    """Generates options pointing Bazel invocation log outputs to log_dir."""
    workspace_log = log_dir / "workspace_events.log"
    exec_log = log_dir / "exec_log.pb.zstd"
    profile_log = log_dir / "command.profile.gz"
    yield f"common --experimental_workspace_rules_log_file={workspace_log}"
    yield f"common:exec_log --execution_log_compact_file={exec_log}"
    yield f"common:_profiling --profile={profile_log}"
    yield "build --config=_profiling"
    yield "aquery --config=_profiling"
    yield "cquery --config=_profiling"
    yield "vendor --config=_profiling"


def generate_invocation(
    env: Mapping[str, str],
    invocation_id: str | None = None,
    log_dir: Path | None = None,
) -> InvocationConfig:
    """Resolves invocation hierarchy, bazelrc configuration lines, and child environment.

    Args:
        env: Environment variable mapping (typically os.environ).
        invocation_id: Optional explicit invocation UUID. If omitted, resolved
          automatically by related_invocations (adopting FX_BUILD_UUID for
          top-level builds, or generating a unique child UUID for sub-builds).
        log_dir: Optional path to the invocation log directory. When provided,
          adds options pointing Bazel's workspace rules log, execution log, and
          command profile to this directory.

    Returns:
        An InvocationConfig dataclass containing:
          - bazelrc_lines: List of options to write to invocation.bazelrc.
          - child_env: Environment mapping augmented with ResultStore parent and
            sibling linkage variables for sub-build propagation.
          - invocation_id: The resolved canonical invocation UUID.
    """
    effective_env = dict(env)
    uuid = env.get(rel_inv.ENV_FX_BUILD_UUID)
    bbid = env.get(rel_inv.ENV_BUILDBUCKET_ID)
    if (uuid or bbid) and rel_inv.ENV_RESULTS_URL not in effective_env:
        try:
            profile = rs_profile.load(_DEFAULT_FUCHSIA_DIR, env)
            effective_env[rel_inv.ENV_RESULTS_URL] = profile.results_url
        except Exception:
            pass

    # Resolve CASFS virtualization preference if not already set in the environment.
    if casfs.ENV_CASFS_VIRTUALIZE not in effective_env:
        try:
            casfs_cfg = casfs.load(_DEFAULT_FUCHSIA_DIR, effective_env)
            effective_env[casfs.ENV_CASFS_VIRTUALIZE] = (
                "1" if casfs_cfg.virtualize else "0"
            )
        except Exception:
            pass

    linkage = rel_inv.resolve(effective_env, invocation_id=invocation_id)

    header = [
        "# This bazelrc file contains ephemeral options that are not intended",
        "# to persist across build invocations.",
        "# AUTO-GENERATED - DO NOT EDIT!",
    ]

    bazelrc_lines: list[str] = list(header)
    bazelrc_lines.append(f"build --invocation_id={linkage.invocation_id}")

    if uuid or bbid:
        for k, v in sorted(linkage.metadata.items()):
            opt = _metadata_option(k, v)
            bazelrc_lines.append(build_config_option("_bes_common", opt))

    bazelrc_lines.extend(_resultstore_config_bazelrc(env))
    bazelrc_lines.extend(_disk_cache_bazelrc(env))
    bazelrc_lines.extend(_auth_bazelrc(env))
    bazelrc_lines.extend(_service_proxies_bazelrc(effective_env))
    bazelrc_lines.extend(_java_options_bazelrc(env))

    if log_dir:
        bazelrc_lines.extend(_log_options_bazelrc(log_dir))

    child_env = dict(effective_env)
    child_env.update(linkage.child_env)

    return InvocationConfig(
        bazelrc_lines=bazelrc_lines,
        child_env=child_env,
        invocation_id=linkage.invocation_id,
    )


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--output-bazelrc",
        type=Path,
        help="Optional file path to write generated bazelrc options.",
    )
    parser.add_argument(
        "--invocation-id",
        default="",
        help="Optional explicit invocation ID to associate with this build.",
    )
    parser.add_argument(
        "--log-dir",
        type=Path,
        help="Optional path to the invocation log directory to configure log file options.",
    )
    parser.add_argument(
        "command",
        nargs=argparse.REMAINDER,
        help="Optional command and arguments to execute within the configured child environment.",
    )
    args = parser.parse_args(argv)

    # Only treat log_dir as valid if it is a non-empty, non-relative-dot path.
    # When callers pass `--log-dir=""`, Path("") resolves to the current
    # working directory, which may be mounted read-only in infra environments
    # (such as Swarming bots running `fint set` / `gn gen`).
    log_dir = (
        args.log_dir
        if (args.log_dir and str(args.log_dir) not in ("", "."))
        else None
    )

    config = generate_invocation(
        env,
        invocation_id=args.invocation_id or None,
        log_dir=log_dir,
    )

    cmd = list(args.command)
    if cmd and cmd[0] == "--":
        cmd = cmd[1:]

    content = "\n".join(config.bazelrc_lines) + "\n"

    if log_dir:
        try:
            (log_dir / "invocation.bazelrc").write_text(content)
        except OSError as e:
            sys.stderr.write(
                f"WARNING: Failed to save debug copy of invocation.bazelrc to {log_dir}: {e}\n"
            )

    if args.output_bazelrc:
        args.output_bazelrc.write_text(content)
    elif not cmd:
        sys.stdout.write(content)
    else:
        parser.error(
            "--output-bazelrc is required when executing a wrapped command."
        )

    if cmd:
        os.execvpe(cmd[0], cmd, config.child_env)

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
