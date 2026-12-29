# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for ffx_impl.py."""

import ipaddress
import json
import re
import unittest
from collections.abc import Callable
from pathlib import Path
from typing import Any
from unittest import mock

from honeydew import affordances_capable, errors
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_interface
from honeydew.transports.ffx import ffx_impl
from honeydew.transports.ffx.types import (
    DeviceData,
    MachineFormat,
    TargetInfoData,
)
from honeydew.typing import custom_types
from honeydew.utils import deadline as deadline_utils
from honeydew.utils import host_shell
from mobly import signals
from parameterized import param, parameterized

# pylint: disable=protected-access
_TARGET_NAME: str = "fuchsia-emulator"

_IPV6: str = "fe80::4fce:3102:ef13:888c%1"
_IPV6_OBJ: ipaddress.IPv6Address = ipaddress.IPv6Address(_IPV6)

_SSH_ADDRESS: ipaddress.IPv6Address = _IPV6_OBJ
_SSH_PORT = 8022
_TARGET_SSH_ADDRESS = custom_types.IpPort(ip=_SSH_ADDRESS, port=_SSH_PORT)

_LOGS_DIR: str = "/tmp/logs"
_SHARED_DATA: str = "/tmp/shared_data"
_BINARY_PATH: str = "ffx"
_LOGS_LEVEL: str = "debug"
_MDNS_ENABLED: bool = False
_ENABLE_USB: bool = False
_USB_SOCKET_PATH: str | None = None
_USB_DRIVER_AUTOSTART: bool = False
_SUBTOOLS_SEARCH_PATH: str = "/subtools"
_PROXY_TIMEOUT_SECS: int = 30
_SSH_KEEPALIVE_TIMEOUT: int = 60

_FFX_TARGET_SHOW_JSON: dict[str, Any] = {
    "target": {
        "name": _TARGET_NAME,
        "ssh_address": {"host": f"{_SSH_ADDRESS}", "port": _SSH_PORT},
        "last_reboot_graceful": "false",
        "last_reboot_reason": None,
        "uptime_nanos": -1,
    },
    "board": {
        "name": "default-board",
        "revision": None,
        "instruction_set": "x64",
    },
    "device": {
        "serial_number": "1234321",
        "retail_sku": None,
        "retail_demo": None,
        "device_id": None,
    },
    "product": {
        "audio_amplifier": None,
        "build_date": None,
        "build_name": None,
        "colorway": None,
        "display": None,
        "emmc_storage": None,
        "language": None,
        "regulatory_domain": None,
        "locale_list": None,
        "manufacturer": None,
        "microphone": None,
        "model": None,
        "name": None,
        "nand_storage": None,
        "memory": None,
        "sku": None,
    },
    "update": {"current_channel": None, "next_channel": None},
    "build": {
        "version": "2023-02-01T17:26:40+00:00",
        "product": "workstation_eng",
        "board": "x64",
        "commit": "2023-02-01T17:26:40+00:00",
    },
}

_FFX_TARGET_SHOW_OUTPUT: str = json.dumps(_FFX_TARGET_SHOW_JSON)
_FFX_TARGET_SHOW_INFO = TargetInfoData(**_FFX_TARGET_SHOW_JSON)

_FFX_TARGET_LIST_OUTPUT: str = (
    '[{"nodename":"fuchsia-emulator","rcs_state":"Y","serial":"<unknown>",'
    '"target_type":"workstation_eng.x64","target_state":"Product",'
    '"addresses":["fe80::6a47:a931:1e84:5077%1"],"is_default":true}]\n'
)

# `ffx target list --no-probe <name>` output used to look up a target address.
_TARGET_ADDRESS_OUTPUT: str = json.dumps(
    [{"addresses": [{"type": "Ip", "ip": "::1", "ssh_port": 8022}]}]
)

_FFX_TARGET_INFO: dict[str, Any] = {
    "nodename": _TARGET_NAME,
    "rcs_state": "Y",
    "serial": "<unknown>",
    "target_type": "workstation_eng.x64",
    "target_state": "Product",
    "addresses": ["fe80::6a47:a931:1e84:5077%1"],
    "is_default": True,
}

_FFX_TARGET_LIST_JSON: list[dict[str, Any]] = [_FFX_TARGET_INFO]

_FFX_TARGET_STATUS_OUTPUT: str = (
    r'\[✓\] Device resolved to node: "fuchsia-emulator".*'
    r".*"
    r"\[✓\] Connected"
    r".*"
    r"\[✓\] All checks passed\."
)

_FFX_TARGET_STATUS_FULL_OUTPUT: str = (
    '[✓] Device resolved to node: "fuchsia-emulator" in product '
    "state (addrs: [fe80::6bab:2908:a0c9:7e6d%2])\n"
    "[✓] Connected\n"
    "[✓] Success\n"
    "[✓] All checks passed.\n"
)

_FFX_TARGET_WAIT_MACHINE_RAW: str = ""

_INPUT_ARGS: dict[str, Any] = {
    "target_query": _TARGET_NAME,
    "target_addr": _TARGET_SSH_ADDRESS,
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
    "run_cmd": ffx_impl._FFX_CMDS["TARGET_SHOW"],
    "run_machine_cmd": ffx_impl._FFX_CMDS["TARGET_WAIT"],
}

_MOCK_ADDRESS = json.dumps(
    [
        {
            "nodename": "fuchsia-emulator",
            "rcs_state": "Y",
            "serial": "<unknown>",
            "target_type": "core.x64",
            "target_state": "Product",
            "addresses": [
                {"type": "Ip", "ip": f"{_IPV6}", "ssh_port": _SSH_PORT}
            ],
            "is_default": False,
            "is_manual": False,
        }
    ]
)

_MOCK_USB_ADDRESS = json.dumps(
    [
        {
            "nodename": "fuchsia-emulator",
            "rcs_state": "Y",
            "serial": "<unknown>",
            "target_type": "core.x64",
            "target_state": "Product",
            "addresses": [{"type": "Usb", "cid": 42}],
            "is_default": False,
            "is_manual": False,
        }
    ]
)

_MOCK_ARGS: dict[str, Any] = {
    "ffx_target_show_output": _FFX_TARGET_SHOW_OUTPUT,
    "ffx_target_show_json": _FFX_TARGET_SHOW_JSON,
    "ffx_target_show_object": _FFX_TARGET_SHOW_INFO,
    "ffx_target_ssh_address_output": _MOCK_ADDRESS,
    "ffx_target_list_output": _FFX_TARGET_LIST_OUTPUT,
    "ffx_target_list_json": _FFX_TARGET_LIST_JSON,
    "ffx_target_wait_machine": _FFX_TARGET_WAIT_MACHINE_RAW,
    "ffx_target_status_output": _FFX_TARGET_STATUS_FULL_OUTPUT,
}

