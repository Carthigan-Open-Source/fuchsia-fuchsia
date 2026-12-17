# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Reusable FIDL callback and event servers for wlanix tests."""

import asyncio
import logging
from dataclasses import dataclass
from typing import Any

import fidl_fuchsia_wlan_wlanix as fidl_wlanix
from fuchsia_controller_py import Channel, Handle

logger = logging.getLogger(__name__)


def _drop_request_wake_lease(request: Any) -> None:
    if (wake_lease := getattr(request, "wake_lease", None)) is not None:
        Handle(wake_lease).close()
        request.wake_lease = None


@dataclass
class WifiEventCallbackContext:
    subsystem_restart_received: asyncio.Event
    start_received: asyncio.Event
    stop_received: asyncio.Event
    callback_channel: Channel


class WifiEventCallbackServer(fidl_wlanix.WifiEventCallbackServer):
    """Server for fuchsia.wlan.wlanix/WifiEventCallback."""

    def __init__(self, client: Channel, server: Channel) -> None:
        # Defer initialization of parent class to __aenter__
        self.client = client
        self.server = server
        self.subsystem_restart_received = asyncio.Event()
        self.start_received = asyncio.Event()
        self.stop_received = asyncio.Event()
        self.server_task: asyncio.Task[None] | None = None

    def on_subsystem_restart(
        self, request: fidl_wlanix.WifiEventCallbackOnSubsystemRestartRequest
    ) -> None:
        logger.info("Received OnSubsystemRestart: request=%s", request)
        self.subsystem_restart_received.set()

    def on_start(self) -> None:
        self.start_received.set()

    def on_stop(self) -> None:
        self.stop_received.set()

    async def __aenter__(self) -> WifiEventCallbackContext:
        super().__init__(channel=self.server)
        self.server_task = asyncio.create_task(self.serve())
        return WifiEventCallbackContext(
            subsystem_restart_received=self.subsystem_restart_received,
            start_received=self.start_received,
            stop_received=self.stop_received,
            callback_channel=self.client,
        )

    async def __aexit__(self, *args: Any, **kwargs: Any) -> None:
        if self.server_task is not None:
            self.server_task.cancel()
            try:
                await self.server_task
            except asyncio.CancelledError:
                pass


@dataclass
class SupplicantStaIfaceCallbackContext:
    state_change_queue: asyncio.Queue[
        fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest
        | fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest
        | fidl_wlanix.SupplicantStaIfaceCallbackOnAssociationRejectedRequest
    ]
    callback_channel: Channel


class SupplicantStaIfaceCallbackServer(
    fidl_wlanix.SupplicantStaIfaceCallbackServer
):
    """Server for fuchsia.wlan.wlanix/SupplicantStaIfaceCallback."""

    def __init__(
        self,
        client: Channel,
        server: Channel,
        verbose: bool = True,
        retain_wake_leases: bool = False,
    ) -> None:
        """Initializes the callback server (serving starts on `__aenter__`).

        Args:
            client: Client end passed to `SupplicantStaIface.RegisterCallback`.
            server: Server end served by this callback server.
            verbose: Whether to log each received callback request.
            retain_wake_leases: Controls whether incoming `wake_lease` eventpair
                handles on callback requests are kept open when queued. When
                False (default), each callback immediately closes its
                `wake_lease` handle and clears the field so tests that do not
                inspect wake leases cannot leak them and prevent the DUT from
                suspending. Set to True only in tests that verify or explicitly
                manage callback wake leases; callers must then close the handle
                on every event popped from `state_change_queue` (`__aexit__`
                drains and closes any remaining queued handles).
        """
        # Defer initialization of parent class to __aenter__
        self.client = client
        self.server = server
        self.verbose = verbose
        self.retain_wake_leases = retain_wake_leases
        self.server_task: asyncio.Task[None] | None = None

    def on_state_changed(
        self,
        request: fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest,
    ) -> None:
        if self.verbose:
            logger.info("State changed: %s", request)
        if not self.retain_wake_leases:
            _drop_request_wake_lease(request)
        self.state_change_queue.put_nowait(request)

    def on_disconnected(
        self,
        request: fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest,
    ) -> None:
        if self.verbose:
            logger.info("Disconnected: %s", request)
        if not self.retain_wake_leases:
            _drop_request_wake_lease(request)
        self.state_change_queue.put_nowait(request)

    def on_association_rejected(
        self,
        request: fidl_wlanix.SupplicantStaIfaceCallbackOnAssociationRejectedRequest,
    ) -> None:
        if self.verbose:
            logger.info("Association rejected: %s", request)
        if not self.retain_wake_leases:
            _drop_request_wake_lease(request)
        self.state_change_queue.put_nowait(request)

    def on_network_not_found(
        self,
        request: fidl_wlanix.SupplicantStaIfaceCallbackOnNetworkNotFoundRequest,
    ) -> None:
        if self.verbose:
            logger.info("Network not found: %s", request)

    async def __aenter__(self) -> SupplicantStaIfaceCallbackContext:
        super().__init__(channel=self.server)

        self.state_change_queue: asyncio.Queue[
            fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest
            | fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest
            | fidl_wlanix.SupplicantStaIfaceCallbackOnAssociationRejectedRequest
        ] = asyncio.Queue()
        self.server_task = asyncio.create_task(self.serve())
        return SupplicantStaIfaceCallbackContext(
            state_change_queue=self.state_change_queue,
            callback_channel=self.client,
        )

    async def __aexit__(self, *args: Any, **kwargs: Any) -> None:
        try:
            try:
                if self.server_task is not None:
                    self.server_task.cancel()
                    try:
                        await self.server_task
                    except asyncio.CancelledError:
                        pass
            finally:
                while not self.state_change_queue.empty():
                    try:
                        _drop_request_wake_lease(
                            self.state_change_queue.get_nowait()
                        )
                    except asyncio.QueueEmpty:
                        break
        finally:
            self.server.close()


@dataclass
class Nl80211MulticastServerContext:
    message_queue: asyncio.Queue[fidl_wlanix.Nl80211Message]
    callback_channel: Channel


class Nl80211MulticastServer(fidl_wlanix.Nl80211MulticastServer):
    """Server for fuchsia.wlan.wlanix/Nl80211Multicast."""

    def __init__(self, client: Channel, server: Channel) -> None:
        # Defer initialization of parent class to __aenter__
        self.client = client
        self.server = server
        self.server_task: asyncio.Task[None] | None = None

    async def message(
        self, request: fidl_wlanix.Nl80211MulticastMessageRequest
    ) -> None:
        _drop_request_wake_lease(request)
        if request.message is not None:
            self.message_queue.put_nowait(request.message)

    async def __aenter__(self) -> Nl80211MulticastServerContext:
        super().__init__(channel=self.server)
        self.message_queue: asyncio.Queue[
            fidl_wlanix.Nl80211Message
        ] = asyncio.Queue()
        self.server_task = asyncio.create_task(self.serve())
        return Nl80211MulticastServerContext(
            message_queue=self.message_queue,
            callback_channel=self.client,
        )

    async def __aexit__(self, *args: Any, **kwargs: Any) -> None:
        if self.server_task is not None:
            self.server_task.cancel()
            try:
                await self.server_task
            except asyncio.CancelledError:
                pass
