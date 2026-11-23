# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any

ADB: str

class Error(Exception): ...

def list_occupied_adb_ports() -> list[int]: ...

class AdbProxy:
    serial: str
    host: str
    port: int | None
    def __init__(
        self, serial: str = ..., host: str = ..., port: int | None = ...
    ) -> None: ...
    def _construct_adb_cmd(
        self, raw_name: str, args: Any, shell: bool
    ) -> str | list[str]: ...
    # Mobly resolves adb commands (e.g. self.shell()) dynamically.
    def __getattr__(self, name: str) -> Any: ...
