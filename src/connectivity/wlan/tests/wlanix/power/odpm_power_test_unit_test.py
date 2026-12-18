# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for ODPM power test helpers."""

import unittest
from unittest import mock

import odpm_power_test
import openwrt_access_point
from honeydew.typing import custom_types
from mobly import signals
from openwrt_access_point.lib import access_point_config
from wlan_test_utils import odpm_utils


def _make_station_status(
    *,
    rx_bytes: int = 1000,
    rx_packets: int = 10,
    tx_bytes: int = 1000,
    tx_packets: int = 10,
    connected_time_sec: int | None = 20,
    include_counters: bool = True,
) -> openwrt_access_point.StationStatus:
    counters = (
        openwrt_access_point.StationTrafficCounters(
            rx_bytes=rx_bytes,
            rx_packets=rx_packets,
            tx_bytes=tx_bytes,
            tx_packets=tx_packets,
        )
        if include_counters
        else None
    )
    return openwrt_access_point.StationStatus(
        auth=True,
        assoc=True,
        authorized=True,
        traffic_counters=counters,
        connected_time_sec=connected_time_sec,
    )


_DEFAULT_DUT_MAC = custom_types.MacAddress("aa:bb:cc:dd:ee:ff")


def _make_low_traffic_test_instance(
    *,
    openwrt_ap: openwrt_access_point.OpenWrtAP | None,
    dut_mac: custom_types.MacAddress | None = _DEFAULT_DUT_MAC,
    tracing_active: bool = True,
) -> tuple[odpm_power_test.OdpmPowerTest, mock.AsyncMock]:
    test = odpm_power_test.OdpmPowerTest.__new__(odpm_power_test.OdpmPowerTest)
    test.openwrt_ap = openwrt_ap
    test._dut_mac = dut_mac
    dut = mock.MagicMock()
    dut.tracing.is_active.return_value = tracing_active
    stop_mock = mock.AsyncMock()
    dut.tracing.stop = stop_mock
    test.dut = dut
    return test, stop_mock


class LowApTrafficAssertTest(unittest.TestCase):
    """Tests for `_assert_low_ap_traffic`."""

    def test_within_limits_passes(self) -> None:
        before = _make_station_status(connected_time_sec=15)
        after = _make_station_status(
            rx_bytes=2000,
            rx_packets=15,
            tx_bytes=2000,
            tx_packets=15,
            connected_time_sec=25,
        )
        odpm_power_test._assert_low_ap_traffic(before, after)

    def test_exact_limits_pass(self) -> None:
        before = _make_station_status(connected_time_sec=15)
        after = _make_station_status(
            rx_bytes=1000 + odpm_power_test._LOW_TRAFFIC_MAX_BYTES,
            rx_packets=10 + odpm_power_test._LOW_TRAFFIC_MAX_PACKETS,
            connected_time_sec=25,
        )
        odpm_power_test._assert_low_ap_traffic(before, after)

    def test_bytes_exceeding_budget_fails(self) -> None:
        before = _make_station_status()
        after = _make_station_status(
            rx_bytes=1000 + odpm_power_test._LOW_TRAFFIC_MAX_BYTES + 1,
            connected_time_sec=30,
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "Unexpected WLAN traffic"
        ):
            odpm_power_test._assert_low_ap_traffic(before, after)

    def test_packets_exceeding_budget_fails(self) -> None:
        before = _make_station_status()
        after = _make_station_status(
            tx_packets=10 + odpm_power_test._LOW_TRAFFIC_MAX_PACKETS + 1,
            connected_time_sec=30,
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "Unexpected WLAN packet count"
        ):
            odpm_power_test._assert_low_ap_traffic(before, after)

    def test_missing_before_counters_fails(self) -> None:
        before = _make_station_status(include_counters=False)
        after = _make_station_status()
        with self.assertRaisesRegex(signals.TestFailure, r"\(before\)"):
            odpm_power_test._assert_low_ap_traffic(before, after)

    def test_missing_after_counters_fails(self) -> None:
        before = _make_station_status()
        after = _make_station_status(include_counters=False)
        with self.assertRaisesRegex(signals.TestFailure, r"\(after\)"):
            odpm_power_test._assert_low_ap_traffic(before, after)

    def test_negative_counter_delta_fails(self) -> None:
        before = _make_station_status(rx_bytes=5000, connected_time_sec=20)
        after = _make_station_status(rx_bytes=100, connected_time_sec=30)
        with self.assertRaisesRegex(signals.TestFailure, "counters decreased"):
            odpm_power_test._assert_low_ap_traffic(before, after)

    def test_connected_time_regression_fails(self) -> None:
        before = _make_station_status(connected_time_sec=60)
        after = _make_station_status(
            rx_bytes=1200,
            rx_packets=12,
            tx_bytes=1200,
            tx_packets=12,
            connected_time_sec=5,
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "connected_time_sec decreased"
        ):
            odpm_power_test._assert_low_ap_traffic(before, after)


