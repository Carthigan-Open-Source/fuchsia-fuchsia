# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for ffx_with_monitor.py."""

import dataclasses
import ipaddress
import json
import unittest
from dataclasses import asdict
from typing import Any
from unittest import mock

from honeydew import affordances_capable, errors
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_interface
from honeydew.transports.ffx import ffx_impl, ffx_with_monitor
from honeydew.transports.ffx.types import MonitorTargetInfo
from honeydew.typing import custom_types
from honeydew.utils import deadline as deadline_utils
from honeydew.utils import host_shell
from parameterized import parameterized

# pylint: disable=protected-access
_TARGET_NAME: str = "fuchsia-emulator"

_IPV6: str = "fe80::4fce:3102:ef13:888c%1"
_IPV6_OBJ: ipaddress.IPv6Address = ipaddress.IPv6Address(_IPV6)

_SSH_ADDRESS: ipaddress.IPv6Address = _IPV6_OBJ
_SSH_PORT = 8022
_TARGET_IP_PORT = custom_types.IpPort(ip=_SSH_ADDRESS, port=_SSH_PORT)

_LOGS_DIR: str = "/tmp/logs"
_SHARED_DATA: str = "/tmp/shared_data"
_BINARY_PATH: str = "ffx"
_LOGS_LEVEL: str = "debug"
_ENABLE_USB: bool = False
_USB_SOCKET_PATH: str | None = None
_USB_DRIVER_AUTOSTART: bool = False
_SUBTOOLS_SEARCH_PATH: str = "/subtools"
_PROXY_TIMEOUT_SECS: int = 30
_SSH_KEEPALIVE_TIMEOUT: int = 60

_FFX_TARGET_INFO: dict[str, Any] = {
    "nodename": _TARGET_NAME,
    "rcs_state": "Y",
    "serial": "<unknown>",
    "target_type": "workstation_eng.x64",
    "target_state": "Product",
    "addresses": [_TARGET_IP_PORT],
    "is_default": True,
}

_INPUT_ARGS: dict[str, Any] = {
    "target_query": _TARGET_NAME,
    "target_addr": _TARGET_IP_PORT,
    "ffx_config_data": ffx_config.FfxConfigData(
        logs_dir=_LOGS_DIR,
        binary_path=_BINARY_PATH,
        logs_level=_LOGS_LEVEL,
        enable_usb=_ENABLE_USB,
        usb_socket_path=_USB_SOCKET_PATH,
        usb_driver_autostart=_USB_DRIVER_AUTOSTART,
        subtools_search_path=_SUBTOOLS_SEARCH_PATH,
        proxy_timeout_secs=_PROXY_TIMEOUT_SECS,
        ssh_keepalive_timeout=_SSH_KEEPALIVE_TIMEOUT,
        ssh_private_keys=None,
        ssh_public_keys=None,
        shared_data=_SHARED_DATA,
    ),
}


