# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for Mobly driver's api_mobly.py."""

import copy
import json
import os
import tempfile
import unittest
from tempfile import NamedTemporaryFile
from typing import Any
from unittest import mock

from mobly import config_parser, keys
from mobly_driver.api import api_mobly
from parameterized import param, parameterized

_HONEYDEW_CONFIG: dict[str, Any] = {
    "transports": {
        "ffx": {
            "path": "/ffx/path",
            "subtools_search_path": "subtools/search/path",
        }
    }
}


class ApiMoblyTest(unittest.TestCase):
    """API Mobly tests"""

    def test_get_latest_test_output_dir_symlink_path_success(self) -> None:
        """Test case to ensure test output symlink is returned"""
        api_mobly.get_latest_test_output_dir_symlink_path("output_path", "tb")

    @parameterized.expand(
        [
            ("Output path is empty", "", "tb"),
            ("Testbed name is empty", "ouput_path", ""),
        ]
    )
    def test_get_latest_test_output_dir_symlink_path_raises_exception(
        self, unused_name: str, output_path: str, tb_name: str
    ) -> None:
        """Test case to ensure exception is raised on test output path errors"""
        with self.assertRaises(api_mobly.ApiException):
            api_mobly.get_latest_test_output_dir_symlink_path(
                output_path, tb_name
            )

    def test_get_result_path_success(self) -> None:
        """Test case to ensure test result symlink is returned"""
        api_mobly.get_result_path("output_path", "tb")

    @parameterized.expand(
        [
            ("Output path is empty", "", "tb"),
            ("Testbed name is empty", "ouput_path", ""),
        ]
    )
    def test_get_get_result_path_raises_exception(
        self, unused_name: str, output_path: str, tb_name: str
    ) -> None:
        """Test case to ensure exception is raised on test result path errors"""
        with self.assertRaises(api_mobly.ApiException):
            api_mobly.get_result_path(output_path, tb_name)

    @parameterized.expand(
        [
            param(
                "success_empty_controllers_empty_params",
                override_args={
                    "mobly_controllers": [],
                    "test_params_dict": {},
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {"Controllers": {}, "Name": "tb_name", "TestParams": {}}
                    ],
                },
            ),
            param(
                "success_valid_controllers_valid_params",
                override_args={
                    "mobly_controllers": [
                        {"type": "FuchsiaDevice", "nodename": "fuchsia_abcd"}
                    ],
                    "test_params_dict": {"param": "value"},
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_abcd",
                                    }
                                ]
                            },
                            "Name": "tb_name",
                            "TestParams": {"param": "value"},
                        }
                    ],
                },
            ),
            param(
                "success_multiple_controllers_same_type",
                override_args={
                    "mobly_controllers": [
                        {"type": "FuchsiaDevice", "nodename": "fuchsia_abcd"},
                        {"type": "FuchsiaDevice", "nodename": "fuchsia_bcde"},
                    ]
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_abcd",
                                    },
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_bcde",
                                    },
                                ]
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_multiple_controllers_different_types",
                override_args={
                    "mobly_controllers": [
                        {"type": "FuchsiaDevice", "nodename": "fuchsia_abcd"},
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "user": "root",
                            "ssh_key": "some/key/path",
                        },
                    ],
                    "ssh_path": "some/ssh_binary/path",
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "ssh_binary_path": "some/ssh_binary/path",
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_abcd",
                                    }
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_controller_with_translation_map",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "FuchsiaDevice",
                            "nodename": "fuchsia_abcd",
                        },
                    ],
                    "botanist_honeydew_map": {
                        "nodename": "name",
                    },
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "name": "fuchsia_abcd",
                                    }
                                ]
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_ssh_config",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "user": "root",
                            "ssh_key": "some/key/path",
                        },
                    ],
                    "ssh_path": "some/ssh_binary/path",
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "ssh_binary_path": "some/ssh_binary/path",
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_defaults_user_and_wan_interface",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "ssh_key": "some/key/path",
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_optional_fields",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "port": 2222,
                            "user": "root",
                            "ssh_key": "some/key/path",
                            "nodename": "access-point-1234-5678-9abc",
                            "wan_interface": "eth0",
                            "pdu": {"ip": "192.168.42.23", "port": 1},
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "nodename": "access-point-1234-5678-9abc",
                                        "wan_interface": "eth0",
                                        "pdu": {
                                            "ip": "192.168.42.23",
                                            "port": 1,
                                        },
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "port": 2222,
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_openwrt_one",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "user": "root",
                            "ssh_key": "some/key/path",
                            "model": "OpenWrtOne",
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "OpenWrtAP": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_with_attenuator",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "user": "root",
                            "ssh_key": "some/key/path",
                            "attenuator": {"ip": "192.168.42.15"},
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "Attenuator": [
                                            {
                                                "Address": "192.168.42.15",
                                                "attenuator_ports_wifi_2g": [
                                                    1,
                                                    2,
                                                    3,
                                                    4,
                                                ],
                                                "attenuator_ports_wifi_5g": [
                                                    1,
                                                    2,
                                                    3,
                                                    4,
                                                ],
                                            }
                                        ],
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                                "Attenuator": [
                                    {
                                        "Model": "minicircuits",
                                        "InstrumentCount": 4,
                                        "Address": "192.168.42.15",
                                        "Protocol": "http",
                                        "Port": 80,
                                    }
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_iperf_server",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "IPerfServer",
                            "ip": "192.168.42.11",
                            "user": "pi",
                            "ssh_key": "some/key/path",
                            "test_interface": "eth0",
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "IPerfServer": [
                                    {
                                        "port": 5201,
                                        "test_interface": "eth0",
                                        "use_killall": True,
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "user": "pi",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_access_point_ssh_config_no_ssh_path",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "AccessPoint",
                            "ip": "192.168.42.11",
                            "user": "root",
                            "ssh_key": "some/key/path",
                        },
                    ],
                    "ssh_path": None,
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "AccessPoint": [
                                    {
                                        "allow_regdb_bypass": False,
                                        "wan_interface": "eth0",
                                        "ssh_config": {
                                            "host": "192.168.42.11",
                                            "user": "root",
                                            "identity_file": "some/key/path",
                                        },
                                    },
                                ],
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_valid_controllers_monsoon",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "FuchsiaDevice",
                            "nodename": "fuchsia_abcd",
                            "monsoon": {"sernum": "123456"},
                        }
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_abcd",
                                        "monsoon": {
                                            "sernum": "123456",
                                        },
                                    }
                                ]
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
            param(
                "success_valid_controllers_usb_socket_path",
                override_args={
                    "mobly_controllers": [
                        {
                            "type": "FuchsiaDevice",
                            "nodename": "fuchsia_usb",
                            "device_usb": "usb:cid:7",
                            "usb_socket_path": "/tmp/ffx_usb_driver_socketpath",
                        },
                        {
                            "type": "FuchsiaDevice",
                            "nodename": "fuchsia_ip",
                        },
                    ],
                },
                expected_config_obj={
                    "MoblyParams": {"LogPath": "output_path"},
                    "TestBeds": [
                        {
                            "Controllers": {
                                "FuchsiaDevice": [
                                    {
                                        "honeydew_config": {
                                            "transports": {
                                                "ffx": {
                                                    "path": "/ffx/path",
                                                    "subtools_search_path": "subtools/search/path",
                                                    "usb_socket_path": "/tmp/ffx_usb_driver_socketpath",
                                                }
                                            }
                                        },
                                        "nodename": "fuchsia_usb",
                                        "device_usb": "usb:cid:7",
                                    },
                                    {
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                        "nodename": "fuchsia_ip",
                                    },
                                ]
                            },
                            "Name": "tb_name",
                            "TestParams": {},
                        }
                    ],
                },
            ),
        ]
    )
    def test_new_testbed_config(
        self,
        unused_name: str,
        override_args: dict[str, Any],
        expected_config_obj: dict[str, Any],
    ) -> None:
        """Test case for new testbed config generation"""
        config_obj = api_mobly.new_testbed_config(
            testbed_name=override_args.get("testbed_name", "tb_name"),
            output_path=override_args.get("output_path", "output_path"),
            honeydew_config=_HONEYDEW_CONFIG,
            mobly_controllers=override_args.get("mobly_controllers", []),
            test_params_dict=override_args.get("test_params_dict", {}),
            botanist_honeydew_map=override_args.get(
                "botanist_honeydew_map", {}
            ),
            ssh_path=override_args.get("ssh_path", None),
        )
        self.assertEqual(config_obj, expected_config_obj)

        with NamedTemporaryFile(mode="w") as config_fh:
            config_fh.write(json.dumps(config_obj))
            config_fh.flush()
            # Assert that no exceptions are raised.
            config_parser.load_test_config_file(config_fh.name)

    @parameterized.expand(
        [
            ("success_empty_config", {}, {}),
            (
                "success_empty_controllers",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {},
                        },
                    ],
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {},
                        },
                    ]
                },
            ),
            (
                "success_valid_controllers",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [{"nodename": "fuchsia_abcd"}]
                            },
                        }
                    ]
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                    }
                                ]
                            },
                        }
                    ]
                },
            ),
            (
                "success_top_level_honeydew_keys_folded_and_merged",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "ssh_key": "/path/to/key",
                                        "auxiliary_devices": {
                                            "power_switch": {
                                                "hardware": {"outlet": 2}
                                            }
                                        },
                                        "affordances": {
                                            "bluetooth": {
                                                "implementation": "fuchsia-controller"
                                            }
                                        },
                                        "transports": {
                                            "ffx": {
                                                "logs_level": "debug",
                                            },
                                            "adb": {
                                                "serial": "127.0.0.1:5555",
                                                "attempts": 5,
                                            },
                                        },
                                        "screen_size": {
                                            "width": 1080,
                                            "height": 2400,
                                        },
                                        "configure_on_boot": False,
                                    }
                                ]
                            },
                        }
                    ]
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "ssh_key": "/path/to/key",
                                        "honeydew_config": {
                                            "auxiliary_devices": {
                                                "power_switch": {
                                                    "hardware": {"outlet": 2}
                                                }
                                            },
                                            "affordances": {
                                                "bluetooth": {
                                                    "implementation": "fuchsia-controller"
                                                }
                                            },
                                            "transports": {
                                                "ffx": {
                                                    "path": "/ffx/path",
                                                    "subtools_search_path": "subtools/search/path",
                                                    "logs_level": "debug",
                                                },
                                                "adb": {
                                                    "serial": "127.0.0.1:5555",
                                                    "attempts": 5,
                                                },
                                            },
                                            "screen_size": {
                                                "width": 1080,
                                                "height": 2400,
                                            },
                                            "configure_on_boot": False,
                                        },
                                    }
                                ]
                            },
                        }
                    ]
                },
            ),
            (
                "success_none_top_level_sections_dropped",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "auxiliary_devices": None,
                                        "transports": None,
                                    }
                                ]
                            },
                        }
                    ]
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                    }
                                ]
                            },
                        }
                    ]
                },
            ),
            (
                "success_multiple_controllers_same_type",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {"nodename": "fuchsia_abcd"},
                                    {"nodename": "fuchsia_bcde"},
                                ]
                            },
                        }
                    ]
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                    },
                                    {
                                        "nodename": "fuchsia_bcde",
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                    },
                                ]
                            },
                        }
                    ]
                },
            ),
            (
                "success_multiple_controllers_different_types",
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [{"nodename": "fuchsia_abcd"}],
                                "AccessPoint": [{"ip_addr": "1.1.1.1"}],
                            },
                        }
                    ]
                },
                {
                    keys.Config.key_testbed.value: [
                        {
                            keys.Config.key_testbed_name.value: "testbed",
                            keys.Config.key_testbed_controllers.value: {
                                "FuchsiaDevice": [
                                    {
                                        "nodename": "fuchsia_abcd",
                                        "honeydew_config": _HONEYDEW_CONFIG,
                                    }
                                ],
                                "AccessPoint": [{"ip_addr": "1.1.1.1"}],
                            },
                        }
                    ]
                },
            ),
        ]
    )
    def test_set_honeydew_config(
        self,
        unused_name: str,
        config_obj: dict[str, Any],
        transformed_config_obj: dict[str, Any],
    ) -> None:
        """Test case for mutating honeydew_config in FuchsiaDevice config"""
        new_config_obj = copy.deepcopy(config_obj)
        api_mobly.set_honeydew_config(new_config_obj, _HONEYDEW_CONFIG)
        self.assertDictEqual(new_config_obj, transformed_config_obj)

    def test_set_honeydew_config_rejects_yaml_honeydew_config(self) -> None:
        """Verifies ApiException is raised when local YAML includes honeydew_config."""
        mobly_config: dict[str, Any] = {
            keys.Config.key_testbed.value: [
                {
                    keys.Config.key_testbed_name.value: "testbed",
                    keys.Config.key_testbed_controllers.value: {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia_1",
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

        with self.assertRaisesRegex(
            api_mobly.ApiException,
            "directly under 'FuchsiaDevice'",
        ):
            api_mobly.set_honeydew_config(mobly_config, _HONEYDEW_CONFIG)

    def test_set_honeydew_config_yaml_overrides_conflict_with_warning(
        self,
    ) -> None:
        """Verifies per-device local YAML overrides conflicting key and logs a warning."""
        passed_honeydew_config: dict[str, Any] = {
            "affordances": {"bluetooth": {"implementation": "fc"}},
            "transports": {
                "ffx": {"path": "/ffx/path"},
                "adb": {"attempts": 1},
            },
        }
        mobly_config: dict[str, Any] = {
            keys.Config.key_testbed.value: [
                {
                    keys.Config.key_testbed_name.value: "testbed",
                    keys.Config.key_testbed_controllers.value: {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia_1",
                                "transports": {
                                    "adb": {
                                        "serial": "127.0.0.1:5555",
                                        "attempts": 5,
                                    }
                                },
                            },
                            {
                                "name": "fuchsia_2",
                                "transports": {
                                    "adb": {"serial": "127.0.0.1:5557"}
                                },
                            },
                        ]
                    },
                }
            ]
        }

        with self.assertLogs(api_mobly._LOGGER, level="WARNING") as log_ctx:
            api_mobly.set_honeydew_config(mobly_config, passed_honeydew_config)

        self.assertEqual(len(log_ctx.output), 1)
        self.assertIn("fuchsia_1", log_ctx.output[0])
        self.assertIn("transports.adb.attempts", log_ctx.output[0])
        self.assertIn(
            "python_mobly_test honeydew_config (1)", log_ctx.output[0]
        )
        self.assertIn("local testbed YAML (5)", log_ctx.output[0])
        self.assertIn("Using local testbed YAML value (5)", log_ctx.output[0])

        devices = mobly_config[keys.Config.key_testbed.value][0][
            keys.Config.key_testbed_controllers.value
        ]["FuchsiaDevice"]
        self.assertEqual(
            devices[0],
            {
                "name": "fuchsia_1",
                "honeydew_config": {
                    "affordances": {"bluetooth": {"implementation": "fc"}},
                    "transports": {
                        "ffx": {"path": "/ffx/path"},
                        "adb": {
                            "serial": "127.0.0.1:5555",
                            "attempts": 5,
                        },
                    },
                },
            },
        )
        self.assertEqual(
            devices[1],
            {
                "name": "fuchsia_2",
                "honeydew_config": {
                    "affordances": {"bluetooth": {"implementation": "fc"}},
                    "transports": {
                        "ffx": {"path": "/ffx/path"},
                        "adb": {
                            "serial": "127.0.0.1:5557",
                            "attempts": 1,
                        },
                    },
                },
            },
        )
        # Verify devices do not share nested dictionary references.
        devices[0]["honeydew_config"]["transports"]["ffx"]["path"] = "/mutated"
        self.assertEqual(
            devices[1]["honeydew_config"]["transports"]["ffx"]["path"],
            "/ffx/path",
        )
        self.assertEqual(
            passed_honeydew_config["transports"]["ffx"]["path"],
            "/ffx/path",
        )

    def test_set_honeydew_config_same_value_no_warning(self) -> None:
        """Verifies matching values in both sources do not emit a conflict warning."""
        passed_honeydew_config: dict[str, Any] = {
            "transports": {
                "ffx": {"path": "/ffx/path"},
                "adb": {"attempts": 1},
            },
        }
        mobly_config: dict[str, Any] = {
            keys.Config.key_testbed.value: [
                {
                    keys.Config.key_testbed_name.value: "testbed",
                    keys.Config.key_testbed_controllers.value: {
                        "FuchsiaDevice": [
                            {
                                "name": "fuchsia_1",
                                "transports": {"adb": {"attempts": 1}},
                            }
                        ]
                    },
                }
            ]
        }

        with self.assertNoLogs(api_mobly._LOGGER, level="WARNING"):
            api_mobly.set_honeydew_config(mobly_config, passed_honeydew_config)

        device = mobly_config[keys.Config.key_testbed.value][0][
            keys.Config.key_testbed_controllers.value
        ]["FuchsiaDevice"][0]
        self.assertEqual(
            device["honeydew_config"]["transports"]["adb"]["attempts"], 1
        )

    @parameterized.expand(
        [
            # (name, config_dict, params_dict, expected_config_dict)
            (
                "Single-testbed config with params",
                {"TestBeds": [{"Name": "tb_1"}]},
                {"param_1": "val_1"},
                {
                    "TestBeds": [
                        {"Name": "tb_1", "TestParams": {"param_1": "val_1"}}
                    ]
                },
            ),
            (
                "Multi-testbed config with params",
                {"TestBeds": [{"Name": "tb_1"}, {"Name": "tb_2"}]},
                {"param_1": "val_1"},
                {
                    "TestBeds": [
                        {"Name": "tb_1", "TestParams": {"param_1": "val_1"}},
                        {"Name": "tb_2", "TestParams": {"param_1": "val_1"}},
                    ]
                },
            ),
            (
                "Empty params",
                {"TestBeds": [{"Name": "tb_1"}]},
                {},
                {"TestBeds": [{"Name": "tb_1", "TestParams": {}}]},
            ),
            (
                "None params",
                {"TestBeds": [{"Name": "tb_1"}]},
                None,
                {"TestBeds": [{"Name": "tb_1", "TestParams": None}]},
            ),
        ]
    )
    def test_get_config_with_test_params_success(
        self,
        unused_name: str,
        config_dict: dict[str, Any],
        params_dict: dict[str, Any],
        expected_config_dict: dict[str, Any],
    ) -> None:
        """Test case for testbed config with params"""
        ret = api_mobly.get_config_with_test_params(config_dict, params_dict)
        self.assertDictEqual(ret, expected_config_dict)

    @parameterized.expand(
        [
            ("Config is None", None),
            ("Config is empty", {}),
        ]
    )
    def test_get_config_with_test_params_raises_exception(
        self, unused_name: str, config_dict: dict[str, Any]
    ) -> None:
        """Test case for exceptions in testbed config generation"""
        with self.assertRaises(api_mobly.ApiException):
            api_mobly.get_config_with_test_params(config_dict, {})

    def test_new_testbed_config_unwritable_shared_data(self) -> None:
        """An unwritable shared_data falls back to the run's output directory."""
        with tempfile.TemporaryDirectory() as root:
            shared_data = os.path.join(root, "botanist_shared")
            output_path = os.path.join(root, "output")
            os.makedirs(shared_data)
            os.makedirs(output_path)

            def access(path: str, mode: int) -> bool:
                return path != shared_data

            controllers = [
                {
                    "type": "FuchsiaDevice",
                    "nodename": "fuchsia_abcd",
                    "shared_data": shared_data,
                }
            ]
            with mock.patch.object(
                api_mobly, "os", autospec=True, spec_set=True
            ) as mock_os:
                mock_os.path = os.path
                mock_os.W_OK = os.W_OK
                mock_os.access.side_effect = access
                config_obj = api_mobly.new_testbed_config(
                    testbed_name="tb_name",
                    output_path=output_path,
                    honeydew_config=_HONEYDEW_CONFIG,
                    mobly_controllers=controllers,
                    test_params_dict={},
                    botanist_honeydew_map={},
                )
            device = config_obj["TestBeds"][0]["Controllers"]["FuchsiaDevice"][
                0
            ]
            self.assertEqual(
                device["honeydew_config"]["transports"]["ffx"]["shared_data"],
                os.path.join(output_path, "shared_data"),
            )

    @mock.patch.object(api_mobly, "os", autospec=True, spec_set=True)
    def test_new_testbed_config_raises_without_writable_shared_data(
        self, mock_os: mock.Mock
    ) -> None:
        """Without a writable shared_data or output path, there's no registry
        directory for this run, so config generation fails instead of falling
        back to a directory shared with other runs."""
        mock_os.path = os.path
        mock_os.W_OK = os.W_OK
        mock_os.access.return_value = False
        controllers = [
            {
                "type": "FuchsiaDevice",
                "nodename": "fuchsia_abcd",
                "shared_data": "/unwritable/shared_data",
            }
        ]
        with self.assertRaises(api_mobly.ApiException):
            api_mobly.new_testbed_config(
                testbed_name="tb_name",
                output_path="/unwritable/output",
                honeydew_config=_HONEYDEW_CONFIG,
                mobly_controllers=controllers,
                test_params_dict={},
                botanist_honeydew_map={},
            )
        mock_os.access.assert_called()
