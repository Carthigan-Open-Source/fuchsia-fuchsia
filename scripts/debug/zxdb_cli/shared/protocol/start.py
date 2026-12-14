# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal, Self

from pydantic import model_validator
from shared.protocol.base import BaseRequest

COMMAND_NAME: Final = "start"


class StartRequest(BaseRequest[dict[str, Any]]):
    """Request to start the debugging session."""

    command: Literal["start"] = COMMAND_NAME
    port: int | None = None
    connect: bool = False
    core_file: str | None = None
    response_type: ClassVar[Any] = dict[str, Any]

    @model_validator(mode="after")
    def validate_start_mode(self) -> Self:
        """Validates that `--connect` and `--core-file` are not combined."""
        if self.connect and self.core_file is not None:
            raise ValueError("Cannot specify both --connect and --core-file")
        if self.core_file is not None and not self.core_file.strip():
            raise ValueError("--core-file cannot be empty")
        return self
