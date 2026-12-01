#!/usr/bin/env fuchsia-vendored-python
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Build a target for a particular target_cpu and api_level."""

import argparse
import json
import logging
import multiprocessing
import os
import shlex
import shutil
import subprocess
import sys
import time
from collections.abc import Mapping, Sequence
from pathlib import Path

logger = logging.getLogger("subbuild.py")

# Note on in-tree imports: subbuild.py is invoked directly as a GN action()
# rule with `python3 -S` without PYTHONPATH set, so importing in-tree modules
# (e.g. from build.resultstore) would require mutating sys.path. We intentionally
# avoid in-tree module dependencies here to keep subbuild execution hermetic,
# lightweight, and free from circular build graph dependencies.

# Relative paths to ResultStore wrappers that work together to manage the
# proxy daemon and stream Ninja build events to ResultStore.
_FUCHSIA_RSPROXY_WRAP: Path = Path("build/resultstore/fuchsia-rsproxy-wrap.sh")
_RSNINJA_SH: Path = Path("build/resultstore/rsninja.sh")

# Internal environment variable for parent action lineage propagation.
# LINT.IfChange(parent_action_id)
_ENV_PARENT_ACTION_ID = "RESULTSTORE_PARENT_ACTION_ID"
# LINT.ThenChange(//build/resultstore/related_invocations.py:parent_action_id)

_ARGS_GN_TEMPLATE = r"""# Auto-generated - DO NOT EDIT
target_cpu = "{cpu}"
build_info_board = "{cpu}"
build_info_product = "bringup"
compilation_mode = "{compilation_mode}"

