# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for usb_lib.cdc_ssh."""

import datetime
import ipaddress
import json
import os
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

from honeydew import errors as honeydew_errors
from honeydew.affordances.connectivity.netstack import types as netstack_types
from honeydew.transports.ffx import types as ffx_types
from honeydew.utils import deadline as honeydew_deadline
from usb_lib import cdc_ssh, sysfs_usb


def _make_iface(
    name: str,
    port_class: netstack_types.PortClass,
    ipv6_addresses: list[ipaddress.IPv6Address],
) -> netstack_types.InterfaceProperties:
    return netstack_types.InterfaceProperties(
        id_=1,
        name=name,
        mac=None,
        ipv4_addresses=[],
        ipv6_addresses=ipv6_addresses,
        port_class=port_class,
    )


def _create_sysfs_cdc_device(
    root: pathlib.Path,
    dev_name: str,
    serial: str,
    host_iface: str | None,
    *,
    iface_class: str = "02",
    iface_subclass: str = "06",
) -> pathlib.Path:
    dev = root / dev_name
    dev.mkdir()
    (dev / "serial").write_text(f"{serial}\n", encoding="utf-8")
    (dev / "idVendor").write_text("18d1\n", encoding="utf-8")
    if host_iface is not None:
        iface = root / f"{dev_name}:1.0"
        (iface / "net" / host_iface).mkdir(parents=True)
        (iface / "bInterfaceClass").write_text(iface_class, encoding="utf-8")
        (iface / "bInterfaceSubClass").write_text(
            iface_subclass, encoding="utf-8"
        )
    return dev


