# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

class ServiceManager:
    def __init__(self, device: Any) -> None: ...
    def register(
        self,
        alias: str,
        service_class: type[Any],
        configs: Any = ...,
        start_service: bool = ...,
    ) -> None: ...
    def stop_all(self) -> None: ...
    # Mobly resolves registered services by alias dynamically.
    def __getattr__(self, name: str) -> Any: ...
