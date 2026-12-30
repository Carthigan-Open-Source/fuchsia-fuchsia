# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator
from shared.protocol.base import BaseRequest, validate_hex_uint64

COMMAND_NAME: Final = "sym-search"


class SymSearchModuleResult(BaseModel):
    """Per-module symbol search results."""

    model_config = ConfigDict(extra="forbid")

    module_name: str
    base_address: str
    matches: list[str] = Field(default_factory=list)

    @field_validator("base_address")
    @classmethod
    def _validate_base_address(cls, value: str) -> str:
        return validate_hex_uint64(value, "base_address")


class SymSearchResponse(BaseModel):
    """Response containing symbol search results for a process."""

    model_config = ConfigDict(extra="forbid")

    process_id: int
    modules: list[SymSearchModuleResult] = Field(default_factory=list)
    truncated: bool = False


class SymSearchRequest(BaseRequest[SymSearchResponse]):
    """Search symbols in loaded modules of a process."""

    command: Literal["sym-search"] = COMMAND_NAME
    pattern: str | None = None
    pid: int | None = None
    all: bool = False
    response_type: ClassVar[Any] = SymSearchResponse
