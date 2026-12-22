# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Utilities for WLAN Rate-vs-Range (RvR) measurement and Chromeperf reporting."""

import csv
import dataclasses
import enum
import json
import logging
import os
from collections.abc import Callable, Coroutine, Sequence
from typing import Any, Literal, TypedDict

import openwrt_access_point
from honeydew.typing import custom_types
from legacy_access_point import access_point
from mobly import signals
from openwrt_access_point.lib import access_point_config
from wlan_test_utils import throughput_utils

_LOGGER = logging.getLogger(__name__)

FUCHSIAPERF_SUITE_NAME = "fuchsia.wlan.rvr_test"
EXPECTED_METRICS_FILENAME = "rvr_expected_metrics.txt"
REPORTING_SPEED_UNITS = "Mbps"
RVR_JSON_FILENAME = "rvr.json"
RVR_HTML_FILENAME = "rvr.html"
RVR_FUCHSIAPERF_FILENAME = "rvr.fuchsiaperf.json"

_CSV_HEADERS = (
    "Attenuation(db)",
    f"Throughput({REPORTING_SPEED_UNITS})",
    "SweepPhase",
    "ApRssiAvg(dBm)",
    "DutRssiAvg(dBm)",
    "ApTxPhyAvg(Mbps)",
    "ApRxPhyAvg(Mbps)",
    "DutTxPhyAvg(Mbps)",
)


@enum.unique
class SweepPhase(enum.StrEnum):
    FORWARD = "forward"
    REVERSE = "reverse"


@dataclasses.dataclass(frozen=True)
class RvrStepResult:
    sweep_phase: SweepPhase
    relative_attn: int
    throughput_mbps: float
    link_metrics: throughput_utils.LinkMetricSummary


@dataclasses.dataclass(frozen=True)
class RvrSweepMetadata:
    ap: str
    security: str
    band: str
    channel: int
    channel_bandwidth: int
    direction: Literal["tx", "rx"]
    phy_possible_mbps: float | None


class RvrStepRecord(TypedDict):
    sweep_phase: Literal["forward", "reverse"]
    relative_attn_db: int
    throughput_mbps: float
    phy_mode: str | None
    nss: int | None
    phy_possible_mbps: float | None
    link_metrics: throughput_utils.LinkMetricsDict


class RvrTestCaseRecord(TypedDict):
    test_name: str
    ap: str
    security: str
    band: str
    channel: int
    channel_bandwidth: int
    direction: Literal["tx", "rx"]
    phy_possible_mbps: float | None
    steps: list[RvrStepRecord]


class RvrReportJson(TypedDict):
    schema_version: int
    test_cases: list[RvrTestCaseRecord]


def _format_csv_value(value: float | int | None) -> str:
    return "" if value is None else str(value)


def format_fuchsiaperf_label(
    *,
    channel: int,
    channel_bandwidth: int,
    direction: Literal["tx", "rx"],
    sweep_phase: SweepPhase | Literal["forward", "reverse"],
    relative_attn_db: int,
) -> str:
    """Formats the Chromeperf metric label for a single RvR attenuation step."""
    phase_str = (
        sweep_phase.value
        if isinstance(sweep_phase, SweepPhase)
        else sweep_phase
    )
    return (
        f"ch{channel}_{channel_bandwidth}mhz/tcp_{direction}/"
        f"{phase_str}/attn_{relative_attn_db:02d}db"
    )


def resolve_max_phy_mbps(
    *,
    dut_board: str,
    ap: openwrt_access_point.OpenWrtAP | access_point.AccessPoint,
    band: access_point_config.Band,
    channel_bandwidth: int,
) -> float | None:
    """Resolves theoretical max PHY rate in Mbps, returning None for unknown boards."""
    ap_phy_caps = throughput_utils.resolve_ap_phy_caps(ap)
    try:
        dut_phy_caps = throughput_utils.get_dut_phy_caps(dut_board.lower())
    except signals.TestFailure as e:
        _LOGGER.warning(
            "Unable to resolve theoretical max PHY rate for board '%s': %s",
            dut_board,
            e,
        )
        return None
    return throughput_utils.theoretical_max_phy_mbps(
        dut_phy_caps, ap_phy_caps, band, channel_bandwidth
    )


def parse_iperf_tcp_mbps(output: str) -> float:
    """Extracts received TCP throughput in decimal Mbps from iperf3 JSON."""
    data = throughput_utils.parse_iperf_json(output)
    bps = data.get("end", {}).get("sum_received", {}).get("bits_per_second")
    if bps is None:
        raise signals.TestError(
            "Could not extract sum_received bits_per_second from iperf3 JSON"
        )
    return throughput_utils.bps_to_mbps(bps)


