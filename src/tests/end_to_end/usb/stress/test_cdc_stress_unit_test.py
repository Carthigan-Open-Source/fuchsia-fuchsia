# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for CdcStressTest direct CDC SSH routing on UsbAddress."""

import asyncio
import ipaddress
import subprocess
import unittest
from unittest import mock

import fuchsia_base_test
import test_cdc_stress
from honeydew.affordances.connectivity.netstack.types import (
    InterfaceProperties,
    PortClass,
)
from honeydew.affordances.usb import errors as usb_errors
from honeydew.typing import custom_types
from honeydew.utils import deadline as honeydew_deadline
from mobly import signals
from usb_lib import cdc_ssh


def _make_eth_iface(
    ipv6: str = "fe80::10",
    name: str = "eth0",
    port_class: PortClass = PortClass.ETHERNET,
) -> InterfaceProperties:
    return InterfaceProperties(
        id_=2,
        name=name,
        mac=None,
        ipv4_addresses=[],
        ipv6_addresses=[ipaddress.IPv6Address(ipv6)],
        port_class=port_class,
    )


def _make_test_instance(
    target_addr: custom_types.TargetAddr,
) -> tuple[test_cdc_stress.CdcStressTest, mock.MagicMock]:
    obj = test_cdc_stress.CdcStressTest.__new__(test_cdc_stress.CdcStressTest)
    mock_dut = mock.MagicMock()
    mock_dut.device_name = "iris-dut"
    mock_dut.ffx.get_target_address.return_value = target_addr
    mock_dut.netstack.list_interfaces = mock.AsyncMock(
        return_value=[_make_eth_iface()]
    )
    obj.dut = mock_dut
    obj.user_params = {}
    obj._cdc_iface_name = None
    obj._cdc_endpoint = None
    obj._ssh_key_paths = ("/tmp/fuchsia_ed25519",)
    obj._reconnect_failed = False
    obj._is_usb_target = isinstance(target_addr, custom_types.UsbAddress)
    return obj, mock_dut


