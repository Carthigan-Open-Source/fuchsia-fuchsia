# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator
from shared.protocol.base import BaseRequest, validate_hex_uint64

COMMAND_NAME: Final = "libs"


class LibModuleEntry(BaseModel):
    """Information about a loaded module in the target process."""

    model_config = ConfigDict(extra="forbid")

    load_address: str
    name: str
    build_id: str

    @field_validator("load_address")
    @classmethod
    def _validate_load_address(cls, value: str) -> str:
        return validate_hex_uint64(value, "load_address")


class LibsResponse(BaseModel):
    """Response containing loaded modules for a process."""

    model_config = ConfigDict(extra="forbid")

    process_id: int
    modules: list[LibModuleEntry] = Field(default_factory=list)


class LibsRequest(BaseRequest[LibsResponse]):
    """Request loaded modules (libraries) for a process."""

    command: Literal["libs"] = COMMAND_NAME
    pid: int | None = None
    reload: bool = False
    response_type: ClassVar[Any] = LibsResponse
