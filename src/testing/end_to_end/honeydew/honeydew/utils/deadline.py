# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""A more ergonomic Deadline type.

# Why not `datetime`?

The `datetime` module has a number of footguns that make it unsuitable for use
as a deadline type in tests:

1. `datetime.now()` follows the wall clock, which can jump (e.g. NTP or manual
   clock changes) and make a deadline expire early or late. `Deadline` uses
   `time.monotonic()` instead.
2. `datetime` does not have a built-in way to represent an infinite deadline.
   `datetime.min` and `datetime.max` exist, but don't behave correctly with
   respect to arithmetic.
3. Infinite deadlines tend to be represented by `None`, which can be confused
   with a "default" deadline.

Tests that fake the clock patch `honeydew.utils.deadline.time` (for example
`mock.patch("honeydew.utils.deadline.time")` and set
`mock_time.monotonic.return_value`).
"""

import functools
import logging
import math
import time
from datetime import UTC, datetime, timedelta

from honeydew import errors
from honeydew.utils import common

_LOGGER: logging.Logger = logging.getLogger(__name__)


def _utc_in(seconds: float) -> datetime:
    """Returns the wall-clock (UTC) time `seconds` from now.

    Clamped to `datetime.max` / `datetime.min` instead of overflowing.
    """
    try:
        return datetime.now(UTC) + timedelta(seconds=seconds)
    except OverflowError:
        return (
            datetime.max.replace(tzinfo=UTC)
            if seconds > 0
            else datetime.min.replace(tzinfo=UTC)
        )


@functools.total_ordering
class Deadline:
    """Holds a deadline as a `time.monotonic()` timestamp.

    Deadlines compare by when they are due (`<` means "due earlier").
    """

    _deadline: float
    _utc: datetime

    def __init__(self, deadline: float, utc: datetime | None = None) -> None:
        """Creates a Deadline from a `time.monotonic()` timestamp in seconds.

        Prefer `from_timeout()`, `infinite()` or `infinite_past()`.

        Args:
            deadline: `time.monotonic()` value at which the deadline is due.
                `math.inf` never passes and `-math.inf` has always passed.
            utc: Wall-clock (UTC) time of `deadline` for `utc_datetime()`.
                Estimated from the current time if None.
        """
        assert not math.isnan(deadline), "Deadline must not be NaN"
        self._deadline = deadline
        # Fixed at creation so `utc_datetime()` returns the same value on
        # every call, even though the monotonic and wall clocks are read
        # separately.
        if utc is None:
            utc = _utc_in(
                deadline
                if math.isinf(deadline)
                else deadline - time.monotonic()
            )
        self._utc = utc

    def __eq__(self, other: object) -> bool:
        if not isinstance(other, Deadline):
            return NotImplemented
        return self._deadline == other._deadline

    def __lt__(self, other: object) -> bool:
        if not isinstance(other, Deadline):
            return NotImplemented
        return self._deadline < other._deadline

    @staticmethod
    def from_timeout(duration: timedelta) -> Deadline:
        """Creates a Deadline instance based on a duration and the current time."""
        return Deadline(
            time.monotonic() + duration.total_seconds(),
            _utc_in(duration.total_seconds()),
        )

    @staticmethod
    def infinite_past() -> Deadline:
        """Creates a deadline that has already passed."""
        return Deadline(-math.inf)

    @staticmethod
    def infinite() -> Deadline:
        """Creates a deadline that will never pass."""
        return Deadline(math.inf)

    def subdeadline_with_timeout(self, duration: timedelta) -> Deadline:
        """Like from_timeout, but the result will be no later than `self`."""
        if duration < timedelta(seconds=0):
            _LOGGER.warning("Timeout duration is negative, using 0")
            return Deadline(time.monotonic(), _utc_in(0))

        if self._deadline == -math.inf:
            return self
        if self._deadline == math.inf:
            return Deadline.from_timeout(duration)

        candidate = time.monotonic() + duration.total_seconds()
        if self._deadline <= candidate:
            return self
        return Deadline(candidate, _utc_in(duration.total_seconds()))

    def subdeadline_with_grace_period(self, duration: timedelta) -> Deadline:
        """Returns a subdeadline that expires `duration` earlier than `self`."""
        if duration < timedelta(seconds=0):
            _LOGGER.warning("Grace period is negative, using 0")
            return self

        if math.isinf(self._deadline):
            return self

        return Deadline(
            self._deadline - duration.total_seconds(), self._utc - duration
        )

    def check(self) -> None:
        """Raises an exception if the deadline has passed."""
        if self.is_due():
            raise errors.HoneydewTimeoutError("Deadline has passed")

    def check_still_have(self, min_remaining: timedelta) -> None:
        """Raises an exception if the deadline has passed or will pass within min_remaining.

        Args:
            min_remaining: The minimum amount of time remaining until the
                deadline. If the remaining time is less than this, the
                deadline is considered due.
        """
        if self.is_due_before(min_remaining):
            raise errors.HoneydewTimeoutError(
                f"Deadline does not have the required {min_remaining} remaining"
            )

    def is_due(self) -> bool:
        """Returns True if the deadline has passed, False otherwise."""
        remaining = self.remaining_duration()
        return remaining is not None and remaining <= timedelta(seconds=0)

    def is_due_before(self, min_remaining: timedelta) -> bool:
        """Returns True if the deadline has passed or will pass within min_remaining.

        Args:
            min_remaining: The minimum amount of time remaining until the
                deadline. If the remaining time is less than this, the
                deadline is considered due.
        """
        remaining = self.remaining_duration()
        return remaining is not None and remaining <= min_remaining

    def remaining_duration(self) -> timedelta | None:
        """Returns the duration remaining until the deadline.

        Returns None if the deadline is infinite, and `timedelta.min` for
        `infinite_past()`.
        """
        # The other methods go through this one, so a subclass (e.g. a test
        # fake) only needs to override it.
        if self._deadline == math.inf:
            return None
        if self._deadline == -math.inf:
            return timedelta.min
        remaining = self._deadline - time.monotonic()
        try:
            return timedelta(seconds=remaining)
        except OverflowError:
            return timedelta.max if remaining > 0 else timedelta.min

    def remaining_seconds(self) -> float | None:
        """Returns the number of seconds remaining until the deadline.

        Returns None if the deadline is in the infinite future.
        """
        if (remaining := self.remaining_duration()) is None:
            return None
        return remaining.total_seconds()

    def utc_datetime(self) -> datetime:
        """Returns the wall-clock time (UTC) at which the deadline is due.

        Estimated once, when the deadline is created, so it doesn't change
        between calls but doesn't follow later wall-clock changes either. In
        general, prefer `check`, `is_due`, `remaining_duration` or comparing
        deadlines over using this method.
        """
        return self._utc

    def __str__(self) -> str:
        if self._deadline == -math.inf:
            return "Deadline(infinite_past)"
        if self._deadline == math.inf:
            return "Deadline(infinite)"
        return f"Deadline(remaining={self.remaining_duration()})"


def deadline_from_timeout(timeout: float | timedelta | None) -> Deadline:
    """Converts a host-target method's `timeout` argument into a Deadline.

    Call this once at the start of a method, then give each step
    `step_timeout(deadline, ...)` instead of computing the remaining time by
    hand.

    Args:
        timeout: Timeout in seconds or as a `timedelta`. `None` or positive
            infinity means no Honeydew limit.

    Returns:
        `Deadline.infinite()` for no limit, otherwise a deadline `timeout`
        from now.

    Raises:
        ValueError: If `timeout` is NaN or `<= 0` (see
            `common.validate_timeout_arg()`).
    """
    if isinstance(timeout, timedelta):
        timeout = timeout.total_seconds()
    timeout = common.validate_timeout_arg(timeout)
    if timeout is None:
        return Deadline.infinite()
    return Deadline.from_timeout(timedelta(seconds=timeout))


def step_timeout(
    deadline: Deadline,
    step_cap: float | timedelta | None = None,
    *,
    message: str = "No time left for the next step",
    exception_type: type[errors.HoneydewError] = errors.HoneydewTimeoutError,
) -> float | None:
    """Returns how long the next step of a method may take, in seconds.

    The result is the time left on `deadline`, but no more than `step_cap`
    (the step's own limit). For example, with 60s left and a 30s cap it
    returns 30.0; with 10s left it returns 10.0.

    Args:
        deadline: The method's deadline from `deadline_from_timeout()`.
        step_cap: Optional limit for this step alone, in seconds or as a
            `timedelta`. None or positive infinity means no limit.
        message: Message of the error raised when no time is left. Name the
            operation, the device and the configured timeout.
        exception_type: Error raised when no time is left. Transports,
            affordances and auxiliary devices pass their own
            `<Name>TimeoutError` (or `<Transport>ConnectionError` inside
            `check_connection()`) so a bare `HoneydewTimeoutError` never
            escapes them.

    Returns:
        A positive number of seconds, or `None` if neither `deadline` nor
        `step_cap` sets a limit.

    Raises:
        ValueError: If `step_cap` is NaN or `<= 0`.
        exception_type: If no time is left. Checked here so a step never
            receives 0 or a negative timeout, which some tools treat as "wait
            forever".
    """
    if isinstance(step_cap, timedelta):
        step_cap = step_cap.total_seconds()
    # None or +inf -> no cap; NaN or <= 0 -> ValueError (a caller bug).
    step_cap = common.validate_timeout_arg(step_cap)
    remaining = deadline.remaining_seconds()  # Read the clock once.
    if step_cap is not None:
        remaining = step_cap if remaining is None else min(remaining, step_cap)
    if remaining is not None and remaining <= 0:
        raise exception_type(message)
    return remaining
