# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Samples the kernel's memory stats, to catch leaks across many cycles.

Restarting a driver host frees whatever the old driver host process held, so
leaks show up in the processes and kernel objects that outlive it. Kernel
memory stats sampled across many restarts catch those.
"""

import asyncio
import contextlib
import dataclasses
import statistics
from collections.abc import Collection
from typing import Any

import fidl_fuchsia_developer_remotecontrol as fd_remotecontrol
import fidl_fuchsia_kernel as f_kernel
import fidl_fuchsia_sys2 as f_sys2

_KERNEL_STATS_MONIKER: str = "/core/remote-control"
_KERNEL_STATS_CAPABILITY_NAME: str = "svc/fuchsia.kernel.Stats"
# How long reading the stats may take. A wedged remote-control or Stats call
# fails rather than hangs.
DEFAULT_TIMEOUT_SEC: float = 60.0


@dataclasses.dataclass(frozen=True)
class KernelMemorySnapshot:
    """Point-in-time system-wide memory stats from the kernel."""

    total_bytes: int
    free_bytes: int
    vmo_bytes: int
    ipc_bytes: int
    other_bytes: int

    @property
    def used_bytes(self) -> int:
        """Bytes of physical memory in use."""
        return self.total_bytes - self.free_bytes


async def take_kernel_memory_snapshot(
    dut: Any, *, timeout_sec: float = DEFAULT_TIMEOUT_SEC
) -> KernelMemorySnapshot:
    """Reads `fuchsia.kernel.Stats/GetMemoryStats` on the DUT.

    Args:
        dut: Honeydew FuchsiaDevice (must be online).
        timeout_sec: How long the FIDL calls may take.

    Returns:
        The kernel's current memory stats.

    Raises:
        TimeoutError: The FIDL calls took longer than `timeout_sec`.
        RuntimeError: The stats lack `total_bytes` or `free_bytes`, or they
            don't give a used memory above 0.
    """
    with contextlib.ExitStack() as stack:
        rcs_proxy = fd_remotecontrol.RemoteControlClient(
            dut.fuchsia_controller.ctx.connect_remote_control_proxy()
        )
        stack.callback(rcs_proxy.close_cleanly)
        client, server = dut.fuchsia_controller.channel_create()
        stats_proxy = f_kernel.StatsClient(client)
        stack.callback(stats_proxy.close_cleanly)
        async with asyncio.timeout(timeout_sec):
            (
                await rcs_proxy.connect_capability(
                    moniker=_KERNEL_STATS_MONIKER,
                    capability_set=f_sys2.OpenDirType.NAMESPACE_DIR,
                    capability_name=_KERNEL_STATS_CAPABILITY_NAME,
                    server_channel=server.take(),
                )
            ).unwrap()
            stats = (await stats_proxy.get_memory_stats()).stats
    # MemoryStats is a FIDL table, so any field can be missing.
    total, free = stats.total_bytes, stats.free_bytes
    if total is None or free is None or not 0 <= free < total:
        raise RuntimeError(
            "fuchsia.kernel.Stats/GetMemoryStats returned "
            f"total_bytes={total} and free_bytes={free}, which don't give a "
            "used memory above 0."
        )
    return KernelMemorySnapshot(
        total_bytes=int(total),
        free_bytes=int(free),
        vmo_bytes=int(stats.vmo_bytes or 0),
        ipc_bytes=int(stats.ipc_bytes or 0),
        other_bytes=int(stats.other_bytes or 0),
    )


def used_bytes_growth_per_cycle(
    samples: Collection[tuple[int, KernelMemorySnapshot]],
) -> float:
    """Returns how fast used memory grows, in bytes per cycle.

    Fits a least-squares line through `(cycle, used_bytes)`, so that a single
    noisy sample (e.g. a cache filling up) moves the result less than it
    would move the difference between the first and last samples.

    Args:
        samples: `(cycle, snapshot)` pairs, in any order.

    Returns:
        The slope of the fitted line, or 0.0 with fewer than two cycles.
    """
    try:
        return statistics.linear_regression(
            [cycle for cycle, _ in samples],
            [snapshot.used_bytes for _, snapshot in samples],
        ).slope
    except statistics.StatisticsError:
        # Fewer than two samples, or all from the same cycle.
        return 0.0
