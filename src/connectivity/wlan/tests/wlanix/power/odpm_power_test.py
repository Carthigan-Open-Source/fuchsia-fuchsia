# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""E2E Power Measurement Tests.

**Prerequisites:**
1. The target device must have On-Device Power Monitor (ODPM) hardware. These tests will fail immediately if ODPM is unavailable.
2. The WLAN chip must be on its own isolated power rail. This ensures that ODPM can isolate and measure the actual WLAN chip's power usage without interference from other components.

This test suite measures power usage using ODPM during various WLAN use cases. The primary goal is to evaluate the power profile
of device states, including Wi-Fi chip off, idle disconnected, active connections
with different levels of traffic, suspend mode, scanning, and firmware power saving modes.
"""

import asyncio
import datetime
import logging
import struct
import time
from collections.abc import Sequence

import fidl_fuchsia_wlan_wlanix as fidl_wlanix
import fuchsia_wlan_base_test
import openwrt_access_point
import wlanix_testing
from honeydew import errors
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import types as ffx_types
from honeydew.typing import custom_types
from honeydew.utils import deadline, power
from iperf import iperf_server
from mobly import asserts, signals, test_runner
from openwrt_access_point.lib import access_point_config
from reporting import metrics
from wlan_test_utils import odpm_utils
from wlanix_testing import sched_scan_utils

_LOGGER = logging.getLogger(__name__)

# ==============================================================================
# TEST CONFIGURATION & CONSTANTS
# ==============================================================================
# Power thresholds for various tested states
# TODO(https://fxbug.dev/576709859): These are currently overly safe thresholds to be adjusted in the future.
_BUDGET_ACTIVE_IDLE_W = 50.0
_BUDGET_SUSPEND_W = 50.0
_BUDGET_WLAN_TX_W = 50.0

# Durations for test scenarios and power sampling (in seconds).
_DURATION_IDLE_CONNECTION_SEC = 10
_DURATION_FW_POWER_MODE_OFF_SEC = 10
_DURATION_FW_SUSPEND_MODE_SEC = 10
_DURATION_WLAN_TX_SEC = 20
# Kept at 30s until async STA interface bringup settles deterministically.
_DURATION_IDLE_NOT_CONNECTED_SEC = 30
# Kept at 30s until async PHY power-down settles before tracing.
_DURATION_WIFI_OFF_SEC = 30
# Kept at 30s so PNO scanning averages across a full measurement window.
_DURATION_PNO_SCAN_SEC = 30
# Kept at 45s so fixed S3 suspend/resume transition overhead does not skew the mean.
_DURATION_SUSPEND_SEC = 45
_NUM_CONTINUOUS_SCANS = 5

# TODO(https://fxbug.dev/574511209): Remove once bcmdhd's interim 10s
# post-connect connectivity wake lease is removed.
_POST_CONNECT_WAKE_LEASE_SETTLE_SEC = 12.0

# Band configured on the AP for connected tests
_AP_BAND = access_point_config.Band.BAND_5G

# Maximum combined AP-side RX + TX traffic allowed during low-traffic connected
# power measurements. Leaves margin for occasional link-local ARP/NDP/mDNS
# frames while catching unintended background uploads (e.g., Cobalt/Timekeeper).
_LOW_TRAFFIC_MAX_BYTES = 8 * 1024
_LOW_TRAFFIC_MAX_PACKETS = 50

# ==============================================================================


def _require_traffic_counters(
    status: openwrt_access_point.StationStatus, label: str
) -> openwrt_access_point.StationTrafficCounters:
    if status.traffic_counters is None:
        raise signals.TestFailure(
            f"OpenWRT station status ({label}) is missing traffic counters."
        )
    return status.traffic_counters


def _assert_low_ap_traffic(
    before: openwrt_access_point.StationStatus,
    after: openwrt_access_point.StationStatus,
) -> None:
    before_counters = _require_traffic_counters(before, "before")
    after_counters = _require_traffic_counters(after, "after")

    if (
        before.connected_time_sec is not None
        and after.connected_time_sec is not None
        and after.connected_time_sec < before.connected_time_sec
    ):
        raise signals.TestFailure(
            "AP station connected_time_sec decreased during low-traffic "
            "measurement (station reassociated): "
            f"before={before.connected_time_sec}s, "
            f"after={after.connected_time_sec}s"
        )

    rx_bytes_delta = after_counters.rx_bytes - before_counters.rx_bytes
    rx_packets_delta = after_counters.rx_packets - before_counters.rx_packets
    tx_bytes_delta = after_counters.tx_bytes - before_counters.tx_bytes
    tx_packets_delta = after_counters.tx_packets - before_counters.tx_packets

    if (
        min(
            rx_bytes_delta,
            rx_packets_delta,
            tx_bytes_delta,
            tx_packets_delta,
        )
        < 0
    ):
        raise signals.TestFailure(
            "AP station traffic counters decreased during low-traffic "
            "measurement (station likely reassociated): "
            f"before={before_counters}, after={after_counters}"
        )

    total_bytes = rx_bytes_delta + tx_bytes_delta
    total_packets = rx_packets_delta + tx_packets_delta
    _LOGGER.info(
        "AP-side traffic during ODPM trace: "
        "rx=%d B (%d pkts), tx=%d B (%d pkts), total=%d B (%d pkts)",
        rx_bytes_delta,
        rx_packets_delta,
        tx_bytes_delta,
        tx_packets_delta,
        total_bytes,
        total_packets,
    )
    asserts.assert_less_equal(
        total_bytes,
        _LOW_TRAFFIC_MAX_BYTES,
        f"Unexpected WLAN traffic during low-traffic test: "
        f"{total_bytes} B (AP rx={rx_bytes_delta} B, tx={tx_bytes_delta} B) "
        f"exceeded {_LOW_TRAFFIC_MAX_BYTES} B",
    )
    asserts.assert_less_equal(
        total_packets,
        _LOW_TRAFFIC_MAX_PACKETS,
        f"Unexpected WLAN packet count during low-traffic test: "
        f"{total_packets} pkts (AP rx={rx_packets_delta}, tx={tx_packets_delta}) "
        f"exceeded {_LOW_TRAFFIC_MAX_PACKETS} pkts",
    )


class OdpmPowerTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Test suite for validating power states via wlanix and ODPM."""

    wlanix: wlanix_testing.Wlanix
    iface: wlanix_testing.StaIface | None = None
    _dut_mac: custom_types.MacAddress | None = None

    def _require_iface(self) -> wlanix_testing.StaIface:
        assert (
            self.iface is not None
        ), "STA interface must be initialized by setup_test()"
        return self.iface

    async def _set_display_power(self, power_on: bool) -> None:
        """Helper to power the display panel on or off."""
        state = "on" if power_on else "off"
        try:
            await asyncio.to_thread(
                self.dut.ffx.run_shell_cmd,
                f"display-tweak panel --power {state}",
                timeout=30,
                log_status_on_failure=False,
            )
        except errors.HoneydewError as e:
            _LOGGER.warning("Failed to set display power %s: %s", state, e)

    async def setup_class(self) -> None:
        """Initialize the DUT and Wlanix."""
        await super().setup_class()
        self.wlanix = wlanix_testing.Wlanix(self.dut)

    async def setup_test(self) -> None:
        await super().setup_test()
        # Ensure the device is fully awake. Turning the display on prevents the device
        # from starting in suspend or unexpectedly suspending mid-test due to inherited
        # screen-off states, which would artificially lower power measurements.
        await self._set_display_power(power_on=True)
        # Stop Wi-Fi first so each test starts from a clean PHY lease and STA
        # iface state. Clear stale handles before stopping Wi-Fi so teardown
        # skips removed interfaces if setup fails mid-way.
        self.iface = None
        self._dut_mac = None
        wifi_proxy = self.wlanix.get_wifi()
        (await wifi_proxy.stop()).unwrap()
        chip = await self.wlanix.ensure_single_chip()
        self.iface = await chip.create_sta_iface()
        # Ensure baseline firmware power-save state before each test, matching
        # the driver default and Android product behavior. A newly created
        # SmeClientIface in wlanix starts with suspend_mode_enabled=False and
        # power_save_enabled=False, so calling set_power_save(enable=True)
        # transitions the PHY directly to PsModeBalanced.
        (
            await self.iface.supplicant_sta_iface.set_power_save(enable=True)
        ).unwrap()

    async def teardown_class(self) -> None:
        """Global cleanup to restore baseline state."""
        if self.iface is not None:
            try:
                (
                    await self.iface.supplicant_sta_iface.set_suspend_mode_enabled(
                        enable=False
                    )
                ).unwrap()
                (
                    await self.iface.supplicant_sta_iface.set_power_save(
                        enable=True
                    )
                ).unwrap()
            except signals.TestAbortSignal:
                raise
            except Exception as e:
                _LOGGER.warning(
                    "Failed to restore baseline power-save state during teardown_class: %s",
                    e,
                )
            try:
                await self.iface.remove()
            except signals.TestAbortSignal:
                raise
            except Exception as e:
                _LOGGER.warning(
                    "Failed to remove STA iface during teardown_class: %s",
                    e,
                )
        if getattr(self, "dut", None) is not None:
            await self._set_display_power(power_on=True)
        await super().teardown_class()

    async def teardown_test(self) -> None:
        """Ensure tracing is terminated if a test fails before stopping trace."""
        try:
            await self.dut.tracing.terminate()
        except errors.HoneydewError as e:
            _LOGGER.warning(
                "Failed to terminate tracing during teardown: %s", e
            )
        await super().teardown_test()

    def _assert_power_budget(
        self, metrics_results: Sequence[metrics.TestCaseResult], budget_w: float
    ) -> None:
        """Helper to extract mean power from ODPM results and assert against budget."""
        power_result = next(
            (r for r in metrics_results if r.label == "Power"),
            None,
        )
        if power_result is None:
            available_labels = tuple(r.label for r in metrics_results)
            raise signals.TestFailure(
                "Expected ODPM metric 'Power' not found; "
                f"available labels: {available_labels}"
            )
        if not power_result.values:
            raise signals.TestFailure(
                "ODPM metric 'Power' contained no values."
            )

        avg_power = power_result.values[0]
        _LOGGER.info("Calculated Mean Power: %.3f W", avg_power)
        asserts.assert_less(
            avg_power,
            budget_w,
            f"Mean power ({avg_power:.3f}W) exceeded budget ({budget_w}W)",
        )

    async def _connect_via_wlanix(
        self,
        ssid: str,
        password: str,
        *,
        wait_for_wake_lease: bool = False,
    ) -> None:
        """Helper to establish a connection via wlanix and wait for an IPv4 address."""
        _LOGGER.info("Connecting to %s via wlanix Supplicant API...", ssid)
        await self._require_iface().scan_and_connect(
            ssid=ssid,
            security=access_point_config.SecurityWpa2(),
            password=password,
        )
        _LOGGER.info(
            "Successfully connected to %s via wlanix. Waiting for DHCP IPv4 address...",
            ssid,
        )

        connect_time = time.monotonic()
        wlan_iface = await self.dut.netstack.wait_for_interface(
            netstack_types.PortClass.WLAN_CLIENT
        )
        self._dut_mac = wlan_iface.mac
        ipv4_addr = await self.dut.netstack.wait_for_ipv4_addr(wlan_iface.id_)
        _LOGGER.info(
            "Assigned IPv4 address %s on interface %s (id=%d).",
            ipv4_addr,
            wlan_iface.name,
            wlan_iface.id_,
        )

        if wait_for_wake_lease:
            remaining_settle = _POST_CONNECT_WAKE_LEASE_SETTLE_SEC - (
                time.monotonic() - connect_time
            )
            if remaining_settle > 0:
                await asyncio.sleep(remaining_settle)

    def _setup_ap_and_get_credentials(self) -> tuple[str, str]:
        """Configure the OpenWrt AP and return (ssid, password)."""
        if not isinstance(self.openwrt_ap, openwrt_access_point.OpenWrtAP):
            raise signals.TestError(
                "No OpenWrt Access Point available in environment."
            )

        ssid = access_point_config.AccessPointConfig.random_string(12)
        password = access_point_config.AccessPointConfig.random_string(15)
        security = access_point_config.SecurityWpa2()

        self.openwrt_ap.configure_wifi(
            access_point_config.AccessPointConfig(
                radios=[
                    access_point_config.RadioConfig(
                        channel=access_point_config.BssChannel(
                            _AP_BAND,
                            36,
                            access_point_config.HtMode(bw=20),
                        ),
                        bss_settings=[
                            access_point_config.BssSettings(
                                ssid=ssid,
                                password=password,
                                security=security,
                            )
                        ],
                    )
                ]
            )
        )
        self.openwrt_ap.dhcp.start_dhcp(
            config=openwrt_access_point.DhcpConfig(
                lan=openwrt_access_point.Lan(
                    custom_uci_options={
                        # Omit DHCP option 3 (default router) and option 6
                        # (DNS), and disable IPv6 RA/DHCPv6/NDP so netcfg
                        # does not install a default IPv4 or IPv6 route
                        # over WLAN (wlan_metric 90 < eth_metric 100),
                        # keeping Cobalt, Timekeeper, and reachability
                        # probes on Ethernet while preserving 192.168.1.x
                        # subnet access for iperf3.
                        "dhcp_option": ["3", "6"],
                        "ra": "disabled",
                        "dhcpv6": "disabled",
                        "ndp": "disabled",
                    }
                )
            )
        )
        return ssid, password

    async def _ensure_iperf_server_started(
        self,
    ) -> iperf_server.IPerfServerOverSsh:
        """Resolves the iperf server once per class and starts it."""
        if self.iperf_server is None:
            return await self.setup_iperf_server()
        self.iperf_server.start()
        return self.iperf_server

    async def _setup_ap_and_connect(
        self, *, wait_for_wake_lease: bool = False
    ) -> None:
        """Verifies an AP is present, configures WPA2 on channel 36, and connects the DUT."""
        ssid, password = self._setup_ap_and_get_credentials()
        await self._connect_via_wlanix(
            ssid, password, wait_for_wake_lease=wait_for_wake_lease
        )

    async def _get_ap_sta_status(self) -> openwrt_access_point.StationStatus:
        """Fetches AP-side station status for the connected DUT on OpenWrt."""
        if not isinstance(self.openwrt_ap, openwrt_access_point.OpenWrtAP):
            raise signals.TestError(
                "OpenWrt AP is required to verify low AP-side traffic counters."
            )
        if self._dut_mac is None:
            raise signals.TestFailure(
                "DUT WLAN MAC address was not recorded during connection; "
                "cannot verify AP-side traffic counters."
            )
        return await asyncio.to_thread(
            self.openwrt_ap.get_sta_status,
            self._dut_mac,
            _AP_BAND,
        )

    async def _begin_low_ap_traffic_check(
        self,
    ) -> openwrt_access_point.StationStatus:
        """Samples AP station status before tracing and checks counters exist."""
        before_sta = await self._get_ap_sta_status()
        _require_traffic_counters(before_sta, "before")
        return before_sta

    async def _end_low_ap_traffic_check(
        self, before_sta: openwrt_access_point.StationStatus
    ) -> None:
        """Stops active tracing, reads ending AP counters, and asserts low traffic.

        Called before `odpm_utils.stop_trace_and_save_metrics()` so AP SSH query
        latency is excluded from the ODPM trace window and contaminated metrics
        are not published on failure.
        """
        if self.dut.tracing.is_active():
            await self.dut.tracing.stop()
        after_sta = await self._get_ap_sta_status()
        _assert_low_ap_traffic(before_sta, after_sta)

    async def _measure_and_assert_idle_power(
        self,
        budget_w: float,
        duration_sec: int,
        *,
        verify_low_traffic: bool,
    ) -> None:
        """Captures an ODPM trace for duration_sec and asserts against budget_w."""
        before_sta = (
            await self._begin_low_ap_traffic_check()
            if verify_low_traffic
            else None
        )
        await odpm_utils.start_trace(self.dut.tracing, ffx=self.dut.ffx)
        _LOGGER.info(
            "ODPM trace started, waiting %ds for steady state power measurement...",
            duration_sec,
        )
        await asyncio.sleep(duration_sec)
        if before_sta is not None:
            await self._end_low_ap_traffic_check(before_sta)

        results = await odpm_utils.stop_trace_and_save_metrics(
            tracing=self.dut.tracing,
            test_case_path=self.current_test_info.output_path,
            test_name=self.current_test_info.name,
            rail=odpm_utils.ODPM_WLAN_RAIL,
        )
        self._assert_power_budget(results, budget_w)

    async def _suspend_and_measure_power(
        self, *, verify_low_traffic: bool
    ) -> None:
        """Enables suspend mode, suspends/resumes while tracing ODPM, and asserts against _BUDGET_SUSPEND_W."""
        iface = self._require_iface()
        # Inform the WLAN driver/firmware that the host is entering suspend so it
        # configures packet filters and power-save state instead of holding wake locks.
        (
            await iface.supplicant_sta_iface.set_suspend_mode_enabled(
                enable=True
            )
        ).unwrap()

        succeeded = False
        try:
            await self._set_display_power(power_on=False)

            before_sta = (
                await self._begin_low_ap_traffic_check()
                if verify_low_traffic
                else None
            )
            # Start tracing before suspending. We cannot start the ODPM trace
            # while the system is suspended because the testbed drops USB power to trigger S3.
            await odpm_utils.start_trace(self.dut.tracing, ffx=self.dut.ffx)
            _LOGGER.info(
                "ODPM trace started, waiting for steady state power measurement..."
            )
            _LOGGER.info(
                "Suspending device via USB cutoff for %ds...",
                _DURATION_SUSPEND_SEC,
            )

            await power.suspend_resume(
                self.dut,
                deadline=deadline.Deadline.from_timeout(
                    datetime.timedelta(minutes=2)
                ),
                base_idle_duration=datetime.timedelta(
                    seconds=_DURATION_SUSPEND_SEC
                ),
            )
            if before_sta is not None:
                await self._end_low_ap_traffic_check(before_sta)
            results = await odpm_utils.stop_trace_and_save_metrics(
                tracing=self.dut.tracing,
                test_case_path=self.current_test_info.output_path,
                test_name=self.current_test_info.name,
                rail=odpm_utils.ODPM_WLAN_RAIL,
            )
            succeeded = True
        finally:
            try:
                try:
                    (
                        await iface.supplicant_sta_iface.set_suspend_mode_enabled(
                            enable=False
                        )
                    ).unwrap()
                except signals.TestAbortSignal:
                    raise
                except Exception as e:
                    if succeeded:
                        raise
                    _LOGGER.warning(
                        "Failed to disable suspend mode after failure: %s", e
                    )
            finally:
                await self._set_display_power(power_on=True)

        self._assert_power_budget(results, _BUDGET_SUSPEND_W)

    async def test_idle_not_connected_power(self) -> None:
        """Measure power impact when Wi-Fi is on but not connected."""
        await self._set_display_power(power_on=False)
        await self._measure_and_assert_idle_power(
            _BUDGET_ACTIVE_IDLE_W,
            _DURATION_IDLE_NOT_CONNECTED_SEC,
            verify_low_traffic=False,
        )

    async def test_wifi_off_power(self) -> None:
        """Measure power impact when Wi-Fi is completely powered down.

        This tests the absolute minimum power state when the device is awake,
        but the WLAN chip is completely powered off via the Wlanix HAL.
        """
        await self._set_display_power(power_on=False)

        # Power down the Wi-Fi chip completely
        iface = self._require_iface()
        await iface.remove()
        self.iface = None

        wifi_proxy = self.wlanix.get_wifi()
        (await wifi_proxy.stop()).unwrap()

        await self._measure_and_assert_idle_power(
            _BUDGET_ACTIVE_IDLE_W,
            _DURATION_WIFI_OFF_SEC,
            verify_low_traffic=False,
        )

    async def test_connected_no_traffic_power(self) -> None:
        """Measure power impact when Wi-Fi is connected but idle (no traffic moving across the
        connection)."""
        await self._setup_ap_and_connect()
        await self._measure_and_assert_idle_power(
            _BUDGET_ACTIVE_IDLE_W,
            _DURATION_IDLE_CONNECTION_SEC,
            verify_low_traffic=True,
        )

    async def test_fw_power_mode_off(self) -> None:
        """Measure power impact when firmware power saving is explicitly
        turned off during a connection.

        Note: `setup_test()` configures power save enabled (matching the driver
        default and product behavior), so `test_connected_no_traffic_power`
        serves as the power-save-ON baseline. Power consumption in this test
        (power save OFF) is expected to be equal to or higher than that
        baseline idle connection test.
        """
        await self._setup_ap_and_connect()
        _LOGGER.info("Disabling FW Power Save via Wlanix...")
        (
            await self._require_iface().supplicant_sta_iface.set_power_save(
                enable=False
            )
        ).unwrap()
        await self._measure_and_assert_idle_power(
            _BUDGET_ACTIVE_IDLE_W,
            _DURATION_FW_POWER_MODE_OFF_SEC,
            verify_low_traffic=True,
        )

    async def test_fw_power_mode_suspend(self) -> None:
        """Measure power impact when Android explicitly sets suspend mode
        during a connection (Ultra low power mode).
        """
        await self._setup_ap_and_connect()
        _LOGGER.info("Enabling Android Suspend Mode via Wlanix...")
        (
            await self._require_iface().supplicant_sta_iface.set_suspend_mode_enabled(
                enable=True
            )
        ).unwrap()
        await self._measure_and_assert_idle_power(
            _BUDGET_SUSPEND_W,
            _DURATION_FW_SUSPEND_MODE_SEC,
            verify_low_traffic=True,
        )

    async def test_active_wlan_tx_traffic_power(self) -> None:
        """Measure power impact of heavy WLAN Tx traffic via wlanix."""
        await self._setup_ap_and_connect()

        server = await self._ensure_iperf_server_started()
        try:
            iperf_server_addr = server.get_addr()

            await odpm_utils.start_trace(self.dut.tracing, ffx=self.dut.ffx)
            _LOGGER.info(
                "ODPM trace started, running %ds of WLAN TX traffic...",
                _DURATION_WLAN_TX_SEC,
            )

            await asyncio.to_thread(
                self.dut.ffx.run_shell_cmd,
                f"iperf3 -c {iperf_server_addr} -u -b 50M -t {_DURATION_WLAN_TX_SEC}",
            )

            results = await odpm_utils.stop_trace_and_save_metrics(
                tracing=self.dut.tracing,
                test_case_path=self.current_test_info.output_path,
                test_name=self.current_test_info.name,
                rail=odpm_utils.ODPM_WLAN_RAIL,
            )

            self._assert_power_budget(results, _BUDGET_WLAN_TX_W)
        finally:
            server.stop()

    async def test_connected_suspend_no_traffic_power(self) -> None:
        """Measure power impact of connected (associated) suspend with no traffic."""
        await self._setup_ap_and_connect(wait_for_wake_lease=True)
        await self._suspend_and_measure_power(verify_low_traffic=True)

    async def test_connected_suspend_traffic_power(self) -> None:
        """Measure power impact of connected (associated) suspend with active background traffic."""
        # TODO(https://fxbug.dev/593107327): Switch to
        # `ffx target shell --detach` (no stopper) once supported and remove
        # this skip so background `iperf3` survives `power.suspend_resume()`
        # USB disconnect on both IP and USB targets.
        if not isinstance(
            self.dut.ffx.get_target_address(), custom_types.IpPort
        ):
            raise signals.TestSkip(
                "Skipping connected suspend traffic test on non-IP FFX "
                "targets: `ffx target ssh` requires an IP target and `ffx "
                "target shell` terminates the remote job on USB disconnect."
            )

        await self._setup_ap_and_connect(wait_for_wake_lease=True)

        server = await self._ensure_iperf_server_started()
        traffic_task: asyncio.Task[str] | None = None
        traffic_awaited = False
        try:
            iperf_server_addr = server.get_addr()

            _LOGGER.info("Starting background iperf3 traffic...")
            traffic_duration = _DURATION_SUSPEND_SEC + 60
            # TODO(https://fxbug.dev/593107327): Switch to
            # `ffx target shell --detach` (no stopper) once supported.
            # `ffx target shell` passes a `stopper` eventpair that kills the
            # remote `iperf3` job as soon as `power.suspend_resume()`
            # disconnects USB, whereas `target ssh` runs under `sshd-host`'s
            # process-wide stopper.
            traffic_task = asyncio.create_task(
                asyncio.to_thread(
                    self.dut.ffx.run,
                    [
                        "target",
                        "ssh",
                        f"iperf3 -c {iperf_server_addr} -u -b 50M -t {traffic_duration}",
                    ],
                    timeout=traffic_duration + 30,
                    machine=ffx_types.MachineFormat.RAW,
                    log_status_on_failure=False,
                )
            )
            await asyncio.sleep(1)
            if traffic_task.done():
                traffic_awaited = True
                output = await traffic_task
                raise signals.TestFailure(
                    "Background iperf3 exited before suspend: "
                    f"{output.strip()}"
                )

            await self._suspend_and_measure_power(verify_low_traffic=False)
        finally:
            _LOGGER.info("Cleaning up background traffic...")
            try:
                if traffic_task is not None and not traffic_awaited:
                    try:
                        await asyncio.to_thread(
                            self.dut.ffx.run_shell_cmd,
                            "killall iperf3",
                            timeout=30,
                            log_status_on_failure=False,
                        )
                    except (
                        errors.DeviceNotConnectedError,
                        ffx_errors.FfxCommandError,
                        ffx_errors.FfxTimeoutError,
                    ) as e:
                        _LOGGER.debug(
                            "killall iperf3 failed (process may have already exited): %s",
                            e,
                        )
                    if not traffic_task.done():
                        traffic_task.cancel()
                    try:
                        await traffic_task
                    except asyncio.CancelledError:
                        if not traffic_task.cancelled():
                            raise
                    except (
                        errors.DeviceNotConnectedError,
                        ffx_errors.FfxCommandError,
                        ffx_errors.FfxTimeoutError,
                    ) as e:
                        _LOGGER.debug(
                            "Background iperf3 SSH command ended during suspend/cleanup: %s",
                            e,
                        )
            finally:
                server.stop()

    async def _run_continuous_scans(self, num_scans: int) -> None:
        iface = self._require_iface()
        nl80211_proxy = iface.nl80211.proxy
        iface_index = await iface.get_iface_index()
        payload = [
            wlanix_testing.NL80211_CMD_TRIGGER_SCAN,
            0x01,
            0x00,
            0x00,
            *list(
                wlanix_testing.build_nla(
                    wlanix_testing.NL80211_ATTR_IFINDEX,
                    struct.pack("<I", iface_index),
                )
            ),
        ]

        client, server = self.dut.fuchsia_controller.channel_create()
        async with wlanix_testing.Nl80211MulticastServer(client, server) as ctx:
            scan_queue = ctx.message_queue
            nl80211_proxy.get_multicast(
                group="scan", multicast=ctx.callback_channel.take()
            )

            for i in range(num_scans):
                _LOGGER.info(
                    "Triggering continuous scan %d/%d", i + 1, num_scans
                )
                (
                    await nl80211_proxy.message(
                        message=fidl_wlanix.Nl80211Message(
                            message=fidl_wlanix.Message(payload=payload)
                        )
                    )
                ).unwrap()

                try:
                    while True:
                        msg = await asyncio.wait_for(
                            scan_queue.get(), timeout=15.0
                        )
                        if msg.message and msg.message.payload:
                            if (
                                msg.message.payload[0]
                                == wlanix_testing.NL80211_CMD_NEW_SCAN_RESULTS
                            ):
                                break
                except TimeoutError as e:
                    raise signals.TestFailure(
                        f"Timed out waiting for scan results on scan {i + 1}/{num_scans}"
                    ) from e
                await asyncio.sleep(1.0)

    async def test_passive_scan_power(self) -> None:
        """Measure power impact of continuous passive scanning.

        Currently, Wlanix treats all NL80211_CMD_TRIGGER_SCAN commands as
        passive scans by default.
        TODO(b/579560662): Explicitly pass NL80211_SCAN_FLAG_PASSIVE in the
        payload, and create test_active_scan_power, once Wlanix supports
        parsing scan flags.
        """
        await self._set_display_power(power_on=False)

        await odpm_utils.start_trace(self.dut.tracing, ffx=self.dut.ffx)
        _LOGGER.info(
            "ODPM trace started, waiting for steady state power measurement..."
        )

        await self._run_continuous_scans(num_scans=_NUM_CONTINUOUS_SCANS)

        results = await odpm_utils.stop_trace_and_save_metrics(
            tracing=self.dut.tracing,
            test_case_path=self.current_test_info.output_path,
            test_name=self.current_test_info.name,
            rail=odpm_utils.ODPM_WLAN_RAIL,
        )
        self._assert_power_budget(results, _BUDGET_ACTIVE_IDLE_W)

    async def test_pno_scan_power(self) -> None:
        """Measure power impact of Preferred Network Offload (Scheduled) scanning."""
        await self._set_display_power(power_on=False)

        iface = self._require_iface()
        nl80211_proxy = iface.nl80211.proxy
        iface_index = await iface.get_iface_index()

        # Simulate an optimized Android PNO scan targeting specific 2.4GHz channels (1, 6, 11)
        frequencies = [2412, 2437, 2462]
        nested_freqs_payload = b""
        for i, freq in enumerate(frequencies):
            nested_freqs_payload += wlanix_testing.build_nla(
                i, struct.pack("<I", freq)
            )

        freqs_attr = wlanix_testing.build_nla(
            wlanix_testing.NL80211_ATTR_SCAN_FREQUENCIES, nested_freqs_payload
        )
        match_attr = wlanix_testing.build_nla(
            wlanix_testing.NL80211_ATTR_SCHED_SCAN_MATCH,
            sched_scan_utils.build_match_set("dummy_pno_ssid"),
        )

        payload = sched_scan_utils.build_start_sched_scan_payload(
            iface_index=iface_index,
            match_attr=match_attr,
            interval_ms=3000,
            freqs_attr=freqs_attr,
        )

        (
            await nl80211_proxy.message(
                message=fidl_wlanix.Nl80211Message(
                    message=fidl_wlanix.Message(payload=payload)
                )
            )
        ).unwrap()

        succeeded = False
        try:
            await odpm_utils.start_trace(self.dut.tracing, ffx=self.dut.ffx)
            _LOGGER.info(
                "ODPM trace started, waiting %ds for PNO scan power measurement...",
                _DURATION_PNO_SCAN_SEC,
            )
            await asyncio.sleep(_DURATION_PNO_SCAN_SEC)

            results = await odpm_utils.stop_trace_and_save_metrics(
                tracing=self.dut.tracing,
                test_case_path=self.current_test_info.output_path,
                test_name=self.current_test_info.name,
                rail=odpm_utils.ODPM_WLAN_RAIL,
            )
            succeeded = True
        finally:
            stop_payload = [
                wlanix_testing.NL80211_CMD_STOP_SCHED_SCAN,
                0x01,
                0x00,
                0x00,
                *list(
                    wlanix_testing.build_nla(
                        wlanix_testing.NL80211_ATTR_IFINDEX,
                        struct.pack("<I", iface_index),
                    )
                ),
            ]
            try:
                (
                    await nl80211_proxy.message(
                        message=fidl_wlanix.Nl80211Message(
                            message=fidl_wlanix.Message(payload=stop_payload)
                        )
                    )
                ).unwrap()
            except signals.TestAbortSignal:
                raise
            except Exception as e:
                if succeeded:
                    raise
                _LOGGER.warning(
                    "Failed to stop PNO scan during failure cleanup: %s", e
                )

        self._assert_power_budget(results, _BUDGET_ACTIVE_IDLE_W)


if __name__ == "__main__":
    test_runner.main()