class CdcSshSysfsTest(unittest.TestCase):
    """Tests sysfs host CDC interface discovery."""

    def test_find_host_cdc_interface_prefers_cdc_ecm_and_ncm(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            dev = root / "1-2"
            dev.mkdir()
            (dev / "serial").write_text("ABC123\n", encoding="utf-8")
            (dev / "idVendor").write_text("18D1\n", encoding="utf-8")

            # Non-CDC interface with a net directory comes first lexically.
            other_iface = root / "1-2:1.0"
            (other_iface / "net" / "eth_other").mkdir(parents=True)
            (other_iface / "bInterfaceClass").write_text("ff", encoding="utf-8")
            (other_iface / "bInterfaceSubClass").write_text(
                "01", encoding="utf-8"
            )

            # CDC-NCM interface should be preferred.
            ncm_iface = root / "1-2:1.2"
            (ncm_iface / "net" / "enx001122334455").mkdir(parents=True)
            (ncm_iface / "bInterfaceClass").write_text("02", encoding="utf-8")
            (ncm_iface / "bInterfaceSubClass").write_text(
                "0D", encoding="utf-8"
            )

            self.assertEqual(
                cdc_ssh._find_host_cdc_interface("ABC123", sysfs_usb_root=root),
                ("enx001122334455", True),
            )

    def test_find_host_cdc_interface_falls_back_at_debug(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            dev = root / "2-1"
            dev.mkdir()
            (dev / "serial").write_text("SER999", encoding="utf-8")
            (dev / "idVendor").write_text("18d1", encoding="utf-8")

            nested_iface = dev / "2-1:1.0"
            (nested_iface / "net" / "usb0").mkdir(parents=True)
            (nested_iface / "bInterfaceClass").write_text(
                "ef", encoding="utf-8"
            )
            (nested_iface / "bInterfaceSubClass").write_text(
                "04", encoding="utf-8"
            )

            with self.assertLogs(sysfs_usb.__name__, level="DEBUG") as logs:
                found = cdc_ssh._find_host_cdc_interface(
                    "SER999", sysfs_usb_root=root
                )
            self.assertEqual(found, ("usb0", True))
            self.assertIn("falling back to usb0", "\n".join(logs.output))

    def test_find_host_device_with_custom_root_and_net_interfaces(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            dev = root / "1-4"
            dev.mkdir()
            (dev / "serial").write_text("SER_DEV", encoding="utf-8")
            (dev / "idVendor").write_text("18d1", encoding="utf-8")
            (dev / "idProduct").write_text("a020", encoding="utf-8")
            (dev / "busnum").write_text("3", encoding="utf-8")
            (dev / "devnum").write_text("12", encoding="utf-8")

            iface = root / "1-4:1.0"
            (iface / "net" / "enx_cdc").mkdir(parents=True)
            (iface / "bInterfaceClass").write_text("02", encoding="utf-8")
            (iface / "bInterfaceSubClass").write_text("06", encoding="utf-8")
            (iface / "bInterfaceProtocol").write_text("00", encoding="utf-8")

            found = sysfs_usb.find_host_device("SER_DEV", sysfs_usb_root=root)
            self.assertEqual(
                found,
                sysfs_usb.HostDevice(
                    pid=0xA020,
                    dev_path="/dev/bus/usb/003/012",
                    interfaces=["02/06/00"],
                    net_interfaces=["enx_cdc"],
                ),
            )

    def test_find_host_cdc_interface_handles_non_utf8_and_missing_netdev(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            # Unrelated device with invalid UTF-8 bytes in serial attribute.
            bad_dev = root / "1-0"
            bad_dev.mkdir()
            (bad_dev / "serial").write_bytes(b"\xff\xfeBAD")

            _create_sysfs_cdc_device(root, "1-1", "SER_NO_NET", host_iface=None)
            self.assertEqual(
                cdc_ssh._find_host_cdc_interface(
                    "SER_NO_NET", sysfs_usb_root=root
                ),
                (None, True),
            )

            wrong_vid = root / "1-2"
            wrong_vid.mkdir()
            (wrong_vid / "serial").write_text("SER_WRONG", encoding="utf-8")
            (wrong_vid / "idVendor").write_text("1234", encoding="utf-8")
            (root / "1-2:1.0" / "net" / "usb0").mkdir(parents=True)

            self.assertEqual(
                cdc_ssh._find_host_cdc_interface(
                    "SER_WRONG", sysfs_usb_root=root
                ),
                (None, False),
            )
            self.assertEqual(
                cdc_ssh._find_host_cdc_interface("", sysfs_usb_root=root),
                (None, False),
            )
            self.assertEqual(
                cdc_ssh._find_host_cdc_interface(
                    "SER_NO_NET", sysfs_usb_root=root / "nonexistent"
                ),
                (None, False),
            )


class CdcSshAddressExtractionTest(unittest.TestCase):
    """Tests Netstack IPv6 filtering and FFX target list fallback."""

    def test_is_link_local_ipv6_rejects_malformed_fe80_prefix(self) -> None:
        self.assertTrue(cdc_ssh._is_link_local_ipv6("fe80::1"))
        self.assertFalse(cdc_ssh._is_link_local_ipv6("2001:db8::1"))
        self.assertFalse(cdc_ssh._is_link_local_ipv6("fe80:not-an-ip"))
        self.assertFalse(cdc_ssh._is_link_local_ipv6("fe80:1 foo"))

    def test_extract_cdc_ethernet_ipv6s_filters_and_orders_link_local(
        self,
    ) -> None:
        interfaces = [
            _make_iface(
                "lo",
                netstack_types.PortClass.LOOPBACK,
                [ipaddress.IPv6Address("::1")],
            ),
            _make_iface(
                "wlan0",
                netstack_types.PortClass.WLAN_CLIENT,
                [ipaddress.IPv6Address("fe80::cafe:1")],
            ),
            _make_iface(
                "eth0",
                netstack_types.PortClass.ETHERNET,
                [
                    ipaddress.IPv6Address("2001:db8::1"),
                    ipaddress.IPv6Address("fe80::1:2:3"),
                ],
            ),
        ]

        self.assertSequenceEqual(
            cdc_ssh._extract_cdc_ethernet_ipv6s(interfaces),
            (
                ("fe80::1:2:3", "eth0"),
                ("2001:db8::1", "eth0"),
            ),
        )

    def test_find_host_iface_via_ffx_matches_device_name_and_zone(self) -> None:
        dut = mock.MagicMock()
        dut.device_name = "iris-dut"
        dut.ffx.run.return_value = json.dumps(
            [
                {
                    "nodename": "other-dut",
                    "addresses": [{"type": "Ip", "ip": "fe80::1:2%eth_wrong"}],
                },
                {
                    "nodename": "iris-dut",
                    "addresses": [
                        {"type": "Ip", "ip": "fe80::99%eth_no_match"},
                        {"type": "Ip", "ip": "fe80::0001:0002%enxabc"},
                    ],
                },
            ]
        )

        deadline = honeydew_deadline.Deadline.from_timeout(
            datetime.timedelta(seconds=60.0)
        )
        match = cdc_ssh._find_host_iface_via_ffx(
            dut, ("fe80::1:2",), deadline=deadline
        )
        self.assertEqual(match, ("fe80::1:2", "enxabc"))
        dut.ffx.run.assert_called_once()
        args, kwargs = dut.ffx.run.call_args
        self.assertSequenceEqual(
            args[0], ("target", "list", "--no-usb", "--no-probe")
        )
        self.assertFalse(kwargs["include_target"])
        self.assertEqual(kwargs["machine"], ffx_types.MachineFormat.JSON)
        self.assertGreater(kwargs["timeout"], 0.0)
        self.assertLessEqual(
            kwargs["timeout"], cdc_ssh._FFX_TARGET_LIST_TIMEOUT_SEC
        )
        self.assertFalse(kwargs["log_status_on_failure"])

    def test_find_host_iface_via_ffx_handles_unknown_indexed_and_null_addrs(
        self,
    ) -> None:
        dut = mock.MagicMock()
        dut.device_name = "iris-dut"
        dut.ffx.run.return_value = json.dumps(
            [
                {
                    "nodename": "<unknown-0>",
                    "addresses": None,
                },
                {
                    "nodename": "<unknown-1>",
                    "addresses": [
                        {"type": "VSock", "cid": 7},
                        {"type": "Ip", "ip": "fe80::1"},
                        {"type": "Ip", "ip": "fe80::1%enx_unknown"},
                    ],
                },
            ]
        )
        deadline = honeydew_deadline.Deadline.from_timeout(
            datetime.timedelta(seconds=30.0)
        )
        self.assertEqual(
            cdc_ssh._find_host_iface_via_ffx(
                dut, ("fe80::1",), deadline=deadline
            ),
            ("fe80::1", "enx_unknown"),
        )

        dut.ffx.run.side_effect = honeydew_errors.HoneydewError("ffx failed")
        self.assertIsNone(
            cdc_ssh._find_host_iface_via_ffx(
                dut, ("fe80::1",), deadline=deadline
            )
        )


class CdcSshDiscoveryTest(unittest.IsolatedAsyncioTestCase):
    """Tests async CDC endpoint discovery."""

    @mock.patch.object(
        cdc_ssh, "_probe_cdc_ipv6_reachable", autospec=True, return_value=True
    )
    async def test_discover_cdc_endpoint_polls_then_resolves_via_sysfs(
        self, mock_probe: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _create_sysfs_cdc_device(root, "1-3", "SER_DUT", "enx1234")

            dut = mock.MagicMock()
            dut.device_name = "iris-dut"
            dut.serial_number = mock.AsyncMock(return_value="SER_DUT")
            dut.netstack.list_interfaces = mock.AsyncMock(
                side_effect=[
                    [
                        _make_iface(
                            "wlan0",
                            netstack_types.PortClass.WLAN_CLIENT,
                            [ipaddress.IPv6Address("fe80::9999")],
                        )
                    ],
                    [
                        _make_iface(
                            "eth0",
                            netstack_types.PortClass.ETHERNET,
                            [ipaddress.IPv6Address("fe80::1234")],
                        )
                    ],
                ]
            )

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                timeout_sec=5.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=root,
            )

            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint(
                    dut_ipv6="fe80::1234",
                    dut_iface_name="eth0",
                    host_iface_name="enx1234",
                ),
            )
            self.assertEqual(endpoint.target_addr, "fe80::1234%enx1234")
            mock_probe.assert_called_once()
            self.assertEqual(
                mock_probe.call_args.args, ("fe80::1234", "enx1234")
            )
            self.assertGreater(mock_probe.call_args.kwargs["timeout_sec"], 0.0)

    @mock.patch.object(
        cdc_ssh, "_probe_cdc_ipv6_reachable", autospec=True, return_value=True
    )
    async def test_discover_cdc_endpoint_reconnects_stale_netstack_proxy(
        self, _mock_probe: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _create_sysfs_cdc_device(root, "1-3", "SER_RECONN", "enx_reconn")

            dut = mock.MagicMock()
            dut.device_name = "iris-dut"
            dut.serial_number = mock.AsyncMock(return_value="SER_RECONN")
            dut.netstack._connect_proxy = mock.MagicMock()
            dut.netstack.list_interfaces = mock.AsyncMock(
                side_effect=[
                    honeydew_errors.HoneydewError("stale FDomain context"),
                    [
                        _make_iface(
                            "eth0",
                            netstack_types.PortClass.ETHERNET,
                            [ipaddress.IPv6Address("fe80::4321")],
                        )
                    ],
                ]
            )

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                timeout_sec=2.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=root,
            )
            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint("fe80::4321", "eth0", "enx_reconn"),
            )
            dut.netstack._connect_proxy.assert_called_once_with()

    @mock.patch.object(cdc_ssh, "_probe_cdc_ipv6_reachable", autospec=True)
    async def test_discover_cdc_endpoint_multi_eth_prefers_sysfs_over_ffx(
        self, mock_probe: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _create_sysfs_cdc_device(root, "1-4", "SER_MULTI", "enx_usb")

            dut = mock.MagicMock()
            dut.device_name = "iris-dut"
            dut.serial_number = mock.AsyncMock(
                side_effect=honeydew_errors.HoneydewError("no fidl serial")
            )
            target_info = mock.MagicMock()
            target_info.device.serial_number = "SER_MULTI"
            dut.ffx.get_target_info_from_target_show.return_value = target_info
            # If ffx target list ran ahead of sysfs probing, it would pick
            # eth_mgmt instead of eth_usb.
            dut.ffx.run.return_value = json.dumps(
                [
                    {
                        "nodename": "iris-dut",
                        "addresses": [
                            {"type": "Ip", "ip": "fe80::11%eth_mgmt"}
                        ],
                    }
                ]
            )
            dut.netstack.list_interfaces = mock.AsyncMock(
                return_value=[
                    _make_iface(
                        "eth_mgmt",
                        netstack_types.PortClass.ETHERNET,
                        [ipaddress.IPv6Address("fe80::11")],
                    ),
                    _make_iface(
                        "eth_usb",
                        netstack_types.PortClass.ETHERNET,
                        [ipaddress.IPv6Address("fe80::22")],
                    ),
                ]
            )
            mock_probe.side_effect = [False, True]

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                timeout_sec=2.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=root,
            )
            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint(
                    dut_ipv6="fe80::22",
                    dut_iface_name="eth_usb",
                    host_iface_name="enx_usb",
                ),
            )
            dut.ffx.run.assert_not_called()
            dut.ffx.get_target_info_from_target_show.assert_called_once()
            self.assertGreater(
                dut.ffx.get_target_info_from_target_show.call_args.kwargs[
                    "timeout"
                ],
                0.0,
            )
            self.assertSequenceEqual(
                tuple(call.args for call in mock_probe.call_args_list),
                (("fe80::11", "enx_usb"), ("fe80::22", "enx_usb")),
            )

    @mock.patch.object(cdc_ssh, "_probe_cdc_ipv6_reachable", autospec=True)
    async def test_discover_cdc_endpoint_waits_for_dad_and_sysfs_netdev(
        self, mock_probe: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            # USB device exists in sysfs, but netdev has not bound yet.
            dev = _create_sysfs_cdc_device(
                root, "1-5", "SER_DAD", host_iface=None
            )

            dut = mock.MagicMock()
            dut.device_name = "iris-dut"
            dut.serial_number = mock.AsyncMock(return_value="SER_DAD")
            dut.ffx.run.return_value = json.dumps(
                [
                    {
                        "nodename": "iris-dut",
                        "addresses": [
                            {"type": "Ip", "ip": "fe80::11%eth_mgmt"}
                        ],
                    }
                ]
            )
            dut.netstack.list_interfaces = mock.AsyncMock(
                return_value=[
                    _make_iface(
                        "eth_mgmt",
                        netstack_types.PortClass.ETHERNET,
                        [ipaddress.IPv6Address("fe80::11")],
                    ),
                    # USB interface still undergoing DAD (empty ipv6_addresses).
                    _make_iface(
                        "eth_usb",
                        netstack_types.PortClass.ETHERNET,
                        [],
                    ),
                ]
            )

            poll_count = 0

            def _probe_side_effect(
                ipv6: str, host_iface: str, **_kwargs: object
            ) -> bool:
                nonlocal poll_count
                poll_count += 1
                # Simulate DAD completing after the first sysfs-bound probe.
                return poll_count >= 2 and ipv6 == "fe80::22"

            mock_probe.side_effect = _probe_side_effect

            async def _list_ifaces_progressing() -> (
                list[netstack_types.InterfaceProperties]
            ):
                if len(dut.netstack.list_interfaces.call_args_list) == 2:
                    # Bind netdev in sysfs on second poll while DAD still runs.
                    iface = root / "1-5:1.0"
                    (iface / "net" / "enx_dad").mkdir(parents=True)
                    (iface / "bInterfaceClass").write_text(
                        "02", encoding="utf-8"
                    )
                    (iface / "bInterfaceSubClass").write_text(
                        "06", encoding="utf-8"
                    )
                if len(dut.netstack.list_interfaces.call_args_list) >= 3:
                    return [
                        _make_iface(
                            "eth_mgmt",
                            netstack_types.PortClass.ETHERNET,
                            [ipaddress.IPv6Address("fe80::11")],
                        ),
                        _make_iface(
                            "eth_usb",
                            netstack_types.PortClass.ETHERNET,
                            [ipaddress.IPv6Address("fe80::22")],
                        ),
                    ]
                return [
                    _make_iface(
                        "eth_mgmt",
                        netstack_types.PortClass.ETHERNET,
                        [ipaddress.IPv6Address("fe80::11")],
                    ),
                    _make_iface(
                        "eth_usb",
                        netstack_types.PortClass.ETHERNET,
                        [],
                    ),
                ]

            dut.netstack.list_interfaces = mock.AsyncMock(
                side_effect=_list_ifaces_progressing
            )

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                timeout_sec=2.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=root,
            )
            self.assertTrue(dev.exists())
            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint("fe80::22", "eth_usb", "enx_dad"),
            )
            dut.ffx.run.assert_not_called()

    async def test_discover_cdc_endpoint_falls_back_to_ffx(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            dut = mock.MagicMock()
            dut.device_name = "iris-dut"
            dut.serial_number = mock.AsyncMock(return_value=None)
            dut.ffx.get_target_info_from_target_show.side_effect = (
                honeydew_errors.HoneydewError("no target show")
            )
            dut.ffx.run.return_value = json.dumps(
                [
                    {
                        "nodename": "iris-dut",
                        "addresses": [{"type": "Ip", "ip": "fe80::55%usb_cdc"}],
                    }
                ]
            )
            dut.netstack.list_interfaces = mock.AsyncMock(
                return_value=[
                    _make_iface(
                        "eth_usb",
                        netstack_types.PortClass.ETHERNET,
                        [ipaddress.IPv6Address("fe80::55")],
                    )
                ]
            )

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                timeout_sec=2.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=pathlib.Path(tmp),
            )
            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint(
                    dut_ipv6="fe80::55",
                    dut_iface_name="eth_usb",
                    host_iface_name="usb_cdc",
                ),
            )

    async def test_discover_cdc_endpoint_timeout_raises_runtime_error(
        self,
    ) -> None:
        dut = mock.MagicMock()
        dut.device_name = "iris-dut"
        dut.netstack.list_interfaces = mock.AsyncMock(return_value=[])

        expired = honeydew_deadline.Deadline.infinite_past()
        with mock.patch.object(
            honeydew_deadline.Deadline,
            "from_timeout",
            return_value=expired,
        ):
            with self.assertRaises(RuntimeError) as ctx:
                await cdc_ssh.discover_cdc_endpoint(dut, timeout_sec=1.0)
        self.assertIn("iris-dut", str(ctx.exception))
        dut.netstack.list_interfaces.assert_not_called()

        with self.assertRaises(RuntimeError):
            await cdc_ssh.discover_cdc_endpoint(dut, deadline=expired)
        dut.netstack.list_interfaces.assert_not_called()


