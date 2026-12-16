# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Mobly test for the TraceSessionManager affordance."""

import pathlib
import tempfile

import fuchsia_base_test
from honeydew.affordances.trace_session import trace_session
from mobly import asserts, test_runner


class TraceSessionManagerTests(fuchsia_base_test.FuchsiaBaseTest):
    """TraceSessionManager affordance tests."""

    async def teardown_test(self) -> None:
        try:
            await self.dut.trace_session_manager.reset_trace()
        finally:
            await super().teardown_test()

    async def test_trace_session(self) -> None:
        """Tests trace_session() downloads a trace."""
        manager = self.dut.trace_session_manager
        with tempfile.TemporaryDirectory() as tmpdir:
            async with manager.trace_session(
                trace_session.Config("honeydew_trace_session"),
                pathlib.Path(tmpdir),
            ) as session:
                pass
            trace_path = session.trace_path
            asserts.assert_equal(trace_path.parent, pathlib.Path(tmpdir))
            asserts.assert_equal(trace_path.suffixes[-2:], [".fxt", ".zst"])
            asserts.assert_greater(trace_path.stat().st_size, 0)

    async def test_start_stop_and_reset_trace(self) -> None:
        """Tests start_trace(), stop_trace() and reset_trace()."""
        manager = self.dut.trace_session_manager
        with tempfile.TemporaryDirectory() as tmpdir:
            config = trace_session.Config("honeydew_trace")
            await manager.start_trace(config, pathlib.Path(tmpdir))
            trace_path = await manager.stop_trace()
            asserts.assert_greater(trace_path.stat().st_size, 0)

            await manager.start_trace(config, pathlib.Path(tmpdir))
            await manager.reset_trace()
            asserts.assert_is_none(manager.state)
            asserts.assert_false(
                self.dut.tracing.is_session_initialized(),
                "reset_trace() didn't terminate tracing",
            )


if __name__ == "__main__":
    test_runner.main()
