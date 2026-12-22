# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Host unit tests for battery/charger Inspect & Android status verification."""

import types
import typing
import unittest
from unittest import mock

from honeydew import errors as honeydew_errors
from honeydew.auxiliary_devices.usb_power_hub import usb_power_hub
from honeydew.device_classes import android_device
from honeydew.fuchsia_device import fuchsia_device
from honeydew.transports.adb import adb as adb_transport
from honeydew.transports.adb import errors as adb_errors
from mobly import signals
from usb_lib import (
    battery_metrics,
    dmc_virtual_usb_hub,
    linux_virtual_usb_hub,
    usb_reset,
    virtual_usb_hub,
)

_DUMPSYS_USB_POWERED = """Current Battery Service state:
  AC powered: false
  USB powered: true
  Wireless powered: false
  status: 2
  level: 82
"""

_DUMPSYS_AC_POWERED = """Current Battery Service state:
  AC powered: true
  USB powered: false
  Wireless powered: false
  status: 2
  level: 82
"""

_DUMPSYS_WIRELESS_POWERED = """Current Battery Service state:
  AC powered: false
  USB powered: false
  Wireless powered: true
  status: 2
  level: 82
"""

_DUMPSYS_UNPOWERED = """Current Battery Service state:
  AC powered: false
  USB powered: false
  Wireless powered: false
  status: 3
  level: 82
"""


def _inspect_data(
    *,
    moniker: str = "core/battery_manager",
    charge_source: object = "Usb",
    charge_status: object = "Charging",
    connected_count: object = 1,
    disconnected_count: object = 1,
) -> types.SimpleNamespace:
    return types.SimpleNamespace(
        data=[
            types.SimpleNamespace(
                moniker=moniker,
                payload={
                    "root": {
                        "diagnostics": {
                            "state": {
                                "charge_source": charge_source,
                                "charge_status": charge_status,
                                "charge_source_connected_count": connected_count,
                                "charge_source_disconnected_count": disconnected_count,
                            }
                        }
                    }
                },
            )
        ]
    )


def _snapshot(
    *,
    charge_source: str = "Usb",
    charge_status: str = "Charging",
    connected_count: int = 1,
    disconnected_count: int = 1,
) -> battery_metrics.BatteryStatusSnapshot:
    return battery_metrics.BatteryStatusSnapshot(
        charge_source=charge_source,
        charge_status=charge_status,
        charge_source_connected_count=connected_count,
        charge_source_disconnected_count=disconnected_count,
    )


def _make_fuchsia_dut() -> mock.MagicMock:
    return typing.cast(
        mock.MagicMock,
        mock.create_autospec(fuchsia_device.FuchsiaDevice, instance=True),
    )


def _make_android_dut() -> mock.MagicMock:
    dut = typing.cast(
        mock.MagicMock,
        mock.create_autospec(android_device.AndroidDevice, instance=True),
    )
    dut.adb = mock.create_autospec(
        adb_transport.Adb, instance=True, spec_set=True
    )
    return dut


