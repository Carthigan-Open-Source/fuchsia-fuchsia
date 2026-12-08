# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Battery affordance implementation using Fuchsia Controller."""

import contextlib
import datetime
import logging
from collections.abc import AsyncIterator, Callable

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
BATTERY_DEFAULT_TIMEOUT = datetime.timedelta(hours=24)
_CLEAR_OVERRIDE_ATTEMPTS = 3

_DISCHARGING_CONTROL = charger_types.ControlOptions(
    operating_mode=charger_types.OperatingMode.DISCHARGING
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
) -> datetime.timedelta:
    if poll_interval is not None:
        return poll_interval
    scaled = abs(current_soc - target_soc_percent) * _BATTERY_POLL_PER_PERCENT
    return max(
        _BATTERY_POLL_PER_PERCENT,
        min(_BATTERY_MAX_POLL_INTERVAL, scaled),
    )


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
    """Battery affordance implemented with Fuchsia Controller."""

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
    ) -> int:
        last_soc = initial_soc
        due = deadline.Deadline.from_timeout(timeout)
        while True:
            if due.is_due():
                raise timeout_error(last_soc)
            delay = _next_poll_delay(
                last_soc, target_soc_percent, poll_interval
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
            reading = (await self.get_status()).soc_percent
            if reading is not None:
                last_soc = reading
                if on_progress is not None:
                    on_progress(reading)
            if reached(last_soc):
                return last_soc

    async def drain(
        self,
        target_soc_percent: int,
        poll_interval: datetime.timedelta | None = None,
        timeout: datetime.timedelta = BATTERY_DEFAULT_TIMEOUT,
        on_progress: Callable[[int], None] | None = None,
    ) -> int:
        """Drains the battery via `charger` until SoC <= `target_soc_percent`.

        Applies `OperatingMode.DISCHARGING` through `charger.set_override()`
        and clears that override in a `finally` block on return, timeout, or
        error.

        Args:
            target_soc_percent: Target SoC in `[MIN_DRAIN_SOC_PERCENT, 100]`.
            poll_interval: Fixed positive delay between battery status polls.
                When None, scales proportionally to remaining distance to target
                (`|soc - target| * 30 s`, clamped to `[30 s, 5 m]`).
            timeout: Positive maximum time to wait for draining.
            on_progress: Optional callback invoked with each non-None polled SoC
                sample after the initial check.

        Returns:
            Final observed integer SoC percentage at or below
            `target_soc_percent`.

        Raises:
            BatteryDrainError: If no battery is present, initial SoC is unknown,
                or draining times out.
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
        initial_status = await self.get_status()
        if initial_status.present is False:
            raise BatteryDrainError("no battery is present")
        initial_soc = initial_status.soc_percent
        if initial_soc is None:
            raise BatteryDrainError("the state of charge is unknown")
        if initial_soc <= target_soc_percent:
            return initial_soc

        charger = self._get_charger()
        async with _hold_charger_override(charger, _DISCHARGING_CONTROL):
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
            )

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
