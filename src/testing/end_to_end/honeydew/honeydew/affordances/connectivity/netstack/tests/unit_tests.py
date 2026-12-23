# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for honeydew.affordances.connectivity.netstack."""

import asyncio
import contextlib
import functools
import subprocess
import types
import unittest
from collections.abc import Collection
from datetime import timedelta
from ipaddress import IPv4Address, IPv6Address
from typing import TypeVar
from unittest import mock

import fidl_fuchsia_net as f_net
import fidl_fuchsia_net_interfaces as f_net_interfaces
import fidl_fuchsia_net_root as f_net_root
import fuchsia_controller_py as fc
from fuchsia_controller_py import Channel, ZxStatus
from honeydew import affordances_capable
from honeydew import errors as honeydew_errors
from honeydew.affordances.connectivity.netstack import netstack
from honeydew.affordances.connectivity.netstack.errors import (
    NetstackError,
)
from honeydew.affordances.connectivity.netstack.types import (
    InterfaceProperties,
    PortClass,
)
from honeydew.errors import NotSupportedError
from honeydew.transports.ffx import errors as ffx_errors
from honeydew.transports.ffx import ffx as ffx_transport
from honeydew.transports.fuchsia_controller import (
    fuchsia_controller as fc_transport,
)
from honeydew.typing.custom_types import MacAddress
from mobly import signals

_TEST_MAC: MacAddress = MacAddress("12:34:56:78:90:ab")
_TEST_INTERFACE_ID: int = 1
_SHORT_TIMEOUT: timedelta = timedelta(milliseconds=200)

_T = TypeVar("_T")


async def _async_response(response: _T) -> _T:
    return response


async def _async_mac_response(
    response: f_net_root.InterfacesGetMacResult,
    /,
    *_args: object,
    **_kwargs: object,
) -> f_net_root.InterfacesGetMacResult:
    return response


def _never_match(_interfaces: Collection[InterfaceProperties]) -> None:
    return None


