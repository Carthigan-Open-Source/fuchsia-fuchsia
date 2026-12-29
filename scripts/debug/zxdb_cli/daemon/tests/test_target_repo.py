# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import gc
import types
import unittest
import warnings
from collections.abc import (
    Awaitable,
    Callable,
    Collection,
    Mapping,
    Sequence,
    Set,
)
from typing import Any
from unittest import mock

import build_dir
import daemon.target_repo as target_repo_mod
import package_server
from async_utils import command
from daemon.tests import helpers

_OK_OUTPUT = command.CommandOutput("", "", 0, 0.1, None)


def _make_asyncio_overlay(**overrides: Any) -> types.SimpleNamespace:
    attrs = {
        name: getattr(asyncio, name)
        for name in dir(asyncio)
        if not name.startswith("__")
    }
    attrs.update(overrides)
    return types.SimpleNamespace(**attrs)


@dataclasses.dataclass(frozen=True)
class _CalleeTimeoutCase:
    name: str
    timeout_attr: str
    running_names: Set[str]
    registered_names: Set[str]
    repo_name: str
    expected_error: str
    not_called_attrs: Collection[str]
    side_effect: Any
    expected_kwargs: Mapping[str, Any] | None = None
    expected_stop: str | None = None


def _make_hung_async(
    *,
    started: asyncio.Event | None = None,
) -> Callable[..., Awaitable[Any]]:
    async def _hung(*_args: Any, **_kwargs: Any) -> Any:
        if started is not None:
            started.set()
        await asyncio.Event().wait()

    return _hung