async def run_iperf_with_link_metrics(
    *,
    run_iperf_client: Callable[[], Coroutine[Any, Any, str]],
    dwell_time_secs: int,
    ap: openwrt_access_point.OpenWrtAP | access_point.AccessPoint,
    dut_mac: custom_types.MacAddress,
    band: access_point_config.Band,
    sample_dut_metrics: throughput_utils.DutMetricsSampler,
) -> tuple[str, throughput_utils.LinkMetricSummary]:
    """Runs an iperf3 step while sampling AP and DUT link metrics best-effort."""
    output, samples = await throughput_utils.run_with_periodic_link_metrics(
        run_task=run_iperf_client,
        duration_secs=dwell_time_secs,
        sample_link_metrics=lambda: throughput_utils.measure_link_metrics(
            ap=ap,
            dut_mac=dut_mac,
            band=band,
            sample_dut_metrics=sample_dut_metrics,
            require_phy_rates=False,
            best_effort=True,
        ),
    )
    return output, throughput_utils.LinkMetricSummary.from_samples(samples)


def build_rvr_step_record(
    step: RvrStepResult,
    phy_possible_mbps: float | None,
) -> RvrStepRecord:
    phase: Literal["forward", "reverse"] = (
        "forward" if step.sweep_phase is SweepPhase.FORWARD else "reverse"
    )
    return {
        "sweep_phase": phase,
        "relative_attn_db": step.relative_attn,
        "throughput_mbps": step.throughput_mbps,
        "phy_mode": step.link_metrics.phy_mode,
        "nss": step.link_metrics.nss,
        "phy_possible_mbps": phy_possible_mbps,
        "link_metrics": step.link_metrics.to_link_metrics_dict(),
    }


def build_rvr_test_case_record(
    *,
    test_name: str,
    metadata: RvrSweepMetadata,
    results: Sequence[RvrStepResult],
) -> RvrTestCaseRecord:
    return {
        "test_name": test_name,
        "ap": metadata.ap,
        "security": metadata.security,
        "band": metadata.band,
        "channel": metadata.channel,
        "channel_bandwidth": metadata.channel_bandwidth,
        "direction": metadata.direction,
        "phy_possible_mbps": metadata.phy_possible_mbps,
        "steps": [
            build_rvr_step_record(step, metadata.phy_possible_mbps)
            for step in results
        ],
    }


def write_csv_rvr_data(
    test_name: str,
    csv_dir: str,
    results: Sequence[RvrStepResult],
) -> str:
    """Writes RvR throughput and average link metrics to a per-test CSV file."""
    csv_file_path = os.path.join(
        csv_dir, f"rvr_throughput_vs_attn_{test_name}.csv"
    )
    with open(csv_file_path, "w", encoding="utf-8", newline="") as csv_file:
        writer = csv.writer(csv_file)
        writer.writerow(_CSV_HEADERS)
        for step in results:
            metrics = step.link_metrics
            writer.writerow(
                (
                    step.relative_attn,
                    step.throughput_mbps,
                    step.sweep_phase.value,
                    _format_csv_value(metrics.ap_rssi.avg),
                    _format_csv_value(metrics.dut_rssi.avg),
                    _format_csv_value(metrics.ap_tx_rate_mbps.avg),
                    _format_csv_value(metrics.ap_rx_rate_mbps.avg),
                    _format_csv_value(metrics.dut_tx_rate_mbps.avg),
                )
            )
    return csv_file_path


