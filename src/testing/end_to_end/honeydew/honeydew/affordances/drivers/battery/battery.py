# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Battery affordance implementation using Fuchsia Controller."""

import contextlib
import datetime
import logging
import math
from collections.abc import AsyncIterator, Awaitable, Callable
from types import TracebackType

import fidl_fuchsia_hardware_power_battery as f_battery
from fuchsia_controller_py import FcTransportStatus, ZxStatus
from honeydew import affordances_capable, errors
from honeydew.affordances.affordance import (
    Affordance,
    AsyncLazyReady,
    ensure_ready,
)
from honeydew.affordances.component import component as component_affordance
from honeydew.affordances.drivers.battery.errors import (
    BatteryChargeError,
    BatteryDeviceNotFoundError,
    BatteryDrainError,
    BatteryRequestError,
    BatteryTemperatureError,
    HoneydewBatteryError,
)
from honeydew.affordances.drivers.battery.types import (
    BatterySpec,
    BatteryStatus,
    HealthStatus,
    PowerSourceSpec,
    PowerSourceStatus,
    PowerSourceType,
    WatchOptions,
)
from honeydew.affordances.drivers.charger import charger as charger_affordance
from honeydew.affordances.drivers.charger import errors as charger_errors
from honeydew.affordances.drivers.charger import types as charger_types
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import FidlEndpoint
from honeydew.utils import control_flows, deadline

_LOGGER: logging.Logger = logging.getLogger(__name__)

BATTERY_SERVICE = "fuchsia.hardware.power.battery.Service"
_BATTERY_CAPABILITY = f"{BATTERY_SERVICE}/default/battery"

# Floor for drain targets so tests stay clear of low-battery shutdown.
MIN_DRAIN_SOC_PERCENT = 5
MAX_CHARGE_SOC_PERCENT = 100
_BATTERY_MAX_POLL_INTERVAL = datetime.timedelta(minutes=5)
_BATTERY_POLL_PER_PERCENT = datetime.timedelta(seconds=30)
_TEMP_DEFAULT_POLL_INTERVAL = datetime.timedelta(seconds=30)
_DEFAULT_TEMP_HYSTERESIS_C = 4.0
BATTERY_DEFAULT_TIMEOUT = datetime.timedelta(hours=24)
_CLEAR_OVERRIDE_ATTEMPTS = 3

_DISCHARGING_CONTROL = charger_types.ControlOptions(
    operating_mode=charger_types.OperatingMode.DISCHARGING
)
_PASSTHROUGH_CONTROL = charger_types.ControlOptions(
    operating_mode=charger_types.OperatingMode.PASSTHROUGH
)

__all__ = [
    "BATTERY_DEFAULT_TIMEOUT",
    "BATTERY_SERVICE",
    "Battery",
    "BatteryChargeError",
    "BatteryDeviceNotFoundError",
    "BatteryDrainError",
    "BatteryRequestError",
    "BatterySpec",
    "BatteryStatus",
    "BatteryTemperatureError",
    "HealthStatus",
    "HoneydewBatteryError",
    "MAX_CHARGE_SOC_PERCENT",
    "MIN_DRAIN_SOC_PERCENT",
    "PowerSourceSpec",
    "PowerSourceStatus",
    "PowerSourceType",
    "WatchOptions",
]


def _next_poll_delay(
    current_soc: int,
    target_soc_percent: int,
    poll_interval: datetime.timedelta | None,
    max_adaptive_delay: datetime.timedelta | None = None,
) -> datetime.timedelta:
    if poll_interval is not None:
        return poll_interval
    scaled = abs(current_soc - target_soc_percent) * _BATTERY_POLL_PER_PERCENT
    delay = max(
        _BATTERY_POLL_PER_PERCENT,
        min(_BATTERY_MAX_POLL_INTERVAL, scaled),
    )
    if max_adaptive_delay is not None:
        return min(delay, max_adaptive_delay)
    return delay


