#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Orchestrates feature-enabling wrappers around Fuchsia build commands.

Can be executed directly as a standalone CLI tool or imported as a library.
"""

from __future__ import annotations

import argparse
import dataclasses
import functools
import os
import pathlib
import shutil
import subprocess
import sys
import tempfile
import time
from collections.abc import Mapping, Sequence
from typing import TextIO

from build.profile import profile_wrap
from build.rbe import reproxy_wrap
from build.resultstore import rs_profile, rsproxy_wrap
from build.scripts import python_subprocess
from build.scripts.python_forkserver import forkserver_wrap
from build.tui import build_tui_wrap

_SCRIPT: pathlib.Path = pathlib.Path(__file__)
_SOURCE_DIR: pathlib.Path = _SCRIPT.resolve().parent.parent.parent

_PROFILE_WRAPPER: pathlib.Path = pathlib.Path("build/profile/profile_wrap.py")
_HARDWARE_PROFILER: pathlib.Path = pathlib.Path(
    "build/profile/hardware_profiler.py"
)
_REPROXY_WRAPPER: pathlib.Path = reproxy_wrap.REPROXY_WRAP
_RSPROXY_WRAPPER: pathlib.Path = pathlib.Path(
    "build/resultstore/rsproxy_wrap.py"
)
_PYTHON_FORKSERVER_WRAPPER: pathlib.Path = pathlib.Path(
    "build/scripts/python_forkserver/forkserver_wrap.py"
)

# LINT.IfChange(build_logs_dir)
BUILD_LOGS_DIR: str = "_build_logs"
# LINT.ThenChange(//tools/devshell/lib/vars.sh:build_log_dir_structure)
_TUI_LOGS_DIR: str = "tui_logs"
_UNSUCCESSFUL_ACTIONS_JSON: str = "unsuccessful_actions.json"
_FAILURE_SUMMARY_TXT: str = "failure_summary.txt"

# Public artifact keys on the TUI FeatureLayer.artifacts mapping.
ARTIFACT_UNSUCCESSFUL_ACTIONS: str = "unsuccessful_actions"
ARTIFACT_FAILURE_SUMMARY: str = "failure_summary"

# Public relative path to the unsuccessful actions report within the build log directory.
UNSUCCESSFUL_ACTIONS_REPORT_RELPATH: pathlib.Path = (
    pathlib.Path(_TUI_LOGS_DIR) / _UNSUCCESSFUL_ACTIONS_JSON
)

# Public relative path to the human-readable failure summary text.
FAILURE_SUMMARY_RELPATH: pathlib.Path = (
    pathlib.Path(_TUI_LOGS_DIR) / _FAILURE_SUMMARY_TXT
)

_BUILD_PROFILE_DIR: str = profile_wrap.LOGS_SUBDIR
_SYSTEM_PROFILE_JSON: str = profile_wrap.SYSTEM_PROFILE_JSON_NAME
_HARDWARE_PROFILE_JSON: str = profile_wrap.HARDWARE_PROFILE_JSON_NAME
_HARDWARE_PROFILE_CACHE_JSON: str = (
    profile_wrap.HARDWARE_PROFILE_CACHE_JSON_NAME
)

_REPROXY_LOGS_DIR: str = reproxy_wrap.LOGS_SUBDIR
_REPROXY_TMPDIRS_DIR: str = reproxy_wrap.TMPDIRS_SUBDIR
_RBE_METRICS_TXT: str = reproxy_wrap.METRICS_TXT_NAME
_REPROXY_RRPL: str = reproxy_wrap.RRPL_NAME

_RSPROXY_LOGS_DIR: str = rsproxy_wrap.LOGS_SUBDIR
_PYTHON_FORKSERVER_LOGS_DIR: str = forkserver_wrap.LOGS_SUBDIR

_FAILURE_SUMMARY_TIMEOUT_SECONDS: float = 15.0


def msg(text: str, file: TextIO | None = None) -> None:
    """Print a message prefixed with the script's basename."""
    print(f"[{_SCRIPT.name}]: {text}", file=file or sys.stderr)


