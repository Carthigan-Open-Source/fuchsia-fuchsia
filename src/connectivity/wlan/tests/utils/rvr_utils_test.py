# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for WLAN RvR utilities and Chromeperf reporting."""

import asyncio
import csv
import gc
import json
import os
import re
import tempfile
import unittest
from typing import Literal
from unittest import mock

import openwrt_access_point
from honeydew.typing import custom_types
from legacy_access_point import access_point
from mobly import signals
from openwrt_access_point.lib import access_point_config
from perf_publish import publish as perf_publish
from wlan_test_utils import rvr_utils, throughput_utils


def _make_link_summary(
    *,
    ap_rssi: int | None = -52,
    ap_snr: int | None = 38,
    ap_tx_rate: float | None = 286.8,
    ap_rx_rate: float | None = 216.0,
    dut_rssi: int | None = -50,
    dut_tx_rate: float | None = 216.0,
    phy_mode: str | None = "HE",
    nss: int | None = 2,
    ap_rssi_per_chain: tuple[int, ...] | None = (-53, -55),
) -> throughput_utils.LinkMetricSummary:
    return throughput_utils.LinkMetricSummary.from_samples(
        [
            throughput_utils.LinkMetricSample(
                ap_rssi=ap_rssi,
                ap_rssi_per_chain=ap_rssi_per_chain,
                ap_snr=ap_snr,
                ap_tx_rate_mbps=ap_tx_rate,
                ap_rx_rate_mbps=ap_rx_rate,
                ap_phy_mode=phy_mode,
                ap_nss=nss,
                dut_rssi=dut_rssi,
                dut_tx_rate_mbps=dut_tx_rate,
            )
        ]
    )


def _make_empty_summary() -> throughput_utils.LinkMetricSummary:
    return throughput_utils.LinkMetricSummary.from_samples([])


def _make_metadata(
    *,
    channel: int = 1,
    channel_bandwidth: int = 20,
    band: str = "2.4GHz",
    direction: Literal["tx", "rx"] = "tx",
    phy_possible_mbps: float | None = 72.2,
) -> rvr_utils.RvrSweepMetadata:
    return rvr_utils.RvrSweepMetadata(
        ap="ap0",
        security="wpa2",
        band=band,
        channel=channel,
        channel_bandwidth=channel_bandwidth,
        direction=direction,
        phy_possible_mbps=phy_possible_mbps,
    )


