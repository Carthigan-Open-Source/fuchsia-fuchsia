# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.fuchsia_device.fuchsia_device.py."""

import asyncio
import base64
import dataclasses
import ipaddress
import json
import os
import threading
import time
import unittest
from collections.abc import Callable
from typing import Any
from unittest import mock

import fidl_fuchsia_buildinfo as f_buildinfo
import fidl_fuchsia_developer_remotecontrol as fd_remotecontrol
import fidl_fuchsia_feedback as f_feedback
import fidl_fuchsia_hardware_power_statecontrol as fhp_statecontrol
import fidl_fuchsia_hwinfo as f_hwinfo
import fidl_fuchsia_io as f_io
import fuchsia_inspect
from fuchsia_controller_py import FcTransportStatus, ZxStatus
from honeydew import affordances_capable, errors
from honeydew.affordances.component import component
from honeydew.affordances.connectivity.bluetooth.gap import gap
from honeydew.affordances.connectivity.thread import thread
from honeydew.affordances.connectivity.wlan.core import wlan_core
from honeydew.affordances.connectivity.wlan.wlan_policy import wlan_policy
from honeydew.affordances.cpu_load import cpu_load as cpu_load_affordance
from honeydew.affordances.drivers.battery import battery as battery_affordance
from honeydew.affordances.drivers.charger import charger as charger_affordance
from honeydew.affordances.drivers.fake_battery import fake_battery
from honeydew.affordances.hello_fuchsia import (
    hello_fuchsia_using_fc,
    hello_fuchsia_using_ffx,
)
from honeydew.affordances.hello_fuchsia import types as hello_fuchsia_types
from honeydew.affordances.hello_world import hello_world
from honeydew.affordances.location import location
from honeydew.affordances.power.battery_manager import (
    battery_manager as battery_manager_affordance,
)
from honeydew.affordances.power.system_power_state_controller import (
    system_power_state_controller_using_starnix,
)
from honeydew.affordances.rtc import rtc
from honeydew.affordances.session import session
from honeydew.affordances.starnix import starnix
from honeydew.affordances.trace_session import trace_session
from honeydew.affordances.tracing import tracing as tracing_affordance
from honeydew.affordances.tracing import types as tracing_types
from honeydew.affordances.ui.screenshot import screenshot
from honeydew.affordances.ui.user_input import user_input
from honeydew.affordances.usb import errors as usb_errors
from honeydew.affordances.usb import usb as usb_affordance
from honeydew.affordances.virtual_audio import audio
from honeydew.auxiliary_devices.power_switch import (
    power_switch as power_switch_interface,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    errors as usb_power_hub_errors,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub as usb_power_hub_interface,
)
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub_using_cable_breaker,
)
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.fastboot import fastboot
from honeydew.transports.ffx import config as ffx_config
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx, ffx_impl, ffx_with_monitor
from honeydew.transports.fuchsia_controller import errors as fc_errors
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.transports.serial import serial as serial_transport
from honeydew.typing import custom_types
from honeydew.utils import common
from mobly import signals
from parameterized import param, parameterized

# pylint: disable=protected-access

_INSPECT_DATA_JSON_TEXT = """
[
  {
    "data_source": "Inspect",
    "metadata": {
        "component_url": "foo",
        "timestamp": 181016000000000,
        "file_name": "foo.txt"
    },
    "moniker": "core/example",
    "payload": {
      "root": {
        "value": 100
      }
    },
    "version": 1
  },
  {
    "data_source": "Inspect",
    "metadata": {
        "component_url": "foo2",
        "timestamp": 181016000000000
    },
    "moniker": "core/example",
    "payload": {
      "root": {
        "value": 100
      }
    },
    "version": 1
  },
  {
    "data_source": "Inspect",
    "metadata": {
        "component_url": "foo2",
        "timestamp": 181016000000000,
        "errors": [
          {
            "message": "Unknown failure"
          }
        ]
    },
    "moniker": "core/example",
    "payload": null,
    "version": 1
  }
]
"""

_INSPECT_DATA_BAD_VERSION = """
{
    "data_source": "Inspect",
    "metadata": {
        "component_url": "foo",
        "timestamp": 181016000000000,
        "file_name": "foo.txt"
    },
    "moniker": "core/example",
    "payload": {
      "root": {
        "value": 100
      }
    },
    "version": 2
  }
"""

_IPV6: str = "fe80::4fce:3102:ef13:888c%qemu"
_IPV6_OBJ: ipaddress.IPv6Address = ipaddress.IPv6Address(_IPV6)

_SSH_ADDRESS: ipaddress.IPv6Address = _IPV6_OBJ
_SSH_PORT = 8022
_TARGET_SSH_ADDRESS = custom_types.IpPort(ip=_SSH_ADDRESS, port=_SSH_PORT)

