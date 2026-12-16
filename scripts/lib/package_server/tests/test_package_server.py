# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import json
import os
import signal
import tempfile
import time
import typing
import unittest
import unittest.mock as mock
from collections.abc import Awaitable
from pathlib import Path
from typing import Callable

import build_dir
import package_server
from async_utils.command import AsyncCommand, AsyncCommandError, CommandOutput


@dataclasses.dataclass(frozen=True)
class _UnsafePgidCase:
    name: str
    pid: object
    pgid: int
    set_pid: bool = True
    returncode: int | None = None
    getpgid_exc: type[BaseException] | None = None
    probe_exc: type[BaseException] | None = None
    expect_getpgid_called: bool = True


def _make_process_mock(
    *,
    returncode: int | None = None,
    spec_set: bool = True,
) -> mock.NonCallableMock:
    process_mock = mock.create_autospec(
        asyncio.subprocess.Process, instance=True, spec_set=spec_set
    )
    assert isinstance(process_mock, mock.NonCallableMock)
    process_mock.returncode = returncode
    return process_mock


def _command_line_with_prefix(
    prefix: str,
) -> Callable[..., tuple[str, ...]]:
    def _command_line(*args: str) -> tuple[str, ...]:
        return (prefix,) + args

    return _command_line


class TestPackageServer(unittest.IsolatedAsyncioTestCase):
    @mock.patch("package_server.lib.FxCmd")
    async def test_is_running_true(self, mock_fx_cmd: mock.Mock) -> None:
        cmd_mock = mock.Mock()
        process_mock = mock.Mock()
        process_mock.return_code = 0
        cmd_mock.run_to_completion = mock.AsyncMock(return_value=process_mock)
        # Configure start to be an async mock that returns cmd_mock
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        self.assertTrue(await package_server.is_running())
        mock_fx_cmd.return_value.start.assert_called_with(
            "is-package-server-running"
        )

    @mock.patch("package_server.lib.FxCmd")
    async def test_is_running_false(self, mock_fx_cmd: mock.Mock) -> None:
        cmd_mock = mock.Mock()
        process_mock = mock.Mock()
        process_mock.return_code = 1
        cmd_mock.run_to_completion = mock.AsyncMock(return_value=process_mock)
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        self.assertFalse(await package_server.is_running())

    @mock.patch("package_server.lib.is_running")
    async def test_wait_for_package_server_success(
        self, mock_is_running: mock.Mock
    ) -> None:
        mock_is_running.return_value = True
        process_mock = mock.Mock()
        process_mock.wait = mock.Mock(return_value=asyncio.Future())

        self.assertTrue(
            await package_server.wait_for_package_server(
                process_mock, timeout=1, interval=0.1
            )
        )

    @mock.patch("package_server.lib.is_running")
    async def test_wait_for_package_server_process_exits(
        self, mock_is_running: mock.Mock
    ) -> None:
        mock_is_running.return_value = False
        process_mock = mock.Mock()
        process_mock.wait = mock.AsyncMock(return_value=None)

        self.assertFalse(
            await package_server.wait_for_package_server(
                process_mock, timeout=1, interval=0.1
            )
        )

    @mock.patch("package_server.lib.is_running")
    async def test_wait_for_package_server_timeout(
        self,
        mock_is_running: mock.Mock,
    ) -> None:
        mock_is_running.return_value = False
        process_mock = mock.Mock()
        process_mock.wait = mock.Mock(return_value=asyncio.Future())

        self.assertFalse(
            await package_server.wait_for_package_server(
                process_mock, timeout=0.01, interval=0.001
            )
        )

    @mock.patch.object(package_server.lib, "is_running", autospec=True)
    async def test_wait_for_package_server_cancellation_cleans_up_tasks(
        self, mock_is_running: mock.Mock
    ) -> None:
        poll_started = asyncio.Event()
        process_wait_started = asyncio.Event()
        poll_cancelled = False
        process_wait_cancelled = False

        async def blocking_is_running() -> bool:
            nonlocal poll_cancelled
            poll_started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                poll_cancelled = True
                raise
            return False

        async def blocking_process_wait() -> int:
            nonlocal process_wait_cancelled
            process_wait_started.set()
            try:
                await asyncio.Event().wait()
            except asyncio.CancelledError:
                process_wait_cancelled = True
                raise
            return 0

        mock_is_running.side_effect = blocking_is_running
        process_mock = mock.create_autospec(
            asyncio.subprocess.Process, instance=True, spec_set=True
        )
        process_mock.wait.side_effect = blocking_process_wait

        wait_task = asyncio.create_task(
            package_server.wait_for_package_server(
                process_mock, timeout=10.0, interval=0.1
            )
        )
        await poll_started.wait()
        await process_wait_started.wait()
        wait_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await wait_task

        self.assertTrue(poll_cancelled)
        self.assertTrue(process_wait_cancelled)

    @mock.patch.object(package_server.lib, "is_running", autospec=True)
    async def test_wait_for_package_server_simultaneous_completion_priority(
        self, mock_is_running: mock.Mock
    ) -> None:
        mock_is_running.return_value = True
        process_mock = _make_process_mock()
        process_mock.wait = mock.AsyncMock(return_value=0)

        self.assertFalse(
            await package_server.wait_for_package_server(
                process_mock, timeout=1.0, interval=0.1
            )
        )

        mock_is_running.side_effect = build_dir.GetBuildDirectoryError(
            "probe failed"
        )
        with self.assertRaisesRegex(
            build_dir.GetBuildDirectoryError, "probe failed"
        ):
            await package_server.wait_for_package_server(
                process_mock, timeout=1.0, interval=0.1
            )

    @mock.patch.object(build_dir, "get_build_directory", autospec=True)
    @mock.patch.object(package_server.lib, "FfxCmd", autospec=True)
    async def test_get_arguments(
        self, mock_ffx_cmd: mock.Mock, mock_get_build_dir: mock.Mock
    ) -> None:
        mock_get_build_dir.return_value = Path("/some/out/dir")
        default_name = package_server.ephemeral_repository_name()

        args = await package_server.get_arguments()
        self.assertSequenceEqual(
            args,
            (
                "repository",
                "server",
                "start",
                "--foreground",
                "--address",
                "[::]:0",
                "--repository",
                default_name,
                "--repo-path",
                "/some/out/dir/amber-files",
                "--trusted-root",
                "/some/out/dir/amber-files/repository/9.root.json",
                "--alias",
                "fuchsia.com",
                "--alias",
                "chromium.org",
            ),
        )
        mock_ffx_cmd.assert_not_called()

    @mock.patch("package_server.lib.build_dir.get_build_directory")
    def test_ephemeral_repository_name(
        self, mock_get_build_dir: mock.Mock
    ) -> None:
        mock_get_build_dir.return_value = Path("/some/out/dir")
        name1 = package_server.ephemeral_repository_name()
        name2 = package_server.ephemeral_repository_name()
        fxtest_name = package_server.ephemeral_repository_name("fxtest")
        explicit_dir_name = package_server.ephemeral_repository_name(
            "fxtest", "/some/out/dir"
        )
        mock_get_build_dir.return_value = Path("/other/out/dir")
        name3 = package_server.ephemeral_repository_name()

        self.assertEqual(name1, name2)
        self.assertNotEqual(name1, name3)
        self.assertEqual(fxtest_name, explicit_dir_name)
        self.assertRegex(name1, r"^tmp-[0-9a-f]{16}$")
        self.assertRegex(fxtest_name, r"^fxtest-[0-9a-f]{16}$")
        self.assertEqual(name1.split("-", 1)[1], fxtest_name.split("-", 1)[1])

        with tempfile.TemporaryDirectory() as td:
            real_out = os.path.join(td, "real_out")
            os.makedirs(os.path.join(real_out, "amber-files"))
            link_out = os.path.join(td, "link_out")
            os.symlink(real_out, link_out)
            self.assertEqual(
                package_server.ephemeral_repository_name("fxtest", real_out),
                package_server.ephemeral_repository_name("fxtest", link_out),
            )

    @mock.patch.object(build_dir, "get_build_directory", autospec=True)
    async def test_get_arguments_explicit_port_and_background(
        self, mock_get_build_dir: mock.Mock
    ) -> None:
        mock_get_build_dir.return_value = Path("/some/out/dir")

        cases = (
            ("custom_name_default_port", "my-repo", 0, False, "--foreground"),
            ("explicit_port_background", "my-repo", 8084, True, "--background"),
        )
        for case_name, repo_name, port, background, mode_flag in cases:
            with self.subTest(case=case_name):
                args = await package_server.get_arguments(
                    name=repo_name, port=port, background=background
                )
                self.assertSequenceEqual(
                    args,
                    (
                        "repository",
                        "server",
                        "start",
                        mode_flag,
                        "--address",
                        f"[::]:{port}",
                        "--repository",
                        repo_name,
                        "--repo-path",
                        "/some/out/dir/amber-files",
                        "--trusted-root",
                        "/some/out/dir/amber-files/repository/9.root.json",
                        "--alias",
                        "fuchsia.com",
                        "--alias",
                        "chromium.org",
                    ),
                )

    @mock.patch("package_server.lib.build_dir.get_build_directory")
    def test_is_package_repository_built(
        self, mock_get_build_dir: mock.Mock
    ) -> None:
        mock_path = mock.MagicMock()
        mock_get_build_dir.return_value = mock_path
        repo_json = mock_path / "amber-files" / "repository" / "9.root.json"

        repo_json.is_file.return_value = True
        self.assertTrue(package_server.is_package_repository_built())

        repo_json.is_file.return_value = False
        self.assertFalse(package_server.is_package_repository_built())

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(
        package_server.lib,
        "_default_command_runner",
        autospec=True,
    )
    @mock.patch.object(
        package_server.lib, "is_package_repository_built", autospec=True
    )
    @mock.patch.object(
        package_server.lib, "wait_for_package_server", autospec=True
    )
    @mock.patch.object(package_server.lib, "get_arguments", autospec=True)
    @mock.patch.object(package_server.lib, "FfxCmd", autospec=True)
    @mock.patch.object(package_server.lib, "FxCmd", autospec=True)
    @mock.patch.object(package_server.lib, "time", wraps=time)
    @mock.patch.object(package_server.lib, "asyncio", wraps=asyncio)
    async def test_start_success(
        self,
        mock_asyncio: mock.Mock,
        mock_time: mock.Mock,
        mock_fx_cmd: mock.Mock,
        mock_ffx_cmd: mock.Mock,
        mock_get_arguments: mock.Mock,
        mock_wait: mock.Mock,
        mock_is_built: mock.Mock,
        mock_default_runner: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        mock_time.monotonic.return_value = 100.0
        mock_is_built.return_value = True
        mock_wait.return_value = True
        mock_get_arguments.return_value = ("arg1", "arg2")
        runner = mock.AsyncMock(
            return_value=CommandOutput(
                json.dumps({"ok": {"data": []}}), "", 0, 0.1, None
            )
        )
        mock_default_runner.return_value = runner
        mock_ffx_cmd.return_value.command_line.side_effect = (
            _command_line_with_prefix("ffx")
        )
        mock_fx_cmd.return_value.command_line.side_effect = (
            _command_line_with_prefix("fx")
        )
        server_process_mock = mock.Mock()
        mock_asyncio.CancelledError = asyncio.CancelledError
        mock_asyncio.subprocess = asyncio.subprocess
        mock_exec = mock.create_autospec(
            asyncio.create_subprocess_exec,
            return_value=server_process_mock,
        )
        mock_asyncio.create_subprocess_exec = mock_exec

        with self.subTest(case="default_name"):
            self.assertEqual(await package_server.start(), server_process_mock)
            mock_get_arguments.assert_called_once_with(
                package_server.ephemeral_repository_name()
            )
            mock_default_runner.assert_called_once_with()
            runner.assert_awaited_once_with(
                "ffx",
                "--machine",
                "json",
                "repository",
                "server",
                "list",
                timeout=15.0,
                quiet_mode=True,
            )
            mock_ffx_cmd.return_value.command_line.assert_called_with(
                "arg1", "arg2"
            )
            mock_fx_cmd.return_value.command_line.assert_called_with(
                "ffx", "arg1", "arg2"
            )
            mock_exec.assert_called_with(
                "fx",
                "ffx",
                "arg1",
                "arg2",
                stdout=asyncio.subprocess.DEVNULL,
                stderr=asyncio.subprocess.DEVNULL,
                start_new_session=True,
            )
            mock_wait.assert_called_with(server_process_mock, 30, 0.2)

        mock_get_arguments.reset_mock()
        runner.reset_mock()
        with self.subTest(case="explicit_name"):
            self.assertEqual(
                await package_server.start(name="custom"),
                server_process_mock,
            )
            mock_get_arguments.assert_called_once_with("custom")
            runner.assert_awaited_once_with(
                "ffx",
                "--machine",
                "json",
                "repository",
                "server",
                "list",
                timeout=15.0,
                quiet_mode=True,
            )

    @mock.patch("package_server.lib.is_package_repository_built")
    async def test_start_fails_when_repo_not_built(
        self,
        mock_is_built: mock.Mock,
    ) -> None:
        mock_is_built.return_value = False
        with self.assertRaisesRegex(
            package_server.PackageServingException,
            "The package repository is not built!",
        ):
            await package_server.start()

    @mock.patch("package_server.lib.FfxCmd")
    async def test_stop(self, mock_ffx_cmd: mock.Mock) -> None:
        cmd_mock = mock.Mock()
        output = CommandOutput("", "", 0, 0.1, None)
        cmd_mock.run_to_completion = mock.AsyncMock(return_value=output)
        mock_ffx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        self.assertEqual(await package_server.stop(name="my-repo"), output)
        mock_ffx_cmd.return_value.start.assert_called_with(
            "repository",
            "server",
            "stop",
            "my-repo",
        )
        cmd_mock.run_to_completion.assert_called()

    @mock.patch("package_server.lib.FfxCmd")
    async def test_stop_all(self, mock_ffx_cmd: mock.Mock) -> None:
        cmd_mock = mock.Mock()
        output = CommandOutput("", "", 0, 0.1, None)
        cmd_mock.run_to_completion = mock.AsyncMock(return_value=output)
        mock_ffx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        self.assertEqual(await package_server.stop(), output)
        mock_ffx_cmd.return_value.start.assert_called_with(
            "repository",
            "server",
            "stop",
        )
        cmd_mock.run_to_completion.assert_called()

    @mock.patch.object(
        package_server.lib, "FfxCmd", autospec=True, spec_set=True
    )
    async def test_stop_cancellation_kills_process(
        self, mock_ffx_cmd: mock.Mock
    ) -> None:
        wait_started = asyncio.Event()

        async def hang_forever() -> CommandOutput:
            wait_started.set()
            await asyncio.Future()
            return CommandOutput("", "", 0, 0.0, None)

        started_proc = mock.create_autospec(
            AsyncCommand, instance=True, spec_set=True
        )
        started_proc.run_to_completion.side_effect = hang_forever
        mock_ffx_cmd.return_value.start.return_value = started_proc

        stop_task = asyncio.create_task(package_server.stop("my-repo"))
        await wait_started.wait()
        stop_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await stop_task

        started_proc.kill.assert_called_once_with()

    @mock.patch("package_server.lib.FxCmd")
    async def test_deregister(self, mock_fx_cmd: mock.Mock) -> None:
        cmd_mock = mock.Mock()
        output = CommandOutput("", "", 0, 0.1, None)
        cmd_mock.run_to_completion = mock.AsyncMock(return_value=output)
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        self.assertEqual(
            await package_server.deregister(name="my-repo"),
            output,
        )
        mock_fx_cmd.assert_called_once_with(build_directory=None, timeout=5.0)
        mock_fx_cmd.return_value.start.assert_called_once_with(
            "ffx",
            "target",
            "repository",
            "deregister",
            "-r",
            "my-repo",
        )

    @mock.patch("package_server.lib.is_running")
    async def test_run_and_stop_on_exit_already_running(
        self,
        mock_is_running: mock.Mock,
    ) -> None:
        mock_is_running.return_value = True
        async with package_server.run_and_stop_on_exit():
            pass
        mock_is_running.assert_called()

    @mock.patch(
        "package_server.lib.build_dir.get_build_directory",
        return_value=Path("/some/out/dir"),
    )
    @mock.patch("package_server.lib.deregister")
    @mock.patch(
        "package_server.lib.stop",
        return_value=CommandOutput("", "", 0, 0.0, None),
    )
    @mock.patch("package_server.lib.start")
    @mock.patch("package_server.lib.is_running")
    async def test_run_and_stop_on_exit_starts_and_stops(
        self,
        mock_is_running: mock.Mock,
        mock_start: mock.Mock,
        mock_stop: mock.Mock,
        mock_deregister: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        mock_is_running.return_value = False
        process_mock = mock.Mock()
        process_mock.returncode = None
        process_mock.terminate = mock.Mock()
        process_mock.wait = mock.AsyncMock(return_value=None)
        mock_start.return_value = process_mock

        async with package_server.run_and_stop_on_exit():
            pass

        expected_repo_name = package_server.ephemeral_repository_name()
        mock_is_running.assert_called()
        mock_start.assert_called_once_with(expected_repo_name)
        mock_deregister.assert_called_once_with(expected_repo_name)
        mock_stop.assert_called_once_with(expected_repo_name)

        process_mock.terminate.assert_called()
        process_mock.wait.assert_called()

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(package_server.lib, "deregister", autospec=True)
    @mock.patch.object(
        package_server.lib,
        "stop",
        autospec=True,
        return_value=CommandOutput("", "", 0, 0.0, None),
    )
    @mock.patch.object(package_server.lib, "start", autospec=True)
    @mock.patch.object(package_server.lib, "is_running", autospec=True)
    async def test_run_and_stop_on_exit_stops_when_server_already_exited(
        self,
        mock_is_running: mock.Mock,
        mock_start: mock.Mock,
        mock_stop: mock.Mock,
        mock_deregister: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        mock_is_running.return_value = False
        process_mock = _make_process_mock()
        process_mock.returncode = 1
        process_mock.terminate.side_effect = ProcessLookupError
        mock_start.return_value = process_mock

        async with package_server.run_and_stop_on_exit():
            pass

        expected_repo_name = package_server.ephemeral_repository_name()
        mock_deregister.assert_awaited_once_with(expected_repo_name)
        mock_stop.assert_awaited_once_with(expected_repo_name)
        process_mock.terminate.assert_not_called()
        process_mock.wait.assert_not_awaited()

    @mock.patch(
        "package_server.lib.build_dir.get_build_directory",
        return_value=Path("/some/out/dir"),
    )
    @mock.patch("package_server.lib.start")
    @mock.patch("package_server.lib.is_running")
    async def test_run_and_stop_on_exit_failure(
        self,
        mock_is_running: mock.Mock,
        mock_start: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        mock_is_running.return_value = False
        mock_start.side_effect = package_server.PackageServingException("fail")

        with self.assertRaises(package_server.PackageServingCLIException):
            async with package_server.run_and_stop_on_exit():
                pass

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(package_server.lib, "deregister", autospec=True)
    @mock.patch.object(
        package_server.lib,
        "stop",
        autospec=True,
        return_value=CommandOutput("", "", 0, 0.0, None),
    )
    @mock.patch.object(package_server.lib, "start", autospec=True)
    @mock.patch.object(package_server.lib, "is_running", autospec=True)
    async def test_run_and_stop_on_exit_cleans_up_on_body_or_deregister_failure(
        self,
        mock_is_running: mock.Mock,
        mock_start: mock.Mock,
        mock_stop: mock.Mock,
        mock_deregister: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        mock_is_running.return_value = False
        expected_repo_name = package_server.ephemeral_repository_name()
        cases = (
            ("body_runtime_error", "body", RuntimeError("body failed")),
            ("body_cancelled", "body", asyncio.CancelledError()),
            (
                "deregister_get_build_dir_error",
                "deregister",
                build_dir.GetBuildDirectoryError("deregister failed"),
            ),
            (
                "deregister_cancelled",
                "deregister",
                asyncio.CancelledError(),
            ),
        )
        for case_name, failure_site, exc in cases:
            with self.subTest(case=case_name):
                mock_deregister.reset_mock()
                mock_deregister.side_effect = (
                    exc if failure_site == "deregister" else None
                )
                mock_stop.reset_mock()
                process_mock = _make_process_mock()
                mock_start.return_value = process_mock

                with self.assertRaises(type(exc)):
                    async with package_server.run_and_stop_on_exit():
                        if failure_site == "body":
                            raise exc

                mock_deregister.assert_awaited_once_with(expected_repo_name)
                process_mock.terminate.assert_called_once_with()
                process_mock.wait.assert_awaited_once_with()
                mock_stop.assert_awaited_once_with(expected_repo_name)

    async def test_get_registered_fuchsia_repo_names(self) -> None:
        payload = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "fuchsia-pkg://devhost",
                            "aliases": ["fuchsia.com"],
                        },
                        {"name": "fuchsia.com", "aliases": []},
                        {"name": "", "aliases": ["fuchsia.com"]},
                        {"name": "fuchsia-pkg://", "aliases": ["fuchsia.com"]},
                        {"name": "other-repo", "aliases": ["other.com"]},
                        "unexpected-string-entry",
                        {"name": None, "aliases": ["fuchsia.com"]},
                        {"name": 123, "aliases": ["fuchsia.com"]},
                        {"name": "null-aliases", "aliases": None},
                        {"name": "str-aliases", "aliases": "fuchsia.com"},
                    ]
                }
            }
        )
        runner = mock.AsyncMock(
            return_value=CommandOutput(payload, "", 0, 0.1, None)
        )
        names = await package_server.get_registered_fuchsia_repo_names(
            timeout=5.0, run_command=runner
        )
        self.assertEqual(names, frozenset({"devhost", "fuchsia.com"}))
        runner.assert_awaited_once_with(
            "ffx",
            "--machine",
            "json",
            "target",
            "repository",
            "list",
            timeout=5.0,
            quiet_mode=True,
        )

        await self._assert_ffx_machine_list_errors(
            lambda bad_runner: package_server.get_registered_fuchsia_repo_names(
                run_command=bad_runner
            ),
            description="target package repositories",
            cmd_label="ffx target repository list",
        )

    async def test_registered_repo_helpers_accept_magic_mock_command_output(
        self,
    ) -> None:
        payload = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "devhost",
                            "aliases": ["fuchsia.com"],
                        }
                    ]
                }
            }
        )
        runner = mock.AsyncMock(
            return_value=mock.MagicMock(return_code=0, stdout=payload)
        )
        self.assertEqual(
            await package_server.get_registered_fuchsia_repo_names(
                run_command=runner
            ),
            frozenset({"devhost"}),
        )
        self.assertTrue(
            await package_server.is_fuchsia_repo_registered_on_device(
                repo_name="devhost",
                run_command=runner,
            )
        )

    async def test_is_fuchsia_repo_registered_on_device_empty_list(
        self,
    ) -> None:
        runner = mock.AsyncMock(
            return_value=CommandOutput(
                json.dumps({"ok": {"data": []}}), "", 0, 0.1, None
            )
        )
        self.assertFalse(
            await package_server.is_fuchsia_repo_registered_on_device(
                run_command=runner
            )
        )

    async def test_is_connected_to_device(self) -> None:
        runner = mock.AsyncMock(
            side_effect=[
                CommandOutput("ok", "", 0, 0.1, None),
                CommandOutput(
                    json.dumps(
                        {
                            "ok": {
                                "data": [
                                    {
                                        "name": "devhost",
                                        "aliases": ["fuchsia.com"],
                                    }
                                ]
                            }
                        }
                    ),
                    "",
                    0,
                    0.1,
                    None,
                ),
            ]
        )
        self.assertTrue(
            await package_server.is_connected_to_device(run_command=runner)
        )
        self.assertEqual(runner.call_count, 2)

        runner_not_running = mock.AsyncMock(
            return_value=CommandOutput("", "", 1, 0.1, None)
        )
        self.assertFalse(
            await package_server.is_connected_to_device(
                run_command=runner_not_running
            )
        )
        self.assertEqual(runner_not_running.call_count, 1)

        runner_bad_json = mock.AsyncMock(
            side_effect=[
                CommandOutput("ok", "", 0, 0.1, None),
                CommandOutput("not json", "", 0, 0.1, None),
            ]
        )
        self.assertFalse(
            await package_server.is_connected_to_device(
                run_command=runner_bad_json
            )
        )
        self.assertEqual(runner_bad_json.call_count, 2)

    async def test_wait_for_registration(self) -> None:
        stale_output = json.dumps(
            {
                "ok": {
                    "data": [{"name": "stale-repo", "aliases": ["fuchsia.com"]}]
                }
            }
        )
        registered_output = json.dumps(
            {
                "ok": {
                    "data": [
                        {"name": "stale-repo", "aliases": ["fuchsia.com"]},
                        {"name": "fxtest-1234", "aliases": ["fuchsia.com"]},
                    ]
                }
            }
        )
        runner = mock.AsyncMock(
            side_effect=[
                CommandOutput(stale_output, "", 0, 0.1, None),
                CommandOutput(registered_output, "", 0, 0.1, None),
            ]
        )
        with mock.patch("asyncio.sleep", new_callable=mock.AsyncMock):
            self.assertTrue(
                await package_server.wait_for_registration(
                    repo_name="fxtest-1234", run_command=runner
                )
            )
        self.assertEqual(runner.call_count, 2)

        runner_exhausted = mock.AsyncMock(
            return_value=CommandOutput(stale_output, "", 0, 0.1, None)
        )
        with mock.patch("asyncio.sleep", new_callable=mock.AsyncMock):
            self.assertFalse(
                await package_server.wait_for_registration(
                    repo_name="fxtest-1234",
                    retries=3,
                    run_command=runner_exhausted,
                )
            )
        self.assertEqual(runner_exhausted.call_count, 3)

    async def test_wait_for_registration_fails_fast_when_server_has_exited(
        self,
    ) -> None:
        async def exits_with_stderr() -> CommandOutput | None:
            return CommandOutput("", "missing manifest\n", 1, 0.1, None)

        async def exits_with_stdout_only() -> CommandOutput | None:
            return CommandOutput("unexpected early stdout\n", "", 0, 0.1, None)

        async def exits_with_both_streams() -> CommandOutput | None:
            return CommandOutput(
                "build failed\n", "foreground mode\n", 1, 0.1, None
            )

        async def fails_to_start() -> CommandOutput | None:
            return None

        async def is_cancelled() -> CommandOutput | None:
            raise asyncio.CancelledError()

        async def raises_error() -> CommandOutput | None:
            raise RuntimeError("serve boom")

        cases = (
            (exits_with_stderr, r"(?s)code 1:.*missing manifest"),
            (exits_with_stdout_only, r"(?s)code 0:.*unexpected early stdout"),
            (
                exits_with_both_streams,
                r"code 1:\nforeground mode\nbuild failed$",
            ),
            (fails_to_start, r"failed to start"),
            (is_cancelled, r"cancelled"),
            (raises_error, r"serve boom"),
        )
        for server, message_pattern in cases:
            with self.subTest(message_pattern=message_pattern):
                server_task = asyncio.create_task(server())
                await asyncio.wait((server_task,))
                runner = mock.AsyncMock()
                with self.assertRaisesRegex(
                    package_server.PackageServingException, message_pattern
                ):
                    await package_server.wait_for_registration(
                        repo_name="fxtest-1234",
                        run_command=runner,
                        server_task=server_task,
                    )
                runner.assert_not_called()

    async def test_wait_for_registration_fails_fast_on_exit_while_waiting(
        self,
    ) -> None:
        probe_done = asyncio.Event()

        async def probe_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            probe_done.set()
            return CommandOutput(
                json.dumps({"ok": {"data": []}}), "", 0, 0.1, None
            )

        async def exits_after_first_probe() -> CommandOutput | None:
            await probe_done.wait()
            return CommandOutput("", "server crashed\n", 2, 0.1, None)

        runner = mock.AsyncMock(side_effect=probe_runner)
        server_task = asyncio.create_task(exits_after_first_probe())
        with self.assertRaisesRegex(
            package_server.PackageServingException,
            r"(?s)code 2:.*server crashed",
        ):
            # The outer timeout is shorter than `interval`, so the test fails
            # instead of sleeping if the exit is not noticed.
            await asyncio.wait_for(
                package_server.wait_for_registration(
                    repo_name="fxtest-1234",
                    retries=1,
                    interval=60.0,
                    run_command=runner,
                    server_task=server_task,
                ),
                timeout=2.0,
            )
        self.assertEqual(runner.call_count, 1)

    async def test_wait_for_registration_fails_fast_on_exit_during_probe(
        self,
    ) -> None:
        probe_started = asyncio.Event()

        async def exits_during_probe() -> CommandOutput | None:
            await probe_started.wait()
            return CommandOutput("", "server crashed\n", 2, 0.1, None)

        server_task = asyncio.create_task(exits_during_probe())

        async def probe_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            probe_started.set()
            await asyncio.wait((server_task,))
            # The answer is stale: the server was running when it was taken.
            registered = [{"name": "fxtest-1234", "aliases": ["fuchsia.com"]}]
            return CommandOutput(
                json.dumps({"ok": {"data": registered}}), "", 0, 0.1, None
            )

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            r"(?s)code 2:.*server crashed",
        ):
            await package_server.wait_for_registration(
                repo_name="fxtest-1234",
                run_command=probe_runner,
                server_task=server_task,
            )

    async def test_serve_lifecycle_and_warnings(self) -> None:
        events: list[str] = []
        warnings: list[str] = []
        serve_abort_signal: asyncio.Event | None = None
        deregister_calls = 0

        async def fake_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            nonlocal serve_abort_signal, deregister_calls
            if "deregister" in args:
                deregister_calls += 1
                events.append(f"deregister_{deregister_calls}")
                # Fail on teardown deregistration to exercise warning callback.
                rc = 0 if deregister_calls == 1 else 1
                return CommandOutput("", "", rc, 0.1, None)
            if "serve" in args:
                events.append("serve")
                serve_abort_signal = kwargs.get("abort_signal")
                if serve_abort_signal is not None:
                    await serve_abort_signal.wait()
                return CommandOutput("", "", 0, 0.1, None)
            return CommandOutput("", "", 0, 0.1, None)

        task, cancel_event = await package_server.serve(
            name="fxtest-1234",
            run_command=fake_runner,
            on_warning=warnings.append,
        )
        cancel_event.set()
        serve_output = await task

        self.assertEqual(serve_output, CommandOutput("", "", 0, 0.1, None))
        self.assertEqual(events, ["deregister_1", "serve", "deregister_2"])
        self.assertIsNotNone(serve_abort_signal)
        assert serve_abort_signal is not None
        self.assertTrue(serve_abort_signal.is_set())
        self.assertEqual(len(warnings), 1)
        self.assertIn(
            "Failed to deregister temporary package repository fxtest-1234",
            warnings[0],
        )

    async def test_serve_task_finishes_when_server_exits_on_its_own(
        self,
    ) -> None:
        exit_output = CommandOutput(
            "", "package manifest does not exist\n", 1, 0.1, None
        )
        deregister_calls = 0

        async def fake_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            nonlocal deregister_calls
            if "serve" in args:
                return exit_output
            if "deregister" in args:
                deregister_calls += 1
            return CommandOutput("", "", 0, 0.1, None)

        task, _cancel_event = await package_server.serve(
            name="fxtest-1234", run_command=fake_runner
        )
        # The timeout only bounds the test if the exit is not noticed.
        serve_output = await asyncio.wait_for(task, timeout=1.0)

        self.assertEqual(serve_output, exit_output)
        # Once for a stale registration and once after the server exited.
        self.assertEqual(deregister_calls, 2)

    @mock.patch("package_server.lib.FxCmd")
    async def test_serve_forwards_build_directory_to_default_runner(
        self, mock_fx_cmd: mock.Mock
    ) -> None:
        cmd_mock = mock.Mock()
        cmd_mock.terminate = mock.Mock()
        cmd_mock.kill = mock.Mock()
        cmd_mock.run_to_completion = mock.AsyncMock(
            return_value=CommandOutput("", "", 0, 0.1, None)
        )
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        task, cancel_event = await package_server.serve(
            prefix="fxtest",
            build_directory=Path("/custom/out/dir"),
        )
        cancel_event.set()
        await task

        for call in mock_fx_cmd.call_args_list:
            self.assertEqual(
                call.kwargs.get("build_directory"), "/custom/out/dir"
            )

    async def test_serve_stop_timeout_emits_warning(self) -> None:
        warnings: list[str] = []
        serve_cancelled = False

        async def hanging_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            nonlocal serve_cancelled
            if "serve" in args:
                try:
                    await asyncio.Future()
                except asyncio.CancelledError:
                    serve_cancelled = True
                    raise
            return CommandOutput("", "", 0, 0.1, None)

        with mock.patch(
            "package_server.lib._DEFAULT_SERVER_STOP_TIMEOUT", 0.01
        ):
            task, cancel_event = await package_server.serve(
                name="fxtest-1234",
                run_command=hanging_runner,
                on_warning=warnings.append,
            )
            cancel_event.set()
            await task

        self.assertTrue(serve_cancelled)
        self.assertEqual(len(warnings), 1)
        self.assertIn(
            "Timed out waiting for temporary package server (fxtest-1234) to stop.",
            warnings[0],
        )

    async def test_serve_forwards_optional_address(self) -> None:
        recorded_serve_args: list[tuple[str, ...]] = []

        async def fake_runner(
            *args: str, **kwargs: typing.Any
        ) -> CommandOutput | None:
            if args and args[0] == "serve":
                recorded_serve_args.append(args)
                abort_signal = kwargs.get("abort_signal")
                if abort_signal is not None:
                    await abort_signal.wait()
            return CommandOutput("", "", 0, 0.1, None)

        with self.subTest(case="default_no_address"):
            recorded_serve_args.clear()
            task, cancel_event = await package_server.serve(
                name="fxtest-default",
                run_command=fake_runner,
            )
            cancel_event.set()
            await task
            self.assertSequenceEqual(
                recorded_serve_args,
                (("serve", "-l", "0", "--name", "fxtest-default"),),
            )

        valid_cases = (
            ("ipv4_loopback", "127.0.0.1", "127.0.0.1"),
            ("ipv4_whitespace_stripped", "  127.0.0.1 \n", "127.0.0.1"),
            ("bare_ipv6_loopback", "::1", "[::1]"),
            ("bare_ipv6_unspecified", "::", "[::]"),
            (
                "bare_ipv6_whitespace_stripped",
                "  2001:db8::1  ",
                "[2001:db8::1]",
            ),
            ("bracketed_ipv6_loopback", "[::1]", "[::1]"),
            ("bracketed_ipv6_whitespace_stripped", " [::] ", "[::]"),
        )
        for case_name, raw_address, expected_address in valid_cases:
            with self.subTest(case=case_name):
                recorded_serve_args.clear()
                task, cancel_event = await package_server.serve(
                    name="fxtest-addr",
                    address=raw_address,
                    run_command=fake_runner,
                )
                cancel_event.set()
                await task
                self.assertSequenceEqual(
                    recorded_serve_args,
                    (
                        (
                            "serve",
                            "--address",
                            expected_address,
                            "-l",
                            "0",
                            "--name",
                            "fxtest-addr",
                        ),
                    ),
                )

        invalid_cases = (
            ("empty", "", "address must be a non-empty bind address"),
            (
                "whitespace_only",
                "   \t\n ",
                "address must be a non-empty bind address",
            ),
            ("hostname", "localhost", "valid IPv4 or IPv6 bind address"),
            (
                "ipv4_with_port",
                "127.0.0.1:8083",
                "valid IPv4 or IPv6 bind address",
            ),
            (
                "bracketed_ipv4",
                "[127.0.0.1]",
                "valid IPv4 or IPv6 bind address",
            ),
            (
                "unmatched_left_bracket",
                "[::1",
                "valid IPv4 or IPv6 bind address",
            ),
            (
                "unmatched_right_bracket",
                "::1]",
                "valid IPv4 or IPv6 bind address",
            ),
            ("garbage", "not-an-ip", "valid IPv4 or IPv6 bind address"),
            (
                "bare_ipv6_scope_id",
                "fe80::1%eth0",
                "must not include an IPv6 scope ID",
            ),
            (
                "bracketed_ipv6_scope_id",
                "[fe80::1%eth0]",
                "must not include an IPv6 scope ID",
            ),
        )
        for case_name, bad_address, expected_regex in invalid_cases:
            with self.subTest(case=case_name):
                with self.assertRaisesRegex(ValueError, expected_regex):
                    await package_server.serve(
                        name="fxtest-invalid",
                        address=bad_address,
                        run_command=fake_runner,
                    )

    @mock.patch("package_server.lib.FxCmd")
    async def test_default_command_runner_abort_signal_terminates_and_kills(
        self, mock_fx_cmd: mock.Mock
    ) -> None:
        runner_done = asyncio.Event()
        cmd_mock = mock.Mock()

        async def wait_until_killed() -> CommandOutput:
            await runner_done.wait()
            return CommandOutput("", "", -9, 0.1, None)

        cmd_mock.terminate = mock.Mock()
        cmd_mock.kill = mock.Mock(side_effect=runner_done.set)
        cmd_mock.run_to_completion = mock.AsyncMock(
            side_effect=wait_until_killed
        )
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        abort_signal = asyncio.Event()
        runner = package_server.lib._default_command_runner()
        with mock.patch("package_server.lib._DEFAULT_ABORT_GRACE_PERIOD", 0.01):
            run_task = asyncio.create_task(
                runner("serve", "-l", "0", abort_signal=abort_signal)
            )
            await asyncio.sleep(0)
            abort_signal.set()
            await run_task

        mock_fx_cmd.return_value.start.assert_called_once_with(
            "serve", "-l", "0"
        )
        cmd_mock.terminate.assert_called_once()
        cmd_mock.kill.assert_called_once()

    @mock.patch("package_server.lib.FxCmd")
    async def test_default_command_runner_cancellation_kills_process(
        self, mock_fx_cmd: mock.Mock
    ) -> None:
        async def never_finishes() -> CommandOutput:
            await asyncio.Future()
            return CommandOutput("", "", 0, 0.1, None)

        cmd_mock = mock.Mock()
        cmd_mock.kill = mock.Mock()
        cmd_mock.run_to_completion = mock.AsyncMock(side_effect=never_finishes)
        mock_fx_cmd.return_value.start = mock.AsyncMock(return_value=cmd_mock)

        runner = package_server.lib._default_command_runner()
        run_task = asyncio.create_task(runner("serve", "-l", "0"))
        await asyncio.sleep(0)
        run_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await run_task

        cmd_mock.kill.assert_called_once()

    @mock.patch("package_server.lib.FxCmd")
    async def test_default_command_runner_handles_async_command_error(
        self, mock_fx_cmd: mock.Mock
    ) -> None:
        mock_fx_cmd.return_value.start = mock.AsyncMock(
            side_effect=AsyncCommandError("failed")
        )
        runner = package_server.lib._default_command_runner()
        self.assertIsNone(await runner("is-package-server-running"))

    async def test_get_running_server_names_matches_canonical_path(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            real_out = os.path.join(td, "real_out")
            amber_dir = os.path.join(real_out, "amber-files")
            os.makedirs(amber_dir)
            link_out = os.path.join(td, "link_out")
            os.symlink(real_out, link_out)
            other_amber = os.path.join(td, "other_out", "amber-files")
            os.makedirs(other_amber)

            payload = json.dumps(
                {
                    "ok": {
                        "data": [
                            {
                                "name": "devhost",
                                "repo_path": {"file": f"{amber_dir}/"},
                            },
                            {
                                "name": "zxdb-1234",
                                "repo_path": {
                                    "file": os.path.join(
                                        link_out, "amber-files"
                                    )
                                },
                            },
                            {
                                "name": "other-server",
                                "repo_path": {"file": other_amber},
                            },
                            {"name": "", "repo_path": {"file": amber_dir}},
                            {"name": "missing-path"},
                            "unexpected-string-entry",
                        ]
                    }
                }
            )
            runner = mock.AsyncMock(
                return_value=CommandOutput(payload, "", 0, 0.1, None)
            )

            names = await package_server.get_running_server_names(
                build_directory=link_out, run_command=runner
            )

        self.assertEqual(names, frozenset({"devhost", "zxdb-1234"}))
        runner.assert_awaited_once_with(
            "ffx",
            "--machine",
            "json",
            "repository",
            "server",
            "list",
            timeout=15.0,
            quiet_mode=True,
        )

    async def _assert_ffx_machine_list_errors(
        self,
        invoke: Callable[[package_server.CommandRunner], Awaitable[object]],
        *,
        description: str,
        cmd_label: str,
    ) -> None:
        cases = (
            ("none_output", None, f"Failed to list {description}"),
            (
                "timeout",
                CommandOutput("", "", -1, 15.0, None, was_timeout=True),
                f"Timed out listing {description}",
            ),
            (
                "nonzero_exit",
                CommandOutput("", "err", 1, 0.1, None),
                rf"Failed to list {description} \(exit code 1\): err",
            ),
            (
                "nonzero_exit_stdout_fallback",
                CommandOutput(
                    json.dumps({"user_error": {"message": "no daemon"}}),
                    "",
                    1,
                    0.1,
                    None,
                ),
                rf"Failed to list {description} \(exit code 1\): .*no daemon",
            ),
            (
                "bad_json",
                CommandOutput("{invalid", "", 0, 0.1, None),
                f"Invalid JSON from {cmd_label}",
            ),
            (
                "error_envelope",
                CommandOutput(
                    json.dumps({"user_error": {"message": "boom"}}),
                    "",
                    0,
                    0.1,
                    None,
                ),
                f"Unexpected JSON envelope from {cmd_label}",
            ),
            (
                "non_list_data",
                CommandOutput(
                    json.dumps({"ok": {"data": "oops"}}), "", 0, 0.1, None
                ),
                f"Unexpected JSON envelope from {cmd_label}",
            ),
        )
        for case_name, output, expected_msg in cases:
            with self.subTest(caller=cmd_label, case=case_name):
                runner = mock.AsyncMock(return_value=output)
                with self.assertRaisesRegex(
                    package_server.PackageServingException, expected_msg
                ):
                    await invoke(runner)

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    async def test_get_running_server_names_handles_errors(
        self, _mock_get_build_dir: mock.Mock
    ) -> None:
        await self._assert_ffx_machine_list_errors(
            lambda runner: package_server.get_running_server_names(
                run_command=runner
            ),
            description="running package servers",
            cmd_label="ffx repository server list",
        )

    @mock.patch.object(
        package_server.lib,
        "_default_command_runner",
        autospec=True,
    )
    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/default/out/dir"),
    )
    async def test_get_running_server_names_passes_default_out_dir_to_runner(
        self,
        _mock_get_build_dir: mock.Mock,
        mock_default_runner: mock.Mock,
    ) -> None:
        runner = mock.AsyncMock(
            return_value=CommandOutput(
                json.dumps({"ok": {"data": []}}), "", 0, 0.1, None
            )
        )
        mock_default_runner.return_value = runner
        self.assertEqual(
            await package_server.get_running_server_names(), frozenset()
        )
        mock_default_runner.assert_called_once_with(
            build_directory=Path("/default/out/dir")
        )

    @mock.patch.object(
        package_server.lib,
        "is_package_repository_built",
        autospec=True,
        return_value=False,
    )
    async def test_start_background_returns_false_when_not_built(
        self, mock_is_built: mock.Mock
    ) -> None:
        runner = mock.AsyncMock()
        self.assertFalse(
            await package_server.start_background(
                "zxdb-1234", run_command=runner
            )
        )
        mock_is_built.assert_called_once_with()
        runner.assert_not_called()

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(
        package_server.lib,
        "is_package_repository_built",
        autospec=True,
        return_value=True,
    )
    async def test_start_background_returns_true_when_already_running_port_zero(
        self,
        _mock_is_built: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        list_payload = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "zxdb-1234",
                            "repo_path": {"file": "/some/out/dir/amber-files"},
                        }
                    ]
                }
            }
        )
        runner = mock.AsyncMock(
            return_value=CommandOutput(list_payload, "", 0, 0.1, None)
        )
        self.assertTrue(
            await package_server.start_background(
                "zxdb-1234", port=0, run_command=runner
            )
        )
        runner.assert_awaited_once_with(
            "ffx",
            "--machine",
            "json",
            "repository",
            "server",
            "list",
            timeout=60,
            quiet_mode=True,
        )

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(
        package_server.lib,
        "is_package_repository_built",
        autospec=True,
        return_value=True,
    )
    async def test_start_background_success(
        self,
        _mock_is_built: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        default_name = package_server.ephemeral_repository_name()
        empty_list = json.dumps({"ok": {"data": []}})
        cases = (
            ("explicit_name", "zxdb-1234", 0, 0, False),
            ("default_name_explicit_port", None, 8084, 0, False),
            (
                "explicit_port_already_running_same_port",
                "zxdb-1234",
                8084,
                0,
                True,
            ),
            ("name_conflict_already_running", "zxdb-1234", 0, 1, False),
        )
        for (
            case_name,
            repo_arg,
            port,
            start_rc,
            pre_running,
        ) in cases:
            with self.subTest(case=case_name):
                expected_name = repo_arg or default_name
                list_payload = json.dumps(
                    {
                        "ok": {
                            "data": [
                                {
                                    "name": expected_name,
                                    "repo_path": {
                                        "file": "/some/out/dir/amber-files"
                                    },
                                }
                            ]
                        }
                    }
                )
                pre_payload = list_payload if pre_running else empty_list
                runner = mock.AsyncMock(
                    side_effect=(
                        CommandOutput(pre_payload, "", 0, 0.1, None),
                        CommandOutput(
                            "",
                            "NameConflict" if start_rc else "",
                            start_rc,
                            0.1,
                            None,
                        ),
                        CommandOutput(list_payload, "", 0, 0.1, None),
                    )
                )
                started = await package_server.start_background(
                    repo_arg, port=port, run_command=runner
                )

                self.assertTrue(started)
                self.assertEqual(runner.await_count, 3)
                pre_list_call = runner.await_args_list[0]
                self.assertEqual(pre_list_call.kwargs["timeout"], 60)
                start_call = runner.await_args_list[1]
                self.assertEqual(start_call.kwargs["timeout"], 60)
                start_args = start_call.args
                self.assertEqual(start_args[0], "ffx")
                self.assertIn("--background", start_args)
                self.assertNotIn("--foreground", start_args)
                self.assertIn(f"[::]:{port}", start_args)
                self.assertIn(expected_name, start_args)
                list_call = runner.await_args_list[2]
                self.assertEqual(list_call.kwargs["timeout"], 60)

    @mock.patch.object(
        build_dir,
        "get_build_directory",
        autospec=True,
        return_value=Path("/some/out/dir"),
    )
    @mock.patch.object(
        package_server.lib,
        "is_package_repository_built",
        autospec=True,
        return_value=True,
    )
    async def test_start_background_raises_on_failure(
        self,
        _mock_is_built: mock.Mock,
        _mock_get_build_dir: mock.Mock,
    ) -> None:
        empty_list = json.dumps({"ok": {"data": []}})
        this_dir_list = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "zxdb-1234",
                            "repo_path": {"file": "/some/out/dir/amber-files"},
                        }
                    ]
                }
            }
        )
        other_dir_list = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "zxdb-1234",
                            "repo_path": {"file": "/other/out/dir/amber-files"},
                        }
                    ]
                }
            }
        )
        cases = (
            (
                "pre_list_probe_fails",
                0,
                (CommandOutput("", "pre list err", 1, 0.1, None),),
                r"Failed to list running package servers \(exit code 1\): pre list err",
                1,
            ),
            (
                "none_output",
                0,
                (CommandOutput(empty_list, "", 0, 0.1, None), None),
                "Failed to start package server",
                2,
            ),
            (
                "timeout_not_started",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "", -1, 60.0, None, was_timeout=True),
                    CommandOutput(empty_list, "", 0, 0.1, None),
                ),
                "didn't start within",
                3,
            ),
            (
                "timeout_newly_appeared_stops_server",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "", -1, 60.0, None, was_timeout=True),
                    CommandOutput(this_dir_list, "", 0, 0.1, None),
                    CommandOutput("", "", 0, 0.1, None),
                ),
                "didn't start within",
                4,
            ),
            (
                "timeout_already_running_explicit_port_does_not_stop",
                8084,
                (
                    CommandOutput(this_dir_list, "", 0, 0.1, None),
                    CommandOutput("", "", -1, 60.0, None, was_timeout=True),
                    CommandOutput(this_dir_list, "", 0, 0.1, None),
                ),
                "didn't start within",
                3,
            ),
            (
                "timeout_other_build_dir_does_not_stop",
                0,
                (
                    CommandOutput(other_dir_list, "", 0, 0.1, None),
                    CommandOutput("", "", -1, 60.0, None, was_timeout=True),
                    CommandOutput(other_dir_list, "", 0, 0.1, None),
                ),
                "didn't start within",
                3,
            ),
            (
                "timeout_post_list_fails_does_not_stop",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "", -1, 60.0, None, was_timeout=True),
                    CommandOutput("", "list err", 1, 0.1, None),
                ),
                "didn't start within",
                3,
            ),
            (
                "nonzero_exit",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "bind failed", 1, 0.1, None),
                    CommandOutput(empty_list, "", 0, 0.1, None),
                ),
                "exited with code 1: bind failed",
                3,
            ),
            (
                "nonzero_exit_other_build_dir_conflict",
                0,
                (
                    CommandOutput(other_dir_list, "", 0, 0.1, None),
                    CommandOutput("", "NameConflict", 1, 0.1, None),
                    CommandOutput(other_dir_list, "", 0, 0.1, None),
                ),
                "exited with code 1: NameConflict",
                3,
            ),
            (
                "nonzero_exit_explicit_port_conflict",
                8084,
                (
                    CommandOutput(this_dir_list, "", 0, 0.1, None),
                    CommandOutput("", "NameConflict", 1, 0.1, None),
                ),
                "exited with code 1: NameConflict",
                2,
            ),
            (
                "not_listed",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "", 0, 0.1, None),
                    CommandOutput(empty_list, "", 0, 0.1, None),
                ),
                "is not running after startup",
                3,
            ),
            (
                "list_probe_fails",
                0,
                (
                    CommandOutput(empty_list, "", 0, 0.1, None),
                    CommandOutput("", "", 0, 0.1, None),
                    CommandOutput("", "list err", 1, 0.1, None),
                ),
                r"Failed to list running package servers \(exit code 1\): list err",
                3,
            ),
        )
        for (
            case_name,
            port,
            side_effect,
            expected_msg,
            expected_calls,
        ) in cases:
            with self.subTest(case=case_name):
                runner = mock.AsyncMock(side_effect=side_effect)
                with self.assertRaisesRegex(
                    package_server.PackageServingException, expected_msg
                ):
                    await package_server.start_background(
                        "zxdb-1234", port=port, run_command=runner
                    )
                self.assertEqual(runner.await_count, expected_calls)
                if case_name == "timeout_newly_appeared_stops_server":
                    self.assertSequenceEqual(
                        runner.await_args_list[3].args,
                        ("ffx", "repository", "server", "stop", "zxdb-1234"),
                    )


