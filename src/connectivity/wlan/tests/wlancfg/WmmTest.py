#!/usr/bin/env fuchsia-vendored-python
#
# Copyright 2025 The Fuchsia Authors
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import dataclasses
import logging
import operator
import time
import types
from collections.abc import Mapping
from typing import Any

import fuchsia_wlan_base_test
from honeydew.affordances.connectivity.wlan.utils import types as wlan_types
from iperf import iperf_server
from legacy_access_point import access_point as legacy_ap
from legacy_access_point.ap_lib import hostapd_constants
from mobly import asserts, signals, test_runner
from openwrt_access_point.lib import (
    access_point_config,
    access_point_config_mapper,
    capabilities,
    hostapd_options,
)
from wmm_testing import wmm_test_cases, wmm_transceiver

_DEFAULT_N_CAPABILITIES_20_MHZ = (
    capabilities.N_CAPABILITY_LDPC,
    capabilities.N_CAPABILITY_SHORT_GI_20,
    capabilities.N_CAPABILITY_TX_STBC,
    capabilities.N_CAPABILITY_RX_STBC1,
    capabilities.N_CAPABILITY_HT20,
)

_DEFAULT_BW_PERCENTAGE = 1.0
_DEFAULT_STREAM_TIMEOUT = 60.0
_DEFAULT_STREAM_TIME = 10
_STREAM_START_DELAY_SEC = 1.0

_OPERATORS = types.MappingProxyType(
    {
        ">": operator.gt,
        ">=": operator.ge,
        "<": operator.lt,
        "<=": operator.le,
        "==": operator.eq,
    }
)

_DEFAULT_WMM_PARAMS = (
    hostapd_options.WmmParams.DEFAULT_PHYS_11A_11G_11N_11AC_DEFAULT_PARAMS
)
_VI_ACM_WMM_PARAMS = _DEFAULT_WMM_PARAMS | hostapd_options.WmmAcm.VI


@dataclasses.dataclass(frozen=True)
class _WmmTestCase:
    name: str
    phases: Mapping[str, Mapping[str, Mapping[str, Any]]]
    wmm_parameters: hostapd_options.HostapdOptions = dataclasses.field(
        default_factory=_DEFAULT_WMM_PARAMS.copy
    )
    requires_secondary_sta: bool = False


