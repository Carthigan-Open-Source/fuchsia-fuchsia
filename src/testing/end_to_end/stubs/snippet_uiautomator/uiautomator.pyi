# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

from mobly.controllers import android_device
from snippet_uiautomator import constants, uidevice, uiobject2

UIAUTOMATOR_PACKAGE_NAME: str
ANDROID_SERVICE_NAME: str

KeyEvent = constants.KeyEvent
UiDevice = uidevice.UiDevice
UiObject2 = uiobject2.UiObject2

class UiAutomatorConfigs:
    snippet: Any
    configurator: Any
    skip_installing: bool
    raise_error: bool
    def __init__(
        self,
        snippet: Any = ...,
        configurator: Any = ...,
        skip_installing: bool = ...,
        raise_error: bool = ...,
    ) -> None: ...

class UiAutomatorService:
    def __init__(
        self,
        ad: android_device.AndroidDevice,
        configs: UiAutomatorConfigs | None = ...,
    ) -> None: ...
    def __getattr__(self, name: str) -> Any: ...
