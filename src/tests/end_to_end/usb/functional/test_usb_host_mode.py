# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Board-agnostic USB Type-C host-mode role-switch E2E test.

Requires a board with a driver serving `RoleService` so `core/usb-policy`
reports `current_role` and `role_transition_counts`.
"""

import asyncio
import dataclasses
import enum
import logging
import math
from collections.abc import Collection, Mapping, Set
from datetime import timedelta

import fuchsia_base_test
from honeydew import errors as honeydew_errors
from honeydew.affordances.usb import errors as usb_errors
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.utils import control_flows
from honeydew.utils.deadline import Deadline
from mobly import asserts, signals, test_runner

_LOGGER = logging.getLogger(__name__)

_USB_POLICY_MONIKER = "core/usb-policy"
_USB_POLICY_SELECTOR = f"{_USB_POLICY_MONIKER}:root/policy_state"
_USB_PERIPHERAL_SELECTOR = r"bootstrap/*-drivers\:*:root/usb-peripheral"
_DWC3_SELECTOR = r"bootstrap/*-drivers\:*:root/dwc3"
_XHCI_SELECTOR = r"bootstrap/*-drivers\:*:root/usb-xhci"

_INSPECT_SELECTORS = (
    _USB_POLICY_SELECTOR,
    _USB_PERIPHERAL_SELECTOR,
    _DWC3_SELECTOR,
    _XHCI_SELECTOR,
)

_DWC3_ZERO_ERROR_COUNTERS = (
    "connect_failures",
    "dci_disconnect_stall_count",
    "halt_controller_timeouts",
    "hw_reset_timeouts",
    "cmd_act_timeouts",
    "platform_extension_errors",
    "phy_rpc_errors",
)
_DWC3_EP0_NAMES = ("endpoint-0x00", "endpoint-0x01")

_DEFAULT_NUM_CYCLES = 2
_DEFAULT_OPEN_DWELL_SEC = 1.0
_DEFAULT_HOST_DWELL_SEC = 2.5
_DEFAULT_RECONNECT_TIMEOUT_SEC = 60.0
_TEARDOWN_OPEN_DWELL_SEC = 1.0
_TEARDOWN_RECONNECT_TIMEOUT_SEC = 60.0
_INSPECT_QUERY_TIMEOUT_SEC = 10.0
_INSPECT_SETTLE_TIMEOUT_SEC = 10.0
_INSPECT_SETTLE_POLL_INTERVAL_SEC = 0.5


@enum.unique
class _UsbLinkState(enum.Enum):
    """USB link and teardown-recovery lifecycle state for a test case."""

    ONLINE = "online"
    DISCONNECTED_PENDING_RECONNECT = "disconnected_pending_reconnect"
    DISCONNECTED_IN_HOST = "disconnected_in_host"
    DISCONNECTED_RECONNECT_FAILED = "disconnected_reconnect_failed"


@dataclasses.dataclass(frozen=True)
class _PolicyInspectSnapshot:
    current_role: str
    current_usb_state: str
    host_role_transitions: int
    device_role_transitions: int
    cable_disconnected: bool
    cable_op_error_count: int


@dataclasses.dataclass(frozen=True)
class _PeripheralFunctionSnapshot:
    name: str
    unconfigure_in_flight: bool
    unconfigure_error_count: int


@dataclasses.dataclass(frozen=True)
class _PeripheralInspectSnapshot:
    moniker: str
    connected: bool
    speed: str
    dci_state: str
    set_configuration_count: int
    device_state: str
    unconfiguring_functions: bool
    clear_in_progress: bool
    enumerating: bool
    unconfigure_all_error_count: int
    active_functions_count: int
    functions: Collection[_PeripheralFunctionSnapshot]


@dataclasses.dataclass(frozen=True)
class _Dwc3EndpointSnapshot:
    name: str
    enabled: bool
    stalled: bool
    command_failures: int


@dataclasses.dataclass(frozen=True)
class _Dwc3InspectSnapshot:
    moniker: str
    run_stop: bool | None
    power_on: bool
    link_connected: bool
    device_state: str
    error_counters: Collection[tuple[str, int]]
    endpoints: Collection[_Dwc3EndpointSnapshot]


@dataclasses.dataclass(frozen=True)
class _UsbInspectSnapshot:
    policy: _PolicyInspectSnapshot
    peripherals: Collection[_PeripheralInspectSnapshot]
    dwc3_controllers: Collection[_Dwc3InspectSnapshot]
    xhci_monikers: Set[str]


def _parse_int_param(
    user_params: Mapping[str, object],
    key: str,
    default: int,
    *,
    min_value: int,
) -> int:
    raw = user_params.get(key, default)
    if isinstance(raw, bool):
        raise ValueError(f"{key} must be an integer, got {raw!r}")
    if isinstance(raw, int):
        value = raw
    elif isinstance(raw, str):
        value = int(raw)
    else:
        raise ValueError(f"{key} must be an integer, got {raw!r}")
    if value < min_value:
        raise ValueError(f"{key} must be >= {min_value}, got {value}")
    return value


def _parse_float_param(
    user_params: Mapping[str, object],
    key: str,
    default: float,
    *,
    allow_zero: bool,
) -> float:
    raw = user_params.get(key, default)
    if isinstance(raw, bool):
        raise ValueError(f"{key} must be a finite number, got {raw!r}")
    if isinstance(raw, (int, float, str)):
        value = float(raw)
    else:
        raise ValueError(f"{key} must be a finite number, got {raw!r}")
    if not math.isfinite(value):
        raise ValueError(f"{key} must be finite, got {raw!r}")
    if allow_zero:
        if value < 0:
            raise ValueError(f"{key} must be >= 0, got {value}")
    elif value <= 0:
        raise ValueError(f"{key} must be > 0, got {value}")
    return value


def _parse_bool_param(
    user_params: Mapping[str, object],
    key: str,
    default: bool,
) -> bool:
    raw = user_params.get(key, default)
    if isinstance(raw, bool):
        return raw
    if isinstance(raw, str):
        normalized = raw.strip().lower()
        if normalized in ("true", "1", "yes", "on"):
            return True
        if normalized in ("false", "0", "no", "off"):
            return False
    raise ValueError(f"{key} must be a boolean, got {raw!r}")


def _require_property(
    node: Mapping[str, object], key: str, source: str
) -> object:
    if key not in node:
        raise KeyError(f"Missing Inspect property {key!r} in {source}")
    return node[key]


def _require_mapping(
    node: Mapping[str, object], key: str, source: str
) -> Mapping[str, object]:
    value = _require_property(node, key, source)
    if not isinstance(value, Mapping):
        raise TypeError(
            f"Inspect node {key!r} in {source} expected mapping, got "
            f"{type(value).__name__}: {value!r}"
        )
    return value


def _require_int(node: Mapping[str, object], key: str, source: str) -> int:
    value = _require_property(node, key, source)
    if isinstance(value, bool) or not isinstance(value, int):
        raise TypeError(
            f"Inspect property {key!r} in {source} expected int, got "
            f"{type(value).__name__}: {value!r}"
        )
    return value


def _require_bool(node: Mapping[str, object], key: str, source: str) -> bool:
    value = _require_property(node, key, source)
    if not isinstance(value, bool):
        raise TypeError(
            f"Inspect property {key!r} in {source} expected bool, got "
            f"{type(value).__name__}: {value!r}"
        )
    return value


def _require_str(node: Mapping[str, object], key: str, source: str) -> str:
    value = _require_property(node, key, source)
    if not isinstance(value, str):
        raise TypeError(
            f"Inspect property {key!r} in {source} expected str, got "
            f"{type(value).__name__}: {value!r}"
        )
    return value


def _parse_policy_snapshot(
    policy_node: Mapping[str, object],
) -> _PolicyInspectSnapshot:
    role_counts = _require_mapping(
        policy_node, "role_transition_counts", _USB_POLICY_SELECTOR
    )
    role_counts_source = f"{_USB_POLICY_SELECTOR}/role_transition_counts"
    return _PolicyInspectSnapshot(
        current_role=_require_str(
            policy_node, "current_role", _USB_POLICY_SELECTOR
        ),
        current_usb_state=_require_str(
            policy_node, "current_usb_state", _USB_POLICY_SELECTOR
        ),
        host_role_transitions=_require_int(
            role_counts, "host", role_counts_source
        ),
        device_role_transitions=_require_int(
            role_counts, "device", role_counts_source
        ),
        cable_disconnected=_require_bool(
            policy_node, "cable_disconnected", _USB_POLICY_SELECTOR
        ),
        cable_op_error_count=_require_int(
            policy_node, "cable_op_error_count", _USB_POLICY_SELECTOR
        ),
    )


def _parse_peripheral_snapshot(
    moniker: str, peripheral_node: Mapping[str, object]
) -> _PeripheralInspectSnapshot:
    source = f"{moniker}:root/usb-peripheral"
    dci_metrics = _require_mapping(peripheral_node, "dci_metrics", source)
    dci_source = f"{source}/dci_metrics"
    peripheral_state = _require_mapping(
        peripheral_node, "peripheral_state", source
    )
    state_source = f"{source}/peripheral_state"

    functions_raw = peripheral_node.get("functions")
    functions: list[_PeripheralFunctionSnapshot] = []
    if functions_raw is not None:
        if not isinstance(functions_raw, Mapping):
            raise TypeError(
                f"Inspect node 'functions' in {source} expected mapping, got "
                f"{type(functions_raw).__name__}: {functions_raw!r}"
            )
        for fn_name in sorted(functions_raw):
            fn_source = f"{source}/functions/{fn_name}"
            fn_node = _require_mapping(
                functions_raw, fn_name, f"{source}/functions"
            )
            functions.append(
                _PeripheralFunctionSnapshot(
                    name=str(fn_name),
                    unconfigure_in_flight=_require_bool(
                        fn_node, "unconfigure_in_flight", fn_source
                    ),
                    unconfigure_error_count=_require_int(
                        fn_node, "unconfigure_error_count", fn_source
                    ),
                )
            )

    return _PeripheralInspectSnapshot(
        moniker=moniker,
        connected=_require_bool(dci_metrics, "connected", dci_source),
        speed=_require_str(dci_metrics, "speed", dci_source),
        dci_state=_require_str(dci_metrics, "state", dci_source),
        set_configuration_count=_require_int(
            dci_metrics, "set_configuration_count", dci_source
        ),
        device_state=_require_str(
            peripheral_state, "device_state", state_source
        ),
        unconfiguring_functions=_require_bool(
            peripheral_state, "unconfiguring_functions", state_source
        ),
        clear_in_progress=_require_bool(
            peripheral_state, "clear_in_progress", state_source
        ),
        enumerating=_require_bool(
            peripheral_state, "enumerating", state_source
        ),
        unconfigure_all_error_count=_require_int(
            peripheral_state, "unconfigure_all_error_count", state_source
        ),
        active_functions_count=_require_int(
            peripheral_state, "active_functions_count", state_source
        ),
        functions=tuple(functions),
    )


def _parse_dwc3_snapshot(
    moniker: str, dwc3_node: Mapping[str, object]
) -> _Dwc3InspectSnapshot:
    source = f"{moniker}:root/dwc3"
    run_stop: bool | None = None
    if "DCTL" in dwc3_node:
        dctl = _require_mapping(dwc3_node, "DCTL", source)
        run_stop = _require_bool(dctl, "RUN_STOP", f"{source}/DCTL")
    power_state = _require_mapping(
        dwc3_node, "power_and_connection_state", source
    )
    power_source = f"{source}/power_and_connection_state"
    suspend_metrics = _require_mapping(dwc3_node, "suspend_metrics", source)
    suspend_source = f"{source}/suspend_metrics"
    endpoints_node = _require_mapping(dwc3_node, "endpoints", source)
    endpoints_source = f"{source}/endpoints"

    error_counters = tuple(
        (
            counter,
            _require_int(suspend_metrics, counter, suspend_source),
        )
        for counter in _DWC3_ZERO_ERROR_COUNTERS
    )

    endpoints: list[_Dwc3EndpointSnapshot] = []
    for ep_name in sorted(endpoints_node):
        ep_source = f"{endpoints_source}/{ep_name}"
        ep_node = _require_mapping(endpoints_node, ep_name, endpoints_source)
        endpoints.append(
            _Dwc3EndpointSnapshot(
                name=str(ep_name),
                enabled=_require_bool(ep_node, "enabled", ep_source),
                stalled=_require_bool(ep_node, "stalled", ep_source),
                command_failures=_require_int(
                    ep_node, "command_failures", ep_source
                ),
            )
        )

    return _Dwc3InspectSnapshot(
        moniker=moniker,
        run_stop=run_stop,
        power_on=_require_bool(power_state, "power_on", power_source),
        link_connected=_require_bool(
            power_state, "link_connected", power_source
        ),
        device_state=_require_str(power_state, "device_state", power_source),
        error_counters=error_counters,
        endpoints=tuple(endpoints),
    )


def _snapshot_usb_inspect(
    dut: fuchsia_device.FuchsiaDevice,
    *,
    timeout: float = _INSPECT_QUERY_TIMEOUT_SEC,
) -> _UsbInspectSnapshot:
    collection = dut.get_inspect_data(
        selectors=list(_INSPECT_SELECTORS), timeout=timeout
    )
    policy: _PolicyInspectSnapshot | None = None
    peripherals: list[_PeripheralInspectSnapshot] = []
    dwc3_controllers: list[_Dwc3InspectSnapshot] = []
    xhci_monikers: set[str] = set()
    seen_peripherals: set[str] = set()
    seen_dwc3: set[str] = set()

    for data in collection.data:
        payload = data.payload
        if not isinstance(payload, Mapping):
            continue
        root = payload.get("root")
        if not isinstance(root, Mapping):
            continue
        moniker = str(data.moniker).lstrip("/")

        if moniker == _USB_POLICY_MONIKER and "policy_state" in root:
            policy_node = _require_mapping(
                root, "policy_state", _USB_POLICY_SELECTOR
            )
            policy = _parse_policy_snapshot(policy_node)

        if "usb-peripheral" in root and moniker not in seen_peripherals:
            peripheral_node = _require_mapping(
                root, "usb-peripheral", f"{moniker}:root"
            )
            peripherals.append(
                _parse_peripheral_snapshot(moniker, peripheral_node)
            )
            seen_peripherals.add(moniker)

        if "dwc3" in root and moniker not in seen_dwc3:
            dwc3_node = _require_mapping(root, "dwc3", f"{moniker}:root")
            dwc3_controllers.append(_parse_dwc3_snapshot(moniker, dwc3_node))
            seen_dwc3.add(moniker)

        if "usb-xhci" in root and isinstance(root["usb-xhci"], Mapping):
            xhci_monikers.add(moniker)

    if policy is None:
        raise LookupError(
            f"No Inspect data returned for selector {_USB_POLICY_SELECTOR!r}"
        )
    if not peripherals:
        raise LookupError(
            f"No Inspect data returned for selector "
            f"{_USB_PERIPHERAL_SELECTOR!r}"
        )

    return _UsbInspectSnapshot(
        policy=policy,
        peripherals=tuple(peripherals),
        dwc3_controllers=tuple(dwc3_controllers),
        xhci_monikers=frozenset(xhci_monikers),
    )


def _format_inspect_summary(snapshot: _UsbInspectSnapshot) -> str:
    policy = snapshot.policy
    peripherals = ", ".join(
        f"{p.moniker}(connected={p.connected}, speed={p.speed}, "
        f"state={p.device_state}, funcs={p.active_functions_count})"
        for p in snapshot.peripherals
    )
    dwc3 = ", ".join(
        f"{d.moniker}(state={d.device_state}, run_stop={d.run_stop}, "
        f"link={d.link_connected})"
        for d in snapshot.dwc3_controllers
    )
    return (
        f"policy(role={policy.current_role}, "
        f"usb_state={policy.current_usb_state}, "
        f"transitions=host:{policy.host_role_transitions}/"
        f"device:{policy.device_role_transitions}, "
        f"cable_err={policy.cable_op_error_count}), "
        f"peripherals=[{peripherals}], "
        f"dwc3=[{dwc3}], "
        f"xhci_count={len(snapshot.xhci_monikers)}"
    )


def _assert_zero_inspect_errors(
    snapshot: _UsbInspectSnapshot,
    *,
    phase: str,
) -> None:
    policy = snapshot.policy
    asserts.assert_equal(
        policy.cable_op_error_count,
        0,
        f"[{phase}] Expected core/usb-policy cable_op_error_count=0, got "
        f"{policy.cable_op_error_count}",
    )
    for peripheral in snapshot.peripherals:
        asserts.assert_equal(
            peripheral.unconfigure_all_error_count,
            0,
            f"[{phase}] Expected {peripheral.moniker} "
            f"unconfigure_all_error_count=0, got "
            f"{peripheral.unconfigure_all_error_count}",
        )
        for fn in peripheral.functions:
            asserts.assert_equal(
                fn.unconfigure_error_count,
                0,
                f"[{phase}] Expected {peripheral.moniker} function {fn.name!r} "
                f"unconfigure_error_count=0, got {fn.unconfigure_error_count}",
            )
    for dwc3 in snapshot.dwc3_controllers:
        for counter_name, counter_value in dwc3.error_counters:
            asserts.assert_equal(
                counter_value,
                0,
                f"[{phase}] Expected {dwc3.moniker} suspend_metrics."
                f"{counter_name}=0, got {counter_value}",
            )
        for ep in dwc3.endpoints:
            asserts.assert_equal(
                ep.command_failures,
                0,
                f"[{phase}] Expected {dwc3.moniker} {ep.name} "
                f"command_failures=0, got {ep.command_failures}",
            )


def _assert_healthy_peripheral_inspect(
    snapshot: _UsbInspectSnapshot,
    *,
    phase: str,
    expect_policy_configured: bool,
    expect_dwc3: bool,
    baseline_xhci_monikers: Set[str],
    baseline_peripheral_speeds: Mapping[str, str] | None = None,
    check_error_counters: bool = True,
) -> None:
    if check_error_counters:
        _assert_zero_inspect_errors(snapshot, phase=phase)

    policy = snapshot.policy
    asserts.assert_equal(
        policy.current_role,
        "Device",
        f"[{phase}] Expected core/usb-policy current_role='Device', got "
        f"{policy.current_role!r}",
    )
    if expect_policy_configured:
        asserts.assert_equal(
            policy.current_usb_state,
            "Configured",
            f"[{phase}] Expected core/usb-policy "
            f"current_usb_state='Configured', got {policy.current_usb_state!r}",
        )
    asserts.assert_false(
        policy.cable_disconnected,
        f"[{phase}] Expected core/usb-policy cable_disconnected=False",
    )

    if baseline_peripheral_speeds is not None:
        missing_peripherals = sorted(
            set(baseline_peripheral_speeds)
            - {p.moniker for p in snapshot.peripherals}
        )
        asserts.assert_false(
            bool(missing_peripherals),
            f"[{phase}] Expected baseline usb-peripheral monikers to remain "
            f"present after returning to peripheral mode; missing: "
            f"{missing_peripherals}",
        )

    for peripheral in snapshot.peripherals:
        asserts.assert_true(
            peripheral.connected,
            f"[{phase}] Expected {peripheral.moniker} dci_metrics.connected=True",
        )
        if (
            baseline_peripheral_speeds is not None
            and peripheral.moniker in baseline_peripheral_speeds
        ):
            expected_speed = baseline_peripheral_speeds[peripheral.moniker]
            asserts.assert_equal(
                peripheral.speed,
                expected_speed,
                f"[{phase}] Expected {peripheral.moniker} USB speed "
                f"{expected_speed!r} (matching baseline), got "
                f"{peripheral.speed!r}",
            )
        else:
            asserts.assert_true(
                bool(peripheral.speed) and peripheral.speed != "undefined",
                f"[{phase}] Expected {peripheral.moniker} negotiated USB speed, "
                f"got {peripheral.speed!r}",
            )
        asserts.assert_equal(
            peripheral.dci_state,
            "kHostConnected",
            f"[{phase}] Expected {peripheral.moniker} "
            f"dci_metrics.state='kHostConnected', got {peripheral.dci_state!r}",
        )
        asserts.assert_greater_equal(
            peripheral.set_configuration_count,
            1,
            f"[{phase}] Expected {peripheral.moniker} "
            f"set_configuration_count >= 1, got "
            f"{peripheral.set_configuration_count}",
        )
        asserts.assert_equal(
            peripheral.device_state,
            "kHostConnected",
            f"[{phase}] Expected {peripheral.moniker} "
            f"peripheral_state.device_state='kHostConnected', got "
            f"{peripheral.device_state!r}",
        )
        asserts.assert_false(
            peripheral.unconfiguring_functions,
            f"[{phase}] Expected {peripheral.moniker} "
            "unconfiguring_functions=False",
        )
        asserts.assert_false(
            peripheral.clear_in_progress,
            f"[{phase}] Expected {peripheral.moniker} clear_in_progress=False",
        )
        asserts.assert_false(
            peripheral.enumerating,
            f"[{phase}] Expected {peripheral.moniker} enumerating=False",
        )
        asserts.assert_greater_equal(
            peripheral.active_functions_count,
            1,
            f"[{phase}] Expected {peripheral.moniker} "
            f"active_functions_count >= 1, got "
            f"{peripheral.active_functions_count}",
        )
        for fn in peripheral.functions:
            asserts.assert_false(
                fn.unconfigure_in_flight,
                f"[{phase}] Expected {peripheral.moniker} function {fn.name!r} "
                "unconfigure_in_flight=False",
            )

    if expect_dwc3:
        asserts.assert_true(
            bool(snapshot.dwc3_controllers),
            f"[{phase}] Expected DWC3 Inspect node to remain present after "
            "returning to peripheral mode",
        )

    for dwc3 in snapshot.dwc3_controllers:
        asserts.assert_true(
            dwc3.run_stop,
            f"[{phase}] Expected {dwc3.moniker} DCTL.RUN_STOP=True",
        )
        asserts.assert_true(
            dwc3.power_on,
            f"[{phase}] Expected {dwc3.moniker} power_on=True",
        )
        asserts.assert_true(
            dwc3.link_connected,
            f"[{phase}] Expected {dwc3.moniker} link_connected=True",
        )
        asserts.assert_equal(
            dwc3.device_state,
            "Configured",
            f"[{phase}] Expected {dwc3.moniker} device_state='Configured', "
            f"got {dwc3.device_state!r}",
        )
        endpoints_by_name = {ep.name: ep for ep in dwc3.endpoints}
        for ep0_name in _DWC3_EP0_NAMES:
            asserts.assert_in(
                ep0_name,
                endpoints_by_name,
                f"[{phase}] Missing {ep0_name} in {dwc3.moniker} Inspect",
            )
            ep0 = endpoints_by_name[ep0_name]
            asserts.assert_true(
                ep0.enabled,
                f"[{phase}] Expected {dwc3.moniker} {ep0_name} enabled=True",
            )
        for ep in dwc3.endpoints:
            if not ep.enabled:
                continue
            if ep.name not in _DWC3_EP0_NAMES:
                asserts.assert_false(
                    ep.stalled,
                    f"[{phase}] Expected {dwc3.moniker} {ep.name} "
                    "stalled=False",
                )

    extra_xhci = sorted(snapshot.xhci_monikers - baseline_xhci_monikers)
    asserts.assert_false(
        bool(extra_xhci),
        f"[{phase}] Unexpected usb-xhci driver still bound after returning to "
        f"peripheral mode: {extra_xhci}",
    )


class UsbHostModeTest(fuchsia_base_test.FuchsiaBaseTest):
    """Verifies USB Type-C Host <-> Peripheral role switching.

    Requires a board with a driver serving `RoleService` so `core/usb-policy`
    reports `current_role` and `role_transition_counts`.
    """

    _open_dwell_sec: float = _DEFAULT_OPEN_DWELL_SEC
    _reconnect_timeout_sec: float = _DEFAULT_RECONNECT_TIMEOUT_SEC
    _inspect_settle_timeout_sec: float = _INSPECT_SETTLE_TIMEOUT_SEC
    _inspect_settle_poll_interval_sec: float = _INSPECT_SETTLE_POLL_INTERVAL_SEC
    _usb_link_state: _UsbLinkState = _UsbLinkState.ONLINE

    def _log_usb_diagnostics_best_effort(self) -> None:
        """Logs out-of-band serial USB diagnostics if available."""
        try:
            self.dut.usb.get_diagnostic_info()
        except Exception as err:  # pylint: disable=broad-except
            _LOGGER.warning(
                "Best-effort USB diagnostic collection failed for %s: %s",
                self.dut.device_name,
                err,
            )

    async def _wait_for_settled_post_cycle_snapshot(
        self,
        *,
        phase: str,
        prev_host_transitions: int,
        prev_device_transitions: int,
        expect_policy_configured: bool,
        expect_dwc3: bool,
        baseline_xhci_monikers: Set[str],
        baseline_peripheral_speeds: Mapping[str, str],
    ) -> _UsbInspectSnapshot:
        deadline = Deadline.from_timeout(
            timedelta(seconds=self._inspect_settle_timeout_sec)
        )

        async def _poll_once() -> _UsbInspectSnapshot:
            remaining_sec = deadline.remaining_seconds()
            query_timeout = (
                _INSPECT_QUERY_TIMEOUT_SEC
                if remaining_sec is None
                else min(_INSPECT_QUERY_TIMEOUT_SEC, max(1.0, remaining_sec))
            )
            try:
                snapshot = _snapshot_usb_inspect(
                    self.dut, timeout=query_timeout
                )
            except (
                LookupError,
                honeydew_errors.InspectError,
                ffx_errors.FfxTimeoutError,
            ) as err:
                raise control_flows.RetriableError(
                    f"[{phase}] Expected USB Inspect state after returning to "
                    f"peripheral mode: {err}"
                ) from err

            _LOGGER.debug(
                "[%s] Post-reconnect USB Inspect poll: %s", phase, snapshot
            )
            # Fail immediately on non-zero error counters rather than retrying
            # until the settle deadline expires.
            _assert_zero_inspect_errors(snapshot, phase=phase)

            try:
                asserts.assert_greater_equal(
                    snapshot.policy.host_role_transitions,
                    prev_host_transitions + 1,
                    f"[{phase}] Expected core/usb-policy "
                    "role_transition_counts.host to increment from "
                    f"{prev_host_transitions}, got "
                    f"{snapshot.policy.host_role_transitions}",
                )
                asserts.assert_greater_equal(
                    snapshot.policy.device_role_transitions,
                    prev_device_transitions + 1,
                    f"[{phase}] Expected core/usb-policy "
                    "role_transition_counts.device to increment from "
                    f"{prev_device_transitions}, got "
                    f"{snapshot.policy.device_role_transitions}",
                )
                _assert_healthy_peripheral_inspect(
                    snapshot,
                    phase=phase,
                    expect_policy_configured=expect_policy_configured,
                    expect_dwc3=expect_dwc3,
                    baseline_xhci_monikers=baseline_xhci_monikers,
                    baseline_peripheral_speeds=baseline_peripheral_speeds,
                    check_error_counters=False,
                )
                return snapshot
            except signals.TestFailure as err:
                raise control_flows.RetriableError(str(err)) from err

        try:
            return await control_flows.retry_until_deadline(
                _poll_once,
                deadline=deadline,
                retry_delay=timedelta(
                    seconds=self._inspect_settle_poll_interval_sec
                ),
            )
        except control_flows.RetriableError as err:
            raise signals.TestFailure(str(err)) from err

    async def setup_class(self) -> None:
        self._num_cycles = _parse_int_param(
            self.user_params, "num_cycles", _DEFAULT_NUM_CYCLES, min_value=1
        )
        self._open_dwell_sec = _parse_float_param(
            self.user_params,
            "open_dwell_sec",
            _DEFAULT_OPEN_DWELL_SEC,
            allow_zero=True,
        )
        self._host_dwell_sec = _parse_float_param(
            self.user_params,
            "host_dwell_sec",
            _DEFAULT_HOST_DWELL_SEC,
            allow_zero=False,
        )
        self._reconnect_timeout_sec = _parse_float_param(
            self.user_params,
            "reconnect_timeout_sec",
            _DEFAULT_RECONNECT_TIMEOUT_SEC,
            allow_zero=False,
        )
        skip_if_unsupported = _parse_bool_param(
            self.user_params,
            "skip_if_role_control_unsupported",
            False,
        )

        await super().setup_class()

        if self.dut.usb.power_hub is None:
            raise honeydew_errors.NotSupportedError(
                f"USB power hub is not configured for {self.dut.device_name}."
            )

        # Probe role-switch support with a no-op DEBUG restore before running
        # any destructive cycle. Fail loudly by default so broken lab wiring
        # cannot silently pass green; mixed pools may opt into skipping hubs
        # that report NotSupportedError.
        try:
            self.dut.usb.set_role(usb_power_hub.UsbRole.DEBUG)
        except honeydew_errors.NotSupportedError as err:
            if skip_if_unsupported:
                raise signals.TestAbortClass(
                    f"USB role control is not supported for "
                    f"{self.dut.device_name}: {err}"
                ) from err
            raise

        # Pre-cache lazy PersistentProperty metadata while online so Mobly's
        # post-test summary does not issue FFX queries against an offline DUT.
        _ = self.dut.board
        _ = self.dut.product

    async def setup_test(self) -> None:
        self._usb_link_state = _UsbLinkState.ONLINE
        await super().setup_test()

    async def teardown_test(self) -> None:
        role_restore_err: Exception | None = None
        if (
            self._usb_link_state
            in (
                _UsbLinkState.DISCONNECTED_PENDING_RECONNECT,
                _UsbLinkState.DISCONNECTED_IN_HOST,
            )
            and self.dut.usb.power_hub is not None
        ):
            try:
                if self._usb_link_state is _UsbLinkState.DISCONNECTED_IN_HOST:
                    # Step through OPEN so the DUT turns off host VBUS and
                    # discharges to vSafe0V before DEBUG enables host VBUS.
                    self.dut.usb.set_role(usb_power_hub.UsbRole.OPEN)
                    await asyncio.sleep(
                        max(self._open_dwell_sec, _TEARDOWN_OPEN_DWELL_SEC)
                    )
                    self._usb_link_state = (
                        _UsbLinkState.DISCONNECTED_PENDING_RECONNECT
                    )
            except Exception as err:  # pylint: disable=broad-except
                role_restore_err = err
            finally:
                if role_restore_err is None:
                    try:
                        self.dut.usb.set_role(usb_power_hub.UsbRole.DEBUG)
                    except Exception as err:  # pylint: disable=broad-except
                        role_restore_err = err

        if (
            self._usb_link_state is _UsbLinkState.DISCONNECTED_PENDING_RECONNECT
            and role_restore_err is None
        ):
            try:
                self.dut.usb.after_connect(
                    timeout=max(
                        self._reconnect_timeout_sec,
                        _TEARDOWN_RECONNECT_TIMEOUT_SEC,
                    )
                )
                self._usb_link_state = _UsbLinkState.ONLINE
            except Exception as err:  # pylint: disable=broad-except
                _LOGGER.warning(
                    "Best-effort reconnect after restoring DEBUG role failed "
                    "for %s: %s",
                    self.dut.device_name,
                    err,
                )

        if role_restore_err is not None:
            raise signals.TestAbortClass(
                f"Failed to restore USB role to DEBUG for "
                f"{self.dut.device_name}: {role_restore_err}"
            ) from role_restore_err

        if self._usb_link_state is _UsbLinkState.ONLINE:
            await super().teardown_test()
        else:
            _LOGGER.warning(
                "Skipping base teardown_test for %s while USB link state is %s",
                self.dut.device_name,
                self._usb_link_state.value,
            )

    async def test_host_mode_role_switch(self) -> None:
        """Runs back-to-back Peripheral -> Host -> Peripheral role switches.

        Verifies via `core/usb-policy` Inspect that the Host and Device role
        transitions occurred and that peripheral mode recovers cleanly without
        speed downgrade or lingering `usb-xhci` instances. Confirming `usb-xhci`
        driver bind and host-mode device enumeration while the host USB link is
        offline is out of scope for this test.
        """
        self.dut.health_check()

        baseline = _snapshot_usb_inspect(self.dut)
        _LOGGER.info(
            "Baseline USB Inspect: %s", _format_inspect_summary(baseline)
        )
        _LOGGER.debug("Baseline USB Inspect (full): %s", baseline)
        expect_dwc3 = bool(baseline.dwc3_controllers)
        expect_policy_configured = expect_dwc3 or (
            baseline.policy.current_usb_state == "Configured"
        )
        baseline_xhci_monikers = baseline.xhci_monikers
        baseline_peripheral_speeds = {
            p.moniker: p.speed for p in baseline.peripherals
        }
        _assert_healthy_peripheral_inspect(
            baseline,
            phase="baseline",
            expect_policy_configured=expect_policy_configured,
            expect_dwc3=expect_dwc3,
            baseline_xhci_monikers=baseline_xhci_monikers,
        )

        prev_host_transitions = baseline.policy.host_role_transitions
        prev_device_transitions = baseline.policy.device_role_transitions

        for cycle in range(1, self._num_cycles + 1):
            phase = f"cycle {cycle}/{self._num_cycles}"
            _LOGGER.info("Starting USB host-mode role-switch %s", phase)

            self.dut.usb.before_disconnect()
            self._usb_link_state = _UsbLinkState.DISCONNECTED_PENDING_RECONNECT

            self.dut.usb.set_role(usb_power_hub.UsbRole.OPEN)
            await asyncio.sleep(self._open_dwell_sec)

            self._usb_link_state = _UsbLinkState.DISCONNECTED_IN_HOST
            self.dut.usb.set_role(usb_power_hub.UsbRole.HOST)
            await asyncio.sleep(self._host_dwell_sec)

            self.dut.usb.set_role(usb_power_hub.UsbRole.OPEN)
            await asyncio.sleep(self._open_dwell_sec)
            self._usb_link_state = _UsbLinkState.DISCONNECTED_PENDING_RECONNECT

            self.dut.usb.set_role(usb_power_hub.UsbRole.DEBUG)

            try:
                self.dut.usb.after_connect(timeout=self._reconnect_timeout_sec)
            except usb_errors.UsbError as err:
                self._usb_link_state = (
                    _UsbLinkState.DISCONNECTED_RECONNECT_FAILED
                )
                self._log_usb_diagnostics_best_effort()
                asserts.fail(
                    f"[{phase}] Device {self.dut.device_name} did not "
                    f"reconnect within {self._reconnect_timeout_sec}s after "
                    f"restoring DEBUG role: {err}"
                )
            except BaseException:
                self._usb_link_state = (
                    _UsbLinkState.DISCONNECTED_RECONNECT_FAILED
                )
                raise

            self._usb_link_state = _UsbLinkState.ONLINE

            snapshot = await self._wait_for_settled_post_cycle_snapshot(
                phase=phase,
                prev_host_transitions=prev_host_transitions,
                prev_device_transitions=prev_device_transitions,
                expect_policy_configured=expect_policy_configured,
                expect_dwc3=expect_dwc3,
                baseline_xhci_monikers=baseline_xhci_monikers,
                baseline_peripheral_speeds=baseline_peripheral_speeds,
            )
            _LOGGER.info(
                "[%s] Post-reconnect USB Inspect: %s",
                phase,
                _format_inspect_summary(snapshot),
            )
            prev_host_transitions = snapshot.policy.host_role_transitions
            prev_device_transitions = snapshot.policy.device_role_transitions


if __name__ == "__main__":
    test_runner.main()
