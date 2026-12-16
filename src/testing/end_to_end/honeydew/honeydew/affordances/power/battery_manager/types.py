# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Data types used by the Honeydew battery_manager affordance."""

import dataclasses
import datetime
import enum
from collections.abc import Mapping
from typing import Self

import fidl_fuchsia_power_battery_test as spower
from honeydew.affordances.drivers.charger import types as charger_types

_NS_PER_MICROSECOND = 1_000
_ONE_MICROSECOND = datetime.timedelta(microseconds=1)

_REQUIRED_GOVERNOR_FIELDS = (
    "name",
    "lifecycle",
    "restarts",
    "votes",
    "overrides",
)


@enum.unique
class GovernorLifecycle(enum.IntEnum):
    """Corresponds to `fuchsia.power.battery.test.GovernorLifecycle`."""

    STOPPED = 1
    RUNNING = 2
    PAUSED = 3


@dataclasses.dataclass(frozen=True)
class GovernorState:
    """State reported for one charge governor by `GovernorDebug`."""

    name: str
    lifecycle: GovernorLifecycle
    restarts: int
    votes: charger_types.ControlOptions
    overrides: charger_types.ControlOptions
    url: str | None = None
    sample_interval: datetime.timedelta | None = None

    @classmethod
    def from_fidl(cls, governor: spower.GovernorState) -> Self:
        """Converts a FIDL `GovernorState` into a `GovernorState`."""
        missing = tuple(
            field_name
            for field_name in _REQUIRED_GOVERNOR_FIELDS
            if getattr(governor, field_name) is None
        )
        if missing:
            raise ValueError(f"GovernorState missing {missing}: {governor}")
        assert governor.name is not None
        assert governor.lifecycle is not None
        assert governor.restarts is not None
        assert governor.votes is not None
        assert governor.overrides is not None
        sample_interval = (
            datetime.timedelta(
                microseconds=governor.sample_interval // _NS_PER_MICROSECOND
            )
            if governor.sample_interval is not None
            else None
        )
        return cls(
            name=governor.name,
            lifecycle=GovernorLifecycle(governor.lifecycle),
            restarts=governor.restarts,
            votes=charger_types.ControlOptions.from_fidl(governor.votes),
            overrides=charger_types.ControlOptions.from_fidl(
                governor.overrides
            ),
            url=governor.url,
            sample_interval=sample_interval,
        )

    def to_fidl(self) -> spower.GovernorState:
        """Converts this `GovernorState` into a FIDL `GovernorState`."""
        sample_interval_ns = (
            (self.sample_interval // _ONE_MICROSECOND) * _NS_PER_MICROSECOND
            if self.sample_interval is not None
            else None
        )
        return spower.GovernorState(
            name=self.name,
            url=self.url,
            lifecycle=spower.GovernorLifecycle(self.lifecycle.value),
            restarts=self.restarts,
            sample_interval=sample_interval_ns,
            votes=self.votes.to_fidl(),
            overrides=self.overrides.to_fidl(),
        )


@dataclasses.dataclass(frozen=True)
class BatteryManagerState:
    """battery-manager's combined charge-control state."""

    governors: Mapping[str, GovernorState]
    overrides: charger_types.ControlOptions
    effective: charger_types.ControlOptions

    @classmethod
    def from_fidl(cls, charge_control: spower.ChargeControlState) -> Self:
        """Converts a FIDL `ChargeControlState` into `BatteryManagerState`."""
        governors = charge_control.governors
        overrides = charge_control.overrides
        effective = charge_control.effective
        if governors is None or overrides is None or effective is None:
            raise ValueError(
                f"GovernorDebug state missing fields: {charge_control}"
            )
        by_name = {
            parsed.name: parsed
            for parsed in (
                GovernorState.from_fidl(governor) for governor in governors
            )
        }
        return cls(
            governors=by_name,
            overrides=charger_types.ControlOptions.from_fidl(overrides),
            effective=charger_types.ControlOptions.from_fidl(effective),
        )

    def to_fidl(self) -> spower.ChargeControlState:
        """Converts this `BatteryManagerState` into a FIDL `ChargeControlState`."""
        return spower.ChargeControlState(
            governors=[
                governor.to_fidl() for governor in self.governors.values()
            ],
            overrides=self.overrides.to_fidl(),
            effective=self.effective.to_fidl(),
        )
