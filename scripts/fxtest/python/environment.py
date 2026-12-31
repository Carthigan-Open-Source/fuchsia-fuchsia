# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import dataclasses
import datetime
import json
import os
import subprocess
from collections.abc import Sequence
from typing import Literal, Self

import args
from dataparse import dataparse

FX_GLOBAL_VALUE_FLAGS = frozenset(
    {"--dir", "-t", "--target", "--enable", "--disable", "--invoker"}
)
FFX_GLOBAL_VALUE_FLAGS = frozenset(
    {
        "-c",
        "--config",
        "-e",
        "--env",
        "--env-root",
        "--machine",
        "--stamp",
        "-t",
        "--target",
        "--timeout",
        "-l",
        "--log-level",
        "--isolate-dir",
        "-o",
        "--log-output",
    }
)
_DIRECT_HOST_TOOLS = frozenset({"dldist", "test_list_tool"})

# Environment variable exported to E2E test processes pointing to the per-run
# target registry file (`targets.json`).
FUCHSIA_TEST_FFX_REGISTERED_TARGETS = "FUCHSIA_TEST_FFX_REGISTERED_TARGETS"


def _parse_ffx_global_args(
    ffx_args: Sequence[str],
) -> tuple[str | None, bool]:
    """Return (subcommand, has_target) from global ffx flags before the subcommand."""
    has_target = False
    i = 0
    while i < len(ffx_args):
        arg = ffx_args[i]
        if arg == "--" or not arg.startswith("-"):
            return (None if arg == "--" else arg, has_target)
        key, eq, _ = arg.partition("=")
        if key in ("-t", "--target"):
            has_target = True
        if key in FFX_GLOBAL_VALUE_FLAGS and not eq:
            i += 2
        else:
            i += 1
    return (None, has_target)


def _has_explicit_target(fx_args: Sequence[str]) -> bool:
    """Return True if global fx or ffx flags already specify -t or --target."""
    i = 0
    while i < len(fx_args):
        arg = fx_args[i]
        if arg == "--" or not arg.startswith("-"):
            if arg == "ffx":
                _, ffx_has_target = _parse_ffx_global_args(fx_args[i + 1 :])
                return ffx_has_target
            return False
        key, eq, _ = arg.partition("=")
        if key in ("-t", "--target"):
            return True
        if key in FX_GLOBAL_VALUE_FLAGS and not eq:
            i += 2
        else:
            i += 1
    return False


def _resolve_direct_ffx_path(
    out_dir: str, ffx_args: Sequence[str]
) -> str | None:
    """Return the path to the built ffx binary if it and any required subtool exist on disk."""
    if not out_dir:
        return None
    out_dir = os.path.abspath(out_dir)
    ffx_path = os.path.join(out_dir, "host-tools", "ffx")
    if not (os.path.isfile(ffx_path) and os.access(ffx_path, os.X_OK)):
        return None

    subcommand, _ = _parse_ffx_global_args(ffx_args)
    if subcommand:
        subtool_name = f"ffx-{subcommand}"
        subtool_path = os.path.join(out_dir, "host-tools", subtool_name)
        if not (
            os.path.isfile(subtool_path) and os.access(subtool_path, os.X_OK)
        ):
            # If the subtool binary does not exist on disk, check whether it is an
            # external subtool in ffx_tools.json that `fx ffx` would build on the fly.
            ffx_tools_path = os.path.join(out_dir, "ffx_tools.json")
            if os.path.isfile(ffx_tools_path):
                try:
                    with open(ffx_tools_path, encoding="utf-8") as f:
                        tools = json.load(f)
                except (OSError, ValueError):
                    return None
                if not isinstance(tools, list) or any(
                    isinstance(entry, dict)
                    and entry.get("name") == subtool_name
                    for entry in tools
                ):
                    return None

    return ffx_path


def _resolve_direct_host_tool_path(out_dir: str, tool_name: str) -> str | None:
    """Return the path to a built host tool in host-tools/ if it exists and is executable."""
    if not out_dir:
        return None
    tool_path = os.path.join(os.path.abspath(out_dir), "host-tools", tool_name)
    if os.path.isfile(tool_path) and os.access(tool_path, os.X_OK):
        return tool_path
    return None


class EnvironmentError(Exception):
    """There was an error loading the execution environment."""