# pylint: disable=protected-access
class NetstackFCTests(unittest.IsolatedAsyncioTestCase):
    """Unit tests for honeydew.affordances.connectivity.netstack."""

    def setUp(self) -> None:
        super().setUp()
        self.reboot_affordance_obj = mock.MagicMock(
            spec=affordances_capable.RebootCapableDevice,
            autospec=True,
        )
        self.suspend_resume_affordance_obj = mock.MagicMock(
            spec=affordances_capable.SuspendResumeCapableDevice,
            autospec=True,
        )
        self.fc_transport_obj = mock.MagicMock(
            spec=fc_transport.FuchsiaController,
            autospec=True,
        )
        self.fc_transport_obj.ctx = fc.Context()

        def channel_create(
            self: fc_transport.FuchsiaController,
        ) -> tuple[fc.Channel, fc.Channel]:
            return self.ctx.channel_create()

        self.ffx_transport_obj = mock.MagicMock(
            spec=ffx_transport.FFX,
            autospec=True,
        )

        self.fc_transport_obj.channel_create = types.MethodType(
            channel_create, self.fc_transport_obj
        )

        self.ffx_transport_obj.run.return_value = "".join(
            netstack._REQUIRED_CAPABILITIES
        )

        self.netstack_obj = netstack.Netstack(
            device_name="fuchsia-emulator",
            ffx=self.ffx_transport_obj,
            fuchsia_controller=self.fc_transport_obj,
            reboot_affordance=self.reboot_affordance_obj,
            suspend_resume_affordance=self.suspend_resume_affordance_obj,
        )

        self.watcher: asyncio.Task[None] | None = None

    async def asyncTearDown(self) -> None:
        if self.watcher is not None:
            if not self.watcher.done():
                self.watcher.cancel()
            with contextlib.suppress(asyncio.CancelledError, ZxStatus):
                await self.watcher
        await super().asyncTearDown()

    def _setup_watcher(
        self,
        items: list[InterfaceProperties],
        events: list[f_net_interfaces.Event] | None = None,
        *,
        hang_after_events: bool = True,
        mac_side_effect: object | None = None,
    ) -> tuple[mock.Mock, mock.Mock]:
        state_proxy = mock.MagicMock(spec=f_net_interfaces.StateClient)

        def get_watcher(
            # pylint: disable-next=unused-argument
            options: f_net_interfaces.WatcherOptions,
            watcher: int,
        ) -> None:
            server = TestWatcherImpl(
                Channel(watcher),
                items=list(items),
                events=list(events) if events is not None else [],
                hang_after_events=hang_after_events,
            )
            self.watcher = asyncio.create_task(server.serve())

        get_watcher_mock = mock.Mock(wraps=get_watcher)
        state_proxy.get_watcher = get_watcher_mock
        self.netstack_obj._state_proxy = state_proxy

        interfaces_proxy = mock.MagicMock(spec=f_net_root.InterfacesClient)
        if mac_side_effect is not None:
            get_mac_mock = mock.Mock(side_effect=mac_side_effect)
        else:
            mac_result = f_net_root.InterfacesGetMacResult(
                response=f_net_root.InterfacesGetMacResponse(
                    mac=f_net.MacAddress(octets=list(bytes(_TEST_MAC))),
                )
            )
            get_mac_mock = mock.Mock(
                side_effect=functools.partial(_async_mac_response, mac_result)
            )
        interfaces_proxy.get_mac = get_mac_mock
        self.netstack_obj._interfaces_proxy = interfaces_proxy
        return get_watcher_mock, get_mac_mock

    def test_verify_supported(self) -> None:
        """Test if verify_supported works."""
        self.ffx_transport_obj.run.return_value = ""

        with self.assertRaises(NotSupportedError):
            netstack.Netstack(
                device_name="fuchsia-emulator",
                ffx=self.ffx_transport_obj,
                fuchsia_controller=self.fc_transport_obj,
                reboot_affordance=self.reboot_affordance_obj,
                suspend_resume_affordance=self.suspend_resume_affordance_obj,
            )

    def test_init_register_for_on_device_boot(self) -> None:
        """Test if Netstack registers on_device_boot."""
        self.reboot_affordance_obj.register_for_on_device_boot.assert_called_once_with(
            self.netstack_obj._connect_proxy
        )

    def test_init_register_for_on_device_resume(self) -> None:
        """Test if Netstack registers on_device_resume."""
        self.suspend_resume_affordance_obj.register_on_device_resume_fn.assert_called_once_with(
            self.netstack_obj._connect_proxy
        )

    def test_init_connect_proxy(self) -> None:
        """Test if Netstack connects to fuchsia.net.interface/State."""
        self.assertIsNotNone(self.netstack_obj._state_proxy)

    async def test_list_interfaces(self) -> None:
        """Test if list_interfaces works."""
        self.netstack_obj._state_proxy = mock.MagicMock(
            spec=f_net_interfaces.StateClient
        )

        def get_watcher(
            # pylint: disable-next=unused-argument
            options: f_net_interfaces.WatcherOptions,
            watcher: int,
        ) -> None:
            server = TestWatcherImpl(
                Channel(watcher),
                items=[
                    InterfaceProperties(
                        1,
                        "lo",
                        mac=_TEST_MAC,
                        ipv4_addresses=[IPv4Address("127.0.0.1")],
                        ipv6_addresses=[IPv6Address("fe80::1")],
                        port_class=PortClass.LOOPBACK,
                    ),
                    InterfaceProperties(
                        2,
                        "eth1",
                        mac=_TEST_MAC,
                        ipv4_addresses=[IPv4Address("192.168.42.1")],
                        ipv6_addresses=[],
                        port_class=PortClass.ETHERNET,
                    ),
                    InterfaceProperties(
                        3,
                        "wlan1",
                        mac=_TEST_MAC,
                        ipv4_addresses=[],
                        ipv6_addresses=[],
                        port_class=PortClass.WLAN_CLIENT,
                    ),
                ],
            )
            self.watcher = asyncio.create_task(server.serve())

        self.netstack_obj._state_proxy.get_watcher = mock.Mock(
            wraps=get_watcher,
        )

        self.netstack_obj._interfaces_proxy = mock.MagicMock(
            spec=f_net_root.InterfacesClient
        )

        mac_result = f_net_root.InterfacesGetMacResult(
            response=f_net_root.InterfacesGetMacResponse(
                mac=f_net.MacAddress(
                    octets=bytes(_TEST_MAC),
                ),
            )
        )

        self.netstack_obj._interfaces_proxy.get_mac.side_effect = [
            _async_response(mac_result),
            _async_response(mac_result),
            _async_response(mac_result),
        ]

        self.assertEqual(
            await self.netstack_obj.list_interfaces(),
            [
                InterfaceProperties(
                    1,
                    "lo",
                    mac=_TEST_MAC,
                    ipv4_addresses=[IPv4Address("127.0.0.1")],
                    ipv6_addresses=[IPv6Address("fe80::1")],
                    port_class=PortClass.LOOPBACK,
                ),
                InterfaceProperties(
                    2,
                    "eth1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[IPv4Address("192.168.42.1")],
                    ipv6_addresses=[],
                    port_class=PortClass.ETHERNET,
                ),
                InterfaceProperties(
                    3,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.WLAN_CLIENT,
                ),
            ],
        )

    async def test_wait_for_ipv4_addr_success(self) -> None:
        """Test wait_for_ipv4_addr succeeds on a Watcher changed delta."""
        updated = InterfaceProperties(
            _TEST_INTERFACE_ID,
            "wlan1",
            mac=_TEST_MAC,
            ipv4_addresses=[IPv4Address("192.168.1.1")],
            ipv6_addresses=[],
            port_class=PortClass.WLAN_CLIENT,
        )
        get_watcher, get_mac = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.WLAN_CLIENT,
                )
            ],
            events=[
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(
                        id_=_TEST_INTERFACE_ID,
                        addresses=updated.to_fidl().addresses,
                    )
                )
            ],
        )

        addr_v4 = await self.netstack_obj.wait_for_ipv4_addr(
            interface_id=_TEST_INTERFACE_ID
        )
        self.assertEqual(addr_v4, IPv4Address("192.168.1.1"))
        get_watcher.assert_called_once()
        get_mac.assert_called_once()

    async def test_wait_for_ipv6_addr_success(self) -> None:
        """Test wait_for_ipv6_addr succeeds on a Watcher changed delta."""
        updated = InterfaceProperties(
            _TEST_INTERFACE_ID,
            "wlan1",
            mac=_TEST_MAC,
            ipv4_addresses=[],
            ipv6_addresses=[IPv6Address("fe80::2")],
            port_class=PortClass.WLAN_CLIENT,
        )
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.WLAN_CLIENT,
                )
            ],
            events=[
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(
                        id_=_TEST_INTERFACE_ID,
                        addresses=updated.to_fidl().addresses,
                    )
                )
            ],
        )

        addr_v6 = await self.netstack_obj.wait_for_ipv6_addr(
            interface_id=_TEST_INTERFACE_ID,
            include_link_local=True,
        )
        self.assertEqual(addr_v6, IPv6Address("fe80::2"))
        get_watcher.assert_called_once()

    async def test_wait_for_ipv6_addr_ignores_link_local_by_default(
        self,
    ) -> None:
        """Test wait_for_ipv6_addr ignores fe80::2 and waits for fd00::1."""
        updated = InterfaceProperties(
            _TEST_INTERFACE_ID,
            "wlan1",
            mac=_TEST_MAC,
            ipv4_addresses=[],
            ipv6_addresses=[IPv6Address("fe80::2"), IPv6Address("fd00::1")],
            port_class=PortClass.WLAN_CLIENT,
        )
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[IPv6Address("fe80::2")],
                    port_class=PortClass.WLAN_CLIENT,
                )
            ],
            events=[
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(
                        id_=_TEST_INTERFACE_ID,
                        addresses=updated.to_fidl().addresses,
                    )
                )
            ],
        )

        addr_v6 = await self.netstack_obj.wait_for_ipv6_addr(
            interface_id=_TEST_INTERFACE_ID
        )
        self.assertEqual(addr_v6, IPv6Address("fd00::1"))
        get_watcher.assert_called_once()

    async def test_wait_for_ipv6_addr_link_local_only_timeout(self) -> None:
        """Test wait_for_ipv6_addr times out when only fe80::2 is present."""
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[IPv6Address("fe80::2")],
                    port_class=PortClass.WLAN_CLIENT,
                )
            ],
        )

        with self.assertRaises(NetstackError) as context:
            await self.netstack_obj.wait_for_ipv6_addr(
                interface_id=_TEST_INTERFACE_ID, timeout=_SHORT_TIMEOUT
            )

        self.assertIn(
            "Timed out after 0.2 seconds waiting for a routable (non-link-local) IPv6 address",
            str(context.exception),
        )
        get_watcher.assert_called_once()

    async def test_wait_for_addr_timeout(self) -> None:
        """Test wait_for_ipv4_addr times out when address never appears."""
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "wlan1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.WLAN_CLIENT,
                )
            ],
        )

        with self.assertRaises(NetstackError) as context:
            await self.netstack_obj.wait_for_ipv4_addr(
                interface_id=_TEST_INTERFACE_ID, timeout=_SHORT_TIMEOUT
            )

        self.assertIn("Timed out", str(context.exception))
        get_watcher.assert_called_once()

    async def test_wait_for_interface_success(self) -> None:
        """Test wait_for_interface succeeds when interface is added."""
        added_wlan = InterfaceProperties(
            2,
            "wlan1",
            mac=_TEST_MAC,
            ipv4_addresses=[],
            ipv6_addresses=[],
            port_class=PortClass.WLAN_CLIENT,
        )
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "eth1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.ETHERNET,
                )
            ],
            events=[f_net_interfaces.Event(added=added_wlan.to_fidl())],
        )

        iface = await self.netstack_obj.wait_for_interface(
            port_class=PortClass.WLAN_CLIENT
        )
        self.assertEqual(iface.id_, 2)
        self.assertEqual(iface.name, "wlan1")
        self.assertEqual(iface.port_class, PortClass.WLAN_CLIENT)
        get_watcher.assert_called_once()

    async def test_wait_for_interface_timeout(self) -> None:
        """Test wait_for_interface times out when interface never appears."""
        get_watcher, _ = self._setup_watcher(
            items=[
                InterfaceProperties(
                    _TEST_INTERFACE_ID,
                    "eth1",
                    mac=_TEST_MAC,
                    ipv4_addresses=[],
                    ipv6_addresses=[],
                    port_class=PortClass.ETHERNET,
                )
            ],
        )

        with self.assertRaises(NetstackError) as context:
            await self.netstack_obj.wait_for_interface(
                port_class=PortClass.WLAN_CLIENT, timeout=_SHORT_TIMEOUT
            )

        self.assertIn("Timed out", str(context.exception))
        get_watcher.assert_called_once()

    async def test_wait_for_interfaces_waits_for_idle(self) -> None:
        """Test predicate is not invoked until after the initial idle event."""
        self._setup_watcher(
            items=[
                InterfaceProperties(
                    1, "lo", _TEST_MAC, [], [], PortClass.LOOPBACK
                ),
                InterfaceProperties(
                    2, "lowpan0", _TEST_MAC, [], [], PortClass.LOWPAN
                ),
            ],
        )
        seen_counts: list[int] = []

        def _predicate(
            interfaces: Collection[InterfaceProperties],
        ) -> bool | None:
            seen_counts.append(len(interfaces))
            return False if len(interfaces) == 2 else None

        result = await self.netstack_obj.wait_for_interfaces(_predicate)
        self.assertIs(result, False)
        self.assertEqual(seen_counts, [2])

    async def test_wait_for_interfaces_handles_changed_and_removed(
        self,
    ) -> None:
        """Test partial changed deltas, empty address lists, and removal."""
        with_omr = InterfaceProperties(
            2,
            "lowpan0",
            _TEST_MAC,
            [],
            [IPv6Address("fd00:1::1")],
            PortClass.LOWPAN,
        )
        self._setup_watcher(
            items=[
                InterfaceProperties(
                    1,
                    "eth0",
                    _TEST_MAC,
                    [IPv4Address("192.0.2.1")],
                    [],
                    PortClass.ETHERNET,
                ),
                InterfaceProperties(
                    2, "lowpan0", _TEST_MAC, [], [], PortClass.LOWPAN
                ),
            ],
            events=[
                # Update only addresses on lowpan0; name/port_class/mac stay.
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(
                        id_=2, addresses=with_omr.to_fidl().addresses
                    )
                ),
                # Clear addresses on eth0 with an empty list (not None).
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(id_=1, addresses=[])
                ),
                # Remove eth0.
                f_net_interfaces.Event(removed=1),
            ],
        )

        eth0_cleared = False

        def _predicate(
            interfaces: Collection[InterfaceProperties],
        ) -> InterfaceProperties | None:
            nonlocal eth0_cleared
            by_id = {iface.id_: iface for iface in interfaces}
            if 1 in by_id and not by_id[1].ipv4_addresses:
                eth0_cleared = True
            if 1 in by_id or 2 not in by_id:
                return None
            return by_id[2]

        lowpan = await self.netstack_obj.wait_for_interfaces(_predicate)
        self.assertTrue(eth0_cleared)
        self.assertEqual(lowpan, with_omr)

    async def test_wait_for_interfaces_ignores_untracked_events(self) -> None:
        """Test queued changed/removed for an already-gone interface are ignored."""
        not_found = f_net_root.InterfacesGetMacResult(
            err=f_net_root.InterfacesGetMacError.NOT_FOUND
        )
        ok_mac = f_net_root.InterfacesGetMacResult(
            response=f_net_root.InterfacesGetMacResponse(
                mac=f_net.MacAddress(octets=list(bytes(_TEST_MAC))),
            )
        )
        added = InterfaceProperties(
            2, "wlan0", _TEST_MAC, [], [], PortClass.WLAN_CLIENT
        )
        self._setup_watcher(
            items=[
                InterfaceProperties(
                    1, "gone", _TEST_MAC, [], [], PortClass.ETHERNET
                )
            ],
            events=[
                f_net_interfaces.Event(
                    changed=f_net_interfaces.Properties(id_=1, name="gone2")
                ),
                f_net_interfaces.Event(removed=1),
                f_net_interfaces.Event(added=added.to_fidl()),
            ],
            mac_side_effect=[
                _async_response(not_found),
                _async_response(ok_mac),
            ],
        )

        iface = await self.netstack_obj.wait_for_interface(
            PortClass.WLAN_CLIENT
        )
        self.assertEqual(iface.id_, 2)

    async def test_wait_for_interfaces_invalid_event_order(self) -> None:
        """Test invalid Watcher event order raises NetstackError."""
        self._setup_watcher(
            items=[],
            events=[
                f_net_interfaces.Event(idle=f_net_interfaces.Empty()),
            ],
        )
        with self.assertRaisesRegex(
            NetstackError, "Expected added, changed, or removed"
        ):
            await self.netstack_obj.wait_for_interfaces(_never_match)

    async def test_wait_for_interfaces_timeout_includes_description(
        self,
    ) -> None:
        """Test timeout error includes custom description and last state."""
        self._setup_watcher(
            items=[
                InterfaceProperties(
                    1, "lo", _TEST_MAC, [], [], PortClass.LOOPBACK
                )
            ],
        )
        with self.assertRaises(NetstackError) as context:
            await self.netstack_obj.wait_for_interfaces(
                _never_match,
                timeout=_SHORT_TIMEOUT,
                description="lowpan0 OMR address",
            )
        self.assertIn("lowpan0 OMR address", str(context.exception))
        self.assertIn("lo", str(context.exception))

    async def test_wait_for_interfaces_watcher_closed(self) -> None:
        """Test peer closure raises NetstackError."""
        self._setup_watcher(items=[], events=[], hang_after_events=False)
        with self.assertRaisesRegex(NetstackError, r"Watcher\.Watch\(\) error"):
            await self.netstack_obj.wait_for_interfaces(_never_match)

    async def test_wait_for_interfaces_watcher_zx_status(self) -> None:
        """Test ZxStatus (such as EpitaphError) from watch raises NetstackError."""
        fake_watcher = mock.MagicMock(spec=f_net_interfaces.WatcherClient)
        fake_watcher.watch = mock.AsyncMock(
            side_effect=ZxStatus(ZxStatus.ZX_ERR_PEER_CLOSED)
        )
        with mock.patch.object(
            self.netstack_obj,
            "_create_watcher",
            autospec=True,
            return_value=fake_watcher,
        ):
            with self.assertRaisesRegex(
                NetstackError, r"Watcher\.Watch\(\) error"
            ):
                await self.netstack_obj.wait_for_interfaces(_never_match)
        fake_watcher.close_cleanly.assert_called_once()

    async def test_list_interfaces_watcher_zx_status(self) -> None:
        """Test list_interfaces wraps ZxStatus from watch in NetstackError."""
        fake_watcher = mock.MagicMock(spec=f_net_interfaces.WatcherClient)
        fake_watcher.watch = mock.AsyncMock(
            side_effect=ZxStatus(ZxStatus.ZX_ERR_PEER_CLOSED)
        )
        with mock.patch.object(
            self.netstack_obj,
            "_create_watcher",
            autospec=True,
            return_value=fake_watcher,
        ):
            with self.assertRaisesRegex(
                NetstackError, r"Watcher\.Watch\(\) error"
            ):
                await self.netstack_obj.list_interfaces()
        fake_watcher.close_cleanly.assert_called_once()

    def test_interface_properties_apply_changes_mismatched_id(self) -> None:
        """Test apply_changes rejects a Properties update for another ID."""
        iface = InterfaceProperties(
            1, "lo", _TEST_MAC, [], [], PortClass.LOOPBACK
        )
        with self.assertRaises(AssertionError):
            iface.apply_changes(f_net_interfaces.Properties(id_=2, name="eth0"))

    def test_interface_properties_apply_changes_preserves_port_class(
        self,
    ) -> None:
        """Test apply_changes passes through immutable port_class unchanged."""
        iface = InterfaceProperties(
            1, "lo", _TEST_MAC, [], [], PortClass.LOOPBACK
        )
        updated = iface.apply_changes(
            f_net_interfaces.Properties(id_=1, name="lo-renamed")
        )
        self.assertEqual(updated.name, "lo-renamed")
        self.assertIs(updated.port_class, PortClass.LOOPBACK)

    async def test_ping_success(self) -> None:
        """Test successful ping execution and output parsing."""
        ping_output = (
            "Count: 3, Interval: 1000 ms, Timeout: 1000 ms, Message: This is an echo message!, Message size: 24 bytes, Source interface: (null), Destination: 8.8.8.8\n"
            "PING4 8.8.8.8 (8.8.8.8)\n"
            "33 bytes from 8.8.8.8 : icmp_seq=1 rtt=42.994 ms\n"
            "33 bytes from 8.8.8.8 : icmp_seq=2 rtt=22.378 ms\n"
            "33 bytes from 8.8.8.8 : icmp_seq=3 rtt=19.075 ms\n"
            "--- 8.8.8.8 ping statistics ---\n"
            "3 packets transmitted, 3 received, 0% packet loss, time 2008 ms\n"
            "RTT Min/Max/Avg = [ 19.075 / 42.994 / 28.149 ] ms\n"
        )
        self.ffx_transport_obj.run_shell_cmd.return_value = ping_output

        res = await self.netstack_obj.ping("8.8.8.8", count=3)
        self.ffx_transport_obj.run_shell_cmd.assert_called_once_with(
            "ping -c 3 -i 1000 -t 1000 -s 25 8.8.8.8", capture_output=True
        )
        self.assertEqual(res.raw_output, ping_output)
        self.assertEqual(res.requested, 3)
        self.assertTrue(res.all_pings_received)
        self.assertTrue(res.any_pings_received)
        self.assertEqual(res.transmitted, 3)
        self.assertEqual(res.received, 3)
        self.assertEqual(res.rtt_min_ms, 19.075)
        self.assertEqual(res.rtt_max_ms, 42.994)
        self.assertEqual(res.rtt_avg_ms, 28.149)

    async def test_ping_custom_interval_timeout(self) -> None:
        """Test ping with custom interval and timeout."""
        ping_output = (
            "Count: 2, Interval: 500 ms, Timeout: 2000 ms, Message: This is an echo message!, Message size: 24 bytes, Source interface: (null), Destination: 8.8.8.8\n"
            "PING4 8.8.8.8 (8.8.8.8)\n"
            "33 bytes from 8.8.8.8 : icmp_seq=1 rtt=42.994 ms\n"
            "33 bytes from 8.8.8.8 : icmp_seq=2 rtt=22.378 ms\n"
            "--- 8.8.8.8 ping statistics ---\n"
            "2 packets transmitted, 2 received, 0% packet loss, time 1008 ms\n"
            "RTT Min/Max/Avg = [ 22.378 / 42.994 / 32.686 ] ms\n"
        )
        self.ffx_transport_obj.run_shell_cmd.return_value = ping_output

        res = await self.netstack_obj.ping(
            "8.8.8.8",
            count=2,
            interval=timedelta(milliseconds=500),
            timeout=timedelta(seconds=2),
        )
        self.ffx_transport_obj.run_shell_cmd.assert_called_once_with(
            "ping -c 2 -i 500 -t 2000 -s 25 8.8.8.8", capture_output=True
        )
        self.assertEqual(res.raw_output, ping_output)
        self.assertEqual(res.requested, 2)
        self.assertTrue(res.all_pings_received)
        self.assertTrue(res.any_pings_received)
        self.assertEqual(res.transmitted, 2)
        self.assertEqual(res.received, 2)

    async def test_ping_partial_loss(self) -> None:
        """Test ping parsing when some packets are lost but exit status is 0."""
        ping_output = (
            "Count: 3, Interval: 1000 ms, Timeout: 1000 ms, Message: This is an echo message!, Message size: 24 bytes, Source interface: (null), Destination: 8.8.8.8\n"
            "PING4 8.8.8.8 (8.8.8.8)\n"
            "33 bytes from 8.8.8.8 : icmp_seq=1 rtt=42.994 ms\n"
            "ping: Timeout after 1000 ms\n"
            "33 bytes from 8.8.8.8 : icmp_seq=3 rtt=19.075 ms\n"
            "--- 8.8.8.8 ping statistics ---\n"
            "3 packets transmitted, 2 received, 33% packet loss, time 2008 ms\n"
            "RTT Min/Max/Avg = [ 19.075 / 42.994 / 31.034 ] ms\n"
        )
        self.ffx_transport_obj.run_shell_cmd.return_value = ping_output

        res = await self.netstack_obj.ping("8.8.8.8", count=3)
        self.assertEqual(res.raw_output, ping_output)
        self.assertEqual(res.requested, 3)
        self.assertFalse(res.all_pings_received)
        self.assertTrue(res.any_pings_received)
        self.assertEqual(res.transmitted, 3)
        self.assertEqual(res.received, 2)
        self.assertEqual(res.rtt_min_ms, 19.075)
        self.assertEqual(res.rtt_max_ms, 42.994)
        self.assertEqual(res.rtt_avg_ms, 31.034)

    async def test_ping_fallback_parsing_success(self) -> None:
        """Test ping fallback parsing when summary line is missing but exit status is 0."""
        ping_output = (
            "Count: 3, Interval: 1000 ms, Timeout: 1000 ms, Message: This is an echo message!, Message size: 24 bytes, Source interface: (null), Destination: 8.8.8.8\n"
            "PING4 8.8.8.8 (8.8.8.8)\n"
            "33 bytes from 8.8.8.8 : icmp_seq=1 rtt=42.994 ms\n"
            "ping: Timeout after 1000 ms\n"
            "33 bytes from 8.8.8.8 : icmp_seq=3 rtt=19.075 ms\n"
            "ping: Could not send packet: Network unreachable\n"
        )
        self.ffx_transport_obj.run_shell_cmd.return_value = ping_output

        res = await self.netstack_obj.ping("8.8.8.8", count=3)
        self.assertEqual(res.raw_output, ping_output)
        self.assertEqual(res.requested, 3)
        self.assertFalse(res.all_pings_received)
        self.assertTrue(res.any_pings_received)
        self.assertEqual(res.received, 2)
        self.assertEqual(res.transmitted, 4)

    async def test_ping_raises_on_unexpected_honeydew_error(self) -> None:
        """Test ping wraps other Honeydew errors from the shell command in
        NetstackError."""
        self.ffx_transport_obj.run_shell_cmd.side_effect = (
            honeydew_errors.DeviceNotConnectedError("not connected")
        )

        with self.assertRaises(NetstackError):
            await self.netstack_obj.ping("8.8.8.8", count=3)

    async def test_ping_propagates_unexpected_exceptions(self) -> None:
        """Test ping propagates unexpected exceptions (e.g. Mobly signals)
        raised by the shell command."""
        self.ffx_transport_obj.run_shell_cmd.side_effect = signals.TestAbortAll(
            "abort"
        )

        with self.assertRaises(signals.TestAbortAll):
            await self.netstack_obj.ping("8.8.8.8", count=3)

    async def test_ping_failure_cause_traversal(self) -> None:
        """Test ping failure extraction from CalledProcessError chain."""
        fail_output = (
            "Count: 3, Interval: 1000 ms, Timeout: 1000 ms, Message: This is an echo message!, Message size: 24 bytes, Source interface: (null), Destination: 8.8.8.8\n"
            "PING4 8.8.8.8 (8.8.8.8)\n"
            "ping: Timeout after 1000 ms\n"
            "ping: Timeout after 1000 ms\n"
            "ping: Timeout after 1000 ms\n"
            "--- 8.8.8.8 ping statistics ---\n"
            "3 packets transmitted, 0 received, 100% packet loss, time 2008 ms\n"
        )

        cpe = subprocess.CalledProcessError(
            returncode=1,
            cmd=["ffx", "target", "shell", "ping", "..."],
            output=fail_output,
            stderr="some stderr",
        )
        hce = honeydew_errors.HostCmdError("Command failed...")
        hce.__cause__ = cpe
        fce = ffx_errors.FfxCommandError(hce)
        fce.__cause__ = hce

        self.ffx_transport_obj.run_shell_cmd.side_effect = fce

        with self.assertRaises(NetstackError) as context:
            await self.netstack_obj.ping("8.8.8.8", count=3)

        self.assertIn("exit status 1", str(context.exception))
        self.assertIn(fail_output, str(context.exception))
        self.assertIn("some stderr", str(context.exception))


