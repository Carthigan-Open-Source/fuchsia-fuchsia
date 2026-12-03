# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Errors raised by the trace session affordance."""

from honeydew import errors


class TraceSessionError(errors.AffordanceError):
    """Raised by the trace session affordance."""


class TraceSessionStateError(TraceSessionError):
    """Raised when tracing is not in the expected state."""


class SessionStillActiveError(TraceSessionStateError):
    """Raised when reading the trace path of a session that isn't over."""
