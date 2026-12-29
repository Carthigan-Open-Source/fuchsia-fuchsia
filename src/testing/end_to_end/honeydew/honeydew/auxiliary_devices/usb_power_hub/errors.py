# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains errors raised by UsbPowerHub auxiliary devices."""

from honeydew import errors


class UsbPowerHubError(errors.AuxiliaryDeviceError):
    """Exception class for UsbPowerHub related errors."""
