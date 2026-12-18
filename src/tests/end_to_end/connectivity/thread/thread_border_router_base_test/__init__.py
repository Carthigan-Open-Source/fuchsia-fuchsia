# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Shared Mobly base test class for Fuchsia Thread Border Router E2E tests."""

from __future__ import annotations

import datetime
import ipaddress
import logging

import fidl_fuchsia_wlan_policy as f_wlan_policy
import fuchsia_wlan_base_test
import nrf52840
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.affordances.connectivity.thread import types as thread_types
from honeydew.utils import control_flows
from mobly import config_parser, signals
from openwrt_access_point.lib import (
    access_point_config,
    dhcp_config,
    network_config,
)

_LOGGER = logging.getLogger(__name__)

CONVERGENCE_TIMEOUT = datetime.timedelta(seconds=30)
POLL_INTERVAL = datetime.timedelta(seconds=2)
DEFAULT_THREAD_CHANNEL = 15
DEFAULT_THREAD_PAN_ID = 0x1234
DEFAULT_THREAD_NETWORK_NAME = "FuchsiaE2EMesh"
# Deterministic RFC 4193 private ULA (`fd00::/8`) configured on the OpenWrt AP's
# isolated testbed LAN (`network.lan.ip6addr`). OpenWrt's built-in ULA is
# randomly generated per AP and varies across lab testbeds, so using a fixed
# prefix gives every test run a predictable AP address and /64 PIO (removed on
# teardown by `NetworkController.reset()`).
DEFAULT_AP_IPV6_PREFIX = ipaddress.IPv6Interface("fd00:1122:3344:1::1/64")


