# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import itertools
import logging
from collections.abc import Sequence
from dataclasses import dataclass, replace
from ipaddress import IPv4Address
from typing import Literal

import fuchsia_wlan_base_test
from attenuator import Attenuator, get_attenuators_for_device
from honeydew.affordances.connectivity.netstack.types import PortClass
from honeydew.affordances.connectivity.wlan.core import wlan_core
from honeydew.affordances.connectivity.wlan.utils.types import (
    KNOWN_COUNTRY_CODES,
)
from honeydew.typing.custom_types import MacAddress
from iperf.iperf_server import IPerfServerOverSsh
from legacy_access_point.access_point import AccessPoint, setup_ap
from legacy_access_point.ap_lib.hostapd_security import (
    Security as DeprecatedSecurity,
)
from mobly import asserts, signals, test_runner
from openwrt_access_point import OpenWrtAP
from openwrt_access_point.lib.access_point_config import (
    DFS_BYPASS_COUNTRY_CODE,
    US_DFS_CHANNELS,
    AccessPointConfig,
    Band,
    BssChannel,
    BssSettings,
    HeMode,
    RadioConfig,
    Security,
    SecurityWpa2,
)
from openwrt_access_point.lib.access_point_config_mapper import (
    AccessPointConfigMapper as ConfigMapper,
)
from wlan_test_utils import throughput_utils

logger = logging.getLogger(__name__)


@dataclass(frozen=True)
class RfQualificationThresholds:
    ap_rssi_avg_min_dbm: float
    ap_rssi_per_chain_avg_min_dbm: float
    dut_rssi_avg_min_dbm: float
    rssi_avg_max_dbm: float
    ap_rssi_spread_max_db: float
    ap_rssi_spread_max_2g_db: float
    dut_rssi_spread_max_db: float
    per_chain_imbalance_max_db: float
    ap_dut_rssi_delta_max_db: float
    ap_snr_avg_min_db: float
    require_per_chain_rssi: bool
    require_ap_snr: bool


OPENWRT_RF_QUALIFICATION_THRESHOLDS = RfQualificationThresholds(
    ap_rssi_avg_min_dbm=-62.0,
    ap_rssi_per_chain_avg_min_dbm=-65.0,
    dut_rssi_avg_min_dbm=-65.0,
    rssi_avg_max_dbm=-30.0,
    ap_rssi_spread_max_db=6.0,
    # 2.4 GHz AP RSSI (overall and per-chain) exhibits 7-15 dB swings on
    # healthy Iris chambers while DUT RSSI remains within 0-1 dB, likely due
    # to DUT TX power adaptation or frame-type mixing in `iw station dump`.
    # Keep 5 GHz AP spread tight (6 dB) and DUT spread tight (4 dB), and allow
    # wider AP spread on 2.4 GHz.
    ap_rssi_spread_max_2g_db=15.0,
    dut_rssi_spread_max_db=4.0,
    per_chain_imbalance_max_db=6.0,
    ap_dut_rssi_delta_max_db=18.0,
    ap_snr_avg_min_db=30.0,
    require_per_chain_rssi=True,
    require_ap_snr=True,
)
# Legacy Whirlwind APs do not report per-chain RSSI or AP SNR, and fleet sweeps
# showed higher baseline path loss plus +/-1 dB integer-dBm spread/jitter than
# OpenWrt One cells. Relax the RSSI floors, DUT spread, and PHY target ratio on
# Whirlwind so healthy boxes pass while genuinely degraded paths still fail.
WHIRLWIND_RF_QUALIFICATION_THRESHOLDS = replace(
    OPENWRT_RF_QUALIFICATION_THRESHOLDS,
    ap_rssi_avg_min_dbm=-72.0,
    dut_rssi_avg_min_dbm=-67.0,
    dut_rssi_spread_max_db=6.0,
    require_per_chain_rssi=False,
    require_ap_snr=False,
)

# Defined separately from throughput_utils.PHY_RATE_TARGET_RATIO so
# qualification thresholds stay independent of ThroughputTest and
# throughput_test_using_adb.
OPENWRT_PHY_RATE_TARGET_RATIO: float = 0.72
WHIRLWIND_PHY_RATE_TARGET_RATIO: float = 0.70
# Legacy Meadowpoint shield boxes exhibit weak 2.4 GHz baseline leakage
# (-92 to -77 dBm across 26/31 boxes in CI). Allow <= -75 dBm on Whirlwind
# profiles so healthy closed boxes clear run-to-run jitter while open-door or
# damaged-gasket faults still fail loudly.
WHIRLWIND_MAX_INTRUSION_RSSI_DBM: int = -75
# Allow noise-floor-level external leakage (<= -95 dBm) on OpenWrt shield cells
# while still failing on meaningful RF intrusion.
OPENWRT_MAX_INTRUSION_RSSI_DBM: int = -95

