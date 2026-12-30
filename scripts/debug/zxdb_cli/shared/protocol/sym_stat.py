# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    field_validator,
)
from shared.protocol.base import BaseRequest, validate_hex_uint64

COMMAND_NAME: Final = "sym-stat"


class SymbolIndexStatus(BaseModel):
    """Status of a symbol index source."""

    model_config = ConfigDict(extra="forbid")

    source_path: str = ""
    files_indexed: int = 0
    is_folder: bool = False


class ModuleSymbolStatus(BaseModel):
    """Symbol loading status for a process module."""

    model_config = ConfigDict(extra="forbid")

    name: str = ""
    base: str = "0x0"
    build_id: str = ""
    is_downloading: bool = False
    symbols_loaded: bool = False
    symbol_file: str = ""
    files_indexed: int = 0
    functions_indexed: int = 0

    @field_validator("base")
    @classmethod
    def _validate_base(cls, value: str) -> str:
        return validate_hex_uint64(value, "base")


class SymStatResponse(BaseModel):
    """Response containing symbol index status and process module symbol status."""

    model_config = ConfigDict(extra="forbid")

    process_id: int | None = None
    index_status: list[SymbolIndexStatus] = Field(default_factory=list)
    modules: list[ModuleSymbolStatus] = Field(default_factory=list)


class SymStatRequest(BaseRequest[SymStatResponse]):
    """Request symbol index and process module symbol status."""

    command: Literal["sym-stat"] = COMMAND_NAME
    pid: int | None = None
    response_type: ClassVar[Any] = SymStatResponse
