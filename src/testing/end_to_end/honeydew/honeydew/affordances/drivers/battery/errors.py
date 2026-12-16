# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Errors raised by Battery affordance."""

import fidl_fuchsia_hardware_power_battery as f_battery
from honeydew import errors


class HoneydewBatteryError(errors.HoneydewError):
    """Base error raised by Battery affordance."""


class BatteryRequestError(HoneydewBatteryError):
    """Raised when the battery service or driver returns an error code."""

    def __init__(self, method: str, error: f_battery.Error | int) -> None:
        resolved_error: f_battery.Error | int
        try:
            known_error = f_battery.Error(error)
            resolved_error = known_error
            error_text = f"{known_error.name} ({known_error.value})"
        except ValueError:
            resolved_error = error
            error_text = str(error)
        super().__init__(f"{method} failed with error {error_text}")
        self.error = resolved_error


class BatteryDeviceNotFoundError(HoneydewBatteryError):
    """Raised when the battery hardware node is not found on the device."""


class BatteryDrainError(HoneydewBatteryError):
    """Raised when draining the battery fails."""


class BatteryChargeError(HoneydewBatteryError):
    """Raised when charging the battery fails."""


class BatteryTemperatureError(HoneydewBatteryError):
    """Raised when waiting for battery temperature fails."""
