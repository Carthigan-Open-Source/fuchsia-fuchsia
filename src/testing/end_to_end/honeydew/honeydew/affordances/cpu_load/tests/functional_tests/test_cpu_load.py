# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for CpuLoad affordance."""

import datetime

import fuchsia_base_test
from honeydew.transports.ffx import types as ffx_types
from honeydew.utils import control_flows
from honeydew.utils.deadline import Deadline
from mobly import test_runner

_START_TIMEOUT = datetime.timedelta(seconds=10)
_STOP_TIMEOUT = datetime.timedelta(seconds=5)
_POLL_INTERVAL = datetime.timedelta(milliseconds=200)
_CONSOLE_LAUNCHER_MONIKER = "/bootstrap/console-launcher"


class CpuLoadAffordanceTests(fuchsia_base_test.FuchsiaBaseTest):
    """CpuLoad affordance tests."""

    def _list_processes(self) -> str:
        return self.dut.ffx.run(
            [
                "component",
                "explore",
                "-l",
                "namespace",
                _CONSOLE_LAUNCHER_MONIKER,
                "-c",
                "/boot/bin/ps",
            ],
            machine=ffx_types.MachineFormat.RAW,
            log_output=False,
        )

    async def _wait_for_loadgen_state(
        self, *, present: bool, timeout: datetime.timedelta
    ) -> None:
        async def _check() -> None:
            ps_output = self._list_processes()
            found = "loadgen" in ps_output
            if found != present:
                state = "running" if present else "stopped"
                raise control_flows.RetriableError(
                    f"loadgen not yet {state} in ps output:\n{ps_output}"
                )

        await control_flows.retry_until_deadline(
            task=_check,
            deadline=Deadline.from_timeout(timeout),
            retry_delay=_POLL_INTERVAL,
        )

    async def test_run_starts_and_stops_loadgen(self) -> None:
        """Verifies CpuLoad.run() starts and cleanly stops loadgen."""
        async with self.dut.cpu_load.run(threads=1):
            await self._wait_for_loadgen_state(
                present=True, timeout=_START_TIMEOUT
            )

        await self._wait_for_loadgen_state(present=False, timeout=_STOP_TIMEOUT)


if __name__ == "__main__":
    test_runner.main()