def ts_msg(text: str, file: TextIO | None = None) -> None:
    """Print a message with a timestamp prefixed with the script's basename."""
    print(
        f"[@{time.time():.6f}] [{_SCRIPT.name}]: {text}",
        file=file or sys.stderr,
    )


@dataclasses.dataclass
class Config:
    """Configuration for top-level build wrapper orchestration."""

    build_dir: pathlib.Path
    log_dir: pathlib.Path | None = None
    rbe_auth_type: str | None = None
    resultstore_auth_type: str | None = None
    use_machine_credentials: bool = False
    collect_system_profile: bool = False
    needs_reproxy_rbe: bool = False
    reproxy_cfgs: list[pathlib.Path] = dataclasses.field(default_factory=list)
    python_forkserver: bool = False
    enable_resultstore: bool = False
    pre_build_uploads: list[pathlib.Path] = dataclasses.field(
        default_factory=list
    )
    post_build_uploads: list[pathlib.Path] = dataclasses.field(
        default_factory=list
    )
    tui: bool = False
    summarize_failures: bool = False
    verbose: bool = False
    dry_run: bool = False

    @property
    def needs_buildminder(self) -> bool:
        """Returns True if buildminder is required (TUI or failure summary)."""
        return self.tui or self.summarize_failures

    @property
    def rsproxy_mode(self) -> rsproxy_wrap.RsproxyMode:
        """Returns the rsproxy execution mode required by this configuration."""
        if self.enable_resultstore:
            return rsproxy_wrap.RsproxyMode.RESULTSTORE
        if self.needs_buildminder:
            return rsproxy_wrap.RsproxyMode.LOCAL_JOBSTATUS
        return rsproxy_wrap.RsproxyMode.DISABLED


@dataclasses.dataclass(frozen=True)
class FeatureLayer:
    """An orchestrated wrapper layer, its storage, and its generated artifacts.

    Attributes:
        name: Short identifier for the feature layer (e.g. "tui", "rbe").
        prefix: Command prefix tokens to prepend to the wrapped command.
        log_dir: Directory where the layer stores its logs and temporary files.
        env: Environment additions and updates to merge into the final command
            environment. Values defined here override base environment entries.
        artifacts: Named paths to generated artifact files.
        post_build_uploads: List of file paths to upload after the build completes.
    """

    name: str
    prefix: list[str]
    log_dir: pathlib.Path
    env: Mapping[str, str] = dataclasses.field(default_factory=dict)
    artifacts: Mapping[str, pathlib.Path] = dataclasses.field(
        default_factory=dict
    )
    post_build_uploads: list[pathlib.Path] = dataclasses.field(
        default_factory=list
    )


