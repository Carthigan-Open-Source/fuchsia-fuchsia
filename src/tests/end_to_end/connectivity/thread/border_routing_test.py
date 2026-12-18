# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Border Routing E2E tests for a Fuchsia Thread Border Router."""

from __future__ import annotations

import thread_border_router_base_test
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.affordances.connectivity.thread import types as thread_types
from honeydew.utils import control_flows
from mobly import asserts, test_runner


class BorderRoutingTest(
    thread_border_router_base_test.ThreadBorderRouterBaseTest
):
    """Border Routing E2E test suite for a single Fuchsia Thread Border Router."""

    async def test_create_thread_network(self) -> None:
        """TC 1.1.1.1: Verifies BR forms Thread network, learns AP PIO, and advertises OMR."""
        assert self.openwrt_ap is not None

        role = await self.dut.thread.get_role()
        asserts.assert_equal(
            role,
            thread_types.ThreadRole.LEADER,
            f"Expected Fuchsia BR role to be LEADER, got: {role}",
        )

        br_state = await self.dut.thread.get_border_routing_state()
        asserts.assert_equal(
            br_state,
            thread_types.BorderRoutingState.RUNNING,
            f"Expected Border Routing state to be RUNNING, got: {br_state}",
        )

        omr_prefixes = await self.dut.thread.get_omr_prefixes()
        asserts.assert_is_not_none(
            omr_prefixes.favored,
            f"Expected Fuchsia BR to advertise a favored OMR prefix, got: {omr_prefixes}",
        )
        asserts.assert_equal(
            omr_prefixes.local,
            omr_prefixes.favored,
            f"Expected single BR to favor its local OMR prefix, got: {omr_prefixes}",
        )
        asserts.assert_not_equal(
            omr_prefixes.favored,
            self.ap_ipv6_prefix.network,
            f"Expected OMR prefix to be distinct from AP PIO prefix {self.ap_ipv6_prefix.network}",
        )
        favored_omr = omr_prefixes.favored
        assert favored_omr is not None

        # TODO(https://fxbug.dev/598394512): Replace snapshot polling with a
        # fuchsia.net.interfaces/Watcher hanging get.
        # Netstack3 omits tentative addresses from list_interfaces() until DAD
        # completes on lowpan0, so poll for the BR's OMR address to be assigned.
        async def _check_lowpan_omr() -> None:
            interfaces = await self.dut.netstack.list_interfaces()
            lowpan_addrs = [
                addr
                for iface in interfaces
                if iface.port_class == netstack_types.PortClass.LOWPAN
                for addr in iface.ipv6_addresses
            ]
            if not any(addr in favored_omr for addr in lowpan_addrs):
                raise RuntimeError(
                    f"Expected lowpan0 IPv6 address in {favored_omr}, got: {lowpan_addrs}"
                )

        await control_flows.retry_for_duration(
            _check_lowpan_omr,
            duration=thread_border_router_base_test.CONVERGENCE_TIMEOUT,
            retry_delay=thread_border_router_base_test.POLL_INTERVAL,
        )

        dut_wlan_ula = await self.wait_for_dut_wlan_ipv6_in_prefix(
            self.ap_ipv6_prefix
        )
        # OpenWrtAP.ping() returns None if at least one reply succeeds and
        # raises if all pings fail or the command times out, failing the test.
        self.openwrt_ap.ping(str(dut_wlan_ula), count=3, timeout_sec=2)

    async def test_add_thread_end_node_ipv6_connectivity(self) -> None:
        """TC 1.1.1.2: Verifies end node OMR assignment and bidirectional IPv6 ping across BR."""
        assert self.nrf_node is not None
        assert self.openwrt_ap is not None

        omr_prefixes = await self.dut.thread.get_omr_prefixes()
        asserts.assert_is_not_none(
            omr_prefixes.favored,
            f"Expected Fuchsia BR to advertise a favored OMR prefix, got: {omr_prefixes}",
        )
        assert omr_prefixes.favored is not None
        favored_omr = omr_prefixes.favored

        nrf_role = self.nrf_node.get_role()
        asserts.assert_equal(
            nrf_role,
            thread_types.ThreadRole.CHILD,
            f"Expected nRF52840 to be attached as CHILD, got: {nrf_role}",
        )

        nrf_omr_addrs = self.nrf_node.get_omr_addresses(omr_prefix=favored_omr)
        asserts.assert_true(
            bool(nrf_omr_addrs),
            f"Expected nRF52840 to have an OMR address in {favored_omr}",
        )
        nrf_omr_ip = nrf_omr_addrs[0]

        ping_res = self.nrf_node.ping(self.ap_ipv6_ula, count=3)
        asserts.assert_greater(
            ping_res.received,
            0,
            f"Expected nRF52840 -> AP IPv6 ping to succeed, got: {ping_res}",
        )

        # OpenWrtAP.ping() returns None if at least one reply succeeds and
        # raises if all pings fail or the command times out, failing the test.
        self.openwrt_ap.ping(str(nrf_omr_ip), count=3, timeout_sec=2)


if __name__ == "__main__":
    test_runner.main()