class FfxWithMonitorTests(unittest.TestCase):
    """Unit tests for ffx_with_monitor.FFXWithMonitor."""

    def setUp(self) -> None:
        super().setUp()

        self.device_address_change = mock.MagicMock(
            spec=affordances_capable.FuchsiaDeviceAddressChange
        )
        with (
            mock.patch.object(
                ffx_with_monitor.FFXWithMonitor,
                "wait_for_rcs_connection",
                autospec=True,
            ) as mock_wait_for_rcs_connection,
            mock.patch.object(
                ffx_with_monitor.FFXWithMonitor,
                "_check_running_monitor",
                return_value=True,
                autospec=True,
            ) as mock_ffx_check_running_monitor,
        ):
            self.ffx_monitor_obj = ffx_with_monitor.FFXWithMonitor(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=_INPUT_ARGS["target_addr"],
                device_address_change=self.device_address_change,
            )
        mock_wait_for_rcs_connection.assert_called_once()
        mock_ffx_check_running_monitor.assert_called_once()

    def test_init_monitor_not_running_raises(self) -> None:
        """Test case for FFXWithMonitor() when no monitor is running."""
        with (
            mock.patch.object(
                ffx_with_monitor.FFXWithMonitor,
                "_check_running_monitor",
                return_value=False,
                autospec=True,
            ),
            self.assertRaises(ffx_errors.FfxMonitorNotRunningError) as cm,
        ):
            ffx_with_monitor.FFXWithMonitor(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
            )
        self.assertIsInstance(cm.exception, ffx_errors.FfxConnectionError)

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor, "check_connection", autospec=True
    )
    def test_init_uses_default_timeout(
        self,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Verify FFXWithMonitor() uses DEFAULT_INIT_TIMEOUT_SECS via FfxImpl.__init__()."""
        ffx_obj = ffx_with_monitor.FFXWithMonitor(
            target_name=_INPUT_ARGS["target_query"],
            config_data=_INPUT_ARGS["ffx_config_data"],
        )
        mock_check_connection.assert_called_once_with(
            ffx_obj, timeout=ffx_interface.DEFAULT_INIT_TIMEOUT_SECS
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "wait_for_rcs_connection",
        autospec=True,
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    def test_check_connection_default_unbounded(
        self,
        mock_check_running_monitor: mock.Mock,
        mock_wait_for_rcs_connection: mock.Mock,
    ) -> None:
        """Verify check_connection() forwards None when timeout is omitted."""
        self.ffx_monitor_obj.check_connection()
        mock_check_running_monitor.assert_called_once_with(
            self.ffx_monitor_obj, timeout=None
        )
        mock_wait_for_rcs_connection.assert_called_once_with(
            self.ffx_monitor_obj, timeout=None
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "wait_for_rcs_connection",
        autospec=True,
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    def test_check_connection_budgets_remaining_timeout(
        self,
        mock_check_running_monitor: mock.Mock,
        mock_wait_for_rcs_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify check_connection() subtracts monitor check time before waiting for RCS."""
        mock_time.monotonic.side_effect = (50.0, 50.0, 53.0)
        self.ffx_monitor_obj.check_connection(timeout=20.0)
        mock_check_running_monitor.assert_called_once_with(
            self.ffx_monitor_obj, timeout=20.0
        )
        mock_wait_for_rcs_connection.assert_called_once_with(
            self.ffx_monitor_obj, timeout=17.0
        )

    @parameterized.expand(
        [
            ("monitor_returned_true_at_deadline", True),
            ("monitor_returned_false_on_timeout", False),
        ]
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "wait_for_rcs_connection",
        autospec=True,
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_check_running_monitor",
        autospec=True,
    )
    def test_check_connection_monitor_timeout_expired(
        self,
        _name: str,
        monitor_running: bool,
        mock_check_running_monitor: mock.Mock,
        mock_wait_for_rcs_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify check_connection() raises FfxConnectionError when monitor check exhausts budget."""
        mock_check_running_monitor.return_value = monitor_running
        mock_time.monotonic.side_effect = (50.0, 50.0, 70.0)
        with self.assertRaisesRegex(
            ffx_errors.FfxConnectionError,
            rf"20\.0s.*{_TARGET_NAME}",
        ) as cm:
            self.ffx_monitor_obj.check_connection(timeout=20.0)
        self.assertNotIsInstance(
            cm.exception, ffx_errors.FfxMonitorNotRunningError
        )
        mock_check_running_monitor.assert_called_once_with(
            self.ffx_monitor_obj, timeout=20.0
        )
        mock_wait_for_rcs_connection.assert_not_called()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_check_running_monitor",
        autospec=True,
    )
    def test_check_connection_non_positive_timeout_fails_fast(
        self, mock_check_running_monitor: mock.Mock
    ) -> None:
        """Verify check_connection(timeout=0) fails fast before checking monitor."""
        with self.assertRaises(ValueError):
            self.ffx_monitor_obj.check_connection(timeout=0)
        mock_check_running_monitor.assert_not_called()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_info_from_target_list(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_info_from_target_list returns MonitorTargetInfo as dict."""
        self.assertEqual(
            self.ffx_monitor_obj.get_target_info_from_target_list(),
            asdict(MonitorTargetInfo(**_FFX_TARGET_INFO)),
        )
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_name(self, mock_get_target_status: mock.Mock) -> None:
        """Verify get_target_name returns nodename from _get_target_status_from_monitor."""
        self.assertEqual(self.ffx_monitor_obj.get_target_name(), _TARGET_NAME)
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_address(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_address returns IpPort from monitor status."""
        self.assertEqual(
            self.ffx_monitor_obj.get_target_address(), _TARGET_IP_PORT
        )
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(addresses=[]),
        autospec=True,
    )
    def test_get_target_address_empty_raises(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_address raises FfxCommandError when addresses is empty."""
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_monitor_obj.get_target_address()
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_board(self, mock_get_target_status: mock.Mock) -> None:
        """Verify get_target_board returns board value of fuchsia device."""
        result: str = self.ffx_monitor_obj.get_target_board()
        self.assertEqual(result, "x64")
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(rcs_state="N"),
        autospec=True,
    )
    def test_get_target_board_rcs_disconnected(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_board raises DeviceNotConnectedError when rcs_state is not Y."""
        with self.assertRaises(errors.DeviceNotConnectedError):
            self.ffx_monitor_obj.get_target_board()
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_product(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_product returns product value of fuchsia device."""
        result: str = self.ffx_monitor_obj.get_target_product()
        self.assertEqual(result, "workstation_eng")
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(rcs_state="N"),
        autospec=True,
    )
    def test_get_target_product_rcs_disconnected(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_product raises DeviceNotConnectedError when rcs_state is not Y."""
        with self.assertRaises(errors.DeviceNotConnectedError):
            self.ffx_monitor_obj.get_target_product()
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_wait_for_rcs_connection(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Test case for wait_for_rcs_connection()."""
        self.ffx_monitor_obj.wait_for_rcs_connection()
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_connection_with_timeout_raises(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Test case for wait_for_rcs_connection() giving up once the timeout
        expires while the target is not connected."""
        now = 0.0

        def _sleep(secs: float) -> None:
            nonlocal now
            now += secs

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_time.sleep.side_effect = _sleep
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            f"{_TARGET_NAME} did not connect to host within 1 seconds",
        ):
            self.ffx_monitor_obj.wait_for_rcs_connection(timeout=1)
        # Polls at 0s and 0.5s, each bounded by the time left.
        self.assertEqual(
            [
                c.kwargs["timeout"]
                for c in mock_get_target_status.call_args_list
            ],
            [1.0, 0.5],
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        side_effect=ffx_errors.FfxTimeoutError("monitor status timed out"),
        autospec=True,
    )
    def test_wait_for_rcs_connection_poll_timeout_raises_timeout(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify a monitor poll that uses up the timeout raises
        FfxTimeoutError naming the wait, chained to the poll's error."""
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            f"{_TARGET_NAME} did not connect to host within 10 seconds",
        ) as cm:
            self.ffx_monitor_obj.wait_for_rcs_connection(timeout=10)
        self.assertIsInstance(
            cm.exception.__cause__, ffx_errors.FfxTimeoutError
        )
        mock_get_target_status.assert_called_once()

    @parameterized.expand(
        [
            ("zero", 0),
            ("negative", -1.0),
            ("nan", float("nan")),
        ]
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    def test_wait_for_rcs_invalid_timeout_raises_value_error(
        self,
        _: str,
        timeout: float,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_(dis)connection() reject timeout <= 0 or NaN."""
        with self.assertRaises(ValueError):
            self.ffx_monitor_obj.wait_for_rcs_connection(timeout=timeout)
        with self.assertRaises(ValueError):
            self.ffx_monitor_obj.wait_for_rcs_disconnection(timeout=timeout)
        mock_get_target_status.assert_not_called()
        mock_ffx_impl_wait_for_rcs_disconnection.assert_not_called()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_connection_passes_remaining_timeout(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verifies wait_for_rcs_connection passes remaining timeout."""
        mock_deadline_time.monotonic.side_effect = [0.0, 2.5]
        self.ffx_monitor_obj.wait_for_rcs_connection(timeout=10.0)
        mock_get_target_status.assert_called_once_with(
            self.ffx_monitor_obj, timeout=7.5
        )
        mock_time.sleep.assert_not_called()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        side_effect=[
            MonitorTargetInfo(),
            MonitorTargetInfo(**_FFX_TARGET_INFO),
        ],
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_connection_caps_sleep_to_remaining(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verifies wait_for_rcs_connection caps sleep to remaining time."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 9.75, 9.75]
        self.ffx_monitor_obj.wait_for_rcs_connection(timeout=10.0)
        mock_time.sleep.assert_called_once_with(0.25)
        self.assertEqual(
            [
                c.kwargs["timeout"]
                for c in mock_get_target_status.call_args_list
            ],
            [10.0, 0.25],
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_connection_expires_after_poll_no_sleep(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verifies deadline expiry after poll raises without sleeping."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 10.0]
        with self.assertRaises(ffx_errors.FfxTimeoutError):
            self.ffx_monitor_obj.wait_for_rcs_connection(timeout=10.0)
        mock_get_target_status.assert_called_once_with(
            self.ffx_monitor_obj, timeout=10.0
        )
        mock_time.sleep.assert_not_called()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        side_effect=[
            MonitorTargetInfo(**_FFX_TARGET_INFO),
            dataclasses.replace(
                MonitorTargetInfo(**_FFX_TARGET_INFO), rcs_state="N"
            ),
        ],
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_disconnection_waits_for_monitor(
        self,
        mock_time: mock.Mock,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_disconnection() waits until the monitor no
        longer reports a stale RCS connection."""
        mock_time.monotonic.return_value = 0.0
        self.ffx_monitor_obj.wait_for_rcs_disconnection()
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once_with(
            self.ffx_monitor_obj, timeout=None
        )
        self.assertEqual(mock_get_target_status.call_count, 2)
        mock_time.sleep.assert_called_once_with(
            ffx_with_monitor._MONITOR_CONNECTION_POLL_INTERVAL_SECS
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_disconnection_with_timeout(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_disconnection(timeout=...) forwards timeout to
        FfxImpl and bounds the monitor polling by the remaining timeout."""
        mock_deadline_time.monotonic.side_effect = [
            0.0,  # Deadline created.
            2.0,  # Monitor deadline created after FfxImpl's wait.
            2.0,  # First poll.
            6.0,  # Sleep after the first poll.
            6.0,  # Second poll.
            10.0,  # Time is up after the second poll.
        ]
        with self.assertLogs(ffx_with_monitor._LOGGER, level="WARNING") as cm:
            self.ffx_monitor_obj.wait_for_rcs_disconnection(timeout=10.0)
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once_with(
            self.ffx_monitor_obj, timeout=10.0
        )
        # Each monitor poll only gets the time left.
        self.assertEqual(
            [
                c.kwargs["timeout"]
                for c in mock_get_target_status.call_args_list
            ],
            [8.0, 4.0],
        )
        mock_time.sleep.assert_called_once_with(
            ffx_with_monitor._MONITOR_CONNECTION_POLL_INTERVAL_SECS
        )
        self.assertTrue(any("did not observe" in msg for msg in cm.output))

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        side_effect=ffx_errors.FfxTimeoutError("monitor status timed out"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_disconnection_monitor_poll_timeout_warns(
        self,
        mock_time: mock.Mock,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify a monitor poll that times out after the target already
        disconnected logs a warning instead of raising."""
        with self.assertLogs(ffx_with_monitor._LOGGER, level="WARNING") as cm:
            self.ffx_monitor_obj.wait_for_rcs_disconnection(timeout=10.0)
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once()
        mock_get_target_status.assert_called_once()
        mock_time.sleep.assert_not_called()
        self.assertTrue(any("did not observe" in msg for msg in cm.output))

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        side_effect=[
            MonitorTargetInfo(**_FFX_TARGET_INFO),
            dataclasses.replace(
                MonitorTargetInfo(**_FFX_TARGET_INFO), target_state="Fastboot"
            ),
        ],
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_disconnection_target_state_changed(
        self,
        mock_time: mock.Mock,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_disconnection() returns once the monitor reports
        a target state other than Product, even if RCS is still reported as
        connected."""
        mock_time.monotonic.return_value = 0.0
        self.ffx_monitor_obj.wait_for_rcs_disconnection()
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once()
        self.assertEqual(mock_get_target_status.call_count, 2)

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    def test_wait_for_rcs_disconnection_target_not_in_monitor(
        self,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_disconnection() returns once the monitor no
        longer lists the target."""
        self.ffx_monitor_obj.wait_for_rcs_disconnection()
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once()
        mock_get_target_status.assert_called_once()

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_with_monitor, "time", autospec=True)
    def test_wait_for_rcs_disconnection_monitor_timeout(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_impl_wait_for_rcs_disconnection: mock.Mock,
        mock_get_target_status: mock.Mock,
    ) -> None:
        """Verify wait_for_rcs_disconnection() gives up waiting for the
        monitor once the timeout expires, without raising."""
        timeout = ffx_with_monitor._MONITOR_DISCONNECTION_TIMEOUT_SECS
        now = 0.0

        def _poll(*_: Any, **__: Any) -> MonitorTargetInfo:
            nonlocal now
            now += timeout / 2
            return MonitorTargetInfo(**_FFX_TARGET_INFO)

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_get_target_status.side_effect = _poll
        with self.assertLogs(ffx_with_monitor._LOGGER, level="WARNING"):
            self.ffx_monitor_obj.wait_for_rcs_disconnection()
        mock_ffx_impl_wait_for_rcs_disconnection.assert_called_once()
        # Each poll only gets the time left of the monitor wait.
        self.assertEqual(
            [
                c.kwargs["timeout"]
                for c in mock_get_target_status.call_args_list
            ],
            [timeout, timeout / 2],
        )

    @mock.patch.object(
        host_shell, "run", return_value='{"targets": []}', autospec=True
    )
    def test_get_target_status_includes_shared_data(
        self, mock_host_run: mock.Mock
    ) -> None:
        """Verify _get_target_status_from_monitor includes shared_data in its command."""
        result = self.ffx_monitor_obj._get_target_status_from_monitor()
        self.assertEqual(result, MonitorTargetInfo())
        mock_host_run.assert_called_once()
        cmd = mock_host_run.call_args[1]["cmd"]
        self.assertIn("-c", cmd)
        config_dict = json.loads(cmd[cmd.index("-c") + 1])
        self.assertEqual(config_dict.get("shared_data"), _SHARED_DATA)

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "run",
        return_value='{"targets": []}',
        autospec=True,
    )
    def test_get_target_status_from_monitor_with_timeout(
        self, mock_run: mock.Mock
    ) -> None:
        """Verify _get_target_status_from_monitor forwards timeout and disables failure triage."""
        self.ffx_monitor_obj._get_target_status_from_monitor(timeout=10)
        mock_run.assert_called_once_with(
            self.ffx_monitor_obj,
            cmd=["monitor", "status"],
            include_target=False,
            log_status_on_failure=False,
            timeout=10,
        )

    @parameterized.expand(
        [
            (
                "host_cmd_error",
                errors.HostCmdError("monitor status failed"),
                ffx_errors.FfxCommandError,
            ),
            (
                "timeout_error",
                errors.HoneydewTimeoutError("monitor status timed out"),
                ffx_errors.FfxTimeoutError,
            ),
        ]
    )
    @mock.patch.object(host_shell, "run", autospec=True)
    def test_get_target_status_from_monitor_does_not_recurse_on_failure(
        self,
        _: str,
        side_effect: Exception,
        expected_error: type[Exception],
        mock_host_run: mock.Mock,
    ) -> None:
        """Verify _get_target_status_from_monitor does not recurse via get_target_status on failure."""
        mock_host_run.side_effect = side_effect
        with self.assertRaises(expected_error):
            self.ffx_monitor_obj._get_target_status_from_monitor(timeout=5)
        mock_host_run.assert_called_once()

    @parameterized.expand(
        [
            ("get_target_info_from_target_list",),
            ("get_target_name",),
            ("get_target_address",),
            ("get_target_board",),
            ("get_target_product",),
        ]
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_target_getters_with_timeout(
        self, method_name: str, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify getters backed by `ffx monitor status` forward the timeout."""
        getattr(self.ffx_monitor_obj, method_name)(timeout=10)
        mock_get_target_status.assert_called_once_with(
            self.ffx_monitor_obj, timeout=10
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_get_target_status_from_monitor",
        return_value=MonitorTargetInfo(**_FFX_TARGET_INFO),
        autospec=True,
    )
    def test_get_target_address_with_no_timeout(
        self, mock_get_target_status: mock.Mock
    ) -> None:
        """Verify get_target_address forwards timeout=None to _get_target_status_from_monitor."""
        self.assertEqual(
            self.ffx_monitor_obj.get_target_address(timeout=None),
            _TARGET_IP_PORT,
        )
        mock_get_target_status.assert_called_once_with(
            self.ffx_monitor_obj, timeout=None
        )

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "run",
        return_value=json.dumps(
            {
                "targets": [
                    {
                        "nodename": _TARGET_NAME,
                        "rcs_state": "Y",
                        "serial": "<unknown>",
                        "target_type": "workstation_eng.x64",
                        "target_state": "Product",
                        "addresses": [
                            {"ip": _IPV6, "ssh_port": _SSH_PORT},
                            {"ip": _IPV6, "ssh_port": 0},
                        ],
                        "is_default": True,
                        "is_manual": False,
                    }
                ]
            }
        ),
        autospec=True,
    )
    def test_get_target_status_parses_addresses(
        self, mock_run: mock.Mock
    ) -> None:
        """Verify _get_target_status_from_monitor parses target info and normalizes ssh_port 0 to None."""
        status = self.ffx_monitor_obj._get_target_status_from_monitor()
        self.assertEqual(status.nodename, _TARGET_NAME)
        self.assertEqual(
            status.addresses,
            [
                # NOTE: `_get_target_status_from_monitor` passes JSON string `ip` to `IpPort`.
                # pyrefly: ignore[bad-argument-type]
                custom_types.IpPort(ip=_IPV6, port=_SSH_PORT),
                # pyrefly: ignore[bad-argument-type]
                custom_types.IpPort(ip=_IPV6, port=None),
            ],
        )
        mock_run.assert_called_once()

    def test_set_available_guards_operations(self) -> None:
        """Verify set_available(False) raises NotEnabledError on FFXWithMonitor operations."""
        try:
            self.ffx_monitor_obj.set_available(False)
            with self.assertRaises(errors.NotEnabledError):
                self.ffx_monitor_obj.check_connection()
            with self.assertRaises(errors.NotEnabledError):
                self.ffx_monitor_obj.wait_for_rcs_connection()
        finally:
            self.ffx_monitor_obj.set_available(True)


if __name__ == "__main__":
    unittest.main()