class WrapContext:
    """Execution context for build wrapper orchestration."""

    def __init__(
        self,
        config: Config,
        environ: Mapping[str, str],
        source_dir: pathlib.Path = _SOURCE_DIR,
    ) -> None:
        self.config = config
        self.environ = environ
        self.source_dir = source_dir
        self.log_dir = resolve_log_dir(config, source_dir)

    @property
    def active_layers(self) -> list[FeatureLayer]:
        """Returns all active feature layers in canonical nesting order (outer to inner).

        Layer Nesting Order Rationale, from outer to inner:
        1. tui (buildminder): Starts the local Buildminder server, which binds
           and listens on a local UNIX domain socket (JOBSTATUS_ADDR).
           Must wrap resultstore so JOBSTATUS_ADDR is exported and ready before
           rsproxy initializes its gRPC client channel.
        2. resultstore (rsproxy): Connects to JOBSTATUS_ADDR (if active) to stream
           JobStatus events, and handles cloud metadata uploads. Must wrap profile,
           rbe, and python_forkserver so their logs and artifacts can be collected
           for post-build uploads.
        3. profile: Wraps rbe and build actions to collect system-wide resource
           usage and telemetry.
        4. rbe (reproxy): Starts the local reproxy daemon to serve remote
           execution requests directly from Ninja and Bazel build actions.
        5. python_forkserver: Starts the per-build Python forkserver that
           Ninja's Python actions hand their scripts to.
        """
        layers = [
            self.tui,
            self.resultstore,
            self.profile,
            self.rbe,
            self.python_forkserver,
        ]
        return [layer for layer in layers if layer is not None]

    def execution_env(self) -> dict[str, str]:
        """Accumulates the execution environment across all active feature layers.

        Because active layers are iterated in outer-to-inner order, inner layers
        override environment variables set by outer layers in the event of a conflict,
        consistent with nested lexical scoping.
        """
        env = dict(self.environ)
        for layer in self.active_layers:
            env.update(layer.env)
        return env

    def setup(self) -> None:
        """Performs filesystem and preflight setup for active wrappers."""
        if self.config.dry_run:
            return

        if self.config.collect_system_profile:
            profile_log_dir = self.log_dir / _BUILD_PROFILE_DIR
            profile_log_dir.mkdir(parents=True, exist_ok=True)
            cache_file = self.config.build_dir / _HARDWARE_PROFILE_CACHE_JSON
            if not cache_file.exists():
                if self.config.verbose:
                    msg(
                        "Host hardware profile cache missing. Scanning host topology..."
                    )
                try:
                    python_subprocess.run(
                        [
                            str(self.source_dir / _HARDWARE_PROFILER),
                            "--output",
                            str(cache_file),
                        ],
                        source_dir=self.source_dir,
                        check=True,
                    )
                except (subprocess.CalledProcessError, OSError) as e:
                    if self.config.verbose:
                        msg(f"Warning: hardware profiler failed: {e}")

            hardware_profile_log = profile_log_dir / _HARDWARE_PROFILE_JSON
            if cache_file.exists():
                shutil.copyfile(cache_file, hardware_profile_log)

        if self.config.needs_reproxy_rbe:
            reproxy_log_dir = self.log_dir / _REPROXY_LOGS_DIR
            reproxy_log_dir.mkdir(parents=True, exist_ok=True)
            reproxy_tmpdir = (
                self.config.build_dir / _REPROXY_TMPDIRS_DIR / self.log_dir.name
            )
            reproxy_tmpdir.mkdir(parents=True, exist_ok=True)

    def render_failure_summary(self) -> pathlib.Path | None:
        """Renders failure_summary.txt from unsuccessful_actions.json using buildsnapshot.

        Intended to be called after the wrapped build finishes. Degrades
        gracefully (logging warnings to stderr without raising) so summary
        rendering errors never mask the build exit status.

        Returns:
            Path to the written failure summary file if a non-empty summary was
            rendered, or None if summarization is disabled, no snapshot exists,
            no failures were recorded, or rendering failed.
        """
        if self.config.dry_run or not self.config.summarize_failures:
            return None

        tui_layer = self.tui
        if tui_layer is None:
            return None

        report_path = tui_layer.artifacts.get(ARTIFACT_UNSUCCESSFUL_ACTIONS)
        summary_path = tui_layer.artifacts.get(ARTIFACT_FAILURE_SUMMARY)
        if (
            report_path is None
            or summary_path is None
            or not report_path.is_file()
        ):
            return None

        cmd = list(
            build_tui_wrap.generate_buildsnapshot_summary_command(
                fuchsia_dir=self.source_dir,
                snapshot_path=report_path,
            )
        )
        buildsnapshot_bin = pathlib.Path(cmd[0])
        if not buildsnapshot_bin.is_file():
            msg(
                f"Warning: buildsnapshot binary not found at {buildsnapshot_bin}; "
                "skipping failure summary generation."
            )
            return None

        if self.config.verbose:
            ts_msg(f"Rendering failure summary: {' '.join(cmd)}")

        try:
            result = subprocess.run(
                cmd,
                check=True,
                capture_output=True,
                text=True,
                encoding="utf-8",
                errors="replace",
                timeout=_FAILURE_SUMMARY_TIMEOUT_SECONDS,
            )
        except subprocess.TimeoutExpired as e:
            msg(
                f"Timed out after {e.timeout}s rendering failure summary with buildsnapshot."
            )
            return None
        except subprocess.CalledProcessError as e:
            stderr_text = e.stderr.strip() if e.stderr else str(e)
            msg(
                f"Failed to render failure summary with buildsnapshot: {stderr_text}"
            )
            return None
        except OSError as e:
            msg(f"Failed to execute buildsnapshot: {e}")
            return None

        if not result.stdout.strip():
            try:
                summary_path.unlink(missing_ok=True)
            except OSError as e:
                msg(f"Failed to remove {summary_path}: {e}")
            return None

        try:
            summary_path.parent.mkdir(parents=True, exist_ok=True)
            summary_path.write_text(result.stdout, encoding="utf-8")
        except OSError as e:
            msg(f"Failed to write failure summary to {summary_path}: {e}")
            return None

        return summary_path

    @functools.cached_property
    def tui(self) -> FeatureLayer | None:
        """Composes the TUI / buildminder wrapper feature layer."""
        if not self.config.needs_buildminder:
            return None

        tui_log_dir = self.log_dir / _TUI_LOGS_DIR
        bm_options = ["--print_failed_actions"]
        # When failure summarization is requested without the interactive TUI,
        # run buildminder headlessly so it monitors JobStatus events in the background
        # without rendering a terminal curses UI.
        if not self.config.tui:
            bm_options.append("--headless")

        artifacts: dict[str, pathlib.Path] = {"log_dir": tui_log_dir}
        if self.config.summarize_failures:
            report_path = self.log_dir / UNSUCCESSFUL_ACTIONS_REPORT_RELPATH
            summary_path = self.log_dir / FAILURE_SUMMARY_RELPATH
            # Capture only the lossless JSON snapshot during the build; the
            # formatted failure_summary.txt is rendered post-build via
            # `buildsnapshot summary` in render_failure_summary().
            bm_options.extend(
                [
                    "--unsuccessful_actions_report",
                    str(report_path),
                ]
            )
            artifacts[ARTIFACT_UNSUCCESSFUL_ACTIONS] = report_path
            artifacts[ARTIFACT_FAILURE_SUMMARY] = summary_path

        prefix = list(
            build_tui_wrap.generate_buildminder_prefix(
                fuchsia_dir=self.source_dir,
                log_dir=tui_log_dir,
                buildminder_options=bm_options,
                verbose=self.config.verbose,
            )
        )
        tui_env = build_tui_wrap.buildminder_env(
            base_env=self.environ,
            fuchsia_dir=self.source_dir,
            python_dir=pathlib.Path(sys.executable).parent,
        )
        return FeatureLayer(
            name="tui",
            prefix=prefix,
            log_dir=tui_log_dir,
            env=tui_env,
            artifacts=artifacts,
        )

    @functools.cached_property
    def profile(self) -> FeatureLayer | None:
        """Composes the system profiler wrapper feature layer."""
        if not self.config.collect_system_profile:
            return None

        profile_log_dir = self.log_dir / _BUILD_PROFILE_DIR
        system_profile_log = profile_log_dir / _SYSTEM_PROFILE_JSON
        hardware_profile_log = profile_log_dir / _HARDWARE_PROFILE_JSON

        cmd = python_subprocess.cmd(
            self.source_dir,
            self.source_dir / _PROFILE_WRAPPER,
            "--system-log",
            str(system_profile_log),
        )
        if self.config.verbose:
            cmd.append("--verbose")
        cmd.append("--")

        uploads = [system_profile_log, hardware_profile_log]
        return FeatureLayer(
            name="profile",
            prefix=cmd,
            log_dir=profile_log_dir,
            artifacts=profile_wrap.profile_artifacts(profile_log_dir),
            post_build_uploads=uploads,
        )

    @functools.cached_property
    def rbe(self) -> FeatureLayer | None:
        """Composes the RBE reproxy wrapper feature layer."""
        if not self.config.needs_reproxy_rbe:
            return None

        reproxy_log_dir = self.log_dir / _REPROXY_LOGS_DIR
        reproxy_tmpdir = (
            self.config.build_dir / _REPROXY_TMPDIRS_DIR / self.log_dir.name
        )

        cmd = python_subprocess.cmd(
            self.source_dir,
            self.source_dir / _REPROXY_WRAPPER,
            "--logdir",
            str(reproxy_log_dir),
            "--tmpdir",
            str(reproxy_tmpdir),
        )
        if self.config.rbe_auth_type:
            cmd.extend(["--auth-type", self.config.rbe_auth_type])
        if self.config.use_machine_credentials:
            cmd.append("--use-machine-credentials")
        if self.config.verbose:
            cmd.append("--verbose")
        for cfg in self.config.reproxy_cfgs:
            cmd.extend(["--cfg", str(cfg)])
        cmd.append("--async_reproxy_termination")
        cmd.append("--")

        metrics_file = reproxy_log_dir / _RBE_METRICS_TXT
        rrpl_file = reproxy_log_dir / _REPROXY_RRPL
        uploads = [metrics_file, rrpl_file]
        return FeatureLayer(
            name="rbe",
            prefix=cmd,
            log_dir=reproxy_log_dir,
            artifacts=reproxy_wrap.reproxy_artifacts(reproxy_log_dir),
            post_build_uploads=uploads,
        )

    @functools.cached_property
    def python_forkserver(self) -> FeatureLayer | None:
        """Composes the Python build-action forkserver feature layer."""
        if not self.config.python_forkserver:
            return None

        log_dir = self.log_dir / _PYTHON_FORKSERVER_LOGS_DIR
        cmd = python_subprocess.cmd(
            self.source_dir,
            self.source_dir / _PYTHON_FORKSERVER_WRAPPER,
            "--build-dir",
            str(self.config.build_dir),
            "--logdir",
            str(log_dir),
        )
        if self.config.verbose:
            cmd.append("--verbose")
        cmd.append("--")
        artifacts = forkserver_wrap.forkserver_artifacts(log_dir)
        uploads = [artifacts["log"], artifacts["stats"]]
        return FeatureLayer(
            name="python_forkserver",
            prefix=cmd,
            log_dir=log_dir,
            artifacts=artifacts,
            post_build_uploads=uploads,
        )

    @functools.cached_property
    def resultstore(self) -> FeatureLayer | None:
        """Composes the ResultStore rsproxy wrapper feature layer."""
        # The ResultStore proxy (rsproxy) runs in two active modes:
        # 1. RESULTSTORE: Cloud metadata and log uploads are enabled
        #    (enable_resultstore=True).
        # 2. LOCAL_JOBSTATUS: Buildminder is active (via interactive TUI or
        #    failure summarization) without cloud uploads, where rsproxy acts
        #    as the local event bridge translating Ninja events into JobStatus
        #    gRPC updates over JOBSTATUS_ADDR. We pass --auth-type none
        #    (without machine credentials) and export
        #    FX_INTERNAL_RESULTSTORE_NINJA=0 so ambient RS_rs_service values
        #    in standalone runs cannot trigger cloud uploads.
        mode = self.config.rsproxy_mode
        if mode is rsproxy_wrap.RsproxyMode.DISABLED:
            return None

        rsproxy_log_dir = self.log_dir / _RSPROXY_LOGS_DIR
        cmd = python_subprocess.cmd(
            self.source_dir, self.source_dir / _RSPROXY_WRAPPER
        )
        rsproxy_env: dict[str, str] = {}
        if mode is rsproxy_wrap.RsproxyMode.RESULTSTORE:
            if self.config.resultstore_auth_type:
                cmd.extend(["--auth-type", self.config.resultstore_auth_type])
            if self.config.use_machine_credentials:
                cmd.append("--use-machine-credentials")
        else:
            cmd.extend(["--auth-type", "none"])
            rsproxy_env[rs_profile.ENV_RESULTSTORE_NINJA] = "0"

        if self.config.verbose:
            cmd.append("--verbose")
        cmd.extend(["--log-dir", str(rsproxy_log_dir)])

        all_post_build_uploads = list(self.config.post_build_uploads)
        if self.profile:
            all_post_build_uploads.extend(self.profile.post_build_uploads)
        if self.rbe:
            all_post_build_uploads.extend(self.rbe.post_build_uploads)
        if self.python_forkserver:
            all_post_build_uploads.extend(
                self.python_forkserver.post_build_uploads
            )

        if mode is rsproxy_wrap.RsproxyMode.RESULTSTORE:
            for f in self.config.pre_build_uploads:
                cmd.extend(["--pre_build_uploads", str(f)])
            for f in all_post_build_uploads:
                cmd.extend(["--post_build_uploads", str(f)])
        cmd.append("--")

        return FeatureLayer(
            name="resultstore",
            prefix=cmd,
            log_dir=rsproxy_log_dir,
            env=rsproxy_env,
            artifacts=rsproxy_wrap.rsproxy_artifacts(rsproxy_log_dir),
            post_build_uploads=all_post_build_uploads,
        )

    def command_prefix(self) -> list[str]:
        """Composes the combined wrapper command prefix in canonical order."""
        self.setup()
        prefix: list[str] = []
        for layer in self.active_layers:
            prefix.extend(layer.prefix)
        return prefix


