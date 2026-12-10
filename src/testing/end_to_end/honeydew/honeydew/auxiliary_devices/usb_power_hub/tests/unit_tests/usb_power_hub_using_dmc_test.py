# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for usb_power_hub_using_dmc.py."""

import os
import unittest
from collections.abc import Callable, Mapping
from typing import Any
from unittest import mock

from honeydew import errors
from honeydew.auxiliary_devices.usb_power_hub import (
    usb_power_hub,
    usb_power_hub_using_dmc,
)
from honeydew.utils import host_shell
from parameterized import param, parameterized

_MOCK_OS_ENVIRON: dict[str, str] = {"DMC_PATH": "/tmp/foo/bar"}


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom name function method."""
    test_func_name: str = testcase_func.__name__

    params_dict: dict[str, Any] = param_arg.args[0]
    test_label: str = parameterized.to_safe_name(params_dict["label"])

    return f"{test_func_name}_with_{test_label}"


class UsbPowerHubUsingDmcTests(unittest.TestCase):
    """Unit tests for usb_power_hub_using_dmc.py."""

    def setUp(self) -> None:
        super().setUp()

        with mock.patch.dict(os.environ, _MOCK_OS_ENVIRON, clear=True):
            self.usb_power_hub_using_dmc_obj: (
                usb_power_hub_using_dmc.UsbPowerHubUsingDmc
            ) = usb_power_hub_using_dmc.UsbPowerHubUsingDmc(
                device_name="fx-emu"
            )

    def test_instantiate_usb_power_hub_using_dmc_when_dmc_path_not_set(
        self,
    ) -> None:
        """Test case to make sure creating UsbPowerHubUsingDmc when DMC_PATH not set
        will result in a failure."""
        with self.assertRaisesRegex(
            errors.NotSupportedError,
            "environmental variable is not set",
        ):
            usb_power_hub_using_dmc.UsbPowerHubUsingDmc(device_name="fx-emu")

    def test_usb_power_hub_using_dmc_is_a_usb_power(self) -> None:
        """Test case to make sure UsbPowerHubUsingDmc is UsbPower."""
        self.assertIsInstance(
            self.usb_power_hub_using_dmc_obj, usb_power_hub.UsbPowerHub
        )

    @mock.patch.object(
        usb_power_hub_using_dmc.UsbPowerHubUsingDmc,
        "_run",
        autospec=True,
    )
    def test_power_off(
        self, mock_usb_power_hub_using_dmc_run: mock.Mock
    ) -> None:
        """Test case for UsbPowerHubUsingDmc.power_off()."""
        self.usb_power_hub_using_dmc_obj.power_off()
        mock_usb_power_hub_using_dmc_run.assert_called_once()

    @mock.patch.object(
        usb_power_hub_using_dmc.UsbPowerHubUsingDmc,
        "_run",
        autospec=True,
    )
    def test_power_on(
        self, mock_usb_power_hub_using_dmc_run: mock.Mock
    ) -> None:
        """Test case for UsbPowerHubUsingDmc.power_on()."""
        self.usb_power_hub_using_dmc_obj.power_on()
        mock_usb_power_hub_using_dmc_run.assert_called_once()

    @parameterized.expand(
        (
            (
                {
                    "label": "debug",
                    "role": usb_power_hub.UsbRole.DEBUG,
                    "expected_arg": "debug1",
                },
            ),
            (
                {
                    "label": "open",
                    "role": usb_power_hub.UsbRole.OPEN,
                    "expected_arg": "open",
                },
            ),
            (
                {
                    "label": "host",
                    "role": usb_power_hub.UsbRole.HOST,
                    "expected_arg": "host-rd",
                },
            ),
            (
                {
                    "label": "vbusless_sink",
                    "role": usb_power_hub.UsbRole.VBUSLESS_SINK,
                    "expected_arg": "vbusless-rp",
                },
            ),
            (
                {
                    "label": "sink",
                    "role": usb_power_hub.UsbRole.SINK,
                    "expected_arg": "sink-rp3a",
                },
            ),
        ),
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_set_usb_role(
        self,
        parameterized_dict: Mapping[str, Any],
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for UsbPowerHubUsingDmc.set_usb_role()."""
        self.usb_power_hub_using_dmc_obj.set_usb_role(
            role=parameterized_dict["role"]
        )
        mock_host_shell_run.assert_called_once_with(
            cmd=[
                "/tmp/foo/bar",
                "set-usb-role",
                "-nodename",
                "fx-emu",
                "-role",
                parameterized_dict["expected_arg"],
            ]
        )

    @parameterized.expand(
        (
            (
                {
                    "label": "unsupported_hub",
                    "error_msg": (
                        "Command failed, stderr = Failed to invoke SetUsbRole: "
                        "rpc error: code = Unknown desc = failed to set USB "
                        "role: USB role control is not supported"
                    ),
                },
            ),
            (
                {
                    "label": "unsupported_role",
                    "error_msg": (
                        "Command failed, stderr = Failed to invoke SetUsbRole: "
                        "rpc error: code = Unknown desc = unsupported USB role"
                    ),
                },
            ),
            (
                {
                    "label": "rpc_unimplemented",
                    "error_msg": (
                        "Command failed, stderr = Failed to invoke SetUsbRole: "
                        "rpc error: code = Unimplemented desc = unknown method"
                    ),
                },
            ),
            (
                {
                    "label": "unknown_subcommand",
                    "error_msg": (
                        "Command failed, stderr = dm-client: "
                        "unknown command `set-usb-role`"
                    ),
                },
            ),
        ),
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_set_usb_role_maps_unsupported_error_to_not_supported(
        self,
        parameterized_dict: Mapping[str, Any],
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Verifies unsupported-role DMC failures raise NotSupportedError."""
        cause = errors.HostCmdError(parameterized_dict["error_msg"])
        mock_host_shell_run.side_effect = cause
        with self.assertRaises(errors.NotSupportedError) as ctx:
            self.usb_power_hub_using_dmc_obj.set_usb_role(
                role=usb_power_hub.UsbRole.HOST
            )
        self.assertIs(ctx.exception.__cause__, cause)
        mock_host_shell_run.assert_called_once()

    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_set_usb_role_wraps_host_cmd_error(
        self, mock_host_shell_run: mock.Mock
    ) -> None:
        """Test case verifying set_usb_role() wraps HostCmdError into UsbPowerHubError."""
        cause = errors.HostCmdError("dmc failed")
        mock_host_shell_run.side_effect = cause
        with self.assertRaises(usb_power_hub.UsbPowerHubError) as ctx:
            self.usb_power_hub_using_dmc_obj.set_usb_role(
                role=usb_power_hub.UsbRole.HOST
            )
        self.assertIs(ctx.exception.__cause__, cause)
        mock_host_shell_run.assert_called_once()

    def test_base_usb_power_hub_set_usb_role_raises_not_supported(
        self,
    ) -> None:
        """Test case verifying UsbPowerHub.set_usb_role() defaults to NotSupportedError."""

        class _PowerOnlyHub(usb_power_hub.UsbPowerHub):
            def power_off(self) -> None:
                pass

            def power_on(self) -> None:
                pass

        hub = _PowerOnlyHub()
        with self.assertRaisesRegex(
            errors.NotSupportedError, "_PowerOnlyHub does not support"
        ):
            hub.set_usb_role(usb_power_hub.UsbRole.HOST)

    @mock.patch.object(
        host_shell,
        "run",
        autospec=True,
    )
    def test_run(self, mock_host_shell_run: mock.Mock) -> None:
        """Test case for UsbPowerHubUsingDmc._run() success case."""
        self.usb_power_hub_using_dmc_obj._run(  # pylint: disable=protected-access
            command=["ls"]
        )
        mock_host_shell_run.assert_called_once()

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("error"),
        autospec=True,
    )
    def test_run_error(self, mock_host_shell_run: mock.Mock) -> None:
        """Test case for UsbPowerHubUsingDmc._run() failure case."""
        with self.assertRaises(usb_power_hub.UsbPowerHubError):
            self.usb_power_hub_using_dmc_obj._run(  # pylint: disable=protected-access
                command=["ls"]
            )
        mock_host_shell_run.assert_called_once()

    def test_from_config_with_auxiliary_devices_config(self) -> None:
        """Test case for UsbPowerHub.from_config() with auxiliary_devices config."""
        with mock.patch.dict(os.environ, _MOCK_OS_ENVIRON, clear=True):
            hub = usb_power_hub.UsbPowerHub.from_config(
                device_config={
                    "auxiliary_devices": {
                        "usb_power_hub": {
                            "hardware": {"device_name": "fx-emu"},
                            "implementation": {
                                "module": "honeydew.auxiliary_devices.usb_power_hub.usb_power_hub_using_dmc",
                                "class": "UsbPowerHubUsingDmc",
                            },
                        },
                    },
                },
            )
        self.assertIsInstance(hub, usb_power_hub_using_dmc.UsbPowerHubUsingDmc)

    def test_from_config_without_config_returns_none_even_when_dmc_path_set(
        self,
    ) -> None:
        """Test case verifying UsbPowerHub.from_config() is strictly config-driven."""
        with mock.patch.dict(os.environ, _MOCK_OS_ENVIRON, clear=True):
            hub = usb_power_hub.UsbPowerHub.from_config(device_config={})
        self.assertIsNone(hub)

    def test_from_config_with_none(self) -> None:
        """Test case for UsbPowerHub.from_config() when no config is provided."""
        with mock.patch.dict(os.environ, {}, clear=True):
            hub = usb_power_hub.UsbPowerHub.from_config(device_config=None)
        self.assertIsNone(hub)

    def test_from_config_with_invalid_implementation_raises_usb_power_hub_error(
        self,
    ) -> None:
        """Test UsbPowerHub.from_config() raises UsbPowerHubError on bad config."""
        with self.assertRaises(usb_power_hub.UsbPowerHubError):
            usb_power_hub.UsbPowerHub.from_config(
                device_config={
                    "auxiliary_devices": {
                        "usb_power_hub": {
                            "hardware": {"device_name": "fx-emu"},
                            "implementation": {
                                "module": (
                                    "honeydew.auxiliary_devices."
                                    "power_switch.power_switch_using_dmc"
                                ),
                                "class": "PowerSwitchUsingDmc",
                            },
                        },
                    },
                },
            )
