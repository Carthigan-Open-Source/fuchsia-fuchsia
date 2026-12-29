# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Host unit tests for board-agnostic USB host-mode role-switch E2E test."""

import asyncio
import types
import unittest
from collections.abc import Collection, Mapping
from datetime import datetime, timedelta, timezone
from unittest import mock

import fuchsia_base_test
import test_usb_host_mode
from honeydew import errors as honeydew_errors
from honeydew.affordances.usb import errors as usb_errors
from honeydew.affordances.usb import usb as usb_affordance
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.utils import control_flows
from honeydew.utils import deadline as deadline_mod
from mobly import config_parser, signals

_DEFAULT_PERIPHERAL_MONIKER = "bootstrap/boot-drivers:dev.usb.peripheral"
_DEFAULT_DWC3_MONIKER = "bootstrap/boot-drivers:dev.usb.dwc3"
_DEFAULT_XHCI_MONIKER = "bootstrap/boot-drivers:dev.usb.xhci"


async def _noop_base_hook(
    _self: fuchsia_base_test.FuchsiaBaseTest,
) -> None:
    return None


def _make_policy_entry(
    *,
    current_role: str = "Device",
    current_usb_state: str = "Configured",
    host_transitions: int = 0,
    device_transitions: int = 1,
    cable_disconnected: bool = False,
    cable_op_error_count: int = 0,
) -> types.SimpleNamespace:
    return types.SimpleNamespace(
        moniker="core/usb-policy",
        payload={
            "root": {
                "policy_state": {
                    "current_role": current_role,
                    "current_usb_state": current_usb_state,
                    "role_transition_counts": {
                        "none": 0,
                        "device": device_transitions,
                        "host": host_transitions,
                        "unknown": 0,
                    },
                    "cable_disconnected": cable_disconnected,
                    "cable_op_error_count": cable_op_error_count,
                }
            }
        },
    )


def _make_peripheral_entry(
    *,
    moniker: str = _DEFAULT_PERIPHERAL_MONIKER,
    connected: bool = True,
    speed: str = "high",
    dci_state: str = "kHostConnected",
    set_configuration_count: int = 1,
    device_state: str = "kHostConnected",
    unconfiguring_functions: bool = False,
    clear_in_progress: bool = False,
    enumerating: bool = False,
    unconfigure_all_error_count: int = 0,
    active_functions_count: int = 2,
    functions: Mapping[str, Mapping[str, object]] | None = None,
) -> types.SimpleNamespace:
    if functions is None:
        resolved_functions: Mapping[str, Mapping[str, object]] = {
            "function-000": {
                "unconfigure_in_flight": False,
                "unconfigure_error_count": 0,
            }
        }
    else:
        resolved_functions = functions
    return types.SimpleNamespace(
        moniker=moniker,
        payload={
            "root": {
                "usb-peripheral": {
                    "dci_metrics": {
                        "connected": connected,
                        "speed": speed,
                        "state": dci_state,
                        "set_configuration_count": set_configuration_count,
                    },
                    "peripheral_state": {
                        "device_state": device_state,
                        "unconfiguring_functions": unconfiguring_functions,
                        "clear_in_progress": clear_in_progress,
                        "enumerating": enumerating,
                        "unconfigure_all_error_count": (
                            unconfigure_all_error_count
                        ),
                        "active_functions_count": active_functions_count,
                    },
                    "functions": dict(resolved_functions),
                }
            }
        },
    )


def _make_dwc3_entry(
    *,
    moniker: str = _DEFAULT_DWC3_MONIKER,
    run_stop: bool = True,
    include_dctl: bool = True,
    power_on: bool = True,
    link_connected: bool = True,
    device_state: str = "Configured",
    suspend_overrides: Mapping[str, int] | None = None,
    endpoints: Mapping[str, Mapping[str, object]] | None = None,
) -> types.SimpleNamespace:
    suspend_metrics = {
        "connect_failures": 0,
        "dci_disconnect_stall_count": 0,
        "halt_controller_timeouts": 0,
        "hw_reset_timeouts": 0,
        "cmd_act_timeouts": 0,
        "platform_extension_errors": 0,
        "phy_rpc_errors": 0,
    }
    if suspend_overrides is not None:
        suspend_metrics |= suspend_overrides

    if endpoints is None:
        resolved_endpoints: Mapping[str, Mapping[str, object]] = {
            "endpoint-0x00": {
                "enabled": True,
                "stalled": False,
                "command_failures": 0,
            },
            "endpoint-0x01": {
                "enabled": True,
                "stalled": False,
                "command_failures": 0,
            },
            "endpoint-0x02": {
                "enabled": True,
                "stalled": False,
                "command_failures": 0,
            },
        }
    else:
        resolved_endpoints = endpoints

    dwc3_payload: dict[str, object] = {
        "power_and_connection_state": {
            "power_on": power_on,
            "link_connected": link_connected,
            "device_state": device_state,
        },
        "suspend_metrics": suspend_metrics,
        "endpoints": dict(resolved_endpoints),
    }
    if include_dctl:
        dwc3_payload["DCTL"] = {"RUN_STOP": run_stop}

    return types.SimpleNamespace(
        moniker=moniker,
        payload={"root": {"dwc3": dwc3_payload}},
    )


