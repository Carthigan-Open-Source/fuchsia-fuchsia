# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for process memory and handle slope leak gate in test_usb_soak."""

import unittest
from unittest import mock

import test_usb_soak
from mobly import signals


class TestUsbSoakHelpers(unittest.TestCase):
    """Tests parsing, OLS regression, and leak gate checks in test_usb_soak."""

    def test_parse_ps_processes_parses_duplicate_names_and_ignores_malformed(
        self,
    ) -> None:
        raw = "\n".join(
            [
                "TASK   PSS     PRIVATE  SHARED   NAME",
                "j: 1000 root",
                "p: 101 2000B 1000B 1000B component_manager",
                "  p: 102 3000B 2000B 1000B netstack.cm",
                "p: 103 4000B 1500B 2500B adbd",
                "p: 104 5000B 2500B 2500B adbd",
                "malformed line missing units",
                "p: badpid 100B 100B 100B broken",
            ]
        )
        parsed = test_usb_soak._parse_ps_processes(raw)
        self.assertEqual(
            parsed,
            {
                "component_manager": [(101, 1000)],
                "netstack.cm": [(102, 2000)],
                "adbd": [(103, 1500), (104, 2500)],
            },
        )

    def test_parse_handles_total(self) -> None:
        raw = "\n".join(
            [
                "koid   type    rights",
                "0x10:  0x1234  channel",
                "0x11:  0x5678  vmo",
                "  0x12: 0x9abc event",
                "summary: 3 handles",
                "",
            ]
        )
        self.assertEqual(test_usb_soak._parse_handles_total(raw), 3)

    def test_compute_linear_slope_edge_cases_and_trends(self) -> None:
        self.assertEqual(
            test_usb_soak._compute_linear_slope([]), (0.0, 0.0, 0.0)
        )
        self.assertEqual(
            test_usb_soak._compute_linear_slope([(1.0, 100.0)]),
            (0.0, 0.0, 0.0),
        )
        # Same x values -> sxx == 0.
        self.assertEqual(
            test_usb_soak._compute_linear_slope([(1.0, 10.0), (1.0, 20.0)]),
            (0.0, 0.0, 0.0),
        )
        # Flat y values -> slope 0, R^2 0.
        slope, r2, pos_frac = test_usb_soak._compute_linear_slope(
            [(1.0, 50.0), (2.0, 50.0), (3.0, 50.0), (4.0, 50.0)]
        )
        self.assertEqual(slope, 0.0)
        self.assertEqual(r2, 0.0)
        self.assertEqual(pos_frac, 0.0)

        # Negative slope -> negative slope, R^2 near 1, pos_frac 0.
        slope, r2, pos_frac = test_usb_soak._compute_linear_slope(
            [(1.0, 40.0), (2.0, 30.0), (3.0, 20.0), (4.0, 10.0)]
        )
        self.assertAlmostEqual(slope, -10.0)
        self.assertAlmostEqual(r2, 1.0)
        self.assertEqual(pos_frac, 0.0)

        # Clean linear growth -> high R^2 and pos_frac == 1.0.
        slope, r2, pos_frac = test_usb_soak._compute_linear_slope(
            [(3.0, 30.0), (4.0, 40.0), (5.0, 50.0), (6.0, 60.0)]
        )
        self.assertAlmostEqual(slope, 10.0)
        self.assertAlmostEqual(r2, 1.0)
        self.assertAlmostEqual(pos_frac, 1.0)

        # Noisy sawtooth -> lower R^2 and lower positive delta fraction.
        slope, r2, pos_frac = test_usb_soak._compute_linear_slope(
            [(3.0, 10.0), (4.0, 30.0), (5.0, 12.0), (6.0, 32.0), (7.0, 14.0)]
        )
        self.assertLess(r2, 0.5)
        self.assertAlmostEqual(pos_frac, 0.5)


def _make_soak_test() -> test_usb_soak.UsbSoakTest:
    obj = test_usb_soak.UsbSoakTest.__new__(test_usb_soak.UsbSoakTest)
    obj._process_mem_history = {}
    obj._process_handle_history = {}
    obj.dut = mock.MagicMock()
    return obj


