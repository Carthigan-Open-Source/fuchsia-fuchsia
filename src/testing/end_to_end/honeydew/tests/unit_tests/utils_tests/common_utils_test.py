# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.utils.common.py."""

import math
import signal
import time
import unittest
from collections.abc import Callable
from typing import Any
from unittest import mock

from honeydew import errors
from honeydew.utils import common
from mobly import signals
from parameterized import param, parameterized

CONFIG_DICT: dict[str, Any] = {
    "affordances": {
        "tracing": {
            "implementation": "ffx",
        },
    },
    "transports": {
        "ffx": {
            "ssh_keepalive_timeout": 123,
        },
    },
    "supported": {
        "features": [
            "trace",
            "inspect",
            "snapshot",
        ]
    },
}


def _custom_test_name_func(
    testcase_func: Callable[..., None], _: str, param_arg: param
) -> str:
    """Custom test name function method."""
    test_func_name: str = testcase_func.__name__
    test_label: str = parameterized.to_safe_name(param_arg.kwargs["label"])

    return f"{test_func_name}_with_{test_label}"


class CommonUtilsTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for honeydew.utils.common.py."""

    def setUp(self) -> None:
        super().setUp()
        # Register Mobly signals like mobly_controller does.
        self.enterContext(
            mock.patch.object(
                errors, "_non_retriable_errors", (signals.TestSignal,)
            )
        )

    def test_register_non_retriable_errors(self) -> None:
        """Test case for errors.register_non_retriable_errors() adding each
        type once."""
        errors.register_non_retriable_errors(KeyError, signals.TestSignal)
        self.assertEqual(
            errors.non_retriable_errors(), (signals.TestSignal, KeyError)
        )

    @mock.patch("asyncio.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    async def test_wait_for_state_retries_unregistered_signals(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state() retrying Mobly signals when
        they are not registered as non-retriable."""

        def _state_fn() -> bool:
            raise signals.TestAbortAll("abort")

        with mock.patch.object(errors, "_non_retriable_errors", ()):
            with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
                await common.wait_for_state(
                    state_fn=_state_fn, expected_state=False, timeout=5
                )

        self.assertIsInstance(ctx.exception.__cause__, signals.TestAbortAll)
        mock_time.assert_called()
        mock_sleep.assert_called()

    async def test_wait_for_state_success(self) -> None:
        """Test case for common.wait_for_state() success case."""
        await common.wait_for_state(
            state_fn=lambda: True, expected_state=True, timeout=5
        )

    @mock.patch("asyncio.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    async def test_wait_for_state_fail(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state() failure case where state_fn
        never returns the expected state."""
        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            await common.wait_for_state(
                state_fn=lambda: True, expected_state=False, timeout=5
            )

        self.assertIsNone(ctx.exception.__cause__)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("asyncio.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    async def test_wait_for_state_fail_clears_earlier_error(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state() failure case where an earlier
        poll raises and later polls return the wrong state, so no error is
        chained."""
        calls = 0

        def _state_fn() -> bool:
            nonlocal calls
            calls += 1
            if calls == 1:
                raise RuntimeError("Error")
            return True

        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            await common.wait_for_state(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        self.assertGreater(calls, 1)
        self.assertIsNone(ctx.exception.__cause__)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("asyncio.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    async def test_wait_for_state_fail_2(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state() failure case where state_fn
        keeps raising exception."""

        def _state_fn() -> bool:
            raise RuntimeError("Error")

        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            await common.wait_for_state(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        self.assertIsInstance(ctx.exception.__cause__, RuntimeError)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("asyncio.sleep", autospec=True)
    async def test_wait_for_state_propagates_mobly_signals(
        self, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state() propagating Mobly signals
        raised by state_fn instead of retrying."""

        def _state_fn() -> bool:
            raise signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await common.wait_for_state(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        mock_sleep.assert_not_called()

    def test_wait_for_state_sync_success(self) -> None:
        """Test case for common.wait_for_state_sync() success case."""
        common.wait_for_state_sync(
            state_fn=lambda: True, expected_state=True, timeout=5
        )

    @mock.patch("time.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    def test_wait_for_state_sync_fail(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state_sync() failure case where state_fn
        never returns the expected state."""
        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            common.wait_for_state_sync(
                state_fn=lambda: True, expected_state=False, timeout=5
            )

        self.assertIsNone(ctx.exception.__cause__)

        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("time.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    def test_wait_for_state_sync_fail_clears_earlier_error(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state_sync() failure case where an
        earlier poll raises and later polls return the wrong state, so no error
        is chained."""
        calls = 0

        def _state_fn() -> bool:
            nonlocal calls
            calls += 1
            if calls == 1:
                raise RuntimeError("Error")
            return True

        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            common.wait_for_state_sync(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        self.assertGreater(calls, 1)
        self.assertIsNone(ctx.exception.__cause__)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("time.sleep", autospec=True)
    @mock.patch("time.monotonic", side_effect=[0, 1, 2, 3, 4, 5], autospec=True)
    def test_wait_for_state_sync_fail_2(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.wait_for_state_sync() failure case where state_fn
        keeps raising exception."""

        def _state_fn() -> bool:
            raise RuntimeError("Error")

        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            common.wait_for_state_sync(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        self.assertIsInstance(ctx.exception.__cause__, RuntimeError)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("time.sleep", autospec=True)
    def test_wait_for_state_propagates_mobly_signals_sync(
        self, mock_sleep: mock.Mock
    ) -> None:
        """Sync version of test_wait_for_state_propagates_mobly_signals(), for
        common.wait_for_state_sync()."""

        def _state_fn() -> bool:
            raise signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            common.wait_for_state_sync(
                state_fn=_state_fn, expected_state=False, timeout=5
            )

        mock_sleep.assert_not_called()

    async def test_retry_success_with_no_ret_val(self) -> None:
        """Test case for common.retry() success case where fn() does not return
        anything."""

        def _fn() -> None:
            return

        await common.retry(fn=_fn, timeout=60, wait_time=5)

    async def test_retry_success_with_ret_val(self) -> None:
        """Test case for common.retry() success case where fn() returns an
        object."""

        def _fn() -> str:
            return "some_string"

        self.assertEqual(
            await common.retry(fn=_fn, timeout=60, wait_time=5), "some_string"
        )

    @mock.patch("asyncio.sleep", autospec=True)
    @mock.patch(
        "time.monotonic",
        side_effect=[0, 5, 10, 15, 20, 25, 30, 35],
        autospec=True,
    )
    async def test_retry_fail(
        self, mock_time: mock.Mock, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.retry() failure case where fn never succeeds."""

        def _fn() -> None:
            raise RuntimeError("Error")

        with self.assertRaises(errors.HoneydewTimeoutError) as ctx:
            await common.retry(
                fn=_fn,
                timeout=30,
                wait_time=5,
            )

        self.assertIsInstance(ctx.exception.__cause__, RuntimeError)
        mock_time.assert_called()
        mock_sleep.assert_called()

    @mock.patch("asyncio.sleep", autospec=True)
    async def test_retry_propagates_mobly_signals(
        self, mock_sleep: mock.Mock
    ) -> None:
        """Test case for common.retry() propagating Mobly signals raised by fn
        instead of retrying."""

        def _fn() -> None:
            raise signals.TestAbortAll("abort")

        with self.assertRaises(signals.TestAbortAll):
            await common.retry(fn=_fn, timeout=30, wait_time=5)

        mock_sleep.assert_not_called()

    @parameterized.expand(
        [
            param(
                label="returning_dict",
                dictionary=CONFIG_DICT,
                key_path=(
                    "affordances",
                    "tracing",
                ),
                should_exist=True,
                expected_value={
                    "implementation": "ffx",
                },
            ),
            param(
                label="returning_str",
                dictionary=CONFIG_DICT,
                key_path=(
                    "affordances",
                    "tracing",
                    "implementation",
                ),
                should_exist=True,
                expected_value="ffx",
            ),
            param(
                label="returning_list",
                dictionary=CONFIG_DICT,
                key_path=(
                    "supported",
                    "features",
                ),
                should_exist=True,
                expected_value=[
                    "trace",
                    "inspect",
                    "snapshot",
                ],
            ),
            param(
                label="invalid_path_without_should_exist",
                dictionary=CONFIG_DICT,
                key_path=(
                    "affordances",
                    "invalid",
                    "implementation",
                ),
                should_exist=False,
                expected_value=None,
            ),
        ],
        name_func=_custom_test_name_func,
    )
    def test_read_from_dict(
        self,
        label: str,  # pylint: disable=unused-argument,
        dictionary: dict[str, Any],
        key_path: tuple[str, ...],
        should_exist: bool,
        expected_value: Any,
    ) -> None:
        """Test case for common.read_from_dict() static method."""
        self.assertEqual(
            common.read_from_dict(
                dictionary,
                key_path,
                should_exist,
            ),
            expected_value,
        )

    def test_read_from_dict_exception(self) -> None:
        """Test case for common.read_from_dict() static method raising exception."""
        with self.assertRaisesRegex(
            errors.ConfigError,
            r"'affordances', 'invalid'.*does not exist in the config dict passed during init",
        ):
            common.read_from_dict(
                d=CONFIG_DICT,
                key_path=(
                    "affordances",
                    "invalid",
                    "implementation",
                ),
                should_exist=True,
            )

    def test_time_limit(self) -> None:
        """Test case for common.time_limit() where the underlying method finishes successfully"""
        with common.time_limit(timeout=1):
            print("hello world!")

    def test_time_limit_error_1(self) -> None:
        """Test case for common.time_limit() where the underlying method raises an exception"""
        with self.assertRaises(RuntimeError):
            with common.time_limit(timeout=1):
                raise RuntimeError("run time error")

    # This test will take at-least 1 sec to execute, not ideal for an unit test.
    def test_time_limit_error_2(self) -> None:
        """Test case for common.time_limit() where the underlying method times out"""
        with self.assertRaises(errors.HoneydewTimeoutError):
            with common.time_limit(timeout=1):
                time.sleep(2)

    def test_time_limit_fires_before_inner_timeout(self) -> None:
        """Test case for common.time_limit() where outer time_limit fires first
        and is neither swallowed by wait_for_state_sync nor caught by inner
        HoneydewTimeoutError exception handling."""

        def _slow_failing_state_fn() -> bool:
            time.sleep(2)
            return False

        def _inner_method_with_timeout() -> None:
            try:
                common.wait_for_state_sync(
                    state_fn=_slow_failing_state_fn,
                    expected_state=True,
                    timeout=5,
                    wait_time=1,
                )
            except errors.HoneydewTimeoutError as err:
                raise errors.HoneydewTimeoutError(
                    "Inner method timed out"
                ) from err

        with self.assertRaisesRegex(
            errors.HoneydewTimeoutError, "Outer time_limit timed out"
        ):
            with common.time_limit(
                timeout=1, exception_message="Outer time_limit timed out"
            ):
                _inner_method_with_timeout()

    def test_inner_timeout_fires_before_time_limit(self) -> None:
        """Test case for common.time_limit() where inner method times out before
        outer time_limit and is caught by inner HoneydewTimeoutError handler."""

        def _inner_method_with_timeout() -> None:
            try:
                common.wait_for_state_sync(
                    state_fn=lambda: False,
                    expected_state=True,
                    timeout=0.1,
                    wait_time=0.05,
                )
            except errors.HoneydewTimeoutError as err:
                raise errors.HoneydewTimeoutError(
                    "Inner method timed out"
                ) from err

        with self.assertRaisesRegex(
            errors.HoneydewTimeoutError, "Inner method timed out"
        ):
            with common.time_limit(
                timeout=5, exception_message="Outer time_limit timed out"
            ):
                _inner_method_with_timeout()

    def test_time_limit_nested_restores_outer_alarm(self) -> None:
        """Test case for nested common.time_limit() restoring the outer alarm on exit."""
        with common.time_limit(
            timeout=10, exception_message="Outer time_limit timed out"
        ):
            outer_handler = signal.getsignal(signal.SIGALRM)
            with common.time_limit(
                timeout=5, exception_message="Inner time_limit timed out"
            ):
                self.assertIsNot(
                    signal.getsignal(signal.SIGALRM), outer_handler
                )
            # After the inner time_limit exits, the outer handler must be
            # restored and the outer alarm must still be armed (> 0s remaining).
            self.assertIs(signal.getsignal(signal.SIGALRM), outer_handler)
            remaining = signal.alarm(0)
            self.assertGreater(remaining, 0)
            signal.alarm(remaining)
        self.assertEqual(signal.alarm(0), 0)

    def test_time_limit_nested_inner_fires_and_restores_outer_alarm(
        self,
    ) -> None:
        """Test case for nested common.time_limit() where inner fires first and restores outer alarm."""
        with common.time_limit(
            timeout=10, exception_message="Outer time_limit timed out"
        ):
            outer_handler = signal.getsignal(signal.SIGALRM)
            with self.assertRaisesRegex(
                errors.HoneydewTimeoutError, "Inner time_limit timed out"
            ):
                with common.time_limit(
                    timeout=1, exception_message="Inner time_limit timed out"
                ):
                    time.sleep(2)
            # Outer handler and remaining alarm must still be active after
            # catching the inner timeout.
            self.assertIs(signal.getsignal(signal.SIGALRM), outer_handler)
            remaining = signal.alarm(0)
            self.assertGreater(remaining, 0)
            signal.alarm(remaining)
        self.assertEqual(signal.alarm(0), 0)

    def test_time_limit_nested_outer_fires_unwinds_through_inner(self) -> None:
        """Test case for nested common.time_limit() where outer fires first and unwinds through inner."""
        with self.assertRaisesRegex(
            errors.HoneydewTimeoutError, "Outer time_limit timed out"
        ):
            with common.time_limit(
                timeout=1, exception_message="Outer time_limit timed out"
            ):
                try:
                    with common.time_limit(
                        timeout=10,
                        exception_message="Inner time_limit timed out",
                    ):
                        time.sleep(2)
                except errors.HoneydewError as err:
                    raise AssertionError(
                        "Inner except block should not catch outer time_limit"
                    ) from err
        self.assertEqual(signal.alarm(0), 0)

    @parameterized.expand(
        (
            ("none_no_max", None, None, None),
            ("none_with_max", None, 60.0, None),
            ("positive_inf_no_max", math.inf, None, None),
            ("positive_inf_with_max", math.inf, 60.0, None),
            ("positive_int", 10, None, 10),
            ("positive_float", 0.5, None, 0.5),
            ("below_max", 30.0, 60.0, 30.0),
            ("equal_to_max", 60.0, 60.0, 60.0),
            ("above_max_capped", 120.0, 60.0, 60.0),
            ("huge_finite_no_max", 1e20, None, 1e20),
            ("huge_finite_capped", 1e20, 60.0, 60.0),
        )
    )
    def test_validate_timeout_arg_valid(
        self,
        _name: str,
        timeout: float | None,
        max_timeout: float | None,
        expected: float | None,
    ) -> None:
        """Test case for common.validate_timeout_arg() with valid values."""
        self.assertEqual(
            common.validate_timeout_arg(
                timeout=timeout, max_timeout=max_timeout
            ),
            expected,
        )

    @parameterized.expand(
        (
            ("zero_int", 0),
            ("zero_float", 0.0),
            ("negative_int", -1),
            ("negative_float", -0.5),
            ("negative_inf", -math.inf),
            ("nan", math.nan),
        )
    )
    def test_validate_timeout_arg_invalid_timeout_raises_value_error(
        self, _name: str, timeout: float
    ) -> None:
        """Test case for common.validate_timeout_arg() rejecting <= 0 and NaN."""
        with self.assertRaises(ValueError):
            common.validate_timeout_arg(timeout=timeout)

    @parameterized.expand(
        (
            ("zero", 0),
            ("negative", -10.0),
            ("nan", math.nan),
            ("positive_inf", math.inf),
            ("negative_inf", -math.inf),
        )
    )
    def test_validate_timeout_arg_invalid_max_timeout_raises_value_error(
        self, _name: str, max_timeout: float
    ) -> None:
        """Test case for common.validate_timeout_arg() rejecting invalid max_timeout."""
        with self.assertRaises(ValueError):
            common.validate_timeout_arg(timeout=10.0, max_timeout=max_timeout)
