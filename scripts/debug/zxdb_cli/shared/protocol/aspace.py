# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import re
from typing import Any, ClassVar, Final, Literal

from pydantic import BaseModel, ConfigDict, Field, field_validator
from shared.protocol.base import (
    HEX_UINT64_RE,
    MAX_UINT64,
    BaseRequest,
    validate_hex_uint64,
)

COMMAND_NAME: Final = "aspace"
_DEC_UINT64_RE: Final = re.compile(r"^[0-9]+$")


def _validate_uint64_address_str(value: str, field_name: str) -> str:
    if HEX_UINT64_RE.fullmatch(value):
        parsed = int(value, 16)
    elif _DEC_UINT64_RE.fullmatch(value):
        parsed = int(value, 10)
    else:
        raise ValueError(
            f"{field_name} must be an unsigned 64-bit decimal or 0x-prefixed hex string, got {value!r}"
        )
    if parsed > MAX_UINT64:
        raise ValueError(
            f"{field_name} exceeds 64-bit unsigned range: {value!r}"
        )
    return value


class AddressRegionEntry(BaseModel):
    """Information about a mapped VMAR or VMO region in the target process."""

    model_config = ConfigDict(extra="forbid")

    name: str
    base: str
    size: int
    depth: int
    mmu_flags: str
    vmo_koid: int = 0
    vmo_offset: int = 0
    committed_pages: int = 0
    committed_bytes: int = 0

    @field_validator("base")
    @classmethod
    def _validate_base(cls, value: str) -> str:
        return validate_hex_uint64(value, "base")


class AspaceResponse(BaseModel):
    """Response containing address space regions for a process."""

    model_config = ConfigDict(extra="forbid")

    process_id: int
    regions: list[AddressRegionEntry] = Field(default_factory=list)


class AspaceRequest(BaseRequest[AspaceResponse]):
    """Request address space regions for a process."""

    command: Literal["aspace"] = COMMAND_NAME
    pid: int | None = None
    address: str | None = None
    filter: str | None = None
    response_type: ClassVar[Any] = AspaceResponse

    @field_validator("address")
    @classmethod
    def _validate_address(cls, value: str | None) -> str | None:
        if value is None:
            return None
        return _validate_uint64_address_str(value, "address")
