# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import BaseModel, ConfigDict, Field, model_validator
from shared.protocol.base import THREAD_ID_ALIAS, BaseRequest

COMMAND_NAME: Final = "sym-near"


class SymNearResponse(BaseModel):
    """Response containing symbol and source location details for an address."""

    model_config = ConfigDict(extra="forbid")

    address: str
    symbol_name: str | None = None
    symbol_offset: str | None = None
    file: str | None = None
    line: int | None = None
    column: int | None = None


class SymNearRequest(BaseRequest[SymNearResponse]):
    """Request to resolve the nearest symbol to an address or expression.

    Without `thread_id`, `address` is evaluated in process scope (numeric
    literals and global symbols) and threads are never paused. With
    `thread_id`, `address` is evaluated in that thread's frame, which pauses
    the thread and allows locals and registers. `pid` and `thread_id` are
    mutually exclusive.
    """

    command: Literal["sym-near"] = COMMAND_NAME
    address: str
    pid: int | None = None
    thread_id: int | None = Field(
        default=None, gt=0, validation_alias=THREAD_ID_ALIAS
    )
    frame_index: int = Field(default=0, ge=0)
    response_type: ClassVar[Any] = SymNearResponse

    @model_validator(mode="after")
    def _validate_scope(self) -> SymNearRequest:
        if not self.address.strip():
            raise ValueError("address cannot be empty")
        if self.thread_id is None:
            if self.frame_index:
                raise ValueError("frame_index requires thread_id")
        elif self.pid is not None:
            raise ValueError("pid cannot be combined with thread_id")
        return self
