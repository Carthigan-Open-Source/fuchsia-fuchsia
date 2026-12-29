#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import builtins
import contextlib
import fcntl
import getpass
import io
import json
import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import unittest
from collections.abc import Generator, Mapping, Sequence
from typing import Any
from unittest import mock

# Ensure the fuchsia root is in sys.path so we can import the build packages hermetically
_FUCHSIA_ROOT = pathlib.Path(__file__).parent.parent.parent
if str(_FUCHSIA_ROOT) not in sys.path:
    sys.path.insert(0, str(_FUCHSIA_ROOT))

from build.auth import auth_env, gcloud, select_auth_method  # noqa: E402
from build.bazel.scripts import bazel_invocation as bazel_inv  # noqa: E402
from build.rbe import (  # noqa: E402
    build_summary,
    casfs,
    rbe_profile,
    rbe_settings,
)
from build.resultstore import rs_profile  # noqa: E402
from build.scripts import (  # noqa: E402
    lock_utils,
    main_build,
    python_subprocess,
    signal_utils,
    top_build_wrap,
)
from build.scripts.python_forkserver import (  # noqa: E402
    setting as forkserver_setting,
)

_FAKE_RBE_SETTINGS = rbe_settings.fake()


def default_args() -> argparse.Namespace:
    """Returns a default-populated argparse.Namespace using the production parser."""
    return main_build._MAIN_ARG_PARSER.parse_args(
        ["--build-dir", "out/default", "ninja"]
    )


@contextlib.contextmanager
def _temp_fifo(
    live: bool = True, name: str = "pool.fifo"
) -> Generator[pathlib.Path, None, None]:
    """Creates a temporary FIFO and unlinks it before rmtree.

    When `live` is True, holds reader and writer descriptors open so non-blocking
    jobserver liveness probes succeed. Under build_should_trace_actions=true
    (fsatrace), shutil.rmtree's unlinkat(dirfd, name, 0) triggers fsatrace's
    openat(dirfd, name, O_RDONLY) path lookup, which deadlocks in the kernel on
    a FIFO with no writer; closing the descriptors and unlinking early avoids
    this.
    """
    with tempfile.TemporaryDirectory() as tmpdir:
        fifo = pathlib.Path(tmpdir) / name
        os.mkfifo(fifo)
        rfd = -1
        wfd = -1
        try:
            if live:
                rfd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
                wfd = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
            yield fifo.resolve()
        finally:
            if wfd >= 0:
                os.close(wfd)
            if rfd >= 0:
                os.close(rfd)
            fifo.unlink(missing_ok=True)


class MainBuildTestBase(unittest.TestCase):
    """Base class for main_build tests with shared helpers."""

    def _get_fake_rbe_profile(
        self, *args: Any, **kwargs: Any
    ) -> rbe_profile.RbeProfile:
        return rbe_profile.fake(
            rbe_instance="projects/fake-rbe-instance/instances/default",
            remote_exec_root=pathlib.Path("/fake/exec/root"),
            worker_pools={
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            auth_type="fake-auth",
        )

    def _get_fake_rs_profile(
        self, *args: Any, **kwargs: Any
    ) -> rs_profile.RsProfile:
        return rs_profile.fake(
            rs_instance="projects/fake-rs-instance/instances/default",
            cas_instance="projects/fake-cas-instance/instances/default",
            results_url="http://fake-results-url",
            auth_type="fake-auth",
        )

    def setUp(self) -> None:
        # Default mock for read_json to avoid file system errors for rbe_settings.json etc.
        self.read_json_patcher = mock.patch.object(
            main_build, "read_json", return_value={}
        )
        self.mock_read_json = self.read_json_patcher.start()

        # Mock rbe_profile.load and rs_profile.load to return fresh fake test profiles
        self.rbe_load_patcher = mock.patch.object(
            rbe_profile,
            "load",
            autospec=True,
            return_value=self._get_fake_rbe_profile(),
        )
        self.mock_rbe_load = self.rbe_load_patcher.start()

        self.rs_load_patcher = mock.patch.object(
            rs_profile,
            "load",
            return_value=self._get_fake_rs_profile(),
        )
        self.mock_rs_load = self.rs_load_patcher.start()
        # Mock rbe_settings.load to avoid FileNotFoundError in tests
        self.rbe_settings_load_patcher = mock.patch.object(
            rbe_settings,
            "load",
            return_value=_FAKE_RBE_SETTINGS,
        )
        self.mock_rbe_settings_load = self.rbe_settings_load_patcher.start()

        # Mock credential resolution by default as it is not the focus of core context/invocation tests
        self.resolve_creds_patcher = mock.patch.object(
            auth_env,
            "resolve_credentials_file",
            autospec=True,
            return_value=None,
        )
        self.mock_resolve_creds = self.resolve_creds_patcher.start()

        # Default mock for host auth detection (gcertstatus, SrcFS probes)
        self.select_auth_patcher = mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.OAUTH,
        )
        self.select_auth_patcher.start()

    def tearDown(self) -> None:
        self.read_json_patcher.stop()
        self.rbe_load_patcher.stop()
        self.rs_load_patcher.stop()
        self.rbe_settings_load_patcher.stop()
        self.resolve_creds_patcher.stop()
        self.select_auth_patcher.stop()

    @contextlib.contextmanager
    def mock_invocation_context(
        self, build_uuid: str = "uuid-123", timestamp: str = "ts-456"
    ) -> Generator[tuple[mock.Mock, mock.Mock], None, None]:
        """Helper to mock BuildInvocation boilerplate."""
        with mock.patch.object(
            main_build.BuildInvocation,
            "build_uuid",
            new_callable=mock.PropertyMock,
            return_value=build_uuid,
        ):
            with mock.patch.object(
                main_build.BuildInvocation,
                "timestamp",
                new_callable=mock.PropertyMock,
                return_value=timestamp,
            ):
                with mock.patch.object(main_build, "mkdir") as mock_mkdir:
                    with mock.patch.object(
                        main_build, "write_text"
                    ) as mock_write:
                        yield mock_mkdir, mock_write

    def create_context(
        self,
        env: dict[str, str] | None = None,
        source_dir: pathlib.Path | None = None,
        out_dir: pathlib.Path | None = None,
        build_dir: pathlib.Path | None = None,
        **config_kwargs: Any,
    ) -> main_build.FuchsiaBuildContext:
        """Helper to create a FuchsiaBuildContext with specific config."""
        config_vals: dict[str, Any] = {
            "rbe": False,
            "python_forkserver": False,
            "resultstore": "none",
            "profile": False,
            "tui": False,
            "verbose": False,
            "dry_run": False,
            "status": True,
            "auth_mode": "auto",
        }
        config_vals.update(config_kwargs)
        config = main_build.FuchsiaBuildConfig(**config_vals)

        env_vals = {"USER": "fake-user"}
        if env is not None:
            env_vals.update(env)

        return main_build.FuchsiaBuildContext(
            source_dir=source_dir or pathlib.Path("/tmp/fuchsia"),
            out_dir=out_dir or pathlib.Path("/tmp/out"),
            build_dir=build_dir or pathlib.Path("/tmp/out/default"),
            env=env_vals,
            config=config,
        )


