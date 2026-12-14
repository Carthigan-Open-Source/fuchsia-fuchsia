# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

from typing import TYPE_CHECKING, Any

import portpicker
from daemon.constants import DEFAULT_DAP_PORT
from shared.protocol.base import Response
from shared.protocol.start import (
    COMMAND_NAME,
    StartRequest,
)

__all__ = ["COMMAND_NAME", "handle"]

if TYPE_CHECKING:
    from daemon.daemon import Daemon


async def handle(daemon: Daemon, req: StartRequest) -> Response[Any]:
    if resp := daemon._check_already_running(req):
        return resp

    startup_success = False
    try:
        daemon.connect_to_existing = req.connect
        daemon.core_file = req.core_file

        # An explicit port requested by the user or already configured on the daemon
        # takes precedence. The default DAP port or a randomly picked port are only
        # used as fallbacks when no port is specified.
        if req.port is not None:
            daemon.port = req.port
        elif daemon.port is None:
            if daemon.connect_to_existing:
                daemon.port = DEFAULT_DAP_PORT
            else:
                daemon.port = portpicker.pick_unused_port()

        if not daemon.connect_to_existing:
            if err_resp := await daemon._start_dap_server():
                return err_resp

        # Now connect to the DAP server
        connected = await daemon._connect_to_dap()
        if not connected:
            return Response(
                success=False, message="Failed to connect to DAP server"
            )

        startup_success = True
        return Response(
            success=True,
            body={
                "uds_path": str(daemon.socket_path),
                "session_id": daemon.session_id,
            },
        )
    finally:
        if not startup_success and not daemon.stop_event.is_set():
            await daemon.cleanup_session_resources()