_TEST_CASES = (
    # Single-station external traffic differentiation (STAUT high priority).
    _WmmTestCase(
        "test_single_station_external_staut_VO_ap_VI",
        wmm_test_cases.test_single_station_external_staut_VO_ap_VI,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_VO_ap_BE",
        wmm_test_cases.test_single_station_external_staut_VO_ap_BE,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_VO_ap_BK",
        wmm_test_cases.test_single_station_external_staut_VO_ap_BK,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_VI_ap_BE",
        wmm_test_cases.test_single_station_external_staut_VI_ap_BE,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_VI_ap_BK",
        wmm_test_cases.test_single_station_external_staut_VI_ap_BK,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BE_ap_BK",
        wmm_test_cases.test_single_station_external_staut_BE_ap_BK,
    ),
    # Single-station external traffic differentiation (STAUT low priority).
    _WmmTestCase(
        "test_single_station_external_staut_VI_ap_VO",
        wmm_test_cases.test_single_station_external_staut_VI_ap_VO,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BE_ap_VO",
        wmm_test_cases.test_single_station_external_staut_BE_ap_VO,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BK_ap_VO",
        wmm_test_cases.test_single_station_external_staut_BK_ap_VO,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BE_ap_VI",
        wmm_test_cases.test_single_station_external_staut_BE_ap_VI,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BK_ap_VI",
        wmm_test_cases.test_single_station_external_staut_BK_ap_VI,
    ),
    _WmmTestCase(
        "test_single_station_external_staut_BK_ap_BE",
        wmm_test_cases.test_single_station_external_staut_BK_ap_BE,
    ),
    # Single-station WFA external traffic differentiation.
    _WmmTestCase(
        "test_single_station_wfa_staut_BE_ap_VI_BE",
        wmm_test_cases.test_single_station_wfa_staut_BE_ap_VI_BE,
    ),
    # Single-station ACM bit conformance and AC parameter modification.
    _WmmTestCase(
        "test_single_station_acm_bit_on_VI",
        wmm_test_cases.test_single_station_acm_bit_on_VI,
        wmm_parameters=_VI_ACM_WMM_PARAMS,
    ),
    _WmmTestCase(
        "test_single_station_ac_param_degrade_VO",
        wmm_test_cases.test_single_station_ac_param_degrade_VO,
        wmm_parameters=hostapd_options.WmmParams.DEGRADED_VO,
    ),
    _WmmTestCase(
        "test_single_station_ac_param_degrade_VI",
        wmm_test_cases.test_single_station_ac_param_degrade_VI,
        wmm_parameters=hostapd_options.WmmParams.DEGRADED_VI,
    ),
    _WmmTestCase(
        "test_single_station_ac_param_improve_BE",
        wmm_test_cases.test_single_station_ac_param_improve_BE,
        wmm_parameters=hostapd_options.WmmParams.IMPROVE_BE,
    ),
    _WmmTestCase(
        "test_single_station_ac_param_improve_BK",
        wmm_test_cases.test_single_station_ac_param_improve_BK,
        wmm_parameters=hostapd_options.WmmParams.IMPROVE_BK,
    ),
    # Single-station internal traffic differentiation (STAUT concurrent ACs).
    _WmmTestCase(
        "test_internal_traffic_diff_staut_VO_VI",
        wmm_test_cases.test_internal_traffic_diff_staut_VO_VI,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_staut_VO_BE",
        wmm_test_cases.test_internal_traffic_diff_staut_VO_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_staut_VO_BK",
        wmm_test_cases.test_internal_traffic_diff_staut_VO_BK,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_staut_VI_BE",
        wmm_test_cases.test_internal_traffic_diff_staut_VI_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_staut_VI_BK",
        wmm_test_cases.test_internal_traffic_diff_staut_VI_BK,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_staut_BE_BK",
        wmm_test_cases.test_internal_traffic_diff_staut_BE_BK,
    ),
    # Single-station dual internal/external traffic differentiation.
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_VO_VI_ap_VI",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_VO_VI_ap_VI,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_VO_BE_ap_BE",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_VO_BE_ap_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_VO_BK_ap_BK",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_VO_BK_ap_BK,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_VI_BE_ap_BE",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_VI_BE_ap_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_VI_BK_ap_BK",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_VI_BK_ap_BK,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_dual_staut_BE_BK_ap_BK",
        wmm_test_cases.test_internal_traffic_diff_dual_staut_BE_BK_ap_BK,
    ),
    # Single-station WFA internal traffic differentiation.
    _WmmTestCase(
        "test_internal_traffic_diff_wfa_staut_VI_BE",
        wmm_test_cases.test_internal_traffic_diff_wfa_staut_VI_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_wfa_staut_VI_BE_ap_BE",
        wmm_test_cases.test_internal_traffic_diff_wfa_staut_VI_BE_ap_BE,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_wfa_staut_BE_BK_ap_BK",
        wmm_test_cases.test_internal_traffic_diff_wfa_staut_BE_BK_ap_BK,
    ),
    _WmmTestCase(
        "test_internal_traffic_diff_wfa_staut_VO_VI_ap_VI",
        wmm_test_cases.test_internal_traffic_diff_wfa_staut_VO_VI_ap_VI,
    ),
    # Two-station WFA cases.
    _WmmTestCase(
        "test_two_station_wfa_staut_BE_secondary_VI_BE",
        wmm_test_cases.test_two_station_wfa_staut_BE_secondary_VI_BE,
        requires_secondary_sta=True,
    ),
    _WmmTestCase(
        "test_two_station_wfa_staut_VI_secondary_BE",
        wmm_test_cases.test_two_station_wfa_staut_VI_secondary_BE,
        requires_secondary_sta=True,
    ),
    _WmmTestCase(
        "test_two_station_wfa_staut_BK_secondary_BE_BK",
        wmm_test_cases.test_two_station_wfa_staut_BK_secondary_BE_BK,
        requires_secondary_sta=True,
    ),
    _WmmTestCase(
        "test_two_station_wfa_staut_VI_secondary_VO_VI",
        wmm_test_cases.test_two_station_wfa_staut_VI_secondary_VO_VI,
        requires_secondary_sta=True,
    ),
    _WmmTestCase(
        "test_two_station_wfa_acm_bit_on_VI",
        wmm_test_cases.test_two_station_wfa_acm_bit_on_VI,
        wmm_parameters=_VI_ACM_WMM_PARAMS,
        requires_secondary_sta=True,
    ),
    _WmmTestCase(
        "test_two_station_wfa_ac_param_degrade_VI",
        wmm_test_cases.test_two_station_wfa_ac_param_degrade_VI,
        wmm_parameters=hostapd_options.WmmParams.DEGRADED_VI,
        requires_secondary_sta=True,
    ),
)


