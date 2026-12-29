# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Hardware E2E tests for Wake-on-WLAN and wake lease handoff via wlanix."""

import asyncio
import dataclasses
import logging
from collections.abc import Callable
from datetime import timedelta

import fidl_fuchsia_wlan_wlanix as fidl_wlanix
import fuchsia_wlan_base_test
import wlanix_testing
from fuchsia_controller_py import Handle
from honeydew.utils.deadline import Deadline
from legacy_access_point.access_point import AccessPoint, setup_ap
from legacy_access_point.ap_lib import hostapd_constants
from legacy_access_point.ap_lib.hostapd_security import (
    Security as DeprecatedSecurity,
)
from mobly import asserts, signals, test_runner
from openwrt_access_point.lib.access_point_config import (
    AccessPointConfig,
    Band,
    BssChannel,
    BssSettings,
    HtMode,
    RadioConfig,
    Security,
    SecurityWpa2,
)
from openwrt_access_point.lib.access_point_config_mapper import (
    AccessPointConfigMapper as ConfigMapper,
)
from wlanix_testing import SupplicantStaIfaceCallbackServer, Wlanix

_LOGGER = logging.getLogger(__name__)


@dataclasses.dataclass
class WakeOnWlanTelemetrySnapshot:
    """Snapshot of bcmdhd rx_wake_lease, wlanix, and SME Inspect counters."""

    has_rx_wake_lease: bool = False
    rx_batches: int = 0
    rx_suspend_wait_timeouts: int = 0

    connect_events: int = 0
    disconnect_events: int = 0
    connected_channel: int | None = None


class WakeOnWlanTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Hardware E2E tests for Wake-on-WLAN and wake lease handoff via wlanix."""

    wlanix: wlanix_testing.Wlanix
    chip: wlanix_testing.WifiChip
    iface: wlanix_testing.StaIface

    async def setup_class(self) -> None:
        await super().setup_class()
        if not self.openwrt_ap and not self.access_point:
            raise signals.TestError("Requires at least one access point")

        if isinstance(self.access_point, AccessPoint):
            self.access_point.stop_all_aps()
        self.wlanix = Wlanix(self.dut)
        self.chip = await self._ensure_chip_ready(clean_restart=True)

    async def teardown_class(self) -> None:
        try:
            if hasattr(self, "wlanix"):
                wifi_proxy = self.wlanix.get_wifi()
                state_resp = (await wifi_proxy.get_state()).unwrap()
                if state_resp.is_started:
                    (await wifi_proxy.stop()).unwrap()
        finally:
            await super().teardown_class()

    async def _ensure_chip_ready(
        self, *, clean_restart: bool = False
    ) -> wlanix_testing.WifiChip:
        """Ensures Wi-Fi is started exactly once without duplicating wlanix power leases."""
        wifi_proxy = self.wlanix.get_wifi()
        state_resp = (await wifi_proxy.get_state()).unwrap()
        is_started = bool(state_resp.is_started)
        if clean_restart and is_started:
            (await wifi_proxy.stop()).unwrap()
            is_started = False
        chip = await self.wlanix.ensure_single_chip(start_wifi=not is_started)
        if not is_started:
            (await chip.proxy.set_country_code(code=list(b"US"))).unwrap()
        return chip

    async def setup_test(self) -> None:
        await super().setup_test()
        self.chip = await self._ensure_chip_ready(clean_restart=False)
        await self.chip.destroy_all_sta_ifaces()
        self.iface = await self.chip.create_sta_iface()

    async def teardown_test(self) -> None:
        try:
            if hasattr(self, "chip"):
                await self.chip.destroy_all_sta_ifaces()
        finally:
            try:
                if isinstance(self.access_point, AccessPoint):
                    self.access_point.stop_all_aps()
            finally:
                await super().teardown_test()

    @staticmethod
    def _release_wake_lease(wake_lease: int | None) -> None:
        """Closes a wake_lease FDomain handle so fdomain_runner drops it on the DUT."""
        if wake_lease is not None:
            Handle(wake_lease).close()

    async def _select_and_wait_for_completed(
        self,
        supplicant_sta_network: fidl_wlanix.SupplicantStaNetworkClient,
        state_change_queue: asyncio.Queue[
            fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest
            | fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest
            | fidl_wlanix.SupplicantStaIfaceCallbackOnAssociationRejectedRequest
        ],
        ssid: str,
        timeout: float = 30.0,
    ) -> fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest:
        """Scans for `ssid`, selects the network, and waits for COMPLETED."""
        iface_index = await self.iface.get_iface_index()
        await self.iface.trigger_scan()
        found_ssids = await self.iface.nl80211.get_scan_ssids(iface_index)
        asserts.assert_in(
            ssid,
            found_ssids,
            f"Target SSID {ssid} not found in scan cache (found={found_ssids})",
        )
        (await supplicant_sta_network.select()).unwrap()
        try:
            async with asyncio.timeout(timeout):
                while True:
                    event = await state_change_queue.get()
                    if (
                        isinstance(
                            event,
                            fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest,
                        )
                        and event.new_state
                        == fidl_wlanix.StaIfaceCallbackState.ASSOCIATING
                    ):
                        self._release_wake_lease(event.wake_lease)
                        continue
                    if (
                        isinstance(
                            event,
                            fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest,
                        )
                        and event.new_state
                        == fidl_wlanix.StaIfaceCallbackState.COMPLETED
                    ):
                        return event
                    self._release_wake_lease(getattr(event, "wake_lease", None))
                    asserts.fail(
                        f"Received unexpected event {event!r} before OnStateChanged(COMPLETED) for SSID {ssid}"
                    )
        except TimeoutError as err:
            raise signals.TestFailure(
                f"Timed out after {timeout}s waiting for OnStateChanged(COMPLETED) for SSID {ssid}"
            ) from err

    def _get_telemetry_snapshot(self) -> WakeOnWlanTelemetrySnapshot:
        """Reads bcmdhd rx_wake_lease, wlanix, and wlandevicemonitor Inspect data."""
        snapshot = WakeOnWlanTelemetrySnapshot()
        collection = self.dut.get_inspect_data(
            selectors=[
                "bootstrap/*-drivers*:root/rx_wake_lease",
                "core/wlanix:root",
                "core/wlandevicemonitor:root/ifaces",
            ]
        )

        for item in collection.data:
            if not item.payload or "root" not in item.payload:
                continue
            root = item.payload["root"]

            if "rx_wake_lease" in root and isinstance(
                root["rx_wake_lease"], dict
            ):
                rx = root["rx_wake_lease"]
                snapshot.has_rx_wake_lease = True
                snapshot.rx_batches = int(rx.get("batches", 0))
                snapshot.rx_suspend_wait_timeouts = int(
                    rx.get("suspend_wait_timeouts", 0)
                )

            if "client_stats" in root and isinstance(
                root["client_stats"], dict
            ):
                client_stats = root["client_stats"]
                ce = client_stats.get("connect_events", {})
                if isinstance(ce, dict):
                    int_keys = [int(k) for k in ce.keys() if k.isdigit()]
                    snapshot.connect_events = (
                        (max(int_keys) + 1) if int_keys else 0
                    )
                de = client_stats.get("disconnect_events", {})
                if isinstance(de, dict):
                    int_keys = [int(k) for k in de.keys() if k.isdigit()]
                    snapshot.disconnect_events = (
                        (max(int_keys) + 1) if int_keys else 0
                    )

            if "ifaces" in root and isinstance(root["ifaces"], dict):
                for iface_node in root["ifaces"].values():
                    if not isinstance(iface_node, dict):
                        continue
                    connected_to = (
                        iface_node.get("usme", {})
                        .get("last_pulse", {})
                        .get("status", {})
                        .get("connected_to", {})
                    )
                    if isinstance(connected_to, dict):
                        chan = connected_to.get("channel", {}).get(
                            "primary_channel"
                        )
                        if chan is not None:
                            snapshot.connected_channel = int(chan)

        return snapshot

    async def _poll_for_telemetry(
        self,
        predicate: Callable[[WakeOnWlanTelemetrySnapshot], bool],
        timeout_s: float = 15.0,
        interval_s: float = 0.5,
    ) -> WakeOnWlanTelemetrySnapshot:
        """Polls Inspect telemetry until `predicate(snapshot)` returns True."""
        deadline = Deadline.from_timeout(timedelta(seconds=timeout_s))
        snapshot = await asyncio.to_thread(self._get_telemetry_snapshot)
        while not deadline.is_due():
            if predicate(snapshot):
                return snapshot
            await asyncio.sleep(interval_s)
            snapshot = await asyncio.to_thread(self._get_telemetry_snapshot)
        return snapshot

    def _start_ap(
        self,
        ssid: str,
        password: str | None = None,
        channel: int = hostapd_constants.AP_DEFAULT_CHANNEL_2G,
        security: Security | None = None,
    ) -> None:
        """Starts a 2.4 GHz AP on the given channel."""
        if security is None:
            security = SecurityWpa2()
        _LOGGER.info(
            "Starting AP (SSID=%s, channel=%d, security=%s)...",
            ssid,
            channel,
            security,
        )
        if self.openwrt_ap:
            self.openwrt_ap.configure_wifi(
                AccessPointConfig(
                    radios=[
                        RadioConfig(
                            channel=BssChannel(
                                Band.BAND_2G,
                                channel,
                                HtMode(bw=20),
                            ),
                            bss_settings=[
                                BssSettings(
                                    ssid=ssid,
                                    password=password,
                                    security=security,
                                )
                            ],
                        )
                    ]
                )
            )
        elif isinstance(self.access_point, AccessPoint):
            setup_ap(
                access_point=self.access_point,
                profile_name="whirlwind",
                channel=channel,
                ssid=ssid,
                security=DeprecatedSecurity(
                    security_mode=ConfigMapper.to_hostapd_security(security),
                    password=password,
                ),
            )

    def _stop_ap(self) -> None:
        """Stops all running APs."""
        _LOGGER.info("Stopping all APs...")
        if isinstance(self.access_point, AccessPoint):
            self.access_point.stop_all_aps()
        elif self.openwrt_ap:
            self.openwrt_ap.stop_wifi()

    async def test_connect_wpa2_wake_lease_handoff(self) -> None:
        """Verifies end-to-end wake lease handoff across WPA2 connect and AP disconnect."""
        ssid = AccessPointConfig.random_string(
            hostapd_constants.AP_SSID_LENGTH_2G
        )
        password = AccessPointConfig.random_string()
        security = SecurityWpa2()
        self._start_ap(
            ssid=ssid,
            password=password,
            channel=hostapd_constants.AP_DEFAULT_CHANNEL_2G,
            security=security,
        )

        baseline = self._get_telemetry_snapshot()
        _LOGGER.info("Baseline telemetry: %s", baseline)

        client, server = self.dut.fuchsia_controller.channel_create()
        async with SupplicantStaIfaceCallbackServer(
            client, server, retain_wake_leases=True
        ) as ctx:
            state_change_queue = ctx.state_change_queue
            self.iface.supplicant_sta_iface.register_callback(
                callback=ctx.callback_channel.take()
            )

            (
                proxy,
                net_server,
            ) = self.dut.fuchsia_controller.channel_create()
            self.iface.supplicant_sta_iface.add_network(
                network=net_server.take()
            )
            supplicant_sta_network = fidl_wlanix.SupplicantStaNetworkClient(
                proxy
            )
            supplicant_sta_network.set_ssid(ssid=list(ssid.encode("ascii")))
            supplicant_sta_network.set_psk_passphrase(
                passphrase=list(password.encode("ascii"))
            )
            state_change = await self._select_and_wait_for_completed(
                supplicant_sta_network=supplicant_sta_network,
                state_change_queue=state_change_queue,
                ssid=ssid,
                timeout=30.0,
            )
            connect_wake_lease = state_change.wake_lease
            self._release_wake_lease(connect_wake_lease)
            asserts.assert_equal(
                state_change.new_state,
                fidl_wlanix.StaIfaceCallbackState.COMPLETED,
            )
            asserts.assert_is_not_none(
                connect_wake_lease,
                "Expected non-None wake_lease token in OnStateChanged(COMPLETED)",
            )

            connect_snapshot = await self._poll_for_telemetry(
                lambda s: (
                    s.connect_events > baseline.connect_events
                    and s.connected_channel
                    == hostapd_constants.AP_DEFAULT_CHANNEL_2G
                )
            )
            _LOGGER.info("Post-connect telemetry: %s", connect_snapshot)
            asserts.assert_greater_equal(
                connect_snapshot.connect_events - baseline.connect_events,
                1,
                "Expected wlanix connect_events to increment after WPA2 connect",
            )
            if connect_snapshot.has_rx_wake_lease:
                asserts.assert_greater_equal(
                    connect_snapshot.rx_batches - baseline.rx_batches,
                    1,
                    "Expected bcmdhd rx_wake_lease.batches to increment during WPA2 connect",
                )
                asserts.assert_equal(
                    connect_snapshot.rx_suspend_wait_timeouts
                    - baseline.rx_suspend_wait_timeouts,
                    0,
                    "Expected zero bcmdhd suspend_wait_timeouts during WPA2 connect",
                )
            asserts.assert_equal(
                connect_snapshot.connected_channel,
                hostapd_constants.AP_DEFAULT_CHANNEL_2G,
                "Expected SME connected_channel to match AP channel",
            )

            await asyncio.to_thread(self._stop_ap)

            disconnected_event: (
                fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest
                | None
            ) = None
            disconnected_state_change: (
                fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest
                | None
            ) = None
            disconnect_timeout = 15.0
            try:
                async with asyncio.timeout(disconnect_timeout):
                    for _ in range(2):
                        event = await state_change_queue.get()
                        self._release_wake_lease(
                            getattr(event, "wake_lease", None)
                        )
                        if isinstance(
                            event,
                            fidl_wlanix.SupplicantStaIfaceCallbackOnDisconnectedRequest,
                        ):
                            disconnected_event = event
                        elif isinstance(
                            event,
                            fidl_wlanix.SupplicantStaIfaceCallbackOnStateChangedRequest,
                        ):
                            disconnected_state_change = event
            except TimeoutError as err:
                raise signals.TestFailure(
                    f"Timed out after {disconnect_timeout}s waiting for disconnect callbacks for SSID {ssid}"
                ) from err

            asserts.assert_is_not_none(
                disconnected_event,
                "Expected SupplicantStaIfaceCallback.OnDisconnected event on AP disconnect",
            )
            assert disconnected_event is not None
            asserts.assert_equal(
                disconnected_event.locally_generated,
                False,
                "Expected AP-initiated disconnect, not a locally generated disconnect",
            )
            asserts.assert_is_not_none(
                disconnected_event.wake_lease,
                "Expected non-None wake_lease token in OnDisconnected callback",
            )
            asserts.assert_is_not_none(
                disconnected_state_change,
                "Expected SupplicantStaIfaceCallback.OnStateChanged(DISCONNECTED) event on AP disconnect",
            )
            assert disconnected_state_change is not None
            asserts.assert_equal(
                disconnected_state_change.new_state,
                fidl_wlanix.StaIfaceCallbackState.DISCONNECTED,
            )
            asserts.assert_is_not_none(
                disconnected_state_change.wake_lease,
                "Expected non-None wake_lease token in OnStateChanged(DISCONNECTED)",
            )

            disconnect_snapshot = await self._poll_for_telemetry(
                lambda s: s.disconnect_events
                > connect_snapshot.disconnect_events
            )
            _LOGGER.info("Post-disconnect telemetry: %s", disconnect_snapshot)
            asserts.assert_greater_equal(
                disconnect_snapshot.disconnect_events
                - connect_snapshot.disconnect_events,
                1,
                "Expected wlanix disconnect_events to increment after AP disconnect",
            )
            if disconnect_snapshot.has_rx_wake_lease:
                asserts.assert_greater_equal(
                    disconnect_snapshot.rx_batches
                    - connect_snapshot.rx_batches,
                    1,
                    "Expected bcmdhd rx_wake_lease.batches to increment on AP disconnect",
                )
                asserts.assert_equal(
                    disconnect_snapshot.rx_suspend_wait_timeouts
                    - connect_snapshot.rx_suspend_wait_timeouts,
                    0,
                    "Expected zero bcmdhd suspend_wait_timeouts on AP disconnect",
                )


if __name__ == "__main__":
    test_runner.main()
