# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for leak gate and system-load stress helpers in test_usb_soak."""

import asyncio
import contextlib
import hashlib
import shlex
import threading
import unittest
from collections.abc import AsyncIterator, Callable
from typing import Any
from unittest import mock

import test_usb_soak
import usb_lib
from honeydew import errors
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

    def test_compute_memory_balloon_mib(self) -> None:
        mib = 1024 * 1024
        floor = 512 * mib

        # Auto-calibration from free_bytes (55% of 2048 MiB = 1126 MiB).
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=2048 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            1126,
        )

        # Auto-calibration clamps to max_mib.
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=16384 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            4096,
        )

        # Floor protection caps auto-calibration and returns 0 when below min.
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=700 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            0,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=512 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            0,
        )

        # Explicit configured_mib is capped by headroom above floor.
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=1024 * mib,
                configured_mib=800,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            512,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=400 * mib,
                configured_mib=800,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            0,
        )

        # Unknown free_bytes falls back to min_mib when configured_mib == 0.
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=None,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            256,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=None,
                configured_mib=1024,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
            ),
            1024,
        )

        # reserved_mib is subtracted from headroom in both branches.
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=1024 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
                reserved_mib=128,
            ),
            384,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=1024 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
                reserved_mib=300,
            ),
            0,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=600 * mib,
                configured_mib=0,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
                reserved_mib=100,
            ),
            0,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=1024 * mib,
                configured_mib=800,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
                reserved_mib=64,
            ),
            448,
        )
        self.assertEqual(
            test_usb_soak.compute_memory_balloon_mib(
                free_bytes=600 * mib,
                configured_mib=800,
                pressure_fraction=0.55,
                min_mib=256,
                max_mib=4096,
                min_free_bytes_floor=floor,
                reserved_mib=100,
            ),
            0,
        )

    def test_raise_highest_severity_priority_and_unwrapped(self) -> None:
        # No exceptions -> returns cleanly.
        test_usb_soak._raise_highest_severity([None, 123, "ok"])

        # Non-Exception BaseException > TestFailure/fatal > transient/Exception.
        cancelled = asyncio.CancelledError("cancelled")
        test_fail = signals.TestFailure("boom")
        fatal = errors.FuchsiaDeviceError("fatal")
        transient = TimeoutError("timeout")
        other = RuntimeError("transient")

        with self.assertRaises(asyncio.CancelledError) as ctx_cancel:
            test_usb_soak._raise_highest_severity(
                [other, test_fail, fatal, cancelled]
            )
        self.assertIs(ctx_cancel.exception, cancelled)

        with self.assertRaises(signals.TestFailure) as ctx_fail:
            test_usb_soak._raise_highest_severity([transient, test_fail, other])
        self.assertIs(ctx_fail.exception, test_fail)

        with self.assertRaises(errors.FuchsiaDeviceError) as ctx_fatal:
            test_usb_soak._raise_highest_severity([transient, fatal, other])
        self.assertIs(ctx_fatal.exception, fatal)

        with self.assertRaises(TimeoutError) as ctx_transient:
            test_usb_soak._raise_highest_severity([None, transient, other])
        self.assertIs(ctx_transient.exception, transient)

    def test_raise_highest_severity_fatal_beats_test_failure_and_logs_suppressed(
        self,
    ) -> None:
        test_fail = signals.TestFailure("boom")
        fatal = errors.FuchsiaDeviceError("fatal")
        abort_all = signals.TestAbortAll("abort all")
        abort_class = signals.TestAbortClass("abort class")
        transient = TimeoutError("timeout")

        for order in ([test_fail, fatal], [fatal, test_fail]):
            with mock.patch.object(
                test_usb_soak._LOGGER, "error"
            ) as mock_log_error:
                with self.assertRaises(errors.FuchsiaDeviceError) as ctx:
                    test_usb_soak._raise_highest_severity(order)
                self.assertIs(ctx.exception, fatal)
                mock_log_error.assert_called_once()
                self.assertIs(
                    mock_log_error.call_args.kwargs["exc_info"], test_fail
                )

        for abort_exc in (abort_all, abort_class):
            with mock.patch.object(
                test_usb_soak._LOGGER, "error"
            ) as mock_log_error:
                with self.assertRaises(type(abort_exc)) as ctx_abort:
                    test_usb_soak._raise_highest_severity(
                        [transient, test_fail, abort_exc]
                    )
                self.assertIs(ctx_abort.exception, abort_exc)
                logged_excs = [
                    call.kwargs["exc_info"]
                    for call in mock_log_error.call_args_list
                ]
                self.assertEqual(logged_excs, [transient, test_fail])


