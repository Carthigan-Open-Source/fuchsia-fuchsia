# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for deadline.py"""

import unittest
from datetime import UTC, datetime, timedelta
from unittest import mock

from honeydew import errors
from honeydew.utils.deadline import (
    Deadline,
    deadline_from_timeout,
    step_timeout,
)

# Arbitrary `time.monotonic()` value used as "now" in tests.
_START = 1000.0


class DeadlineTest(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        patcher = mock.patch("honeydew.utils.deadline.time")
        self.mock_time = patcher.start()
        self.addCleanup(patcher.stop)
        self.mock_time.monotonic.return_value = _START

    def _set_elapsed(self, seconds: float) -> None:
        self.mock_time.monotonic.return_value = _START + seconds

    def test_deadline(self) -> None:
        deadline = Deadline.from_timeout(timedelta(seconds=100))

        # Initial conditions
        self.assertFalse(deadline.is_due())
        self.assertEqual(deadline.remaining_duration(), timedelta(seconds=100))

        # During the deadline
        self._set_elapsed(40)
        self.assertFalse(deadline.is_due())
        self.assertEqual(deadline.remaining_duration(), timedelta(seconds=60))

        # Almost at the deadline
        self._set_elapsed(99)
        self.assertFalse(deadline.is_due())
        self.assertEqual(deadline.remaining_duration(), timedelta(seconds=1))

        # At the deadline
        self._set_elapsed(100)
        self.assertTrue(deadline.is_due())
        self.assertEqual(deadline.remaining_duration(), timedelta(seconds=0))

        # Right after the deadline has passed
        self._set_elapsed(101)
        self.assertTrue(deadline.is_due())
        self.assertEqual(deadline.remaining_duration(), timedelta(seconds=-1))

    def test_infinite_deadline(self) -> None:
        d = Deadline.infinite()
        self.assertFalse(d.is_due())
        self.assertIsNone(d.remaining_duration())
        self.assertIsNone(d.remaining_seconds())

    def test_remaining_seconds(self) -> None:
        d = Deadline.from_timeout(timedelta(seconds=100))
        self.assertEqual(d.remaining_seconds(), 100.0)
        self._set_elapsed(30)
        self.assertEqual(d.remaining_seconds(), 70.0)

    @mock.patch("honeydew.utils.deadline.datetime", wraps=datetime)
    def test_utc_datetime(self, mock_datetime: mock.Mock) -> None:
        now = datetime(2024, 7, 10, tzinfo=UTC)
        mock_datetime.now.return_value = now
        d = Deadline.from_timeout(timedelta(seconds=100))
        self.assertEqual(d.utc_datetime(), now + timedelta(seconds=100))
        self.assertEqual(
            Deadline.infinite().utc_datetime(), datetime.max.replace(tzinfo=UTC)
        )
        self.assertEqual(
            Deadline.infinite_past().utc_datetime(),
            datetime.min.replace(tzinfo=UTC),
        )

    @mock.patch("honeydew.utils.deadline.datetime", wraps=datetime)
    def test_utc_datetime_is_stable(self, mock_datetime: mock.Mock) -> None:
        mock_datetime.now.return_value = datetime(2024, 7, 10, tzinfo=UTC)
        d = Deadline.from_timeout(timedelta(seconds=100))
        first = d.utc_datetime()
        # Both clocks move by different amounts; utc_datetime() doesn't.
        self._set_elapsed(10)
        mock_datetime.now.return_value += timedelta(seconds=10, microseconds=3)
        self.assertEqual(d.utc_datetime(), first)
        # A subdeadline clamped to `d` reports the same wall-clock time.
        sub = d.subdeadline_with_timeout(timedelta(seconds=500))
        self.assertEqual(sub.utc_datetime(), first)
        self.assertEqual(
            d.subdeadline_with_grace_period(
                timedelta(seconds=5)
            ).utc_datetime(),
            first - timedelta(seconds=5),
        )

    def test_from_timeout_reads_monotonic_clock_once(self) -> None:
        self.mock_time.monotonic.side_effect = [_START]
        d = Deadline.from_timeout(timedelta(seconds=100))
        self.assertEqual(d, Deadline(_START + 100, d.utc_datetime()))

    def test_huge_timeout_does_not_overflow(self) -> None:
        d = Deadline.from_timeout(timedelta.max)
        self.assertEqual(d.utc_datetime(), datetime.max.replace(tzinfo=UTC))
        self.assertFalse(d.is_due())

    def test_ordering(self) -> None:
        early, late = Deadline(_START + 10), Deadline(_START + 20)
        self.assertLess(early, late)
        self.assertLessEqual(early, Deadline(_START + 10))
        self.assertGreater(Deadline.infinite(), late)
        self.assertLess(Deadline.infinite_past(), early)
        self.assertEqual(min(late, early), early)
        with self.assertRaises(TypeError):
            _ = early < 10

    def test_ignores_wall_clock(self) -> None:
        with mock.patch(
            "honeydew.utils.deadline.datetime", wraps=datetime
        ) as mock_datetime:
            mock_datetime.now.return_value = datetime(2024, 7, 10, tzinfo=UTC)
            d = Deadline.from_timeout(timedelta(seconds=100))
            # The wall clock jumps forward a day; the deadline doesn't move.
            mock_datetime.now.return_value = datetime(2024, 7, 11, tzinfo=UTC)
            self.assertFalse(d.is_due())
            self.assertEqual(d.remaining_seconds(), 100.0)

    def test_subdeadline_with_timeout(self) -> None:
        d = Deadline(_START + 100)

        # Subdeadline shorter than original
        sub = d.subdeadline_with_timeout(timedelta(seconds=50))
        self.assertEqual(sub.remaining_duration(), timedelta(seconds=50))

        # Subdeadline longer than original (should be clamped to original)
        sub = d.subdeadline_with_timeout(timedelta(seconds=200))
        self.assertEqual(sub.remaining_duration(), timedelta(seconds=100))

        # Negative timeout (should be 0)
        sub = d.subdeadline_with_timeout(timedelta(seconds=-10))
        self.assertTrue(sub.is_due())

        # Infinite deadline (should create finite subdeadline)
        d_inf = Deadline.infinite()
        sub_inf = d_inf.subdeadline_with_timeout(timedelta(seconds=50))
        self.assertEqual(sub_inf.remaining_duration(), timedelta(seconds=50))

        # Infinite-past deadline (should remain infinite-past)
        d_inf_past = Deadline.infinite_past()
        sub_inf_past = d_inf_past.subdeadline_with_timeout(
            timedelta(seconds=50)
        )
        self.assertTrue(sub_inf_past.is_due())
        self.assertEqual(str(sub_inf_past), "Deadline(infinite_past)")

    def test_subdeadline_with_grace_period(self) -> None:
        d = Deadline(_START + 100)

        # Grace period reduces deadline
        sub = d.subdeadline_with_grace_period(timedelta(seconds=10))
        self.assertEqual(sub.remaining_duration(), timedelta(seconds=90))

        # Negative grace period (should be ignored)
        sub = d.subdeadline_with_grace_period(timedelta(seconds=-10))
        self.assertEqual(sub.remaining_duration(), timedelta(seconds=100))

        # Infinite deadline (should remain infinite)
        d_inf = Deadline.infinite()
        sub_inf = d_inf.subdeadline_with_grace_period(timedelta(seconds=10))
        self.assertIsNone(sub_inf.remaining_duration())

        # Infinite-past deadline (should remain infinite-past)
        d_inf_past = Deadline.infinite_past()
        sub_inf_past = d_inf_past.subdeadline_with_grace_period(
            timedelta(seconds=10)
        )
        self.assertTrue(sub_inf_past.is_due())
        self.assertEqual(str(sub_inf_past), "Deadline(infinite_past)")

    def test_check(self) -> None:
        d = Deadline.from_timeout(timedelta(seconds=0))
        with self.assertRaises(errors.HoneydewTimeoutError):
            d.check()

        d = Deadline.from_timeout(timedelta(seconds=100))
        d.check()  # Should not raise

    def test_check_still_have(self) -> None:
        d = Deadline.from_timeout(timedelta(seconds=100))

        # Should not raise
        d.check_still_have(timedelta(seconds=50))

        # Should raise because 100 <= 150
        with self.assertRaisesRegex(
            errors.HoneydewTimeoutError,
            r"Deadline does not have the required 0:02:30 remaining",
        ):
            d.check_still_have(timedelta(seconds=150))

    def test_infinite_past(self) -> None:
        d = Deadline.infinite_past()
        self.assertTrue(d.is_due())
        self.assertTrue(d.is_due_before(timedelta(days=1)))
        self.assertEqual(d.remaining_duration(), timedelta.min)
        self.assertEqual(d.remaining_seconds(), timedelta.min.total_seconds())

    def test_subclass_overrides_remaining_duration(self) -> None:
        class _FixedDeadline(Deadline):
            def remaining_duration(self) -> timedelta | None:
                return timedelta(seconds=-1)

        d = _FixedDeadline(_START + 100)
        self.assertTrue(d.is_due())
        self.assertTrue(d.is_due_before(timedelta(0)))
        self.assertEqual(d.remaining_seconds(), -1.0)
        with self.assertRaises(errors.HoneydewTimeoutError):
            step_timeout(d)

    def test_equality(self) -> None:
        self.assertEqual(Deadline(_START), Deadline(_START))
        self.assertNotEqual(Deadline(_START), Deadline(_START + 1))
        self.assertEqual(Deadline.infinite(), Deadline.infinite())
        self.assertNotEqual(Deadline(_START), "not a deadline")

    def test_str_repr(self) -> None:
        self.assertEqual(str(Deadline.infinite()), "Deadline(infinite)")
        self.assertEqual(
            str(Deadline.infinite_past()), "Deadline(infinite_past)"
        )

        d = Deadline.from_timeout(timedelta(seconds=100))
        self.assertEqual(str(d), "Deadline(remaining=0:01:40)")


class _StepTimeoutError(errors.HoneydewTimeoutError):
    """Stands in for a module's own <Name>TimeoutError."""


class DeadlineHelpersTest(unittest.TestCase):
    """Tests for deadline_from_timeout() and step_timeout()."""

    def setUp(self) -> None:
        super().setUp()
        patcher = mock.patch("honeydew.utils.deadline.time")
        self.mock_time = patcher.start()
        self.addCleanup(patcher.stop)
        self.mock_time.monotonic.return_value = _START

    def test_deadline_from_timeout(self) -> None:
        for timeout in (30, 30.0, timedelta(seconds=30)):
            with self.subTest(timeout=timeout):
                self.assertEqual(
                    deadline_from_timeout(timeout), Deadline(_START + 30)
                )

    def test_deadline_from_timeout_no_limit(self) -> None:
        for timeout in (None, float("inf")):
            with self.subTest(timeout=timeout):
                self.assertEqual(
                    deadline_from_timeout(timeout), Deadline.infinite()
                )

    def test_deadline_from_timeout_invalid(self) -> None:
        for timeout in (float("nan"), 0, -1.0, timedelta(seconds=-1)):
            with self.subTest(timeout=timeout):
                with self.assertRaises(ValueError):
                    deadline_from_timeout(timeout)

    def test_step_timeout(self) -> None:
        deadline = Deadline.from_timeout(timedelta(seconds=60))

        self.assertEqual(step_timeout(deadline), 60.0)
        # The cap is smaller than the time left.
        self.assertEqual(step_timeout(deadline, 30), 30.0)
        self.assertEqual(step_timeout(deadline, timedelta(seconds=30)), 30.0)

        # The time left is smaller than the cap.
        self.mock_time.monotonic.return_value = _START + 50
        self.assertEqual(step_timeout(deadline, 30), 10.0)

    def test_step_timeout_no_limit(self) -> None:
        self.assertIsNone(step_timeout(Deadline.infinite()))
        self.assertEqual(step_timeout(Deadline.infinite(), 30), 30.0)

    def test_step_timeout_reads_clock_once(self) -> None:
        deadline = Deadline.from_timeout(timedelta(seconds=60))
        self.mock_time.monotonic.side_effect = [_START + 50]
        self.assertEqual(step_timeout(deadline, 30), 10.0)

    def test_step_timeout_invalid_cap(self) -> None:
        for cap in (0, -1.0, float("nan"), timedelta(seconds=-1)):
            with self.subTest(cap=cap):
                with self.assertRaises(ValueError):
                    step_timeout(Deadline.infinite(), cap)

    def test_step_timeout_infinite_cap(self) -> None:
        self.assertIsNone(step_timeout(Deadline.infinite(), float("inf")))
        deadline = Deadline.from_timeout(timedelta(seconds=60))
        self.assertEqual(step_timeout(deadline, float("inf")), 60.0)

    def test_step_timeout_no_time_left(self) -> None:
        deadline = Deadline.from_timeout(timedelta(seconds=60))

        for elapsed in (60, 61):
            self.mock_time.monotonic.return_value = _START + elapsed
            with self.subTest(elapsed=elapsed):
                with self.assertRaises(errors.HoneydewTimeoutError):
                    step_timeout(deadline, 30)
                with self.assertRaisesRegex(
                    _StepTimeoutError, "^foo timed out$"
                ):
                    step_timeout(
                        deadline,
                        message="foo timed out",
                        exception_type=_StepTimeoutError,
                    )
        with self.assertRaises(errors.HoneydewTimeoutError):
            step_timeout(Deadline.infinite_past())


if __name__ == "__main__":
    unittest.main()
