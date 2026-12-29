# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains all Mobly APIs used in Mobly Driver."""

import copy
import logging
import os
from collections.abc import Mapping
from typing import Any

from mobly import keys, records
from mobly_driver.api import api_infra

_LOGGER: logging.Logger = logging.getLogger(__name__)

LATEST_RES_SYMLINK_NAME: str = "latest"

# Fuchsia-specific keys and values used in Mobly configs.
# Defined and used in
# https://osscs.corp.google.com/fuchsia/fuchsia/+/main:src/testing/end_to_end/mobly_controller/fuchsia_device.py
MOBLY_CONTROLLER_FUCHSIA_DEVICE: str = "FuchsiaDevice"
SSH_PATH_KEY: str = "ssh_binary_path"
SSH_CONFIG_KEY: str = "ssh_config"
SSH_HOST_KEY: str = "host"
SSH_PORT_KEY: str = "port"
SSH_USER_KEY: str = "user"
SSH_IDENTITY_FILE_KEY: str = "identity_file"
HONEYDEW_CONFIG_KEY: str = "honeydew_config"
ALLOW_REGDB_BYPASS: str = "allow_regdb_bypass"

# FuchsiaDevice keys owned by mobly_controller/fuchsia_device.py rather than
# Honeydew's `honeydew_config`. Any other key placed directly under
# `FuchsiaDevice` in a local testbed YAML is folded into `honeydew_config`.
# LINT.IfChange(fuchsia_device_controller_keys)
_FUCHSIA_DEVICE_CONTROLLER_KEYS: frozenset[str] = frozenset(
    {
        "name",
        "nodename",
        "device_serial",
        "device_ip_port",
        "device_usb",
        "ipv4",
        "ipv6",
        "serial_socket",
        "ssh_key",
        "ssh_private_key",
    }
)
# LINT.ThenChange(//src/testing/end_to_end/mobly_controller/fuchsia_device.py:parse_device_config)


MoblyConfigComponent = dict[str, Any]


class ApiException(Exception):
    pass


def get_latest_test_output_dir_symlink_path(
    mobly_output_path: str, testbed_name: str
) -> str:
    """Returns the absolute path to the Mobly testbed's latest output directory.

    Args:
        mobly_output_path: absolute path to Mobly's top-level output directory.
        testbed_name: Mobly testbed name that corresponds to the test output.

    Raises:
      ApiException if arguments are invalid.

    Returns:
      The absolute path to a Mobly testbed's test output directory.
    """
    if not mobly_output_path or not testbed_name:
        raise ApiException("Arguments must be non-empty.")
    return os.path.join(
        mobly_output_path, testbed_name, LATEST_RES_SYMLINK_NAME
    )


def get_result_path(mobly_output_path: str, testbed_name: str) -> str:
    """Returns the absolute path to the Mobly test result file.

    Args:
        mobly_output_path: absolute path to Mobly's top-level output directory.
        testbed_name: Mobly testbed name that corresponds to the test output.

    Raises:
      ApiException if arguments are invalid.

    Returns:
      The absolute path to a Mobly test result file.
    """
    if not mobly_output_path or not testbed_name:
        raise ApiException("Arguments must be non-empty.")
    return os.path.join(
        get_latest_test_output_dir_symlink_path(
            mobly_output_path, testbed_name
        ),
        records.OUTPUT_FILE_SUMMARY,
    )


