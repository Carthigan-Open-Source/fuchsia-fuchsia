# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for test_cdc_10gb_streaming."""

import asyncio
import hashlib
import ipaddress
import subprocess
import threading
import types
import unittest
from unittest import mock

import test_cdc_10gb_streaming
from honeydew.affordances.connectivity.netstack import types as netstack_types
from mobly import signals
from usb_lib import cdc_ssh


def _make_iface(
    *,
    interface_id: int = 2,
    name: str = "ethp0004",
    port_class: netstack_types.PortClass = netstack_types.PortClass.ETHERNET,
    ipv6_addresses: tuple[str, ...] = ("fe80::1234:56ff:fe78:9abc",),
    mac: str | None = "02:11:22:33:44:55",
) -> types.SimpleNamespace:
    return types.SimpleNamespace(
        id_=interface_id,
        name=name,
        port_class=port_class,
        ipv6_addresses=tuple(
            ipaddress.IPv6Address(ip) for ip in ipv6_addresses
        ),
        ipv4_addresses=(),
        mac=mac,
    )


def _make_inspect_collection(
    *,
    dwc3_moniker: str = "bootstrap/boot-drivers:usb-0",
    periph_moniker: str = "bootstrap/boot-drivers:usb-0",
    cdc_moniker: str = "bootstrap/boot-drivers:usb-cdc",
    devt_usb_reset: int = 0,
    devt_disconnect: int = 0,
    unhandled_irq_count: int = 0,
    host_disconnect_count: int = 0,
    set_configured_false_count: int = 0,
    bulk_out_rx_bytes: int = 1000,
    include_cdc: bool = True,
) -> types.SimpleNamespace:
    entries = [
        types.SimpleNamespace(
            moniker=dwc3_moniker,
            payload={
                "root": {
                    "dwc3": {
                        "irq_count": 500,
                        "unhandled_irq_count": unhandled_irq_count,
                        "event_counts": {
                            "DEVT_DISCONNECT": devt_disconnect,
                            "DEVT_USB_RESET": devt_usb_reset,
                        },
                        "suspend_metrics": {
                            "core_power_down_count": 0,
                            "core_power_up_count": 1,
                            "connect_failures": 0,
                            "dci_disconnect_stall_count": 0,
                            "halt_controller_timeouts": 0,
                            "hw_reset_timeouts": 0,
                            "cmd_act_timeouts": 0,
                        },
                    }
                }
            },
        ),
        types.SimpleNamespace(
            moniker=periph_moniker,
            payload={
                "root": {
                    "usb-peripheral": {
                        "peripheral_state": {
                            "host_connect_count": 1,
                            "host_disconnect_count": host_disconnect_count,
                            "unconfigure_all_count": 0,
                            "unconfigure_all_error_count": 0,
                            "config_generation": 1,
                        }
                    }
                }
            },
        ),
    ]
    if include_cdc:
        entries.append(
            types.SimpleNamespace(
                moniker=cdc_moniker,
                payload={
                    "root": {
                        "usb-cdc-function": {
                            "online": True,
                            "configured": True,
                            "unconfiguring": False,
                            "set_configured_true_count": 1,
                            "set_configured_false_count": (
                                set_configured_false_count
                            ),
                            "bulk_in": {"total_bytes_tx": 500},
                            "bulk_out": {"total_bytes_rx": bulk_out_rx_bytes},
                        }
                    }
                },
            )
        )
    return types.SimpleNamespace(data=entries)


def _make_ssh_target() -> test_cdc_10gb_streaming._SshTargetConfig:
    return test_cdc_10gb_streaming._SshTargetConfig(
        endpoint=cdc_ssh.CdcEndpoint("fe80::1", "eth0", "enx0"),
        ssh_key_paths=("/tmp/key",),
        ssh_auth_sock=None,
    )


