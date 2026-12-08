# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Built-in `fx host-tool` implementation (registry-first with GN fallback)."""

import enum
import io
import json
import os
import pathlib
import sys
from collections.abc import Mapping, Sequence
from typing import TextIO

import builder
import locator
import registry

from . import common

_HOST_TOOL_HELP = """\
usage: fx host-tool [--no-build] [--print] TOOLNAME [TOOL_ARGS...]

This looks for a tool named TOOLNAME in fx_host_tools.json first, then falls
back to tool_paths.json, and executes it with the provided TOOL_ARGS.
   --no-build       does not attempt to build the tool if it does not exist
   --print          print the tool path instead of executing it. TOOL_ARGS
                    is ignored, but build behaves the same.

If the tool is not registered in fx_host_tools.json or known to the GN build
graph, a proper message will be printed and the script fails.
This script is specially useful for other scripts, via fx-command-run,
although it can also be used directly by final users.

The tool will be built if host-tool is being run interactively or invoked by
an agent, otherwise an error will be produced if the tool is missing.
"""


class _GnToolLookupError(Exception):
    """Raised when reading, parsing, or validating tool_paths.json fails."""


@enum.unique
class _RegisteredBuildPolicy(enum.Enum):
    """Mutually exclusive build policies for a registered host-tool target."""

    NO_BUILD = "no_build"
    FORCE_BUILD = "force_build"
    NON_TTY_SKIP = "non_tty_skip"
    DELEGATE_TO_ENV = "delegate_to_env"


def _prepare_host_tool_env(
    fuchsia_dir: pathlib.Path,
    *,
    build_dir: pathlib.Path | None,
    inject_prebuilt_paths: int,
    extra_env: Mapping[str, str] | None = None,
) -> Mapping[str, str]:
    """Prepare child environment with host_symbolizer.sh vars and PATH isolation/injection."""
    platform_vars = common.compute_platform_vars(fuchsia_dir)
    prebuilt_all_paths = platform_vars.get("PREBUILT_ALL_PATHS", "")
    clang_dir = os.environ.get("PREBUILT_CLANG_DIR") or platform_vars.get(
        "PREBUILT_CLANG_DIR", ""
    )
    symbolizer = f"{clang_dir}/bin/llvm-symbolizer"
    existing_tsan = os.environ.get("TSAN_OPTIONS", "")
    tsan_options = (
        f"{existing_tsan} external_symbolizer_path={symbolizer}"
        if existing_tsan
        else f"external_symbolizer_path={symbolizer}"
    )
    bdir_str = (
        str(build_dir)
        if build_dir is not None
        else os.environ.get("FUCHSIA_BUILD_DIR", "")
    )
    isolated_path = locator.compute_isolated_path(
        inject_prebuilt_paths=1 if inject_prebuilt_paths else 0,
        current_path=os.environ.get("PATH", ""),
        prebuilt_all_paths=prebuilt_all_paths,
        saved_prebuilt_all_paths=os.environ.get(
            "_FX_SAVED_PREBUILT_ALL_PATHS", ""
        ),
    )
    overrides = {
        "ASAN_SYMBOLIZER_PATH": symbolizer,
        "LSAN_SYMBOLIZER_PATH": symbolizer,
        "MSAN_SYMBOLIZER_PATH": symbolizer,
        "UBSAN_SYMBOLIZER_PATH": symbolizer,
        "TSAN_OPTIONS": tsan_options,
        "LLVM_SYMBOLIZER_OPTS": f"--debug-file-directory={bdir_str}",
        "FX_INJECT_PREBUILT_PATHS": "1" if inject_prebuilt_paths else "0",
        "PATH": isolated_path,
    }
    if extra_env is not None:
        return {**os.environ, **overrides, **extra_env}
    return {**os.environ, **overrides}


