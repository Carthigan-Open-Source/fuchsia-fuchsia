# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Errors raised by the Component affordance."""

from honeydew import errors


class ComponentError(errors.AffordanceError):
    """Raised when a component affordance operation fails."""
