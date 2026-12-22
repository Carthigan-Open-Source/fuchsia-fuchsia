# Copyright 2025 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import itertools
import logging
from dataclasses import dataclass
from datetime import timedelta
from enum import StrEnum, auto, unique
from typing import Literal

import fuchsia_wlan_base_test
from attenuator import (
    Attenuator,
    get_attenuators_for_device,
)
from honeydew.affordances.connectivity.netstack.errors import (
    NetstackError,
)
from honeydew.affordances.connectivity.netstack.types import PortClass
from honeydew.affordances.connectivity.wlan.core import wlan_core
from honeydew.affordances.connectivity.wlan.errors import (
    WlanError,
)
from honeydew.affordances.connectivity.wlan.utils.types import (
    KNOWN_COUNTRY_CODES,
)
from honeydew.typing.custom_types import MacAddress
from iperf.iperf_server import IPerfServerOverSsh
from legacy_access_point.access_point import AccessPoint
from legacy_access_point.ap_lib.hostapd_ap_preset import create_ap_preset
from legacy_access_point.ap_lib.hostapd_security import (
    Security as HostapdSecurity,
)
from libs.validation import MapValidator
from mobly import asserts, signals, test_runner
from mobly.config_parser import TestRunConfig
from openwrt_access_point import OpenWrtAP
from openwrt_access_point.lib.access_point_config import (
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
from wlan_test_utils import rvr_utils, throughput_utils

logger = logging.getLogger(__name__)

REPORTING_SPEED_UNITS = rvr_utils.REPORTING_SPEED_UNITS


@unique
class TrafficDirection(StrEnum):
    RX = auto()
    TX = auto()


@unique
class IPVersion(StrEnum):
    V4 = "ipv4"


@dataclass(frozen=True)
class TestParams:
    band: Band
    security: Security
    password: str | None
    ip_version: IPVersion
    direction: TrafficDirection


class RvrTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Tests running WLAN RvR.

    Test Bed Requirement:
    * One Fuchsia device
    * One Access Point
    * One attenuator
    * One Linux iPerf Server
    """

    phy: wlan_core.Phy
    iperf_server: IPerfServerOverSsh
    attenuators: list[Attenuator]
    attenuators_2g: list[Attenuator]
    attenuators_5g: list[Attenuator]
    dut_board: str
    reporter: rvr_utils.RvrReporter

    def __init__(self, configs: TestRunConfig) -> None:
        super().__init__(configs)

        params = MapValidator(self.user_params["rvr_settings"])
        self.starting_attn = params.get(int, "starting_attn", 0)
        self.ending_attn = params.get(int, "ending_attn", 95)
        self.step_size_in_db = params.get(int, "step_size_in_db", 1)
        self.dwell_time_in_secs = params.get(int, "dwell_time_in_secs", 10)

        self.reverse_rvr_after_forward = params.get(
            bool, "reverse_rvr_after_forward", False
        )
        self.iperf_flags = params.get(str, "iperf_flags", "-i 1")

    async def pre_run(self) -> None:
        test_params: list[TestParams] = []
        security = SecurityWpa2()

        for band, direction in itertools.product(Band, TrafficDirection):
            password = AccessPointConfig.random_string(20)
            test_params.append(
                TestParams(
                    band,
                    security,
                    password,
                    IPVersion.V4,
                    direction,
                )
            )

        def generate_test_name(t: TestParams) -> str:
            # TODO(http://b/303659781): Keep mode in sync with hostapd.
            mode = "11n" if t.band is Band.BAND_2G else "11ac"
            frequency = "20mhz" if t.band is Band.BAND_2G else "80mhz"
            # Map OpenWrt security to hostapd security string to match legacy test name format
            security = ConfigMapper.to_hostapd_security(t.security)
            return (
                f"test_rvr_{mode}_{t.band.lower()}_{frequency}_{security}_"
                f"{t.direction}_{t.ip_version}"
            )

        self.generate_tests(
            self._test_rvr, generate_test_name, [(p,) for p in test_params]
        )

    async def setup_class(self) -> None:
        await super().setup_class()

        if self.openwrt_ap is None and self.access_point is None:
            raise signals.TestError("Requires at least one access point")

        self.phy = await self.dut.wlan_core.ensure_single_phy()
        await self.phy.set_country(
            KNOWN_COUNTRY_CODES["UNITED_STATES_OF_AMERICA"]
        )
        self.iperf_server = await self.setup_iperf_server()

        if not self.attenuators:
            raise signals.TestError("Requires at least one attenuator")

        ap_controller_type = (
            "OpenWrtAP" if self.openwrt_ap is not None else "AccessPoint"
        )
        self.attenuators_2g = get_attenuators_for_device(
            self.controller_configs[ap_controller_type][0].get(
                "Attenuator", []
            ),
            self.attenuators,
            "attenuator_ports_wifi_2g",
        )
        self.attenuators_5g = get_attenuators_for_device(
            self.controller_configs[ap_controller_type][0].get(
                "Attenuator", []
            ),
            self.attenuators,
            "attenuator_ports_wifi_5g",
        )

        self.dut_board = self.dut.board.lower()
        self.reporter = rvr_utils.RvrReporter(
            self.log_path,
            publish_fuchsiaperf=True,
            fuchsiaperf_suite_name=rvr_utils.FUCHSIAPERF_SUITE_NAME,
        )
        self.reporter.write_initial_json()

    async def setup_test(self) -> None:
        await super().setup_test()
        self.iperf_server.start()
        await self.dut.wlan_core.destroy_all_ifaces()
        if self.access_point is not None:
            self.access_point.stop_all_aps()

    async def teardown_test(self) -> None:
        self.iperf_server.stop()
        await self.dut.wlan_core.destroy_all_ifaces()
        if self.access_point is not None:
            self.access_point.stop_all_aps()
        await super().teardown_test()

    async def teardown_class(self) -> None:
        try:
            self.reporter.finalize_reports()
        finally:
            await super().teardown_class()

    async def _wait_for_dut_ip(self, ip_version: IPVersion) -> None:
        netstack_iface = await self.dut.netstack.wait_for_interface(
            PortClass.WLAN_CLIENT
        )
        if ip_version is IPVersion.V4:
            await self.dut.netstack.wait_for_ipv4_addr(netstack_iface.id_)

    def _restart_iperf_server(self) -> None:
        logger.info("Restarting iPerf server")
        self.iperf_server.stop()
        self.iperf_server.start()

    @staticmethod
    def _is_server_busy_error(error: Exception) -> bool:
        return "the server is busy running a test" in str(error).lower()

    async def run_rvr(
        self,
        ssid: str,
        security: Security,
        password: str | None,
        band: Band,
        traffic_dir: TrafficDirection,
        ip_version: IPVersion,
    ) -> tuple[list[rvr_utils.RvrStepResult], rvr_utils.RvrSweepMetadata]:
        """Sets up and runs the RvR test.

        Args:
            ssid: The SSID for the client to associate to.
            security: Security of the AP.
            password: Password of the AP.
            band: 2g or 5g.
            traffic_dir: rx or tx, bi is not supported by iperf3.
            ip_version: ipv4 or ipv6.

        Returns:
            Tuple of per-step RvR results and sweep metadata.
        """
        ap: OpenWrtAP | AccessPoint | None = (
            self.openwrt_ap
            if self.openwrt_ap is not None
            else self.access_point
        )
        if ap is None:
            raise signals.TestError("Requires at least one access point")

        match band:
            case Band.BAND_2G:
                rvr_attenuators = self.attenuators_2g
            case Band.BAND_5G:
                rvr_attenuators = self.attenuators_5g

        for rvr_attenuator in rvr_attenuators:
            rvr_attenuator.set_atten(self.starting_attn)

        iface = await self.phy.create_client_iface()
        fidl_sec = security.to_fidl_wlan_internal()

        # Attempt association to the AP multiple times. This makes the test more
        # resilient to AP flakes that may result in the DUT not being able to
        # find the network in its scan results.
        associate_counter = 0
        associate_max_attempts = 3
        channel_bandwidth: Literal[20, 80] = 20 if band == Band.BAND_2G else 80
        target_channel = (
            band.default_channel
            if self.openwrt_ap is not None
            else ConfigMapper.to_hostapd_band(band).default_channel()
        )
        while associate_counter < associate_max_attempts:
            await iface.disconnect()

            if self.openwrt_ap is not None:
                channel = BssChannel(
                    band,
                    target_channel,
                    HeMode(bw=channel_bandwidth),
                )
                config = AccessPointConfig(
                    radios=[
                        RadioConfig.generate(
                            channel=channel,
                            bss_settings=[
                                BssSettings(
                                    ssid=ssid,
                                    security=security,
                                    password=password,
                                )
                            ],
                        )
                    ]
                )
                self.openwrt_ap.configure_wifi(config)
            elif self.access_point is not None:
                self.access_point.stop_all_aps()
                legacy_security = HostapdSecurity(
                    security_mode=ConfigMapper.to_hostapd_security(security),
                    password=password,
                )
                self.access_point.start_ap(
                    hostapd_config=create_ap_preset(
                        iface_wlan_2g=self.access_point.wlan_2g,
                        iface_wlan_5g=self.access_point.wlan_5g,
                        profile_name="whirlwind",
                        channel=target_channel,
                        ssid=ssid,
                        security=legacy_security,
                    ),
                    radvd_config=None,
                    setup_bridge=True,
                )

            try:
                await iface.scan_and_connect(
                    ssid=ssid,
                    password=password,
                    security=fidl_sec,
                    channels=[target_channel],
                )
                break
            except WlanError as e:
                logger.warning(
                    f"Association attempt {associate_counter + 1} failed: {e}"
                )
                associate_counter += 1
        else:
            asserts.fail(
                f"Unable to associate at starting attenuation: {self.starting_attn}"
            )

        await self._wait_for_dut_ip(ip_version)
        dut_mac = await iface.get_mac_address()
        if self.openwrt_ap is None:
            self.iperf_server.renew_test_interface_ip_address()
        iperf_server_ip_address = self.iperf_server.get_addr()

        max_phy_mbps = rvr_utils.resolve_max_phy_mbps(
            dut_board=self.dut_board,
            ap=ap,
            band=band,
            channel_bandwidth=channel_bandwidth,
        )
        direction: Literal["tx", "rx"] = (
            "tx" if traffic_dir is TrafficDirection.TX else "rx"
        )
        metadata = rvr_utils.RvrSweepMetadata(
            ap="ap0",
            security=ConfigMapper.to_hostapd_security(security).value,
            band=throughput_utils.format_band(band),
            channel=target_channel,
            channel_bandwidth=channel_bandwidth,
            direction=direction,
            phy_possible_mbps=max_phy_mbps,
        )

        results, dut_mac = await self.rvr_loop(
            iface=iface,
            ap=ap,
            band=band,
            dut_mac=dut_mac,
            traffic_dir=traffic_dir,
            rvr_attenuators=rvr_attenuators,
            iperf_server_ip_address=iperf_server_ip_address,
            ip_version=ip_version,
            ssid=ssid,
            security=security,
            password=password,
            channel=target_channel,
            sweep_phase=rvr_utils.SweepPhase.FORWARD,
        )
        if self.reverse_rvr_after_forward:
            reverse_results, dut_mac = await self.rvr_loop(
                iface=iface,
                ap=ap,
                band=band,
                dut_mac=dut_mac,
                traffic_dir=traffic_dir,
                rvr_attenuators=rvr_attenuators,
                iperf_server_ip_address=iperf_server_ip_address,
                ip_version=ip_version,
                ssid=ssid,
                security=security,
                password=password,
                channel=target_channel,
                sweep_phase=rvr_utils.SweepPhase.REVERSE,
            )
            results = results + reverse_results

        return results, metadata

    async def rvr_loop(
        self,
        iface: wlan_core.ClientIface,
        ap: OpenWrtAP | AccessPoint,
        band: Band,
        dut_mac: MacAddress,
        traffic_dir: TrafficDirection,
        rvr_attenuators: list[Attenuator],
        iperf_server_ip_address: str,
        ip_version: IPVersion,
        ssid: str,
        security: Security,
        password: str | None,
        channel: int,
        sweep_phase: rvr_utils.SweepPhase,
    ) -> tuple[list[rvr_utils.RvrStepResult], MacAddress]:
        """The loop that goes through each attenuation level and runs the iperf
        throughput and link metric measurement.
        """
        reverse = sweep_phase is rvr_utils.SweepPhase.REVERSE
        starting_attn = self.starting_attn
        ending_attn = self.ending_attn
        step_size_in_db = self.step_size_in_db
        if reverse:
            starting_attn = self.ending_attn
            ending_attn = self.starting_attn
            step_size_in_db = step_size_in_db * -1
            await iface.disconnect()

        results: list[rvr_utils.RvrStepResult] = []
        current_dut_mac = dut_mac

        for step in range(starting_attn, ending_attn, step_size_in_db):
            try:
                for attenuator in rvr_attenuators:
                    logger.info(
                        f"Setting relative attenuation of {attenuator.instrument.address} "
                        f"to {step} dB"
                    )
                    attenuator.set_atten(step)
            except ValueError as e:
                logger.error(
                    f"{step} is beyond the max or min of the testbed "
                    f"attenuator's capability. Stopping. {e}"
                )
                break

            logger.info(f"Running iperf at relative attenuation of {step} dB")

            (
                throughput_mbps,
                link_metrics,
                current_dut_mac,
            ) = await self._run_iperf(
                iface=iface,
                ap=ap,
                band=band,
                dut_mac=current_dut_mac,
                traffic_dir=traffic_dir,
                iperf_server_ip_address=iperf_server_ip_address,
                ip_version=ip_version,
                ssid=ssid,
                security=security,
                password=password,
                channel=channel,
                reverse=reverse,
            )
            logger.info(
                f"Iperf traffic complete ({sweep_phase}). {traffic_dir} traffic "
                f"received at {throughput_mbps} {REPORTING_SPEED_UNITS} at "
                f"relative attenuation of {step} dB | {link_metrics.format_summary()}"
            )
            for line in link_metrics.format_sample_table():
                logger.debug(line)
            results.append(
                rvr_utils.RvrStepResult(
                    sweep_phase=sweep_phase,
                    relative_attn=step,
                    throughput_mbps=throughput_mbps,
                    link_metrics=link_metrics,
                )
            )

        return results, current_dut_mac

    async def _run_iperf(
        self,
        iface: wlan_core.ClientIface,
        ap: OpenWrtAP | AccessPoint,
        band: Band,
        dut_mac: MacAddress,
        traffic_dir: TrafficDirection,
        iperf_server_ip_address: str,
        ip_version: IPVersion,
        ssid: str,
        security: Security,
        password: str | None,
        channel: int,
        reverse: bool,
    ) -> tuple[float, throughput_utils.LinkMetricSummary, MacAddress]:
        empty_metrics = throughput_utils.LinkMetricSummary.from_samples([])
        status = await iface.status()
        if status.connected is None:
            if reverse:
                # In reverse mode, we're going from a high attenuation (weak
                # signal) to a low attenuation (strong signal). It's expected
                # that the DUT is not connected to the AP at the high
                # attenuation level(s), so if we're disconnected here, we
                # should try to associate.
                logger.info("Trying to associate")
                try:
                    await iface.scan_and_connect(
                        ssid=ssid,
                        password=password,
                        security=security.to_fidl_wlan_internal(),
                        channels=[channel],
                    )
                    logger.info("Successfully associated.")
                    try:
                        logger.debug("Getting DUT IP address")
                        await self._wait_for_dut_ip(ip_version)
                    except NetstackError:
                        logger.info(
                            f"Association succeeded, but unable to get DUT IP address. Marking a 0 {REPORTING_SPEED_UNITS} "
                            "for throughput. Skipping running traffic and disconnecting."
                        )
                        # Disconnect the DUT, so that we have a fresh attempt
                        # to get an IP at the next iteration of this reverse
                        # test.
                        await iface.disconnect()
                        return 0.0, empty_metrics, dut_mac
                    dut_mac = await iface.get_mac_address()
                    self._restart_iperf_server()
                except WlanError:
                    logger.info(
                        f"Association failed. Marking a 0 {REPORTING_SPEED_UNITS} "
                        "for throughput. Skipping running traffic."
                    )
                    return 0.0, empty_metrics, dut_mac
            else:
                logger.info(
                    f"Device no longer associated. Marking a 0 {REPORTING_SPEED_UNITS} "
                    "for throughput. Skipping running traffic."
                )
                return 0.0, empty_metrics, dut_mac

        logger.debug("Pinging iperf server from DUT")
        try:
            ping_result = await self.dut.netstack.ping(
                iperf_server_ip_address,
                interval=timedelta(milliseconds=100),
            )
            ping_ok = ping_result.any_pings_received
        except NetstackError as e:
            logger.debug(f"Ping failed with error: {e}")
            ping_ok = False

        if not ping_ok:
            logger.info(
                f'Iperf server "{iperf_server_ip_address}" is not pingable. '
                f"Marking a 0 {REPORTING_SPEED_UNITS} for throughput. "
                "Skipping running traffic."
            )
            return 0.0, empty_metrics, dut_mac

        logger.info(f'Iperf server "{iperf_server_ip_address}" is pingable.')

        match traffic_dir:
            case TrafficDirection.TX:
                logger.info(
                    f"Running traffic from DUT to iperf server ({iperf_server_ip_address})"
                )
            case TrafficDirection.RX:
                logger.info(
                    f"Running traffic from iperf server ({iperf_server_ip_address}) to DUT"
                )

        args = [
            "--client",
            iperf_server_ip_address,
            *self.iperf_flags.split(),
            "--time",
            str(self.dwell_time_in_secs),
            "--json",
        ]
        if traffic_dir is TrafficDirection.RX:
            args.append("--reverse")

        cmd = f"iperf3 {' '.join(args)}"
        iperf_timeout = float(self.dwell_time_in_secs * 2)
        max_attempts = 2
        output: str | None = None
        link_metrics = empty_metrics
        for attempt in range(max_attempts):
            try:
                (
                    output,
                    link_metrics,
                ) = await rvr_utils.run_iperf_with_link_metrics(
                    run_iperf_client=lambda: asyncio.to_thread(
                        self.dut.ffx.run_shell_cmd,
                        cmd=cmd,
                        timeout=iperf_timeout,
                        log_status_on_failure=False,
                    ),
                    dwell_time_secs=self.dwell_time_in_secs,
                    ap=ap,
                    dut_mac=dut_mac,
                    band=band,
                    sample_dut_metrics=lambda: throughput_utils.sample_dut_link_metrics(
                        iface, best_effort=True
                    ),
                )
                break
            except Exception as e:
                self._restart_iperf_server()
                if self._is_server_busy_error(e) and attempt < max_attempts - 1:
                    logger.warning(
                        "iPerf server was busy; retrying measurement once..."
                    )
                    continue
                logger.error(
                    f"Iperf traffic failed or timed out. Marking 0 {REPORTING_SPEED_UNITS} "
                    f"for throughput: {e}"
                )
                return 0.0, empty_metrics, dut_mac

        if not output:
            return 0.0, link_metrics, dut_mac

        try:
            throughput_mbps = rvr_utils.parse_iperf_tcp_mbps(output)
            return throughput_mbps, link_metrics, dut_mac
        except Exception as e:
            self._restart_iperf_server()
            logger.error(
                f"Failed to parse iPerf3 output. Marking 0 {REPORTING_SPEED_UNITS} "
                f"for throughput: {e}"
            )
            return 0.0, link_metrics, dut_mac

    async def _test_rvr(self, t: TestParams) -> None:
        ssid = AccessPointConfig.random_string(20)
        if self.access_point is not None:
            self.access_point.stop_all_aps()
        results, metadata = await self.run_rvr(
            ssid,
            security=t.security,
            password=t.password,
            band=t.band,
            traffic_dir=t.direction,
            ip_version=t.ip_version,
        )
        rvr_utils.write_csv_rvr_data(
            self.current_test_info.name,
            self.current_test_info.output_path,
            results,
        )
        self.reporter.record_test_case(
            test_name=self.current_test_info.name,
            metadata=metadata,
            results=results,
        )


if __name__ == "__main__":
    test_runner.main()