class TestWatcherImpl(f_net_interfaces.WatcherServer):
    """Iterator for netstack events."""

    def __init__(
        self,
        server: Channel,
        items: list[InterfaceProperties],
        events: list[f_net_interfaces.Event] | None = None,
        *,
        hang_after_events: bool = False,
    ) -> None:
        super().__init__(server)
        self._items = items
        self._events = events if events is not None else []
        self._hang_after_events = hang_after_events
        self._idle_sent = False

    async def watch(
        self,
    ) -> f_net_interfaces.WatcherWatchResponse:
        """Get next interface watcher event."""
        if self._items:
            return f_net_interfaces.WatcherWatchResponse(
                event=f_net_interfaces.Event(
                    existing=self._items.pop(0).to_fidl()
                )
            )
        if not self._idle_sent:
            self._idle_sent = True
            return f_net_interfaces.WatcherWatchResponse(
                event=f_net_interfaces.Event(idle=f_net_interfaces.Empty())
            )
        if self._events:
            return f_net_interfaces.WatcherWatchResponse(
                event=self._events.pop(0)
            )
        if self._hang_after_events:
            await asyncio.Event().wait()
        raise ZxStatus(ZxStatus.ZX_ERR_PEER_CLOSED)


if __name__ == "__main__":
    unittest.main()
