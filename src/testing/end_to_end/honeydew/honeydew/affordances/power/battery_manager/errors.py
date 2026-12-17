# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Errors raised by the Honeydew battery_manager affordance."""

import fidl_fuchsia_hardware_power_charger as f_charger
from honeydew import errors


class BatteryManagerError(errors.AffordanceError):
    """Base error raised by the battery_manager affordance."""


# TODO(https://fxbug.dev/597478809): Remove once vendor/google migrates.
HoneydewBatteryManagerError = BatteryManagerError


class BatteryManagerNotFoundError(BatteryManagerError):
    """Raised when connecting to GovernorDebug on battery-manager fails."""


class GovernorNotFoundError(BatteryManagerError):
    """Raised when a requested charge governor is not configured."""


class BatteryManagerRequestError(BatteryManagerError):
    """Raised when a GovernorDebug or Governor FIDL method returns an error."""

    def __init__(
        self,
        method: str,
        error: f_charger.Error | int,
        error_text: str | None = None,
    ) -> None:
        resolved_text: str
        if error_text is not None:
            resolved_text = error_text
        elif isinstance(error, f_charger.Error):
            resolved_text = f"{error.name} ({error.value})"
        else:
            resolved_text = str(error)
        super().__init__(f"{method} failed with error {resolved_text}")
        self.error: f_charger.Error | int = error