def resolve_log_dir(
    config: Config,
    source_dir: pathlib.Path,
) -> pathlib.Path:
    """Resolves the build log directory, creating one under out/_build_logs if unset."""
    if config.log_dir is not None:
        return config.log_dir

    out_dir_root = source_dir / "out"
    build_logs_root = out_dir_root / BUILD_LOGS_DIR
    log_dir_base = build_logs_root / config.build_dir.name
    log_dir_base.mkdir(parents=True, exist_ok=True)
    timestamp = time.strftime("%Y%m%d-%H%M%S")
    return pathlib.Path(
        tempfile.mkdtemp(prefix=f"build.{timestamp}.", dir=str(log_dir_base))
    )


def _str_to_bool(val: str) -> bool:
    """Type-converter for boolean CLI flags."""
    lower = val.lower()
    if lower in ("1", "true", "yes"):
        return True
    if lower in ("0", "false", "no", ""):
        return False
    raise argparse.ArgumentTypeError(f"Boolean value expected, got {val!r}")


def _parse_resultstore_mode(val: str) -> bool:
    """Type-converter for the --resultstore CLI option.

    ResultStore uploads can be enabled for all build tools ('all'), specific
    build systems ('ninja', 'bazel'), or booleans ('true', '1', 'yes').
    At the wrapper orchestrator level, any of these active modes enables
    the ResultStore proxy daemon (rsproxy), while 'none', 'false', '0',
    or 'no' disables it.
    """
    lower = val.lower()
    if lower in ("all", "ninja", "bazel", "1", "true", "yes"):
        return True
    if lower in ("none", "0", "false", "no", ""):
        return False
    raise argparse.ArgumentTypeError(
        f"Invalid resultstore mode: {val!r} (expected all, ninja, bazel, none, or boolean)"
    )


