# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.device_classes.android_device.py."""

import asyncio
import dataclasses
import ipaddress
import os
import shutil
import time
import unittest
from datetime import timedelta
from pathlib import Path
from typing import Any
from unittest import mock

from honeydew import affordances_capable, errors
from honeydew.affordances.android_diagnostics import (
    android_diagnostics as android_diagnostics_affordance,
)
from honeydew.affordances.android_idle import (
    android_idle as android_idle_affordance,
)
from honeydew.affordances.android_package import (
    android_package as android_package_affordance,
)
from honeydew.affordances.android_session import (
    android_session as android_session_affordance,
)
from honeydew.affordances.android_settings import (
    android_settings as android_settings_affordance,
)
from honeydew.affordances.input import input as input_affordance
from honeydew.affordances.ui.screenshot import (
    screenshot as screenshot_affordance,
)
from honeydew.affordances.ui.user_input import types as ui_types
from honeydew.affordances.ui.user_input import (
    user_input as user_input_affordance,
)
from honeydew.affordances.ui_navigation import (
    ui_navigation as ui_navigation_affordance,
)
from honeydew.affordances.usb import errors as usb_errors
from honeydew.affordances.usb import usb as usb_affordance
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx_impl
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing import custom_types
from honeydew.utils import common, deadline, host_shell
from mobly import signals
from mobly.controllers import android_device as mobly_android_device

# pylint: disable=protected-access

_IPV6: str = "fe80::4fce:3102:ef13:888c%qemu"
_IPV6_OBJ: ipaddress.IPv6Address = ipaddress.IPv6Address(_IPV6)
_SSH_ADDRESS: ipaddress.IPv6Address = _IPV6_OBJ
_SSH_PORT = 8022
_TARGET_SSH_ADDRESS = custom_types.IpPort(ip=_SSH_ADDRESS, port=_SSH_PORT)

_INPUT_ARGS: dict[str, Any] = {
    "device_name": "fuchsia-android-device",
    "device_ip": _TARGET_SSH_ADDRESS,
    "device_serial_socket": "/tmp/socket",
    "ffx_config_data": ffx_config.FfxConfigData(
        logs_dir="/tmp/logs",
        binary_path="/bin/ffx",
        logs_level="debug",
        enable_usb=False,
        usb_socket_path=None,
        usb_driver_autostart=False,
        subtools_search_path=None,
        proxy_timeout_secs=None,
        ssh_keepalive_timeout=None,
        ssh_private_keys=None,
        ssh_public_keys=None,
        shared_data="/tmp/shared_data",
    ),
}


class TestAndroidDevice(android_device.AndroidDevice):
    """Concrete test subclass with device-specific defaults configured."""

    sysui_package = "com.test.sysui"
    _default_screen_size = ui_types.Size(600, 800)


class AndroidDeviceTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for honeydew.device_classes.android_device.py."""

    def setUp(self) -> None:
        env_patcher = mock.patch.dict(os.environ, {}, clear=False)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)
        os.environ.pop(android_device._ADB_SERIAL_ENV_VAR, None)
        os.environ.pop(android_device._ADB_USE_SHARED_SERVER_ENV_VAR, None)

        adb_binary_patcher = mock.patch.object(
            adb_transport,
            "_get_adb_binary",
            return_value="/bin/adb",
            autospec=True,
        )
        adb_binary_patcher.start()
        self.addCleanup(adb_binary_patcher.stop)

        adb_server_patcher = mock.patch.object(
            adb_transport,
            "AdbServer",
            autospec=True,
        )
        adb_server_patcher.start()
        self.addCleanup(adb_server_patcher.stop)

        adb_cache_pid_patcher = mock.patch.object(
            adb_transport.Adb,
            "_cache_adbd_pid",
            autospec=True,
        )
        adb_cache_pid_patcher.start()
        self.addCleanup(adb_cache_pid_patcher.stop)

        ffx_monitor_patcher = mock.patch.object(
            ffx_impl.FfxImpl,
            "_check_running_monitor",
            return_value=False,
            autospec=True,
        )
        ffx_monitor_patcher.start()
        self.addCleanup(ffx_monitor_patcher.stop)

        pontis_which_patcher = mock.patch.object(
            shutil,
            "which",
            return_value="/usr/bin/pontis",
            autospec=True,
        )
        pontis_which_patcher.start()
        self.addCleanup(pontis_which_patcher.stop)

        with (
            mock.patch.object(
                fc_transport.FuchsiaController,
                "create_context",
                autospec=True,
            ),
            mock.patch.object(
                ffx_impl.FfxImpl,
                "check_connection",
                autospec=True,
            ),
            mock.patch.object(
                fc_transport.FuchsiaController,
                "check_connection",
                autospec=True,
            ),
            mock.patch.object(
                adb_transport.Adb,
                "verify_supported",
                autospec=True,
            ),
            mock.patch.object(
                adb_transport.Adb,
                "check_connection",
                autospec=True,
            ),
        ):
            self.ad_obj = android_device.AndroidDevice(
                device_info=custom_types.DeviceInfo(
                    name=_INPUT_ARGS["device_name"],
                    serial_number="12345678",
                    address=_INPUT_ARGS["device_ip"],
                    serial_socket=_INPUT_ARGS["device_serial_socket"],
                ),
                ffx_config_data=_INPUT_ARGS["ffx_config_data"],
            )
            self.ad_obj.__dict__.pop("adb", None)

    def test_device_hierarchy(self) -> None:
        """Test case to make sure AndroidDevice inherits properly."""
        self.assertIsInstance(self.ad_obj, fuchsia_device.FuchsiaDevice)
        self.assertIsInstance(self.ad_obj, android_device.AndroidDevice)

    def test_adb_transport_disabled(self) -> None:
        """Test case to make sure AndroidDevice raises NotEnabledError when adb is disabled."""
        config = {
            "transports": {
                "adb": {
                    "enabled": False,
                }
            }
        }
        with (
            mock.patch.object(
                ffx_impl.FfxImpl,
                "check_connection",
                autospec=True,
            ),
            mock.patch.object(
                fc_transport.FuchsiaController,
                "check_connection",
                autospec=True,
            ),
            mock.patch.object(
                fc_transport.FuchsiaController,
                "create_context",
                autospec=True,
            ),
        ):
            ad_obj = android_device.AndroidDevice(
                device_info=custom_types.DeviceInfo(
                    name=_INPUT_ARGS["device_name"],
                    serial_number=None,
                    address=_INPUT_ARGS["device_ip"],
                    serial_socket=_INPUT_ARGS["device_serial_socket"],
                ),
                ffx_config_data=_INPUT_ARGS["ffx_config_data"],
                config=config,
            )
            with (
                mock.patch.object(
                    ad_obj,
                    "_is_pontis_target",
                    autospec=True,
                ) as mock_is_pontis,
                self.assertRaises(errors.NotEnabledError),
            ):
                _ = ad_obj.adb
            mock_is_pontis.assert_not_called()

    def test_is_pontis_target_device_info_address(self) -> None:
        """Test case for _is_pontis_target() using device_info.address."""
        orig_device_info = self.ad_obj._device_info
        try:
            self.ad_obj._device_info = custom_types.DeviceInfo(
                name=_INPUT_ARGS["device_name"],
                serial_number="12345678",
                address=custom_types.IpPort(
                    ip=ipaddress.IPv6Address(
                        "fe80::bcd3:bbce:3ee9:4d87%pontis"
                    ),
                    port=8022,
                ),
                serial_socket=_INPUT_ARGS["device_serial_socket"],
            )
            self.assertTrue(self.ad_obj._is_pontis_target())

            self.ad_obj._device_info = custom_types.DeviceInfo(
                name=_INPUT_ARGS["device_name"],
                serial_number="12345678",
                address=custom_types.IpPort(
                    ip=ipaddress.IPv4Address("192.168.1.2"),
                    port=8022,
                ),
                serial_socket=_INPUT_ARGS["device_serial_socket"],
            )
            self.assertFalse(self.ad_obj._is_pontis_target())
        finally:
            self.ad_obj._device_info = orig_device_info

    def test_is_pontis_target_ffx_fallback(self) -> None:
        """Test case for _is_pontis_target() falling back to FFX get_target_address."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=None,
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        try:
            with mock.patch.object(
                ffx_impl.FfxImpl,
                "get_target_address",
                return_value=custom_types.IpPort(
                    ip=ipaddress.IPv6Address(
                        "fe80::bcd3:bbce:3ee9:4d87%pontis"
                    ),
                    port=None,
                ),
                autospec=True,
            ):
                self.assertTrue(self.ad_obj._is_pontis_target())

            with mock.patch.object(
                ffx_impl.FfxImpl,
                "get_target_address",
                side_effect=ffx_errors.FfxCommandError("FFX error"),
                autospec=True,
            ):
                self.assertFalse(self.ad_obj._is_pontis_target())
        finally:
            self.ad_obj._device_info = orig_device_info

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_on_loopback_target(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test adb auto-detects TCP on loopback targets unless use_adb_usb is set."""
        for addr_str, config, expected_serial in (
            ("[::1]:8022", None, "[::1]:5555"),
            ("127.0.0.1:8022", None, "127.0.0.1:5555"),
            (
                "[::1]:8022",
                {"transports": {"adb": {"use_adb_usb": True}}},
                "12345678",
            ),
            ("[fe80::1%eth0]:8022", None, "12345678"),
            ("192.168.1.2:8022", None, "12345678"),
        ):
            with self.subTest(addr=addr_str, config=config):
                self.ad_obj.__dict__.pop("adb", None)
                mock_adb_cls.reset_mock()
                self.ad_obj._device_info = dataclasses.replace(
                    self.ad_obj._device_info,
                    address=custom_types.IpPort.create_using_ip_and_port(
                        addr_str
                    ),
                )
                self.ad_obj._config = config
                _ = self.ad_obj.adb
                self.assertEqual(
                    mock_adb_cls.call_args.kwargs["serial_number"],
                    expected_serial,
                )

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        host_shell,
        "run",
        return_value=(
            '{"bridgeStatus":[{"deviceStatus":['
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<other_serial>",'
            '"listenPort":39180},'
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<12345678>",'
            '"listenPort":39181}'
            "]}]}"
        ),
        autospec=True,
    )
    def test_adb_transport_on_pontis_uses_pontis_status_port(
        self,
        mock_host_shell_run: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test case for AndroidDevice resolving Pontis ADB port via pontis status."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj.__dict__.pop("adb", None)
        try:
            adb_obj = self.ad_obj.adb
            self.assertEqual(adb_obj.serial_number, "127.0.0.1:39181")
            mock_host_shell_run.assert_called_once_with(
                cmd=["pontis", "status", "--format=json"],
                capture_output=True,
                timeout=5.0,
            )
            mock_verify_supported.assert_called_once()
            mock_check_connection.assert_called_once()
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("pontis not found"),
        autospec=True,
    )
    def test_adb_transport_on_pontis_falls_back_to_target_ip(
        self,
        mock_host_shell_run: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test case for AndroidDevice falling back to [<pontis_ip>]:5555 on Pontis."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj.__dict__.pop("adb", None)
        try:
            adb_obj = self.ad_obj.adb
            self.assertEqual(
                adb_obj.serial_number,
                "[fe80::bcd3:bbce:3ee9:4d87%pontis]:5555",
            )
            mock_host_shell_run.assert_called_once()
            mock_verify_supported.assert_called_once()
            mock_check_connection.assert_called_once()
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_adb_transport_on_pontis_skips_status_when_pontis_binary_missing(
        self,
        mock_host_shell_run: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test AndroidDevice skips pontis status when pontis binary is not in PATH."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj.__dict__.pop("adb", None)
        try:
            with mock.patch.object(
                shutil, "which", return_value=None
            ) as mock_which:
                adb_obj = self.ad_obj.adb
                mock_which.assert_called_once_with("pontis")
            self.assertEqual(
                adb_obj.serial_number,
                "[fe80::bcd3:bbce:3ee9:4d87%pontis]:5555",
            )
            mock_host_shell_run.assert_not_called()
            mock_verify_supported.assert_called_once()
            mock_check_connection.assert_called_once()
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        return_value="12345678",
    )
    @mock.patch.object(
        host_shell,
        "run",
        return_value=(
            '{"bridgeStatus":[{"deviceStatus":['
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<12345678>",'
            '"listenPort":39181}'
            "]}]}"
        ),
        autospec=True,
    )
    def test_adb_transport_on_pontis_with_use_adb_usb_false_and_no_serial(
        self,
        mock_host_shell_run: mock.Mock,
        mock_ffx_serial_number: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test Pontis resolution runs before use_adb_usb=False fallback when serial_number is None."""
        orig_device_info = self.ad_obj._device_info
        orig_config = self.ad_obj._config
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj._config = {"transports": {"adb": {"use_adb_usb": False}}}
        self.ad_obj.__dict__.pop("adb", None)
        try:
            adb_obj = self.ad_obj.adb
            self.assertEqual(adb_obj.serial_number, "127.0.0.1:39181")
            mock_ffx_serial_number.assert_called_once()
            mock_host_shell_run.assert_called_once_with(
                cmd=["pontis", "status", "--format=json"],
                capture_output=True,
                timeout=5.0,
            )
            mock_verify_supported.assert_called_once()
            mock_check_connection.assert_called_once()
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=signals.TestAbortAll("abort"),
        autospec=True,
    )
    def test_resolve_pontis_adb_serial_propagates_unexpected_exceptions(
        self,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test _resolve_pontis_adb_serial propagates unexpected exceptions (e.g. Mobly signals)."""
        pontis_addr = custom_types.IpPort(
            ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
            port=8022,
        )
        with self.assertRaises(signals.TestAbortAll):
            self.ad_obj._resolve_pontis_adb_serial(pontis_addr=pontis_addr)
        mock_host_shell_run.assert_called_once()

    @mock.patch.object(
        host_shell,
        "run",
        return_value=(
            '{"bridgeStatus":[{"deviceStatus":['
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<serial_a>",'
            '"listenPort":39180},'
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<serial_b>",'
            '"listenPort":39181}'
            "]}]}"
        ),
        autospec=True,
    )
    def test_resolve_pontis_adb_serial_warns_on_multiple_unmatched_candidates(
        self,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test _resolve_pontis_adb_serial logs warning and falls back when multiple candidates don't match."""
        pontis_addr = custom_types.IpPort(
            ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
            port=8022,
        )
        with self.assertLogs(android_device._LOGGER, level="WARNING") as cm:
            resolved = self.ad_obj._resolve_pontis_adb_serial(
                pontis_addr=pontis_addr,
                hardware_serial="unmatched_serial",
            )
        self.assertEqual(resolved, "[fe80::bcd3:bbce:3ee9:4d87%pontis]:5555")
        self.assertTrue(
            any(
                "Multiple Pontis ADB candidates (2) found" in msg
                for msg in cm.output
            )
        )
        mock_host_shell_run.assert_called_once()

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    def test_adb_transport(
        self,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test case to make sure AndroidDevice supports adb transport."""
        self.assertIsInstance(
            self.ad_obj.adb,
            adb_transport.Adb,
        )
        mock_verify_supported.assert_called_once()
        mock_check_connection.assert_called_once()
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_derives_output_dir_from_ffx_logs_dir(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test adb derives output_dir from ffx_config_data.logs_dir."""
        orig_ffx_config_data = self.ad_obj._ffx_config_data
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._ffx_config_data = dataclasses.replace(
                orig_ffx_config_data, logs_dir="/tmp/logs"
            )
            self.ad_obj._config = None

            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir=Path("/tmp/logs/adb"),
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=adb_transport._DEFAULT_RUN_ATTEMPTS,
                usb=self.ad_obj.usb,
                adb_trace="all",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._ffx_config_data = orig_ffx_config_data
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_derives_output_dir_when_logs_dir_ends_with_ffx(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test adb derives output_dir when logs_dir ends with ffx."""
        orig_ffx_config_data = self.ad_obj._ffx_config_data
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._ffx_config_data = dataclasses.replace(
                orig_ffx_config_data, logs_dir="/tmp/test_run/ffx"
            )
            self.ad_obj._config = None

            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir=Path("/tmp/test_run/adb"),
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=adb_transport._DEFAULT_RUN_ATTEMPTS,
                usb=self.ad_obj.usb,
                adb_trace="all",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._ffx_config_data = orig_ffx_config_data
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_uses_configured_output_dir(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test adb uses output_dir from adb_config when provided."""
        orig_ffx_config_data = self.ad_obj._ffx_config_data
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._ffx_config_data = dataclasses.replace(
                orig_ffx_config_data, logs_dir="/tmp/logs"
            )
            self.ad_obj._config = {
                "transports": {
                    "adb": {
                        "output_dir": "/custom/adb_logs",
                    }
                }
            }

            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir="/custom/adb_logs",
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=adb_transport._DEFAULT_RUN_ATTEMPTS,
                usb=self.ad_obj.usb,
                adb_trace="all",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._ffx_config_data = orig_ffx_config_data
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_output_dir_none_when_no_logs_dir(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test adb passes output_dir=None when logs_dir is not set."""
        orig_ffx_config_data = self.ad_obj._ffx_config_data
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._ffx_config_data = dataclasses.replace(
                orig_ffx_config_data, logs_dir=""
            )
            self.ad_obj._config = None

            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir=None,
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=adb_transport._DEFAULT_RUN_ATTEMPTS,
                usb=self.ad_obj.usb,
                adb_trace="all",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._ffx_config_data = orig_ffx_config_data
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_custom_attempts_config(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test case to verify honeydew_config.transports.adb.attempts is passed to Adb."""
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._config = {"transports": {"adb": {"attempts": 1}}}
            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir=Path("/tmp/logs/adb"),
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=1,
                usb=self.ad_obj.usb,
                adb_trace="all",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_custom_adb_trace_config(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test honeydew_config.transports.adb.adb_trace is passed to Adb."""
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._config = {"transports": {"adb": {"adb_trace": ""}}}
            _ = self.ad_obj.adb

            mock_adb_cls.assert_called_once_with(
                device_name=self.ad_obj.device_name,
                serial_number=self.ad_obj._device_info.serial_number,
                run_isolated_server=True,
                output_dir=Path("/tmp/logs/adb"),
                vendor_keys_path=None,
                ffx_transport=self.ad_obj.ffx,
                attempts=adb_transport._DEFAULT_RUN_ATTEMPTS,
                usb=self.ad_obj.usb,
                adb_trace="",
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._config = orig_config

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_configured_serial_override(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test transports.adb.serial overrides automatic ADB serial resolution."""
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._config = {
                "transports": {"adb": {"serial": " 127.0.0.1:29951 "}}
            }
            self.ad_obj.__dict__.pop("adb", None)
            _ = self.ad_obj.adb
            self.assertEqual(
                mock_adb_cls.call_args.kwargs["serial_number"],
                "127.0.0.1:29951",
            )

            for bad_serial in ("", "   ", 12345):
                with self.subTest(bad_serial=bad_serial):
                    self.ad_obj._config = {
                        "transports": {"adb": {"serial": bad_serial}}
                    }
                    self.ad_obj.__dict__.pop("adb", None)
                    with self.assertRaises(errors.ConfigError):
                        _ = self.ad_obj.adb
        finally:
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_env_serial_override(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test HONEYDEW_ADB_SERIAL overrides config and automatic serial resolution."""
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._config = {
                "transports": {
                    "adb": {
                        "serial": "127.0.0.1:11111",
                        "use_adb_usb": True,
                    }
                }
            }
            with mock.patch.dict(
                os.environ,
                {android_device._ADB_SERIAL_ENV_VAR: " 127.0.0.1:29951 "},
            ):
                self.ad_obj.__dict__.pop("adb", None)
                _ = self.ad_obj.adb
            self.assertEqual(
                mock_adb_cls.call_args.kwargs["serial_number"],
                "127.0.0.1:29951",
            )

            for bad_serial in ("", "   "):
                with self.subTest(bad_serial=bad_serial):
                    with mock.patch.dict(
                        os.environ,
                        {android_device._ADB_SERIAL_ENV_VAR: bad_serial},
                    ):
                        self.ad_obj.__dict__.pop("adb", None)
                        with self.assertRaises(errors.ConfigError):
                            _ = self.ad_obj.adb

            # Disabled ADB raises NotEnabledError before reading env overrides.
            self.ad_obj._config = {"transports": {"adb": {"enabled": False}}}
            with mock.patch.dict(
                os.environ,
                {
                    android_device._ADB_SERIAL_ENV_VAR: "",
                    android_device._ADB_USE_SHARED_SERVER_ENV_VAR: "invalid",
                },
            ):
                self.ad_obj.__dict__.pop("adb", None)
                with self.assertRaises(errors.NotEnabledError):
                    _ = self.ad_obj.adb
        finally:
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(adb_transport, "Adb", autospec=True)
    def test_adb_transport_env_use_shared_server_override(
        self, mock_adb_cls: mock.Mock
    ) -> None:
        """Test HONEYDEW_ADB_USE_SHARED_SERVER overrides run_isolated_server."""
        orig_config = self.ad_obj._config
        try:
            self.ad_obj._config = {
                "transports": {"adb": {"run_isolated_server": True}}
            }
            for truthy_value in ("1", "true", "TRUE", "yes", "on", " 1 "):
                with self.subTest(truthy_value=truthy_value):
                    with mock.patch.dict(
                        os.environ,
                        {
                            android_device._ADB_USE_SHARED_SERVER_ENV_VAR: truthy_value
                        },
                    ):
                        self.ad_obj.__dict__.pop("adb", None)
                        _ = self.ad_obj.adb
                    self.assertFalse(
                        mock_adb_cls.call_args.kwargs["run_isolated_server"]
                    )

            self.ad_obj._config = {
                "transports": {"adb": {"run_isolated_server": False}}
            }
            for falsy_value in ("0", "false", "FALSE", "no", "off", " 0 "):
                with self.subTest(falsy_value=falsy_value):
                    with mock.patch.dict(
                        os.environ,
                        {
                            android_device._ADB_USE_SHARED_SERVER_ENV_VAR: falsy_value
                        },
                    ):
                        self.ad_obj.__dict__.pop("adb", None)
                        _ = self.ad_obj.adb
                    self.assertTrue(
                        mock_adb_cls.call_args.kwargs["run_isolated_server"]
                    )

            for bad_value in ("", "   ", "2", "maybe"):
                with self.subTest(bad_value=bad_value):
                    with mock.patch.dict(
                        os.environ,
                        {
                            android_device._ADB_USE_SHARED_SERVER_ENV_VAR: bad_value
                        },
                    ):
                        self.ad_obj.__dict__.pop("adb", None)
                        with self.assertRaises(errors.ConfigError):
                            _ = self.ad_obj.adb
        finally:
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    def test_disable_background_dexopt_uses_shell_su_root(
        self,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Verifies _disable_background_dexopt runs su root setprop directly without adb root."""
        adb_inst = self.ad_obj.adb
        try:
            for attr in ("root", "unroot", "use_adb_root"):
                self.assertNotIn(attr, adb_inst.__dict__)

            with (
                mock.patch.object(
                    adb_transport.Adb, "root", autospec=True
                ) as mock_root,
                mock.patch.object(
                    adb_transport.Adb, "unroot", autospec=True
                ) as mock_unroot,
                mock.patch.object(
                    host_shell, "run", return_value="", autospec=True
                ) as mock_host_shell_run,
            ):
                self.ad_obj._disable_background_dexopt()

                mock_root.assert_not_called()
                mock_unroot.assert_not_called()
                self.assertEqual(mock_host_shell_run.call_count, 2)
                self.assertEqual(
                    mock_host_shell_run.call_args_list[0].kwargs["cmd"][-6:],
                    [
                        "shell",
                        "su",
                        "root",
                        "setprop",
                        "pm.dexopt.disable_bg_dexopt",
                        "true",
                    ],
                )
                self.assertEqual(
                    mock_host_shell_run.call_args_list[1].kwargs["cmd"][-4:],
                    ["shell", "pm", "bg-dexopt-job", "--disable"],
                )

                # Verify AdbError suppression on unrooted builds still attempts
                # pm bg-dexopt-job --disable in its separate try/except block.
                mock_host_shell_run.reset_mock()
                mock_host_shell_run.side_effect = [
                    errors.HostCmdError("Failed to set property"),
                    "",
                ]
                with self.assertLogs(
                    android_device._LOGGER, level="DEBUG"
                ) as log_cm:
                    self.ad_obj._disable_background_dexopt()

                self.assertTrue(
                    any(
                        "Failed to set pm.dexopt.disable_bg_dexopt" in msg
                        for msg in log_cm.output
                    )
                )
                mock_root.assert_not_called()
                mock_unroot.assert_not_called()
                self.assertEqual(mock_host_shell_run.call_count, 2)
                self.assertEqual(
                    mock_host_shell_run.call_args_list[1].kwargs["cmd"][-4:],
                    ["shell", "pm", "bg-dexopt-job", "--disable"],
                )
        finally:
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        side_effect=errors.NotSupportedError("Not supported"),
        autospec=True,
    )
    def test_adb_transport_not_supported(
        self, mock_verify_supported: mock.Mock
    ) -> None:
        """Test case to make sure AndroidDevice raises NotSupportedError when
        ADB is not supported on the target."""
        with self.assertRaises(errors.NotSupportedError):
            _: adb_transport.Adb = self.ad_obj.adb
        mock_verify_supported.assert_called_once()

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        return_value="ffx-serial-1234",
    )
    def test_adb_transport_fallback_ffx_serial(
        self,
        mock_ffx_serial_number: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test case to make sure AndroidDevice falls back to FFX serial_number
        when serial_number is not in device_info."""
        device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        adb_inst: adb_transport.Adb = self.ad_obj.adb
        self.assertIsInstance(adb_inst, adb_transport.Adb)
        mock_ffx_serial_number.assert_called_once()
        mock_verify_supported.assert_called_once()
        mock_check_connection.assert_called_once()

        self.ad_obj.__dict__.pop("adb", None)
        self.ad_obj._device_info = device_info

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        side_effect=ffx_errors.FfxCommandError("ffx error"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
    )
    def test_adb_transport_use_adb_usb_false_defaults_to_tcp_serial(
        self,
        mock_ffx_serial_number: mock.Mock,
        mock_get_target_address: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test AndroidDevice.adb uses default TCP serial when use_adb_usb is False
        without mutating _device_info.serial_number."""
        orig_device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        orig_config = self.ad_obj._config
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )
        self.ad_obj._config = {"transports": {"adb": {"use_adb_usb": False}}}
        self.ad_obj.__dict__.pop("adb", None)

        try:
            adb_inst: adb_transport.Adb = self.ad_obj.adb
            self.assertIsInstance(adb_inst, adb_transport.Adb)
            self.assertEqual(adb_inst.serial_number, "127.0.0.1:5555")
            self.assertIsNone(self.ad_obj._device_info.serial_number)
            mock_get_target_address.assert_called()
            mock_ffx_serial_number.assert_not_called()
            mock_verify_supported.assert_called_once()
            mock_check_connection.assert_called_once()
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._device_info = orig_device_info
            self.ad_obj._config = orig_config

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
    )
    def test_adb_transport_use_adb_usb_false_ffx_target_address_and_usb_serial_override(
        self,
        mock_ffx_serial_number: mock.Mock,
        mock_get_target_address: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test use_adb_usb=False overrides USB serial via FFX target address."""
        orig_device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        orig_config = self.ad_obj._config
        self.ad_obj._config = {"transports": {"adb": {"use_adb_usb": False}}}

        try:
            mock_get_target_address.return_value = (
                custom_types.IpPort.create_using_ip_and_port("10.0.0.42:8022")
            )
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._device_info = custom_types.DeviceInfo(
                name=_INPUT_ARGS["device_name"],
                serial_number="USB-HW-SERIAL-123",
                address=None,
                serial_socket=None,
            )
            adb_inst: adb_transport.Adb = self.ad_obj.adb
            self.assertEqual(adb_inst.serial_number, "10.0.0.42:5555")
            mock_get_target_address.assert_called()
            mock_ffx_serial_number.assert_not_called()
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._device_info = orig_device_info
            self.ad_obj._config = orig_config

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
    )
    def test_adb_transport_use_adb_usb_false_uses_device_info_ip(
        self,
        mock_ffx_serial_number: mock.Mock,
        mock_verify_supported: mock.Mock,
        mock_check_connection: mock.Mock,
    ) -> None:
        """Test AndroidDevice.adb derives TCP serial from device_info.address IP when use_adb_usb is False."""
        orig_device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        orig_config = self.ad_obj._config
        self.ad_obj._config = {"transports": {"adb": {"use_adb_usb": False}}}

        try:
            for addr_str, expected_serial in (
                ("192.168.42.10:8022", "192.168.42.10:5555"),
                ("[fe80::1%eth0]:8022", "[fe80::1%eth0]:5555"),
            ):
                with self.subTest(addr=addr_str):
                    self.ad_obj.__dict__.pop("adb", None)
                    self.ad_obj._device_info = custom_types.DeviceInfo(
                        name=_INPUT_ARGS["device_name"],
                        serial_number=None,
                        address=custom_types.IpPort.create_using_ip_and_port(
                            addr_str
                        ),
                        serial_socket=None,
                    )
                    adb_inst: adb_transport.Adb = self.ad_obj.adb
                    self.assertEqual(adb_inst.serial_number, expected_serial)
                    mock_ffx_serial_number.assert_not_called()
        finally:
            self.ad_obj.__dict__.pop("adb", None)
            self.ad_obj._device_info = orig_device_info
            self.ad_obj._config = orig_config

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        return_value=None,
    )
    def test_adb_transport_ffx_serial_none(
        self,
        mock_ffx_serial_number: mock.Mock,
    ) -> None:
        """Test case to make sure AndroidDevice raises NotSupportedError when
        FFX serial_number is None."""
        device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaises(errors.NotSupportedError):
            _: adb_transport.Adb = self.ad_obj.adb

        mock_ffx_serial_number.assert_called_once()
        self.ad_obj.__dict__.pop("adb", None)
        self.ad_obj._device_info = device_info

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        side_effect=ffx_errors.FfxCommandError("FFX error"),
    )
    def test_adb_transport_error(
        self,
        mock_ffx_serial_number: mock.Mock,
    ) -> None:
        """Test case to make sure AndroidDevice raises NotSupportedError when we try to
        access "adb" transport without serial_number and FFX fails."""
        device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaises(errors.NotSupportedError):
            _: adb_transport.Adb = self.ad_obj.adb

        mock_ffx_serial_number.assert_called_once()
        self.ad_obj.__dict__.pop("adb", None)
        self.ad_obj._device_info = device_info

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        side_effect=signals.TestAbortAll("abort"),
    )
    def test_adb_transport_ffx_serial_propagates_unexpected_exceptions(
        self,
        mock_ffx_serial_number: mock.Mock,
    ) -> None:
        """Test accessing "adb" transport propagates unexpected exceptions
        (e.g. Mobly signals) raised while getting serial_number from FFX."""
        device_info: custom_types.DeviceInfo = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaises(signals.TestAbortAll):
            _: adb_transport.Adb = self.ad_obj.adb

        mock_ffx_serial_number.assert_called_once()
        self.ad_obj.__dict__.pop("adb", None)
        self.ad_obj._device_info = device_info

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_adb_supported(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() when ADB is supported."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()

        self.ad_obj.health_check()

        mock_ffx_check_connection.assert_called_once_with(
            self.ad_obj.ffx,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_fc_check_connection.assert_called_once_with(
            self.ad_obj.fuchsia_controller,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb, timeout=mock.ANY, wait_for_android_ready=True
        )

        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        side_effect=errors.NotSupportedError("ADB not supported"),
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_adb_not_supported(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() raising NotSupportedError when ADB is not supported."""
        with self.assertRaises(errors.NotSupportedError):
            self.ad_obj.health_check()

        mock_ffx_check_connection.assert_called_once_with(
            self.ad_obj.ffx,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_fc_check_connection.assert_called_once_with(
            self.ad_obj.fuchsia_controller,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_adb_verify_supported.assert_called_once()
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        host_shell,
        "run",
        return_value=(
            '{"bridgeStatus":[{"deviceStatus":['
            '{"deviceType":"ADB with optimizations",'
            '"localDeviceId":"ADBFuchsia<12345678>",'
            '"listenPort":39181}'
            "]}]}"
        ),
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_on_pontis(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() when target is connected via Pontis."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj.__dict__.pop("adb", None)
        try:
            self.ad_obj.health_check()

            mock_ffx_check_connection.assert_called_once_with(
                self.ad_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check_connection.assert_called_once_with(
                self.ad_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_host_shell_run.assert_called_once()
            mock_adb_verify_supported.assert_called_once()
            mock_adb_check_connection.assert_called()
            self.assertEqual(self.ad_obj.adb.serial_number, "127.0.0.1:39181")
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_adb_disabled(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() when ADB is disabled in config."""
        orig_config = self.ad_obj._config
        self.ad_obj._config = {
            "transports": {
                "adb": {
                    "enabled": False,
                }
            }
        }
        self.ad_obj.__dict__.pop("adb", None)
        try:
            self.ad_obj.health_check()

            mock_ffx_check_connection.assert_called_once_with(
                self.ad_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check_connection.assert_called_once_with(
                self.ad_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            self.assertEqual(
                self.ad_obj._health_check_leg_statuses[-1], "adb=skipped"
            )
            self.assertIsNone(self.ad_obj._current_health_check_leg)
        finally:
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        side_effect=adb_errors.AdbConnectionError("ADB connection error"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_adb_connection_error(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() raising HealthCheckError on ADB failure."""
        with self.assertRaises(errors.HealthCheckError) as context:
            self.ad_obj.health_check()

        err_msg = str(context.exception)
        self.assertTrue(
            err_msg.startswith(
                f"health check failed on '{self.ad_obj.device_name}': "
            )
        )
        self.assertRegex(
            err_msg,
            r"\[leg=adb \| ffx=ok\(\d+\.\ds\) fc=ok\(\d+\.\ds\) adb=FAIL\(\d+\.\ds\)\] AdbConnectionError: ADB connection error$",
        )
        mock_adb_check_connection.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_skips_adb_leg_while_adb_is_recovering(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() skipping the adb leg while adb._is_recovering is True."""
        adb_inst = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        adb_inst._is_recovering = True
        try:
            self.ad_obj.health_check()
            mock_ffx_check_connection.assert_called_once_with(
                self.ad_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check_connection.assert_called_once_with(
                self.ad_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_adb_check_connection.assert_not_called()
        finally:
            adb_inst._is_recovering = False
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(adb_transport.Adb, "check_connection", autospec=True)
    @mock.patch.object(adb_transport.Adb, "verify_supported", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController, "check_connection", autospec=True
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_propagates_remaining_timeout_to_adb(
        self,
        mock_ffx_check: mock.Mock,
        mock_fc_check: mock.Mock,
        _mock_adb_verify: mock.Mock,
        mock_adb_check: mock.Mock,
        mock_deadline_time: mock.Mock,
    ) -> None:
        """Verify AndroidDevice.health_check() propagates remaining budget across ffx -> fc -> adb."""
        now = 100.0
        mock_deadline_time.monotonic.side_effect = lambda: now
        _ = self.ad_obj.adb
        mock_adb_check.reset_mock()

        def _advance(delta: float) -> Any:
            def _fn(*_args: Any, **_kwargs: Any) -> None:
                nonlocal now
                now += delta

            return _fn

        mock_ffx_check.side_effect = _advance(10.0)
        mock_fc_check.side_effect = _advance(8.0)
        try:
            self.ad_obj.health_check(timeout=25.0)
            mock_ffx_check.assert_called_once_with(
                self.ad_obj.ffx, timeout=25.0
            )
            mock_fc_check.assert_called_once_with(
                self.ad_obj.fuchsia_controller, timeout=15.0
            )
            mock_adb_check.assert_called_once_with(
                self.ad_obj.adb,
                timeout=7.0,
                wait_for_android_ready=True,
            )

            # With a large budget (> 30s left), `wait_for_android_ready=True`
            # receives the full remaining budget so Android boot-readiness
            # polling is not capped at 30s.
            mock_ffx_check.side_effect = _advance(10.0)
            mock_ffx_check.reset_mock()
            mock_fc_check.side_effect = _advance(8.0)
            mock_fc_check.reset_mock()
            mock_adb_check.reset_mock()
            self.ad_obj.health_check(timeout=160.0)
            mock_adb_check.assert_called_once_with(
                self.ad_obj.adb,
                timeout=142.0,
                wait_for_android_ready=True,
            )

            mock_ffx_check.side_effect = None
            mock_ffx_check.reset_mock()
            mock_fc_check.side_effect = None
            mock_fc_check.reset_mock()
            mock_adb_check.reset_mock()
            self.ad_obj.health_check(timeout=None)
            mock_ffx_check.assert_called_once_with(
                self.ad_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check.assert_called_once_with(
                self.ad_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_adb_check.assert_called_once_with(
                self.ad_obj.adb,
                timeout=None,
                wait_for_android_ready=True,
            )
        finally:
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(usb_affordance.USB, "get_diagnostic_info", autospec=True)
    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(fuchsia_device, "time", autospec=True)
    @mock.patch.object(
        android_device.AndroidDevice,
        "_resolve_adb_serial",
        autospec=True,
    )
    @mock.patch.object(adb_transport.Adb, "check_connection", autospec=True)
    @mock.patch.object(adb_transport.Adb, "verify_supported", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController, "check_connection", autospec=True
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_expires_before_adb_leg(
        self,
        mock_ffx_check: mock.Mock,
        mock_fc_check: mock.Mock,
        mock_adb_verify: mock.Mock,
        mock_adb_check: mock.Mock,
        mock_resolve_adb_serial: mock.Mock,
        mock_fd_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Verify AndroidDevice.health_check() fails fast before adb leg without initializing uncached adb."""
        now = 100.0
        mock_fd_time.monotonic.side_effect = lambda: now
        mock_deadline_time.monotonic.side_effect = lambda: now
        self.ad_obj.__dict__.pop("adb", None)

        def _advance(delta: float) -> Any:
            def _fn(*_args: Any, **_kwargs: Any) -> None:
                nonlocal now
                now += delta

            return _fn

        mock_ffx_check.side_effect = _advance(10.0)
        mock_fc_check.side_effect = _advance(5.0)
        try:
            with self.assertRaises(errors.HealthCheckError) as context:
                self.ad_obj.health_check(timeout=15.0)
            self.assertIsInstance(
                context.exception.__cause__, errors.HoneydewTimeoutError
            )
            self.assertRegex(
                str(context.exception),
                r"\[leg=adb \| ffx=ok\(10\.0s\) fc=ok\(5\.0s\) adb=FAIL\(0\.0s\)\] "
                r"HoneydewTimeoutError: Health check timed out after 15\.0s before 'adb' leg",
            )
            mock_resolve_adb_serial.assert_not_called()
            mock_adb_verify.assert_not_called()
            mock_adb_check.assert_not_called()
            self.assertNotIn("adb", self.ad_obj.__dict__)
            mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        finally:
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_waits_for_android_ready(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Verifies health_check() waits for Android to be ready, within the
        time left of its time limit."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()

        self.ad_obj.health_check()

        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb, timeout=mock.ANY, wait_for_android_ready=True
        )
        self.assertAlmostEqual(
            mock_adb_check_connection.call_args.kwargs["timeout"],
            affordances_capable.DEFAULT_HEALTH_CHECK_TIMEOUT_SECS,
            delta=5,
        )
        self.assertRegex(
            self.ad_obj._health_check_leg_statuses[-1],
            r"^adb=ok\(\d+\.\ds\)$",
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_check_connections_waits_for_android_within_timeout(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Verifies the transport checks and the Android wait are bounded by
        the given timeout."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()

        now = [0.0]

        def advance_ffx(*_args: Any, **_kwargs: Any) -> None:
            now[0] += 10.0

        def advance_fc(*_args: Any, **_kwargs: Any) -> None:
            now[0] += 10.0

        mock_ffx_check_connection.side_effect = advance_ffx
        mock_fc_check_connection.side_effect = advance_fc

        with mock.patch(
            "honeydew.utils.deadline.time", autospec=True
        ) as mock_time:
            mock_time.monotonic.side_effect = lambda: now[0]
            self.ad_obj._check_connections(
                deadline=deadline.Deadline.from_timeout(timedelta(seconds=50)),
                total_timeout=50.0,
            )

        mock_ffx_check_connection.assert_called_once_with(
            self.ad_obj.ffx,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_fc_check_connection.assert_called_once_with(
            self.ad_obj.fuchsia_controller,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb,
            timeout=30.0,
            wait_for_android_ready=True,
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_check_connections",
        autospec=True,
    )
    def test_check_connections_exhausts_budget_before_adb(
        self,
        mock_super_check_connections: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Verifies _check_connections raises HoneydewTimeoutError before
        calling ADB when super()._check_connections() consumes the full budget.
        """
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        now = [0.0]

        def consume_all(*_args: Any, **_kwargs: Any) -> None:
            now[0] += 55.0

        mock_super_check_connections.side_effect = consume_all

        with (
            mock.patch(
                "honeydew.utils.deadline.time", autospec=True
            ) as mock_time,
            self.assertRaises(errors.HoneydewTimeoutError),
        ):
            mock_time.monotonic.side_effect = lambda: now[0]
            self.ad_obj._check_connections(
                deadline=deadline.Deadline.from_timeout(timedelta(seconds=50)),
                total_timeout=50.0,
            )

        mock_adb_check_connection.assert_not_called()
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_android_not_ready(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Verifies health_check() fails if Android does not become ready."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.side_effect = errors.HoneydewTimeoutError(
            "user not unlocked"
        )

        with self.assertRaises(errors.HealthCheckError) as context:
            self.ad_obj.health_check()

        self.assertRegex(
            str(context.exception),
            r"\[leg=adb \| ffx=ok\(\d+\.\ds\) fc=ok\(\d+\.\ds\) "
            r"adb=FAIL\(\d+\.\ds\)\] "
            r"HoneydewTimeoutError: user not unlocked$",
        )
        mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_skips_unavailable_adb_transport(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.health_check() when ADB is marked unavailable."""
        adb_inst = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        try:
            adb_inst.set_available(False)
            self.ad_obj.health_check()
            mock_ffx_check_connection.assert_called_once_with(
                self.ad_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check_connection.assert_called_once_with(
                self.ad_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_adb_check_connection.assert_not_called()
            self.assertIn("adb=skipped", self.ad_obj._health_check_leg_statuses)
        finally:
            adb_inst.set_available(True)
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_online",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_offline",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "run",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_wait_for_offline_and_online_skip_unavailable_adb(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_run: mock.Mock,
        mock_super_wait_for_offline: mock.Mock,
        mock_super_wait_for_online: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice wait_for_offline/online skipping unavailable ADB."""
        adb_inst = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        try:
            adb_inst.set_available(False)
            self.ad_obj.wait_for_offline()
            await self.ad_obj.wait_for_online()
            mock_adb_run.assert_not_called()
            mock_adb_check_connection.assert_not_called()
            mock_super_wait_for_offline.assert_called_once_with(
                self.ad_obj, timeout=None
            )
            mock_super_wait_for_online.assert_called_once_with(
                self.ad_obj,
                timeout=android_device._DEFAULT_WAIT_FOR_BOOT_COMPLETE_TIMEOUT_SECS,
            )
        finally:
            adb_inst.set_available(True)
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "run",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_wait_for_offline_and_online_raise_when_ffx_unavailable(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_run: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice wait_for_offline/online raising NotEnabledError when FFX is unavailable."""
        adb_inst = self.ad_obj.adb
        try:
            self.ad_obj.ffx.set_available(False)
            with self.assertRaises(errors.NotEnabledError):
                self.ad_obj.wait_for_offline()
            with self.assertRaises(errors.NotEnabledError):
                await self.ad_obj.wait_for_online()
        finally:
            self.ad_obj.ffx.set_available(True)
            adb_inst.set_available(True)
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_offline",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "run",
        return_value="",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    def test_wait_for_offline_adb_enabled(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_run: mock.Mock,
        mock_super_wait_for_offline: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_offline() when ADB is enabled."""
        _ = self.ad_obj.adb
        self.ad_obj.wait_for_offline()
        mock_adb_run.assert_called_once_with(
            self.ad_obj.adb,
            ["wait-for-disconnect"],
            timeout=android_device._WAIT_FOR_DISCONNECT_TIMEOUT_SECS,
            attempts=1,
        )
        mock_super_wait_for_offline.assert_called_once_with(
            self.ad_obj, timeout=None
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_offline",
        autospec=True,
    )
    def test_wait_for_offline_adb_disabled(
        self,
        mock_super_wait_for_offline: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_offline() when ADB is disabled or not supported."""
        for exc in (
            errors.NotEnabledError("ADB disabled"),
            errors.NotSupportedError("ADB not supported"),
        ):
            with (
                self.subTest(exc=type(exc).__name__),
                mock.patch.object(
                    android_device.AndroidDevice,
                    "adb",
                    new_callable=mock.PropertyMock,
                    side_effect=exc,
                ) as mock_adb,
            ):
                mock_super_wait_for_offline.reset_mock()
                self.ad_obj.wait_for_offline()
                mock_adb.assert_called_once_with()
                mock_super_wait_for_offline.assert_called_once_with(
                    self.ad_obj, timeout=None
                )

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_offline",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "run",
        side_effect=adb_errors.AdbTimeoutError("ADB disconnect timed out"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    def test_wait_for_offline_adb_error(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_run: mock.Mock,
        mock_super_wait_for_offline: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_offline() logging warning on AdbError and calling super()."""
        _ = self.ad_obj.adb
        with self.assertLogs(android_device._LOGGER, level="WARNING"):
            self.ad_obj.wait_for_offline()
        mock_adb_run.assert_called_once_with(
            self.ad_obj.adb,
            ["wait-for-disconnect"],
            timeout=android_device._WAIT_FOR_DISCONNECT_TIMEOUT_SECS,
            attempts=1,
        )
        mock_super_wait_for_offline.assert_called_once_with(
            self.ad_obj, timeout=None
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch("time.monotonic", return_value=0.0, autospec=True)
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_online",
        autospec=True,
    )
    async def test_wait_for_online(
        self,
        mock_super_wait_for_online: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_online()."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        await self.ad_obj.wait_for_online()
        mock_super_wait_for_online.assert_called_once_with(
            self.ad_obj,
            timeout=android_device._DEFAULT_WAIT_FOR_BOOT_COMPLETE_TIMEOUT_SECS,
        )
        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb,
            timeout=android_device._DEFAULT_WAIT_FOR_BOOT_COMPLETE_TIMEOUT_SECS,
            wait_for_android_ready=True,
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_online",
        autospec=True,
    )
    async def test_wait_for_online_adb_disabled(
        self,
        mock_super_wait_for_online: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_online() when ADB is disabled or not supported."""
        for exc in (
            errors.NotEnabledError("ADB disabled"),
            errors.NotSupportedError("ADB not supported"),
        ):
            with (
                self.subTest(exc=type(exc).__name__),
                mock.patch.object(
                    android_device.AndroidDevice,
                    "adb",
                    new_callable=mock.PropertyMock,
                    side_effect=exc,
                ) as mock_adb,
            ):
                mock_super_wait_for_online.reset_mock()
                await self.ad_obj.wait_for_online()
                mock_super_wait_for_online.assert_called_once_with(
                    self.ad_obj,
                    timeout=(
                        android_device._DEFAULT_WAIT_FOR_BOOT_COMPLETE_TIMEOUT_SECS
                    ),
                )
                mock_adb.assert_called_once_with()

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_online",
        autospec=True,
    )
    async def test_wait_for_online_adb_error(
        self,
        mock_super_wait_for_online: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.wait_for_online() wrapping AdbError in FuchsiaDeviceError."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        mock_adb_check_connection.side_effect = adb_errors.AdbTimeoutError(
            "ADB timed out"
        )
        with self.assertRaises(errors.FuchsiaDeviceError) as ctx:
            await self.ad_obj.wait_for_online()
        self.assertIsInstance(
            ctx.exception.__cause__, adb_errors.AdbTimeoutError
        )
        mock_super_wait_for_online.assert_called_once_with(
            self.ad_obj,
            timeout=android_device._DEFAULT_WAIT_FOR_BOOT_COMPLETE_TIMEOUT_SECS,
        )
        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb,
            timeout=mock.ANY,
            wait_for_android_ready=True,
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "wait_for_online",
        autospec=True,
    )
    async def test_wait_for_online_passes_timeout_to_fuchsia_wait(
        self,
        mock_super_wait_for_online: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
    ) -> None:
        """Verifies AndroidDevice.wait_for_online() forwards timeout."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        await self.ad_obj.wait_for_online(timeout=60.0)
        mock_super_wait_for_online.assert_called_once_with(
            self.ad_obj, timeout=60.0
        )
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_refresh_screen_size",
        autospec=True,
    )
    @mock.patch.object(
        android_session_affordance.AndroidSession,
        "record_session",
        autospec=True,
    )
    @mock.patch.object(
        android_device.AndroidDevice,
        "_enable_stay_on_while_plugged_in",
        autospec=True,
    )
    @mock.patch.object(
        android_device.AndroidDevice,
        "_disable_background_dexopt",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_super_on_device_boot: mock.Mock,
        mock_disable_dexopt: mock.Mock,
        mock_enable_stay_on: mock.Mock,
        mock_record_session: mock.Mock,
        mock_refresh_screen_size: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot()."""
        _ = self.ad_obj.adb
        await self.ad_obj.on_device_boot()
        mock_adb_on_device_boot.assert_called_once_with(self.ad_obj.adb)
        mock_super_on_device_boot.assert_called_once_with(self.ad_obj)
        mock_disable_dexopt.assert_called_once_with(self.ad_obj)
        mock_enable_stay_on.assert_called_once_with(self.ad_obj)
        mock_record_session.assert_called_once_with(self.ad_obj.android_session)
        mock_refresh_screen_size.assert_called_once_with(self.ad_obj)
        self.ad_obj.__dict__.pop("android_session", None)
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_on_boot_complete",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot_runs_adb_health_check(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_create_context: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_on_boot_complete: mock.Mock,
    ) -> None:
        """Test on_device_boot runs adb.check_connection in health_check."""
        _ = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        await self.ad_obj.on_device_boot()
        mock_adb_on_device_boot.assert_called_once_with(self.ad_obj.adb)
        mock_adb_check_connection.assert_called_once_with(
            self.ad_obj.adb, timeout=mock.ANY, wait_for_android_ready=True
        )
        mock_on_boot_complete.assert_called_once_with(self.ad_obj)
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_on_boot_complete",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        side_effect=errors.NotSupportedError("ADB not supported"),
        autospec=True,
    )
    async def test_on_device_boot_adb_not_supported(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_super_on_device_boot: mock.Mock,
        mock_on_boot_complete: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() skipping ADB when ADB is not supported."""
        await self.ad_obj.on_device_boot()
        mock_adb_verify_supported.assert_called_once()
        mock_super_on_device_boot.assert_called_once_with(self.ad_obj)
        mock_on_boot_complete.assert_not_called()
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_on_boot_complete",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot_skips_boot_complete_when_adb_unavailable(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_super_on_device_boot: mock.Mock,
        mock_on_boot_complete: mock.Mock,
    ) -> None:
        """Verifies AndroidDevice.on_device_boot() resets ADB state and skips _on_boot_complete when ADB is unavailable."""
        adb_inst = self.ad_obj.adb
        mock_adb_check_connection.reset_mock()
        try:
            adb_inst._is_root = True
            adb_inst.set_available(False)
            await self.ad_obj.on_device_boot()
            self.assertFalse(adb_inst._is_root)
            mock_adb_check_connection.assert_not_called()
            mock_super_on_device_boot.assert_called_once_with(self.ad_obj)
            mock_on_boot_complete.assert_not_called()
        finally:
            adb_inst.set_available(True)
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_on_boot_complete",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("pontis not found"),
        autospec=True,
    )
    async def test_on_device_boot_on_pontis(
        self,
        mock_host_shell_run: mock.Mock,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_super_on_device_boot: mock.Mock,
        mock_on_boot_complete: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() when target is connected via Pontis."""
        orig_device_info = self.ad_obj._device_info
        self.ad_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::bcd3:bbce:3ee9:4d87%pontis"),
                port=8022,
            ),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        self.ad_obj.__dict__.pop("adb", None)
        try:
            await self.ad_obj.on_device_boot()
            mock_host_shell_run.assert_called_once()
            mock_adb_verify_supported.assert_called_once()
            mock_adb_check_connection.assert_called_once()
            mock_adb_on_device_boot.assert_called_once_with(self.ad_obj.adb)
            mock_super_on_device_boot.assert_called_once_with(self.ad_obj)
            mock_on_boot_complete.assert_called_once_with(self.ad_obj)
            self.assertEqual(
                self.ad_obj.adb.serial_number,
                "[fe80::bcd3:bbce:3ee9:4d87%pontis]:5555",
            )
        finally:
            self.ad_obj._device_info = orig_device_info
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        android_device.AndroidDevice,
        "_on_boot_complete",
        autospec=True,
    )
    @mock.patch.object(
        android_session_affordance.AndroidSession,
        "record_session",
        autospec=True,
    )
    @mock.patch.object(
        android_device.AndroidDevice,
        "_enable_stay_on_while_plugged_in",
        autospec=True,
    )
    @mock.patch.object(
        android_device.AndroidDevice,
        "_disable_background_dexopt",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    async def test_on_device_boot_adb_disabled(
        self,
        mock_super_on_device_boot: mock.Mock,
        mock_disable_dexopt: mock.Mock,
        mock_enable_stay_on: mock.Mock,
        mock_record_session: mock.Mock,
        mock_on_boot_complete: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() when ADB is disabled in config."""
        orig_config = self.ad_obj._config
        self.ad_obj._config = {
            "transports": {
                "adb": {
                    "enabled": False,
                }
            }
        }
        self.ad_obj.__dict__.pop("adb", None)
        try:
            await self.ad_obj.on_device_boot()
            mock_super_on_device_boot.assert_called_once_with(self.ad_obj)
            mock_disable_dexopt.assert_not_called()
            mock_enable_stay_on.assert_not_called()
            mock_record_session.assert_not_called()
            mock_on_boot_complete.assert_not_called()
        finally:
            self.ad_obj._config = orig_config
            self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        side_effect=adb_errors.AdbConnectionError("ADB boot check failed"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot_adb_connection_error(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_super_on_device_boot: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() collecting USB health on ADB failure."""
        with self.assertRaises(adb_errors.AdbConnectionError):
            await self.ad_obj.on_device_boot()
        mock_adb_on_device_boot.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        mock_super_on_device_boot.assert_not_called()
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        side_effect=errors.NotSupportedError("serial not supported"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        side_effect=adb_errors.AdbConnectionError("ADB boot check failed"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot_adb_connection_error_diagnostic_not_supported(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() ignoring NotSupportedError from get_diagnostic_info()."""
        with self.assertRaises(adb_errors.AdbConnectionError):
            await self.ad_obj.on_device_boot()
        mock_adb_on_device_boot.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        self.ad_obj.__dict__.pop("adb", None)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        side_effect=usb_errors.UsbError("serial failed"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "on_device_boot",
        side_effect=adb_errors.AdbConnectionError("ADB boot check failed"),
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        adb_transport.Adb,
        "verify_supported",
        autospec=True,
    )
    async def test_on_device_boot_adb_connection_error_diagnostic_usb_error(
        self,
        mock_adb_verify_supported: mock.Mock,
        mock_adb_check_connection: mock.Mock,
        mock_adb_on_device_boot: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for AndroidDevice.on_device_boot() logging UsbError from get_diagnostic_info()."""
        with self.assertRaises(adb_errors.AdbConnectionError):
            await self.ad_obj.on_device_boot()
        mock_adb_on_device_boot.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.ad_obj.usb)
        self.ad_obj.__dict__.pop("adb", None)


class AndroidDeviceBaseCapabilitiesTest(unittest.IsolatedAsyncioTestCase):
    """Unit tests for base AndroidDevice profile, geometry, and diagnostics."""

    def setUp(self) -> None:
        super().setUp()
        self.dev_info = custom_types.DeviceInfo(
            name="fuchsia-emulator",
            serial_number=None,
            address=None,
            serial_socket=None,
        )
        self.ffx_cfg = mock.create_autospec(
            ffx_config.FfxConfigData, instance=True
        )
        self.mock_ffx = mock.create_autospec(ffx_impl.FfxImpl, instance=True)
        self.mock_screenshot = mock.create_autospec(
            screenshot_affordance.Screenshot, instance=True
        )
        self.mock_adb: Any = mock.create_autospec(
            adb_transport.Adb, instance=True
        )
        self.mock_adb.run.return_value = ""

        for patcher in (
            mock.patch.object(
                fuchsia_device.FuchsiaDevice, "health_check", autospec=True
            ),
            mock.patch.object(
                fuchsia_device.FuchsiaDevice,
                "wait_for_online",
                autospec=True,
            ),
            mock.patch.object(
                fuchsia_device.FuchsiaDevice,
                "ffx",
                new_callable=mock.PropertyMock,
                return_value=self.mock_ffx,
            ),
            mock.patch.object(
                fuchsia_device.FuchsiaDevice,
                "screenshot",
                new_callable=mock.PropertyMock,
                return_value=self.mock_screenshot,
            ),
            mock.patch.object(
                android_device.AndroidDevice,
                "adb",
                new_callable=mock.PropertyMock,
                return_value=self.mock_adb,
            ),
        ):
            patcher.start()
            self.addCleanup(patcher.stop)

        self.device = TestAndroidDevice(
            device_info=self.dev_info,
            ffx_config_data=self.ffx_cfg,
        )

    def test_init_via_super_fuchsia_device(self) -> None:
        """Verifies initializing AndroidDevice via FuchsiaDevice.__init__."""
        self.assertEqual(self.device.device_name, "fuchsia-emulator")
        self.assertIsNone(self.device._device_info.serial_number)
        self.assertIsNone(self.device._screen_size_override)

    def test_init_use_adb_usb_config(self) -> None:
        """Verifies use_adb_usb=False in config does not mutate DeviceInfo.serial_number."""
        dev_info = custom_types.DeviceInfo(
            name="fuchsia-device",
            serial_number=None,
            address=None,
            serial_socket=None,
        )
        dev = TestAndroidDevice(
            device_info=dev_info,
            ffx_config_data=self.ffx_cfg,
            config={"transports": {"adb": {"use_adb_usb": True}}},
        )
        self.assertIsNone(dev._device_info.serial_number)

        dev_tcp = TestAndroidDevice(
            device_info=dev_info,
            ffx_config_data=self.ffx_cfg,
            config={"transports": {"adb": {"use_adb_usb": False}}},
        )
        self.assertIsNone(dev_tcp._device_info.serial_number)

    def test_initialize_called_in_init_for_product_subclass(self) -> None:
        """Verifies __init__ calls initialize() and _product_setup()."""
        with mock.patch.object(
            TestAndroidDevice, "_product_setup", autospec=True
        ) as mock_prod_setup:
            dev = TestAndroidDevice(
                device_info=self.dev_info,
                ffx_config_data=self.ffx_cfg,
                config={"screen_size": "640x480"},
            )
            self.assertEqual(dev._screen_size_override, ui_types.Size(640, 480))
            self.assertEqual(dev.screen_size(), ui_types.Size(640, 480))
            mock_prod_setup.assert_called_once_with(dev)

    def test_initialize_skips_without_product_profile(self) -> None:
        """Verifies initialize() is a no-op when sysui_package is empty."""
        with mock.patch.object(
            android_device.AndroidDevice, "_product_setup", autospec=True
        ) as mock_prod_setup:
            bare_device = android_device.AndroidDevice(
                device_info=self.dev_info,
                ffx_config_data=self.ffx_cfg,
            )
            bare_device.initialize()
            mock_prod_setup.assert_not_called()

    def test_initialize_skips_when_adb_disabled(self) -> None:
        """Verifies initialize() skips ADB calls when ADB is disabled or not supported."""
        for exc in (
            errors.NotEnabledError("adb disabled"),
            errors.NotSupportedError("adb not supported"),
        ):
            with (
                self.subTest(exc=type(exc).__name__),
                mock.patch.object(
                    TestAndroidDevice,
                    "screen_size",
                    side_effect=exc,
                    autospec=True,
                ),
                mock.patch.object(
                    TestAndroidDevice, "_product_setup", autospec=True
                ) as mock_prod_setup,
            ):
                dev = TestAndroidDevice(
                    device_info=self.dev_info,
                    ffx_config_data=self.ffx_cfg,
                )
                dev.initialize()
                mock_prod_setup.assert_not_called()

    def test_initialize_propagates_not_enabled_error_from_product_setup(
        self,
    ) -> None:
        """Verifies NotEnabledError raised inside _product_setup is not swallowed."""
        with (
            mock.patch.object(
                TestAndroidDevice,
                "screen_size",
                return_value=ui_types.Size(600, 800),
                autospec=True,
            ),
            mock.patch.object(
                TestAndroidDevice,
                "_product_setup",
                side_effect=errors.NotEnabledError("affordance disabled"),
                autospec=True,
            ),
        ):
            with self.assertRaises(errors.NotEnabledError):
                TestAndroidDevice(
                    device_info=self.dev_info,
                    ffx_config_data=self.ffx_cfg,
                )

    def test_screen_size_default_and_config(self) -> None:
        """Verifies screen_size() default and config parsing/validation."""
        self.assertEqual(self.device.screen_size(), ui_types.Size(600, 800))
        dev = TestAndroidDevice(
            device_info=self.dev_info,
            ffx_config_data=self.ffx_cfg,
            config={"screen_size": "1234x5678"},
        )
        self.assertEqual(dev.screen_size(), ui_types.Size(1234, 5678))

        with self.assertRaises(errors.ConfigError):
            TestAndroidDevice(
                device_info=self.dev_info,
                ffx_config_data=self.ffx_cfg,
                config={"screen_size": "invalid_geometry"},
            )

        bare_device = android_device.AndroidDevice(
            device_info=self.dev_info,
            ffx_config_data=self.ffx_cfg,
        )
        with self.assertRaises(errors.ConfigError):
            bare_device.screen_size()

    def test_screen_size_query_and_precedence(self) -> None:
        """Verifies wm size Physical/Override query and fallback."""
        self.mock_adb.run.reset_mock()
        self.mock_adb.run.return_value = (
            "Physical size: 500x1000\nOverride size: 400x800"
        )
        self.assertEqual(self.device.screen_size(), ui_types.Size(400, 800))
        self.mock_adb.run.assert_called_once_with(
            ["shell", "wm", "size"],
            timeout=android_device._SCREEN_SIZE_ADB_TIMEOUT_SECS,
        )
        self.assertEqual(
            self.device._screen_size_cache, ui_types.Size(400, 800)
        )

    def test_screen_size_error_fallback(self) -> None:
        """Verifies screen_size falls back on ADB failure."""
        self.mock_adb.run.side_effect = adb_errors.AdbCommandError(
            "ADB query failure"
        )
        with self.assertLogs(level="WARNING") as log:
            size = self.device.screen_size()
        self.assertEqual(size, ui_types.Size(600, 800))
        self.assertIn("Failed to query screen size via wm size", log.output[0])

    def test_screen_size_propagates_not_enabled_error(self) -> None:
        """Verifies screen_size propagates NotEnabledError when ADB is disabled."""
        with (
            mock.patch.object(
                android_device.AndroidDevice,
                "adb",
                new_callable=mock.PropertyMock,
                side_effect=errors.NotEnabledError("ADB disabled"),
            ),
            self.assertRaises(errors.NotEnabledError),
        ):
            self.device.screen_size()

    def test_android_session_affordance(self) -> None:
        """Verifies android_session returns a cached AndroidSession."""
        session: Any = self.device.android_session
        self.assertIsInstance(
            session, android_session_affordance.AndroidSession
        )
        self.assertIs(self.device.android_session, session)
        self.assertIs(session._adb, self.mock_adb)

    def test_diagnostics_affordance(self) -> None:
        """Verifies diagnostics returns a cached AndroidDiagnostics."""
        diagnostics: Any = self.device.diagnostics
        self.assertIsInstance(
            diagnostics,
            android_diagnostics_affordance.AndroidDiagnostics,
        )
        self.assertIs(self.device.diagnostics, diagnostics)
        self.assertIs(diagnostics._adb, self.mock_adb)

    def test_android_package_affordance(self) -> None:
        """Verifies android_package returns a cached AndroidPackage."""
        package: Any = self.device.android_package
        self.assertIsInstance(
            package, android_package_affordance.AndroidPackage
        )
        self.assertIs(self.device.android_package, package)
        self.assertIs(package._adb, self.mock_adb)

    def test_trace_session_checker(self) -> None:
        """Verifies the trace session manager checks the Android session, or
        nothing without ADB."""
        with mock.patch.object(
            android_device.AndroidDevice,
            "tracing",
            new_callable=mock.PropertyMock,
        ):
            manager = self.device.trace_session_manager
        session_checker = manager._session_checker
        assert session_checker is not None
        self.assertIs(session_checker(), self.device.android_session)
        for exc in (
            errors.NotEnabledError("ADB disabled"),
            errors.NotSupportedError("ADB not supported"),
        ):
            with (
                self.subTest(exc=type(exc).__name__),
                mock.patch.object(
                    android_device.AndroidDevice,
                    "android_session",
                    new_callable=mock.PropertyMock,
                    side_effect=exc,
                ),
            ):
                self.assertIsNone(session_checker())

    def test_android_settings_affordance(self) -> None:
        """Verifies android_settings returns a cached AndroidSettings."""
        settings = self.device.android_settings
        self.assertIsInstance(
            settings, android_settings_affordance.AndroidSettings
        )
        self.assertIs(self.device.android_settings, settings)
        self.assertIs(settings._adb, self.mock_adb)

    def test_android_idle_affordance_and_config(self) -> None:
        """Verifies android_idle returns a cached AndroidIdle, registers close callback, and respects config."""
        with mock.patch.object(
            self.device, "register_for_on_device_close", autospec=True
        ) as mock_register_close:
            idle: Any = self.device.android_idle
            mock_register_close.assert_called_once_with(idle.close)
        self.assertIsInstance(idle, android_idle_affordance.AndroidIdle)
        self.assertIs(self.device.android_idle, idle)
        self.assertIs(idle._adb, self.mock_adb)
        self.assertEqual(
            self.device._resolve_after_boot_duration(), timedelta(seconds=0)
        )
        self.assertEqual(self.device._resolve_idled_after_boot_prop(), "")

        configured = TestAndroidDevice(
            device_info=self.dev_info,
            ffx_config_data=self.ffx_cfg,
            config={
                "affordances": {
                    "android_idle": {
                        "after_boot_duration_seconds": 45,
                        "idled_after_boot_prop": "debug.custom.idled",
                    }
                }
            },
        )
        self.assertEqual(
            configured._resolve_after_boot_duration(), timedelta(seconds=45)
        )
        self.assertEqual(
            configured._resolve_idled_after_boot_prop(), "debug.custom.idled"
        )

    def test_on_boot_complete_refreshes_screen_size_and_runs_setup(
        self,
    ) -> None:
        """Verifies _on_boot_complete runs post-boot setup, records session, and refreshes screen size."""
        with (
            mock.patch.object(
                self.device, "_disable_background_dexopt", autospec=True
            ) as mock_disable_dexopt,
            mock.patch.object(
                self.device, "_enable_stay_on_while_plugged_in", autospec=True
            ) as mock_enable_stay_on,
            mock.patch.object(
                self.device, "android_session", autospec=True
            ) as mock_session,
            mock.patch.object(
                self.device, "screen_size", autospec=True
            ) as mock_screen_size,
            mock.patch.object(
                self.device, "_product_setup", autospec=True
            ) as mock_product_setup,
            mock.patch.object(
                self.device, "dismiss_blocking_dialogs", autospec=True
            ) as mock_dismiss,
        ):
            self.device._on_boot_complete()
        mock_disable_dexopt.assert_called_once_with()
        mock_enable_stay_on.assert_called_once_with()
        mock_session.record_session.assert_called_once_with()
        mock_screen_size.assert_called_once_with()
        mock_product_setup.assert_called_once_with()
        mock_dismiss.assert_called_once_with()

        # Verify configure_on_boot=False skips _disable_background_dexopt and _enable_stay_on_while_plugged_in
        orig_config = self.device._config
        self.device._config = {"configure_on_boot": False}
        try:
            with (
                mock.patch.object(
                    self.device, "_disable_background_dexopt", autospec=True
                ) as mock_disable_dexopt,
                mock.patch.object(
                    self.device,
                    "_enable_stay_on_while_plugged_in",
                    autospec=True,
                ) as mock_enable_stay_on,
                mock.patch.object(
                    self.device, "android_session", autospec=True
                ) as mock_session,
                mock.patch.object(
                    self.device, "screen_size", autospec=True
                ) as mock_screen_size,
                mock.patch.object(
                    self.device, "_product_setup", autospec=True
                ) as mock_product_setup,
                mock.patch.object(
                    self.device, "dismiss_blocking_dialogs", autospec=True
                ) as mock_dismiss,
            ):
                self.device._on_boot_complete()
            mock_disable_dexopt.assert_not_called()
            mock_enable_stay_on.assert_not_called()
            mock_session.record_session.assert_called_once_with()
            mock_screen_size.assert_called_once_with()
            mock_product_setup.assert_called_once_with()
            mock_dismiss.assert_called_once_with()
        finally:
            self.device._config = orig_config

        for exc in (
            errors.ConfigError("no screen size"),
            errors.NotEnabledError("adb disabled"),
            errors.NotSupportedError("adb not supported"),
        ):
            with (
                mock.patch.object(
                    self.device, "_disable_background_dexopt", autospec=True
                ),
                mock.patch.object(
                    self.device,
                    "_enable_stay_on_while_plugged_in",
                    autospec=True,
                ),
                mock.patch.object(
                    self.device, "android_session", autospec=True
                ),
                mock.patch.object(
                    self.device,
                    "screen_size",
                    side_effect=exc,
                    autospec=True,
                ),
                mock.patch.object(self.device, "_product_setup", autospec=True),
                mock.patch.object(
                    self.device, "dismiss_blocking_dialogs", autospec=True
                ),
                self.assertLogs(level="DEBUG") as log,
            ):
                self.device._on_boot_complete()
            self.assertTrue(
                any("Skipping screen size refresh" in m for m in log.output)
            )

    async def test_reboot_waits_for_android_boot(self) -> None:
        """Verifies reboot() announces session change and delegates to super().reboot()."""
        manager = mock.Mock()
        with (
            mock.patch.object(
                fuchsia_device.FuchsiaDevice, "reboot", autospec=True
            ) as mock_super_reboot,
            mock.patch.object(
                self.device, "android_session", autospec=True
            ) as mock_session,
        ):
            manager.attach_mock(
                mock_session.session_will_change, "session_will_change"
            )
            manager.attach_mock(mock_super_reboot, "super_reboot")
            await self.device.reboot()
        self.assertEqual(
            [c[0] for c in manager.mock_calls],
            [
                "session_will_change",
                "super_reboot",
            ],
        )

    async def test_reboot_adb_disabled(self) -> None:
        """Verifies reboot() skips session_will_change and calls super().reboot() when ADB is disabled or not supported."""
        for exc in (
            errors.NotEnabledError("ADB disabled"),
            errors.NotSupportedError("ADB not supported"),
        ):
            with (
                self.subTest(exc=type(exc).__name__),
                mock.patch.object(
                    fuchsia_device.FuchsiaDevice,
                    "reboot",
                    autospec=True,
                ) as mock_super_reboot,
                mock.patch.object(
                    android_device.AndroidDevice,
                    "android_session",
                    new_callable=mock.PropertyMock,
                    side_effect=exc,
                ),
            ):
                await self.device.reboot()
            mock_super_reboot.assert_awaited_once_with(self.device)

    @mock.patch("time.monotonic", return_value=0.0, autospec=True)
    async def test_wait_for_online_waits_for_android_ready(
        self, mock_time: mock.Mock
    ) -> None:
        """Verifies wait_for_online waits for Android to be ready with the
        whole timeout."""
        self.mock_adb.reset_mock()
        self.mock_adb.check_connection.side_effect = None

        await self.device.wait_for_online(timeout=60.0)

        self.mock_adb.check_connection.assert_called_once_with(
            timeout=60.0,
            wait_for_android_ready=True,
        )

    async def test_wait_for_online_android_not_ready(self) -> None:
        """Verifies wait_for_online raises FuchsiaDeviceError when Android is
        not ready in time or ADB does not connect."""
        for exc in (
            errors.HoneydewTimeoutError("user not unlocked"),
            adb_errors.AdbConnectionError("device offline"),
        ):
            with self.subTest(exc=type(exc).__name__):
                self.mock_adb.reset_mock()
                self.mock_adb.check_connection.side_effect = exc

                with self.assertRaises(errors.FuchsiaDeviceError) as ctx:
                    await self.device.wait_for_online(timeout=5.0)

                self.assertIs(ctx.exception.__cause__, exc)

    async def test_wait_for_online_remaining_timeout_exhausted(self) -> None:
        """Verifies wait_for_online raises FuchsiaDeviceError without waiting
        for Android if super().wait_for_online() used up the timeout."""
        self.mock_adb.reset_mock()
        self.mock_adb.check_connection.side_effect = None
        now = [0.0]

        async def super_wait_for_online(
            _self: fuchsia_device.FuchsiaDevice,
            timeout: float | None = None,
        ) -> None:
            now[0] = 5.0

        with (
            mock.patch.object(
                fuchsia_device.FuchsiaDevice,
                "wait_for_online",
                new=super_wait_for_online,
            ),
            mock.patch.object(
                time, "monotonic", autospec=True, side_effect=lambda: now[0]
            ),
            self.assertRaises(errors.FuchsiaDeviceError),
        ):
            await self.device.wait_for_online(timeout=5.0)

        self.mock_adb.check_connection.assert_not_called()

    def test_disable_background_dexopt_success(self) -> None:
        """Verifies _disable_background_dexopt runs su root setprop and disables bg-dexopt-job."""
        self.mock_adb.reset_mock()
        self.device._disable_background_dexopt()
        self.mock_adb.use_adb_root.assert_not_called()
        self.assertEqual(
            self.mock_adb.run.call_args_list,
            [
                mock.call(
                    [
                        "shell",
                        "su",
                        "root",
                        "setprop",
                        "pm.dexopt.disable_bg_dexopt",
                        "true",
                    ],
                    timeout=android_device._BOOT_SETUP_CMD_TIMEOUT_SECS,
                    attempts=1,
                ),
                mock.call(
                    ["shell", "pm", "bg-dexopt-job", "--disable"],
                    timeout=android_device._BOOT_SETUP_CMD_TIMEOUT_SECS,
                    attempts=1,
                ),
            ],
        )

    def test_disable_background_dexopt_continues_on_setprop_error(
        self,
    ) -> None:
        """Verifies _disable_background_dexopt still attempts pm bg-dexopt-job if setprop raises AdbError."""
        self.mock_adb.reset_mock()
        self.mock_adb.run.side_effect = [
            adb_errors.AdbCommandError("setprop failed"),
            "",
        ]
        with self.assertLogs(android_device._LOGGER, level="DEBUG") as log_cm:
            self.device._disable_background_dexopt()
        self.assertTrue(
            any(
                "Failed to set pm.dexopt.disable_bg_dexopt" in msg
                for msg in log_cm.output
            )
        )
        self.mock_adb.use_adb_root.assert_not_called()
        self.assertEqual(
            self.mock_adb.run.call_args_list,
            [
                mock.call(
                    [
                        "shell",
                        "su",
                        "root",
                        "setprop",
                        "pm.dexopt.disable_bg_dexopt",
                        "true",
                    ],
                    timeout=android_device._BOOT_SETUP_CMD_TIMEOUT_SECS,
                    attempts=1,
                ),
                mock.call(
                    ["shell", "pm", "bg-dexopt-job", "--disable"],
                    timeout=android_device._BOOT_SETUP_CMD_TIMEOUT_SECS,
                    attempts=1,
                ),
            ],
        )

    def test_disable_background_dexopt_ignores_bg_dexopt_job_error(
        self,
    ) -> None:
        """Verifies _disable_background_dexopt ignores AdbError from pm bg-dexopt-job."""
        self.mock_adb.reset_mock()
        self.mock_adb.run.side_effect = [
            "",
            adb_errors.AdbCommandError("bg-dexopt failed"),
        ]
        with self.assertLogs(android_device._LOGGER, level="DEBUG") as log_cm:
            self.device._disable_background_dexopt()
        self.assertTrue(
            any(
                "Failed to disable background dexopt job" in msg
                for msg in log_cm.output
            )
        )
        self.mock_adb.use_adb_root.assert_not_called()
        self.assertEqual(self.mock_adb.run.call_count, 2)

    def test_enable_stay_on_while_plugged_in(self) -> None:
        """Verifies _enable_stay_on_while_plugged_in sets global stay_on_while_plugged_in to 7."""
        self.mock_adb.reset_mock()
        self.device._enable_stay_on_while_plugged_in()
        self.mock_adb.run.assert_called_once_with(
            [
                "shell",
                "settings",
                "put",
                "global",
                "stay_on_while_plugged_in",
                "7",
            ],
            timeout=android_device._BOOT_SETUP_CMD_TIMEOUT_SECS,
            attempts=1,
        )

    def test_enable_stay_on_while_plugged_in_ignores_adb_error(self) -> None:
        """Verifies _enable_stay_on_while_plugged_in logs a warning and continues on AndroidSettingsError or AdbConnectionError."""
        self.mock_adb.reset_mock()
        for err in (
            adb_errors.AdbCommandError("settings put failed"),
            adb_errors.AdbConnectionError("offline"),
        ):
            with self.subTest(err=type(err).__name__):
                self.mock_adb.run.side_effect = err
                with self.assertLogs(android_device._LOGGER, level="WARNING"):
                    self.device._enable_stay_on_while_plugged_in()

    def test_enable_stay_on_while_plugged_in_ignores_unavailable_affordance(
        self,
    ) -> None:
        """Verifies _enable_stay_on_while_plugged_in stays best effort when
        the android_settings affordance is unsupported or ADB is disabled."""
        cases = (
            (
                "NotSupportedError",
                mock.patch.object(
                    self.mock_adb,
                    "verify_supported",
                    side_effect=errors.NotSupportedError(
                        "ADB transport is not supported"
                    ),
                ),
            ),
            (
                "NotEnabledError",
                mock.patch.object(
                    android_device.AndroidDevice,
                    "adb",
                    new_callable=mock.PropertyMock,
                    side_effect=errors.NotEnabledError(
                        "ADB transport is not enabled"
                    ),
                ),
            ),
        )
        for name, patcher in cases:
            with (
                self.subTest(err=name),
                patcher,
                self.assertLogs(android_device._LOGGER, level="WARNING"),
            ):
                self.device.__dict__.pop("android_settings", None)
                self.mock_adb.reset_mock()
                self.device._enable_stay_on_while_plugged_in()
                self.mock_adb.run.assert_not_called()

        # The failed creation is not cached, so a later call creates it.
        self.device._enable_stay_on_while_plugged_in()
        self.mock_adb.run.assert_called_once()

    def test_is_sysui_running(self) -> None:
        """Verifies _is_sysui_running checks pidof <sysui_package>."""
        self.mock_adb.reset_mock()
        self.mock_adb.run.return_value = "4321\n"
        self.assertTrue(self.device._is_sysui_running())
        self.mock_adb.run.assert_called_once_with(
            ["shell", "pidof", "com.test.sysui"],
            timeout=android_device._BOOT_COMPLETED_GETPROP_TIMEOUT_SECS,
            attempts=1,
        )

        self.mock_adb.run.return_value = "   \n"
        self.assertFalse(self.device._is_sysui_running())

        self.mock_adb.run.side_effect = adb_errors.AdbCommandError(
            "pidof failed"
        )
        self.assertFalse(self.device._is_sysui_running())

    async def test_restart_sysui(self) -> None:
        """Verifies restart_sysui stops SystemUI, waits for SystemUI process, and refreshes screen size."""
        self.mock_adb.reset_mock()
        self.mock_adb.run.side_effect = ["", "4321\n"]
        with (
            mock.patch.object(
                self.device, "android_session", autospec=True
            ) as mock_session,
            mock.patch.object(
                self.device,
                "_refresh_screen_size",
                autospec=True,
            ) as mock_refresh_screen_size,
        ):
            await self.device.restart_sysui()
        mock_session.session_will_change.assert_not_called()
        mock_session.record_session.assert_not_called()
        self.mock_adb.run.assert_has_calls(
            [
                mock.call(["shell", "am", "force-stop", "com.test.sysui"]),
                mock.call(
                    ["shell", "pidof", "com.test.sysui"],
                    timeout=android_device._BOOT_COMPLETED_GETPROP_TIMEOUT_SECS,
                    attempts=1,
                ),
            ]
        )
        mock_refresh_screen_size.assert_called_once_with()

    async def test_restart_sysui_adb_error(self) -> None:
        """Verifies restart_sysui propagates AdbError when stopping SystemUI fails."""
        self.mock_adb.reset_mock()
        self.mock_adb.run.side_effect = adb_errors.AdbCommandError(
            "force-stop failed"
        )
        with self.assertRaises(adb_errors.AdbCommandError):
            await self.device.restart_sysui()

    @mock.patch.object(
        common,
        "wait_for_state",
        side_effect=errors.HoneydewTimeoutError("timed out"),
        autospec=True,
    )
    async def test_restart_sysui_timeout(
        self, mock_wait_for_state: mock.Mock
    ) -> None:
        """Verifies restart_sysui raises FuchsiaDeviceError if SystemUI fails to restart within timeout."""
        self.mock_adb.reset_mock()
        with self.assertRaises(errors.FuchsiaDeviceError):
            await self.device.restart_sysui()
        mock_wait_for_state.assert_called_once()

    async def test_restart_sysui_raises_without_sysui_package(self) -> None:
        """Verifies restart_sysui raises FuchsiaDeviceError when sysui_package is empty."""
        bare_device = android_device.AndroidDevice(
            device_info=self.dev_info,
            ffx_config_data=self.ffx_cfg,
        )
        with self.assertRaises(errors.FuchsiaDeviceError):
            await bare_device.restart_sysui()

    def test_gestures_and_buttons_affordances(self) -> None:
        """Verifies gestures and buttons affordances and cache invalidation on screen size change."""
        mock_user_input = mock.create_autospec(
            user_input_affordance.UserInput, instance=True
        )
        with mock.patch.object(
            fuchsia_device.FuchsiaDevice,
            "user_input",
            new_callable=mock.PropertyMock,
            return_value=mock_user_input,
        ):
            gestures1 = self.device.gestures
            self.assertIsInstance(gestures1, input_affordance.Gestures)
            self.assertIs(self.device.gestures, gestures1)
            self.assertEqual(gestures1._screen_size, ui_types.Size(600, 800))

            buttons = self.device.buttons
            self.assertIsInstance(buttons, input_affordance.Buttons)
            self.assertIs(self.device.buttons, buttons)

            self.mock_adb.run.return_value = "Physical size: 480x960\n"
            self.device.screen_size()

            gestures2 = self.device.gestures
            self.assertIsNot(gestures1, gestures2)
            self.assertEqual(gestures2._screen_size, ui_types.Size(480, 960))
            self.assertEqual(
                self.device._screen_size_cache, ui_types.Size(480, 960)
            )
            with (
                mock.patch.object(
                    fuchsia_device.FuchsiaDevice,
                    "on_device_boot",
                    autospec=True,
                ),
                mock.patch.object(
                    self.device,
                    "_on_boot_complete",
                    autospec=True,
                ) as mock_boot_complete,
                mock.patch.object(
                    self.device,
                    "_close_uiautomator",
                    autospec=True,
                ) as mock_close_ui,
            ):
                self.mock_adb.run.return_value = ""
                self.device._screen_size_cache = ui_types.Size(480, 960)
                self.device.__dict__["ui_navigation"] = mock.MagicMock()
                asyncio.run(self.device.on_device_boot())
                mock_boot_complete.assert_called_once_with()
                mock_close_ui.assert_called_once_with()
            self.assertIsNone(self.device._screen_size_cache)
            self.assertNotIn("gestures", self.device.__dict__)
            self.assertNotIn("buttons", self.device.__dict__)
            self.assertNotIn("ui_navigation", self.device.__dict__)

    def test_gestures_and_buttons_affordances_not_enabled(self) -> None:
        """Verifies gestures and buttons behavior when dependencies are disabled."""
        with mock.patch.object(
            fuchsia_device.FuchsiaDevice,
            "user_input",
            new_callable=mock.PropertyMock,
            side_effect=errors.NotEnabledError("user_input disabled"),
        ):
            with self.assertRaises(errors.NotEnabledError):
                _ = self.device.gestures
            buttons_no_ui = self.device.buttons
            self.assertIsInstance(buttons_no_ui, input_affordance.Buttons)
            self.assertIsNone(buttons_no_ui._user_input)
            self.device.__dict__.pop("buttons", None)

        with mock.patch.object(
            android_device.AndroidDevice,
            "adb",
            new_callable=mock.PropertyMock,
            side_effect=errors.NotEnabledError("adb disabled"),
        ):
            with self.assertRaises(errors.NotEnabledError):
                _ = self.device.buttons

        with mock.patch.object(
            fuchsia_device.FuchsiaDevice,
            "user_input",
            new_callable=mock.PropertyMock,
            side_effect=errors.NotSupportedError("user_input unsupported"),
        ):
            buttons = self.device.buttons
            self.assertIsInstance(buttons, input_affordance.Buttons)
            self.assertIsNone(buttons._user_input)

    async def test_ui_navigation_affordance_and_close_cleanup(self) -> None:
        """Verifies ui_navigation affordance and UiAutomator cleanup on close/boot."""
        nav = self.device.ui_navigation
        self.assertIsInstance(nav, ui_navigation_affordance.UiNavigation)
        self.assertIs(self.device.ui_navigation, nav)

        mock_ui_dev = mock.create_autospec(
            mobly_android_device.AndroidDevice, instance=True
        )
        mock_ui_dev.services = mock.MagicMock()
        nav._uiautomator_device = mock_ui_dev
        with mock.patch.object(
            fuchsia_device.FuchsiaDevice,
            "close",
            new_callable=mock.AsyncMock,
        ):
            await self.device.close()
        mock_ui_dev.services.stop_all.assert_called_once_with()
        self.assertIsNone(nav._uiautomator_device)

    async def test_ui_navigation_device_delegation_methods(self) -> None:
        """Verifies AndroidDevice UI navigation customization hooks."""
        mock_nav = mock.create_autospec(
            ui_navigation_affordance.UiNavigation, instance=True
        )
        mock_nav.dismiss_blocking_dialogs.return_value = True

        with mock.patch.object(
            android_device.AndroidDevice,
            "ui_navigation",
            new_callable=mock.PropertyMock,
            return_value=mock_nav,
        ):
            self.assertTrue(self.device.dismiss_blocking_dialogs())
            mock_nav.dismiss_blocking_dialogs.assert_called_once_with()


if __name__ == "__main__":
    unittest.main()