class FuchsiaBuildContextTest(MainBuildTestBase):
    def test_properties(self) -> None:
        source_dir = pathlib.Path("/tmp/fuchsia")
        out_dir = pathlib.Path("/tmp/out")
        build_dir = out_dir / "default"
        context = self.create_context()
        context.source_dir = source_dir
        context.out_dir = out_dir
        context.build_dir = build_dir

        self.assertEqual(
            context.rbe_settings_file, build_dir / "rbe_settings.json"
        )
        self.assertEqual(context.rbe_config_json, build_dir / "rbe_config.json")
        self.assertEqual(context.args_gn, build_dir / "args.gn")
        self.assertEqual(context.args_json, build_dir / "args.json")
        self.assertEqual(
            context.rsninja_sh, source_dir / "build/resultstore/rsninja.sh"
        )
        self.assertEqual(
            context.ninja_edge_weights_csv, build_dir / "ninja_edge_weights.csv"
        )

    def test_enable_jobserver_default_false(self) -> None:
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            self.assertFalse(context.enable_jobserver)
            self.mock_read_json.assert_called_once_with(context.args_json)

    def test_enable_jobserver_true(self) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": True}
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            self.assertTrue(context.enable_jobserver)
            self.mock_read_json.assert_called_once_with(context.args_json)

    def test_configured_env_makeflags_with_valid_fifo(self) -> None:
        context = self.create_context()
        with _temp_fifo() as fifo:
            context.env[
                "MAKEFLAGS"
            ] = f"k --jobserver-auth=fifo:{fifo.resolve()}"
            expected_flag = f"--jobserver-auth=fifo:{fifo.resolve()}"
            self.assertEqual(context.jobserver_makeflags, expected_flag)
            self.assertEqual(context.configured_env["MAKEFLAGS"], expected_flag)

    def test_configured_env_makeflags_with_invalid_fifo(self) -> None:
        context = self.create_context()
        context.env[
            "MAKEFLAGS"
        ] = "k --jobserver-auth=fifo:/tmp/fifo-12345-does-not-exist"
        self.assertEqual(context.jobserver_makeflags, "")
        self.assertNotIn("MAKEFLAGS", context.configured_env)

        with _temp_fifo(live=False) as stale_fifo:
            stale_context = self.create_context()
            stale_context.env[
                "MAKEFLAGS"
            ] = f"k --jobserver-auth=fifo:{stale_fifo}"
            self.assertEqual(stale_context.jobserver_makeflags, "")
            self.assertNotIn("MAKEFLAGS", stale_context.configured_env)

    def test_configured_env_makeflags_autodetects_build_jobserver_fifo(
        self,
    ) -> None:
        with _temp_fifo() as fifo:
            # 1. Explicit BUILD_JOBSERVER_FIFO env var.
            context = self.create_context(
                env={"BUILD_JOBSERVER_FIFO": str(fifo)}
            )
            expected = f"--jobserver-auth=fifo:{fifo}"
            self.assertEqual(context.jobserver_makeflags, expected)
            self.assertEqual(context.configured_env["MAKEFLAGS"], expected)

            # 2. Explicit broken MAKEFLAGS must not silently fall back.
            missing_fifo = fifo.parent / "nonexistent-fifo"
            broken_mf_ctx = self.create_context(
                env={
                    "MAKEFLAGS": f"--jobserver-auth=fifo:{missing_fifo}",
                    "BUILD_JOBSERVER_FIFO": str(fifo),
                }
            )
            self.assertEqual(broken_mf_ctx.jobserver_makeflags, "")
            self.assertNotIn("MAKEFLAGS", broken_mf_ctx.configured_env)

        # 3. Default ${XDG_RUNTIME_DIR:-$FUCHSIA_XDG_RUNTIME_DIR_FROM_FX}/build-jobserver.fifo
        #    auto-detection.
        with _temp_fifo(name="build-jobserver.fifo") as xdg_fifo:
            expected = f"--jobserver-auth=fifo:{xdg_fifo}"
            for xdg_var in (
                "XDG_RUNTIME_DIR",
                "FUCHSIA_XDG_RUNTIME_DIR_FROM_FX",
            ):
                xdg_ctx = self.create_context(
                    env={xdg_var: str(xdg_fifo.parent)}
                )
                self.assertEqual(xdg_ctx.jobserver_makeflags, expected)
                self.assertEqual(xdg_ctx.configured_env["MAKEFLAGS"], expected)

            # Explicit dead BUILD_JOBSERVER_FIFO overrides XDG_RUNTIME_DIR.
            dead_fifo = xdg_fifo.parent / "nonexistent-jobserver.fifo"
            dead_override = self.create_context(
                env={
                    "BUILD_JOBSERVER_FIFO": str(dead_fifo),
                    "XDG_RUNTIME_DIR": str(xdg_fifo.parent),
                }
            )
            self.assertEqual(dead_override.jobserver_makeflags, "")

    def test_enable_jobserver_non_boolean(self) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": "false"}
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            self.assertFalse(context.enable_jobserver)

    def test_enable_jobserver_missing_file(self) -> None:
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=False):
            self.assertFalse(context.enable_jobserver)
            self.mock_read_json.assert_not_called()

    def test_enable_jobserver_corrupted_file_raises(self) -> None:
        self.mock_read_json.side_effect = main_build.BuildConfigurationError(
            "Failed to parse args.json"
        )
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            with self.assertRaises(main_build.BuildConfigurationError):
                _ = context.enable_jobserver

    def test_auth_type_none_when_no_auth(self) -> None:
        context = self.create_context(resultstore="none")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=False,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.NONE
            )

    def test_auth_type_detected_when_needs_auth(self) -> None:
        context = self.create_context()
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.OAUTH,
        ) as mock_select:
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.OAUTH
            )
            mock_select.assert_called_once()

    def test_auth_type_loas_detected(self) -> None:
        context = self.create_context()
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.LOAS,
        ) as mock_select:
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.LOAS
            )
            mock_select.assert_called_once()

    def test_needs_auth_matrix(self) -> None:
        """Verifies needs_auth across combinations of RBE, ResultStore, and auth_types."""
        auth_settings = rbe_settings.fake(needs_reproxy=True, needs_auth=True)
        test_cases = [
            # (rbe, rs_mode, rbe_auth, rs_auth, expected_needs_auth)
            (True, "none", "google", "none", True),
            (True, "none", "none", "none", False),
            (True, "all", "none", "google", True),
            (True, "all", "none", "none", False),
            (False, "all", "none", "google", True),
            (False, "all", "none", "none", False),
            (False, "none", "google", "google", False),
        ]
        with mock.patch.object(
            rbe_settings, "load", return_value=auth_settings
        ):
            for rbe, rs_mode, rbe_auth, rs_auth, expected in test_cases:
                with self.subTest(
                    rbe=rbe, rs=rs_mode, rbe_auth=rbe_auth, rs_auth=rs_auth
                ):
                    with mock.patch.object(
                        rbe_profile,
                        "load",
                        return_value=rbe_profile.fake(auth_type=rbe_auth),
                    ), mock.patch.object(
                        rs_profile,
                        "load",
                        return_value=rs_profile.fake(auth_type=rs_auth),
                    ):
                        ctx = self.create_context(rbe=rbe, resultstore=rs_mode)
                        self.assertEqual(ctx.needs_auth, expected)

    def test_service_auth_types_decoupled(self) -> None:
        """Verifies that rbe_auth_type and resultstore_auth_type are decoupled."""
        auth_settings = rbe_settings.fake(needs_reproxy=True, needs_auth=True)
        with mock.patch.object(
            rbe_settings, "load", return_value=auth_settings
        ):
            # Scenario 1: RBE auth is 'none', but ResultStore auth is 'google'
            with mock.patch.object(
                rbe_profile,
                "load",
                return_value=rbe_profile.fake(auth_type="none"),
            ), mock.patch.object(
                rs_profile,
                "load",
                return_value=rs_profile.fake(auth_type="google"),
            ):
                ctx = self.create_context(rbe=True, resultstore="all")
                self.assertTrue(ctx.needs_auth)
                self.assertEqual(ctx.rbe_auth_type, auth_env.AuthType.NONE)
                self.assertEqual(
                    ctx.resultstore_auth_type, auth_env.AuthType.OAUTH
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RBE_AUTH_TYPE], "none"
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RS_AUTH_TYPE], "oauth"
                )

            # Scenario 2: RBE auth is 'google', but ResultStore is disabled ('none')
            with mock.patch.object(
                rbe_profile,
                "load",
                return_value=rbe_profile.fake(auth_type="google"),
            ), mock.patch.object(
                rs_profile,
                "load",
                return_value=rs_profile.fake(auth_type="none"),
            ):
                ctx = self.create_context(rbe=True, resultstore="none")
                self.assertTrue(ctx.needs_auth)
                self.assertEqual(ctx.rbe_auth_type, auth_env.AuthType.OAUTH)
                self.assertEqual(
                    ctx.resultstore_auth_type, auth_env.AuthType.NONE
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RBE_AUTH_TYPE], "oauth"
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RS_AUTH_TYPE], "none"
                )

            # Scenario 3: Both RBE and ResultStore auth are 'none'
            with mock.patch.object(
                rbe_profile,
                "load",
                return_value=rbe_profile.fake(auth_type="none"),
            ), mock.patch.object(
                rs_profile,
                "load",
                return_value=rs_profile.fake(auth_type="none"),
            ):
                ctx = self.create_context(rbe=True, resultstore="all")
                self.assertFalse(ctx.needs_auth)
                self.assertEqual(ctx.rbe_auth_type, auth_env.AuthType.NONE)
                self.assertEqual(
                    ctx.resultstore_auth_type, auth_env.AuthType.NONE
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RBE_AUTH_TYPE], "none"
                )
                self.assertEqual(
                    ctx.auth_env[auth_env.ENV_RS_AUTH_TYPE], "none"
                )

    def test_auth_type_detection_error(self) -> None:
        context = self.create_context()
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            side_effect=ValueError("please run: 'fx rbe auth'"),
        ):
            with self.assertRaisesRegex(
                main_build.BuildConfigurationError, "fx rbe auth"
            ):
                _ = context._detected_auth_type

    def test_rbe_settings_missing_throws(self) -> None:
        context = self.create_context(rbe=None)
        self.mock_rbe_settings_load.side_effect = ValueError("missing file")
        with self.assertRaises(main_build.BuildConfigurationError) as cm:
            _ = context.rbe_enabled
        self.assertIn("missing file", str(cm.exception))

    def test_concurrency_capped(self) -> None:
        context = self.create_context(rbe=True, max_concurrency=64)
        with mock.patch.object(main_build, "get_cpu_count", return_value=96):
            self.assertEqual(context.concurrency, 64)

    def test_concurrency_cap_does_not_raise_concurrency(self) -> None:
        context = self.create_context(rbe=True, max_concurrency=64)
        with mock.patch.object(main_build, "get_cpu_count", return_value=4):
            self.assertEqual(context.concurrency, 40)

    def test_concurrency_uncapped(self) -> None:
        context = self.create_context(rbe=True)
        with mock.patch.object(main_build, "get_cpu_count", return_value=96):
            self.assertEqual(context.concurrency, 960)

    def test_fint_job_count_missing(self) -> None:
        context = self.create_context(fint_context_path=None)
        self.assertIsNone(context.fint_job_count)

    def test_fint_job_count_valid(self) -> None:
        context = self.create_context(
            fint_context_path=pathlib.Path("/fake/context.textpb")
        )
        with mock.patch.object(
            context, "check_python_output", return_value="32\n"
        ) as mock_check:
            self.assertEqual(context.fint_job_count, 32)
            mock_check.assert_called_once_with(
                list(
                    context._fint_wrapper_cmd(
                        context_path=pathlib.Path("/fake/context.textpb"),
                        print_job_count=True,
                    )
                ),
                stderr=subprocess.PIPE,
            )

    def test_concurrency_fint_context_override(self) -> None:
        context = self.create_context(
            rbe=False, fint_context_path=pathlib.Path("/fake/context.textpb")
        )
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "fint_job_count",
            new_callable=mock.PropertyMock,
            return_value=32,
        ):
            with mock.patch.object(
                main_build, "get_cpu_count", return_value=64
            ):
                self.assertEqual(context.concurrency, 32)

    def test_concurrency_fint_context_override_greater_than_cpu(self) -> None:
        context = self.create_context(
            rbe=False, fint_context_path=pathlib.Path("/fake/context.textpb")
        )
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "fint_job_count",
            new_callable=mock.PropertyMock,
            return_value=640,
        ):
            with mock.patch.object(
                main_build, "get_cpu_count", return_value=64
            ):
                self.assertEqual(context.concurrency, 640)

    def test_concurrency_fint_context_override_ignores_max_concurrency(
        self,
    ) -> None:
        context = self.create_context(
            rbe=False,
            fint_context_path=pathlib.Path("/fake/context.textpb"),
            max_concurrency=16,
        )
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "fint_job_count",
            new_callable=mock.PropertyMock,
            return_value=32,
        ):
            with mock.patch.object(
                main_build, "get_cpu_count", return_value=64
            ):
                # Even though max_concurrency is set to 16, the Fint job_count override (32) is returned directly
                self.assertEqual(context.concurrency, 32)

    @mock.patch.object(python_subprocess, "check_output", return_value="out")
    def test_check_python_output_delegates(self, mock_check: mock.Mock) -> None:
        context = self.create_context()
        res = context.check_python_output(["script.py", "arg"], timeout=10.0)
        self.assertEqual(res, "out")
        mock_check.assert_called_once_with(
            cmd=["script.py", "arg"],
            source_dir=context.source_dir,
            base_env=context.env,
            timeout=10.0,
        )

    def test_load_user_preference(self) -> None:
        with mock.patch.object(
            pathlib.Path, "exists", return_value=True
        ), mock.patch.object(
            pathlib.Path, "read_text", return_value="resultstore=all\n"
        ):
            result = main_build.load_user_preference(pathlib.Path("path"))
            self.assertEqual(result, "all")

    def test_preference_precedence_hierarchy(self) -> None:
        # Table of precedence scenarios: (args, global_val, local_val, expected_result)
        test_cases: list[tuple[list[str], str | None, str | None, str]] = [
            # Case A: No config files, no flag -> defaults to "none"
            ([], None, None, "none"),
            # Case B: Global config file present, no flag -> defaults to global ("all")
            ([], "all", None, "all"),
            # Case C: Both present, no flag -> local overrides global ("ninja")
            ([], "all", "ninja", "ninja"),
            # Case D: Both present, but CLI flag overrides both ("bazel")
            (["--resultstore=bazel"], "all", "ninja", "bazel"),
            # Case E: Both present, but CLI --no-resultstore overrides both ("none")
            (["--no-resultstore"], "all", "ninja", "none"),
        ]

        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}

        for args, global_val, local_val, expected in test_cases:
            full_args = ["--build-dir", "out/default"] + args + ["ninja"]
            parsed_args = main_build._MAIN_ARG_PARSER.parse_args(full_args)

            def mock_load(path: pathlib.Path) -> str | None:
                if ".fx/config/resultstore" in str(path):
                    return global_val
                if ".resultstore" in str(path):
                    return local_val
                return None

            with mock.patch.object(
                main_build, "load_user_preference", side_effect=mock_load
            ):
                ctx = main_build.FuchsiaBuildContext.from_args(
                    parsed_args, environ
                )
                self.assertEqual(
                    ctx.config.resultstore,
                    expected,
                    f"Failed precedence: args={args}, global={global_val}, local={local_val}",
                )

    def test_rbe_casfs_precedence_hierarchy(self) -> None:
        # (args, env_val, config_val, expected_result)
        test_cases: list[tuple[list[str], str | None, bool | None, bool]] = [
            # Case A: No config file, no env, no flag -> defaults to False
            ([], None, None, False),
            # Case B: .fx/config/rbe_casfs present -> True
            ([], None, True, True),
            # Case C: Env FX_BUILD_INTERNAL_RBE_CASFS_VIRTUALIZE=1 overrides config False -> True
            ([], "1", False, True),
            # Case D: Env FX_BUILD_INTERNAL_RBE_CASFS_VIRTUALIZE=0 overrides config True -> False
            ([], "0", True, False),
            # Case E: CLI --rbe-casfs=true overrides env and config -> True
            (["--rbe-casfs=true"], "0", False, True),
            # Case F: CLI --no-rbe-casfs overrides env and config -> False
            (["--no-rbe-casfs"], "1", True, False),
            # Case G: CLI --rbe-casfs=false overrides env and config -> False
            (["--rbe-casfs=false"], "1", True, False),
        ]

        for args, env_val, config_val, expected in test_cases:
            environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
            if env_val is not None:
                environ[casfs.ENV_CASFS_VIRTUALIZE] = env_val
            full_args = ["--build-dir", "out/default"] + args + ["ninja"]
            parsed_args = main_build._MAIN_ARG_PARSER.parse_args(full_args)

            with mock.patch.object(
                casfs,
                "_load_preference",
                return_value=config_val,
            ):
                ctx = main_build.FuchsiaBuildContext.from_args(
                    parsed_args, environ
                )
                self.assertEqual(
                    ctx.config.rbe_casfs,
                    expected,
                    f"Failed precedence: args={args}, env={env_val}, config={config_val}",
                )

    def test_python_forkserver_setting(self) -> None:
        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
        parsed_args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "ninja"]
        )
        for setting in (False, True):
            with mock.patch.object(
                forkserver_setting, "load", return_value=setting
            ) as mock_load:
                ctx = main_build.FuchsiaBuildContext.from_args(
                    parsed_args, environ
                )
                mock_load.assert_not_called()
                self.assertEqual(ctx.python_forkserver_enabled, setting)
            mock_load.assert_called_once_with(ctx.source_dir)

    def test_python_forkserver_precedence(self) -> None:
        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
        cases: Sequence[
            tuple[Sequence[str], Mapping[str, bool], bool, bool]
        ] = (
            # (cli_args, args_json_data, config_val, expected)
            ((), {}, False, False),
            ((), {}, True, True),
            ((), {"enable_python_forkserver": True}, False, True),
            ((), {"enable_python_forkserver": False}, True, False),
            (("--python-forkserver",), {}, False, True),
            (
                ("--python-forkserver",),
                {"enable_python_forkserver": False},
                False,
                True,
            ),
            (
                ("--no-python-forkserver",),
                {"enable_python_forkserver": True},
                True,
                False,
            ),
        )
        for cli_args, args_json_data, config_val, expected in cases:
            with self.subTest(
                cli_args=cli_args,
                args_json_data=args_json_data,
                config_val=config_val,
            ):
                parsed_args = main_build._MAIN_ARG_PARSER.parse_args(
                    ["--build-dir", "out/default", *cli_args, "ninja"]
                )
                self.mock_read_json.reset_mock()
                self.mock_read_json.return_value = args_json_data
                with (
                    mock.patch.object(main_build, "exists", return_value=True),
                    mock.patch.object(
                        forkserver_setting, "load", return_value=config_val
                    ) as mock_load,
                ):
                    ctx = main_build.FuchsiaBuildContext.from_args(
                        parsed_args, environ
                    )
                    self.assertEqual(ctx.python_forkserver_enabled, expected)
                if cli_args:
                    self.mock_read_json.assert_not_called()
                    mock_load.assert_not_called()

    def test_python_forkserver_corrupt_args_json_falls_back(self) -> None:
        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
        parsed_args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "ninja"]
        )
        self.mock_read_json.side_effect = main_build.BuildConfigurationError(
            "Failed to parse args.json"
        )
        for config_val in (False, True):
            with (
                mock.patch.object(main_build, "exists", return_value=True),
                mock.patch.object(
                    forkserver_setting, "load", return_value=config_val
                ) as mock_load,
            ):
                ctx = main_build.FuchsiaBuildContext.from_args(
                    parsed_args, environ
                )
                self.assertEqual(ctx.python_forkserver_enabled, config_val)
                # Failure to read args.json must not be cached as empty dict
                # for stricter consumers such as enable_jobserver.
                with self.assertRaises(main_build.BuildConfigurationError):
                    _ = ctx.enable_jobserver
            mock_load.assert_called_once_with(ctx.source_dir)

    def test_args_json_data_cached_across_properties(self) -> None:
        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
        parsed_args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "ninja"]
        )
        self.mock_read_json.reset_mock()
        self.mock_read_json.return_value = {
            "enable_python_forkserver": True,
            "enable_jobserver": True,
        }
        with mock.patch.object(main_build, "exists", return_value=True):
            ctx = main_build.FuchsiaBuildContext.from_args(parsed_args, environ)
            self.mock_read_json.assert_not_called()
            self.assertTrue(ctx.python_forkserver_enabled)
            self.assertTrue(ctx.enable_jobserver)
        self.mock_read_json.assert_called_once_with(ctx.args_json)

    def test_log_dir_argument_parsing(self) -> None:
        environ = {"FUCHSIA_DIR": "/tmp/fuchsia"}
        full_args = [
            "--build-dir",
            "out/default",
            "--log-dir",
            "/my/custom/logdir",
            "ninja",
        ]
        parsed_args = main_build._MAIN_ARG_PARSER.parse_args(full_args)
        ctx = main_build.FuchsiaBuildContext.from_args(parsed_args, environ)
        self.assertEqual(ctx.config.log_dir, pathlib.Path("/my/custom/logdir"))

    def test_resolve_source_dir_from_env(self) -> None:
        """Verifies resolve_source_dir returns absolute path from environment variable."""
        env = {"FUCHSIA_DIR": "/custom/fuchsia/path"}
        resolved = main_build.resolve_source_dir(env)
        self.assertEqual(
            resolved, pathlib.Path("/custom/fuchsia/path").resolve()
        )

    @mock.patch.object(main_build, "find_fuchsia_dir")
    def test_resolve_source_dir_from_find_fuchsia_dir(
        self, mock_find: mock.Mock
    ) -> None:
        """Verifies resolve_source_dir calls find_fuchsia_dir when environment is empty."""
        mock_find.return_value = pathlib.Path("/found/fuchsia")
        resolved = main_build.resolve_source_dir({})
        self.assertEqual(resolved, pathlib.Path("/found/fuchsia"))
        mock_find.assert_called_once()

    @mock.patch.object(
        main_build, "find_fuchsia_dir", side_effect=ValueError("Not found")
    )
    def test_resolve_source_dir_fallback(self, mock_find: mock.Mock) -> None:
        """Verifies resolve_source_dir falls back to relative path if find_fuchsia_dir raises ValueError."""
        resolved = main_build.resolve_source_dir({})
        expected = main_build._SCRIPT.resolve().parent.parent.parent
        self.assertEqual(resolved, expected)

    def test_authenticated_user_from_env(self) -> None:
        """Verifies that authenticated_user resolves from USER in env."""
        context = self.create_context()
        context.env = {"USER": "custom-user"}
        self.assertEqual(context.authenticated_user, "custom-user")

    def test_authenticated_user_from_getpass(self) -> None:
        """Verifies that authenticated_user falls back to getpass.getuser() when USER is absent."""
        context = self.create_context()
        context.env = {}
        with mock.patch.object(getpass, "getuser", return_value="login-user"):
            self.assertEqual(context.authenticated_user, "login-user")

    def test_authenticated_user_missing_raises_error(self) -> None:
        """Verifies that authenticated_user raises BuildConfigurationError when USER cannot be resolved and auth_type is user-based."""
        context = self.create_context()
        context.env = {}
        for auth_mode in (auth_env.AuthType.LOAS, auth_env.AuthType.OAUTH):
            with self.subTest(auth_mode=auth_mode):
                with mock.patch.object(
                    getpass, "getuser", side_effect=Exception()
                ):
                    with mock.patch.object(
                        main_build.FuchsiaBuildContext,
                        "rbe_auth_type",
                        new_callable=mock.PropertyMock,
                        return_value=auth_mode,
                    ):
                        with self.assertRaises(
                            main_build.BuildConfigurationError
                        ):
                            _ = context.authenticated_user

    def test_authenticated_user_missing_defaults_to_builder(self) -> None:
        """Verifies that authenticated_user defaults to 'builder' when USER cannot be resolved and auth_type is not loas."""
        context = self.create_context()
        context.env = {}
        with mock.patch.object(getpass, "getuser", side_effect=Exception()):
            with mock.patch.object(
                main_build.FuchsiaBuildContext,
                "rbe_auth_type",
                new_callable=mock.PropertyMock,
                return_value=auth_env.AuthType.NONE,
            ):
                self.assertEqual(context.authenticated_user, "builder")

    @mock.patch.object(
        pathlib.Path, "home", return_value=pathlib.Path("/mock/home")
    )
    def test_auth_env_needs_auth_false(self, mock_home: mock.Mock) -> None:
        """Verifies that auth_env sets service auth types to none when needs_auth is False."""
        context = self.create_context(resultstore="none")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=False,
        ):
            env = context.auth_env
            self.assertEqual(
                auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
            )
            self.assertEqual(auth_env.rs_auth_type(env), auth_env.AuthType.NONE)
            self.assertEqual(env["USER"], "fake-user")

    @mock.patch.object(
        pathlib.Path, "home", return_value=pathlib.Path("/mock/home")
    )
    def test_auth_env_machine_auth_omits_google_application_credentials(
        self, mock_home: mock.Mock
    ) -> None:
        """Verifies auth_env omits GOOGLE_APPLICATION_CREDENTIALS fallback under machine auth mode."""
        context = self.create_context(auth_mode="machine", resultstore="all")
        context.env = {}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(getpass, "getuser", side_effect=Exception()):
            env = context.auth_env
            self.assertEqual(
                auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
            )
            self.assertEqual(
                auth_env.rs_auth_type(env), auth_env.AuthType.MACHINE
            )
            self.assertEqual(env["USER"], "builder")
            self.assertIsNone(auth_env.credentials_file(env))

    def test_auth_env_gce_metadata_host_propagation(self) -> None:
        """Verifies that GCE_METADATA_HOST is translated into G_CLOUD_METADATA_HOST and GCLOUD_METADATA_HOST."""
        context = self.create_context(resultstore="all")
        host_addr = "127.0.0.1:8080"
        context.env = {"GCE_METADATA_HOST": host_addr, "USER": "test-user"}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ):
            env = context.auth_env
            self.assertEqual(env["GCE_METADATA_HOST"], host_addr)
            self.assertEqual(env["G_CLOUD_METADATA_HOST"], host_addr)
            self.assertEqual(env["GCLOUD_METADATA_HOST"], host_addr)

    def test_get_build_env_proxy_socket_propagation(self) -> None:
        """Verifies that remote_proxy_socket, resultstore_proxy_socket, and bes_proxy_socket propagate correct environment variables."""
        rbe_socket = pathlib.Path("/tmp/rbe.sock")
        rsproxy_socket = pathlib.Path("/tmp/rsclient.sock")
        bes_socket = pathlib.Path("/tmp/bes.sock")
        context = self.create_context(
            remote_proxy_socket=rbe_socket,
            resultstore_proxy_socket=rsproxy_socket,
            bes_proxy_socket=bes_socket,
        )
        invocation = main_build.BuildInvocation(context)
        with self.mock_invocation_context():
            env = invocation.get_build_env()
            self.assertEqual(env["RBE_service"], f"unix://{rbe_socket}")
            self.assertEqual(env["RS_cas_service"], f"unix://{rbe_socket}")
            self.assertEqual(env["RS_rs_service"], f"unix://{rsproxy_socket}")
            self.assertEqual(
                env[bazel_inv.ENV_BAZEL_RBE_SOCKET], str(rbe_socket)
            )
            self.assertEqual(
                env[bazel_inv.ENV_BAZEL_BES_SOCKET],
                str(bes_socket),
            )

    @mock.patch.object(
        pathlib.Path, "home", return_value=pathlib.Path("/mock/home")
    )
    def test_auth_env_oauth_forwards_user_and_creds(
        self, mock_home: mock.Mock
    ) -> None:
        """Verifies auth_env when needs_auth is True and auth_type is oauth."""
        expected_creds = pathlib.Path("/mock/home") / gcloud.ADC_SUBPATH
        self.mock_resolve_creds.return_value = expected_creds
        context = self.create_context(resultstore="all")
        context.env = {"USER": "custom-user"}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            main_build.FuchsiaBuildContext,
            "_detected_auth_type",
            new_callable=mock.PropertyMock,
            return_value=auth_env.AuthType.OAUTH,
        ):
            env = context.auth_env
            self.assertEqual(
                auth_env.rs_auth_type(env), auth_env.AuthType.OAUTH
            )
            self.assertEqual(
                auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
            )
            self.assertEqual(env["USER"], "custom-user")
            self.assertEqual(auth_env.credentials_file(env), expected_creds)

    def test_auth_env_loas_omits_default_adc(self) -> None:
        """Verifies auth_env omits GOOGLE_APPLICATION_CREDENTIALS when resolve_credentials_file returns None."""
        self.mock_resolve_creds.return_value = None
        context = self.create_context(resultstore="all")
        context.env = {
            "USER": "corp-user",
            "GOOGLE_APPLICATION_CREDENTIALS": "/stale/adc.json",
        }
        with (
            mock.patch.object(
                main_build.FuchsiaBuildContext,
                "needs_auth",
                new_callable=mock.PropertyMock,
                return_value=True,
            ),
            mock.patch.object(
                main_build.FuchsiaBuildContext,
                "_detected_auth_type",
                new_callable=mock.PropertyMock,
                return_value=auth_env.AuthType.LOAS,
            ),
        ):
            env = context.auth_env
            self.assertEqual(auth_env.rs_auth_type(env), auth_env.AuthType.LOAS)
            self.assertEqual(env["USER"], "corp-user")
            self.assertIsNone(auth_env.credentials_file(env))

    @mock.patch.object(
        pathlib.Path, "home", return_value=pathlib.Path("/mock/home")
    )
    def test_auth_env_machine_defaults_to_builder(
        self, mock_home: mock.Mock
    ) -> None:
        """Verifies auth_env defaults USER to builder when auth_type is machine and USER is absent."""
        context = self.create_context(resultstore="all")
        context.env = {}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            main_build.FuchsiaBuildContext,
            "_detected_auth_type",
            new_callable=mock.PropertyMock,
            return_value=auth_env.AuthType.MACHINE,
        ), mock.patch.object(
            getpass, "getuser", side_effect=Exception()
        ):
            env = context.auth_env
            self.assertEqual(
                auth_env.rs_auth_type(env), auth_env.AuthType.MACHINE
            )
            self.assertEqual(
                auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
            )
            self.assertEqual(env["USER"], "builder")

    @mock.patch.object(
        pathlib.Path, "home", return_value=pathlib.Path("/mock/home")
    )
    def test_auth_env_forwards_explicit_user(
        self, mock_home: mock.Mock
    ) -> None:
        """Verifies auth_env forwards USER when USER is explicitly set."""
        expected_creds = pathlib.Path("/mock/home") / gcloud.ADC_SUBPATH
        self.mock_resolve_creds.return_value = expected_creds
        context = self.create_context(resultstore="all")
        context.env = {"USER": "custom-bot"}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(getpass, "getuser", side_effect=Exception()):
            env = context.auth_env
            self.assertEqual(
                auth_env.rs_auth_type(env), auth_env.AuthType.OAUTH
            )
            self.assertEqual(
                auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
            )
            self.assertEqual(env["USER"], "custom-bot")
            self.assertEqual(auth_env.credentials_file(env), expected_creds)

    def test_auth_env_home_raises_runtime_error(self) -> None:
        """Verifies that auth_env handles Path.home() raising RuntimeError safely by omitting credentials."""
        self.resolve_creds_patcher.stop()
        try:
            context = self.create_context(resultstore="all")
            context.env = {"USER": "test-user"}
            with (
                mock.patch.object(
                    main_build.FuchsiaBuildContext,
                    "needs_auth",
                    new_callable=mock.PropertyMock,
                    return_value=True,
                ),
                mock.patch.object(
                    pathlib.Path,
                    "home",
                    side_effect=RuntimeError("Cannot find home"),
                ),
            ):
                env = context.auth_env
                self.assertEqual(
                    auth_env.rs_auth_type(env), auth_env.AuthType.OAUTH
                )
                self.assertEqual(
                    auth_env.rbe_auth_type(env), auth_env.AuthType.NONE
                )
                self.assertEqual(env["USER"], "test-user")
                self.assertIsNone(auth_env.credentials_file(env))
        finally:
            self.mock_resolve_creds = self.resolve_creds_patcher.start()

    @mock.patch.object(
        auth_env, "cached_auth_type", autospec=True, return_value=None
    )
    def test_auth_env_isolates_google_application_credentials(
        self, _mock_cached_auth: mock.Mock
    ) -> None:
        """Verifies that auth_env isolates the ADC by generating a local copy in the out directory."""
        import tempfile

        self.resolve_creds_patcher.stop()
        try:
            with tempfile.TemporaryDirectory() as temp_dir:
                temp_path = pathlib.Path(temp_dir)
                out_dir = temp_path / "out"
                out_dir.mkdir()

                # Create a mock global ADC file
                adc_src = temp_path / "global_adc.json"
                adc_src.write_text(
                    json.dumps(
                        {
                            "client_id": "foo",
                            "type": "authorized_user",
                            "quota_project_id": "old-project",
                        }
                    )
                )

                workspace_root = (
                    pathlib.Path(__file__).resolve().parent.parent.parent
                )
                context = self.create_context(
                    out_dir=out_dir,
                    source_dir=workspace_root,
                    rbe=True,
                    resultstore="all",
                )
                context.env = {"GOOGLE_APPLICATION_CREDENTIALS": str(adc_src)}

                with mock.patch.object(
                    main_build.FuchsiaBuildContext,
                    "needs_auth",
                    new_callable=mock.PropertyMock,
                    return_value=True,
                ), mock.patch.object(
                    getpass, "getuser", return_value="custom-user"
                ), mock.patch.object(
                    main_build.FuchsiaBuildContext,
                    "rbe_instance",
                    new_callable=mock.PropertyMock,
                    return_value="projects/fake-project/instances/default",
                ), mock.patch.object(
                    main_build.FuchsiaBuildContext,
                    "resultstore_instance",
                    new_callable=mock.PropertyMock,
                    return_value="projects/fake-project/instances/default",
                ):
                    env = context.auth_env

                    local_adc_path = (
                        out_dir / "application_default_credentials.json"
                    )
                    self.assertEqual(
                        auth_env.credentials_file(env),
                        local_adc_path,
                    )
                    self.assertTrue(local_adc_path.is_file())

                    # Check contents of the isolated copy
                    data = json.loads(local_adc_path.read_text())
                    self.assertEqual(data["client_id"], "foo")
                    self.assertEqual(data["type"], "authorized_user")
                    self.assertEqual(data["quota_project_id"], "fake-project")
        finally:
            self.mock_resolve_creds = self.resolve_creds_patcher.start()

    def test_rbe_quota_project_empty_when_rbe_disabled(self) -> None:
        """Verifies that rbe_quota_project is empty when RBE is disabled."""
        context = self.create_context(rbe=False)
        self.assertIsNone(context.rbe_instance)
        self.assertEqual(context.rbe_quota_project, "")

    def test_rbe_quota_project_reads_rbe_profile(self) -> None:
        """Verifies that rbe_instance and rbe_quota_project read from RbeProfile."""
        self.mock_rbe_load.return_value = rbe_profile.fake(
            rbe_instance="projects/custom-rbe-project/instances/default"
        )
        context = self.create_context(rbe=True)
        self.assertEqual(
            context.rbe_instance,
            "projects/custom-rbe-project/instances/default",
        )
        self.assertEqual(context.rbe_quota_project, "custom-rbe-project")

        # Non-GCP instance names have no GCP quota project.
        self.mock_rbe_load.return_value = rbe_profile.fake(
            rbe_instance="main", auth_type="none"
        )
        non_gcp_context = self.create_context(rbe=True)
        self.assertEqual(non_gcp_context.rbe_instance, "main")
        self.assertEqual(non_gcp_context.rbe_quota_project, "")

    def test_resultstore_and_cas_instances_read_rs_profile(self) -> None:
        """Verifies that resultstore/cas instances and quota project read from RsProfile."""
        disabled_ctx = self.create_context(resultstore="none")
        self.assertIsNone(disabled_ctx.resultstore_instance)
        self.assertIsNone(disabled_ctx.cas_instance)
        self.assertEqual(disabled_ctx.resultstore_quota_project, "")

        self.mock_rs_load.return_value = rs_profile.fake(
            rs_instance="projects/custom-rs-project/instances/default",
            cas_instance="projects/custom-cas-project/instances/default",
        )
        context = self.create_context(resultstore="all")
        self.assertEqual(
            context.resultstore_instance,
            "projects/custom-rs-project/instances/default",
        )
        self.assertEqual(
            context.cas_instance,
            "projects/custom-cas-project/instances/default",
        )
        self.assertEqual(context.resultstore_quota_project, "custom-rs-project")

    def test_rbe_quota_project_prioritizes_cli_override(self) -> None:
        """Verifies that rbe_quota_project prioritizes the CLI config override over profiles."""
        context = self.create_context(
            rbe_instance="projects/flag-rbe-project/instances/default"
        )
        self.assertEqual(context.rbe_quota_project, "flag-rbe-project")

    def test_resultstore_quota_project_prioritizes_cli_override(self) -> None:
        """Verifies that resultstore_quota_project prioritizes the CLI config override over profiles."""
        context = self.create_context(
            resultstore_instance="projects/flag-rs-project/instances/default",
            cas_instance="projects/flag-cas-project/instances/default",
        )
        self.assertEqual(context.resultstore_quota_project, "flag-rs-project")
        self.assertEqual(
            context.cas_instance, "projects/flag-cas-project/instances/default"
        )

    def test_auth_type_explicit_none(self) -> None:
        """Verifies that auth_mode 'none' resolves to AuthType.NONE for _detected_auth_type."""
        context = self.create_context(auth_mode="none")
        self.assertEqual(context._detected_auth_type, auth_env.AuthType.NONE)

    def test_auth_type_needs_auth_false(self) -> None:
        """Verifies that if needs_auth is False, _detected_auth_type is always AuthType.NONE."""
        context = self.create_context(auth_mode="machine", resultstore="none")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=False,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.NONE
            )

    def test_auth_type_explicit_machine(self) -> None:
        """Verifies that explicit 'machine' auth_mode resolves to AuthType.MACHINE for _detected_auth_type."""
        context = self.create_context(auth_mode="machine", resultstore="all")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.MACHINE
            )

    def test_auth_type_explicit_user(self) -> None:
        """Verifies that explicit 'user' auth_mode resolves through host detection."""
        context = self.create_context(auth_mode="user", resultstore="all")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.OAUTH,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.OAUTH
            )

    def test_auth_type_auto_on_bot(self) -> None:
        """Verifies that 'auto' auth_mode on a bot resolves to AuthType.MACHINE for _detected_auth_type."""
        context = self.create_context(auth_mode="auto", resultstore="all")
        context.env = {"BUILDBUCKET_ID": "123"}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.MACHINE,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.MACHINE
            )

    def test_auth_type_auto_on_workstation(self) -> None:
        """Verifies that 'auto' auth_mode on a workstation resolves through host detection."""
        context = self.create_context(auth_mode="auto", resultstore="all")
        context.env = {}
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "needs_auth",
            new_callable=mock.PropertyMock,
            return_value=True,
        ), mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.LOAS,
        ):
            self.assertEqual(
                context._detected_auth_type, auth_env.AuthType.LOAS
            )

    def test_auth_type_uses_cached_build_auth_config(self) -> None:
        """Verifies that .fx/config/build-auth avoids host auth detection."""
        import tempfile

        with tempfile.TemporaryDirectory() as temp_dir:
            source_dir = pathlib.Path(temp_dir)
            auth_cfg = source_dir / ".fx/config/build-auth"
            auth_cfg.parent.mkdir(parents=True)
            auth_cfg.write_text("auth_type=loas\n")

            context = self.create_context(
                source_dir=source_dir, auth_mode="auto", resultstore="all"
            )
            with mock.patch.object(
                main_build.FuchsiaBuildContext,
                "needs_auth",
                new_callable=mock.PropertyMock,
                return_value=True,
            ), mock.patch.object(
                select_auth_method,
                "select_auth_method",
            ) as mock_select:
                self.assertEqual(
                    context._detected_auth_type, auth_env.AuthType.LOAS
                )
                mock_select.assert_not_called()

    def test_auth_type_invalid_cached_value_raises(self) -> None:
        """Verifies that an unknown cached auth type fails the build configuration."""
        import tempfile

        with tempfile.TemporaryDirectory() as temp_dir:
            source_dir = pathlib.Path(temp_dir)
            auth_cfg = source_dir / ".fx/config/build-auth"
            auth_cfg.parent.mkdir(parents=True)
            auth_cfg.write_text("auth_type=bogus\n")

            context = self.create_context(
                source_dir=source_dir, auth_mode="auto", resultstore="all"
            )
            with mock.patch.object(
                main_build.FuchsiaBuildContext,
                "needs_auth",
                new_callable=mock.PropertyMock,
                return_value=True,
            ):
                with self.assertRaisesRegex(
                    main_build.BuildConfigurationError, "bogus"
                ):
                    _ = context._detected_auth_type