class RvrReporter:
    """Writes rvr.json, rvr.html, and rvr.fuchsiaperf.json."""

    def __init__(
        self,
        log_path: str,
        *,
        publish_fuchsiaperf: bool = True,
        fuchsiaperf_suite_name: str = FUCHSIAPERF_SUITE_NAME,
    ) -> None:
        self.log_path = log_path
        self.publish_fuchsiaperf = publish_fuchsiaperf
        self.fuchsiaperf_suite_name = fuchsiaperf_suite_name
        self.json_file_path = os.path.join(log_path, RVR_JSON_FILENAME)
        self.html_file_path = os.path.join(log_path, RVR_HTML_FILENAME)
        self.fuchsiaperf_file_path = os.path.join(
            log_path, RVR_FUCHSIAPERF_FILENAME
        )
        self.test_cases: list[RvrTestCaseRecord] = []

    def write_initial_json(self) -> None:
        self.test_cases = []
        self._write_json_report()

    def record_test_case(
        self,
        *,
        test_name: str,
        metadata: RvrSweepMetadata,
        results: Sequence[RvrStepResult],
    ) -> None:
        record = build_rvr_test_case_record(
            test_name=test_name,
            metadata=metadata,
            results=results,
        )
        self.test_cases.append(record)
        self._write_json_report()

    def finalize_reports(self) -> None:
        self._update_html_report()
        if self.publish_fuchsiaperf:
            self._publish_fuchsiaperf_report()

    def _write_json_report(self) -> None:
        payload: RvrReportJson = {
            "schema_version": 1,
            "test_cases": self.test_cases,
        }
        with open(self.json_file_path, "w", encoding="utf-8") as json_file:
            json.dump(payload, json_file, indent=2)
            json_file.write("\n")

    def _load_test_cases(self) -> Sequence[RvrTestCaseRecord]:
        if self.test_cases:
            return self.test_cases
        if os.path.exists(self.json_file_path):
            with open(self.json_file_path, encoding="utf-8") as f:
                data = json.load(f)
                return data.get("test_cases", [])
        return ()

    def _update_html_report(self) -> None:
        """Renders rvr.json test cases into a standalone HTML table."""
        test_cases = self._load_test_cases()
        if not test_cases:
            return

        header_row = (
            "ap",
            "security",
            "band",
            "channel",
            "bandwidth",
            "dut_tx_or_rx",
            "sweep_phase",
            "attn_db",
            "phy_mode",
            "nss",
            "result_mbps",
            "phy_avg_mbps",
            "phy_avg_pct",
            "phy_possible_mbps",
            *(
                f"{m}_{s}"
                for m in throughput_utils.LINK_METRIC_KEYS
                for s in throughput_utils.STAT_KEYS
            ),
        )

        data_rows: list[tuple[bool, list[Any]]] = []
        for test_case in test_cases:
            direction = test_case["direction"]
            for step in test_case["steps"]:
                link_metrics = step["link_metrics"]
                phy_avg = throughput_utils.get_phy_avg_mbps(
                    direction, link_metrics
                )
                phy_pct = throughput_utils.compute_phy_avg_pct(
                    phy_avg, step["phy_possible_mbps"]
                )
                row: list[Any] = [
                    test_case["ap"],
                    test_case["security"],
                    test_case["band"],
                    test_case["channel"],
                    test_case["channel_bandwidth"],
                    direction,
                    step["sweep_phase"],
                    step["relative_attn_db"],
                    step["phy_mode"],
                    step["nss"],
                    step["throughput_mbps"],
                    phy_avg,
                    phy_pct,
                    step["phy_possible_mbps"],
                ]
                for metric_key in throughput_utils.LINK_METRIC_KEYS:
                    stat = link_metrics[metric_key]
                    row.extend(stat[s] for s in throughput_utils.STAT_KEYS)
                data_rows.append((False, row))

        if not data_rows:
            return

        with open(self.html_file_path, "w", encoding="utf-8") as f:
            f.write(
                throughput_utils.render_html_table(
                    title="RvR Test Results",
                    headers=header_row,
                    rows=data_rows,
                )
            )

    def _build_fuchsiaperf_data(
        self,
        test_cases: Sequence[RvrTestCaseRecord],
    ) -> list[dict[str, Any]]:
        entries_by_label: dict[str, dict[str, Any]] = {}
        for test_case in test_cases:
            for step in test_case["steps"]:
                label = format_fuchsiaperf_label(
                    channel=test_case["channel"],
                    channel_bandwidth=test_case["channel_bandwidth"],
                    direction=test_case["direction"],
                    sweep_phase=step["sweep_phase"],
                    relative_attn_db=step["relative_attn_db"],
                )
                if label in entries_by_label:
                    entries_by_label[label]["values"].append(
                        step["throughput_mbps"]
                    )
                else:
                    entries_by_label[label] = {
                        "test_suite": self.fuchsiaperf_suite_name,
                        "label": label,
                        "values": [step["throughput_mbps"]],
                        "unit": "unitless_biggerIsBetter",
                    }
        return list(entries_by_label.values())

    def _publish_fuchsiaperf_report(self) -> None:
        """Publishes RvR throughput metrics in fuchsiaperf format for Chromeperf."""
        test_cases = self._load_test_cases()
        if not test_cases:
            return

        fuchsiaperf_data = self._build_fuchsiaperf_data(test_cases)
        throughput_utils.publish_fuchsiaperf_entries(
            fuchsiaperf_data,
            fuchsiaperf_file_path=self.fuchsiaperf_file_path,
            expected_metrics_filename=EXPECTED_METRICS_FILENAME,
            log_path=self.log_path,
        )
