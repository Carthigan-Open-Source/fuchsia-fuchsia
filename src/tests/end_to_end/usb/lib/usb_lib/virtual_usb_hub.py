# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Virtual USB power hub marker mixin."""

import abc


class VirtualUsbPowerHub(abc.ABC):
    """Mixin for software virtual USB power hubs.

    Virtual hubs disconnect or reset the USB link at the host software layer
    (e.g., sysfs `authorized` or `USBDEVFS_RESET`) without cutting VBUS.
    """
