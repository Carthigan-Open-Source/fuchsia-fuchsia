# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Collects and verifies battery/charger state transitions via Inspect and ADB.

Reads `core/battery_manager:root/diagnostics/state` Inspect properties
(`charge_source`, `charge_status`, `charge_source_connected_count`,
`charge_source_disconnected_count`) and, when the DUT is an `AndroidDevice`
with ADB enabled, cross-checks Android `dumpsys battery` powered status.
"""

import dataclasses
import logging
import time
import types
from collections.abc import Mapping, Sequence
from typing import Callable

from honeydew import errors as honeydew_errors
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import errors as adb_errors
from mobly import asserts

from . import usb_reset, virtual_usb_hub

_LOGGER = logging.getLogger(__name__)

_BATTERY_MANAGER_MONIKER = "core/battery_manager"
_BATTERY_MANAGER_INSPECT_SELECTOR = (
    f"{_BATTERY_MANAGER_MONIKER}:root/diagnostics/state"
)
_CONNECTED_CHARGE_SOURCES = frozenset({"AcAdapter", "Usb", "Wireless"})
_DUMPSYS_KEY_MAP = types.MappingProxyType(
    {
        "AC powered": "ac_powered",
        "USB powered": "usb_powered",
        "Wireless powered": "wireless_powered",
    }
)
_DUMPSYS_REQUIRED_FIELDS = tuple(_DUMPSYS_KEY_MAP.values())
_NON_RETRIABLE_ADB_ERRORS = (
    adb_errors.AdbInitializationError,
    adb_errors.AdbUnauthorizedError,
)

_DEFAULT_BATTERY_SETTLE_TIMEOUT_SEC = 10.0
_DEFAULT_BATTERY_POLL_INTERVAL_SEC = 0.5
_ADB_DUMPSYS_TIMEOUT_SEC = 5.0
_MIN_ADB_ATTEMPT_TIMEOUT_SEC = 1.0


class _DumpsysParseError(RuntimeError):
    """Raised when `dumpsys battery` returns incomplete or malformed output."""


@dataclasses.dataclass(frozen=True)
class AndroidBatteryStatus:
    """Power-supply flags parsed from Android `dumpsys battery`."""

    ac_powered: bool
    usb_powered: bool
    wireless_powered: bool

    @property
    def is_powered(self) -> bool:
        """Returns whether Android reports any external power source."""
        return self.ac_powered or self.usb_powered or self.wireless_powered


@dataclasses.dataclass(frozen=True)
class BatteryStatusSnapshot:
    """Point-in-time battery/charger status from `core/battery_manager` Inspect."""

    charge_source: str
    charge_status: str
    charge_source_connected_count: int
    charge_source_disconnected_count: int
    android_status: AndroidBatteryStatus | None = None

    @property
    def is_connected(self) -> bool:
        """Returns whether Fuchsia reports a known attached charge source."""
        return self.charge_source in _CONNECTED_CHARGE_SOURCES


@dataclasses.dataclass(frozen=True)
class _PollResult:
    snapshot: BatteryStatusSnapshot | None
    last_error: Exception | None


def _parse_android_dumpsys_battery(output: str) -> AndroidBatteryStatus:
    """Parses external power flags from `adb shell dumpsys battery` output.

    Raises:
        RuntimeError: Any expected powered field is missing or malformed.
    """
    parsed: dict[str, bool] = {}
    for raw_line in output.splitlines():
        if ":" not in raw_line:
            continue
        key, raw_val = raw_line.split(":", 1)
        field_name = _DUMPSYS_KEY_MAP.get(key.strip())
        if field_name is None:
            continue
        val_str = raw_val.strip().lower()
        if val_str == "true":
            parsed[field_name] = True
        elif val_str == "false":
            parsed[field_name] = False
        else:
            raise _DumpsysParseError(
                f"Malformed boolean for {key.strip()!r} in `dumpsys battery`: "
                f"{raw_val.strip()!r}"
            )
    missing = tuple(
        name for name in _DUMPSYS_REQUIRED_FIELDS if name not in parsed
    )
    if missing:
        snippet = output.strip()[:200]
        raise _DumpsysParseError(
            f"Missing expected fields {missing} in `dumpsys battery` output "
            f"(output={snippet!r})"
        )
    return AndroidBatteryStatus(
        ac_powered=parsed["ac_powered"],
        usb_powered=parsed["usb_powered"],
        wireless_powered=parsed["wireless_powered"],
    )


def _require_str_prop(
    state_node: Mapping[str, object], key: str, moniker: str
) -> str:
    if key not in state_node:
        raise RuntimeError(
            f"Inspect node {moniker}:root/diagnostics/state is missing string "
            f"property {key!r} (keys={sorted(state_node.keys())})"
        )
    value = state_node[key]
    if not isinstance(value, str):
        raise RuntimeError(
            f"Inspect node {moniker}:root/diagnostics/state property {key!r} "
            f"must be str, got {value!r} ({type(value).__name__})"
        )
    return value


def _require_int_prop(
    state_node: Mapping[str, object], key: str, moniker: str
) -> int:
    if key not in state_node:
        raise RuntimeError(
            f"Inspect node {moniker}:root/diagnostics/state is missing integer "
            f"property {key!r} (keys={sorted(state_node.keys())})"
        )
    value = state_node[key]
    if isinstance(value, bool) or not isinstance(value, int):
        raise RuntimeError(
            f"Inspect node {moniker}:root/diagnostics/state property {key!r} "
            f"must be int, got {value!r} ({type(value).__name__})"
        )
    return value


def _collect_android_battery_status(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    timeout_sec: float,
) -> AndroidBatteryStatus | None:
    """Queries Android `dumpsys battery` when `dut` is an ADB-enabled AndroidDevice."""
    if not isinstance(dut, android_device.AndroidDevice):
        return None
    try:
        adb = dut.adb
    except (honeydew_errors.NotSupportedError, honeydew_errors.NotEnabledError):
        return None
    output = adb.run(
        ["shell", "dumpsys", "battery"],
        timeout=timeout_sec,
        attempts=1,
    )
    return _parse_android_dumpsys_battery(output)


def _extract_state_node(payload: object) -> Mapping[str, object] | None:
    if not isinstance(payload, Mapping):
        return None
    root = payload.get("root")
    if not isinstance(root, Mapping):
        return None
    diagnostics = root.get("diagnostics")
    if not isinstance(diagnostics, Mapping):
        return None
    state_node = diagnostics.get("state")
    if not isinstance(state_node, Mapping):
        return None
    return state_node


def _collect_battery_status_metrics(
    dut: fuchsia_device.FuchsiaDevice,
) -> BatteryStatusSnapshot:
    """Reads `core/battery_manager:root/diagnostics/state` Inspect metrics.

    Raises:
        RuntimeError: `core/battery_manager` Inspect node or required
            properties are missing or have unexpected types.
    """
    inspect_collection = dut.get_inspect_data(
        selectors=[_BATTERY_MANAGER_INSPECT_SELECTOR]
    )
    saw_moniker = False
    for data in inspect_collection.data:
        moniker = str(getattr(data, "moniker", ""))
        if moniker != _BATTERY_MANAGER_MONIKER:
            continue
        saw_moniker = True
        state_node = _extract_state_node(data.payload)
        if state_node is None:
            continue
        charge_source = _require_str_prop(state_node, "charge_source", moniker)
        charge_status = _require_str_prop(state_node, "charge_status", moniker)
        connected_count = _require_int_prop(
            state_node, "charge_source_connected_count", moniker
        )
        disconnected_count = _require_int_prop(
            state_node, "charge_source_disconnected_count", moniker
        )
        return BatteryStatusSnapshot(
            charge_source=charge_source,
            charge_status=charge_status,
            charge_source_connected_count=connected_count,
            charge_source_disconnected_count=disconnected_count,
        )

    if saw_moniker:
        raise RuntimeError(
            f"Inspect payload for {_BATTERY_MANAGER_MONIKER} is missing "
            "root/diagnostics/state"
        )
    raise RuntimeError(
        f"No Inspect data found for {_BATTERY_MANAGER_INSPECT_SELECTOR!r}; "
        "ensure the target includes core/battery_manager or disable "
        "check_battery_status on batteryless platforms."
    )


def _poll_fuchsia_and_android(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    is_fuchsia_settled: Callable[[BatteryStatusSnapshot], bool],
    should_stop_early: Callable[[BatteryStatusSnapshot], bool] | None = None,
    settle_timeout_sec: float,
    poll_interval_sec: float,
    phase: str | None,
) -> _PollResult:
    """Polls Fuchsia Inspect first, then Android `dumpsys battery` once settled.

    Always preserves the latest Fuchsia `BatteryStatusSnapshot` even if Android
    `dumpsys battery` transiently fails while `adbd` finishes re-enumerating.
    """
    deadline = time.monotonic() + max(settle_timeout_sec, 0.0)
    last_snap: BatteryStatusSnapshot | None = None
    last_error: Exception | None = None

    while True:
        try:
            snap = _collect_battery_status_metrics(dut)
            last_snap = snap
            last_error = None
        except honeydew_errors.HoneydewError as err:
            last_error = err
            _LOGGER.debug(
                "[%s] Transient Inspect error polling battery status: %s",
                "battery" if phase is None else phase,
                err,
            )
        else:
            if should_stop_early is not None and should_stop_early(snap):
                return _PollResult(snapshot=snap, last_error=None)
            if is_fuchsia_settled(snap):
                remaining = max(deadline - time.monotonic(), 0.0)
                adb_timeout = (
                    min(
                        _ADB_DUMPSYS_TIMEOUT_SEC,
                        max(remaining, _MIN_ADB_ATTEMPT_TIMEOUT_SEC),
                    )
                    if settle_timeout_sec > 0
                    else _ADB_DUMPSYS_TIMEOUT_SEC
                )
                try:
                    android_status = _collect_android_battery_status(
                        dut, timeout_sec=adb_timeout
                    )
                except _NON_RETRIABLE_ADB_ERRORS:
                    raise
                except (
                    honeydew_errors.HoneydewError,
                    _DumpsysParseError,
                ) as err:
                    last_error = err
                    _LOGGER.debug(
                        "[%s] Transient ADB battery error (will retry): %s",
                        "battery" if phase is None else phase,
                        err,
                    )
                else:
                    full_snap = dataclasses.replace(
                        snap, android_status=android_status
                    )
                    last_snap = full_snap
                    last_error = None
                    if android_status is None or android_status.is_powered:
                        return _PollResult(snapshot=full_snap, last_error=None)

        remaining = deadline - time.monotonic()
        if remaining <= 0:
            return _PollResult(snapshot=last_snap, last_error=last_error)
        time.sleep(min(poll_interval_sec, remaining))


def _format_prefix(phase: str | None) -> str:
    return f"[{phase}] " if phase is not None else ""


def _collect_connected_violations(snap: BatteryStatusSnapshot) -> Sequence[str]:
    violations: list[str] = []
    if not snap.is_connected:
        violations.append(
            f"expected connected charge_source, got {snap.charge_source!r} "
            f"(charge_status={snap.charge_status!r})"
        )
    if snap.android_status is not None and not snap.android_status.is_powered:
        violations.append(
            "Android `dumpsys battery` reports unpowered: "
            f"{snap.android_status}"
        )
    return tuple(violations)


def _collect_transition_violations(
    before: BatteryStatusSnapshot,
    after: BatteryStatusSnapshot,
    expected_transitions: int | None,
) -> Sequence[str]:
    disc_delta = (
        after.charge_source_disconnected_count
        - before.charge_source_disconnected_count
    )
    conn_delta = (
        after.charge_source_connected_count
        - before.charge_source_connected_count
    )
    violations: list[str] = []
    if not before.is_connected:
        violations.append(
            "pre-disconnect snapshot was already disconnected "
            f"(charge_source={before.charge_source!r}, "
            f"charge_status={before.charge_status!r})"
        )
    if disc_delta < 0 or conn_delta < 0:
        violations.append(
            "core/battery_manager transition counters regressed "
            f"(possible component restart): before={before}, after={after}"
        )
    elif expected_transitions is not None:
        if disc_delta != expected_transitions:
            violations.append(
                f"expected charge_source_disconnected_count delta == "
                f"{expected_transitions}, got {disc_delta} "
                f"(before={before.charge_source_disconnected_count}, "
                f"after={after.charge_source_disconnected_count})"
            )
        if conn_delta != expected_transitions:
            violations.append(
                f"expected charge_source_connected_count delta == "
                f"{expected_transitions}, got {conn_delta} "
                f"(before={before.charge_source_connected_count}, "
                f"after={after.charge_source_connected_count})"
            )
    return tuple(violations)


def expected_battery_transitions(
    power_hub: usb_power_hub.UsbPowerHub,
    disconnect_method: str,
) -> int | None:
    """Returns expected charge-source connect/disconnect delta for a cycle.

    Returns:
        - `0` for software virtual hubs or reset-capable hubs using `"reset"`,
          which do not cut VBUS.
        - `1` for physical hubs using `"power_cycle"`, which cut and restore
          VBUS once.
        - `None` for non-reset-capable physical hubs using `"reset"`, which
          fall back to a power cycle without an offline wait (whose dwell may
          be too short for VBUS to drain).

    Raises:
        ValueError: `disconnect_method` is not `"power_cycle"` or `"reset"`.
    """
    if disconnect_method not in ("power_cycle", "reset"):
        raise ValueError(
            f"Unsupported disconnect_method {disconnect_method!r}; "
            "expected 'power_cycle' or 'reset'."
        )
    if isinstance(power_hub, virtual_usb_hub.VirtualUsbPowerHub):
        return 0
    if disconnect_method == "power_cycle":
        return 1
    if isinstance(power_hub, usb_reset.UsbResetCapable):
        return 0
    return None


def collect_battery_status_with_retry(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    timeout_sec: float = _DEFAULT_BATTERY_SETTLE_TIMEOUT_SEC,
    poll_interval_sec: float = _DEFAULT_BATTERY_POLL_INTERVAL_SEC,
    phase: str | None = None,
) -> BatteryStatusSnapshot:
    """Collects a `BatteryStatusSnapshot`, retrying transient Honeydew errors."""
    deadline = time.monotonic() + max(timeout_sec, 0.0)
    while True:
        try:
            return _collect_battery_status_metrics(dut)
        except honeydew_errors.HoneydewError as err:
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                raise
            _LOGGER.debug(
                "[%s] Transient error reading battery status (will retry): %s",
                "battery" if phase is None else phase,
                err,
            )
            time.sleep(min(poll_interval_sec, remaining))


def assert_battery_connected(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    phase: str | None = "baseline",
    settle_timeout_sec: float = _DEFAULT_BATTERY_SETTLE_TIMEOUT_SEC,
    poll_interval_sec: float = _DEFAULT_BATTERY_POLL_INTERVAL_SEC,
) -> BatteryStatusSnapshot:
    """Asserts the DUT reports an active external charge source."""
    prefix = _format_prefix(phase)
    result = _poll_fuchsia_and_android(
        dut,
        is_fuchsia_settled=lambda snap: snap.is_connected,
        settle_timeout_sec=settle_timeout_sec,
        poll_interval_sec=poll_interval_sec,
        phase=phase,
    )
    if result.snapshot is None:
        asserts.fail(
            f"{prefix}Failed to collect battery status within "
            f"{settle_timeout_sec:.1f}s: {result.last_error}"
        )
    assert result.snapshot is not None
    _LOGGER.info("%sBattery status: %s", prefix, result.snapshot)
    if result.last_error is not None:
        asserts.fail(
            f"{prefix}Failed to collect settled battery status within "
            f"{settle_timeout_sec:.1f}s (last error: {result.last_error}; "
            f"fuchsia snapshot={result.snapshot})"
        )
    violations = _collect_connected_violations(result.snapshot)
    if violations:
        asserts.fail(
            f"{prefix}Battery status check failed:\n  - "
            + "\n  - ".join(violations)
        )
    return result.snapshot


def assert_battery_status_unchanged(
    before: BatteryStatusSnapshot,
    after: BatteryStatusSnapshot,
    *,
    phase: str | None = None,
) -> None:
    """Asserts the charger remained connected with zero transitions between snapshots."""
    prefix = _format_prefix(phase)
    violations = (
        *_collect_connected_violations(after),
        *_collect_transition_violations(before, after, expected_transitions=0),
    )
    if violations:
        asserts.fail(
            f"{prefix}Battery status check failed:\n  - "
            + "\n  - ".join(violations)
        )


def assert_battery_status_after_disconnect(
    dut: fuchsia_device.FuchsiaDevice,
    before: BatteryStatusSnapshot,
    *,
    expected_transitions: int | None,
    phase: str | None = None,
    settle_timeout_sec: float = _DEFAULT_BATTERY_SETTLE_TIMEOUT_SEC,
    poll_interval_sec: float = _DEFAULT_BATTERY_POLL_INTERVAL_SEC,
) -> BatteryStatusSnapshot:
    """Verifies charger/battery transitions across a USB disconnect/reconnect."""
    prefix = _format_prefix(phase)
    if not before.is_connected:
        asserts.fail(
            f"{prefix}Battery status check failed:\n  - "
            "pre-disconnect snapshot was already disconnected "
            f"(charge_source={before.charge_source!r}, "
            f"charge_status={before.charge_status!r})"
        )

    def _is_unrecoverable(snap: BatteryStatusSnapshot) -> bool:
        disc_delta = (
            snap.charge_source_disconnected_count
            - before.charge_source_disconnected_count
        )
        conn_delta = (
            snap.charge_source_connected_count
            - before.charge_source_connected_count
        )
        if disc_delta < 0 or conn_delta < 0:
            return True
        return expected_transitions is not None and (
            disc_delta > expected_transitions
            or conn_delta > expected_transitions
        )

    def _is_fuchsia_settled(snap: BatteryStatusSnapshot) -> bool:
        if not snap.is_connected:
            return False
        if expected_transitions is not None and expected_transitions > 0:
            disc_delta = (
                snap.charge_source_disconnected_count
                - before.charge_source_disconnected_count
            )
            conn_delta = (
                snap.charge_source_connected_count
                - before.charge_source_connected_count
            )
            return (
                disc_delta >= expected_transitions
                and conn_delta >= expected_transitions
            )
        return True

    result = _poll_fuchsia_and_android(
        dut,
        is_fuchsia_settled=_is_fuchsia_settled,
        should_stop_early=_is_unrecoverable,
        settle_timeout_sec=settle_timeout_sec,
        poll_interval_sec=poll_interval_sec,
        phase=phase,
    )
    if result.snapshot is None:
        asserts.fail(
            f"{prefix}Failed to collect post-reconnect battery status within "
            f"{settle_timeout_sec:.1f}s: {result.last_error}"
        )
    assert result.snapshot is not None
    after = result.snapshot
    disc_delta = (
        after.charge_source_disconnected_count
        - before.charge_source_disconnected_count
    )
    conn_delta = (
        after.charge_source_connected_count
        - before.charge_source_connected_count
    )
    _LOGGER.info(
        "%sBattery status after reconnect: charge_source=%s, "
        "charge_status=%s, disconnected_delta=%+d, connected_delta=%+d, "
        "android=%s",
        prefix,
        after.charge_source,
        after.charge_status,
        disc_delta,
        conn_delta,
        after.android_status,
    )

    if result.last_error is not None:
        asserts.fail(
            f"{prefix}Failed to collect settled post-reconnect battery status "
            f"within {settle_timeout_sec:.1f}s (last error: "
            f"{result.last_error}; before={before}; last_fuchsia={after})"
        )

    violations = (
        *_collect_connected_violations(after),
        *_collect_transition_violations(before, after, expected_transitions),
    )
    if violations:
        asserts.fail(
            f"{prefix}Battery status check failed:\n  - "
            + "\n  - ".join(violations)
        )
    return after
