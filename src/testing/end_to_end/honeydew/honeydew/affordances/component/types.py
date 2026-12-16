# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Data types for the Component affordance."""

import enum


class NamespaceDir(enum.StrEnum):
    """Component namespace directory types accepted by `ffx component copy`."""

    IN = "in"
    OUT = "out"
    PKG = "pkg"
