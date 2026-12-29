# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import gc
import json
import os
import tempfile
import unittest
from datetime import timedelta
from types import SimpleNamespace
from typing import Literal
from unittest import mock

import perf_publish.publish as perf_publish
from honeydew.affordances.connectivity.wlan.core import wlan_core
from honeydew.affordances.connectivity.wlan.errors import WlanError
from honeydew.typing.custom_types import MacAddress
from legacy_access_point.access_point import AccessPoint
from legacy_access_point.ap_lib.hostapd import (
    StationStatus as HostapdStationStatus,
)
from mobly import signals
from openwrt_access_point import (
    OpenWrtAP,
)
from openwrt_access_point import StationStatus as OpenWrtStationStatus
from openwrt_access_point.lib.access_point_config import Band, SecurityWpa2
from wlan_test_utils import throughput_utils


def _stat(val: float | None) -> throughput_utils.MetricStatsDict:
    return {"avg": val, "min": val, "max": val}


def _link_metrics(
    ap_tx_rate: float | None,
    ap_rx_rate: float | None,
) -> throughput_utils.LinkMetricsDict:
    return {
        "ap_rssi": _stat(-45.0),
        "ap_snr": _stat(40.0),
        "ap_tx_rate_mbps": _stat(ap_tx_rate),
        "ap_rx_rate_mbps": _stat(ap_rx_rate),
        "dut_rssi": _stat(-44.0),
        "dut_tx_rate_mbps": _stat(ap_rx_rate),
        "dut_rx_rate_mbps": _stat(None),
    }


def _make_measurements(
    *,
    phy_possible_mbps: float = 100.0,
    tcp_tx_phy: float | None = 90.0,
    tcp_rx_phy: float | None = 90.0,
    udp_tx_phy: float | None = 90.0,
    udp_rx_phy: float | None = 90.0,
    throughput_mbps: float = 65.0,
) -> throughput_utils.MeasurementsByDirection:
    raw_bps = int(throughput_mbps * 1_000_000)
    return {
        "tcp_tx": {
            "protocol": "tcp",
            "direction": "tx",
            "throughput_mbps": throughput_mbps,
            "phy_mode": "he",
            "nss": 2,
            "phy_possible_mbps": phy_possible_mbps,
            "link_metrics": _link_metrics(
                ap_tx_rate=90.0, ap_rx_rate=tcp_tx_phy
            ),
            "iperf_details": {
                "server_cpu_utilization_percent": 5.0,
                "raw_bps": raw_bps,
            },
        },
        "tcp_rx": {
            "protocol": "tcp",
            "direction": "rx",
            "throughput_mbps": throughput_mbps + 1.0,
            "phy_mode": "he",
            "nss": 2,
            "phy_possible_mbps": phy_possible_mbps,
            "link_metrics": _link_metrics(
                ap_tx_rate=tcp_rx_phy, ap_rx_rate=90.0
            ),
            "iperf_details": {
                "server_cpu_utilization_percent": 5.0,
                "raw_bps": raw_bps,
            },
        },
        "udp_tx": {
            "protocol": "udp",
            "direction": "tx",
            "throughput_mbps": throughput_mbps + 2.0,
            "phy_mode": "he",
            "nss": 2,
            "phy_possible_mbps": phy_possible_mbps,
            "link_metrics": _link_metrics(
                ap_tx_rate=90.0, ap_rx_rate=udp_tx_phy
            ),
            "iperf_details": {
                "server_cpu_utilization_percent": 5.0,
                "raw_bps": raw_bps,
                "corrected_bps": float(raw_bps),
                "loss_percent": 0.0,
            },
        },
        "udp_rx": {
            "protocol": "udp",
            "direction": "rx",
            "throughput_mbps": throughput_mbps + 3.0,
            "phy_mode": "he",
            "nss": 2,
            "phy_possible_mbps": phy_possible_mbps,
            "link_metrics": _link_metrics(
                ap_tx_rate=udp_rx_phy, ap_rx_rate=90.0
            ),
            "iperf_details": {
                "server_cpu_utilization_percent": 5.0,
                "raw_bps": raw_bps,
                "corrected_bps": float(raw_bps),
                "loss_percent": 0.0,
            },
        },
    }


def _test_params(
    band: Band,
    channel: int,
    bw: Literal[20, 40, 80, 160],
) -> throughput_utils.TestParams:
    return throughput_utils.TestParams(
        security_mode=SecurityWpa2(),
        band=band,
        channel=channel,
        channel_bandwidth=bw,
    )


