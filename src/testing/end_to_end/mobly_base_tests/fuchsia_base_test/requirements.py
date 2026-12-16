# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Declarative test requirements for FuchsiaBaseTest.

A `Requirement` describes a piece of device or host state that a test needs
(for example "an APK is installed" or "the screen stays awake"). Tests declare
requirements with the `@requires` decorator on the test class or on individual
test methods, and `FuchsiaBaseTest` satisfies them during `setup_class` and
`setup_test` through a `RequirementRunner`, releasing them in `teardown_class`.

Example:

    @requires(SettingEnabled("foo"))
    class MyTest(fuchsia_base_test.FuchsiaBaseTest):
        @requires(SettingEnabled("bar", scope=Scope.TEST))
        async def test_bar(self) -> None:
            ...
"""

import asyncio
import contextvars
import dataclasses
import enum
import functools
import logging
import threading
from collections.abc import Callable, Iterable, Mapping
from datetime import timedelta
from typing import Any, TypeVar

import fuchsia_base_test
from honeydew import errors
from honeydew.auxiliary_devices.power_switch import power_switch
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.utils import common, control_flows
from mobly import signals

_LOGGER: logging.Logger = logging.getLogger(__name__)
_T = TypeVar("_T")

# Attribute set by `@requires` on the decorated class or function.
REQUIREMENTS_ATTR = "_requirements"

# Mobly user param listing requirement class names or keys (or "*"/"all") to
# skip in local runs, as a comma-separated string or a list. Ignored in infra
# (`honeydew.utils.common.is_infra()`).
# The string form is split on every comma, so keys of requirements with more
# than one identity field (e.g. "SettingEnabled('foo', 1)") can only be given
# in the list form.
SKIP_REQUIREMENTS_PARAM = "skip_requirements"

# How many times `RequirementRunner.satisfy()` goes over its requirements when
# satisfying some of them invalidates others (e.g. by rebooting the device).
_MAX_SATISFY_PASSES = 3

# Initial delay between attempts of a requirement with `max_tries` > 1,
# doubled on each retry up to `_MAX_RETRY_DELAY_SECS`.
_RETRY_DELAY_SECS = 1.0
_MAX_RETRY_DELAY_SECS = 16.0

# Errors of `Requirement.ensure()` that are retried up to `max_tries` and then
# raised as `signals.TestError`. Others, e.g. programming errors, propagate
# right away, as do `signals.TestSignal` and `errors.FatalDeviceError`.
_RETRIABLE_ERRORS: tuple[type[Exception], ...] = errors.FIDL_ERRORS + (
    errors.HoneydewError,
    control_flows.RetriableError,
    power_switch.PowerSwitchError,
    usb_power_hub.UsbPowerHubError,
    OSError,
    RuntimeError,
)
_RELEASE_ERRORS: tuple[type[Exception], ...] = _RETRIABLE_ERRORS + (
    control_flows.RetryAbortingError,
)


class Scope(enum.Enum):
    """Lifecycle scope at which a Requirement is satisfied."""

    # Satisfied once in `setup_class` (and again in `setup_test` if it was
    # invalidated, e.g. by a reboot). Released once in `teardown_class`.
    CLASS = "class"

    # Re-ensured before every test in `setup_test`. Like `CLASS`, any
    # `release()` cleanup runs once at the end in `teardown_class` (after
    # `on_fail` and teardown snapshots) so failure diagnostics still observe
    # test state; `release()` must therefore tolerate multiple `ensure()` calls
    # across tests.
    TEST = "test"


@dataclasses.dataclass(frozen=True)
class Requirement:
    """Base declarative setup/cleanup requirement for Lacewing tests.

    Subclasses are frozen dataclasses. Fields with `compare=True` and
    `repr=True` (including positional and subclass `kw_only` fields) form the
    requirement identity (`key`), which is used to deduplicate and cache
    satisfied requirements. Base metadata fields below use `compare=False`,
    `repr=False`, and `kw_only=True`; subclasses overriding their defaults
    must keep those `dataclasses.field(...)` options.

    Attributes:
        scope: When the requirement is satisfied. See `Scope`.
        survives_reboot: Whether the satisfied state survives a device reboot
            or power cycle. If False, the requirement is satisfied again after
            the device boots.
        max_tries: Number of times `ensure()` is attempted before failing.
    """

    scope: Scope = dataclasses.field(
        default=Scope.CLASS, repr=False, compare=False, kw_only=True
    )
    survives_reboot: bool = dataclasses.field(
        default=True, repr=False, compare=False, kw_only=True
    )
    max_tries: int = dataclasses.field(
        default=1, repr=False, compare=False, kw_only=True
    )

    @property
    def key(self) -> str:
        """Stable identity string `'ClassName(field1, field2, ...)'`."""
        fields = [f for f in dataclasses.fields(self) if f.compare and f.repr]
        args_repr = ", ".join(repr(getattr(self, f.name)) for f in fields)
        return f"{type(self).__name__}({args_repr})"

    async def ensure(self, test: fuchsia_base_test.FuchsiaBaseTest) -> Any:
        """Satisfies this requirement. Must be idempotent.

        Args:
            test: The test requiring this requirement.

        Returns:
            An optional value, retrievable with
            `FuchsiaBaseTest.requirement_value()` while satisfied.

        Raises:
            NotImplementedError: If the requirement subclass does not override
                `ensure()`.
        """
        raise NotImplementedError(
            f"{type(self).__name__} must implement ensure()"
        )

    async def release(self, test: fuchsia_base_test.FuchsiaBaseTest) -> None:
        """Optional best-effort cleanup, run in reverse order at `teardown_class()`.

        Runs once per requirement key tracked in `RequirementRunner` (including
        `Scope.TEST` requirements and requirements previously invalidated
        between tests), after `on_fail` and teardown snapshots complete, so
        implementations must be idempotent.

        Args:
            test: The test that required this requirement.
        """


# A requirement instance, class, key/class name string, or predicate.
RequirementTarget = (
    Requirement | type[Requirement] | str | Callable[[Requirement], bool]
)


def requires(*reqs: Requirement) -> Callable[[_T], _T]:
    """Annotates a test class or test method with requirements in-place.

    Stacked decorators keep top-down declaration order. The decorated object is
    returned unchanged (no wrapping).

    Requirements are collected from the `FuchsiaBaseTest` subclass (and its
    bases) and from test methods, including the test methods of
    `FuchsiaTestCases` in `TEST_CASES`. They are not collected from a
    `FuchsiaTestCases` class itself, so declare them on its test methods.

    Args:
        *reqs: Requirements to declare.

    Returns:
        Decorator annotating its target.
    """

    def _decorator(target: _T) -> _T:
        existing: list[Requirement] = list(
            target.__dict__.get(REQUIREMENTS_ATTR, ())
        )
        setattr(target, REQUIREMENTS_ATTR, list(reqs) + existing)
        return target

    return _decorator


def _extract_declared_requirements(
    obj_dict: Mapping[str, Any],
) -> list[Requirement]:
    """Extracts requirements declared with `@requires` from a class or
    function `__dict__`."""
    return list(obj_dict.get(REQUIREMENTS_ATTR, ()))


def _dedupe(reqs: Iterable[Requirement]) -> list[Requirement]:
    """Returns `reqs` without the later requirements of a duplicate key."""
    by_key: dict[str, Requirement] = {}
    for req in reqs:
        by_key.setdefault(req.key, req)
    return list(by_key.values())


def parse_skip_requirements(src: Any) -> frozenset[str]:
    """Parses `skip_requirements` user param into stripped entry names.

    Args:
        src: Raw `skip_requirements` user param value (None, comma-separated
            string, or iterable of strings).

    Returns:
        Frozenset of stripped non-empty entries.

    Raises:
        ValueError: If `src` is not None, a string, or a sequence/iterable of
            requirement names/keys.
    """
    if src is None:
        return frozenset()
    if isinstance(src, str):
        items: Iterable[Any] = src.split(",")
    elif isinstance(src, Iterable) and not isinstance(src, (bytes, Mapping)):
        items = src
    else:
        raise ValueError(f"Invalid {SKIP_REQUIREMENTS_PARAM}: {src!r}")
    return frozenset(str(i).strip() for i in items if str(i).strip())


@dataclasses.dataclass
class _RequirementState:
    """Tracked state for a single requirement key in insertion order."""

    req: Requirement
    satisfied: bool = False
    value: Any = None


@dataclasses.dataclass
class _InFlightRequirement:
    """Coordination state for an in-flight requirement `ensure()` call."""

    event: asyncio.Event = dataclasses.field(default_factory=asyncio.Event)
    error: Exception | None = None


@dataclasses.dataclass
class _SatisfyContext:
    """State scoped to one active outermost `RequirementRunner.satisfy()` call."""

    active: bool = True
    in_flight: dict[str, _InFlightRequirement] = dataclasses.field(
        default_factory=dict
    )
    # Reference-counted wait-for edges (`owner_key -> {waited_key: count}`),
    # guarded by `RequirementRunner._lock` to catch cross-task cycles.
    waiting_for: dict[str, dict[str, int]] = dataclasses.field(
        default_factory=dict
    )

    def has_path(self, start: str, targets: Iterable[str]) -> bool:
        """Returns whether `start` reaches any key in `targets` via `waiting_for`."""
        target_set = set(targets)
        if not target_set:
            return False
        visited: set[str] = set()
        stack = [start]
        while stack:
            node = stack.pop()
            if node in target_set:
                return True
            if node in visited:
                continue
            visited.add(node)
            stack.extend(self.waiting_for.get(node, ()))
        return False

    def add_wait_edges(
        self, owners: Iterable[str], target: str
    ) -> tuple[str, ...]:
        """Records `owner -> target` wait edges and returns the owners added."""
        added = tuple(owners)
        for owner in added:
            edges = self.waiting_for.setdefault(owner, {})
            edges[target] = edges.get(target, 0) + 1
        return added

    def remove_wait_edges(self, owners: Iterable[str], target: str) -> None:
        """Removes previously recorded `owner -> target` wait edges."""
        for owner in owners:
            edges = self.waiting_for.get(owner)
            if not edges:
                continue
            count = edges.get(target, 0)
            if count <= 1:
                edges.pop(target, None)
            else:
                edges[target] = count - 1
            if not edges:
                self.waiting_for.pop(owner, None)


class RequirementRunner:
    """Satisfies, caches, invalidates and releases requirements for a test."""

    def __init__(
        self,
        test: fuchsia_base_test.FuchsiaBaseTest,
        on_failure: Callable[[Requirement], None] | None = None,
        skip_requirements: frozenset[str] | None = None,
    ) -> None:
        """Initializes the requirement runner.

        Args:
            test: The test instance owning this runner.
            on_failure: Optional callback invoked with a failing requirement
                before raising `signals.TestError`.
            skip_requirements: Optional pre-parsed set of requirement names/keys
                to skip locally.
        """
        self._test = test
        self._on_failure = on_failure
        self._skip_requirements: frozenset[str] = (
            skip_requirements or frozenset()
        )
        self._lock = threading.RLock()
        self._satisfy_lock = asyncio.Lock()
        self._states: dict[str, _RequirementState] = {}
        # Active outermost `satisfy()` state, shared by nested `test.ensure()`
        # calls and invalidated when the outermost call exits so detached
        # background tasks cannot bypass `_satisfy_lock`.
        self._satisfy_ctx_var: contextvars.ContextVar[
            _SatisfyContext | None
        ] = contextvars.ContextVar("satisfy_ctx", default=None)
        self._active_keys_var: contextvars.ContextVar[
            frozenset[str]
        ] = contextvars.ContextVar("active_req_keys", default=frozenset())
        self._in_loop_var: contextvars.ContextVar[
            set[str] | None
        ] = contextvars.ContextVar("in_loop_req_keys", default=None)
        self._logged_infra_skip_entries: frozenset[str] | None = None

    @property
    def _satisfied_in_call(self) -> set[str] | None:
        ctx = self._satisfy_ctx_var.get()
        if ctx is None or not ctx.active:
            return None
        return self._in_loop_var.get()

    def set_skip_requirements(
        self, skip_entries: frozenset[str] | None
    ) -> None:
        """Sets pre-parsed `skip_requirements` entries from `FuchsiaBaseTest`.

        Args:
            skip_entries: Pre-parsed set of requirement names/keys to skip
                locally, or None to clear skipped entries and skip none.
        """
        self._skip_requirements = skip_entries or frozenset()

    def _collect_all_class_requirements(self) -> list[Requirement]:
        reqs: list[Requirement] = []
        for cls in reversed(type(self._test).__mro__):
            reqs.extend(_extract_declared_requirements(cls.__dict__))
        return reqs

    def collect_class_requirements(self) -> list[Requirement]:
        """Returns class-scoped requirements declared on the test class MRO."""
        return [
            r
            for r in self._collect_all_class_requirements()
            if r.scope == Scope.CLASS
        ]

    def _resolve_test_method(self, test_name: str) -> Any:
        method = getattr(self._test, test_name, None)
        if method is None:
            # Tests generated with `generate_tests()` (e.g. FuchsiaTestCases).
            table = getattr(self._test, "_generated_test_table", {})
            method = table.get(test_name)
        return method

    def collect_test_requirements(
        self,
        test_name: str | None = None,
        test_method: Callable[..., Any] | None = None,
    ) -> list[Requirement]:
        """Returns the requirements to satisfy before a test.

        These are the class-scoped requirements that were invalidated since
        they were satisfied (however they were first satisfied: declared on the
        class, on an earlier test method, or with `ensure()`), the
        class-declared test-scoped requirements, and the requirements declared
        on the test method itself.

        Args:
            test_name: Test method name. Defaults to the current test.
            test_method: Optional bound test method (e.g. captured by
                `FuchsiaBaseTest.exec_one_test` so retries/repeats with
                rewritten names retain method-level `@requires(...)`).

        Returns:
            The requirements to satisfy, in order.
        """
        with self._lock:
            reqs = [
                state.req
                for state in self._states.values()
                if state.req.scope == Scope.CLASS and not state.satisfied
            ]
        reqs.extend(
            req
            for req in self._collect_all_class_requirements()
            if req.scope == Scope.TEST
        )
        method: Any = (
            test_method
            if test_method is not None
            else getattr(self._test, "_current_test_method", None)
        )
        if method is None:
            if test_name is None:
                info = getattr(self._test, "current_test_info", None)
                test_name = getattr(info, "name", None)
            method = self._resolve_test_method(test_name) if test_name else None
        while isinstance(method, functools.partial):
            method = method.func
        if method is not None:
            reqs.extend(
                _extract_declared_requirements(getattr(method, "__dict__", {}))
            )
        return reqs

    def _is_skipped(self, req: Requirement) -> bool:
        skip_entries = self._skip_requirements
        if not skip_entries:
            return False
        if common.is_infra():
            if self._logged_infra_skip_entries != skip_entries:
                self._logged_infra_skip_entries = skip_entries
                _LOGGER.warning(
                    "Ignoring skipped requirements %s in infra environment",
                    sorted(skip_entries),
                )
            return False
        if skip_entries & {type(req).__name__, req.key, "*"} or "all" in {
            e.lower() for e in skip_entries
        }:
            _LOGGER.warning("Skipping requirement %s as requested", req.key)
            return True
        return False

    def _invoke_on_failure(self, req: Requirement) -> None:
        if self._on_failure is not None:
            self._on_failure(req)

    async def satisfy(self, reqs: Iterable[Requirement]) -> None:
        """Satisfies requirements in order, skipping already satisfied ones.

        If satisfying a requirement invalidates another one (e.g. its
        `ensure()` reboots the device), satisfies the invalidated one again if
        it is among `reqs`, was satisfied before this call, or was satisfied
        during it (including by a nested `satisfy()` call from an `ensure()`).
        Goes over the requirements up to `_MAX_SATISFY_PASSES` times in total.

        Args:
            reqs: Requirements to satisfy.

        Raises:
            ValueError: If a circular requirement dependency is detected.
            errors.FatalDeviceError: If a requirement raises one.
            signals.TestSignal: If a requirement raises a Mobly signal.
            signals.TestError: If a requirement fails after `max_tries`, if a
                non-retriable configuration/capability error occurs, or if
                requirements are still invalidated after the last pass.
        """
        pending = _dedupe(req for req in reqs if not self._is_skipped(req))
        # Outermost calls serialize across concurrent tasks while active nested
        # calls within the same outermost call re-enter without deadlocking.
        ctx = self._satisfy_ctx_var.get()
        if ctx is None or not ctx.active:
            async with self._satisfy_lock:
                ctx = _SatisfyContext()
                token = self._satisfy_ctx_var.set(ctx)
                try:
                    await self._satisfy_loop(pending, ctx)
                finally:
                    ctx.active = False
                    self._satisfy_ctx_var.reset(token)
        else:
            await self._satisfy_loop(pending, ctx)

    async def _satisfy_loop(
        self, pending: list[Requirement], ctx: _SatisfyContext
    ) -> None:
        # Requirements that were satisfied before this loop, or that are
        # satisfied during it, are kept satisfied; track per-loop keys
        # separately in a ContextVar so concurrent nested loops never pop
        # each other's frames and a nested pass never treats an active parent
        # requirement as `lost` before merging upward.
        parent_in_loop = self._in_loop_var.get()
        in_loop: set[str] = set()
        in_loop_token = self._in_loop_var.set(in_loop)
        try:
            with self._lock:
                held = {
                    key
                    for key, state in self._states.items()
                    if state.satisfied
                }
            for _ in range(_MAX_SATISFY_PASSES):
                await self._satisfy_once(pending, ctx)
                with self._lock:
                    kept = held | in_loop
                    lost = [
                        state.req
                        for key, state in self._states.items()
                        if key in kept and not state.satisfied
                    ]
                    # Satisfied requirements stay in `pending`, so that one
                    # invalidated during the next pass is satisfied again in
                    # order.
                    pending = _dedupe(lost + pending)
                    unsatisfied = [
                        req.key
                        for req in pending
                        if not (
                            (state := self._states.get(req.key)) is not None
                            and state.satisfied
                        )
                    ]
                if not unsatisfied:
                    return
                _LOGGER.info(
                    "Requirements %s were invalidated while satisfying "
                    "requirements, so satisfying them again",
                    unsatisfied,
                )
            raise signals.TestError(
                f"Requirements {unsatisfied} were still "
                f"invalidated after satisfying requirements "
                f"{_MAX_SATISFY_PASSES} times"
            )
        finally:
            self._in_loop_var.reset(in_loop_token)
            if parent_in_loop is not None:
                parent_in_loop.update(in_loop)

    async def _satisfy_once(
        self, reqs: Iterable[Requirement], ctx: _SatisfyContext
    ) -> None:
        """Satisfies requirements in order, skipping already satisfied ones."""
        ancestors = self._active_keys_var.get()
        for req in reqs:
            already_satisfied = False
            in_flight: _InFlightRequirement | None = None
            while True:
                added_owners: tuple[str, ...] = ()
                with self._lock:
                    state = self._states.get(req.key)
                    if state is not None and state.satisfied:
                        already_satisfied = True
                        break
                    if req.key in ancestors:
                        raise ValueError(
                            f"Circular requirement dependency on {req.key}"
                        )
                    in_flight = ctx.in_flight.get(req.key)
                    if in_flight is None:
                        in_flight = _InFlightRequirement()
                        ctx.in_flight[req.key] = in_flight
                        break
                    if ctx.has_path(req.key, ancestors):
                        raise ValueError(
                            f"Circular requirement dependency on {req.key}"
                        )
                    added_owners = ctx.add_wait_edges(ancestors, req.key)
                try:
                    await in_flight.event.wait()
                finally:
                    with self._lock:
                        ctx.remove_wait_edges(added_owners, req.key)
                if in_flight.error is not None:
                    raise in_flight.error
            if already_satisfied or in_flight is None:
                continue

            _LOGGER.info("Ensuring requirement: %s", req.key)
            attempts = max(1, req.max_tries)
            last_error: Exception | None = None
            key_token = self._active_keys_var.set(ancestors | {req.key})
            try:
                value: Any = None
                for attempt in range(1, attempts + 1):
                    if attempt > 1:
                        delay = min(
                            _RETRY_DELAY_SECS * (2 ** (attempt - 2)),
                            _MAX_RETRY_DELAY_SECS,
                        )
                        await control_flows.sleep_for_duration(
                            timedelta(seconds=delay)
                        )
                    try:
                        value = await req.ensure(self._test)
                        last_error = None
                        break
                    except (
                        signals.TestSignal,
                        errors.FatalDeviceError,
                        NotImplementedError,
                        RecursionError,
                    ):
                        # Explicit Mobly signals (e.g. TestSkip) and programming
                        # errors like NotImplementedError/RecursionError are not
                        # retried, and neither is a gone device.
                        raise
                    except (
                        errors.NotSupportedError,
                        errors.NotEnabledError,
                        errors.ConfigError,
                        control_flows.RetryAbortingError,
                    ) as err:
                        # Deterministic capability/configuration errors are not
                        # transient; fail fast without retrying.
                        self._invoke_on_failure(req)
                        raise signals.TestError(
                            f"Requirement {req.key} failed: {err}"
                        ) from err
                    except _RETRIABLE_ERRORS as err:
                        last_error = err
                        _LOGGER.warning(
                            "Requirement %s failed on attempt %d/%d: %s",
                            req.key,
                            attempt,
                            attempts,
                            err,
                        )
                if last_error is not None:
                    self._invoke_on_failure(req)
                    raise signals.TestError(
                        f"Requirement {req.key} failed after {attempts} tries: "
                        f"{last_error}"
                    ) from last_error

                with self._lock:
                    existing = self._states.get(req.key)
                    if existing is None:
                        self._states[req.key] = _RequirementState(
                            req=req, satisfied=True, value=value
                        )
                    else:
                        existing.req = req
                        existing.satisfied = True
                        existing.value = value
                    current_in_loop = self._in_loop_var.get()
                    if current_in_loop is not None:
                        current_in_loop.add(req.key)
            except Exception as err:
                in_flight.error = err
                raise
            finally:
                self._active_keys_var.reset(key_token)
                with self._lock:
                    ctx.in_flight.pop(req.key, None)
                    in_flight.event.set()

    def _matches(self, req: Requirement, target: RequirementTarget) -> bool:
        if isinstance(target, Requirement):
            return req.key == target.key
        if isinstance(target, str):
            return target in (req.key, type(req).__name__)
        if isinstance(target, type):
            return isinstance(req, target)
        return target(req)

    def value(self, target: RequirementTarget) -> Any:
        """Returns the value returned by `ensure()` of a satisfied requirement.

        Args:
            target: Requirement instance, class, key/class name string, or
                predicate. If several satisfied requirements match, the one that
                was first satisfied last wins. Satisfying a requirement again
                after it was invalidated does not change this order.

        Returns:
            The value returned by the matching requirement's `ensure()`.

        Raises:
            KeyError: If no matching requirement is currently satisfied.
        """
        with self._lock:
            for state in reversed(self._states.values()):
                if state.satisfied and self._matches(state.req, target):
                    return state.value
        raise KeyError(f"No satisfied requirement matches {target!r}")

    def invalidate(self, target: RequirementTarget) -> None:
        """Evicts satisfied requirements matching a target.

        Args:
            target: Requirement instance, class, key/class name string, or
                predicate.
        """
        with self._lock:
            for state in self._states.values():
                if state.satisfied and self._matches(state.req, target):
                    state.satisfied = False

    def invalidate_volatile(self) -> None:
        """Evicts satisfied requirements that do not survive a reboot."""
        self.invalidate(lambda r: not r.survives_reboot)

    def invalidate_test_scoped(self) -> None:
        """Evicts satisfied test-scoped requirements."""
        self.invalidate(lambda r: r.scope == Scope.TEST)

    async def release_all(self) -> None:
        """Releases all tracked requirements in reverse order, best-effort.

        Releases every tracked requirement (including `Scope.TEST`
        requirements and requirements previously invalidated between tests)
        after teardown artifacts have been collected. Logs device and host
        errors of `release()` and goes on with the other requirements. Clears
        all requirements, even if a `release()` raises.

        Raises:
            errors.FatalDeviceError: If a device is gone. The remaining
                requirements are not released.
            signals.TestSignal: If a `release()` raises one.
        """
        with self._lock:
            order = [state.req for state in reversed(self._states.values())]
        try:
            for req in order:
                try:
                    await req.release(self._test)
                except (
                    errors.FatalDeviceError,
                    signals.TestSignal,
                    NotImplementedError,
                    RecursionError,
                ):
                    raise
                except _RELEASE_ERRORS:
                    _LOGGER.exception(
                        "Failed to release requirement %s", req.key
                    )
        finally:
            with self._lock:
                self._states.clear()