class RvrUtilsTest(unittest.TestCase):
    def test_format_fuchsiaperf_label(self) -> None:
        cases: tuple[
            tuple[
                int,
                int,
                Literal["tx", "rx"],
                rvr_utils.SweepPhase,
                int,
                str,
            ],
            ...,
        ] = (
            (
                1,
                20,
                "tx",
                rvr_utils.SweepPhase.FORWARD,
                10,
                "ch1_20mhz/tcp_tx/forward/attn_10db",
            ),
            (
                6,
                20,
                "rx",
                rvr_utils.SweepPhase.REVERSE,
                7,
                "ch6_20mhz/tcp_rx/reverse/attn_07db",
            ),
            (
                36,
                80,
                "tx",
                rvr_utils.SweepPhase.FORWARD,
                0,
                "ch36_80mhz/tcp_tx/forward/attn_00db",
            ),
            (
                36,
                80,
                "rx",
                rvr_utils.SweepPhase.REVERSE,
                61,
                "ch36_80mhz/tcp_rx/reverse/attn_61db",
            ),
        )
        for ch, bw, direction, phase, attn, expected in cases:
            label = rvr_utils.format_fuchsiaperf_label(
                channel=ch,
                channel_bandwidth=bw,
                direction=direction,
                sweep_phase=phase,
                relative_attn_db=attn,
            )
            self.assertEqual(label, expected)
            self.assertIsNotNone(re.match(perf_publish._LABEL_REGEX, label))

    def test_resolve_max_phy_mbps(self) -> None:
        mock_openwrt = mock.create_autospec(
            openwrt_access_point.OpenWrtAP, instance=True
        )
        mock_legacy = mock.create_autospec(
            access_point.AccessPoint, instance=True
        )

        self.assertEqual(
            rvr_utils.resolve_max_phy_mbps(
                dut_board="Astro",
                ap=mock_legacy,
                band=access_point_config.Band.BAND_2G,
                channel_bandwidth=20,
            ),
            72.2,
        )
        self.assertEqual(
            rvr_utils.resolve_max_phy_mbps(
                dut_board="iris",
                ap=mock_openwrt,
                band=access_point_config.Band.BAND_5G,
                channel_bandwidth=80,
            ),
            1201.0,
        )
        self.assertIsNone(
            rvr_utils.resolve_max_phy_mbps(
                dut_board="unknown-board",
                ap=mock_openwrt,
                band=access_point_config.Band.BAND_5G,
                channel_bandwidth=80,
            )
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "Unsupported AP controller"
        ):
            rvr_utils.resolve_max_phy_mbps(
                dut_board="astro",
                ap=mock.MagicMock(),
                band=access_point_config.Band.BAND_5G,
                channel_bandwidth=80,
            )

    def test_parse_iperf_tcp_mbps(self) -> None:
        valid_json = json.dumps(
            {"end": {"sum_received": {"bits_per_second": 45_678_900}}}
        )
        self.assertEqual(rvr_utils.parse_iperf_tcp_mbps(valid_json), 45.68)

        zero_json = json.dumps(
            {"end": {"sum_received": {"bits_per_second": 0}}}
        )
        self.assertEqual(rvr_utils.parse_iperf_tcp_mbps(zero_json), 0.0)

        with self.assertRaises(signals.TestError):
            rvr_utils.parse_iperf_tcp_mbps("not-json")
        with self.assertRaises(signals.TestError):
            rvr_utils.parse_iperf_tcp_mbps(
                json.dumps({"error": "the server is busy running a test"})
            )
        with self.assertRaises(signals.TestError):
            rvr_utils.parse_iperf_tcp_mbps(json.dumps({"end": {}}))

    def test_write_csv_rvr_data(self) -> None:
        results = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=48.25,
                link_metrics=_make_link_summary(
                    ap_rssi=-45,
                    dut_rssi=-44,
                    ap_tx_rate=72.2,
                    ap_rx_rate=65.0,
                    dut_tx_rate=65.0,
                ),
            ),
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.REVERSE,
                relative_attn=61,
                throughput_mbps=0.0,
                link_metrics=_make_empty_summary(),
            ),
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            csv_path = rvr_utils.write_csv_rvr_data(
                "test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                tmpdir,
                results,
            )
            self.assertEqual(
                csv_path,
                os.path.join(
                    tmpdir,
                    "rvr_throughput_vs_attn_test_rvr_11n_2g_20mhz_wpa2_tx_ipv4.csv",
                ),
            )
            with open(csv_path, encoding="utf-8", newline="") as f:
                rows = list(csv.reader(f))

        self.assertSequenceEqual(
            rows[0],
            (
                "Attenuation(db)",
                "Throughput(Mbps)",
                "SweepPhase",
                "ApRssiAvg(dBm)",
                "DutRssiAvg(dBm)",
                "ApTxPhyAvg(Mbps)",
                "ApRxPhyAvg(Mbps)",
                "DutTxPhyAvg(Mbps)",
            ),
        )
        self.assertSequenceEqual(
            rows[1],
            (
                "10",
                "48.25",
                "forward",
                "-45.0",
                "-44.0",
                "72.2",
                "65.0",
                "65.0",
            ),
        )
        self.assertSequenceEqual(
            rows[2],
            ("61", "0.0", "reverse", "", "", "", "", ""),
        )

    @mock.patch.object(perf_publish, "publish_fuchsiaperf", autospec=True)
    def test_reporter_writes_json_html_and_fuchsiaperf(
        self,
        mock_publish: mock.MagicMock,
    ) -> None:
        steps_2g_tx = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=52.4,
                link_metrics=_make_link_summary(
                    ap_rssi=-46,
                    dut_rssi=-45,
                    ap_tx_rate=72.2,
                    ap_rx_rate=65.0,
                    dut_tx_rate=65.0,
                    phy_mode="HT",
                    nss=1,
                ),
            ),
            # Low PHY rate and 0 Mbps disconnected steps must still be published.
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=58,
                throughput_mbps=2.1,
                link_metrics=_make_link_summary(
                    ap_rssi=-84,
                    dut_rssi=-83,
                    ap_tx_rate=6.5,
                    ap_rx_rate=6.5,
                    dut_tx_rate=6.5,
                    phy_mode="HT",
                    nss=1,
                ),
            ),
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.REVERSE,
                relative_attn=61,
                throughput_mbps=0.0,
                link_metrics=_make_empty_summary(),
            ),
        )
        steps_5g_rx = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=310.5,
                link_metrics=_make_link_summary(
                    ap_rssi=-48,
                    dut_rssi=-47,
                    ap_tx_rate=433.3,
                    ap_rx_rate=390.0,
                    dut_tx_rate=390.0,
                    phy_mode="VHT",
                    nss=1,
                ),
            ),
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.REVERSE,
                relative_attn=13,
                throughput_mbps=305.0,
                link_metrics=_make_link_summary(
                    ap_rssi=-51,
                    dut_rssi=-50,
                    ap_tx_rate=433.3,
                    ap_rx_rate=390.0,
                    dut_tx_rate=390.0,
                    phy_mode="VHT",
                    nss=1,
                ),
            ),
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            reporter.write_initial_json()
            reporter.record_test_case(
                test_name="test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                metadata=_make_metadata(
                    channel=1,
                    channel_bandwidth=20,
                    band="2.4GHz",
                    direction="tx",
                    phy_possible_mbps=72.2,
                ),
                results=steps_2g_tx,
            )
            reporter.record_test_case(
                test_name="test_rvr_11ac_5g_80mhz_wpa2_rx_ipv4",
                metadata=_make_metadata(
                    channel=36,
                    channel_bandwidth=80,
                    band="5GHz",
                    direction="rx",
                    phy_possible_mbps=433.3,
                ),
                results=steps_5g_rx,
            )
            reporter.finalize_reports()

            mock_publish.assert_called_once_with(
                [reporter.fuchsiaperf_file_path],
                rvr_utils.EXPECTED_METRICS_FILENAME,
                runtime_deps_dir=tmpdir,
            )

            with open(reporter.json_file_path, encoding="utf-8") as f:
                json_report = json.load(f)
            self.assertEqual(json_report["schema_version"], 1)
            self.assertEqual(len(json_report["test_cases"]), 2)
            self.assertEqual(len(json_report["test_cases"][0]["steps"]), 3)
            self.assertEqual(
                json_report["test_cases"][0]["steps"][0]["link_metrics"][
                    "ap_rssi"
                ]["avg"],
                -46.0,
            )
            self.assertIsNone(
                json_report["test_cases"][0]["steps"][2]["link_metrics"][
                    "ap_rssi"
                ]["avg"]
            )

            with open(reporter.html_file_path, encoding="utf-8") as f:
                html_report = f.read()
            self.assertIn("RvR Test Results", html_report)
            self.assertIn("<th>sweep_phase</th>", html_report)
            self.assertIn("<th>attn_db</th>", html_report)
            self.assertIn("<th>result_mbps</th>", html_report)
            self.assertIn("<th>phy_avg_mbps</th>", html_report)
            self.assertIn('<td class="na">N/A</td>', html_report)
            self.assertNotIn('<tr class="fail">', html_report)

            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                perf_entries = json.load(f)
            self.assertSequenceEqual(
                perf_entries,
                (
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch1_20mhz/tcp_tx/forward/attn_10db",
                        "values": [52.4],
                        "unit": "unitless_biggerIsBetter",
                    },
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch1_20mhz/tcp_tx/forward/attn_58db",
                        "values": [2.1],
                        "unit": "unitless_biggerIsBetter",
                    },
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch1_20mhz/tcp_tx/reverse/attn_61db",
                        "values": [0.0],
                        "unit": "unitless_biggerIsBetter",
                    },
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch36_80mhz/tcp_rx/forward/attn_10db",
                        "values": [310.5],
                        "unit": "unitless_biggerIsBetter",
                    },
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch36_80mhz/tcp_rx/reverse/attn_13db",
                        "values": [305.0],
                        "unit": "unitless_biggerIsBetter",
                    },
                ),
            )

            expected_metrics_path = os.path.join(
                tmpdir, rvr_utils.EXPECTED_METRICS_FILENAME
            )
            with open(expected_metrics_path, encoding="utf-8") as f:
                expected_lines = f.read().splitlines()
            self.assertSequenceEqual(
                expected_lines,
                (
                    "[no-summarize-metrics]",
                    "fuchsia.wlan.rvr_test: ch1_20mhz/tcp_tx/forward/attn_10db",
                    "fuchsia.wlan.rvr_test: ch1_20mhz/tcp_tx/forward/attn_58db",
                    "fuchsia.wlan.rvr_test: ch1_20mhz/tcp_tx/reverse/attn_61db",
                    "fuchsia.wlan.rvr_test: ch36_80mhz/tcp_rx/forward/attn_10db",
                    "fuchsia.wlan.rvr_test: ch36_80mhz/tcp_rx/reverse/attn_13db",
                ),
            )

    def test_reporter_end_to_end_real_perf_publish(self) -> None:
        steps = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=55.0,
                link_metrics=_make_link_summary(),
            ),
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.REVERSE,
                relative_attn=13,
                throughput_mbps=51.2,
                link_metrics=_make_link_summary(),
            ),
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            reporter.write_initial_json()
            reporter.record_test_case(
                test_name="test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                metadata=_make_metadata(
                    channel=1, channel_bandwidth=20, direction="tx"
                ),
                results=steps,
            )
            reporter.finalize_reports()

            results_perf_path = os.path.join(tmpdir, "results.fuchsiaperf.json")
            catapult_path = os.path.join(
                tmpdir, "results.catapult_json_disabled"
            )
            self.assertTrue(os.path.exists(results_perf_path))
            self.assertTrue(os.path.exists(catapult_path))

            with open(results_perf_path, encoding="utf-8") as f:
                published = json.load(f)
            self.assertSequenceEqual(
                [entry["label"] for entry in published],
                (
                    "ch1_20mhz/tcp_tx/forward/attn_10db",
                    "ch1_20mhz/tcp_tx/reverse/attn_13db",
                ),
            )
            with open(catapult_path, encoding="utf-8") as f:
                catapult_data = json.load(f)
            self.assertIsInstance(catapult_data, list)
            self.assertTrue(catapult_data)

    @mock.patch.object(perf_publish, "publish_fuchsiaperf", autospec=True)
    def test_reporter_finalize_empty_is_noop(
        self,
        mock_publish: mock.MagicMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            reporter.write_initial_json()
            reporter.finalize_reports()

            mock_publish.assert_not_called()
            self.assertFalse(os.path.exists(reporter.html_file_path))
            self.assertFalse(os.path.exists(reporter.fuchsiaperf_file_path))

    @mock.patch.object(perf_publish, "publish_fuchsiaperf", autospec=True)
    def test_reporter_reloads_from_json_fallback(
        self,
        mock_publish: mock.MagicMock,
    ) -> None:
        steps = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=42.0,
                link_metrics=_make_link_summary(),
            ),
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            writer = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            writer.write_initial_json()
            writer.record_test_case(
                test_name="test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                metadata=_make_metadata(),
                results=steps,
            )

            reloaded = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            reloaded.finalize_reports()

            mock_publish.assert_called_once()
            self.assertTrue(os.path.exists(reloaded.html_file_path))
            with open(reloaded.fuchsiaperf_file_path, encoding="utf-8") as f:
                entries = json.load(f)
            self.assertEqual(len(entries), 1)
            self.assertEqual(
                entries[0]["label"], "ch1_20mhz/tcp_tx/forward/attn_10db"
            )

    @mock.patch.object(perf_publish, "publish_fuchsiaperf", autospec=True)
    def test_reporter_disable_fuchsiaperf(
        self,
        mock_publish: mock.MagicMock,
    ) -> None:
        steps = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=42.0,
                link_metrics=_make_link_summary(),
            ),
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=False)
            reporter.write_initial_json()
            reporter.record_test_case(
                test_name="test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                metadata=_make_metadata(),
                results=steps,
            )
            reporter.finalize_reports()

            mock_publish.assert_not_called()
            self.assertTrue(os.path.exists(reporter.json_file_path))
            self.assertTrue(os.path.exists(reporter.html_file_path))
            self.assertFalse(os.path.exists(reporter.fuchsiaperf_file_path))

    @mock.patch.object(perf_publish, "publish_fuchsiaperf", autospec=True)
    def test_reporter_aggregates_duplicate_labels(
        self,
        mock_publish: mock.MagicMock,
    ) -> None:
        steps = (
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=40.0,
                link_metrics=_make_link_summary(),
            ),
            rvr_utils.RvrStepResult(
                sweep_phase=rvr_utils.SweepPhase.FORWARD,
                relative_attn=10,
                throughput_mbps=44.0,
                link_metrics=_make_link_summary(),
            ),
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            reporter = rvr_utils.RvrReporter(tmpdir, publish_fuchsiaperf=True)
            reporter.write_initial_json()
            reporter.record_test_case(
                test_name="test_rvr_11n_2g_20mhz_wpa2_tx_ipv4",
                metadata=_make_metadata(),
                results=steps,
            )
            reporter.finalize_reports()

            mock_publish.assert_called_once()
            with open(reporter.fuchsiaperf_file_path, encoding="utf-8") as f:
                entries = json.load(f)
            self.assertSequenceEqual(
                entries,
                (
                    {
                        "test_suite": "fuchsia.wlan.rvr_test",
                        "label": "ch1_20mhz/tcp_tx/forward/attn_10db",
                        "values": [40.0, 44.0],
                        "unit": "unitless_biggerIsBetter",
                    },
                ),
            )