def _eval_operator(
    operator_string: str,
    actual_value: float,
    expected_value: float,
    max_bw: float,
    rel_tolerance: float = 0,
    abs_tolerance: float = 0,
    max_bw_rel_tolerance: float = 0,
) -> bool:
    """Evaluates a bandwidth inequality within relative and absolute tolerances."""
    if _OPERATORS[operator_string](actual_value, expected_value):
        return True
    accepted_error = max(
        expected_value * rel_tolerance,
        abs_tolerance,
        max_bw * max_bw_rel_tolerance,
    )
    return abs(actual_value - expected_value) <= accepted_error


def _get_received_rate_mbps(
    iperf_result: iperf_server.IPerfResult,
) -> float | None:
    """Returns received throughput in Mibit/s for a stream.

    iperf3 UDP client JSON sets end.sum.bits_per_second from bytes sent rather
    than bytes received (esnet/iperf#754); scale it by the delivered packet
    fraction reported by the server in end.sum.
    """
    if iperf_result.error is not None:
        logging.warning("iperf3 stream reported error: %s", iperf_result.error)
        return None
    if (receive_rate := iperf_result.avg_receive_rate) is not None:
        return receive_rate
    avg_rate = iperf_result.avg_rate
    udp_sum = iperf_result.get_json().get("end", {}).get("sum")
    if avg_rate is None or not udp_sum:
        return avg_rate
    packets = int(udp_sum.get("packets", 0))
    lost_packets = int(udp_sum.get("lost_packets", 0))
    if packets > 0:
        return avg_rate * max(0, packets - lost_packets) / packets
    return avg_rate


class WmmTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Tests WMM QoS functionality on Fuchsia WLAN client stations."""

    async def pre_run(self) -> None:
        self.generate_tests(
            test_logic=self._run_wmm_test,
            name_func=lambda case: case.name,
            arg_sets=tuple((case,) for case in _TEST_CASES),
        )

    async def setup_class(self) -> None:
        self.wmm_transceivers: list[wmm_transceiver.WmmTransceiver] = []
        await super().setup_class()
        self.log = logging.getLogger()

        if self.openwrt_ap is not None:
            self.iperf_server = self.openwrt_ap.iperf_server
        elif self.access_point is not None:
            iperf_servers: list[iperf_server.IPerfServerOverSsh] = (
                await self.register_controller(iperf_server, required=False)
                or []
            )
            if not iperf_servers:
                raise signals.TestError(
                    "WmmTest with a legacy AccessPoint requires an "
                    "IPerfServer controller."
                )
            self.iperf_server = iperf_servers[0]
        else:
            raise signals.TestError(
                "WmmTest requires an OpenWrtAP or AccessPoint controller."
            )

        self.staut = wmm_transceiver.WmmTransceiver(
            "staut", wlan_device=self.dut
        )
        self.access_point_transceiver = wmm_transceiver.WmmTransceiver(
            "access_point", ssh_server=self.iperf_server
        )
        self.wmm_transceivers = [self.staut, self.access_point_transceiver]

        self.secondary_sta: wmm_transceiver.WmmTransceiver | None = None
        if len(self.fuchsia_devices) >= 2:
            self.secondary_sta = wmm_transceiver.WmmTransceiver(
                "secondary_sta", wlan_device=self.fuchsia_devices[1]
            )
            self.wmm_transceivers.append(self.secondary_sta)

        for tc in self.wmm_transceivers:
            if tc.wlan_device is not None:
                await tc.wlan_device.wlan_policy.set_country_code(
                    wlan_types.KNOWN_COUNTRY_CODES["UNITED_STATES_OF_AMERICA"]
                )
            await tc.cleanup(force_sweep=True)

        self.wmm_transceiver_map = {
            tc.identifier: tc for tc in self.wmm_transceivers
        }

    async def setup_test(self) -> None:
        await super().setup_test()
        for tc in self.wmm_transceivers:
            if tc.wlan_device is not None:
                await tc.wlan_device.wlan_policy.ensure_clean_state()
        if self.access_point is not None:
            self.access_point.stop_all_aps()

    async def teardown_test(self) -> None:
        for tc in self.wmm_transceivers:
            await tc.cleanup()
            if tc.wlan_device is not None:
                await tc.wlan_device.wlan_policy.ensure_clean_state()
        if self.access_point is not None:
            self.access_point.stop_all_aps()
        await super().teardown_test()

    def _start_ap_with_wmm_params(
        self, wmm_parameters: hostapd_options.HostapdOptions
    ) -> tuple[str, str]:
        """Configures an open 2.4 GHz HT20 WMM network and returns (ssid, subnet)."""
        ssid = access_point_config.AccessPointConfig.random_string(
            hostapd_constants.AP_SSID_LENGTH_2G
        )
        channel = hostapd_constants.AP_DEFAULT_CHANNEL_2G

        radio_config = access_point_config.RadioConfig(
            channel=access_point_config.BssChannel(
                band=access_point_config.Band.BAND_2G,
                number=channel,
                phy_mode=access_point_config.HtMode(bw=20),
            ),
            bss_settings=[
                access_point_config.BssSettings(
                    ssid=ssid,
                    security=access_point_config.SecurityOpen(),
                )
            ],
            n_capabilities=access_point_config.CapabilitySelection.CUSTOM(
                list(_DEFAULT_N_CAPABILITIES_20_MHZ)
            ),
            ac_capabilities=access_point_config.CapabilitySelection.DEFAULT(),
            custom_hostapd_options=wmm_parameters,
        )

        if self.openwrt_ap is not None:
            self.openwrt_ap.configure_wifi(
                access_point_config.AccessPointConfig(radios=[radio_config])
            )
            self.log.info("OpenWrt WMM network (%s) is up.", ssid)
            return ssid, self.openwrt_ap.default_subnet

        assert self.access_point is not None
        assert self.iperf_server is not None
        mapper = access_point_config_mapper.AccessPointConfigMapper
        self.log.info("Setting up WMM network: %s", ssid)
        legacy_ap.setup_ap(
            self.access_point,
            profile_name="whirlwind",
            channel=channel,
            ssid=ssid,
            n_capabilities=[
                mapper.to_hostapd_n_cap(cap)
                for cap in _DEFAULT_N_CAPABILITIES_20_MHZ
            ],
            ac_capabilities=None,
            additional_ap_parameters=mapper.to_legacy_params(radio_config),
            force_wmm=True,
            setup_bridge=True,
        )
        self.iperf_server.renew_test_interface_ip_address()
        self.log.info("WMM network (%s) is up.", ssid)
        return ssid, self.access_point._AP_2G_SUBNET_STR

    async def _associate_transceiver(
        self,
        transceiver: wmm_transceiver.WmmTransceiver,
        ssid: str,
    ) -> None:
        assert transceiver.wlan_device is not None
        security_type = access_point_config.SecurityOpen().to_fidl_wlan_policy()
        await transceiver.wlan_device.wlan_policy.save_network(
            ssid, security_type
        )
        await transceiver.wlan_device.wlan_policy.connect(ssid, security_type)
        self.log.info("WmmTransceiver %s associated.", transceiver.identifier)

    def _validate_streams_in_phase(
        self,
        phase_id: str,
        phase: Mapping[str, Mapping[str, Any]],
        phase_rates: Mapping[tuple[str, str], float | None],
        max_bw: float,
    ) -> bool:
        passed = True
        for stream_id, stream in phase.items():
            checks = stream.get("validation")
            if checks is None:
                continue
            actual_bw = phase_rates[(phase_id, stream_id)]
            if actual_bw is None:
                raise ConnectionError(
                    f"(Phase: {phase_id}, Stream: {stream_id}) - "
                    "Stream results show bandwidth: None"
                )
            for check in checks:
                operator_str = check["operator"]
                rel_tolerance = check.get("rel_tolerance", 0)
                abs_tolerance = check.get("abs_tolerance", 0)
                max_bw_rel_tolerance = check.get("max_bw_rel_tolerance", 0)
                bw_pct = check.get(
                    "bandwidth_percentage", _DEFAULT_BW_PERCENTAGE
                )

                if "bandwidth" in check:
                    comp_bw = check["bandwidth"]
                    expected_desc = (
                        f"explicit [{comp_bw}] x percentage [{bw_pct}]"
                    )
                elif "phase" in check and "stream" in check:
                    comp_phase_id = check["phase"]
                    comp_stream_id = check["stream"]
                    comp_bw = phase_rates[(comp_phase_id, comp_stream_id)]
                    if comp_bw is None:
                        raise ConnectionError(
                            f"(Phase: {comp_phase_id}, Stream: "
                            f"{comp_stream_id}) - Comparison stream results "
                            "show bandwidth: None"
                        )
                    expected_desc = (
                        f"{comp_phase_id}/{comp_stream_id} [{comp_bw:.2f}] "
                        f"x percentage [{bw_pct}]"
                    )
                elif "bandwidth" in stream:
                    comp_bw = stream["bandwidth"]
                    expected_desc = (
                        f"stream [{comp_bw}] x percentage [{bw_pct}]"
                    )
                else:
                    max_bw_pct = stream.get(
                        "max_bandwidth_percentage", _DEFAULT_BW_PERCENTAGE
                    )
                    comp_bw = max_bw * max_bw_pct
                    expected_desc = (
                        f"max [{max_bw:.2f}] x stream [{max_bw_pct}] "
                        f"x percentage [{bw_pct}]"
                    )

                expected_bw = comp_bw * bw_pct
                self.log.info(
                    "Validation - Stream: %s, Actual: %.2f, Operator: %s, "
                    "Expected: %.2f (%s), RelTol: %s, AbsTol: %s, MaxBwTol: %s",
                    stream_id,
                    actual_bw,
                    operator_str,
                    expected_bw,
                    expected_desc,
                    rel_tolerance,
                    abs_tolerance,
                    max_bw_rel_tolerance,
                )
                if _eval_operator(
                    operator_str,
                    actual_bw,
                    expected_bw,
                    max_bw,
                    rel_tolerance=rel_tolerance,
                    abs_tolerance=abs_tolerance,
                    max_bw_rel_tolerance=max_bw_rel_tolerance,
                ):
                    self.log.info(
                        "(Phase: %s, Stream: %s) - PASSES validation check.",
                        phase_id,
                        stream_id,
                    )
                else:
                    self.log.info(
                        "(Phase: %s, Stream: %s) - FAILS validation check.",
                        phase_id,
                        stream_id,
                    )
                    passed = False

        if passed:
            self.log.info(
                "(Phase %s) - All streams' validation criteria were met.",
                phase_id,
            )
        else:
            self.log.error(
                "(Phase %s) - At least one stream validation criterion was "
                "not met.",
                phase_id,
            )
        return passed

    async def _run_wmm_test(self, test_case: _WmmTestCase) -> None:
        if test_case.requires_secondary_sta:
            asserts.assert_is_not_none(
                self.secondary_sta, "No secondary station."
            )

        ssid, subnet = self._start_ap_with_wmm_params(test_case.wmm_parameters)

        used_ids = {
            endpoint
            for phase in test_case.phases.values()
            for stream in phase.values()
            for endpoint in (stream["transmitter_str"], stream["receiver_str"])
        }
        for tc in self.wmm_transceivers:
            if tc.identifier in used_ids and tc.wlan_device is not None:
                await self._associate_transceiver(tc, ssid)

        self.log.info("Determining link maximum bandwidth.")
        max_bw_stream = await self.staut.prepare_stream(
            receiver=self.access_point_transceiver,
            subnet=subnet,
            tag=f"{test_case.name}_max_bw",
        )
        try:
            max_bw_result = await max_bw_stream.run()
        finally:
            await max_bw_stream.close()
        max_bw = _get_received_rate_mbps(max_bw_result)
        if max_bw is None or max_bw <= 0:
            raise ConnectionError("Failed to determine link maximum bandwidth.")
        self.log.info("Link maximum bandwidth: %.2f Mb/s", max_bw)

        phase_rates: dict[tuple[str, str], float | None] = {}
        all_passed = True
        for phase_id, phase in test_case.phases.items():
            self.log.info("Setting up phase: %s", phase_id)
            prepared_streams: list[
                tuple[str, wmm_transceiver.PreparedStream]
            ] = []
            try:
                for stream_id, stream in phase.items():
                    transmitter = self.wmm_transceiver_map[
                        stream["transmitter_str"]
                    ]
                    receiver = self.wmm_transceiver_map[stream["receiver_str"]]
                    if "bandwidth" in stream:
                        bw = float(stream["bandwidth"])
                    elif "max_bandwidth_percentage" in stream:
                        bw = max_bw * float(stream["max_bandwidth_percentage"])
                    else:
                        raise ValueError(
                            f"Stream {stream_id} must specify bandwidth or "
                            "max_bandwidth_percentage."
                        )
                    prepared = await transmitter.prepare_stream(
                        receiver=receiver,
                        subnet=subnet,
                        tag=f"{test_case.name}_{phase_id}_{stream_id}",
                        access_category=stream.get("access_category"),
                        bandwidth=bw,
                        stream_time=stream.get("time", _DEFAULT_STREAM_TIME),
                    )
                    prepared_streams.append((stream_id, prepared))

                start_time = time.time() + _STREAM_START_DELAY_SEC
                stream_results = await asyncio.wait_for(
                    asyncio.gather(
                        *(
                            prepared.run(start_time=start_time)
                            for _, prepared in prepared_streams
                        )
                    ),
                    timeout=_DEFAULT_STREAM_TIMEOUT,
                )
            finally:
                for _, prepared in prepared_streams:
                    await prepared.close()

            for (stream_id, _), stream_result in zip(
                prepared_streams, stream_results, strict=True
            ):
                phase_rates[(phase_id, stream_id)] = _get_received_rate_mbps(
                    stream_result
                )

            phase_passed = self._validate_streams_in_phase(
                phase_id, phase, phase_rates, max_bw
            )
            all_passed = all_passed and phase_passed

        if all_passed:
            asserts.explicit_pass(
                "Validation criteria met for all streams in all phases."
            )
        else:
            asserts.fail(
                "At least one stream failed to meet validation criteria."
            )


if __name__ == "__main__":
    test_runner.main()