cxx_rbe_enable = {cxx_rbe_enable}
link_rbe_enable = {link_rbe_enable}
rust_rbe_enable = {rust_rbe_enable}
build_only_labels = [{sdk_labels_list}]
"""


def _get_host_platform() -> str:
    """Return host platform name, following Fuchsia conventions."""
    if sys.platform == "linux":
        return "linux"
    elif sys.platform == "darwin":
        return "mac"
    else:
        return os.uname().sysname


def _get_host_arch() -> str:
    """Return host CPU architecture, following Fuchsia conventions."""
    host_arch = os.uname().machine
    if host_arch == "x86_64":
        return "x64"
    elif host_arch.startswith(("armv8", "aarch64")):
        return "arm64"
    else:
        return host_arch


def _get_host_tag() -> str:
    """Return host tag, following Fuchsia conventions."""
    return "%s-%s" % (_get_host_platform(), _get_host_arch())


def _write_file_if_changed(path: Path, content: str) -> bool:
    """Write |content| into |path| if needed. Return True on write."""
    if path.exists() and path.read_text() == content:
        # Nothing to do
        return False

    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content)
    return True


def _command_args_to_string(
    args: Sequence[str | Path],
    env: dict[str, str] | None,
    cwd: Path | str | None,
) -> str:
    elements = []
    if cwd:
        elements.append(f"cd {shlex.quote(str(cwd))} &&")
    if env:
        for key, value in env.items():
            if key not in os.environ or value != os.environ[key]:
                elements += [
                    "%s=%s" % (name, shlex.quote(value))
                    for name, value in sorted(env.items())
                ]
    elements += [shlex.quote(str(a)) for a in args]
    return " ".join(elements)


def _run_command(
    args: Sequence[str | Path],
    capture_output: bool = False,
    env: dict[str, str] | None = None,
    cwd: Path | str | None = None,
) -> subprocess.CompletedProcess[str]:
    """Run a command.

    Args:
        args: A list of strings or Path items (each one of them will be
            converted to a string for convenience).
        **kwargs: other arguments passed to subprocess
    Returns:
        a subprocess.run() result value.
    """
    logger.info("RUN: " + _command_args_to_string(args, env, cwd))
    start_time = time.time()
    result = subprocess.run(
        [str(a) for a in args],
        env=env,
        cwd=cwd,
        capture_output=capture_output,
        text=True,
    )
    end_time = time.time()
    logger.info("DURATION: %.1fs" % (end_time - start_time))
    return result


def _run_checked_command(
    args: Sequence[str | Path],
    capture_output: bool,
    env: dict[str, str] | None = None,
    cwd: Path | str | None = None,
) -> bool:
    """Run a command, return True if succeeds, False otherwise.

    Args:
        args: A list of strings or Path items (each one of them will be
            converted to a string for convenience).
        **kwargs: other arguments passed to subrpcoes
    Returns:
        True on success. In case of failure, print the command line and
        stdout + stderr, then return False.
    """
    try:
        ret = _run_command(
            args, env=env, cwd=cwd, capture_output=capture_output
        )
        if ret.returncode == 0:
            return True
    except KeyboardInterrupt:
        # If the user interrupts a long-running command, do not print anything.
        return False

    args_str = _command_args_to_string(args, env, cwd)
    stdout = ret.stdout or ""
    stderr = ret.stderr or ""
    logger.error(
        f"Exit code {ret.returncode} when running command: `{args_str}`\nOutput:\n{stdout}\nError:\n{stderr}\n"
    )
    return False


def _label_partition(target_label: str) -> tuple[str, str]:
    """Split a GN label into a (dir, name) pair."""
    # Expected format is //<dir>:<name>
    path, colon, name = target_label.partition(":")
    if colon != ":" or not path.startswith("//"):
        raise ValueError(f"Invalid target label: {target_label}")
    return (path[2:], name)


def _label_to_ninja_target(target_label: str) -> str:
    """Convert GN label to Ninja target path."""
    target_dir, target_name = _label_partition(target_label)
    return f"{target_dir}:{target_name}"


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--target-label",
        required=True,
        help="GN target to build.",
    )
    parser.add_argument(
        "--prebuilt-host-tools-dir",
        help="Build directory containing host tools.",
    )
    parser.add_argument(
        "--prebuilt-target-sysroot-dir",
        help="Build directory containing target sysroot.",
    )
    parser.add_argument(
        "--target-cpu",
        required=True,
        help="Target CPU for which to build the target.",
    )
    parser.add_argument(
        "--api-level",
        type=str,
        required=True,
        help="API level at which to build the target.",
    )
    parser.add_argument("--stamp-file", help="Optional output stamp file.")
    parser.add_argument(
        "--fuchsia-dir", required=True, help="Fuchsia source directory."
    )
    parser.add_argument(
        "--output-build-dir",
        required=True,
        help="Build dir for the subbuild",
    )
    parser.add_argument(
        "--upload-build-events",
        type=str,
        choices=["no", "resultstore", "resultstore_infra"],  # No Sponge yet
        default="no",
        help="Upload results metadata to the ResultStore service",
    )
    parser.add_argument(
        "--parallelism",
        type=int,
        default=multiprocessing.cpu_count(),
        help="Parallelism argument (-j) to pass to ninja.",
    )
    parser.add_argument(
        "--max-load-average",
        type=int,
        default=multiprocessing.cpu_count(),
        help="Max load average argument (-l) to pass to ninja.",
    )
    parser.add_argument(
        "--host-tag", help="Fuchsia host os/cpu tag used to find prebuilts."
    )
    parser.add_argument(
        "--use-jobserver",
        action="store_true",
        help="Use a jobserver pool setup by the parent Ninja process.",
    )
    parser.add_argument(
        "--verbose", action="store_true", help="Print more information."
    )
    parser.add_argument(
        "--clean", action="store_true", help="Force clean build."
    )
    parser.add_argument(
        "--setup-only",
        action="store_true",
        help="Only setup the output directory. Do not build.",
    )
    parser.add_argument(
        "--api-level-path",
        type=str,
        default=None,
        help="If set, write the API level to this file in the output directory.",
    )

    args = parser.parse_args(argv)

    logging.basicConfig(
        stream=sys.stderr, level=logging.INFO if args.verbose else logging.WARN
    )

    fuchsia_dir = Path(args.fuchsia_dir)

    # Locate GN and Ninja prebuilts.
    if args.host_tag:
        host_tag = args.host_tag
    else:
        host_tag = _get_host_tag()

    gn_path = fuchsia_dir / "prebuilt" / "third_party" / "gn" / host_tag / "gn"
    if not gn_path.exists():
        logger.error(f"Missing gn prebuilt binary: {gn_path}")
        return 1

    ninja_bin = (
        fuchsia_dir / "prebuilt" / "third_party" / "ninja" / host_tag / "ninja"
    )
    if not ninja_bin.exists():
        logger.error(f"Missing ninja prebuilt binary: {ninja_bin}")
        return 1

    target_cpu = args.target_cpu
    api_level = args.api_level

    build_dir = Path(args.output_build_dir)
    build_dir.mkdir(exist_ok=True, parents=True)
    logger.info(
        f"{build_dir}: Preparing sub-build, directory: {build_dir.resolve()}"
    )

    if args.clean and build_dir.exists():
        logger.info(f"{build_dir}: Cleaning build directory")
        # Note: ninja's clean tool (-t clean) does not support top-level flags like --quiet.
        # Cleaning is a local bookkeeping step and does not require ResultStore wrapping.
        _run_command([str(ninja_bin), "-C", str(build_dir), "-t", "clean"])

    # Copy regenerator.py-created files from the root build dir to the subbuild dir.
    # LINT.IfChange(build_info_config_json)
    files = ("icu_build_config.json", "build_info_config.json")
    # LINT.ThenChange(//build/regenerator.py:build_info_config_json)
    for file in files:
        source_file = build_dir.parent / file
        dest_file = build_dir / file
        shutil.copy2(source_file, dest_file)

    # LINT.IfChange(subbuild_config)
    subbuild_config_json_path = build_dir.parent / "subbuild_config.json"
    if not subbuild_config_json_path.exists():
        logger.error(f"Missing {subbuild_config_json_path}")
        return 1
    with subbuild_config_json_path.open("r") as f:
        subbuild_config = json.load(f)

    compilation_mode = subbuild_config["compilation_mode"]
    cxx_rbe_enable = subbuild_config["cxx_rbe_enable"]
    link_rbe_enable = subbuild_config["link_rbe_enable"]
    rust_rbe_enable = subbuild_config["rust_rbe_enable"]

    cxx_exec_strategy = subbuild_config.get("cxx_rbe_exec_strategy")
    link_exec_strategy = subbuild_config.get("link_rbe_exec_strategy")
    rust_exec_strategy = subbuild_config.get("rust_rbe_exec_strategy")
    disable_xattr_for_rbe = subbuild_config.get("disable_xattr_for_rbe", False)

    sdk_id = subbuild_config.get("sdk_id")
    compress_debuginfo = subbuild_config.get("compress_debuginfo")
    update_goldens = subbuild_config.get("update_goldens", False)
    trace_build_actions = subbuild_config.get(
        "build_should_trace_actions", False
    )
    # LINT.ThenChange(//sdk/BUILD.gn:subbuild_config)

    args_gn_content = _ARGS_GN_TEMPLATE.format(
        cpu=target_cpu,
        compilation_mode=compilation_mode,
        cxx_rbe_enable="true" if cxx_rbe_enable else "false",
        link_rbe_enable="true" if link_rbe_enable else "false",
        rust_rbe_enable="true" if rust_rbe_enable else "false",
        sdk_labels_list=f'"{args.target_label}"',
    )

    if cxx_exec_strategy:
        args_gn_content += f'cxx_rbe_exec_strategy = "{cxx_exec_strategy}"\n'
    if link_exec_strategy:
        args_gn_content += f'link_rbe_exec_strategy = "{link_exec_strategy}"\n'
    if rust_exec_strategy:
        args_gn_content += f'rust_rbe_exec_strategy = "{rust_exec_strategy}"\n'
    if disable_xattr_for_rbe:
        args_gn_content += "disable_xattr_for_rbe = true\n"

    if sdk_id:
        args_gn_content += f'sdk_id = "{sdk_id}"\n'

    if compress_debuginfo:
        args_gn_content += f'compress_debuginfo = "{compress_debuginfo}"\n'

    if args.prebuilt_host_tools_dir:
        # Reuse host tools from the top-level build. This assumes that
        # sub-builds cannot use host tools that were not already built by
        # the top-level build, as there is no way to inject dependencies
        # between the two build graphs.
        args_gn_content += f'host_tools_base_path_override = "{args.prebuilt_host_tools_dir}"\n'

    if args.prebuilt_target_sysroot_dir:
        # Reuse the target sysroot from the top-level build to avoid redundant
        # Musl libc, IFS stub, and header generations in the sub-build.
        sysroot_path = Path(args.prebuilt_target_sysroot_dir)
        if not sysroot_path.is_absolute():
            # Relative to top-level build dir (parent of sub-build dir).
            top_build_dir = (build_dir / "..").resolve()
            sysroot_abs = (top_build_dir / sysroot_path).resolve()
            sysroot_gn = "//" + str(
                sysroot_abs.relative_to(fuchsia_dir.resolve())
            )
        else:
            sysroot_gn = "//" + str(
                sysroot_path.resolve().relative_to(fuchsia_dir.resolve())
            )
        args_gn_content += f'target_sysroot = "{sysroot_gn}"\n'

    args_gn_content += "sdk_inside_sub_build = true\n"

    # Special API levels are passed to GN as a string; numeric API levels are
    # passed as ints.
    if api_level in ("NEXT", "HEAD", "PLATFORM"):
        gn_api_level = f'"{api_level}"'
    else:
        gn_api_level = str(int(api_level))

    args_gn_content += f"current_build_target_api_level = {gn_api_level}\n"

    if update_goldens:
        args_gn_content += "update_goldens = true\n"

    if trace_build_actions:
        args_gn_content += "build_should_trace_actions = true\n"

    logger.info(f"{build_dir}: args.gn content:\n{args_gn_content}")
    # The outer build's Python forkserver only serves actions that run in
    # the outer build directory, so nothing this build starts (including
    # Python scripts run by GN's exec_script()) should connect to it.
    clean_env = dict(env)
    clean_env.pop("FX_PYTHON_FORKSERVER_SOCKET", None)
    if (
        _write_file_if_changed(build_dir / "args.gn", args_gn_content)
        or not (build_dir / "build.ninja").exists()
    ):
        if not _run_checked_command(
            [
                gn_path,
                "--root=%s" % fuchsia_dir.resolve(),
                "--root-pattern=//:build_only",
                "gen",
                str(build_dir),
            ],
            capture_output=not args.verbose,
            env=clean_env,
        ):
            return 1

    if not args.setup_only:
        # Adjust the NINJA_STATUS environment variable before launching Ninja
        # in order to add a prefix distinguishing its build actions from
        # the top-level ones.
        ninja_status = env.get("NINJA_STATUS", "[%f/%t][%p/%w](%r) ")

        status_prefix = f"IDK_SUBBUILD_api_{api_level}_{target_cpu} "
        ninja_status = status_prefix + ninja_status
        ninja_env = {"NINJA_STATUS": ninja_status}

        ninja_edge_weights_path = os.path.relpath(
            "ninja_edge_weights.csv", build_dir
        )

        ninja_cmd: list[str] = [
            "--chrome_trace",
            "ninja_build_trace.json.gz",
            "--action_metrics_output",
            "ninja_action_metrics.json",
            f"--edge_weights_list={ninja_edge_weights_path}",
            "-C",
            str(build_dir),
        ]
        if not args.verbose:
            ninja_cmd.append("--quiet")

        use_jobserver = bool(args.use_jobserver)
        if use_jobserver:
            # Check that the jobserver pool is setup by scanning the MAKEFLAGS
            # environment variable. If it does not contain --jobserver-auth
            # something is wrong, and the argument will be ignored.
            makeflags = env.get("MAKEFLAGS", "")
            if "--jobserver-auth" not in makeflags:
                print(
                    f"WARNING: --use-jobserver used, but no jobserver pool in MAKEFLAGS [{makeflags}]",
                    file=sys.stderr,
                )
                use_jobserver = False

            # IMPORTANT NOTE: benchmarking shows that enforcing load-average limitation
            # with --jobserver drastically reduces overall performance when using
            # remote builders. Why exactly is still undetermined but for reference,
            # a minimal.x64 build configuration, on a 128 core workstation with RBE
            # enabled can clean-build //sdk:final_fuchsia_idk.exported in:
            #
            # - regular build:                            12m52.786s
            # - jobserver build (current implementation): 9m58.563s
            # - jobserver build (with -l<load_average>):  24m25.327s  (!?)
            #

        if not use_jobserver:
            # Only pass a -j value, not a loadaverage limit value, as Ninja appears to
            # incorrectly use the loadavg specified by the -l option, and may only
            # schedule one action at time for minutes on end.
            ninja_cmd += [
                "-j",
                str(args.parallelism),
            ]

        ninja_cmd += [
            _label_to_ninja_target(args.target_label),
        ]

        # Invoke the ResultStore wrappers (fuchsia-rsproxy-wrap.sh and rsninja.sh)
        # around ninja. These two scripts work together as a coordinated pair:
        # fuchsia-rsproxy-wrap.sh manages the rsproxy daemon and creates the FIFO,
        # and rsninja.sh connects to the FIFO to stream build events. If ResultStore
        # is disabled in the environment, both scripts detect this and bypass to
        # plain ninja with zero overhead.
        #
        # Note: We invoke fuchsia-rsproxy-wrap.sh directly as a subprocess rather
        # than importing build.resultstore.rsproxy_wrap here. subbuild.py is invoked
        # by Ninja action rules with `python3 -S` without PYTHONPATH set, so
        # importing in-tree modules would require sys.path manipulation. Invoking
        # fuchsia-rsproxy-wrap.sh ensures that PYTHONPATH is hermetically set in the
        # child process without polluting or mutating sys.path in this process.
        fuchsia_rsproxy_wrap = fuchsia_dir / _FUCHSIA_RSPROXY_WRAP
        rsninja_sh = fuchsia_dir / _RSNINJA_SH
        full_cmd: list[str] = [
            str(fuchsia_rsproxy_wrap),
            "--",
            str(rsninja_sh),
            *ninja_cmd,
        ]

        # Forward the parent wrapper's stamp output as parent action lineage
        # so Buildminder folds this outer subbuild action into inner Ninja build failures.
        if args.stamp_file:
            ninja_env[_ENV_PARENT_ACTION_ID] = args.stamp_file

        if not _run_checked_command(
            full_cmd,
            capture_output=not args.verbose,
            env=clean_env | ninja_env,
        ):
            return 1

        if args.api_level_path:
            api_level_path = Path(args.api_level_path)
            api_level_path.write_text(str(api_level))

    # Write stamp file if needed.
    if args.stamp_file:
        with open(args.stamp_file, "w") as f:
            f.write("")

    return 0


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