def _temp_in_range(
    temp_celsius: float,
    min_temp_celsius: float | None,
    max_temp_celsius: float | None,
) -> bool:
    return (min_temp_celsius is None or temp_celsius >= min_temp_celsius) and (
        max_temp_celsius is None or temp_celsius <= max_temp_celsius
    )


class _DrainWorkload:
    """Starts, thermally duty-cycles, and stops a drain workload."""

    def __init__(
        self,
        factory: Callable[[], contextlib.AbstractAsyncContextManager[None]],
        stop_soc: int,
        max_temp_c: float | None,
        resume_temp_c: float | None,
    ) -> None:
        self._factory = factory
        self._stop_soc = stop_soc
        self._max_temp_c = max_temp_c
        self._resume_temp_c = resume_temp_c
        self._ctx: contextlib.AbstractAsyncContextManager[None] | None = None
        self._stopped_permanently = False
        self._thermal_paused = False
        self._unknown_temp_paused = False

    @property
    def is_running(self) -> bool:
        """Whether the workload is currently active."""
        return self._ctx is not None

    async def _start(self) -> None:
        if self._ctx is not None:
            return
        try:
            ctx = self._factory()
            await ctx.__aenter__()
        except (errors.DeviceNotConnectedError, errors.FatalDeviceError):
            raise
        except errors.HoneydewError as err:
            _LOGGER.warning(
                "drain workload failed to start; continuing passive drain: %s",
                err,
            )
            self._stopped_permanently = True
            return
        self._ctx = ctx

    async def stop(
        self,
        exc_type: type[BaseException] | None = None,
        exc_val: BaseException | None = None,
        exc_tb: TracebackType | None = None,
        *,
        propagate_errors: bool = False,
    ) -> None:
        """Stops the active workload if running."""
        if self._ctx is None:
            return
        ctx = self._ctx
        self._ctx = None
        try:
            await ctx.__aexit__(exc_type, exc_val, exc_tb)
        except (errors.DeviceNotConnectedError, errors.FatalDeviceError):
            self._stopped_permanently = True
            raise
        except errors.HoneydewError as err:
            self._stopped_permanently = True
            if propagate_errors:
                raise
            _LOGGER.warning(
                "drain workload failed while stopping; continuing passive"
                " drain: %s",
                err,
            )

    async def update(self, status: BatteryStatus) -> None:
        """Updates workload run state from a sampled `BatteryStatus`."""
        if (
            status.soc_percent is not None
            and status.soc_percent <= self._stop_soc
        ):
            if not self._stopped_permanently:
                _LOGGER.info(
                    "SoC reached %d%% (<= %d%%); stopping drain workload",
                    status.soc_percent,
                    self._stop_soc,
                )
            self._stopped_permanently = True
            await self.stop()
            return
        if self._stopped_permanently:
            return

        if self._max_temp_c is not None:
            temp_c = status.temp_celsius
            if temp_c is None:
                if not self._unknown_temp_paused:
                    _LOGGER.warning(
                        "battery temperature is unknown; pausing drain workload"
                    )
                self._unknown_temp_paused = True
                await self.stop(propagate_errors=True)
                return
            if temp_c >= self._max_temp_c:
                if not self._thermal_paused:
                    _LOGGER.info(
                        "battery temp %.1f C >= %.1f C; pausing drain workload",
                        temp_c,
                        self._max_temp_c,
                    )
                self._thermal_paused = True
                self._unknown_temp_paused = False
                await self.stop(propagate_errors=True)
                return
            if self._thermal_paused:
                assert self._resume_temp_c is not None
                if temp_c > self._resume_temp_c:
                    self._unknown_temp_paused = False
                    return
                _LOGGER.info(
                    "battery temp %.1f C <= %.1f C; resuming drain workload",
                    temp_c,
                    self._resume_temp_c,
                )
                self._thermal_paused = False
            elif self._unknown_temp_paused:
                _LOGGER.info(
                    "battery temp %.1f C restored; resuming drain workload",
                    temp_c,
                )
            self._unknown_temp_paused = False

        await self._start()


