# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import Any, ClassVar, Final, Literal

from pydantic import Field
from shared.protocol.base import THREAD_ID_ALIAS, BaseRequest

COMMAND_NAME: Final = "variables"


class VariablesRequest(BaseRequest[dict[str, Any]]):
    """Request variables for a frame in a thread."""

    # pyrefly: ignore[bad-override-mutable-attribute]
    command: Literal["variables"] = COMMAND_NAME
    thread_id: int = Field(validation_alias=THREAD_ID_ALIAS)
    frame_index: int = 0
    response_type: ClassVar[Any] = dict[str, Any]
