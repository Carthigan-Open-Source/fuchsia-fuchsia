# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for mobly_driver/driver/local.py."""

import ipaddress
import unittest
from collections.abc import Callable
from typing import Any
from unittest.mock import call, patch

from mobly_driver.api import api_ffx
from mobly_driver.driver import common, local
from parameterized import param, parameterized

_HONEYDEW_CONFIG: dict[str, Any] = {
    "transports": {
        "ffx": {
            "path": "/ffx/path",
            "subtools_search_path": "subtools/search/path",
        }
    }
}


_SSH_ADDRESS = api_ffx.TargetSshAddress(
    ip=ipaddress.ip_address("::1"), port=8022
)
_USB_ADDRESS = api_ffx.TargetUsbAddress(target_id=42)


def _target(
    nodename: str,
    serial: str | None = None,
    ssh_address: api_ffx.TargetSshAddress | None = _SSH_ADDRESS,
    usb_address: api_ffx.TargetUsbAddress | None = None,
    is_default: bool = False,
) -> api_ffx.TargetInfo:
    """Returns a TargetInfo as parsed from `ffx target list`."""
    return api_ffx.TargetInfo(
        nodename=nodename,
        serial=serial,
        ssh_address=ssh_address,
        usb_address=usb_address,
        is_default=is_default,
    )