class Cdc10GbStreamingTestHelpers(unittest.TestCase):
    """Tests Inspect checks, sink probe fallback, params, and stream helper."""

    def test_extract_cdc_interfaces_and_find_by_ip(self) -> None:
        loopback = _make_iface(
            interface_id=1,
            name="lo",
            port_class=netstack_types.PortClass.LOOPBACK,
            ipv6_addresses=("::1",),
        )
        wlan = _make_iface(
            interface_id=3,
            name="wlan0",
            port_class=netstack_types.PortClass.WLAN_CLIENT,
            ipv6_addresses=("fe80::9999",),
        )
        global_only = _make_iface(
            interface_id=4,
            name="eth_global",
            ipv6_addresses=("fd00::1",),
        )
        cdc = _make_iface(
            interface_id=7,
            name="ethp0004",
            ipv6_addresses=("fd00::1", "fe80::abc:def0"),
        )

        extracted = test_cdc_10gb_streaming._extract_cdc_interfaces(
            (loopback, wlan, global_only, cdc)
        )
        self.assertEqual(len(extracted), 1)
        picked = test_cdc_10gb_streaming._find_cdc_interface_by_ip(
            (loopback, wlan, global_only, cdc),
            "fe80:0000:0000:0000:0000:0000:0abc:def0",
        )
        self.assertEqual(picked.interface_id, 7)
        self.assertEqual(picked.name, "ethp0004")
        self.assertSequenceEqual(picked.link_local_ipv6s, ("fe80::abc:def0",))

        with self.assertRaises(signals.TestFailure):
            test_cdc_10gb_streaming._find_cdc_interface_by_ip(
                (loopback, wlan, global_only, cdc), "fe80::dead:beef"
            )

    @mock.patch.object(
        subprocess,
        "run",
        autospec=True,
    )
    def test_probe_sink_mode_wc_and_sha1sum_fallback(
        self, mock_run: mock.MagicMock
    ) -> None:
        target = _make_ssh_target()
        mock_run.return_value = subprocess.CompletedProcess(
            args=(), returncode=0, stdout=b"5\n", stderr=b""
        )
        self.assertEqual(
            test_cdc_10gb_streaming._probe_sink_mode(target, 10.0), "wc"
        )

        expected_sha = hashlib.sha1(b"12345").hexdigest().encode("ascii")
        mock_run.side_effect = [
            subprocess.TimeoutExpired(
                cmd=("ssh",), timeout=10.0, stderr=b"wc timed out"
            ),
            subprocess.CompletedProcess(
                args=(),
                returncode=0,
                stdout=expected_sha + b"  -\n",
                stderr=b"",
            ),
        ]
        self.assertEqual(
            test_cdc_10gb_streaming._probe_sink_mode(target, 10.0), "sha1sum"
        )

        mock_run.side_effect = [
            OSError("ssh binary missing"),
            subprocess.CompletedProcess(
                args=(), returncode=127, stdout=b"", stderr=b"no sha1sum"
            ),
        ]
        with self.assertRaisesRegex(
            signals.TestFailure,
            r"fe80::1%enx0.*'wc -c'.*ssh binary missing.*'sha1sum'.*no sha1sum",
        ):
            test_cdc_10gb_streaming._probe_sink_mode(target, 10.0)

    def test_assert_cdc_interface_unchanged_detects_reset_or_drop(self) -> None:
        baseline = test_cdc_10gb_streaming._CdcInterfaceSnapshot(
            interface_id=2,
            name="ethp0004",
            mac="02:11:22:33:44:55",
            link_local_ipv6s=("fe80::1234:56ff:fe78:9abc",),
        )
        same_iface = _make_iface(interface_id=2)
        current = test_cdc_10gb_streaming._assert_cdc_interface_unchanged(
            baseline, (same_iface,), "mid-stream#1"
        )
        self.assertEqual(current.interface_id, 2)

        recreated_iface = _make_iface(interface_id=9)
        with self.assertRaises(signals.TestFailure):
            test_cdc_10gb_streaming._assert_cdc_interface_unchanged(
                baseline, (recreated_iface,), "mid-stream#2"
            )

        lost_ip_iface = _make_iface(
            interface_id=2, ipv6_addresses=("fe80::dead:beef",)
        )
        with self.assertRaises(signals.TestFailure):
            test_cdc_10gb_streaming._assert_cdc_interface_unchanged(
                baseline, (lost_ip_iface,), "mid-stream#3"
            )

    def test_inspect_snapshot_and_zero_resets_assertions(self) -> None:
        pre_dut = mock.MagicMock()
        pre_dut.get_inspect_data.return_value = _make_inspect_collection(
            bulk_out_rx_bytes=1000
        )
        post_dut = mock.MagicMock()
        post_dut.get_inspect_data.return_value = _make_inspect_collection(
            unhandled_irq_count=100,
            bulk_out_rx_bytes=6000,
        )

        pre_snap = test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
            pre_dut, timeout_sec=12.5
        )
        post_snap = test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
            post_dut, timeout_sec=15.0
        )
        self.assertEqual(
            pre_dut.get_inspect_data.call_args.kwargs["timeout"], 12.5
        )
        self.assertEqual(
            post_dut.get_inspect_data.call_args.kwargs["timeout"], 15.0
        )
        # Boundary: unhandled_irq_count delta == max passes.
        test_cdc_10gb_streaming._assert_zero_resets(
            pre_snap,
            post_snap,
            total_bytes=4096,
            max_dwc3_unhandled_irq_delta=100,
        )

        reset_dut = mock.MagicMock()
        reset_dut.get_inspect_data.return_value = _make_inspect_collection(
            devt_usb_reset=1, bulk_out_rx_bytes=6000
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "devt_usb_reset changed"
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    reset_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        reconfig_dut = mock.MagicMock()
        reconfig_dut.get_inspect_data.return_value = _make_inspect_collection(
            set_configured_false_count=1, bulk_out_rx_bytes=6000
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "set_configured_false_count changed"
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    reconfig_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        irq_over_dut = mock.MagicMock()
        irq_over_dut.get_inspect_data.return_value = _make_inspect_collection(
            unhandled_irq_count=101, bulk_out_rx_bytes=6000
        )
        with self.assertRaisesRegex(
            signals.TestFailure, r"unhandled_irq_count delta 101 exceeded"
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    irq_over_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        pre_high_irq_dut = mock.MagicMock()
        pre_high_irq_dut.get_inspect_data.return_value = (
            _make_inspect_collection(
                unhandled_irq_count=10, bulk_out_rx_bytes=1000
            )
        )
        post_neg_irq_dut = mock.MagicMock()
        post_neg_irq_dut.get_inspect_data.return_value = (
            _make_inspect_collection(
                unhandled_irq_count=5, bulk_out_rx_bytes=6000
            )
        )
        with self.assertRaisesRegex(
            signals.TestFailure, r"unhandled_irq_count delta -5 exceeded"
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    pre_high_irq_dut
                ),
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    post_neg_irq_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        short_rx_dut = mock.MagicMock()
        short_rx_dut.get_inspect_data.return_value = _make_inspect_collection(
            bulk_out_rx_bytes=2000
        )
        with self.assertRaisesRegex(
            signals.TestFailure,
            r"bulk_out_total_bytes_rx delta \(1000\) < streamed bytes \(4096\)",
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    short_rx_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        missing_cdc_dut = mock.MagicMock()
        missing_cdc_dut.get_inspect_data.return_value = (
            _make_inspect_collection(include_cdc=False)
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "Missing Inspect snapshot for after.cdc"
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    missing_cdc_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

    def test_inspect_snapshot_fails_on_missing_suspend_metrics_or_key(
        self,
    ) -> None:
        pre_dut = mock.MagicMock()
        pre_dut.get_inspect_data.return_value = _make_inspect_collection(
            bulk_out_rx_bytes=1000
        )
        pre_snap = test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
            pre_dut
        )

        # Missing `suspend_metrics` node must fail instead of defaulting to 0.
        no_suspend_col = _make_inspect_collection(bulk_out_rx_bytes=6000)
        del no_suspend_col.data[0].payload["root"]["dwc3"]["suspend_metrics"]
        no_suspend_dut = mock.MagicMock()
        no_suspend_dut.get_inspect_data.return_value = no_suspend_col
        with self.assertRaisesRegex(
            signals.TestFailure,
            r"Missing Inspect node dwc3\[.*\]\.suspend_metrics",
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    no_suspend_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

        # Missing individual counter key must also fail explicitly.
        missing_key_col = _make_inspect_collection(bulk_out_rx_bytes=6000)
        del missing_key_col.data[0].payload["root"]["dwc3"]["suspend_metrics"][
            "connect_failures"
        ]
        missing_key_dut = mock.MagicMock()
        missing_key_dut.get_inspect_data.return_value = missing_key_col
        with self.assertRaisesRegex(
            signals.TestFailure,
            r"Missing Inspect key dwc3\[.*\]\.suspend_metrics\."
            r"connect_failures",
        ):
            test_cdc_10gb_streaming._assert_zero_resets(
                pre_snap,
                test_cdc_10gb_streaming._capture_usb_inspect_snapshot(
                    missing_key_dut
                ),
                total_bytes=4096,
                max_dwc3_unhandled_irq_delta=100,
            )

    def test_parse_stream_params_validates_bounds_and_rejects_bool_nan(
        self,
    ) -> None:
        parsed = test_cdc_10gb_streaming._parse_stream_params(
            {
                "transfer_size_bytes": 2048,
                "chunk_size_bytes": 512,
                "probe_interval_sec": 10.0,
                "stream_timeout_sec": 60.0,
                "probe_timeout_sec": 5.0,
                "max_dwc3_unhandled_irq_delta": 0,
            }
        )
        self.assertEqual(parsed.total_bytes, 2048)
        self.assertEqual(parsed.max_dwc3_unhandled_irq_delta, 0)

        for bad_params in (
            {"transfer_size_bytes": 0},
            {"chunk_size_bytes": -1},
            {"probe_interval_sec": 0.0},
            {"stream_timeout_sec": float("nan")},
            {"probe_timeout_sec": float("inf")},
            {"probe_timeout_sec": True},
            {"transfer_size_bytes": False},
            {"max_dwc3_unhandled_irq_delta": -1},
        ):
            with self.subTest(bad_params=bad_params):
                with self.assertRaises(signals.TestFailure):
                    test_cdc_10gb_streaming._parse_stream_params(bad_params)

    @mock.patch.object(
        test_cdc_10gb_streaming, "_terminate_process", autospec=True
    )
    def test_stream_payload_over_ssh_handles_popen_error_and_wait_timeout(
        self,
        mock_terminate: mock.MagicMock,
    ) -> None:
        target = _make_ssh_target()
        registered: list[object] = []
        proc = mock.MagicMock(spec=subprocess.Popen)
        proc.pid = 4321
        proc.stdin = mock.MagicMock()
        proc.stdout = mock.MagicMock()
        proc.stdout.read.return_value = b""
        proc.stderr = mock.MagicMock()
        proc.stderr.read.return_value = b""
        proc.poll.return_value = 0
        proc.wait.side_effect = subprocess.TimeoutExpired("ssh", 60.0)

        with mock.patch.object(
            subprocess, "Popen", autospec=True
        ) as mock_popen:
            mock_popen.side_effect = OSError("ssh spawn failed")
            with self.assertRaisesRegex(OSError, "ssh spawn failed"):
                test_cdc_10gb_streaming._stream_payload_over_ssh(
                    target=target,
                    total_bytes=128,
                    chunk_size_bytes=64,
                    sink_mode="wc",
                    progress_cb=lambda _: None,
                    cancel_event=threading.Event(),
                    register_proc=registered.append,
                )
            self.assertSequenceEqual(registered, (None,))

            mock_popen.side_effect = None
            mock_popen.return_value = proc
            with self.assertRaisesRegex(
                signals.TestFailure, r"PID 4321.*128/128 bytes"
            ):
                test_cdc_10gb_streaming._stream_payload_over_ssh(
                    target=target,
                    total_bytes=128,
                    chunk_size_bytes=64,
                    sink_mode="wc",
                    progress_cb=lambda _: None,
                    cancel_event=threading.Event(),
                    register_proc=lambda _: None,
                )
        mock_terminate.assert_called_once_with(proc)


class Cdc10GbStreamingAsyncHelpersTest(unittest.IsolatedAsyncioTestCase):
    """Zero-timer async tests for shared probe budgets and task draining."""

    async def test_run_ffx_and_netstack_probe_shares_budget(self) -> None:
        test_obj = test_cdc_10gb_streaming.Cdc10GbStreamingTest.__new__(
            test_cdc_10gb_streaming.Cdc10GbStreamingTest
        )
        dut = mock.MagicMock()
        dut.netstack.list_interfaces = mock.AsyncMock(
            return_value=(_make_iface(interface_id=2),)
        )
        test_obj.dut = dut
        baseline = test_cdc_10gb_streaming._CdcInterfaceSnapshot(
            interface_id=2,
            name="ethp0004",
            mac="02:11:22:33:44:55",
            link_local_ipv6s=("fe80::1234:56ff:fe78:9abc",),
        )

        mock_loop = mock.MagicMock()
        # FFX echo consumes the entire 5.0s probe budget.
        mock_loop.time.side_effect = [100.0, 105.0]
        with mock.patch.object(
            asyncio,
            "get_running_loop",
            return_value=mock_loop,
        ):
            with self.assertRaisesRegex(
                TimeoutError, "FFX/RCS echo consumed the entire"
            ):
                await test_obj._run_ffx_and_netstack_probe(
                    baseline, 5.0, "mid-stream#1"
                )
        dut.netstack.list_interfaces.assert_not_called()

        # FFX echo consumes 1.5s; remaining 3.5s passes to Netstack poll.
        mock_loop.time.side_effect = [200.0, 201.5, 201.5]
        with mock.patch.object(
            asyncio,
            "get_running_loop",
            return_value=mock_loop,
        ):
            current = await test_obj._run_ffx_and_netstack_probe(
                baseline, 5.0, "mid-stream#2"
            )
        self.assertEqual(current.interface_id, 2)
        dut.netstack.list_interfaces.assert_awaited_once()

    async def test_drain_stream_task_logs_secondary_and_late_exceptions(
        self,
    ) -> None:
        primary_err = RuntimeError("primary probe failure")
        secondary_err = OSError("secondary ssh error")

        async def _raise_secondary() -> test_cdc_10gb_streaming._StreamResult:
            raise secondary_err

        done_task = asyncio.create_task(_raise_secondary())
        await asyncio.sleep(0)
        with self.assertLogs(
            test_cdc_10gb_streaming.__name__, level="WARNING"
        ) as logs:
            await test_cdc_10gb_streaming._drain_stream_task(
                done_task, primary_err
            )
        self.assertIn("secondary ssh error", "\n".join(logs.output))

        # Pending task that misses the drain wait attaches a done callback.
        release_event = asyncio.Event()

        async def _raise_late() -> test_cdc_10gb_streaming._StreamResult:
            await release_event.wait()
            raise RuntimeError("late worker failure")

        pending_task = asyncio.create_task(_raise_late())
        with mock.patch.object(
            asyncio,
            "wait",
            autospec=True,
            return_value=(set(), {pending_task}),
        ):
            with self.assertLogs(
                test_cdc_10gb_streaming.__name__, level="WARNING"
            ) as logs:
                await test_cdc_10gb_streaming._drain_stream_task(
                    pending_task, primary_err
                )
        self.assertIn("Timed out waiting 20.0s", "\n".join(logs.output))

        with self.assertLogs(
            test_cdc_10gb_streaming.__name__, level="WARNING"
        ) as late_logs:
            release_event.set()
            await asyncio.sleep(0)
            await asyncio.sleep(0)
        self.assertIn("late worker failure", "\n".join(late_logs.output))


if __name__ == "__main__":
    unittest.main()