def _build_arg_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Top-level build wrapper orchestrator",
        add_help=False,
        exit_on_error=False,
    )
    parser.add_argument("-h", "--help", action="store_true")
    parser.add_argument(
        "-v",
        "--verbose",
        action="store_true",
        help="Run verbosely and print debug messages.",
    )
    parser.add_argument(
        "--dry-run",
        action="store_true",
        help="Print the final command instead of running it.",
    )
    parser.add_argument(
        "--build-dir",
        type=pathlib.Path,
        help="Build output dir (e.g. out/default).",
    )
    parser.add_argument(
        "--log-dir",
        type=pathlib.Path,
        help="Where to produce logs for various build tools.",
    )
    parser.add_argument(
        "--rbe-auth-type",
        help="Authentication type for RBE (e.g. machine, none, auto, loas, oauth).",
    )
    parser.add_argument(
        "--resultstore-auth-type",
        help="Authentication type for ResultStore (e.g. machine, none, auto, loas, oauth).",
    )
    parser.add_argument(
        "--use-machine-credentials",
        action="store_true",
        help="Use GCE machine credentials (bypasses LOAS/OAuth checks).",
    )
    parser.add_argument(
        "--profile",
        type=_str_to_bool,
        nargs="?",
        const=True,
        default=False,
        help="Enable system profiling during build.",
    )
    parser.add_argument(
        "--rbe",
        type=_str_to_bool,
        nargs="?",
        const=True,
        default=False,
        help="Enable Remote Build Execution using reproxy.",
    )
    parser.add_argument(
        "--python-forkserver",
        type=_str_to_bool,
        nargs="?",
        const=True,
        default=False,
        help="Run Python build actions through a per-build forkserver.",
    )
    parser.add_argument(
        "--reproxy-cfg",
        action="append",
        type=pathlib.Path,
        help="Additional reproxy configs to merge and use (can be repeated).",
    )
    parser.add_argument(
        "--resultstore",
        type=_parse_resultstore_mode,
        nargs="?",
        const=True,
        default=False,
        help="Enable uploading build metadata and results to ResultStore.",
    )
    parser.add_argument(
        "--pre-build-uploads",
        action="append",
        type=pathlib.Path,
        help="Configure-time invocation artifacts to upload to ResultStore (can be repeated).",
    )
    parser.add_argument(
        "--post-build-uploads",
        action="append",
        type=pathlib.Path,
        help="End-of-build invocation artifacts to upload to ResultStore (can be repeated).",
    )
    parser.add_argument(
        "--tui",
        type=_str_to_bool,
        nargs="?",
        const=True,
        default=False,
        help="Enable terminal UI for monitoring build.",
    )
    parser.add_argument(
        "--summarize-failures",
        action="store_true",
        default=False,
        help=(
            "Capture a structured unsuccessful-actions snapshot upon build "
            f"completion ({UNSUCCESSFUL_ACTIONS_REPORT_RELPATH}) for failure "
            "summarization."
        ),
    )
    parser.add_argument(
        "--no-summarize-failures",
        action="store_false",
        dest="summarize_failures",
        help="Disable failure summarization.",
    )
    return parser


