# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for fastboot.py."""

import atexit
import contextlib
import errno
import os
import pathlib
import stat
import sys
import tempfile
import unittest
from collections.abc import Callable
from importlib import resources
from typing import Any
from unittest import mock

from honeydew import affordances_capable, errors
from honeydew.auxiliary_devices.power_switch import (
    power_switch as power_switch_interface,
)
from honeydew.transports.fastboot import errors as fastboot_errors
from honeydew.transports.fastboot import fastboot
from honeydew.transports.fastboot import types as fastboot_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx
from honeydew.transports.serial import errors as serial_errors
from honeydew.transports.serial import serial as serial_interface
from honeydew.utils import common, host_shell
from parameterized import param, parameterized

_USB_BASED_DEVICE_NAME: str = "fuchsia-d88c-799b-0e3a"
_USB_BASED_FASTBOOT_NODE_ID: str = "0B190YCABZZ2ML"

_INPUT_ARGS: dict[str, Any] = {
    "device_name": _USB_BASED_DEVICE_NAME,
    "fastboot_node_id": _USB_BASED_FASTBOOT_NODE_ID,
    "run_cmd": ["getvar", "hw-revision"],
}

_FASTBOOT_DEVICES: str = f"{_USB_BASED_FASTBOOT_NODE_ID}\t Android Fastboot"

_MOCK_ARGS: dict[str, Any] = {
    "fastboot_devices_when_in_fuchsia_mode": "",
    "fastboot_devices_when_in_fastboot_mode": _FASTBOOT_DEVICES,
    "fastboot_getvar_hw_revision": "hw-revision: core.x64-b4\nFinished. Total time: 0.000s",
}