class LowApTrafficCheckTest(unittest.IsolatedAsyncioTestCase):
    """Tests for `OdpmPowerTest` low AP traffic check helpers."""

    async def test_begin_requires_openwrt_ap(self) -> None:
        test, _ = _make_low_traffic_test_instance(openwrt_ap=None)
        with self.assertRaisesRegex(signals.TestError, "OpenWrt AP"):
            await test._begin_low_ap_traffic_check()

    async def test_begin_requires_dut_mac(self) -> None:
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        test, _ = _make_low_traffic_test_instance(openwrt_ap=ap, dut_mac=None)
        with self.assertRaisesRegex(signals.TestFailure, "MAC address"):
            await test._begin_low_ap_traffic_check()

    async def test_begin_fails_fast_when_before_counters_missing(self) -> None:
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        ap.get_sta_status.return_value = _make_station_status(
            include_counters=False
        )
        test, _ = _make_low_traffic_test_instance(openwrt_ap=ap)

        with self.assertRaisesRegex(signals.TestFailure, r"\(before\)"):
            await test._begin_low_ap_traffic_check()

    async def test_end_skips_tracing_stop_when_inactive(self) -> None:
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        before_sta = _make_station_status(rx_bytes=1000, connected_time_sec=10)
        ap.get_sta_status.return_value = _make_station_status(
            rx_bytes=1200, connected_time_sec=20
        )
        test, stop_mock = _make_low_traffic_test_instance(
            openwrt_ap=ap, tracing_active=False
        )

        await test._end_low_ap_traffic_check(before_sta)

        stop_mock.assert_not_awaited()

    async def test_end_stops_tracing_before_sampling_after_counters(
        self,
    ) -> None:
        events: list[str] = []
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        before_sta = _make_station_status(rx_bytes=1000, connected_time_sec=10)

        def _get_sta_status(
            mac: custom_types.MacAddress,
            band: access_point_config.Band,
        ) -> openwrt_access_point.StationStatus:
            events.append("get_sta_status")
            return _make_station_status(rx_bytes=1500, connected_time_sec=20)

        ap.get_sta_status.side_effect = _get_sta_status
        test, stop_mock = _make_low_traffic_test_instance(openwrt_ap=ap)

        async def _stop_tracing() -> None:
            events.append("tracing.stop")

        stop_mock.side_effect = _stop_tracing

        await test._end_low_ap_traffic_check(before_sta)

        self.assertSequenceEqual(events, ("tracing.stop", "get_sta_status"))

    @mock.patch.object(
        odpm_utils, "stop_trace_and_save_metrics", new_callable=mock.AsyncMock
    )
    @mock.patch.object(odpm_utils, "start_trace", new_callable=mock.AsyncMock)
    async def test_measure_idle_power_skips_check_when_disabled(
        self,
        start_trace_mock: mock.AsyncMock,
        stop_and_save_mock: mock.AsyncMock,
    ) -> None:
        test, stop_mock = _make_low_traffic_test_instance(
            openwrt_ap=None, dut_mac=None
        )
        test.current_test_info = mock.MagicMock()

        with mock.patch.object(test, "_assert_power_budget") as assert_mock:
            await test._measure_and_assert_idle_power(
                budget_w=50.0, duration_sec=0, verify_low_traffic=False
            )

        start_trace_mock.assert_awaited_once()
        stop_mock.assert_not_awaited()
        stop_and_save_mock.assert_awaited_once()
        assert_mock.assert_called_once()

    @mock.patch.object(
        odpm_utils, "stop_trace_and_save_metrics", new_callable=mock.AsyncMock
    )
    @mock.patch.object(odpm_utils, "start_trace", new_callable=mock.AsyncMock)
    async def test_measure_idle_power_skips_publish_when_traffic_exceeds_limit(
        self,
        start_trace_mock: mock.AsyncMock,
        stop_and_save_mock: mock.AsyncMock,
    ) -> None:
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        ap.get_sta_status.side_effect = [
            _make_station_status(rx_bytes=1000, connected_time_sec=10),
            _make_station_status(
                rx_bytes=1000 + odpm_power_test._LOW_TRAFFIC_MAX_BYTES + 1,
                connected_time_sec=20,
            ),
        ]
        test, stop_mock = _make_low_traffic_test_instance(openwrt_ap=ap)

        with self.assertRaisesRegex(
            signals.TestFailure, "Unexpected WLAN traffic"
        ):
            await test._measure_and_assert_idle_power(
                budget_w=50.0, duration_sec=0, verify_low_traffic=True
            )

        start_trace_mock.assert_awaited_once()
        stop_mock.assert_awaited_once()
        stop_and_save_mock.assert_not_awaited()

    @mock.patch.object(
        odpm_utils,
        "start_trace",
        new_callable=mock.AsyncMock,
        side_effect=RuntimeError("trace start failed"),
    )
    async def test_measure_idle_power_skips_end_check_when_start_trace_raises(
        self,
        start_trace_mock: mock.AsyncMock,
    ) -> None:
        ap = mock.create_autospec(openwrt_access_point.OpenWrtAP, instance=True)
        ap.get_sta_status.return_value = _make_station_status()
        test, stop_mock = _make_low_traffic_test_instance(openwrt_ap=ap)

        with self.assertRaisesRegex(RuntimeError, "trace start failed"):
            await test._measure_and_assert_idle_power(
                budget_w=50.0, duration_sec=0, verify_low_traffic=True
            )

        start_trace_mock.assert_awaited_once()
        stop_mock.assert_not_awaited()
        ap.get_sta_status.assert_called_once()


if __name__ == "__main__":
    unittest.main()
