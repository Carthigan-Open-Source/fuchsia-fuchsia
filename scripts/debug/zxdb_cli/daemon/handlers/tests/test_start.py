# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import unittest
from typing import Any
from unittest import mock
from unittest.mock import AsyncMock, Mock, patch

import portpicker
from daemon.daemon import Daemon
from daemon.handlers import start
from daemon.tests.helpers import DaemonTestCase
from shared.protocol.base import Response
from shared.protocol.start import StartRequest


@dataclasses.dataclass(frozen=True)
class _StartCleanupCase:
    name: str
    start_dap_outcome: Response[Any] | type[BaseException] | None = None
    connect_outcome: bool | BaseException = False
    stop_before: bool = False
    expected_exc: type[BaseException] | None = None
    expected_success: bool | None = None
    expect_cleanup: bool = True


class TestStartHandler(DaemonTestCase):
    @patch("daemon.handlers.start.portpicker.pick_unused_port")
    async def test_start_handler_port_allocation(self, mock_pick: Mock) -> None:
        mock_pick.return_value = 54321
        daemon = Daemon(port=None)

        # Select an unused port dynamically when starting a new session without
        # an explicit port.
        req1 = StartRequest(connect=False)
        with (
            patch.object(daemon, "_check_already_running", return_value=None),
            patch.object(
                daemon,
                "_start_dap_server",
                new_callable=AsyncMock,
                return_value=None,
            ),
            patch.object(
                daemon,
                "_connect_to_dap",
                new_callable=AsyncMock,
                return_value=True,
            ),
        ):
            resp1 = await start.handle(daemon, req1)
            self.assertTrue(resp1.success)
            self.assertEqual(daemon.port, 54321)
            self.assertEqual(
                resp1.body,
                {
                    "uds_path": str(daemon.socket_path),
                    "session_id": daemon.session_id,
                },
            )

        # Fall back to DEFAULT_DAP_PORT when attaching without an explicit port.
        daemon2 = Daemon(port=None)
        req2 = StartRequest(connect=True)
        with patch.object(
            daemon2, "_check_already_running", return_value=None
        ), patch.object(
            daemon2,
            "_connect_to_dap",
            new_callable=AsyncMock,
            return_value=True,
        ):
            resp2 = await start.handle(daemon2, req2)
            self.assertTrue(resp2.success)
            self.assertEqual(daemon2.port, 15678)

        # Honor the user-specified custom port when connecting to an
        # existing DAP server.
        daemon3 = Daemon(port=None)
        req3 = StartRequest(connect=True, port=9999)
        with patch.object(
            daemon3, "_check_already_running", return_value=None
        ), patch.object(
            daemon3,
            "_connect_to_dap",
            new_callable=AsyncMock,
            return_value=True,
        ):
            resp3 = await start.handle(daemon3, req3)
            self.assertTrue(resp3.success)
            self.assertEqual(daemon3.port, 9999)

        # Respect explicitly provided port configuration.
        daemon4 = Daemon(port=None)
        req4 = StartRequest(connect=False, port=9999)
        with (
            patch.object(daemon4, "_check_already_running", return_value=None),
            patch.object(
                daemon4,
                "_start_dap_server",
                new_callable=AsyncMock,
                return_value=None,
            ),
            patch.object(
                daemon4,
                "_connect_to_dap",
                new_callable=AsyncMock,
                return_value=True,
            ),
        ):
            resp4 = await start.handle(daemon4, req4)
            self.assertTrue(resp4.success)
            self.assertEqual(daemon4.port, 9999)

    @mock.patch.object(
        Daemon, "cleanup_session_resources", autospec=True, spec_set=True
    )
    @mock.patch.object(
        Daemon,
        "_connect_to_dap",
        autospec=True,
        spec_set=True,
        return_value=False,
    )
    @mock.patch.object(
        Daemon,
        "_start_dap_server",
        autospec=True,
        spec_set=True,
        return_value=None,
    )
    @mock.patch.object(
        Daemon,
        "_check_already_running",
        autospec=True,
        spec_set=True,
        return_value=None,
    )
    async def test_start_handler_cleans_up_session_resources_on_failure(
        self,
        _mock_check: mock.Mock,
        mock_start_dap: mock.Mock,
        mock_connect: mock.Mock,
        mock_cleanup: mock.Mock,
    ) -> None:
        cases = (
            _StartCleanupCase(
                name="connect_returns_false",
                expected_success=False,
            ),
            _StartCleanupCase(
                name="start_dap_returns_error",
                start_dap_outcome=Response(
                    success=False, message="dap server failed"
                ),
                expected_success=False,
            ),
            _StartCleanupCase(
                name="connect_raises_runtime_error",
                connect_outcome=RuntimeError("dap crashed"),
                expected_exc=RuntimeError,
            ),
            _StartCleanupCase(
                name="start_dap_cancelled",
                start_dap_outcome=asyncio.CancelledError,
                expected_exc=asyncio.CancelledError,
            ),
            _StartCleanupCase(
                name="startup_succeeds",
                connect_outcome=True,
                expected_success=True,
                expect_cleanup=False,
            ),
            _StartCleanupCase(
                name="stop_event_already_set",
                start_dap_outcome=Response(
                    success=False, message="Daemon stopping"
                ),
                stop_before=True,
                expected_success=False,
                expect_cleanup=False,
            ),
        )
        for case in cases:
            with self.subTest(case=case.name):
                mock_cleanup.reset_mock()
                mock_start_dap.reset_mock()
                mock_connect.reset_mock()
                if isinstance(case.start_dap_outcome, type) and issubclass(
                    case.start_dap_outcome, BaseException
                ):
                    mock_start_dap.side_effect = case.start_dap_outcome
                    mock_start_dap.return_value = None
                else:
                    mock_start_dap.side_effect = None
                    mock_start_dap.return_value = case.start_dap_outcome
                if isinstance(case.connect_outcome, BaseException):
                    mock_connect.side_effect = case.connect_outcome
                    mock_connect.return_value = False
                else:
                    mock_connect.side_effect = None
                    mock_connect.return_value = case.connect_outcome

                daemon = Daemon(port=54321)
                if case.stop_before:
                    daemon.stop_event.set()

                if case.expected_exc is not None:
                    with self.assertRaises(case.expected_exc):
                        await start.handle(daemon, StartRequest(connect=False))
                else:
                    resp = await start.handle(
                        daemon, StartRequest(connect=False)
                    )
                    self.assertEqual(resp.success, case.expected_success)

                if case.expect_cleanup:
                    mock_cleanup.assert_awaited_once_with(daemon)
                else:
                    mock_cleanup.assert_not_called()

    @mock.patch.object(
        start,
        "portpicker",
        autospec=True,
        spec_set=True,
    )
    async def test_start_handler_cleans_up_when_portpicker_raises(
        self, mock_portpicker: mock.Mock
    ) -> None:
        mock_portpicker.pick_unused_port.side_effect = (
            portpicker.NoFreePortFoundError("no free ports")
        )
        daemon = Daemon(port=None)
        with mock.patch.object(
            daemon,
            "cleanup_session_resources",
            autospec=True,
            wraps=daemon.cleanup_session_resources,
        ) as mock_cleanup:
            with self.assertRaises(portpicker.NoFreePortFoundError):
                await start.handle(daemon, StartRequest(connect=False))

        mock_cleanup.assert_awaited_once_with()
        self.assertIsNone(daemon.connect_to_existing)
        self.assertIsNone(daemon.port)

    async def test_failed_connect_with_explicit_port_does_not_pin_subsequent_connect(
        self,
    ) -> None:
        daemon = Daemon(port=None)
        self.addAsyncCleanup(daemon.cleanup_session_resources)

        with mock.patch.object(
            daemon, "_connect_to_dap", autospec=True, return_value=False
        ):
            failed_resp = await start.handle(
                daemon, StartRequest(connect=True, port=9999)
            )
        self.assertFalse(failed_resp.success)
        self.assertIsNone(daemon.port)
        self.assertIsNone(daemon.connect_to_existing)

        with mock.patch.object(
            daemon, "_connect_to_dap", autospec=True, return_value=True
        ):
            ok_resp = await start.handle(daemon, StartRequest(connect=True))
        self.assertTrue(ok_resp.success)
        self.assertEqual(daemon.port, 15678)

    @mock.patch.object(
        Daemon,
        "_connect_to_dap",
        autospec=True,
        spec_set=True,
        return_value=True,
    )
    @mock.patch.object(
        Daemon,
        "_start_dap_server",
        autospec=True,
        spec_set=True,
        return_value=None,
    )
    @mock.patch.object(
        Daemon,
        "_check_already_running",
        autospec=True,
        spec_set=True,
        return_value=None,
    )
    @mock.patch.object(start, "portpicker", autospec=True, spec_set=True)
    async def test_start_handler_includes_normalized_session_id_and_uds_path(
        self,
        mock_portpicker: mock.Mock,
        _mock_check: mock.Mock,
        _mock_start_dap: mock.Mock,
        _mock_connect: mock.Mock,
    ) -> None:
        mock_portpicker.pick_unused_port.return_value = 54322
        daemon = Daemon(port=None, session_id="my/session")
        req = StartRequest(connect=False)
        resp = await start.handle(daemon, req)

        self.assertTrue(resp.success)
        self.assertEqual(daemon.port, 54322)
        self.assertIsNotNone(daemon.session_id)
        self.assertNotEqual(daemon.session_id, "my/session")
        self.assertEqual(
            resp.body,
            {
                "uds_path": str(daemon.socket_path),
                "session_id": daemon.session_id,
            },
        )

    async def test_start_handler_core_file_sets_and_resets_on_failure(
        self,
    ) -> None:
        daemon = Daemon(port=None)
        self.addAsyncCleanup(daemon.cleanup_session_resources)

        with (
            mock.patch.object(
                daemon, "_start_dap_server", autospec=True, return_value=None
            ),
            mock.patch.object(
                daemon, "_connect_to_dap", autospec=True, return_value=False
            ),
        ):
            failed_resp = await start.handle(
                daemon, StartRequest(core_file="/tmp/crash.a.zst")
            )
        self.assertFalse(failed_resp.success)
        self.assertIsNone(daemon.core_file)

        with (
            mock.patch.object(
                daemon, "_start_dap_server", autospec=True, return_value=None
            ),
            mock.patch.object(
                daemon, "_connect_to_dap", autospec=True, return_value=True
            ),
        ):
            ok_resp = await start.handle(
                daemon, StartRequest(core_file="/tmp/crash.a.zst")
            )
        self.assertTrue(ok_resp.success)
        self.assertEqual(daemon.core_file, "/tmp/crash.a.zst")


if __name__ == "__main__":
    unittest.main()
