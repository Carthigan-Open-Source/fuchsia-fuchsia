# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from mobly.controllers.android_device_lib import adb as adb
from mobly.controllers.android_device_lib import service_manager

class AndroidDevice:
    adb: adb.AdbProxy
    services: service_manager.ServiceManager
    def __init__(
        self, serial: str = ..., host: str = ..., port: int | None = ...
    ) -> None: ...
    @property
    def serial(self) -> str: ...
    # Mobly resolves other attributes (e.g. registered services) dynamically.
    def __getattr__(self, name: str) -> Any: ...