class BuildInvocationTest(MainBuildTestBase):
    def test_init_caching(self) -> None:
        context = self.create_context()
        with self.mock_invocation_context("uuid-123", "ts-456") as (
            mock_mkdir,
            mock_write,
        ):
            invocation = main_build.BuildInvocation(context)
            self.assertEqual(invocation.build_uuid, "uuid-123")
            self.assertEqual(invocation.timestamp, "ts-456")
            log_dir = pathlib.Path(
                "/tmp/out/_build_logs/default/build.ts-456.uuid-123"
            )
            self.assertEqual(str(invocation.log_dir), str(log_dir))

            expected_mkdir_calls = [
                mock.call(pathlib.Path("/tmp/out/_build_logs/default")),
                mock.call(log_dir),
            ]
            mock_mkdir.assert_has_calls(expected_mkdir_calls)
            mock_write.assert_called_once_with(
                log_dir / "invocation_id", "uuid-123\n"
            )

    def test_custom_log_dir(self) -> None:
        custom_path = pathlib.Path("/my/custom/logdir")
        context = self.create_context(log_dir=custom_path)
        with self.mock_invocation_context("uuid-123", "ts-456") as (
            mock_mkdir,
            mock_write,
        ):
            with mock.patch.object(
                pathlib.Path, "resolve", return_value=custom_path
            ):
                invocation = main_build.BuildInvocation(context)
                self.assertEqual(invocation.build_uuid, "uuid-123")
                self.assertEqual(invocation.timestamp, "ts-456")
                self.assertEqual(invocation.log_dir, custom_path)

                mock_mkdir.assert_called_once_with(custom_path)
                mock_write.assert_called_once_with(
                    custom_path / main_build.INVOCATION_ID_FILE, "uuid-123\n"
                )

    def test_timeout_command_prefix(self) -> None:
        """Verifies construction of the timeout command prefix."""
        context = self.create_context()
        context.config.timeout = "45m"
        context.config.verbose = True
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            prefix = list(invocation.timeout_command_prefix())
            self.assertEqual(prefix[0], sys.executable)
            self.assertEqual(prefix[1], str(context.build_timeout_script))
            self.assertIn("--timeout", prefix)
            self.assertEqual(prefix[prefix.index("--timeout") + 1], "45m")
            self.assertIn("--log-dir", prefix)
            self.assertEqual(
                prefix[prefix.index("--log-dir") + 1],
                str(invocation.timeout_log_dir),
            )
            self.assertIn("--verbose", prefix)
            excluded = [
                prefix[i + 1]
                for i, token in enumerate(prefix)
                if token == "--exclude-process-from-summary"
            ]
            self.assertEqual(
                set(excluded), main_build.DEFAULT_TIMEOUT_EXCLUDED_PROCESSES
            )
            self.assertIn("py_forkserver", excluded)
            self.assertEqual(prefix[-1], "--")

    def test_timeout_command_prefix_empty_when_no_timeout(self) -> None:
        """Verifies timeout_command_prefix yields nothing when timeout is not configured."""
        context = self.create_context()
        context.config.timeout = None
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            self.assertEqual(list(invocation.timeout_command_prefix()), [])

    def test_timeout_command_prefix_tui(self) -> None:
        """Verifies --no-separate-pgrp is passed when tui is enabled."""
        context = self.create_context()
        context.config.timeout = "45m"
        context.config.tui = True
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            prefix = list(invocation.timeout_command_prefix())
            self.assertIn("--no-separate-pgrp", prefix)

    def test_timeout_command_prefix_grace_period(self) -> None:
        """Verifies --grace-period is forwarded when timeout_grace_period is set."""
        context = self.create_context()
        context.config.timeout = "45m"
        context.config.timeout_grace_period = "60s"
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            prefix = list(invocation.timeout_command_prefix())
            self.assertIn("--grace-period", prefix)
            idx = prefix.index("--grace-period")
            self.assertEqual(prefix[idx + 1], "60s")

    def test_get_build_env(self) -> None:
        context = self.create_context()
        context.env = {"TERM": "xterm", "USER": "fuchsia-user", "EXTRA": "val"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env[main_build._ENV_FX_BUILD_UUID], "uuid-123")
            self.assertEqual(env["TERM"], "xterm")
            self.assertEqual(env["USER"], "fuchsia-user")
            self.assertNotIn("EXTRA", env)
            self.assertEqual(env["NINJA_STATUS"], "[%f/%t][%p/%w](%r) ")

    def test_get_build_env_forward_buildbucket(self) -> None:
        context = self.create_context()
        context.env = {
            "USER": "fuchsia-user",
            "BUILDBUCKET_ID": "8670925737098591985",
            "BUILDBUCKET_BUILDER": "fuchsia-builder",
            "SWARMING_TASK_ID": "616a9bc24f0",
        }
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env["BUILDBUCKET_ID"], "8670925737098591985")
            self.assertEqual(env["BUILDBUCKET_BUILDER"], "fuchsia-builder")
            self.assertEqual(env["SWARMING_TASK_ID"], "616a9bc24f0")

    def test_get_build_env_forward_rs_variables(self) -> None:
        context = self.create_context(
            rbe=True,
            resultstore="all",
            resultstore_instance="projects/fuchsia-infra/instances/default_instance",
            cas_instance="projects/fuchsia-infra/instances/default_instance",
            rbe_instance="projects/fuchsia-infra/instances/default_instance",
        )
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(
                env["RS_rs_instance"],
                "projects/fuchsia-infra/instances/default_instance",
            )
            self.assertEqual(
                env["RS_cas_instance"],
                "projects/fuchsia-infra/instances/default_instance",
            )
            self.assertEqual(
                env["RBE_instance"],
                "projects/fuchsia-infra/instances/default_instance",
            )

    def test_get_build_env_contains_active_profile_defaults(self) -> None:
        context = self.create_context(rbe=True, resultstore="all")
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(
                env["RBE_instance"],
                "projects/fake-rbe-instance/instances/default",
            )
            self.assertEqual(
                env["RS_rs_instance"],
                "projects/fake-rs-instance/instances/default",
            )
            self.assertEqual(
                env["RS_cas_instance"],
                "projects/fake-cas-instance/instances/default",
            )

    def test_build_service_env_profile_defaults(self) -> None:
        context = self.create_context(rbe=True, resultstore="all")
        env = context.build_service_env
        self.assertEqual(
            env["RBE_instance"], "projects/fake-rbe-instance/instances/default"
        )
        self.assertEqual(
            env["RBE_service"], "remotebuildexecution.googleapis.com:443"
        )
        self.assertEqual(
            env["FX_BUILD_INTERNAL_RBE_SERVICE"],
            "grpcs://remotebuildexecution.googleapis.com:443",
        )
        self.assertEqual(
            env["RS_rs_instance"], "projects/fake-rs-instance/instances/default"
        )
        self.assertEqual(
            env["RS_cas_instance"],
            "projects/fake-cas-instance/instances/default",
        )
        self.assertEqual(
            env["FX_BUILD_INTERNAL_RBE_REMOTE_EXEC_ROOT"], "/fake/exec/root"
        )
        self.assertEqual(
            env["FX_BUILD_INTERNAL_RBE_WORKER_POOLS"],
            '{"default": "Pool=fake-default-pool", "large": "Pool=fake-large-pool"}',
        )
        self.assertNotIn("RBE_tls_ca_cert", env)

        self.mock_rbe_load.return_value = rbe_profile.fake(
            tls_ca_cert="certs/ca.pem"
        )
        self.mock_rs_load.return_value = rs_profile.fake(
            tls_ca_cert="certs/rs-ca.pem"
        )
        tls_context = self.create_context(
            source_dir=pathlib.Path("/fake/src"), rbe=True, resultstore="all"
        )
        self.assertEqual(
            tls_context.build_service_env["RBE_tls_ca_cert"],
            "/fake/src/certs/ca.pem",
        )
        self.assertEqual(
            tls_context.build_service_env["RS_tls_ca_cert"],
            "/fake/src/certs/rs-ca.pem",
        )

    def test_configured_env_rbe_profile_matches_caller(self) -> None:
        # Bazel commands that don't run through main_build.py see the
        # caller's value, so builds must see exactly the same one, or
        # @fuchsia_build_config re-runs between them.
        caller_envs: tuple[dict[str, str], ...] = (
            {},
            {"FX_BUILD_RBE_PROFILE": ""},
            {"FX_BUILD_RBE_PROFILE": "user-profile"},
        )
        for rbe in (True, False):
            for caller_env in caller_envs:
                with self.subTest(rbe=rbe, caller_env=caller_env):
                    env = self.create_context(
                        env=caller_env, rbe=rbe
                    ).configured_env
                    self.assertEqual(
                        env.get("FX_BUILD_RBE_PROFILE"),
                        caller_env.get("FX_BUILD_RBE_PROFILE"),
                    )

    def test_configured_env_rs_profile_matches_caller(self) -> None:
        caller_envs: tuple[dict[str, str], ...] = (
            {},
            {"FX_BUILD_RS_PROFILE": ""},
            {"FX_BUILD_RS_PROFILE": "user-rs-profile"},
        )
        for resultstore in ("all", "none"):
            for caller_env in caller_envs:
                with self.subTest(
                    resultstore=resultstore, caller_env=caller_env
                ):
                    env = self.create_context(
                        env=caller_env, resultstore=resultstore
                    ).configured_env
                    self.assertEqual(
                        env.get("FX_BUILD_RS_PROFILE"),
                        caller_env.get("FX_BUILD_RS_PROFILE"),
                    )

    def test_build_service_env_custom_overrides(self) -> None:
        self.mock_rbe_load.return_value = rbe_profile.fake(
            rbe_instance="projects/custom-rbe/instances/default",
            cas_service="grpcs://my-cas.example.com:8981",
        )
        context = self.create_context(
            rbe=True,
            resultstore="all",
            resultstore_instance="projects/custom-rs/instances/default",
            cas_instance="projects/custom-cas/instances/default",
            rbe_instance="projects/custom-rbe/instances/default",
            remote_proxy_socket="/tmp/rbe.sock",
            resultstore_proxy_socket="/tmp/rs.sock",
        )
        env = context.build_service_env
        self.assertEqual(
            env["RS_rs_instance"], "projects/custom-rs/instances/default"
        )
        self.assertEqual(
            env["RS_cas_instance"], "projects/custom-cas/instances/default"
        )
        self.assertEqual(
            env["RBE_instance"], "projects/custom-rbe/instances/default"
        )
        self.assertEqual(env["RBE_service"], "unix:///tmp/rbe.sock")
        self.assertNotIn("RBE_cas_service", env)
        self.assertEqual(
            env["FX_BUILD_INTERNAL_RBE_SERVICE"],
            "grpcs://remotebuildexecution.googleapis.com:443",
        )
        self.assertEqual(env["RS_cas_service"], "unix:///tmp/rbe.sock")
        self.assertEqual(env["RS_rs_service"], "unix:///tmp/rs.sock")

    def test_get_build_env_no_forward_rs_variables_from_env(self) -> None:
        context = self.create_context()
        context.env = {
            "USER": "fuchsia-user",
            "RS_rs_instance": "projects/fuchsia-infra/instances/default_instance",
            "RS_cas_instance": "projects/fuchsia-infra/instances/default_instance",
        }
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertNotIn("RS_rs_instance", env)
            self.assertNotIn("RS_cas_instance", env)

    def test_get_build_env_homeless_fallback(self) -> None:
        context = self.create_context()
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context() as (mock_mkdir, mock_write):
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env["HOME"], str(invocation.temp_home))
            mock_mkdir.assert_any_call(invocation.temp_home)

    def test_get_build_env_home_preserved_without_creating_temp_home(
        self,
    ) -> None:
        context = self.create_context()
        context.env = {"USER": "fuchsia-user", "HOME": "/my/custom/home"}
        with self.mock_invocation_context() as (mock_mkdir, mock_write):
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env["HOME"], "/my/custom/home")
            expected_temp_home = invocation.log_dir / ".home"
            # Verify that the expected temporary home was never created on disk
            for call in mock_mkdir.call_args_list:
                self.assertNotEqual(call[0][0], expected_temp_home)

    def test_get_build_env_no_status(self) -> None:
        context = self.create_context(status=False)
        context.env = {"TERM": "xterm"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env["TERM"], "dumb")
            self.assertEqual(env["NINJA_STATUS"], "[%f/%t] ")

    def test_get_build_env_resultstore(self) -> None:
        # 1. Test resultstore="none" (default bypass)
        context = self.create_context(resultstore="none")
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env[rs_profile.ENV_RESULTSTORE_NINJA], "0")
            self.assertEqual(env[bazel_inv.ENV_RESULTSTORE_BAZEL], "0")

        # 2. Test resultstore="ninja" (only Ninja)
        context = self.create_context(resultstore="ninja")
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env[rs_profile.ENV_RESULTSTORE_NINJA], "1")
            self.assertEqual(env[bazel_inv.ENV_RESULTSTORE_BAZEL], "0")

        # 3. Test resultstore="bazel" (only Bazel, local dev with unrestricted LOAS)
        context = self.create_context(resultstore="bazel")
        context.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            with mock.patch.object(
                main_build.FuchsiaBuildContext,
                "_detected_auth_type",
                new_callable=mock.PropertyMock,
                return_value=auth_env.AuthType.LOAS,
            ):
                invocation = main_build.BuildInvocation(context)
                env = invocation.get_build_env()
                self.assertEqual(env[rs_profile.ENV_RESULTSTORE_NINJA], "0")
                self.assertEqual(
                    env[bazel_inv.ENV_RESULTSTORE_BAZEL], "resultstore"
                )

        # 4. Test resultstore="bazel" (only Bazel, infra with BUILDBUCKET_ID)
        context = self.create_context(resultstore="bazel")
        context.env = {"USER": "fuchsia-user", "BUILDBUCKET_ID": "12345"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env[rs_profile.ENV_RESULTSTORE_NINJA], "0")
            self.assertEqual(
                env[bazel_inv.ENV_RESULTSTORE_BAZEL], "resultstore_infra"
            )

        # 5. Test resultstore="all" (both tools)
        context = self.create_context(resultstore="all")
        context.env = {"USER": "fuchsia-user", "BUILDBUCKET_ID": "12345"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            env = invocation.get_build_env()
            self.assertEqual(env[rs_profile.ENV_RESULTSTORE_NINJA], "1")
            self.assertEqual(
                env[bazel_inv.ENV_RESULTSTORE_BAZEL], "resultstore_infra"
            )

    def test_get_build_env_rbe_casfs(self) -> None:
        context_disabled = self.create_context(rbe_casfs=False)
        context_disabled.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context_disabled)
            env = invocation.get_build_env()
            self.assertEqual(env[casfs.ENV_CASFS_VIRTUALIZE], "0")

        context_enabled = self.create_context(rbe_casfs=True)
        context_enabled.env = {"USER": "fuchsia-user"}
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context_enabled)
            env = invocation.get_build_env()
            self.assertEqual(env[casfs.ENV_CASFS_VIRTUALIZE], "1")

    def test_get_build_env_proxy_socket_propagation(self) -> None:
        """Verifies that remote_proxy_socket, resultstore_proxy_socket, and bes_proxy_socket propagate correct environment variables."""
        rbe_socket = pathlib.Path("/tmp/rbe.sock")
        rsproxy_socket = pathlib.Path("/tmp/rsclient.sock")
        bes_socket = pathlib.Path("/tmp/bes.sock")
        context = self.create_context(
            remote_proxy_socket=rbe_socket,
            resultstore_proxy_socket=rsproxy_socket,
            bes_proxy_socket=bes_socket,
        )
        context.env = {"USER": "fuchsia-user"}
        invocation = main_build.BuildInvocation(context)
        with self.mock_invocation_context():
            env = invocation.get_build_env()
            self.assertEqual(env["RBE_service"], f"unix://{rbe_socket}")
            self.assertEqual(env["RS_cas_service"], f"unix://{rbe_socket}")
            self.assertEqual(env["RS_rs_service"], f"unix://{rsproxy_socket}")
            self.assertEqual(
                env[bazel_inv.ENV_BAZEL_RBE_SOCKET], str(rbe_socket)
            )
            self.assertEqual(
                env[bazel_inv.ENV_BAZEL_BES_SOCKET],
                str(bes_socket),
            )

    def test_get_build_env_missing_user_error(self) -> None:
        context = self.create_context(resultstore="all")
        context.env = {}  # No USER
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.FuchsiaBuildContext,
                "needs_auth",
                new_callable=mock.PropertyMock,
                return_value=True,
            ):
                with mock.patch.object(
                    main_build.FuchsiaBuildContext,
                    "_detected_auth_type",
                    new_callable=mock.PropertyMock,
                    return_value=auth_env.AuthType.LOAS,
                ):
                    with mock.patch.object(
                        getpass, "getuser", side_effect=Exception()
                    ):
                        with self.assertRaises(
                            main_build.BuildConfigurationError
                        ) as cm:
                            invocation.get_build_env()
                        self.assertIn(
                            "USER environment variable is not set",
                            str(cm.exception),
                        )

    def test_configured_env_does_not_contain_ephemeral_state(self) -> None:
        """Verifies that configured_env contains static configuration without ephemeral UUID or log directory."""
        context = self.create_context(resultstore="none")
        context.env = {"USER": "test-user"}
        configured = context.configured_env
        self.assertIn("NINJA_STATUS", configured)
        self.assertIn("PYTHONPATH", configured)
        self.assertEqual(
            auth_env.rbe_auth_type(configured), auth_env.AuthType.NONE
        )
        self.assertEqual(
            auth_env.rs_auth_type(configured), auth_env.AuthType.NONE
        )
        self.assertNotIn(main_build._ENV_FX_BUILD_UUID, configured)
        self.assertNotIn(main_build._ENV_FX_BUILD_LOGDIR, configured)
        self.assertNotIn("HOME", configured)

    def test_configured_env_pythonpath_defaults_to_source_dir(self) -> None:
        """Verifies that PYTHONPATH in configured_env defaults to source_dir when not in env."""
        context = self.create_context()
        context.env = {"USER": "test-user"}
        self.assertEqual(
            context.configured_env["PYTHONPATH"], str(context.source_dir)
        )

    def test_configured_env_pythonpath_honors_explicit_env(self) -> None:
        """Verifies that an explicit PYTHONPATH in env is preserved."""
        context = self.create_context()
        context.env = {
            "USER": "test-user",
            "PYTHONPATH": "/custom/python/path",
        }
        self.assertEqual(
            context.configured_env["PYTHONPATH"], "/custom/python/path"
        )

    def test_configured_env_empty_home_omitted(self) -> None:
        """Verifies that empty string HOME is treated as falsy and omitted from configured_env."""
        context = self.create_context()
        context.env = {"USER": "test-user", "HOME": ""}
        self.assertNotIn("HOME", context.configured_env)

    def test_configured_env_forwards_fx_host_tool_building(self) -> None:
        """Verifies that _HOST_TOOL_BUILDING_ENV is forwarded when present and omitted otherwise."""
        context_absent = self.create_context()
        context_absent.env = {"USER": "test-user"}
        self.assertNotIn(
            main_build._HOST_TOOL_BUILDING_ENV, context_absent.configured_env
        )

        context_present = self.create_context()
        context_present.env = {
            "USER": "test-user",
            main_build._HOST_TOOL_BUILDING_ENV: "my-host-tool",
        }
        self.assertEqual(
            context_present.configured_env[main_build._HOST_TOOL_BUILDING_ENV],
            "my-host-tool",
        )

    def test_configured_env_forwards_java_options(self) -> None:
        """Verifies that _JAVA_OPTIONS is forwarded for bazelrc translation when present."""
        context_absent = self.create_context()
        self.assertNotIn(
            bazel_inv.ENV_JAVA_OPTIONS, context_absent.configured_env
        )

        context_present = self.create_context(
            env={bazel_inv.ENV_JAVA_OPTIONS: "-XX:UseAVX=2"}
        )
        self.assertEqual(
            context_present.configured_env[bazel_inv.ENV_JAVA_OPTIONS],
            "-XX:UseAVX=2",
        )

    def test_configured_env_forwards_luci_auth_vars(self) -> None:
        """Verifies LUCI auth vars are forwarded when present without CIPD_CACHE_DIR."""
        vars_to_check = {
            "LUCI_AUTH_CREDENTIAL_HELPER": "/usr/bin/sso-cred-helper",
            "LUCI_CONTEXT": "/tmp/luci_context.json",
        }
        context_absent = self.create_context(env={})
        for key in vars_to_check:
            self.assertNotIn(key, context_absent.configured_env)

        context_present = self.create_context(
            env={**vars_to_check, "CIPD_CACHE_DIR": "/tmp/cipd_cache"}
        )
        for key, value in vars_to_check.items():
            self.assertEqual(context_present.configured_env[key], value)
        self.assertNotIn("CIPD_CACHE_DIR", context_present.configured_env)

    def test_ephemeral_env_ignores_empty_logdir(self) -> None:
        """Verifies that empty FX_BUILD_LOGDIR is ignored rather than resolving to CWD."""
        context = self.create_context()
        context.env = {
            "USER": "test-user",
            main_build._ENV_FX_BUILD_LOGDIR: "",
        }
        with self.mock_invocation_context("new-uuid", "new-ts"):
            invocation = main_build.BuildInvocation(context)
            ephemeral = invocation.ephemeral_env
            self.assertNotEqual(
                ephemeral[main_build._ENV_FX_BUILD_LOGDIR],
                str(pathlib.Path("").resolve()),
            )
            self.assertIn(
                "_build_logs", ephemeral[main_build._ENV_FX_BUILD_LOGDIR]
            )

    def test_ephemeral_env_generation_and_inheritance(self) -> None:
        """Verifies ephemeral_env generates fresh UUID/logdir or inherits existing parent values."""
        context = self.create_context()
        context.env = {"USER": "test-user"}
        with self.mock_invocation_context("new-uuid", "new-ts"):
            invocation = main_build.BuildInvocation(context)
            ephemeral = invocation.ephemeral_env
            self.assertEqual(
                ephemeral[main_build._ENV_FX_BUILD_UUID], "new-uuid"
            )
            self.assertIn(
                "_build_logs", ephemeral[main_build._ENV_FX_BUILD_LOGDIR]
            )
            self.assertEqual(ephemeral["HOME"], str(invocation.temp_home))

        # Test inheritance when already in environment
        context_inherited = self.create_context()
        context_inherited.env = {
            "USER": "test-user",
            "HOME": "/existing/home",
            main_build._ENV_FX_BUILD_UUID: "parent-uuid-999",
            main_build._ENV_FX_BUILD_LOGDIR: "/tmp/parent_logs",
        }
        invocation_inherited = main_build.BuildInvocation(context_inherited)
        self.assertEqual(
            invocation_inherited.ephemeral_env[main_build._ENV_FX_BUILD_UUID],
            "parent-uuid-999",
        )
        self.assertEqual(
            invocation_inherited.ephemeral_env[main_build._ENV_FX_BUILD_LOGDIR],
            str(pathlib.Path("/tmp/parent_logs").resolve()),
        )
        self.assertNotIn("HOME", invocation_inherited.ephemeral_env)