# TODO(https://fxbug.dev/42070262) - Update |controllers| type to use Honeydew's
# definition. When Honeydew's Mobly device class is available, we
# should use that class as the Pytype to reduce the chance of controller
# instantiation error.
def new_testbed_config(
    testbed_name: str,
    output_path: str,
    honeydew_config: dict[str, Any],
    mobly_controllers: list[dict[str, Any]],
    test_params_dict: MoblyConfigComponent,
    botanist_honeydew_map: dict[str, str],
    ssh_path: str | None = None,
) -> MoblyConfigComponent:
    """Returns a Mobly testbed config which is required for running Mobly tests.

        This method expects the |controller| object to follow the schema of
        tools/botanist/targets/target.go's |FuchsiaTestbedConfig| struct or the
        tools/botanist/targets/auxiliary.go's |Auxiliary| struct.

    # LINT.IfChange
    # Example |mobly_controllers|:
    #    [{
    #       "type": "FuchsiaDevice",
    #       "nodename":"fuchsia-54b2-030e-eb19",
    #       "ipv4":"192.168.42.112",
    #       "ipv6":"",
    #       "device_serial":"3676a5a3",
    #       "serial_socket":"/tmp/fuchsia-54b2-030e-eb19_mux",
    #       "ssh_key":"/etc/botanist/keys/pkey_infra",
    #       "shared_data":"/etc/botanist/shared_data",
    #       "device_usb":"usb:cid:7",
    #       "usb_socket_path":"/tmp/ffx_usb_driver_socketpath"
    #    },
    # LINT.ThenChange(//tools/botanist/targets/target.go)
           {
              "type": "AccessPoint",
              "ip": "192.168.42.11",
              "mac": "98:de:d0:81:cf:30",
              "pdu": {
                  "ip": "192.168.42.23",
                  "mac": "0c:73:eb:b0:86:fa",
                  "port": 1
              },
              "nodename": "access-point-1234-5678-9abc",
              "ssh_key": "/etc/botanist/keys/chrome_os_testing_rsa",
              "user": "root",
              "wan_interface": "eth0"
            }]

        Example output:
           {
              "TestBeds": [
                {
                  "Name": "LocalTestbed",
                  "Controllers": {
                    "FuchsiaDevice": [
                      {
                        "name":"fuchsia-54b2-030e-eb19",
                        "ipv4":"192.168.42.112",
                        "ipv6":"",
                        "serial_socket":"/tmp/fuchsia-54b2-030e-eb19_mux",
                        "config": {
                          "transports": {
                            "ffx": {
                              "path":"/path/to/ffx",
                              "subtools_search_path":"/path/to/ffx/subtools",
                              "shared_data":"/etc/botanist/shared_data"
                            }
                          }
                        }
                      }
                    ],
                    "AccessPoint": [
                      {
                        "nodename": "access-point-1234-5678-9abc",
                        "wan_interface": "eth0",
                        "ssh_config": {
                          "ssh_binary_path": host_x64/test_data/src/testing/end_to_end/antlion/tests/wlan_policy/hidden_networks_test/ssh
                          "host": "192.168.42.11",
                          "user": "root",
                          "identity_file": "/etc/botanist/keys/chrome_os_testing_rsa"
                        }
                      }
                    ]
                  },
                  "TestParams": {
                    "test_dir": "/tmp/out"
                  }
                }
              ]
            }

        Args:
            testbed_name: Mobly testbed name to use.
            output_path: absolute path to Mobly's top-level output directory.
            honeydew_config: Honeydew configuration.
            mobly_controllers: List of Mobly controller objects.
            test_params_dict: Mobly testbed params dictionary.
            botanist_honeydew_map: Dictionary that maps Botanist config names to
                                   Honeydew config names.
            ssh_path: absolute path to the SSH binary or None for local test case.
        Returns:
          A Mobly Config that corresponds to the user-specified arguments.

        Raises:
          ApiException if a FuchsiaDevice controller's shared_data directory
            and output_path are both unwritable.
    """
    controllers: dict[str, list[dict[str, Any]]] = {}
    for controller in mobly_controllers:
        controller_type = controller["type"]
        del controller["type"]
        if api_infra.FUCHSIA_DEVICE == controller_type:
            # Add the "honeydew_config" field for every Fuchsia device, if exists.
            controller[HONEYDEW_CONFIG_KEY] = copy.deepcopy(honeydew_config)

            # Propagate shared_data to the ffx transport config
            if "shared_data" in controller:
                shared_data = controller.pop("shared_data")

                # If shared_data doesn't exist, check if its nearest existing parent is writable.
                # If it exists, check if it is writable.
                path_to_check = shared_data
                while path_to_check and not os.path.exists(path_to_check):
                    path_to_check = os.path.dirname(path_to_check)

                is_writable = path_to_check and os.access(
                    path_to_check, os.W_OK
                )

                if not is_writable:
                    original_shared_data = shared_data
                    output_path_parent = output_path
                    while output_path_parent and not os.path.exists(
                        output_path_parent
                    ):
                        output_path_parent = os.path.dirname(output_path_parent)
                    # shared_data holds the run's target registry, so it must
                    # belong to this run: a directory shared between runs, such
                    # as one under /tmp, could hold other runs' targets.
                    if not output_path_parent or not os.access(
                        output_path_parent, os.W_OK
                    ):
                        raise ApiException(
                            f"Neither shared_data '{original_shared_data}' nor "
                            f"output path '{output_path}' is writable."
                        )
                    shared_data = os.path.join(output_path, "shared_data")
                    print(
                        f"Warning: Provided shared_data directory "
                        f"'{original_shared_data}' is not writable. "
                        f"Using '{shared_data}' instead."
                    )

                controller_honeydew_config = controller[HONEYDEW_CONFIG_KEY]
                transports = controller_honeydew_config.setdefault(
                    "transports", {}
                )
                ffx = transports.setdefault("ffx", {})
                ffx["shared_data"] = shared_data

            # Propagate usb_socket_path to the ffx transport config
            if "usb_socket_path" in controller:
                usb_socket_path = controller.pop("usb_socket_path")
                if usb_socket_path:
                    controller_honeydew_config = controller[HONEYDEW_CONFIG_KEY]
                    transports = controller_honeydew_config.setdefault(
                        "transports", {}
                    )
                    ffx = transports.setdefault("ffx", {})
                    ffx["usb_socket_path"] = usb_socket_path

            # Convert botanist key names to relative Honeydew key names for
            # fuchsia devices. This is done here so that Honeydew does not have
            # to do the conversions itself.
            for botanist_key, honeydew_key in botanist_honeydew_map.items():
                if botanist_key in controller:
                    controller[honeydew_key] = controller.pop(botanist_key)
        elif api_infra.ACCESS_POINT == controller_type:
            model = controller.pop("model", None)
            if model == "OpenWrtOne":
                controller_type = api_infra.OPENWRT_AP

            controller.setdefault(
                ALLOW_REGDB_BYPASS,
                test_params_dict.get(ALLOW_REGDB_BYPASS, False),
            )
            controller.setdefault("wan_interface", "eth0")

            controller[SSH_CONFIG_KEY] = {
                SSH_HOST_KEY: controller.pop("ip"),
                SSH_USER_KEY: controller.pop("user", "root"),
                SSH_IDENTITY_FILE_KEY: controller.pop("ssh_key"),
            }
            if SSH_PORT_KEY in controller:
                controller[SSH_CONFIG_KEY][SSH_PORT_KEY] = controller.pop(
                    SSH_PORT_KEY
                )
            if ssh_path:
                controller[SSH_CONFIG_KEY][SSH_PATH_KEY] = ssh_path
            if "attenuator" in controller:
                attenuator_ip = controller.pop("attenuator")["ip"]
                controller[api_infra.ATTENUATOR] = [
                    {
                        "Address": attenuator_ip,
                        "attenuator_ports_wifi_2g": [1, 2, 3, 4],
                        "attenuator_ports_wifi_5g": [1, 2, 3, 4],
                    }
                ]
                attenuator_controller = {
                    "Model": "minicircuits",
                    "InstrumentCount": 4,
                    "Address": attenuator_ip,
                    "Protocol": "http",
                    "Port": 80,
                }
                attenuator_list = controllers.setdefault(
                    api_infra.ATTENUATOR, []
                )
                if attenuator_controller not in attenuator_list:
                    attenuator_list.append(attenuator_controller)
        elif api_infra.IPERF_SERVER == controller_type:
            controller[SSH_CONFIG_KEY] = {
                SSH_HOST_KEY: controller.pop("ip"),
                SSH_USER_KEY: controller.pop("user", "pi"),
                SSH_IDENTITY_FILE_KEY: controller.pop("ssh_key"),
            }
            if ssh_path:
                controller[SSH_CONFIG_KEY][SSH_PATH_KEY] = ssh_path
            controller["port"] = 5201
            controller["use_killall"] = True

        if controller_type in controllers:
            controllers[controller_type].append(controller)
        else:
            controllers[controller_type] = [controller]

    config_dict = {
        keys.Config.key_testbed.value: [
            {
                keys.Config.key_testbed_name.value: testbed_name,
                keys.Config.key_testbed_controllers.value: controllers,
            },
        ],
        keys.Config.key_mobly_params.value: {
            keys.Config.key_log_path.value: output_path
        },
    }

    return get_config_with_test_params(config_dict, test_params_dict)