class TestStartCleanup(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.enterContext(
            mock.patch.object(
                build_dir,
                "get_build_directory",
                autospec=True,
                return_value=Path("/some/out/dir"),
            )
        )
        self.enterContext(
            mock.patch.object(
                package_server.lib,
                "is_package_repository_built",
                autospec=True,
                return_value=True,
            )
        )
        self.mock_get_arguments = self.enterContext(
            mock.patch.object(
                package_server.lib,
                "get_arguments",
                autospec=True,
                return_value=("arg1",),
            )
        )
        self.mock_ffx_cmd = self.enterContext(
            mock.patch.object(package_server.lib, "FfxCmd", autospec=True)
        )
        self.mock_ffx_cmd.return_value.command_line.side_effect = (
            _command_line_with_prefix("ffx")
        )
        self.mock_fx_cmd = self.enterContext(
            mock.patch.object(package_server.lib, "FxCmd", autospec=True)
        )
        self.mock_fx_cmd.return_value.command_line.side_effect = (
            _command_line_with_prefix("fx")
        )
        self.process_mock = _make_process_mock()
        self.mock_asyncio = self.enterContext(
            mock.patch.object(package_server.lib, "asyncio", wraps=asyncio)
        )
        self.mock_asyncio.CancelledError = asyncio.CancelledError
        self.mock_asyncio.subprocess = asyncio.subprocess
        self.mock_exec = mock.create_autospec(
            asyncio.create_subprocess_exec,
            return_value=self.process_mock,
        )
        self.mock_asyncio.create_subprocess_exec = self.mock_exec
        self.mock_wait = self.enterContext(
            mock.patch.object(
                package_server.lib, "wait_for_package_server", autospec=True
            )
        )
        self.mock_stop = self.enterContext(
            mock.patch.object(
                package_server.lib,
                "stop",
                autospec=True,
                return_value=CommandOutput("", "", 0, 0.0, None),
            )
        )
        self.mock_time = self.enterContext(
            mock.patch.object(package_server.lib, "time", wraps=time)
        )
        self.mock_time.monotonic.return_value = 100.0
        self.mock_command_runner = mock.AsyncMock(
            return_value=CommandOutput(
                json.dumps({"ok": {"data": []}}), "", 0, 0.1, None
            )
        )
        self.mock_default_runner = self.enterContext(
            mock.patch.object(
                package_server.lib,
                "_default_command_runner",
                autospec=True,
                return_value=self.mock_command_runner,
            )
        )

    def _configure_blocking_wait(self) -> asyncio.Event:
        wait_started = asyncio.Event()

        async def blocking_wait(
            _proc: asyncio.subprocess.Process,
            _timeout: float,
            _interval: float,
        ) -> bool:
            wait_started.set()
            await asyncio.Future()
            return False

        self.mock_wait.side_effect = blocking_wait
        return wait_started

    def _configure_blocking_proc_wait_and_kill(
        self,
        process_mock: mock.NonCallableMock,
        *,
        kill_error: Exception | None = None,
        wait_returncode: int = -9,
    ) -> tuple[asyncio.Event, asyncio.Event]:
        proc_wait_started = asyncio.Event()
        proc_wait_release = asyncio.Event()

        def kill_and_unblock() -> None:
            proc_wait_release.set()
            if kill_error is not None:
                raise kill_error
            process_mock.returncode = wait_returncode

        async def blocking_proc_wait() -> int:
            proc_wait_started.set()
            await proc_wait_release.wait()
            return wait_returncode

        process_mock.kill.side_effect = kill_and_unblock
        process_mock.wait.side_effect = blocking_proc_wait
        self.mock_exec.return_value = process_mock
        return self._configure_blocking_wait(), proc_wait_started

    def _configure_isolated_pgid(
        self,
        mock_os: mock.Mock,
        *,
        pid: object = 42424,
        set_pid: bool = True,
        pgid: int = 42424,
        returncode: int | None = None,
        getpgid_side_effect: type[BaseException] | None = None,
        term_sets_returncode: int | None = None,
        exit_on_sig: signal.Signals = signal.SIGKILL,
        probe_side_effect: type[BaseException] | None = None,
        probe_event: asyncio.Event | None = None,
    ) -> mock.NonCallableMock:
        mock_os.getpgrp = mock.create_autospec(
            os.getpgrp, spec_set=True, return_value=1000
        )
        mock_os.getpgid = mock.create_autospec(
            os.getpgid,
            spec_set=True,
            return_value=pgid,
            side_effect=getpgid_side_effect,
        )
        process_mock = _make_process_mock(
            returncode=returncode, spec_set=not set_pid
        )
        if set_pid:
            process_mock.pid = pid
        pgid_alive = True

        def killpg_side_effect(_pgid: int, sig: int) -> None:
            nonlocal pgid_alive
            if sig == 0:
                if probe_event is not None:
                    probe_event.set()
                if probe_side_effect is not None:
                    raise probe_side_effect
                if not pgid_alive:
                    raise ProcessLookupError
                return
            if sig == signal.SIGTERM and term_sets_returncode is not None:
                process_mock.returncode = term_sets_returncode
            if sig == exit_on_sig:
                pgid_alive = False

        mock_os.killpg = mock.create_autospec(
            os.killpg, spec_set=True, side_effect=killpg_side_effect
        )
        self.mock_exec.return_value = process_mock
        return process_mock

    async def test_start_cancellation_terminates_process_and_stops_server(
        self,
    ) -> None:
        wait_started = self._configure_blocking_wait()

        start_task = asyncio.create_task(package_server.start(name="custom"))
        await wait_started.wait()
        start_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await start_task

        self.process_mock.terminate.assert_called_once_with()
        self.process_mock.wait.assert_awaited_once_with()
        self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    async def test_start_timeout_kills_unresponsive_process_and_stops_server(
        self,
    ) -> None:
        self.mock_wait.return_value = False
        wait_calls = 0

        async def hang_then_exit() -> int:
            nonlocal wait_calls
            wait_calls += 1
            if wait_calls == 1:
                await asyncio.Event().wait()
            return -9

        self.process_mock.wait.side_effect = hang_then_exit

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            "The package server didn't start within",
        ):
            await package_server.start(name="custom", timeout=0.05)

        self.process_mock.terminate.assert_called_once_with()
        self.process_mock.kill.assert_called_once_with()
        self.assertEqual(self.process_mock.wait.await_count, 2)
        self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    @mock.patch.object(package_server.lib, "_FOREGROUND_STOP_TIMEOUT", 0.01)
    async def test_start_cleanup_ignores_hung_and_failing_stop(
        self,
    ) -> None:
        async def hang_forever(_name: str | None = None) -> None:
            await asyncio.Future()

        cases = (
            ("hung_stop", hang_forever),
            ("failing_stop", AsyncCommandError("stop failed")),
            (
                "get_build_dir_error",
                build_dir.GetBuildDirectoryError("no build dir"),
            ),
        )

        for case_name, stop_side_effect in cases:
            with self.subTest(case=f"cancellation_{case_name}"):
                self.mock_stop.reset_mock()
                self.mock_stop.side_effect = stop_side_effect
                process_mock = _make_process_mock()
                self.mock_exec.return_value = process_mock
                wait_started = self._configure_blocking_wait()

                start_task = asyncio.create_task(
                    package_server.start(name="custom")
                )
                await wait_started.wait()
                start_task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await start_task

                process_mock.terminate.assert_called_once_with()
                process_mock.wait.assert_awaited_once_with()
                self.mock_stop.assert_awaited_once_with("custom")

            with self.subTest(case=f"timeout_{case_name}"):
                self.mock_stop.reset_mock()
                self.mock_stop.side_effect = stop_side_effect
                process_mock = _make_process_mock()
                self.mock_exec.return_value = process_mock
                self.mock_wait.side_effect = None
                self.mock_wait.return_value = False

                with (
                    self.assertLogs(
                        package_server.lib._LOGGER, level="WARNING"
                    ) as log_cm,
                    self.assertRaisesRegex(
                        package_server.PackageServingException,
                        "The package server didn't start within",
                    ),
                ):
                    await package_server.start(name="custom", timeout=0.05)

                if case_name == "hung_stop":
                    self.assertTrue(
                        any(
                            "Timed out waiting for package server custom to stop"
                            in msg
                            for msg in log_cm.output
                        )
                    )
                process_mock.terminate.assert_called_once_with()
                process_mock.wait.assert_awaited_once_with()
                self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 60.0
    )
    async def test_start_second_cancellation_during_wait_kills_process_and_stops_server(
        self,
    ) -> None:
        (
            wait_started,
            proc_wait_started,
        ) = self._configure_blocking_proc_wait_and_kill(self.process_mock)

        stop_completed = False

        async def complete_stop(_name: str | None = None) -> CommandOutput:
            nonlocal stop_completed
            stop_completed = True
            return CommandOutput("", "", 0, 0.0, None)

        self.mock_stop.side_effect = complete_stop

        start_task = asyncio.create_task(package_server.start(name="custom"))
        await wait_started.wait()
        start_task.cancel()
        await proc_wait_started.wait()

        # A second cancellation during process.wait() must escalate to kill()
        # and still let stop(repo_name) complete before propagating.
        start_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(start_task, timeout=1.0)

        self.process_mock.terminate.assert_called_once_with()
        self.process_mock.kill.assert_called_once_with()
        self.process_mock.wait.assert_awaited_once_with()
        self.mock_stop.assert_awaited_once_with("custom")
        self.assertTrue(stop_completed)

    async def test_start_second_cancellation_during_stop_completes_stop(
        self,
    ) -> None:
        async def terminate_cleanly() -> int:
            self.process_mock.returncode = -15
            return -15

        self.process_mock.wait.side_effect = terminate_cleanly
        wait_started = self._configure_blocking_wait()

        stop_started = asyncio.Event()
        release_stop = asyncio.Event()
        stop_completed = False

        async def blocking_stop(_name: str | None = None) -> CommandOutput:
            nonlocal stop_completed
            stop_started.set()
            await release_stop.wait()
            stop_completed = True
            return CommandOutput("", "", 0, 0.0, None)

        self.mock_stop.side_effect = blocking_stop

        start_task = asyncio.create_task(package_server.start(name="custom"))
        await wait_started.wait()
        start_task.cancel()
        await stop_started.wait()

        # Cancel again while stop(repo_name) is in flight; schedule release
        # after the cancellation step runs so stop finishes without aborting.
        start_task.cancel()
        asyncio.get_running_loop().call_soon(release_stop.set)
        with self.assertRaises(asyncio.CancelledError):
            await start_task

        self.process_mock.terminate.assert_called_once_with()
        self.process_mock.kill.assert_not_called()
        self.process_mock.wait.assert_awaited_once_with()
        self.mock_stop.assert_awaited_once_with("custom")
        self.assertTrue(stop_completed)

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_cleanup_skips_killpg_for_unsafe_or_recycled_pids(
        self, mock_os: mock.Mock
    ) -> None:
        cases = (
            _UnsafePgidCase(
                "missing_pid_attr",
                pid=None,
                pgid=42424,
                set_pid=False,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase(
                "magic_mock_pid",
                pid=mock.MagicMock(),
                pgid=42424,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase(
                "bool_pid",
                pid=True,
                pgid=1,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase(
                "pid_one",
                pid=1,
                pgid=1,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase(
                "pid_zero",
                pid=0,
                pgid=0,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase(
                "pid_same_as_pgrp",
                pid=1000,
                pgid=1000,
                expect_getpgid_called=False,
            ),
            _UnsafePgidCase("pgid_differs_from_pid", pid=42424, pgid=42425),
            _UnsafePgidCase(
                "getpgid_permission_error",
                pid=42424,
                pgid=42424,
                getpgid_exc=PermissionError,
            ),
            _UnsafePgidCase(
                "getpgid_lookup_dead_pgid",
                pid=42424,
                pgid=42424,
                getpgid_exc=ProcessLookupError,
                probe_exc=ProcessLookupError,
            ),
            _UnsafePgidCase(
                "getpgid_lookup_eperm_pgid",
                pid=42424,
                pgid=42424,
                getpgid_exc=ProcessLookupError,
                probe_exc=PermissionError,
            ),
            _UnsafePgidCase(
                "reaped_recycled_pid",
                pid=42424,
                pgid=42424,
                returncode=-15,
            ),
            _UnsafePgidCase(
                "reaped_dead_pgid",
                pid=42424,
                pgid=42424,
                returncode=-15,
                getpgid_exc=ProcessLookupError,
                probe_exc=ProcessLookupError,
            ),
        )
        for case in cases:
            with self.subTest(case=case.name):
                self.mock_stop.reset_mock()
                process_mock = self._configure_isolated_pgid(
                    mock_os,
                    pid=case.pid,
                    set_pid=case.set_pid,
                    pgid=case.pgid,
                    returncode=case.returncode,
                    getpgid_side_effect=case.getpgid_exc,
                    probe_side_effect=case.probe_exc,
                )
                self.mock_wait.return_value = False
                expected_msg = (
                    "The package server didn't start within"
                    if case.returncode is None
                    else r"The package server exited with code -15\."
                )

                with self.assertRaisesRegex(
                    package_server.PackageServingException, expected_msg
                ):
                    await package_server.start(name="custom", timeout=0.05)

                if case.expect_getpgid_called:
                    mock_os.getpgid.assert_called_once_with(case.pid)
                else:
                    mock_os.getpgid.assert_not_called()
                if case.probe_exc is not None:
                    mock_os.killpg.assert_called_once_with(42424, 0)
                else:
                    mock_os.killpg.assert_not_called()
                if case.returncode is None:
                    process_mock.terminate.assert_called_once_with()
                    process_mock.wait.assert_awaited_once_with()
                    self.mock_stop.assert_awaited_once_with("custom")
                else:
                    process_mock.terminate.assert_not_called()
                    process_mock.kill.assert_not_called()
                    process_mock.wait.assert_not_awaited()
                    self.mock_stop.assert_not_awaited()

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_timeout_signals_process_group_with_killpg(
        self, mock_os: mock.Mock
    ) -> None:
        process_mock = self._configure_isolated_pgid(mock_os)
        wait_calls = 0

        async def hang_then_exit() -> int:
            nonlocal wait_calls
            wait_calls += 1
            if wait_calls == 1:
                await asyncio.Event().wait()
            return -9

        process_mock.wait.side_effect = hang_then_exit
        self.mock_wait.return_value = False

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            "The package server didn't start within",
        ):
            await package_server.start(name="custom", timeout=0.05)

        self.assertSequenceEqual(
            mock_os.killpg.call_args_list,
            (
                mock.call(42424, signal.SIGTERM),
                mock.call(42424, signal.SIGKILL),
                mock.call(42424, 0),
            ),
        )
        process_mock.terminate.assert_not_called()
        process_mock.kill.assert_not_called()
        self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    @mock.patch.object(package_server.lib, "_PGID_EXIT_POLL_INTERVAL", 1.0)
    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_timeout_escalates_sigkill_when_wrapper_exits_early_but_pgid_alive(
        self, mock_os: mock.Mock
    ) -> None:
        process_mock = self._configure_isolated_pgid(
            mock_os, term_sets_returncode=-15
        )
        self.mock_wait.return_value = False

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            "The package server didn't start within",
        ):
            await package_server.start(name="custom", timeout=0.05)

        self.assertSequenceEqual(
            mock_os.killpg.call_args_list,
            (
                mock.call(42424, signal.SIGTERM),
                mock.call(42424, 0),
                mock.call(42424, signal.SIGKILL),
                mock.call(42424, 0),
            ),
        )
        process_mock.wait.assert_not_awaited()
        self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 60.0
    )
    @mock.patch.object(package_server.lib, "_PGID_EXIT_POLL_INTERVAL", 0.0)
    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_second_cancellation_kills_living_pgid_after_wrapper_exits(
        self, mock_os: mock.Mock
    ) -> None:
        probe_started = asyncio.Event()
        process_mock = self._configure_isolated_pgid(
            mock_os, term_sets_returncode=-15, probe_event=probe_started
        )
        wait_started = self._configure_blocking_wait()

        start_task = asyncio.create_task(package_server.start(name="custom"))
        await wait_started.wait()
        start_task.cancel()
        await probe_started.wait()

        start_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await asyncio.wait_for(start_task, timeout=1.0)

        self.assertIn(
            mock.call(42424, signal.SIGTERM), mock_os.killpg.call_args_list
        )
        self.assertIn(
            mock.call(42424, signal.SIGKILL), mock_os.killpg.call_args_list
        )
        process_mock.wait.assert_not_awaited()
        self.mock_stop.assert_awaited_once_with("custom")

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_early_exit_cleans_up_living_pgid_without_stopping_server(
        self, mock_os: mock.Mock
    ) -> None:
        process_mock = self._configure_isolated_pgid(
            mock_os,
            returncode=1,
            getpgid_side_effect=ProcessLookupError,
            exit_on_sig=signal.SIGTERM,
        )
        self.mock_wait.return_value = False

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            r"The package server exited with code 1\.",
        ):
            await package_server.start(name="custom", timeout=0.05)

        self.assertSequenceEqual(
            mock_os.killpg.call_args_list,
            (
                mock.call(42424, 0),
                mock.call(42424, signal.SIGTERM),
                mock.call(42424, 0),
            ),
        )
        process_mock.wait.assert_not_awaited()
        self.mock_stop.assert_not_awaited()

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 60.0
    )
    async def test_start_cleanup_suppresses_permission_error_during_signaling(
        self,
    ) -> None:
        with self.subTest(case="terminate_permission_error_on_timeout"):
            self.mock_wait.return_value = False
            self.process_mock.terminate.side_effect = PermissionError("denied")

            with self.assertRaisesRegex(
                package_server.PackageServingException,
                "The package server didn't start within",
            ):
                await package_server.start(name="custom", timeout=0.05)

            self.process_mock.terminate.assert_called_once_with()
            self.mock_stop.assert_awaited_once_with("custom")

        with self.subTest(case="kill_permission_error_on_deferred_cancel"):
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            (
                wait_started,
                proc_wait_started,
            ) = self._configure_blocking_proc_wait_and_kill(
                process_mock,
                kill_error=PermissionError("denied"),
                wait_returncode=0,
            )

            start_task = asyncio.create_task(
                package_server.start(name="custom")
            )
            await wait_started.wait()
            start_task.cancel()
            await proc_wait_started.wait()

            start_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await asyncio.wait_for(start_task, timeout=1.0)

            process_mock.terminate.assert_called_once_with()
            process_mock.kill.assert_called_once_with()
            self.mock_stop.assert_awaited_once_with("custom")

    async def test_start_raises_when_repo_already_running(self) -> None:
        payload = json.dumps(
            {
                "ok": {
                    "data": [
                        {
                            "name": "devhost",
                            "repo_path": {"file": "/out/a/amber-files"},
                        },
                        {
                            "name": "custom",
                            "repo_path": {"file": "/out/b/amber-files"},
                        },
                        {
                            "name": "",
                            "repo_path": {"file": "/out/a/amber-files"},
                        },
                        {"name": None},
                        "unexpected-entry",
                    ]
                }
            }
        )
        self.mock_command_runner.return_value = CommandOutput(
            payload, "", 0, 0.1, None
        )

        with self.assertRaisesRegex(
            package_server.PackageServingException,
            "Package server custom is already running.",
        ):
            await package_server.start(name="custom", timeout=0.05)

        self.mock_command_runner.assert_awaited_once_with(
            "ffx",
            "--machine",
            "json",
            "repository",
            "server",
            "list",
            timeout=0.05,
            quiet_mode=True,
        )
        self.mock_exec.assert_not_called()
        self.mock_wait.assert_not_awaited()
        self.mock_stop.assert_not_awaited()

    async def test_start_cleanup_skips_stop_when_preflight_list_fails(
        self,
    ) -> None:
        self.mock_command_runner.return_value = CommandOutput(
            "", "list failed", 1, 0.1, None
        )

        with self.subTest(case="timeout"):
            self.mock_command_runner.reset_mock()
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            self.mock_exec.return_value = process_mock
            self.mock_wait.side_effect = None
            self.mock_wait.return_value = False
            with self.assertRaisesRegex(
                package_server.PackageServingException,
                "The package server didn't start within",
            ):
                await package_server.start(name="custom", timeout=0.05)

            self.mock_command_runner.assert_awaited_once_with(
                "ffx",
                "--machine",
                "json",
                "repository",
                "server",
                "list",
                timeout=0.05,
                quiet_mode=True,
            )
            process_mock.terminate.assert_called_once_with()
            process_mock.wait.assert_awaited_once_with()
            self.mock_stop.assert_not_awaited()

        with self.subTest(case="cancellation"):
            self.mock_command_runner.reset_mock()
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            self.mock_exec.return_value = process_mock
            wait_started = self._configure_blocking_wait()

            start_task = asyncio.create_task(
                package_server.start(name="custom")
            )
            await wait_started.wait()
            start_task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await start_task

            self.mock_command_runner.assert_awaited_once_with(
                "ffx",
                "--machine",
                "json",
                "repository",
                "server",
                "list",
                timeout=15.0,
                quiet_mode=True,
            )
            process_mock.terminate.assert_called_once_with()
            process_mock.wait.assert_awaited_once_with()
            self.mock_stop.assert_not_awaited()

    @mock.patch.object(package_server.lib, "os", wraps=os)
    async def test_start_second_cancellation_during_stop_skips_killpg_after_pgid_exit(
        self, mock_os: mock.Mock
    ) -> None:
        process_mock = self._configure_isolated_pgid(
            mock_os, exit_on_sig=signal.SIGTERM
        )
        wait_started = self._configure_blocking_wait()

        stop_started = asyncio.Event()
        release_stop = asyncio.Event()
        stop_completed = False

        async def blocking_stop(_name: str | None = None) -> CommandOutput:
            nonlocal stop_completed
            stop_started.set()
            # Simulate OS PGID reuse after the foreground process group exited.
            mock_os.killpg.side_effect = None
            await release_stop.wait()
            stop_completed = True
            return CommandOutput("", "", 0, 0.0, None)

        self.mock_stop.side_effect = blocking_stop

        start_task = asyncio.create_task(package_server.start(name="custom"))
        await wait_started.wait()
        start_task.cancel()
        await stop_started.wait()

        start_task.cancel()
        asyncio.get_running_loop().call_soon(release_stop.set)
        with self.assertRaises(asyncio.CancelledError):
            await start_task

        self.assertSequenceEqual(
            mock_os.killpg.call_args_list,
            (
                mock.call(42424, signal.SIGTERM),
                mock.call(42424, 0),
            ),
        )
        process_mock.wait.assert_awaited_once_with()
        self.mock_stop.assert_awaited_once_with("custom")
        self.assertTrue(stop_completed)

    @mock.patch.object(
        package_server.lib, "_FOREGROUND_CLEANUP_GRACE_PERIOD", 0.01
    )
    async def test_start_cleanup_wait_error_and_sigkill_timeout(
        self,
    ) -> None:
        with self.subTest(case="wait_raises_get_build_dir_error"):
            self.mock_wait.side_effect = build_dir.GetBuildDirectoryError(
                "wait boom"
            )
            with self.assertRaisesRegex(
                build_dir.GetBuildDirectoryError, "wait boom"
            ):
                await package_server.start(name="custom", timeout=0.05)

            self.process_mock.terminate.assert_called_once_with()
            self.process_mock.wait.assert_awaited_once_with()
            self.mock_stop.assert_awaited_once_with("custom")

        with self.subTest(case="wait_raises_after_process_exit"):
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            process_mock.returncode = 1
            self.mock_exec.return_value = process_mock
            self.mock_wait.side_effect = build_dir.GetBuildDirectoryError(
                "wait boom"
            )

            with self.assertRaisesRegex(
                build_dir.GetBuildDirectoryError, "wait boom"
            ):
                await package_server.start(name="custom", timeout=0.05)

            process_mock.terminate.assert_not_called()
            process_mock.kill.assert_not_called()
            process_mock.wait.assert_not_awaited()
            self.mock_stop.assert_not_awaited()

        with self.subTest(case="sigkill_wait_timeout_still_stops_server"):
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()

            async def hang_forever() -> int:
                await asyncio.Future()
                return -9

            process_mock.wait.side_effect = hang_forever
            self.mock_exec.return_value = process_mock
            self.mock_wait.side_effect = None
            self.mock_wait.return_value = False

            with self.assertRaisesRegex(
                package_server.PackageServingException,
                "The package server didn't start within",
            ):
                await package_server.start(name="custom", timeout=0.05)

            process_mock.terminate.assert_called_once_with()
            process_mock.kill.assert_called_once_with()
            self.assertEqual(process_mock.wait.await_count, 2)
            self.mock_stop.assert_awaited_once_with("custom")

    async def test_start_deducts_preflight_duration_from_timeout_budget(
        self,
    ) -> None:
        with self.subTest(case="deducts_preflight_elapsed_time"):
            self.mock_time.monotonic.side_effect = (100.0, 100.0, 112.0, 112.0)
            self.mock_wait.side_effect = None
            self.mock_wait.return_value = True

            proc = await package_server.start(name="custom", timeout=30.0)

            self.assertEqual(proc, self.process_mock)
            self.mock_wait.assert_awaited_once_with(
                self.process_mock,
                18.0,
                package_server.lib._CHECK_SERVER_POLLING_INTERVAL,
            )

        with self.subTest(case="budget_expires_during_preflight"):
            self.mock_exec.reset_mock()
            self.mock_wait.reset_mock()
            self.mock_stop.reset_mock()
            self.mock_time.monotonic.side_effect = (100.0, 100.0, 110.5)

            with self.assertRaisesRegex(
                package_server.PackageServingException,
                r"The package server didn't start within 10\.0s\.",
            ):
                await package_server.start(name="custom", timeout=10.0)

            self.mock_exec.assert_not_called()
            self.mock_wait.assert_not_awaited()
            self.mock_stop.assert_not_awaited()

        with self.subTest(case="budget_expires_during_spawn_cleans_up_process"):
            self.mock_exec.reset_mock()
            self.mock_wait.reset_mock()
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            self.mock_exec.return_value = process_mock
            self.mock_time.monotonic.side_effect = (100.0, 100.0, 109.5, 110.1)

            with self.assertRaisesRegex(
                package_server.PackageServingException,
                r"The package server didn't start within 10\.0s\.",
            ):
                await package_server.start(name="custom", timeout=10.0)

            self.mock_wait.assert_not_awaited()
            process_mock.terminate.assert_called_once_with()
            process_mock.wait.assert_awaited_once_with()
            self.mock_stop.assert_awaited_once_with("custom")


