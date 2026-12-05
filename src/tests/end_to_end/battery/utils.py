# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Device-agnostic helper utilities for battery End-to-End tests."""

from collections.abc import Mapping

from honeydew import errors
from honeydew.affordances.drivers.battery import types as battery_types
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.ffx import types as ffx_types
from honeydew.utils import control_flows
from mobly import asserts


def parse_bool_param(
    user_params: Mapping[str, object], key: str, *, default: bool = False
) -> bool:
    """Parses a boolean Mobly user parameter safely across YAML and CLI types."""
    if key not in user_params:
        return default
    val = user_params[key]
    if isinstance(val, bool):
        return val
    return str(val).strip().lower() in ("true", "1")


def resolve_driver_url(dut: fuchsia_device.FuchsiaDevice, moniker: str) -> str:
    """Resolves the component URL for a driver moniker via `ffx component show`."""
    show_output = dut.ffx.run(
        ["component", "show", moniker],
        machine=ffx_types.MachineFormat.RAW,
    )
    for raw_line in show_output.splitlines():
        line = raw_line.strip()
        if line.startswith("URL:"):
            url = line.split("URL:", 1)[1].strip()
            if url:
                return url
    asserts.fail(
        f"Could not resolve component URL for moniker `{moniker}` in:\n"
        f"{show_output}"
    )
    return ""


async def poll_rebound_fidl(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    expect_cycle_count: bool = False,
) -> tuple[battery_types.BatterySpec, battery_types.BatteryStatus]:
    """Reconnects to the battery FIDL service and queries spec and status.

    Raises:
        control_flows.RetriableError: If the battery driver is still rebinding
            after restart.
    """
    try:
        dut.fuchsia_controller.create_context()
        await dut.battery.make_ready()
        spec = await dut.battery.get_spec()
        status = await dut.battery.get_status()
    except (errors.HoneydewError, RuntimeError) as err:
        raise control_flows.RetriableError(
            f"Battery FIDL service not yet ready after restart: {err}"
        ) from err
    if (
        (expect_cycle_count and status.cycle_count is None)
        or status.full_charge_capacity_uah is None
        or status.remaining_capacity_uah is None
    ):
        raise control_flows.RetriableError(
            f"Battery status incomplete after restart: {status}"
        )
    return spec, status