class TestTargetRepoManager(helpers.DaemonTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.mock_package_server = self.enterContext(
            mock.patch.object(
                target_repo_mod,
                "package_server",
                autospec=True,
                spec_set=True,
            )
        )
        self._reset_mocks()

    def _reset_mocks(
        self,
        *,
        repo_name: str = "zxdb-deadbeef12345678",
        running_names: Set[str] = frozenset(),
        registered_names: Set[str] = frozenset(),
        repo_built: bool = True,
        start_background: bool = True,
        wait_for_registration: bool = True,
        deregister: Any = _OK_OUTPUT,
        stop: Any = _OK_OUTPUT,
    ) -> None:
        self.mock_package_server.reset_mock(return_value=True, side_effect=True)
        self.mock_package_server.PackageServingException = (
            package_server.PackageServingException
        )
        self.mock_package_server.ephemeral_repository_name.return_value = (
            repo_name
        )
        self.mock_package_server.is_package_repository_built.return_value = (
            repo_built
        )
        self.mock_package_server.get_running_server_names.return_value = (
            running_names
        )
        self.mock_package_server.get_registered_fuchsia_repo_names.return_value = (
            registered_names
        )
        self.mock_package_server.deregister.return_value = deregister
        self.mock_package_server.stop.return_value = stop
        self.mock_package_server.start_background.return_value = (
            start_background
        )
        self.mock_package_server.wait_for_registration.return_value = (
            wait_for_registration
        )

    def _record_lifecycle_calls(
        self,
        *methods: str,
        events: list[str] | None = None,
    ) -> Sequence[str]:
        call_order = events if events is not None else []
        selected = (
            frozenset(methods)
            if methods
            else frozenset({"deregister", "stop", "start_background"})
        )
        if "deregister" in selected:

            async def record_deregister(
                name: str, **_kwargs: Any
            ) -> command.CommandOutput:
                call_order.append(f"deregister:{name}")
                return _OK_OUTPUT

            self.mock_package_server.deregister.side_effect = record_deregister
        if "stop" in selected:

            async def record_stop(
                name: str | None = None,
            ) -> command.CommandOutput:
                call_order.append(f"stop:{name}")
                return _OK_OUTPUT

            self.mock_package_server.stop.side_effect = record_stop
        if "start_background" in selected:

            async def record_start_background(
                name: str | None = None, *, port: int = 0, **_kwargs: Any
            ) -> bool:
                call_order.append(f"start_bg:{name}:{port}")
                return True

            self.mock_package_server.start_background.side_effect = (
                record_start_background
            )
        return call_order

    async def _make_owned_manager(
        self,
        repo_name: str,
    ) -> target_repo_mod.TargetRepoManager:
        self._reset_mocks(
            repo_name=repo_name,
            running_names=frozenset({repo_name}),
            registered_names=frozenset({repo_name}),
        )
        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()
        self._reset_mocks()
        return manager

    async def test_ensure_serving_skips_when_connected_to_device(self) -> None:
        self._reset_mocks(
            running_names=frozenset({"devhost"}),
            registered_names=frozenset({"devhost"}),
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.get_running_server_names.assert_awaited_once_with()
        self.mock_package_server.get_registered_fuchsia_repo_names.assert_awaited_once_with(
            timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS
        )
        self.mock_package_server.start_background.assert_not_called()
        await manager.stop()
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.stop.assert_not_called()

    async def test_ensure_serving_preserves_managed_repo_name_when_connected(
        self,
    ) -> None:
        manager = await self._make_owned_manager("zxdb-managed123")
        self._reset_mocks(
            running_names=frozenset({"zxdb-managed123"}),
            registered_names=frozenset({"zxdb-managed123"}),
        )

        await manager.ensure_serving()

        await manager.stop()
        self.mock_package_server.deregister.assert_awaited_once_with(
            "zxdb-managed123",
            timeout=target_repo_mod._DEREGISTER_TEARDOWN_GRACE_PERIOD_SECS,
        )
        self.mock_package_server.stop.assert_awaited_once_with(
            "zxdb-managed123"
        )

    async def test_ensure_serving_adopts_running_and_registered_ephemeral_repo(
        self,
    ) -> None:
        self._reset_mocks(
            repo_name="zxdb-leftover123",
            running_names=frozenset({"zxdb-leftover123"}),
            registered_names=frozenset({"zxdb-leftover123"}),
        )
        call_order = self._record_lifecycle_calls("deregister", "stop")

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.start_background.assert_not_called()
        await manager.stop()
        self.assertSequenceEqual(
            call_order,
            ("deregister:zxdb-leftover123", "stop:zxdb-leftover123"),
        )

    async def test_ensure_serving_ignores_disjoint_host_and_target_repos(
        self,
    ) -> None:
        self._reset_mocks(
            running_names=frozenset({"other-serve"}),
            registered_names=frozenset({"devhost"}),
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.get_running_server_names.assert_awaited_once_with()
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.start_background.assert_awaited_once_with(
            "zxdb-deadbeef12345678",
            port=0,
            timeout=target_repo_mod._STARTUP_TIMEOUT_SECS,
        )

    async def test_ensure_serving_uses_ephemeral_repository_and_waits_for_registration(
        self,
    ) -> None:
        call_order = self._record_lifecycle_calls(
            "deregister", "start_background"
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.ephemeral_repository_name.assert_called_once_with(
            "zxdb"
        )
        self.mock_package_server.get_running_server_names.assert_awaited_once_with()
        self.mock_package_server.get_registered_fuchsia_repo_names.assert_awaited_once_with(
            timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS
        )
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.start_background.assert_awaited_once_with(
            "zxdb-deadbeef12345678",
            port=0,
            timeout=target_repo_mod._STARTUP_TIMEOUT_SECS,
        )
        self.mock_package_server.wait_for_registration.assert_awaited_once_with(
            repo_name="zxdb-deadbeef12345678"
        )
        self.mock_package_server.stop.assert_not_called()
        self.assertSequenceEqual(
            call_order,
            ("start_bg:zxdb-deadbeef12345678:0",),
        )
        await manager.stop()
        self.mock_package_server.stop.assert_awaited_once_with(
            "zxdb-deadbeef12345678"
        )

    async def test_ensure_serving_deregisters_orphaned_target_registration(
        self,
    ) -> None:
        self._reset_mocks(
            registered_names=frozenset({"zxdb-deadbeef12345678"}),
        )
        call_order = self._record_lifecycle_calls(
            "deregister", "start_background"
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.stop.assert_not_called()
        self.mock_package_server.deregister.assert_awaited_once_with(
            "zxdb-deadbeef12345678",
            timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS,
        )
        self.mock_package_server.wait_for_registration.assert_awaited_once_with(
            repo_name="zxdb-deadbeef12345678"
        )
        self.assertSequenceEqual(
            call_order,
            (
                "deregister:zxdb-deadbeef12345678",
                "start_bg:zxdb-deadbeef12345678:0",
            ),
        )

    async def test_ensure_serving_restarts_stale_unregistered_zxdb_server(
        self,
    ) -> None:
        self._reset_mocks(registered_names=frozenset({"devhost"}))
        self.mock_package_server.get_running_server_names.side_effect = (
            frozenset({"zxdb-deadbeef12345678", "other-repo"}),
            frozenset({"other-repo"}),
        )
        call_order = self._record_lifecycle_calls()

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.assertEqual(
            self.mock_package_server.get_running_server_names.await_count, 2
        )
        self.assertSequenceEqual(
            call_order,
            (
                "stop:zxdb-deadbeef12345678",
                "deregister:zxdb-deadbeef12345678",
                "start_bg:zxdb-deadbeef12345678:0",
            ),
        )

    @mock.patch.object(target_repo_mod, "_STOP_EXIT_POLL_INTERVAL_SECS", 0.0)
    async def test_ensure_serving_polls_for_stale_server_exit_after_zero_stop(
        self,
    ) -> None:
        self.mock_package_server.get_running_server_names.side_effect = (
            frozenset({"zxdb-deadbeef12345678"}),
            frozenset({"zxdb-deadbeef12345678"}),
            frozenset(),
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.assertEqual(
            self.mock_package_server.get_running_server_names.await_count, 3
        )
        self.mock_package_server.stop.assert_awaited_once_with(
            "zxdb-deadbeef12345678"
        )
        self.mock_package_server.start_background.assert_awaited_once_with(
            "zxdb-deadbeef12345678",
            port=0,
            timeout=target_repo_mod._STARTUP_TIMEOUT_SECS,
        )

    @mock.patch.object(target_repo_mod, "_STOP_EXIT_POLL_INTERVAL_SECS", 0.0)
    @mock.patch.object(target_repo_mod, "_STOP_EXIT_POLL_TIMEOUT_SECS", 5.0)
    async def test_ensure_serving_aborts_when_stale_server_persists_after_zero_stop(
        self,
    ) -> None:
        self._reset_mocks(repo_name="zxdb-stalepersist123")
        poll_entered = asyncio.Event()
        poll_blocked = asyncio.Event()
        self.addCleanup(poll_blocked.set)
        calls = 0

        async def persist_then_block(**_kwargs: Any) -> frozenset[str]:
            nonlocal calls
            calls += 1
            if calls >= 3:
                poll_entered.set()
                await poll_blocked.wait()
            return frozenset({"zxdb-stalepersist123"})

        self.mock_package_server.get_running_server_names.side_effect = (
            persist_then_block
        )

        orig_timeout = asyncio.timeout
        poll_timeout_ctx: asyncio.Timeout | None = None

        def capture_poll_timeout(delay: float | None) -> asyncio.Timeout:
            ctx = orig_timeout(delay)
            if delay == target_repo_mod._STOP_EXIT_POLL_TIMEOUT_SECS:
                nonlocal poll_timeout_ctx
                poll_timeout_ctx = ctx
            return ctx

        mock_timeout = mock.create_autospec(
            asyncio.timeout,
            spec_set=True,
            side_effect=capture_poll_timeout,
        )
        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        with mock.patch.object(
            target_repo_mod,
            "asyncio",
            _make_asyncio_overlay(timeout=mock_timeout),
        ):
            ensure_task = asyncio.create_task(manager.ensure_serving())
            await asyncio.wait_for(poll_entered.wait(), timeout=1.0)
            self.assertIsNotNone(poll_timeout_ctx)
            assert poll_timeout_ctx is not None
            poll_timeout_ctx.reschedule(asyncio.get_running_loop().time())
            with self.assertRaisesRegex(
                target_repo_mod.TargetRepoError,
                r"Failed to stop stale package server zxdb-stalepersist123 \(exit code 0\)",
            ):
                await asyncio.wait_for(ensure_task, timeout=1.0)

        self.assertGreaterEqual(
            self.mock_package_server.get_running_server_names.await_count, 3
        )
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_aborts_when_stale_stop_fails_and_server_remains(
        self,
    ) -> None:
        self._reset_mocks(
            repo_name="zxdb-stalefail123",
            running_names=frozenset({"zxdb-stalefail123"}),
            stop=command.CommandOutput(
                "",
                "Could not terminate server: permission denied",
                1,
                0.1,
                None,
            ),
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        with self.assertRaises(target_repo_mod.TargetRepoError) as ctx:
            await manager.ensure_serving()

        self.assertIn(
            "Failed to stop stale package server zxdb-stalefail123",
            str(ctx.exception),
        )
        self.assertIn("permission denied", str(ctx.exception))
        self.assertEqual(
            self.mock_package_server.get_running_server_names.await_count, 2
        )
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_continues_when_stale_server_exited_before_stop(
        self,
    ) -> None:
        self._reset_mocks(
            repo_name="zxdb-stalerace123",
            stop=command.CommandOutput(
                "",
                "no running server named zxdb-stalerace123 is found.",
                1,
                0.1,
                None,
            ),
        )
        self.mock_package_server.get_running_server_names.side_effect = (
            frozenset({"zxdb-stalerace123"}),
            frozenset(),
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        await manager.ensure_serving()

        self.mock_package_server.start_background.assert_awaited_once_with(
            "zxdb-stalerace123",
            port=0,
            timeout=target_repo_mod._STARTUP_TIMEOUT_SECS,
        )

    async def test_ensure_serving_aborts_when_pre_start_deregister_fails(
        self,
    ) -> None:
        cases = (
            (
                "nonzero_exit",
                command.CommandOutput(
                    "", "target connection lost", 1, 0.1, None
                ),
                "exit code 1",
            ),
            ("none_output", None, "exit code -1"),
            (
                "was_timeout",
                command.CommandOutput("", "", 0, 5.0, None, was_timeout=True),
                "timed out after 5.0s, exit code 0",
            ),
        )
        for case_name, deregister_ret, expected_detail in cases:
            with self.subTest(case=case_name):
                self._reset_mocks(
                    repo_name="zxdb-deregfail123",
                    registered_names=frozenset({"zxdb-deregfail123"}),
                    deregister=deregister_ret,
                )

                manager = target_repo_mod.TargetRepoManager(asyncio.Event())
                with self.assertRaises(target_repo_mod.TargetRepoError) as ctx:
                    await manager.ensure_serving()

                self.assertIn(
                    "Failed to deregister stale package repository "
                    "zxdb-deregfail123",
                    str(ctx.exception),
                )
                self.assertIn(expected_detail, str(ctx.exception))
                self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_probes_raising_before_repo_name_set(
        self,
    ) -> None:
        self.mock_package_server.get_running_server_names.side_effect = (
            build_dir.GetBuildDirectoryError("no build directory")
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError, "no build directory"
        ):
            await manager.ensure_serving()

        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.stop.assert_not_called()

        self.mock_package_server.get_running_server_names.side_effect = (
            package_server.PackageServingException("list failed")
        )

        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError, "list failed"
        ):
            await manager.ensure_serving()

        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.stop.assert_not_called()

    @mock.patch.object(
        target_repo_mod, "_STOP_TEARDOWN_GRACE_PERIOD_SECS", 0.05
    )
    @mock.patch.object(target_repo_mod, "_STARTUP_TIMEOUT_SECS", 0.05)
    async def test_ensure_serving_aborts_on_hung_callee_startup_timeout(
        self,
    ) -> None:
        cases = (
            _CalleeTimeoutCase(
                name="stale_stop",
                timeout_attr="stop",
                running_names=frozenset({"zxdb-stalestop123"}),
                registered_names=frozenset(),
                repo_name="zxdb-stalestop123",
                expected_error=(
                    "Timed out stopping stale package server "
                    "zxdb-stalestop123 after 0.05s"
                ),
                not_called_attrs=("deregister", "start_background"),
                side_effect=_make_hung_async(),
            ),
            _CalleeTimeoutCase(
                name="start_background",
                timeout_attr="start_background",
                running_names=frozenset(),
                registered_names=frozenset(),
                repo_name="zxdb-hungstart123",
                expected_error="The package server didn't start within 0.05s.",
                not_called_attrs=(),
                side_effect=package_server.PackageServingException(
                    "The package server didn't start within 0.05s."
                ),
                expected_kwargs={
                    "port": 0,
                    "timeout": target_repo_mod._STARTUP_TIMEOUT_SECS,
                },
                expected_stop="zxdb-hungstart123",
            ),
            _CalleeTimeoutCase(
                name="wait_for_registration",
                timeout_attr="wait_for_registration",
                running_names=frozenset(),
                registered_names=frozenset(),
                repo_name="zxdb-regtimeout123",
                expected_error=(
                    "Timed out waiting for package repository "
                    "zxdb-regtimeout123 to register on target device"
                ),
                not_called_attrs=(),
                side_effect=_make_hung_async(),
                expected_kwargs={"repo_name": "zxdb-regtimeout123"},
                expected_stop="zxdb-regtimeout123",
            ),
        )
        for case in cases:
            with self.subTest(case=case.name):
                self._reset_mocks(
                    repo_name=case.repo_name,
                    running_names=case.running_names,
                    registered_names=case.registered_names,
                )
                target_mock = getattr(
                    self.mock_package_server, case.timeout_attr
                )
                target_mock.side_effect = case.side_effect

                manager = target_repo_mod.TargetRepoManager(asyncio.Event())
                with self.assertRaisesRegex(
                    target_repo_mod.TargetRepoError,
                    case.expected_error,
                ):
                    await asyncio.wait_for(
                        manager.ensure_serving(), timeout=1.0
                    )

                if case.expected_kwargs is not None:
                    target_mock.assert_awaited_once()
                    self.assertEqual(
                        target_mock.await_args.kwargs,
                        case.expected_kwargs,
                    )
                for attr in case.not_called_attrs:
                    getattr(self.mock_package_server, attr).assert_not_called()
                if case.expected_stop is not None:
                    self.mock_package_server.stop.assert_awaited_once_with(
                        case.expected_stop
                    )

    async def test_ensure_serving_continues_when_registered_repo_probe_fails(
        self,
    ) -> None:
        timeout_err = package_server.PackageServingException(
            "Timed out listing target package repositories after 5.0s."
        )
        unreachable_err = package_server.PackageServingException(
            "target unreachable"
        )
        cases = (
            (
                "other_host_server_running",
                frozenset({"other-serve"}),
                "zxdb-timeout123",
                timeout_err,
                _OK_OUTPUT,
                "Timed out listing target package repositories after 5.0s.",
            ),
            (
                "booting_target_no_host_server",
                frozenset[str](),
                "zxdb-booting123",
                timeout_err,
                _OK_OUTPUT,
                "Timed out listing target package repositories after 5.0s.",
            ),
            (
                "probe_raises_deregister_nonzero",
                frozenset[str](),
                "zxdb-probefail123",
                unreachable_err,
                command.CommandOutput("", "target offline", 1, 0.1, None),
                "(exit code 1): target offline",
            ),
            (
                "probe_raises_deregister_none",
                frozenset[str](),
                "zxdb-probefail123",
                unreachable_err,
                None,
                "(exit code -1)",
            ),
            (
                "probe_times_out_deregister_was_timeout",
                frozenset[str](),
                "zxdb-probefail123",
                timeout_err,
                command.CommandOutput("", "", 0, 5.0, None, was_timeout=True),
                "timed out after 5.0s, exit code 0",
            ),
        )
        for (
            case_name,
            running_names,
            repo_name,
            probe_effect,
            deregister_ret,
            expected_detail,
        ) in cases:
            with self.subTest(case=case_name):
                self._reset_mocks(
                    repo_name=repo_name,
                    running_names=running_names,
                    deregister=deregister_ret,
                )
                self.mock_package_server.get_registered_fuchsia_repo_names.side_effect = (
                    probe_effect
                )

                manager = target_repo_mod.TargetRepoManager(asyncio.Event())
                with self.assertLogs(
                    "daemon.target_repo", level="WARNING"
                ) as logs:
                    await asyncio.wait_for(
                        manager.ensure_serving(), timeout=1.0
                    )

                self.assertTrue(
                    any(expected_detail in msg for msg in logs.output),
                    logs.output,
                )
                self.mock_package_server.get_registered_fuchsia_repo_names.assert_awaited_once_with(
                    timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS
                )
                self.mock_package_server.deregister.assert_awaited_once_with(
                    repo_name,
                    timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS,
                )
                self.mock_package_server.start_background.assert_awaited_once_with(
                    repo_name,
                    port=0,
                    timeout=target_repo_mod._STARTUP_TIMEOUT_SECS,
                )
                self.mock_package_server.wait_for_registration.assert_awaited_once_with(
                    repo_name=repo_name
                )

    async def test_ensure_serving_aborts_when_confirmed_stale_host_server_and_probe_fails(
        self,
    ) -> None:
        cases = (
            (
                "deregister_nonzero",
                command.CommandOutput("", "target offline", 1, 0.1, None),
                "Failed to deregister stale package repository zxdb-stalehost123",
            ),
            (
                "deregister_was_timeout",
                command.CommandOutput(
                    "", "deregister timed out", 0, 5.0, None, was_timeout=True
                ),
                "Failed to deregister stale package repository zxdb-stalehost123",
            ),
        )
        for (
            case_name,
            deregister_ret,
            expected_error,
        ) in cases:
            with self.subTest(case=case_name):
                self._reset_mocks(
                    repo_name="zxdb-stalehost123",
                    deregister=deregister_ret,
                )
                self.mock_package_server.get_running_server_names.side_effect = (
                    frozenset({"zxdb-stalehost123"}),
                    frozenset(),
                )
                self.mock_package_server.get_registered_fuchsia_repo_names.side_effect = package_server.PackageServingException(
                    "target unreachable"
                )

                manager = target_repo_mod.TargetRepoManager(asyncio.Event())
                with self.assertLogs(
                    "daemon.target_repo", level="WARNING"
                ), self.assertRaisesRegex(
                    target_repo_mod.TargetRepoError, expected_error
                ):
                    await asyncio.wait_for(
                        manager.ensure_serving(), timeout=1.0
                    )

                self.mock_package_server.stop.assert_awaited_once_with(
                    "zxdb-stalehost123"
                )
                self.mock_package_server.deregister.assert_awaited_once_with(
                    "zxdb-stalehost123",
                    timeout=target_repo_mod._PREFLIGHT_GRACE_PERIOD_SECS,
                )
                self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_best_effort_deregister_propagates_stop_and_cancel(
        self,
    ) -> None:
        with self.subTest(case="stop_event"):
            deregister_started = asyncio.Event()
            stop_event = asyncio.Event()
            self._reset_mocks(repo_name="zxdb-beststop123")
            self.mock_package_server.get_registered_fuchsia_repo_names.side_effect = package_server.PackageServingException(
                "target unreachable"
            )
            self.mock_package_server.deregister.side_effect = _make_hung_async(
                started=deregister_started
            )

            manager = target_repo_mod.TargetRepoManager(stop_event)
            with self.assertLogs("daemon.target_repo", level="WARNING"):
                ensure_task = asyncio.create_task(manager.ensure_serving())
                await deregister_started.wait()
                stop_event.set()
                with self.assertRaisesRegex(
                    target_repo_mod.TargetRepoError, "Daemon stopping"
                ):
                    await asyncio.wait_for(ensure_task, timeout=1.0)

            self.mock_package_server.start_background.assert_not_called()

        with self.subTest(case="cancelled_error"):
            deregister_started = asyncio.Event()
            self._reset_mocks(repo_name="zxdb-bestcancel123")
            self.mock_package_server.get_registered_fuchsia_repo_names.side_effect = package_server.PackageServingException(
                "target unreachable"
            )
            self.mock_package_server.deregister.side_effect = _make_hung_async(
                started=deregister_started
            )

            manager = target_repo_mod.TargetRepoManager(asyncio.Event())
            with self.assertLogs("daemon.target_repo", level="WARNING"):
                ensure_task = asyncio.create_task(manager.ensure_serving())
                await deregister_started.wait()
                ensure_task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await ensure_task

            self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_unbuilt_repository_fails_cleanly(
        self,
    ) -> None:
        cases = (
            ("no_host_servers", frozenset[str](), False),
            (
                "stale_unregistered_host_server",
                frozenset({"zxdb-deadbeef12345678"}),
                True,
            ),
        )
        for case_name, running_names, expects_registered_probe in cases:
            with self.subTest(case=case_name):
                self._reset_mocks(
                    running_names=running_names,
                    repo_built=False,
                )

                manager = target_repo_mod.TargetRepoManager(asyncio.Event())
                with self.assertRaisesRegex(
                    target_repo_mod.TargetRepoError, "not built"
                ):
                    await manager.ensure_serving()

                if not expects_registered_probe:
                    self.mock_package_server.get_registered_fuchsia_repo_names.assert_not_called()
                self.mock_package_server.stop.assert_not_called()
                self.mock_package_server.deregister.assert_not_called()
                self.mock_package_server.start_background.assert_not_called()

    async def test_ensure_serving_start_background_false_fails_cleanly(
        self,
    ) -> None:
        self._reset_mocks(start_background=False)

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError, "not built"
        ):
            await manager.ensure_serving()

        self.mock_package_server.stop.assert_not_called()

    async def test_ensure_serving_registration_timeout_cleans_up_server(
        self,
    ) -> None:
        self._reset_mocks(wait_for_registration=False)
        call_order = self._record_lifecycle_calls("deregister", "stop")

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError,
            "Timed out waiting for package repository",
        ):
            await manager.ensure_serving()

        self.assertSequenceEqual(
            call_order,
            (
                "deregister:zxdb-deadbeef12345678",
                "stop:zxdb-deadbeef12345678",
            ),
        )

    async def test_ensure_serving_aborts_promptly_on_stop_event(self) -> None:
        waiting_started = asyncio.Event()
        stop_event = asyncio.Event()
        self._reset_mocks(repo_name="zxdb-stop123")
        self.mock_package_server.wait_for_registration.side_effect = (
            _make_hung_async(started=waiting_started)
        )

        manager = target_repo_mod.TargetRepoManager(stop_event)
        ensure_task = asyncio.create_task(manager.ensure_serving())
        await waiting_started.wait()
        stop_event.set()

        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError, "Daemon stopping"
        ):
            await asyncio.wait_for(ensure_task, timeout=1.0)

        self.mock_package_server.stop.assert_awaited_once_with("zxdb-stop123")

    async def test_ensure_serving_stop_before_start_skips_teardown(
        self,
    ) -> None:
        stop_event = asyncio.Event()
        self._reset_mocks(
            repo_name="zxdb-prestartstop123",
            running_names=frozenset({"other-serve"}),
            registered_names=frozenset({"devhost"}),
        )

        def set_stop_and_built() -> bool:
            stop_event.set()
            return True

        self.mock_package_server.is_package_repository_built.side_effect = (
            set_stop_and_built
        )

        manager = target_repo_mod.TargetRepoManager(stop_event)
        with self.assertRaisesRegex(
            target_repo_mod.TargetRepoError, "Daemon stopping"
        ):
            await manager.ensure_serving()

        self.mock_package_server.start_background.assert_not_called()
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.stop.assert_not_called()
        await manager.stop()
        self.mock_package_server.deregister.assert_not_called()
        self.mock_package_server.stop.assert_not_called()

    async def test_ensure_serving_closes_unawaited_coroutine_when_already_stopped(
        self,
    ) -> None:
        stop_event = asyncio.Event()
        stop_event.set()
        entered = False

        async def never_started() -> frozenset[str]:
            nonlocal entered
            entered = True
            return frozenset()

        self.mock_package_server.get_running_server_names.side_effect = (
            never_started
        )
        manager = target_repo_mod.TargetRepoManager(stop_event)
        with warnings.catch_warnings(record=True) as caught:
            warnings.simplefilter("always", RuntimeWarning)
            with self.assertRaisesRegex(
                target_repo_mod.TargetRepoError, "Daemon stopping"
            ):
                await manager.ensure_serving()
            self.assertFalse(entered)
            gc.collect()

        self.mock_package_server.get_running_server_names.assert_called_once_with()
        self.mock_package_server.start_background.assert_not_called()
        runtime_warnings = tuple(
            warning
            for warning in caught
            if issubclass(warning.category, RuntimeWarning)
        )
        self.assertSequenceEqual(runtime_warnings, ())

    async def test_ensure_serving_cleans_up_on_cancellation_during_wait(
        self,
    ) -> None:
        waiting_started = asyncio.Event()
        self._reset_mocks(repo_name="zxdb-cancel123")
        self.mock_package_server.wait_for_registration.side_effect = (
            _make_hung_async(started=waiting_started)
        )

        manager = target_repo_mod.TargetRepoManager(asyncio.Event())
        ensure_task = asyncio.create_task(manager.ensure_serving())
        await waiting_started.wait()
        ensure_task.cancel()

        with self.assertRaises(asyncio.CancelledError):
            await ensure_task

        self.mock_package_server.stop.assert_awaited_once_with("zxdb-cancel123")

    async def test_stop_deregisters_then_stops_and_is_idempotent(self) -> None:
        manager = await self._make_owned_manager("zxdb-teardown123")
        call_order = self._record_lifecycle_calls("deregister", "stop")

        await manager.stop()
        await manager.stop()

        self.mock_package_server.deregister.assert_awaited_once()
        self.mock_package_server.stop.assert_awaited_once_with(
            "zxdb-teardown123"
        )
        self.assertSequenceEqual(
            call_order,
            ("deregister:zxdb-teardown123", "stop:zxdb-teardown123"),
        )

    async def test_stop_stops_server_and_logs_when_deregister_fails_or_returns_none(
        self,
    ) -> None:
        cases = (
            (
                "nonzero_output",
                command.CommandOutput("", "deregister error", 2, 0.1, None),
                None,
                "exit code 2",
            ),
            ("none_output", None, None, "exit code -1"),
            (
                "was_timeout",
                command.CommandOutput("", "", 0, 2.0, None, was_timeout=True),
                None,
                "timed out after 2.0s, exit code 0",
            ),
            (
                "raises_exception",
                _OK_OUTPUT,
                build_dir.GetBuildDirectoryError("no build directory"),
                "no build directory",
            ),
        )
        for (
            case_name,
            deregister_ret,
            deregister_exc,
            expected_log,
        ) in cases:
            with self.subTest(case=case_name):
                manager = await self._make_owned_manager(f"zxdb-{case_name}")
                self._reset_mocks(deregister=deregister_ret)
                if deregister_exc is not None:
                    self.mock_package_server.deregister.side_effect = (
                        deregister_exc
                    )

                with self.assertLogs(
                    "daemon.target_repo", level="WARNING"
                ) as logs:
                    await manager.stop()

                self.mock_package_server.stop.assert_awaited_once_with(
                    f"zxdb-{case_name}"
                )
                self.assertTrue(
                    any(expected_log in msg for msg in logs.output),
                    logs.output,
                )

    async def test_stop_logs_warning_when_stop_fails(self) -> None:
        with self.subTest(case="unexpected_failure"):
            manager = await self._make_owned_manager("zxdb-stopfail")
            self._reset_mocks(
                stop=command.CommandOutput(
                    "",
                    "Could not terminate server: still alive",
                    1,
                    0.1,
                    None,
                )
            )

            with self.assertLogs("daemon.target_repo", level="WARNING") as logs:
                await manager.stop()

            self.assertTrue(
                any(
                    "Failed to stop package server" in msg
                    for msg in logs.output
                ),
                logs.output,
            )

        with self.subTest(case="already_exited"):
            manager = await self._make_owned_manager("zxdb-gone")
            self._reset_mocks(
                stop=command.CommandOutput(
                    "",
                    "no running server named zxdb-gone is found.",
                    1,
                    0.1,
                    None,
                )
            )

            with self.assertNoLogs("daemon.target_repo", level="WARNING"):
                await manager.stop()

    @mock.patch.object(
        target_repo_mod, "_STOP_TEARDOWN_GRACE_PERIOD_SECS", 0.05
    )
    async def test_stop_bounds_hung_deregister_and_stop(self) -> None:
        manager = await self._make_owned_manager("zxdb-hungstop")
        self.mock_package_server.deregister.return_value = (
            command.CommandOutput(
                "", "deregister timed out", 0, 2.0, None, was_timeout=True
            )
        )
        self.mock_package_server.stop.side_effect = _make_hung_async()

        with self.assertLogs("daemon.target_repo", level="WARNING") as logs:
            await asyncio.wait_for(manager.stop(), timeout=1.0)

        self.mock_package_server.deregister.assert_awaited_once_with(
            "zxdb-hungstop",
            timeout=target_repo_mod._DEREGISTER_TEARDOWN_GRACE_PERIOD_SECS,
        )
        self.mock_package_server.stop.assert_awaited_once_with("zxdb-hungstop")
        self.assertTrue(
            any(
                "Failed to deregister package repository zxdb-hungstop "
                "(timed out after 2.0s, exit code 0): deregister timed out"
                in msg
                for msg in logs.output
            ),
            logs.output,
        )
        self.assertTrue(
            any("Timed out stopping" in msg for msg in logs.output),
            logs.output,
        )

    async def test_stop_shields_and_serializes_overlapping_calls(self) -> None:
        manager = await self._make_owned_manager("zxdb-shield123")
        deregister_entered = asyncio.Event()
        release_deregister = asyncio.Event()
        stop_entered = asyncio.Event()
        release_stop = asyncio.Event()
        events: list[str] = []

        async def blocking_deregister(
            _name: str, **_kwargs: Any
        ) -> command.CommandOutput | None:
            deregister_entered.set()
            await release_deregister.wait()
            return _OK_OUTPUT

        async def blocking_stop(
            _name: str | None = None,
        ) -> command.CommandOutput:
            stop_entered.set()
            await release_stop.wait()
            events.append("stop_completed")
            return _OK_OUTPUT

        self.mock_package_server.deregister.side_effect = blocking_deregister
        self.mock_package_server.stop.side_effect = blocking_stop

        first_stop = asyncio.create_task(manager.stop())
        await deregister_entered.wait()
        second_stop = asyncio.create_task(manager.stop())
        await asyncio.sleep(0)
        self.mock_package_server.deregister.assert_awaited_once()
        self.assertFalse(second_stop.done())

        first_stop.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await first_stop
        self.assertFalse(second_stop.done())
        self.mock_package_server.deregister.assert_awaited_once()

        release_deregister.set()
        await stop_entered.wait()
        await asyncio.sleep(0)
        self.assertFalse(second_stop.done())

        release_stop.set()
        await asyncio.wait_for(second_stop, timeout=1.0)
        events.append("second_stop_returned")

        self.mock_package_server.deregister.assert_awaited_once()
        self.mock_package_server.stop.assert_awaited_once_with("zxdb-shield123")
        self.assertSequenceEqual(
            events, ("stop_completed", "second_stop_returned")
        )

    async def test_ensure_serving_waits_for_inflight_cancelled_stop_before_preflight(
        self,
    ) -> None:
        manager = await self._make_owned_manager("zxdb-inflightstop")
        deregister_entered = asyncio.Event()
        release_deregister = asyncio.Event()
        events: list[str] = []

        async def record_deregister(
            name: str, **_kwargs: Any
        ) -> command.CommandOutput | None:
            if not deregister_entered.is_set():
                events.append(f"stop_deregister_enter:{name}")
                deregister_entered.set()
                await release_deregister.wait()
                events.append(f"stop_deregister_exit:{name}")
            else:
                events.append(f"preflight_deregister:{name}")
            return _OK_OUTPUT

        async def record_running(**_kwargs: Any) -> frozenset[str]:
            events.append("preflight_get_running")
            return frozenset()

        self._reset_mocks(repo_name="zxdb-inflightstop")
        self.mock_package_server.deregister.side_effect = record_deregister
        self._record_lifecycle_calls("stop", events=events)
        self.mock_package_server.get_running_server_names.side_effect = (
            record_running
        )

        stop_call = asyncio.create_task(manager.stop())
        await deregister_entered.wait()
        stop_call.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await stop_call

        ensure_call = asyncio.create_task(manager.ensure_serving())
        await asyncio.sleep(0)
        self.assertFalse(ensure_call.done())
        self.mock_package_server.get_running_server_names.assert_not_called()

        release_deregister.set()
        await asyncio.wait_for(ensure_call, timeout=1.0)

        self.assertSequenceEqual(
            events,
            (
                "stop_deregister_enter:zxdb-inflightstop",
                "stop_deregister_exit:zxdb-inflightstop",
                "stop:zxdb-inflightstop",
                "preflight_get_running",
            ),
        )


if __name__ == "__main__":
    unittest.main()