class CdcSshCommandTest(unittest.TestCase):
    """Tests SSH key resolution and command execution."""

    def test_resolve_ssh_key_paths_priority_and_warning(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            key1 = pathlib.Path(tmp) / "key1"
            key2 = pathlib.Path(tmp) / "key2"
            key1.write_text("k1", encoding="utf-8")
            key2.write_text("k2", encoding="utf-8")

            dut = mock.MagicMock()
            # Tier 1: in-memory ssh_private_keys.
            dut.ffx.config.ssh_private_keys = [
                str(pathlib.Path(tmp) / "missing"),
                str(key1),
                str(key2),
                str(key1),
            ]
            self.assertSequenceEqual(
                cdc_ssh.resolve_ssh_key_paths(dut),
                (str(key1), str(key2)),
            )

            # Tier 2: FUCHSIA_SSH_KEY env var when in-memory config is empty.
            dut.ffx.config.ssh_private_keys = list[str]()
            with mock.patch.dict(os.environ, {"FUCHSIA_SSH_KEY": str(key1)}):
                self.assertSequenceEqual(
                    cdc_ssh.resolve_ssh_key_paths(dut), (str(key1),)
                )

            # Tier 3: ~/.ssh/fuchsia_ed25519 via HOME.
            fake_home = pathlib.Path(tmp) / "home"
            home_key = fake_home / ".ssh" / "fuchsia_ed25519"
            home_key.parent.mkdir(parents=True)
            home_key.write_text("k_home", encoding="utf-8")
            with mock.patch.dict(
                os.environ, {"HOME": str(fake_home)}, clear=True
            ):
                self.assertSequenceEqual(
                    cdc_ssh.resolve_ssh_key_paths(dut), (str(home_key),)
                )

            # Missing across all tiers: warns and returns empty sequence.
            with mock.patch.dict(
                os.environ,
                {"HOME": str(pathlib.Path(tmp) / "nohome")},
                clear=True,
            ):
                with self.assertLogs(cdc_ssh.__name__, level="WARNING") as logs:
                    self.assertSequenceEqual(
                        cdc_ssh.resolve_ssh_key_paths(dut), ()
                    )
                self.assertIn(
                    "No Fuchsia SSH private key found",
                    "\n".join(logs.output),
                )

    def test_resolve_ssh_key_paths_ffx_cfg_override_and_honeydew_error(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            override_key = pathlib.Path(tmp) / "override_key"
            env_key = pathlib.Path(tmp) / "env_key"
            override_key.write_text("ok", encoding="utf-8")
            env_key.write_text("ek", encoding="utf-8")

            dut = mock.MagicMock()
            type(dut.ffx).config = mock.PropertyMock(
                side_effect=honeydew_errors.HoneydewError("ffx unavailable")
            )
            override_cfg = mock.MagicMock()
            override_cfg.ssh_private_keys = [str(override_key)]

            self.assertSequenceEqual(
                cdc_ssh.resolve_ssh_key_paths(dut, ffx_cfg=override_cfg),
                (str(override_key),),
            )
            with mock.patch.dict(os.environ, {"FUCHSIA_SSH_KEY": str(env_key)}):
                self.assertSequenceEqual(
                    cdc_ssh.resolve_ssh_key_paths(dut), (str(env_key),)
                )

    def test_resolve_ssh_auth_sock_reads_ffx_config_and_handles_errors(
        self,
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.config.ssh_auth_sock = " /tmp/ffx_agent.sock \n"
        self.assertEqual(
            cdc_ssh.resolve_ssh_auth_sock(dut), "/tmp/ffx_agent.sock"
        )

        type(dut.ffx).config = mock.PropertyMock(
            side_effect=honeydew_errors.HoneydewError("ffx unavailable")
        )
        self.assertIsNone(cdc_ssh.resolve_ssh_auth_sock(dut))

        override_cfg = mock.MagicMock()
        override_cfg.ssh_auth_sock = "/tmp/override_agent.sock"
        self.assertEqual(
            cdc_ssh.resolve_ssh_auth_sock(dut, ffx_cfg=override_cfg),
            "/tmp/override_agent.sock",
        )

    def test_cdc_endpoint_validates_ipv6_and_host_iface(self) -> None:
        for bad_ip in ("fe80:bad", "2001:db8::1", "fe80::1%eth0", "not-an-ip"):
            with self.assertRaises(ValueError):
                cdc_ssh.CdcEndpoint(bad_ip, "eth0", "enx1")

        for bad_iface in (
            "",
            "-oProxyCommand=id",
            "eth0 eth1",
            "user@eth0",
            "eth0/bad",
        ):
            with self.assertRaises(ValueError):
                cdc_ssh.CdcEndpoint("fe80::1", "eth0", bad_iface)

        forged = mock.MagicMock()
        forged.dut_ipv6 = "fe80::1"
        forged.host_iface_name = "user@bad"
        with self.assertRaises(ValueError):
            cdc_ssh.build_cdc_ssh_cmd(forged, "echo hi")

    @mock.patch.object(cdc_ssh, "shutil", autospec=True)
    def test_build_cdc_ssh_cmd_multi_keys_and_hardening(
        self, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/ssh"
        endpoint = cdc_ssh.CdcEndpoint(
            dut_ipv6="fe80::1",
            dut_iface_name="eth0",
            host_iface_name="enx1",
        )
        cmd = cdc_ssh.build_cdc_ssh_cmd(
            endpoint,
            "echo hi",
            ssh_key_paths=("/tmp/key_a", "/tmp/key_b", "/tmp/key_a"),
            connect_timeout_sec=7,
        )
        self.assertSequenceEqual(
            cmd,
            (
                "/usr/bin/ssh",
                "-F",
                "none",
                "-o",
                "StrictHostKeyChecking=no",
                "-o",
                "UserKnownHostsFile=/dev/null",
                "-o",
                "GlobalKnownHostsFile=/dev/null",
                "-o",
                "CheckHostIP=no",
                "-o",
                "BatchMode=yes",
                "-o",
                "LogLevel=ERROR",
                "-o",
                "ConnectTimeout=7",
                "-o",
                "ServerAliveInterval=5",
                "-o",
                "ServerAliveCountMax=3",
                "-i",
                "/tmp/key_a",
                "-i",
                "/tmp/key_b",
                "-o",
                "IdentitiesOnly=yes",
                "--",
                "fe80::1%enx1",
                "echo hi",
            ),
        )

    @mock.patch.object(cdc_ssh, "shutil", autospec=True)
    def test_build_cdc_ssh_cmd_auth_sock_and_identity_agent_none(
        self, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/ssh"
        endpoint = cdc_ssh.CdcEndpoint("fe80::1", "eth0", "enx1")

        cmd_no_keys = cdc_ssh.build_cdc_ssh_cmd(endpoint, "echo hi")
        self.assertIn("IdentityAgent=none", cmd_no_keys)
        self.assertNotIn("IdentitiesOnly=yes", cmd_no_keys)

        cmd_with_sock = cdc_ssh.build_cdc_ssh_cmd(
            endpoint, "echo hi", ssh_auth_sock="/tmp/agent.sock"
        )
        self.assertIn("IdentityAgent=/tmp/agent.sock", cmd_with_sock)
        self.assertNotIn("IdentityAgent=none", cmd_with_sock)

    @mock.patch.object(cdc_ssh, "shutil", autospec=True)
    def test_build_cdc_ssh_cmd_prepends_extra_options_before_builtins(
        self, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/ssh"
        endpoint = cdc_ssh.CdcEndpoint("fe80::1", "eth0", "enx1")

        default_cmd = cdc_ssh.build_cdc_ssh_cmd(endpoint, "echo hi")
        self.assertEqual(
            cdc_ssh.build_cdc_ssh_cmd(endpoint, "echo hi", extra_options=()),
            default_cmd,
        )

        custom_cmd = cdc_ssh.build_cdc_ssh_cmd(
            endpoint,
            "echo hi",
            extra_options=(
                "RequestTTY=no",
                "",
                "ServerAliveInterval=15",
            ),
        )
        self.assertSequenceEqual(
            custom_cmd[:9],
            (
                "/usr/bin/ssh",
                "-F",
                "none",
                "-o",
                "RequestTTY=no",
                "-o",
                "ServerAliveInterval=15",
                "-o",
                "StrictHostKeyChecking=no",
            ),
        )

    def test_format_ssh_error_formats_called_process_and_timeout_errors(
        self,
    ) -> None:
        bytes_exc = subprocess.CalledProcessError(
            returncode=255,
            cmd=["ssh"],
            output=b"partial stdout\n",
            stderr=b"Permission denied \xff\n",
        )
        formatted_bytes = cdc_ssh.format_ssh_error(bytes_exc)
        self.assertIn("exit code 255", formatted_bytes)
        self.assertIn("stderr: Permission denied \ufffd", formatted_bytes)
        self.assertIn("stdout: partial stdout", formatted_bytes)

        str_exc = subprocess.CalledProcessError(
            returncode=1,
            cmd=["ssh"],
            output="",
            stderr="Connection reset by peer\n",
        )
        formatted_str = cdc_ssh.format_ssh_error(str_exc)
        self.assertIn("exit code 1", formatted_str)
        self.assertIn("stderr: Connection reset by peer", formatted_str)
        self.assertNotIn("stdout:", formatted_str)

        timeout_exc = subprocess.TimeoutExpired(
            cmd=["ssh"],
            timeout=5.0,
            stderr=b"ssh_exchange_identification timed out\n",
        )
        formatted_timeout = cdc_ssh.format_ssh_error(timeout_exc)
        self.assertIn("timeout 5.0s", formatted_timeout)
        self.assertIn(
            "stderr: ssh_exchange_identification timed out", formatted_timeout
        )

        self.assertEqual(
            cdc_ssh.format_ssh_error(RuntimeError("plain failure")),
            "plain failure",
        )

    @mock.patch.object(cdc_ssh, "shutil", autospec=True)
    @mock.patch.object(cdc_ssh, "subprocess", autospec=True)
    def test_run_cdc_ssh_cmd_stdin_devnull_and_stdin_file(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/usr/bin/ssh"
        endpoint = cdc_ssh.CdcEndpoint("fe80::1", "eth0", "enx1")
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=("ssh",), returncode=0, stdout="ok", stderr=""
        )

        completed = cdc_ssh.run_cdc_ssh_cmd(
            endpoint, "echo ok", timeout_sec=15.0
        )
        self.assertEqual(completed.stdout, "ok")
        _, kwargs = mock_subprocess.run.call_args
        self.assertEqual(kwargs["stdin"], mock_subprocess.DEVNULL)
        self.assertEqual(kwargs["timeout"], 15.0)
        self.assertTrue(kwargs["check"])

        mock_subprocess.run.reset_mock()
        mock_file = mock.MagicMock()
        cdc_ssh.run_cdc_ssh_cmd(
            endpoint,
            "cat",
            stdin_file=mock_file,
            timeout_sec=12.0,
            text=False,
        )
        _, kwargs = mock_subprocess.run.call_args
        self.assertIs(kwargs["stdin"], mock_file)
        self.assertFalse(kwargs["text"])
        self.assertEqual(kwargs["timeout"], 12.0)


class CdcSshHostOnlyDiscoveryTest(unittest.IsolatedAsyncioTestCase):
    """Tests host-only CDC discovery without VSOCK or Netstack."""

    def test_read_host_iface_ipv6s_parses_proc_if_inet6(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            proc_file = pathlib.Path(tmp) / "if_inet6"
            proc_file.write_text(
                "fe80000000000000021122fffe334455 04 40 20 80 enx_cdc\n"
                "fe800000000000000000000000000099 05 40 20 80 eth_other\n",
                encoding="utf-8",
            )
            self.assertEqual(
                cdc_ssh._read_host_iface_ipv6s(
                    "enx_cdc", proc_if_inet6=proc_file
                ),
                frozenset({"fe80::211:22ff:fe33:4455"}),
            )

    @mock.patch.object(
        cdc_ssh, "_probe_cdc_ipv6_reachable", autospec=True, return_value=True
    )
    @mock.patch.object(
        cdc_ssh,
        "_discover_peer_ipv6s_via_host_ndp",
        autospec=True,
        return_value=("fe80::abcd",),
    )
    async def test_discover_cdc_endpoint_succeeds_without_vsock_or_netstack(
        self,
        mock_ndp: mock.Mock,
        mock_probe: mock.Mock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            _create_sysfs_cdc_device(root, "1-6", "SER_CDC_ONLY", "enx_cdc")

            dut = mock.MagicMock()
            dut.device_name = "fuchsia-dut"
            dut.fuchsia_controller.is_available = False
            dut.ffx.is_available = False
            type(dut.ffx).config = mock.PropertyMock(
                side_effect=honeydew_errors.NotEnabledError("ffx unavailable")
            )
            dut.netstack.list_interfaces = mock.AsyncMock(
                side_effect=AssertionError("netstack must not be called")
            )

            endpoint = await cdc_ssh.discover_cdc_endpoint(
                dut,
                serial="SER_CDC_ONLY",
                timeout_sec=2.0,
                poll_interval_sec=0.01,
                sysfs_usb_root=root,
            )

            self.assertEqual(
                endpoint,
                cdc_ssh.CdcEndpoint("fe80::abcd", "enx_cdc", "enx_cdc"),
            )
            mock_ndp.assert_called_once()
            mock_probe.assert_called_once()
            dut.netstack.list_interfaces.assert_not_called()


if __name__ == "__main__":
    unittest.main()
