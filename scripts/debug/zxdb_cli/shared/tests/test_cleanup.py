# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for shared.cleanup.await_shielded_cleanup."""

import asyncio
import contextlib
import logging
import unittest
from collections.abc import AsyncIterator

from shared import cleanup

_LOGGER = logging.getLogger("shared.tests.test_cleanup")


@contextlib.asynccontextmanager
async def _cleanup_waiter_context(
    failure_context: str = "Daemon cleanup failed",
    *,
    error: Exception | None = None,
) -> AsyncIterator[
    tuple[asyncio.Task[None], asyncio.Task[None], asyncio.Event]
]:
    cleanup_started = asyncio.Event()
    release_cleanup = asyncio.Event()

    async def blocking_cleanup() -> None:
        cleanup_started.set()
        await release_cleanup.wait()
        if error is not None:
            raise error

    cleanup_task = asyncio.create_task(blocking_cleanup())
    waiter_task = asyncio.create_task(
        cleanup.await_shielded_cleanup(cleanup_task, _LOGGER, failure_context)
    )
    try:
        await asyncio.wait_for(cleanup_started.wait(), timeout=1.0)
        yield cleanup_task, waiter_task, release_cleanup
    finally:
        release_cleanup.set()
        if not waiter_task.done():
            waiter_task.cancel()
        if not cleanup_task.done():
            cleanup_task.cancel()
        await asyncio.gather(waiter_task, cleanup_task, return_exceptions=True)


class TestAwaitShieldedCleanup(unittest.IsolatedAsyncioTestCase):
    async def test_succeeds_without_warning(self) -> None:
        finished = asyncio.Event()

        async def do_cleanup() -> None:
            finished.set()

        task = asyncio.create_task(do_cleanup())
        with self.assertNoLogs(_LOGGER, level="WARNING"):
            await cleanup.await_shielded_cleanup(
                task, _LOGGER, "Cleanup failed"
            )
        self.assertTrue(finished.is_set())

    async def test_logs_warning_on_non_cancelled_failure(self) -> None:
        async def failing_cleanup() -> None:
            raise RuntimeError("cleanup boom")

        task = asyncio.create_task(failing_cleanup())
        with self.assertLogs(_LOGGER, level="WARNING") as logs:
            await cleanup.await_shielded_cleanup(
                task, _LOGGER, "Daemon cleanup failed"
            )

        log_output = "\n".join(logs.output)
        self.assertIn("Daemon cleanup failed", log_output)
        self.assertIn("cleanup boom", log_output)

    async def test_defers_repeated_cancellations_and_logs_failure_before_reraising(
        self,
    ) -> None:
        async with _cleanup_waiter_context(
            "Daemon startup process cleanup failed",
            error=RuntimeError("cleanup failed"),
        ) as (cleanup_task, waiter_task, release_cleanup):
            waiter_task.cancel()
            await asyncio.sleep(0)
            waiter_task.cancel()
            await asyncio.sleep(0)
            self.assertFalse(waiter_task.done())
            self.assertFalse(cleanup_task.done())

            with self.assertLogs(_LOGGER, level="WARNING") as logs:
                release_cleanup.set()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(waiter_task, timeout=1.0)

            log_output = "\n".join(logs.output)
            self.assertIn("Daemon startup process cleanup failed", log_output)
            self.assertIn("cleanup failed", log_output)
            self.assertTrue(cleanup_task.done())
            self.assertFalse(cleanup_task.cancelled())

    async def test_externally_cancelled_cleanup_task_does_not_log_or_raise(
        self,
    ) -> None:
        async with _cleanup_waiter_context() as (
            cleanup_task,
            waiter_task,
            _release_cleanup,
        ):
            with self.assertNoLogs(_LOGGER, level="WARNING"):
                cleanup_task.cancel()
                await asyncio.wait_for(waiter_task, timeout=1.0)
            self.assertTrue(cleanup_task.cancelled())

    async def test_externally_cancelled_cleanup_task_still_reraises_deferred_cancel(
        self,
    ) -> None:
        async with _cleanup_waiter_context() as (
            cleanup_task,
            waiter_task,
            _release_cleanup,
        ):
            waiter_task.cancel()
            await asyncio.sleep(0)
            self.assertFalse(waiter_task.done())

            with self.assertNoLogs(_LOGGER, level="WARNING"):
                cleanup_task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(waiter_task, timeout=1.0)
            self.assertTrue(cleanup_task.cancelled())

    async def test_simultaneous_external_and_waiter_cancellation_reraises_cancel(
        self,
    ) -> None:
        async with _cleanup_waiter_context() as (
            cleanup_task,
            waiter_task,
            _release_cleanup,
        ):
            with self.assertNoLogs(_LOGGER, level="WARNING"):
                cleanup_task.cancel()
                waiter_task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await asyncio.wait_for(waiter_task, timeout=1.0)
            self.assertTrue(cleanup_task.cancelled())


if __name__ == "__main__":
    unittest.main()
