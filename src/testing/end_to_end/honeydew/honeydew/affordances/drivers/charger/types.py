# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Data types used by the Honeydew charger affordance."""

import dataclasses
import datetime
import enum
from collections.abc import Mapping
from typing import Any, Self

import fidl_fuchsia_hardware_power_charger as f_charger

_NS_PER_MICROSECOND = 1_000
_ONE_MICROSECOND = datetime.timedelta(microseconds=1)


def _ns_to_timedelta(ns: int | None) -> datetime.timedelta | None:
    if ns is None:
        return None
    return datetime.timedelta(microseconds=ns // _NS_PER_MICROSECOND)


def _timedelta_to_ns(duration: datetime.timedelta | None) -> int | None:
    if duration is None:
        return None
    return (duration // _ONE_MICROSECOND) * _NS_PER_MICROSECOND


@enum.unique
class ChargePhase(enum.IntEnum):
    """Corresponds to `fuchsia.hardware.power.charger.ChargePhase`."""

    NONE = 1
    TRICKLE = 2
    FAST = 3
    TAPER = 4
    TOP_OFF = 5
    DONE = 6


@enum.unique
class OperatingMode(enum.IntEnum):
    """Corresponds to `fuchsia.hardware.power.charger.OperatingMode`."""

    CHARGING = 1
    PASSTHROUGH = 2
    DISCHARGING = 3
    OTG = 4


@enum.unique
class SourceType(enum.IntEnum):
    """Corresponds to `fuchsia.hardware.power.charger.SourceType`."""

    AC = 1
    USB = 2
    WIRELESS = 3


@enum.unique
class Health(enum.IntEnum):
    """Corresponds to `fuchsia.hardware.power.charger.Health`."""

    GOOD = 1
    INPUT_OVER_VOLTAGE = 2
    INPUT_UNDER_VOLTAGE = 3
    THERMAL_WARNING = 4
    THERMAL_SHUTDOWN = 5
    SAFETY_TIMER_EXPIRED = 6
    BATTERY_OVER_VOLTAGE = 7
    WATCHDOG_TIMER_EXPIRED = 8
    UNSPECIFIED_FAILURE = 9


@dataclasses.dataclass(frozen=True)
class ChargerStatus:
    """Dynamic telemetry snapshot from `fuchsia.hardware.power.charger.Status`."""

    online: bool | None = None
    input_voltage_uv: int | None = None
    input_current_ua: int | None = None
    operating_mode: OperatingMode | None = None
    charge_phase: ChargePhase | None = None
    input_current_limit_ua: int | None = None
    charge_current_limit_ua: int | None = None
    float_voltage_uv: int | None = None
    source_type: SourceType | None = None
    health: Health | None = None
    charge_term_current_ua: int | None = None
    input_voltage_limit_uv: int | None = None
    top_off_duration: datetime.timedelta | None = None

    @classmethod
    def from_fidl(cls, fidl: f_charger.Status) -> Self:
        operating_mode = (
            OperatingMode(fidl.operating_mode)
            if fidl.operating_mode is not None
            else None
        )
        charge_phase = (
            ChargePhase(fidl.charge_phase)
            if fidl.charge_phase is not None
            else None
        )
        source_type = (
            SourceType(fidl.source_type)
            if fidl.source_type is not None
            else None
        )
        health = Health(fidl.health) if fidl.health is not None else None
        return cls(
            online=fidl.online,
            input_voltage_uv=fidl.input_voltage_uv,
            input_current_ua=fidl.input_current_ua,
            operating_mode=operating_mode,
            charge_phase=charge_phase,
            input_current_limit_ua=fidl.input_current_limit_ua,
            charge_current_limit_ua=fidl.charge_current_limit_ua,
            float_voltage_uv=fidl.float_voltage_uv,
            source_type=source_type,
            health=health,
            charge_term_current_ua=fidl.charge_term_current_ua,
            input_voltage_limit_uv=fidl.input_voltage_limit_uv,
            top_off_duration=_ns_to_timedelta(fidl.top_off_duration),
        )

    def to_fidl(self) -> f_charger.Status:
        operating_mode = (
            f_charger.OperatingMode(self.operating_mode.value)
            if self.operating_mode is not None
            else None
        )
        charge_phase = (
            f_charger.ChargePhase(self.charge_phase.value)
            if self.charge_phase is not None
            else None
        )
        source_type = (
            f_charger.SourceType(self.source_type.value)
            if self.source_type is not None
            else None
        )
        health = (
            f_charger.Health(self.health.value)
            if self.health is not None
            else None
        )
        return f_charger.Status(
            online=self.online,
            input_voltage_uv=self.input_voltage_uv,
            input_current_ua=self.input_current_ua,
            operating_mode=operating_mode,
            charge_phase=charge_phase,
            input_current_limit_ua=self.input_current_limit_ua,
            charge_current_limit_ua=self.charge_current_limit_ua,
            float_voltage_uv=self.float_voltage_uv,
            source_type=source_type,
            health=health,
            charge_term_current_ua=self.charge_term_current_ua,
            input_voltage_limit_uv=self.input_voltage_limit_uv,
            top_off_duration=_timedelta_to_ns(self.top_off_duration),
        )


@dataclasses.dataclass(frozen=True)
class WatchOptions:
    """Configuration options for `Charger.configure_watch`."""

    interest: ChargerStatus | None = None
    wake_on: ChargerStatus | None = None
    max_interval: datetime.timedelta | None = None
    wake_on_max_interval: bool | None = None

    @classmethod
    def from_fidl(cls, fidl: f_charger.WatchOptions) -> Self:
        interest = (
            ChargerStatus.from_fidl(fidl.interest)
            if fidl.interest is not None
            else None
        )
        wake_on = (
            ChargerStatus.from_fidl(fidl.wake_on)
            if fidl.wake_on is not None
            else None
        )
        return cls(
            interest=interest,
            wake_on=wake_on,
            max_interval=_ns_to_timedelta(fidl.max_interval),
            wake_on_max_interval=fidl.wake_on_max_interval,
        )

    def to_fidl(self) -> f_charger.WatchOptions:
        interest = (
            self.interest.to_fidl() if self.interest is not None else None
        )
        wake_on = self.wake_on.to_fidl() if self.wake_on is not None else None
        return f_charger.WatchOptions(
            interest=interest,
            wake_on=wake_on,
            max_interval=_timedelta_to_ns(self.max_interval),
            wake_on_max_interval=self.wake_on_max_interval,
        )


@dataclasses.dataclass(frozen=True)
class ChargerSpec:
    """Static hardware characteristics and capabilities from `charger.Spec`."""

    max_charge_current_ua: int | None = None
    max_charge_voltage_uv: int | None = None
    max_input_current_ua: int | None = None
    model: str | None = None
    supported_modes: tuple[OperatingMode, ...] | None = None
    supported_options: WatchOptions | None = None
    precharge_current_ua: int | None = None
    charge_term_current_ua: int | None = None
    recharge_voltage_uv: int | None = None
    min_input_voltage_uv: int | None = None
    max_input_voltage_uv: int | None = None

    @classmethod
    def from_fidl(cls, fidl: f_charger.Spec) -> Self:
        supported_modes = (
            tuple(OperatingMode(mode) for mode in fidl.supported_modes)
            if fidl.supported_modes is not None
            else None
        )
        supported_options = (
            WatchOptions.from_fidl(fidl.supported_options)
            if fidl.supported_options is not None
            else None
        )
        return cls(
            max_charge_current_ua=fidl.max_charge_current_ua,
            max_charge_voltage_uv=fidl.max_charge_voltage_uv,
            max_input_current_ua=fidl.max_input_current_ua,
            model=fidl.model,
            supported_modes=supported_modes,
            supported_options=supported_options,
            precharge_current_ua=fidl.precharge_current_ua,
            charge_term_current_ua=fidl.charge_term_current_ua,
            recharge_voltage_uv=fidl.recharge_voltage_uv,
            min_input_voltage_uv=fidl.min_input_voltage_uv,
            max_input_voltage_uv=fidl.max_input_voltage_uv,
        )

    def to_fidl(self) -> f_charger.Spec:
        supported_modes = (
            [
                f_charger.OperatingMode(mode.value)
                for mode in self.supported_modes
            ]
            if self.supported_modes is not None
            else None
        )
        supported_options = (
            self.supported_options.to_fidl()
            if self.supported_options is not None
            else None
        )
        return f_charger.Spec(
            max_charge_current_ua=self.max_charge_current_ua,
            max_charge_voltage_uv=self.max_charge_voltage_uv,
            max_input_current_ua=self.max_input_current_ua,
            model=self.model,
            supported_modes=supported_modes,
            supported_options=supported_options,
            precharge_current_ua=self.precharge_current_ua,
            charge_term_current_ua=self.charge_term_current_ua,
            recharge_voltage_uv=self.recharge_voltage_uv,
            min_input_voltage_uv=self.min_input_voltage_uv,
            max_input_voltage_uv=self.max_input_voltage_uv,
        )


@dataclasses.dataclass(frozen=True)
class ControlOptions:
    """Charger control parameters or field masks from `charger.ControlOptions`."""

    operating_mode: OperatingMode | None = None
    input_current_limit_ua: int | None = None
    charge_current_limit_ua: int | None = None
    float_voltage_uv: int | None = None
    charge_term_current_ua: int | None = None
    input_voltage_limit_uv: int | None = None
    top_off_duration: datetime.timedelta | None = None

    @classmethod
    def from_fidl(cls, fidl: f_charger.ControlOptions) -> Self:
        operating_mode = (
            OperatingMode(fidl.operating_mode)
            if fidl.operating_mode is not None
            else None
        )
        return cls(
            operating_mode=operating_mode,
            input_current_limit_ua=fidl.input_current_limit_ua,
            charge_current_limit_ua=fidl.charge_current_limit_ua,
            float_voltage_uv=fidl.float_voltage_uv,
            charge_term_current_ua=fidl.charge_term_current_ua,
            input_voltage_limit_uv=fidl.input_voltage_limit_uv,
            top_off_duration=_ns_to_timedelta(fidl.top_off_duration),
        )

    def set_fields(self) -> Mapping[str, Any]:
        """Returns the fields set (non-None) on this `ControlOptions`."""
        return {
            field.name: value
            for field in dataclasses.fields(self)
            if (value := getattr(self, field.name)) is not None
        }

    def to_fidl(self) -> f_charger.ControlOptions:
        operating_mode = (
            f_charger.OperatingMode(self.operating_mode.value)
            if self.operating_mode is not None
            else None
        )
        return f_charger.ControlOptions(
            operating_mode=operating_mode,
            input_current_limit_ua=self.input_current_limit_ua,
            charge_current_limit_ua=self.charge_current_limit_ua,
            float_voltage_uv=self.float_voltage_uv,
            charge_term_current_ua=self.charge_term_current_ua,
            input_voltage_limit_uv=self.input_voltage_limit_uv,
            top_off_duration=_timedelta_to_ns(self.top_off_duration),
        )