class TestCleanupForegroundServer(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.mock_stop = self.enterContext(
            mock.patch.object(
                package_server.lib,
                "stop",
                autospec=True,
                return_value=CommandOutput("", "", 0, 0.0, None),
            )
        )

    async def test_cleanup_handles_none_process_and_none_repo(self) -> None:
        with self.subTest(case="both_none"):
            await package_server.cleanup_foreground_server(None)
            self.mock_stop.assert_not_awaited()

        with self.subTest(case="none_process_stop_disabled"):
            await package_server.cleanup_foreground_server(
                None, "custom", allow_stop_by_name=False
            )
            self.mock_stop.assert_not_awaited()

        with self.subTest(case="none_process_stops_repo"):
            await package_server.cleanup_foreground_server(None, "custom")
            self.mock_stop.assert_awaited_once_with("custom")

        with self.subTest(case="process_with_none_repo_skips_stop"):
            self.mock_stop.reset_mock()
            process_mock = _make_process_mock()
            await package_server.cleanup_foreground_server(process_mock)
            process_mock.terminate.assert_called_once_with()
            process_mock.wait.assert_awaited_once_with()
            self.mock_stop.assert_not_awaited()

    async def test_cleanup_logs_unexpected_stop_failure_and_ignores_not_found(
        self,
    ) -> None:
        with self.subTest(case="unexpected_nonzero_exit"):
            self.mock_stop.return_value = CommandOutput(
                "", "Could not terminate server: boom", 1, 0.1, None
            )
            with self.assertLogs(
                package_server.lib._LOGGER, level="WARNING"
            ) as log_cm:
                await package_server.cleanup_foreground_server(None, "custom")

            self.assertTrue(
                any(
                    "stop exited with code 1: Could not terminate server: boom"
                    in msg
                    for msg in log_cm.output
                )
            )

        with self.subTest(case="expected_no_running_server"):
            self.mock_stop.return_value = CommandOutput(
                "",
                "no running server named custom is found.",
                1,
                0.1,
                None,
            )
            with self.assertNoLogs(package_server.lib._LOGGER, level="WARNING"):
                await package_server.cleanup_foreground_server(None, "custom")