def get_config_with_test_params(
    config_dict: MoblyConfigComponent, params_dict: MoblyConfigComponent
) -> MoblyConfigComponent:
    """Returns a Mobly config with a populated 'TestParams' field.

    Replaces the field if it already exists.

    Args:
        config_dict: The Mobly config dictionary to update.
        params_dict: The Mobly testbed params dictionary to add to the config.

    Returns:
      A MoblyConfigComponent object.

    Raises:
      ApiException if |config_dict| is invalid.
    """
    try:
        ret = config_dict.copy()
        for tb in ret[keys.Config.key_testbed.value]:
            tb[keys.Config.key_testbed_test_params.value] = params_dict
        return ret
    except (AttributeError, KeyError, TypeError) as e:
        raise ApiException("Unexpected Mobly config content: %s" % e)


def _merge_honeydew_configs(
    base_config: Mapping[str, Any],
    yaml_config: Mapping[str, Any],
    device_name: str,
    key_prefix: str = "",
) -> dict[str, Any]:
    """Recursively merges per-device YAML keys into `base_config`.

    Nested mappings are merged recursively so disjoint sibling keys combine.
    When the same leaf key (or incompatible mapping/non-mapping values) exists
    in both sources, the per-device local testbed YAML value takes precedence
    and a warning is logged when the values differ.

    Args:
      base_config: Test-wide Honeydew config from `python_mobly_test` (plus
        `mobly_driver` CLI flags).
      yaml_config: Per-device Honeydew config keys extracted from the local
        testbed YAML.
      device_name: Name of the FuchsiaDevice being configured (for logging).
      key_prefix: Dotted key prefix used for logging.

    Returns:
      A new deeply copied dictionary with merged contents.
    """
    merged: dict[str, Any] = copy.deepcopy(dict(base_config))
    for key, value in yaml_config.items():
        dotted_key = f"{key_prefix}.{key}" if key_prefix else str(key)
        if key in merged:
            if isinstance(merged[key], Mapping) and isinstance(value, Mapping):
                merged[key] = _merge_honeydew_configs(
                    merged[key],
                    value,
                    device_name=device_name,
                    key_prefix=dotted_key,
                )
            else:
                if merged[key] != value:
                    _LOGGER.warning(
                        "FuchsiaDevice '%s': Conflicting Honeydew config key "
                        "'%s' found in both python_mobly_test honeydew_config "
                        "(%r) and local testbed YAML (%r). Using local testbed "
                        "YAML value (%r).",
                        device_name,
                        dotted_key,
                        merged[key],
                        value,
                        value,
                    )
                merged[key] = copy.deepcopy(value)
        else:
            merged[key] = copy.deepcopy(value)
    return merged