_INPUT_ARGS: dict[str, Any] = {
    "device_name": "fuchsia-emulator",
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


_MOCK_ADDRESS = json.dumps(
    [
        {
            "nodename": "fuchsia-emulator",
            "rcs_state": "Y",
            "serial": "<unknown>",
            "target_type": "core.x64",
            "target_state": "Product",
            "addresses": [
                {"type": "Ip", "ip": str(_SSH_ADDRESS), "ssh_port": _SSH_PORT}
            ],
            "is_default": False,
            "is_manual": False,
        }
    ]
)

_MOCK_ARGS: dict[str, str] = {
    "board": "x64",
    "product": "core",
    "INSPECT_DATA_JSON_TEXT": _INSPECT_DATA_JSON_TEXT,
    "INSPECT_DATA_BAD_VERSION": _INSPECT_DATA_BAD_VERSION,
    "ffx_target_ssh_address_output": f"{_MOCK_ADDRESS}",
}

_BASE64_ENCODED_BYTES: bytes = base64.b64decode("some base64 encoded string==")

_MOCK_BUILD_INFO = f_buildinfo.BuildInfo(
    version="123456",
)

_MOCK_DEVICE_INFO = f_hwinfo.DeviceInfo(
    serial_number="123456",
)

_MOCK_PRODUCT_INFO = f_hwinfo.ProductInfo(
    manufacturer="default-manufacturer",
    model="default-model",
    name="default-product-name",
)


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom test name function method."""
    test_func_name: str = testcase_func.__name__
    test_label: str

    try:
        params_dict: dict[str, Any] = param_arg.args[0]
        test_label = parameterized.to_safe_name(params_dict["label"])
    except Exception:  # pylint: disable=broad-except
        test_label = parameterized.to_safe_name(param_arg.kwargs["label"])

    return f"{test_func_name}_with_{test_label}"


def _raise_error() -> None:
    """Callback that fails, for testing callback error propagation."""
    raise RuntimeError("error")


def _file_read_result(data: f_io.Transfer) -> f_io.ReadableReadResult:
    return f_io.ReadableReadResult(
        response=f_io.ReadableReadResponse(data=data)
    )


def _file_attr_resp(
    status: ZxStatus, size: int
) -> f_io.NodeGetAttributesResult:
    if status.raw() != ZxStatus.ZX_OK:
        return f_io.NodeGetAttributesResult(err=status.raw())
    else:
        return f_io.NodeGetAttributesResult(
            response=f_io.NodeAttributes2(
                # The args below (besides content_size) are arbitrary.
                mutable_attributes=f_io.MutableNodeAttributes(
                    mode=0,
                    creation_time=0,
                    modification_time=0,
                ),
                immutable_attributes=f_io.ImmutableNodeAttributes(
                    content_size=size,
                    id_=0,
                    storage_size=0,
                    link_count=0,
                ),
            ),
        )


class FuchsiaDeviceTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for honeydew.fuchsia_device.fuchsia_device.py."""

    def __init__(self, *args: Any, **kwargs: Any) -> None:
        self.fd_fc_obj: fuchsia_device.FuchsiaDevice
        super().__init__(*args, **kwargs)

    def setUp(self) -> None:
        with (
            mock.patch.object(
                fc_transport.FuchsiaController,
                "create_context",
                autospec=True,
            ) as mock_fc_create_context,
            mock.patch.object(
                ffx_impl.FfxImpl,
                "check_connection",
                autospec=True,
            ) as mock_ffx_check_connection,
            mock.patch.object(
                fc_transport.FuchsiaController,
                "check_connection",
                autospec=True,
            ) as mock_fc_check_connection,
        ):
            sync_fd_fc_obj = fuchsia_device.FuchsiaDevice(
                device_info=custom_types.DeviceInfo(
                    name=_INPUT_ARGS["device_name"],
                    serial_number=None,
                    address=_INPUT_ARGS["device_ip"],
                    serial_socket=_INPUT_ARGS["device_serial_socket"],
                ),
                ffx_config_data=_INPUT_ARGS["ffx_config_data"],
            )
            self.fd_fc_obj = sync_fd_fc_obj
            mock_ctx = mock.MagicMock()
            mock_ctx.channel_create.return_value = (
                mock.MagicMock(),
                mock.MagicMock(),
            )
            self.fd_fc_obj.fuchsia_controller.ctx = mock_ctx

            mock_fc_create_context.assert_called_once_with(
                self.fd_fc_obj.fuchsia_controller
            )
            mock_fc_check_connection.assert_called()
            mock_ffx_check_connection.assert_called()

    # List all the tests related to __init__
    def test_device_is_a_fuchsia_device(self) -> None:
        """Test case to make sure DUT is a fuchsia device"""
        self.assertIsInstance(self.fd_fc_obj, fuchsia_device.FuchsiaDevice)

    # List all the tests related to transports

    @mock.patch.object(
        fastboot.Fastboot,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_fastboot_transport(self, mock_fastboot_init: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports fastboot
        transport."""
        device_info: custom_types.DeviceInfo = self.fd_fc_obj._device_info

        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number="12345678",
            address=None,
            serial_socket=None,
        )

        self.assertIsInstance(
            self.fd_fc_obj.fastboot,
            fastboot.Fastboot,
        )
        mock_fastboot_init.assert_called_once_with(
            mock.ANY,
            device_name=self.fd_fc_obj.device_name,
            reboot_affordance=self.fd_fc_obj,
            ffx_transport=self.fd_fc_obj.ffx,
            fastboot_node_id="12345678",
        )

        self.fd_fc_obj.__dict__.pop("fastboot", None)
        self.fd_fc_obj._device_info = device_info

    @mock.patch.object(
        fastboot.Fastboot,
        "__init__",
        autospec=True,
        return_value=None,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        return_value="ffx-serial-1234",
    )
    def test_fastboot_transport_fallback_ffx_serial(
        self,
        mock_ffx_serial_number: mock.Mock,
        mock_fastboot_init: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device falls back to FFX serial_number
        for fastboot when serial_number is not in device_info.
        """
        device_info: custom_types.DeviceInfo = self.fd_fc_obj._device_info

        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        self.assertIsInstance(
            self.fd_fc_obj.fastboot,
            fastboot.Fastboot,
        )
        mock_ffx_serial_number.assert_called_once()
        mock_fastboot_init.assert_called_once_with(
            mock.ANY,
            device_name=self.fd_fc_obj.device_name,
            reboot_affordance=self.fd_fc_obj,
            ffx_transport=self.fd_fc_obj.ffx,
            fastboot_node_id="ffx-serial-1234",
        )

        self.fd_fc_obj.__dict__.pop("fastboot", None)
        self.fd_fc_obj._device_info = device_info

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        side_effect=ffx_errors.FfxCommandError("FFX error"),
    )
    def test_fastboot_transport_error(
        self,
        mock_ffx_serial_number: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device raises FuchsiaDeviceError when
        accessing fastboot without serial_number and FFX fails.
        """
        device_info: custom_types.DeviceInfo = self.fd_fc_obj._device_info

        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaises(errors.FuchsiaDeviceError):
            _: fastboot.Fastboot = self.fd_fc_obj.fastboot

        mock_ffx_serial_number.assert_called_once()

        self.fd_fc_obj.__dict__.pop("fastboot", None)
        self.fd_fc_obj._device_info = device_info

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "serial_number",
        new_callable=mock.PropertyMock,
        side_effect=signals.TestAbortAll("abort"),
    )
    def test_fastboot_transport_ffx_serial_propagates_unexpected_exceptions(
        self,
        mock_ffx_serial_number: mock.Mock,
    ) -> None:
        """Test accessing fastboot propagates unexpected exceptions (e.g. Mobly
        signals) raised while getting serial_number from FFX."""
        device_info: custom_types.DeviceInfo = self.fd_fc_obj._device_info

        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaises(signals.TestAbortAll):
            _: fastboot.Fastboot = self.fd_fc_obj.fastboot

        mock_ffx_serial_number.assert_called_once()

        self.fd_fc_obj.__dict__.pop("fastboot", None)
        self.fd_fc_obj._device_info = device_info

    def test_ffx_transport(self) -> None:
        """Test case to make sure fuchsia_device supports ffx transport."""
        self.assertIsInstance(
            self.fd_fc_obj.ffx,
            ffx_impl.FfxImpl,
        )
        self.assertNotIsInstance(
            self.fd_fc_obj.ffx,
            ffx_with_monitor.FFXWithMonitor,
        )
        self.assertEqual(
            self.fd_fc_obj.ffx.config.shared_data, "/tmp/shared_data"
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=json.dumps(
            [
                {
                    "nodename": "fuchsia-emulator",
                    "addresses": [{"type": "Usb", "cid": 42}],
                }
            ]
        ),
        autospec=True,
    )
    def test_ffx_transport_refreshes_usb_device_info_address(
        self,
        mock_ffx_run: mock.Mock,
        mock_ffx_check_connection: mock.Mock,
    ) -> None:
        """Verify FuchsiaDevice.ffx updates _device_info.address with the refreshed UsbAddress."""
        orig_device_info = self.fd_fc_obj._device_info
        self.fd_fc_obj.__dict__.pop("ffx", None)
        try:
            self.fd_fc_obj._device_info = dataclasses.replace(
                orig_device_info,
                address=custom_types.UsbAddress(target_id=7),
            )
            ffx_obj = self.fd_fc_obj.ffx
            expected_usb = custom_types.UsbAddress(target_id=42)
            self.assertEqual(ffx_obj.get_target_address(), expected_usb)
            self.assertEqual(self.fd_fc_obj._device_info.address, expected_usb)
            mock_ffx_run.assert_called_once()
            mock_ffx_check_connection.assert_called_once()
        finally:
            self.fd_fc_obj.__dict__.pop("ffx", None)
            self.fd_fc_obj._device_info = orig_device_info

    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "_check_running_monitor",
        return_value=True,
        autospec=True,
    )
    @mock.patch.object(
        ffx_with_monitor.FFXWithMonitor,
        "wait_for_rcs_connection",
        autospec=True,
    )
    def test_ffx_transport_with_monitor(
        self,
        mock_wait_for_rcs_connection: mock.Mock,
        mock_check_running_monitor: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device returns FFXWithMonitor when use_monitor_state is True."""
        prev_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("ffx", None)
        self.fd_fc_obj._config = {
            "transports": {
                "ffx": {
                    "use_monitor_state": True,
                }
            }
        }
        try:
            self.assertIsInstance(
                self.fd_fc_obj.ffx,
                ffx_with_monitor.FFXWithMonitor,
            )
            mock_check_running_monitor.assert_called_once()
            mock_wait_for_rcs_connection.assert_called_once()
        finally:
            self.fd_fc_obj.__dict__.pop("ffx", None)
            self.fd_fc_obj._config = prev_config

    def test_fuchsia_controller_transport(self) -> None:
        """Test case to make sure fuchsia_device supports fuchsia-controller
        transport."""
        self.assertIsInstance(
            self.fd_fc_obj.fuchsia_controller,
            fc_transport.FuchsiaController,
        )

    def test_serial_transport(self) -> None:
        """Test case to make sure fuchsia_device supports serial transport."""
        self.assertIsInstance(
            self.fd_fc_obj.serial,
            serial_transport.Serial,
        )

    def test_serial_transport_error(self) -> None:
        """Test case to make sure fuchsia_device raises error when we try to
        access "serial" transport without serial_socket."""

        device_info: custom_types.DeviceInfo = self.fd_fc_obj._device_info

        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )

        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError,
            "'serial_socket' arg need to be provided during the init to use Serial affordance",
        ):
            _: serial_transport.Serial = self.fd_fc_obj.serial

        self.fd_fc_obj._device_info = device_info

    # List all the tests related to affordances
    def test_session(self) -> None:
        """Test case to make sure fuchsia_device supports session
        affordance implemented using FFX"""
        self.assertIsInstance(self.fd_fc_obj.session, session.Session)

    def test_screenshot(self) -> None:
        """Test case to make sure fuchsia_device supports screenshot
        affordance implemented using FFX"""
        self.assertIsInstance(
            self.fd_fc_obj.screenshot,
            screenshot.Screenshot,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value="test.hardwarepowercontrol.Service",
        autospec=True,
    )
    def test_fake_battery(self, mock_ffx_run: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports fake_battery
        affordance implemented using FFX"""
        self.assertIsInstance(
            self.fd_fc_obj.fake_battery,
            fake_battery.FakeBattery,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_audio(self, mock_ffx_run: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports audio
        affordance implemented using Fuchsia controller"""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()

        mock_ffx_run.return_value = (
            '{"instances": [{"moniker": "core/audio_recording"}]}'
        )

        self.assertIsInstance(
            self.fd_fc_obj.virtual_audio,
            audio.VirtualAudio,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_audio_not_supported(self, mock_ffx_run: mock.Mock) -> None:
        """Test case to make sure fuchsia_device raises NotSupportedError
        when audio affordance is not supported"""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()

        mock_ffx_run.return_value = (
            '{"instances": [{"moniker": "core/some_other_component"}, '
            '{"test": "test_value"}]}'
        )

        with self.assertRaisesRegex(
            errors.NotSupportedError,
            "core/audio_recording is not available in device fuchsia-emulator",
        ):
            self.fd_fc_obj.virtual_audio  # pylint: disable=pointless-statement

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value='{"instances": [{"moniker": "core/starnix_runner/kernels:kernel"}]}',
        autospec=True,
    )
    def test_system_power_state_controller(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports
        system_power_state_controller affordance implemented using starnix"""
        self.assertIsInstance(
            self.fd_fc_obj.system_power_state_controller,
            system_power_state_controller_using_starnix.SystemPowerStateControllerUsingStarnix,
        )
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value='{"instances": [{"moniker": "core/starnix_runner/kernels:kernel"}]}',
        autospec=True,
    )
    def test_starnix(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports
        starnix affordance implemented using starnix"""
        self.assertIsInstance(self.fd_fc_obj.starnix, starnix.Starnix)
        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        rtc.Rtc,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_rtc(self, mock_rtc_fc_init: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports rtc affordance
        implemented using fuchsia-controller"""
        self.assertIsInstance(
            self.fd_fc_obj.rtc,
            rtc.Rtc,
        )
        mock_rtc_fc_init.assert_called_once_with(
            self.fd_fc_obj.rtc,
            fuchsia_controller=self.fd_fc_obj.fuchsia_controller,
            reboot_affordance=self.fd_fc_obj,
        )

    def test_tracing(self) -> None:
        """Test case to make sure fuchsia_device supports tracing affordance
        implemented using ffx by default."""
        self.assertIsInstance(
            self.fd_fc_obj.tracing,
            tracing_affordance.Tracing,
        )

    def test_trace_session_manager(self) -> None:
        """Tests the trace session manager affordance, without a session
        checker."""
        manager = self.fd_fc_obj.trace_session_manager
        self.assertIsInstance(manager, trace_session.TraceSessionManager)
        self.assertIs(self.fd_fc_obj.trace_session_manager, manager)
        self.assertIsNone(self.fd_fc_obj._trace_session_checker())

    @parameterized.expand(
        [
            param(
                label="when_config_is_none",
                config=None,
            ),
            param(
                label="when_tracing_config_is_missing",
                config={"affordances": {}},
            ),
            param(
                label="when_tracing_config_is_ffx",
                config={
                    "affordances": {
                        "tracing": {
                            "implementation": "ffx",
                        },
                    },
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_tracing_implementation_selection(
        self,
        label: str,  # pylint: disable=unused-argument
        config: dict[str, Any] | None,
    ) -> None:
        """Test FuchsiaDevice._get_tracing_affordance_implementation and .tracing."""
        original_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("tracing", None)
        try:
            self.fd_fc_obj._config = config
            self.assertEqual(
                self.fd_fc_obj._get_tracing_affordance_implementation(),
                tracing_types.Implementation.FFX,
            )
            self.assertIsInstance(
                self.fd_fc_obj.tracing, tracing_affordance.Tracing
            )
        finally:
            self.fd_fc_obj.__dict__.pop("tracing", None)
            self.fd_fc_obj._config = original_config

    @parameterized.expand(
        [
            param(
                label="when_tracing_config_is_fuchsia_controller",
                implementation="fuchsia-controller",
            ),
            param(
                label="when_tracing_config_is_invalid",
                implementation="invalid-impl",
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_tracing_invalid_config(
        self,
        label: str,  # pylint: disable=unused-argument
        implementation: str,
    ) -> None:
        """Test FuchsiaDevice._get_tracing_affordance_implementation raises ConfigError."""
        original_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("tracing", None)
        try:
            self.fd_fc_obj._config = {
                "affordances": {
                    "tracing": {
                        "implementation": implementation,
                    },
                },
            }
            with self.assertRaises(errors.ConfigError):
                self.fd_fc_obj._get_tracing_affordance_implementation()
            with self.assertRaises(errors.ConfigError):
                _ = self.fd_fc_obj.tracing
        finally:
            self.fd_fc_obj.__dict__.pop("tracing", None)
            self.fd_fc_obj._config = original_config

    def test_component(self) -> None:
        """Test case to make sure fuchsia_device supports component affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.component,
            component.Component,
        )

    @mock.patch.object(
        component.Component,
        "find_capability_monikers",
        return_value=("bootstrap/base-drivers:fake-battery",),
        autospec=True,
    )
    def test_battery(self, mock_find_capability_monikers: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports battery affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.battery,
            battery_affordance.Battery,
        )
        mock_find_capability_monikers.assert_called_once_with(
            self.fd_fc_obj.component,
            battery_affordance.BATTERY_SERVICE,
        )
        self.assertIs(
            self.fd_fc_obj.battery._get_charger(),
            self.fd_fc_obj.charger,
        )
        mock_find_capability_monikers.assert_any_call(
            self.fd_fc_obj.component,
            charger_affordance.CHARGER_SERVICE,
        )

    @mock.patch.object(
        component.Component,
        "find_capability_monikers",
        return_value=("core/battery_manager",),
        autospec=True,
    )
    def test_battery_manager(
        self, mock_find_capability_monikers: mock.Mock
    ) -> None:
        """Verifies that `fuchsia_device` exposes the `battery_manager` affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.battery_manager,
            battery_manager_affordance.BatteryManager,
        )
        mock_find_capability_monikers.assert_called_once_with(
            self.fd_fc_obj.component,
            battery_manager_affordance.GOVERNOR_DEBUG_PROTOCOL,
        )

    @mock.patch.object(
        component.Component,
        "find_capability_monikers",
        return_value=("bootstrap/boot-drivers:charger",),
        autospec=True,
    )
    def test_charger(self, mock_find_capability_monikers: mock.Mock) -> None:
        """Verifies that `fuchsia_device` exposes the `charger` affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.charger,
            charger_affordance.Charger,
        )
        mock_find_capability_monikers.assert_called_once_with(
            self.fd_fc_obj.component,
            charger_affordance.CHARGER_SERVICE,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=[
            json.dumps({"resolved": {"started": {"runtime": {}}}}),
            "-    12304 /boot/bin/loadgen\n",
        ],
        autospec=True,
    )
    def test_cpu_load(self, mock_ffx_run: mock.Mock) -> None:
        """Verifies that `fuchsia_device` exposes the `cpu_load` affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.cpu_load,
            cpu_load_affordance.CpuLoad,
        )
        self.assertEqual(mock_ffx_run.call_count, 2)

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    def test_hello_world(
        self,
        mock_ffx_check_connection: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports hello_world affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.hello_world,
            hello_world.HelloWorld,
        )
        mock_ffx_check_connection.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    def test_hello_fuchsia(
        self,
        mock_ffx_check_connection: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports hello_fuchsia affordance
        implemented using ffx by default."""
        self.assertIsInstance(
            self.fd_fc_obj.hello_fuchsia,
            hello_fuchsia_using_ffx.HelloFuchsiaUsingFfx,
        )
        mock_ffx_check_connection.assert_called_once()

    @parameterized.expand(
        [
            param(
                label="when_config_is_none",
                config=None,
                expected_impl=hello_fuchsia_types.Implementation.FFX,
                expected_cls=hello_fuchsia_using_ffx.HelloFuchsiaUsingFfx,
            ),
            param(
                label="when_hello_fuchsia_config_is_missing",
                config={"affordances": {}},
                expected_impl=hello_fuchsia_types.Implementation.FFX,
                expected_cls=hello_fuchsia_using_ffx.HelloFuchsiaUsingFfx,
            ),
            param(
                label="when_hello_fuchsia_config_is_fuchsia_controller",
                config={
                    "affordances": {
                        "hello_fuchsia": {
                            "implementation": "fuchsia-controller",
                        },
                    },
                },
                expected_impl=hello_fuchsia_types.Implementation.FUCHSIA_CONTROLLER,
                expected_cls=hello_fuchsia_using_fc.HelloFuchsiaUsingFc,
            ),
            param(
                label="when_hello_fuchsia_config_is_ffx",
                config={
                    "affordances": {
                        "hello_fuchsia": {
                            "implementation": "ffx",
                        },
                    },
                },
                expected_impl=hello_fuchsia_types.Implementation.FFX,
                expected_cls=hello_fuchsia_using_ffx.HelloFuchsiaUsingFfx,
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_hello_fuchsia_implementation_selection(
        self,
        label: str,  # pylint: disable=unused-argument
        config: dict[str, Any] | None,
        expected_impl: hello_fuchsia_types.Implementation,
        expected_cls: type[Any],
    ) -> None:
        """Test FuchsiaDevice._get_hello_fuchsia_affordance_implementation and .hello_fuchsia."""
        original_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("hello_fuchsia", None)
        try:
            self.fd_fc_obj._config = config
            self.assertEqual(
                self.fd_fc_obj._get_hello_fuchsia_affordance_implementation(),
                expected_impl,
            )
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
            ):
                self.assertIsInstance(
                    self.fd_fc_obj.hello_fuchsia, expected_cls
                )
        finally:
            self.fd_fc_obj.__dict__.pop("hello_fuchsia", None)
            self.fd_fc_obj._config = original_config

    def test_hello_fuchsia_invalid_config(self) -> None:
        """Test FuchsiaDevice._get_hello_fuchsia_affordance_implementation raises ConfigError."""
        original_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("hello_fuchsia", None)
        try:
            self.fd_fc_obj._config = {
                "affordances": {
                    "hello_fuchsia": {
                        "implementation": "invalid-impl",
                    },
                },
            }
            with self.assertRaises(errors.ConfigError):
                self.fd_fc_obj._get_hello_fuchsia_affordance_implementation()
            with self.assertRaises(errors.ConfigError):
                _ = self.fd_fc_obj.hello_fuchsia
        finally:
            self.fd_fc_obj.__dict__.pop("hello_fuchsia", None)
            self.fd_fc_obj._config = original_config

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_user_input(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports
        user_input affordance."""

        moniker = (
            user_input._INPUT_HELPER_COMPONENT
        )  # pylint: disable=protected-access
        mock_output = {"instances": [{"moniker": moniker}]}
        mock_ffx_run.return_value = json.dumps(mock_output)

        self.assertIsInstance(
            self.fd_fc_obj.user_input,
            user_input.UserInput,
        )

    @mock.patch.object(
        gap.Gap,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_bluetooth_gap_fc(self, bt_gap_fc_init: mock.Mock) -> None:
        """Test case to make sure fuchsia_device supports
        Fuchsia-Controller based bluetooth_gap affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.bluetooth_gap,
            gap.Gap,
        )
        bt_gap_fc_init.assert_called_once_with(
            self.fd_fc_obj.bluetooth_gap,
            device_name=self.fd_fc_obj._device_info.name,
            fuchsia_controller=self.fd_fc_obj.fuchsia_controller,
            reboot_affordance=self.fd_fc_obj,
        )

    @mock.patch.object(
        location.Location,
        "__init__",
        autospec=True,
        return_value=None,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value="".join(wlan_policy._REQUIRED_CAPABILITIES),
        autospec=True,
    )
    @mock.patch.object(
        wlan_policy.WlanPolicy,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_wlan_policy(
        self,
        wlan_policy_init: mock.Mock,
        # pylint: disable-next=unused-argument
        mock_ffx_run: mock.Mock,
        # pylint: disable-next=unused-argument
        location_init: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports Fuchsia-Controller based wlan_policy
        affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.wlan_policy,
            wlan_policy.WlanPolicy,
        )
        wlan_policy_init.assert_called_once_with(
            self.fd_fc_obj.wlan_policy,
            device_name=self.fd_fc_obj._device_info.name,
            ffx=self.fd_fc_obj.ffx,
            fuchsia_controller=self.fd_fc_obj.fuchsia_controller,
            reboot_affordance=self.fd_fc_obj,
            fuchsia_device_close=self.fd_fc_obj,
            location=self.fd_fc_obj.location,
            suspend_resume_affordance=self.fd_fc_obj,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    @mock.patch.object(
        wlan_core.WlanCore,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_wlan_core(
        self,
        wlan_core_init: mock.Mock,
        # pylint: disable-next=unused-argument
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports Fuchsia-Controller based wlan
        affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.wlan_core,
            wlan_core.WlanCore,
        )
        wlan_core_init.assert_called_once_with(
            self.fd_fc_obj.wlan_core,
            device_name=self.fd_fc_obj._device_info.name,
            ffx=self.fd_fc_obj.ffx,
            fuchsia_controller=self.fd_fc_obj.fuchsia_controller,
            reboot_affordance=self.fd_fc_obj,
            fuchsia_device_close=self.fd_fc_obj,
            suspend_resume_affordance=self.fd_fc_obj,
        )

    def test_usb(self) -> None:
        """Test case to make sure fuchsia_device supports usb affordance."""
        mock_power_hub = mock.MagicMock(
            spec=usb_power_hub_interface.UsbPowerHub
        )
        with mock.patch.object(
            usb_power_hub_interface.UsbPowerHub,
            "from_config",
            return_value=mock_power_hub,
        ) as mock_from_config:
            self.assertIsInstance(self.fd_fc_obj.usb, usb_affordance.USB)
            mock_from_config.assert_called_once_with(
                device_config=self.fd_fc_obj._config,
            )
            self.assertIs(self.fd_fc_obj.usb._ffx, self.fd_fc_obj.ffx)
            self.assertIs(
                self.fd_fc_obj.usb._fuchsia_controller,
                self.fd_fc_obj.fuchsia_controller,
            )
            self.assertIs(self.fd_fc_obj.usb._reboot_affordance, self.fd_fc_obj)
            self.assertIs(
                self.fd_fc_obj.usb._device_address_change, self.fd_fc_obj
            )
            self.assertIs(self.fd_fc_obj.usb._health_check, self.fd_fc_obj)
            self.assertIs(self.fd_fc_obj.usb._serial, self.fd_fc_obj.serial)
            self.assertIs(self.fd_fc_obj.usb.power_hub, mock_power_hub)

    def test_usb_without_serial_socket(self) -> None:
        """Test case for FuchsiaDevice.usb without serial_socket."""
        orig_device_info = self.fd_fc_obj._device_info
        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=_INPUT_ARGS["device_ip"],
            serial_socket=None,
        )
        try:
            self.assertIsInstance(self.fd_fc_obj.usb, usb_affordance.USB)
            self.assertIsNone(self.fd_fc_obj.usb._serial)
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._device_info = orig_device_info

    def test_usb_with_cable_breaker_config(self) -> None:
        """Test case for FuchsiaDevice.usb with use_cable_breaker enabled."""
        orig_config = self.fd_fc_obj._config
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": True,
                }
            }
        }
        try:
            with mock.patch.object(
                usb_power_hub_interface.UsbPowerHub,
                "from_config",
            ) as mock_from_config:
                power_hub = self.fd_fc_obj.usb.power_hub
            mock_from_config.assert_not_called()
            self.assertIsInstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            assert isinstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            self.assertIs(power_hub._serial, self.fd_fc_obj.serial)
            self.assertIs(power_hub._ffx, self.fd_fc_obj.ffx)
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config

    def test_usb_with_cable_breaker_config_false_uses_from_config(
        self,
    ) -> None:
        """Test case for FuchsiaDevice.usb when use_cable_breaker is False."""
        orig_config = self.fd_fc_obj._config
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": False,
                }
            }
        }
        mock_power_hub = mock.MagicMock(
            spec=usb_power_hub_interface.UsbPowerHub
        )
        try:
            with mock.patch.object(
                usb_power_hub_interface.UsbPowerHub,
                "from_config",
                return_value=mock_power_hub,
            ) as mock_from_config:
                power_hub = self.fd_fc_obj.usb.power_hub
            mock_from_config.assert_called_once_with(
                device_config=self.fd_fc_obj._config,
            )
            self.assertIs(power_hub, mock_power_hub)
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config

    def test_usb_with_cable_breaker_invalid_type_raises(self) -> None:
        """Test case for FuchsiaDevice.usb with non-bool use_cable_breaker."""
        orig_config = self.fd_fc_obj._config
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": "true",
                }
            }
        }
        try:
            with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
                _ = self.fd_fc_obj.usb
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config

    def test_usb_with_cable_breaker_without_serial_socket_missing_duration(
        self,
    ) -> None:
        """Test case for FuchsiaDevice.usb with use_cable_breaker, no serial, and no duration."""
        orig_config = self.fd_fc_obj._config
        orig_device_info = self.fd_fc_obj._device_info
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": True,
                }
            }
        }
        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=_INPUT_ARGS["device_ip"],
            serial_socket=None,
        )
        try:
            power_hub = self.fd_fc_obj.usb.power_hub
            self.assertIsInstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            assert isinstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            self.assertIsNone(power_hub._serial)
            self.assertIs(power_hub._ffx, self.fd_fc_obj.ffx)
            self.assertIsNone(power_hub._reconnect_duration_sec)
            with self.assertRaisesRegex(
                usb_power_hub_errors.UsbPowerHubError,
                "reconnect_duration_sec",
            ):
                power_hub.power_off()
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config
            self.fd_fc_obj._device_info = orig_device_info

    def test_usb_with_cable_breaker_without_serial_socket_uses_ffx(
        self,
    ) -> None:
        """Test case for FuchsiaDevice.usb falling back to FFX with reconnect_duration_sec."""
        orig_config = self.fd_fc_obj._config
        orig_device_info = self.fd_fc_obj._device_info
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": True,
                    "reconnect_duration_sec": 15,
                }
            }
        }
        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=_INPUT_ARGS["device_ip"],
            serial_socket=None,
        )
        try:
            with mock.patch.object(
                usb_power_hub_interface.UsbPowerHub,
                "from_config",
            ) as mock_from_config:
                power_hub = self.fd_fc_obj.usb.power_hub
            mock_from_config.assert_not_called()
            self.assertIsInstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            assert isinstance(
                power_hub,
                usb_power_hub_using_cable_breaker.UsbPowerHubUsingCableBreaker,
            )
            self.assertIsNone(power_hub._serial)
            self.assertIs(power_hub._ffx, self.fd_fc_obj.ffx)
            self.assertEqual(power_hub._reconnect_duration_sec, 15)
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config
            self.fd_fc_obj._device_info = orig_device_info

    @parameterized.expand(
        [
            ("string", "10"),
            ("bool", True),
            ("zero", 0),
            ("negative", -1),
        ]
    )
    def test_usb_with_cable_breaker_invalid_reconnect_duration_raises(
        self,
        unused_name: str,
        reconnect_duration_sec: object,
    ) -> None:
        """Test case for FuchsiaDevice.usb with invalid reconnect_duration_sec."""
        orig_config = self.fd_fc_obj._config
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": True,
                    "reconnect_duration_sec": reconnect_duration_sec,
                }
            }
        }
        try:
            with self.assertRaises(usb_power_hub_errors.UsbPowerHubError):
                _ = self.fd_fc_obj.usb
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config

    @mock.patch.object(
        thread.Thread,
        "__init__",
        autospec=True,
        return_value=None,
    )
    def test_thread(
        self,
        thread_fc_init: mock.Mock,
    ) -> None:
        """Test case to make sure fuchsia_device supports Fuchsia-Controller based thread
        affordance."""
        self.assertIsInstance(
            self.fd_fc_obj.thread,
            thread.Thread,
        )
        thread_fc_init.assert_called_once_with(
            self.fd_fc_obj.thread,
            device_name=self.fd_fc_obj._device_info.name,
            ffx=self.fd_fc_obj.ffx,
            fuchsia_controller=self.fd_fc_obj.fuchsia_controller,
            reboot_affordance=self.fd_fc_obj,
            fuchsia_device_close=self.fd_fc_obj,
        )

    # List all the tests related to static properties
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_board",
        return_value=_MOCK_ARGS["board"],
        autospec=True,
    )
    def test_board(self, mock_ffx_get_target_board: mock.Mock) -> None:
        """Testcase for FuchsiaDevice.board property"""
        self.assertEqual(self.fd_fc_obj.board, _MOCK_ARGS["board"])
        mock_ffx_get_target_board.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_product_info",
        return_value=f_hwinfo.ProductInfo(
            manufacturer="default-manufacturer",
            model="default-model",
            name="default-product-name",
        ),
        autospec=True,
    )
    async def test_manufacturer(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.manufacturer property"""
        self.assertEqual(
            await self.fd_fc_obj.manufacturer(), "default-manufacturer"
        )

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_product_info",
        return_value=f_hwinfo.ProductInfo(
            manufacturer="default-manufacturer",
            model="default-model",
            name="default-product-name",
        ),
        autospec=True,
    )
    async def test_model(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.model property"""
        self.assertEqual(await self.fd_fc_obj.model(), "default-model")

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_product",
        return_value=_MOCK_ARGS["product"],
        autospec=True,
    )
    def test_product(self, mock_ffx_get_target_product: mock.Mock) -> None:
        """Testcase for FuchsiaDevice.product property"""
        self.assertEqual(self.fd_fc_obj.product, _MOCK_ARGS["product"])
        mock_ffx_get_target_product.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_product_info",
        return_value=f_hwinfo.ProductInfo(
            manufacturer="default-manufacturer",
            model="default-model",
            name="default-product-name",
        ),
        autospec=True,
    )
    async def test_product_name(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.product_name property"""
        self.assertEqual(
            await self.fd_fc_obj.product_name(), "default-product-name"
        )

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_device_info_from_fidl",
        return_value=f_hwinfo.DeviceInfo(
            serial_number="default-serial-number",
        ),
        autospec=True,
    )
    async def test_serial_number(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.serial_number property"""
        self.assertEqual(
            await self.fd_fc_obj.serial_number(), "default-serial-number"
        )

    # List all the tests related to dynamic properties
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_build_info",
        return_value=f_buildinfo.BuildInfo(
            version="1.2.3",
        ),
        autospec=True,
    )
    async def test_firmware_version(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.firmware_version property"""
        self.assertEqual(await self.fd_fc_obj.firmware_version(), "1.2.3")

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_product_info",
        return_value=f_hwinfo.ProductInfo(),
        autospec=True,
    )
    async def test_product_info_missing_required_fields_raises(
        self, *unused_args: Any
    ) -> None:
        """Testcase for FuchsiaDevice product info methods when fields are None."""
        for call in (
            self.fd_fc_obj.manufacturer,
            self.fd_fc_obj.model,
            self.fd_fc_obj.product_name,
        ):
            with self.assertRaises(errors.FuchsiaDeviceError):
                await call()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_build_info",
        return_value=f_buildinfo.BuildInfo(),
        autospec=True,
    )
    async def test_firmware_version_missing_raises(
        self, *unused_args: Any
    ) -> None:
        """Testcase for FuchsiaDevice.firmware_version when version is None."""
        with self.assertRaises(errors.FuchsiaDeviceError):
            await self.fd_fc_obj.firmware_version()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_last_reboot_info",
        return_value={
            "reason": 9,
        },
        autospec=True,
    )
    async def test_last_reboot_reason(self, *unused_args: Any) -> None:
        """Testcase for FuchsiaDevice.last_reboot_reason property"""
        self.assertEqual(
            await self.fd_fc_obj.last_reboot_reason(), "USER_REQUEST"
        )

    # List all the tests related to affordances
    def test_fuchsia_device_is_reboot_capable(self) -> None:
        """Test case to make sure fuchsia device is reboot capable"""
        self.assertIsInstance(
            self.fd_fc_obj, affordances_capable.RebootCapableDevice
        )

    def test_fuchsia_device_is_suspend_resume_capable(self) -> None:
        """Test case to make sure fuchsia device is suspend resume capable"""
        self.assertIsInstance(
            self.fd_fc_obj, affordances_capable.SuspendResumeCapableDevice
        )

    def test_fuchsia_device_is_health_check_capable(self) -> None:
        """Test case to make sure fuchsia device is health check capable"""
        self.assertIsInstance(
            self.fd_fc_obj, affordances_capable.HealthCheckCapable
        )

    # List all the tests related to public methods
    @parameterized.expand(
        [
            (
                {
                    "label": "no_register_for_on_device_close",
                    "register_for_on_device_close": None,
                    "expected_exception": False,
                },
            ),
            (
                {
                    "label": "register_for_on_device_close_fn_returning_success",
                    "register_for_on_device_close": lambda: None,
                    "expected_exception": False,
                },
            ),
            (
                {
                    "label": "register_for_on_device_close_fn_returning_exception",
                    "register_for_on_device_close": _raise_error,
                    "expected_exception": True,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    async def test_close(
        self,
        parameterized_dict: dict[str, Any],
    ) -> None:
        """Testcase for FuchsiaDevice.close()"""
        # Reset the `_on_device_close_fns` variable at the beginning of the test
        self.fd_fc_obj._on_device_close_fns = []

        if parameterized_dict["register_for_on_device_close"]:
            self.fd_fc_obj.register_for_on_device_close(
                parameterized_dict["register_for_on_device_close"]
            )
        if parameterized_dict["expected_exception"]:
            with self.assertRaises(RuntimeError):
                await self.fd_fc_obj.close()
        else:
            await self.fd_fc_obj.close()

        # Reset the `_on_device_close_fns` variable at the end of the test
        self.fd_fc_obj._on_device_close_fns = []

    @parameterized.expand(
        [
            param(
                label="default",
                kwargs={},
                expected_timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
                expected_backstop=int(
                    affordances_capable.DEFAULT_HEALTH_CHECK_TIMEOUT_SECS
                    + fuchsia_device._HEALTH_CHECK_TIME_LIMIT_MARGIN_SECS
                ),
            ),
            param(
                label="large_capped_per_leg",
                kwargs={"timeout": 300.0},
                expected_timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
                expected_backstop=int(
                    300.0 + fuchsia_device._HEALTH_CHECK_TIME_LIMIT_MARGIN_SECS
                ),
            ),
            param(
                label="unbounded_none",
                kwargs={"timeout": None},
                expected_timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
                expected_backstop=None,
            ),
            param(
                label="unbounded_inf",
                kwargs={"timeout": float("inf")},
                expected_timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
                expected_backstop=None,
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        common,
        "time_limit",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_fc(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_time_limit: mock.Mock,
        *,
        label: str,  # pylint: disable=unused-argument
        kwargs: dict[str, Any],
        expected_timeout: float,
        expected_backstop: int | None,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() when transport is set to
        Fuchsia-Controller"""
        self.fd_fc_obj.health_check(**kwargs)
        if expected_backstop is not None:
            mock_time_limit.assert_called_once_with(
                timeout=expected_backstop,
                exception_message=f"Timeout occurred during the health check of '{self.fd_fc_obj.device_name}'",
            )
        else:
            mock_time_limit.assert_not_called()
        mock_ffx_check_connection.assert_called_once_with(
            self.fd_fc_obj.ffx,
            timeout=expected_timeout,
        )
        mock_fc_check_connection.assert_called_once_with(
            self.fd_fc_obj.fuchsia_controller,
            timeout=expected_timeout,
        )

    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_propagates_remaining_timeout(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify health_check() subtracts elapsed leg time from remaining budget."""
        now = 100.0
        mock_time.monotonic.side_effect = lambda: now

        def _slow_ffx(
            _self: ffx_impl.FfxImpl, timeout: float | None = None
        ) -> None:
            nonlocal now
            self.assertEqual(timeout, 20.0)
            now += 12.0

        mock_ffx_check_connection.side_effect = _slow_ffx

        self.fd_fc_obj.health_check(timeout=20.0)

        mock_ffx_check_connection.assert_called_once_with(
            self.fd_fc_obj.ffx, timeout=20.0
        )
        mock_fc_check_connection.assert_called_once_with(
            self.fd_fc_obj.fuchsia_controller, timeout=8.0
        )

    @mock.patch.object(usb_affordance.USB, "get_diagnostic_info", autospec=True)
    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(fuchsia_device, "time", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "__init__",
        return_value=None,
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_expires_before_fc_leg(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_fc_init: mock.Mock,
        mock_time: mock.Mock,
        mock_deadline_time: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Verify health_check() fails fast before fc leg without initializing uncached fc."""
        now = 100.0
        mock_time.monotonic.side_effect = lambda: now
        mock_deadline_time.monotonic.side_effect = lambda: now

        def _exhaust_budget(
            _self: ffx_impl.FfxImpl, timeout: float | None = None
        ) -> None:
            nonlocal now
            self.assertEqual(timeout, 10.0)
            now += 10.0

        mock_ffx_check_connection.side_effect = _exhaust_budget
        # Pre-cache `usb` so the post-failure `self.usb.get_diagnostic_info()`
        # diagnostic call does not lazily construct `self.fuchsia_controller`.
        _ = self.fd_fc_obj.usb
        orig_fc = self.fd_fc_obj.__dict__.pop("fuchsia_controller", None)
        try:
            with self.assertRaises(errors.HealthCheckError) as context:
                self.fd_fc_obj.health_check(timeout=10.0)

            self.assertIsInstance(
                context.exception.__cause__, errors.HoneydewTimeoutError
            )
            self.assertRegex(
                str(context.exception),
                r"\[leg=fc \| ffx=ok\(10\.0s\) fc=FAIL\(0\.0s\)\] "
                r"HoneydewTimeoutError: Health check timed out after 10\.0s before 'fc' leg",
            )
            mock_fc_init.assert_not_called()
            mock_fc_check_connection.assert_not_called()
            self.assertNotIn("fuchsia_controller", self.fd_fc_obj.__dict__)
            mock_get_diagnostic_info.assert_called_once_with(self.fd_fc_obj.usb)
        finally:
            if orig_fc is not None:
                self.fd_fc_obj.__dict__["fuchsia_controller"] = orig_fc

    @mock.patch.object(common, "time_limit", autospec=True)
    @mock.patch.object(usb_affordance.USB, "get_diagnostic_info", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_invalid_timeout_fails_fast(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
        mock_time_limit: mock.Mock,
    ) -> None:
        """Verify non-positive and NaN timeouts fail fast without running diagnostics."""
        with self.assertRaises(ValueError):
            self.fd_fc_obj.health_check(timeout=0)
        with self.assertRaises(ValueError):
            self.fd_fc_obj.health_check(timeout=float("nan"))
        mock_ffx_check_connection.assert_not_called()
        mock_get_diagnostic_info.assert_not_called()
        mock_time_limit.assert_not_called()

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    async def test_health_check_and_wait_with_unavailable_transports(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
    ) -> None:
        """Testcase for runtime transport availability in health_check and wait methods."""
        try:
            self.fd_fc_obj.ffx.set_available(False)
            self.fd_fc_obj.health_check()
            mock_ffx_check_connection.assert_not_called()
            mock_fc_check_connection.assert_called_once_with(
                self.fd_fc_obj.fuchsia_controller,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            self.assertIn(
                "ffx=skipped", self.fd_fc_obj._health_check_leg_statuses
            )

            with self.assertRaises(errors.NotEnabledError):
                self.fd_fc_obj.wait_for_offline()
            with self.assertRaises(errors.NotEnabledError):
                await self.fd_fc_obj.wait_for_online()

            mock_ffx_check_connection.reset_mock()
            mock_fc_check_connection.reset_mock()

            self.fd_fc_obj.ffx.set_available(True)
            self.fd_fc_obj.fuchsia_controller.set_available(False)
            self.fd_fc_obj.health_check()
            mock_ffx_check_connection.assert_called_once_with(
                self.fd_fc_obj.ffx,
                timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
            )
            mock_fc_check_connection.assert_not_called()
            self.assertIn(
                "fc=skipped", self.fd_fc_obj._health_check_leg_statuses
            )

            mock_ffx_check_connection.reset_mock()
            mock_fc_check_connection.reset_mock()

            self.fd_fc_obj.ffx.set_available(False)
            self.fd_fc_obj.health_check()
            mock_ffx_check_connection.assert_not_called()
            mock_fc_check_connection.assert_not_called()
            self.assertIn(
                "ffx=skipped", self.fd_fc_obj._health_check_leg_statuses
            )
            self.assertIn(
                "fc=skipped", self.fd_fc_obj._health_check_leg_statuses
            )

            mock_ffx_check_connection.reset_mock()
            mock_fc_check_connection.reset_mock()

            self.fd_fc_obj.ffx.set_available(True)
            self.fd_fc_obj.fuchsia_controller.set_available(True)
            self.fd_fc_obj.health_check()
            mock_ffx_check_connection.assert_called_once()
            mock_fc_check_connection.assert_called_once()
        finally:
            self.fd_fc_obj.ffx.set_available(True)
            self.fd_fc_obj.fuchsia_controller.set_available(True)

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "get_target_address",
        return_value=custom_types.UsbAddress(target_id=99),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    def test_resolve_device_address_skips_fc_reconnect_when_fc_unavailable(
        self,
        mock_fc_check_connection: mock.Mock,
        mock_fc_create_context: mock.Mock,
        mock_ffx_check_connection: mock.Mock,
        mock_get_target_address: mock.Mock,
    ) -> None:
        """Verifies resolve_device_address updates FC target without reconnecting when FC is unavailable."""
        _ = self.fd_fc_obj.ffx
        _ = self.fd_fc_obj.fuchsia_controller
        mock_fc_check_connection.reset_mock()
        mock_fc_create_context.reset_mock()
        mock_ffx_check_connection.reset_mock()
        try:
            self.fd_fc_obj.fuchsia_controller.set_available(False)
            self.fd_fc_obj.resolve_device_address()
            mock_get_target_address.assert_called_once_with(
                self.fd_fc_obj.ffx, refresh=True
            )
            self.assertEqual(
                self.fd_fc_obj.fuchsia_controller._target, "usb:cid:99"
            )
            mock_fc_create_context.assert_not_called()
            mock_fc_check_connection.assert_not_called()
            self.assertEqual(mock_ffx_check_connection.call_count, 2)
        finally:
            self.fd_fc_obj.fuchsia_controller.set_available(True)

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    async def test_on_device_boot_and_boot_id_when_fc_unavailable(
        self,
        mock_fc_check_connection: mock.Mock,
        mock_fc_create_context: mock.Mock,
        mock_ffx_check_connection: mock.Mock,
    ) -> None:
        """Verifies on_device_boot skips FC create_context and boot_id propagates NotEnabledError when FC is unavailable."""
        _ = self.fd_fc_obj.ffx
        _ = self.fd_fc_obj.fuchsia_controller
        mock_fc_check_connection.reset_mock()
        mock_fc_create_context.reset_mock()
        mock_ffx_check_connection.reset_mock()
        try:
            self.fd_fc_obj.fuchsia_controller.set_available(False)
            await self.fd_fc_obj.on_device_boot()
            mock_fc_create_context.assert_not_called()
            mock_fc_check_connection.assert_not_called()
            mock_ffx_check_connection.assert_called_once()

            with self.assertRaises(errors.NotEnabledError):
                await self.fd_fc_obj.boot_id()
        finally:
            self.fd_fc_obj.fuchsia_controller.set_available(True)

    @mock.patch.object(
        serial_transport.Serial,
        "send_and_recv",
        return_value="USB Policy: OK\n[usb-cli:DONE]",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        side_effect=ffx_errors.FfxConnectionError("ffx connection error"),
        autospec=True,
    )
    def test_health_check_exception(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_serial_send_and_recv: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() raising HealthCheckError"""
        with self.assertRaises(errors.HealthCheckError) as context:
            self.fd_fc_obj.health_check()

        err_msg = str(context.exception)
        self.assertTrue(
            err_msg.startswith(
                f"health check failed on '{self.fd_fc_obj.device_name}': "
            )
        )
        self.assertRegex(
            err_msg,
            r"\[leg=ffx \| ffx=FAIL\(\d+\.\ds\)\] FfxConnectionError: ffx connection error$",
        )
        mock_ffx_check_connection.assert_called_once_with(
            self.fd_fc_obj.ffx,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_fc_check_connection.assert_not_called()
        mock_serial_send_and_recv.assert_called_once_with(
            self.fd_fc_obj.serial,
            cmd="usb-cli health",
            stop_tokens=usb_affordance._USB_CLI_STOP_TOKENS,
            timeout_sec=usb_affordance._USB_CLI_HEALTH_TIMEOUT_SECS,
        )

    @mock.patch.object(
        serial_transport.Serial,
        "send_and_recv",
        return_value="USB Policy: OK\n[usb-cli:DONE]",
        autospec=True,
    )
    @mock.patch.object(
        common,
        "time_limit",
        side_effect=errors.HoneydewTimeoutError("health check timed out"),
        autospec=True,
    )
    def test_health_check_timeout_exception(
        self,
        mock_time_limit: mock.Mock,
        mock_serial_send_and_recv: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() collecting USB health on timeout"""
        with self.assertRaises(errors.HealthCheckError):
            self.fd_fc_obj.health_check()

        mock_time_limit.assert_called_once()
        mock_serial_send_and_recv.assert_called_once_with(
            self.fd_fc_obj.serial,
            cmd="usb-cli health",
            stop_tokens=usb_affordance._USB_CLI_STOP_TOKENS,
            timeout_sec=usb_affordance._USB_CLI_HEALTH_TIMEOUT_SECS,
        )

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        side_effect=errors.NotSupportedError("serial not supported"),
        autospec=True,
    )
    @mock.patch.object(
        common,
        "time_limit",
        side_effect=errors.HoneydewTimeoutError("health check timed out"),
        autospec=True,
    )
    def test_health_check_diagnostic_info_not_supported(
        self,
        mock_time_limit: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() ignoring NotSupportedError from get_diagnostic_info()."""
        with self.assertRaises(errors.HealthCheckError):
            self.fd_fc_obj.health_check()

        mock_time_limit.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.fd_fc_obj.usb)

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        side_effect=usb_errors.UsbError("serial failed"),
        autospec=True,
    )
    @mock.patch.object(
        common,
        "time_limit",
        side_effect=errors.HoneydewTimeoutError("health check timed out"),
        autospec=True,
    )
    def test_health_check_diagnostic_info_usb_error(
        self,
        mock_time_limit: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() logging UsbError from get_diagnostic_info()."""
        with self.assertRaises(errors.HealthCheckError):
            self.fd_fc_obj.health_check()

        mock_time_limit.assert_called_once()
        mock_get_diagnostic_info.assert_called_once_with(self.fd_fc_obj.usb)

    @mock.patch.object(
        common,
        "time_limit",
        side_effect=errors.HoneydewTimeoutError("health check timed out"),
        autospec=True,
    )
    def test_health_check_diagnostic_info_usb_power_hub_error(
        self,
        mock_time_limit: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() not letting UsbPowerHubError mask HealthCheckError."""
        orig_config = self.fd_fc_obj._config
        self.fd_fc_obj.__dict__.pop("usb", None)
        self.fd_fc_obj._config = {
            "auxiliary_devices": {
                "usb_power_hub": {
                    "use_cable_breaker": "not_a_bool",
                }
            }
        }
        try:
            with self.assertRaises(errors.HealthCheckError):
                self.fd_fc_obj.health_check()
        finally:
            self.fd_fc_obj.__dict__.pop("usb", None)
            self.fd_fc_obj._config = orig_config

        mock_time_limit.assert_called_once()

    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        side_effect=fc_errors.FuchsiaControllerConnectionError(
            "fc connection error"
        ),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    def test_health_check_fc_exception(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.health_check() raising HealthCheckError when FC leg fails."""
        with self.assertRaises(errors.HealthCheckError) as context:
            self.fd_fc_obj.health_check()

        err_msg = str(context.exception)
        self.assertTrue(
            err_msg.startswith(
                f"health check failed on '{self.fd_fc_obj.device_name}': "
            )
        )
        self.assertRegex(
            err_msg,
            r"\[leg=fc \| ffx=ok\(\d+\.\ds\) fc=FAIL\(\d+\.\ds\)\] FuchsiaControllerConnectionError: fc connection error$",
        )
        mock_ffx_check_connection.assert_called_once_with(
            self.fd_fc_obj.ffx,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )
        mock_fc_check_connection.assert_called_once_with(
            self.fd_fc_obj.fuchsia_controller,
            timeout=fuchsia_device._CHECK_CONNECTIONS_TIMEOUT_SECS,
        )

    @mock.patch.object(
        usb_affordance.USB,
        "get_diagnostic_info",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
        autospec=True,
    )
    def test_health_check_nested_preserves_outer_leg_state(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Testcase for nested FuchsiaDevice.health_check() preserving outer leg state."""
        nested_called = False

        def _fc_side_effect(*_args: Any, **_kwargs: Any) -> None:
            nonlocal nested_called
            if not nested_called:
                nested_called = True
                # Simulate a nested health_check() (e.g. from recovery) and
                # then fail the outer fc leg to verify outer leg attribution.
                self.fd_fc_obj.health_check()
                raise fc_errors.FuchsiaControllerConnectionError(
                    "fc connection error after nested health_check"
                )

        with mock.patch.object(
            fc_transport.FuchsiaController,
            "check_connection",
            side_effect=_fc_side_effect,
            autospec=True,
        ):
            with self.assertRaises(errors.HealthCheckError) as context:
                self.fd_fc_obj.health_check()

        self.assertRegex(
            str(context.exception),
            r"\[leg=fc \| ffx=ok\(\d+\.\ds\) fc=FAIL\(\d+\.\ds\)\] "
            r"FuchsiaControllerConnectionError: fc connection error after nested health_check$",
        )
        self.assertEqual(mock_ffx_check_connection.call_count, 2)
        mock_get_diagnostic_info.assert_called_once_with(self.fd_fc_obj.usb)

    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_nested_clamps_to_earlier_outer_deadline(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Verify nested health_check() cannot extend an active outer deadline."""
        now = 100.0
        mock_time.monotonic.side_effect = lambda: now
        nested_calls = 0

        def _fc_side_effect(*_args: Any, **_kwargs: Any) -> None:
            nonlocal now, nested_calls
            if nested_calls == 0:
                nested_calls += 1
                now += 40.0  # 10s left of outer 50s budget.
                # Default 160s and unbounded None must both clamp to outer 10s.
                self.fd_fc_obj.health_check()
                self.fd_fc_obj.health_check(timeout=None)
                # Shorter inner timeout (4s) stays 4s.
                self.fd_fc_obj.health_check(timeout=4.0)

        with mock.patch.object(
            fc_transport.FuchsiaController,
            "check_connection",
            side_effect=_fc_side_effect,
            autospec=True,
        ):
            self.fd_fc_obj.health_check(timeout=50.0)

        self.assertEqual(
            [
                c.kwargs["timeout"]
                for c in mock_ffx_check_connection.call_args_list
            ],
            [30.0, 10.0, 10.0, 4.0],
        )
        # Outer deadline state is restored to None after returning.
        self.assertIsNone(self.fd_fc_obj._health_check_deadline)
        self.assertIsNone(self.fd_fc_obj._health_check_total_timeout)

    @mock.patch.object(usb_affordance.USB, "get_diagnostic_info", autospec=True)
    @mock.patch("honeydew.utils.deadline.time", autospec=True)
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_nested_fails_immediately_when_outer_expired(
        self,
        mock_ffx_check_connection: mock.Mock,
        mock_time: mock.Mock,
        _mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Verify nested health_check() fails immediately if outer deadline expired."""
        now = 100.0
        mock_time.monotonic.side_effect = lambda: now

        def _fc_side_effect(*_args: Any, **_kwargs: Any) -> None:
            nonlocal now
            now += 25.0  # Past outer 20s budget.
            with self.assertRaisesRegex(
                errors.HealthCheckError,
                r"timed out after 20\.0s before 'ffx' leg",
            ):
                self.fd_fc_obj.health_check()

        with mock.patch.object(
            fc_transport.FuchsiaController,
            "check_connection",
            side_effect=_fc_side_effect,
            autospec=True,
        ):
            self.fd_fc_obj.health_check(timeout=20.0)

        mock_ffx_check_connection.assert_called_once_with(
            self.fd_fc_obj.ffx, timeout=20.0
        )
        self.assertIsNone(self.fd_fc_obj._health_check_deadline)

    @mock.patch.object(usb_affordance.USB, "get_diagnostic_info", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_clears_leg_state_after_failure(
        self,
        _mock_ffx_check_connection: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        _mock_get_diagnostic_info: mock.Mock,
    ) -> None:
        """Verify a failed top-level health_check() clears current_leg and does not poison subsequent calls."""
        mock_fc_check_connection.side_effect = (
            fc_errors.FuchsiaControllerConnectionError("fc failed")
        )
        with self.assertRaises(errors.HealthCheckError):
            self.fd_fc_obj.health_check()
        self.assertIsNone(self.fd_fc_obj._current_health_check_leg)
        self.assertIsNone(self.fd_fc_obj._health_check_deadline)

        mock_fc_check_connection.side_effect = None
        self.fd_fc_obj.health_check()
        self.assertIsNone(self.fd_fc_obj._current_health_check_leg)
        self.assertEqual(len(self.fd_fc_obj._health_check_leg_statuses), 2)
        self.assertTrue(
            self.fd_fc_obj._health_check_leg_statuses[0].startswith("ffx=ok(")
        )
        self.assertTrue(
            self.fd_fc_obj._health_check_leg_statuses[1].startswith("fc=ok(")
        )

    @mock.patch.object(common, "time_limit", autospec=True)
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "check_connection",
        autospec=True,
    )
    @mock.patch.object(ffx_impl.FfxImpl, "check_connection", autospec=True)
    def test_health_check_off_main_thread_skips_time_limit_and_isolates_state(
        self,
        mock_ffx_check_connection: mock.Mock,
        _mock_fc_check_connection: mock.Mock,
        mock_time_limit: mock.Mock,
    ) -> None:
        """Verify off-main-thread health_check() skips SIGALRM and isolates per-thread state."""
        main_in_ffx = threading.Event()
        worker_done = threading.Event()
        worker_errors: list[BaseException] = []
        worker_ffx_timeouts: list[float | None] = []

        def _ffx_side_effect(
            _self: ffx_impl.FfxImpl, timeout: float | None = None
        ) -> None:
            if threading.current_thread() is threading.main_thread():
                main_in_ffx.set()
                self.assertTrue(worker_done.wait(timeout=5.0))
            else:
                worker_ffx_timeouts.append(timeout)

        mock_ffx_check_connection.side_effect = _ffx_side_effect

        def _run_worker() -> None:
            try:
                self.assertTrue(main_in_ffx.wait(timeout=5.0))
                self.fd_fc_obj.health_check(timeout=12.0)
            except BaseException as err:  # pylint: disable=broad-except
                worker_errors.append(err)
            finally:
                worker_done.set()

        worker = threading.Thread(target=_run_worker)
        worker.start()
        try:
            self.fd_fc_obj.health_check(timeout=50.0)
        finally:
            worker.join(timeout=5.0)

        self.assertEqual(worker_errors, [])
        self.assertEqual(len(worker_ffx_timeouts), 1)
        self.assertIsNotNone(worker_ffx_timeouts[0])
        assert worker_ffx_timeouts[0] is not None
        self.assertAlmostEqual(worker_ffx_timeouts[0], 12.0, delta=1.0)
        # Only the main-thread call sets common.time_limit().
        mock_time_limit.assert_called_once()
        self.assertIsNone(self.fd_fc_obj._health_check_deadline)

    @parameterized.expand(
        [
            param(
                label="without_selectors_and_monikers",
                selectors=None,
                monikers=None,
                expected_cmd=[
                    "--machine",
                    "json",
                    "inspect",
                    "show",
                ],
            ),
            param(
                label="with_one_selector",
                selectors=["selector1"],
                monikers=None,
                expected_cmd=[
                    "--machine",
                    "json",
                    "inspect",
                    "show",
                    "selector1",
                ],
            ),
            param(
                label="with_two_selectors",
                selectors=["selector1", "selector2"],
                monikers=None,
                expected_cmd=[
                    "--machine",
                    "json",
                    "inspect",
                    "show",
                    "selector1",
                    "selector2",
                ],
            ),
            param(
                label="with_one_moniker",
                selectors=None,
                monikers=["core/coll:bar"],
                expected_cmd=[
                    "--machine",
                    "json",
                    "inspect",
                    "show",
                    r"core/coll\:bar",
                ],
            ),
            param(
                label="with_one_selector_and_one_moniker",
                selectors=["selector1"],
                monikers=["core/coll:bar"],
                expected_cmd=[
                    "--machine",
                    "json",
                    "inspect",
                    "show",
                    "selector1",
                    r"core/coll\:bar",
                ],
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_get_inspect_data(
        self,
        mock_ffx_run: mock.Mock,
        label: str,  # pylint: disable=unused-argument
        selectors: list[str],
        monikers: list[str],
        expected_cmd: list[str],
    ) -> None:
        """Test case for get_inspect_data()"""
        mock_ffx_run.return_value = _MOCK_ARGS["INSPECT_DATA_JSON_TEXT"]

        inspect_data_collection: fuchsia_inspect.InspectDataCollection = (
            self.fd_fc_obj.get_inspect_data(
                selectors=selectors,
                monikers=monikers,
            )
        )

        self.assertIsInstance(
            inspect_data_collection, fuchsia_inspect.InspectDataCollection
        )
        for inspect_data in inspect_data_collection.data:
            self.assertIsInstance(inspect_data, fuchsia_inspect.InspectData)

        mock_ffx_run.assert_called_with(
            mock.ANY,
            cmd=expected_cmd,
            timeout=None,
            log_output=False,
        )

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_get_inspect_data_with_timeout(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case for get_inspect_data() forwarding an explicit timeout."""
        # Callers need explicit timeouts to reach ffx.run so hung inspect
        # queries fail instead of inheriting the default unbounded wait.
        mock_ffx_run.return_value = _MOCK_ARGS["INSPECT_DATA_JSON_TEXT"]

        self.fd_fc_obj.get_inspect_data(
            selectors=["selector1"],
            timeout=15.0,
        )

        mock_ffx_run.assert_called_once_with(
            mock.ANY,
            cmd=["--machine", "json", "inspect", "show", "selector1"],
            timeout=15.0,
            log_output=False,
        )

    @parameterized.expand(
        [
            param(
                label="with_FfxCommandError",
                side_effect=ffx_errors.FfxCommandError("error"),
                expected_error=errors.InspectError,
            ),
            param(
                label="with_DeviceNotConnectedError",
                side_effect=errors.DeviceNotConnectedError("error"),
                expected_error=errors.InspectError,
            ),
            param(
                label="with_someother_error",
                side_effect=ffx_errors.FfxTimeoutError("error"),
                expected_error=ffx_errors.FfxTimeoutError,
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_get_inspect_data_exception_when_ffx_run_fails(
        self,
        mock_ffx_run: mock.Mock,
        label: str,  # pylint: disable=unused-argument,
        side_effect: type[errors.HoneydewError],
        expected_error: type[errors.HoneydewError],
    ) -> None:
        """Test case for get_inspect_data() raising InspectError failure."""
        mock_ffx_run.side_effect = side_effect

        with self.assertRaises(expected_error):
            self.fd_fc_obj.get_inspect_data()

        mock_ffx_run.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        autospec=True,
    )
    def test_get_inspect_data_exception_when_inspect_data_parsing_fails(
        self,
        mock_ffx_run: mock.Mock,
    ) -> None:
        """Test case for get_inspect_data() raising InspectError failure."""
        mock_ffx_run.return_value = _MOCK_ARGS["INSPECT_DATA_BAD_VERSION"]

        with self.assertRaises(errors.InspectError):
            self.fd_fc_obj.get_inspect_data()

        mock_ffx_run.assert_called_once()

    @parameterized.expand(
        [
            (
                {
                    "label": "info_level",
                    "log_level": custom_types.LEVEL.INFO,
                    "log_message": "info message",
                },
            ),
            (
                {
                    "label": "warning_level",
                    "log_level": custom_types.LEVEL.WARNING,
                    "log_message": "warning message",
                },
            ),
            (
                {
                    "label": "error_level",
                    "log_level": custom_types.LEVEL.ERROR,
                    "log_message": "error message",
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_send_log_command",
        autospec=True,
    )
    async def test_log_message_to_device(
        self,
        parameterized_dict: dict[str, Any],
        mock_send_log_command: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.log_message_to_device()"""
        await self.fd_fc_obj.log_message_to_device(
            level=parameterized_dict["log_level"],
            message=parameterized_dict["log_message"],
        )

        mock_send_log_command.assert_called_with(
            self.fd_fc_obj,
            tag="lacewing",
            message=mock.ANY,
            level=parameterized_dict["log_level"],
        )

    @parameterized.expand(
        [
            (
                {
                    "label": "no_register_for_on_device_boot",
                    "register_for_on_device_boot": None,
                    "expected_exception": False,
                },
            ),
            (
                {
                    "label": "register_for_on_device_boot_fn_returning_success",
                    "register_for_on_device_boot": lambda: None,
                    "expected_exception": False,
                },
            ),
            (
                {
                    "label": "register_for_on_device_boot_fn_returning_exception",
                    "register_for_on_device_boot": _raise_error,
                    "expected_exception": True,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_on_device_boot_fc(
        self,
        parameterized_dict: dict[str, Any],
        mock_fc_create_context: mock.Mock,
        mock_health_check: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.on_device_boot() when transport is set to
        Fuchsia-Controller"""
        # Reset the `_on_device_boot_fns` variable at the beginning of the test
        self.fd_fc_obj._on_device_boot_fns = []

        if parameterized_dict["register_for_on_device_boot"]:
            self.fd_fc_obj.register_for_on_device_boot(
                parameterized_dict["register_for_on_device_boot"]
            )
        if parameterized_dict["expected_exception"]:
            with self.assertRaises(RuntimeError):
                await self.fd_fc_obj.on_device_boot()
        else:
            await self.fd_fc_obj.on_device_boot()

        # Reset the `_on_device_boot_fns` variable at the end of the test
        self.fd_fc_obj._on_device_boot_fns = []

        mock_fc_create_context.assert_called_once()
        mock_health_check.assert_called_once()

    def test_set_power_switch(self) -> None:
        """Testcase for FuchsiaDevice.set_power_switch()"""
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)
        self.fd_fc_obj.set_power_switch(power_switch=power_switch)
        self.assertEqual(self.fd_fc_obj.power_switch, power_switch)

    async def test_power_cycle_not_supported_error(self) -> None:
        """Testcase for FuchsiaDevice.power_cycle() raising NotSupportedError."""
        self.fd_fc_obj._power_switch = None
        with self.assertRaises(errors.NotSupportedError):
            await self.fd_fc_obj.power_cycle()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "notify_intentional_disconnect",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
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
        fuchsia_device.FuchsiaDevice,
        "log_message_to_device",
        autospec=True,
    )
    async def test_power_cycle(
        self,
        mock_log_message_to_device: mock.Mock,
        mock_wait_for_offline: mock.Mock,
        mock_wait_for_online: mock.Mock,
        mock_on_device_boot: mock.Mock,
        mock_ffx_notify_intentional_disconnect: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.power_cycle()"""
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)
        self.fd_fc_obj.set_power_switch(power_switch=power_switch)
        await self.fd_fc_obj.power_cycle()

        self.assertEqual(mock_log_message_to_device.call_count, 2)
        power_switch.power_off.assert_called_with()
        power_switch.power_on.assert_called_with()
        mock_ffx_notify_intentional_disconnect.assert_called()
        mock_wait_for_offline.assert_called()
        mock_wait_for_online.assert_called()
        mock_on_device_boot.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "notify_intentional_disconnect",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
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
        fuchsia_device.FuchsiaDevice,
        "log_message_to_device",
        autospec=True,
    )
    async def test_power_cycle_ignores_log_message_failure(
        self,
        mock_log_message_to_device: mock.Mock,
        mock_wait_for_offline: mock.Mock,
        mock_wait_for_online: mock.Mock,
        mock_on_device_boot: mock.Mock,
        mock_ffx_notify_intentional_disconnect: mock.Mock,
    ) -> None:
        """Test power_cycle() still power cycles the device when logging the
        message to the device fails."""
        mock_log_message_to_device.side_effect = [
            ZxStatus(ZxStatus.ZX_ERR_PEER_CLOSED),
            None,
        ]
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)
        self.fd_fc_obj.set_power_switch(power_switch=power_switch)
        await self.fd_fc_obj.power_cycle()

        power_switch.power_off.assert_called_with()
        power_switch.power_on.assert_called_with()
        mock_ffx_notify_intentional_disconnect.assert_called()
        mock_wait_for_offline.assert_called()
        mock_wait_for_online.assert_called()
        mock_on_device_boot.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "log_message_to_device",
        autospec=True,
        side_effect=signals.TestAbortAll("abort"),
    )
    async def test_power_cycle_propagates_unexpected_exceptions(
        self,
        mock_log_message_to_device: mock.Mock,
    ) -> None:
        """Test power_cycle() propagates unexpected exceptions (e.g. Mobly
        signals) raised while logging the message to the device."""
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)
        self.fd_fc_obj.set_power_switch(power_switch=power_switch)

        with self.assertRaises(signals.TestAbortAll):
            await self.fd_fc_obj.power_cycle()

        mock_log_message_to_device.assert_called_once()
        power_switch.power_off.assert_not_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "notify_intentional_disconnect",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "on_device_boot",
        autospec=True,
    )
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
        fuchsia_device.FuchsiaDevice,
        "_send_reboot_command",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "log_message_to_device",
        autospec=True,
    )
    async def test_reboot(
        self,
        mock_log_message_to_device: mock.Mock,
        mock_send_reboot_command: mock.Mock,
        mock_wait_for_offline: mock.Mock,
        mock_wait_for_online: mock.Mock,
        mock_on_device_boot: mock.Mock,
        mock_ffx_notify_intentional_disconnect: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.reboot()"""
        await self.fd_fc_obj.reboot()

        self.assertEqual(mock_log_message_to_device.call_count, 2)
        mock_ffx_notify_intentional_disconnect.assert_called()
        mock_send_reboot_command.assert_called()
        mock_wait_for_offline.assert_called()
        mock_wait_for_online.assert_called()
        mock_on_device_boot.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "boot_id",
        autospec=True,
        return_value="1",
    )
    async def test_suspend_error(
        self,
        unused_mock_boot_id: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.suspend() raising NotSupportedError."""
        self.fd_fc_obj.usb._power_hub = None
        with self.assertRaises(errors.NotSupportedError):
            await self.fd_fc_obj.suspend()

    @mock.patch.object(
        usb_affordance.USB,
        "disconnect",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "boot_id",
        autospec=True,
        return_value="1",
    )
    async def test_suspend(
        self,
        mock_boot_id: mock.Mock,
        mock_usb_disconnect: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.suspend()"""
        mock_usb_power_hub = mock.MagicMock(
            spec=usb_power_hub_interface.UsbPowerHub
        )
        self.fd_fc_obj.usb.set_power_hub(power_hub=mock_usb_power_hub)
        await self.fd_fc_obj.suspend()

        mock_boot_id.assert_called()
        mock_usb_disconnect.assert_called_once_with(self.fd_fc_obj.usb)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "boot_id",
        autospec=True,
        side_effect=["1", "1"],
    )
    @mock.patch.object(
        usb_affordance.USB,
        "connect",
        autospec=True,
    )
    async def test_resume(
        self,
        mock_usb_connect: mock.Mock,
        mock_boot_id: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.resume()"""
        mock_usb_power_hub = mock.MagicMock(
            spec=usb_power_hub_interface.UsbPowerHub
        )
        self.fd_fc_obj.usb.set_power_hub(power_hub=mock_usb_power_hub)
        self.fd_fc_obj._pre_suspend_boot_id = "1"
        await self.fd_fc_obj.resume()

        mock_usb_connect.assert_called_once_with(self.fd_fc_obj.usb)
        mock_boot_id.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "boot_id",
        autospec=True,
        return_value="2",
    )
    @mock.patch.object(
        usb_affordance.USB,
        "connect",
        autospec=True,
    )
    async def test_resume_error(
        self,
        unused_mock_usb_connect: mock.Mock,
        unused_mock_boot_id: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.resume() raising FuchsiaDeviceError."""
        mock_usb_power_hub = mock.MagicMock(
            spec=usb_power_hub_interface.UsbPowerHub
        )
        self.fd_fc_obj.usb.set_power_hub(power_hub=mock_usb_power_hub)
        self.fd_fc_obj._pre_suspend_boot_id = "1"
        with self.assertRaises(errors.FuchsiaDeviceError):
            await self.fd_fc_obj.resume()

    def test_register_for_on_device_boot(self) -> None:
        """Testcase for FuchsiaDevice.register_for_on_device_boot()"""
        self.fd_fc_obj.register_for_on_device_boot(fn=lambda: None)

    async def test_register_for_on_device_close(self) -> None:
        """Testcase for FuchsiaDevice.register_for_on_device_close()"""
        self.fd_fc_obj.register_for_on_device_boot(fn=lambda: None)
        await self.fd_fc_obj.close()

    @parameterized.expand(
        [
            (
                {
                    "label": "no_snapshot_file_arg",
                    "directory": "/tmp",
                    "optional_params": {},
                },
            ),
            (
                {
                    "label": "snapshot_file_arg",
                    "directory": "/tmp",
                    "optional_params": {
                        "snapshot_file": "snapshot.zip",
                    },
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "_send_snapshot_command",
        return_value=_BASE64_ENCODED_BYTES,
        autospec=True,
    )
    @mock.patch.object(os, "makedirs", autospec=True)
    async def test_snapshot(
        self,
        parameterized_dict: dict[str, Any],
        mock_makedirs: mock.Mock,
        mock_send_snapshot_command: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.snapshot()"""
        directory: str = parameterized_dict["directory"]
        optional_params: dict[str, Any] = parameterized_dict["optional_params"]

        with mock.patch("builtins.open", mock.mock_open()) as mocked_file:
            snapshot_file_path: str = await self.fd_fc_obj.snapshot(
                directory=directory, **optional_params
            )

        if "snapshot_file" in optional_params:
            self.assertEqual(
                snapshot_file_path,
                f"{directory}/{optional_params['snapshot_file']}",
            )
        else:
            self.assertRegex(
                snapshot_file_path,
                f"{directory}/Snapshot_{self.fd_fc_obj.device_name}_.*.zip",
            )

        mocked_file.assert_called()
        mocked_file().write.assert_called()
        mock_makedirs.assert_called()
        mock_send_snapshot_command.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        autospec=True,
    )
    def test_wait_for_offline_success(
        self, mock_ffx_wait_for_rcs_disconnection: mock.Mock
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_offline() success case"""
        self.fd_fc_obj.wait_for_offline()

        mock_ffx_wait_for_rcs_disconnection.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_disconnection",
        side_effect=ffx_errors.FfxCommandError("error"),
        autospec=True,
    )
    def test_wait_for_offline_fail(
        self, mock_ffx_wait_for_rcs_disconnection: mock.Mock
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_offline() failure case"""
        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError, "failed to go offline"
        ):
            self.fd_fc_obj.wait_for_offline()

        mock_ffx_wait_for_rcs_disconnection.assert_called()

    @parameterized.expand(
        [
            (
                {
                    "label": "ip_in_infra",
                    "address": _TARGET_SSH_ADDRESS,
                    "is_infra": True,
                    "expected": True,
                },
            ),
            (
                {
                    "label": "ip_local",
                    "address": _TARGET_SSH_ADDRESS,
                    "is_infra": False,
                    "expected": False,
                },
            ),
            (
                {
                    "label": "usb_in_infra",
                    "address": custom_types.UsbAddress(target_id=42),
                    "is_infra": True,
                    "expected": False,
                },
            ),
            (
                {
                    "label": "none_in_infra",
                    "address": None,
                    "is_infra": True,
                    "expected": False,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(common, "is_infra", autospec=True)
    def test_is_static_address(
        self,
        parameterized_dict: dict[str, Any],
        mock_is_infra: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.is_static_address property."""
        mock_is_infra.return_value = parameterized_dict["is_infra"]
        orig_device_info = self.fd_fc_obj._device_info
        try:
            self.fd_fc_obj._device_info = custom_types.DeviceInfo(
                name=_INPUT_ARGS["device_name"],
                serial_number=None,
                address=parameterized_dict["address"],
                serial_socket=None,
            )
            self.assertEqual(
                self.fd_fc_obj.is_static_address,
                parameterized_dict["expected"],
            )
        finally:
            self.fd_fc_obj._device_info = orig_device_info

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_success_with_ip(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() success case when the
        IP address is specified."""
        await self.fd_fc_obj.wait_for_online()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_with(
            mock.ANY, include_target_name=False
        )
        mock_resolve_device_address.assert_not_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_success_no_ip(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() success case when the
        IP address is not specified."""
        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=None,
            serial_socket=None,
        )
        await self.fd_fc_obj.wait_for_online()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_with(
            mock.ANY, include_target_name=True
        )
        mock_resolve_device_address.assert_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        side_effect=(
            errors.FuchsiaDeviceError("Failed to resolve address"),
            None,
        ),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_retries_transient_resolve_address_failure(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() retrying when resolve_device_address fails transiently on USB."""
        orig_device_info = self.fd_fc_obj._device_info
        try:
            self.fd_fc_obj._device_info = dataclasses.replace(
                orig_device_info,
                address=custom_types.UsbAddress(target_id=42),
            )
            await self.fd_fc_obj.wait_for_online()
        finally:
            self.fd_fc_obj._device_info = orig_device_info

        mock_is_static_address.assert_called_once()
        self.assertEqual(mock_ffx_wait_for_rcs_connection.call_count, 2)
        self.assertEqual(mock_resolve_device_address.call_count, 2)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        side_effect=errors.FuchsiaDeviceError("Failed to resolve address"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_raises_after_max_resolve_address_attempts(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() raising after exhausting resolve_device_address retries on USB."""
        orig_device_info = self.fd_fc_obj._device_info
        try:
            self.fd_fc_obj._device_info = dataclasses.replace(
                orig_device_info,
                address=custom_types.UsbAddress(target_id=42),
            )
            with self.assertRaisesRegex(
                errors.FuchsiaDeviceError, "failed to go online"
            ):
                await self.fd_fc_obj.wait_for_online()
        finally:
            self.fd_fc_obj._device_info = orig_device_info

        mock_is_static_address.assert_called_once()
        self.assertEqual(
            mock_ffx_wait_for_rcs_connection.call_count,
            fuchsia_device._RESOLVE_DEVICE_ADDRESS_MAX_ATTEMPTS,
        )
        self.assertEqual(
            mock_resolve_device_address.call_count,
            fuchsia_device._RESOLVE_DEVICE_ADDRESS_MAX_ATTEMPTS,
        )

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        side_effect=errors.FuchsiaDeviceError("Failed to resolve address"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_does_not_retry_non_usb_resolve_address_failure(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() not retrying resolve_device_address failures on non-USB targets."""
        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError, "failed to go online"
        ):
            await self.fd_fc_obj.wait_for_online()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once_with(
            mock.ANY, include_target_name=True
        )
        mock_resolve_device_address.assert_called_once()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        side_effect=errors.HealthCheckError("Health check failed"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_does_not_retry_health_check_error(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() not retrying HealthCheckError on USB targets."""
        orig_device_info = self.fd_fc_obj._device_info
        try:
            self.fd_fc_obj._device_info = dataclasses.replace(
                orig_device_info,
                address=custom_types.UsbAddress(target_id=42),
            )
            with self.assertRaises(errors.HealthCheckError):
                await self.fd_fc_obj.wait_for_online()
        finally:
            self.fd_fc_obj._device_info = orig_device_info

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once_with(
            mock.ANY, include_target_name=True
        )
        mock_resolve_device_address.assert_called_once()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        side_effect=ffx_errors.FfxCommandError("error"),
        autospec=True,
    )
    async def test_wait_for_online_fail(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.wait_for_online() failure case"""
        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError, "failed to go online"
        ):
            await self.fd_fc_obj.wait_for_online()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_with(
            mock.ANY, include_target_name=False
        )

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    async def test_wait_for_online_does_not_block_event_loop(
        self,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Verifies wait_for_online() does not block the asyncio event loop."""
        started = threading.Event()
        release = threading.Event()

        def _blocking_wait(*args: Any, **kwargs: Any) -> None:
            started.set()
            release.wait(timeout=5.0)

        with mock.patch.object(
            ffx_impl.FfxImpl,
            "wait_for_rcs_connection",
            side_effect=_blocking_wait,
            autospec=True,
        ) as mock_ffx_wait_for_rcs_connection:
            task = asyncio.create_task(self.fd_fc_obj.wait_for_online())
            try:
                deadline = time.monotonic() + 5.0
                while not started.is_set():
                    self.assertLess(time.monotonic(), deadline)
                    await asyncio.sleep(0.005)
                with self.assertRaises(asyncio.TimeoutError):
                    await asyncio.wait_for(asyncio.shield(task), timeout=0.01)
                self.assertFalse(task.done())
            finally:
                release.set()
                await task

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once()

    @mock.patch(
        "honeydew.fuchsia_device.fuchsia_device.time.monotonic",
        autospec=True,
        side_effect=[100.0, 102.5],
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_passes_timeout(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_is_static_address: mock.Mock,
        mock_monotonic: mock.Mock,
    ) -> None:
        """Verifies wait_for_online() forwards finite timeout to FFX."""
        await self.fd_fc_obj.wait_for_online(timeout=30.0)

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once_with(
            mock.ANY, include_target_name=False, timeout=27.5
        )
        self.assertEqual(mock_monotonic.call_count, 2)

    @mock.patch(
        "honeydew.fuchsia_device.fuchsia_device.time.monotonic",
        autospec=True,
        side_effect=[100.0, 101.0, 112.0],
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        side_effect=errors.FuchsiaDeviceError("Failed to resolve address"),
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_non_static_address_passes_timeout(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
        mock_monotonic: mock.Mock,
    ) -> None:
        """Verifies non-static wait_for_online() passes timeout and expires."""
        orig_device_info = self.fd_fc_obj._device_info
        try:
            self.fd_fc_obj._device_info = dataclasses.replace(
                orig_device_info,
                address=custom_types.UsbAddress(target_id=42),
            )
            with self.assertRaisesRegex(
                errors.FuchsiaDeviceError, "Timed out after 10.0 seconds"
            ):
                await self.fd_fc_obj.wait_for_online(timeout=10.0)
        finally:
            self.fd_fc_obj._device_info = orig_device_info

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once_with(
            mock.ANY, include_target_name=True, timeout=9.0
        )
        mock_resolve_device_address.assert_called_once()
        self.assertEqual(mock_monotonic.call_count, 3)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_timeout_expired(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Verifies wait_for_online() raises immediately when expired."""
        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError, "Timed out after 0.0 seconds"
        ):
            await self.fd_fc_obj.wait_for_online(timeout=0.0)

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_not_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        side_effect=ffx_errors.FfxTimeoutError("timed out"),
        autospec=True,
    )
    async def test_wait_for_online_wraps_ffx_timeout_error(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Verifies FfxTimeoutError is wrapped in FuchsiaDeviceError."""
        with self.assertRaises(errors.FuchsiaDeviceError) as ctx:
            await self.fd_fc_obj.wait_for_online(timeout=10.0)

        self.assertIsInstance(
            ctx.exception.__cause__, ffx_errors.FfxTimeoutError
        )
        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    async def test_wait_for_online_cancellation(
        self,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Verifies cancelling wait_for_online() raises CancelledError."""
        started = threading.Event()
        release = threading.Event()

        def _blocking_wait(*args: Any, **kwargs: Any) -> None:
            started.set()
            release.wait(timeout=5.0)

        with mock.patch.object(
            ffx_impl.FfxImpl,
            "wait_for_rcs_connection",
            side_effect=_blocking_wait,
            autospec=True,
        ) as mock_ffx_wait_for_rcs_connection:
            task = asyncio.create_task(self.fd_fc_obj.wait_for_online())
            try:
                deadline = time.monotonic() + 5.0
                while not started.is_set():
                    self.assertLess(time.monotonic(), deadline)
                    await asyncio.sleep(0.005)
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task
            finally:
                release.set()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=True,
    )
    async def test_wait_for_online_asyncio_wait_for_timeout(
        self,
        mock_is_static_address: mock.Mock,
    ) -> None:
        """Verifies asyncio.wait_for() times out promptly on wait_for_online."""
        started = threading.Event()
        release = threading.Event()

        def _blocking_wait(*args: Any, **kwargs: Any) -> None:
            started.set()
            release.wait(timeout=5.0)

        with mock.patch.object(
            ffx_impl.FfxImpl,
            "wait_for_rcs_connection",
            side_effect=_blocking_wait,
            autospec=True,
        ) as mock_ffx_wait_for_rcs_connection:
            try:
                wait_task = asyncio.create_task(
                    asyncio.wait_for(
                        self.fd_fc_obj.wait_for_online(), timeout=0.01
                    )
                )
                deadline = time.monotonic() + 5.0
                while not started.is_set():
                    self.assertLess(time.monotonic(), deadline)
                    await asyncio.sleep(0.005)
                with self.assertRaises(asyncio.TimeoutError):
                    await wait_task
            finally:
                release.set()

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once()

    @mock.patch.object(
        fuchsia_device.time,
        "monotonic",
        autospec=True,
        side_effect=[100.0, 101.0, 110.0],
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "is_static_address",
        new_callable=mock.PropertyMock,
        return_value=False,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "resolve_device_address",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "wait_for_rcs_connection",
        autospec=True,
    )
    async def test_wait_for_online_expires_after_resolve_device_address(
        self,
        mock_ffx_wait_for_rcs_connection: mock.Mock,
        mock_resolve_device_address: mock.Mock,
        mock_is_static_address: mock.Mock,
        mock_monotonic: mock.Mock,
    ) -> None:
        """Verifies deadline expiry after resolve_device_address succeeds."""
        with self.assertRaisesRegex(
            errors.FuchsiaDeviceError, "Timed out after 10.0 seconds"
        ):
            await self.fd_fc_obj.wait_for_online(timeout=10.0)

        mock_is_static_address.assert_called_once()
        mock_ffx_wait_for_rcs_connection.assert_called_once_with(
            mock.ANY, include_target_name=True, timeout=9.0
        )
        mock_resolve_device_address.assert_called_once()
        self.assertEqual(mock_monotonic.call_count, 3)

    # List all the tests related to private properties
    @mock.patch.object(
        f_buildinfo.ProviderClient,
        "get_build_info",
        new_callable=mock.AsyncMock,
        return_value=f_buildinfo.ProviderGetBuildInfoResponse(
            build_info=_MOCK_BUILD_INFO
        ),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_build_info(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_buildinfo_provider: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._build_info property"""
        # pylint: disable=protected-access
        self.assertEqual(await self.fd_fc_obj._build_info(), _MOCK_BUILD_INFO)

        mock_fc_connect_device_proxy.assert_called_once()
        mock_buildinfo_provider.assert_called()

    @mock.patch.object(
        f_buildinfo.ProviderClient,
        "get_build_info",
        new_callable=mock.AsyncMock,
        return_value=f_buildinfo.ProviderGetBuildInfoResponse(
            build_info=_MOCK_BUILD_INFO
        ),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_build_info_error(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_buildinfo_provider: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._build_info property when the get_info
        FIDL call raises an error.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        mock_buildinfo_provider.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            # pylint: disable=protected-access
            await self.fd_fc_obj._build_info()

        mock_fc_connect_device_proxy.assert_called_once()

    @mock.patch.object(
        f_hwinfo.DeviceClient,
        "get_info",
        new_callable=mock.AsyncMock,
        return_value=f_hwinfo.DeviceGetInfoResponse(info=_MOCK_DEVICE_INFO),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_device_info_from_fidl(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_hwinfo_device: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._device_info property"""
        # pylint: disable=protected-access
        self.assertEqual(
            await self.fd_fc_obj._device_info_from_fidl(),
            _MOCK_DEVICE_INFO,
        )

        mock_fc_connect_device_proxy.assert_called_once()
        mock_hwinfo_device.assert_called()

    @mock.patch.object(
        f_hwinfo.DeviceClient,
        "get_info",
        new_callable=mock.AsyncMock,
        return_value=f_hwinfo.DeviceGetInfoResponse(info=_MOCK_DEVICE_INFO),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_device_info_from_fidl_error(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_hwinfo_device: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._device_info property when the get_info
        FIDL call raises an error.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        mock_hwinfo_device.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            # pylint: disable=protected-access
            await self.fd_fc_obj._device_info_from_fidl()

        mock_fc_connect_device_proxy.assert_called_once()

    @mock.patch.object(
        f_hwinfo.ProductClient,
        "get_info",
        new_callable=mock.AsyncMock,
        return_value=f_hwinfo.ProductGetInfoResponse(info=_MOCK_PRODUCT_INFO),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_product_info(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_hwinfo_product: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._product_info property"""
        # pylint: disable=protected-access
        self.assertEqual(
            await self.fd_fc_obj._product_info(),
            _MOCK_PRODUCT_INFO,
        )

        mock_fc_connect_device_proxy.assert_called_once()
        mock_hwinfo_product.assert_called()

    @mock.patch.object(
        f_hwinfo.ProductClient,
        "get_info",
        new_callable=mock.AsyncMock,
        return_value=f_hwinfo.ProductGetInfoResponse(info=_MOCK_PRODUCT_INFO),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_product_info_error(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_hwinfo_product: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._product_info property when the get_info
        FIDL call raises an error.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        mock_hwinfo_product.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            # pylint: disable=protected-access
            await self.fd_fc_obj._product_info()

        mock_fc_connect_device_proxy.assert_called_once()

    # List all the tests related to private methods
    @parameterized.expand(
        [
            (
                {
                    "label": "info_level",
                    "log_level": custom_types.LEVEL.INFO,
                    "log_message": "info message",
                },
            ),
            (
                {
                    "label": "warning_level",
                    "log_level": custom_types.LEVEL.WARNING,
                    "log_message": "warning message",
                },
            ),
            (
                {
                    "label": "error_level",
                    "log_level": custom_types.LEVEL.ERROR,
                    "log_message": "error message",
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fd_remotecontrol.RemoteControlClient,
        "log_message",
        new_callable=mock.AsyncMock,
    )
    async def test_send_log_command(
        self,
        parameterized_dict: dict[str, Any],
        mock_rcs_log_message: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._send_log_command()"""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()
        # pylint: disable=protected-access
        await self.fd_fc_obj._send_log_command(
            tag="test",
            level=parameterized_dict["log_level"],
            message=parameterized_dict["log_message"],
        )

        mock_rcs_log_message.assert_called()

    @mock.patch.object(
        fd_remotecontrol.RemoteControlClient,
        "log_message",
        new_callable=mock.AsyncMock,
    )
    async def test_send_log_command_error(
        self, mock_rcs_log_message: mock.Mock
    ) -> None:
        """Testcase for FuchsiaDevice._send_log_command() when the log FIDL call
        raises an error.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()

        mock_rcs_log_message.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            # pylint: disable=protected-access
            await self.fd_fc_obj._send_log_command(
                tag="test", level=custom_types.LEVEL.ERROR, message="test"
            )

    @mock.patch.object(
        fhp_statecontrol.AdminClient,
        "shutdown",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_send_reboot_command(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_admin_shutdown: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._send_reboot_command()"""
        # pylint: disable=protected-access
        await self.fd_fc_obj._send_reboot_command()

        mock_fc_connect_device_proxy.assert_called()
        mock_admin_shutdown.assert_called()

    @mock.patch.object(
        fhp_statecontrol.AdminClient,
        "shutdown",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_send_reboot_command_error(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_admin_shutdown: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._send_reboot_command() when the reboot
        FIDL call raises a non-FC_ERR_FDOMAIN error.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        mock_admin_shutdown.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_INVALID_ARGS
        )
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            # pylint: disable=protected-access
            await self.fd_fc_obj._send_reboot_command()

        mock_fc_connect_device_proxy.assert_called()
        mock_admin_shutdown.assert_called()

    @mock.patch.object(
        fhp_statecontrol.AdminClient,
        "shutdown",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    async def test_send_reboot_command_error_is_peer_closed(
        self,
        mock_fc_connect_device_proxy: mock.Mock,
        mock_admin_shutdown: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice._send_reboot_command() when the reboot
        FIDL call raises a FC_ERR_FDOMAIN error.  This error should not
        result in `FuchsiaControllerError` being raised."""
        mock_admin_shutdown.side_effect = FcTransportStatus(
            FcTransportStatus.FC_ERR_FDOMAIN
        )
        # pylint: disable=protected-access
        await self.fd_fc_obj._send_reboot_command()

        mock_fc_connect_device_proxy.assert_called()
        mock_admin_shutdown.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        f_io.FileClient,
        "get_attributes",
        new_callable=mock.AsyncMock,
        return_value=_file_attr_resp(ZxStatus(ZxStatus.ZX_OK), 15),
    )
    @mock.patch.object(
        f_io.FileClient,
        "read",
        new_callable=mock.AsyncMock,
        side_effect=[
            # Read 15 bytes over multiple responses.
            _file_read_result([0] * 5),
            _file_read_result([0] * 5),
            _file_read_result([0] * 5),
            # Send empty response to signal read completion.
            _file_read_result([]),
        ],
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command()"""
        # pylint: disable=protected-access
        data = await self.fd_fc_obj._send_snapshot_command()
        self.assertEqual(len(data), 15)

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
        # Raise arbitrary failure.
        side_effect=FcTransportStatus(FcTransportStatus.FC_ERR_INVALID_ARGS),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command_get_snapshot_error(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command() when the
        get_snapshot FIDL call raises an exception.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        # pylint: disable=protected-access
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            await self.fd_fc_obj._send_snapshot_command()

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        f_io.FileClient,
        "get_attributes",
        new_callable=mock.AsyncMock,
        # Raise arbitrary failure.
        side_effect=ZxStatus(ZxStatus.ZX_ERR_INVALID_ARGS),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command_get_attributes_error(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command() when the get_attributes
        FIDL call raises an exception.
        FC_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        # pylint: disable=protected-access
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            await self.fd_fc_obj._send_snapshot_command()

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        f_io.FileClient,
        "get_attributes",
        new_callable=mock.AsyncMock,
        return_value=_file_attr_resp(ZxStatus(ZxStatus.ZX_ERR_INVALID_ARGS), 0),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command_get_attributes_status_not_ok(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command() when the get_attributes
        FIDL call returns a non-OK status code.
        ZX_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        # pylint: disable=protected-access
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            await self.fd_fc_obj._send_snapshot_command()

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        f_io.FileClient,
        "get_attributes",
        new_callable=mock.AsyncMock,
        return_value=_file_attr_resp(ZxStatus(ZxStatus.ZX_OK), 15),
    )
    @mock.patch.object(
        f_io.FileClient,
        "read",
        new_callable=mock.AsyncMock,
        side_effect=ZxStatus(ZxStatus.ZX_ERR_INVALID_ARGS),
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command_read_error(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command() when the read
        FIDL call raises an exception.
        ZX_ERR_INVALID_ARGS was chosen arbitrarily for this purpose."""
        # pylint: disable=protected-access
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            await self.fd_fc_obj._send_snapshot_command()

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        f_feedback.DataProviderClient,
        "get_snapshot",
        new_callable=mock.AsyncMock,
    )
    @mock.patch.object(
        f_io.FileClient,
        "get_attributes",
        new_callable=mock.AsyncMock,
        # File reports size of 15 bytes.
        return_value=_file_attr_resp(ZxStatus(ZxStatus.ZX_OK), 15),
    )
    @mock.patch.object(
        f_io.FileClient,
        "read",
        new_callable=mock.AsyncMock,
        # Only 5 bytes are read.
        side_effect=[
            _file_read_result([0] * 5),
            _file_read_result([]),
        ],
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "connect_device_proxy",
        autospec=True,
    )
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        fc_transport.FuchsiaController,
        "create_context",
        autospec=True,
    )
    async def test_send_snapshot_command_size_mismatch(
        self,
        unused_mock_fc_create_context: mock.Mock,
        unused_mock_health_check: mock.Mock,
        mock_fc_connect_device_proxy: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Testcase for FuchsiaDevice._send_snapshot_command() when the number
        of bytes read from channel doesn't match the file's content size."""
        # pylint: disable=protected-access
        with self.assertRaises(fc_errors.FuchsiaControllerError):
            await self.fd_fc_obj._send_snapshot_command()

        mock_fc_connect_device_proxy.assert_called()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value='{"instances": [{"moniker": "core/starnix_runner/kernels:kernel"}]}',
        autospec=True,
    )
    def test_is_starnix_device(self, mock_ffx: mock.Mock) -> None:
        """Testcase for FuchsiaDevice.is_starnix_device()"""
        self.assertTrue(self.fd_fc_obj.is_starnix_device())

        mock_ffx.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value='{"instances": []}',
        autospec=True,
    )
    def test_is_starnix_device_unsupported_error(
        self, mock_ffx: mock.Mock
    ) -> None:
        """Testcase for FuchsiaDevice.is_starnix_device()"""
        self.assertFalse(self.fd_fc_obj.is_starnix_device())

        mock_ffx.assert_called_once()

    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=ffx_errors.FfxCommandError("error"),
        autospec=True,
    )
    def test_is_starnix_device_error(self, mock_ffx: mock.Mock) -> None:
        """Testcase for FuchsiaDevice.is_starnix_device()"""
        with self.assertRaises(errors.FuchsiaDeviceError):
            self.fd_fc_obj.is_starnix_device()

        mock_ffx.assert_called_once()

    def test_register_for_on_device_address_change(self) -> None:
        """Testcase for FuchsiaDevice.register_for_on_device_address_change()"""
        self.fd_fc_obj.register_for_on_device_address_change(fn=lambda x: None)

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value=_MOCK_ARGS["ffx_target_ssh_address_output"],
        autospec=True,
    )
    def test_resolve_device_address(
        self,
        mock_ffx_run: mock.Mock,
        mock_fuchsia_device_health_check: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.resolve_device_address()"""
        with mock.patch.object(self.fd_fc_obj, "_on_device_address_change_fns"):
            self.fd_fc_obj.resolve_device_address()
        mock_ffx_run.assert_called_once_with(
            self.fd_fc_obj.ffx,
            cmd=ffx_impl._FFX_CMDS["TARGET_ADDRESS"]
            + [self.fd_fc_obj.device_name],
            include_target=False,
            log_status_on_failure=False,
            timeout=ffx.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
        )
        mock_fuchsia_device_health_check.assert_called_once()

    # Verifies FuchsiaDevice.resolve_device_address() re-resolves target address for USB-connected devices.
    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "check_connection",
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
        "run",
        return_value=json.dumps(
            [
                {
                    "nodename": "fuchsia-emulator",
                    "rcs_state": "Y",
                    "serial": "<unknown>",
                    "target_type": "core.arm64",
                    "target_state": "Product",
                    "addresses": [{"type": "Usb", "cid": 13}],
                    "is_default": False,
                    "is_manual": False,
                }
            ]
        ),
        autospec=True,
    )
    def test_resolve_device_address_usb(
        self,
        mock_ffx_run: mock.Mock,
        mock_fc_create_context: mock.Mock,
        mock_fc_check_connection: mock.Mock,
        mock_ffx_check_connection: mock.Mock,
        mock_fuchsia_device_health_check: mock.Mock,
    ) -> None:
        """Testcase for FuchsiaDevice.resolve_device_address() with USB target."""
        self.fd_fc_obj._device_info = custom_types.DeviceInfo(
            name=_INPUT_ARGS["device_name"],
            serial_number=None,
            address=custom_types.UsbAddress(target_id=3),
            serial_socket=_INPUT_ARGS["device_serial_socket"],
        )
        assert isinstance(self.fd_fc_obj.ffx, ffx_impl.FfxImpl)
        self.fd_fc_obj.ffx._target_addr = custom_types.UsbAddress(target_id=3)
        self.fd_fc_obj.resolve_device_address()
        mock_ffx_run.assert_called_once_with(
            self.fd_fc_obj.ffx,
            cmd=ffx_impl._FFX_CMDS["TARGET_ADDRESS"]
            + [self.fd_fc_obj.device_name],
            include_target=False,
            log_status_on_failure=False,
            timeout=ffx.DEFAULT_TARGET_ADDRESS_TIMEOUT_SECS,
        )
        self.assertEqual(
            self.fd_fc_obj.ffx._target_addr,
            custom_types.UsbAddress(target_id=13),
        )
        self.assertEqual(
            self.fd_fc_obj._device_info.address,
            custom_types.UsbAddress(target_id=13),
        )
        mock_ffx_check_connection.assert_called_once()
        mock_fc_create_context.assert_called_once()
        mock_fc_check_connection.assert_called_once()
        mock_fuchsia_device_health_check.assert_called_once()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        return_value="not a json",
        autospec=True,
    )
    def test_resolve_device_address_raises_on_malformed_output(
        self,
        mock_ffx_run: mock.Mock,
        mock_fuchsia_device_health_check: mock.Mock,
    ) -> None:
        """Test resolve_device_address() wraps errors parsing malformed ffx output"""
        with self.assertRaises(errors.FuchsiaDeviceError):
            self.fd_fc_obj.resolve_device_address()

        mock_ffx_run.assert_called_once()
        mock_fuchsia_device_health_check.assert_not_called()

    @mock.patch.object(
        fuchsia_device.FuchsiaDevice,
        "health_check",
        autospec=True,
    )
    @mock.patch.object(
        ffx_impl.FfxImpl,
        "run",
        side_effect=signals.TestAbortAll("abort"),
        autospec=True,
    )
    def test_resolve_device_address_propagates_unexpected_exceptions(
        self,
        mock_ffx_run: mock.Mock,
        mock_fuchsia_device_health_check: mock.Mock,
    ) -> None:
        """Test resolve_device_address() propagates unexpected exceptions as-is."""
        with self.assertRaises(signals.TestAbortAll):
            self.fd_fc_obj.resolve_device_address()

        mock_ffx_run.assert_called_once()
        mock_fuchsia_device_health_check.assert_not_called()

    @mock.patch.object(
        fd_remotecontrol.RemoteControlClient,
        "identify_host",
        new_callable=mock.AsyncMock,
        side_effect=ZxStatus(ZxStatus.ZX_ERR_PEER_CLOSED),
    )
    async def test_boot_id_raises_on_fidl_error(
        self, mock_rcs_identify_host: mock.Mock
    ) -> None:
        """Test boot_id() wraps FIDL errors in FuchsiaDeviceError."""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()

        with self.assertRaises(errors.FuchsiaDeviceError):
            await self.fd_fc_obj.boot_id()

        mock_rcs_identify_host.assert_called_once()

    @mock.patch.object(
        fd_remotecontrol.RemoteControlClient,
        "identify_host",
        new_callable=mock.AsyncMock,
        side_effect=signals.TestAbortAll("abort"),
    )
    async def test_boot_id_propagates_unexpected_exceptions(
        self, mock_rcs_identify_host: mock.Mock
    ) -> None:
        """Test boot_id() propagates unexpected exceptions as-is."""
        self.fd_fc_obj.fuchsia_controller.ctx = mock.Mock()

        with self.assertRaises(signals.TestAbortAll):
            await self.fd_fc_obj.boot_id()

        mock_rcs_identify_host.assert_called_once()


if __name__ == "__main__":
    unittest.main()