def _make_xhci_entry(
    moniker: str = _DEFAULT_XHCI_MONIKER,
) -> types.SimpleNamespace:
    return types.SimpleNamespace(
        moniker=moniker,
        payload={
            "root": {
                "usb-xhci": {
                    "hci_version": 0x110,
                    "max_ports": 2,
                }
            }
        },
    )


class _FakeClock:
    """Deterministic UTC clock advanced by mocked sleep_for_duration calls."""

    def __init__(self) -> None:
        self.now_value = datetime(2026, 1, 1, tzinfo=timezone.utc)
        self._start = self.now_value

    def now(self, tz: timezone | None = None) -> datetime:
        del tz
        return self.now_value

    def monotonic(self) -> float:
        return (self.now_value - self._start).total_seconds()

    async def sleep(self, duration: timedelta) -> None:
        self.now_value += duration


def _make_inspect_collection(
    entries: Collection[types.SimpleNamespace],
) -> types.SimpleNamespace:
    return types.SimpleNamespace(data=tuple(entries))


def _create_test_instance(
    user_params: Mapping[str, object] | None = None,
) -> tuple[test_usb_host_mode.UsbHostModeTest, mock.MagicMock]:
    config = config_parser.TestRunConfig()
    config.controller_configs = {}
    config.user_params = dict(user_params) if user_params is not None else {}
    instance = test_usb_host_mode.UsbHostModeTest(config)

    mock_dut = mock.create_autospec(fuchsia_device.FuchsiaDevice, instance=True)
    mock_dut.device_name = "fuchsia-test-device"
    mock_dut.board = "test-board"
    mock_dut.product = "test-product"
    mock_usb = mock.create_autospec(usb_affordance.USB, instance=True)
    mock_usb.power_hub = mock.create_autospec(
        usb_power_hub.UsbPowerHub, instance=True
    )
    mock_dut.usb = mock_usb
    instance.dut = mock_dut
    instance._num_cycles = 2
    instance._open_dwell_sec = 0.0
    instance._host_dwell_sec = 0.1
    instance._reconnect_timeout_sec = 60.0
    instance._inspect_settle_timeout_sec = 0.0
    instance._usb_link_state = test_usb_host_mode._UsbLinkState.ONLINE
    return instance, mock_dut


