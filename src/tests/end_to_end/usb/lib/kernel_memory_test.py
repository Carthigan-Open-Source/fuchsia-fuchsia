# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host unit tests for the kernel memory utilities."""

import asyncio
import types
import unittest
from typing import Any
from unittest import mock

from usb_lib import kernel_memory
from usb_lib.kernel_memory import (
    KernelMemorySnapshot,
    take_kernel_memory_snapshot,
    used_bytes_growth_per_cycle,
)


def _memory(total: int, free: int) -> KernelMemorySnapshot:
    return KernelMemorySnapshot(
        total_bytes=total,
        free_bytes=free,
        vmo_bytes=0,
        ipc_bytes=0,
        other_bytes=0,
    )


async def _stall() -> None:
    # Long enough for take_kernel_memory_snapshot to time out first.
    await asyncio.sleep(5)
    raise AssertionError("The stalled call wasn't cancelled.")


class UsedBytesGrowthTest(unittest.TestCase):
    """Tests `used_bytes_growth_per_cycle`."""

    def test_linear_growth(self) -> None:
        samples = [(c, _memory(1000, 1000 - 4 * c)) for c in (0, 10, 20, 30)]
        self.assertAlmostEqual(used_bytes_growth_per_cycle(samples), 4.0)

    def test_shrinking(self) -> None:
        samples = [(c, _memory(1000, 600 + 2 * c)) for c in (0, 10, 20)]
        self.assertAlmostEqual(used_bytes_growth_per_cycle(samples), -2.0)

    def test_cycles_in_any_order(self) -> None:
        samples = [(c, _memory(1000, 1000 - 4 * c)) for c in (30, 0, 20, 10)]
        self.assertAlmostEqual(used_bytes_growth_per_cycle(samples), 4.0)

    def test_flat(self) -> None:
        samples = [(c, _memory(1000, 600)) for c in (0, 10, 20)]
        self.assertEqual(used_bytes_growth_per_cycle(samples), 0.0)

    def test_single_spike_barely_moves_slope(self) -> None:
        # One 200-byte spike in otherwise flat usage.
        samples = [(0, _memory(1000, 600)), (10, _memory(1000, 400))] + [
            (c, _memory(1000, 600)) for c in (20, 30, 40)
        ]
        self.assertLess(abs(used_bytes_growth_per_cycle(samples)), 5.0)

    def test_needs_two_cycles(self) -> None:
        for samples in (
            list[tuple[int, KernelMemorySnapshot]](),
            [(5, _memory(1000, 600))],
            [(5, _memory(1000, 600)), (5, _memory(1000, 500))],
        ):
            with self.subTest(cycles=[c for c, _ in samples]):
                self.assertEqual(used_bytes_growth_per_cycle(samples), 0.0)


class TakeKernelMemorySnapshotTest(unittest.IsolatedAsyncioTestCase):
    """Tests `take_kernel_memory_snapshot`."""

    def setUp(self) -> None:
        self.dut = mock.MagicMock()
        server = mock.MagicMock()
        server.take.return_value = 7
        self.dut.fuchsia_controller.channel_create.return_value = (
            mock.MagicMock(),
            server,
        )
        fd_remotecontrol = self._patch("fd_remotecontrol")
        self.rcs = fd_remotecontrol.RemoteControlClient.return_value
        self.rcs.connect_capability.side_effect = mock.AsyncMock(
            return_value=mock.MagicMock()
        )
        f_kernel = self._patch("f_kernel")
        self.stats_client = f_kernel.StatsClient.return_value
        self._return_stats(
            total_bytes=8000,
            free_bytes=3000,
            vmo_bytes=2500,
            ipc_bytes=None,
            other_bytes=100,
        )

    def _patch(self, name: str) -> Any:
        patcher = mock.patch.object(kernel_memory, name, autospec=True)
        self.addCleanup(patcher.stop)
        return patcher.start()

    def _return_stats(self, **stats: int | None) -> None:
        self.stats_client.get_memory_stats.side_effect = mock.AsyncMock(
            return_value=types.SimpleNamespace(
                stats=types.SimpleNamespace(**stats)
            )
        )

    def _assert_closed(self) -> None:
        self.rcs.close_cleanly.assert_called_once_with()
        self.stats_client.close_cleanly.assert_called_once_with()

    async def test_reads_memory_stats(self) -> None:
        snapshot = await take_kernel_memory_snapshot(self.dut)

        self.assertEqual(
            snapshot,
            KernelMemorySnapshot(
                total_bytes=8000,
                free_bytes=3000,
                vmo_bytes=2500,
                ipc_bytes=0,
                other_bytes=100,
            ),
        )
        self.assertEqual(snapshot.used_bytes, 5000)
        connect_kwargs = self.rcs.connect_capability.call_args.kwargs
        self.assertEqual(connect_kwargs["moniker"], "/core/remote-control")
        self.assertEqual(
            connect_kwargs["capability_name"], "svc/fuchsia.kernel.Stats"
        )
        self.assertEqual(connect_kwargs["server_channel"], 7)
        self._assert_closed()

    async def test_connect_capability_failure_closes_proxies(self) -> None:
        result = mock.MagicMock()
        result.unwrap.side_effect = AssertionError("connect_capability error")
        self.rcs.connect_capability.side_effect = mock.AsyncMock(
            return_value=result
        )

        with self.assertRaisesRegex(AssertionError, "connect_capability"):
            await take_kernel_memory_snapshot(self.dut)
        self.stats_client.get_memory_stats.assert_not_called()
        self._assert_closed()

    async def test_stalled_call_times_out(self) -> None:
        self.stats_client.get_memory_stats.side_effect = mock.AsyncMock(
            side_effect=_stall
        )

        with self.assertRaises(TimeoutError):
            await take_kernel_memory_snapshot(self.dut, timeout_sec=0.01)
        self._assert_closed()

    async def test_rejects_stats_without_used_memory(self) -> None:
        for total, free in ((None, 3000), (8000, None), (0, 0), (8000, 9000)):
            with self.subTest(total_bytes=total, free_bytes=free):
                self._return_stats(total_bytes=total, free_bytes=free)
                with self.assertRaisesRegex(RuntimeError, "free_bytes"):
                    await take_kernel_memory_snapshot(self.dut)


if __name__ == "__main__":
    unittest.main()