def set_honeydew_config(
    mobly_config: MoblyConfigComponent, honeydew_config: dict[str, Any]
) -> None:
    """Merges honeydew_config into every FuchsiaDevice entry in mobly_config.

    For each FuchsiaDevice controller entry in a local testbed YAML:
      - Raises ApiException if `honeydew_config` is specified directly in the
        YAML (Honeydew settings must be placed directly under `FuchsiaDevice`).
      - Pops all non-controller keys (everything not in
        `_FUCHSIA_DEVICE_CONTROLLER_KEYS`, such as `transports`, `affordances`,
        `auxiliary_devices`, `screen_size`, etc.) and recursively merges them
        with `honeydew_config` into `device["honeydew_config"]`.
      - When a leaf key conflicts between `honeydew_config` (test-wide) and the
        local testbed YAML (per-device), the local testbed YAML value takes
        precedence and a warning is logged naming the device, key, and both
        values.

    Args:
      mobly_config: Mobly config object to update in place.
      honeydew_config: Honeydew config from `python_mobly_test` and
        `mobly_driver` to merge onto each FuchsiaDevice.

    Raises:
      ApiException: If a FuchsiaDevice entry specifies a `honeydew_config` key.
    """
    for testbed in mobly_config.get(keys.Config.key_testbed.value, []):
        controllers = testbed.get(keys.Config.key_testbed_controllers.value, {})
        for device in controllers.get(MOBLY_CONTROLLER_FUCHSIA_DEVICE, []):
            if HONEYDEW_CONFIG_KEY in device:
                raise ApiException(
                    f"'{HONEYDEW_CONFIG_KEY}' is not supported under "
                    f"'{MOBLY_CONTROLLER_FUCHSIA_DEVICE}' in a local Mobly "
                    "testbed YAML. Specify Honeydew configuration keys (for "
                    "example, 'transports', 'affordances', or "
                    "'auxiliary_devices') directly under "
                    f"'{MOBLY_CONTROLLER_FUCHSIA_DEVICE}' instead."
                )

            device_name = str(
                device.get("name") or device.get("nodename") or "<unknown>"
            )
            yaml_honeydew_config: dict[str, Any] = {}
            extra_keys = [
                key
                for key in device
                if key not in _FUCHSIA_DEVICE_CONTROLLER_KEYS
            ]
            for key in extra_keys:
                val = device.pop(key)
                if val is not None:
                    yaml_honeydew_config[key] = val

            device[HONEYDEW_CONFIG_KEY] = _merge_honeydew_configs(
                honeydew_config,
                yaml_honeydew_config,
                device_name=device_name,
            )