class ThroughputUtilsTest(unittest.TestCase):
    def test_generate_test_name(self) -> None:
        params = throughput_utils.TestParams(
            security_mode=SecurityWpa2(),
            band=Band.BAND_2G,
            channel=1,
            channel_bandwidth=20,
        )
        self.assertEqual(
            throughput_utils.generate_test_name(params),
            "test_wpa2_channel_1_20mhz",
        )

    def test_build_default_test_params(self) -> None:
        params = throughput_utils.build_default_test_params()
        self.assertEqual(len(params), 3)
        channels = [p[0].channel for p in params]
        self.assertEqual(channels, [1, 165, 36])

    def test_resolve_ap_phy_caps(self) -> None:
        mock_openwrt = mock.MagicMock(spec=OpenWrtAP)
        mock_legacy = mock.MagicMock(spec=AccessPoint)

        caps_openwrt = throughput_utils.resolve_ap_phy_caps(mock_openwrt)
        self.assertEqual(caps_openwrt, throughput_utils.OPENWRT_ONE_CAPS)
        self.assertEqual(caps_openwrt.gen, throughput_utils.PhyGen.HE)

        caps_legacy = throughput_utils.resolve_ap_phy_caps(mock_legacy)
        self.assertEqual(caps_legacy, throughput_utils.WHIRLWIND_CAPS)
        self.assertEqual(caps_legacy.gen, throughput_utils.PhyGen.VHT)

    def test_build_test_case_record(self) -> None:
        measurements = _make_measurements()
        params = throughput_utils.TestParams(
            security_mode=SecurityWpa2(),
            band=Band.BAND_2G,
            channel=1,
            channel_bandwidth=20,
        )
        record_ap0 = throughput_utils.build_test_case_record(
            params, measurements, ap_name="ap0", is_primary_ap=True
        )
        self.assertEqual(record_ap0["ap"], "ap0")
        self.assertTrue(record_ap0["is_primary_ap"])
        self.assertEqual(record_ap0["channel"], 1)

        record_ap1 = throughput_utils.build_test_case_record(
            params, measurements, ap_name="ap1", is_primary_ap=False
        )
        self.assertEqual(record_ap1["ap"], "ap1")
        self.assertFalse(record_ap1["is_primary_ap"])
        self.assertEqual(record_ap1["channel"], 1)

    def test_throughput_reporter_single_ap(self) -> None:
        measurements = _make_measurements()
        params = throughput_utils.TestParams(
            security_mode=SecurityWpa2(),
            band=Band.BAND_2G,
            channel=1,
            channel_bandwidth=20,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = throughput_utils.ThroughputReporter(
                log_path=tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            reporter.record_test_case(params, measurements, ap_name="ap0")

            with mock.patch.object(perf_publish, "publish_fuchsiaperf"):
                reporter.finalize_reports()

            # Verify JSON report
            with open(reporter.json_file_path, encoding="utf-8") as f:
                json_data = json.load(f)
            self.assertEqual(len(json_data["test_cases"]), 1)
            self.assertEqual(json_data["test_cases"][0]["ap"], "ap0")

            # Verify HTML report contains 'ap' column and throughput/phy columns
            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_content = f.read()
            self.assertIn("<th>ap</th>", html_content)
            self.assertIn("ap0", html_content)
            self.assertIn("<th>result_mbps</th>", html_content)
            self.assertIn("<th>phy_avg_mbps</th>", html_content)
            self.assertIn("<th>phy_avg_pct</th>", html_content)
            self.assertIn("<th>phy_possible_mbps</th>", html_content)

            # Verify fuchsiaperf report has un-prefixed labels
            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_data = json.load(f)

            labels = [entry["label"] for entry in perf_data]
            self.assertEqual(len(labels), 4)
            self.assertIn("ch1_20mhz/tcp_tx", labels)
            self.assertIn("ch1_20mhz/tcp_rx", labels)
            self.assertIn("ch1_20mhz/udp_tx", labels)
            self.assertIn("ch1_20mhz/udp_rx", labels)

    def test_throughput_reporter_multi_ap(self) -> None:
        measurements = _make_measurements()
        params = throughput_utils.TestParams(
            security_mode=SecurityWpa2(),
            band=Band.BAND_2G,
            channel=1,
            channel_bandwidth=20,
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = throughput_utils.ThroughputReporter(
                log_path=tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            reporter.record_test_case(
                params, measurements, ap_name="ap0", is_primary_ap=True
            )
            reporter.record_test_case(
                params, measurements, ap_name="ap1", is_primary_ap=False
            )

            with mock.patch.object(perf_publish, "publish_fuchsiaperf"):
                reporter.finalize_reports()

            # Verify JSON report contains 'ap' field for both APs
            with open(reporter.json_file_path, encoding="utf-8") as f:
                json_data = json.load(f)
            self.assertEqual(len(json_data["test_cases"]), 2)
            self.assertEqual(json_data["test_cases"][0]["ap"], "ap0")
            self.assertEqual(json_data["test_cases"][1]["ap"], "ap1")

            # Verify HTML report contains 'ap' column and rows for both APs
            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_content = f.read()
            self.assertIn("<th>ap</th>", html_content)
            self.assertIn("ap0", html_content)
            self.assertIn("ap1", html_content)

            # Verify fuchsiaperf report ONLY contains measurements for ap0!
            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_data = json.load(f)

            # Only ap0's 4 metrics should be published
            labels = [entry["label"] for entry in perf_data]
            self.assertEqual(len(labels), 4)
            self.assertIn("ch1_20mhz/tcp_tx", labels)
            self.assertIn("ch1_20mhz/tcp_rx", labels)
            self.assertIn("ch1_20mhz/udp_tx", labels)
            self.assertIn("ch1_20mhz/udp_rx", labels)

            # Ensure ap1 metrics are NOT published to fuchsiaperf
            self.assertFalse(any("ap1" in label for label in labels))

    def test_has_phy_rate_below_target_matches_assert_phy_rate_targets(
        self,
    ) -> None:
        passing = _make_measurements(
            phy_possible_mbps=100.0,
            tcp_tx_phy=72.0,
            tcp_rx_phy=85.0,
            udp_tx_phy=90.0,
            udp_rx_phy=72.0,
        )
        self.assertFalse(
            throughput_utils.has_phy_rate_below_target(
                passing, throughput_utils.PHY_RATE_TARGET_RATIO
            )
        )
        throughput_utils.assert_phy_rate_targets(
            passing,
            100.0,
            "iris",
            target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
        )

        failing_direction = _make_measurements(
            phy_possible_mbps=100.0,
            udp_rx_phy=71.9,
        )
        self.assertTrue(
            throughput_utils.has_phy_rate_below_target(
                failing_direction, throughput_utils.PHY_RATE_TARGET_RATIO
            )
        )
        with self.assertRaises(signals.TestFailure):
            throughput_utils.assert_phy_rate_targets(
                failing_direction,
                100.0,
                "iris",
                target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )

        missing_rate = _make_measurements(
            phy_possible_mbps=100.0,
            tcp_tx_phy=None,
        )
        self.assertTrue(
            throughput_utils.has_phy_rate_below_target(
                missing_rate, throughput_utils.PHY_RATE_TARGET_RATIO
            )
        )
        with self.assertRaises(signals.TestFailure):
            throughput_utils.assert_phy_rate_targets(
                missing_rate,
                100.0,
                "iris",
                target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )

    def test_finalize_reports_publishes_all_when_phy_rates_meet_target(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.object(
                perf_publish, "publish_fuchsiaperf", autospec=True
            ) as mock_publish,
        ):
            reporter = throughput_utils.ThroughputReporter(
                tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
                fuchsiaperf_suite_name="fuchsia.wlan.throughput_test_adb",
            )
            reporter.write_initial_json()
            reporter.record_test_case(
                _test_params(Band.BAND_2G, 1, 20),
                _make_measurements(throughput_mbps=50.0),
                ap_name="ap0",
            )
            reporter.record_test_case(
                _test_params(Band.BAND_5G, 165, 20),
                _make_measurements(throughput_mbps=80.0),
                ap_name="ap0",
            )

            reporter.finalize_reports()

            mock_publish.assert_called_once_with(
                [reporter.fuchsiaperf_file_path],
                throughput_utils.EXPECTED_METRICS_FILENAME,
                runtime_deps_dir=tmpdir,
            )
            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_entries = json.load(f)
            self.assertEqual(
                [entry["label"] for entry in perf_entries],
                [
                    "ch1_20mhz/tcp_tx",
                    "ch1_20mhz/tcp_rx",
                    "ch1_20mhz/udp_tx",
                    "ch1_20mhz/udp_rx",
                    "ch165_20mhz/tcp_tx",
                    "ch165_20mhz/tcp_rx",
                    "ch165_20mhz/udp_tx",
                    "ch165_20mhz/udp_rx",
                ],
            )
            self.assertTrue(
                all(
                    entry["test_suite"] == "fuchsia.wlan.throughput_test_adb"
                    for entry in perf_entries
                )
            )

    def test_finalize_reports_skips_fuchsiaperf_for_failed_phy_rate_cases(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.object(
                perf_publish, "publish_fuchsiaperf", autospec=True
            ) as mock_publish,
        ):
            reporter = throughput_utils.ThroughputReporter(
                tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            # Ch 1 fails PHY target in a single direction; entire case is red.
            reporter.record_test_case(
                _test_params(Band.BAND_2G, 1, 20),
                _make_measurements(
                    phy_possible_mbps=100.0,
                    tcp_tx_phy=60.0,
                    throughput_mbps=30.0,
                ),
                ap_name="ap0",
            )
            # Ch 36 fails PHY target across directions.
            reporter.record_test_case(
                _test_params(Band.BAND_5G, 36, 80),
                _make_measurements(
                    phy_possible_mbps=1200.0,
                    tcp_tx_phy=500.0,
                    tcp_rx_phy=500.0,
                    udp_tx_phy=500.0,
                    udp_rx_phy=500.0,
                    throughput_mbps=200.0,
                ),
                ap_name="ap0",
            )
            # Ch 165 meets PHY targets in all directions.
            reporter.record_test_case(
                _test_params(Band.BAND_5G, 165, 20),
                _make_measurements(
                    phy_possible_mbps=100.0,
                    throughput_mbps=75.0,
                ),
                ap_name="ap0",
            )

            reporter.finalize_reports()

            mock_publish.assert_called_once_with(
                [reporter.fuchsiaperf_file_path],
                throughput_utils.EXPECTED_METRICS_FILENAME,
                runtime_deps_dir=tmpdir,
            )
            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_entries = json.load(f)
            self.assertEqual(
                [entry["label"] for entry in perf_entries],
                [
                    "ch165_20mhz/tcp_tx",
                    "ch165_20mhz/tcp_rx",
                    "ch165_20mhz/udp_tx",
                    "ch165_20mhz/udp_rx",
                ],
            )

            expected_path = os.path.join(
                tmpdir, throughput_utils.EXPECTED_METRICS_FILENAME
            )
            with open(expected_path, encoding="utf-8") as f:
                expected_lines = f.read().splitlines()
            self.assertEqual(
                expected_lines,
                [
                    "[no-summarize-metrics]",
                    "fuchsia.wlan.throughput_test: ch165_20mhz/tcp_rx",
                    "fuchsia.wlan.throughput_test: ch165_20mhz/tcp_tx",
                    "fuchsia.wlan.throughput_test: ch165_20mhz/udp_rx",
                    "fuchsia.wlan.throughput_test: ch165_20mhz/udp_tx",
                ],
            )

            # JSON and HTML diagnostic reports still preserve all recorded cases.
            with open(reporter.json_file_path, encoding="utf-8") as f:
                json_report = json.load(f)
            self.assertEqual(
                [tc["channel"] for tc in json_report["test_cases"]],
                [1, 36, 165],
            )
            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_report = f.read()
            self.assertIn('<tr class="fail">', html_report)

    def test_finalize_reports_skips_publish_when_all_cases_fail_phy_rate(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.object(
                perf_publish, "publish_fuchsiaperf", autospec=True
            ) as mock_publish,
        ):
            reporter = throughput_utils.ThroughputReporter(
                tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            reporter.record_test_case(
                _test_params(Band.BAND_2G, 1, 20),
                _make_measurements(phy_possible_mbps=100.0, tcp_tx_phy=50.0),
                ap_name="ap0",
            )
            reporter.record_test_case(
                _test_params(Band.BAND_5G, 36, 80),
                _make_measurements(phy_possible_mbps=1200.0, udp_rx_phy=400.0),
                ap_name="ap0",
            )

            reporter.finalize_reports()

            mock_publish.assert_not_called()
            self.assertFalse(os.path.exists(reporter.fuchsiaperf_file_path))
            self.assertFalse(
                os.path.exists(
                    os.path.join(
                        tmpdir, throughput_utils.EXPECTED_METRICS_FILENAME
                    )
                )
            )
            self.assertTrue(os.path.exists(reporter.json_file_path))
            self.assertTrue(os.path.exists(reporter.html_file_path))

    def test_finalize_reports_from_json_fallback_filters_failed_cases(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.object(
                perf_publish, "publish_fuchsiaperf", autospec=True
            ) as mock_publish,
        ):
            writer = throughput_utils.ThroughputReporter(
                tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            writer.write_initial_json()
            writer.record_test_case(
                _test_params(Band.BAND_2G, 1, 20),
                _make_measurements(phy_possible_mbps=100.0, tcp_rx_phy=60.0),
                ap_name="ap0",
            )
            writer.record_test_case(
                _test_params(Band.BAND_5G, 165, 20),
                _make_measurements(phy_possible_mbps=100.0),
                ap_name="ap0",
            )

            reloaded = throughput_utils.ThroughputReporter(
                tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reloaded.finalize_reports()

            mock_publish.assert_called_once()
            with open(reloaded.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_entries = json.load(f)
            self.assertEqual(
                [entry["label"] for entry in perf_entries],
                [
                    "ch165_20mhz/tcp_tx",
                    "ch165_20mhz/tcp_rx",
                    "ch165_20mhz/udp_tx",
                    "ch165_20mhz/udp_rx",
                ],
            )

    def test_get_phy_avg_mbps(self) -> None:
        measurements = _make_measurements(
            tcp_tx_phy=85.0,
            tcp_rx_phy=95.0,
        )
        self.assertEqual(
            throughput_utils.get_phy_avg_mbps(
                "tx", measurements["tcp_tx"]["link_metrics"]
            ),
            85.0,
        )
        self.assertEqual(
            throughput_utils.get_phy_avg_mbps(
                "rx", measurements["tcp_rx"]["link_metrics"]
            ),
            95.0,
        )

        measurements["tcp_tx"]["link_metrics"]["ap_rx_rate_mbps"]["avg"] = None
        self.assertIsNone(
            throughput_utils.get_phy_avg_mbps(
                "tx", measurements["tcp_tx"]["link_metrics"]
            )
        )

    def test_compute_phy_avg_pct(self) -> None:
        self.assertEqual(
            throughput_utils.compute_phy_avg_pct(80.0, 100.0), 80.0
        )
        self.assertIsNone(throughput_utils.compute_phy_avg_pct(80.0, 0.0))
        self.assertIsNone(throughput_utils.compute_phy_avg_pct(None, 100.0))
        self.assertIsNone(throughput_utils.compute_phy_avg_pct(80.0, None))

    def test_html_report_columns_and_order(self) -> None:
        measurements = _make_measurements(
            phy_possible_mbps=100.0,
            tcp_tx_phy=90.0,
            throughput_mbps=65.0,
        )
        params = _test_params(Band.BAND_2G, 1, 20)

        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = throughput_utils.ThroughputReporter(
                log_path=tmpdir,
                publish_fuchsiaperf=True,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            reporter.record_test_case(params, measurements, ap_name="ap0")
            with mock.patch.object(perf_publish, "publish_fuchsiaperf"):
                reporter.finalize_reports()

            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_content = f.read()

            expected_header_sequence = (
                "<th>result_mbps</th>\n"
                "        <th>phy_avg_mbps</th>\n"
                "        <th>phy_avg_pct</th>\n"
                "        <th>phy_possible_mbps</th>"
            )
            self.assertIn(expected_header_sequence, html_content)

            expected_row_sequence = (
                '<td class="num">65.0</td>\n'
                '        <td class="num">90.0</td>\n'
                '        <td class="num">90.0</td>\n'
                '        <td class="num">100.0</td>'
            )
            self.assertIn(expected_row_sequence, html_content)

    def test_link_metric_summary_per_chain_rssi_formatting(self) -> None:
        samples = [
            throughput_utils.LinkMetricSample(
                ap_rssi=-52,
                ap_rssi_per_chain=(-54, -56),
                ap_snr=40,
                ap_tx_rate_mbps=1200.9,
                ap_rx_rate_mbps=960.7,
                dut_rssi=-42,
                dut_tx_rate_mbps=960.5,
            ),
            throughput_utils.LinkMetricSample(
                ap_rssi=-50,
                ap_rssi_per_chain=(-50, -58, -60),
                ap_snr=42,
                ap_tx_rate_mbps=1200.9,
                ap_rx_rate_mbps=960.7,
                dut_rssi=-42,
                dut_tx_rate_mbps=960.5,
            ),
            throughput_utils.LinkMetricSample(
                ap_rssi=-51,
                ap_rssi_per_chain=None,
                ap_snr=41,
                ap_tx_rate_mbps=1200.9,
                ap_rx_rate_mbps=960.7,
                dut_rssi=-42,
                dut_tx_rate_mbps=960.5,
            ),
        ]
        summary = throughput_utils.LinkMetricSummary.from_samples(samples)
        self.assertEqual(
            summary.ap_rssi_per_chain,
            (
                throughput_utils.MetricStats(avg=-52.0, min=-54, max=-50),
                throughput_utils.MetricStats(avg=-57.0, min=-58, max=-56),
            ),
        )
        self.assertEqual(
            summary.to_link_metrics_dict()["ap_rssi_per_chain"],
            [
                {"avg": -52.0, "min": -54, "max": -50},
                {"avg": -57.0, "min": -58, "max": -56},
            ],
        )
        self.assertIn("Chains: [-52.0, -57.0] dBm", summary.format_summary())
        table_text = "\n".join(summary.format_sample_table())
        self.assertIn("Chain RSSI (ap):", table_text)
        self.assertIn("[-54,-56]", table_text)
        self.assertIn("[-50,-58,-60]", table_text)
        self.assertIn("N/A", table_text)

    def test_link_metric_summary_omits_chains_when_absent(self) -> None:
        samples = [
            throughput_utils.LinkMetricSample(
                ap_rssi=-50,
                ap_rssi_per_chain=None,
                ap_snr=40,
                ap_tx_rate_mbps=286.7,
                ap_rx_rate_mbps=286.7,
                dut_rssi=-42,
                dut_tx_rate_mbps=286.5,
            ),
        ]
        summary = throughput_utils.LinkMetricSummary.from_samples(samples)
        self.assertEqual(summary.ap_rssi_per_chain, ())
        self.assertEqual(
            summary.to_link_metrics_dict()["ap_rssi_per_chain"], []
        )
        self.assertNotIn("Chains:", summary.format_summary())

    def test_throughput_reporter_disable_fuchsiaperf(self) -> None:
        measurements = _make_measurements()
        params = _test_params(Band.BAND_2G, 1, 20)

        with (
            tempfile.TemporaryDirectory() as tmpdir,
            mock.patch.object(
                perf_publish, "publish_fuchsiaperf", autospec=True
            ) as mock_publish,
        ):
            reporter = throughput_utils.ThroughputReporter(
                log_path=tmpdir,
                publish_fuchsiaperf=False,
                phy_target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
            reporter.write_initial_json()
            reporter.record_test_case(params, measurements, ap_name="ap0")
            reporter.finalize_reports()

            mock_publish.assert_not_called()
            self.assertTrue(os.path.exists(reporter.json_file_path))
            self.assertTrue(os.path.exists(reporter.html_file_path))
            self.assertFalse(os.path.exists(reporter.fuchsiaperf_file_path))

    def test_throughput_reporter_custom_phy_target_ratio(self) -> None:
        measurements = _make_measurements(
            phy_possible_mbps=100.0, tcp_tx_phy=65.5
        )
        params = _test_params(Band.BAND_5G, 36, 80)

        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = throughput_utils.ThroughputReporter(
                log_path=tmpdir,
                publish_fuchsiaperf=False,
                phy_target_ratio=0.65,
            )
            reporter.write_initial_json()
            reporter.record_test_case(params, measurements, ap_name="ap0")
            reporter.finalize_reports()

            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_report = f.read()
            self.assertNotIn('<tr class="fail">', html_report)

    def test_assert_phy_rate_targets_custom_ratio(self) -> None:
        measurements = _make_measurements(
            phy_possible_mbps=100.0, tcp_tx_phy=65.5
        )
        with self.assertRaises(signals.TestFailure):
            throughput_utils.assert_phy_rate_targets(
                measurements,
                100.0,
                "nelson",
                target_ratio=throughput_utils.PHY_RATE_TARGET_RATIO,
            )
        throughput_utils.assert_phy_rate_targets(
            measurements, 100.0, "nelson", target_ratio=0.65
        )

    def test_parse_iperf_json(self) -> None:
        self.assertEqual(
            throughput_utils.parse_iperf_json('{"end": {"sum": {}}}'),
            {"end": {"sum": {}}},
        )
        with self.assertRaises(signals.TestError):
            throughput_utils.parse_iperf_json("not json")
        with self.assertRaises(signals.TestError) as ctx:
            throughput_utils.parse_iperf_json('{"error": "server busy"}')
        self.assertIn("server busy", str(ctx.exception))


class ThroughputUtilsAsyncTest(unittest.IsolatedAsyncioTestCase):
    async def _run_iperf_expecting_sample_error(
        self,
        *,
        run_iperf_client: throughput_utils.IperfClientRunner,
        measure_fn: object,
        expected_regex: str,
    ) -> None:
        async def _unused_dut_sampler() -> throughput_utils.DutLinkMetrics:
            raise AssertionError("should not be called")

        mock_openwrt = mock.create_autospec(OpenWrtAP, instance=True)
        with (
            mock.patch.object(
                throughput_utils,
                "measure_link_metrics",
                autospec=True,
                side_effect=measure_fn,
            ),
            mock.patch.object(
                throughput_utils,
                "IPERF_DURATION",
                timedelta(seconds=2),
            ),
        ):
            with self.assertRaisesRegex(signals.TestFailure, expected_regex):
                await throughput_utils.get_iperf_throughput_bps(
                    iperf_server_address="192.168.1.1",
                    reverse=False,
                    udp=False,
                    openwrt_ap=mock_openwrt,
                    dut_mac=MacAddress("00:11:22:33:44:55"),
                    band=Band.BAND_5G,
                    run_iperf_client=run_iperf_client,
                    sample_dut_metrics=_unused_dut_sampler,
                )

    async def test_sample_dut_link_metrics_validation_failures(self) -> None:
        invalid_reports = (
            SimpleNamespace(connection_signal_report=None),
            SimpleNamespace(
                connection_signal_report=SimpleNamespace(
                    rssi_dbm=None, tx_rate_500kbps=100
                )
            ),
            SimpleNamespace(
                connection_signal_report=SimpleNamespace(
                    rssi_dbm=-45, tx_rate_500kbps=None
                )
            ),
            SimpleNamespace(
                connection_signal_report=SimpleNamespace(
                    rssi_dbm=-45, tx_rate_500kbps=0
                )
            ),
        )
        for report in invalid_reports:
            iface = mock.create_autospec(wlan_core.ClientIface, instance=True)
            iface.get_signal_report.return_value = report
            with self.assertRaises(signals.TestFailure):
                await throughput_utils.sample_dut_link_metrics(iface)

    async def test_sample_dut_link_metrics_best_effort(self) -> None:
        iface = mock.create_autospec(wlan_core.ClientIface, instance=True)

        iface.get_signal_report.return_value = SimpleNamespace(
            connection_signal_report=SimpleNamespace(
                rssi_dbm=-58, tx_rate_500kbps=144
            )
        )
        valid_metrics = await throughput_utils.sample_dut_link_metrics(
            iface, best_effort=True
        )
        self.assertEqual(valid_metrics.rssi, -58)
        self.assertEqual(valid_metrics.tx_rate_mbps, 72.0)

        # Preserves RSSI when tx_rate_500kbps is 0 on weak links.
        iface.get_signal_report.return_value = SimpleNamespace(
            connection_signal_report=SimpleNamespace(
                rssi_dbm=-82, tx_rate_500kbps=0
            )
        )
        zero_rate_metrics = await throughput_utils.sample_dut_link_metrics(
            iface, best_effort=True
        )
        self.assertEqual(zero_rate_metrics.rssi, -82)
        self.assertIsNone(zero_rate_metrics.tx_rate_mbps)

        # Returns empty metrics when disconnected (connection_signal_report is None).
        iface.get_signal_report.return_value = SimpleNamespace(
            connection_signal_report=None
        )
        empty_metrics = await throughput_utils.sample_dut_link_metrics(
            iface, best_effort=True
        )
        self.assertIsNone(empty_metrics.rssi)
        self.assertIsNone(empty_metrics.tx_rate_mbps)

    async def test_measure_link_metrics_best_effort_both_succeed(self) -> None:
        mock_openwrt = mock.create_autospec(OpenWrtAP, instance=True)
        mock_openwrt.get_sta_status.return_value = OpenWrtStationStatus(
            auth=True,
            assoc=True,
            authorized=True,
            rssi=-55,
            rssi_per_chain=(-56, -58),
            snr=35,
            tx_rate_mbps=286.8,
            rx_rate_mbps=216.0,
            phy_mode="HE",
            nss=2,
        )

        async def _sample_dut() -> throughput_utils.DutLinkMetrics:
            return throughput_utils.DutLinkMetrics(rssi=-54, tx_rate_mbps=216.0)

        sample = await throughput_utils.measure_link_metrics(
            ap=mock_openwrt,
            dut_mac=MacAddress("00:11:22:33:44:55"),
            band=Band.BAND_5G,
            sample_dut_metrics=_sample_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        assert sample is not None
        self.assertEqual(sample.ap_rssi, -55)
        self.assertSequenceEqual(sample.ap_rssi_per_chain or (), (-56, -58))
        self.assertEqual(sample.ap_snr, 35)
        self.assertEqual(sample.ap_tx_rate_mbps, 286.8)
        self.assertEqual(sample.ap_rx_rate_mbps, 216.0)
        self.assertEqual(sample.ap_phy_mode, "HE")
        self.assertEqual(sample.ap_nss, 2)
        self.assertEqual(sample.dut_rssi, -54)
        self.assertEqual(sample.dut_tx_rate_mbps, 216.0)

    async def test_measure_link_metrics_best_effort_ap_fails_keeps_dut(
        self,
    ) -> None:
        mock_openwrt = mock.create_autospec(OpenWrtAP, instance=True)
        mock_openwrt.get_sta_status.side_effect = RuntimeError("STA not found")

        async def _sample_dut() -> throughput_utils.DutLinkMetrics:
            return throughput_utils.DutLinkMetrics(rssi=-79, tx_rate_mbps=12.0)

        sample = await throughput_utils.measure_link_metrics(
            ap=mock_openwrt,
            dut_mac=MacAddress("00:11:22:33:44:55"),
            band=Band.BAND_2G,
            sample_dut_metrics=_sample_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        assert sample is not None
        self.assertIsNone(sample.ap_rssi)
        self.assertEqual(sample.dut_rssi, -79)
        self.assertEqual(sample.dut_tx_rate_mbps, 12.0)

    async def test_measure_link_metrics_best_effort_dut_fails_keeps_ap(
        self,
    ) -> None:
        mock_legacy = mock.create_autospec(AccessPoint, instance=True)
        mock_legacy.wlan_2g = "wlan0"
        mock_legacy.get_sta_status.return_value = HostapdStationStatus(
            auth=True,
            assoc=True,
            authorized=True,
            rssi=-71,
            snr=24,
            tx_rate_mbps=39.0,
            rx_rate_mbps=26.0,
            phy_mode="HT",
            nss=1,
        )

        async def _failing_dut() -> throughput_utils.DutLinkMetrics:
            raise WlanError("disconnected")

        sample = await throughput_utils.measure_link_metrics(
            ap=mock_legacy,
            dut_mac=MacAddress("00:11:22:33:44:55"),
            band=Band.BAND_2G,
            sample_dut_metrics=_failing_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        assert sample is not None
        self.assertEqual(sample.ap_rssi, -71)
        self.assertEqual(sample.ap_tx_rate_mbps, 39.0)
        self.assertEqual(sample.ap_rx_rate_mbps, 26.0)
        self.assertIsNone(sample.dut_rssi)
        self.assertIsNone(sample.dut_tx_rate_mbps)

    async def test_measure_link_metrics_best_effort_both_fail_returns_none(
        self,
    ) -> None:
        mock_openwrt = mock.create_autospec(OpenWrtAP, instance=True)
        mock_openwrt.get_sta_status.side_effect = RuntimeError("AP query error")

        async def _failing_dut() -> throughput_utils.DutLinkMetrics:
            raise signals.TestFailure("missing signal report")

        sample = await throughput_utils.measure_link_metrics(
            ap=mock_openwrt,
            dut_mac=MacAddress("00:11:22:33:44:55"),
            band=Band.BAND_5G,
            sample_dut_metrics=_failing_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        self.assertIsNone(sample)

    async def test_measure_link_metrics_best_effort_all_none_returns_none(
        self,
    ) -> None:
        mock_openwrt = mock.create_autospec(OpenWrtAP, instance=True)
        mock_openwrt.get_sta_status.return_value = OpenWrtStationStatus(
            auth=False,
            assoc=False,
            authorized=False,
            rssi=None,
            rssi_per_chain=None,
            snr=None,
            tx_rate_mbps=None,
            rx_rate_mbps=None,
            phy_mode=None,
            nss=None,
        )

        async def _empty_dut() -> throughput_utils.DutLinkMetrics:
            return throughput_utils.DutLinkMetrics()

        sample = await throughput_utils.measure_link_metrics(
            ap=mock_openwrt,
            dut_mac=MacAddress("00:11:22:33:44:55"),
            band=Band.BAND_5G,
            sample_dut_metrics=_empty_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        self.assertIsNone(sample)

    async def test_get_iperf_throughput_bps_cancels_running_task_on_sample_error(
        self,
    ) -> None:
        iperf_cancelled = False
        started = asyncio.Event()

        async def _slow_iperf(_args: list[str]) -> str:
            nonlocal iperf_cancelled
            started.set()
            try:
                await asyncio.sleep(60)
                return "{}"
            except asyncio.CancelledError:
                iperf_cancelled = True
                raise

        async def _failing_measure(*_args: object, **_kwargs: object) -> object:
            await started.wait()
            raise signals.TestFailure("sample boom")

        await self._run_iperf_expecting_sample_error(
            run_iperf_client=_slow_iperf,
            measure_fn=_failing_measure,
            expected_regex="sample boom",
        )
        self.assertTrue(iperf_cancelled)

    async def test_get_iperf_throughput_bps_preserves_primary_error_when_iperf_fails(
        self,
    ) -> None:
        iperf_failed = asyncio.Event()

        async def _failing_iperf(_args: list[str]) -> str:
            try:
                await asyncio.sleep(60)
                return "{}"
            finally:
                iperf_failed.set()
                raise RuntimeError("iperf cleanup error")

        async def _failing_measure(*_args: object, **_kwargs: object) -> object:
            raise signals.TestFailure("primary sampling error")

        await self._run_iperf_expecting_sample_error(
            run_iperf_client=_failing_iperf,
            measure_fn=_failing_measure,
            expected_regex="primary sampling error",
        )
        self.assertTrue(iperf_failed.is_set())

    async def test_get_iperf_throughput_bps_consumes_done_task_exception_on_sample_error(
        self,
    ) -> None:
        """Verifies a finished iperf task's exception is retrieved when sampling fails."""
        task_errors: list[dict[str, object]] = []
        loop = asyncio.get_running_loop()
        orig_handler = loop.get_exception_handler()
        loop.set_exception_handler(lambda _loop, ctx: task_errors.append(ctx))
        self.addCleanup(loop.set_exception_handler, orig_handler)

        iperf_ran = asyncio.Event()

        async def _failing_iperf(_args: list[str]) -> str:
            await iperf_ran.wait()
            raise RuntimeError("iperf died during sampling")

        async def _failing_measure(*_args: object, **_kwargs: object) -> object:
            iperf_ran.set()
            # Yield so iperf_task finishes with RuntimeError before sampling raises.
            await asyncio.sleep(0)
            await asyncio.sleep(0)
            raise signals.TestFailure("primary sampling error")

        await self._run_iperf_expecting_sample_error(
            run_iperf_client=_failing_iperf,
            measure_fn=_failing_measure,
            expected_regex="primary sampling error",
        )
        gc.collect()
        self.assertEqual(task_errors, [])


if __name__ == "__main__":
    unittest.main()