def _make_soak_test() -> test_usb_soak.UsbSoakTest:
    obj = test_usb_soak.UsbSoakTest.__new__(test_usb_soak.UsbSoakTest)
    obj._process_mem_history = {}
    obj._process_handle_history = {}
    obj._cpu_stress_enabled = False
    obj._memory_stress_enabled = False
    obj._memory_carveout_mounted = False
    obj._did_adb_root = False
    obj._fs_stress_enabled = False
    obj._fs_stress_dir = test_usb_soak._DEFAULT_FS_STRESS_DIR
    obj._usb_power_hub = None
    obj._initial_boot_id = "boot-1"
    obj._require_adb = True
    obj._is_ip_target = True
    obj._consecutive_failures = 0
    obj._epoch_history = []
    obj._epoch_failures = []
    obj.user_params = {}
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


class TestUsbSoakSystemLoadStress(unittest.IsolatedAsyncioTestCase):
    """Tests CPU, memory pressure, and FS I/O stress helpers."""

    async def test_resolve_cpu_load_threads(self) -> None:
        soak = _make_soak_test()
        adb = mock.MagicMock()
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        # Explicit positive override does not invoke ADB.
        self.assertEqual(await soak._resolve_cpu_load_threads(4), 4)
        adb.run.assert_not_called()

        # nproc=8 -> 7 threads.
        adb.run.return_value = "8\n"
        self.assertEqual(await soak._resolve_cpu_load_threads(0), 7)
        adb.run.assert_called_with(["shell", "nproc"], timeout=10.0, attempts=1)

        # nproc=1 -> clamped to 1.
        adb.run.return_value = "1\n"
        self.assertEqual(await soak._resolve_cpu_load_threads(0), 1)

        # Malformed or erroring nproc falls back to 6.
        adb.run.side_effect = RuntimeError("adb down")
        self.assertEqual(await soak._resolve_cpu_load_threads(0), 6)

        adb.run.side_effect = None
        adb.run.return_value = "not-a-number"
        self.assertEqual(await soak._resolve_cpu_load_threads(0), 6)

        self.enterContext(mock.patch.object(soak.dut, "adb", None))
        self.assertEqual(await soak._resolve_cpu_load_threads(0), 6)

    async def test_exercise_fs_stress_success_and_cleanup(self) -> None:
        pushed_hashes: dict[str, str] = {}
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd[0] == "push":
                with open(cmd[1], "rb") as f:
                    pushed_hashes[cmd[2]] = hashlib.sha256(f.read()).hexdigest()
                return "pushed"
            if cmd[0] == "shell" and "sha256sum" in cmd[1]:
                if "cp " in cmd[1]:
                    src_file = next(iter(pushed_hashes))
                    return f"{pushed_hashes[src_file]}  copy.bin\n"
                src_file = next(iter(pushed_hashes))
                return f"{pushed_hashes[src_file]}  {src_file}\n"
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run

        written_bytes = await test_usb_soak._exercise_fs_stress(
            adb, "/data/local/tmp/usb_soak_fs_stress", 4
        )
        self.assertEqual(written_bytes, 4096)
        self.assertTrue(
            any(c[0] == "shell" and "mkdir -p" in c[1] for c in cmds)
        )
        self.assertTrue(any(c[0] == "push" for c in cmds))
        self.assertTrue(
            any(c[0] == "shell" and "sync && sha256sum" in c[1] for c in cmds)
        )
        self.assertTrue(
            any(
                c[0] == "shell"
                and "cp " in c[1]
                and "sync && sha256sum" in c[1]
                for c in cmds
            )
        )
        self.assertEqual(cmds[-1][0], "shell")
        self.assertIn("rm -f", cmds[-1][1])

    async def test_exercise_fs_stress_raises_on_checksum_mismatch(self) -> None:
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd[0] == "shell" and "sha256sum" in cmd[1]:
                return ("0" * 64) + "  corrupted.bin\n"
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run

        with self.assertRaisesRegex(
            signals.TestFailure, "FS stress write SHA-256 mismatch"
        ):
            await test_usb_soak._exercise_fs_stress(
                adb, "/data/local/tmp/usb_soak_fs_stress", 2
            )

        # Cleanup still runs in finally even after SHA-256 mismatch.
        self.assertEqual(cmds[-1][0], "shell")
        self.assertIn("rm -f", cmds[-1][1])

    async def test_exercise_fs_stress_raises_on_copy_checksum_mismatch(
        self,
    ) -> None:
        pushed_hashes: dict[str, str] = {}
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd[0] == "push":
                with open(cmd[1], "rb") as f:
                    pushed_hashes[cmd[2]] = hashlib.sha256(f.read()).hexdigest()
                return "pushed"
            if cmd[0] == "shell" and "sha256sum" in cmd[1]:
                if "cp " in cmd[1]:
                    return ("0" * 64) + "  copy.bin\n"
                src_file = next(iter(pushed_hashes))
                return f"{pushed_hashes[src_file]}  {src_file}\n"
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run

        with self.assertRaisesRegex(
            signals.TestFailure, "FS stress read-back copy SHA-256 mismatch"
        ):
            await test_usb_soak._exercise_fs_stress(
                adb, "/data/local/tmp/usb_soak_fs_stress", 2
            )

        self.assertEqual(cmds[-1][0], "shell")
        self.assertIn("rm -f", cmds[-1][1])

    async def test_ensure_adb_root_skips_when_already_uid_zero(self) -> None:
        adb = mock.MagicMock()
        adb.run.return_value = "0\n"

        did_root = await test_usb_soak._ensure_adb_root(adb)

        self.assertFalse(did_root)
        adb.run.assert_called_once_with(
            ["shell", "id", "-u"], timeout=10.0, attempts=1
        )
        adb.root.assert_not_called()
        adb.check_connection.assert_not_called()

    async def test_memory_pressure_ctx_mounts_allocates_and_cleans_up(
        self,
    ) -> None:
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd == ["shell", "id", "-u"]:
                return "2000\n"
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        adb_threads: list[threading.Thread] = []
        adb.root.side_effect = lambda **_kw: adb_threads.append(
            threading.current_thread()
        )
        adb.check_connection.side_effect = lambda **_kw: adb_threads.append(
            threading.current_thread()
        )
        root_calls: list[bool] = []
        mount_states: list[bool] = []

        with self.assertRaisesRegex(RuntimeError, "epoch boom"):
            async with test_usb_soak._memory_pressure_ctx(
                adb,
                balloon_mib=512,
                churn_mib=64,
                on_root=lambda: root_calls.append(True),
                on_mount_state=mount_states.append,
            ) as active:
                self.assertTrue(active)
                self.assertEqual(mount_states, [True])
                raise RuntimeError("epoch boom")

        adb.root.assert_called_once_with(timeout=30.0, attempts=3)
        adb.check_connection.assert_called_once_with(timeout=30.0, attempts=1)
        self.assertEqual(
            adb_threads, [threading.main_thread(), threading.main_thread()]
        )
        self.assertEqual(root_calls, [True])
        self.assertEqual(mount_states, [True, False])
        shell_cmds = [c[1] for c in cmds if c[0] == "shell"]
        self.assertTrue(
            any("mount -t tmpfs -o size=704M,noswap" in s for s in shell_cmds)
        )
        self.assertTrue(
            any(
                "dd if=/dev/urandom" in s and "count=512" in s
                for s in shell_cmds
            )
        )
        # Unconditional rm -f, umount, rmdir, and mountpoint guard run.
        mount_guard = (
            f"; ! mountpoint -q "
            f"{shlex.quote(test_usb_soak._MEM_CARVEOUT_DIR)} 2>/dev/null"
        )
        self.assertTrue(shell_cmds[1].endswith(mount_guard))
        self.assertIn("rm -f", shell_cmds[-1])
        self.assertIn("umount", shell_cmds[-1])
        self.assertIn("rmdir", shell_cmds[-1])
        self.assertTrue(shell_cmds[-1].endswith(mount_guard))

    async def test_memory_pressure_ctx_keeps_mount_state_true_when_teardown_fails(
        self,
    ) -> None:
        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            if cmd == ["shell", "id", "-u"]:
                return "0\n"
            if cmd[0] == "shell" and "rmdir" in cmd[1]:
                raise RuntimeError("mount still busy")
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        mount_states: list[bool] = []

        async with test_usb_soak._memory_pressure_ctx(
            adb,
            balloon_mib=256,
            churn_mib=0,
            on_mount_state=mount_states.append,
        ) as active:
            self.assertTrue(active)

        self.assertEqual(mount_states, [True])

    async def test_memory_pressure_ctx_aborts_before_mount_when_stale_cleanup_fails(
        self,
    ) -> None:
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd == ["shell", "id", "-u"]:
                return "0\n"
            if cmd[0] == "shell" and "umount" in cmd[1]:
                raise RuntimeError("stale mount wedged")
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        mount_states: list[bool] = []

        with self.assertRaisesRegex(RuntimeError, "stale mount wedged"):
            async with test_usb_soak._memory_pressure_ctx(
                adb,
                balloon_mib=256,
                churn_mib=0,
                on_mount_state=mount_states.append,
            ):
                self.fail(
                    "Expected stale cleanup failure to abort before yield"
                )

        self.assertEqual(mount_states, [])
        self.assertFalse(
            any(c[0] == "shell" and "mount -t tmpfs" in c[1] for c in cmds)
        )

    async def test_memory_pressure_ctx_callbacks_when_already_root(
        self,
    ) -> None:
        adb = mock.MagicMock()
        adb.run.side_effect = lambda cmd, **_kw: (
            "0\n" if cmd == ["shell", "id", "-u"] else ""
        )
        root_calls: list[bool] = []
        mount_states: list[bool] = []

        async with test_usb_soak._memory_pressure_ctx(
            adb,
            balloon_mib=256,
            churn_mib=0,
            on_root=lambda: root_calls.append(True),
            on_mount_state=mount_states.append,
        ) as active:
            self.assertTrue(active)
            self.assertEqual(mount_states, [True])

        adb.root.assert_not_called()
        self.assertEqual(root_calls, [])
        self.assertEqual(mount_states, [True, False])

    async def test_memory_pressure_ctx_skips_when_balloon_zero(self) -> None:
        adb = mock.MagicMock()
        async with test_usb_soak._memory_pressure_ctx(
            adb, balloon_mib=0, churn_mib=64
        ) as active:
            self.assertFalse(active)
        adb.run.assert_not_called()
        adb.root.assert_not_called()

    async def test_cleanup_stress_artifacts_runs_mem_and_fs_commands(
        self,
    ) -> None:
        soak = _make_soak_test()
        soak._memory_stress_enabled = True
        soak._memory_carveout_mounted = True
        soak._fs_stress_enabled = True
        soak._fs_stress_dir = "/data/local/tmp/custom_fs"

        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd == ["shell", "id", "-u"]:
                return "2000\n"
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        await soak._cleanup_stress_artifacts()

        self.assertTrue(soak._did_adb_root)
        self.assertFalse(soak._memory_carveout_mounted)
        adb.root.assert_called_once_with(timeout=30.0, attempts=3)
        shell_cmds = [c[1] for c in cmds if c[0] == "shell"]
        mount_guard = (
            f"; ! mountpoint -q "
            f"{shlex.quote(test_usb_soak._MEM_CARVEOUT_DIR)} 2>/dev/null"
        )
        self.assertTrue(
            any(
                "rm -f" in s
                and "umount" in s
                and "rmdir" in s
                and s.endswith(mount_guard)
                for s in shell_cmds
            )
        )
        self.assertTrue(
            any("rm -rf /data/local/tmp/custom_fs" in s for s in shell_cmds)
        )

    async def test_cleanup_stress_artifacts_skips_mem_when_not_mounted(
        self,
    ) -> None:
        soak = _make_soak_test()
        soak._memory_stress_enabled = True
        soak._memory_carveout_mounted = False
        soak._fs_stress_enabled = False
        adb = mock.MagicMock()
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        await soak._cleanup_stress_artifacts()
        adb.run.assert_not_called()
        adb.root.assert_not_called()

    async def test_cleanup_stress_artifacts_runs_fs_when_mem_fails(
        self,
    ) -> None:
        soak = _make_soak_test()
        soak._memory_stress_enabled = True
        soak._memory_carveout_mounted = True
        soak._fs_stress_enabled = True
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd == ["shell", "id", "-u"]:
                raise RuntimeError("adb id failed")
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        await soak._cleanup_stress_artifacts()

        self.assertTrue(soak._memory_carveout_mounted)
        self.assertTrue(any("rm -rf" in c[1] for c in cmds if c[0] == "shell"))

    async def test_cleanup_stress_artifacts_keeps_mounted_flag_when_mem_cmd_fails(
        self,
    ) -> None:
        soak = _make_soak_test()
        soak._memory_stress_enabled = True
        soak._memory_carveout_mounted = True
        soak._fs_stress_enabled = True
        cmds: list[list[str]] = []

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            cmds.append(cmd)
            if cmd == ["shell", "id", "-u"]:
                return "0\n"
            if cmd[0] == "shell" and "umount" in cmd[1]:
                raise RuntimeError("mount busy")
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        await soak._cleanup_stress_artifacts()

        self.assertTrue(soak._memory_carveout_mounted)
        self.assertTrue(any("rm -rf" in c[1] for c in cmds if c[0] == "shell"))

    async def test_cleanup_stress_artifacts_best_effort(self) -> None:
        soak = _make_soak_test()
        adb = mock.MagicMock()
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))
        # No-op when flags are disabled.
        await soak._cleanup_stress_artifacts()
        adb.run.assert_not_called()

        # Swallows ADB errors when enabled so teardown never masks failures.
        soak._memory_stress_enabled = True
        soak._memory_carveout_mounted = True
        soak._fs_stress_enabled = True
        adb.run.side_effect = RuntimeError("device gone")
        await soak._cleanup_stress_artifacts()

    async def test_teardown_test_unroots_on_main_thread_and_resets(
        self,
    ) -> None:
        soak = _make_soak_test()
        self.enterContext(
            mock.patch.object(soak.dut, "wait_for_online", mock.AsyncMock())
        )
        adb = mock.MagicMock()
        unroot_threads: list[threading.Thread] = []
        adb.unroot.side_effect = lambda **_kw: unroot_threads.append(
            threading.current_thread()
        )
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        with mock.patch.object(
            usb_lib.UsbPowerHubBaseTest,
            "teardown_test",
            new=mock.AsyncMock(),
        ):
            # Skips unroot when _did_adb_root is False.
            soak._did_adb_root = False
            await soak.teardown_test()
            adb.unroot.assert_not_called()

            # Unroots on main thread and resets _did_adb_root when True.
            soak._did_adb_root = True
            await soak.teardown_test()
            adb.unroot.assert_called_once_with(timeout=30.0, attempts=1)
            self.assertEqual(unroot_threads, [threading.main_thread()])
            self.assertFalse(soak._did_adb_root)

            # Swallows unroot failure and still resets _did_adb_root.
            soak._did_adb_root = True
            adb.unroot.side_effect = RuntimeError("unroot failed")
            await soak.teardown_test()
            self.assertFalse(soak._did_adb_root)

    def _setup_soak_epoch_mocks(
        self, soak: test_usb_soak.UsbSoakTest, params: dict[str, Any]
    ) -> mock.AsyncMock:
        soak.user_params = {
            "num_epochs": 1,
            "epoch_duration_sec": 0.005,
            "reconnect_between_epochs": False,
            "verify_no_irq_storm": False,
            **params,
        }
        self.enterContext(
            mock.patch.object(
                soak.dut, "boot_id", mock.AsyncMock(return_value="boot-1")
            )
        )
        sample_kmem_mock = mock.AsyncMock(
            return_value={
                "free_bytes": 2048 * 1024 * 1024,
                "vmo_bytes": 100,
                "total_heap_bytes": 100,
            }
        )
        self.enterContext(
            mock.patch.object(soak, "_sample_kmem_stats", sample_kmem_mock)
        )
        self.enterContext(
            mock.patch.object(soak, "_exercise_cdc_network", mock.AsyncMock())
        )
        self.enterContext(
            mock.patch.object(
                soak,
                "_exercise_adb_transfer",
                mock.AsyncMock(return_value=262144),
            )
        )
        self.enterContext(
            mock.patch.object(soak, "_exercise_overnet_ffx", mock.AsyncMock())
        )
        return sample_kmem_mock

    async def test_soak_context_order_and_optional_task_indexing(self) -> None:
        soak = _make_soak_test()
        adb = mock.MagicMock()
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))
        self._setup_soak_epoch_mocks(
            soak,
            {
                "enable_cpu_stress": True,
                "cpu_load_threads": 2,
                "enable_memory_stress": True,
                "memory_balloon_mib": 256,
                "memory_churn_mib": 64,
                "enable_fs_stress": True,
                "fs_stress_file_size_kb": 4,
            },
        )
        events: list[str] = []

        @contextlib.asynccontextmanager
        async def _fake_mem_ctx(
            _adb: Any,
            *,
            balloon_mib: int,
            churn_mib: int,
            on_root: Callable[[], None] | None = None,
            on_mount_state: Callable[[bool], None] | None = None,
        ) -> AsyncIterator[bool]:
            events.append(f"mem_enter:{balloon_mib}:{churn_mib}")
            if on_root is not None:
                on_root()
            if on_mount_state is not None:
                on_mount_state(True)
            try:
                yield True
            finally:
                if on_mount_state is not None:
                    on_mount_state(False)
                events.append("mem_exit")

        @contextlib.asynccontextmanager
        async def _fake_cpu_run(*, threads: int) -> AsyncIterator[None]:
            events.append(f"cpu_enter:{threads}")
            try:
                yield
            finally:
                events.append("cpu_exit")

        self.enterContext(
            mock.patch.object(soak.dut.cpu_load, "run", _fake_cpu_run)
        )

        async def _slow_adb() -> int:
            await asyncio.sleep(0.01)
            return 262144

        self.enterContext(
            mock.patch.object(soak, "_exercise_adb_transfer", _slow_adb)
        )

        with (
            mock.patch.object(
                test_usb_soak, "_memory_pressure_ctx", side_effect=_fake_mem_ctx
            ),
            mock.patch.object(
                test_usb_soak,
                "_exercise_memory_churn",
                new=mock.AsyncMock(
                    side_effect=lambda *_a: events.append("churn")
                ),
            ),
            mock.patch.object(
                test_usb_soak,
                "_exercise_fs_stress",
                new=mock.AsyncMock(return_value=4096),
            ),
        ):
            await soak.test_usb_composite_soak()

        self.assertLess(
            events.index("mem_enter:256:64"), events.index("cpu_enter:2")
        )
        self.assertIn("churn", events)
        self.assertTrue(soak._did_adb_root)
        self.assertFalse(soak._memory_carveout_mounted)
        self.assertEqual(soak._epoch_history[0]["adb_bytes"], 262144)
        self.assertEqual(soak._epoch_history[0]["fs_bytes"], 4096)

    async def test_soak_cpu_load_unsupported_fails_fast(self) -> None:
        class _UnsupportedCpuDut(mock.MagicMock):
            @property
            def cpu_load(self) -> Any:
                raise errors.NotSupportedError("no cpu_load")

        soak = _make_soak_test()
        soak.dut = _UnsupportedCpuDut()
        sample_kmem_mock = self._setup_soak_epoch_mocks(
            soak, {"enable_cpu_stress": True, "cpu_load_threads": 2}
        )
        with self.assertRaisesRegex(
            signals.TestFailure, "CPU stress requested but unsupported"
        ):
            await soak.test_usb_composite_soak()

        sample_kmem_mock.assert_not_called()

    async def test_soak_drains_sibling_tasks_before_exit_stack_teardown(
        self,
    ) -> None:
        soak = _make_soak_test()
        adb = mock.MagicMock()
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))
        self._setup_soak_epoch_mocks(
            soak,
            {
                "enable_memory_stress": True,
                "memory_balloon_mib": 256,
                "memory_churn_mib": 0,
                "circuit_breaker_threshold": 1,
            },
        )
        events: list[str] = []

        @contextlib.asynccontextmanager
        async def _fake_mem_ctx(
            *_args: Any, **_kwargs: Any
        ) -> AsyncIterator[bool]:
            try:
                yield True
            finally:
                events.append("mem_exit")

        async def _failing_cdc() -> None:
            raise signals.TestFailure("cdc boom")

        async def _slow_adb() -> int:
            await asyncio.sleep(0.01)
            events.append("adb_done")
            return 0

        self.enterContext(
            mock.patch.object(soak, "_exercise_cdc_network", _failing_cdc)
        )
        self.enterContext(
            mock.patch.object(soak, "_exercise_adb_transfer", _slow_adb)
        )

        with mock.patch.object(
            test_usb_soak, "_memory_pressure_ctx", side_effect=_fake_mem_ctx
        ):
            with self.assertRaisesRegex(
                signals.TestAbortAll, "Circuit breaker tripped"
            ):
                await soak.test_usb_composite_soak()

        self.assertEqual(events, ["adb_done", "mem_exit"])

    async def test_soak_fatal_beats_test_failure_in_gather_without_bumping_failures(
        self,
    ) -> None:
        soak = _make_soak_test()
        self._setup_soak_epoch_mocks(
            soak,
            {
                "circuit_breaker_threshold": 2,
            },
        )

        async def _failing_cdc() -> None:
            raise signals.TestFailure("cdc boom")

        async def _fatal_adb() -> int:
            raise errors.FuchsiaDeviceError("device offline")

        self.enterContext(
            mock.patch.object(soak, "_exercise_cdc_network", _failing_cdc)
        )
        self.enterContext(
            mock.patch.object(soak, "_exercise_adb_transfer", _fatal_adb)
        )

        with self.assertRaisesRegex(
            signals.TestAbortAll, "Fatal unrecoverable error during epoch 1"
        ):
            await soak.test_usb_composite_soak()

        self.assertEqual(soak._consecutive_failures, 0)

    async def test_soak_teardown_failure_preserves_mounted_flag_for_cleanup(
        self,
    ) -> None:
        soak = _make_soak_test()
        self._setup_soak_epoch_mocks(
            soak,
            {
                "enable_memory_stress": True,
                "memory_balloon_mib": 256,
                "memory_churn_mib": 0,
            },
        )
        fail_teardown = True

        def _fake_adb_run(cmd: list[str], **_kwargs: object) -> str:
            if cmd == ["shell", "id", "-u"]:
                return "0\n"
            if fail_teardown and cmd[0] == "shell" and "rmdir" in cmd[1]:
                raise RuntimeError("mount still busy")
            return ""

        adb = mock.MagicMock()
        adb.run.side_effect = _fake_adb_run
        self.enterContext(mock.patch.object(soak.dut, "adb", adb))

        await soak.test_usb_composite_soak()
        self.assertTrue(soak._memory_carveout_mounted)

        fail_teardown = False
        await soak._cleanup_stress_artifacts()
        self.assertFalse(soak._memory_carveout_mounted)


if __name__ == "__main__":
    unittest.main()
