# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.affordances.trace_session.trace_session."""

import contextlib
import pathlib
import tempfile
import unittest
from unittest import mock

from honeydew.affordances.android_session import android_session
from honeydew.affordances.trace_session import errors as trace_session_errors
from honeydew.affordances.trace_session import trace_session
from honeydew.affordances.tracing import tracing as tracing_affordance
from honeydew.affordances.tracing.errors import TracingError, TracingStateError

_NOW = "09-25-2026_12-00-00"


class TraceSessionManagerTest(unittest.IsolatedAsyncioTestCase):
    """Unit tests for trace_session.TraceSessionManager."""

    def setUp(self) -> None:
        super().setUp()
        self.output_dir = pathlib.Path(
            self.enterContext(tempfile.TemporaryDirectory())
        )
        self.mock_checker = mock.create_autospec(
            android_session.AndroidSession, instance=True
        )
        self.mock_tracing = mock.create_autospec(
            tracing_affordance.Tracing, instance=True
        )
        self.mock_tracing.is_session_initialized.return_value = False
        self.mock_tracing.trace_session.return_value = contextlib.nullcontext()
        mock_time = self.enterContext(
            mock.patch.object(trace_session, "time", autospec=True)
        )
        mock_time.strftime.return_value = _NOW
        self.manager = trace_session.TraceSessionManager(
            tracing=self.mock_tracing,
            session_checker=lambda: self.mock_checker,
        )
        self.config = trace_session.Config(
            "bench", categories=("gfx", "kernel:sched")
        )
        self.trace_path = (
            self.output_dir / f"{_NOW}_{self.config.metric_name}_trace.fxt.zst"
        )

    async def test_start_trace(self) -> None:
        """Tests start_trace() records the session and starts tracing."""
        await self.manager.start_trace(self.config, self.output_dir)

        self.mock_checker.record_session.assert_called_once_with()
        self.mock_tracing.initialize.assert_called_once_with(
            categories=list(self.config.categories),
            buffer_size=self.config.buffer_size_mb,
            buffering_mode=self.config.buffering_mode,
        )
        self.mock_tracing.start.assert_awaited_once_with()
        assert self.manager.state is not None
        self.assertEqual(self.manager.state.trace_path, self.trace_path)

    async def test_start_trace_twice(self) -> None:
        """Tests a second start_trace() raises without recording the
        session again."""
        await self.manager.start_trace(self.config, self.output_dir)

        with self.assertRaisesRegex(
            trace_session_errors.TraceSessionStateError, "already in progress"
        ):
            await self.manager.start_trace(self.config, self.output_dir)

        self.mock_checker.record_session.assert_called_once_with()
        self.mock_tracing.initialize.assert_called_once()

    async def test_start_trace_start_failure(self) -> None:
        """Tests a failed start terminates the session it initialized."""
        self.mock_tracing.start.side_effect = TracingError("start failed")

        with self.assertRaises(TracingError):
            await self.manager.start_trace(self.config, self.output_dir)

        self.mock_tracing.terminate.assert_awaited_once_with()
        self.assertIsNone(self.manager.state)

    async def test_start_trace_start_and_terminate_failure(self) -> None:
        """Tests a failed terminate doesn't hide the start failure."""
        self.mock_tracing.start.side_effect = TracingError("start failed")
        self.mock_tracing.terminate.side_effect = TracingError("failed")

        with (
            self.assertLogs(trace_session._LOGGER, level="WARNING"),
            self.assertRaisesRegex(TracingError, "start failed"),
        ):
            await self.manager.start_trace(self.config, self.output_dir)

    async def test_start_trace_initialized_elsewhere(self) -> None:
        """Tests tracing initialized outside of the manager is rejected
        before the session is recorded."""
        self.mock_tracing.is_session_initialized.return_value = True

        with self.assertRaisesRegex(
            trace_session_errors.TraceSessionStateError, "outside"
        ):
            await self.manager.start_trace(self.config, self.output_dir)

        self.mock_checker.record_session.assert_not_called()
        self.mock_tracing.initialize.assert_not_called()

    async def test_relative_output_dir(self) -> None:
        """Tests the trace path is absolute for a relative output_dir."""
        await self.manager.start_trace(self.config, pathlib.Path("out"))

        assert self.manager.state is not None
        self.assertEqual(
            self.manager.state.trace_path,
            pathlib.Path("out").absolute() / self.trace_path.name,
        )

    async def test_start_trace_already_initialized(self) -> None:
        """Tests a session initialized by someone else is left alone."""
        self.mock_tracing.initialize.side_effect = TracingStateError(
            "already initialized"
        )

        with self.assertRaises(TracingStateError):
            await self.manager.start_trace(self.config, self.output_dir)

        self.mock_tracing.terminate.assert_not_awaited()

    async def test_stop_trace(self) -> None:
        """Tests stop_trace() downloads the trace and checks the session."""
        await self.manager.start_trace(self.config, self.output_dir)

        self.assertEqual(await self.manager.stop_trace(), self.trace_path)

        self.mock_tracing.terminate_and_download.assert_awaited_once_with(
            str(self.output_dir), self.trace_path.name
        )
        self.mock_checker.verify_same_session.assert_called_once_with()
        self.assertIsNone(self.manager.state)

    async def test_stop_trace_without_trace(self) -> None:
        """Tests stop_trace() without a trace in progress raises."""
        with self.assertRaisesRegex(
            trace_session_errors.TraceSessionStateError, "No trace"
        ):
            await self.manager.stop_trace()

    async def test_stop_trace_download_failure(self) -> None:
        """Tests a failed download terminates the session and raises."""
        await self.manager.start_trace(self.config, self.output_dir)
        self.mock_tracing.terminate_and_download.side_effect = TracingError(
            "download failed"
        )
        self.mock_tracing.terminate.side_effect = TracingError(
            "terminate failed"
        )

        with self.assertRaisesRegex(TracingError, "download failed"):
            await self.manager.stop_trace()

        self.mock_tracing.terminate.assert_awaited_once_with()
        self.assertIsNone(self.manager.state)

    async def test_stop_trace_session_changed(self) -> None:
        """Tests stop_trace() raises if the session restarted."""
        await self.manager.start_trace(self.config, self.output_dir)
        self.mock_checker.verify_same_session.side_effect = RuntimeError(
            "session changed"
        )

        with self.assertRaisesRegex(RuntimeError, "session changed"):
            await self.manager.stop_trace()

        self.assertIsNone(self.manager.state)

    async def test_no_session_checker(self) -> None:
        """Tests tracing without a session checker."""
        manager = trace_session.TraceSessionManager(tracing=self.mock_tracing)

        await manager.start_trace(self.config, self.output_dir)

        self.assertEqual(await manager.stop_trace(), self.trace_path)

    async def test_reset_trace(self) -> None:
        """Tests reset_trace() aborts the trace and logs failures."""
        await self.manager.start_trace(self.config, self.output_dir)
        self.mock_tracing.is_session_initialized.return_value = True
        self.mock_tracing.terminate.side_effect = TracingError("failed")

        with self.assertLogs(trace_session._LOGGER, level="WARNING"):
            await self.manager.reset_trace()

        self.mock_tracing.terminate_and_download.assert_not_awaited()
        self.assertIsNone(self.manager.state)

    async def test_reset_trace_terminates(self) -> None:
        """Tests reset_trace() aborts an initialized trace."""
        await self.manager.start_trace(self.config, self.output_dir)
        self.mock_tracing.is_session_initialized.return_value = True

        await self.manager.reset_trace()

        self.mock_tracing.terminate.assert_awaited_once_with()
        self.assertIsNone(self.manager.state)

    async def test_reset_trace_without_trace(self) -> None:
        """Tests reset_trace() does nothing without a trace."""
        await self.manager.reset_trace()

        self.mock_tracing.terminate.assert_not_awaited()

    async def test_trace_session(self) -> None:
        """Tests trace_session() traces with the tracing affordance."""
        async with self.manager.trace_session(
            self.config, self.output_dir
        ) as session:
            with self.assertRaises(
                trace_session_errors.SessionStillActiveError
            ):
                _ = session.trace_path
            assert self.manager.state is not None
            self.assertEqual(self.manager.state.trace_path, self.trace_path)
            self.assertIs(self.manager.state.session, session)

        self.assertIsNone(self.manager.state)
        self.assertEqual(session.trace_path, self.trace_path)
        self.mock_tracing.trace_session.assert_called_once_with(
            categories=list(self.config.categories),
            buffer_size=self.config.buffer_size_mb,
            buffering_mode=self.config.buffering_mode,
            download=True,
            directory=str(self.output_dir),
            trace_file=self.trace_path.name,
        )
        self.assertSequenceEqual(
            self.mock_checker.mock_calls,
            [mock.call.record_session(), mock.call.verify_same_session()],
        )

    async def test_trace_session_workload_failure(self) -> None:
        """Tests a workload failure is raised, without a trace path."""
        with self.assertRaisesRegex(RuntimeError, "workload failure"):
            async with self.manager.trace_session(
                self.config, self.output_dir
            ) as session:
                raise RuntimeError("workload failure")

        with self.assertRaises(trace_session_errors.SessionStillActiveError):
            _ = session.trace_path
        self.mock_checker.verify_same_session.assert_not_called()
        self.assertIsNone(self.manager.state)

    async def test_trace_session_session_changed(self) -> None:
        """Tests trace_session() raises if the session restarted, without a
        trace path."""
        self.mock_checker.verify_same_session.side_effect = RuntimeError(
            "session changed"
        )

        with self.assertRaisesRegex(RuntimeError, "session changed"):
            async with self.manager.trace_session(
                self.config, self.output_dir
            ) as session:
                pass

        with self.assertRaises(trace_session_errors.SessionStillActiveError):
            _ = session.trace_path
        self.assertIsNone(self.manager.state)

    async def test_start_trace_in_trace_session(self) -> None:
        """Tests start_trace() raises in a trace_session() block."""
        async with self.manager.trace_session(self.config, self.output_dir):
            with self.assertRaisesRegex(
                trace_session_errors.TraceSessionStateError,
                "already in progress",
            ):
                await self.manager.start_trace(self.config, self.output_dir)

        self.mock_tracing.initialize.assert_not_called()

    async def test_nested_trace_session(self) -> None:
        """Tests a nested trace_session() raises."""
        async with self.manager.trace_session(self.config, self.output_dir):
            with self.assertRaisesRegex(
                trace_session_errors.TraceSessionStateError,
                "already in progress",
            ):
                async with self.manager.trace_session(
                    self.config, self.output_dir
                ):
                    pass

        self.mock_tracing.trace_session.assert_called_once()

    async def test_stop_trace_in_trace_session(self) -> None:
        """Tests stop_trace() raises in a trace_session() block."""
        async with self.manager.trace_session(self.config, self.output_dir):
            with self.assertRaisesRegex(
                trace_session_errors.TraceSessionStateError, "trace_session"
            ):
                await self.manager.stop_trace()

        self.mock_tracing.terminate_and_download.assert_not_awaited()

    async def test_trace_session_while_tracing(self) -> None:
        """Tests trace_session() raises while start_trace() is tracing."""
        await self.manager.start_trace(self.config, self.output_dir)

        with self.assertRaisesRegex(
            trace_session_errors.TraceSessionStateError, "already in progress"
        ):
            async with self.manager.trace_session(self.config, self.output_dir):
                pass


if __name__ == "__main__":
    unittest.main()
