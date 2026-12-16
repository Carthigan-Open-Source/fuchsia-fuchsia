---
name: lacewing-timeouts-deadlines-cancellations
description: >
  Guidelines and patterns for handling timeouts, deadlines, cancellations, and
  custom exceptions in Fuchsia Lacewing end-to-end tests and Honeydew. Use
  when authoring or code-reviewing Lacewing Mobly tests, Honeydew modules, or
  E2E GN test targets. Don't use for non-Lacewing unit tests or as a
  standalone review orchestrator (use /review instead).
---

# Lacewing timeouts, deadlines, and cancellations

This skill provides guidelines and patterns for handling test timeouts,
operation deadlines, cancellations, and custom exceptions in Fuchsia Lacewing
host-driven end-to-end tests and Honeydew.

## Workflow and guidelines

### 1. Test timeouts (infrastructure level)

Timeouts are configured at the GN test specification level:

- `timeout_secs` specifies the total allowed duration for the test.
- `cleanup_period_secs` reserves a window before `timeout_secs` expires to send
  `SIGTERM` to the test for graceful teardown and log collection (requires
  `timeout_secs` to be set).
- If a test target overrides the default infrastructure timeout with
  `timeout_secs`, add it to `per_test_timeout_allowlist` in
  `//build/testing/timeouts/BUILD.gn`.

### 2. Operation deadlines (Python code level)

Within Python test and helper code, use `Deadline` (from
`honeydew.utils.deadline`) rather than timezone-naive `datetime`:

- Create standalone operation deadlines with `Deadline.from_timeout(duration)`.
- When a helper accepts an enclosing `Deadline`, cap nested operations with
  `deadline.subdeadline_with_timeout(duration)` so they finish within the
  caller's remaining budget.
- Pass deadlines to `honeydew.utils.control_flows` helpers (such as
  `retry_until_deadline()` and `repeat_until_deadline()`) so retries fail
  cleanly instead of hanging until the runner terminates the process.

```python
from datetime import timedelta
from honeydew.utils import control_flows
from honeydew.utils.deadline import Deadline

# Bound a standalone wait by a fixed duration.
await control_flows.retry_until_deadline(
    task=self._poll_ready,
    deadline=Deadline.from_timeout(timedelta(seconds=60)),
)

# When a helper accepts a parent `deadline`, cap nested steps with a subdeadline.
step_deadline = deadline.subdeadline_with_timeout(timedelta(seconds=30))
await control_flows.retry_until_deadline(
    task=self._poll_step,
    deadline=step_deadline,
)
```

### 3. Graceful cancellations and cleanup

When a test is cancelled (for example, via `SIGTERM` from the runner or
`Ctrl+C`):

- Mobly catches the signal, aborts the active test run, and still runs
  `teardown_test()`, `teardown_class()`, and controller `destroy()`.
- Release temporary host resources and restore sticky device state that
  controller `destroy()` does not already clean up in `try ... finally`,
  `teardown_test()`, `teardown_class()`, or controller fixtures so cleanup still
  runs on cancellation. Do not require redundant per-test teardown for state
  already managed by base classes or controller fixtures.
- Never catch `BaseException` or swallow `asyncio.CancelledError`. Catch
  `Exception` for runtime errors so cancellations and Mobly abort signals
  propagate.

### 4. Custom exceptions

- **Honeydew APIs**: Define core shared exceptions in
  `//src/testing/end_to_end/honeydew/honeydew/errors.py` inheriting from
  `HoneydewError`. Define transport- and affordance-specific exceptions in the
  transport or affordance's own `errors.py` (or `utils/errors.py`) module
  inheriting from `errors.HoneydewError` (or a more specific base such as
  `errors.TransportError` or `errors.AffordanceError`).
- **Test cases**: Prefer `mobly.asserts` helpers or explicit Mobly signals (such
  as `mobly.signals.TestFailure` and `mobly.signals.TestError`), following any
  suite-specific rules on abort and skip signals.
