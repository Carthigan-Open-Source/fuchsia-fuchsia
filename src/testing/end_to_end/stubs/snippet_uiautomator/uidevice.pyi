# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from collections.abc import Sequence
from typing import Any

from snippet_uiautomator import uiobject2

class _Press:
    def __call__(
        self, keycode: int | str | Sequence[int], meta: int | None = ...
    ) -> bool: ...
    def __getattr__(self, keycode: str) -> Any: ...

class UiDevice:
    @property
    def press(self) -> _Press: ...
    def __call__(self, **kwargs: Any) -> uiobject2.UiObject2: ...
    def __getattr__(self, name: str) -> Any: ...