RF_ONLY_SAMPLE_COUNT: int = 5
RF_ONLY_PING_COUNT: int = 2

# Start at 15 dB to avoid receiver saturation/clipping near 0 dB where RSSI
# flattens, and stop at 35 dB to stay above the disconnect/noise floor on both
# bands. Probe one non-DFS channel per band.
ATTENUATOR_LINEARITY_STEPS_DB: tuple[int, ...] = (15, 25, 35)
ATTENUATOR_LINEARITY_TOLERANCE_DB: float = 4.0


@dataclass(frozen=True)
class QualificationProfile:
    ap_type: Literal["whirlwind", "openwrt"]
    rf_thresholds: RfQualificationThresholds
    # None selects the ping-based RF-only path without iperf.
    phy_target_ratio: float | None
    max_intrusion_rssi_dbm: int


WHIRLWIND_RF_ONLY_PROFILE = QualificationProfile(
    ap_type="whirlwind",
    rf_thresholds=WHIRLWIND_RF_QUALIFICATION_THRESHOLDS,
    phy_target_ratio=None,
    max_intrusion_rssi_dbm=WHIRLWIND_MAX_INTRUSION_RSSI_DBM,
)
WHIRLWIND_IPERF_PROFILE = QualificationProfile(
    ap_type="whirlwind",
    rf_thresholds=WHIRLWIND_RF_QUALIFICATION_THRESHOLDS,
    phy_target_ratio=WHIRLWIND_PHY_RATE_TARGET_RATIO,
    max_intrusion_rssi_dbm=WHIRLWIND_MAX_INTRUSION_RSSI_DBM,
)
OPENWRT_PROFILE = QualificationProfile(
    ap_type="openwrt",
    rf_thresholds=OPENWRT_RF_QUALIFICATION_THRESHOLDS,
    phy_target_ratio=OPENWRT_PHY_RATE_TARGET_RATIO,
    max_intrusion_rssi_dbm=OPENWRT_MAX_INTRUSION_RSSI_DBM,
)


def _check_rssi_stats(
    failures: list[str],
    label: str,
    metric_name: str,
    stats: throughput_utils.MetricStatsDict,
    avg_min_dbm: float,
    avg_max_dbm: float,
    spread_max_db: float,
) -> None:
    avg = stats["avg"]
    min_val = stats["min"]
    max_val = stats["max"]
    if avg is None or min_val is None or max_val is None:
        failures.append(f"{label}: {metric_name} missing stats ({stats})")
        return
    if not (avg_min_dbm <= avg <= avg_max_dbm):
        failures.append(
            f"{label}: {metric_name} avg {avg:.1f} dBm outside "
            f"[{avg_min_dbm:.1f}, {avg_max_dbm:.1f}] dBm"
        )
    spread = max_val - min_val
    if spread > spread_max_db:
        failures.append(
            f"{label}: {metric_name} spread {spread:.1f} dB "
            f"(min {min_val}, max {max_val}) > {spread_max_db:.1f} dB"
        )


def _check_link_metrics_rf(
    failures: list[str],
    label: str,
    link_metrics: throughput_utils.LinkMetricsDict,
    thresholds: RfQualificationThresholds,
    ap_spread_max_db: float,
) -> None:
    ap_rssi = link_metrics["ap_rssi"]
    dut_rssi = link_metrics["dut_rssi"]
    ap_snr = link_metrics["ap_snr"]

    _check_rssi_stats(
        failures,
        label,
        "AP RSSI",
        ap_rssi,
        thresholds.ap_rssi_avg_min_dbm,
        thresholds.rssi_avg_max_dbm,
        ap_spread_max_db,
    )
    _check_rssi_stats(
        failures,
        label,
        "DUT RSSI",
        dut_rssi,
        thresholds.dut_rssi_avg_min_dbm,
        thresholds.rssi_avg_max_dbm,
        thresholds.dut_rssi_spread_max_db,
    )

    if ap_rssi["avg"] is not None and dut_rssi["avg"] is not None:
        delta = abs(ap_rssi["avg"] - dut_rssi["avg"])
        if delta > thresholds.ap_dut_rssi_delta_max_db:
            failures.append(
                f"{label}: |AP RSSI ({ap_rssi['avg']:.1f} dBm) - "
                f"DUT RSSI ({dut_rssi['avg']:.1f} dBm)| = {delta:.1f} dB "
                f"> {thresholds.ap_dut_rssi_delta_max_db:.1f} dB"
            )

    chains = link_metrics.get("ap_rssi_per_chain") or []
    if not chains:
        if thresholds.require_per_chain_rssi:
            failures.append(f"{label}: AP per-chain RSSI missing")
    else:
        chain_avgs: list[float] = []
        for idx, chain_stats in enumerate(chains):
            _check_rssi_stats(
                failures,
                label,
                f"AP chain {idx} RSSI",
                chain_stats,
                thresholds.ap_rssi_per_chain_avg_min_dbm,
                thresholds.rssi_avg_max_dbm,
                ap_spread_max_db,
            )
            if chain_stats["avg"] is not None:
                chain_avgs.append(chain_stats["avg"])
        if len(chain_avgs) >= 2:
            imbalance = max(chain_avgs) - min(chain_avgs)
            if imbalance > thresholds.per_chain_imbalance_max_db:
                failures.append(
                    f"{label}: AP per-chain RSSI imbalance {imbalance:.1f} dB "
                    f"(chains {chain_avgs}) > {thresholds.per_chain_imbalance_max_db:.1f} dB"
                )

    snr_avg = ap_snr["avg"]
    if snr_avg is None:
        if thresholds.require_ap_snr:
            failures.append(f"{label}: AP SNR missing")
    elif snr_avg < thresholds.ap_snr_avg_min_db:
        failures.append(
            f"{label}: AP SNR avg {snr_avg:.1f} dB < {thresholds.ap_snr_avg_min_db:.1f} dB"
        )


