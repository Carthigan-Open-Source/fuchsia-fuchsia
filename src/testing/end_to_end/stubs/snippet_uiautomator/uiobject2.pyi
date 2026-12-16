# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

class _Wait:
    def __getattr__(self, name: str) -> Any: ...

class UiObject2:
    @property
    def wait(self) -> _Wait: ...
    def __getattr__(self, name: str) -> Any: ...
