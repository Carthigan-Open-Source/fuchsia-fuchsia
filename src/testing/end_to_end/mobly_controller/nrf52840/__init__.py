# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly controller module for nRF52840 OpenThread CLI dongles."""

import logging
from collections.abc import Collection, Mapping, Sequence
from typing import Any

from honeydew.affordances.connectivity.thread.errors import ThreadError
from honeydew.utils import serial_utils
from nrf52840.nrf52840_device import (
    DEFAULT_BAUDRATE,
    DEFAULT_TIMEOUT_SEC,
    Nrf52840Device,
    ThreadDeviceMode,
)

_LOGGER: logging.Logger = logging.getLogger(__name__)

MOBLY_CONTROLLER_CONFIG_NAME: str = "Nrf52840"

_DESTROY_RESET_ERRORS: tuple[type[Exception], ...] = (
    ThreadError,
    *serial_utils.SERIAL_ERRORS,
)


def create(configs: Sequence[Mapping[str, Any]]) -> list[Nrf52840Device]:
    """Creates Nrf52840Device controller instances from Mobly testbed configs."""
    _LOGGER.info("Creating Nrf52840 controllers with configs: %s", configs)
    devices: list[Nrf52840Device] = []
    completed = False
    try:
        for cfg in configs:
            if not isinstance(cfg, Mapping):
                raise ValueError(
                    f"Nrf52840 config must be a mapping with 'serial_port', got: {cfg}"
                )
            serial_port = cfg.get("serial_port")
            if not isinstance(serial_port, str) or not serial_port.strip():
                raise ValueError(
                    f"Nrf52840 config must contain a non-empty 'serial_port', got: {cfg}"
                )
            dev = Nrf52840Device(
                serial_port=serial_port,
                baudrate=int(cfg.get("baudrate", DEFAULT_BAUDRATE)),
                timeout=float(cfg.get("timeout", DEFAULT_TIMEOUT_SEC)),
            )
            devices.append(dev)
            # Factory-reset the dongle to wipe all persistent flash and RAM
            # state so nothing from a previous test run can spill over.
            dev.factory_reset()
        completed = True
    finally:
        if not completed:
            for dev in devices:
                dev.close()
    return devices


def destroy(devices: Collection[Nrf52840Device]) -> None:
    """Factory-resets and closes Nrf52840Device instances."""
    _LOGGER.info(
        "Factory-resetting and closing %d Nrf52840 controller(s).",
        len(devices),
    )
    try:
        for dev in devices:
            try:
                dev.factory_reset()
            except _DESTROY_RESET_ERRORS as err:
                _LOGGER.warning(
                    "Failed to factory-reset %s during destroy: %s",
                    dev.serial_port,
                    err,
                )
    finally:
        for dev in devices:
            dev.close()


def get_info(devices: Sequence[Nrf52840Device]) -> list[dict[str, Any]]:
    """Returns diagnostic metadata for each Nrf52840Device instance."""
    return [
        {"serial_port": dev.serial_port, "baudrate": dev.baudrate}
        for dev in devices
    ]


__all__ = [
    "MOBLY_CONTROLLER_CONFIG_NAME",
    "Nrf52840Device",
    "ThreadDeviceMode",
    "create",
    "destroy",
    "get_info",
]