@dataparse
@dataclasses.dataclass
class ExecutionEnvironment:
    """Contains the parsed environment for this invocation of fx test.

    The environment provides paths to the Fuchsia source directory, output
    directory, input files, and output files.
    """

    # The Fuchsia source directory, from the FUCHSIA_DIR environment variable.
    fuchsia_dir: str

    # The output build directory for compiled Fuchsia code.
    out_dir: str

    # Path to the input tests.json file.
    test_json_file: str

    # Path to //sdk/ctf/disabled_tests.json
    disabled_ctf_tests_file: str

    # The Gemini API key, from the GEMINI_API_KEY environment variable.
    gemini_api_key: str | None = None

    # Path to the log file to write to. If unset, do not log.
    log_file: str | None = None

    # Path to the input test-list.json file.
    test_list_file: str | None = None

    # Path to the package-repositories.json file.
    package_repositories_file: str | None = None

    # Path to the USB Driver socket.
    usb_socket_path: str | None = None

    @classmethod
    def initialize_from_args(
        cls,
        flags: args.Flags,
        create_log_file: bool = True,
    ) -> Self:
        """Initialize an execution environment from the given flags.

        Args:
            flags (args.Flags): Parsed command line flags.
            create_log_file (bool): If not set, do not log if
                the log file does not already exist.

        Raises:
            EnvironmentError: If the environment is not valid for some reason.

        Returns:
            ExecutionEnvironment: The processed environment for execution.
        """
        fuchsia_dir = os.getenv("FUCHSIA_DIR")
        if not fuchsia_dir or not os.path.isdir(fuchsia_dir):
            raise EnvironmentError(
                "Expected a directory in environment variable FUCHSIA_DIR"
            )

        # Get the build directory.
        out_dir: str
        if dir_from_fx := os.getenv("FUCHSIA_BUILD_DIR_FROM_FX"):
            # We were passed a build directory path from fx itself, use
            # that one. Resolve relative paths against FUCHSIA_DIR.
            out_dir = os.path.join(os.path.abspath(fuchsia_dir), dir_from_fx)
        else:
            # Use the FUCHSIA_DIR to find the build directory.
            # We could use fx status, but it's slow to execute now. We
            # don't actually need all of the status contents to find the
            # build directory, it is stored at this file path in the root
            # Fuchsia directory during build time.
            build_dir_file = os.path.join(fuchsia_dir, ".fx-build-dir")
            if not os.path.isfile(build_dir_file):
                raise EnvironmentError(
                    f"Expected file .fx-build-dir at {build_dir_file}"
                )
            try:
                with open(build_dir_file, encoding="utf-8-sig") as f:
                    configured_dir = f.readline().strip()
            except (OSError, UnicodeDecodeError) as e:
                raise EnvironmentError(
                    f"Failed to read {build_dir_file}: {e}"
                ) from e
            if not configured_dir:
                raise EnvironmentError(
                    f"Expected build directory path in {build_dir_file}"
                )
            out_dir = os.path.join(os.path.abspath(fuchsia_dir), configured_dir)
        if not os.path.isdir(out_dir):
            raise EnvironmentError(
                f"Expected directory at {out_dir}. Ensure you have set up your build directory correctly using 'fx set'."
            )

        usb_socket_path = flags.ffx_usb_socket_path
        if (
            not usb_socket_path
            and create_log_file
            and not flags.host
            and not flags.dry
            and flags.previous is None
        ):
            # This looks heavy but we're just snagging a config value out of the
            # caller's config. No special subprocess wrapper since this is the
            # one place we *want* to leak the caller's config into our context.
            ffx_config_args = (
                "config",
                "get",
                "connectivity.usb_socket_path",
            )
            if direct_ffx := _resolve_direct_ffx_path(out_dir, ffx_config_args):
                cmd = [direct_ffx, *ffx_config_args]
            else:
                cmd = [
                    "fx",
                    "--dir",
                    out_dir,
                    "ffx",
                    *ffx_config_args,
                ]
            if (
                "XDG_RUNTIME_DIR" not in os.environ
                and "FUCHSIA_XDG_RUNTIME_DIR_FROM_FX" in os.environ
            ):
                cmd_env = os.environ | {
                    "XDG_RUNTIME_DIR": os.environ[
                        "FUCHSIA_XDG_RUNTIME_DIR_FROM_FX"
                    ]
                }
            else:
                cmd_env = dict(os.environ)
            try:
                completed = subprocess.run(
                    cmd,
                    text=True,
                    errors="replace",
                    stderr=subprocess.PIPE,
                    stdout=subprocess.PIPE,
                    env=cmd_env,
                    timeout=10,
                )
                if completed.returncode == 0:
                    got = completed.stdout.replace('"', "").strip()
                    if got:
                        usb_socket_path = got
            except (OSError, subprocess.SubprocessError):
                pass

        # Either disable logging, log to the given path, or format
        # a default path in the output directory.
        # We will write gzipped logs since they can get a bit large
        # and compress very well.
        log_file = (
            None
            if not flags.log
            else (
                flags.logpath
                if flags.logpath
                else os.path.join(
                    out_dir,
                    f"fxtest-{datetime.datetime.now().isoformat()}.log.json.gz",
                )
            )
        )
        if not create_log_file and log_file and not os.path.isfile(log_file):
            log_file = None

        # Get the input files from their expected locations directly
        # under the output directory.
        tests_json_file = os.path.join(out_dir, "tests.json")
        disabled_ctf_tests_file = os.path.join(
            fuchsia_dir, "sdk/ctf/disabled_tests.json"
        )
        package_repositories_file = os.path.join(
            out_dir, "package-repositories.json"
        )
        for expected_file in (
            tests_json_file,
            disabled_ctf_tests_file,
        ):
            if not os.path.isfile(expected_file):
                raise EnvironmentError(f"Expected a file at {expected_file}")
        return cls(
            fuchsia_dir,
            out_dir,
            tests_json_file,
            disabled_ctf_tests_file,
            gemini_api_key=os.getenv("GEMINI_API_KEY"),
            log_file=log_file,
            package_repositories_file=(
                package_repositories_file
                if os.path.isfile(package_repositories_file)
                else None
            ),
            usb_socket_path=usb_socket_path,
        )

    def relative_to_root(self, path: str) -> str:
        """Return the path to a file relative to the Fuchsia directory.

        This is used to format paths like "/home/.../fuchsia/src/my_lib" as
        "//src/my_lib".

        Args:
            path (str): Absolute path under the Fuchsia directory.

        Returns:
            str: Relative path from the Fuchsia directory to the
                same destination.
        """
        return os.path.relpath(path, self.fuchsia_dir)

    def get_most_recent_log(self) -> str:
        """Get the most recent log file for this environment.

        If this environment specifies a log file, return that one, otherwise
        search the output directory for log files and return the most recent
        one by name.

        Raises:
            EnvironmentError: If no log file could be found.

        Returns:
            str: Path to the most recent log file.
        """
        if self.log_file and not self.log_to_stdout():
            return self.log_file

        try:
            entries = os.listdir(self.out_dir)
        except OSError as e:
            raise EnvironmentError(
                f"No log files found in {self.out_dir}: {e}"
            ) from e

        latest_log = max(
            (
                name
                for name in entries
                if name.startswith("fxtest-")
                and name.endswith(".json.gz")
                and os.path.isfile(os.path.join(self.out_dir, name))
            ),
            default=None,
        )
        if latest_log is None:
            raise EnvironmentError(f"No log files found in {self.out_dir}")
        return os.path.join(self.out_dir, latest_log)

    def log_to_stdout(self) -> bool:
        return self.log_file == args.LOG_TO_STDOUT_OPTION

    def fx_cmd_line(self, *cmd_args: str) -> list[str]:
        """Format the given arguments into a command line for `fx`.

        When invoking `ffx` (or known host tools like `dldist` and
        `test_list_tool`) and the built binary is already present in
        `<out_dir>/host-tools`, invoke the binary directly to avoid `fx`
        wrapper overhead.

        Returns:
            list[str]: The full command line to use.
        """
        if cmd_args and cmd_args[0] == "ffx":
            ffx_args = cmd_args[1:]
            if direct_ffx := _resolve_direct_ffx_path(self.out_dir, ffx_args):
                cmd = [direct_ffx]
                if (
                    target := os.environ.get("FUCHSIA_NODENAME")
                ) and not _has_explicit_target(cmd_args):
                    cmd.extend(["-t", target])
                return cmd + list(ffx_args)
        elif cmd_args and cmd_args[0] in _DIRECT_HOST_TOOLS:
            if direct_tool := _resolve_direct_host_tool_path(
                self.out_dir, cmd_args[0]
            ):
                return [direct_tool] + list(cmd_args[1:])

        cmd = ["fx", "--dir", self.out_dir]
        if (
            target := os.environ.get("FUCHSIA_NODENAME")
        ) and not _has_explicit_target(cmd_args):
            cmd.extend(["-t", target])
        return cmd + list(cmd_args)

    def __hash__(self) -> int:
        return hash(self.fuchsia_dir)


