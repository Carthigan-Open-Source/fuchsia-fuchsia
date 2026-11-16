# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Thread affordance implementation using Fuchsia Controller."""

from __future__ import annotations

import fidl_fuchsia_lowpan_device as f_lowpan_device
from fuchsia_controller_py import FcTransportStatus, ZxStatus
from honeydew import affordances_capable, errors
from honeydew.affordances.affordance import (
    Affordance,
    AsyncLazyReady,
    ensure_ready,
)
from honeydew.affordances.connectivity.thread.errors import HoneydewThreadError
from honeydew.affordances.connectivity.thread.types import ThreadRole
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.ffx import types as ffx_types
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import FidlEndpoint

_LOWPAN_MONIKER = "core/lowpanservice"
_FACTORY_LOOKUP_CAPABILITY = "fuchsia.factory.lowpan.FactoryLookup"
_DEVICE_CONNECTOR_CAPABILITY = "fuchsia.lowpan.device.DeviceConnector"

_REQUIRED_CAPABILITIES = [_FACTORY_LOOKUP_CAPABILITY]
_DEFAULT_INTERFACE_NAME = "lowpan0"

_DEVICE_CONNECTOR_ENDPOINT = FidlEndpoint(
    _LOWPAN_MONIKER, _DEVICE_CONNECTOR_CAPABILITY
)


class Thread(Affordance, AsyncLazyReady):
    """Thread affordance implemented with Fuchsia Controller via LoWPAN FIDLs."""

    def __init__(
        self,
        device_name: str,
        ffx: ffx_transport.FFX,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
        interface_name: str = _DEFAULT_INTERFACE_NAME,
    ) -> None:
        AsyncLazyReady.__init__(self)
        self._device_name: str = device_name
        self._ffx: ffx_transport.FFX = ffx
        self._fc_transport: fc_transport.FuchsiaController = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._interface_name: str = interface_name

        self.verify_supported()

        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    def verify_supported(self) -> None:
        """Verifies that the Thread affordance is supported on the target device."""
        for capability in _REQUIRED_CAPABILITIES:
            output = self._ffx.run(
                ["component", "capability", capability],
                machine=ffx_types.MachineFormat.RAW,
            )
            if capability not in output:
                raise errors.NotSupportedError(
                    f"Capability '{capability}' not supported on {self._device_name}"
                )

    def _close(self) -> None:
        """Releases all FIDL client connections."""
        self._ready = False

    def _connect_device_proxy(self) -> f_lowpan_device.DeviceClient:
        """Creates a fresh `fuchsia.lowpan.device.Device` channel for `self._interface_name`."""
        connector_ch = self._fc_transport.connect_device_proxy(
            _DEVICE_CONNECTOR_ENDPOINT
        )
        connector = f_lowpan_device.DeviceConnectorClient(connector_ch)
        client, server = self._fc_transport.channel_create()
        connector.connect(
            name=self._interface_name,
            server_end=server.take(),
        )
        return f_lowpan_device.DeviceClient(client.take())

    @ensure_ready
    async def get_role(self) -> ThreadRole:
        """Returns the current OpenThread device role via `fuchsia.lowpan.device.Device`."""
        try:
            # WatchDeviceState is a hanging-get; the first call on a fresh Device
            # channel always returns the full current state snapshot immediately.
            device_proxy = self._connect_device_proxy()
            res = await device_proxy.watch_device_state()
            return ThreadRole.from_fidl(res.device_combined_state)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewThreadError(
                f"Device.WatchDeviceState FIDL Error on '{self._interface_name}'"
            ) from err