class EnvSubcommandTest(MainBuildTestBase):
    """Tests for the 'env' subcommand and environment formatting."""

    def test_format_env_export(self) -> None:
        env = {"FOO": "bar", "SPACE": "a b"}
        out = main_build.format_env(env, fmt="export")
        self.assertEqual(out, "export FOO=bar\nexport SPACE='a b'\n")

    def test_format_env_raw(self) -> None:
        env = {"FOO": "bar", "BAZ": "qux"}
        out = main_build.format_env(env, fmt="raw")
        self.assertEqual(out, "BAZ=qux\nFOO=bar\n")

    def test_format_env_json(self) -> None:
        env = {"FOO": "bar"}
        out = main_build.format_env(env, fmt="json")
        self.assertEqual(json.loads(out), {"FOO": "bar"})

    def test_format_env_null(self) -> None:
        env = {"FOO": "bar", "BAZ": "qux"}
        out = main_build.format_env(env, fmt="null")
        self.assertEqual(out, "BAZ=qux\0FOO=bar\0")

    def test_format_env_unknown_format_raises(self) -> None:
        with self.assertRaises(ValueError):
            main_build.format_env({}, fmt="invalid")

    def test_new_env_command_execution_inspection_mode(self) -> None:
        context = self.create_context()
        context.env = {"USER": "test-user"}
        exec_info = main_build.new_env_command_execution(context, [])
        self.assertIsInstance(exec_info, main_build.EnvInspectionExecution)
        self.assertIsNotNone(exec_info.invocation)
        self.assertFalse(exec_info.invocation._create_log_dir)

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            result = exec_info.run()
        self.assertEqual(result.return_code, 0)
        output = buf.getvalue()
        self.assertIn("export NINJA_STATUS=", output)
        self.assertNotIn("FX_BUILD_UUID", output)

    def test_new_env_command_execution_inspection_mode_all(self) -> None:
        context = self.create_context()
        context.env = {"USER": "test-user"}
        exec_info = main_build.new_env_command_execution(context, ["--all"])
        self.assertIsInstance(exec_info, main_build.EnvInspectionExecution)

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            result = exec_info.run()
        self.assertEqual(result.return_code, 0)
        output = buf.getvalue()
        self.assertIn("export NINJA_STATUS=", output)
        self.assertIn("export FX_BUILD_UUID=", output)
        self.assertIn("export FX_BUILD_LOGDIR=", output)

    def test_new_env_command_execution_inspection_mode_json(self) -> None:
        context = self.create_context()
        context.env = {"USER": "test-user"}
        exec_info = main_build.new_env_command_execution(
            context, ["--format=json"]
        )
        self.assertIsInstance(exec_info, main_build.EnvInspectionExecution)

        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            result = exec_info.run()
        self.assertEqual(result.return_code, 0)
        parsed = json.loads(buf.getvalue())
        self.assertIn("NINJA_STATUS", parsed)
        self.assertNotIn(main_build._ENV_FX_BUILD_UUID, parsed)

    def test_new_env_command_execution_run_mode(self) -> None:
        context = self.create_context()
        context.env = {"USER": "test-user"}
        exec_info = main_build.new_env_command_execution(
            context, ["--", "ninja", "-t", "compdb"]
        )
        self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
        self.assertFalse(exec_info.is_build)
        self.assertEqual(exec_info.full_command, ["ninja", "-t", "compdb"])
        self.assertIn(main_build._ENV_FX_BUILD_UUID, exec_info.env)
        self.assertIn(main_build._ENV_FX_BUILD_LOGDIR, exec_info.env)
        self.assertFalse(exec_info.invocation._create_log_dir)

    def test_new_env_command_execution_no_disk_litter(
        self,
    ) -> None:
        """Verifies that env subcommand does not create directories or invocation_id files on disk."""
        context = self.create_context()
        context.env = {"USER": "test-user"}
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            with mock.patch.object(
                main_build, "mkdir"
            ) as mock_mkdir, mock.patch.object(
                main_build, "write_text"
            ) as mock_write:
                exec_info = main_build.new_env_command_execution(context, [])
                exec_info.run()
                mock_mkdir.assert_not_called()
                mock_write.assert_not_called()

                # Even with --all, no disk litter is produced:
                exec_info_all = main_build.new_env_command_execution(
                    context, ["--all"]
                )
                exec_info_all.run()
                mock_mkdir.assert_not_called()
                mock_write.assert_not_called()

                # Execution mode also produces no disk litter:
                exec_info_cmd = main_build.new_env_command_execution(
                    context, ["--", "ninja", "-t", "compdb"]
                )
                mock_mkdir.assert_not_called()
                mock_write.assert_not_called()

    def test_env_subparser_help_passthrough(self) -> None:
        """Verifies that -h and --help pass through to new_env_command_execution."""
        args, unknown = main_build._MAIN_ARG_PARSER.parse_known_args(
            ["--build-dir", "out/default", "env", "--help"]
        )
        self.assertEqual(args.func, main_build.new_env_command_execution)
        self.assertEqual(unknown, ["--help"])