_EXPECTED_VALUES: dict[str, Any] = {
    "fastboot_run_getvar_hw_revision": ["hw-revision: core.x64-b4"],
}


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom name function method."""
    test_func_name: str = testcase_func.__name__

    params_dict: dict[str, Any] = param_arg.args[0]
    test_label: str = parameterized.to_safe_name(params_dict["label"])

    return f"{test_func_name}_{test_label}"


# pylint: disable=protected-access
class FastbootTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for Fastboot."""

    def setUp(self) -> None:
        super().setUp()

        self.reboot_affordance_obj = mock.MagicMock(
            spec=affordances_capable.RebootCapableDevice
        )

        self.ffx_obj = mock.MagicMock(spec=ffx.FFX)

        self.fastboot_obj = fastboot.Fastboot(
            device_name=_INPUT_ARGS["device_name"],
            reboot_affordance=self.reboot_affordance_obj,
            ffx_transport=self.ffx_obj,
            fastboot_node_id=_INPUT_ARGS["fastboot_node_id"],
        )

    def test_verify_supported(self) -> None:
        """Testcase for Fastboot.verify_supported()."""
        self.fastboot_obj.verify_supported()

    @mock.patch(
        "importlib.resources.files",
        autospec=True,
    )
    def test_get_fastboot_binary_with_env_var_success(
        self, mock_files: mock.Mock
    ) -> None:
        """Test case for _get_fastboot_binary() when environment
        variable override is provided"""
        with mock.patch.dict(
            os.environ, {"HONEYDEW_FASTBOOT_OVERRIDE": "fastboot"}, clear=True
        ):
            bin_name = fastboot._get_fastboot_binary()
            self.assertEqual(bin_name, "fastboot")
            mock_files.assert_not_called()

    @mock.patch.object(resources, "files", autospec=True)
    @mock.patch.object(resources, "as_file", autospec=True)
    @mock.patch("atexit.register", autospec=True)
    @mock.patch.object(os, "chmod", autospec=True)
    @mock.patch.object(os, "stat", autospec=True)
    @mock.patch("shutil.copy2", autospec=True)
    @mock.patch("tempfile.NamedTemporaryFile", autospec=True)
    def test_get_fastboot_binary_with_resource_success(
        self,
        mock_tmp_file: mock.Mock,
        mock_copy: mock.Mock,
        mock_stat: mock.Mock,
        mock_chmod: mock.Mock,
        *unused_args: Any,
    ) -> None:
        """Test case for _get_fastboot_binary() when fastboot data exists"""
        sys.modules["honeydew.data"] = mock.Mock()
        with mock.patch.dict(os.environ, {}, clear=True):
            mock_fd = mock.Mock()
            mock_fd.name = "tmpfastboot"
            mock_tmp_file.return_value = mock_fd
            mock_stat.return_value.st_mode = 0o444
            bin_name = fastboot._get_fastboot_binary()
            self.assertEqual(bin_name, "tmpfastboot")
            mock_copy.assert_called_with(mock.ANY, bin_name)
            mock_chmod.assert_called_once_with(bin_name, 0o444 | stat.S_IEXEC)

    @mock.patch.object(resources, "files", autospec=True)
    @mock.patch.object(resources, "as_file", autospec=True)
    def test_get_fastboot_binary_with_readonly_resource_success(
        self,
        mock_as_file: mock.Mock,
        mock_files: mock.Mock,
    ) -> None:
        """Test _get_fastboot_binary extracts cleanly from a read-only runfile."""
        del mock_files
        real_chmod = os.chmod
        with tempfile.TemporaryDirectory() as tmp_dir:
            src_bin = pathlib.Path(tmp_dir) / "fastboot"
            src_bin.write_bytes(b"fake-fastboot")
            src_bin.chmod(0o444)

            mock_as_file.return_value = contextlib.nullcontext(src_bin)

            def _readonly_src_chmod(
                path: Any, mode: int, *args: Any, **kwargs: Any
            ) -> None:
                if pathlib.Path(path).resolve() == src_bin.resolve():
                    raise OSError(
                        errno.EROFS, "Read-only file system", str(path)
                    )
                real_chmod(path, mode, *args, **kwargs)

            bin_path: str | None = None
            try:
                with (
                    mock.patch.dict(
                        sys.modules, {"honeydew.data": mock.Mock()}
                    ),
                    mock.patch.dict(os.environ, {}, clear=True),
                    mock.patch.object(
                        atexit, "register", autospec=True
                    ) as mock_atexit_register,
                    mock.patch.object(
                        os,
                        "chmod",
                        side_effect=_readonly_src_chmod,
                        autospec=True,
                    ),
                ):
                    bin_path = fastboot._get_fastboot_binary()

                self.assertNotEqual(bin_path, str(src_bin))
                self.assertEqual(
                    pathlib.Path(bin_path).read_bytes(), b"fake-fastboot"
                )
                self.assertTrue(os.stat(bin_path).st_mode & stat.S_IEXEC)
                self.assertEqual(stat.S_IMODE(src_bin.stat().st_mode), 0o444)
                mock_atexit_register.assert_called_once()
            finally:
                if bin_path is not None and os.path.exists(bin_path):
                    os.unlink(bin_path)
                src_bin.chmod(0o644)

    @mock.patch.object(
        resources, "as_file", side_effect=ImportError, autospec=True
    )
    def test_get_fastboot_binary_with_resource_fail(
        self, mock_as_file: mock.Mock
    ) -> None:
        """Test case for _get_fastboot_binary() when fastboot data does not
        exist"""
        del mock_as_file
        with mock.patch.dict(os.environ, {}, clear=True):
            with self.assertRaises(errors.HoneydewDataResourceError):
                fastboot._get_fastboot_binary()

    def test_node_id_when_fastboot_node_id_passed(self) -> None:
        """Testcase for Fastboot.node_id when `fastboot_node_id` arg was passed
        during initialization"""
        self.assertEqual(
            self.fastboot_obj.node_id, _INPUT_ARGS["fastboot_node_id"]
        )

    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        side_effect=errors.FuchsiaDeviceError("error"),
        autospec=True,
    )
    def test_boot_to_fastboot_mode_when_not_in_fuchsia_mode(
        self, mock_wait_for_fuchsia_mode: mock.Mock
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() when device is not in
        fuchsia mode"""
        with self.assertRaises(errors.FuchsiaStateError):
            self.fastboot_obj.boot_to_fastboot_mode(use_serial=False)

        mock_wait_for_fuchsia_mode.assert_called()

    @parameterized.expand(
        [
            ({"label": "default_timeout", "kwargs": {}},),
            (
                {
                    "label": "positive_infinity_timeout",
                    "kwargs": {"timeout": float("inf")},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_when_in_fuchsia_mode_with_out_serial(
        self,
        parameterized_dict: dict[str, Any],
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() when device is in fuchsia mode with
        use_serial=False"""
        self.fastboot_obj.boot_to_fastboot_mode(
            use_serial=False, **parameterized_dict["kwargs"]
        )

        mock_wait_for_fuchsia_mode.assert_called_once_with(
            self.fastboot_obj, timeout=None
        )
        mock_boot_to_fastboot_mode_using_ffx.assert_called_once_with(
            self.fastboot_obj, timeout=None
        )
        mock_wait_for_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=None
        )

    @parameterized.expand(
        [
            ({"label": "default_timeout", "kwargs": {}},),
            (
                {
                    "label": "positive_infinity_timeout",
                    "kwargs": {"timeout": float("inf")},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_serial",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_with_serial(
        self,
        parameterized_dict: dict[str, Any],
        mock_boot_to_fastboot_mode_using_serial: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() with use_serial set to True"""
        self.fastboot_obj.boot_to_fastboot_mode(
            use_serial=True, **parameterized_dict["kwargs"]
        )

        mock_boot_to_fastboot_mode_using_serial.assert_called_once_with(
            self.fastboot_obj, None, None, timeout=None
        )
        mock_wait_for_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=None
        )

    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_serial",
        side_effect=serial_errors.SerialError("error"),
        autospec=True,
    )
    def test_boot_to_fastboot_mode_exception(
        self,
        mock_boot_to_fastboot_mode_using_serial: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() raising an
        exception"""
        with self.assertRaises(errors.FuchsiaDeviceError):
            self.fastboot_obj.boot_to_fastboot_mode(use_serial=True)

        mock_boot_to_fastboot_mode_using_serial.assert_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_with_timeout_without_serial(
        self,
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() budgeting timeout
        across wait_for_fuchsia_mode, ffx reboot, and wait_for_fastboot_mode."""
        mock_time.monotonic.side_effect = [0.0, 5.0, 12.0]

        self.fastboot_obj.boot_to_fastboot_mode(use_serial=False, timeout=30)

        mock_wait_for_fuchsia_mode.assert_called_once_with(
            self.fastboot_obj, timeout=30
        )
        mock_boot_to_fastboot_mode_using_ffx.assert_called_once_with(
            self.fastboot_obj, timeout=25.0
        )
        mock_wait_for_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=18.0
        )

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_serial",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_with_timeout_with_serial(
        self,
        mock_boot_to_fastboot_mode_using_serial: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() budgeting timeout
        when use_serial=True."""
        mock_time.monotonic.side_effect = [0.0, 12.0]
        serial_transport = mock.MagicMock(spec=serial_interface.Serial)
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)

        self.fastboot_obj.boot_to_fastboot_mode(
            use_serial=True,
            serial_transport=serial_transport,
            power_switch=power_switch,
            timeout=30,
        )

        mock_boot_to_fastboot_mode_using_serial.assert_called_once_with(
            self.fastboot_obj,
            serial_transport,
            power_switch,
            timeout=30,
        )
        mock_wait_for_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=18.0
        )

    @parameterized.expand(
        [
            ({"label": "without_serial", "use_serial": False},),
            ({"label": "with_serial", "use_serial": True},),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_serial",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_non_positive_timeout_fails_fast(
        self,
        parameterized_dict: dict[str, Any],
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_boot_to_fastboot_mode_using_serial: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() failing fast when
        timeout <= 0."""
        with self.assertRaises(ValueError):
            self.fastboot_obj.boot_to_fastboot_mode(
                use_serial=parameterized_dict["use_serial"],
                timeout=0,
            )

        mock_wait_for_fuchsia_mode.assert_not_called()
        mock_boot_to_fastboot_mode_using_ffx.assert_not_called()
        mock_boot_to_fastboot_mode_using_serial.assert_not_called()
        mock_wait_for_fastboot_mode.assert_not_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_timeout_expired_before_ffx(
        self,
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() raising
        HoneydewTimeoutError without calling ffx when wait_for_fuchsia_mode
        exhausts the timeout."""
        mock_time.monotonic.side_effect = [0.0, 30.0]

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.boot_to_fastboot_mode(
                use_serial=False, timeout=30
            )

        mock_wait_for_fuchsia_mode.assert_called_once()
        mock_boot_to_fastboot_mode_using_ffx.assert_not_called()
        mock_wait_for_fastboot_mode.assert_not_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_timeout_expired_before_wait_for_fastboot(
        self,
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() raising
        HoneydewTimeoutError without calling wait_for_fastboot_mode when
        rebooting exhausts the timeout."""
        mock_time.monotonic.side_effect = [0.0, 5.0, 30.0]

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.boot_to_fastboot_mode(
                use_serial=False, timeout=30
            )

        mock_wait_for_fuchsia_mode.assert_called_once()
        mock_boot_to_fastboot_mode_using_ffx.assert_called_once()
        mock_wait_for_fastboot_mode.assert_not_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_ffx",
        side_effect=ffx_errors.FfxTimeoutError("timeout"),
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fuchsia_mode",
        autospec=True,
    )
    def test_boot_to_fastboot_mode_ffx_timeout_propagates(
        self,
        mock_wait_for_fuchsia_mode: mock.Mock,
        mock_boot_to_fastboot_mode_using_ffx: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() propagating
        FfxTimeoutError unwrapped instead of raising FuchsiaDeviceError."""
        mock_time.monotonic.side_effect = [0.0, 5.0]

        with self.assertRaises(ffx_errors.FfxTimeoutError):
            self.fastboot_obj.boot_to_fastboot_mode(
                use_serial=False, timeout=30
            )

        mock_wait_for_fuchsia_mode.assert_called_once()
        mock_boot_to_fastboot_mode_using_ffx.assert_called_once()
        mock_wait_for_fastboot_mode.assert_not_called()

    @mock.patch.object(
        fastboot.Fastboot,
        "wait_for_fastboot_mode",
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "_boot_to_fastboot_mode_using_serial",
        side_effect=errors.HoneydewTimeoutError("timeout"),
        autospec=True,
    )
    def test_boot_to_fastboot_mode_serial_timeout_propagates(
        self,
        mock_boot_to_fastboot_mode_using_serial: mock.Mock,
        mock_wait_for_fastboot_mode: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fastboot_mode() propagating
        HoneydewTimeoutError unwrapped when serial boot times out."""
        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.boot_to_fastboot_mode(use_serial=True, timeout=30)

        mock_boot_to_fastboot_mode_using_serial.assert_called_once()
        mock_wait_for_fastboot_mode.assert_not_called()

    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=False,
        autospec=True,
    )
    async def test_boot_to_fuchsia_mode_when_not_in_fastboot_mode(
        self, mock_is_in_fastboot_mode: mock.Mock
    ) -> None:
        """Test case for Fastboot.boot_to_fuchsia_mode() when device is not in
        fastboot mode"""
        with self.assertRaises(errors.FuchsiaStateError):
            await self.fastboot_obj.boot_to_fuchsia_mode()

        mock_is_in_fastboot_mode.assert_called()

    @parameterized.expand(
        [
            (
                {
                    "label": "reboot",
                    "method": fastboot_types.BootToFuchsiaMethod.REBOOT,
                    "expected_cmd": ["reboot"],
                },
            ),
            (
                {
                    "label": "continue",
                    "method": fastboot_types.BootToFuchsiaMethod.CONTINUE,
                    "expected_cmd": ["continue"],
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        fastboot.Fastboot, "wait_for_fuchsia_mode", autospec=True
    )
    @mock.patch.object(fastboot.Fastboot, "run", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    async def test_boot_to_fuchsia_mode_when_in_fastboot_mode(
        self,
        parameterized_dict: dict[str, Any],
        mock_is_in_fastboot_mode: mock.Mock,
        mock_fastboot_run: mock.Mock,
        mock_wait_for_fuchsia_mode: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fuchsia_mode() when device is in
        fastboot mode"""
        await self.fastboot_obj.boot_to_fuchsia_mode(
            method=parameterized_dict["method"]
        )

        mock_is_in_fastboot_mode.assert_called()
        self.ffx_obj.notify_intentional_disconnect.assert_called_once()
        mock_fastboot_run.assert_called_once_with(
            self.fastboot_obj, cmd=parameterized_dict["expected_cmd"]
        )
        mock_wait_for_fuchsia_mode.assert_called()
        self.reboot_affordance_obj.wait_for_online.assert_called()
        self.reboot_affordance_obj.on_device_boot.assert_called()

    @mock.patch.object(
        fastboot.Fastboot,
        "run",
        side_effect=fastboot_errors.FastbootCommandError("error"),
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    async def test_boot_to_fuchsia_mode_failed(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_fastboot_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.boot_to_fuchsia_mode() raising an exception"""
        with self.assertRaises(errors.FuchsiaDeviceError):
            await self.fastboot_obj.boot_to_fuchsia_mode()

        mock_is_in_fastboot_mode.assert_called()
        mock_fastboot_run.assert_called()

    @parameterized.expand(
        [
            (
                {
                    "label": "when_device_is_in_fuchsia_mode_default_timeout",
                    "fastboot_devices": _MOCK_ARGS[
                        "fastboot_devices_when_in_fuchsia_mode"
                    ],
                    "timeout": None,
                    "expected": False,
                },
            ),
            (
                {
                    "label": "when_device_is_in_fuchsia_mode_with_timeout",
                    "fastboot_devices": _MOCK_ARGS[
                        "fastboot_devices_when_in_fuchsia_mode"
                    ],
                    "timeout": 10,
                    "expected": False,
                },
            ),
            (
                {
                    "label": "when_device_is_in_fastboot_mode_default_timeout",
                    "fastboot_devices": _MOCK_ARGS[
                        "fastboot_devices_when_in_fastboot_mode"
                    ],
                    "timeout": None,
                    "expected": True,
                },
            ),
            (
                {
                    "label": "when_device_is_in_fastboot_mode_with_timeout",
                    "fastboot_devices": _MOCK_ARGS[
                        "fastboot_devices_when_in_fastboot_mode"
                    ],
                    "timeout": 10,
                    "expected": True,
                },
            ),
            (
                {
                    "label": "when_device_is_in_fastboot_mode_with_inf_timeout",
                    "fastboot_devices": _MOCK_ARGS[
                        "fastboot_devices_when_in_fastboot_mode"
                    ],
                    "timeout": float("inf"),
                    "expected_timeout": None,
                    "expected": True,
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
    def test_is_in_fastboot_mode(
        self,
        parameterized_dict: dict[str, Any],
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.is_in_fastboot_mode()"""
        mock_host_shell_run.return_value = parameterized_dict[
            "fastboot_devices"
        ]
        timeout = parameterized_dict["timeout"]

        if timeout is None:
            result = self.fastboot_obj.is_in_fastboot_mode()
        else:
            result = self.fastboot_obj.is_in_fastboot_mode(timeout=timeout)

        self.assertEqual(result, parameterized_dict["expected"])
        mock_host_shell_run.assert_called_once_with(
            cmd=[self.fastboot_obj._fastboot_binary, "devices"],
            timeout=parameterized_dict.get("expected_timeout", timeout),
        )

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("error"),
        autospec=True,
    )
    def test_is_in_fastboot_mode_fail(
        self,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.is_in_fastboot_mode() raising exception."""
        with self.assertRaisesRegex(
            fastboot_errors.FastbootCommandError, "Failed to check"
        ):
            self.fastboot_obj.is_in_fastboot_mode()

        mock_host_shell_run.assert_called()

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HoneydewTimeoutError("timeout"),
        autospec=True,
    )
    def test_is_in_fastboot_mode_timeout_propagates(
        self,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.is_in_fastboot_mode() propagating
        HoneydewTimeoutError unwrapped from host_shell.run."""
        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.is_in_fastboot_mode(timeout=10)

        mock_host_shell_run.assert_called_once_with(
            cmd=[self.fastboot_obj._fastboot_binary, "devices"], timeout=10
        )

    @mock.patch.object(host_shell, "run", autospec=True)
    def test_is_in_fastboot_mode_non_positive_timeout_fails_fast(
        self,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.is_in_fastboot_mode() failing fast without
        spawning fastboot when timeout <= 0."""
        with self.assertRaises(ValueError):
            self.fastboot_obj.is_in_fastboot_mode(timeout=0)

        mock_host_shell_run.assert_not_called()

    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=False,
        autospec=True,
    )
    def test_run_when_not_in_fastboot_mode(
        self, mock_is_in_fastboot_mode: mock.Mock
    ) -> None:
        """Test case for Fastboot.run() when device is not in fastboot mode."""
        with self.assertRaises(errors.FuchsiaStateError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"])
        mock_is_in_fastboot_mode.assert_called()

    @parameterized.expand(
        [
            ({"label": "default_timeout", "kwargs": {}},),
            (
                {
                    "label": "positive_infinity_timeout",
                    "kwargs": {"timeout": float("inf")},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["fastboot_getvar_hw_revision"],
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    def test_run_when_in_fastboot_mode_success(
        self,
        parameterized_dict: dict[str, Any],
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() when device is in fastboot mode and
        returns success."""
        self.assertEqual(
            self.fastboot_obj.run(
                cmd=_INPUT_ARGS["run_cmd"], **parameterized_dict["kwargs"]
            ),
            _EXPECTED_VALUES["fastboot_run_getvar_hw_revision"],
        )
        mock_is_in_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=None
        )
        mock_host_shell_run.assert_called_once()
        self.assertIsNone(mock_host_shell_run.call_args.kwargs["timeout"])

    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HostCmdError("error"),
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    def test_run_when_in_fastboot_mode_exception(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() when device is in fastboot mode and
        returns in exceptions."""

        with self.assertRaises(fastboot_errors.FastbootCommandError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"])

        mock_is_in_fastboot_mode.assert_called()
        mock_host_shell_run.assert_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        return_value=_MOCK_ARGS["fastboot_getvar_hw_revision"],
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    def test_run_with_timeout(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() with a timeout: the fastboot mode check
        gets the full timeout and the command gets the time left."""
        # The deadline is computed at t=0 and the command starts at t=3.
        mock_time.monotonic.side_effect = [0.0, 3.0]

        self.assertEqual(
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"], timeout=10),
            _EXPECTED_VALUES["fastboot_run_getvar_hw_revision"],
        )

        mock_is_in_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=10
        )
        mock_host_shell_run.assert_called_once()
        self.assertEqual(mock_host_shell_run.call_args.kwargs["timeout"], 7.0)

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        host_shell,
        "run",
        side_effect=errors.HoneydewTimeoutError("timeout"),
        autospec=True,
    )
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    def test_run_host_shell_timeout_propagates(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() propagating HoneydewTimeoutError
        unwrapped from host_shell.run."""
        mock_time.monotonic.side_effect = [0.0, 3.0]

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"], timeout=10)

        mock_is_in_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=10
        )
        mock_host_shell_run.assert_called_once()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(host_shell, "run", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        side_effect=errors.HoneydewTimeoutError("timeout"),
        autospec=True,
    )
    def test_run_is_in_fastboot_mode_timeout_propagates(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() propagating HoneydewTimeoutError
        unwrapped from is_in_fastboot_mode without calling host_shell.run."""
        mock_time.monotonic.return_value = 0.0

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"], timeout=10)

        mock_is_in_fastboot_mode.assert_called_once_with(
            self.fastboot_obj, timeout=10
        )
        mock_host_shell_run.assert_not_called()

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(host_shell, "run", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        return_value=True,
        autospec=True,
    )
    def test_run_with_timeout_expired_before_command(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() raising HoneydewTimeoutError without
        starting the command when the fastboot mode check used up the
        timeout."""
        mock_time.monotonic.side_effect = [0.0, 10.0]

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"], timeout=10)

        mock_is_in_fastboot_mode.assert_called_once()
        mock_host_shell_run.assert_not_called()

    @mock.patch.object(host_shell, "run", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        autospec=True,
    )
    def test_run_non_positive_timeout_fails_fast(
        self,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_host_shell_run: mock.Mock,
    ) -> None:
        """Test case for Fastboot.run() failing fast when timeout <= 0."""
        with self.assertRaises(ValueError):
            self.fastboot_obj.run(cmd=_INPUT_ARGS["run_cmd"], timeout=0)

        mock_is_in_fastboot_mode.assert_not_called()
        mock_host_shell_run.assert_not_called()

    @parameterized.expand(
        [
            ({"label": "default_timeout", "kwargs": {}},),
            (
                {
                    "label": "positive_infinity_timeout",
                    "kwargs": {"timeout": float("inf")},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(common, "wait_for_state_sync", autospec=True)
    def test_wait_for_fastboot_mode_success(
        self,
        parameterized_dict: dict[str, Any],
        mock_wait_for_state: mock.Mock,
    ) -> None:
        """Test case for Fastboot.wait_for_fastboot_mode() success case."""
        self.fastboot_obj.wait_for_fastboot_mode(**parameterized_dict["kwargs"])
        mock_wait_for_state.assert_called_once_with(
            state_fn=self.fastboot_obj.is_in_fastboot_mode,
            expected_state=True,
            timeout=None,
        )

    @mock.patch.object(fastboot, "time", autospec=True)
    @mock.patch.object(
        fastboot.Fastboot,
        "is_in_fastboot_mode",
        side_effect=[False, True],
        autospec=True,
    )
    @mock.patch.object(common, "wait_for_state_sync", autospec=True)
    def test_wait_for_fastboot_mode_with_timeout(
        self,
        mock_wait_for_state: mock.Mock,
        mock_is_in_fastboot_mode: mock.Mock,
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot.wait_for_fastboot_mode() passing remaining
        timeout budget to each is_in_fastboot_mode poll."""
        mock_time.monotonic.side_effect = [0.0, 5.0, 12.0, 30.0]

        self.fastboot_obj.wait_for_fastboot_mode(timeout=30)

        mock_wait_for_state.assert_called_once()
        kwargs = mock_wait_for_state.call_args.kwargs
        self.assertTrue(kwargs["expected_state"])
        self.assertEqual(kwargs["timeout"], 30)

        state_fn = kwargs["state_fn"]
        self.assertFalse(state_fn())
        self.assertTrue(state_fn())
        self.assertFalse(state_fn())

        self.assertEqual(
            mock_is_in_fastboot_mode.call_args_list,
            [
                mock.call(self.fastboot_obj, timeout=25.0),
                mock.call(self.fastboot_obj, timeout=18.0),
            ],
        )

    @mock.patch.object(common, "wait_for_state_sync", autospec=True)
    def test_wait_for_fastboot_mode_non_positive_timeout_fails_fast(
        self,
        mock_wait_for_state: mock.Mock,
    ) -> None:
        """Test case for Fastboot.wait_for_fastboot_mode() failing fast when
        timeout <= 0."""
        with self.assertRaises(ValueError):
            self.fastboot_obj.wait_for_fastboot_mode(timeout=0)

        mock_wait_for_state.assert_not_called()

    def test_wait_for_fuchsia_mode_success(self) -> None:
        """Test case for Fastboot.wait_for_fuchsia_mode() success case."""
        self.fastboot_obj.wait_for_fuchsia_mode()
        self.ffx_obj.wait_for_rcs_connection.assert_called_once()

    @parameterized.expand(
        [
            (
                {
                    "label": "static_address_with_timeout",
                    "is_static_address": True,
                    "timeout": 30,
                    "expected_include_target_name": False,
                },
            ),
            (
                {
                    "label": "dynamic_address_with_timeout",
                    "is_static_address": False,
                    "timeout": 30,
                    "expected_include_target_name": True,
                },
            ),
            (
                {
                    "label": "static_address_explicit_none_timeout",
                    "is_static_address": True,
                    "timeout": None,
                    "expected_include_target_name": False,
                },
            ),
            (
                {
                    "label": "dynamic_address_explicit_none_timeout",
                    "is_static_address": False,
                    "timeout": None,
                    "expected_include_target_name": True,
                },
            ),
            (
                {
                    "label": "static_address_inf_timeout",
                    "is_static_address": True,
                    "timeout": float("inf"),
                    "expected_timeout": None,
                    "expected_include_target_name": False,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_wait_for_fuchsia_mode_with_timeout(
        self, parameterized_dict: dict[str, Any]
    ) -> None:
        """Test case for Fastboot.wait_for_fuchsia_mode() forwarding
        include_target_name and timeout to FFX.wait_for_rcs_connection()."""
        self.reboot_affordance_obj.is_static_address = parameterized_dict[
            "is_static_address"
        ]

        self.fastboot_obj.wait_for_fuchsia_mode(
            timeout=parameterized_dict["timeout"]
        )

        self.ffx_obj.wait_for_rcs_connection.assert_called_once_with(
            include_target_name=parameterized_dict[
                "expected_include_target_name"
            ],
            timeout=parameterized_dict.get(
                "expected_timeout", parameterized_dict["timeout"]
            ),
        )

    @parameterized.expand(
        [
            (
                {
                    "label": "ffx_command_error",
                    "error": ffx_errors.FfxCommandError("command failed"),
                    "expected_error": ffx_errors.FfxCommandError,
                },
            ),
            (
                {
                    "label": "ffx_timeout_error",
                    "error": ffx_errors.FfxTimeoutError("timed out"),
                    "expected_error": ffx_errors.FfxTimeoutError,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_wait_for_fuchsia_mode_ffx_errors_propagate(
        self, parameterized_dict: dict[str, Any]
    ) -> None:
        """Test case for Fastboot.wait_for_fuchsia_mode() propagating
        FfxCommandError and FfxTimeoutError unchanged when timeout is set."""
        self.ffx_obj.wait_for_rcs_connection.side_effect = parameterized_dict[
            "error"
        ]

        with self.assertRaises(parameterized_dict["expected_error"]):
            self.fastboot_obj.wait_for_fuchsia_mode(timeout=30)

    @parameterized.expand(
        [
            (
                {
                    "label": "with_timeout",
                    "timeout": 30,
                    "expected_error": errors.HoneydewTimeoutError,
                },
            ),
            (
                {
                    "label": "without_timeout",
                    "timeout": None,
                    "expected_error": errors.DeviceNotConnectedError,
                },
            ),
            (
                {
                    "label": "positive_infinity_timeout",
                    "timeout": float("inf"),
                    "expected_error": errors.DeviceNotConnectedError,
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_wait_for_fuchsia_mode_not_connected(
        self, parameterized_dict: dict[str, Any]
    ) -> None:
        """Test case for Fastboot.wait_for_fuchsia_mode() when the device does
        not connect: an expired timeout is reported as HoneydewTimeoutError,
        and other errors propagate unchanged."""
        self.ffx_obj.wait_for_rcs_connection.side_effect = (
            errors.DeviceNotConnectedError("not connected")
        )

        with self.assertRaises(parameterized_dict["expected_error"]):
            self.fastboot_obj.wait_for_fuchsia_mode(
                timeout=parameterized_dict["timeout"]
            )

    def test_wait_for_fuchsia_mode_non_positive_timeout_fails_fast(
        self,
    ) -> None:
        """Test case for Fastboot.wait_for_fuchsia_mode() raising ValueError
        without calling FFX when timeout <= 0."""
        with self.assertRaises(ValueError):
            self.fastboot_obj.wait_for_fuchsia_mode(timeout=0)

        self.ffx_obj.wait_for_rcs_connection.assert_not_called()

    @parameterized.expand(
        [
            ({"label": "default_timeout", "kwargs": {}},),
            (
                {
                    "label": "positive_infinity_timeout",
                    "kwargs": {"timeout": float("inf")},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @mock.patch.object(fastboot, "time", autospec=True)
    def test_boot_to_fastboot_mode_using_serial(
        self,
        parameterized_dict: dict[str, Any],
        mock_time: mock.Mock,
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial()"""
        mock_time.monotonic.side_effect = (0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10)
        serial_transport = mock.create_autospec(
            serial_interface.Serial, instance=True
        )
        power_switch = mock.create_autospec(
            power_switch_interface.PowerSwitch, instance=True
        )
        call_order = mock.Mock()
        call_order.attach_mock(power_switch.power_off, "power_off")
        call_order.attach_mock(mock_time.sleep, "sleep")
        call_order.attach_mock(power_switch.power_on, "power_on")

        self.fastboot_obj._boot_to_fastboot_mode_using_serial(
            serial_transport=serial_transport,
            power_switch=power_switch,
            **parameterized_dict["kwargs"],
        )

        self.ffx_obj.notify_intentional_disconnect.assert_called_once()
        power_switch.power_off.assert_called_once_with()
        power_switch.power_on.assert_called_once_with()
        self.assertSequenceEqual(
            call_order.mock_calls[:3],
            (
                mock.call.power_off(),
                mock.call.sleep(fastboot._POWER_OFF_SLEEP_SECS),
                mock.call.power_on(),
            ),
        )
        self.assertSequenceEqual(
            serial_transport.send.call_args_list,
            (mock.call(cmd="f", timeout=None),) * 9,
        )
        mock_time.monotonic.assert_called()
        self.assertSequenceEqual(
            mock_time.sleep.call_args_list,
            (mock.call(fastboot._POWER_OFF_SLEEP_SECS),)
            + (mock.call(0.2),) * 9,
        )

    def test_boot_to_fastboot_mode_using_serial_error(self) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial() raising exceptions"""
        with self.assertRaisesRegex(
            ValueError,
            "'power_switch' and 'serial_transport' args need to be provided",
        ):
            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=None,
                power_switch=mock.MagicMock(
                    spec=power_switch_interface.PowerSwitch
                ),
            )

            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=mock.MagicMock(spec=serial_interface.Serial),
                power_switch=None,
            )

    @parameterized.expand(
        [
            ({"label": "default_timeout", "timeout": None},),
            ({"label": "with_timeout", "timeout": 15},),
        ],
        name_func=_custom_test_name_func,
    )
    def test_boot_to_fastboot_mode_using_ffx(
        self, parameterized_dict: dict[str, Any]
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_ffx() when
        device is not in fuchsia mode"""
        self.ffx_obj.run.side_effect = ffx_errors.FfxCommandError("error")

        timeout = parameterized_dict["timeout"]
        if timeout is None:
            self.fastboot_obj._boot_to_fastboot_mode_using_ffx()
        else:
            self.fastboot_obj._boot_to_fastboot_mode_using_ffx(timeout=timeout)

        self.ffx_obj.notify_intentional_disconnect.assert_called_once()
        self.ffx_obj.run.assert_called_once_with(
            cmd=fastboot._FFX_CMDS["BOOT_TO_FASTBOOT_MODE"], timeout=timeout
        )

    def test_boot_to_fastboot_mode_using_ffx_timeout(self) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_ffx()
        propagating FfxTimeoutError."""
        self.ffx_obj.run.side_effect = ffx_errors.FfxTimeoutError("timeout")

        with self.assertRaises(ffx_errors.FfxTimeoutError):
            self.fastboot_obj._boot_to_fastboot_mode_using_ffx(timeout=15)

    @mock.patch.object(fastboot, "time", autospec=True)
    def test_boot_to_fastboot_mode_using_serial_caps_send_duration(
        self, mock_time: mock.Mock
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial() capping
        the serial send loop to the remaining timeout."""
        # Deadline is at t=20; power cycling finishes at t=17 (leaving 3s < 10s),
        # sends run at t=17.5 and t=18.5, and the loop exits once t=20 is reached.
        mock_time.monotonic.side_effect = (0.0, 17.0, 17.5, 18.5, 20.0)
        serial_transport = mock.create_autospec(
            serial_interface.Serial, instance=True
        )
        power_switch = mock.create_autospec(
            power_switch_interface.PowerSwitch, instance=True
        )

        self.fastboot_obj._boot_to_fastboot_mode_using_serial(
            serial_transport=serial_transport,
            power_switch=power_switch,
            timeout=20,
        )

        self.assertSequenceEqual(
            serial_transport.send.call_args_list,
            (
                mock.call(cmd="f", timeout=2.5),
                mock.call(cmd="f", timeout=1.5),
            ),
        )
        self.assertSequenceEqual(
            mock_time.sleep.call_args_list,
            (
                mock.call(fastboot._POWER_OFF_SLEEP_SECS),
                mock.call(0.2),
                mock.call(0.2),
            ),
        )

    @mock.patch.object(fastboot, "time", autospec=True)
    def test_boot_to_fastboot_mode_using_serial_timeout_after_power_cycle(
        self, mock_time: mock.Mock
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial() raising
        HoneydewTimeoutError when power cycling exhausts the timeout."""
        mock_time.monotonic.side_effect = [0.0, 20.0]
        serial_transport = mock.MagicMock(spec=serial_interface.Serial)
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=serial_transport,
                power_switch=power_switch,
                timeout=20,
            )

        serial_transport.send.assert_not_called()

    def test_boot_to_fastboot_mode_using_serial_non_positive_timeout_fails_fast(
        self,
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial() failing
        fast without power cycling when timeout <= 0."""
        serial_transport = mock.MagicMock(spec=serial_interface.Serial)
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)

        with self.assertRaises(ValueError):
            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=serial_transport,
                power_switch=power_switch,
                timeout=0,
            )

        power_switch.power_off.assert_not_called()
        power_switch.power_on.assert_not_called()
        serial_transport.send.assert_not_called()

    def test_boot_to_fastboot_mode_using_serial_insufficient_timeout(
        self,
    ) -> None:
        """Test case for Fastboot._boot_to_fastboot_mode_using_serial() failing
        fast without power cycling when timeout <= _POWER_OFF_SLEEP_SECS."""
        serial_transport = mock.MagicMock(spec=serial_interface.Serial)
        power_switch = mock.MagicMock(spec=power_switch_interface.PowerSwitch)

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=serial_transport,
                power_switch=power_switch,
                timeout=fastboot._POWER_OFF_SLEEP_SECS,
            )

        power_switch.power_off.assert_not_called()
        power_switch.power_on.assert_not_called()
        serial_transport.send.assert_not_called()

    async def test_set_available_guards_operations(self) -> None:
        """Verifies set_available(False) raises NotEnabledError on sync, async, and property Fastboot operations."""
        # Prime cached PersistentProperty before disabling to confirm even cached
        # properties enforce runtime availability.
        _ = self.fastboot_obj.node_id
        try:
            self.fastboot_obj.set_available(False)
            self.assertFalse(self.fastboot_obj.is_available)
            with self.assertRaises(errors.NotEnabledError):
                _ = self.fastboot_obj.node_id
            with self.assertRaises(errors.NotEnabledError):
                self.fastboot_obj.is_in_fastboot_mode()
            with self.assertRaises(errors.NotEnabledError):
                self.fastboot_obj.run(["getvar", "all"])
            with self.assertRaises(errors.NotEnabledError):
                self.fastboot_obj.wait_for_fastboot_mode()
            with self.assertRaises(errors.NotEnabledError):
                self.fastboot_obj.wait_for_fuchsia_mode()
            with self.assertRaises(errors.NotEnabledError):
                self.fastboot_obj.boot_to_fastboot_mode()
            with self.assertRaises(errors.NotEnabledError):
                await self.fastboot_obj.boot_to_fuchsia_mode()
        finally:
            self.fastboot_obj.set_available(True)

    @mock.patch.object(fastboot, "time", autospec=True)
    def test_boot_to_fastboot_mode_using_serial_stops_at_ten_second_window(
        self, mock_time: mock.Mock
    ) -> None:
        """Test case for _boot_to_fastboot_mode_using_serial() ending after
        the 10s keystroke window when timeout exceeds it."""
        # Deadline is at t=30; power cycling finishes at t=17, so
        # send_end_time=27 (< 30) while each send is bounded by the remaining
        # deadline.
        mock_time.monotonic.side_effect = (0.0, 17.0, 17.5, 26.5, 27.0)
        serial_transport = mock.create_autospec(
            serial_interface.Serial, instance=True
        )
        power_switch = mock.create_autospec(
            power_switch_interface.PowerSwitch, instance=True
        )

        self.fastboot_obj._boot_to_fastboot_mode_using_serial(
            serial_transport=serial_transport,
            power_switch=power_switch,
            timeout=30,
        )

        self.assertSequenceEqual(
            serial_transport.send.call_args_list,
            (
                mock.call(cmd="f", timeout=12.5),
                mock.call(cmd="f", timeout=3.5),
            ),
        )
        self.assertSequenceEqual(
            mock_time.sleep.call_args_list,
            (
                mock.call(fastboot._POWER_OFF_SLEEP_SECS),
                mock.call(0.2),
                mock.call(0.2),
            ),
        )

    @mock.patch.object(fastboot, "time", autospec=True)
    def test_boot_to_fastboot_mode_using_serial_send_timeout_stops_loop(
        self, mock_time: mock.Mock
    ) -> None:
        """Test case for _boot_to_fastboot_mode_using_serial() exiting without
        sleeping again when serial_transport.send() times out."""
        mock_time.monotonic.side_effect = (0.0, 17.0, 17.5)
        serial_transport = mock.create_autospec(
            serial_interface.Serial, instance=True
        )
        serial_transport.send.side_effect = errors.HoneydewTimeoutError(
            "timed out"
        )
        power_switch = mock.create_autospec(
            power_switch_interface.PowerSwitch, instance=True
        )

        with self.assertRaises(errors.HoneydewTimeoutError):
            self.fastboot_obj._boot_to_fastboot_mode_using_serial(
                serial_transport=serial_transport,
                power_switch=power_switch,
                timeout=20,
            )

        serial_transport.send.assert_called_once_with(cmd="f", timeout=2.5)
        mock_time.sleep.assert_called_once_with(fastboot._POWER_OFF_SLEEP_SECS)