class CdcStressUnitTest(unittest.IsolatedAsyncioTestCase):
    """Tests CdcStressTest routing, direct SSH execution, and power cycles."""

    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest, "teardown_test", autospec=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest, "setup_test", autospec=True
    )
    @mock.patch.object(
        fuchsia_base_test.FuchsiaBaseTest, "setup_class", autospec=True
    )
    async def test_setup_does_not_skip_usb_target(
        self,
        mock_super_setup_class: mock.MagicMock,
        mock_super_setup_test: mock.MagicMock,
        mock_super_teardown_test: mock.MagicMock,
    ) -> None:
        # AsyncBaseTestClassMeta wraps these Mobly hooks in sync wrappers, so
        # autospec creates MagicMock; attach AsyncMock side_effects so `await
        # super().*()` works while preserving signature checks.
        super_setup_class_coro = mock.AsyncMock()
        super_setup_test_coro = mock.AsyncMock()
        super_teardown_test_coro = mock.AsyncMock()
        mock_super_setup_class.side_effect = super_setup_class_coro
        mock_super_setup_test.side_effect = super_setup_test_coro
        mock_super_teardown_test.side_effect = super_teardown_test_coro

        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        with mock.patch.object(
            test, "_wait_for_network_settled", autospec=True
        ) as wait_settled:
            await test.setup_class()
            wait_settled.assert_awaited_once_with()
            mock_super_setup_class.assert_called_once_with(test)
            super_setup_class_coro.assert_awaited_once_with(test)

            await test.setup_test()
            mock_super_setup_test.assert_called_once_with(test)
            super_setup_test_coro.assert_awaited_once_with(test)

            await test.teardown_test()
            mock_super_teardown_test.assert_called_once_with(test)
            super_teardown_test_coro.assert_awaited_once_with(test)

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_verify_cdc_routing_usb_checks_non_wlan_and_scoped_endpoint(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        endpoint = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        mock_cdc_ssh.discover_cdc_endpoint.return_value = endpoint

        await test._verify_cdc_routing()

        self.assertEqual(test._cdc_endpoint, endpoint)
        self.assertEqual(test._cdc_iface_name, "eth0")
        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()

        # Reuses existing self._cdc_endpoint without re-discovering.
        await test._verify_cdc_routing()
        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()

        # Fail if discovered IP overlaps WLAN_CLIENT IPs.
        mock_dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=[
                _make_eth_iface("fe80::10", "wlan0", PortClass.WLAN_CLIENT)
            ]
        )
        with self.assertRaises(signals.TestFailure):
            await test._verify_cdc_routing()

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_verify_cdc_routing_keeps_ip_port_on_ffx(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, _ = _make_test_instance(
            custom_types.IpPort(ip=ipaddress.IPv6Address("fe80::10"), port=22)
        )
        test._cdc_endpoint = cdc_ssh.CdcEndpoint("fe80::99", "eth9", "enx9")

        await test._verify_cdc_routing()
        self.assertIsNone(test._cdc_endpoint)
        mock_cdc_ssh.discover_cdc_endpoint.assert_not_called()

        test_bad, _ = _make_test_instance(
            custom_types.IpPort(ip=ipaddress.IPv6Address("fe80::99"), port=22)
        )
        with self.assertRaises(signals.TestFailure):
            await test_bad._verify_cdc_routing()
        mock_cdc_ssh.discover_cdc_endpoint.assert_not_called()

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    def test_get_ssh_key_paths_does_not_negative_cache(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        test._ssh_key_paths = ()
        mock_cdc_ssh.resolve_ssh_key_paths.side_effect = [
            (),
            ("/tmp/recovered_key",),
        ]

        self.assertSequenceEqual(test._get_ssh_key_paths(), ())
        self.assertSequenceEqual(
            test._get_ssh_key_paths(), ("/tmp/recovered_key",)
        )
        self.assertSequenceEqual(
            test._get_ssh_key_paths(), ("/tmp/recovered_key",)
        )
        self.assertEqual(mock_cdc_ssh.resolve_ssh_key_paths.call_count, 2)

    @mock.patch.object(asyncio, "sleep", autospec=True)
    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_wait_for_ssh_ready_rediscovers_after_three_probe_failures(
        self,
        mock_cdc_ssh: mock.Mock,
        mock_sleep: mock.AsyncMock,
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        old_ep = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        new_ep = cdc_ssh.CdcEndpoint("fe80::20", "eth1", "enx20")
        test._cdc_endpoint = old_ep
        test._cdc_iface_name = "eth0"
        mock_cdc_ssh.discover_cdc_endpoint.return_value = new_ep
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        probe_err = subprocess.CalledProcessError(
            returncode=255, cmd=["ssh"], stderr=b"No route to host"
        )
        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = [
            probe_err,
            probe_err,
            probe_err,
            subprocess.CompletedProcess(
                args=["ssh"], returncode=0, stdout="", stderr=""
            ),
        ]

        await test._wait_for_ssh_ready(timeout_sec=30.0)

        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()
        self.assertEqual(test._cdc_endpoint, new_ep)
        self.assertEqual(test._cdc_iface_name, "eth1")
        self.assertEqual(
            [
                (call.args[0], call.args[1])
                for call in mock_cdc_ssh.run_cdc_ssh_cmd.call_args_list
            ],
            [(old_ep, ":"), (old_ep, ":"), (old_ep, ":"), (new_ep, ":")],
        )
        self.assertEqual(mock_sleep.await_count, 3)

    @mock.patch.object(asyncio, "sleep", autospec=True)
    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_wait_for_ssh_ready_keeps_prior_endpoint_if_rediscovery_fails(
        self,
        mock_cdc_ssh: mock.Mock,
        mock_sleep: mock.AsyncMock,
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        old_ep = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        test._cdc_endpoint = old_ep
        test._cdc_iface_name = "eth0"
        mock_cdc_ssh.discover_cdc_endpoint.side_effect = RuntimeError(
            "rediscovery failed"
        )
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        probe_err = subprocess.CalledProcessError(
            returncode=255, cmd=["ssh"], stderr="Connection refused"
        )
        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = [
            probe_err,
            probe_err,
            probe_err,
            subprocess.CompletedProcess(
                args=["ssh"], returncode=0, stdout="", stderr=""
            ),
        ]

        await test._wait_for_ssh_ready(timeout_sec=30.0)

        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()
        self.assertEqual(test._cdc_endpoint, old_ep)
        self.assertEqual(
            [
                (call.args[0], call.args[1])
                for call in mock_cdc_ssh.run_cdc_ssh_cmd.call_args_list
            ],
            [(old_ep, ":"), (old_ep, ":"), (old_ep, ":"), (old_ep, ":")],
        )
        self.assertEqual(mock_sleep.await_count, 3)

    @mock.patch.object(asyncio, "sleep", autospec=True)
    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_wait_for_ssh_ready_breaks_when_no_endpoint_exists(
        self,
        mock_cdc_ssh: mock.Mock,
        mock_sleep: mock.AsyncMock,
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        test._cdc_endpoint = None
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        mock_cdc_ssh.format_ssh_error.side_effect = cdc_ssh.format_ssh_error
        mock_cdc_ssh.discover_cdc_endpoint.side_effect = RuntimeError(
            "no cdc interface"
        )

        with self.assertRaisesRegex(TimeoutError, "no cdc interface"):
            await test._wait_for_ssh_ready(timeout_sec=30.0)

        mock_cdc_ssh.run_cdc_ssh_cmd.assert_not_called()
        mock_sleep.assert_not_awaited()

    @mock.patch.object(asyncio, "sleep", autospec=True)
    @mock.patch.object(
        honeydew_deadline.Deadline,
        "from_timeout",
        autospec=True,
    )
    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_wait_for_ssh_ready_timeout_includes_formatted_stderr(
        self,
        mock_cdc_ssh: mock.Mock,
        mock_from_timeout: mock.Mock,
        mock_sleep: mock.AsyncMock,
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        test._cdc_endpoint = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        fake_deadline = mock.MagicMock(spec=honeydew_deadline.Deadline)
        fake_deadline.remaining_seconds.side_effect = [10.0, 0.2, 0.0]
        mock_from_timeout.return_value = fake_deadline
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        mock_cdc_ssh.format_ssh_error.side_effect = cdc_ssh.format_ssh_error
        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = (
            subprocess.CalledProcessError(
                returncode=255,
                cmd=["ssh"],
                stderr=b"Permission denied (publickey)\n",
            )
        )

        with self.assertRaisesRegex(
            TimeoutError,
            r"exit code 255; stderr: Permission denied \(publickey\)",
        ):
            await test._wait_for_ssh_ready(timeout_sec=10.0)

        mock_sleep.assert_awaited_once_with(0.2)

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_wait_for_ssh_ready_reraises_mobly_abort_signal(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, _ = _make_test_instance(custom_types.UsbAddress(target_id=4))
        test._cdc_endpoint = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = signals.TestAbortAll(
            "sigterm"
        )

        with self.assertRaises(signals.TestAbortAll):
            await test._wait_for_ssh_ready(timeout_sec=10.0)

    async def test_interface_polling_requires_ethernet_on_usb_target(
        self,
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {"polling_iterations": 1}
        mock_dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=[
                _make_eth_iface("fe80::55", "wlan0", PortClass.WLAN_CLIENT)
            ]
        )

        with self.assertRaises(signals.TestFailure):
            await test.test_cdc_interface_polling_stress()

    async def test_interface_polling_requires_ethernet_on_ip_target(
        self,
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.IpPort(ip=ipaddress.IPv6Address("fe80::55"), port=22)
        )
        test.user_params = {"polling_iterations": 1}
        mock_dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=[
                _make_eth_iface("fe80::55", "wlan0", PortClass.WLAN_CLIENT)
            ]
        )

        with self.assertRaises(signals.TestFailure):
            await test.test_cdc_interface_polling_stress()

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_data_plane_tests_use_direct_cdc_ssh_for_usb_target(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "packet_iterations": 1,
            "large_transfer_iterations": 1,
            "transfer_size_mb": 1,
            "varying_burst_count": 50,
        }
        endpoint = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        mock_cdc_ssh.discover_cdc_endpoint.return_value = endpoint
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = "/tmp/agent.sock"
        recorded_timeouts: dict[str, float] = {}

        def _fake_ssh(
            ep: cdc_ssh.CdcEndpoint,
            cmd: str,
            **kwargs: object,
        ) -> subprocess.CompletedProcess[object]:
            self.assertEqual(ep, endpoint)
            ssh_key_paths = kwargs.get("ssh_key_paths")
            assert isinstance(ssh_key_paths, tuple)
            self.assertSequenceEqual(ssh_key_paths, ("/tmp/fuchsia_ed25519",))
            self.assertEqual(kwargs.get("ssh_auth_sock"), "/tmp/agent.sock")
            timeout_sec = kwargs.get("timeout_sec")
            assert isinstance(timeout_sec, float)
            if "CDC_STRAIN_TEST_" in cmd:
                payload = "CDC_STRAIN_TEST_" + ("X" * 10000)
                return subprocess.CompletedProcess(
                    args=["ssh"], returncode=0, stdout=payload + "\n", stderr=""
                )
            if cmd.startswith('printf "X%'):
                recorded_timeouts["target_to_host"] = timeout_sec
                return subprocess.CompletedProcess(
                    args=["ssh"],
                    returncode=0,
                    stdout="X" * (1024 * 1024),
                    stderr="",
                )
            if cmd == "/boot/bin/sh":
                recorded_timeouts["host_to_target"] = timeout_sec
                self.assertIn("stdin_file", kwargs)
                self.assertEqual(kwargs.get("text"), False)
                return subprocess.CompletedProcess(
                    args=["ssh"], returncode=0, stdout=b"", stderr=b""
                )
            if "ALL_PACKET_SIZES_PASSED" in cmd:
                recorded_timeouts["varying_packet"] = timeout_sec
                return subprocess.CompletedProcess(
                    args=["ssh"],
                    returncode=0,
                    stdout="ALL_PACKET_SIZES_PASSED\n",
                    stderr="",
                )
            raise AssertionError(f"Unexpected remote command: {cmd!r}")

        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = _fake_ssh

        await test.test_cdc_sustained_packet_transfer()
        await test.test_cdc_large_file_transfer_target_to_host()
        await test.test_cdc_large_file_transfer_host_to_target()
        await test.test_cdc_varying_packet_size_stress()

        # 8 packet sizes * 50 pings at 200ms interval = 80s minimum.
        self.assertGreater(recorded_timeouts["varying_packet"], 80.0)
        self.assertGreaterEqual(recorded_timeouts["target_to_host"], 120.0)
        self.assertGreaterEqual(recorded_timeouts["host_to_target"], 120.0)
        mock_dut.ffx.run_shell_cmd.assert_not_called()
        mock_dut.ffx.generate_ffx_cmd.assert_not_called()

    @mock.patch.object(subprocess, "run", autospec=True)
    async def test_non_usb_ssh_process_and_shell_forward_timeout(
        self, mock_subprocess_run: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.IpPort(ip=ipaddress.IPv6Address("fe80::10"), port=22)
        )
        test.user_params = {
            "large_transfer_iterations": 1,
            "transfer_size_mb": 1,
            "varying_burst_count": 50,
        }
        mock_dut.ffx.run_shell_cmd.return_value = "ok"
        mock_dut.ffx.generate_ffx_cmd.return_value = [
            "ffx",
            "target",
            "ssh",
            "cmd",
        ]
        mock_subprocess_run.side_effect = [
            subprocess.CompletedProcess(
                args=["ffx"], returncode=0, stdout=b"", stderr=b""
            ),
            subprocess.CompletedProcess(
                args=["ffx"],
                returncode=0,
                stdout="ALL_PACKET_SIZES_PASSED\n",
                stderr="",
            ),
        ]

        out = await test._run_target_shell("echo hi", timeout_sec=77.0)
        self.assertEqual(out, "ok")
        mock_dut.ffx.run_shell_cmd.assert_called_once_with(
            "echo hi", timeout=77.0
        )

        await test.test_cdc_large_file_transfer_host_to_target()
        await test.test_cdc_varying_packet_size_stress()

        self.assertEqual(mock_subprocess_run.call_count, 2)
        for call in mock_subprocess_run.call_args_list:
            timeout = call.kwargs.get("timeout")
            assert isinstance(timeout, float)
            self.assertGreaterEqual(timeout, 120.0)

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_power_cycle_uses_usb_hooks_on_device_boot_and_rediscovers(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "power_iterations": 1,
            "disconnect_duration_sec": 0,
        }
        old_ep = cdc_ssh.CdcEndpoint("fe80::10", "eth0", "enx10")
        new_ep = cdc_ssh.CdcEndpoint("fe80::20", "eth1", "enx20")
        mock_cdc_ssh.discover_cdc_endpoint.side_effect = [old_ep, new_ep]
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        mock_cdc_ssh.run_cdc_ssh_cmd.return_value = subprocess.CompletedProcess(
            args=["ssh"], returncode=0, stdout="cdc_recovered\n", stderr=""
        )

        events: list[str] = []

        def _fake_ffx_run(cmd: list[str], **_kwargs: object) -> str:
            if cmd[:2] == ["target", "wait"]:
                events.append("ffx_target_wait")
            return ""

        mock_dut.ffx.run.side_effect = _fake_ffx_run
        hub = mock.MagicMock()
        hub.power_off.side_effect = lambda: events.append("power_off")
        hub.power_on.side_effect = lambda: events.append("power_on")
        mock_dut.usb.power_hub = hub
        mock_dut.usb.before_disconnect.side_effect = lambda: events.append(
            "before_disconnect"
        )
        mock_dut.usb.after_connect.side_effect = lambda **kw: events.append(
            f"after_connect:{kw.get('timeout')}"
        )
        mock_dut.on_device_boot = mock.AsyncMock(
            side_effect=lambda: events.append("on_device_boot")
        )

        await test.test_cdc_power_cycle_stress()

        self.assertEqual(
            events,
            [
                "ffx_target_wait",
                "ffx_target_wait",
                "before_disconnect",
                "power_off",
                "power_on",
                f"after_connect:{test_cdc_stress._POWER_RECOVERY_TIMEOUT_SEC}",
                "on_device_boot",
                "ffx_target_wait",
            ],
        )
        mock_dut.wait_for_offline.assert_called_once_with(
            timeout=test_cdc_stress._POWER_OFFLINE_TIMEOUT_SEC
        )
        mock_dut.ffx.notify_intentional_disconnect.assert_not_called()
        self.assertEqual(test._cdc_endpoint, new_ep)
        ssh_targets_and_cmds = [
            (call.args[0], call.args[1])
            for call in mock_cdc_ssh.run_cdc_ssh_cmd.call_args_list
        ]
        self.assertEqual(
            ssh_targets_and_cmds,
            [(new_ep, ":"), (new_ep, "echo 'cdc_recovered'")],
        )

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_power_cycle_after_connect_error_sets_reconnect_failed(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "power_iterations": 1,
            "disconnect_duration_sec": 0,
        }
        mock_cdc_ssh.discover_cdc_endpoint.return_value = cdc_ssh.CdcEndpoint(
            "fe80::10", "eth0", "enx10"
        )
        mock_dut.usb.power_hub = mock.MagicMock()
        mock_dut.usb.after_connect.side_effect = usb_errors.UsbError(
            "reconnect failed"
        )

        with self.assertRaises(usb_errors.UsbError):
            await test.test_cdc_power_cycle_stress()
        self.assertTrue(test._reconnect_failed)

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_power_cycle_try_failure_not_masked_by_finally(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "power_iterations": 1,
            "disconnect_duration_sec": 0,
        }
        mock_cdc_ssh.discover_cdc_endpoint.return_value = cdc_ssh.CdcEndpoint(
            "fe80::10", "eth0", "enx10"
        )
        hub = mock.MagicMock()
        hub.power_off.side_effect = RuntimeError("hub power_off boom")
        mock_dut.usb.power_hub = hub
        mock_dut.usb.after_connect.side_effect = usb_errors.UsbError(
            "secondary recovery error"
        )

        with self.assertRaisesRegex(RuntimeError, "hub power_off boom"):
            await test.test_cdc_power_cycle_stress()
        hub.power_on.assert_called_once()
        self.assertTrue(test._reconnect_failed)

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_power_cycle_cancelled_restores_power_and_skips_recovery(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "power_iterations": 1,
            "disconnect_duration_sec": 5,
        }
        mock_cdc_ssh.discover_cdc_endpoint.return_value = cdc_ssh.CdcEndpoint(
            "fe80::10", "eth0", "enx10"
        )
        hub = mock.MagicMock()
        mock_dut.usb.power_hub = hub
        mock_dut.wait_for_offline.side_effect = asyncio.CancelledError()
        mock_dut.on_device_boot = mock.AsyncMock()

        with self.assertRaises(asyncio.CancelledError):
            await test.test_cdc_power_cycle_stress()
        hub.power_on.assert_called_once()
        mock_dut.usb.after_connect.assert_not_called()
        mock_dut.on_device_boot.assert_not_awaited()

    @mock.patch.object(test_cdc_stress, "cdc_ssh", autospec=True, spec_set=True)
    async def test_power_cycle_abort_all_during_recovery_not_swallowed(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        test, mock_dut = _make_test_instance(
            custom_types.UsbAddress(target_id=4)
        )
        test.user_params = {
            "power_iterations": 1,
            "disconnect_duration_sec": 0,
        }
        mock_cdc_ssh.discover_cdc_endpoint.return_value = cdc_ssh.CdcEndpoint(
            "fe80::10", "eth0", "enx10"
        )
        hub = mock.MagicMock()
        hub.power_off.side_effect = RuntimeError("hub power_off boom")
        mock_dut.usb.power_hub = hub
        mock_dut.usb.after_connect.side_effect = signals.TestAbortAll("sigterm")

        with self.assertRaises(signals.TestAbortAll):
            await test.test_cdc_power_cycle_stress()
        hub.power_on.assert_called_once()
        self.assertTrue(test._reconnect_failed)


if __name__ == "__main__":
    unittest.main()