class BuildCommandExecutionTest(MainBuildTestBase):
    @mock.patch.object(main_build, "BuildLock")
    @mock.patch.object(subprocess, "Popen")
    def test_run(self, mock_popen: mock.Mock, mock_lock: mock.Mock) -> None:
        # We still need context and invocation for the execution object
        # Create them manually to avoid TestBase dependency
        config = main_build.FuchsiaBuildConfig(
            rbe=False,
            resultstore="none",
            profile=False,
            tui=False,
            verbose=False,
            dry_run=False,
            auth_mode="auto",
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/out"),
            build_dir=pathlib.Path("/tmp/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        with mock.patch.object(
            main_build.BuildInvocation,
            "build_uuid",
            new_callable=mock.PropertyMock,
            return_value="uuid-123",
        ):
            with mock.patch.object(
                main_build.BuildInvocation,
                "timestamp",
                new_callable=mock.PropertyMock,
                return_value="ts",
            ):
                with mock.patch.object(main_build, "mkdir"):
                    with mock.patch.object(main_build, "write_text"):
                        invocation = main_build.BuildInvocation(context)

        exec_info = main_build.BuildCommandExecution(
            full_command=["cmd", "arg"],
            env={"VAR": "VAL"},
            invocation=invocation,
            cleanup_files=[pathlib.Path("/tmp/cleanup")],
        )

        mock_process = mock.Mock()
        mock_process.pid = 5678
        mock_process.wait.return_value = 0
        mock_popen.return_value = mock_process

        with mock.patch.object(main_build, "exists", return_value=True):
            with mock.patch.object(pathlib.Path, "unlink") as mock_unlink:
                result = exec_info.run()
                self.assertEqual(result.return_code, 0)
                mock_popen.assert_called_once()
                mock_unlink.assert_called_once_with(missing_ok=True)
                mock_lock.assert_called_once_with(
                    invocation.context.build_dir, print_message=False
                )

    @mock.patch.object(main_build, "BuildLock")
    def test_run_dry_run(self, mock_lock: mock.Mock) -> None:
        config = main_build.FuchsiaBuildConfig(
            rbe=False,
            resultstore="none",
            profile=False,
            tui=False,
            verbose=False,
            dry_run=True,
            auth_mode="auto",
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/out"),
            build_dir=pathlib.Path("/tmp/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        with mock.patch.object(
            main_build.BuildInvocation,
            "build_uuid",
            new_callable=mock.PropertyMock,
            return_value="uuid-123",
        ):
            with mock.patch.object(
                main_build.BuildInvocation,
                "timestamp",
                new_callable=mock.PropertyMock,
                return_value="ts",
            ):
                with mock.patch.object(main_build, "mkdir"):
                    with mock.patch.object(main_build, "write_text"):
                        invocation = main_build.BuildInvocation(context)

        exec_info = main_build.BuildCommandExecution(
            full_command=["cmd", "arg"],
            env={"VAR": "VAL"},
            invocation=invocation,
            cleanup_files=[],
        )

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            result = exec_info.run()
        self.assertEqual(result.return_code, 0)
        self.assertEqual(
            out.getvalue().splitlines(),
            ["[main_build.py] Running: VAR=VAL cmd arg", "cmd arg"],
        )
        mock_lock.assert_called_once()

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_run_preflight_actions(self, mock_managed: mock.Mock) -> None:
        context = self.create_context()
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)

        calls: list[str] = []

        def action(
            name: str, status: main_build.PreflightStatus
        ) -> main_build.PreflightAction:
            def _run() -> main_build.PreflightStatus:
                calls.append(name)
                return status

            return _run

        def fake_run() -> int:
            calls.append("build")
            return 0

        mock_managed.return_value.run.side_effect = fake_run

        Status = main_build.PreflightStatus
        for s1, s2, expected_rc, expected_calls in (
            (Status.OK, Status.OK, 0, ["first", "second", "build"]),
            (Status.ERROR, Status.OK, 1, ["first", "second"]),
            (Status.FATAL, Status.OK, 1, ["first"]),
        ):
            calls.clear()
            exec_info = main_build.BuildCommandExecution(
                full_command=["cmd", "arg"],
                env={"VAR": "VAL"},
                invocation=invocation,
                preflight_actions=[action("first", s1), action("second", s2)],
            )
            self.assertEqual(
                exec_info._run_without_locking().return_code, expected_rc
            )
            self.assertEqual(calls, expected_calls)

    def test_run_dry_run_skips_preflight_actions(self) -> None:
        context = self.create_context(dry_run=True)
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)

        action = mock.Mock()
        exec_info = main_build.BuildCommandExecution(
            full_command=["cmd", "arg"],
            env={"VAR": "VAL"},
            invocation=invocation,
            preflight_actions=[action],
        )

        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            result = exec_info._run_without_locking()
        self.assertEqual(result.return_code, 0)
        action.assert_not_called()
        self.assertEqual(
            out.getvalue().splitlines(),
            ["[main_build.py] Running: VAR=VAL cmd arg", "cmd arg"],
        )

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_run_prunes_unreferenced_build_id_files_on_success(
        self, mock_managed: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td)
            context = self.create_context(build_dir=build_dir)
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)

            build_id_dir = build_dir / ".build-id"
            live_src = build_dir / "live_bin.unstripped"
            live_src.write_bytes(b"live")
            live_dst = build_id_dir / "aa" / "1111.debug"
            live_dst.parent.mkdir(parents=True, exist_ok=True)
            os.link(live_src, live_dst)

            stale_dst = build_id_dir / "bb" / "2222.debug"
            stale_dst.parent.mkdir(parents=True, exist_ok=True)
            stale_dst.write_bytes(b"stale")

            mock_managed.return_value.run.return_value = 0
            exec_info = main_build.BuildCommandExecution(
                full_command=["cmd", "arg"],
                env={"VAR": "VAL"},
                invocation=invocation,
                is_build=True,
            )
            self.assertEqual(exec_info._run_without_locking().return_code, 0)
            self.assertTrue(live_dst.is_file())
            self.assertFalse(stale_dst.exists())

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_run_skips_build_id_prune_on_failure_dry_run_or_non_build(
        self, mock_managed: mock.Mock
    ) -> None:
        for dry_run, is_build, rc in (
            (False, True, 1),
            (True, True, 0),
            (False, False, 0),
        ):
            with self.subTest(dry_run=dry_run, is_build=is_build, rc=rc):
                with tempfile.TemporaryDirectory() as td:
                    build_dir = pathlib.Path(td)
                    context = self.create_context(
                        build_dir=build_dir, dry_run=dry_run
                    )
                    with self.mock_invocation_context():
                        invocation = main_build.BuildInvocation(context)

                    stale_dst = build_dir / ".build-id" / "bb" / "2222.debug"
                    stale_dst.parent.mkdir(parents=True, exist_ok=True)
                    stale_dst.write_bytes(b"stale")

                    mock_managed.return_value.run.return_value = rc
                    exec_info = main_build.BuildCommandExecution(
                        full_command=["cmd", "arg"],
                        env={"VAR": "VAL"},
                        invocation=invocation,
                        is_build=is_build,
                    )
                    with contextlib.redirect_stdout(io.StringIO()):
                        self.assertEqual(
                            exec_info._run_without_locking().return_code, rc
                        )
                    self.assertTrue(stale_dst.is_file())

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_run_generates_failure_summary_on_build_failure_and_interrupt(
        self, mock_managed: mock.Mock
    ) -> None:
        for side_effect, expected_rc in (
            ([1], 1),
            (
                [signal_utils.BuildInterruptedError(143, signal.SIGTERM)],
                None,
            ),
        ):
            with self.subTest(expected_rc=expected_rc):
                context = self.create_context()
                context.config.summarize_failures = True
                with self.mock_invocation_context():
                    invocation = main_build.BuildInvocation(context)
                mock_managed.return_value.run.side_effect = side_effect
                exec_info = main_build.BuildCommandExecution(
                    full_command=["cmd", "arg"],
                    env={"VAR": "VAL"},
                    invocation=invocation,
                    is_build=True,
                )
                with mock.patch.object(
                    invocation, "generate_failure_summary", autospec=True
                ) as mock_gen:
                    if expected_rc is None:
                        with self.assertRaises(
                            signal_utils.BuildInterruptedError
                        ):
                            exec_info._run_without_locking()
                    else:
                        self.assertEqual(
                            exec_info._run_without_locking().return_code,
                            expected_rc,
                        )
                    mock_gen.assert_called_once_with()

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_run_skips_failure_summary_on_success_dry_run_or_non_build(
        self, mock_managed: mock.Mock
    ) -> None:
        for dry_run, is_build, rc in (
            (False, True, 0),
            (True, True, 1),
            (False, False, 1),
        ):
            with self.subTest(dry_run=dry_run, is_build=is_build, rc=rc):
                context = self.create_context(dry_run=dry_run)
                context.config.summarize_failures = True
                with self.mock_invocation_context():
                    invocation = main_build.BuildInvocation(context)
                mock_managed.return_value.run.return_value = rc
                exec_info = main_build.BuildCommandExecution(
                    full_command=["cmd", "arg"],
                    env={"VAR": "VAL"},
                    invocation=invocation,
                    is_build=is_build,
                )
                with (
                    contextlib.redirect_stdout(io.StringIO()),
                    mock.patch.object(
                        invocation, "generate_failure_summary", autospec=True
                    ) as mock_gen,
                ):
                    exec_info._run_without_locking()
                    mock_gen.assert_not_called()


class BuildLockTest(unittest.TestCase):
    @mock.patch.object(os, "getpid", return_value=1234, autospec=True)
    def test_acquire_lock_success(self, _mock_getpid: mock.MagicMock) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td) / "out" / "default.x64"
            lock_path = pathlib.Path(td) / "out" / "default.x64.build_lock"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                with main_build.BuildLock(
                    build_dir, print_message=True
                ) as lock:
                    self.assertEqual(lock.build_lock_file, lock_path)
                    self.assertEqual(
                        lock_path.read_text(encoding="utf-8"),
                        "1234\n",
                    )
            self.assertEqual(lock_path.read_text(encoding="utf-8"), "")
            self.assertSequenceEqual(
                out.getvalue().splitlines(),
                (
                    "Lock acquired, proceeding with build.",
                    "Build completed.",
                ),
            )

    def test_acquire_lock_quiet(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td) / "out" / "default"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                with main_build.BuildLock(build_dir, print_message=False):
                    pass
            self.assertEqual(out.getvalue(), "")

    @mock.patch.object(lock_utils, "fcntl", autospec=True, spec_set=True)
    def test_acquire_lock_contended_emits_waiting_message(
        self,
        mock_fcntl: mock.MagicMock,
    ) -> None:
        mock_fcntl.LOCK_EX = fcntl.LOCK_EX
        mock_fcntl.LOCK_NB = fcntl.LOCK_NB
        mock_fcntl.LOCK_UN = fcntl.LOCK_UN
        flock_ops: list[int] = []

        def fake_flock(_fd: int, op: int) -> None:
            flock_ops.append(op)
            if op == (fcntl.LOCK_EX | fcntl.LOCK_NB):
                raise BlockingIOError("locked")

        mock_fcntl.flock.side_effect = fake_flock

        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td) / "out" / "default"
            lock_path = pathlib.Path(td) / "out" / "default.build_lock"
            out = io.StringIO()
            with contextlib.redirect_stdout(out):
                with main_build.BuildLock(build_dir, print_message=True):
                    pass

        self.assertSequenceEqual(
            flock_ops,
            (
                fcntl.LOCK_EX | fcntl.LOCK_NB,
                fcntl.LOCK_EX,
                fcntl.LOCK_UN,
            ),
        )
        self.assertSequenceEqual(
            out.getvalue().splitlines(),
            (
                f"Locked by {lock_path}...",
                "Lock acquired, proceeding with build.",
                "Build completed.",
            ),
        )


class FindFuchsiaDirTest(unittest.TestCase):
    def test_find_success(self) -> None:
        # Mock exists() at the module level
        with mock.patch.object(main_build, "exists") as mock_exists:
            # .jiri_manifest checks:
            # 1. /tmp/a/b/c/.jiri_manifest -> False
            # 2. /tmp/a/b/.jiri_manifest -> False
            # 3. /tmp/a/.jiri_manifest -> True
            mock_exists.side_effect = [False, False, True]

            start = pathlib.Path("/tmp/a/b/c")
            res = main_build.find_fuchsia_dir(start)

            self.assertEqual(res, pathlib.Path("/tmp/a"))
            self.assertEqual(mock_exists.call_count, 3)

    def test_find_failure(self) -> None:
        with mock.patch.object(pathlib.Path, "exists", return_value=False):
            with self.assertRaises(ValueError):
                main_build.find_fuchsia_dir(pathlib.Path("/tmp/only/two"))


class GcpInstanceNameTest(unittest.TestCase):
    def test_valid_instance_name(self) -> None:
        self.assertEqual(
            main_build.gcp_instance_name(
                "projects/my-project/instances/default"
            ),
            "projects/my-project/instances/default",
        )

    def test_invalid_instance_name_raises(self) -> None:
        for invalid in (
            "",
            "projects",
            "projects/my-project",
            "projects/my-project/instances",
            "projects/my-project/instances/",
            "my-project/instances/default",
            "projects/instances/default",
            "projects/my-project/default",
            "projects/my-project/instances/default/",
            "projects/my-project/instances/default/extra",
        ):
            with self.assertRaises(argparse.ArgumentTypeError):
                main_build.gcp_instance_name(invalid)


class CheckRbeEnvVarsTest(unittest.TestCase):
    def test_no_rbe_vars(self) -> None:
        f = io.StringIO()
        with contextlib.redirect_stdout(f):
            main_build._check_rbe_env_vars({"PATH": "/bin"})
        self.assertEqual(f.getvalue(), "")

    def test_rbe_vars_warning(self) -> None:
        f = io.StringIO()
        with contextlib.redirect_stdout(f):
            main_build._check_rbe_env_vars(
                {"RBE_FOO": "1", "RBE_BAR": "2", "PATH": "/bin"}
            )
        output = f.getvalue()
        self.assertIn("Warning", output)
        self.assertIn("RBE_BAR, RBE_FOO", output)


class CheckJobserverPoolFifoTest(unittest.TestCase):
    def test_empty_or_unrelated_flags(self) -> None:
        self.assertEqual(main_build.check_jobserver_pool_fifo(""), "")
        self.assertEqual(
            main_build.check_jobserver_pool_fifo("-j8 -k --no-print-directory"),
            "",
        )

    def test_valid_fifo_strips_other_flags_and_ignores_style(self) -> None:
        with _temp_fifo() as fifo:
            flag = f"--jobserver-auth=fifo:{fifo.resolve()}"
            self.assertEqual(
                main_build.check_jobserver_pool_fifo(
                    f" -j8 k {flag} --jobserver-style=fifo -- VAR=1"
                ),
                flag,
            )

    def test_last_auth_flag_wins(self) -> None:
        with _temp_fifo() as fifo:
            valid = f"--jobserver-auth=fifo:{fifo.resolve()}"
            # Valid FIFO overridden by disabled/pipe descriptors -> rejected
            self.assertEqual(
                main_build.check_jobserver_pool_fifo(
                    f"{valid} --jobserver-auth=-2,-2"
                ),
                "",
            )
            self.assertEqual(
                main_build.check_jobserver_pool_fifo(
                    f"{valid} --jobserver-fds=3,4"
                ),
                "",
            )
            # Disabled descriptors overridden by valid FIFO -> accepted
            self.assertEqual(
                main_build.check_jobserver_pool_fifo(
                    f"--jobserver-auth=-2,-2 {valid}"
                ),
                valid,
            )

    def test_rejects_non_fifo_formats_and_invalid_paths(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp_path = pathlib.Path(tmpdir)
            reg_file = tmp_path / "regular"
            reg_file.write_text("x")
            with _temp_fifo() as fifo:
                for bad in (
                    "--jobserver-auth=3,4",
                    "--jobserver-fds=3,4",
                    "--jobserver-auth=win_semaphore",
                    "--jobserver-auth=fifo:",
                    "--jobserver-auth=fifo:relative/path.fifo",
                    f"--jobserver-auth=fifo:{reg_file.resolve()}",
                    f"--jobserver-auth=fifo:{tmp_path / 'missing.fifo'}",
                ):
                    with self.subTest(makeflags=bad):
                        self.assertEqual(
                            main_build.check_jobserver_pool_fifo(bad), ""
                        )

                # Use mock for os.access so the test also works if run as root.
                with mock.patch.object(os, "access", return_value=False):
                    self.assertEqual(
                        main_build.check_jobserver_pool_fifo(
                            f"--jobserver-auth=fifo:{fifo.resolve()}"
                        ),
                        "",
                    )

    def test_rejects_stale_fifo(self) -> None:
        with _temp_fifo(live=False) as stale_fifo:
            self.assertEqual(
                main_build.check_jobserver_pool_fifo(
                    f"--jobserver-auth=fifo:{stale_fifo}"
                ),
                "",
            )

        with tempfile.TemporaryDirectory() as tmpdir:
            fifo = pathlib.Path(tmpdir) / "pool.fifo"
            os.mkfifo(fifo)
            rfd = os.open(fifo, os.O_RDONLY | os.O_NONBLOCK)
            wfd = os.open(fifo, os.O_WRONLY | os.O_NONBLOCK)
            try:
                flag = f"--jobserver-auth=fifo:{fifo.resolve()}"
                self.assertEqual(
                    main_build.check_jobserver_pool_fifo(flag), flag
                )
                # Simulate pool owner dying without unlinking the FIFO.
                os.close(wfd)
                wfd = -1
                os.close(rfd)
                rfd = -1
                self.assertEqual(main_build.check_jobserver_pool_fifo(flag), "")
            finally:
                if wfd >= 0:
                    os.close(wfd)
                if rfd >= 0:
                    os.close(rfd)
                fifo.unlink(missing_ok=True)


class RbeCpuConcurrencyTest(unittest.TestCase):
    def test_local(self) -> None:
        with mock.patch.object(main_build, "get_cpu_count", return_value=8):
            self.assertEqual(
                main_build.rbe_cpu_concurrency(rbe_enabled=False), 8
            )

    def test_rbe(self) -> None:
        with mock.patch.object(main_build, "get_cpu_count", return_value=8):
            self.assertEqual(
                main_build.rbe_cpu_concurrency(rbe_enabled=True), 80
            )


class TopBuildCommandPrefixTest(MainBuildTestBase):
    def test_basic(self) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            config = invocation.top_build_wrap_config()
            self.assertFalse(config.needs_reproxy_rbe)
            self.assertFalse(config.enable_resultstore)
            self.assertFalse(config.tui)
            self.assertEqual(invocation.top_build_command_prefix(), [])

    def test_non_rbe_does_not_read_reproxy_configs(self) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        with mock.patch.object(
            main_build.FuchsiaBuildContext,
            "get_reproxy_configs",
            side_effect=AssertionError("should not read reproxy configs"),
        ):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                config = invocation.top_build_wrap_config()
                self.assertFalse(config.needs_reproxy_rbe)
                self.assertEqual(config.reproxy_cfgs, [])

    def test_dry_run_forwarding(self) -> None:
        context = self.create_context(dry_run=True)
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            config = invocation.top_build_wrap_config()
            self.assertTrue(config.dry_run)

    def test_rbe_resultstore(self) -> None:
        context = self.create_context(rbe=True, resultstore="all")
        with mock.patch.multiple(
            main_build.FuchsiaBuildContext,
            rbe_enabled=mock.PropertyMock(return_value=True),
            get_reproxy_configs=mock.Mock(return_value=[pathlib.Path("cfg")]),
        ):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                prefix = invocation.top_build_command_prefix()
                self.assertIsNotNone(invocation.wrap_context.rbe)
                self.assertIsNotNone(invocation.wrap_context.resultstore)
                assert invocation.wrap_context.rbe is not None
                assert invocation.wrap_context.resultstore is not None
                self.assertIn(invocation.wrap_context.rbe.prefix[0], prefix)
                self.assertIn(
                    invocation.wrap_context.resultstore.prefix[0],
                    prefix,
                )

    def test_tui(self) -> None:
        context = self.create_context(tui=True)
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            prefix = invocation.top_build_command_prefix()
            self.assertIsNotNone(invocation.wrap_context.tui)
            assert invocation.wrap_context.tui is not None
            self.assertIn(invocation.wrap_context.tui.prefix[0], prefix)

    def test_summarize_failures(self) -> None:
        context = self.create_context(tui=False)
        context.config.summarize_failures = True
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            prefix = invocation.top_build_command_prefix()
            self.assertIsNotNone(invocation.wrap_context.tui)
            self.assertIn("--headless", prefix)
            self.assertIn("--print_failed_actions", prefix)
            self.assertIn("--unsuccessful_actions_report", prefix)
            self.assertNotIn("--write_failed_actions", prefix)
            self.assertIsNotNone(invocation.wrap_context.resultstore)

    def test_generate_failure_summary_delegation(self) -> None:
        # When summarize_failures is False, wrap_context must not be evaluated.
        disabled_ctx = self.create_context(tui=False)
        disabled_ctx.config.summarize_failures = False
        with self.mock_invocation_context():
            disabled_inv = main_build.BuildInvocation(disabled_ctx)
            with mock.patch.object(
                main_build.BuildInvocation,
                "wrap_context",
                new_callable=mock.PropertyMock,
            ) as mock_wrap:
                self.assertIsNone(disabled_inv.generate_failure_summary())
                mock_wrap.assert_not_called()

        # When summarize_failures is True, delegates to wrap_context.render_failure_summary().
        enabled_ctx = self.create_context(tui=False)
        enabled_ctx.config.summarize_failures = True
        with self.mock_invocation_context():
            enabled_inv = main_build.BuildInvocation(enabled_ctx)
            expected = (
                pathlib.Path("/logs") / top_build_wrap.FAILURE_SUMMARY_RELPATH
            )
            with mock.patch.object(
                enabled_inv.wrap_context,
                "render_failure_summary",
                autospec=True,
                return_value=expected,
            ) as mock_render:
                self.assertEqual(
                    enabled_inv.generate_failure_summary(), expected
                )
                mock_render.assert_called_once_with()

    def test_summarize_failures_defaults(self) -> None:
        parser = main_build._main_arg_parser()

        # 1. Local build: default is False
        args = parser.parse_args(["--build-dir", "/tmp/build", "ninja"])
        config = main_build.FuchsiaBuildConfig.from_args(args)
        self.assertFalse(config.summarize_failures)

        # 2. Infra / Fint build: default is True
        args_fint = parser.parse_args(
            [
                "--build-dir",
                "/tmp/build",
                "--fint-params-path",
                "/path/to/params.textproto",
                "ninja",
            ]
        )
        config_fint = main_build.FuchsiaBuildConfig.from_args(args_fint)
        self.assertTrue(config_fint.summarize_failures)

        # 3. Explicit override in Fint: --no-summarize-failures disables it
        args_fint_disabled = parser.parse_args(
            [
                "--build-dir",
                "/tmp/build",
                "--fint-params-path",
                "/path/to/params.textproto",
                "--no-summarize-failures",
                "ninja",
            ]
        )
        config_fint_disabled = main_build.FuchsiaBuildConfig.from_args(
            args_fint_disabled
        )
        self.assertFalse(config_fint_disabled.summarize_failures)

        # 4. Explicit override in local build: --summarize-failures enables it
        args_local_enabled = parser.parse_args(
            ["--build-dir", "/tmp/build", "--summarize-failures", "ninja"]
        )
        config_local_enabled = main_build.FuchsiaBuildConfig.from_args(
            args_local_enabled
        )
        self.assertTrue(config_local_enabled.summarize_failures)

    def test_python_forkserver_defaults(self) -> None:
        parser = main_build._main_arg_parser()

        # 1. Unspecified on CLI: None (inferred lazily by FuchsiaBuildContext)
        args = parser.parse_args(["--build-dir", "/tmp/build", "ninja"])
        self.assertIsNone(
            main_build.FuchsiaBuildConfig.from_args(args).python_forkserver
        )

        # 2. Explicit CLI overrides
        args_enabled = parser.parse_args(
            ["--build-dir", "/tmp/build", "--python-forkserver", "ninja"]
        )
        self.assertTrue(
            main_build.FuchsiaBuildConfig.from_args(
                args_enabled
            ).python_forkserver
        )
        args_disabled = parser.parse_args(
            ["--build-dir", "/tmp/build", "--no-python-forkserver", "ninja"]
        )
        self.assertFalse(
            main_build.FuchsiaBuildConfig.from_args(
                args_disabled
            ).python_forkserver
        )

    def test_use_machine_credentials_omitted_when_resultstore_is_none(
        self,
    ) -> None:
        """Verifies --use-machine-credentials is not passed when ResultStore auth is none."""
        context = self.create_context(resultstore="all")
        with mock.patch.multiple(
            main_build.FuchsiaBuildContext,
            rbe_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.MACHINE
            ),
            resultstore_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.NONE
            ),
        ):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                config = invocation.top_build_wrap_config()
                self.assertFalse(config.use_machine_credentials)
                prefix = invocation.top_build_command_prefix()
                self.assertNotIn("--use-machine-credentials", prefix)

    def test_use_machine_credentials_passed_when_both_machine(self) -> None:
        """Verifies --use-machine-credentials is passed when both use machine credentials."""
        context = self.create_context(resultstore="all")
        with mock.patch.multiple(
            main_build.FuchsiaBuildContext,
            rbe_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.MACHINE
            ),
            resultstore_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.MACHINE
            ),
        ):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                config = invocation.top_build_wrap_config()
                self.assertTrue(config.use_machine_credentials)
                prefix = invocation.top_build_command_prefix()
                self.assertIn("--use-machine-credentials", prefix)

    def test_summarize_failures_with_resultstore_none_and_machine_rbe(
        self,
    ) -> None:
        """Verifies rsproxy bridge uses --auth-type none without machine creds when resultstore=none."""
        context = self.create_context(rbe=True, resultstore="none")
        context.config.summarize_failures = True
        with mock.patch.multiple(
            main_build.FuchsiaBuildContext,
            rbe_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.MACHINE
            ),
            resultstore_auth_type=mock.PropertyMock(
                return_value=auth_env.AuthType.NONE
            ),
            get_reproxy_configs=mock.MagicMock(return_value=[]),
        ):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                config = invocation.top_build_wrap_config()
                self.assertFalse(config.enable_resultstore)
                self.assertTrue(config.summarize_failures)
                self.assertTrue(config.use_machine_credentials)
                self.assertIsNotNone(invocation.wrap_context.tui)
                self.assertIsNotNone(invocation.wrap_context.rbe)
                self.assertIsNotNone(invocation.wrap_context.resultstore)
                assert invocation.wrap_context.rbe is not None
                assert invocation.wrap_context.resultstore is not None
                self.assertIn(
                    "--use-machine-credentials",
                    invocation.wrap_context.rbe.prefix,
                )
                self.assertIn(
                    "--auth-type",
                    invocation.wrap_context.resultstore.prefix,
                )
                self.assertIn(
                    "none",
                    invocation.wrap_context.resultstore.prefix,
                )
                self.assertNotIn(
                    "--use-machine-credentials",
                    invocation.wrap_context.resultstore.prefix,
                )


