# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for fuchsia_base_test.requirements."""

import asyncio
import dataclasses
import inspect
import os
import types
import typing
import unittest
from datetime import timedelta
from typing import Any, cast
from unittest import mock

from fuchsia_base_test import requirements
from fuchsia_base_test.requirements import (
    REQUIREMENTS_ATTR,
    Requirement,
    RequirementRunner,
    Scope,
    requires,
)
from honeydew import errors
from honeydew.utils import control_flows
from mobly import signals

# pylint: disable=protected-access


def _noop_on_failure(_req: Requirement):
    pass


@dataclasses.dataclass(frozen=True)
class _Tracking(Requirement):
    """Records `ensure` and `release` calls on `test.events`."""

    name: str
    secret: str | None = dataclasses.field(default=None, repr=False)

    async def ensure(self, test: Any) -> str:
        test.events.append(f"ensure:{self.name}")
        return f"value:{self.name}"

    async def release(self, test: Any) -> None:
        test.events.append(f"release:{self.name}")


@dataclasses.dataclass(frozen=True)
class _Volatile(_Tracking):
    """Tracking requirement that does not survive a reboot."""

    survives_reboot: bool = dataclasses.field(
        default=False, repr=False, compare=False, kw_only=True
    )


@dataclasses.dataclass(frozen=True)
class _Pair(Requirement):
    """Requirement with two identity fields."""

    name: str
    number: int

    async def ensure(self, test: Any) -> None:
        test.events.append(f"ensure:{self.name}")


@dataclasses.dataclass(frozen=True)
class _Flaky(Requirement):
    """Fails `fail_times` times before succeeding."""

    name: str
    fail_times: int = dataclasses.field(
        default=1, repr=False, compare=False, kw_only=True
    )

    async def ensure(self, test: Any) -> None:
        test.attempts += 1
        if test.attempts <= self.fail_times:
            raise RuntimeError(f"attempt {test.attempts} failed")


@dataclasses.dataclass(frozen=True)
class _FailingRelease(_Tracking):
    """Tracking requirement whose `release` raises."""

    async def release(self, test: Any) -> None:
        test.events.append(f"release_attempt:{self.name}")
        raise RuntimeError("release failed")


class _Harness:
    """Minimal stand-in for a FuchsiaBaseTest."""

    def __init__(self) -> None:
        self.events: list[str] = []
        self.attempts = 0
        self.user_params: dict[str, Any] = {}
        self.current_test_info: Any = None