def _target_list(*targets: api_ffx.TargetInfo) -> api_ffx.TargetListResult:
    """Returns a TargetListResult holding `targets`."""
    return api_ffx.TargetListResult(
        all_targets=list(targets),
        default_targets=[t for t in targets if t.is_default],
    )


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom name function method."""
    test_func_name: str = testcase_func.__name__

    params_dict: dict[str, Any] = param_arg.args[0]
    test_label: str = parameterized.to_safe_name(params_dict["label"])

    return f"{test_func_name}_with_{test_label}"


class LocalDriverTest(unittest.TestCase):
    """Local Driver tests"""

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.driver.common.read_yaml_from_file")
    @patch("mobly_driver.api.api_mobly.get_config_with_test_params")
    def test_generate_test_config_from_file_with_params_success(
        self, mock_get_config: Any, mock_read_yaml: Any, *unused_args: Any
    ) -> None:
        """Test case for successful config generation from file"""
        mock_read_yaml.side_effect = [
            {"TestBeds": [{"Name": "GeneratedLocalTestbed"}]},
            {"existing_param": "value"},
        ]
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            config_path="config/path",
            params_path="params/path",
        )
        ret = driver.generate_test_config()

        mock_get_config.assert_called_once_with(
            {"TestBeds": [{"Name": "GeneratedLocalTestbed"}]},
            {
                "existing_param": "value",
                "ffx-subtools-search-path": "subtools/search/path",
            },
        )
        self.assertEqual(mock_read_yaml.call_count, 2)
        self.assertEqual(ret, "yaml_str")

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.driver.common.read_yaml_from_file")
    @patch("mobly_driver.api.api_mobly.get_config_with_test_params")
    def test_generate_test_config_from_file_without_params_success(
        self,
        mock_get_config: Any,
        mock_read_yaml: Any,
        mock_yaml_dump: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for successful config without params generation"""
        mock_read_yaml.return_value = {
            "TestBeds": [{"Name": "GeneratedLocalTestbed"}]
        }
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            config_path="config/path",
        )
        ret = driver.generate_test_config()

        mock_get_config.assert_not_called()
        mock_read_yaml.assert_called_once_with("config/path")
        mock_yaml_dump.assert_called_once_with(
            {
                "TestBeds": [
                    {
                        "Name": "GeneratedLocalTestbed",
                        "TestParams": {
                            "ffx-subtools-search-path": "subtools/search/path",
                        },
                    }
                ]
            }
        )
        self.assertEqual(ret, "yaml_str")

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.driver.common.read_yaml_from_file")
    def test_generate_test_config_from_file_merges_honeydew_config(
        self,
        mock_read_yaml: Any,
        mock_yaml_dump: Any,
        *unused_args: Any,
    ) -> None:
        """Test case verifying local YAML Honeydew keys merge with honeydew_config."""
        mock_read_yaml.return_value = {
            "TestBeds": [
                {
                    "Name": "MyLocalTestbed",
                    "Controllers": {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia-1234-5678-9abc",
                                "auxiliary_devices": {
                                    "power_switch": {
                                        "hardware": {"outlet": 2},
                                    }
                                },
                                "transports": {
                                    "adb": {
                                        "serial": "127.0.0.1:5555",
                                    }
                                },
                                "screen_size": {"width": 1080, "height": 2400},
                            }
                        ]
                    },
                }
            ]
        }
        driver = local.LocalDriver(
            honeydew_config={
                "transports": {
                    "ffx": {
                        "path": "/ffx/path",
                        "subtools_search_path": "subtools/search/path",
                    },
                    "adb": {"attempts": 1},
                }
            },
            output_path="output/path",
            config_path="config/path",
        )
        ret = driver.generate_test_config()

        mock_yaml_dump.assert_called_once_with(
            {
                "TestBeds": [
                    {
                        "Name": "MyLocalTestbed",
                        "Controllers": {
                            "FuchsiaDevice": [
                                {
                                    "name": "fuchsia-1234-5678-9abc",
                                    "honeydew_config": {
                                        "auxiliary_devices": {
                                            "power_switch": {
                                                "hardware": {"outlet": 2},
                                            }
                                        },
                                        "screen_size": {
                                            "width": 1080,
                                            "height": 2400,
                                        },
                                        "transports": {
                                            "ffx": {
                                                "path": "/ffx/path",
                                                "subtools_search_path": "subtools/search/path",
                                            },
                                            "adb": {
                                                "serial": "127.0.0.1:5555",
                                                "attempts": 1,
                                            },
                                        },
                                    },
                                }
                            ]
                        },
                        "TestParams": {
                            "ffx-subtools-search-path": "subtools/search/path",
                        },
                    }
                ]
            }
        )
        self.assertEqual(ret, "yaml_str")

    @patch("builtins.print")
    @patch("mobly_driver.driver.common.read_yaml_from_file")
    def test_generate_test_config_from_file_rejects_honeydew_config_key(
        self,
        mock_read_yaml: Any,
        *unused_args: Any,
    ) -> None:
        """Test case verifying DriverException is raised when local YAML contains honeydew_config."""
        mock_read_yaml.return_value = {
            "TestBeds": [
                {
                    "Name": "MyLocalTestbed",
                    "Controllers": {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia-1234-5678-9abc",
                                "honeydew_config": {
                                    "transports": {
                                        "adb": {"serial": "127.0.0.1:5555"}
                                    }
                                },
                            }
                        ]
                    },
                }
            ]
        }
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            config_path="config/path",
        )
        with self.assertRaisesRegex(
            common.DriverException, "directly under 'FuchsiaDevice'"
        ):
            driver.generate_test_config()

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.driver.common.read_yaml_from_file")
    def test_generate_test_config_from_file_yaml_overrides_conflict(
        self,
        mock_read_yaml: Any,
        mock_yaml_dump: Any,
        *unused_args: Any,
    ) -> None:
        """Test case verifying per-device YAML value wins on conflict with warning."""
        mock_read_yaml.return_value = {
            "TestBeds": [
                {
                    "Name": "MyLocalTestbed",
                    "Controllers": {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia-1234-5678-9abc",
                                "transports": {
                                    "adb": {
                                        "serial": "127.0.0.1:5555",
                                        "attempts": 5,
                                    }
                                },
                            }
                        ]
                    },
                }
            ]
        }
        driver = local.LocalDriver(
            honeydew_config={
                "transports": {
                    "ffx": {
                        "path": "/ffx/path",
                        "subtools_search_path": "subtools/search/path",
                    },
                    "adb": {"attempts": 1},
                }
            },
            output_path="output/path",
            config_path="config/path",
        )
        with self.assertLogs(level="WARNING") as log_ctx:
            ret = driver.generate_test_config()

        self.assertIn("fuchsia-1234-5678-9abc", log_ctx.output[0])
        self.assertIn("transports.adb.attempts", log_ctx.output[0])
        mock_yaml_dump.assert_called_once_with(
            {
                "TestBeds": [
                    {
                        "Name": "MyLocalTestbed",
                        "Controllers": {
                            "FuchsiaDevice": [
                                {
                                    "name": "fuchsia-1234-5678-9abc",
                                    "honeydew_config": {
                                        "transports": {
                                            "ffx": {
                                                "path": "/ffx/path",
                                                "subtools_search_path": "subtools/search/path",
                                            },
                                            "adb": {
                                                "serial": "127.0.0.1:5555",
                                                "attempts": 5,
                                            },
                                        },
                                    },
                                }
                            ]
                        },
                        "TestParams": {
                            "ffx-subtools-search-path": "subtools/search/path",
                        },
                    }
                ]
            }
        )
        self.assertEqual(ret, "yaml_str")

    @patch("builtins.print")
    @patch(
        "mobly_driver.driver.common.read_yaml_from_file",
        side_effect=common.InvalidFormatException,
    )
    def test_generate_test_config_from_file_invalid_yaml_content_raises_exception(
        self, *unused_args: Any
    ) -> None:
        """Test case for exception being raised on invalid YAML content"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            config_path="config/path",
        )
        with self.assertRaises(common.InvalidFormatException):
            driver.generate_test_config()

    @patch("builtins.print")
    @patch(
        "mobly_driver.driver.common.read_yaml_from_file", side_effect=OSError
    )
    def test_generate_test_config_from_file_invalid_path_raises_exception(
        self, *unused_args: Any
    ) -> None:
        """Test case for exception being raised for invalid path"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            config_path="/does/not/exist",
        )
        with self.assertRaises(common.DriverException):
            driver.generate_test_config()

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(_target("dut_1"), _target("dut_2")),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_generate_test_config_from_env_success(
        self,
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        mock_yaml_dump: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for successful env config generation"""
        mock_new_tb_config.return_value = {
            "TestBeds": [
                {
                    "Name": "GeneratedLocalTestbed",
                    "Controllers": dict[str, Any](),
                }
            ]
        }
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
        )
        ret = driver.generate_test_config()

        mock_new_tb_config.assert_called_once()
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual(2, len(controllers))
        self.assertEqual([c["name"] for c in controllers], ["dut_1", "dut_2"])

        mock_yaml_dump.assert_called_once_with(
            {
                "TestBeds": [
                    {
                        "Name": "GeneratedLocalTestbed",
                        "Controllers": {},
                        "TestParams": {
                            "ffx-subtools-search-path": "subtools/search/path",
                        },
                    }
                ]
            }
        )
        self.assertEqual(ret, "yaml_str")

        mock_ffx_target_list.assert_called()

    @parameterized.expand(
        [
            (
                {
                    "label": "not_passed",
                    "target_address_type": None,
                    "want": {"device_ip_port": "[::1]:8022"},
                },
            ),
            (
                {
                    "label": "valid_value_as_ip_address",
                    "target_address_type": "ip",
                    "want": {"device_ip_port": "[::1]:8022"},
                },
            ),
            (
                {
                    "label": "valid_value_as_usb_address",
                    "target_address_type": "usb",
                    "want": {"device_usb": "usb:cid:42"},
                },
            ),
        ],
        name_func=_custom_test_name_func,
    )
    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(
            _target("dut_1", serial="1234", usb_address=_USB_ADDRESS)
        ),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_target_address_type_arg_success(
        self,
        parameterized_dict: dict[str, Any],
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for target_address_type argument's success case"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            target_address_type=parameterized_dict["target_address_type"],
        )
        ret = driver.generate_test_config()

        mock_new_tb_config.assert_called_once()
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual(
            controllers,
            [
                {
                    "type": "FuchsiaDevice",
                    "name": "dut_1",
                    "device_serial": "1234",
                    **parameterized_dict["want"],
                }
            ],
        )
        self.assertEqual(ret, "yaml_str")
        # Serial and addresses come from the single `ffx target list` call.
        mock_ffx_target_list.assert_called_once()

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(
            _target("dut_1", ssh_address=None, usb_address=_USB_ADDRESS)
        ),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_target_without_ip_falls_back_to_usb(
        self,
        mock_new_tb_config: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for a USB-only target when no address type is given"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
        )
        driver.generate_test_config()

        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual(controllers[0]["device_usb"], "usb:cid:42")
        self.assertNotIn("device_ip_port", controllers[0])
        self.assertNotIn("device_serial", controllers[0])

    @parameterized.expand(
        [
            ("ip_type_without_ip", "ip", None, _USB_ADDRESS),
            ("usb_type_without_usb", "usb", _SSH_ADDRESS, None),
            ("no_type_without_any_address", None, None, None),
        ]
    )
    @patch("builtins.print")
    @patch("mobly_driver.api.api_ffx.FfxClient.target_list", autospec=True)
    def test_target_without_wanted_address_raises_exception(
        self,
        unused_name: str,
        target_address_type: str | None,
        ssh_address: api_ffx.TargetSshAddress | None,
        usb_address: api_ffx.TargetUsbAddress | None,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for a target lacking the requested address type"""
        mock_ffx_target_list.return_value = _target_list(
            _target("dut_1", ssh_address=ssh_address, usb_address=usb_address)
        )
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            target_address_type=target_address_type,
        )
        with self.assertRaisesRegex(
            common.DriverException, "dut_1 has no .* address"
        ):
            driver.generate_test_config()

    def test_target_address_type_arg_exception(
        self,
    ) -> None:
        """Test case for target_address_type argument's failure case"""
        with self.assertRaises(ValueError):
            local.LocalDriver(
                honeydew_config=_HONEYDEW_CONFIG,
                output_path="output/path",
                target_address_type="invalid",
            )

    @parameterized.expand(
        [
            ("default target set, test all targets", True),
            ("no default target, test all targets", False),
        ]
    )
    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.api.api_ffx.FfxClient.target_list", autospec=True)
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_multi_device_config_generation(
        self,
        unused_name: str,
        first_is_default: bool,
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for multi-device config generation."""
        mock_ffx_target_list.return_value = _target_list(
            _target("dut_1", is_default=first_is_default), _target("dut_2")
        )

        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            multi_device=True,
        )
        ret = driver.generate_test_config()

        mock_new_tb_config.assert_called()
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual([c["name"] for c in controllers], ["dut_1", "dut_2"])
        self.assertEqual(ret, "yaml_str")

        mock_ffx_target_list.assert_called()

    @parameterized.expand(
        [
            ("default target set, test default target", True, ["dut_1"]),
            ("no default target, test all targets", False, ["dut_1", "dut_2"]),
        ]
    )
    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch("mobly_driver.api.api_ffx.FfxClient.target_list", autospec=True)
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_single_device_config_generation(
        self,
        unused_name: str,
        first_is_default: bool,
        want_nodes: list[str],
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for single-device config generation."""
        mock_ffx_target_list.return_value = _target_list(
            _target("dut_1", is_default=first_is_default), _target("dut_2")
        )

        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            multi_device=False,
        )
        ret = driver.generate_test_config()

        mock_new_tb_config.assert_called()
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual([c["name"] for c in controllers], want_nodes)
        self.assertEqual(ret, "yaml_str")

        mock_ffx_target_list.assert_called()

    @patch("builtins.print")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(),
    )
    @patch.object(local, "time", autospec=True)
    def test_config_generation_no_devices_raises_exception(
        self,
        mock_time: Any,
        mock_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for exception being raised when no devices are found"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
        )
        with self.assertRaises(common.DriverException):
            driver.generate_test_config()
        self.assertEqual(mock_target_list.call_count, 10)
        self.assertEqual(mock_time.sleep.call_args_list, [call(2)] * 10)

    @patch("builtins.print")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        side_effect=api_ffx.CommandException(),
        autospec=True,
    )
    @patch.object(local, "time", autospec=True)
    def test_generate_test_config_from_env_discovery_failure_raises_exception(
        self,
        mock_time: Any,
        mock_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for exception being raised from discovery failure"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
        )
        with self.assertRaises(common.DriverException):
            driver.generate_test_config()
        self.assertEqual(mock_target_list.call_count, 10)
        self.assertEqual(mock_time.sleep.call_args_list, [call(2)] * 10)

    @parameterized.expand(
        [
            ("Invalid JSON str", b""),
            ("No devices JSON str", b"[]"),
            ("Empty device JSON str", b"[{}]"),
        ]
    )
    @patch("builtins.print")
    @patch("subprocess.check_output", autospec=True)
    @patch.object(local, "time", autospec=True)
    def test_generate_test_config_from_env_discovery_output_raises_exception(
        self,
        unused_name: str,
        discovery_output: bytes,
        mock_time: Any,
        mock_check_output: Any,
        unused_print: Any,
    ) -> None:
        """Test case for exception being raised from invalid discovery output"""
        mock_check_output.return_value = discovery_output
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
        )
        with self.assertRaises(common.DriverException):
            driver.generate_test_config()
        self.assertEqual(mock_check_output.call_count, 10)
        self.assertEqual(mock_time.sleep.call_args_list, [call(2)] * 10)

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(_target("dut_1")),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_generate_test_config_with_ap_ip_success(
        self,
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for successful config generation with AP IP"""
        with patch("os.path.exists", return_value=True):
            driver = local.LocalDriver(
                honeydew_config=_HONEYDEW_CONFIG,
                output_path="output/path",
                ap_ip="192.168.1.1",
            )
            ret = driver.generate_test_config()

            mock_new_tb_config.assert_called_once()
            controllers = mock_new_tb_config.call_args.kwargs[
                "mobly_controllers"
            ]
            self.assertEqual(2, len(controllers))
            self.assertEqual(
                [c.get("name") or c.get("ip") for c in controllers],
                ["dut_1", "192.168.1.1"],
            )
            self.assertEqual(controllers[1].get("model"), "OpenWrtOne")
            self.assertTrue(
                controllers[1]
                .get("ssh_key", "")
                .endswith("openwrt_testing_rsa")
            )
            self.assertEqual(ret, "yaml_str")

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(_target("dut_1")),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_generate_test_config_with_ap_full_success(
        self,
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for successful config generation with full AP args"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            ssh_path="/path/to/ssh",
            ap_ip="192.168.1.1",
            ap_ssh_port=2222,
            ap_ssh_key="/path/to/key",
        )
        driver.generate_test_config()

        mock_new_tb_config.assert_called_once()
        self.assertEqual(
            mock_new_tb_config.call_args.kwargs["ssh_path"], "/path/to/ssh"
        )
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual(2, len(controllers))
        ap_config = controllers[1]
        self.assertEqual(ap_config["ip"], "192.168.1.1")
        self.assertEqual(ap_config["port"], 2222)
        self.assertEqual(ap_config["ssh_key"], "/path/to/key")
        self.assertEqual(ap_config["model"], "OpenWrtOne")

    @patch("builtins.print")
    @patch("yaml.dump", return_value="yaml_str")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(_target("dut_1")),
    )
    @patch("mobly_driver.api.api_mobly.new_testbed_config", autospec=True)
    def test_generate_test_config_with_ssh_key_success(
        self,
        mock_new_tb_config: Any,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for successful config generation with Fuchsia ssh_key"""
        driver = local.LocalDriver(
            honeydew_config=_HONEYDEW_CONFIG,
            output_path="output/path",
            ssh_key="/path/to/fuchsia/key",
        )
        driver.generate_test_config()

        mock_new_tb_config.assert_called_once()
        controllers = mock_new_tb_config.call_args.kwargs["mobly_controllers"]
        self.assertEqual(1, len(controllers))
        fx_config = controllers[0]
        self.assertEqual(fx_config["name"], "dut_1")
        self.assertEqual(fx_config["ssh_key"], "/path/to/fuchsia/key")

    @patch("builtins.print")
    @patch(
        "mobly_driver.api.api_ffx.FfxClient.target_list",
        autospec=True,
        return_value=_target_list(_target("dut_1")),
    )
    def test_generate_test_config_with_ap_ip_no_key_raises_exception(
        self,
        mock_ffx_target_list: Any,
        *unused_args: Any,
    ) -> None:
        """Test case for exception when AP key is missing"""
        with patch("os.path.exists", return_value=False):
            driver = local.LocalDriver(
                honeydew_config=_HONEYDEW_CONFIG,
                output_path="output/path",
                ap_ip="192.168.1.1",
            )
            with self.assertRaises(common.DriverException):
                driver.generate_test_config()