class ParseHelpersTest(unittest.TestCase):
    """Tests `expected_battery_transitions` and `dumpsys battery` parsing."""

    def test_expected_battery_transitions(self) -> None:
        class _PhysicalHub(usb_power_hub.UsbPowerHub):
            def power_off(self, port: int | None = None) -> None:
                pass

            def power_on(self, port: int | None = None) -> None:
                pass

        class _ResetCapablePhysicalHub(_PhysicalHub, usb_reset.UsbResetCapable):
            def reset(self) -> None:
                pass

        class _VirtualHub(_PhysicalHub, virtual_usb_hub.VirtualUsbPowerHub):
            pass

        virtual_hub = _VirtualHub()
        physical_hub = _PhysicalHub()
        reset_physical_hub = _ResetCapablePhysicalHub()

        for hub_cls in (
            linux_virtual_usb_hub.LinuxVirtualUsbAuthorizePowerHub,
            linux_virtual_usb_hub.LinuxVirtualUsbResetPowerHub,
            dmc_virtual_usb_hub.DmcVirtualUsbPowerHub,
            dmc_virtual_usb_hub.DmcVirtualUsbResetPowerHub,
        ):
            self.assertTrue(
                issubclass(hub_cls, virtual_usb_hub.VirtualUsbPowerHub)
            )

        cases = (
            ("virtual_power_cycle", virtual_hub, "power_cycle", 0),
            ("virtual_reset", virtual_hub, "reset", 0),
            ("physical_power_cycle", physical_hub, "power_cycle", 1),
            ("reset_capable_reset", reset_physical_hub, "reset", 0),
            ("reset_capable_power_cycle", reset_physical_hub, "power_cycle", 1),
            ("physical_reset_fallback", physical_hub, "reset", None),
        )
        for label, hub, method, expected in cases:
            with self.subTest(label=label):
                self.assertEqual(
                    battery_metrics.expected_battery_transitions(hub, method),
                    expected,
                )

        for hub in (physical_hub, virtual_hub):
            with self.assertRaises(ValueError):
                battery_metrics.expected_battery_transitions(hub, "invalid")

    def test_parses_powered_sources_and_errors(self) -> None:
        powered_cases = (
            (
                "usb",
                _DUMPSYS_USB_POWERED,
                battery_metrics.AndroidBatteryStatus(
                    ac_powered=False, usb_powered=True, wireless_powered=False
                ),
                True,
            ),
            (
                "ac",
                _DUMPSYS_AC_POWERED,
                battery_metrics.AndroidBatteryStatus(
                    ac_powered=True, usb_powered=False, wireless_powered=False
                ),
                True,
            ),
            (
                "wireless",
                _DUMPSYS_WIRELESS_POWERED,
                battery_metrics.AndroidBatteryStatus(
                    ac_powered=False, usb_powered=False, wireless_powered=True
                ),
                True,
            ),
            (
                "unpowered",
                _DUMPSYS_UNPOWERED,
                battery_metrics.AndroidBatteryStatus(
                    ac_powered=False, usb_powered=False, wireless_powered=False
                ),
                False,
            ),
        )
        for label, output, expected_status, expected_powered in powered_cases:
            with self.subTest(label=label):
                status = battery_metrics._parse_android_dumpsys_battery(output)
                self.assertEqual(status, expected_status)
                self.assertEqual(status.is_powered, expected_powered)

        error_cases = (
            (
                "missing_fields",
                "Can't find service: battery\n",
                "Missing expected fields",
            ),
            (
                "malformed_bool",
                "AC powered: maybe\nUSB powered: false\nWireless powered: false\n",
                "Malformed boolean",
            ),
        )
        for label, output, expected_msg in error_cases:
            with self.subTest(label=label):
                with self.assertRaises(RuntimeError) as ctx:
                    battery_metrics._parse_android_dumpsys_battery(output)
                self.assertIn(expected_msg, str(ctx.exception))


