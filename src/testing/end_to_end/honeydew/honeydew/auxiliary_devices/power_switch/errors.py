# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains errors raised by PowerSwitch auxiliary devices."""

from honeydew import errors


class PowerSwitchError(errors.AuxiliaryDeviceError):
    """Exception class for PowerSwitch related errors."""