class InjectNinjaArgsTest(MainBuildTestBase):
    def test_injection(self) -> None:
        context = self.create_context()
        with self.mock_invocation_context() as (mock_mkdir, _):
            invocation = main_build.BuildInvocation(context)
            cmd = ["ninja", "target"]
            injected = invocation._inject_ninja_args(cmd)
            self.assertEqual(injected[0], "ninja")
            self.assertIn("--dirty_sources_list", injected)
            self.assertIn("--action_metrics_output", injected)
            self.assertIn("--chrome_trace", injected)
            self.assertNotIn("--jobserver", injected)
            self.assertNotIn("--jobserver-pool", injected)
            idx = injected.index("--chrome_trace")
            self.assertEqual(
                injected[idx + 1],
                str(invocation.context.ninja_build_trace_path),
            )
            self.assertEqual(injected[-1], "target")
            mock_mkdir.assert_any_call(invocation.log_dir / "ninja_logs")

    def test_injection_with_jobserver(self) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": True}
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                injected = invocation._inject_ninja_args(["ninja", "target"])
                self.assertIn("--jobserver-pool", injected)
                self.assertNotIn("--jobserver", injected)
                self.assertEqual(injected[-1], "target")
                self.mock_read_json.assert_called_once_with(context.args_json)

    def test_injection_with_jobserver_no_duplicate(self) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": True}
        context = self.create_context()
        with mock.patch.object(main_build, "exists", return_value=True):
            with self.mock_invocation_context():
                invocation = main_build.BuildInvocation(context)
                injected = invocation._inject_ninja_args(
                    ["ninja", "--jobserver", "target"]
                )
                self.assertNotIn("--jobserver-pool", injected)
                self.assertEqual(injected.count("--jobserver"), 1)
                injected_pool = invocation._inject_ninja_args(
                    ["ninja", "--jobserver-pool", "target"]
                )
                self.assertNotIn("--jobserver", injected_pool)
                self.assertEqual(injected_pool.count("--jobserver-pool"), 1)

    def test_injection_skips_jobserver_pool_when_external_fifo_active(
        self,
    ) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": True}
        with _temp_fifo() as fifo:
            for env in (
                {"MAKEFLAGS": f"-k --jobserver-auth=fifo:{fifo}"},
                {"BUILD_JOBSERVER_FIFO": str(fifo)},
            ):
                context = self.create_context(env=env)
                with mock.patch.object(main_build, "exists", return_value=True):
                    with self.mock_invocation_context():
                        invocation = main_build.BuildInvocation(context)
                        injected = invocation._inject_ninja_args(
                            ["ninja", "target"]
                        )
                        self.assertNotIn("--jobserver-pool", injected)
                        self.assertNotIn("--jobserver", injected)
                        self.assertEqual(
                            context.configured_env["MAKEFLAGS"],
                            f"--jobserver-auth=fifo:{fifo}",
                        )


class NewBuildCommandExecutionTest(MainBuildTestBase):
    def test_new_build_command_execution_ninja(self) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            with mock.patch.multiple(
                main_build.FuchsiaBuildContext,
                rbe_enabled=mock.PropertyMock(return_value=False),
                needs_auth=mock.PropertyMock(return_value=False),
            ):
                with mock.patch.object(main_build, "mkdir"):
                    exec_info = invocation.new_build_command_execution(
                        "ninja", ["ninja", "target"]
                    )
                    self.assertEqual(
                        exec_info.full_command[0],
                        "ninja",
                    )
                    self.assertEqual(
                        exec_info.env[main_build._ENV_FX_BUILD_UUID], "uuid-123"
                    )

    def test_new_build_command_execution_ninja_resultstore(self) -> None:
        context = self.create_context(rbe=False, resultstore="ninja")
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(main_build, "mkdir"):
                exec_info = invocation.new_build_command_execution(
                    "ninja", ["ninja", "target"]
                )
                assert invocation.wrap_context.resultstore is not None
                self.assertIn(
                    invocation.wrap_context.resultstore.prefix[0],
                    exec_info.full_command,
                )
                self.assertIn("--post_build_uploads", exec_info.full_command)
                metrics_path = invocation.ninja_action_metrics_path
                self.assertIn(str(metrics_path), exec_info.full_command)

    def test_new_build_command_execution_merges_wrap_context_env(self) -> None:
        initial_pythonpath = "/some/existing/path"
        context = self.create_context(
            rbe=False,
            resultstore="none",
            status=False,
            env={"TERM": "xterm-256color", "PYTHONPATH": initial_pythonpath},
        )
        context.config.tui = True
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(main_build, "mkdir"):
                exec_info = invocation.new_build_command_execution(
                    "ninja", ["ninja", "target"]
                )
                self.assertEqual(
                    exec_info.env.get("FX_INTERNAL_BAZEL_BESPROXY"),
                    "1",
                )
                # Verify curated environment variable (TERM=dumb for status=False) is preserved.
                self.assertEqual(exec_info.env.get("TERM"), "dumb")
                # Verify PYTHONPATH was extended with FUCHSIA_DIR.
                expected_pythonpath = (
                    f"{context.source_dir}:{initial_pythonpath}"
                )
                self.assertEqual(
                    exec_info.env.get("PYTHONPATH"), expected_pythonpath
                )

    def test_new_build_command_execution_ninja_fint_passes_action_metrics(
        self,
    ) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            with mock.patch.multiple(
                main_build.FuchsiaBuildContext,
                rbe_enabled=mock.PropertyMock(return_value=False),
                needs_auth=mock.PropertyMock(return_value=False),
            ):
                with mock.patch.object(main_build, "mkdir"):
                    exec_info = invocation.new_build_command_execution(
                        "ninja", ["ninja", "target"]
                    )
                    metrics_path = invocation.ninja_action_metrics_path
                    self.assertIn(
                        "--ninja-action-metrics-output", exec_info.full_command
                    )
                    idx = exec_info.full_command.index(
                        "--ninja-action-metrics-output"
                    )
                    self.assertEqual(
                        exec_info.full_command[idx + 1], str(metrics_path)
                    )

    def test_new_build_command_execution_with_timeout(self) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        context.config.timeout = "90m"
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            with mock.patch.multiple(
                main_build.FuchsiaBuildContext,
                rbe_enabled=mock.PropertyMock(return_value=False),
                needs_auth=mock.PropertyMock(return_value=False),
            ):
                with mock.patch.object(main_build, "mkdir") as mock_mkdir:
                    exec_info = invocation.new_build_command_execution(
                        "ninja", ["ninja", "target"]
                    )
                    mock_mkdir.assert_called_with(invocation.timeout_log_dir)

                    full_cmd = exec_info.full_command
                    self.assertEqual(full_cmd[0], sys.executable)
                    self.assertEqual(
                        full_cmd[1], str(context.build_timeout_script)
                    )
                    self.assertIn("--timeout", full_cmd)
                    idx_timeout = full_cmd.index("--timeout")
                    self.assertEqual(full_cmd[idx_timeout + 1], "90m")
                    self.assertIn("--log-dir", full_cmd)
                    idx_log = full_cmd.index("--log-dir")
                    self.assertEqual(
                        full_cmd[idx_log + 1], str(invocation.timeout_log_dir)
                    )

                    self.assertIn("--", full_cmd)
                    sep_idx = full_cmd.index("--")
                    self.assertEqual(full_cmd[sep_idx + 1], "ninja")
                    self.assertEqual(full_cmd[-1], "target")

    def test_new_build_command_execution_non_build_ignores_timeout(
        self,
    ) -> None:
        context = self.create_context(rbe=False, resultstore="none")
        context.config.timeout = "90m"
        with self.mock_invocation_context("uuid-123", "ts-456"):
            invocation = main_build.BuildInvocation(context)
            exec_info = invocation.new_build_command_execution(
                "bazel", ["bazel", "query", "//..."], is_build=False
            )
            # When is_build=False, build_timeout wrapper is not applied
            self.assertEqual(
                exec_info.full_command, ["bazel", "query", "//..."]
            )


