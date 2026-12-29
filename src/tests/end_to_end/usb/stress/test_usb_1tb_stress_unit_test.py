# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for the 1 TB concurrent USB (CDC + ADB) stress test."""

import asyncio
import ipaddress
import itertools
import json
import pathlib
import tempfile
import threading
import types
import unittest
from typing import Any
from unittest import mock

import fuchsia_base_test
import test_usb_1tb_stress
from honeydew import errors
from honeydew.affordances.connectivity.netstack.types import PortClass
from honeydew.typing import custom_types
from mobly import signals
from usb_lib import kernel_memory


def _fake_kmem_snapshot() -> kernel_memory.KernelMemorySnapshot:
    """Returns a valid KernelMemorySnapshot for unit tests."""
    return kernel_memory.KernelMemorySnapshot(
        total_bytes=1_000_000_000,
        free_bytes=500_000_000,
        vmo_bytes=200_000_000,
        ipc_bytes=10_000_000,
        other_bytes=5_000_000,
    )


def _make_stress_test(
    user_params: dict[str, Any] | None = None,
) -> tuple[test_usb_1tb_stress.Usb1TbConcurrentStressTest, mock.MagicMock]:
    """Creates a mocked Usb1TbConcurrentStressTest without Mobly runner."""
    obj = test_usb_1tb_stress.Usb1TbConcurrentStressTest.__new__(
        test_usb_1tb_stress.Usb1TbConcurrentStressTest
    )
    obj._init_state()
    obj.user_params = user_params or {}
    dut = mock.MagicMock()
    dut.boot_id = mock.AsyncMock(return_value="boot-1")
    dut.ffx = mock.MagicMock()
    dut.get_inspect_data = mock.MagicMock(
        return_value=types.SimpleNamespace(data=[])
    )
    obj.dut = dut
    obj._initial_boot_id = "boot-1"
    obj._cdc_server_ip = "fe80::1%zx0"
    return obj, dut


def _make_iface(
    name: str,
    port_class: PortClass,
    ipv4: list[str] | None = None,
    ipv6: list[str] | None = None,
    iface_id: int = 1,
) -> types.SimpleNamespace:
    """Creates a fake Netstack InterfaceProperties object."""
    return types.SimpleNamespace(
        name=name,
        port_class=port_class,
        ipv4_addresses=[ipaddress.IPv4Address(ip) for ip in (ipv4 or [])],
        ipv6_addresses=[ipaddress.IPv6Address(ip) for ip in (ipv6 or [])],
        id_=iface_id,
        mac="00:11:22:33:44:55",
    )