class UsbHostModeTestUnitTests(unittest.IsolatedAsyncioTestCase):
    """Offline unit tests for UsbHostModeTest."""

    # Verifies setup_class fails loudly with NotSupportedError when power_hub is missing,
    # even when skip_if_role_control_unsupported is enabled.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_fails_when_power_hub_missing(
        self, _mock_super_setup: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance(
            {"skip_if_role_control_unsupported": True}
        )
        mock_dut.usb.power_hub = None

        with self.assertRaisesRegex(
            honeydew_errors.NotSupportedError, "USB power hub is not configured"
        ):
            await test_obj.setup_class()

        mock_dut.usb.set_role.assert_not_called()

    # Verifies setup_class propagates NotSupportedError by default so broken lab wiring
    # cannot silently pass green.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_fails_on_not_supported_by_default(
        self, _mock_super_setup: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        mock_dut.usb.set_role.side_effect = honeydew_errors.NotSupportedError(
            "role switching unsupported"
        )

        with self.assertRaises(honeydew_errors.NotSupportedError):
            await test_obj.setup_class()

        mock_dut.usb.set_role.assert_called_once_with(
            usb_power_hub.UsbRole.DEBUG
        )

    # Verifies setup_class aborts cleanly with TestAbortClass on NotSupportedError
    # when skip_if_role_control_unsupported is explicitly enabled.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_skips_when_opt_in_and_hub_unsupported(
        self, _mock_super_setup: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance(
            {"skip_if_role_control_unsupported": "true"}
        )
        mock_dut.usb.set_role.side_effect = honeydew_errors.NotSupportedError(
            "role switching unsupported"
        )

        with self.assertRaisesRegex(
            signals.TestAbortClass, "USB role control is not supported"
        ):
            await test_obj.setup_class()

        mock_dut.usb.set_role.assert_called_once_with(
            usb_power_hub.UsbRole.DEBUG
        )

    # Verifies setup_class propagates transient UsbError instead of skipping.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_propagates_usb_error(
        self, _mock_super_setup: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance(
            {"skip_if_role_control_unsupported": True}
        )
        mock_dut.usb.set_role.side_effect = usb_errors.UsbError("hub I/O error")

        with self.assertRaises(usb_errors.UsbError):
            await test_obj.setup_class()

    # Verifies setup_class rejects out-of-range, non-finite, and mistyped user_params
    # with ValueError before probing hardware.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_rejects_invalid_user_params(
        self, mock_super_setup: mock.MagicMock
    ) -> None:
        invalid_cases = (
            {"num_cycles": 0},
            {"num_cycles": -1},
            {"num_cycles": True},
            {"num_cycles": 1.5},
            {"num_cycles": "bad"},
            {"open_dwell_sec": -0.1},
            {"open_dwell_sec": float("nan")},
            {"open_dwell_sec": float("inf")},
            {"open_dwell_sec": float("-inf")},
            {"open_dwell_sec": "nan"},
            {"open_dwell_sec": True},
            {"host_dwell_sec": 0},
            {"host_dwell_sec": -1.0},
            {"host_dwell_sec": float("nan")},
            {"host_dwell_sec": float("inf")},
            {"reconnect_timeout_sec": 0},
            {"reconnect_timeout_sec": float("-inf")},
            {"skip_if_role_control_unsupported": "maybe"},
            {"skip_if_role_control_unsupported": 1},
        )
        for params in invalid_cases:
            with self.subTest(params=params):
                mock_super_setup.reset_mock()
                test_obj, mock_dut = _create_test_instance(params)
                with self.assertRaises(ValueError):
                    await test_obj.setup_class()
                mock_super_setup.assert_not_called()
                mock_dut.usb.set_role.assert_not_called()

    # Verifies setup_class accepts valid user_params and probes UsbRole.DEBUG.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "setup_class",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_setup_class_accepts_valid_user_params(
        self, _mock_super_setup: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance(
            {
                "num_cycles": "3",
                "open_dwell_sec": 0,
                "host_dwell_sec": "1.5",
                "reconnect_timeout_sec": 45,
                "skip_if_role_control_unsupported": "false",
            }
        )

        await test_obj.setup_class()

        self.assertEqual(test_obj._num_cycles, 3)
        self.assertEqual(test_obj._open_dwell_sec, 0.0)
        self.assertEqual(test_obj._host_dwell_sec, 1.5)
        self.assertEqual(test_obj._reconnect_timeout_sec, 45.0)
        mock_dut.usb.set_role.assert_called_once_with(
            usb_power_hub.UsbRole.DEBUG
        )

    # Verifies two full role-switch cycles assert role transitions and peripheral/DWC3
    # Inspect health without duplicating health_check after after_connect.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_two_cycles_success_with_dwc3(
        self, mock_asyncio: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._open_dwell_sec = 0.5
        test_obj._host_dwell_sec = 2.0
        mock_dut.get_inspect_data.side_effect = (
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=0, device_transitions=1
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                )
            ),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=1, device_transitions=2
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                )
            ),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=2, device_transitions=3
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                )
            ),
        )

        await test_obj.test_host_mode_role_switch()

        mock_dut.health_check.assert_called_once_with()
        self.assertEqual(mock_dut.usb.before_disconnect.call_count, 2)
        self.assertSequenceEqual(
            mock_dut.usb.set_role.call_args_list,
            (
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.HOST),
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.DEBUG),
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.HOST),
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.DEBUG),
            ),
        )
        self.assertSequenceEqual(
            mock_asyncio.sleep.await_args_list,
            (
                mock.call(0.5),
                mock.call(2.0),
                mock.call(0.5),
                mock.call(0.5),
                mock.call(2.0),
                mock.call(0.5),
            ),
        )
        self.assertSequenceEqual(
            mock_dut.usb.after_connect.call_args_list,
            (mock.call(timeout=60.0), mock.call(timeout=60.0)),
        )
        self.assertEqual(
            test_obj._usb_link_state, test_usb_host_mode._UsbLinkState.ONLINE
        )

    # Verifies boards without a DWC3 controller or policy.Controller still pass
    # while tolerating a pre-existing unrelated usb-xhci host controller.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_single_cycle_success_without_dwc3(
        self, _mock_asyncio: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        static_xhci = "bootstrap/boot-drivers:dev.pci.xhci0"
        mock_dut.get_inspect_data.side_effect = (
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        current_usb_state="NotAttached",
                        host_transitions=0,
                        device_transitions=1,
                    ),
                    _make_peripheral_entry(),
                    _make_xhci_entry(moniker=static_xhci),
                )
            ),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        current_usb_state="NotAttached",
                        host_transitions=1,
                        device_transitions=2,
                    ),
                    _make_peripheral_entry(),
                    _make_xhci_entry(moniker=static_xhci),
                )
            ),
        )

        await test_obj.test_host_mode_role_switch()

        mock_dut.health_check.assert_called_once_with()

    # Verifies baseline fails loudly when dwc3 is present but core/usb-policy
    # failed to bind and reports NotAttached instead of Configured.
    async def test_fails_when_dwc3_present_but_policy_state_not_configured(
        self,
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        mock_dut.get_inspect_data.return_value = _make_inspect_collection(
            (
                _make_policy_entry(
                    current_usb_state="NotAttached",
                    host_transitions=0,
                    device_transitions=1,
                ),
                _make_peripheral_entry(),
                _make_dwc3_entry(),
            )
        )

        with self.assertRaisesRegex(
            signals.TestFailure, "current_usb_state='Configured'"
        ):
            await test_obj.test_host_mode_role_switch()
        mock_dut.usb.set_role.assert_not_called()

    # Verifies post-cycle Inspect failures across policy, peripheral, DWC3, and
    # xHCI checks fail the test with diagnostic messages.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_fails_on_unhealthy_post_cycle_inspect(
        self, _mock_asyncio: mock.MagicMock
    ) -> None:
        base_policy = _make_policy_entry(
            host_transitions=0, device_transitions=1
        )
        post_policy = _make_policy_entry(
            host_transitions=1, device_transitions=2
        )
        alt_peripheral_moniker = "bootstrap/boot-drivers:dev.usb.peripheral.alt"
        cases = (
            (
                "host_role_transition_missing",
                (base_policy, _make_peripheral_entry()),
                (
                    _make_policy_entry(
                        host_transitions=0, device_transitions=2
                    ),
                    _make_peripheral_entry(),
                ),
                "role_transition_counts.host",
            ),
            (
                "policy_current_role_not_device",
                (base_policy, _make_peripheral_entry()),
                (
                    _make_policy_entry(
                        current_role="Unavailable",
                        host_transitions=1,
                        device_transitions=2,
                    ),
                    _make_peripheral_entry(),
                ),
                "current_role='Device'",
            ),
            (
                "dangling_xhci_remains_bound",
                (base_policy, _make_peripheral_entry()),
                (post_policy, _make_peripheral_entry(), _make_xhci_entry()),
                "Unexpected usb-xhci driver still bound",
            ),
            (
                "dwc3_disappears_after_cycle",
                (base_policy, _make_peripheral_entry(), _make_dwc3_entry()),
                (post_policy, _make_peripheral_entry()),
                "Expected DWC3 Inspect node to remain present",
            ),
            (
                "dwc3_user_endpoint_stalled",
                (base_policy, _make_peripheral_entry(), _make_dwc3_entry()),
                (
                    post_policy,
                    _make_peripheral_entry(),
                    _make_dwc3_entry(
                        endpoints={
                            "endpoint-0x00": {
                                "enabled": True,
                                "stalled": False,
                                "command_failures": 0,
                            },
                            "endpoint-0x01": {
                                "enabled": True,
                                "stalled": False,
                                "command_failures": 0,
                            },
                            "endpoint-0x02": {
                                "enabled": True,
                                "stalled": True,
                                "command_failures": 0,
                            },
                        }
                    ),
                ),
                "endpoint-0x02 stalled=False",
            ),
            (
                "disabled_dwc3_endpoint_command_failures",
                (base_policy, _make_peripheral_entry(), _make_dwc3_entry()),
                (
                    post_policy,
                    _make_peripheral_entry(),
                    _make_dwc3_entry(
                        endpoints={
                            "endpoint-0x00": {
                                "enabled": True,
                                "stalled": False,
                                "command_failures": 0,
                            },
                            "endpoint-0x01": {
                                "enabled": True,
                                "stalled": False,
                                "command_failures": 0,
                            },
                            "endpoint-0x02": {
                                "enabled": False,
                                "stalled": False,
                                "command_failures": 1,
                            },
                        }
                    ),
                ),
                "endpoint-0x02 command_failures=0",
            ),
            (
                "usb_peripheral_unconfigure_error",
                (base_policy, _make_peripheral_entry()),
                (
                    post_policy,
                    _make_peripheral_entry(unconfigure_all_error_count=1),
                ),
                "unconfigure_all_error_count=0",
            ),
            (
                "peripheral_speed_downgrade",
                (base_policy, _make_peripheral_entry(speed="high")),
                (post_policy, _make_peripheral_entry(speed="full")),
                "speed.*'high'.*got 'full'",
            ),
            (
                "missing_baseline_peripheral_moniker",
                (
                    base_policy,
                    _make_peripheral_entry(moniker=_DEFAULT_PERIPHERAL_MONIKER),
                    _make_peripheral_entry(moniker=alt_peripheral_moniker),
                ),
                (
                    post_policy,
                    _make_peripheral_entry(moniker=_DEFAULT_PERIPHERAL_MONIKER),
                ),
                "Expected baseline usb-peripheral monikers to remain present",
            ),
            (
                "rebound_baseline_peripheral_moniker",
                (
                    base_policy,
                    _make_peripheral_entry(
                        moniker=_DEFAULT_PERIPHERAL_MONIKER, speed="high"
                    ),
                ),
                (
                    post_policy,
                    _make_peripheral_entry(
                        moniker=alt_peripheral_moniker, speed="full"
                    ),
                ),
                "Expected baseline usb-peripheral monikers to remain present",
            ),
        )
        for label, baseline_entries, post_entries, expected_regex in cases:
            with self.subTest(case=label):
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                mock_dut.get_inspect_data.side_effect = (
                    _make_inspect_collection(baseline_entries),
                    _make_inspect_collection(post_entries),
                )

                with self.assertRaisesRegex(
                    signals.TestFailure, expected_regex
                ):
                    await test_obj.test_host_mode_role_switch()

    # Verifies test tolerates host_role_transitions incrementing by more than 1
    # (for example, due to Type-C CC bounce during OPEN/HOST transitions).
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_allows_multiple_host_role_transitions_from_cc_bounce(
        self, _mock_asyncio: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        mock_dut.get_inspect_data.side_effect = (
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=0, device_transitions=1
                    ),
                    _make_peripheral_entry(),
                )
            ),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=2, device_transitions=3
                    ),
                    _make_peripheral_entry(),
                )
            ),
        )

        await test_obj.test_host_mode_role_switch()

    # Verifies test fails on any non-zero DWC3 suspend_metrics error counter.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_fails_on_nonzero_dwc3_error_counters(
        self, _mock_asyncio: mock.MagicMock
    ) -> None:
        for counter in test_usb_host_mode._DWC3_ZERO_ERROR_COUNTERS:
            with self.subTest(counter=counter):
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                mock_dut.get_inspect_data.side_effect = (
                    _make_inspect_collection(
                        (
                            _make_policy_entry(
                                host_transitions=0, device_transitions=1
                            ),
                            _make_peripheral_entry(),
                            _make_dwc3_entry(),
                        )
                    ),
                    _make_inspect_collection(
                        (
                            _make_policy_entry(
                                host_transitions=1, device_transitions=2
                            ),
                            _make_peripheral_entry(),
                            _make_dwc3_entry(suspend_overrides={counter: 1}),
                        )
                    ),
                )

                with self.assertRaisesRegex(
                    signals.TestFailure, f"suspend_metrics.{counter}=0"
                ):
                    await test_obj.test_host_mode_role_switch()

    # Verifies missing core/usb-policy or usb-peripheral Inspect at baseline raises
    # LookupError.
    async def test_missing_required_inspect_raises_lookup_error(self) -> None:
        missing_cases = (
            ("missing_policy", (_make_peripheral_entry(),)),
            ("missing_peripheral", (_make_policy_entry(),)),
        )
        for label, entries in missing_cases:
            with self.subTest(case=label):
                test_obj, mock_dut = _create_test_instance()
                mock_dut.get_inspect_data.return_value = (
                    _make_inspect_collection(entries)
                )
                with self.assertRaises(LookupError):
                    await test_obj.test_host_mode_role_switch()

    # Verifies missing core/usb-policy or usb-peripheral Inspect after a cycle
    # reports TestFailure rather than propagating LookupError as a test error.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_post_cycle_missing_required_inspect_fails_test(
        self, _mock_asyncio: mock.MagicMock
    ) -> None:
        missing_cases = (
            ("missing_policy", (_make_peripheral_entry(),)),
            ("missing_peripheral", (_make_policy_entry(),)),
        )
        for label, post_entries in missing_cases:
            with self.subTest(case=label):
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                mock_dut.get_inspect_data.side_effect = (
                    _make_inspect_collection(
                        (
                            _make_policy_entry(
                                host_transitions=0, device_transitions=1
                            ),
                            _make_peripheral_entry(),
                        )
                    ),
                    _make_inspect_collection(post_entries),
                )
                with self.assertRaisesRegex(
                    signals.TestFailure, "Expected USB Inspect state"
                ):
                    await test_obj.test_host_mode_role_switch()

    # Verifies reconnect failure after set_role(DEBUG) logs best-effort USB
    # diagnostics, records DISCONNECTED_RECONNECT_FAILED, and skips both another
    # 60s after_connect wait and base teardown_test recovery while offline.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_after_connect_failure_clears_teardown_reconnect_flag(
        self,
        mock_super_teardown: mock.MagicMock,
        _mock_asyncio: mock.MagicMock,
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        mock_dut.get_inspect_data.return_value = _make_inspect_collection(
            (
                _make_policy_entry(host_transitions=0, device_transitions=1),
                _make_peripheral_entry(),
            )
        )
        mock_dut.usb.after_connect.side_effect = usb_errors.UsbError(
            "timed out waiting for RCS"
        )
        mock_dut.usb.get_diagnostic_info.side_effect = (
            honeydew_errors.NotSupportedError("serial not configured")
        )

        with self.assertRaisesRegex(
            signals.TestFailure, "did not reconnect within"
        ):
            await test_obj.test_host_mode_role_switch()

        self.assertEqual(
            test_obj._usb_link_state,
            test_usb_host_mode._UsbLinkState.DISCONNECTED_RECONNECT_FAILED,
        )
        mock_dut.usb.get_diagnostic_info.assert_called_once_with()
        mock_dut.usb.set_role.reset_mock()
        mock_dut.usb.after_connect.reset_mock()

        await test_obj.teardown_test()

        mock_dut.usb.set_role.assert_not_called()
        mock_dut.usb.after_connect.assert_not_called()
        mock_super_teardown.assert_not_called()

    # Verifies non-UsbError failures and cancellations during after_connect
    # record DISCONNECTED_RECONNECT_FAILED so teardown skips repeating a 60s wait
    # and skips base teardown_test while offline.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_after_connect_cancellation_marks_reconnect_failed(
        self,
        mock_super_teardown: mock.MagicMock,
        _mock_asyncio: mock.MagicMock,
    ) -> None:
        for exc_cls in (asyncio.CancelledError, RuntimeError):
            with self.subTest(exc_cls=exc_cls.__name__):
                mock_super_teardown.reset_mock()
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                mock_dut.get_inspect_data.return_value = (
                    _make_inspect_collection(
                        (
                            _make_policy_entry(
                                host_transitions=0, device_transitions=1
                            ),
                            _make_peripheral_entry(),
                        )
                    )
                )
                mock_dut.usb.after_connect.side_effect = exc_cls("interrupted")

                with self.assertRaises(exc_cls):
                    await test_obj.test_host_mode_role_switch()

                self.assertEqual(
                    test_obj._usb_link_state,
                    test_usb_host_mode._UsbLinkState.DISCONNECTED_RECONNECT_FAILED,
                )
                mock_dut.usb.set_role.reset_mock()
                mock_dut.usb.after_connect.reset_mock()

                await test_obj.teardown_test()

                mock_dut.usb.set_role.assert_not_called()
                mock_dut.usb.after_connect.assert_not_called()
                mock_super_teardown.assert_not_called()

    # Verifies post-cycle Inspect polling retries transient InspectError, missing
    # DCTL, and settling policy state using a deterministic deadline clock.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_post_cycle_polls_until_policy_state_settles(
        self,
        _mock_asyncio: mock.MagicMock,
    ) -> None:
        clock = _FakeClock()
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        test_obj._inspect_settle_timeout_sec = 5.0
        test_obj._inspect_settle_poll_interval_sec = 0.5
        mock_dut.get_inspect_data.side_effect = (
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        host_transitions=0, device_transitions=1
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                )
            ),
            honeydew_errors.InspectError("transient ffx inspect error"),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        current_role="Host",
                        current_usb_state="NotAttached",
                        host_transitions=1,
                        device_transitions=1,
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(include_dctl=False),
                )
            ),
            _make_inspect_collection(
                (
                    _make_policy_entry(
                        current_role="Device",
                        current_usb_state="Configured",
                        host_transitions=1,
                        device_transitions=2,
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                )
            ),
        )

        with (
            mock.patch.object(
                deadline_mod, "datetime", wraps=datetime
            ) as mock_dt,
            mock.patch.object(deadline_mod, "time") as mock_time,
            mock.patch.object(
                control_flows,
                "sleep_for_duration",
                autospec=True,
                side_effect=clock.sleep,
            ) as mock_sleep_for_duration,
        ):
            mock_dt.now.side_effect = clock.now
            mock_time.monotonic.side_effect = clock.monotonic
            await test_obj.test_host_mode_role_switch()

        self.assertEqual(mock_dut.get_inspect_data.call_count, 4)
        self.assertEqual(mock_sleep_for_duration.await_count, 2)
        for call in mock_dut.get_inspect_data.call_args_list:
            timeout = call.kwargs.get("timeout")
            self.assertIsNotNone(timeout)
            self.assertGreater(timeout, 0.0)
            self.assertLessEqual(timeout, 10.0)

    # Verifies post-cycle Inspect polling converts persistent missing DCTL,
    # InspectError, and FfxTimeoutError into TestFailure once the deadline expires.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_post_cycle_exhausts_settle_deadline_and_fails(
        self,
        _mock_asyncio: mock.MagicMock,
    ) -> None:
        cases = (
            (
                "missing_dctl",
                _make_inspect_collection(
                    (
                        _make_policy_entry(
                            host_transitions=1, device_transitions=2
                        ),
                        _make_peripheral_entry(),
                        _make_dwc3_entry(include_dctl=False),
                    )
                ),
                r"DCTL\.RUN_STOP=True",
            ),
            (
                "inspect_error",
                honeydew_errors.InspectError("ffx inspect failed"),
                "Expected USB Inspect state",
            ),
            (
                "ffx_timeout",
                ffx_errors.FfxTimeoutError("ffx inspect timed out"),
                "Expected USB Inspect state",
            ),
        )
        for label, post_result, expected_regex in cases:
            with self.subTest(case=label):
                clock = _FakeClock()
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                test_obj._inspect_settle_timeout_sec = 1.5
                test_obj._inspect_settle_poll_interval_sec = 0.5
                baseline_collection = _make_inspect_collection(
                    (
                        _make_policy_entry(
                            host_transitions=0, device_transitions=1
                        ),
                        _make_peripheral_entry(),
                        _make_dwc3_entry(),
                    )
                )
                call_idx = 0

                def _side_effect(
                    *_args: object, **_kwargs: object
                ) -> types.SimpleNamespace:
                    nonlocal call_idx
                    call_idx += 1
                    if call_idx == 1:
                        return baseline_collection
                    if isinstance(post_result, Exception):
                        raise post_result
                    return post_result

                mock_dut.get_inspect_data.side_effect = _side_effect

                with (
                    mock.patch.object(
                        deadline_mod, "datetime", wraps=datetime
                    ) as mock_dt,
                    mock.patch.object(deadline_mod, "time") as mock_time,
                    mock.patch.object(
                        control_flows,
                        "sleep_for_duration",
                        autospec=True,
                        side_effect=clock.sleep,
                    ) as mock_sleep_for_duration,
                ):
                    mock_dt.now.side_effect = clock.now
                    mock_time.monotonic.side_effect = clock.monotonic
                    with self.assertRaisesRegex(
                        signals.TestFailure, expected_regex
                    ):
                        await test_obj.test_host_mode_role_switch()

                # Baseline + 3 post-cycle polls (at t=0.0, 0.5, 1.0 -> deadline due before next 0.5s sleep).
                self.assertEqual(mock_dut.get_inspect_data.call_count, 4)
                self.assertEqual(mock_sleep_for_duration.await_count, 2)

    # Verifies post-cycle Inspect polling fails immediately on non-zero error
    # counters without retrying until the settle deadline expires.
    @mock.patch.object(
        control_flows, "sleep_for_duration", autospec=True, spec_set=True
    )
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    async def test_post_cycle_fails_immediately_on_nonzero_error_counters(
        self,
        _mock_asyncio: mock.MagicMock,
        mock_sleep_for_duration: mock.MagicMock,
    ) -> None:
        error_cases = (
            (
                "cable_op_error_count",
                (
                    _make_policy_entry(
                        current_role="Host",
                        host_transitions=1,
                        device_transitions=1,
                        cable_op_error_count=1,
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(),
                ),
            ),
            (
                "connect_failures",
                (
                    _make_policy_entry(
                        current_role="Host",
                        host_transitions=1,
                        device_transitions=1,
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(suspend_overrides={"connect_failures": 1}),
                ),
            ),
            (
                "connect_failures",
                (
                    _make_policy_entry(
                        current_role="Host",
                        host_transitions=1,
                        device_transitions=1,
                    ),
                    _make_peripheral_entry(),
                    _make_dwc3_entry(
                        include_dctl=False,
                        power_on=False,
                        link_connected=False,
                        suspend_overrides={"connect_failures": 1},
                    ),
                ),
            ),
        )
        for counter_name, post_entries in error_cases:
            with self.subTest(counter=counter_name):
                mock_sleep_for_duration.reset_mock()
                test_obj, mock_dut = _create_test_instance()
                test_obj._num_cycles = 1
                test_obj._inspect_settle_timeout_sec = 5.0
                test_obj._inspect_settle_poll_interval_sec = 0.5
                mock_dut.get_inspect_data.side_effect = (
                    _make_inspect_collection(
                        (
                            _make_policy_entry(
                                host_transitions=0, device_transitions=1
                            ),
                            _make_peripheral_entry(),
                            _make_dwc3_entry(),
                        )
                    ),
                    _make_inspect_collection(post_entries),
                )

                with self.assertRaisesRegex(signals.TestFailure, counter_name):
                    await test_obj.test_host_mode_role_switch()

                self.assertEqual(mock_dut.get_inspect_data.call_count, 2)
                mock_sleep_for_duration.assert_not_called()

    # Verifies teardown skips redundant hub role-restore RPCs after an
    # after_connect() timeout so a transient dmc error cannot escalate the
    # original TestFailure into TestAbortClass.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_skips_role_restore_after_connect_timeout(
        self,
        mock_super_teardown: mock.MagicMock,
        _mock_asyncio: mock.MagicMock,
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        mock_dut.get_inspect_data.return_value = _make_inspect_collection(
            (
                _make_policy_entry(host_transitions=0, device_transitions=1),
                _make_peripheral_entry(),
            )
        )
        mock_dut.usb.after_connect.side_effect = usb_errors.UsbError(
            "timed out waiting for RCS"
        )

        with self.assertRaisesRegex(
            signals.TestFailure, "did not reconnect within"
        ):
            await test_obj.test_host_mode_role_switch()

        mock_dut.usb.set_role.reset_mock()
        mock_dut.usb.after_connect.reset_mock()
        mock_dut.usb.set_role.side_effect = usb_errors.UsbError("hub error")

        await test_obj.teardown_test()

        mock_dut.usb.set_role.assert_not_called()
        mock_dut.usb.after_connect.assert_not_called()
        mock_super_teardown.assert_not_called()

    # Verifies teardown skips hub role-restore RPCs when already online so a
    # transient dmc glitch cannot abort a passing test.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_skips_role_restore_when_online(
        self, mock_super_teardown: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._usb_link_state = test_usb_host_mode._UsbLinkState.ONLINE

        await test_obj.teardown_test()

        mock_dut.usb.set_role.assert_not_called()
        mock_dut.usb.after_connect.assert_not_called()
        mock_super_teardown.assert_called_once_with(test_obj)

    # Verifies teardown skips super().teardown_test() and aborts when restoring DEBUG
    # fails while USB is still disconnected so recovery cannot hang on wait_for_online.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_skips_base_teardown_when_restore_fails_offline(
        self, mock_super_teardown: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._usb_link_state = (
            test_usb_host_mode._UsbLinkState.DISCONNECTED_PENDING_RECONNECT
        )
        mock_dut.usb.set_role.side_effect = usb_errors.UsbError("hub error")

        with self.assertRaisesRegex(
            signals.TestAbortClass, "Failed to restore USB role to DEBUG"
        ):
            await test_obj.teardown_test()

        mock_dut.usb.set_role.assert_called_once_with(
            usb_power_hub.UsbRole.DEBUG
        )
        mock_dut.usb.after_connect.assert_not_called()
        mock_super_teardown.assert_not_called()

    # Verifies teardown skips super().teardown_test() when best-effort
    # after_connect fails so base recovery does not reboot/hang an offline DUT.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_skips_base_teardown_when_reconnect_fails(
        self, mock_super_teardown: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._usb_link_state = (
            test_usb_host_mode._UsbLinkState.DISCONNECTED_PENDING_RECONNECT
        )
        mock_dut.usb.after_connect.side_effect = usb_errors.UsbError(
            "reconnect timed out"
        )

        await test_obj.teardown_test()

        mock_dut.usb.set_role.assert_called_once_with(
            usb_power_hub.UsbRole.DEBUG
        )
        mock_dut.usb.after_connect.assert_called_once_with(timeout=60.0)
        mock_super_teardown.assert_not_called()

    # Verifies a real mid-cycle cancellation during HOST dwell drives teardown_test
    # through OPEN discharge before restoring DEBUG without manual state injection.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_mid_cycle_host_cancellation_drives_teardown_open_discharge(
        self,
        mock_super_teardown: mock.MagicMock,
        mock_asyncio: mock.MagicMock,
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._num_cycles = 1
        test_obj._open_dwell_sec = 0.2
        test_obj._host_dwell_sec = 2.0
        mock_dut.get_inspect_data.return_value = _make_inspect_collection(
            (
                _make_policy_entry(host_transitions=0, device_transitions=1),
                _make_peripheral_entry(),
            )
        )
        # First sleep is OPEN dwell (succeeds); second is HOST dwell (cancelled);
        # third is teardown OPEN discharge dwell (succeeds).
        mock_asyncio.sleep.side_effect = (
            None,
            asyncio.CancelledError("cancelled in HOST"),
            None,
        )

        with self.assertRaises(asyncio.CancelledError):
            await test_obj.test_host_mode_role_switch()

        self.assertEqual(
            test_obj._usb_link_state,
            test_usb_host_mode._UsbLinkState.DISCONNECTED_IN_HOST,
        )
        mock_dut.usb.set_role.reset_mock()
        mock_asyncio.sleep.reset_mock()
        mock_asyncio.sleep.side_effect = None

        await test_obj.teardown_test()

        self.assertSequenceEqual(
            mock_dut.usb.set_role.call_args_list,
            (
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.DEBUG),
            ),
        )
        mock_asyncio.sleep.assert_awaited_once_with(1.0)
        mock_dut.usb.after_connect.assert_called_once_with(timeout=60.0)
        self.assertEqual(
            test_obj._usb_link_state, test_usb_host_mode._UsbLinkState.ONLINE
        )
        mock_super_teardown.assert_called_once_with(test_obj)

    # Verifies teardown still restores DEBUG when cancelled during the OPEN
    # discharge sleep so the power hub is not left stranded in OPEN.
    @mock.patch.object(
        test_usb_host_mode, "asyncio", autospec=True, spec_set=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_restores_debug_on_open_discharge_cancellation(
        self,
        mock_super_teardown: mock.MagicMock,
        mock_asyncio: mock.MagicMock,
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._open_dwell_sec = 0.2
        test_obj._usb_link_state = (
            test_usb_host_mode._UsbLinkState.DISCONNECTED_IN_HOST
        )
        mock_asyncio.sleep.side_effect = asyncio.CancelledError(
            "cancelled during teardown OPEN dwell"
        )

        with self.assertRaises(asyncio.CancelledError):
            await test_obj.teardown_test()

        self.assertSequenceEqual(
            mock_dut.usb.set_role.call_args_list,
            (
                mock.call(usb_power_hub.UsbRole.OPEN),
                mock.call(usb_power_hub.UsbRole.DEBUG),
            ),
        )
        mock_asyncio.sleep.assert_awaited_once_with(1.0)
        mock_dut.usb.after_connect.assert_not_called()
        mock_super_teardown.assert_not_called()

    # Verifies teardown honors configured reconnect_timeout_sec values above 60s.
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest,
        "teardown_test",
        autospec=True,
        side_effect=_noop_base_hook,
    )
    async def test_teardown_honors_custom_reconnect_timeout_above_default(
        self, mock_super_teardown: mock.MagicMock
    ) -> None:
        test_obj, mock_dut = _create_test_instance()
        test_obj._reconnect_timeout_sec = 120.0
        test_obj._usb_link_state = (
            test_usb_host_mode._UsbLinkState.DISCONNECTED_PENDING_RECONNECT
        )

        await test_obj.teardown_test()

        self.assertEqual(
            test_obj._usb_link_state, test_usb_host_mode._UsbLinkState.ONLINE
        )
        mock_dut.usb.after_connect.assert_called_once_with(timeout=120.0)
        mock_super_teardown.assert_called_once_with(test_obj)


if __name__ == "__main__":
    unittest.main()