class PrepareFunctionsTest(MainBuildTestBase):
    def test_bazel(self) -> None:
        context = self.create_context()
        with self.mock_invocation_context():
            exec_info = main_build.new_bazel_build_command_execution(
                context, ["build", "target"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertIn("bazel", exec_info.full_command)

    def test_bazel_non_build(self) -> None:
        context = self.create_context()
        with self.mock_invocation_context():
            exec_info = main_build.new_bazel_build_command_execution(
                context, ["info"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertFalse(exec_info.is_build)
            self.assertEqual(exec_info.full_command, ["bazel", "info"])

    def test_ninja_non_build(self) -> None:
        context = self.create_context(env={"NINJA_PERSISTENT_MODE": "1"})
        with self.mock_invocation_context():
            exec_info = main_build.new_ninja_build_command_execution(
                context, ["--help"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertFalse(exec_info.is_build)
            self.assertIn("--help", exec_info.full_command)
            # Non-build commands never probe the persistent server.
            self.assertEqual(exec_info.preflight_actions, [])

    def test_fint(self) -> None:
        context = self.create_context()
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        with self.mock_invocation_context():
            exec_info = main_build.new_other_build_command_execution(
                context, ["ls", "-l"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertTrue(
                any(
                    "fint_build.py" in str(arg)
                    for arg in exec_info.full_command
                )
            )
            self.assertEqual(len(exec_info.cleanup_files), 0)
            fint_part = exec_info.full_command[
                : exec_info.full_command.index("--")
            ]
            self.assertIn("--build-dir", fint_part)
            self.assertIn(str(context.build_dir), fint_part)

    def test_fint_with_explicit_context(self) -> None:
        context = self.create_context()
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        context.config.fint_context_path = pathlib.Path(
            "/tmp/explicit_context.proto"
        )
        with self.mock_invocation_context():
            exec_info = main_build.new_other_build_command_execution(
                context, ["ls", "-l"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertEqual(len(exec_info.cleanup_files), 0)
            fint_part = exec_info.full_command[
                : exec_info.full_command.index("--")
            ]
            self.assertIn("--context", fint_part)
            self.assertIn("/tmp/explicit_context.proto", fint_part)
            self.assertNotIn("--build-dir", fint_part)

    def test_other(self) -> None:
        context = self.create_context()
        with self.mock_invocation_context():
            exec_info = main_build.new_other_build_command_execution(
                context, ["ls", "-l"]
            )
            self.assertIsInstance(exec_info, main_build.BuildCommandExecution)
            self.assertIn("ls", exec_info.full_command)
            self.assertIn("-l", exec_info.full_command)

    def test_ninja_missing_j_arg(self) -> None:
        context = self.create_context()
        with self.assertRaises(main_build.BuildConfigurationError) as cm:
            main_build.new_ninja_build_command_execution(context, ["-j"])
        self.assertEqual(str(cm.exception), "-j requires an argument")

    def test_ninja_concurrency_cap(self) -> None:
        context = self.create_context(rbe=True, max_concurrency=64)
        with mock.patch.object(main_build, "get_cpu_count", return_value=96):
            with self.mock_invocation_context():
                exec_info = main_build.new_ninja_build_command_execution(
                    context, ["default"]
                )
                j_idx = exec_info.full_command.index("-j")
                self.assertEqual(exec_info.full_command[j_idx + 1], "64")

    def test_ninja_explicit_j_overrides_cap(self) -> None:
        context = self.create_context(rbe=True, max_concurrency=64)
        with mock.patch.object(main_build, "get_cpu_count", return_value=96):
            with self.mock_invocation_context():
                exec_info = main_build.new_ninja_build_command_execution(
                    context, ["-j", "128", "default"]
                )
                j_idx = exec_info.full_command.index("-j")
                self.assertEqual(exec_info.full_command[j_idx + 1], "128")

    def test_ninja_jobserver_omits_default_j_and_skips_pool(self) -> None:
        self.mock_read_json.return_value = {"enable_jobserver": True}
        with _temp_fifo(name="build-jobserver.fifo") as fifo:
            context = self.create_context(
                rbe=True,
                env={"FUCHSIA_XDG_RUNTIME_DIR_FROM_FX": str(fifo.parent)},
            )
            with (
                mock.patch.object(main_build, "exists", return_value=True),
                mock.patch.object(main_build, "get_cpu_count", return_value=32),
                mock.patch.object(
                    main_build, "ensure_file_descriptor_limit"
                ) as mock_fd_limit,
                self.mock_invocation_context(),
            ):
                exec_info = main_build.new_ninja_build_command_execution(
                    context, ["default"]
                )
                self.assertNotIn("-j", exec_info.full_command)
                self.assertNotIn("--jobserver-pool", exec_info.full_command)
                self.assertNotIn("--jobserver", exec_info.full_command)
                self.assertEqual(
                    exec_info.env["MAKEFLAGS"],
                    f"--jobserver-auth=fifo:{fifo}",
                )
                mock_fd_limit.assert_called_once_with(context.concurrency * 2)

                # Explicit user `-j` is still honored verbatim.
                explicit_exec = main_build.new_ninja_build_command_execution(
                    context, ["-j", "16", "default"]
                )
                j_idx = explicit_exec.full_command.index("-j")
                self.assertEqual(explicit_exec.full_command[j_idx + 1], "16")
                self.assertNotIn("--jobserver-pool", explicit_exec.full_command)

    def test_ninja_persistent_mode_preflight(self) -> None:
        enabled_ctx = self.create_context(env={"NINJA_PERSISTENT_MODE": "1"})
        disabled_ctx = self.create_context(env={"NINJA_PERSISTENT_MODE": "0"})
        with self.mock_invocation_context():
            enabled = main_build.new_ninja_build_command_execution(
                enabled_ctx, ["default"]
            )
            disabled = main_build.new_ninja_build_command_execution(
                disabled_ctx, ["default"]
            )
        self.assertEqual(len(enabled.preflight_actions), 1)
        self.assertEqual(disabled.preflight_actions, [])


class NinjaPersistentServerTest(unittest.TestCase):
    def test_is_ninja_persistent_mode_enabled(self) -> None:
        for val in ("1", "on", "client"):
            self.assertTrue(
                main_build.is_ninja_persistent_mode_enabled(
                    {"NINJA_PERSISTENT_MODE": val}
                )
            )
        for val in ("0", "off", "", "server"):
            self.assertFalse(
                main_build.is_ninja_persistent_mode_enabled(
                    {"NINJA_PERSISTENT_MODE": val}
                )
            )
        self.assertFalse(main_build.is_ninja_persistent_mode_enabled({}))

    @mock.patch.object(os, "kill")
    @mock.patch.object(subprocess, "run")
    def test_healthy_or_missing_probe_leaves_processes_alone(
        self, mock_run: mock.Mock, mock_kill: mock.Mock
    ) -> None:
        build_dir = pathlib.Path("/tmp/out")
        env = {"NINJA_PERSISTENT_MODE": "1"}

        mock_run.return_value = subprocess.CompletedProcess(
            args=[], returncode=0
        )
        self.assertEqual(
            main_build._kill_ninja_persistent_server_if_stuck(
                build_dir, env, "ninja"
            ),
            main_build.PreflightStatus.OK,
        )

        mock_run.side_effect = FileNotFoundError("ninja")
        self.assertEqual(
            main_build._kill_ninja_persistent_server_if_stuck(
                build_dir, env, "ninja"
            ),
            main_build.PreflightStatus.OK,
        )

        mock_kill.assert_not_called()

    @mock.patch.object(sys, "platform", "linux")
    @mock.patch.object(os, "kill")
    @mock.patch.object(
        subprocess,
        "run",
        side_effect=subprocess.TimeoutExpired(cmd="ninja", timeout=5),
    )
    def test_probe_timeout_kills_matching_server(
        self, _mock_run: mock.Mock, mock_kill: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            build_dir = root / "out/default"
            other_dir = root / "out/other"
            proc_root = root / "proc"
            build_dir.mkdir(parents=True)
            other_dir.mkdir(parents=True)
            proc_root.mkdir()

            def add_proc(
                pid: str, comm: bytes, cwd: pathlib.Path, env: bytes
            ) -> None:
                p = proc_root / pid
                p.mkdir()
                (p / "comm").write_bytes(comm)
                (p / "environ").write_bytes(env)
                (p / "cwd").symlink_to(cwd)

            server_env = b"PATH=/usr/bin\0NINJA_PERSISTENT_MODE=server\0"
            # PID 101: matching ninja server for build_dir -> should be killed.
            add_proc("101", b"ninja\n", build_dir, server_env)
            # PID 102: ninja server for a different build_dir -> must survive.
            add_proc("102", b"ninja\n", other_dir, server_env)
            # PID 103: ninja client (not server) in build_dir -> must survive.
            add_proc("103", b"ninja\n", build_dir, b"NINJA_PERSISTENT_MODE=1\0")
            # PID 104: unrelated process with non-UTF-8 comm -> must not crash.
            add_proc("104", b"\xff\xfe\n", build_dir, server_env)
            # Non-numeric /proc entry -> ignored.
            (proc_root / "self").mkdir()

            self.assertEqual(
                main_build._kill_ninja_persistent_server_if_stuck(
                    build_dir,
                    {"NINJA_PERSISTENT_MODE": "1"},
                    "ninja",
                    proc_root=proc_root,
                ),
                main_build.PreflightStatus.OK,
            )

            mock_kill.assert_called_once_with(101, signal.SIGKILL)


class MainFunctionTest(MainBuildTestBase):
    def test_arg_parser_defaults(self) -> None:
        args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "ninja"]
        )
        self.assertIsNone(args.rbe)
        self.assertIsNone(args.resultstore)
        self.assertIsNone(args.tui)
        self.assertFalse(args.verbose)
        self.assertTrue(args.status)

    def test_arg_parser_no_status(self) -> None:
        args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "--no-status", "ninja"]
        )
        self.assertFalse(args.status)

    def test_arg_parser_timeout(self) -> None:
        args = main_build._MAIN_ARG_PARSER.parse_args(
            ["--build-dir", "out/default", "--timeout", "90m", "ninja"]
        )
        self.assertEqual(args.timeout, "90m")

    def test_main_catches_config_error(self) -> None:
        mock_args = default_args()
        mock_args.func = mock.Mock()
        with mock.patch.object(
            main_build._MAIN_ARG_PARSER, "parse_known_args"
        ) as mock_parse:
            extra_args: list[str] = []
            mock_parse.return_value = (mock_args, extra_args)
            mock_args.func.side_effect = main_build.BuildConfigurationError(
                "test error"
            )
            with mock.patch.object(main_build.FuchsiaBuildContext, "from_args"):
                with mock.patch.object(builtins, "print") as mock_print:
                    rc = main_build.main(
                        ["--build-dir", "out/default", "ninja"], {}
                    )
                    self.assertEqual(rc, 1)
                    mock_print.assert_called_with(
                        "[main_build.py] Error: test error", file=sys.stderr
                    )

    def test_main_catches_keyboard_interrupt(self) -> None:
        mock_args = default_args()
        mock_args.func = mock.Mock()
        with mock.patch.object(
            main_build._MAIN_ARG_PARSER, "parse_known_args"
        ) as mock_parse:
            extra_args: list[str] = []
            mock_parse.return_value = (mock_args, extra_args)
            mock_args.func.side_effect = KeyboardInterrupt
            with mock.patch.object(main_build.FuchsiaBuildContext, "from_args"):
                with mock.patch.object(builtins, "print") as mock_print:
                    rc = main_build.main(
                        ["--build-dir", "out/default", "ninja"], {}
                    )
                    self.assertEqual(rc, 130)
                    mock_print.assert_called_with(
                        "[main_build.py] Received KeyboardInterrupt, exiting (130)",
                        file=sys.stderr,
                    )

    def test_main_catches_build_interrupted_error(self) -> None:
        mock_args = default_args()
        mock_args.func = mock.Mock()
        with mock.patch.object(
            main_build._MAIN_ARG_PARSER, "parse_known_args"
        ) as mock_parse:
            extra_args: list[str] = []
            mock_parse.return_value = (mock_args, extra_args)
            mock_args.func.side_effect = signal_utils.BuildInterruptedError(
                137, signal.SIGKILL
            )
            with mock.patch.object(main_build.FuchsiaBuildContext, "from_args"):
                with mock.patch.object(builtins, "print") as mock_print:
                    rc = main_build.main(
                        ["--build-dir", "out/default", "ninja"], {}
                    )
                    self.assertEqual(rc, 137)
                    mock_print.assert_called_with(
                        "[main_build.py] Interrupted by SIGKILL, exiting (137)",
                        file=sys.stderr,
                    )


class BuildCommandSignalTest(MainBuildTestBase):
    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_signal_forwarding_no_tui(self, mock_managed: mock.Mock) -> None:
        """Verify that without TUI, we use a separate process group."""
        context = self.create_context(tui=False)
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)

        exec_info = main_build.BuildCommandExecution(
            full_command=["sleep", "10"],
            env={"FOO": "BAR"},
            invocation=invocation,
        )

        mock_instance = mock_managed.return_value
        mock_instance.run.return_value = 0

        _ = exec_info._run_without_locking()

        mock_managed.assert_called_once_with(
            exec_info.full_command,
            env=exec_info.env,
            separate_pgrp=True,
            verbose=False,
        )
        mock_instance.run.assert_called_once()

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_signal_forwarding_with_tui(self, mock_managed: mock.Mock) -> None:
        """Verify that with TUI, we do NOT use a separate process group."""
        context = self.create_context(tui=True)
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)

        exec_info = main_build.BuildCommandExecution(
            full_command=["sleep", "10"],
            env={"FOO": "BAR"},
            invocation=invocation,
        )

        mock_instance = mock_managed.return_value
        mock_instance.run.return_value = 0

        _ = exec_info._run_without_locking()

        mock_managed.assert_called_once_with(
            exec_info.full_command,
            env=exec_info.env,
            separate_pgrp=False,
            verbose=False,
        )
        mock_instance.run.assert_called_once()

    @mock.patch.object(signal_utils, "SignalManagedProcess")
    def test_wait_resilience_to_interrupt(
        self, mock_managed: mock.Mock
    ) -> None:
        """Verify that wait() resilience is handled by SignalManagedProcess."""
        context = self.create_context()
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)

        exec_info = main_build.BuildCommandExecution(
            full_command=["sleep", "10"],
            env={},
            invocation=invocation,
        )

        mock_instance = mock_managed.return_value
        # Simulate that SignalManagedProcess.run() handles the interrupt
        # and returns the exit status.
        mock_instance.run.return_value = 130

        result = exec_info._run_without_locking()
        self.assertEqual(result.return_code, 130)
        mock_instance.run.assert_called_once()


class ContextPropertiesAndLoggingTest(MainBuildTestBase):
    def test_context_properties(self) -> None:
        # Create context without fint-params
        config = main_build.FuchsiaBuildConfig(
            rbe=False,
            resultstore="none",
            profile=False,
            tui=False,
            verbose=False,
            dry_run=False,
            auth_mode="auto",
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/out"),
            build_dir=pathlib.Path("/tmp/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )

        # 1. Verify fint_build_py resolved path using relative path constants
        self.assertEqual(
            context.fint_build_py,
            context.source_dir / main_build.FINT_BUILD_PY_RELATIVE_PATH,
        )

        # Verify that the resolved Python binary path is absolute.
        self.assertTrue(main_build.PYTHON_BIN.is_absolute())

        # Verify fint_build_cmd_prefix construction
        self.assertEqual(
            context.fint_build_cmd_prefix,
            [
                str(main_build.PYTHON_BIN),
                "-S",
                "-u",
                str(context.fint_build_py),
            ],
        )

        # 2. Verify fint_build_cmd is empty when not specified
        self.assertEqual(list(context.fint_build_cmd()), [])

        # 3. Verify fint_build_cmd is fully populated when specified
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        expected_cmd = context.fint_build_cmd_prefix + [
            "--static",
            "/tmp/static.proto",
            "--build-dir",
            str(context.build_dir),
            "--",
        ]
        self.assertEqual(
            [str(arg) for arg in context.fint_build_cmd()],
            expected_cmd,
        )

        # 4. Verify fint_build_cmd forwards context path when specified
        context.config.fint_context_path = pathlib.Path("/tmp/context.proto")
        expected_cmd_with_context = context.fint_build_cmd_prefix + [
            "--static",
            "/tmp/static.proto",
            "--context",
            "/tmp/context.proto",
            "--",
        ]
        self.assertEqual(
            [str(arg) for arg in context.fint_build_cmd()],
            expected_cmd_with_context,
        )

    def test_fint_build_cmd_verbose(self) -> None:
        """Verifies that fint_build_cmd forwards the --verbose flag when verbose is True."""
        config = main_build.FuchsiaBuildConfig(
            rbe=False,
            resultstore="none",
            profile=False,
            tui=False,
            verbose=True,
            dry_run=False,
            auth_mode="auto",
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/out"),
            build_dir=pathlib.Path("/tmp/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        expected_cmd = context.fint_build_cmd_prefix + [
            "--static",
            "/tmp/static.proto",
            "--build-dir",
            str(context.build_dir),
            "--verbose",
            "--",
        ]
        self.assertEqual(
            [str(arg) for arg in context.fint_build_cmd()],
            expected_cmd,
        )

    def test_fint_build_cmd_with_logging_and_metrics(self) -> None:
        """Verifies that fint_build_cmd forwards error logging and action metrics outputs."""
        config = main_build.FuchsiaBuildConfig(
            rbe=False,
            resultstore="none",
            profile=False,
            tui=False,
            verbose=False,
            dry_run=False,
            auth_mode="auto",
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/out"),
            build_dir=pathlib.Path("/tmp/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        context.config.fint_params_path = pathlib.Path("/tmp/static.proto")
        expected_cmd = context.fint_build_cmd_prefix + [
            "--static",
            "/tmp/static.proto",
            "--build-dir",
            str(context.build_dir),
            "--ninja-action-metrics-output",
            "/tmp/metrics.json",
            "--",
        ]
        self.assertEqual(
            [
                str(arg)
                for arg in context.fint_build_cmd(
                    ninja_action_metrics_output=pathlib.Path(
                        "/tmp/metrics.json"
                    ),
                )
            ],
            expected_cmd,
        )

    def test_msg_logging(self) -> None:
        f_stdout = io.StringIO()
        with contextlib.redirect_stdout(f_stdout):
            main_build.msg("hello stdout")
        self.assertEqual(f_stdout.getvalue(), "[main_build.py] hello stdout\n")

        f_stderr = io.StringIO()
        with contextlib.redirect_stderr(f_stderr):
            main_build.msg("hello stderr", file=sys.stderr)
        self.assertEqual(f_stderr.getvalue(), "[main_build.py] hello stderr\n")

    def test_output_metadata_json(self) -> None:
        import tempfile

        with tempfile.TemporaryDirectory() as tmpdir:
            tmp_path = pathlib.Path(tmpdir)
            output_json_path = tmp_path / "metadata.json"
            build_dir = tmp_path / "build"
            out_dir = tmp_path / "out"
            log_dir = out_dir / "_build_logs/build_name/invocation_logs"
            reproxy_log_dir = log_dir / "reproxy_logs"

            # Create required directories and files
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)
            main_build.mkdir(reproxy_log_dir)

            fuchsia_gn_trace = build_dir / "fuchsia_gn_trace.json"
            main_build.write_text(fuchsia_gn_trace, "[]")

            # Create dynamic mock context file containing artifact_dir
            context_proto = tmp_path / "context.proto"
            artifact_dir_path = tmp_path / "artifacts"
            main_build.mkdir(artifact_dir_path)
            main_build.write_text(
                context_proto, f'artifact_dir: "{artifact_dir_path}"\n'
            )

            # Create mock build_artifacts.json
            build_artifacts_file = artifact_dir_path / "build_artifacts.json"
            main_build.write_text(build_artifacts_file, "{}")

            # Create mock reproxy files
            main_build.write_text(
                reproxy_log_dir / "bootstrap.INFO", "bootstrap"
            )
            main_build.write_text(reproxy_log_dir / "reproxy.INFO", "reproxy")
            main_build.write_text(
                reproxy_log_dir / "reproxy_log.pb", "reproxy_log_pb"
            )
            main_build.write_text(
                reproxy_log_dir / build_summary.RBE_METRICS_TXT,
                'stats: < name: "CompletionStatus" counts_by_value: < name: "STATUS_CACHE_HIT" count: 1 > >\n',
            )
            main_build.write_text(reproxy_log_dir / "reproxy_run.rrpl", "rrpl")

            # Create mock rsproxy files
            rsproxy_log_dir = log_dir / "rsproxy_logs"
            main_build.mkdir(rsproxy_log_dir)
            main_build.write_text(
                rsproxy_log_dir / "rsproxy.INFO", "rsproxy info"
            )
            main_build.write_text(
                rsproxy_log_dir / "rsproxy.WARNING", "rsproxy warning"
            )

            # Create mock build_profile files
            build_profile_dir = log_dir / "build_profile"
            main_build.mkdir(build_profile_dir)
            main_build.write_text(
                build_profile_dir / "system_profile.json", "{}"
            )
            main_build.write_text(
                build_profile_dir / "hardware_profile.json", "{}"
            )

            config = main_build.FuchsiaBuildConfig(
                rbe=True,
                resultstore="all",
                profile=True,
                tui=True,
                verbose=False,
                dry_run=False,
                auth_mode="auto",
                fint_params_path=None,
                fint_context_path=context_proto,
                output_metadata_json=output_json_path,
            )

            context = main_build.FuchsiaBuildContext(
                source_dir=pathlib.Path("/tmp"),
                out_dir=out_dir,
                build_dir=build_dir,
                env={"USER": "fake-user"},
                config=config,
            )

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ), mock.patch.object(
                main_build.FuchsiaBuildContext,
                "fint_artifact_dir",
                new_callable=mock.PropertyMock,
                return_value=artifact_dir_path,
            ):
                invocation.write_metadata_json(output_json_path)

            # Verify contents of written JSON
            self.assertTrue(output_json_path.exists())
            with open(output_json_path) as f:
                data = json.load(f)

            self.assertEqual(
                data["fint_build_artifacts"],
                str(build_artifacts_file.resolve()),
            )
            self.assertEqual(data["gn_trace"], str(fuchsia_gn_trace.resolve()))
            self.assertEqual(
                data["rbe"]["log_dir"], str(reproxy_log_dir.resolve())
            )
            self.assertEqual(
                data["rbe"]["diagnostic_logs"]["bootstrap.INFO"],
                str((reproxy_log_dir / "bootstrap.INFO").resolve()),
            )
            self.assertEqual(
                data["rbe"]["diagnostic_logs"]["reproxy.INFO"],
                str((reproxy_log_dir / "reproxy.INFO").resolve()),
            )
            self.assertEqual(
                data["rbe"]["diagnostic_logs"]["rbe_metrics.txt"],
                str((reproxy_log_dir / "rbe_metrics.txt").resolve()),
            )
            self.assertIn(
                str((reproxy_log_dir / "reproxy_run.rrpl").resolve()),
                data["rbe"]["cas_upload_candidates"],
            )
            self.assertEqual(
                data["rbe"]["reproxy_log_pb"],
                str((reproxy_log_dir / "reproxy_log.pb").resolve()),
            )
            self.assertIn("metrics_summary", data["rbe"])
            self.assertIn("execution_statuses", data["rbe"]["metrics_summary"])
            # Verify resultstore diagnostic logs
            self.assertEqual(
                data["resultstore"]["diagnostic_logs"]["rsproxy.INFO"],
                str((rsproxy_log_dir / "rsproxy.INFO").resolve()),
            )
            self.assertEqual(
                data["resultstore"]["diagnostic_logs"]["rsproxy.WARNING"],
                str((rsproxy_log_dir / "rsproxy.WARNING").resolve()),
            )
            self.assertNotIn(
                "rsproxy.ERROR", data["resultstore"]["diagnostic_logs"]
            )
            self.assertEqual(
                data["build_profile"]["system_profile"],
                str((build_profile_dir / "system_profile.json").resolve()),
            )
            self.assertEqual(
                data["build_profile"]["hardware_profile"],
                str((build_profile_dir / "hardware_profile.json").resolve()),
            )

    def test_collect_rbe_metadata_with_metrics_summary(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp_path = pathlib.Path(tmpdir)
            log_dir = tmp_path / "logs"
            reproxy_log_dir = log_dir / "reproxy_logs"
            main_build.mkdir(reproxy_log_dir)

            mock_metrics = {
                "execution_statuses": {"REMOTE_SUCCESS": 42},
                "data_sizes_bytes": {"total_input_bytes": 1024},
            }

            with mock.patch.object(
                build_summary,
                "summarize_rbe_metrics_from_logdir",
                return_value=mock_metrics,
            ) as mock_summary:
                meta = main_build._collect_rbe_metadata(reproxy_log_dir)
                self.assertIn("metrics_summary", meta)
                self.assertEqual(meta["metrics_summary"], mock_metrics)
                mock_summary.assert_called_once_with(reproxy_log_dir.resolve())

    def test_collect_rbe_metadata_summary_none_ignored(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp_path = pathlib.Path(tmpdir)
            log_dir = tmp_path / "logs"
            reproxy_log_dir = log_dir / "reproxy_logs"
            main_build.mkdir(reproxy_log_dir)

            with mock.patch.object(
                build_summary,
                "summarize_rbe_metrics_from_logdir",
                return_value=None,
            ):
                meta = main_build._collect_rbe_metadata(reproxy_log_dir)
                self.assertNotIn("metrics_summary", meta)

    @mock.patch.object(subprocess, "check_output")
    def test_fint_artifact_dir_success(
        self, mock_check_output: mock.Mock
    ) -> None:
        mock_check_output.return_value = "/mock/resolved/artifacts\n"
        config = main_build.FuchsiaBuildConfig(
            rbe=True,
            resultstore="all",
            profile=True,
            tui=True,
            verbose=False,
            dry_run=False,
            auth_mode="auto",
            fint_params_path=pathlib.Path("/tmp/static.proto"),
            fint_context_path=pathlib.Path("/tmp/context.proto"),
            output_metadata_json=None,
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/fuchsia/out/default"),
            build_dir=pathlib.Path("/tmp/fuchsia/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        with mock.patch.object(
            context,
            "check_python_output",
            return_value="/mock/resolved/artifacts",
        ) as mock_check_output:
            self.assertEqual(
                context.fint_artifact_dir,
                pathlib.Path("/mock/resolved/artifacts"),
            )
            mock_check_output.assert_called_once_with(
                list(
                    context._fint_wrapper_cmd(
                        context_path=pathlib.Path("/tmp/context.proto"),
                        print_artifact_dir=True,
                    )
                ),
                stderr=subprocess.PIPE,
            )

    def test_fint_artifact_dir_failure(self) -> None:
        config = main_build.FuchsiaBuildConfig(
            rbe=True,
            resultstore="all",
            profile=True,
            tui=True,
            verbose=False,
            dry_run=False,
            auth_mode="auto",
            fint_params_path=pathlib.Path("/tmp/static.proto"),
            fint_context_path=pathlib.Path("/tmp/context.proto"),
            output_metadata_json=None,
        )
        context = main_build.FuchsiaBuildContext(
            source_dir=pathlib.Path("/tmp/fuchsia"),
            out_dir=pathlib.Path("/tmp/fuchsia/out/default"),
            build_dir=pathlib.Path("/tmp/fuchsia/out/default"),
            env={"USER": "fake-user"},
            config=config,
        )
        with mock.patch.object(
            context,
            "check_python_output",
            side_effect=subprocess.CalledProcessError(2, "cmd"),
        ):
            self.assertIsNone(context.fint_artifact_dir)

    def test_write_metadata_json_no_profile_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=True,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            # Force the context out_dir and build_dir paths to use the temp directory
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                invocation.write_metadata_json(output_json_path)
                with open(output_json_path) as f:
                    data = json.load(f)
                self.assertNotIn("build_profile", data)

    def test_write_metadata_json_empty_profile_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            build_profile_dir = log_dir / "build_profile"
            main_build.mkdir(build_profile_dir)

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=True,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            # Force the context out_dir and build_dir paths to use the temp directory
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                invocation.write_metadata_json(output_json_path)
                with open(output_json_path) as f:
                    data = json.load(f)
                self.assertNotIn("build_profile", data)

    def test_write_metadata_json_partial_profiles(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            build_profile_dir = log_dir / "build_profile"
            main_build.mkdir(build_profile_dir)

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=True,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            # Force the context out_dir and build_dir paths to use the temp directory
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                # 1. Only system_profile.json exists
                system_profile = build_profile_dir / "system_profile.json"
                main_build.write_text(system_profile, "{}")
                invocation.write_metadata_json(output_json_path)
                with open(output_json_path) as f:
                    data = json.load(f)
                self.assertIn("build_profile", data)
                self.assertIn("system_profile", data["build_profile"])
                self.assertNotIn("hardware_profile", data["build_profile"])

                # 2. Both exist
                hardware_profile = build_profile_dir / "hardware_profile.json"
                main_build.write_text(hardware_profile, "{}")
                invocation.write_metadata_json(output_json_path)
                with open(output_json_path) as f:
                    data = json.load(f)
                self.assertIn("build_profile", data)
                self.assertIn("system_profile", data["build_profile"])
                self.assertIn("hardware_profile", data["build_profile"])

    def test_write_metadata_json_with_bazel_logs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            bazel_logs_dir = log_dir / bazel_inv.BAZEL_LOGS_DIRNAME
            inv_dir = bazel_logs_dir / "invocation-20261001-143000--uuid"
            main_build.mkdir(inv_dir)
            main_build.write_text(inv_dir / "bazel_invocation", "bazel build")

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=False,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                invocation.write_metadata_json(output_json_path)
                with open(output_json_path) as f:
                    data = json.load(f)
                self.assertIn("bazel", data)
                self.assertEqual(
                    data["bazel"]["log_dir"], str(bazel_logs_dir.resolve())
                )
                self.assertIn(
                    "invocation-20261001-143000--uuid",
                    data["bazel"]["invocations"],
                )
                self.assertEqual(
                    data["bazel"]["invocations"][
                        "invocation-20261001-143000--uuid"
                    ],
                    ["bazel_invocation"],
                )

    def test_write_metadata_json_with_unsuccessful_actions_report(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=False,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            context.config.summarize_failures = True
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                assert invocation.wrap_context.tui is not None
                report_path = invocation.wrap_context.tui.artifacts[
                    top_build_wrap.ARTIFACT_UNSUCCESSFUL_ACTIONS
                ]
                summary_path = invocation.wrap_context.tui.artifacts[
                    top_build_wrap.ARTIFACT_FAILURE_SUMMARY
                ]
                self.assertEqual(
                    report_path,
                    log_dir
                    / top_build_wrap.UNSUCCESSFUL_ACTIONS_REPORT_RELPATH,
                )
                self.assertEqual(
                    summary_path,
                    log_dir / top_build_wrap.FAILURE_SUMMARY_RELPATH,
                )
                main_build.mkdir(report_path.parent)
                main_build.write_text(report_path, "{}")
                main_build.write_text(summary_path, "summary text")

                invocation.write_metadata_json(output_json_path)
                data = json.loads(output_json_path.read_text())
                self.assertIn("unsuccessful_actions", data)
                self.assertEqual(
                    data["unsuccessful_actions"], str(report_path.resolve())
                )
                self.assertIn("failure_summary", data)
                self.assertEqual(
                    data["failure_summary"],
                    str(summary_path.resolve()),
                )

    def test_write_metadata_json_with_python_forkserver(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            tmp_path = pathlib.Path(tmp_dir)
            log_dir = tmp_path / "logs"
            out_dir = tmp_path / "out"
            build_dir = tmp_path / "out/default"
            output_json_path = tmp_path / "metadata.json"

            main_build.mkdir(log_dir)
            main_build.mkdir(build_dir)
            main_build.mkdir(out_dir)

            context = self.create_context(
                env={"USER": "fake-user"},
                rbe=False,
                resultstore="none",
                profile=False,
                tui=False,
                verbose=False,
                dry_run=False,
                output_metadata_json=output_json_path,
            )
            context.config.python_forkserver = True
            context.out_dir = out_dir
            context.build_dir = build_dir

            invocation = main_build.BuildInvocation(context)
            with mock.patch.object(
                main_build.BuildInvocation,
                "log_dir",
                new_callable=mock.PropertyMock,
                return_value=log_dir,
            ):
                assert invocation.wrap_context.python_forkserver is not None
                log_path = invocation.wrap_context.python_forkserver.artifacts[
                    "log"
                ]
                stats_path = (
                    invocation.wrap_context.python_forkserver.artifacts["stats"]
                )
                main_build.mkdir(log_path.parent)
                main_build.write_text(log_path, "forkserver log\n")
                main_build.write_text(stats_path, '{"requests": 42}\n')

                invocation.write_metadata_json(output_json_path)
                data = json.loads(output_json_path.read_text())
                self.assertEqual(
                    data["python_forkserver"],
                    {
                        "log": str(log_path.resolve()),
                        "stats": str(stats_path.resolve()),
                    },
                )


class IterDirectoryFileMapTest(unittest.TestCase):
    def test_iter_directory_file_map_nonexistent_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            nonexistent = pathlib.Path(tmpdir) / "does_not_exist"
            entries = list(main_build._iter_directory_file_map(nonexistent))
            self.assertEqual(entries, [])

    def test_iter_directory_file_map_empty_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            empty_dir = pathlib.Path(tmpdir) / "empty"
            main_build.mkdir(empty_dir)
            entries = list(main_build._iter_directory_file_map(empty_dir))
            self.assertEqual(entries, [])

    def test_iter_directory_file_map_with_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root_dir = pathlib.Path(tmpdir) / "root"
            main_build.mkdir(root_dir)

            # Files in root directory should be skipped
            main_build.write_text(root_dir / "root_file.txt", "root")

            # Subdirectory with files
            sub1 = root_dir / "invocation-1"
            main_build.mkdir(sub1)
            main_build.write_text(sub1 / "bazel_invocation", "cmd")
            main_build.write_text(sub1 / "command.profile.gz", "profile")

            # Another subdirectory
            sub2 = root_dir / "invocation-2"
            main_build.mkdir(sub2)
            main_build.write_text(sub2 / "invocation.bazelrc", "rc")

            # Symlink to sub1 should be ignored
            (root_dir / "recent").symlink_to(sub1.name)

            entries = dict(main_build._iter_directory_file_map(root_dir))
            self.assertNotIn("recent", entries)
            self.assertEqual(
                entries["invocation-1"],
                ["bazel_invocation", "command.profile.gz"],
            )
            self.assertEqual(
                entries["invocation-2"],
                ["invocation.bazelrc"],
            )


class CollectBazelMetadataTest(unittest.TestCase):
    def test_collect_bazel_metadata_nonexistent(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            metadata = main_build._collect_bazel_metadata(log_dir)
            self.assertEqual(metadata, {})

    def test_collect_bazel_metadata_empty(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            bazel_logs = log_dir / "bazel_logs"
            main_build.mkdir(bazel_logs)
            metadata = main_build._collect_bazel_metadata(log_dir)
            self.assertEqual(metadata, {})

    def test_collect_bazel_metadata_with_invocations(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            bazel_logs = log_dir / "bazel_logs"
            inv_dir = bazel_logs / "invocation-20261001-143000--uuid"
            main_build.mkdir(inv_dir)
            main_build.write_text(inv_dir / "bazel_invocation", "build")
            main_build.write_text(inv_dir / "command.log", "console output")
            main_build.write_text(inv_dir / "invocation.bazelrc", "remote")

            metadata = main_build._collect_bazel_metadata(log_dir)
            self.assertEqual(
                metadata,
                {
                    "log_dir": str(bazel_logs.resolve()),
                    "invocations": {
                        "invocation-20261001-143000--uuid": [
                            "bazel_invocation",
                            "command.log",
                            "invocation.bazelrc",
                        ],
                    },
                },
            )


class CollectResultStoreMetadataTest(unittest.TestCase):
    def test_collect_resultstore_metadata_empty(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            rsproxy_log_dir = pathlib.Path(tmpdir) / "rsproxy_logs"
            metadata = main_build._collect_resultstore_metadata(rsproxy_log_dir)
            self.assertEqual(metadata, {})

    def test_collect_resultstore_metadata_empty_rsproxy_dir(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            rsproxy_log_dir = pathlib.Path(tmpdir) / "rsproxy_logs"
            main_build.mkdir(rsproxy_log_dir)
            metadata = main_build._collect_resultstore_metadata(rsproxy_log_dir)
            self.assertEqual(metadata, {})

    def test_collect_resultstore_metadata_with_logs(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            rsproxy_log_dir = log_dir / "rsproxy_logs"
            main_build.mkdir(rsproxy_log_dir)

            # Create mock direct rsproxy files
            rsproxy_info = rsproxy_log_dir / "rsproxy.INFO"
            rsproxy_err = rsproxy_log_dir / "rsproxy.ERROR"
            main_build.write_text(rsproxy_info, "info log")
            main_build.write_text(rsproxy_err, "error log")

            # Create nested subbuild rsproxy files
            subbuild_dir = rsproxy_log_dir / "my_subbuild"
            main_build.mkdir(subbuild_dir)
            subbuild_rsproxy_info = subbuild_dir / "rsproxy.INFO"
            main_build.write_text(subbuild_rsproxy_info, "subbuild info")

            # Create multi-level deeply nested subbuild rsproxy files
            deep_subbuild_dir = rsproxy_log_dir / "nested" / "deep_subbuild"
            main_build.mkdir(deep_subbuild_dir)
            deep_subbuild_rsproxy_info = deep_subbuild_dir / "rsproxy.INFO"
            main_build.write_text(
                deep_subbuild_rsproxy_info, "deep subbuild info"
            )

            # Create unrelated file matching rsproxy.* pattern that should be ignored
            main_build.write_text(
                rsproxy_log_dir / "rsproxy.other.log", "unrelated"
            )

            metadata = main_build._collect_resultstore_metadata(rsproxy_log_dir)

            self.assertIn("diagnostic_logs", metadata)
            diagnostic_logs = metadata["diagnostic_logs"]
            assert isinstance(diagnostic_logs, dict)
            self.assertEqual(
                diagnostic_logs["rsproxy.INFO"],
                str(rsproxy_info.resolve()),
            )
            self.assertEqual(
                diagnostic_logs["rsproxy.ERROR"],
                str(rsproxy_err.resolve()),
            )
            self.assertNotIn("rsproxy.WARNING", diagnostic_logs)
            self.assertNotIn("rsproxy.other.log", diagnostic_logs)

            # Verify subbuild nested logs are captured
            self.assertEqual(
                diagnostic_logs["my_subbuild/rsproxy.INFO"],
                str(subbuild_rsproxy_info.resolve()),
            )
            # Verify multi-level nested subbuild logs are captured recursively
            self.assertEqual(
                diagnostic_logs["nested/deep_subbuild/rsproxy.INFO"],
                str(deep_subbuild_rsproxy_info.resolve()),
            )


class CollectTimeoutMetadataTest(MainBuildTestBase):
    def test_collect_timeout_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            timeout_dir = log_dir / main_build.TIMEOUT_LOGS_DIR
            main_build.mkdir(timeout_dir)
            (timeout_dir / "pstree_drain.json").write_text(
                "{}", encoding="utf-8"
            )

            metadata = main_build._collect_timeout_metadata(log_dir)
            self.assertIsNotNone(metadata)
            assert metadata is not None
            self.assertEqual(metadata.log_dir, str(timeout_dir.resolve()))
            self.assertEqual(metadata.snapshots, ["pstree_drain.json"])

    def test_collect_timeout_metadata_empty(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            self.assertIsNone(main_build._collect_timeout_metadata(log_dir))

    def test_collect_timeout_metadata_excludes_py_forkserver(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            timeout_dir = log_dir / main_build.TIMEOUT_LOGS_DIR
            main_build.mkdir(timeout_dir)
            snapshot: dict[str, Any] = {
                "pid": 100,
                "ppid": 1,
                "comm": "ninja",
                "state": "S",
                "cmdline": ["ninja", "-C", "out/default"],
                "children": [
                    {
                        "pid": 101,
                        "ppid": 100,
                        "comm": "py_forkserver",
                        "state": "S",
                        "cmdline": ["python3", "-S", "server.py"],
                        "children": [
                            {
                                "pid": 102,
                                "ppid": 101,
                                "comm": "py_forkserver",
                                "state": "S",
                                "cmdline": ["python3", "-S", "server.py"],
                                "children": [],
                            },
                            {
                                "pid": 103,
                                "ppid": 101,
                                "comm": "py_forkserver",
                                "state": "S",
                                "cmdline": ["python3", "-S", "server.py"],
                                "children": [
                                    {
                                        "pid": 104,
                                        "ppid": 103,
                                        "comm": "gen_meta.py",
                                        "state": "R",
                                        "cmdline": [
                                            "python3",
                                            "-S",
                                            "server.py",
                                        ],
                                        "children": [],
                                    }
                                ],
                            },
                        ],
                    },
                    {
                        "pid": 200,
                        "ppid": 100,
                        "comm": "rustc",
                        "state": "R",
                        "cmdline": ["rustc", "main.rs"],
                        "children": [],
                    },
                ],
            }
            (timeout_dir / "pstree_stop.json").write_text(
                json.dumps(snapshot), encoding="utf-8"
            )

            metadata = main_build._collect_timeout_metadata(log_dir)
            self.assertIsNotNone(metadata)
            assert metadata is not None
            self.assertEqual(metadata.total_leaf_processes, 3)
            self.assertEqual(metadata.total_matching_processes, 2)
            joined = "\n".join(metadata.active_processes)
            self.assertNotIn("pid 102", joined)
            self.assertIn("pid 104", joined)
            self.assertIn("pid 200", joined)

    def test_write_metadata_json_triggers_fint_ingest(self) -> None:
        context = self.create_context()
        context.config.fint_context_path = pathlib.Path("/path/to/context.pb")
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            with (
                mock.patch.object(
                    invocation, "_run_fint_ingest_metadata"
                ) as mock_ingest,
                tempfile.TemporaryDirectory() as tmpdir,
            ):
                timeout_meta = main_build.build_timeout.TimeoutMetadata(
                    log_dir="/logs",
                    snapshots=["pstree_stop.json"],
                    active_processes=["[CPU] rustc (pid 1)"],
                    total_leaf_processes=1,
                )
                with mock.patch.object(
                    main_build,
                    "_collect_timeout_metadata",
                    return_value=timeout_meta,
                ):
                    out_path = pathlib.Path(tmpdir) / "output_metadata.json"
                    invocation.write_metadata_json(out_path)
                    mock_ingest.assert_called_once_with(out_path)

    def test_write_metadata_json_triggers_fint_ingest_on_failure_summary(
        self,
    ) -> None:
        """Verifies write_metadata_json triggers fint ingestion when failure_summary is present."""
        context = self.create_context()
        context.config.fint_context_path = pathlib.Path("/path/to/context.pb")
        context.config.summarize_failures = True
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            with (
                mock.patch.object(
                    invocation, "_run_fint_ingest_metadata"
                ) as mock_ingest,
                tempfile.TemporaryDirectory() as tmpdir,
            ):
                tmp_path = pathlib.Path(tmpdir)
                summary_file = tmp_path / "failure_summary.txt"
                summary_file.write_text("failure text")
                mock_tui = mock.Mock(
                    artifacts={
                        top_build_wrap.ARTIFACT_FAILURE_SUMMARY: summary_file
                    }
                )
                with mock.patch.object(
                    top_build_wrap.WrapContext,
                    "tui",
                    new_callable=mock.PropertyMock,
                    return_value=mock_tui,
                ):
                    out_path = tmp_path / "output_metadata.json"
                    invocation.write_metadata_json(out_path)
                    mock_ingest.assert_called_once_with(out_path)

    def test_write_metadata_json_ignores_empty_failure_summary(self) -> None:
        """Verifies empty failure_summary.txt is omitted from metadata and skips fint ingestion."""
        context = self.create_context()
        context.config.fint_context_path = pathlib.Path("/path/to/context.pb")
        context.config.summarize_failures = True
        with self.mock_invocation_context():
            invocation = main_build.BuildInvocation(context)
            with (
                mock.patch.object(
                    invocation, "_run_fint_ingest_metadata", autospec=True
                ) as mock_ingest,
                tempfile.TemporaryDirectory() as tmpdir,
            ):
                tmp_path = pathlib.Path(tmpdir)
                summary_file = tmp_path / "failure_summary.txt"
                summary_file.write_text("", encoding="utf-8")
                mock_tui = mock.Mock(
                    artifacts={
                        top_build_wrap.ARTIFACT_FAILURE_SUMMARY: summary_file
                    }
                )
                with mock.patch.object(
                    top_build_wrap.WrapContext,
                    "tui",
                    new_callable=mock.PropertyMock,
                    return_value=mock_tui,
                ):
                    out_path = tmp_path / "output_metadata.json"
                    invocation.write_metadata_json(out_path)
                    data = json.loads(out_path.read_text(encoding="utf-8"))
                    self.assertNotIn("failure_summary", data)
                    mock_ingest.assert_not_called()

    def test_run_fint_ingest_metadata(self) -> None:
        """Verifies _run_fint_ingest_metadata invokes fint_build.py with expected arguments."""
        context = self.create_context()
        context.config.fint_context_path = pathlib.Path("/path/to/context.pb")
        context.config.verbose = True
        invocation = main_build.BuildInvocation(context)
        with (
            mock.patch.object(pathlib.Path, "exists", return_value=True),
            mock.patch("subprocess.run") as mock_run,
        ):
            meta_path = pathlib.Path("/path/to/metadata.json")
            invocation._run_fint_ingest_metadata(meta_path)
            expected_cmd = context.fint_build_cmd_prefix + [
                "--context",
                "/path/to/context.pb",
                "--ingest-build-metadata",
                "/path/to/metadata.json",
                "--verbose",
            ]
            mock_run.assert_called_once_with(
                expected_cmd,
                check=True,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                timeout=15.0,
            )


if __name__ == "__main__":
    unittest.main()