def _lookup_gn_tool_path(
    build_dir: pathlib.Path,
    toolname: str,
    host_os: str,
    host_cpu: str,
    *,
    stderr: TextIO,
) -> tuple[str, str] | None:
    """Resolve (path, label) for a GN host tool from tool_paths.json.

    Raises:
        _GnToolLookupError: If tool_paths.json cannot be read, decoded, parsed
            as JSON, or does not contain a JSON array.
    """
    tool_paths_file = build_dir / "tool_paths.json"
    try:
        raw_data = json.loads(tool_paths_file.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise _GnToolLookupError(
            f"Failed to read {tool_paths_file}: {exc}"
        ) from exc

    if not isinstance(raw_data, list):
        raise _GnToolLookupError(f"Expected JSON array in {tool_paths_file}")

    matches: list[tuple[str, str]] = []
    for entry in raw_data:
        if not isinstance(entry, dict):
            continue
        if (
            entry.get("name") == toolname
            and entry.get("os") == host_os
            and entry.get("cpu") == host_cpu
        ):
            raw_path = entry.get("path")
            raw_label = entry.get("label")
            path_str = raw_path if isinstance(raw_path, str) else ""
            label_str = raw_label if isinstance(raw_label, str) else ""
            if path_str:
                matches.append((path_str, label_str))

    if not matches:
        common.fx_error(
            f'found no artifacts in the GN graph of type "tools" with '
            f'(name, os, cpu, type) == ("{toolname}", "{host_os}", "{host_cpu}", "*")',
            stderr,
        )
        return None
    if len(matches) > 1:
        paths_str = " ".join(path for path, _ in matches)
        common.fx_error(
            f"expected one artifact; found multiple: {paths_str}",
            stderr,
        )
        return None
    return matches[0]


def _run_gn_build_for_tool(
    fuchsia_dir: pathlib.Path,
    build_dir: pathlib.Path,
    tool_label: str,
    *,
    stderr: TextIO,
) -> int:
    """Build a missing GN host tool via `fx build <label>` with stdout redirected to stderr."""
    resolved_build = locator.resolve_command(
        fuchsia_dir, "build", build_dir=build_dir
    )
    cmd_argv: Sequence[str]
    if resolved_build.kind in (
        locator.CommandKind.LEGACY_SCRIPT,
        locator.CommandKind.LEGACY_FX_HOST_TOOL,
    ):
        try:
            resolved_exec = common.resolve_legacy_exec_from_path(
                str(resolved_build.exec_path or ""),
                fuchsia_dir,
                build_dir,
            )
        except common.LegacyExecError as exc:
            common.fx_error(str(exc), stderr)
            return 1
        if not resolved_exec.argv:
            expected = (
                resolved_exec.expected_exec
                if resolved_exec.expected_exec is not None
                else str(resolved_build.exec_path or "build")
            )
            common.fx_error(
                f"Failed to execute {expected}: not found or not executable",
                stderr,
            )
            return 127
        cmd_argv = (*resolved_exec.argv, tool_label)
    elif resolved_build.kind in (
        locator.CommandKind.REGISTERED_SCRIPT,
        locator.CommandKind.REGISTERED_TARGET,
    ):
        try:
            exec_path = builder.ensure_registered_host_tool(
                builder.BuildContext(
                    fuchsia_dir=fuchsia_dir,
                    build_dir=build_dir,
                    stderr=stderr,
                ),
                "build",
                target=str(resolved_build.target or ""),
                script_rel=str(resolved_build.script or ""),
                vendor=(
                    resolved_build.vendor if resolved_build.vendor else None
                ),
            )
        except builder.HostToolBuildError as exc:
            builder.report_build_error(stderr, exc)
            return 1
        cmd_argv = (
            (sys.executable, str(exec_path), tool_label)
            if str(exec_path).endswith(".py")
            else (str(exec_path), tool_label)
        )
    else:
        reentry_script = fuchsia_dir / "scripts" / "fx-reentry"
        cmd_argv = (str(reentry_script), "build", tool_label)

    build_env = _prepare_host_tool_env(
        fuchsia_dir,
        build_dir=build_dir,
        inject_prebuilt_paths=1,
        extra_env={"FUCHSIA_BUILD_DIR": str(build_dir)},
    )
    return common.run_subprocess(
        cmd_argv,
        stdout=stderr,
        stderr=stderr,
        env=build_env,
        merge_stdout_to_stderr=True,
    )


def _resolve_registered_build_policy(
    fuchsia_dir: pathlib.Path,
    *,
    no_build_flag: bool,
    force_build_flag: bool,
    stderr: TextIO,
) -> _RegisteredBuildPolicy:
    """Resolve the mutually exclusive build policy for a registered host-tool target."""
    if no_build_flag:
        return _RegisteredBuildPolicy.NO_BUILD
    if force_build_flag:
        return _RegisteredBuildPolicy.FORCE_BUILD
    if os.environ.get("FX_FORCE_BUILD_HOST_TOOL") == "1":
        # Let builder.py honor FX_FORCE_BUILD_HOST_TOOL=1 (or reject conflicts
        # with FX_NO_BUILD_HOST_TOOL=1).
        return _RegisteredBuildPolicy.DELEGATE_TO_ENV
    if os.environ.get("FX_NO_BUILD_HOST_TOOL") == "1":
        return _RegisteredBuildPolicy.NO_BUILD
    if os.environ.get("FX_FORCE_BUILD") == "1":
        return _RegisteredBuildPolicy.DELEGATE_TO_ENV
    if os.environ.get("FX_NO_BUILD") == "1":
        return _RegisteredBuildPolicy.NO_BUILD
    if not common.is_stderr_tty(stderr) and not common.is_invoked_by_agent(
        fuchsia_dir
    ):
        return _RegisteredBuildPolicy.NON_TTY_SKIP
    return _RegisteredBuildPolicy.DELEGATE_TO_ENV


def _should_build_gn_tool(
    fuchsia_dir: pathlib.Path,
    *,
    no_build_flag: bool,
    force_build_flag: bool,
    stderr: TextIO,
) -> bool:
    """Return whether a missing GN host tool should be built automatically."""
    if no_build_flag:
        return False
    if force_build_flag:
        return True
    env_force_host = os.environ.get("FX_FORCE_BUILD_HOST_TOOL") == "1"
    if not env_force_host and os.environ.get("FX_NO_BUILD_HOST_TOOL") == "1":
        return False
    if (
        not env_force_host
        and os.environ.get("FX_FORCE_BUILD") != "1"
        and os.environ.get("FX_NO_BUILD") == "1"
    ):
        return False
    return common.is_stderr_tty(stderr) or common.is_invoked_by_agent(
        fuchsia_dir
    )


def _run_registered_host_tool(
    fuchsia_dir: pathlib.Path,
    toolname: str,
    reg_cmd: locator.ResolvedCommand,
    tool_args: Sequence[str],
    *,
    resolved_bdir: pathlib.Path | None,
    no_build_flag: bool,
    force_build_flag: bool,
    print_only: bool,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    reg_vendor = reg_cmd.vendor if reg_cmd.vendor else None
    reg_target = reg_cmd.target
    reg_script = reg_cmd.script
    is_target = reg_cmd.kind == locator.CommandKind.REGISTERED_TARGET
    scope_desc = (
        f"vendor '{reg_vendor}' registry"
        if reg_vendor is not None
        else "core registry"
    )
    mode_desc = (
        f"mode=target, target={reg_target}"
        if is_target
        else f"mode=script, script={reg_script}"
    )
    builder._emit_registry_action(
        f"lookup '{toolname}': found in {scope_desc} ({mode_desc})",
        stderr,
        os.environ,
    )

    if is_target and resolved_bdir is not None:
        common.export_build_config_env(resolved_bdir)

    policy = (
        _resolve_registered_build_policy(
            fuchsia_dir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            stderr=stderr,
        )
        if is_target
        else _RegisteredBuildPolicy.DELEGATE_TO_ENV
    )
    ensure_err_buf = (
        io.StringIO() if policy == _RegisteredBuildPolicy.NON_TTY_SKIP else None
    )
    ensure_no_build = (
        True
        if policy
        in (
            _RegisteredBuildPolicy.NO_BUILD,
            _RegisteredBuildPolicy.NON_TTY_SKIP,
        )
        else None
    )
    ensure_force_build = (
        True if policy == _RegisteredBuildPolicy.FORCE_BUILD else None
    )

    try:
        exec_path = builder.ensure_registered_host_tool(
            builder.BuildContext(
                fuchsia_dir=fuchsia_dir,
                build_dir=resolved_bdir,
                stderr=ensure_err_buf if ensure_err_buf is not None else stderr,
            ),
            toolname,
            target=reg_target,
            script_rel=reg_script,
            vendor=reg_vendor,
            no_build=ensure_no_build,
            force_build=ensure_force_build,
        )
    except builder.HostToolBuildError as exc:
        if policy == _RegisteredBuildPolicy.NON_TTY_SKIP:
            clean_label = reg_target.lstrip("@")
            builder._emit_registry_action(
                f"build '{toolname}' ({reg_target}): binary missing and stderr is not a TTY",
                stderr,
                os.environ,
            )
            common.fx_error(
                f'Tool "{toolname}" is required by this command and has not been built.',
                stderr,
            )
            common.fx_error(
                f"Please build it first: fx build --host @{clean_label}",
                stderr,
            )
            return 2
        builder.report_build_error(stderr, exc)
        if policy == _RegisteredBuildPolicy.NO_BUILD:
            return 2
        return 1

    if ensure_err_buf is not None and (
        buffered_err := ensure_err_buf.getvalue()
    ):
        stderr.write(buffered_err)

    if print_only:
        print(exec_path, file=stdout)
        return 0

    inject_val = 1 if reg_cmd.inject_prebuilt_paths else 0
    child_env = _prepare_host_tool_env(
        fuchsia_dir,
        build_dir=resolved_bdir,
        inject_prebuilt_paths=inject_val,
    )
    cmd_argv = (
        (sys.executable, str(exec_path), *tool_args)
        if str(exec_path).endswith(".py")
        else (str(exec_path), *tool_args)
    )
    return common.run_subprocess(
        cmd_argv, stdout=stdout, stderr=stderr, env=child_env
    )


def _run_gn_host_tool(
    fuchsia_dir: pathlib.Path,
    toolname: str,
    tool_args: Sequence[str],
    platform_vars: Mapping[str, str],
    *,
    resolved_bdir: pathlib.Path | None,
    no_build_flag: bool,
    force_build_flag: bool,
    print_only: bool,
    stdout: TextIO,
    stderr: TextIO,
) -> int:
    builder._emit_registry_action(
        f"lookup '{toolname}': not in registry; falling back to tool_paths.json",
        stderr,
        os.environ,
    )
    if resolved_bdir is None:
        common.fx_error("No build directory found.", stderr)
        common.fx_error(
            'Run "fx set" to create a new build directory, or specify one with --dir',
            stderr,
        )
        return 1

    if not (resolved_bdir / "fx.config").is_file():
        if not (resolved_bdir / "args.gn").is_file():
            common.fx_error(
                f"Build directory missing or removed. ({resolved_bdir})", stderr
            )
            common.fx_error(
                'run "fx set", or specify a build dir with --dir or "fx use"',
                stderr,
            )
            return 1
        regen_rc = common.run_regenerator(
            fuchsia_dir,
            resolved_bdir,
            (),
            stdout=stderr if print_only else stdout,
            stderr=stderr,
        )
        if regen_rc != 0:
            return regen_rc

    common.export_build_config_env(resolved_bdir)

    host_os = platform_vars.get("HOST_OS", "linux")
    host_cpu = platform_vars.get("HOST_CPU", "x64")
    try:
        gn_tool = _lookup_gn_tool_path(
            resolved_bdir, toolname, host_os, host_cpu, stderr=stderr
        )
    except _GnToolLookupError as exc:
        common.fx_error(str(exc), stderr)
        return 1
    if gn_tool is None:
        return 1
    tool_rel_path, tool_label = gn_tool

    tool_full_path = resolved_bdir / tool_rel_path
    resolved_tool = pathlib.Path(os.path.realpath(str(tool_full_path)))
    if str(resolved_tool).startswith(
        (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
    ):
        try:
            common.ensure_prebuilts(fuchsia_dir, (str(resolved_tool),))
        except ValueError as exc:
            common.fx_error(str(exc), stderr)
            return 1

    if not tool_full_path.is_file():
        if not _should_build_gn_tool(
            fuchsia_dir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            stderr=stderr,
        ):
            common.fx_error(
                f'Tool "{toolname}" is required by this command and has not been built.',
                stderr,
            )
            common.fx_error(
                f"Please build it first: fx build {tool_label}", stderr
            )
            return 2
        print(
            f"Building required tool '{toolname}' from \"{tool_label}\"...",
            file=stderr,
        )
        build_rc = _run_gn_build_for_tool(
            fuchsia_dir, resolved_bdir, tool_label, stderr=stderr
        )
        if build_rc != 0:
            return build_rc

    if print_only:
        print(tool_full_path, file=stdout)
        return 0

    gn_env = _prepare_host_tool_env(
        fuchsia_dir, build_dir=resolved_bdir, inject_prebuilt_paths=1
    )
    return common.run_subprocess(
        (str(tool_full_path), *tool_args),
        stdout=stdout,
        stderr=stderr,
        env=gn_env,
    )


@common.builtin(
    "host-tool",
    category="Run, inspect and debug",
    summary="run a host tool produced by the build",
    help_text=_HOST_TOOL_HELP,
)
def run_host_tool(
    fuchsia_dir: pathlib.Path,
    args: Sequence[str],
    *,
    build_dir_override: str | None = None,
    stdout: TextIO | None = None,
    stderr: TextIO | None = None,
) -> int:
    """Built-in implementation of `fx host-tool`."""
    out = stdout if stdout is not None else sys.stdout
    err = stderr if stderr is not None else sys.stderr

    no_build_flag = False
    force_build_flag = False
    print_only = False
    idx = 0
    while idx < len(args) and args[idx].startswith("-"):
        arg = args[idx]
        if arg in ("-h", "--help"):
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 0
        if arg == "--no-build":
            no_build_flag = True
            force_build_flag = False
            idx += 1
        elif arg == "--build":
            force_build_flag = True
            no_build_flag = False
            idx += 1
        elif arg == "--print":
            print_only = True
            idx += 1
        elif arg.startswith("--"):
            common.fx_error(f"Unrecognized option: {arg}", err)
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 1
        else:
            common.fx_error("Invalid syntax", err)
            out.write(_HOST_TOOL_HELP)
            out.write("\nFor global options, try `fx help`.\n")
            return 1

    if idx >= len(args):
        common.fx_error("Invalid syntax", err)
        out.write(_HOST_TOOL_HELP)
        out.write("\nFor global options, try `fx help`.\n")
        return 1

    toolname = args[idx]
    tool_args = args[idx + 1 :]

    platform_vars = common.compute_platform_vars(fuchsia_dir)
    raw_clang_dir = os.environ.get("PREBUILT_CLANG_DIR") or platform_vars.get(
        "PREBUILT_CLANG_DIR"
    )
    clang_dir = raw_clang_dir if raw_clang_dir else None
    if clang_dir is not None and clang_dir.startswith(
        (f"{fuchsia_dir}/prebuilt/", f"{fuchsia_dir.resolve()}/prebuilt/")
    ):
        try:
            common.ensure_prebuilts(fuchsia_dir, (clang_dir,))
        except ValueError as exc:
            common.fx_error(str(exc), err)
            return 1

    try:
        reg_cmd = locator.resolve_command(
            fuchsia_dir,
            toolname,
            registered_only=True,
        )
    except registry.RegistryError as exc:
        common.fx_error(str(exc), err)
        return 2

    resolved_bdir = common.resolve_build_dir(fuchsia_dir, build_dir_override)

    if reg_cmd.kind in (
        locator.CommandKind.REGISTERED_TARGET,
        locator.CommandKind.REGISTERED_SCRIPT,
    ):
        return _run_registered_host_tool(
            fuchsia_dir,
            toolname,
            reg_cmd,
            tool_args,
            resolved_bdir=resolved_bdir,
            no_build_flag=no_build_flag,
            force_build_flag=force_build_flag,
            print_only=print_only,
            stdout=out,
            stderr=err,
        )

    return _run_gn_host_tool(
        fuchsia_dir,
        toolname,
        tool_args,
        platform_vars,
        resolved_bdir=resolved_bdir,
        no_build_flag=no_build_flag,
        force_build_flag=force_build_flag,
        print_only=print_only,
        stdout=out,
        stderr=err,
    )