@contextlib.asynccontextmanager
async def _hold_charger_override(
    charger: charger_affordance.Charger,
    control: charger_types.ControlOptions,
) -> AsyncIterator[None]:
    """Applies a sticky charger override and clears it on exit.

    `set_override` runs inside the `try` so cancellation or transport errors on
    the reply still attempt cleanup (skipping cleanup only when
    `NotSupportedError` proves no debug service exists). `clear_overrides` retries
    transient `HoneydewChargerError` failures, and logs rather than masking an
    already-unwinding exception.
    """
    needs_clear = False
    unwinding = False
    try:
        needs_clear = True
        try:
            await charger.set_override(control)
        except errors.NotSupportedError:
            needs_clear = False
            raise
        yield
    except BaseException:
        unwinding = True
        raise
    finally:
        if needs_clear:
            for attempt in range(1, _CLEAR_OVERRIDE_ATTEMPTS + 1):
                try:
                    await charger.clear_overrides(control)
                    break
                except charger_errors.HoneydewChargerError as err:
                    if attempt < _CLEAR_OVERRIDE_ATTEMPTS:
                        _LOGGER.warning(
                            "clear_overrides attempt %d/%d failed: %s;"
                            " retrying",
                            attempt,
                            _CLEAR_OVERRIDE_ATTEMPTS,
                            err,
                        )
                        continue
                    if unwinding:
                        _LOGGER.warning(
                            "failed to clear charger override after %d attempts"
                            " while unwinding: %s",
                            _CLEAR_OVERRIDE_ATTEMPTS,
                            err,
                        )
                        break
                    raise


def _first_capability_moniker(
    component: component_affordance.Component, capability: str
) -> str | None:
    for moniker in component.find_capability_monikers(capability):
        if "devfs_driver" not in moniker:
            return moniker
    return None