_EXPECTED_VALUES: dict[str, Any] = {
    "ffx_target_show_output": _FFX_TARGET_SHOW_OUTPUT,
    "ffx_target_show_object": _FFX_TARGET_SHOW_INFO,
    "ffx_target_show_json": _FFX_TARGET_SHOW_JSON,
    "ffx_target_list_json": _FFX_TARGET_LIST_JSON,
    "ffx_target_wait_machine": _FFX_TARGET_WAIT_MACHINE_RAW,
    "ffx_target_status_output": _FFX_TARGET_STATUS_OUTPUT,
}


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom name function method."""
    test_func_name: str = testcase_func.__name__

    params_dict: dict[str, Any] = param_arg.args[0]
    test_label: str = parameterized.to_safe_name(params_dict["label"])

    return f"{test_func_name}_with_{test_label}"


class FfxTests(unittest.TestCase):
    """Unit tests for ffx_impl.FfxImpl"""

    def setUp(self) -> None:
        super().setUp()

        with (
            mock.patch.object(
                ffx_impl.FfxImpl,
                "check_connection",
                autospec=True,
            ) as mock_ffx_check_connection,
        ):
            self.ffx_obj_wo_ip = ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
            )
        mock_ffx_check_connection.assert_called()

        mock_ffx_check_connection.reset_mock()

        self.device_address_change = mock.MagicMock(
            spec=affordances_capable.FuchsiaDeviceAddressChange
        )
        with (
            mock.patch.object(
                ffx_impl.FfxImpl,
                "check_connection",
                autospec=True,
            ) as mock_ffx_check_connection,
        ):
            self.ffx_obj_with_ip = ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=_INPUT_ARGS["target_addr"],
                device_address_change=self.device_address_change,
            )
        mock_ffx_check_connection.assert_called()
        self.device_address_change.register_for_on_device_address_change.assert_called_once()

    def test_ffx_init_with_target_addr(self) -> None:
        """Test case for ffx_impl.FfxImpl() when called with target_addr."""
        target_addr = custom_types.IpPort(
            ipaddress.ip_address("127.0.0.1"), None
        )
        with mock.patch.object(
            ffx_impl.FfxImpl,
            "check_connection",
            autospec=True,
        ):
            ffx_obj = ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=target_addr,
                device_address_change=self.device_address_change,
            )
        self.assertEqual(ffx_obj._target_addr, target_addr)

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_USB_ADDRESS,
        autospec=True,
    )
    def test_ffx_init_with_usb_target_addr_refreshes_stale_cid(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify FfxImpl() refreshes a stale UsbAddress by target_name before check_connection()."""
        stale_usb = custom_types.UsbAddress(target_id=7)
        observed_addr_during_check: custom_types.TargetAddr | None = None

        def _record_addr(
            instance: ffx_impl.FfxImpl,
            timeout: float | None = None,  # pylint: disable=unused-argument
        ) -> None:
            nonlocal observed_addr_during_check
            observed_addr_during_check = instance._target_addr

        with mock.patch.object(
            ffx_impl.FfxImpl,
            "check_connection",
            side_effect=_record_addr,
            autospec=True,
        ):
            ffx_obj = ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=stale_usb,
                device_address_change=self.device_address_change,
            )

        expected_usb = custom_types.UsbAddress(target_id=42)
        mock_ffx_run.assert_called_once()
        self.assertEqual(observed_addr_during_check, expected_usb)
        self.assertEqual(ffx_obj._target_addr, expected_usb)

    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_ffx_init_uses_default_timeout(
        self,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Verify FfxImpl() passes DEFAULT_INIT_TIMEOUT_SECS to check_connection()."""
        ffx_obj = ffx_impl.FfxImpl(
            target_name=_INPUT_ARGS["target_query"],
            config_data=_INPUT_ARGS["ffx_config_data"],
        )
        mock_check_connection.assert_called_once_with(
            ffx_obj, timeout=ffx_interface.DEFAULT_INIT_TIMEOUT_SECS
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        return_value=custom_types.UsbAddress(target_id=42),
        autospec=True,
    )
    def test_ffx_init_usb_budgets_remaining_timeout(
        self,
        mock_get_target_address: mock.Mock,
        mock_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify FfxImpl() budgets remaining timeout across USB refresh and check_connection()."""
        mock_time.monotonic.side_effect = (100.0, 105.0)
        ffx_obj = ffx_impl.FfxImpl(
            target_name=_INPUT_ARGS["target_query"],
            config_data=_INPUT_ARGS["ffx_config_data"],
            target_addr=custom_types.UsbAddress(target_id=7),
            device_address_change=self.device_address_change,
        )
        mock_get_target_address.assert_called_once_with(
            ffx_obj,
            refresh=True,
            timeout=ffx_interface.DEFAULT_INIT_TIMEOUT_SECS,
        )
        mock_check_connection.assert_called_once_with(
            ffx_obj, timeout=ffx_interface.DEFAULT_INIT_TIMEOUT_SECS - 5.0
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        return_value=custom_types.UsbAddress(target_id=42),
        autospec=True,
    )
    def test_ffx_init_usb_timeout_expired_before_check_connection(
        self,
        _mock_get_target_address: mock.Mock,
        mock_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify FfxImpl() raises FfxTimeoutError when USB refresh consumes the budget."""
        mock_time.monotonic.side_effect = (
            100.0,
            100.0 + ffx_interface.DEFAULT_INIT_TIMEOUT_SECS,
        )
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            rf"{re.escape(str(ffx_interface.DEFAULT_INIT_TIMEOUT_SECS))}s.*{_TARGET_NAME}",
        ):
            ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=custom_types.UsbAddress(target_id=7),
                device_address_change=self.device_address_change,
            )
        mock_check_connection.assert_not_called()

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        side_effect=ffx_errors.FfxCommandError("No 'Usb' address found"),
        autospec=True,
    )
    def test_ffx_init_usb_command_error_at_deadline_raises_timeout(
        self,
        _mock_get_target_address: mock.Mock,
        mock_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify FfxImpl() converts USB refresh FfxCommandError to FfxTimeoutError at deadline."""
        mock_time.monotonic.side_effect = (
            100.0,
            100.0 + ffx_interface.DEFAULT_INIT_TIMEOUT_SECS,
        )
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            rf"{re.escape(str(ffx_interface.DEFAULT_INIT_TIMEOUT_SECS))}s.*{_TARGET_NAME}.*No 'Usb' address found",
        ) as ctx:
            ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=custom_types.UsbAddress(target_id=7),
                device_address_change=self.device_address_change,
            )
        self.assertIsInstance(
            ctx.exception.__cause__, ffx_errors.FfxCommandError
        )
        mock_check_connection.assert_not_called()

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        side_effect=ffx_errors.FfxCommandError("ffx error"),
        autospec=True,
    )
    def test_ffx_init_usb_command_error_propagates_when_not_timed_out(
        self,
        _mock_get_target_address: mock.Mock,
        mock_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify FfxImpl() propagates USB refresh FfxCommandError before deadline."""
        mock_time.monotonic.side_effect = (100.0, 105.0)
        with self.assertRaisesRegex(ffx_errors.FfxCommandError, "ffx error"):
            ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=custom_types.UsbAddress(target_id=7),
                device_address_change=self.device_address_change,
            )
        mock_check_connection.assert_not_called()

    def test_ffx_init_with_target_addr_raises_when_no_device_address_change(
        self,
    ) -> None:
        """Test case for ffx_impl.FfxImpl() when called with target_addr and no device_address_change."""
        with self.assertRaises(ValueError):
            ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=_INPUT_ARGS["ffx_config_data"],
                target_addr=custom_types.IpPort(
                    ipaddress.ip_address("127.0.0.1"), None
                ),
            )

    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_on_device_address_change(
        self, mock_check_connection: mock.Mock
    ) -> None:
        """Test case for _on_device_address_change()."""
        new_addr = custom_types.IpPort(ipaddress.ip_address("127.0.0.1"), 8022)
        self.ffx_obj_with_ip._on_device_address_change(new_addr)
        self.assertEqual(self.ffx_obj_with_ip._target_addr, new_addr)
        mock_check_connection.assert_called_once_with(
            self.ffx_obj_with_ip,
            timeout=ffx_impl._ADDRESS_CHANGE_CHECK_CONNECTION_TIMEOUT_SECS,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_info_from_target_show",
        return_value=_FFX_TARGET_SHOW_INFO,
        autospec=True,
    )
    def test_serial_number(
        self, mock_get_target_info_from_target_show: mock.Mock
    ) -> None:
        """Verify serial_number property returns serial number from target show."""
        self.assertEqual(self.ffx_obj_wo_ip.serial_number, "1234321")
        mock_get_target_info_from_target_show.assert_called_once_with(
            self.ffx_obj_wo_ip
        )

    @mock.patch.object(
        ffx_impl.FfxImpl, "wait_for_rcs_connection", autospec=True
    )
    def test_check_connection(
        self, mock_wait_for_rcs_connection: mock.Mock
    ) -> None:
        """Test case for check_connection()"""
        self.ffx_obj_with_ip.check_connection()

        mock_wait_for_rcs_connection.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        side_effect=errors.DeviceNotConnectedError(
            ffx_impl._DEVICE_NOT_CONNECTED
        ),
        autospec=True,
    )
    def test_check_connection_raises(
        self, mock_wait_for_rcs_connection: mock.Mock
    ) -> None:
        """Test case for check_connection() raising ffx_errors.FfxConnectionError"""
        with self.assertRaises(ffx_errors.FfxConnectionError):
            self.ffx_obj_with_ip.check_connection()

        mock_wait_for_rcs_connection.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl, "wait_for_rcs_connection", autospec=True
    )
    def test_check_connection_non_positive_timeout_fails_fast(
        self, mock_wait_for_rcs_connection: mock.Mock
    ) -> None:
        """Verify check_connection(timeout=0) fails fast without waiting."""
        with self.assertRaises(ValueError):
            self.ffx_obj_with_ip.check_connection(timeout=0)
        mock_wait_for_rcs_connection.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_show_output"],
        autospec=True,
    )
    def test_get_target_info_from_target_show(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_info_from_target_show()."""
        self.assertEqual(
            self.ffx_obj_with_ip.get_target_info_from_target_show(),
            _EXPECTED_VALUES["ffx_target_show_object"],
        )

        mock_ffx_run.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_list_output"],
        autospec=True,
    )
    def test_get_target_info_from_target_list(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for get_target_info_from_target_list()."""
        mock_ffx_run.return_value = _MOCK_ARGS["ffx_target_list_output"]

        self.assertEqual(
            self.ffx_obj_with_ip.get_target_info_from_target_list(),
            _EXPECTED_VALUES["ffx_target_list_json"][0],
        )

        mock_ffx_run.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value="[]",
        autospec=True,
    )
    def test_get_target_info_from_target_list_exception(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case for get_target_info_from_target_list() raising exception."""
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_with_ip.get_target_info_from_target_list()
        mock_ffx_run.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_get_target_address_cached(self, mock_ffx_run: mock.Mock) -> None:
        """Verify get_target_address returns cached address without command."""
        self.assertEqual(
            self.ffx_obj_with_ip.get_target_address(), _TARGET_SSH_ADDRESS
        )
        mock_ffx_run.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_get_target_address_refresh(self, mock_ffx_run: mock.Mock) -> None:
        """Verify get_target_address(refresh=True) resolves via command even when cached."""
        self.assertEqual(
            self.ffx_obj_with_ip.get_target_address(refresh=True),
            _TARGET_SSH_ADDRESS,
        )
        mock_ffx_run.assert_called_once()

    @mock.patch("honeydew.transports.ffx.ffx_impl.time.sleep")
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=[
            _MOCK_USB_ADDRESS,
            _MOCK_ARGS["ffx_target_ssh_address_output"],
        ],
        autospec=True,
    )
    def test_get_target_address_refresh_retries_until_expected_type_appears(
        self, mock_ffx_run: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Verify get_target_address(refresh=True) retries when expected address type is not yet in addresses."""
        self.assertEqual(
            self.ffx_obj_with_ip.get_target_address(refresh=True),
            _TARGET_SSH_ADDRESS,
        )
        self.assertEqual(mock_ffx_run.call_count, 2)
        mock_sleep.assert_called_once_with(
            ffx_impl._RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS
        )

    @mock.patch("honeydew.transports.ffx.ffx_impl.time.sleep")
    @mock.patch(
        "honeydew.transports.ffx.ffx_impl.time.monotonic",
        side_effect=[0.0, 10.0, 35.0],
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_USB_ADDRESS,
        autospec=True,
    )
    def test_get_target_address_refresh_raises_when_expected_ip_type_missing(
        self,
        mock_ffx_run: mock.Mock,
        mock_monotonic: mock.Mock,
        mock_sleep: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True) raises FfxCommandError when expected IP address never appears."""
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_with_ip.get_target_address(refresh=True)
        self.assertEqual(mock_ffx_run.call_count, 2)
        mock_sleep.assert_called_once()

    @mock.patch("honeydew.transports.ffx.ffx_impl.time.sleep")
    @mock.patch(
        "honeydew.transports.ffx.ffx_impl.time.monotonic",
        side_effect=[0.0, 35.0],
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_get_target_address_refresh_raises_when_expected_usb_type_missing(
        self,
        mock_ffx_run: mock.Mock,
        mock_monotonic: mock.Mock,
        mock_sleep: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True) raises FfxCommandError when expected USB address never appears."""
        self.ffx_obj_wo_ip._target_addr = custom_types.UsbAddress(target_id=42)
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True)
        mock_ffx_run.assert_called_once()
        mock_sleep.assert_not_called()

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=(
            ffx_errors.FfxCommandError(
                f'{{"type":"user","message":"Device {_TARGET_NAME} not found.","code":2}}'
            ),
            json.dumps([]),
            json.dumps([{"nodename": _TARGET_NAME, "addresses": []}]),
            _MOCK_USB_ADDRESS,
        ),
        autospec=True,
    )
    def test_get_target_address_refresh_retries_on_transient_missing_target(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True) retries when target or addresses are transiently missing."""
        mock_deadline_time.monotonic.side_effect = (0.0, 2.0, 4.0, 6.0)
        self.ffx_obj_wo_ip._target_addr = custom_types.UsbAddress(target_id=3)

        self.assertEqual(
            self.ffx_obj_wo_ip.get_target_address(refresh=True),
            custom_types.UsbAddress(target_id=42),
        )
        self.assertEqual(mock_ffx_run.call_count, 4)
        self.assertEqual(mock_time.sleep.call_count, 3)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError(
            f'{{"type":"user","message":"Device {_TARGET_NAME} not found.","code":2}}'
        ),
        autospec=True,
    )
    def test_get_target_address_refresh_raises_after_deadline_on_missing_target(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True) raises FfxCommandError when target remains missing past deadline."""
        mock_deadline_time.monotonic.side_effect = (0.0, 10.0, 35.0)
        self.ffx_obj_wo_ip._target_addr = custom_types.UsbAddress(target_id=3)

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True)
        self.assertEqual(mock_ffx_run.call_count, 2)
        mock_time.sleep.assert_called_once_with(
            ffx_impl._RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS
        )

    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError("Invalid arguments"),
        autospec=True,
    )
    def test_get_target_address_refresh_does_not_retry_unexpected_command_error(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True) fails immediately on non-not-found FfxCommandError."""
        mock_time.monotonic.return_value = 0.0
        self.ffx_obj_wo_ip._target_addr = custom_types.UsbAddress(target_id=3)

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True)
        mock_ffx_run.assert_called_once()
        mock_time.sleep.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_get_target_address_resolves_ip(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_address resolves IpPort via command when not cached."""
        self.assertEqual(
            self.ffx_obj_wo_ip.get_target_address(), _TARGET_SSH_ADDRESS
        )
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_USB_ADDRESS,
        autospec=True,
    )
    def test_get_target_address_resolves_usb(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_address resolves UsbAddress via command when not cached."""
        self.assertEqual(
            self.ffx_obj_wo_ip.get_target_address(),
            custom_types.UsbAddress(target_id=42),
        )
        mock_ffx_run.assert_called_once()

    @parameterized.expand(
        [
            ("missing_type", [{"addresses": [{}]}]),
            ("unknown_type", [{"addresses": [{"type": "Unknown"}]}]),
            ("ip_missing_ip", [{"addresses": [{"type": "Ip"}]}]),
            (
                "ip_invalid_ip",
                [{"addresses": [{"type": "Ip", "ip": "invalid_ip"}]}],
            ),
            ("usb_missing_cid", [{"addresses": [{"type": "Usb"}]}]),
            ("empty_list", []),
        ]
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_get_target_address_invalid_json_raises(
        self,
        _: str,
        invalid_payload: list[dict[str, Any]],
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verify get_target_address raises FfxCommandError on invalid JSON."""
        mock_ffx_run.return_value = json.dumps(invalid_payload)
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address()

    @mock.patch.object(
        host_shell,
        "run",
        return_value=json.dumps(
            [
                {
                    "nodename": "fuchsia-emulator",
                    "rcs_state": "Y",
                    "serial": "<unknown>",
                    "target_type": "core.x64",
                    "target_state": "Product",
                    "addresses": [
                        {
                            "type": "Ip",
                            "ip": "fe80::1",
                            "ssh_port": 8022,
                        }
                    ],
                    "is_default": False,
                    "is_manual": False,
                }
            ]
        ),
        autospec=True,
    )
    def test_get_target_address_no_scope(self, mock_ffx_run: mock.Mock) -> None:
        """Verify get_target_address works with IP addresses that have no scope."""
        expected = custom_types.IpPort(
            ip=ipaddress.ip_address("fe80::1"), port=8022
        )
        self.assertEqual(self.ffx_obj_wo_ip.get_target_address(), expected)
        mock_ffx_run.assert_called()

    @mock.patch.object(
        host_shell,
        "run",
        return_value=json.dumps(
            [
                {
                    "nodename": "fuchsia-emulator",
                    "rcs_state": "Y",
                    "serial": "<unknown>",
                    "target_type": "core.x64",
                    "target_state": "Product",
                    "addresses": [
                        {
                            "type": "Ip",
                            "ip": "192.168.42.12",
                            "ssh_port": 8022,
                        }
                    ],
                    "is_default": False,
                    "is_manual": False,
                }
            ]
        ),
        autospec=True,
    )
    def test_get_target_address_ipv4(self, mock_ffx_run: mock.Mock) -> None:
        """Verify get_target_address works with IPv4 addresses."""
        expected = custom_types.IpPort(
            ip=ipaddress.ip_address("192.168.42.12"), port=8022
        )
        self.assertEqual(self.ffx_obj_wo_ip.get_target_address(), expected)
        mock_ffx_run.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_info_from_target_show",
        return_value=_MOCK_ARGS["ffx_target_show_object"],
        autospec=True,
    )
    def test_get_target_board(
        self, mock_get_target_info_from_target_show: mock.Mock
    ) -> None:
        """Verify ffx.get_target_board returns board value of fuchsia device."""
        result: str = self.ffx_obj_with_ip.get_target_board()
        expected: str | None = _FFX_TARGET_SHOW_INFO.build.board

        self.assertEqual(result, expected)

        mock_get_target_info_from_target_show.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_info_from_target_show",
        return_value=_MOCK_ARGS["ffx_target_show_object"],
        autospec=True,
    )
    def test_get_target_product(
        self, mock_get_target_info_from_target_show: mock.Mock
    ) -> None:
        """Verify ffx.get_target_product returns product value of fuchsia
        device."""
        result: str = self.ffx_obj_with_ip.get_target_product()
        expected: str | None = _FFX_TARGET_SHOW_INFO.build.product

        self.assertEqual(result, expected)

        mock_get_target_info_from_target_show.assert_called()

    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_show_output"],
        autospec=True,
    )
    def test_ffx_run(self, mock_host_shell_run: mock.Mock) -> None:
        """Test case for ffx.run()"""
        expected_config = {
            "log": {"dir": _LOGS_DIR, "level": _LOGS_LEVEL},
            "shared_data": _SHARED_DATA,
            "ffx": {"subtool-search-paths": [_SUBTOOLS_SEARCH_PATH]},
            "proxy": {"timeout_secs": _PROXY_TIMEOUT_SECS},
            "ssh": {"keepalive_timeout": _SSH_KEEPALIVE_TIMEOUT},
            "connectivity": {
                "enable_usb": _ENABLE_USB,
                "usb_driver_autostart": _USB_DRIVER_AUTOSTART,
            },
        }

        self.assertEqual(
            self.ffx_obj_with_ip.run(cmd=_INPUT_ARGS["run_cmd"]),
            _EXPECTED_VALUES["ffx_target_show_output"],
        )

        mock_host_shell_run.assert_called_with(
            [
                _BINARY_PATH,
                "--strict",
                "-t",
                str(_TARGET_SSH_ADDRESS),
                "--machine",
                "json",
                "-o",
                str(Path(_LOGS_DIR) / "ffx.log"),
                "-c",
                json.dumps(expected_config),
                "-c",
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
            ]
            + ffx_impl._FFX_CMDS["TARGET_SHOW"],
            capture_output=True,
            log_output=True,
            timeout=None,
        )

    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_wait_machine"],
        autospec=True,
    )
    def test_ffx_run_machine(self, mock_host_shell_run: mock.Mock) -> None:
        """Test case for ffx.run()"""
        expected_config = {
            "log": {"dir": _LOGS_DIR, "level": _LOGS_LEVEL},
            "shared_data": _SHARED_DATA,
            "ffx": {"subtool-search-paths": [_SUBTOOLS_SEARCH_PATH]},
            "proxy": {"timeout_secs": _PROXY_TIMEOUT_SECS},
            "ssh": {"keepalive_timeout": _SSH_KEEPALIVE_TIMEOUT},
            "connectivity": {
                "enable_usb": _ENABLE_USB,
                "usb_driver_autostart": _USB_DRIVER_AUTOSTART,
            },
        }

        self.assertEqual(
            self.ffx_obj_with_ip.run(
                cmd=_INPUT_ARGS["run_machine_cmd"], machine=MachineFormat.RAW
            ),
            _EXPECTED_VALUES["ffx_target_wait_machine"],
        )

        mock_host_shell_run.assert_called_with(
            [
                _BINARY_PATH,
                "--strict",
                "-t",
                str(_TARGET_SSH_ADDRESS),
                "--machine",
                "raw",
                "-o",
                str(Path(_LOGS_DIR) / "ffx.log"),
                "-c",
                json.dumps(expected_config),
                "-c",
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
            ]
            + ffx_impl._FFX_CMDS["TARGET_WAIT"],
            capture_output=True,
            log_output=True,
            timeout=None,
        )

    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_show_output"],
        autospec=True,
    )
    def test_ffx_run_with_ssh_auth_sock_and_identities_only(
        self, mock_host_shell_run: mock.Mock
    ) -> None:
        """Test case for ffx.run() with ssh_auth_sock and identities_only."""
        config_data = ffx_config.FfxConfigData(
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
            ssh_auth_sock="/tmp/custom_sock",
            identities_only=True,
            shared_data=_SHARED_DATA,
        )
        with mock.patch.object(
            ffx_impl.FfxImpl,
            "check_connection",
            autospec=True,
        ):
            ffx_obj = ffx_impl.FfxImpl(
                target_name=_INPUT_ARGS["target_query"],
                config_data=config_data,
                target_addr=_INPUT_ARGS["target_addr"],
                device_address_change=self.device_address_change,
            )

        expected_config = {
            "log": {"dir": _LOGS_DIR, "level": _LOGS_LEVEL},
            "shared_data": _SHARED_DATA,
            "ffx": {"subtool-search-paths": [_SUBTOOLS_SEARCH_PATH]},
            "proxy": {"timeout_secs": _PROXY_TIMEOUT_SECS},
            "ssh": {
                "keepalive_timeout": _SSH_KEEPALIVE_TIMEOUT,
                "auth-sock": "/tmp/custom_sock",
                "identities-only": True,
            },
            "connectivity": {
                "enable_usb": _ENABLE_USB,
                "usb_driver_autostart": _USB_DRIVER_AUTOSTART,
            },
        }

        self.assertEqual(
            ffx_obj.run(cmd=_INPUT_ARGS["run_cmd"]),
            _EXPECTED_VALUES["ffx_target_show_output"],
        )

        mock_host_shell_run.assert_called_with(
            [
                _BINARY_PATH,
                "--strict",
                "-t",
                str(_TARGET_SSH_ADDRESS),
                "--machine",
                "json",
                "-o",
                str(Path(_LOGS_DIR) / "ffx.log"),
                "-c",
                json.dumps(expected_config),
                "-c",
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
            ]
            + ffx_impl._FFX_CMDS["TARGET_SHOW"],
            capture_output=True,
            log_output=True,
            timeout=None,
        )

    @parameterized.expand(
        [
            (
                {
                    "label": "DeviceNotConnectedError",
                    "side_effect": errors.HostCmdError(
                        ffx_impl._DEVICE_NOT_CONNECTED,
                    ),
                    "expected_error": errors.DeviceNotConnectedError,
                },
            ),
            (
                {
                    "label": "FfxCommandError",
                    "side_effect": errors.HostCmdError(
                        "command output and error",
                    ),
                    "expected_error": ffx_errors.FfxCommandError,
                },
            ),
            (
                {
                    "label": "TimeoutExpired",
                    "side_effect": errors.HoneydewTimeoutError(
                        "timed out",
                    ),
                    "expected_error": ffx_errors.FfxTimeoutError,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_ffx_run_exceptions(
        self,
        parameterized_dict: dict[str, Any],
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for ffx.run() raising different
        exceptions."""
        mock_host_shell_run.side_effect = parameterized_dict["side_effect"]

        with self.assertRaises(parameterized_dict["expected_error"]):
            self.ffx_obj_with_ip.run(cmd=_INPUT_ARGS["run_cmd"])

        mock_host_shell_run.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_ffx_run_test_component(self, mock_ffx_run: mock.Mock) -> None:
        """Test case for ffx.run_test_component()"""
        self.ffx_obj_with_ip.run_test_component(
            "fuchsia-pkg://fuchsia.com/testing#meta/test.cm",
            ffx_test_args=["--foo", "bar"],
            test_component_args=["baz", "--x", "2"],
            capture_output=False,
        )

        mock_ffx_run.assert_called_with(
            self.ffx_obj_with_ip,
            [
                "test",
                "run",
                "fuchsia-pkg://fuchsia.com/testing#meta/test.cm",
                "--foo",
                "bar",
                "--",
                "baz",
                "--x",
                "2",
            ],
            timeout=None,
            capture_output=False,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_ffx_run_shell_cmd(self, mock_ffx_run: mock.Mock) -> None:
        """Test case for ffx.run_shell_cmd()"""
        self.ffx_obj_with_ip.run_shell_cmd(
            cmd="killall iperf3",
            capture_output=True,
        )

        mock_ffx_run.assert_called_with(
            self.ffx_obj_with_ip,
            [
                "target",
                "shell",
                "killall iperf3",
            ],
            timeout=None,
            capture_output=True,
            machine=MachineFormat.RAW,
            log_status_on_failure=True,
        )

    @mock.patch.object(
        host_shell,
        "popen",
        return_value=None,
        autospec=True,
    )
    def test_ffx_popen(self, mock_host_shell_popen: mock.Mock) -> None:
        """Test case for ffx.popen()"""
        self.ffx_obj_with_ip.popen(
            cmd=["a", "b", "c"],
            # Popen forwards arbitrary kvargs to subprocess.Popen
            stdout="abc",
        )

        expected_config = {
            "log": {"dir": _LOGS_DIR, "level": _LOGS_LEVEL},
            "shared_data": _SHARED_DATA,
            "ffx": {"subtool-search-paths": [_SUBTOOLS_SEARCH_PATH]},
            "proxy": {"timeout_secs": _PROXY_TIMEOUT_SECS},
            "ssh": {"keepalive_timeout": _SSH_KEEPALIVE_TIMEOUT},
            "connectivity": {
                "enable_usb": _ENABLE_USB,
                "usb_driver_autostart": _USB_DRIVER_AUTOSTART,
            },
        }

        mock_host_shell_popen.assert_called_with(
            [
                _BINARY_PATH,
                "--strict",
                "-t",
                str(_TARGET_SSH_ADDRESS),
                "--machine",
                "raw",
                "-o",
                str(Path(_LOGS_DIR) / "ffx.log"),
                "-c",
                json.dumps(expected_config),
                "-c",
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
            ]
            + ["a", "b", "c"],
            stdout="abc",
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_info_from_target_show",
        return_value=_MOCK_ARGS["ffx_target_show_object"],
        autospec=True,
    )
    def test_get_target_name(
        self, mock_ffx_get_target_info_from_target_show: mock.Mock
    ) -> None:
        """Verify get_target_name returns the name of the fuchsia device."""
        self.assertEqual(self.ffx_obj_with_ip.get_target_name(), _TARGET_NAME)

        mock_ffx_get_target_info_from_target_show.assert_called()

    @mock.patch.object(ffx_impl.FfxImpl, "run", return_value="", autospec=True)
    def test_wait_for_rcs_connection(self, mock_ffx_run: mock.Mock) -> None:
        """Test case for ffx.wait_for_rcs_connection()"""
        self.ffx_obj_with_ip.wait_for_rcs_connection()
        mock_ffx_run.assert_called_once()
        _, kwargs = mock_ffx_run.call_args
        self.assertEqual(kwargs["cmd"], ["target", "wait", "--timeout", "0"])
        self.assertIsNone(kwargs["timeout"])

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "run", return_value="", autospec=True)
    def test_wait_for_rcs_connection_with_timeout(
        self, mock_ffx_run: mock.Mock, mock_deadline_time: mock.Mock
    ) -> None:
        """Test case for ffx.wait_for_rcs_connection() with a timeout passes
        the timeout to `ffx target wait` and bounds the host-side process."""
        mock_deadline_time.monotonic.return_value = 0.0
        self.ffx_obj_with_ip.wait_for_rcs_connection(timeout=10)

        mock_ffx_run.assert_called_once()
        _, kwargs = mock_ffx_run.call_args
        self.assertEqual(kwargs["cmd"], ["target", "wait", "--timeout", "10"])
        self.assertEqual(
            kwargs["timeout"], 10 + ffx_impl._TARGET_WAIT_HOST_SLACK_SEC
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "run", return_value="", autospec=True)
    def test_wait_for_rcs_connection_sub_second_timeout_never_passes_zero(
        self, mock_ffx_run: mock.Mock, mock_deadline_time: mock.Mock
    ) -> None:
        """Verify a timeout under a second gives `ffx target wait --timeout 1`,
        never 0 (which means wait forever)."""
        mock_deadline_time.monotonic.return_value = 0.0
        self.ffx_obj_with_ip.wait_for_rcs_connection(timeout=0.3)

        _, kwargs = mock_ffx_run.call_args
        self.assertEqual(kwargs["cmd"], ["target", "wait", "--timeout", "1"])

    @parameterized.expand(
        [
            ("zero", 0),
            ("negative", -1.0),
            ("nan", float("nan")),
        ]
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_wait_for_rcs_invalid_timeout_raises_value_error(
        self, _: str, timeout: float, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify wait_for_rcs_(dis)connection() reject timeout <= 0 or NaN."""
        for include_target_name in (False, True):
            with self.assertRaises(ValueError):
                self.ffx_obj_with_ip.wait_for_rcs_connection(
                    include_target_name=include_target_name, timeout=timeout
                )
        with self.assertRaises(ValueError):
            self.ffx_obj_with_ip.wait_for_rcs_disconnection(timeout=timeout)
        mock_ffx_run.assert_not_called()

    @parameterized.expand(
        [
            (
                "device_not_connected",
                errors.DeviceNotConnectedError(ffx_impl._DEVICE_NOT_CONNECTED),
            ),
            ("command_error", ffx_errors.FfxCommandError("wait failed")),
            ("host_timeout", ffx_errors.FfxTimeoutError("killed")),
        ]
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_wait_for_rcs_connection_raises_timeout_when_deadline_passed(
        self,
        _: str,
        run_error: Exception,
        mock_ffx_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify `ffx target wait` failing once the timeout has passed raises
        FfxTimeoutError chained to the original error."""
        mock_deadline_time.monotonic.side_effect = (0.0, 0.0, 10.0)
        mock_ffx_run.side_effect = run_error
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            f"{_TARGET_NAME} did not connect to host within 10 seconds",
        ) as cm:
            self.ffx_obj_with_ip.wait_for_rcs_connection(timeout=10)
        self.assertIs(cm.exception.__cause__, run_error)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError("wait --down failed"),
        autospec=True,
    )
    def test_wait_for_rcs_disconnection_raises_timeout_when_deadline_passed(
        self, mock_ffx_run: mock.Mock, mock_deadline_time: mock.Mock
    ) -> None:
        """Verify `ffx target wait --down` failing once the timeout has passed
        raises FfxTimeoutError chained to the original error."""
        mock_deadline_time.monotonic.side_effect = (0.0, 0.0, 10.0)
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            f"{_TARGET_NAME} did not disconnect from host within 10 seconds",
        ) as cm:
            self.ffx_obj_with_ip.wait_for_rcs_disconnection(timeout=10)
        self.assertIsInstance(
            cm.exception.__cause__, ffx_errors.FfxCommandError
        )
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError("wait --down failed"),
        autospec=True,
    )
    def test_wait_for_rcs_disconnection_keeps_error_before_deadline(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify an immediate `ffx target wait --down` failure keeps its
        error while the timeout still has time left."""
        with self.assertRaises(ffx_errors.FfxCommandError) as cm:
            self.ffx_obj_with_ip.wait_for_rcs_disconnection(timeout=10)
        self.assertNotIsInstance(cm.exception, ffx_errors.FfxTimeoutError)
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl, "wait_for_rcs_connection", autospec=True
    )
    def test_check_connection_with_timeout(
        self, mock_wait_for_rcs_connection: mock.Mock
    ) -> None:
        """Test case for check_connection() forwarding the timeout to
        wait_for_rcs_connection()."""
        self.ffx_obj_with_ip.check_connection(timeout=10)
        mock_wait_for_rcs_connection.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=10
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=errors.DeviceNotConnectedError(
            ffx_impl._DEVICE_NOT_CONNECTED
        ),
        autospec=True,
    )
    def test_wait_for_rcs_connection_with_timeout_raises(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for ffx.wait_for_rcs_connection() with a timeout
        propagating the error when the target is not reachable."""
        with self.assertRaises(errors.DeviceNotConnectedError):
            self.ffx_obj_with_ip.wait_for_rcs_connection(timeout=10)
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=json.dumps(
            [dict(_FFX_TARGET_INFO, rcs_state="N")],
        ),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_with_timeout_raises(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case for ffx.wait_for_rcs_connection(include_target_name=True)
        giving up once the timeout expires while RCS is not connected."""
        now = 0.0

        def _sleep(secs: float) -> None:
            nonlocal now
            now += secs

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_time.sleep.side_effect = _sleep
        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError,
            f"{_TARGET_NAME} did not connect to host within 3 seconds",
        ):
            self.ffx_obj_wo_ip.wait_for_rcs_connection(
                include_target_name=True, timeout=3
            )
        # Polls at 0s and 2s; the second sleep is capped to the 1s left.
        self.assertEqual(mock_ffx_run.call_count, 2)
        self.assertEqual(
            [c.kwargs["timeout"] for c in mock_ffx_run.call_args_list],
            [3.0, 1.0],
        )
        self.assertEqual(
            [c.args[0] for c in mock_time.sleep.call_args_list], [2.0, 1.0]
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=errors.DeviceNotConnectedError("not reachable"),
        autospec=True,
    )
    def test_wait_for_rcs_connection_target_name_timeout_chains_last_error(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify the FfxTimeoutError from target list polling chains the last
        polling error."""
        now = 0.0

        def _sleep(secs: float) -> None:
            nonlocal now
            now += secs

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_time.sleep.side_effect = _sleep
        with self.assertRaises(ffx_errors.FfxTimeoutError) as cm:
            self.ffx_obj_wo_ip.wait_for_rcs_connection(
                include_target_name=True, timeout=1
            )
        self.assertIsInstance(
            cm.exception.__cause__, errors.DeviceNotConnectedError
        )
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_list_output"],
        autospec=True,
    )
    def test_wait_for_rcs_connection_include_target_name(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for ffx.wait_for_rcs_connection(include_target_name=True)"""
        self.ffx_obj_with_ip.wait_for_rcs_connection(include_target_name=True)
        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            cmd=["target", "list", _TARGET_NAME],
            include_target=False,
            log_status_on_failure=False,
            timeout=None,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_list_output"],
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_passes_remaining_timeout(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verifies target-name polling forwards remaining timeout to run."""
        mock_deadline_time.monotonic.side_effect = [0.0, 2.5]
        self.ffx_obj_wo_ip.wait_for_rcs_connection(
            include_target_name=True, timeout=10.0
        )
        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_wo_ip,
            cmd=["target", "list", _TARGET_NAME],
            timeout=7.5,
            include_target=False,
            log_status_on_failure=False,
        )
        mock_time.sleep.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=[
            json.dumps([dict(_FFX_TARGET_INFO, rcs_state="N")]),
            _MOCK_ARGS["ffx_target_list_output"],
        ],
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_caps_sleep_to_remaining(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verifies target-name polling caps sleep when < 2s remain."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 8.5, 9.0]
        self.ffx_obj_wo_ip.wait_for_rcs_connection(
            include_target_name=True, timeout=10.0
        )
        mock_time.sleep.assert_called_once_with(1.5)
        self.assertEqual(
            [c.kwargs["timeout"] for c in mock_ffx_run.call_args_list],
            [10.0, 1.0],
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=json.dumps([dict(_FFX_TARGET_INFO, rcs_state="N")]),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_expires_after_run_no_sleep(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verifies deadline expiry after run raises without sleeping."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 10.0]
        with self.assertRaises(ffx_errors.FfxTimeoutError) as cm:
            self.ffx_obj_wo_ip.wait_for_rcs_connection(
                include_target_name=True, timeout=10.0
            )
        # The poll succeeded without RCS, so no stale error is chained.
        self.assertIsNone(cm.exception.__cause__)
        mock_ffx_run.assert_called_once()
        mock_time.sleep.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=[
            ffx_errors.FfxCommandError("not yet"),
            json.dumps([dict(_FFX_TARGET_INFO, rcs_state="N")]),
        ],
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_clears_stale_error(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verifies a later successful poll clears the earlier poll error, so
        the timeout doesn't blame a failure that has since cleared."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 0.0, 0.0, 10.0]
        with self.assertRaises(ffx_errors.FfxTimeoutError) as cm:
            self.ffx_obj_wo_ip.wait_for_rcs_connection(
                include_target_name=True, timeout=10.0
            )
        self.assertIsNone(cm.exception.__cause__)
        self.assertEqual(mock_ffx_run.call_count, 2)
        mock_time.sleep.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxTimeoutError("timed out"),
        autospec=True,
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    def test_wait_for_rcs_connection_target_name_expires_on_ffx_timeout(
        self,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verifies FfxTimeoutError at deadline raises without sleeping and
        chains the poll's error."""
        mock_deadline_time.monotonic.side_effect = [0.0, 0.0, 10.0]
        with self.assertRaises(ffx_errors.FfxTimeoutError) as cm:
            self.ffx_obj_wo_ip.wait_for_rcs_connection(
                include_target_name=True, timeout=10.0
            )
        self.assertIsInstance(
            cm.exception.__cause__, ffx_errors.FfxTimeoutError
        )
        mock_ffx_run.assert_called_once()
        mock_time.sleep.assert_not_called()

    @mock.patch.object(ffx_impl.FfxImpl, "run", return_value="", autospec=True)
    def test_wait_for_rcs_disconnection(self, mock_ffx_run: mock.Mock) -> None:
        """Test case for ffx.wait_for_rcs_disconnection()"""
        self.ffx_obj_with_ip.wait_for_rcs_disconnection()
        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            cmd=["target", "wait", "--down", "--timeout", "0"],
            timeout=None,
            disable_controlmaster=True,
            config_overrides={
                "ssh.connect_timeout": 2,
                "ssh.connection_attempts": 1,
            },
        )

    @mock.patch.object(ffx_impl.FfxImpl, "run", return_value="", autospec=True)
    def test_wait_for_rcs_disconnection_with_timeout(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for ffx.wait_for_rcs_disconnection() with a timeout passes
        the timeout to `ffx target wait --down` and bounds the host-side process.
        """
        self.ffx_obj_with_ip.wait_for_rcs_disconnection(timeout=10)
        mock_ffx_run.assert_called_once()
        _, kwargs = mock_ffx_run.call_args
        self.assertEqual(
            kwargs["cmd"], ["target", "wait", "--down", "--timeout", "10"]
        )
        self.assertGreater(kwargs["timeout"], 10)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_status_output"],
        autospec=True,
    )
    def test_get_target_status_success(
        self,
        mock_host_shell_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Test case for get_target_status() on success."""
        mock_deadline_time.monotonic.return_value = 0.0
        result = self.ffx_obj_with_ip.get_target_status()
        pattern = _EXPECTED_VALUES["ffx_target_status_output"]
        match = re.search(pattern, result, re.DOTALL)
        self.assertIsNotNone(
            match, msg=f"Pattern failed to match in output: {result}"
        )

        expected_config = {
            "log": {"dir": _LOGS_DIR, "level": _LOGS_LEVEL},
            "shared_data": _SHARED_DATA,
            "ffx": {"subtool-search-paths": [_SUBTOOLS_SEARCH_PATH]},
            "proxy": {"timeout_secs": _PROXY_TIMEOUT_SECS},
            "ssh": {"keepalive_timeout": _SSH_KEEPALIVE_TIMEOUT},
            "connectivity": {
                "enable_usb": _ENABLE_USB,
                "usb_driver_autostart": _USB_DRIVER_AUTOSTART,
            },
        }

        mock_host_shell_run.assert_called_with(
            cmd=[
                "ffx",
                "--strict",
                "-t",
                "[fe80::4fce:3102:ef13:888c%1]:8022",
                "--machine",
                "json",
                "-o",
                "/tmp/logs/ffx.log",
                "-c",
                json.dumps(expected_config),
                "-c",
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
                "target",
                "status",
            ],
            capture_output=True,
            log_output=False,
            timeout=30,
        )

    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_get_target_status_raises_ffxtargetstatuserror(
        self, mock_host_shell_run: mock.Mock
    ) -> None:
        """Test case for get_target_status() raising FfxTargetStatusError."""
        mock_host_shell_run.side_effect = errors.HostCmdError(
            "ffx target status failed output", 1
        )

        with self.assertRaises(ffx_errors.FfxTargetStatusError) as cm:
            self.ffx_obj_with_ip.get_target_status()

        self.assertNotIsInstance(cm.exception, errors.HostCmdError)
        self.assertIsInstance(cm.exception.__cause__, errors.HostCmdError)
        self.assertIn("ffx target status failed output", str(cm.exception))

        mock_host_shell_run.assert_called_once()

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HoneydewTimeoutError("ffx target status timed out"),
        autospec=True,
    )
    def test_get_target_status_raises_ffxtimeouterror(
        self,
        mock_host_shell_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Test case for get_target_status() raising FfxTimeoutError on timeout."""
        mock_deadline_time.monotonic.return_value = 0.0
        with self.assertRaises(ffx_errors.FfxTimeoutError) as cm:
            self.ffx_obj_with_ip.get_target_status(timeout=5)

        self.assertIsInstance(
            cm.exception.__cause__, errors.HoneydewTimeoutError
        )
        self.assertIn("ffx target status timed out", str(cm.exception))

        mock_host_shell_run.assert_called_once()
        self.assertEqual(mock_host_shell_run.call_args.kwargs["timeout"], 5)

    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_ffx_run_test_component_with_timeout(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for ffx.run_test_component() forwarding the timeout."""
        self.ffx_obj_with_ip.run_test_component(
            "fuchsia-pkg://fuchsia.com/testing#meta/test.cm", timeout=10
        )

        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            ["test", "run", "fuchsia-pkg://fuchsia.com/testing#meta/test.cm"],
            timeout=10,
            capture_output=True,
        )

    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_ffx_run_shell_cmd_with_timeout(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Test case for ffx.run_shell_cmd() forwarding the timeout."""
        self.ffx_obj_with_ip.run_shell_cmd(cmd="killall iperf3", timeout=10)

        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            ["target", "shell", "killall iperf3"],
            timeout=10,
            capture_output=True,
            machine=MachineFormat.RAW,
            log_status_on_failure=True,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_show_output"],
        autospec=True,
    )
    def test_get_target_info_from_target_show_with_timeout(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_info_from_target_show() forwards the timeout."""
        self.ffx_obj_with_ip.get_target_info_from_target_show(timeout=10)

        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip, cmd=["target", "show"], timeout=10
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_list_output"],
        autospec=True,
    )
    def test_get_target_info_from_target_list_with_timeout(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_info_from_target_list() forwards the timeout."""
        self.ffx_obj_with_ip.get_target_info_from_target_list(timeout=10)

        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            cmd=["target", "list", str(_TARGET_SSH_ADDRESS)],
            include_target=False,
            timeout=10,
        )

    @parameterized.expand(
        [
            ("get_target_name",),
            ("get_target_board",),
            ("get_target_product",),
        ]
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_info_from_target_show",
        return_value=_MOCK_ARGS["ffx_target_show_object"],
        autospec=True,
    )
    def test_target_show_getters_with_timeout(
        self,
        method_name: str,
        mock_ffx_get_target_info_from_target_show: mock.Mock,
    ) -> None:
        """Verify getters backed by `ffx target show` forward the timeout."""
        getattr(self.ffx_obj_with_ip, method_name)(timeout=10)

        mock_ffx_get_target_info_from_target_show.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=10
        )

    @parameterized.expand(
        [
            ("custom_timeout", 5.0),
            ("no_timeout", None),
        ]
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_get_target_address_with_timeout(
        self,
        _: str,
        timeout: float | None,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Verify get_target_address() forwards timeout to `ffx target list`."""
        self.assertEqual(
            self.ffx_obj_wo_ip.get_target_address(timeout=timeout),
            _TARGET_SSH_ADDRESS,
        )
        mock_ffx_run.assert_called_once_with(
            self.ffx_obj_wo_ip,
            cmd=["target", "list", "--no-probe", _TARGET_NAME],
            include_target=False,
            log_status_on_failure=False,
            timeout=timeout,
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError(
            f'{{"type":"user","message":"Device {_TARGET_NAME} not found.","code":2}}'
        ),
        autospec=True,
    )
    def test_get_target_address_refresh_respects_custom_timeout(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True, timeout=...) bounds polling and per-call timeout."""
        mock_deadline_time.monotonic.side_effect = (0.0, 2.0, 6.0)
        self.ffx_obj_wo_ip._target_addr = custom_types.UsbAddress(target_id=3)

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True, timeout=5.0)

        self.assertEqual(mock_ffx_run.call_count, 2)
        self.assertEqual(mock_ffx_run.call_args_list[0].kwargs["timeout"], 5.0)
        self.assertEqual(mock_ffx_run.call_args_list[1].kwargs["timeout"], 3.0)
        mock_time.sleep.assert_called_once_with(
            ffx_impl._RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=json.dumps([]),
        autospec=True,
    )
    def test_get_target_address_refresh_caps_sleep_to_remaining_timeout(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify retry sleep is capped to remaining timeout when shorter than poll interval."""
        mock_deadline_time.monotonic.side_effect = (0.0, 0.2, 1.1)

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True, timeout=1.0)

        self.assertEqual(mock_ffx_run.call_count, 2)
        self.assertAlmostEqual(
            mock_ffx_run.call_args_list[1].kwargs["timeout"], 0.8
        )
        mock_time.sleep.assert_called_once()
        self.assertAlmostEqual(mock_time.sleep.call_args.args[0], 0.8)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(ffx_impl, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=(
            json.dumps([]),
            _MOCK_ARGS["ffx_target_ssh_address_output"],
        ),
        autospec=True,
    )
    def test_get_target_address_refresh_no_timeout(
        self,
        mock_ffx_run: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_address(refresh=True, timeout=None) polls without a deadline."""
        self.assertEqual(
            self.ffx_obj_wo_ip.get_target_address(refresh=True, timeout=None),
            _TARGET_SSH_ADDRESS,
        )
        self.assertEqual(mock_ffx_run.call_count, 2)
        self.assertIsNone(mock_ffx_run.call_args_list[0].kwargs["timeout"])
        self.assertIsNone(mock_ffx_run.call_args_list[1].kwargs["timeout"])
        mock_deadline_time.monotonic.assert_not_called()
        mock_time.sleep.assert_called_once_with(
            ffx_impl._RESOLVE_TARGET_ADDRESS_POLL_INTERVAL_SECS
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxTimeoutError("timed out"),
        autospec=True,
    )
    def test_get_target_address_propagates_timeout_error(
        self, mock_ffx_run: mock.Mock
    ) -> None:
        """Verify get_target_address propagates FfxTimeoutError without retrying."""
        with self.assertRaises(ffx_errors.FfxTimeoutError):
            self.ffx_obj_wo_ip.get_target_address(refresh=True, timeout=5.0)
        mock_ffx_run.assert_called_once()

    @parameterized.expand(
        [
            ("custom_timeout", 5),
            ("no_timeout", None),
        ]
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_status_output"],
        autospec=True,
    )
    def test_get_target_status_with_timeout(
        self,
        _: str,
        timeout: float | None,
        mock_host_shell_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Test case for get_target_status() forwarding the timeout."""
        mock_deadline_time.monotonic.return_value = 0.0
        self.ffx_obj_with_ip.get_target_status(timeout=timeout)

        mock_host_shell_run.assert_called_once()
        self.assertEqual(
            mock_host_shell_run.call_args.kwargs["timeout"], timeout
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["ffx_target_status_output"],
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_get_target_status_subtracts_address_lookup(
        self,
        mock_ffx_run: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_status() gives `ffx target status` only the time
        left after looking up an uncached target address."""
        now = 0.0

        def _lookup(*_: Any, **__: Any) -> str:
            nonlocal now
            now += 3.0
            return _TARGET_ADDRESS_OUTPUT

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_ffx_run.side_effect = _lookup

        self.ffx_obj_wo_ip.get_target_status(timeout=10.0)

        mock_ffx_run.assert_called_once()
        mock_host_shell_run.assert_called_once()
        self.assertEqual(mock_host_shell_run.call_args.kwargs["timeout"], 7.0)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(host_shell, "run", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_get_target_status_address_lookup_uses_up_timeout(
        self,
        mock_ffx_run: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify get_target_status() raises FfxTimeoutError without running
        `ffx target status` when the address lookup uses up the timeout."""
        now = 0.0

        def _lookup(*_: Any, **__: Any) -> str:
            nonlocal now
            now += 10.0
            return _TARGET_ADDRESS_OUTPUT

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_ffx_run.side_effect = _lookup

        with self.assertRaises(ffx_errors.FfxTimeoutError):
            self.ffx_obj_wo_ip.get_target_status(timeout=10.0)

        mock_ffx_run.assert_called_once()
        mock_host_shell_run.assert_not_called()

    @parameterized.expand(
        [
            ("zero", 0),
            ("negative", -1.0),
            ("nan", float("nan")),
        ]
    )
    @mock.patch.object(host_shell, "run", autospec=True)
    def test_run_and_get_target_status_invalid_timeout_raise_value_error(
        self,
        _: str,
        timeout: float,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Verify run() and get_target_status() reject timeout <= 0 or NaN."""
        with self.assertRaises(ValueError):
            self.ffx_obj_with_ip.run(cmd=["test", "cmd"], timeout=timeout)
        with self.assertRaises(ValueError):
            self.ffx_obj_with_ip.get_target_status(timeout=timeout)
        mock_host_shell_run.assert_not_called()

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_notify_intentional_disconnect_with_timeout(
        self,
        mock_run: mock.Mock,
        mock_check_monitor: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for ffx.notify_intentional_disconnect() forwarding remaining timeout budget."""
        mock_time.monotonic.side_effect = (10.0, 11.0)
        self.ffx_obj_with_ip.notify_intentional_disconnect(timeout=3.0)
        mock_check_monitor.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=3.0
        )
        mock_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            cmd=[
                "monitor",
                "intentional-disconnect",
                "--nodename",
                _TARGET_NAME,
            ],
            include_target=False,
            log_status_on_failure=False,
            timeout=2.0,
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_notify_intentional_disconnect_with_no_timeout(
        self,
        mock_run: mock.Mock,
        mock_check_monitor: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for ffx.notify_intentional_disconnect(timeout=None)."""
        self.ffx_obj_with_ip.notify_intentional_disconnect(timeout=None)
        mock_time.monotonic.assert_not_called()
        mock_check_monitor.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=None
        )
        mock_run.assert_called_once_with(
            self.ffx_obj_with_ip,
            cmd=[
                "monitor",
                "intentional-disconnect",
                "--nodename",
                _TARGET_NAME,
            ],
            include_target=False,
            log_status_on_failure=False,
            timeout=None,
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run", autospec=True)
    def test_notify_intentional_disconnect_skips_run_when_budget_exhausted(
        self,
        mock_run: mock.Mock,
        mock_check_monitor: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify notify_intentional_disconnect skips run() if monitor check consumes budget."""
        mock_time.monotonic.side_effect = (10.0, 13.0)
        self.ffx_obj_with_ip.notify_intentional_disconnect(timeout=3.0)
        mock_check_monitor.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=3.0
        )
        mock_run.assert_not_called()

    @mock.patch.object(ffx_impl.FfxImpl, "get_target_status")
    @mock.patch("honeydew.utils.host_shell.run")
    def test_run_with_log_status_disabled(
        self, mock_host_shell: mock.Mock, mock_triage: mock.Mock
    ) -> None:
        """Verify get_target_status is NOT called when disabled."""
        mock_host_shell.side_effect = errors.HostCmdError("Command failed")

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_with_ip.run(
                cmd=["test", "cmd"], log_status_on_failure=False
            )

        mock_triage.assert_not_called()

    @mock.patch.object(ffx_impl.FfxImpl, "get_target_status")
    @mock.patch("honeydew.utils.host_shell.run")
    def test_run_with_log_status_enabled_default(
        self, mock_host_shell: mock.Mock, mock_triage: mock.Mock
    ) -> None:
        """Verify get_target_status IS called by default on failure."""
        mock_host_shell.side_effect = errors.HostCmdError("Command failed")

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_with_ip.run(cmd=["test", "cmd"])

        mock_triage.assert_called_once()

    @parameterized.expand(
        [
            (
                "no_timeout_keeps_default",
                None,
                errors.HostCmdError("Command failed"),
                ffx_errors.FfxCommandError,
                ffx_interface.DEFAULT_TARGET_STATUS_TIMEOUT_SECS,
            ),
            (
                "infinite_timeout_keeps_default",
                float("inf"),
                errors.HostCmdError("Command failed"),
                ffx_errors.FfxCommandError,
                ffx_interface.DEFAULT_TARGET_STATUS_TIMEOUT_SECS,
            ),
            (
                "timeout_caps_triage_after_failure",
                10.0,
                errors.HostCmdError("Command failed"),
                ffx_errors.FfxCommandError,
                ffx_impl._FAILURE_TRIAGE_TARGET_STATUS_TIMEOUT_SECS,
            ),
            (
                "timeout_caps_triage_after_timeout",
                10.0,
                errors.HoneydewTimeoutError("timed out"),
                ffx_errors.FfxTimeoutError,
                ffx_impl._FAILURE_TRIAGE_TARGET_STATUS_TIMEOUT_SECS,
            ),
        ]
    )
    @mock.patch.object(ffx_impl.FfxImpl, "get_target_status", autospec=True)
    @mock.patch.object(host_shell, "run", autospec=True)
    def test_run_failure_triage_timeout(
        self,
        _: str,
        timeout: float | None,
        run_error: Exception,
        expected_error: type[Exception],
        expected_status_timeout: float,
        mock_host_shell: mock.Mock,
        mock_triage: mock.Mock,
    ) -> None:
        """Verify run() keeps failure triage short when the caller set a timeout."""
        mock_host_shell.side_effect = run_error

        with self.assertRaises(expected_error):
            self.ffx_obj_with_ip.run(cmd=["test", "cmd"], timeout=timeout)

        mock_triage.assert_called_once_with(
            self.ffx_obj_with_ip, timeout=expected_status_timeout
        )

    @parameterized.expand(
        [
            ("short_timeout", 10.0, 10.0, 6.0),
            (
                "long_timeout",
                100.0,
                ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
                96.0,
            ),
            (
                "no_timeout",
                None,
                ffx_interface.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
                None,
            ),
        ]
    )
    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(host_shell, "run", return_value="", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "get_target_address", autospec=True)
    def test_run_counts_target_address_lookup_against_timeout(
        self,
        _: str,
        timeout: float | None,
        expected_address_timeout: float,
        expected_cmd_timeout: float | None,
        mock_get_target_address: mock.Mock,
        mock_host_shell: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify run() bounds the target address lookup by its own timeout
        and gives the command only the time left after the lookup."""
        now = 0.0

        def _lookup(*_args: Any, **_kwargs: Any) -> custom_types.TargetAddr:
            nonlocal now
            now += 4.0
            return _TARGET_SSH_ADDRESS

        mock_deadline_time.monotonic.side_effect = lambda: now
        mock_get_target_address.side_effect = _lookup

        self.ffx_obj_wo_ip.run(cmd=["test", "cmd"], timeout=timeout)

        mock_get_target_address.assert_called_once_with(
            self.ffx_obj_wo_ip, timeout=expected_address_timeout
        )
        self.assertEqual(
            mock_host_shell.call_args.kwargs["timeout"], expected_cmd_timeout
        )

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(host_shell, "run", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "get_target_address", autospec=True)
    def test_run_raises_timeout_when_lookup_uses_up_timeout(
        self,
        mock_get_target_address: mock.Mock,
        mock_host_shell: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify run() raises FfxTimeoutError without running the command
        when the target address lookup used up the timeout."""
        mock_deadline_time.monotonic.side_effect = (0.0, 0.0, 10.0)
        mock_get_target_address.return_value = _TARGET_SSH_ADDRESS

        with self.assertRaisesRegex(
            ffx_errors.FfxTimeoutError, rf"10\.0s.*{_TARGET_NAME}"
        ):
            self.ffx_obj_wo_ip.run(cmd=["test", "cmd"], timeout=10.0)

        mock_host_shell.assert_not_called()

    @mock.patch.object(
        host_shell, "run", return_value='"/tmp/pid"', autospec=True
    )
    def test_check_running_monitor_includes_shared_data(
        self, mock_host_run: mock.Mock
    ) -> None:
        """Verify _check_running_monitor includes shared_data in its command."""
        self.ffx_obj_with_ip._check_running_monitor()
        mock_host_run.assert_called_once()
        cmd = mock_host_run.call_args[1]["cmd"]
        self.assertNotIn("-t", cmd)
        self.assertIn("-c", cmd)
        config_dict = json.loads(cmd[cmd.index("-c") + 1])
        self.assertEqual(config_dict.get("shared_data"), _SHARED_DATA)

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("Config get failed"),
        autospec=True,
    )
    def test_check_running_monitor_exception(
        self, mock_host_run: mock.Mock
    ) -> None:
        """Verify _check_running_monitor returns False on HoneydewError."""
        self.assertFalse(self.ffx_obj_with_ip._check_running_monitor())
        mock_host_run.assert_called_once()

    @mock.patch.object(
        host_shell,
        "run",
        return_value="",
        autospec=True,
    )
    def test_check_running_monitor_empty_output(
        self, mock_host_run: mock.Mock
    ) -> None:
        """Verify _check_running_monitor returns False when output is empty."""
        self.assertFalse(self.ffx_obj_with_ip._check_running_monitor())
        mock_host_run.assert_called_once()

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HoneydewTimeoutError("Config get timed out"),
        autospec=True,
    )
    def test_check_running_monitor_timeout(
        self, mock_host_run: mock.Mock
    ) -> None:
        """Verify _check_running_monitor forwards timeout and returns False on timeout."""
        self.assertFalse(
            self.ffx_obj_with_ip._check_running_monitor(timeout=5.0)
        )
        mock_host_run.assert_called_once()
        self.assertEqual(mock_host_run.call_args.kwargs["timeout"], 5.0)

    @mock.patch.object(deadline_utils, "time", autospec=True)
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run")
    def test_notify_intentional_disconnect(
        self,
        mock_run: mock.Mock,
        mock_check_monitor: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for ffx.notify_intentional_disconnect()"""
        mock_time.monotonic.return_value = 100.0
        self.ffx_obj_with_ip.notify_intentional_disconnect()
        mock_check_monitor.assert_called_once_with(
            self.ffx_obj_with_ip,
            timeout=ffx_interface.DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS,
        )
        mock_run.assert_called_once_with(
            cmd=[
                "monitor",
                "intentional-disconnect",
                "--nodename",
                _TARGET_NAME,
            ],
            include_target=False,
            log_status_on_failure=False,
            timeout=ffx_interface.DEFAULT_NOTIFY_INTENTIONAL_DISCONNECT_TIMEOUT_SECS,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=False,
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "run")
    def test_notify_intentional_disconnect_no_monitor(
        self, mock_run: mock.Mock, mock_check_monitor: mock.Mock
    ) -> None:
        """Test case for ffx.notify_intentional_disconnect() when monitor is not running"""
        self.ffx_obj_with_ip.notify_intentional_disconnect()
        mock_check_monitor.assert_called_once()
        mock_run.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError("Arbitrary failure"),
    )
    def test_notify_intentional_disconnect_exception(
        self, mock_run: mock.Mock, mock_check_monitor: mock.Mock
    ) -> None:
        """Test case for ffx.notify_intentional_disconnect() when run() raises FfxCommandError"""
        # Should catch and not raise exception
        self.ffx_obj_with_ip.notify_intentional_disconnect()
        mock_check_monitor.assert_called_once()
        mock_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl, "run", side_effect=signals.TestAbortAll("abort")
    )
    def test_notify_intentional_disconnect_propagates_unexpected_exceptions(
        self, mock_run: mock.Mock, mock_check_monitor: mock.Mock
    ) -> None:
        """Test notify_intentional_disconnect propagates non-Honeydew exceptions (e.g. Mobly signals)."""
        with self.assertRaises(signals.TestAbortAll):
            self.ffx_obj_with_ip.notify_intentional_disconnect()
        mock_check_monitor.assert_called_once()
        mock_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_status",
        side_effect=signals.TestAbortAll("abort"),
    )
    @mock.patch(
        "honeydew.utils.host_shell.run",
        side_effect=errors.HostCmdError("Command failed"),
    )
    def test_run_propagates_unexpected_exceptions_from_target_status(
        self, mock_host_shell: mock.Mock, mock_triage: mock.Mock
    ) -> None:
        """Test run propagates non-Honeydew exceptions raised by `ffx target status`."""
        with self.assertRaises(signals.TestAbortAll):
            self.ffx_obj_with_ip.run(cmd=["test", "cmd"])

        mock_triage.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_status",
        side_effect=ffx_errors.FfxTargetStatusError("status failed"),
    )
    @mock.patch(
        "honeydew.utils.host_shell.run",
        side_effect=errors.HostCmdError("Command failed"),
    )
    def test_run_ignores_target_status_failure(
        self, mock_host_shell: mock.Mock, mock_triage: mock.Mock
    ) -> None:
        """Test run still raises the original error when `ffx target status` fails."""
        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_with_ip.run(cmd=["test", "cmd"])

        mock_triage.assert_called_once()

    @mock.patch(
        "honeydew.utils.host_shell.run",
        side_effect=errors.HostCmdError("Command failed"),
    )
    def test_get_target_address_does_not_recurse_on_failure(
        self, mock_host_shell: mock.Mock
    ) -> None:
        """Test resolving the target address fails with FfxCommandError without
        recursing through `ffx target status`, which needs the target address.
        """
        self.ffx_obj_wo_ip._target_addr = None

        with self.assertRaises(ffx_errors.FfxCommandError):
            self.ffx_obj_wo_ip.get_target_address()

        mock_host_shell.assert_called_once()

    @parameterized.expand(
        [
            ("empty_strings", "", "", "", None, None, None),
            (
                "unknown_strings",
                "unknown",
                "<unknown>",
                "UNKNOWN",
                None,
                None,
                None,
            ),
            (
                "whitespace_trimmed",
                "  SER123\n",
                " SKU123 ",
                " ID123 ",
                "SER123",
                "SKU123",
                "ID123",
            ),
            ("none_values", None, None, None, None, None, None),
        ]
    )
    def test_device_data_sanitization(
        self,
        _: str,
        serial_number: str | None,
        retail_sku: str | None,
        device_id: str | None,
        expected_serial: str | None,
        expected_sku: str | None,
        expected_id: str | None,
    ) -> None:
        """Test DeviceData.__post_init__ sanitizes empty/unknown strings to None."""
        data = DeviceData(
            serial_number=serial_number,
            retail_sku=retail_sku,
            retail_demo=False,
            device_id=device_id,
        )
        self.assertEqual(data.serial_number, expected_serial)
        self.assertEqual(data.retail_sku, expected_sku)
        self.assertEqual(data.device_id, expected_id)

    @parameterized.expand(
        [
            ("multiline_serial", "SER1\nSER2", None, None),
            ("multiline_sku", None, "SKU1\nSKU2", None),
            ("multiline_device_id", None, None, "ID1\nID2"),
        ]
    )
    def test_device_data_multiline_raises(
        self,
        _: str,
        serial_number: str | None,
        retail_sku: str | None,
        device_id: str | None,
    ) -> None:
        """Test DeviceData.__post_init__ raises ValueError on multi-line strings."""
        with self.assertRaises(ValueError):
            DeviceData(
                serial_number=serial_number,
                retail_sku=retail_sku,
                retail_demo=False,
                device_id=device_id,
            )

    def test_generate_ffx_cmd_controlmaster_defaults_and_overrides(
        self,
    ) -> None:
        """Verify generate_ffx_cmd() disables ControlMaster by default and orders overrides."""

        def extract_config_args(cmd: list[str]) -> list[str]:
            return [cmd[i + 1] for i, arg in enumerate(cmd) if arg == "-c"]

        base_config = self.ffx_obj_with_ip.config.get_config_args()[1]

        default_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"]
        )
        self.assertEqual(
            extract_config_args(default_cmd),
            [
                base_config,
                json.dumps({"ssh": {"controlmaster": {"mode": "none"}}}),
            ],
        )

        enabled_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"],
            disable_controlmaster=False,
        )
        self.assertEqual(extract_config_args(enabled_cmd), [base_config])

        override_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"],
            config_overrides={"ssh.controlmaster.mode": "explicit"},
        )
        self.assertEqual(
            extract_config_args(override_cmd),
            [
                base_config,
                json.dumps({"ssh": {"controlmaster": {"mode": "explicit"}}}),
            ],
        )

        nested_override: dict[str, Any] = {
            "ssh": {"controlmaster": {"mode": "managed"}}
        }
        nested_override_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"],
            config_overrides=nested_override,
        )
        self.assertEqual(
            extract_config_args(nested_override_cmd),
            [
                base_config,
                json.dumps({"ssh": {"controlmaster": {"mode": "managed"}}}),
            ],
        )

        typed_override_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"],
            config_overrides={
                "connectivity.enable_usb": False,
                "ssh.priv": ["/a", "/b"],
                "ssh.auth-sock": None,
                "ssh.connect_timeout": 2,
                "custom.val": "a=b,c=d",
            },
        )
        self.assertEqual(
            extract_config_args(typed_override_cmd),
            [
                base_config,
                json.dumps(
                    {
                        "ssh": {
                            "controlmaster": {"mode": "none"},
                            "priv": ["/a", "/b"],
                            "auth-sock": None,
                            "connect_timeout": 2,
                        },
                        "connectivity": {"enable_usb": False},
                        "custom": {"val": "a=b,c=d"},
                    }
                ),
            ],
        )

        override_without_disable_cmd = self.ffx_obj_with_ip.generate_ffx_cmd(
            cmd=["target", "show"],
            disable_controlmaster=False,
            config_overrides={"ssh.connect_timeout": 2},
        )
        self.assertEqual(
            extract_config_args(override_without_disable_cmd),
            [
                base_config,
                json.dumps({"ssh": {"connect_timeout": 2}}),
            ],
        )

    def test_set_available_guards_operations_and_address_change(self) -> None:
        """Verifies set_available(False) raises NotEnabledError on FFX operations and skips address-change check."""
        ffx_obj = self.ffx_obj_with_ip
        # Prime cached PersistentProperty before disabling to confirm even cached
        # properties enforce runtime availability.
        _ = ffx_obj.config
        try:
            ffx_obj.set_available(False)
            self.assertFalse(ffx_obj.is_available)
            with self.assertRaises(errors.NotEnabledError):
                _ = ffx_obj.config
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.check_connection()
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.run(["target", "show"])
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.popen(["target", "show"])
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.wait_for_rcs_connection()
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.wait_for_rcs_disconnection()
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.notify_intentional_disconnect()
            with self.assertRaises(errors.NotEnabledError):
                ffx_obj.get_target_status()

            new_usb = custom_types.UsbAddress(target_id=77)
            ffx_obj._on_device_address_change(new_usb)
            self.assertEqual(ffx_obj._target_addr, new_usb)
        finally:
            ffx_obj.set_available(True)