def parse_args(argv: Sequence[str]) -> tuple[Config | None, list[str]]:
    """Parses CLI arguments into (Config, command), or (None, []) if help was requested."""
    args_list = list(argv)
    wrapped_command: list[str]
    if "--" in args_list:
        sep_idx = args_list.index("--")
        opt_args = args_list[:sep_idx]
        wrapped_command = args_list[sep_idx + 1 :]
    else:
        opt_args = args_list
        wrapped_command = []

    parser = _build_arg_parser()
    args, unknown = parser.parse_known_args(opt_args)

    if args.help:
        parser.print_help()
        return None, []

    if unknown and args.verbose:
        msg(f"Warning: Unrecognized arguments before --: {' '.join(unknown)}")

    if not args.build_dir:
        raise ValueError("Missing required --build-dir option.")

    if not wrapped_command:
        raise ValueError("Missing wrapped command after --.")

    config = Config(
        build_dir=args.build_dir,
        log_dir=args.log_dir,
        rbe_auth_type=args.rbe_auth_type,
        resultstore_auth_type=args.resultstore_auth_type,
        use_machine_credentials=args.use_machine_credentials,
        collect_system_profile=args.profile,
        needs_reproxy_rbe=args.rbe,
        reproxy_cfgs=args.reproxy_cfg or [],
        python_forkserver=args.python_forkserver,
        enable_resultstore=args.resultstore,
        pre_build_uploads=args.pre_build_uploads or [],
        post_build_uploads=args.post_build_uploads or [],
        tui=args.tui,
        summarize_failures=args.summarize_failures,
        verbose=args.verbose,
        dry_run=args.dry_run,
    )
    return config, wrapped_command


def main(argv: Sequence[str], env: Mapping[str, str]) -> int:
    try:
        config, command = parse_args(argv)
    except (ValueError, argparse.ArgumentError) as e:
        msg(f"Error: {e}")
        return 1

    if config is None:
        return 0

    context = WrapContext(config, environ=env)
    full_cmd = context.command_prefix() + command
    exec_env = context.execution_env()

    if config.verbose:
        ts_msg("Starting build wrapper orchestration")
        msg(f"full command: {' '.join(full_cmd)}")

    if config.dry_run:
        print(" ".join(full_cmd))
        return 0

    os.execvpe(full_cmd[0], full_cmd, exec_env)


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:], os.environ))