class Battery(Affordance, AsyncLazyReady):
    """Battery affordance implemented with Fuchsia Controller.

    Core telemetry (`get_spec`, `get_status`), reboot persistence, and
    `wait_for_temperature()` (without `pause_charging=True`) are exercised by
    `//src/tests/end_to_end/battery/battery_test.py` (using
    `//src/power/testing/fake-battery` or hardware battery/charger drivers).
    `drain()`, `charge()`, and `wait_for_temperature(..., pause_charging=True)`
    additionally require a physical battery cell and a charger exposing
    `fuchsia.hardware.power.charger.DebugService`.
    """

    def __init__(
        self,
        device_name: str,
        component: component_affordance.Component,
        fuchsia_controller: fc_transport.FuchsiaController,
        reboot_affordance: affordances_capable.RebootCapableDevice,
        fuchsia_device_close: affordances_capable.FuchsiaDeviceClose,
        moniker: str | None = None,
        charger: Callable[[], charger_affordance.Charger] | None = None,
    ) -> None:
        """Initialize Battery affordance.

        Args:
            device_name: Target device name.
            component: Component affordance instance.
            fuchsia_controller: Fuchsia Controller transport instance.
            reboot_affordance: Callback registry for reboot events.
            fuchsia_device_close: Callback registry for close events.
            moniker: Optional explicit component moniker serving
                `BATTERY_SERVICE`.
            charger: Optional lazy getter for the peer `Charger` affordance
                used by `drain()` and `charge()`.
        """
        super().__init__()
        self._device_name: str = device_name
        self._component: component_affordance.Component = component
        self._fc_transport: fc_transport.FuchsiaController = fuchsia_controller
        self._reboot_affordance = reboot_affordance
        self._fuchsia_device_close = fuchsia_device_close
        self._moniker: str | None = moniker
        self._charger = charger
        self._proxy: f_battery.BatteryClient | None = None

        self.verify_supported()

        self._reboot_affordance.register_for_on_device_boot(self.make_ready)
        self._fuchsia_device_close.register_for_on_device_close(self._close)

    def _get_charger(self) -> charger_affordance.Charger:
        if self._charger is None:
            raise errors.NotSupportedError(
                f"Charger affordance is not available on {self._device_name}"
            )
        return self._charger()

    def verify_supported(self) -> None:
        """Verifies that the Battery affordance is supported on the target device."""
        if self._moniker is not None:
            return
        try:
            resolved_moniker = _first_capability_moniker(
                self._component, BATTERY_SERVICE
            )
        except errors.HoneydewError as err:
            raise errors.NotSupportedError(
                f"Failed to query capability '{BATTERY_SERVICE}' on {self._device_name}"
            ) from err
        if resolved_moniker is None:
            raise errors.NotSupportedError(
                f"Capability '{BATTERY_SERVICE}' not supported on {self._device_name}"
            )

    async def make_ready(self) -> None:
        """Establishes connection to the Battery FIDL service."""
        await super().make_ready()
        try:
            moniker = (
                self._moniker
                if self._moniker is not None
                else _first_capability_moniker(self._component, BATTERY_SERVICE)
            )
            if moniker is None:
                raise BatteryDeviceNotFoundError(
                    f"No component providing '{BATTERY_SERVICE}' found on {self._device_name}"
                )
            endpoint = FidlEndpoint(moniker, _BATTERY_CAPABILITY)
            channel = self._fc_transport.connect_device_proxy(endpoint)
            self._proxy = f_battery.BatteryClient(channel)
        except errors.HoneydewError as err:
            if isinstance(err, BatteryDeviceNotFoundError):
                raise
            # Errors from `component` while looking up the moniker, or
            # `FuchsiaControllerError` from `connect_device_proxy()`.
            raise BatteryDeviceNotFoundError(
                f"Failed to connect to Battery proxy at {_BATTERY_CAPABILITY}"
            ) from err

    async def _close(self) -> None:
        """Releases the client connection."""
        self._proxy = None

    @ensure_ready
    async def get_spec(self) -> BatterySpec:
        """Retrieves static hardware characteristics of the battery.

        Returns:
            BatterySpec containing battery hardware metadata.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        try:
            res = await self._proxy.get_spec()
            if res.err is not None:
                raise BatteryRequestError("get_spec", res.err)
            assert res.response is not None
            return BatterySpec.from_fidl(res.response.spec)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during get_spec"
            ) from err

    @ensure_ready
    async def get_status(self) -> BatteryStatus:
        """Retrieves dynamic telemetry and charge status of the battery.

        Returns:
            BatteryStatus containing current battery metrics.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        try:
            res = await self._proxy.get_status()
            if res.err is not None:
                raise BatteryRequestError("get_status", res.err)
            assert res.response is not None
            return BatteryStatus.from_fidl(res.response.status)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during get_status"
            ) from err

    @ensure_ready
    async def configure_watch(
        self,
        interest: BatteryStatus | None = None,
        wake_on: BatteryStatus | None = None,
    ) -> WatchOptions:
        """Configures fields of interest and wake triggers for watching battery state.

        Args:
            interest: BatteryStatus mask specifying fields to be notified about.
            wake_on: BatteryStatus mask specifying fields that should trigger system wake.

        Returns:
            WatchOptions containing effective options enabled by the driver.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        fidl_options = f_battery.WatchOptions(
            interest=interest.to_fidl() if interest else None,
            wake_on=wake_on.to_fidl() if wake_on else None,
        )
        try:
            res = await self._proxy.configure_watch(options=fidl_options)
            if res.err is not None:
                raise BatteryRequestError("configure_watch", res.err)
            assert res.response is not None
            return WatchOptions.from_fidl(res.response.effective_options)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError(
                "Transport error during configure_watch"
            ) from err

    @ensure_ready
    async def watch(
        self,
        interest: BatteryStatus | None = None,
        wake_on: BatteryStatus | None = None,
        lease: int | None = None,
    ) -> BatteryStatus:
        """Hanging get for battery status updates.

        Args:
            interest: BatteryStatus mask specifying fields to be notified about.
            wake_on: BatteryStatus mask specifying fields that should trigger system wake.
            lease: Optional wake lease token handle for suspend coordination.

        Returns:
            BatteryStatus containing the updated fields.

        Raises:
            BatteryRequestError: If driver returns an error.
            HoneydewBatteryError: If transport fails.
        """
        assert self._proxy is not None
        if interest is not None or wake_on is not None:
            await self.configure_watch(interest=interest, wake_on=wake_on)
        try:
            res = await self._proxy.watch(lease=lease)
            if res.err is not None:
                raise BatteryRequestError("watch", res.err)
            assert res.response is not None
            return BatteryStatus.from_fidl(res.response.status)
        except (FcTransportStatus, ZxStatus) as err:
            raise HoneydewBatteryError("Transport error during watch") from err

    async def _poll_soc_until(
        self,
        *,
        initial_soc: int,
        target_soc_percent: int,
        reached: Callable[[int], bool],
        poll_interval: datetime.timedelta | None,
        timeout: datetime.timedelta,
        on_progress: Callable[[int], None] | None,
        timeout_error: Callable[[int], Exception],
        direction: str,
        on_status: Callable[[BatteryStatus], Awaitable[None]] | None = None,
        max_adaptive_delay: Callable[[], datetime.timedelta | None]
        | None = None,
    ) -> int:
        last_soc = initial_soc
        due = deadline.Deadline.from_timeout(timeout)
        while True:
            if due.is_due():
                raise timeout_error(last_soc)
            delay_cap = (
                max_adaptive_delay() if max_adaptive_delay is not None else None
            )
            delay = _next_poll_delay(
                last_soc,
                target_soc_percent,
                poll_interval,
                max_adaptive_delay=delay_cap,
            )
            sleep_deadline = due.subdeadline_with_timeout(delay)
            _LOGGER.info(
                "%s from %d%% toward %d%%; next poll at %s",
                direction,
                last_soc,
                target_soc_percent,
                sleep_deadline,
            )
            await control_flows.sleep_until_deadline(sleep_deadline)
            status = await self.get_status()
            reading = status.soc_percent
            if reading is not None:
                last_soc = reading
                if on_progress is not None:
                    on_progress(reading)
            if on_status is not None:
                await on_status(status)
            if reached(last_soc):
                return last_soc

    async def drain(
        self,
        target_soc_percent: int,
        poll_interval: datetime.timedelta | None = None,
        timeout: datetime.timedelta = BATTERY_DEFAULT_TIMEOUT,
        on_progress: Callable[[int], None] | None = None,
        *,
        workload: Callable[[], contextlib.AbstractAsyncContextManager[None]]
        | None = None,
        max_temp_celsius: float | None = None,
        resume_temp_celsius: float | None = None,
        stop_load_margin_percent: int = 1,
    ) -> int:
        """Drains the battery via `charger` until SoC <= `target_soc_percent`.

        Applies `OperatingMode.DISCHARGING` through `charger.set_override()`
        and clears that override in a `finally` block on return, timeout, or
        error.

        Args:
            target_soc_percent: Target SoC in `[MIN_DRAIN_SOC_PERCENT, 100]`.
            poll_interval: Fixed positive delay between battery status polls.
                When None, scales proportionally to remaining distance to target
                (`|soc - target| * 30 s`, clamped to `[30 s, 5 m]`), capped at
                30 s while a `workload` with `max_temp_celsius` is active.
            timeout: Positive maximum time to wait for draining.
            on_progress: Optional callback invoked with each non-None polled SoC
                sample after the initial check.
            workload: Optional factory returning an async context manager run
                during draining to increase load. Stopped cleanly in `finally`
                before clearing the discharge override.
            max_temp_celsius: Optional battery temperature ceiling in Celsius at
                or above which `workload` is paused. Unknown (`None`) readings
                also pause `workload` while this ceiling is configured.
            resume_temp_celsius: Optional Celsius threshold at or below which a
                thermally paused `workload` resumes (defaults to
                `max_temp_celsius - 4.0`).
            stop_load_margin_percent: Non-negative SoC margin above
                `target_soc_percent` at which `workload` stops cleanly.

        Returns:
            Final observed integer SoC percentage at or below
            `target_soc_percent`.

        Raises:
            BatteryDrainError: If no battery is present, initial SoC is unknown,
                or draining times out.
            ValueError: If SoC bounds, durations, `stop_load_margin_percent`,
                or thermal threshold arguments are invalid.
            errors.NotSupportedError: If no charger affordance is available.
        """
        if target_soc_percent < MIN_DRAIN_SOC_PERCENT:
            raise ValueError(
                f"cannot drain to {target_soc_percent}%, below "
                f"{MIN_DRAIN_SOC_PERCENT}%"
            )
        if target_soc_percent > MAX_CHARGE_SOC_PERCENT:
            raise ValueError(
                f"cannot drain to {target_soc_percent}%, above "
                f"{MAX_CHARGE_SOC_PERCENT}%"
            )
        if poll_interval is not None and poll_interval <= datetime.timedelta(0):
            raise ValueError("poll_interval must be positive")
        if timeout <= datetime.timedelta(0):
            raise ValueError("timeout must be positive")
        if stop_load_margin_percent < 0:
            raise ValueError("stop_load_margin_percent must be non-negative")
        if workload is None and (
            max_temp_celsius is not None or resume_temp_celsius is not None
        ):
            raise ValueError(
                "max_temp_celsius and resume_temp_celsius require workload"
            )
        if max_temp_celsius is not None and not math.isfinite(max_temp_celsius):
            raise ValueError("max_temp_celsius must be finite")
        if resume_temp_celsius is not None:
            if max_temp_celsius is None:
                raise ValueError(
                    "resume_temp_celsius requires max_temp_celsius"
                )
            if not math.isfinite(resume_temp_celsius):
                raise ValueError("resume_temp_celsius must be finite")
            if resume_temp_celsius > max_temp_celsius:
                raise ValueError(
                    "resume_temp_celsius cannot exceed max_temp_celsius"
                )
        effective_resume_temp = (
            max_temp_celsius - _DEFAULT_TEMP_HYSTERESIS_C
            if max_temp_celsius is not None and resume_temp_celsius is None
            else resume_temp_celsius
        )

        initial_status = await self.get_status()
        if initial_status.present is False:
            raise BatteryDrainError("no battery is present")
        initial_soc = initial_status.soc_percent
        if initial_soc is None:
            raise BatteryDrainError("the state of charge is unknown")
        if initial_soc <= target_soc_percent:
            return initial_soc

        active_workload: _DrainWorkload | None = None
        charger = self._get_charger()
        async with _hold_charger_override(charger, _DISCHARGING_CONTROL):
            exc_info: tuple[
                type[BaseException] | None,
                BaseException | None,
                TracebackType | None,
            ] = (None, None, None)
            try:
                if workload is not None:
                    active_workload = _DrainWorkload(
                        factory=workload,
                        stop_soc=target_soc_percent + stop_load_margin_percent,
                        max_temp_c=max_temp_celsius,
                        resume_temp_c=effective_resume_temp,
                    )
                    await active_workload.update(initial_status)
                return await self._poll_soc_until(
                    initial_soc=initial_soc,
                    target_soc_percent=target_soc_percent,
                    reached=lambda soc: soc <= target_soc_percent,
                    poll_interval=poll_interval,
                    timeout=timeout,
                    on_progress=on_progress,
                    timeout_error=lambda last_soc: BatteryDrainError(
                        f"the battery is still at {last_soc}% after "
                        f"{int(timeout.total_seconds())} s of draining"
                    ),
                    direction="draining",
                    on_status=(
                        active_workload.update
                        if active_workload is not None
                        else None
                    ),
                    max_adaptive_delay=(
                        (
                            lambda: (
                                _TEMP_DEFAULT_POLL_INTERVAL
                                if active_workload is not None
                                and active_workload.is_running
                                and max_temp_celsius is not None
                                else None
                            )
                        )
                        if active_workload is not None
                        else None
                    ),
                )
            except BaseException as err:
                exc_info = (type(err), err, err.__traceback__)
                raise
            finally:
                if active_workload is not None:
                    await active_workload.stop(*exc_info)

    async def charge(
        self,
        target_soc_percent: int,
        poll_interval: datetime.timedelta | None = None,
        timeout: datetime.timedelta = BATTERY_DEFAULT_TIMEOUT,
        on_progress: Callable[[int], None] | None = None,
    ) -> int:
        """Waits for the battery to charge until SoC >= `target_soc_percent`.

        Clears any lingering `DISCHARGING` debug override, verifies that
        `charger` is not reporting `online=False` (ignoring
        `NotSupportedError` when the charger affordance or `DebugService` is
        unavailable), and polls `self.get_status()` until
        `soc >= target_soc_percent`. Does not force `OperatingMode.CHARGING` so
        thermal/governor inhibits stay intact.

        Args:
            target_soc_percent: Target SoC in `[0, MAX_CHARGE_SOC_PERCENT]`.
            poll_interval: Fixed positive delay between battery status polls.
                When None, scales proportionally to remaining distance to target
                (`|soc - target| * 30 s`, clamped to `[30 s, 5 m]`).
            timeout: Positive maximum time to wait for charging.
            on_progress: Optional callback invoked with each non-None polled SoC
                sample after the initial check.

        Returns:
            Final observed integer SoC percentage at or above
            `target_soc_percent`.

        Raises:
            BatteryChargeError: If no battery is present, initial SoC is unknown,
                charger is offline, or charging times out.
        """
        if not 0 <= target_soc_percent <= MAX_CHARGE_SOC_PERCENT:
            raise ValueError(
                f"cannot charge to {target_soc_percent}%, must be in "
                f"[0, {MAX_CHARGE_SOC_PERCENT}]"
            )
        if poll_interval is not None and poll_interval <= datetime.timedelta(0):
            raise ValueError("poll_interval must be positive")
        if timeout <= datetime.timedelta(0):
            raise ValueError("timeout must be positive")
        initial_status = await self.get_status()
        if initial_status.present is False:
            raise BatteryChargeError("no battery is present")
        initial_soc = initial_status.soc_percent
        if initial_soc is None:
            raise BatteryChargeError("the state of charge is unknown")
        if initial_soc >= target_soc_percent:
            return initial_soc

        try:
            charger = self._get_charger()
        except errors.NotSupportedError:
            pass
        else:
            try:
                await charger.clear_overrides(_DISCHARGING_CONTROL)
            except errors.NotSupportedError:
                pass
            if (await charger.get_status()).online is False:
                raise BatteryChargeError("the charger is offline")

        return await self._poll_soc_until(
            initial_soc=initial_soc,
            target_soc_percent=target_soc_percent,
            reached=lambda soc: soc >= target_soc_percent,
            poll_interval=poll_interval,
            timeout=timeout,
            on_progress=on_progress,
            timeout_error=lambda last_soc: BatteryChargeError(
                f"the battery is still at {last_soc}% after "
                f"{int(timeout.total_seconds())} s of charging"
            ),
            direction="charging",
        )

    async def wait_for_temperature(
        self,
        *,
        min_temp_celsius: float | None = None,
        max_temp_celsius: float | None = None,
        poll_interval: datetime.timedelta = _TEMP_DEFAULT_POLL_INTERVAL,
        timeout: datetime.timedelta = BATTERY_DEFAULT_TIMEOUT,
        on_progress: Callable[[float], None] | None = None,
        pause_charging: bool = False,
    ) -> float:
        """Waits until battery temperature falls within `[min_temp_celsius, max_temp_celsius]`.

        Non-`pause_charging` behavior is exercised end-to-end in
        `//src/tests/end_to_end/battery/battery_test.py`; `pause_charging=True`
        additionally requires a physical cell and a charger exposing
        `fuchsia.hardware.power.charger.DebugService`.

        Args:
            min_temp_celsius: Optional inclusive minimum temperature in Celsius.
            max_temp_celsius: Optional inclusive maximum temperature in Celsius.
            poll_interval: Positive delay between temperature polls.
            timeout: Positive maximum time to wait.
            on_progress: Optional callback invoked with each non-None polled
                temperature reading in Celsius after the initial check.
            pause_charging: When True and the initial temperature is outside the
                requested range, holds `OperatingMode.PASSTHROUGH` via `charger`
                during the wait and clears it in `finally`.

        Returns:
            Final observed battery temperature in Celsius within range.

        Raises:
            BatteryTemperatureError: If no battery is present, initial
                temperature is unknown, or waiting times out.
            ValueError: If no bound is set, bounds are non-finite or inverted,
                or durations are non-positive.
            errors.NotSupportedError: If `pause_charging` is True and no charger
                affordance is available.
        """
        if min_temp_celsius is None and max_temp_celsius is None:
            raise ValueError(
                "at least one of min_temp_celsius or max_temp_celsius"
                " must be set"
            )
        if min_temp_celsius is not None and not math.isfinite(min_temp_celsius):
            raise ValueError("min_temp_celsius must be finite")
        if max_temp_celsius is not None and not math.isfinite(max_temp_celsius):
            raise ValueError("max_temp_celsius must be finite")
        if (
            min_temp_celsius is not None
            and max_temp_celsius is not None
            and min_temp_celsius > max_temp_celsius
        ):
            raise ValueError("min_temp_celsius cannot exceed max_temp_celsius")
        if poll_interval <= datetime.timedelta(0):
            raise ValueError("poll_interval must be positive")
        if timeout <= datetime.timedelta(0):
            raise ValueError("timeout must be positive")

        initial_status = await self.get_status()
        if initial_status.present is False:
            raise BatteryTemperatureError("no battery is present")
        initial_temp = initial_status.temp_celsius
        if initial_temp is None:
            raise BatteryTemperatureError("the battery temperature is unknown")
        if _temp_in_range(initial_temp, min_temp_celsius, max_temp_celsius):
            return initial_temp

        async with contextlib.AsyncExitStack() as stack:
            if pause_charging:
                await stack.enter_async_context(
                    _hold_charger_override(
                        self._get_charger(), _PASSTHROUGH_CONTROL
                    )
                )
            last_temp = initial_temp
            due = deadline.Deadline.from_timeout(timeout)
            while True:
                if due.is_due():
                    raise BatteryTemperatureError(
                        f"battery temperature is still {last_temp:.1f} C after "
                        f"{int(timeout.total_seconds())} s"
                    )
                sleep_deadline = due.subdeadline_with_timeout(poll_interval)
                _LOGGER.info(
                    "waiting for battery temperature (currently %.1f C);"
                    " next poll at %s",
                    last_temp,
                    sleep_deadline,
                )
                await control_flows.sleep_until_deadline(sleep_deadline)
                reading = (await self.get_status()).temp_celsius
                if reading is not None:
                    last_temp = reading
                    if on_progress is not None:
                        on_progress(reading)
                    if _temp_in_range(
                        last_temp, min_temp_celsius, max_temp_celsius
                    ):
                        return last_temp
