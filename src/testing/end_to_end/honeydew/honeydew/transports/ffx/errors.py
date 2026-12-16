# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Contains errors raised by FFX transport."""

from honeydew import errors


class FfxError(errors.TransportError):
    """Base exception for FFX transport."""


class FfxTimeoutError(FfxError, errors.HoneydewTimeoutError):
    """Exception for timeout based errors raised by ffx commands running on host machine."""


class FfxConnectionError(errors.TransportConnectionError, FfxError):
    """Raised when FFX transport's check_connection fails."""


class FfxCommandError(FfxError):
    """Exception for errors raised by ffx commands running on host machine."""


class FfxMonitorNotRunningError(FfxConnectionError):
    """Raised when ffx monitor is not running."""


class FfxTargetStatusError(FfxError):
    """Exception to be raised for ffx target status command failures."""


class FfxConfigError(FfxError):
    """Raised by FfxConfig class."""
