# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Errors raised by the Honeydew charger affordance."""

import fidl_fuchsia_hardware_power_charger as f_charger
from honeydew import errors


class ChargerError(errors.AffordanceError):
    """Base error raised by the charger affordance."""


# TODO(https://fxbug.dev/597478809): Remove once vendor/google migrates.
HoneydewChargerError = ChargerError


class ChargerRequestError(ChargerError):
    """Raised when a charger FIDL method returns an application error."""

    def __init__(self, method: str, error: f_charger.Error | int) -> None:
        resolved_error: f_charger.Error | int
        try:
            known_error = f_charger.Error(error)
            resolved_error = known_error
            error_text = f"{known_error.name} ({known_error.value})"
        except ValueError:
            resolved_error = error
            error_text = str(error)
        super().__init__(f"{method} failed with error {error_text}")
        self.error = resolved_error


class ChargerDeviceNotFoundError(ChargerError):
    """Raised when no matching charger capability or device proxy is found."""
