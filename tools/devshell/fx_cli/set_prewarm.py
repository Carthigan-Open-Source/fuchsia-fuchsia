# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Prewarm config parsing and execution helpers for the `fx set` built-in.

Imported lazily from fx_builtins/set_cmd.py only when `fx set` runs.
"""

from __future__ import annotations

import enum
import os
import pathlib
import shlex
import subprocess
import sys
import tempfile
from collections.abc import Callable, Mapping, Sequence
from typing import TYPE_CHECKING, Protocol, TextIO

import locator
import registry

# Guard protobuf imports behind TYPE_CHECKING because this module only passes
# specs through to injected callbacks and avoids triggering the ~250 ms
# protobuf wheel import when used standalone (e.g. during flag parsing).
if TYPE_CHECKING:
    from tools.integration.fint.proto import context_pb2, static_pb2

PREWARM_ENV_VAR = "FX_SET_PREWARM"
PREWARM_CONFIG_REL_PATH = pathlib.Path(".fx/config/prewarm")
PREWARM_SUBCOMMAND = "remote-build"
PREWARM_EXIT_NO_SNAPSHOT = 3
_BUILD_DIR_ENV_VAR = "_FX_BUILD_DIR"


class PrewarmMode(enum.IntEnum):
    """Resolved prewarm behavior for `fx set`."""

    OFF = 0
    AUTO = 1
    EXPLICIT = 2


class SubprocessExitError(RuntimeError):
    """Raised when a prewarm command exits non-zero."""

    def __init__(self, returncode: int) -> None:
        self.returncode = returncode
        super().__init__(f"exit status {returncode}")


class _PrewarmArgs(Protocol):
    @property
    def checkout_dir(self) -> str:
        ...

    @property
    def build_dir(self) -> str:
        ...

    @property
    def prewarm(self) -> PrewarmMode:
        ...

    @property
    def fint_params_path(self) -> str:
        ...

    @property
    def ide_files(self) -> Sequence[str]:
        ...

    @property
    def json_ide_scripts(self) -> Sequence[str]:
        ...

    @property
    def skip_local_args(self) -> bool:
        ...

    @property
    def assembly_override_strings(self) -> Sequence[str]:
        ...


def parse_prewarm_bool(raw: str) -> bool | None:
    """Parse an FX_SET_PREWARM boolean string, returning None if invalid."""
    cleaned = raw.strip().lower()
    if cleaned in ("1", "true", "yes"):
        return True
    if cleaned in ("0", "false", "no"):
        return False
    return None


def parse_properties(content: str) -> dict[str, str]:
    """Parse a shell-like KEY=VALUE config file (ignoring comments)."""
    props: dict[str, str] = {}
    for raw_line in content.splitlines():
        line = raw_line.strip()
        if not line or line.startswith(("#", "//")) or "=" not in line:
            continue
        raw_key, _, raw_val = line.partition("=")
        key = raw_key.strip()
        if key.startswith(("export ", "export\t")):
            key = key[6:].strip()
        if not key:
            continue
        try:
            tokens = shlex.split(raw_val, comments=True)
        except ValueError:
            continue
        if tokens:
            props[key] = tokens[0]
    return props


def read_prewarm_config(
    checkout_dir: pathlib.Path, *, stderr: TextIO | None = None
) -> bool:
    """Read FX_SET_PREWARM from .fx/config/prewarm under checkout_dir."""
    err = sys.stderr if stderr is None else stderr
    config_path = checkout_dir / PREWARM_CONFIG_REL_PATH
    try:
        data = config_path.read_text(encoding="utf-8")
    except OSError:
        return False
    props = parse_properties(data)
    if PREWARM_ENV_VAR not in props:
        return False
    raw = props[PREWARM_ENV_VAR]
    val = parse_prewarm_bool(raw)
    if val is None:
        print(
            f'Warning: Invalid {PREWARM_ENV_VAR} value "{raw}" in {config_path}; '
            "expected 0, 1, true, false, yes, or no.",
            file=err,
        )
        return False
    return val


def resolve_prewarm_mode(
    flag_value: bool | None,
    checkout_dir: pathlib.Path,
    env: Mapping[str, str],
    *,
    stderr: TextIO | None = None,
) -> PrewarmMode:
    """Resolve prewarm mode with precedence: CLI flag > env > config file > off."""
    err = sys.stderr if stderr is None else stderr
    if flag_value is not None:
        return PrewarmMode.EXPLICIT if flag_value else PrewarmMode.OFF
    raw_env = env.get(PREWARM_ENV_VAR, "")
    if raw_env.strip():
        val = parse_prewarm_bool(raw_env)
        if val is not None:
            return PrewarmMode.AUTO if val else PrewarmMode.OFF
        print(
            f'Warning: Invalid {PREWARM_ENV_VAR} environment value "{raw_env}"; '
            "expected 0, 1, true, false, yes, or no.",
            file=err,
        )
    if read_prewarm_config(checkout_dir, stderr=err):
        return PrewarmMode.AUTO
    return PrewarmMode.OFF


def is_unresolved_main_pb(main_pb: str) -> bool:
    """Return True if --main-pb names a product bundle rather than a GN label."""
    return bool(main_pb) and not main_pb.startswith("//")


def prewarm_flag_conflict(
    args: _PrewarmArgs, unresolved_main_pb: str
) -> tuple[str, str]:
    """Return (explicit_error, auto_skip_note) if args conflict with prewarming."""
    if args.fint_params_path:
        return (
            "--prewarm cannot be combined with --fint-params-path",
            "Note: skipping prewarm because --fint-params-path is set.",
        )
    if unresolved_main_pb:
        return (
            "--prewarm cannot be combined with unresolved --main-pb names; "
            "pass a GN label (e.g. //...) instead",
            "Note: skipping prewarm because --main-pb uses a product bundle name; "
            "pass a GN label (e.g. //...) to enable prewarming.",
        )
    if args.ide_files or args.json_ide_scripts:
        return (
            "--prewarm cannot be combined with --ide or --json-ide-script",
            "Note: skipping prewarm because --ide or --json-ide-script is set.",
        )
    return "", ""


def has_fx_subcommand(checkout_dir: pathlib.Path, cmd_name: str) -> bool:
    """Report whether `fx <cmd_name>` is available in checkout_dir."""
    try:
        resolved = locator.resolve_command(checkout_dir, cmd_name)
    except (registry.RegistryError, OSError):
        return False
    return resolved.kind != locator.CommandKind.NOT_FOUND


def resolve_prewarm_command(checkout_dir: pathlib.Path) -> list[str] | None:
    """Return the prewarm provider argv if `fx remote-build` is available."""
    if not has_fx_subcommand(checkout_dir, PREWARM_SUBCOMMAND):
        return None
    return [
        str(checkout_dir / "scripts" / "fx-reentry"),
        PREWARM_SUBCOMMAND,
        "pull",
        "--lkgb",
    ]


class BuildDirState(enum.Enum):
    """Prewarm eligibility of a target build directory."""

    READY = enum.auto()
    ARGS_GN_ONLY = enum.auto()
    HAS_BUILD_NINJA = enum.auto()
    UNEXPECTED_FILES = enum.auto()


def build_dir_prewarm_state(build_dir: pathlib.Path) -> BuildDirState:
    """Inspect build_dir and return its prewarm eligibility state."""
    build_ninja = build_dir / "build.ninja"
    if build_ninja.is_dir():
        raise IsADirectoryError(f"{build_ninja} is directory, not a file")
    if build_ninja.exists():
        return BuildDirState.HAS_BUILD_NINJA
    try:
        with os.scandir(build_dir) as it:
            entries = list(it)
    except FileNotFoundError:
        return BuildDirState.READY
    if not entries:
        return BuildDirState.READY
    if (
        len(entries) == 1
        and entries[0].name == "args.gn"
        and entries[0].is_file(follow_symlinks=False)
    ):
        return BuildDirState.ARGS_GN_ONLY
    return BuildDirState.UNEXPECTED_FILES


def default_prewarm_runner(
    cmd: Sequence[str],
    *,
    cwd: str,
    env_overrides: Mapping[str, str],
    stdout: TextIO,
    stderr: TextIO,
) -> None:
    """Execute the prewarm provider command via subprocess.run."""
    env = {**os.environ, **env_overrides}
    try:
        result = subprocess.run(
            cmd,
            cwd=cwd,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.PIPE if stdout is not sys.stdout else None,
            stderr=subprocess.PIPE if stderr is not sys.stderr else None,
            text=True,
            check=True,
        )
    except subprocess.CalledProcessError as exc:
        if exc.stdout:
            stdout.write(exc.stdout)
        if exc.stderr:
            stderr.write(exc.stderr)
        raise SubprocessExitError(exc.returncode) from exc
    if result.stdout:
        stdout.write(result.stdout)
    if result.stderr:
        stderr.write(result.stderr)


def try_prewarm_build_dir(
    args: _PrewarmArgs,
    static_spec: static_pb2.Static,
    context_spec: context_pb2.Context,
    unresolved_main_pb: str,
    format_args_fn: Callable[..., str],
    prewarm_runner: Callable[..., None],
    *,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> bool:
    """Attempt to materialize a pre-warmed build dir via `fx remote-build`."""
    out = sys.stdout if stdout is None else stdout
    err = sys.stderr if stderr is None else stderr

    def _fail_or_skip(explicit_err: Exception, fallback_msg: str) -> bool:
        if args.prewarm == PrewarmMode.EXPLICIT:
            raise explicit_err
        if fallback_msg:
            print(fallback_msg, file=err)
        return False

    err_msg, skip_note = prewarm_flag_conflict(args, unresolved_main_pb)
    if err_msg:
        return _fail_or_skip(ValueError(err_msg), skip_note)

    try:
        dir_state = build_dir_prewarm_state(
            pathlib.Path(context_spec.build_dir)
        )
    except OSError as exc:
        raise RuntimeError(
            f"failed to inspect build directory {context_spec.build_dir}: {exc}"
        ) from exc

    if dir_state is BuildDirState.HAS_BUILD_NINJA:
        if args.prewarm == PrewarmMode.EXPLICIT:
            print(
                "Note: skipping prewarm because build.ninja already exists.",
                file=err,
            )
        return False
    if dir_state is BuildDirState.UNEXPECTED_FILES:
        return _fail_or_skip(
            RuntimeError(
                f"build directory {context_spec.build_dir} is not empty and "
                "lacks build.ninja; remove its contents or omit --prewarm"
            ),
            f"Note: skipping prewarm because build directory "
            f"{context_spec.build_dir} is not empty and lacks build.ninja.",
        )

    provider_cmd = resolve_prewarm_command(pathlib.Path(args.checkout_dir))
    if provider_cmd is None:
        return _fail_or_skip(
            RuntimeError(
                "--prewarm requires a prewarm provider "
                "(fx remote-build is not available in this checkout)"
            ),
            "",
        )

    try:
        formatted_args = format_args_fn(
            static_spec,
            context_spec,
            args.skip_local_args,
            args.assembly_override_strings,
        )
    except (RuntimeError, ValueError, OSError) as exc:
        return _fail_or_skip(
            RuntimeError(f"failed to format GN args for --prewarm: {exc}"),
            f"Warning: failed to format GN args for prewarm ({exc}); falling back to gn gen.",
        )

    with tempfile.TemporaryDirectory(prefix="fx-set-prewarm-") as tmp_dir:
        args_file = pathlib.Path(tmp_dir) / "args.gn"
        args_file.write_text(formatted_args, encoding="utf-8", newline="")

        cmd = [*provider_cmd, "--args-gn-file", str(args_file), "--no-use"]
        if dir_state is BuildDirState.ARGS_GN_ONLY:
            cmd.append("--force")

        try:
            prewarm_runner(
                cmd,
                cwd=args.checkout_dir,
                env_overrides={_BUILD_DIR_ENV_VAR: args.build_dir},
                stdout=out,
                stderr=err,
            )
        except (
            SubprocessExitError,
            subprocess.SubprocessError,
            OSError,
        ) as exc:
            if getattr(exc, "returncode", None) == PREWARM_EXIT_NO_SNAPSHOT:
                return False
            return _fail_or_skip(
                RuntimeError(
                    "prewarm failed (re-run without --prewarm to fall back to gn gen): "
                    f"{exc}"
                ),
                f"Warning: prewarm failed ({exc}); falling back to gn gen.",
            )

    return True