class ThreadBorderRouterBaseTest(fuchsia_wlan_base_test.FuchsiaWlanBaseTest):
    """Base Mobly test class for a single Fuchsia Thread Border Router."""

    def __init__(self, configs: config_parser.TestRunConfig) -> None:
        super().__init__(configs)
        self.nrf_devices: list[nrf52840.Nrf52840Device] = []
        self.nrf_node: nrf52840.Nrf52840Device | None = None
        self.ssid: str | None = None
        self.wlan_iface_id: int | None = None
        self.dut_wlan_ipv6: ipaddress.IPv6Address | None = None
        self.ap_ipv6_prefix: ipaddress.IPv6Interface = DEFAULT_AP_IPV6_PREFIX
        self.ap_ipv6_ula: ipaddress.IPv6Address = self.ap_ipv6_prefix.ip
        self.favored_omr: ipaddress.IPv6Network | None = None
        self.omr_route: network_config.Ipv6Route | None = None

    async def setup_class(self) -> None:
        await super().setup_class()

        self.nrf_devices = (
            await self.register_controller(nrf52840, required=True) or []
        )
        if not self.nrf_devices:
            raise signals.TestError(
                "ThreadBorderRouterBaseTest requires at least one Nrf52840 controller."
            )
        self.nrf_node = self.nrf_devices[0]

        if self.openwrt_ap is None:
            raise signals.TestError(
                "ThreadBorderRouterBaseTest requires an OpenWrtAP controller."
            )

        # Keep the Wi-Fi link stable across tests in the same class: destroying
        # and recreating the DUT's WLAN client interface between tests triggers
        # `BackboneNetworkChanged` restarts in `lowpan-ot-driver`. Per-test
        # isolation of AP IPv6/DHCP, DUT Thread state, and nRF52840 flash/RAM
        # happens in `setup_test()` / `teardown_test()`.
        self.ssid = access_point_config.AccessPointConfig.random_string()
        ap_config = access_point_config.AccessPointConfig(
            radios=[
                access_point_config.RadioConfig.generate(
                    channel=access_point_config.DEFAULT_2G_CHANNEL,
                    bss_settings=[
                        access_point_config.BssSettings(
                            ssid=self.ssid,
                            security=access_point_config.SecurityOpen(),
                        )
                    ],
                )
            ]
        )
        self.openwrt_ap.dhcp.start_dhcp(
            dhcp_config.DhcpConfig(lan=dhcp_config.Lan(ipv6_ra_enabled=True))
        )
        self.openwrt_ap.configure_wifi(ap_config)

        await self.dut.wlan_policy.ensure_clean_state()
        await self.dut.wlan_policy.save_network(
            self.ssid, f_wlan_policy.SecurityType.NONE
        )
        await self.dut.wlan_policy.connect(
            self.ssid, f_wlan_policy.SecurityType.NONE
        )
        wlan_iface = await self.dut.netstack.wait_for_interface(
            netstack_types.PortClass.WLAN_CLIENT
        )
        self.wlan_iface_id = wlan_iface.id_
        fallback_ipv6 = await self.dut.netstack.wait_for_ipv6_addr(
            wlan_iface.id_, include_link_local=True
        )
        interfaces = await self.dut.netstack.list_interfaces()
        wlan_ipv6_addrs = tuple(
            addr
            for iface in interfaces
            if iface.id_ == wlan_iface.id_
            for addr in iface.ipv6_addresses
        )
        link_local = tuple(
            addr for addr in wlan_ipv6_addrs if addr.is_link_local
        )
        self.dut_wlan_ipv6 = (
            link_local[0]
            if link_local
            else (wlan_ipv6_addrs[0] if wlan_ipv6_addrs else fallback_ipv6)
        )
        _LOGGER.info("Fuchsia DUT WLAN IPv6 next-hop: %s", self.dut_wlan_ipv6)

    async def teardown_class(self) -> None:
        try:
            if hasattr(self, "dut"):
                try:
                    await self.dut.wlan_policy.ensure_clean_state()
                except signals.TestAbortSignal:
                    raise
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to clean WLAN policy state on DUT: %s", err
                    )
        finally:
            self.ssid = None
            self.wlan_iface_id = None
            self.dut_wlan_ipv6 = None
            await super().teardown_class()

    async def setup_test(self) -> None:
        await super().setup_test()
        assert self.openwrt_ap is not None

        self.openwrt_ap.dhcp.start_dhcp(
            dhcp_config.DhcpConfig(lan=dhcp_config.Lan(ipv6_ra_enabled=True))
        )
        self.openwrt_ap.network.configure(
            network_config.NetworkConfig(
                lan_ipv6_addresses=(self.ap_ipv6_prefix,)
            )
        )
        self.favored_omr = await self.form_thread_network()
        await self.attach_nrf_node(self.favored_omr)

    async def teardown_test(self) -> None:
        try:
            for nrf_dev in self.nrf_devices:
                try:
                    nrf_dev.factory_reset()
                except signals.TestAbortSignal:
                    raise
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to factory-reset nRF52840 (%s): %s",
                        nrf_dev.serial_port,
                        err,
                    )
            if hasattr(self, "dut"):
                try:
                    await self.dut.thread.leave_network()
                except signals.TestAbortSignal:
                    raise
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to leave Thread network on DUT: %s", err
                    )
            if self.openwrt_ap is not None:
                try:
                    self.openwrt_ap.network.reset()
                except signals.TestAbortSignal:
                    raise
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to reset OpenWrt network state: %s", err
                    )
                try:
                    self.openwrt_ap.dhcp.reset_dhcp_config()
                except signals.TestAbortSignal:
                    raise
                except Exception as err:
                    _LOGGER.warning(
                        "Failed to reset OpenWrt DHCP state: %s", err
                    )
        finally:
            self.favored_omr = None
            self.omr_route = None
            await super().teardown_test()

    async def wait_for_dut_wlan_ipv6_in_prefix(
        self,
        prefix: ipaddress.IPv6Interface | ipaddress.IPv6Network,
    ) -> ipaddress.IPv6Address:
        """Waits for the DUT WLAN interface to acquire an IPv6 address in `prefix`."""
        if self.wlan_iface_id is None:
            raise signals.TestError("WLAN interface is not initialized on DUT.")
        target_net = (
            prefix.network
            if isinstance(prefix, ipaddress.IPv6Interface)
            else prefix
        )
        wlan_iface_id = self.wlan_iface_id

        # TODO(https://fxbug.dev/598394512): Replace snapshot polling with a
        # fuchsia.net.interfaces/Watcher hanging get.
        async def _check_wlan_addr() -> ipaddress.IPv6Address:
            interfaces = await self.dut.netstack.list_interfaces()
            for iface in interfaces:
                if iface.id_ != wlan_iface_id:
                    continue
                for addr in iface.ipv6_addresses:
                    if addr in target_net:
                        return addr
            raise RuntimeError(
                f"DUT WLAN interface {wlan_iface_id} has no IPv6 address in {target_net} yet"
            )

        return await control_flows.retry_for_duration(
            _check_wlan_addr,
            duration=CONVERGENCE_TIMEOUT,
            retry_delay=POLL_INTERVAL,
        )

    async def form_thread_network(self) -> ipaddress.IPv6Network:
        """Forms a Thread network on the Fuchsia BR and returns the favored OMR prefix."""
        default_channel = int(
            self.user_params.get(
                "default_thread_channel", DEFAULT_THREAD_CHANNEL
            )
        )
        default_panid = int(
            self.user_params.get("default_thread_panid", DEFAULT_THREAD_PAN_ID)
        )
        await self.dut.thread.leave_network()
        await self.dut.thread.form_network(
            channel=default_channel,
            network_name=DEFAULT_THREAD_NETWORK_NAME,
            pan_id=default_panid,
        )

        async def _check_br_ready() -> ipaddress.IPv6Network:
            role = await self.dut.thread.get_role()
            br_state = await self.dut.thread.get_border_routing_state()
            if (
                role != thread_types.ThreadRole.LEADER
                or br_state != thread_types.BorderRoutingState.RUNNING
            ):
                raise RuntimeError(
                    f"BR not ready yet: role={role}, br_state={br_state}"
                )
            omr = await self.dut.thread.get_omr_prefixes()
            if omr.favored is not None:
                return omr.favored
            raise RuntimeError(
                f"BR not ready yet: role={role}, br_state={br_state}, omr={omr}"
            )

        favored_omr = await control_flows.retry_for_duration(
            _check_br_ready,
            duration=CONVERGENCE_TIMEOUT,
            retry_delay=POLL_INTERVAL,
        )
        _LOGGER.info("Fuchsia BR ready with OMR prefix: %s", favored_omr)
        assert self.openwrt_ap is not None
        assert self.dut_wlan_ipv6 is not None
        self.omr_route = network_config.Ipv6Route(
            destination=favored_omr,
            via=self.dut_wlan_ipv6,
        )
        self.openwrt_ap.network.configure(
            network_config.NetworkConfig(
                lan_ipv6_addresses=(self.ap_ipv6_prefix,),
                ipv6_routes=(self.omr_route,),
            )
        )
        return favored_omr

    async def attach_nrf_node(
        self,
        favored_omr: ipaddress.IPv6Network,
        *,
        mode: nrf52840.ThreadDeviceMode = nrf52840.ThreadDeviceMode.MED,
    ) -> ipaddress.IPv6Address:
        """Joins the nRF52840 node to the BR's Thread network and returns its OMR address."""
        assert self.nrf_node is not None
        nrf_node = self.nrf_node

        dataset_tlvs = await self.dut.thread.get_active_dataset_tlvs()
        nrf_node.leave_network()
        nrf_node.join_network(dataset_tlvs, mode=mode)
        expected_roles = (
            (thread_types.ThreadRole.CHILD, thread_types.ThreadRole.ROUTER)
            if mode is nrf52840.ThreadDeviceMode.FTD
            else (thread_types.ThreadRole.CHILD,)
        )

        async def _check_nrf_attached() -> ipaddress.IPv6Address:
            role = nrf_node.get_role()
            omr_addrs = nrf_node.get_omr_addresses(omr_prefix=favored_omr)
            if role in expected_roles and omr_addrs:
                return omr_addrs[0]
            raise RuntimeError(
                f"nRF52840 not attached with OMR yet: role={role}, "
                f"expected={expected_roles}, omr_addrs={omr_addrs}"
            )

        nrf_omr = await control_flows.retry_for_duration(
            _check_nrf_attached,
            duration=CONVERGENCE_TIMEOUT,
            retry_delay=POLL_INTERVAL,
        )
        _LOGGER.info("nRF52840 attached with OMR address: %s", nrf_omr)
        return nrf_omr