class TestIperf3BidirParser(unittest.TestCase):
    """Tests `parse_iperf3_bidir_json` and CDC Inspect extraction."""

    def test_duplicate_sum_keys_uses_end_streams(self) -> None:
        # Simulate iperf 3.7-FUCHSIA emitting duplicate sum_sent/sum_received
        # keys under "end" where the second pair would overwrite the first.
        raw_json = """
        {
          "end": {
            "streams": [
              {
                "sender": {
                  "sender": true, "bytes": 1000,
                  "retransmits": 2, "seconds": 10.0
                },
                "receiver": {"sender": true, "bytes": 950, "seconds": 10.1}
              },
              {
                "sender": {
                  "sender": false, "bytes": 2000,
                  "retransmits": 1, "seconds": 10.0
                },
                "receiver": {"sender": false, "bytes": 1900, "seconds": 10.2}
              }
            ],
            "sum_sent": {"bytes": 999999},
            "sum_received": {"bytes": 999999},
            "sum_sent": {"bytes": 1},
            "sum_received": {"bytes": 1}
          }
        }
        """
        stats = test_usb_1tb_stress.parse_iperf3_bidir_json(raw_json)
        self.assertEqual(stats.tx_bytes, 950)
        self.assertEqual(stats.rx_bytes, 1900)
        self.assertEqual(stats.total_bytes, 2850)
        self.assertEqual(stats.retransmits, 3)
        self.assertAlmostEqual(stats.duration_sec, 10.2)

    def test_multi_stream_summing_and_null_retransmits(self) -> None:
        payload = {
            "end": {
                "streams": [
                    {
                        "sender": {
                            "sender": True,
                            "bytes": 500,
                            "retransmits": 1,
                            "seconds": 5.0,
                        },
                        "receiver": {"bytes": 480, "seconds": 5.1},
                    },
                    {
                        "sender": {
                            "sender": True,
                            "bytes": 600,
                            "retransmits": None,
                            "seconds": 5.0,
                        },
                        "receiver": {"bytes": 590, "seconds": 5.3},
                    },
                    {
                        "sender": {
                            "sender": False,
                            "bytes": 700,
                            "retransmits": 2,
                            "seconds": 5.0,
                        },
                        "receiver": {"bytes": 690, "seconds": 5.2},
                    },
                    {
                        "sender": {
                            "sender": False,
                            "bytes": 800,
                            "retransmits": 0,
                            "seconds": 5.0,
                        },
                        "receiver": {"bytes": 790, "seconds": 5.4},
                    },
                ]
            }
        }
        stats = test_usb_1tb_stress.parse_iperf3_bidir_json(json.dumps(payload))
        self.assertEqual(stats.tx_bytes, 1070)
        self.assertEqual(stats.rx_bytes, 1480)
        self.assertEqual(stats.retransmits, 3)
        self.assertAlmostEqual(stats.duration_sec, 5.4)

    def test_missing_receiver_or_bytes_raises_value_error(self) -> None:
        missing_receiver = {
            "end": {
                "streams": [
                    {"sender": {"sender": True, "bytes": 1000, "seconds": 1}},
                    {
                        "sender": {
                            "sender": False,
                            "bytes": 1000,
                            "seconds": 1,
                        },
                        "receiver": {"bytes": 1000, "seconds": 1},
                    },
                ]
            }
        }
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(
                json.dumps(missing_receiver)
            )

        null_receiver_bytes = {
            "end": {
                "streams": [
                    {
                        "sender": {"sender": True, "bytes": 1000, "seconds": 1},
                        "receiver": {"bytes": None, "seconds": 1},
                    },
                    {
                        "sender": {
                            "sender": False,
                            "bytes": 1000,
                            "seconds": 1,
                        },
                        "receiver": {"bytes": 1000, "seconds": 1},
                    },
                ]
            }
        }
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(
                json.dumps(null_receiver_bytes)
            )

    def test_error_field_raises_runtime_error(self) -> None:
        raw_json = json.dumps({"error": "unable to connect to server"})
        with self.assertRaises(RuntimeError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(raw_json)

    def test_missing_rx_or_tx_raises_value_error(self) -> None:
        tx_only = {
            "end": {
                "streams": [
                    {
                        "sender": {"sender": True, "bytes": 1000, "seconds": 1},
                        "receiver": {"bytes": 1000, "seconds": 1},
                    }
                ]
            }
        }
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(json.dumps(tx_only))

        zero_rx = {
            "end": {
                "streams": [
                    {
                        "sender": {"sender": True, "bytes": 1000, "seconds": 1},
                        "receiver": {"bytes": 1000, "seconds": 1},
                    },
                    {
                        "sender": {"sender": False, "bytes": 0, "seconds": 1},
                        "receiver": {"bytes": 0, "seconds": 1},
                    },
                ]
            }
        }
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(json.dumps(zero_rx))

    def test_malformed_json_raises_value_error(self) -> None:
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json("{not valid json")
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json("[]")
        with self.assertRaises(ValueError):
            test_usb_1tb_stress.parse_iperf3_bidir_json(
                json.dumps({"end": {"streams": []}})
            )

    def test_extract_cdc_inspect_metrics(self) -> None:
        inspect_obj = types.SimpleNamespace(
            data=[
                types.SimpleNamespace(
                    payload={
                        "root": {
                            "usb-cdc-function": {
                                "failed_bytes_tx": 0,
                                "failed_bytes_rx": 12,
                                "cancelled": 3,
                            }
                        }
                    }
                ),
                types.SimpleNamespace(
                    payload={
                        "root": {
                            "netstack": {
                                "DequeueDrop": 1,
                                "QueueFull": 0,
                                "NoQueue": 2,
                                "SerializeError": 0,
                                "Malformed": 1,
                            },
                            "usb_ep": {"cancelled": True},
                        }
                    }
                ),
            ]
        )
        metrics = test_usb_1tb_stress._extract_usb_cdc_inspect_metrics(
            inspect_obj
        )
        self.assertEqual(
            metrics,
            {
                "failed_bytes_tx": 0,
                "failed_bytes_rx": 12,
                "cancelled": 4,
                "DequeueDrop": 1,
                "QueueFull": 0,
                "NoQueue": 2,
                "SerializeError": 0,
                "Malformed": 1,
            },
        )
        self.assertEqual(
            test_usb_1tb_stress._extract_usb_cdc_inspect_metrics(
                types.SimpleNamespace(data=[])
            ),
            {},
        )


class TestParamValidation(unittest.TestCase):
    """Tests strict boolean and upfront `_StressParams` validation."""

    def test_parse_bool_param_strict(self) -> None:
        for val, expected in (
            (True, True),
            (False, False),
            (1, True),
            (0, False),
            ("true", True),
            ("TRUE", True),
            ("1", True),
            ("yes", True),
            ("false", False),
            ("FALSE", False),
            (" 0 ", False),
            ("no", False),
        ):
            with self.subTest(val=val):
                self.assertIs(
                    test_usb_1tb_stress._parse_bool_param(
                        {"flag": val}, "flag"
                    ),
                    expected,
                )

        bad_values: tuple[object, ...] = ("maybe", 2, -1, None, [])
        for bad in bad_values:
            with self.subTest(bad=bad):
                with self.assertRaises(signals.TestFailure):
                    test_usb_1tb_stress._parse_bool_param({"flag": bad}, "flag")

    def test_validate_params_allows_zero_floors_and_false_string(self) -> None:
        params = test_usb_1tb_stress._parse_and_validate_params(
            {
                "min_per_interface_bytes": 0,
                "min_interface_throughput_mb_per_sec": 0.0,
                "max_dwc3_unhandled_irq_delta": 0,
                "reconnect_between_epochs": "false",
                "verify_no_irq_storm": "0",
            }
        )
        self.assertEqual(params.min_per_interface_bytes, 0)
        self.assertEqual(params.min_interface_throughput_mb_per_sec, 0.0)
        self.assertEqual(params.max_dwc3_unhandled_irq_delta, 0)
        self.assertFalse(params.reconnect_between_epochs)
        self.assertFalse(params.verify_no_irq_storm)

    def test_validate_params_rejects_invalid_values(self) -> None:
        invalid_cases: tuple[dict[str, Any], ...] = (
            {"reconnect_between_epochs": True},
            {"reconnect_between_epochs": "true"},
            {"target_bytes": 0},
            {"target_bytes": True},
            {"min_per_interface_bytes": -1},
            {"epoch_duration_sec": 0.0},
            {"epoch_duration_sec": float("nan")},
            {"max_duration_sec": float("inf")},
            {"adb_chunk_size_bytes": 0},
            {"adb_spot_check_size_bytes": -5},
            {"adb_transfer_timeout_sec": 0.0},
            {"min_interface_throughput_mb_per_sec": -0.1},
            {"iperf3_port": 0},
            {"iperf3_port": 65536},
            {"iperf3_parallel_streams": 0},
            {"max_dispatcher_request_rate_hz": 0.0},
            {"max_hw_irq_rate_hz": -1.0},
            {"max_dwc3_unhandled_irq_delta": -1},
        )
        for bad_params in invalid_cases:
            with self.subTest(bad_params=bad_params):
                with self.assertRaises(signals.TestFailure):
                    test_usb_1tb_stress._parse_and_validate_params(bad_params)


class TestCdcRoutingAndStressLoop(unittest.IsolatedAsyncioTestCase):
    """Tests routing, setup/teardown guards, cancellation, and stress loop."""

    async def test_verify_cdc_routing_ipv4_and_ipv6_zone(self) -> None:
        test, dut = _make_stress_test()
        dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=[
                _make_iface("lo", PortClass.LOOPBACK, ipv4=["127.0.0.1"]),
                _make_iface(
                    "ethp0",
                    PortClass.ETHERNET,
                    ipv4=["192.168.42.10"],
                    iface_id=1,
                ),
                _make_iface(
                    "ethp1",
                    PortClass.ETHERNET,
                    ipv6=["fe80::1234"],
                    iface_id=7,
                ),
                _make_iface(
                    "wlan0",
                    PortClass.WLAN_CLIENT,
                    ipv4=["10.0.0.5"],
                ),
            ]
        )

        # IPv4 match picks ethp0 (ID 1).
        dut.ffx.get_target_address = mock.MagicMock(
            return_value=custom_types.IpPort(
                ip=ipaddress.IPv4Address("192.168.42.10"), port=22
            )
        )
        await test._verify_cdc_routing()
        self.assertEqual(test._cdc_server_ip, "192.168.42.10")
        self.assertEqual(test._cdc_iface_name, "ethp0")
        self.assertEqual(test._cdc_iface_id, 1)

        # IPv6 link-local with %zone preserved and picks ethp1 (ID 7).
        dut.ffx.get_target_address = mock.MagicMock(
            return_value=custom_types.IpPort(
                ip=ipaddress.IPv6Address("fe80::1234%zx0"), port=22
            )
        )
        await test._verify_cdc_routing()
        self.assertEqual(test._cdc_server_ip, "fe80::1234%zx0")
        self.assertEqual(test._cdc_iface_name, "ethp1")
        self.assertEqual(test._cdc_iface_id, 7)

    async def test_verify_cdc_routing_retries_list_interfaces_timeout(
        self,
    ) -> None:
        test, dut = _make_stress_test()
        dut.netstack.list_interfaces = mock.AsyncMock(
            side_effect=[
                TimeoutError("netstack timed out"),
                [
                    _make_iface(
                        "ethp0",
                        PortClass.ETHERNET,
                        ipv4=["192.168.42.10"],
                        iface_id=3,
                    )
                ],
            ]
        )
        dut.ffx.get_target_address = mock.MagicMock(
            return_value=custom_types.IpPort(
                ip=ipaddress.IPv4Address("192.168.42.10"), port=22
            )
        )

        with mock.patch.object(
            asyncio,
            "sleep",
            autospec=True,
            return_value=None,
        ):
            await test._verify_cdc_routing()

        self.assertEqual(dut.netstack.list_interfaces.await_count, 2)
        self.assertEqual(test._cdc_iface_id, 3)

    async def test_verify_cdc_routing_rejects_wlan_ssh_ip(self) -> None:
        test, dut = _make_stress_test()
        dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=[
                _make_iface(
                    "ethp0",
                    PortClass.ETHERNET,
                    ipv6=["fe80::1234"],
                ),
                _make_iface(
                    "wlan0",
                    PortClass.WLAN_CLIENT,
                    ipv4=["10.0.0.5"],
                ),
            ]
        )
        dut.ffx.get_target_address = mock.MagicMock(
            return_value=custom_types.IpPort(
                ip=ipaddress.IPv4Address("10.0.0.5"), port=22
            )
        )
        with self.assertRaises(signals.TestFailure):
            await test._verify_cdc_routing()

    async def test_sample_cdc_inspect_metrics_scoped_selector(self) -> None:
        test, dut = _make_stress_test()
        test._cdc_iface_id = 7
        await test._sample_cdc_inspect_metrics()
        dut.get_inspect_data.assert_called_once_with(
            selectors=[
                r"bootstrap/*-drivers\:*:root/usb-cdc-function",
                "core/network/netstack:root/Devices/7",
            ]
        )

        dut.get_inspect_data.reset_mock()
        test._cdc_iface_id = None
        await test._sample_cdc_inspect_metrics()
        dut.get_inspect_data.assert_called_once_with(
            selectors=[r"bootstrap/*-drivers\:*:root/usb-cdc-function"]
        )

    async def test_usb_target_skips_in_setup_test_and_skips_teardown_test(
        self,
    ) -> None:
        test, dut = _make_stress_test({"target_bytes": 0})
        dut.ffx.get_target_address = mock.MagicMock(
            return_value=custom_types.UsbAddress(1234)
        )

        noop_setup_class = mock.AsyncMock(return_value=None)
        noop_setup_test = mock.AsyncMock(return_value=None)
        noop_teardown_test = mock.AsyncMock(return_value=None)

        with (
            mock.patch.object(
                fuchsia_base_test.FuchsiaBaseTest,
                "setup_class",
                autospec=True,
                side_effect=noop_setup_class,
            ),
            mock.patch.object(
                fuchsia_base_test.FuchsiaBaseTest,
                "setup_test",
                autospec=True,
                side_effect=noop_setup_test,
            ),
            mock.patch.object(
                fuchsia_base_test.FuchsiaBaseTest,
                "teardown_test",
                autospec=True,
                side_effect=noop_teardown_test,
            ),
            mock.patch.object(
                test, "_verify_cdc_routing", autospec=True
            ) as mock_verify,
        ):
            await test.setup_class()
            noop_setup_class.assert_awaited_once()
            mock_verify.assert_not_called()
            self.assertTrue(test._is_usb_target)

            with self.assertRaises(signals.TestSkip):
                await test.setup_test()
            noop_setup_test.assert_not_called()

            await test.teardown_test()
            noop_teardown_test.assert_not_called()

    async def test_teardown_class_guards_partial_setup(self) -> None:
        test, dut = _make_stress_test()
        type(dut).adb = mock.PropertyMock(
            side_effect=AssertionError("dut.adb must not be accessed")
        )
        noop_teardown = mock.AsyncMock(return_value=None)
        with mock.patch.object(
            fuchsia_base_test.FuchsiaBaseTest,
            "teardown_class",
            autospec=True,
            side_effect=noop_teardown,
        ):
            await test.teardown_class()

        dut.ffx.run_shell_cmd.assert_not_called()
        noop_teardown.assert_awaited_once()

        # Verify exit_stack error is caught and super().teardown_class runs.
        test2, dut2 = _make_stress_test()
        test2._iperf3_setup_started = True
        test2._exit_stack = mock.MagicMock()
        test2._exit_stack.close.side_effect = RuntimeError("exit stack boom")
        noop_teardown2 = mock.AsyncMock(return_value=None)
        with mock.patch.object(
            fuchsia_base_test.FuchsiaBaseTest,
            "teardown_class",
            autospec=True,
            side_effect=noop_teardown2,
        ):
            await test2.teardown_class()

        dut2.ffx.run_shell_cmd.assert_called_once_with(
            cmd="killall iperf3",
            timeout=test_usb_1tb_stress._FFX_SHELL_TIMEOUT_SEC,
            log_status_on_failure=False,
        )
        noop_teardown2.assert_awaited_once()

    async def test_run_cdc_iperf3_epoch_kills_and_waits_on_cancel(self) -> None:
        test, _ = _make_stress_test()
        test._host_iperf3_path = pathlib.Path("/tmp/fake-iperf3")
        test._iperf3_server_proc = mock.MagicMock()
        test._iperf3_server_proc.poll.return_value = None

        fake_proc = mock.MagicMock()
        fake_proc.returncode = None

        def _kill() -> None:
            fake_proc.returncode = -9

        fake_proc.kill.side_effect = _kill
        fake_proc.wait = mock.AsyncMock(return_value=-9)

        communicate_started = asyncio.Event()

        async def _hang_communicate() -> tuple[bytes, bytes]:
            communicate_started.set()
            await asyncio.Future()
            return b"", b""

        fake_proc.communicate = mock.AsyncMock(side_effect=_hang_communicate)

        with mock.patch.object(
            asyncio,
            "create_subprocess_exec",
            autospec=True,
            return_value=fake_proc,
        ):
            task = asyncio.create_task(
                test._run_cdc_iperf3_epoch(duration_sec=10.0, bitrate=None)
            )
            await communicate_started.wait()
            task.cancel()
            with self.assertRaises(asyncio.CancelledError):
                await task

        fake_proc.kill.assert_called_once_with()
        fake_proc.wait.assert_awaited_once_with()

    async def test_stress_loop_passes_multi_epoch(self) -> None:
        test, _ = _make_stress_test(
            {
                "target_bytes": 500_000_000,
                "min_per_interface_bytes": 200_000_000,
                "epoch_duration_sec": 1.0,
                "max_duration_sec": 60.0,
                "min_interface_throughput_mb_per_sec": 1.0,
            }
        )
        cdc_epoch = test_usb_1tb_stress.CdcEpochStats(
            tx_bytes=80_000_000,
            rx_bytes=70_000_000,
            retransmits=0,
            duration_sec=1.0,
        )
        adb_epoch = test_usb_1tb_stress.AdbEpochStats(
            tx_bytes=60_000_000,
            rx_bytes=60_000_000,
            chunks_pushed=2,
            chunks_pulled=2,
            duration_sec=1.0,
        )

        with (
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                return_value=cdc_epoch,
            ) as mock_cdc,
            mock.patch.object(
                test,
                "_run_adb_epoch",
                autospec=True,
                return_value=adb_epoch,
            ) as mock_adb,
            mock.patch.object(
                test, "_run_adb_spot_check", autospec=True
            ) as mock_spot,
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ) as mock_kmem,
            mock.patch.object(
                test_usb_1tb_stress, "assert_link_speed", autospec=True
            ) as mock_speed,
            mock.patch.object(
                test_usb_1tb_stress,
                "take_irq_storm_snapshot",
                autospec=True,
                return_value=mock.MagicMock(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "collect_dwc3_irq_metrics",
                autospec=True,
                return_value={},
            ),
            mock.patch.object(
                test_usb_1tb_stress, "assert_no_irq_storm", autospec=True
            ) as mock_irq,
            mock.patch.object(
                test_usb_1tb_stress,
                "assert_no_dwc3_unhandled_irq_storm",
                autospec=True,
            ) as mock_dwc3,
        ):
            await test.test_usb_1tb_concurrent_stress()

        # 270 MB/epoch -> 2 epochs needed to reach 500 MB total & 200 MB/iface.
        self.assertEqual(mock_cdc.await_count, 2)
        self.assertEqual(mock_adb.await_count, 2)
        self.assertEqual(mock_spot.await_count, 2)
        # 1 initial snapshot + 1 snapshot per epoch.
        self.assertEqual(mock_kmem.await_count, 3)
        self.assertEqual(mock_speed.call_count, 2)
        self.assertEqual(mock_irq.call_count, 2)
        self.assertEqual(mock_dwc3.call_count, 2)

    async def test_stress_loop_fails_on_boot_id_mismatch(self) -> None:
        test, dut = _make_stress_test(
            {
                "target_bytes": 500_000_000,
                "min_per_interface_bytes": 100_000_000,
                "epoch_duration_sec": 1.0,
                "max_duration_sec": 60.0,
            }
        )
        dut.boot_id = mock.AsyncMock(return_value="boot-2-rebooted")
        cdc_epoch = test_usb_1tb_stress.CdcEpochStats(
            tx_bytes=300_000_000,
            rx_bytes=300_000_000,
            retransmits=0,
            duration_sec=1.0,
        )
        adb_epoch = test_usb_1tb_stress.AdbEpochStats(
            tx_bytes=100_000_000,
            rx_bytes=100_000_000,
            chunks_pushed=2,
            chunks_pulled=2,
            duration_sec=1.0,
        )

        with (
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                return_value=cdc_epoch,
            ),
            mock.patch.object(
                test,
                "_run_adb_epoch",
                autospec=True,
                return_value=adb_epoch,
            ),
            mock.patch.object(test, "_run_adb_spot_check", autospec=True),
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "take_irq_storm_snapshot",
                autospec=True,
                return_value=mock.MagicMock(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "collect_dwc3_irq_metrics",
                autospec=True,
                return_value={},
            ),
        ):
            with self.assertRaises(signals.TestFailure) as ctx:
                await test.test_usb_1tb_concurrent_stress()
        self.assertIn("rebooted", str(ctx.exception))

    async def test_stress_loop_fails_on_throughput_below_floor(self) -> None:
        test, _ = _make_stress_test(
            {
                "target_bytes": 10_000_000,
                "min_per_interface_bytes": 1_000_000,
                "epoch_duration_sec": 10.0,
                "max_duration_sec": 60.0,
                "min_interface_throughput_mb_per_sec": 5.0,
            }
        )
        # 2 MB over 10s = 0.2 MB/s < 5.0 MB/s floor.
        cdc_epoch = test_usb_1tb_stress.CdcEpochStats(
            tx_bytes=1_000_000,
            rx_bytes=1_000_000,
            retransmits=0,
            duration_sec=10.0,
        )
        adb_epoch = test_usb_1tb_stress.AdbEpochStats(
            tx_bytes=50_000_000,
            rx_bytes=50_000_000,
            chunks_pushed=1,
            chunks_pulled=1,
            duration_sec=10.0,
        )

        with (
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                return_value=cdc_epoch,
            ),
            mock.patch.object(
                test,
                "_run_adb_epoch",
                autospec=True,
                return_value=adb_epoch,
            ),
            mock.patch.object(test, "_run_adb_spot_check", autospec=True),
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "take_irq_storm_snapshot",
                autospec=True,
                return_value=mock.MagicMock(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "collect_dwc3_irq_metrics",
                autospec=True,
                return_value={},
            ),
        ):
            with self.assertRaises(signals.TestFailure) as ctx:
                await test.test_usb_1tb_concurrent_stress()
        self.assertIn("throughput", str(ctx.exception))

    async def test_stress_loop_fails_on_max_duration_timeout(self) -> None:
        test, _ = _make_stress_test(
            {
                "target_bytes": 1_000_000_000,
                "min_per_interface_bytes": 250_000_000,
                "epoch_duration_sec": 1.0,
                "max_duration_sec": 10.0,
                "min_interface_throughput_mb_per_sec": 1.0,
            }
        )
        cdc_epoch = test_usb_1tb_stress.CdcEpochStats(
            tx_bytes=2_000_000,
            rx_bytes=2_000_000,
            retransmits=0,
            duration_sec=1.0,
        )
        adb_epoch = test_usb_1tb_stress.AdbEpochStats(
            tx_bytes=2_000_000,
            rx_bytes=2_000_000,
            chunks_pushed=1,
            chunks_pulled=1,
            duration_sec=1.0,
        )

        # First call sets test_start=0.0, subsequent calls return 12.0 >= 10.0.
        with (
            mock.patch.object(
                test_usb_1tb_stress, "time", autospec=True
            ) as mock_time,
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ),
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                return_value=cdc_epoch,
            ),
            mock.patch.object(
                test,
                "_run_adb_epoch",
                autospec=True,
                return_value=adb_epoch,
            ),
        ):
            mock_time.monotonic.side_effect = itertools.chain(
                [0.0], itertools.repeat(12.0)
            )
            with self.assertRaises(signals.TestFailure) as ctx:
                await test.test_usb_1tb_concurrent_stress()
        self.assertIn("max_duration_sec", str(ctx.exception))

    async def test_cdc_failure_drains_inflight_adb_and_preserves_cause(
        self,
    ) -> None:
        test, dut = _make_stress_test(
            {
                "target_bytes": 100_000_000,
                "min_per_interface_bytes": 10_000_000,
                "epoch_duration_sec": 1.0,
                "max_duration_sec": 60.0,
            }
        )
        adb_started = threading.Event()
        release_adb = threading.Event()
        adb_finished = threading.Event()

        def _blocking_adb_run(cmd: list[str], **kwargs: object) -> str:
            adb_started.set()
            release_adb.wait(timeout=5.0)
            adb_finished.set()
            return ""

        dut.adb.run = mock.MagicMock(side_effect=_blocking_adb_run)
        root_cause = ValueError("iperf3 socket reset")

        async def _failing_cdc(*args: object, **kwargs: object) -> None:
            while not adb_started.is_set():
                await asyncio.sleep(0.01)
            raise signals.TestFailure("cdc boom") from root_cause

        with (
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                side_effect=_failing_cdc,
            ),
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "take_irq_storm_snapshot",
                autospec=True,
                return_value=mock.MagicMock(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "collect_dwc3_irq_metrics",
                autospec=True,
                return_value={},
            ),
        ):
            stress_task = asyncio.create_task(
                test.test_usb_1tb_concurrent_stress()
            )
            while not adb_started.is_set():
                await asyncio.sleep(0.01)
            # Confirm TaskGroup waits for the in-flight ADB call to drain.
            await asyncio.sleep(0.05)
            self.assertFalse(stress_task.done())
            self.assertFalse(adb_finished.is_set())

            release_adb.set()
            with self.assertRaises(signals.TestFailure) as ctx:
                await stress_task

        self.assertTrue(adb_finished.is_set())
        self.assertIn("cdc boom", str(ctx.exception))
        self.assertIs(ctx.exception.__cause__, root_cause)

    async def test_unwrap_exception_group_priority_and_secondary_logging(
        self,
    ) -> None:
        test, _ = _make_stress_test(
            {
                "target_bytes": 100_000_000,
                "min_per_interface_bytes": 10_000_000,
                "epoch_duration_sec": 1.0,
                "max_duration_sec": 60.0,
            }
        )
        root_cause = OSError("usb offline")
        device_err = errors.FuchsiaDeviceError("device wedged")
        device_err.__cause__ = root_cause
        failure_err = signals.TestFailure("throughput low")

        async def _raise_failure(*args: object, **kwargs: object) -> None:
            raise failure_err

        async def _raise_device_err(*args: object, **kwargs: object) -> None:
            raise device_err

        with (
            mock.patch.object(
                test,
                "_run_cdc_iperf3_epoch",
                autospec=True,
                side_effect=_raise_failure,
            ),
            mock.patch.object(
                test,
                "_run_adb_epoch",
                autospec=True,
                side_effect=_raise_device_err,
            ),
            mock.patch.object(
                kernel_memory,
                "take_kernel_memory_snapshot",
                autospec=True,
                return_value=_fake_kmem_snapshot(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "take_irq_storm_snapshot",
                autospec=True,
                return_value=mock.MagicMock(),
            ),
            mock.patch.object(
                test_usb_1tb_stress,
                "collect_dwc3_irq_metrics",
                autospec=True,
                return_value={},
            ),
            self.assertLogs(
                test_usb_1tb_stress._LOGGER, level="ERROR"
            ) as log_ctx,
        ):
            with self.assertRaises(errors.FuchsiaDeviceError) as ctx:
                await test.test_usb_1tb_concurrent_stress()

        self.assertIs(ctx.exception, device_err)
        self.assertIs(ctx.exception.__cause__, root_cause)
        self.assertTrue(
            any("throughput low" in msg for msg in log_ctx.output),
            f"Expected secondary failure in logs: {log_ctx.output}",
        )

    async def test_adb_spot_check_fails_on_sha256_mismatch(self) -> None:
        test, dut = _make_stress_test()

        def _fake_adb_run(cmd: list[str], **kwargs: object) -> str:
            if cmd[0] == "pull":
                recv_path = cmd[3]
                with open(recv_path, "wb") as f_out:
                    f_out.write(b"\x00" * 1024)
            return ""

        dut.adb.run = mock.MagicMock(side_effect=_fake_adb_run)
        with tempfile.TemporaryDirectory() as tmpdir:
            with mock.patch.object(
                test_usb_1tb_stress, "_RAM_DISK_DIR", tmpdir
            ):
                with self.assertRaises(signals.TestFailure) as ctx:
                    await test._run_adb_spot_check(
                        epoch=1, spot_size_bytes=1024
                    )
        self.assertIn("SHA-256 mismatch", str(ctx.exception))


if __name__ == "__main__":
    unittest.main()