class CollectBatteryStatusMetricsTest(unittest.TestCase):
    """Tests `_collect_battery_status_metrics` and `collect_battery_status_with_retry`."""

    def test_collects_fuchsia_inspect(self) -> None:
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.return_value = _inspect_data(
            charge_source="AcAdapter",
            charge_status="Full",
            connected_count=4,
            disconnected_count=3,
        )

        snap = battery_metrics._collect_battery_status_metrics(dut)

        self.assertEqual(snap.charge_source, "AcAdapter")
        self.assertEqual(snap.charge_status, "Full")
        self.assertEqual(snap.charge_source_connected_count, 4)
        self.assertEqual(snap.charge_source_disconnected_count, 3)
        self.assertTrue(snap.is_connected)
        self.assertIsNone(snap.android_status)

    def test_inspect_validation_errors(self) -> None:
        dut = _make_fuchsia_dut()
        cases = (
            ("missing_moniker", (), "core/battery_manager"),
            (
                "payload_none",
                (
                    types.SimpleNamespace(
                        moniker="core/battery_manager", payload=None
                    ),
                ),
                "root/diagnostics/state",
            ),
            (
                "root_not_mapping",
                (
                    types.SimpleNamespace(
                        moniker="core/battery_manager",
                        payload={"root": "invalid"},
                    ),
                ),
                "root/diagnostics/state",
            ),
            (
                "diagnostics_none",
                (
                    types.SimpleNamespace(
                        moniker="core/battery_manager",
                        payload={"root": {"diagnostics": None}},
                    ),
                ),
                "root/diagnostics/state",
            ),
            (
                "missing_prop",
                (
                    types.SimpleNamespace(
                        moniker="core/battery_manager",
                        payload={
                            "root": {
                                "diagnostics": {
                                    "state": {"charge_source": "Usb"}
                                }
                            }
                        },
                    ),
                ),
                "charge_status",
            ),
            (
                "bool_counter",
                _inspect_data(connected_count=True).data,
                "bool",
            ),
            (
                "string_counter",
                _inspect_data(disconnected_count="1").data,
                "must be int",
            ),
        )
        for label, entries, expected_msg in cases:
            with self.subTest(label=label):
                dut.get_inspect_data.return_value = types.SimpleNamespace(
                    data=entries
                )
                with self.assertRaises(RuntimeError) as ctx:
                    battery_metrics._collect_battery_status_metrics(dut)
                self.assertIn(expected_msg, str(ctx.exception))

    def test_fail_closed_on_unknown_or_empty_charge_source(self) -> None:
        for source in ("None", "Unknown", "", "none", "invalid"):
            with self.subTest(source=source):
                self.assertFalse(_snapshot(charge_source=source).is_connected)

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_collect_with_retry_recovers_from_transient_inspect_error(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 0.2)
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.side_effect = (
            honeydew_errors.HoneydewError("transient inspect timeout"),
            _inspect_data(),
        )

        snap = battery_metrics.collect_battery_status_with_retry(
            dut, timeout_sec=5.0, poll_interval_sec=0.5
        )
        self.assertEqual(snap.charge_source, "Usb")
        self.assertEqual(mock_time.sleep.call_count, 1)

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_collect_with_retry_timeout_exhaustion_reraises(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 0.4, 1.1)
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.side_effect = honeydew_errors.HoneydewError(
            "persistent inspect failure"
        )

        with self.assertRaises(honeydew_errors.HoneydewError):
            battery_metrics.collect_battery_status_with_retry(
                dut, timeout_sec=1.0, poll_interval_sec=0.5
            )
        mock_time.sleep.assert_called_once_with(0.5)

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_collect_with_retry_non_honeydew_error_fails_fast(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.return_value = 0.0
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.side_effect = RuntimeError("bad schema")

        with self.assertRaises(RuntimeError):
            battery_metrics.collect_battery_status_with_retry(
                dut, timeout_sec=5.0, poll_interval_sec=0.5
            )
        mock_time.sleep.assert_not_called()


class AssertBatteryStatusTest(unittest.TestCase):
    """Tests baseline and post-disconnect battery status assertions."""

    def test_baseline_skips_adb_for_non_android_dut(self) -> None:
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.return_value = _inspect_data(charge_source="Usb")

        snap = battery_metrics.assert_battery_connected(
            dut, settle_timeout_sec=0.0
        )
        self.assertEqual(snap.charge_source, "Usb")
        self.assertIsNone(snap.android_status)

    def test_baseline_android_dumpsys_and_skips(self) -> None:
        dut = _make_android_dut()
        dut.get_inspect_data.return_value = _inspect_data()
        dut.adb.run.return_value = _DUMPSYS_USB_POWERED

        snap = battery_metrics.assert_battery_connected(
            dut, settle_timeout_sec=0.0
        )
        self.assertIsNotNone(snap.android_status)
        assert snap.android_status is not None
        self.assertTrue(snap.android_status.usb_powered)
        dut.adb.run.assert_called_once_with(
            ["shell", "dumpsys", "battery"],
            timeout=battery_metrics._ADB_DUMPSYS_TIMEOUT_SEC,
            attempts=1,
        )

        for err_cls in (
            honeydew_errors.NotEnabledError,
            honeydew_errors.NotSupportedError,
        ):
            with self.subTest(error=err_cls.__name__):
                skipped_dut = _make_android_dut()
                skipped_dut.get_inspect_data.return_value = _inspect_data()
                type(skipped_dut).adb = mock.PropertyMock(
                    side_effect=err_cls("adb unavailable")
                )
                skipped_snap = battery_metrics.assert_battery_connected(
                    skipped_dut, settle_timeout_sec=0.0
                )
                self.assertIsNone(skipped_snap.android_status)

    def test_validates_inspect_before_invoking_adb(self) -> None:
        dut = _make_android_dut()
        dut.get_inspect_data.return_value = types.SimpleNamespace(
            data=[
                types.SimpleNamespace(
                    moniker="core/battery_manager",
                    payload={
                        "root": {
                            "diagnostics": {"state": {"charge_source": "Usb"}}
                        }
                    },
                )
            ]
        )

        with self.assertRaises(RuntimeError) as ctx:
            battery_metrics.assert_battery_connected(
                dut, settle_timeout_sec=0.0
            )
        self.assertIn("charge_status", str(ctx.exception))
        dut.adb.run.assert_not_called()

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_slow_inspect_recomputes_remaining_for_adb_timeout(
        self, mock_time: mock.MagicMock
    ) -> None:
        for inspect_end, expected_timeout in ((3.5, 1.5), (4.8, 1.0)):
            with self.subTest(inspect_end=inspect_end):
                mock_time.monotonic.side_effect = (0.0, inspect_end)
                dut = _make_android_dut()
                dut.get_inspect_data.return_value = _inspect_data()
                dut.adb.run.return_value = _DUMPSYS_USB_POWERED

                battery_metrics.assert_battery_connected(
                    dut, settle_timeout_sec=5.0
                )
                dut.adb.run.assert_called_once_with(
                    ["shell", "dumpsys", "battery"],
                    timeout=expected_timeout,
                    attempts=1,
                )

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_baseline_retries_until_connected(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 0.3, 0.8)
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.side_effect = (
            _inspect_data(charge_source="None", charge_status="Discharging"),
            _inspect_data(charge_source="Usb"),
        )

        snap = battery_metrics.assert_battery_connected(
            dut, settle_timeout_sec=5.0, poll_interval_sec=0.5
        )
        self.assertEqual(snap.charge_source, "Usb")
        self.assertEqual(mock_time.sleep.call_count, 1)

    def test_baseline_failures(self) -> None:
        fuchsia_dut = _make_fuchsia_dut()
        fuchsia_dut.get_inspect_data.return_value = _inspect_data(
            charge_source="None", charge_status="Discharging"
        )
        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_connected(
                fuchsia_dut, settle_timeout_sec=0.0
            )
        self.assertIn("expected connected charge_source", str(ctx.exception))

        android_dut = _make_android_dut()
        android_dut.get_inspect_data.return_value = _inspect_data()
        android_dut.adb.run.return_value = _DUMPSYS_UNPOWERED
        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_connected(
                android_dut, settle_timeout_sec=0.0
            )
        self.assertIn(
            "Android `dumpsys battery` reports unpowered", str(ctx.exception)
        )

    def test_transition_outcomes_table(self) -> None:
        dut = _make_fuchsia_dut()
        pass_cases = (
            (
                "physical_power_cycle_1_1",
                _snapshot(connected_count=2, disconnected_count=2),
                _inspect_data(connected_count=3, disconnected_count=3),
                1,
            ),
            (
                "virtual_disconnect_0_0",
                _snapshot(connected_count=1, disconnected_count=1),
                _inspect_data(connected_count=1, disconnected_count=1),
                0,
            ),
            (
                "reset_fallback_none_skips_delta",
                _snapshot(connected_count=1, disconnected_count=1),
                _inspect_data(connected_count=2, disconnected_count=2),
                None,
            ),
        )
        for label, before, after_data, expected in pass_cases:
            with self.subTest(label=label):
                dut.get_inspect_data.return_value = after_data
                after = battery_metrics.assert_battery_status_after_disconnect(
                    dut,
                    before,
                    expected_transitions=expected,
                    phase=label,
                    settle_timeout_sec=0.0,
                )
                self.assertTrue(after.is_connected)

        fail_cases = (
            (
                "double_bounce_2_2",
                _snapshot(connected_count=0, disconnected_count=0),
                _inspect_data(connected_count=2, disconnected_count=2),
                1,
                (
                    "expected charge_source_disconnected_count delta == 1, got 2",
                    "expected charge_source_connected_count delta == 1, got 2",
                ),
            ),
            (
                "asymmetric_disc_1_conn_0",
                _snapshot(connected_count=0, disconnected_count=0),
                _inspect_data(connected_count=0, disconnected_count=1),
                1,
                ("expected charge_source_connected_count delta == 1, got 0",),
            ),
            (
                "asymmetric_disc_0_conn_1",
                _snapshot(connected_count=0, disconnected_count=0),
                _inspect_data(connected_count=1, disconnected_count=0),
                1,
                (
                    "expected charge_source_disconnected_count delta == 1, got 0",
                ),
            ),
            (
                "virtual_spurious_drop_1_1",
                _snapshot(connected_count=1, disconnected_count=1),
                _inspect_data(connected_count=2, disconnected_count=2),
                0,
                (
                    "expected charge_source_disconnected_count delta == 0, got 1",
                ),
            ),
            (
                "single_counter_disc_regression",
                _snapshot(connected_count=5, disconnected_count=5),
                _inspect_data(connected_count=5, disconnected_count=4),
                1,
                ("counters regressed",),
            ),
            (
                "single_counter_conn_regression",
                _snapshot(connected_count=5, disconnected_count=5),
                _inspect_data(connected_count=4, disconnected_count=5),
                1,
                ("counters regressed",),
            ),
            (
                "reset_fallback_none_disconnected",
                _snapshot(connected_count=1, disconnected_count=1),
                _inspect_data(
                    charge_source="None",
                    charge_status="Discharging",
                    connected_count=1,
                    disconnected_count=2,
                ),
                None,
                ("expected connected charge_source",),
            ),
        )
        for label, before, after_data, expected, snippets in fail_cases:
            with self.subTest(label=label):
                dut.get_inspect_data.return_value = after_data
                with self.assertRaises(signals.TestFailure) as ctx:
                    battery_metrics.assert_battery_status_after_disconnect(
                        dut,
                        before,
                        expected_transitions=expected,
                        phase=label,
                        settle_timeout_sec=0.0,
                    )
                for snippet in snippets:
                    self.assertIn(snippet, str(ctx.exception))

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_pre_disconnect_already_disconnected_fails_fast(
        self, mock_time: mock.MagicMock
    ) -> None:
        before = _snapshot(
            charge_source="None",
            charge_status="Discharging",
            connected_count=0,
            disconnected_count=1,
        )
        dut = _make_android_dut()

        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_status_after_disconnect(
                dut,
                before,
                expected_transitions=1,
                phase="iteration 2",
                settle_timeout_sec=10.0,
            )
        self.assertIn(
            "pre-disconnect snapshot was already disconnected",
            str(ctx.exception),
        )
        dut.get_inspect_data.assert_not_called()
        dut.adb.run.assert_not_called()
        mock_time.sleep.assert_not_called()

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_unrecoverable_regression_and_overshoot_stop_early(
        self, mock_time: mock.MagicMock
    ) -> None:
        cases = (
            (
                "regression",
                _snapshot(connected_count=5, disconnected_count=5),
                _inspect_data(connected_count=1, disconnected_count=1),
                1,
                "counters regressed",
            ),
            (
                "symmetric_overshoot_expecting_1",
                _snapshot(connected_count=0, disconnected_count=0),
                _inspect_data(connected_count=2, disconnected_count=2),
                1,
                "delta == 1, got 2",
            ),
            (
                "asymmetric_overshoot_expecting_1",
                _snapshot(connected_count=0, disconnected_count=0),
                _inspect_data(connected_count=0, disconnected_count=2),
                1,
                "delta == 1, got 2",
            ),
            (
                "symmetric_overshoot_expecting_0",
                _snapshot(connected_count=1, disconnected_count=1),
                _inspect_data(connected_count=2, disconnected_count=2),
                0,
                "delta == 0, got 1",
            ),
        )
        for label, before, after_data, expected, expected_msg in cases:
            with self.subTest(label=label):
                mock_time.reset_mock()
                mock_time.monotonic.return_value = 0.0
                dut = _make_android_dut()
                dut.get_inspect_data.return_value = after_data

                with self.assertRaises(signals.TestFailure) as ctx:
                    battery_metrics.assert_battery_status_after_disconnect(
                        dut,
                        before,
                        expected_transitions=expected,
                        phase=label,
                        settle_timeout_sec=5.0,
                    )
                self.assertIn(expected_msg, str(ctx.exception))
                mock_time.sleep.assert_not_called()
                self.assertEqual(dut.get_inspect_data.call_count, 1)
                dut.adb.run.assert_not_called()

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_multi_poll_timeout_exhaustion_when_transitions_not_reached(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 0.4, 1.1)
        before = _snapshot(connected_count=1, disconnected_count=1)
        dut = _make_android_dut()
        dut.get_inspect_data.return_value = _inspect_data(
            connected_count=1, disconnected_count=1
        )

        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_status_after_disconnect(
                dut,
                before,
                expected_transitions=1,
                phase="iteration 3",
                settle_timeout_sec=1.0,
                poll_interval_sec=0.5,
            )
        self.assertIn(
            "expected charge_source_disconnected_count delta == 1, got 0",
            str(ctx.exception),
        )
        self.assertEqual(dut.get_inspect_data.call_count, 2)
        mock_time.sleep.assert_called_once_with(0.5)
        dut.adb.run.assert_not_called()

    def test_android_unpowered_mismatch_fails(self) -> None:
        before = _snapshot(connected_count=0, disconnected_count=0)
        dut = _make_android_dut()
        dut.get_inspect_data.return_value = _inspect_data(
            connected_count=1, disconnected_count=1
        )
        dut.adb.run.return_value = _DUMPSYS_UNPOWERED

        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_status_after_disconnect(
                dut,
                before,
                expected_transitions=1,
                phase="iteration 5",
                settle_timeout_sec=0.0,
            )
        self.assertIn(
            "Android `dumpsys battery` reports unpowered", str(ctx.exception)
        )

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_fuchsia_settles_before_adb_and_retries_transient_adb_errors(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (
            0.0,
            0.2,
            0.7,
            1.2,
            1.2,
            1.7,
            1.7,
            2.2,
            2.2,
            2.7,
        )
        before = _snapshot(connected_count=0, disconnected_count=0)
        dut = _make_android_dut()
        settled_inspect = _inspect_data(connected_count=1, disconnected_count=1)
        dut.get_inspect_data.side_effect = (
            # Poll 1: Fuchsia still disconnected -> must NOT call ADB yet.
            _inspect_data(
                charge_source="None",
                charge_status="Discharging",
                connected_count=0,
                disconnected_count=1,
            ),
            # Poll 2: Fuchsia connected but delta not yet 1 -> must NOT call ADB yet.
            _inspect_data(connected_count=0, disconnected_count=0),
            # Polls 3-6: Fuchsia settled; ADB retries transient errors until powered.
            settled_inspect,
            settled_inspect,
            settled_inspect,
            settled_inspect,
        )
        dut.adb.run.side_effect = (
            honeydew_errors.HoneydewError("adbd still enumerating"),
            "Can't find service: battery\n",
            _DUMPSYS_UNPOWERED,
            _DUMPSYS_USB_POWERED,
        )

        after = battery_metrics.assert_battery_status_after_disconnect(
            dut,
            before,
            expected_transitions=1,
            phase="iteration 6",
            settle_timeout_sec=5.0,
            poll_interval_sec=0.5,
        )
        self.assertEqual(after.charge_source, "Usb")
        self.assertIsNotNone(after.android_status)
        assert after.android_status is not None
        self.assertTrue(after.android_status.usb_powered)
        self.assertEqual(dut.adb.run.call_count, 4)
        self.assertEqual(mock_time.sleep.call_count, 5)

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_persistent_adb_failure_preserves_fuchsia_snapshot_in_failure(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 0.1, 10.5)
        before = _snapshot(connected_count=0, disconnected_count=0)
        dut = _make_android_dut()
        dut.get_inspect_data.return_value = _inspect_data(
            connected_count=1, disconnected_count=1
        )
        dut.adb.run.side_effect = adb_errors.AdbTimeoutError("adb timed out")

        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_status_after_disconnect(
                dut,
                before,
                expected_transitions=1,
                phase="iteration 7",
                settle_timeout_sec=10.0,
            )
        self.assertIn("adb timed out", str(ctx.exception))
        self.assertIn("last_fuchsia=BatteryStatusSnapshot", str(ctx.exception))
        self.assertIn("charge_source='Usb'", str(ctx.exception))

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_non_retriable_adb_errors_raise_immediately(
        self, mock_time: mock.MagicMock
    ) -> None:
        for err in (
            adb_errors.AdbUnauthorizedError("unauthorized"),
            adb_errors.AdbInitializationError("adb init failed"),
        ):
            with self.subTest(error=type(err).__name__):
                mock_time.reset_mock()
                mock_time.monotonic.side_effect = (0.0, 0.0)
                dut = _make_android_dut()
                dut.get_inspect_data.return_value = _inspect_data()
                dut.adb.run.side_effect = err

                with self.assertRaises(type(err)):
                    battery_metrics.assert_battery_connected(
                        dut, settle_timeout_sec=10.0
                    )
                mock_time.sleep.assert_not_called()

    @mock.patch.object(battery_metrics, "time", autospec=True, spec_set=True)
    def test_persistent_inspect_error_fails_cleanly_when_snapshot_is_none(
        self, mock_time: mock.MagicMock
    ) -> None:
        mock_time.monotonic.side_effect = (0.0, 10.5)
        dut = _make_fuchsia_dut()
        dut.get_inspect_data.side_effect = honeydew_errors.HoneydewError(
            "ffx inspect failed"
        )

        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_connected(
                dut, settle_timeout_sec=10.0
            )
        self.assertIn("ffx inspect failed", str(ctx.exception))

    def test_assert_battery_status_unchanged_passes_and_catches_flaps(
        self,
    ) -> None:
        before = _snapshot(connected_count=2, disconnected_count=2)
        same = _snapshot(connected_count=2, disconnected_count=2)
        battery_metrics.assert_battery_status_unchanged(
            before, same, phase="iteration 2 pre-disconnect"
        )

        flapped = _snapshot(connected_count=3, disconnected_count=3)
        with self.assertRaises(signals.TestFailure) as ctx:
            battery_metrics.assert_battery_status_unchanged(
                before, flapped, phase="iteration 2 pre-disconnect"
            )
        self.assertIn(
            "expected charge_source_disconnected_count delta == 0, got 1",
            str(ctx.exception),
        )
        self.assertIn(
            "expected charge_source_connected_count delta == 0, got 1",
            str(ctx.exception),
        )


if __name__ == "__main__":
    unittest.main()