@dataclasses.dataclass(frozen=True)
class NetworkAddress:
    """IP/hostname target address with SSH port."""

    address: str
    port: int

    def __post_init__(self) -> None:
        if not self.address or self.address != self.address.strip():
            raise ValueError(
                f"Invalid network address: {self.address!r}. "
                "Expected trimmed non-empty address."
            )
        if isinstance(self.port, bool) or not (1 <= self.port <= 65535):
            raise ValueError(
                f"Invalid SSH port: {self.port!r}. Expected 1..65535."
            )

    def ffx_target(self) -> str:
        """Format as an `ffx --target` specifier string."""
        # Bracket unbracketed IPv6 addresses (which contain at least two colons).
        if not self.address.startswith("[") and self.address.count(":") > 1:
            return f"[{self.address}]:{self.port}"
        return f"{self.address}:{self.port}"


@dataclasses.dataclass(frozen=True)
class CidAddress:
    """USB or VSOCK context-ID target specifier (`usb:cid:<N>` / `vsock:cid:<N>`)."""

    transport: Literal["usb", "vsock"]
    cid: int

    def __post_init__(self) -> None:
        if isinstance(self.cid, bool) or self.cid < 0:
            raise ValueError(
                f"Invalid CID: {self.cid!r}. Expected non-negative integer."
            )

    def ffx_target(self) -> str:
        """Format as an `ffx --target` specifier string."""
        return f"{self.transport}:cid:{self.cid}"


TargetAddress = NetworkAddress | CidAddress


@dataclasses.dataclass(frozen=True)
class DeviceEnvironment:
    """Environment for connecting to a Fuchsia Device"""

    # Parsed target address (IP/hostname + SSH port, or USB/VSOCK CID).
    target_address: TargetAddress

    # Name of the device
    name: str

    # Path to the private key used to SSH to the device
    private_key_path: str