class RvrUtilsAsyncTest(unittest.IsolatedAsyncioTestCase):
    @mock.patch.object(
        throughput_utils,
        "measure_link_metrics",
        autospec=True,
    )
    async def test_run_iperf_with_link_metrics_collects_partial_samples(
        self,
        mock_measure: mock.AsyncMock,
    ) -> None:
        mock_openwrt = mock.create_autospec(
            openwrt_access_point.OpenWrtAP, instance=True
        )
        sample_1 = throughput_utils.LinkMetricSample(
            ap_rssi=-60,
            ap_tx_rate_mbps=144.0,
            ap_rx_rate_mbps=130.0,
            dut_rssi=-59,
            dut_tx_rate_mbps=130.0,
            ap_phy_mode="HE",
            ap_nss=2,
        )
        iperf_done = asyncio.Event()
        expected_json = json.dumps(
            {"end": {"sum_received": {"bits_per_second": 95_000_000}}}
        )
        measure_calls = 0

        async def _measure_side_effect(
            *_args: object, **_kwargs: object
        ) -> throughput_utils.LinkMetricSample | None:
            nonlocal measure_calls
            measure_calls += 1
            if measure_calls == 1:
                return sample_1
            # Second tick returns None (dropped sample) and completes iperf.
            # Yield once so iperf_task finishes before the loop checks
            # task.done() on the next iteration even under CI scheduling jitter.
            iperf_done.set()
            await asyncio.sleep(0)
            return None

        mock_measure.side_effect = _measure_side_effect

        async def _fake_iperf() -> str:
            await iperf_done.wait()
            return expected_json

        async def _unused_dut() -> throughput_utils.DutLinkMetrics:
            return throughput_utils.DutLinkMetrics()

        dut_mac = custom_types.MacAddress("00:11:22:33:44:55")
        output, summary = await rvr_utils.run_iperf_with_link_metrics(
            run_iperf_client=_fake_iperf,
            dwell_time_secs=10,
            ap=mock_openwrt,
            dut_mac=dut_mac,
            band=access_point_config.Band.BAND_5G,
            sample_dut_metrics=_unused_dut,
        )

        self.assertEqual(output, expected_json)
        self.assertEqual(mock_measure.await_count, 2)
        mock_measure.assert_any_await(
            ap=mock_openwrt,
            dut_mac=dut_mac,
            band=access_point_config.Band.BAND_5G,
            sample_dut_metrics=_unused_dut,
            require_phy_rates=False,
            best_effort=True,
        )
        self.assertEqual(len(summary.samples), 1)
        self.assertEqual(summary.ap_rssi.avg, -60.0)
        self.assertEqual(summary.dut_rssi.avg, -59.0)
        self.assertEqual(summary.ap_rx_rate_mbps.avg, 130.0)
        self.assertEqual(summary.phy_mode, "HE")
        self.assertEqual(summary.nss, 2)

    async def test_run_iperf_with_link_metrics_short_dwell(self) -> None:
        mock_openwrt = mock.create_autospec(
            openwrt_access_point.OpenWrtAP, instance=True
        )

        async def _fast_iperf() -> str:
            return '{"end": {"sum_received": {"bits_per_second": 1000000}}}'

        async def _unused_dut() -> throughput_utils.DutLinkMetrics:
            raise AssertionError("should not be called for dwell_time_secs=1")

        output, summary = await rvr_utils.run_iperf_with_link_metrics(
            run_iperf_client=_fast_iperf,
            dwell_time_secs=1,
            ap=mock_openwrt,
            dut_mac=custom_types.MacAddress("00:11:22:33:44:55"),
            band=access_point_config.Band.BAND_2G,
            sample_dut_metrics=_unused_dut,
        )
        self.assertEqual(rvr_utils.parse_iperf_tcp_mbps(output), 1.0)
        self.assertEqual(summary.samples, [])

    async def test_run_iperf_with_link_metrics_propagates_iperf_error(
        self,
    ) -> None:
        task_errors: list[dict[str, object]] = []
        loop = asyncio.get_running_loop()
        orig_handler = loop.get_exception_handler()
        loop.set_exception_handler(lambda _loop, ctx: task_errors.append(ctx))
        self.addCleanup(loop.set_exception_handler, orig_handler)

        mock_openwrt = mock.create_autospec(
            openwrt_access_point.OpenWrtAP, instance=True
        )

        async def _failing_iperf() -> str:
            raise RuntimeError("the server is busy running a test")

        async def _unused_dut() -> throughput_utils.DutLinkMetrics:
            return throughput_utils.DutLinkMetrics()

        with self.assertRaisesRegex(RuntimeError, "server is busy"):
            await rvr_utils.run_iperf_with_link_metrics(
                run_iperf_client=_failing_iperf,
                dwell_time_secs=5,
                ap=mock_openwrt,
                dut_mac=custom_types.MacAddress("00:11:22:33:44:55"),
                band=access_point_config.Band.BAND_5G,
                sample_dut_metrics=_unused_dut,
            )
        gc.collect()
        self.assertEqual(task_errors, [])


if __name__ == "__main__":
    unittest.main()
