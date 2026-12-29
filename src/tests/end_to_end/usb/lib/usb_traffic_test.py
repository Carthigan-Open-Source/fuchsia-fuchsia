# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for usb_lib.usb_traffic."""

import asyncio
import ipaddress
import subprocess
import threading
import unittest
from unittest import mock

from honeydew import errors as honeydew_errors
from honeydew.transports.ffx import types as ffx_types
from honeydew.typing import custom_types
from honeydew.utils import deadline as honeydew_deadline
from mobly import signals
from usb_lib import cdc_ssh, usb_traffic


class UsbTrafficTest(unittest.TestCase):
    """Tests check_cdc_traffic routing and deadline/loop bridging."""

    def test_check_cdc_traffic_uses_ffx_for_ip_target(self) -> None:
        dut = mock.MagicMock()
        dut.ffx.get_target_address.return_value = custom_types.IpPort(
            ip=ipaddress.IPv6Address("fe80::1"), port=22
        )
        dut.ffx.run.return_value = "X" * 16

        usb_traffic.check_cdc_traffic(
            dut, size_bytes=16, timeout_sec=30.0, phase="baseline"
        )

        dut.ffx.run.assert_called_once()
        args, kwargs = dut.ffx.run.call_args
        self.assertSequenceEqual(
            args[0], ("target", "ssh", 'printf "X%14sX" ""')
        )
        self.assertGreater(kwargs["timeout"], 0.0)
        self.assertLessEqual(kwargs["timeout"], 30.0)
        self.assertFalse(kwargs["log_output"])
        self.assertEqual(kwargs["machine"], ffx_types.MachineFormat.RAW)
        self.assertTrue(kwargs["disable_controlmaster"])

    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    def test_check_cdc_traffic_uses_direct_cdc_ssh_for_usb_target(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=7
        )
        endpoint = cdc_ssh.CdcEndpoint("fe80::2", "eth0", "enx2")
        mock_cdc_ssh.discover_cdc_endpoint = mock.AsyncMock(
            return_value=endpoint
        )
        mock_cdc_ssh.resolve_ssh_key_paths.return_value = (
            "/tmp/fuchsia_ed25519",
        )
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = "/tmp/agent.sock"
        mock_cdc_ssh.run_cdc_ssh_cmd.return_value = subprocess.CompletedProcess(
            args=("ssh",), returncode=0, stdout="X" * 32, stderr=""
        )

        usb_traffic.check_cdc_traffic(
            dut, size_bytes=32, timeout_sec=20.0, phase="iter1"
        )

        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()
        (
            discover_args,
            discover_kwargs,
        ) = mock_cdc_ssh.discover_cdc_endpoint.call_args
        self.assertEqual(discover_args, (dut,))
        self.assertIsInstance(
            discover_kwargs["deadline"], honeydew_deadline.Deadline
        )
        mock_cdc_ssh.resolve_ssh_key_paths.assert_called_once_with(dut)
        mock_cdc_ssh.resolve_ssh_auth_sock.assert_called_once_with(dut)
        mock_cdc_ssh.run_cdc_ssh_cmd.assert_called_once()
        ssh_args, ssh_kwargs = mock_cdc_ssh.run_cdc_ssh_cmd.call_args
        self.assertEqual(ssh_args, (endpoint, 'printf "X%30sX" ""'))
        self.assertSequenceEqual(
            ssh_kwargs["ssh_key_paths"], ("/tmp/fuchsia_ed25519",)
        )
        self.assertEqual(ssh_kwargs["ssh_auth_sock"], "/tmp/agent.sock")
        self.assertGreater(ssh_kwargs["timeout_sec"], 0.0)
        self.assertLessEqual(ssh_kwargs["timeout_sec"], 20.0)
        self.assertTrue(ssh_kwargs["text"])
        self.assertTrue(ssh_kwargs["check"])
        dut.ffx.run.assert_not_called()

    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    def test_check_cdc_traffic_surfaces_formatted_ssh_stderr(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=7
        )
        mock_cdc_ssh.discover_cdc_endpoint = mock.AsyncMock(
            return_value=cdc_ssh.CdcEndpoint("fe80::2", "eth0", "enx2")
        )
        mock_cdc_ssh.resolve_ssh_key_paths.return_value = ()
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        ssh_err = subprocess.CalledProcessError(
            returncode=255,
            cmd=["ssh"],
            stderr=b"Permission denied (publickey)\n",
        )
        mock_cdc_ssh.run_cdc_ssh_cmd.side_effect = ssh_err
        mock_cdc_ssh.format_ssh_error.side_effect = cdc_ssh.format_ssh_error

        with self.assertRaisesRegex(
            RuntimeError,
            r"\[iter2\] Direct CDC SSH command failed: .*exit code 255; "
            r"stderr: Permission denied \(publickey\)",
        ):
            usb_traffic.check_cdc_traffic(dut, size_bytes=32, phase="iter2")

    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    def test_check_cdc_traffic_short_payload_fails(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=7
        )
        mock_cdc_ssh.discover_cdc_endpoint = mock.AsyncMock(
            return_value=cdc_ssh.CdcEndpoint("fe80::2", "eth0", "enx2")
        )
        mock_cdc_ssh.resolve_ssh_key_paths.return_value = ()
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
        mock_cdc_ssh.run_cdc_ssh_cmd.return_value = subprocess.CompletedProcess(
            args=("ssh",), returncode=0, stdout="short", stderr=""
        )

        with self.assertRaises(signals.TestFailure):
            usb_traffic.check_cdc_traffic(dut, size_bytes=64)

    def test_check_cdc_traffic_rejects_tiny_size(self) -> None:
        with self.assertRaises(ValueError):
            usb_traffic.check_cdc_traffic(mock.MagicMock(), size_bytes=1)

    @mock.patch.object(
        usb_traffic, "fuchsia_async_extension", autospec=True, spec_set=True
    )
    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    def test_check_cdc_traffic_bridges_running_loop_on_other_thread(
        self, mock_cdc_ssh: mock.Mock, mock_async_ext: mock.Mock
    ) -> None:
        loop = asyncio.new_event_loop()
        loop_ready = threading.Event()

        def _run_loop() -> None:
            asyncio.set_event_loop(loop)
            loop.call_soon(loop_ready.set)
            loop.run_forever()

        thread = threading.Thread(target=_run_loop, daemon=True)
        thread.start()
        self.assertTrue(loop_ready.wait())
        try:
            mock_async_ext.get_loop.return_value = loop
            dut = mock.MagicMock()
            dut.ffx.get_target_address.return_value = custom_types.UsbAddress(
                target_id=9
            )
            endpoint = cdc_ssh.CdcEndpoint("fe80::9", "eth0", "enx9")
            mock_cdc_ssh.discover_cdc_endpoint = mock.AsyncMock(
                return_value=endpoint
            )
            mock_cdc_ssh.resolve_ssh_key_paths.return_value = ()
            mock_cdc_ssh.resolve_ssh_auth_sock.return_value = None
            mock_cdc_ssh.run_cdc_ssh_cmd.return_value = (
                subprocess.CompletedProcess(
                    args=("ssh",), returncode=0, stdout="X" * 8, stderr=""
                )
            )

            usb_traffic.check_cdc_traffic(dut, size_bytes=8)

            mock_async_ext.get_loop.assert_called_once_with()
            mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()
            mock_cdc_ssh.run_cdc_ssh_cmd.assert_called_once()
        finally:
            loop.call_soon_threadsafe(loop.stop)
            thread.join()
            loop.close()

    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    def test_check_cdc_traffic_uses_direct_cdc_when_ffx_unavailable(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.is_available = False
        dut.ffx.get_target_address.side_effect = (
            honeydew_errors.NotEnabledError("ffx unavailable")
        )
        ffx_cfg = mock.MagicMock()
        endpoint = cdc_ssh.CdcEndpoint("fe80::5", "enx5", "enx5")
        mock_cdc_ssh.discover_cdc_endpoint = mock.AsyncMock(
            return_value=endpoint
        )
        mock_cdc_ssh.resolve_ssh_key_paths.return_value = ("/tmp/key",)
        mock_cdc_ssh.resolve_ssh_auth_sock.return_value = "/tmp/agent.sock"
        mock_cdc_ssh.run_cdc_ssh_cmd.return_value = subprocess.CompletedProcess(
            args=("ssh",), returncode=0, stdout="X" * 16, stderr=""
        )

        usb_traffic.check_cdc_traffic(
            dut,
            size_bytes=16,
            timeout_sec=20.0,
            phase="cdc_only",
            serial="SER_CDC",
            ffx_cfg=ffx_cfg,
        )

        mock_cdc_ssh.discover_cdc_endpoint.assert_awaited_once()
        _, discover_kwargs = mock_cdc_ssh.discover_cdc_endpoint.call_args
        self.assertEqual(discover_kwargs["serial"], "SER_CDC")
        self.assertIs(discover_kwargs["ffx_cfg"], ffx_cfg)
        mock_cdc_ssh.resolve_ssh_key_paths.assert_called_once_with(
            dut, ffx_cfg=ffx_cfg
        )
        mock_cdc_ssh.resolve_ssh_auth_sock.assert_called_once_with(
            dut, ffx_cfg=ffx_cfg
        )
        dut.ffx.run.assert_not_called()


class UsbTrafficAsyncCallerTest(unittest.IsolatedAsyncioTestCase):
    """Tests check_cdc_traffic rejection when called directly on loop."""

    @mock.patch.object(usb_traffic, "cdc_ssh", autospec=True, spec_set=True)
    async def test_check_cdc_traffic_rejects_running_loop_thread(
        self, mock_cdc_ssh: mock.Mock
    ) -> None:
        dut = mock.MagicMock()
        dut.ffx.get_target_address.return_value = custom_types.UsbAddress(
            target_id=12
        )

        with self.assertRaises(RuntimeError):
            usb_traffic.check_cdc_traffic(dut, size_bytes=10)
        mock_cdc_ssh.discover_cdc_endpoint.assert_not_called()


if __name__ == "__main__":
    unittest.main()