class RequirementModelTest(unittest.IsolatedAsyncioTestCase):
    """Tests for `Requirement` and `@requires`."""

    def test_defaults_key_and_equality(self) -> None:
        req = _Tracking("a", secret="hidden")
        self.assertEqual(req.scope, Scope.CLASS)
        self.assertTrue(req.survives_reboot)
        self.assertEqual(req.max_tries, 1)
        # Keyword-only metadata and `repr=False` fields are not in the key.
        self.assertEqual(req.key, "_Tracking('a')")
        self.assertEqual(req, _Tracking("a", secret="hidden", scope=Scope.TEST))
        self.assertNotEqual(req, _Tracking("b"))
        with self.assertRaises(dataclasses.FrozenInstanceError):
            # Deliberately mutating frozen dataclass, to test immutability.
            # pyrefly: ignore[read-only]
            req.max_tries = 2

    async def test_base_requirement_ensure_raises_not_implemented(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Incomplete(Requirement):
            pass

        with self.assertRaises(NotImplementedError):
            # Deliberately invalid, to test NotImplementedError without a test.
            # pyrefly: ignore[bad-argument-type]
            await _Incomplete().ensure(None)

    def test_kw_only_subclass_fields_included_in_key(self) -> None:
        @dataclasses.dataclass(frozen=True, kw_only=True)
        class _KwOnlyReq(Requirement):
            name: str
            secret: str = dataclasses.field(default="x", repr=False)

        a = _KwOnlyReq(name="a")
        b = _KwOnlyReq(name="b", scope=Scope.TEST)
        self.assertEqual(a.key, "_KwOnlyReq('a')")
        self.assertEqual(b.key, "_KwOnlyReq('b')")
        self.assertNotEqual(a.key, b.key)

    def test_requires_annotates_without_wrapping(self) -> None:
        async def test_fn(self: Any, count: int = 5) -> int:
            return count

        sig = inspect.signature(test_fn)
        decorated = requires(_Tracking("a"))(requires(_Tracking("b"))(test_fn))
        self.assertIs(decorated, test_fn)
        self.assertEqual(inspect.signature(decorated), sig)
        # Stacked decorators keep top-down declaration order.
        self.assertEqual(
            getattr(decorated, REQUIREMENTS_ATTR),
            [_Tracking("a"), _Tracking("b")],
        )


class RequirementRunnerTest(unittest.IsolatedAsyncioTestCase):
    """Tests for `RequirementRunner`."""

    def setUp(self) -> None:
        super().setUp()
        self.enterContext(mock.patch.dict(os.environ, {}, clear=True))
        self.enterContext(
            mock.patch.object(requirements, "_RETRY_DELAY_SECS", 0)
        )
        self.harness: Any = cast(Any, _Harness())
        self.runner = RequirementRunner(self.harness)

    async def test_satisfy_deduplicates_by_key(self) -> None:
        first = _Tracking("a", scope=Scope.CLASS)
        dup = _Tracking("a", scope=Scope.TEST)
        await self.runner.satisfy([first, dup, _Tracking("b")])
        await self.runner.satisfy([_Tracking("a"), _Tracking("b")])
        self.assertEqual(self.harness.events, ["ensure:a", "ensure:b"])
        self.assertEqual(self.runner._states[first.key].req.scope, Scope.CLASS)

    async def test_value_returns_ensure_result(self) -> None:
        await self.runner.satisfy([_Tracking("a"), _Volatile("b")])
        self.assertEqual(self.runner.value(_Tracking("a")), "value:a")
        self.assertEqual(self.runner.value("_Volatile"), "value:b")
        # The most recently satisfied match wins for class targets.
        self.assertEqual(self.runner.value(_Tracking), "value:b")
        self.runner.invalidate_volatile()
        with self.assertRaises(KeyError):
            self.runner.value(_Volatile)

    async def test_satisfy_retries_up_to_max_tries(self) -> None:
        with (
            mock.patch.object(requirements, "_RETRY_DELAY_SECS", 1.0),
            mock.patch.object(requirements, "_MAX_RETRY_DELAY_SECS", 3.0),
            mock.patch.object(
                control_flows, "sleep_for_duration", autospec=True
            ) as mock_sleep,
        ):
            await self.runner.satisfy([_Flaky("a", fail_times=3, max_tries=4)])
        self.assertEqual(self.harness.attempts, 4)
        # Waits between attempts with capped exponential backoff.
        self.assertEqual(
            mock_sleep.await_args_list,
            [
                mock.call(timedelta(seconds=1.0)),
                mock.call(timedelta(seconds=2.0)),
                mock.call(timedelta(seconds=3.0)),
            ],
        )

    async def test_satisfy_does_not_retry_fatal_device_errors(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _DeviceGone(Requirement):
            async def ensure(self, test: Any) -> None:
                test.attempts += 1
                raise errors.FatalDeviceError("device is gone")

        with self.assertRaises(errors.FatalDeviceError):
            await self.runner.satisfy([_DeviceGone(max_tries=3)])
        self.assertEqual(self.harness.attempts, 1)

    async def test_satisfy_does_not_retry_non_transient_errors(self) -> None:
        for err in (
            errors.NotSupportedError("unsupported"),
            errors.NotEnabledError("disabled"),
            errors.ConfigError("bad config"),
            control_flows.RetryAbortingError("abort"),
        ):
            with self.subTest(err=type(err).__name__):
                self.harness.attempts = 0
                on_failure = mock.create_autospec(_noop_on_failure)
                runner = RequirementRunner(self.harness, on_failure=on_failure)

                @dataclasses.dataclass(frozen=True)
                class _NonRetriable(Requirement):
                    error: Exception = err

                    async def ensure(self, test: Any) -> None:
                        test.attempts += 1
                        raise self.error

                req = _NonRetriable(max_tries=3)
                with self.assertRaises(signals.TestError):
                    await runner.satisfy([req])
                self.assertEqual(self.harness.attempts, 1)
                on_failure.assert_called_once_with(req)

    async def test_satisfy_retries_control_flows_retriable_error(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Retriable(Requirement):
            fail_times: int = 1

            async def ensure(self, test: Any) -> str:
                test.attempts += 1
                if test.attempts <= self.fail_times:
                    raise control_flows.RetriableError("try again")
                return "ok"

        await self.runner.satisfy([_Retriable(fail_times=2, max_tries=3)])
        self.assertEqual(self.harness.attempts, 3)

        self.harness.attempts = 0
        with self.assertRaisesRegex(signals.TestError, "failed after 2 tries"):
            await self.runner.satisfy([_Retriable(fail_times=5, max_tries=2)])

    async def test_satisfy_does_not_retry_programming_errors(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Buggy(Requirement):
            error: Exception = dataclasses.field(
                default_factory=lambda: TypeError("bug")
            )

            async def ensure(self, test: Any) -> None:
                test.attempts += 1
                raise self.error

        for err in (
            TypeError("bug"),
            NotImplementedError("todo"),
            RecursionError("cycle"),
        ):
            self.harness.attempts = 0
            with self.subTest(err=type(err).__name__):
                with self.assertRaises(type(err)):
                    await self.runner.satisfy([_Buggy(max_tries=3, error=err)])
                self.assertEqual(self.harness.attempts, 1)

    async def test_satisfy_does_not_retry_mobly_signals(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Skipping(Requirement):
            async def ensure(self, test: Any) -> None:
                test.attempts += 1
                raise signals.TestSkip("skip")

        with self.assertRaises(signals.TestSkip):
            await self.runner.satisfy([_Skipping(max_tries=3)])
        self.assertEqual(self.harness.attempts, 1)

    async def test_satisfy_failure_invokes_on_failure(self) -> None:
        on_failure = mock.create_autospec(_noop_on_failure)
        runner = RequirementRunner(self.harness, on_failure=on_failure)
        req = _Flaky("a", fail_times=5, max_tries=2)
        with self.assertRaisesRegex(signals.TestError, "failed after 2 tries"):
            await runner.satisfy([req])
        self.assertEqual(self.harness.attempts, 2)
        on_failure.assert_called_once_with(req)

    async def test_satisfy_failure_without_on_failure(self) -> None:
        with self.assertRaisesRegex(signals.TestError, "failed after 1 tries"):
            await self.runner.satisfy([_Flaky("a")])

    async def test_skip_requirements_locally_but_not_in_infra(self) -> None:
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements(None)
        )
        await self.runner.satisfy([_Tracking("none")])
        self.assertEqual(self.harness.events, ["ensure:none"])

        self.harness.events.clear()
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements("_Tracking('a'), _Volatile")
        )
        await self.runner.satisfy(
            [_Tracking("a"), _Tracking("b"), _Volatile("c")]
        )
        self.assertEqual(self.harness.events, ["ensure:b"])

        # Passing None clears previously skipped entries.
        self.harness.events.clear()
        self.runner.set_skip_requirements(None)
        await self.runner.satisfy([_Tracking("cleared")])
        self.assertEqual(self.harness.events, ["ensure:cleared"])

        # Keys with more than one identity field need the list form.
        self.harness.events.clear()
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements(["_Pair('x', 1)"])
        )
        await self.runner.satisfy([_Pair("x", 1), _Pair("y", 2)])
        self.assertEqual(self.harness.events, ["ensure:y"])

        for bad_param in (b"*", {"a": 1}, 123):
            with self.subTest(bad_param=bad_param):
                with self.assertRaises(ValueError):
                    requirements.parse_skip_requirements(bad_param)

        # "*" and "all" (in any case) skip all requirements.
        self.harness.events.clear()
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements("*")
        )
        await self.runner.satisfy([_Tracking("d")])
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements(["ALL"])
        )
        await self.runner.satisfy([_Volatile("e")])
        self.assertEqual(self.harness.events, [])

        # Skipping is ignored in infra, logging the warning once per config.
        os.environ["SWARMING_TASK_ID"] = "123"
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements(["*"])
        )
        with self.assertLogs(requirements._LOGGER, "WARNING") as logs:
            await self.runner.satisfy([_Tracking("a"), _Tracking("d")])
        self.assertEqual(
            sum("Ignoring skipped requirements" in m for m in logs.output), 1
        )
        del os.environ["SWARMING_TASK_ID"]
        os.environ["BOTANIST_CONFIG"] = "/tmp/botanist.json"
        self.runner.set_skip_requirements(
            requirements.parse_skip_requirements(["all"])
        )
        await self.runner.satisfy([_Volatile("c")])
        self.assertEqual(
            self.harness.events, ["ensure:a", "ensure:d", "ensure:c"]
        )

    def test_collect_class_and_test_requirements(self) -> None:
        base_req = _Tracking("base")
        sub_req = _Tracking("sub")
        test_scoped = _Tracking("per_test", scope=Scope.TEST)
        method_req = _Tracking("method")

        @requires(base_req)
        class _Base(_Harness):
            pass

        @requires(sub_req, test_scoped)
        class _Sub(_Base):
            @requires(method_req)
            async def test_one(self) -> None:
                pass

        suite: Any = _Sub()
        runner = RequirementRunner(suite)
        self.assertEqual(
            runner.collect_class_requirements(), [base_req, sub_req]
        )
        suite.current_test_info = types.SimpleNamespace(name="test_one")
        self.assertEqual(
            runner.collect_test_requirements(), [test_scoped, method_req]
        )

    async def test_invalidated_class_requirements_are_collected_per_test(
        self,
    ) -> None:
        volatile, persistent = _Volatile("v"), _Tracking("p")

        @requires(volatile, persistent)
        class _Suite(_Harness):
            pass

        suite: Any = _Suite()
        runner = RequirementRunner(suite)
        await runner.satisfy(runner.collect_class_requirements())
        self.assertEqual(runner.collect_test_requirements(), [])
        runner.invalidate_volatile()
        self.assertEqual(runner.collect_test_requirements(), [volatile])

    async def test_invalidated_ensured_requirements_are_collected_per_test(
        self,
    ) -> None:
        ensured = _Volatile("ensured")
        test_scoped = _Volatile("per_test", scope=Scope.TEST)
        await self.runner.satisfy([ensured, test_scoped])
        self.runner.invalidate_volatile()

        # Class-scoped requirements are satisfied again however they were
        # first satisfied. Test-scoped ones only when declared.
        self.assertEqual(self.runner.collect_test_requirements(), [ensured])

    async def test_satisfy_again_requirements_invalidated_while_satisfying(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Rebooting(_Tracking):
            """Invalidates volatile requirements, like a reboot would."""

            async def ensure(self, test: Any) -> str:
                test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner
        await self.runner.satisfy([_Volatile("v"), _Rebooting("reboot")])

        self.assertEqual(
            self.harness.events, ["ensure:v", "ensure:reboot", "ensure:v"]
        )
        self.assertEqual(self.runner.value(_Volatile), "value:v")

    async def test_satisfy_again_held_requirements_invalidated_while_satisfying(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Rebooting(_Tracking):
            """Invalidates volatile requirements, like a reboot would."""

            async def ensure(self, test: Any) -> str:
                test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner
        await self.runner.satisfy([_Volatile("held")])
        self.harness.events.clear()

        await self.runner.satisfy([_Rebooting("reboot")])

        self.assertEqual(self.harness.events, ["ensure:reboot", "ensure:held"])
        self.assertEqual(self.runner.value(_Volatile), "value:held")

    async def test_satisfy_again_nested_requirements_invalidated_later(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Nesting(_Tracking):
            """Satisfies a volatile requirement from its own `ensure()`."""

            async def ensure(self, test: Any) -> str:
                await test.runner.satisfy([_Volatile("nested")])
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _Rebooting(_Tracking):
            """Invalidates volatile requirements, like a reboot would."""

            async def ensure(self, test: Any) -> str:
                test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner
        await self.runner.satisfy([_Nesting("outer"), _Rebooting("reboot")])

        self.assertEqual(
            self.harness.events,
            ["ensure:nested", "ensure:outer", "ensure:reboot", "ensure:nested"],
        )
        self.assertEqual(self.runner.value(_Volatile), "value:nested")
        self.assertIsNone(self.runner._satisfied_in_call)

    async def test_satisfy_gives_up_on_requirements_always_invalidated(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _RebootingVolatile(_Volatile):
            """Volatile requirement that invalidates volatile requirements."""

            async def ensure(self, test: Any) -> str:
                test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner

        # Satisfying each one invalidates the other.
        with self.assertRaisesRegex(signals.TestError, "still invalidated"):
            await self.runner.satisfy(
                [_RebootingVolatile("a"), _RebootingVolatile("b")]
            )
        self.assertEqual(
            self.harness.events,
            ["ensure:a", "ensure:b"] * requirements._MAX_SATISFY_PASSES,
        )

    async def test_satisfy_reports_each_invalidated_requirement_once(
        self,
    ) -> None:
        @dataclasses.dataclass(frozen=True)
        class _RebootingVolatile(_Volatile):
            """Volatile requirement that invalidates volatile requirements."""

            async def ensure(self, test: Any) -> str:
                test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner
        await self.runner.satisfy([_Volatile("held")])

        # The held requirement is invalidated in every pass.
        with self.assertRaises(signals.TestError) as cm:
            await self.runner.satisfy(
                [_RebootingVolatile("a"), _RebootingVolatile("b")]
            )
        self.assertEqual(str(cm.exception).count("_Volatile('held')"), 1)
        self.assertEqual(str(cm.exception).count("_RebootingVolatile('a')"), 1)
        self.assertIsNone(self.runner._satisfied_in_call)

    async def test_invalidate_by_instance_class_and_name(self) -> None:
        a1, a2, v = _Tracking("a1"), _Tracking("a2"), _Volatile("v")
        await self.runner.satisfy([a1, a2, v])

        self.harness.events.clear()
        self.runner.invalidate(a1)
        await self.runner.satisfy([a1, a2, v])
        self.assertEqual(self.harness.events, ["ensure:a1"])

        self.harness.events.clear()
        self.runner.invalidate(_Tracking)
        await self.runner.satisfy([a1, a2, v])
        self.assertEqual(
            self.harness.events, ["ensure:a1", "ensure:a2", "ensure:v"]
        )

        self.harness.events.clear()
        self.runner.invalidate(a2.key)
        self.runner.invalidate("_Volatile")
        await self.runner.satisfy([a1, a2, v])
        self.assertEqual(self.harness.events, ["ensure:a2", "ensure:v"])

        self.harness.events.clear()
        self.runner.invalidate(
            lambda r: isinstance(r, _Tracking) and r.name == "a1"
        )
        await self.runner.satisfy([a1, a2, v])
        self.assertEqual(self.harness.events, ["ensure:a1"])

    async def test_satisfy_concurrent_gather_preserves_state(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Yielding(_Tracking):
            async def ensure(self, test: Any) -> str:
                await asyncio.sleep(0)
                return await super().ensure(test)

        a, b = _Yielding("a"), _Yielding("b")
        await asyncio.gather(
            self.runner.satisfy([a]),
            self.runner.satisfy([a, b]),
        )
        self.assertEqual(self.harness.events, ["ensure:a", "ensure:b"])
        self.assertIsNone(self.runner._satisfied_in_call)

    async def test_satisfy_nested_gather_deduplicates_in_flight(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _Yielding(_Tracking):
            async def ensure(self, test: Any) -> str:
                await asyncio.sleep(0)
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _ParentGather(Requirement):
            async def ensure(self, test: Any) -> None:
                await asyncio.gather(
                    test.runner.satisfy([_Yielding("shared"), _Yielding("c1")]),
                    test.runner.satisfy([_Yielding("shared"), _Yielding("c2")]),
                )

        self.harness.runner = self.runner
        await self.runner.satisfy([_ParentGather()])
        self.assertEqual(self.harness.events.count("ensure:shared"), 1)
        self.assertIn("ensure:c1", self.harness.events)
        self.assertIn("ensure:c2", self.harness.events)
        self.assertIsNone(self.runner._satisfied_in_call)

    async def test_satisfy_circular_dependency_raises_value_error(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _CycleB(Requirement):
            async def ensure(self, test: Any) -> None:
                await test.runner.satisfy([_CycleA()])

        @dataclasses.dataclass(frozen=True)
        class _CycleA(Requirement):
            async def ensure(self, test: Any) -> None:
                await test.runner.satisfy([_CycleB()])

        self.harness.runner = self.runner
        with self.assertRaisesRegex(
            ValueError, "Circular requirement dependency"
        ):
            await self.runner.satisfy([_CycleA()])
        self.assertIsNone(self.runner._satisfied_in_call)

    async def test_satisfy_concurrent_gather_propagates_failure_without_retrying(
        self,
    ) -> None:
        ensure_calls = 0

        @dataclasses.dataclass(frozen=True)
        class _YieldingFailing(Requirement):
            async def ensure(self, test: Any) -> None:
                nonlocal ensure_calls
                ensure_calls += 1
                await asyncio.sleep(0)
                raise errors.ConfigError("bad config")

        @dataclasses.dataclass(frozen=True)
        class _ParentGather(Requirement):
            async def ensure(self, test: Any) -> None:
                results = await asyncio.gather(
                    test.runner.satisfy([_YieldingFailing()]),
                    test.runner.satisfy([_YieldingFailing()]),
                    return_exceptions=True,
                )
                for result in results:
                    assert isinstance(result, signals.TestError)
                raise results[0]

        on_failure = mock.create_autospec(_noop_on_failure)
        runner = RequirementRunner(self.harness, on_failure=on_failure)
        self.harness.runner = runner
        with self.assertRaises(signals.TestError):
            await runner.satisfy([_ParentGather()])
        self.assertEqual(ensure_calls, 1)
        self.assertEqual(on_failure.call_count, 1)

    async def test_concurrent_nested_satisfy_isolates_in_loop_sets(
        self,
    ) -> None:
        """Verifies concurrent nested satisfy() calls keep independent in_loop sets."""
        req1_started = asyncio.Event()
        req2_started = asyncio.Event()
        req1_ensure_count = 0
        req2_ensure_count = 0

        @dataclasses.dataclass(frozen=True)
        class _ConcurrentNested(Requirement):
            name: str

            async def ensure(self, test: Any) -> str:
                nonlocal req1_ensure_count, req2_ensure_count
                if self.name == "one":
                    req1_ensure_count += 1
                    req1_started.set()
                    if req1_ensure_count == 1:
                        await req2_started.wait()
                else:
                    req2_ensure_count += 1
                    await req1_started.wait()
                    req2_started.set()
                    if req2_ensure_count == 1:
                        # Yield so Task 1 finishes its inner satisfy() first.
                        await asyncio.sleep(0)
                return f"ok:{self.name}"

        @dataclasses.dataclass(frozen=True)
        class _InvalidateBoth(Requirement):
            async def ensure(self, test: Any) -> None:
                self.runner_ref.invalidate(_ConcurrentNested("one"))
                self.runner_ref.invalidate(_ConcurrentNested("two"))

            @property
            def runner_ref(self) -> RequirementRunner:
                return outer_runner

        @dataclasses.dataclass(frozen=True)
        class _OuterGather(Requirement):
            async def ensure(self, test: Any) -> None:
                await asyncio.gather(
                    outer_runner.satisfy([_ConcurrentNested("one")]),
                    outer_runner.satisfy([_ConcurrentNested("two")]),
                )

        outer_runner = RequirementRunner(self.harness)
        await outer_runner.satisfy([_OuterGather(), _InvalidateBoth()])

        self.assertGreaterEqual(req1_ensure_count, 2)
        self.assertGreaterEqual(req2_ensure_count, 2)
        self.assertEqual(outer_runner.value(_ConcurrentNested("one")), "ok:one")
        self.assertEqual(outer_runner.value(_ConcurrentNested("two")), "ok:two")

    async def test_detached_task_does_not_bypass_satisfy_lock(self) -> None:
        bg_proceed = asyncio.Event()
        holder_entered = asyncio.Event()
        holder_release = asyncio.Event()
        detached_tasks: list[asyncio.Task[None]] = []

        @dataclasses.dataclass(frozen=True)
        class _Spawning(_Tracking):
            async def ensure(self, test: Any) -> str:
                async def bg() -> None:
                    await bg_proceed.wait()
                    await test.runner.satisfy([_Tracking("bg")])

                detached_tasks.append(asyncio.create_task(bg()))
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _Blocking(_Tracking):
            async def ensure(self, test: Any) -> str:
                holder_entered.set()
                await holder_release.wait()
                return await super().ensure(test)

        self.harness.runner = self.runner
        await self.runner.satisfy([_Spawning("outer")])
        self.assertIsNone(self.runner._satisfied_in_call)

        # Acquire _satisfy_lock via another satisfy() call while unblocking the
        # detached task; if outer's _SatisfyContext remained active, bg() would
        # bypass _satisfy_lock immediately instead of waiting for holder.
        holder_task = asyncio.create_task(
            self.runner.satisfy([_Blocking("holder")])
        )
        await holder_entered.wait()
        bg_proceed.set()
        await asyncio.sleep(0)
        self.assertEqual(self.harness.events, ["ensure:outer"])

        holder_release.set()
        await holder_task
        await asyncio.gather(*detached_tasks)
        self.assertEqual(self.runner.value(_Tracking("bg")), "value:bg")
        self.assertEqual(
            self.harness.events,
            ["ensure:outer", "ensure:holder", "ensure:bg"],
        )

    async def test_invalidate_test_scoped_preserves_class_requirements(
        self,
    ) -> None:
        cls_req = _Tracking("cls", scope=Scope.CLASS)
        test_req = _Tracking("tst", scope=Scope.TEST)
        await self.runner.satisfy([cls_req, test_req])

        self.runner.invalidate_test_scoped()

        self.assertEqual(self.runner.value(cls_req), "value:cls")
        with self.assertRaises(KeyError):
            self.runner.value(test_req)

    async def test_resatisfying_with_different_scope_updates_order(
        self,
    ) -> None:
        await self.runner.satisfy([_Tracking("a", scope=Scope.TEST)])
        self.runner.invalidate_test_scoped()
        await self.runner.satisfy([_Tracking("a", scope=Scope.CLASS)])

        self.assertEqual(
            list(self.runner._states.values())[0].req.scope, Scope.CLASS
        )
        self.runner.invalidate_test_scoped()
        self.assertEqual(self.runner.value(_Tracking("a")), "value:a")

    async def test_release_all_is_lifo_and_best_effort(self) -> None:
        first, middle, last = (
            _Tracking("first"),
            _FailingRelease("middle"),
            _Volatile("last"),
        )
        await self.runner.satisfy([first, middle, last])
        # Requirements satisfied again after invalidation are released once.
        self.runner.invalidate_volatile()
        await self.runner.satisfy([last])
        self.harness.events.clear()

        await self.runner.release_all()
        self.assertEqual(
            self.harness.events,
            ["release:last", "release_attempt:middle", "release:first"],
        )

        self.harness.events.clear()
        await self.runner.release_all()
        self.assertEqual(self.harness.events, [])

    async def test_release_all_propagates_non_retriable_errors_without_continuing(
        self,
    ) -> None:
        for exc in (
            errors.FatalDeviceError("device is gone"),
            signals.TestAbortAll("abort"),
            NotImplementedError("todo"),
            RecursionError("cycle"),
        ):
            with self.subTest(exc=type(exc).__name__):

                @dataclasses.dataclass(frozen=True)
                class _AbortingRelease(_Tracking):
                    err: Exception = exc

                    async def release(self, test: Any) -> None:
                        raise self.err

                self.harness.events.clear()
                await self.runner.satisfy(
                    [_Tracking("earlier"), _AbortingRelease("gone", err=exc)]
                )
                self.harness.events.clear()

                with self.assertRaises(type(exc)):
                    await self.runner.release_all()
                # Earlier requirements are not released after an aborting error.
                self.assertEqual(self.harness.events, [])
                with self.assertRaises(KeyError):
                    self.runner.value(_AbortingRelease)
                self.assertEqual(self.runner._states, {})

    def test_type_annotations_resolvable_at_runtime(self) -> None:
        for obj in (
            Requirement.ensure,
            Requirement.release,
            RequirementRunner.__init__,
        ):
            with self.subTest(obj=obj.__qualname__):
                self.assertIn("test", typing.get_type_hints(obj))
                self.assertIn("test", inspect.signature(obj).parameters)

    async def test_volatile_parent_nested_ensure_and_re_satisfy_no_cycle(
        self,
    ) -> None:
        child = _Tracking("child")

        @dataclasses.dataclass(frozen=True)
        class _VolatileWithNested(_Tracking):
            survives_reboot: bool = dataclasses.field(
                default=False, repr=False, compare=False, kw_only=True
            )

            async def ensure(self, test: Any) -> str:
                await test.runner.satisfy([child])
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _InvalidatesVolatile(_Tracking):
            pass_num: int = 0

            async def ensure(self, test: Any) -> str:
                if test.events.count(f"ensure:{self.name}") == 0:
                    test.runner.invalidate_volatile()
                return await super().ensure(test)

        self.harness.runner = self.runner
        parent = _VolatileWithNested("parent")
        invalidator = _InvalidatesVolatile("invalidator")
        await self.runner.satisfy([parent, invalidator])

        self.assertEqual(
            self.harness.events,
            [
                "ensure:child",
                "ensure:parent",
                "ensure:invalidator",
                "ensure:parent",
            ],
        )

    async def test_concurrent_mutual_cycle_raises_instead_of_deadlocking(
        self,
    ) -> None:
        a_started = asyncio.Event()
        b_started = asyncio.Event()

        @dataclasses.dataclass(frozen=True)
        class _Mutual(_Tracking):
            peer_ref: list[Requirement] = dataclasses.field(
                default_factory=list, repr=False, compare=False
            )
            own_started: asyncio.Event | None = dataclasses.field(
                default=None, repr=False, compare=False
            )
            peer_started: asyncio.Event | None = dataclasses.field(
                default=None, repr=False, compare=False
            )

            async def ensure(self, test: Any) -> str:
                assert (
                    self.own_started is not None
                    and self.peer_started is not None
                )
                self.own_started.set()
                await self.peer_started.wait()
                await test.runner.satisfy(self.peer_ref)
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _GatherOuter(_Tracking):
            async def ensure(self, test: Any) -> str:
                req_a = _Mutual(
                    "a",
                    own_started=a_started,
                    peer_started=b_started,
                )
                req_b = _Mutual(
                    "b",
                    own_started=b_started,
                    peer_started=a_started,
                )
                req_a.peer_ref.append(req_b)
                req_b.peer_ref.append(req_a)
                await asyncio.gather(
                    test.runner.satisfy([req_a]),
                    test.runner.satisfy([req_b]),
                )
                return "outer"

        self.harness.runner = self.runner
        with self.assertRaisesRegex(
            ValueError, "Circular requirement dependency"
        ):
            await asyncio.wait_for(
                self.runner.satisfy([_GatherOuter("outer")]), timeout=2.0
            )

    async def test_cancelled_in_flight_owner_lets_sibling_retry(self) -> None:
        started = asyncio.Event()
        proceed = asyncio.Event()
        test_case = self

        @dataclasses.dataclass(frozen=True)
        class _SlowThenFast(_Tracking):
            async def ensure(self, test: Any) -> str:
                if not started.is_set():
                    started.set()
                    await proceed.wait()
                return await super().ensure(test)

        @dataclasses.dataclass(frozen=True)
        class _Coordinator(_Tracking):
            async def ensure(self, test: Any) -> str:
                req = _SlowThenFast("shared")
                t1 = asyncio.create_task(test.runner.satisfy([req]))
                await started.wait()
                t2 = asyncio.create_task(test.runner.satisfy([req]))
                await asyncio.sleep(0)
                t1.cancel()
                with test_case.assertRaises(asyncio.CancelledError):
                    await t1
                await t2
                return "done"

        self.harness.runner = self.runner
        await self.runner.satisfy([_Coordinator("coord")])
        self.assertEqual(self.runner.value(_SlowThenFast), "value:shared")

    async def test_release_all_continues_on_retry_aborting_error(self) -> None:
        @dataclasses.dataclass(frozen=True)
        class _AbortRetryRelease(_Tracking):
            async def release(self, test: Any) -> None:
                raise control_flows.RetryAbortingError("stop retrying")

        await self.runner.satisfy(
            [_Tracking("first"), _AbortRetryRelease("second")]
        )
        self.harness.events.clear()

        await self.runner.release_all()
        self.assertEqual(self.harness.events, ["release:first"])
        self.assertEqual(self.runner._states, {})


if __name__ == "__main__":
    unittest.main()