class TestUsbSoakLeakGate(unittest.IsolatedAsyncioTestCase):
    """Tests _sample_watched_daemons and _check_daemon_leak_slopes."""

    async def test_sample_watched_daemons_aggregates_and_prefers_netstack3(
        self,
    ) -> None:
        soak = _make_soak_test()

        def _fake_shell(cmd: str, **kwargs: object) -> str:
            if cmd == "ps --units=B":
                return "\n".join(
                    [
                        "p: 101 2000B 1048576B 0B sshd-host",
                        "p: 102 2000B 2097152B 0B sshd-host",
                        "p: 103 2000B 4194304B 0B netstack3.cm",
                        "p: 104 2000B 9999999B 0B netstack_helper",
                    ]
                )
            if cmd == "handles 101":
                return "0x1: 0xa channel\n0x2: 0xb vmo\n"
            if cmd == "handles 102":
                return "0x3: 0xc event\n"
            if cmd == "handles 103":
                return "0x4: 0xd socket\n"
            raise AssertionError(f"Unexpected cmd: {cmd}")

        run_shell_cmd = mock.MagicMock(side_effect=_fake_shell)
        with mock.patch.object(soak.dut.ffx, "run_shell_cmd", run_shell_cmd):
            await soak._sample_watched_daemons(epoch=1)

        self.assertEqual(
            soak._process_mem_history["sshd-host"],
            [(1.0, float(3 * 1024 * 1024))],
        )
        self.assertEqual(
            soak._process_handle_history["sshd-host"], [(1.0, 3.0)]
        )
        self.assertEqual(
            soak._process_mem_history["netstack"],
            [(1.0, float(4 * 1024 * 1024))],
        )
        self.assertEqual(soak._process_handle_history["netstack"], [(1.0, 1.0)])
        run_shell_cmd.assert_any_call("ps --units=B", timeout=30.0)
        run_shell_cmd.assert_any_call("handles 101", timeout=30.0)
        run_shell_cmd.assert_any_call("handles 102", timeout=30.0)
        run_shell_cmd.assert_any_call("handles 103", timeout=30.0)

    async def test_sample_watched_daemons_skips_adbd_handles(self) -> None:
        soak = _make_soak_test()

        def _fake_shell(cmd: str, **kwargs: object) -> str:
            if cmd == "ps --units=B":
                return "\n".join(
                    [
                        "p: 201 2000B 1048576B 0B adbd",
                        "p: 202 2000B 2097152B 0B adbd",
                    ]
                )
            raise AssertionError(f"Unexpected cmd: {cmd}")

        run_shell_cmd = mock.MagicMock(side_effect=_fake_shell)
        with mock.patch.object(soak.dut.ffx, "run_shell_cmd", run_shell_cmd):
            await soak._sample_watched_daemons(epoch=1)

        self.assertEqual(
            soak._process_mem_history["adbd"], [(1.0, float(3 * 1024 * 1024))]
        )
        self.assertNotIn("adbd", soak._process_handle_history)
        run_shell_cmd.assert_called_once_with("ps --units=B", timeout=30.0)

    def test_check_daemon_leak_slopes_skips_warmup_and_triggers_on_leak(
        self,
    ) -> None:
        soak = _make_soak_test()
        mib = 1024 * 1024
        # Epochs 1..2 are warmup (massive jump ignored after warmup).
        # Populate epochs 1..5 first, skipping epoch 4 to also cover <4
        # post-warmup samples at epoch >= leak_warmup_epochs + 4.
        soak._process_mem_history["component_manager"] = [
            (1.0, 20.0 * mib),
            (2.0, 200.0 * mib),
            (3.0, 222.0 * mib),
            (5.0, 266.0 * mib),
        ]

        # Epoch 5 fails `epoch < leak_warmup_epochs + 4`.
        soak._check_daemon_leak_slopes(
            epoch=5,
            epoch_duration_sec=300.0,
            leak_warmup_epochs=2,
            max_projected_24h_leak_bytes=1536 * mib,
            max_projected_24h_leak_handles=5000,
            min_leak_r2=0.85,
            min_leak_pos_frac=0.75,
        )

        # Epoch 6 with only 3 post-warmup points (epochs 3, 5, 6) hits
        # `len(post_warmup) < 4` -> skipped cleanly.
        soak._process_mem_history["component_manager"].append(
            (6.0, 288.0 * mib)
        )
        soak._check_daemon_leak_slopes(
            epoch=6,
            epoch_duration_sec=300.0,
            leak_warmup_epochs=2,
            max_projected_24h_leak_bytes=1536 * mib,
            max_projected_24h_leak_handles=5000,
            min_leak_r2=0.85,
            min_leak_pos_frac=0.75,
        )

        # Adding the 4th post-warmup point (~22 MiB/epoch) triggers failure.
        soak._process_mem_history["component_manager"].append(
            (7.0, 310.0 * mib)
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "component_manager.*memory leak detected"
        ):
            soak._check_daemon_leak_slopes(
                epoch=7,
                epoch_duration_sec=300.0,
                leak_warmup_epochs=2,
                max_projected_24h_leak_bytes=1536 * mib,
                max_projected_24h_leak_handles=5000,
                min_leak_r2=0.85,
                min_leak_pos_frac=0.75,
            )

    def test_check_daemon_leak_slopes_ignores_step_jump_and_sawtooth(
        self,
    ) -> None:
        soak = _make_soak_test()
        mib = 1024 * 1024
        # Single step jump: pos_frac == 1/3 < 0.75 and R^2 < 0.85.
        soak._process_mem_history["netstack"] = [
            (1.0, 10.0 * mib),
            (2.0, 10.0 * mib),
            (3.0, 10.0 * mib),
            (4.0, 80.0 * mib),
            (5.0, 80.0 * mib),
            (6.0, 80.0 * mib),
        ]
        # GC sawtooth: high-low-high-low oscillation.
        soak._process_mem_history["sshd-host"] = [
            (1.0, 10.0 * mib),
            (2.0, 10.0 * mib),
            (3.0, 10.0 * mib),
            (4.0, 40.0 * mib),
            (5.0, 12.0 * mib),
            (6.0, 42.0 * mib),
            (7.0, 14.0 * mib),
        ]

        soak._check_daemon_leak_slopes(
            epoch=7,
            epoch_duration_sec=300.0,
            leak_warmup_epochs=2,
            max_projected_24h_leak_bytes=1536 * mib,
            max_projected_24h_leak_handles=5000,
            min_leak_r2=0.85,
            min_leak_pos_frac=0.75,
        )


if __name__ == "__main__":
    unittest.main()
