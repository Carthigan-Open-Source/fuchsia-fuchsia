# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import BaseModel, ConfigDict, Field, model_validator
from shared.protocol.base import BaseRequest

COMMAND_NAME: Final = "handles"
MAX_DAP_INTEGER: Final[int] = (1 << 63) - 1


class HandleEntry(BaseModel):
    """Information about an open Zircon handle or mapped VMO."""

    model_config = ConfigDict(extra="forbid")

    handle_value: str
    type: str
    koid: int
    related_koid: int | None = None
    peer_owner_koid: int | None = None
    rights: list[str] = Field(default_factory=list)
    vmo_name: str | None = None
    vmo_size_bytes: int | None = None
    cache_policy: str | None = None


class HandleVmoInfo(BaseModel):
    """VMO-specific metadata for a Zircon handle or mapped VMO."""

    model_config = ConfigDict(extra="forbid")

    name: str = ""
    size_bytes: int = 0
    parent_koid: int = 0
    num_children: int = 0
    num_mappings: int = 0
    share_count: int = 0
    flags: list[str] = Field(default_factory=list)
    committed_bytes: int = 0
    cache_policy: str = ""
    metadata_bytes: int = 0
    committed_change_events: int = 0


class HandleInfo(BaseModel):
    """Information about a single handle or mapped VMO in a process."""

    model_config = ConfigDict(extra="forbid")

    handle_value: int
    type: str
    koid: int
    related_koid: int = 0
    peer_owner_koid: int = 0
    rights: list[str] = Field(default_factory=list)
    vmo: HandleVmoInfo | None = None


class HandlesResponse(BaseModel):
    """Response containing open handles and mapped VMOs for a process."""

    model_config = ConfigDict(extra="forbid")

    process_id: int
    handles: list[HandleInfo] = Field(default_factory=list)


class HandlesRequest(BaseRequest[HandlesResponse]):
    """Request handle table information for a process."""

    command: Literal["handles"] = COMMAND_NAME
    pid: int | None = None
    handle: int | None = Field(default=None, gt=0, le=MAX_DAP_INTEGER)
    koid: int | None = Field(default=None, gt=0, le=MAX_DAP_INTEGER)
    filter: str | None = None
    response_type: ClassVar[Any] = HandlesResponse

    @model_validator(mode="after")
    def validate_filters(self) -> HandlesRequest:
        if self.handle is not None and self.koid is not None:
            raise ValueError("Cannot specify both handle and koid")
        return self