def _assert_rf_windows(
    windows: Sequence[tuple[str, throughput_utils.LinkMetricsDict]],
    *,
    band: Band,
    thresholds: RfQualificationThresholds,
) -> None:
    ap_spread_max_db = (
        thresholds.ap_rssi_spread_max_2g_db
        if band == Band.BAND_2G
        else thresholds.ap_rssi_spread_max_db
    )
    failures: list[str] = []
    for label, link_metrics in windows:
        _check_link_metrics_rf(
            failures, label, link_metrics, thresholds, ap_spread_max_db
        )
    if failures:
        raise signals.TestFailure(
            "RF qualification assertions failed:\n" + "\n".join(failures)
        )


def _assert_rf_link_metrics(
    link_metrics: throughput_utils.LinkMetricsDict,
    *,
    label: str,
    band: Band,
    thresholds: RfQualificationThresholds,
) -> None:
    """Asserts RF link quality metrics for a single measurement window."""
    _assert_rf_windows(
        ((label, link_metrics),), band=band, thresholds=thresholds
    )


def _assert_rf_qualification_metrics(
    measurements: throughput_utils.MeasurementsByDirection,
    *,
    band: Band,
    thresholds: RfQualificationThresholds,
) -> None:
    """Asserts RF link quality metrics across all four iperf directions."""
    _assert_rf_windows(
        (
            ("TCP TX", measurements["tcp_tx"]["link_metrics"]),
            ("TCP RX", measurements["tcp_rx"]["link_metrics"]),
            ("UDP TX", measurements["udp_tx"]["link_metrics"]),
            ("UDP RX", measurements["udp_rx"]["link_metrics"]),
        ),
        band=band,
        thresholds=thresholds,
    )


def _stop_ap(ap: OpenWrtAP | AccessPoint) -> None:
    if isinstance(ap, OpenWrtAP):
        ap.stop_wifi()
    elif isinstance(ap, AccessPoint):
        ap.stop_all_aps()


class TestbedQualificationTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Qualifies WLAN RF shield-box testbeds across isolation, channels, and link health."""

    phy: wlan_core.Phy
    iperf_server: IPerfServerOverSsh | None
    _started_iperf_servers: set[IPerfServerOverSsh]
    reporter: throughput_utils.ThroughputReporter | None

    async def _run_channel(
        self,
        profile: QualificationProfile,
        band: Band,
        channel: int,
        bandwidth: Literal[20, 40, 80, 160],
    ) -> None:
        await self.run_channel_qualification(
            profile,
            throughput_utils.TestParams(
                security_mode=SecurityWpa2(),
                band=band,
                channel=channel,
                channel_bandwidth=bandwidth,
                record_odpm=False,
            ),
        )

    async def setup_class(self) -> None:
        await super().setup_class()
        if not self.openwrt_aps and not self.access_points:
            raise signals.TestError("Requires at least one access point")

        self.phy = await self.dut.wlan_core.ensure_single_phy()
        await self.phy.set_country(
            KNOWN_COUNTRY_CODES["UNITED_STATES_OF_AMERICA"]
        )
        # Initialize iperf_server and reporter lazily so no_iperf profiles never
        # probe an iperf controller or emit throughput JSON reports.
        self._started_iperf_servers = set()
        self.reporter = None

    async def _ensure_iperf_server(self) -> IPerfServerOverSsh:
        if self.iperf_server is None:
            self.iperf_server = await self.setup_iperf_server()
            self._started_iperf_servers.add(self.iperf_server)
        return self.iperf_server

    def _ensure_reporter(
        self, phy_target_ratio: float
    ) -> throughput_utils.ThroughputReporter:
        if self.reporter is None:
            self.reporter = throughput_utils.ThroughputReporter(
                self.log_path,
                publish_fuchsiaperf=False,
                phy_target_ratio=phy_target_ratio,
            )
            self.reporter.write_initial_json()
        return self.reporter

    def _get_profile_aps(
        self, profile: QualificationProfile
    ) -> Sequence[OpenWrtAP | AccessPoint]:
        if profile.ap_type == "openwrt":
            if not self.openwrt_aps:
                raise signals.TestError(
                    "OpenWrt profile requires at least one OpenWrtAP"
                )
            return self.openwrt_aps
        if not self.access_points:
            raise signals.TestError(
                "Whirlwind profile requires at least one legacy AccessPoint"
            )
        return self.access_points

    async def setup_test(self) -> None:
        await super().setup_test()
        await self.dut.wlan_core.destroy_all_ifaces()

    async def teardown_test(self) -> None:
        try:
            # Stop only servers started by this test so we do not eagerly probe
            # ap.iperf_server over SSH on untouched OpenWrt APs or double-stop.
            for server in self._started_iperf_servers:
                server.stop()
            self._started_iperf_servers.clear()
            # Stop legacy APs explicitly; OpenWrt APs are handled during log
            # collection / teardown in super().teardown_test() and reconfigured
            # cleanly on each test's configure_wifi() call.
            for ap in self.access_points:
                ap.stop_all_aps()
        finally:
            await super().teardown_test()

    async def teardown_class(self) -> None:
        try:
            reporter = getattr(self, "reporter", None)
            if reporter is not None:
                reporter.finalize_reports()
        finally:
            await super().teardown_class()

    def _stop_all_aps(self) -> None:
        aps: Sequence[OpenWrtAP | AccessPoint] = (
            *self.openwrt_aps,
            *self.access_points,
        )
        for ap in aps:
            _stop_ap(ap)

    async def _run_iperf_client(self, args: Sequence[str]) -> str:
        return await throughput_utils.run_fuchsia_iperf_client(
            self.dut.ffx,
            args,
            timeout=throughput_utils.IPERF_SHELL_CMD_TIMEOUT_SECS,
        )

    async def _configure_ap(
        self,
        ap: OpenWrtAP | AccessPoint,
        *,
        band: Band,
        channel: int,
        channel_bandwidth: Literal[20, 40, 80, 160],
        security_mode: Security,
        ssid: str,
        password: str | None,
        setup_iperf: bool,
    ) -> IPerfServerOverSsh | None:
        if isinstance(ap, OpenWrtAP):
            # HE / Wifi 6 / 802.11ax is the latest supported by OpenWRT One.
            # Use XF regdb bypass on DFS channels to avoid 60s CAC waits and
            # false-radar channel switches inside the shield box.
            country = (
                DFS_BYPASS_COUNTRY_CODE if channel in US_DFS_CHANNELS else "US"
            )
            phy_mode = HeMode(bw=channel_bandwidth)
            ap.configure_wifi(
                AccessPointConfig(
                    radios=[
                        RadioConfig(
                            channel=BssChannel(
                                band=band,
                                number=channel,
                                phy_mode=phy_mode,
                            ),
                            country=country,
                            bss_settings=[
                                BssSettings(
                                    ssid=ssid,
                                    password=password,
                                    security=security_mode,
                                )
                            ],
                        )
                    ]
                )
            )
            if not setup_iperf:
                return None
            # Ensure base-class iperf controller registration, then bind to this
            # specific AP's server (which may differ from self.openwrt_ap in
            # multi-AP testbeds).
            await self._ensure_iperf_server()
            iperf_server = ap.iperf_server
            iperf_server.start()
            self._started_iperf_servers.add(iperf_server)
            return iperf_server

        if isinstance(ap, AccessPoint):
            setup_ap(
                access_point=ap,
                profile_name="whirlwind",
                channel=channel,
                ssid=ssid,
                vht_bandwidth=channel_bandwidth,
                security=DeprecatedSecurity(
                    security_mode=ConfigMapper.to_hostapd_security(
                        security_mode
                    ),
                    password=password,
                ),
                force_wmm=True,  # Gets maximum speed in 802.11ac
                setup_bridge=setup_iperf,  # Necessary for the separate iperf server
            )
            if not setup_iperf:
                return None
            iperf_server = await self._ensure_iperf_server()
            iperf_server.start()
            self._started_iperf_servers.add(iperf_server)
            return iperf_server

        raise signals.TestError(f"Unsupported AP controller: {type(ap)}")

    async def _connect_and_wait_for_ipv4(
        self,
        ap: OpenWrtAP | AccessPoint,
        *,
        band: Band,
        channel: int,
        channel_bandwidth: Literal[20, 40, 80, 160],
        security_mode: Security,
        setup_iperf: bool,
    ) -> tuple[wlan_core.ClientIface, MacAddress, IPv4Address, str | None]:
        iface = await self.phy.create_client_iface()
        ssid = AccessPointConfig.random_string(8)
        password = throughput_utils.generate_password(security_mode)

        iperf_server = await self._configure_ap(
            ap,
            band=band,
            channel=channel,
            channel_bandwidth=channel_bandwidth,
            security_mode=security_mode,
            ssid=ssid,
            password=password,
            setup_iperf=setup_iperf,
        )

        await iface.scan_and_connect(
            ssid=ssid,
            password=password,
            security=security_mode.to_fidl_wlan_internal(),
            channels=[channel],
        )

        iperf_server_address: str | None
        if iperf_server is not None:
            if not isinstance(ap, OpenWrtAP):
                # Necessary while the iperf server is separate from the AP
                iperf_server.renew_test_interface_ip_address()
            iperf_server_address = iperf_server.get_addr()
        else:
            iperf_server_address = None

        # Wait for IP routing to settle before running traffic
        netstack_iface = await self.dut.netstack.wait_for_interface(
            PortClass.WLAN_CLIENT
        )
        dut_mac = await iface.get_mac_address()
        asserts.assert_equal(netstack_iface.mac, dut_mac)
        dut_ipv4 = await self.dut.netstack.wait_for_ipv4_addr(
            netstack_iface.id_
        )

        return iface, dut_mac, dut_ipv4, iperf_server_address

    async def _run_empty_scan_when_ap_stopped(
        self, profile: QualificationProfile
    ) -> None:
        """Verifies shield-box RF isolation with all APs stopped."""
        self._get_profile_aps(profile)
        self._stop_all_aps()
        iface = await self.phy.create_client_iface()
        scan_results = await iface.passive_scan()
        detected: list[tuple[str, int, int]] = [
            (ssid, bss.primary.number, bss.rssi_dbm)
            for ssid in sorted(scan_results)
            for bss in scan_results[ssid]
        ]
        formatted = [f"{ssid}(ch{ch}:{rssi}dBm)" for ssid, ch, rssi in detected]
        if detected:
            logger.info(
                "Stopped-AP passive scan detected %d BSS(es): %s",
                len(detected),
                formatted,
            )
        violations = [
            f"{ssid}(ch{ch}:{rssi}dBm)"
            for ssid, ch, rssi in detected
            if rssi > profile.max_intrusion_rssi_dbm
        ]
        asserts.assert_false(
            violations,
            f"Expected all scan results <= {profile.max_intrusion_rssi_dbm} dBm "
            f"with AP stopped (shield box isolation), got {len(violations)} "
            f"exceeding threshold: {violations}",
        )

    async def run_channel_qualification(
        self, profile: QualificationProfile, test: throughput_utils.TestParams
    ) -> None:
        aps = self._get_profile_aps(profile)
        for i, ap in enumerate(aps):
            try:
                if profile.phy_target_ratio is not None:
                    await self._run_channel_qualification_on_ap(
                        profile,
                        test,
                        ap,
                        ap_name=f"ap{i}",
                        is_primary_ap=(i == 0),
                        phy_target_ratio=profile.phy_target_ratio,
                    )
                else:
                    await self._run_channel_qualification_rf_only(
                        profile, test, ap
                    )
            finally:
                # Silence the previous AP before testing the next one in
                # multi-AP testbeds; single-AP cleanup runs in teardown_test.
                if len(aps) > 1:
                    _stop_ap(ap)
                await self.dut.wlan_core.destroy_all_ifaces()

    async def _run_channel_qualification_rf_only(
        self,
        profile: QualificationProfile,
        test: throughput_utils.TestParams,
        ap: OpenWrtAP | AccessPoint,
    ) -> None:
        iface, dut_mac, dut_ipv4, _ = await self._connect_and_wait_for_ipv4(
            ap,
            band=test.band,
            channel=test.channel,
            channel_bandwidth=test.channel_bandwidth,
            security_mode=test.security_mode,
            setup_iperf=False,
        )
        # Ping from the AP before each sample to drive bidirectional frames
        # without an iperf bridge so both endpoints refresh their smoothed RSSI
        # estimates instead of reporting stale beacon-only values.
        samples: list[throughput_utils.LinkMetricSample] = []
        for _ in range(RF_ONLY_SAMPLE_COUNT):
            await asyncio.to_thread(
                ap.ping, str(dut_ipv4), count=RF_ONLY_PING_COUNT, timeout_sec=1
            )
            samples.append(
                await throughput_utils.measure_link_metrics(
                    ap,
                    dut_mac,
                    test.band,
                    lambda: throughput_utils.sample_dut_link_metrics(iface),
                    require_phy_rates=False,
                )
            )
        summary = throughput_utils.LinkMetricSummary.from_samples(samples)
        logger.info(
            "RF-only (%s ch%d): %s",
            throughput_utils.format_band(test.band),
            test.channel,
            summary.format_summary(),
        )
        _assert_rf_link_metrics(
            summary.to_link_metrics_dict(),
            label="Ping",
            band=test.band,
            thresholds=profile.rf_thresholds,
        )

    async def _run_channel_qualification_on_ap(
        self,
        profile: QualificationProfile,
        test: throughput_utils.TestParams,
        ap: OpenWrtAP | AccessPoint,
        ap_name: str,
        is_primary_ap: bool,
        phy_target_ratio: float,
    ) -> None:
        openwrt_ap = ap if isinstance(ap, OpenWrtAP) else None
        legacy_ap = ap if isinstance(ap, AccessPoint) else None

        (
            iface,
            dut_mac,
            _,
            iperf_server_address,
        ) = await self._connect_and_wait_for_ipv4(
            ap,
            band=test.band,
            channel=test.channel,
            channel_bandwidth=test.channel_bandwidth,
            security_mode=test.security_mode,
            setup_iperf=True,
        )
        assert iperf_server_address is not None

        dut_board = self.dut.board.lower()
        dut_phy_caps = throughput_utils.get_dut_phy_caps(dut_board)
        ap_phy_caps = throughput_utils.resolve_ap_phy_caps(ap)
        max_phy_mbps = throughput_utils.theoretical_max_phy_mbps(
            dut_phy_caps,
            ap_phy_caps,
            test.band,
            test.channel_bandwidth,
        )

        measurements = await throughput_utils.run_iperf_measurements(
            iperf_server_address=iperf_server_address,
            openwrt_ap=openwrt_ap,
            access_point=legacy_ap,
            dut_mac=dut_mac,
            band=test.band,
            channel_bandwidth=test.channel_bandwidth,
            max_phy_mbps=max_phy_mbps,
            run_iperf_client=self._run_iperf_client,
            sample_dut_metrics=lambda: throughput_utils.sample_dut_link_metrics(
                iface
            ),
            phy_target_ratio=phy_target_ratio,
        )

        self._ensure_reporter(phy_target_ratio).record_test_case(
            test, measurements, ap_name=ap_name, is_primary_ap=is_primary_ap
        )

        failure_messages: list[str] = []
        try:
            throughput_utils.assert_phy_rate_targets(
                measurements,
                max_phy_mbps,
                dut_board,
                target_ratio=phy_target_ratio,
            )
        except signals.TestFailure as e:
            failure_messages.append(str(e))

        try:
            _assert_rf_qualification_metrics(
                measurements,
                band=test.band,
                thresholds=profile.rf_thresholds,
            )
        except signals.TestFailure as e:
            failure_messages.append(str(e))

        if failure_messages:
            raise signals.TestFailure("\n\n".join(failure_messages))

    def _get_band_attenuators(
        self, ap: OpenWrtAP | AccessPoint, band: Band
    ) -> Sequence[Attenuator]:
        ap_controller_type = (
            "OpenWrtAP" if isinstance(ap, OpenWrtAP) else "AccessPoint"
        )
        port_key = (
            "attenuator_ports_wifi_2g"
            if band == Band.BAND_2G
            else "attenuator_ports_wifi_5g"
        )
        ap_configs = self.controller_configs.get(ap_controller_type, [])
        if not ap_configs or not (atten_cfg := ap_configs[0].get("Attenuator")):
            raise signals.TestError(
                f"No Attenuator port mapping configured under {ap_controller_type}"
            )
        band_attens = get_attenuators_for_device(
            atten_cfg,
            self.attenuators,
            port_key,
        )
        if not band_attens:
            raise signals.TestError(
                f"No attenuators resolved for {port_key} in {atten_cfg}"
            )
        return band_attens

    async def _run_attenuator_linearity(
        self, profile: QualificationProfile, band: Band, channel: int
    ) -> None:
        """Steps programmable attenuators and verifies AP and DUT RSSI track linearly."""
        if not self.attenuators:
            raise signals.TestError(
                "Attenuator linearity test requires at least one attenuator"
            )
        ap = self._get_profile_aps(profile)[0]

        band_attens = self._get_band_attenuators(ap, band)
        max_supported_atten = min(a.get_max_atten() for a in band_attens)
        steps = ATTENUATOR_LINEARITY_STEPS_DB
        asserts.assert_greater_equal(
            max_supported_atten,
            max(steps),
            f"Attenuator max {max_supported_atten} dB < required {max(steps)} dB",
        )

        (
            iface,
            dut_mac,
            _,
            iperf_server_address,
        ) = await self._connect_and_wait_for_ipv4(
            ap,
            band=band,
            channel=channel,
            # Use 20 MHz and 1 Mbps UDP below so the link stays up at 35 dB
            # attenuation without rate-adaptation stalls.
            channel_bandwidth=20,
            security_mode=SecurityWpa2(),
            setup_iperf=True,
        )
        assert iperf_server_address is not None

        # Measure AP and DUT RSSI at each attenuation step under light UDP
        # traffic so both endpoints refresh their RSSI estimates.
        step_results: list[tuple[int, float, float]] = []
        for atten_db in steps:
            for attn in band_attens:
                attn.set_atten(atten_db)
            # Allow attenuator hardware to settle and AGC/RSSI averages to adjust.
            await asyncio.sleep(2.0)

            iperf_task = asyncio.create_task(
                self._run_iperf_client(
                    [
                        "--client",
                        iperf_server_address,
                        "--time",
                        "3",
                        "--udp",
                        "--bandwidth",
                        "1M",
                        "--json",
                    ]
                )
            )
            ap_rssis: list[int] = []
            dut_rssis: list[int] = []
            try:
                for _ in range(2):
                    await asyncio.wait([iperf_task], timeout=1.0)
                    if iperf_task.done():
                        break
                    sample = await throughput_utils.measure_link_metrics(
                        ap,
                        dut_mac,
                        band,
                        lambda: throughput_utils.sample_dut_link_metrics(iface),
                        require_phy_rates=False,
                    )
                    assert sample.ap_rssi is not None
                    assert sample.dut_rssi is not None
                    ap_rssis.append(sample.ap_rssi)
                    dut_rssis.append(sample.dut_rssi)
                iperf_output = await iperf_task
            finally:
                if not iperf_task.done():
                    iperf_task.cancel()
                await asyncio.gather(iperf_task, return_exceptions=True)

            iperf_data = throughput_utils.parse_iperf_json(iperf_output)
            udp_sum = iperf_data.get("end", {}).get("sum", {})
            packets = udp_sum.get("packets")
            lost_percent = udp_sum.get("lost_percent")
            if packets is None or lost_percent is None:
                raise signals.TestError(
                    f"Missing UDP summary in iperf3 JSON at {atten_db} dB: {iperf_data}"
                )
            asserts.assert_greater(
                packets,
                0,
                f"Expected UDP packets transmitted at {atten_db} dB attenuation",
            )
            asserts.assert_less(
                lost_percent,
                100.0,
                f"100% UDP packet loss at {atten_db} dB attenuation; RSSI may be stale",
            )
            asserts.assert_true(
                ap_rssis and dut_rssis,
                f"Expected at least one RSSI sample at {atten_db} dB attenuation",
            )

            ap_avg = round(sum(ap_rssis) / len(ap_rssis), 1)
            dut_avg = round(sum(dut_rssis) / len(dut_rssis), 1)
            logger.info(
                "Attenuator linearity (%s ch%d) @ %d dB: AP RSSI=%.1f dBm, DUT RSSI=%.1f dBm",
                throughput_utils.format_band(band),
                channel,
                atten_db,
                ap_avg,
                dut_avg,
            )
            step_results.append((atten_db, ap_avg, dut_avg))

        failures: list[str] = []
        for (atten_a, ap_a, dut_a), (
            atten_b,
            ap_b,
            dut_b,
        ) in itertools.pairwise(step_results):
            expected_drop = atten_b - atten_a
            for endpoint, rssi_a, rssi_b in (
                ("AP", ap_a, ap_b),
                ("DUT", dut_a, dut_b),
            ):
                measured_drop = rssi_a - rssi_b
                if (
                    abs(measured_drop - expected_drop)
                    > ATTENUATOR_LINEARITY_TOLERANCE_DB
                ):
                    failures.append(
                        f"{endpoint} RSSI drop {atten_a}->{atten_b} dB: "
                        f"measured {measured_drop:.1f} dB "
                        f"({rssi_a:.1f} -> {rssi_b:.1f} dBm), expected "
                        f"{expected_drop} +/- {ATTENUATOR_LINEARITY_TOLERANCE_DB:.1f} dB"
                    )

        if failures:
            raise signals.TestFailure(
                "Attenuator linearity check failed:\n" + "\n".join(failures)
            )

    # Channel matrix covers 2.4 GHz (low/mid/high) and 5 GHz U-NII sub-bands
    # plus 20 MHz band-edge anchors (b/573545021). Legacy Whirlwind APs do not
    # enable ieee80211h/DFS and time out on CAC, so Whirlwind profiles omit DFS
    # channels (52, 100, 132).

    # --- whirlwind_no_iperf_no_atten ---

    async def test_whirlwind_no_iperf_no_atten_empty_scan(self) -> None:
        await self._run_empty_scan_when_ap_stopped(WHIRLWIND_RF_ONLY_PROFILE)

    async def test_whirlwind_no_iperf_no_atten_ch1_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_2G, 1, 20)

    async def test_whirlwind_no_iperf_no_atten_ch6_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_2G, 6, 20)

    async def test_whirlwind_no_iperf_no_atten_ch11_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_2G, 11, 20)

    async def test_whirlwind_no_iperf_no_atten_ch36_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_5G, 36, 20)

    async def test_whirlwind_no_iperf_no_atten_ch36_80mhz(self) -> None:
        await self._run_channel(WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_5G, 36, 80)

    async def test_whirlwind_no_iperf_no_atten_ch149_80mhz(self) -> None:
        await self._run_channel(
            WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_5G, 149, 80
        )

    async def test_whirlwind_no_iperf_no_atten_ch165_20mhz(self) -> None:
        await self._run_channel(
            WHIRLWIND_RF_ONLY_PROFILE, Band.BAND_5G, 165, 20
        )

    # --- whirlwind_iperf_no_atten ---

    async def test_whirlwind_iperf_no_atten_empty_scan(self) -> None:
        await self._run_empty_scan_when_ap_stopped(WHIRLWIND_IPERF_PROFILE)

    async def test_whirlwind_iperf_no_atten_ch1_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 1, 20)

    async def test_whirlwind_iperf_no_atten_ch6_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 6, 20)

    async def test_whirlwind_iperf_no_atten_ch11_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 11, 20)

    async def test_whirlwind_iperf_no_atten_ch36_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 36, 20)

    async def test_whirlwind_iperf_no_atten_ch36_80mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 36, 80)

    async def test_whirlwind_iperf_no_atten_ch149_80mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 149, 80)

    async def test_whirlwind_iperf_no_atten_ch165_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 165, 20)

    # --- whirlwind_iperf_atten ---

    async def test_whirlwind_iperf_atten_empty_scan(self) -> None:
        await self._run_empty_scan_when_ap_stopped(WHIRLWIND_IPERF_PROFILE)

    async def test_whirlwind_iperf_atten_ch1_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 1, 20)

    async def test_whirlwind_iperf_atten_ch6_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 6, 20)

    async def test_whirlwind_iperf_atten_ch11_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 11, 20)

    async def test_whirlwind_iperf_atten_ch36_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 36, 20)

    async def test_whirlwind_iperf_atten_ch36_80mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 36, 80)

    async def test_whirlwind_iperf_atten_ch149_80mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 149, 80)

    async def test_whirlwind_iperf_atten_ch165_20mhz(self) -> None:
        await self._run_channel(WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 165, 20)

    async def test_whirlwind_iperf_atten_linearity_2g_ch1(self) -> None:
        await self._run_attenuator_linearity(
            WHIRLWIND_IPERF_PROFILE, Band.BAND_2G, 1
        )

    async def test_whirlwind_iperf_atten_linearity_5g_ch149(self) -> None:
        await self._run_attenuator_linearity(
            WHIRLWIND_IPERF_PROFILE, Band.BAND_5G, 149
        )

    # --- openwrt_no_atten ---

    async def test_openwrt_no_atten_empty_scan(self) -> None:
        await self._run_empty_scan_when_ap_stopped(OPENWRT_PROFILE)

    async def test_openwrt_no_atten_ch1_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 1, 20)

    async def test_openwrt_no_atten_ch6_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 6, 20)

    async def test_openwrt_no_atten_ch11_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 11, 20)

    async def test_openwrt_no_atten_ch36_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 36, 20)

    async def test_openwrt_no_atten_ch36_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 36, 80)

    async def test_openwrt_no_atten_ch52_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 52, 80)

    async def test_openwrt_no_atten_ch100_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 100, 80)

    async def test_openwrt_no_atten_ch132_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 132, 80)

    async def test_openwrt_no_atten_ch149_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 149, 80)

    async def test_openwrt_no_atten_ch165_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 165, 20)

    # --- openwrt_atten ---

    async def test_openwrt_atten_empty_scan(self) -> None:
        await self._run_empty_scan_when_ap_stopped(OPENWRT_PROFILE)

    async def test_openwrt_atten_ch1_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 1, 20)

    async def test_openwrt_atten_ch6_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 6, 20)

    async def test_openwrt_atten_ch11_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_2G, 11, 20)

    async def test_openwrt_atten_ch36_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 36, 20)

    async def test_openwrt_atten_ch36_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 36, 80)

    async def test_openwrt_atten_ch52_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 52, 80)

    async def test_openwrt_atten_ch100_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 100, 80)

    async def test_openwrt_atten_ch132_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 132, 80)

    async def test_openwrt_atten_ch149_80mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 149, 80)

    async def test_openwrt_atten_ch165_20mhz(self) -> None:
        await self._run_channel(OPENWRT_PROFILE, Band.BAND_5G, 165, 20)

    async def test_openwrt_atten_linearity_2g_ch1(self) -> None:
        await self._run_attenuator_linearity(OPENWRT_PROFILE, Band.BAND_2G, 1)

    async def test_openwrt_atten_linearity_5g_ch149(self) -> None:
        await self._run_attenuator_linearity(OPENWRT_PROFILE, Band.BAND_5G, 149)


if __name__ == "__main__":
    test_runner.main()
