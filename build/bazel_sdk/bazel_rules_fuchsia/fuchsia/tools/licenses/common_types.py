# Copyright 2022 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Common definitions used in license processing (re-exported from @fuchsia_rules_common)."""

from licenses.tools.common_types import (
    DictReader,
    LicenseException,
    trim_long_str_list,
)

__all__ = [
    "DictReader",
    "LicenseException",
    "trim_long_str_list",
]
