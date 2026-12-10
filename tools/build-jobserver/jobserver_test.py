#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for //tools/build-jobserver/jobserver.py."""

import contextlib
import fcntl
import io
import json
import os
import pathlib
import signal
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import zipapp
import zipimport
from typing import Any
from unittest import mock

_SCRIPT_DIR = os.path.dirname(os.path.abspath(__file__))
if _SCRIPT_DIR not in sys.path:
    sys.path.insert(0, _SCRIPT_DIR)

import jobserver

GIB = jobserver.GIB


def _wait_until(predicate: Any, timeout: float = 5.0) -> bool:
    """Polls `predicate()` until True or `timeout` seconds elapse."""
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.01)
    return bool(predicate())


class JobserverThresholdsTest(unittest.TestCase):
    """Tests workstation auto-scaling, /proc parsers, and config resolution."""

    def test_auto_scaling_workstation_sizes(self) -> None:
        small = jobserver.resolve_thresholds(
            16, 64 * GIB, jobserver.JobserverConfig()
        )
        self.assertEqual(small["base_tokens"], 15)
        self.assertEqual(small["max_tokens"], 160)
        self.assertEqual(small["min_tokens"], 2)
        self.assertEqual(small["mem_soft_bytes"], int(64 * GIB * 0.15))
        self.assertEqual(small["mem_hard_bytes"], int(64 * GIB * 0.05))

        large = jobserver.resolve_thresholds(
            96, 236 * GIB, jobserver.JobserverConfig()
        )
        self.assertEqual(large["base_tokens"], 95)
        self.assertEqual(large["max_tokens"], 960)
        self.assertEqual(large["min_tokens"], 6)
        self.assertEqual(large["mem_soft_bytes"], int(236 * GIB * 0.15))
        self.assertEqual(large["mem_hard_bytes"], int(236 * GIB * 0.05))

    def test_low_ram_caps_default_max_tokens(self) -> None:
        # 96 CPUs with only 32 GiB RAM: 32 GiB // 128 MiB = 256 tokens (< 960).
        low_ram = jobserver.resolve_thresholds(
            96, 32 * GIB, jobserver.JobserverConfig()
        )
        self.assertEqual(low_ram["base_tokens"], 95)
        self.assertEqual(low_ram["max_tokens"], 256)

        # Explicit max_jobs_mult bypasses the default RAM heuristic cap.
        explicit_mult = jobserver.resolve_thresholds(
            96, 32 * GIB, jobserver.JobserverConfig(max_jobs_mult=10.0)
        )
        self.assertEqual(explicit_mult["max_tokens"], 960)

    def test_mutually_exclusive_overrides_and_clamping(self) -> None:
        cfg = jobserver.JobserverConfig(
            jobs=50,
            max_jobs=500,
            min_jobs=4,
            mem_soft_gb=20.0,
            mem_hard_gb=8.0,
        )
        cli = jobserver.JobserverConfig(
            jobs_mult=2.0,
            max_jobs_mult=5.0,
            min_jobs_div=8,
            mem_soft_pct=25.0,
            mem_hard_pct=10.0,
            cpu_target_pct=120.0,
            cpu_high_pct=50.0,
        )
        res = jobserver.resolve_thresholds(32, 100 * GIB, cfg, cli)
        self.assertEqual(res["base_tokens"], 63)
        self.assertEqual(res["max_tokens"], 160)
        self.assertEqual(res["min_tokens"], 4)
        self.assertEqual(res["mem_soft_bytes"], 25 * GIB)
        self.assertEqual(res["mem_hard_bytes"], 10 * GIB)
        self.assertEqual(res["cpu_target_pct"], 98.0)
        self.assertEqual(res["cpu_high_pct"], 100.0)

    def test_malformed_config_values_fall_back_safely(self) -> None:
        bad_cfg = {
            "jobs": "not-an-int",
            "max_jobs_mult": "nan-val",
            "cpu_target_pct": "bad",
        }
        res = jobserver.resolve_thresholds(
            16,
            64 * GIB,
            jobserver.JobserverConfig.from_dict(bad_cfg),
        )
        self.assertEqual(res["base_tokens"], 15)
        self.assertEqual(res["max_tokens"], 160)
        self.assertEqual(res["cpu_target_pct"], 85.0)

    def test_max_jobs_mult_one_disables_dynamic_scaling(self) -> None:
        fixed = jobserver.resolve_thresholds(
            16, 64 * GIB, jobserver.JobserverConfig(max_jobs_mult=1.0)
        )
        self.assertEqual(fixed["base_tokens"], 15)
        self.assertEqual(fixed["max_tokens"], 15)

        fixed_large = jobserver.resolve_thresholds(
            96, 236 * GIB, jobserver.JobserverConfig(max_jobs_mult=1.0)
        )
        self.assertEqual(fixed_large["base_tokens"], 95)
        self.assertEqual(fixed_large["max_tokens"], 95)

    def test_compute_mem_ceiling_tokens(self) -> None:
        soft = 30 * GIB
        hard = 10 * GIB
        self.assertEqual(
            jobserver.compute_mem_ceiling_tokens(
                mem_avail=40 * GIB,
                base_tokens=100,
                min_tokens=10,
                mem_soft=soft,
                mem_hard=hard,
            ),
            100,
        )
        self.assertEqual(
            jobserver.compute_mem_ceiling_tokens(
                mem_avail=10 * GIB,
                base_tokens=100,
                min_tokens=10,
                mem_soft=soft,
                mem_hard=hard,
            ),
            10,
        )
        self.assertEqual(
            jobserver.compute_mem_ceiling_tokens(
                mem_avail=20 * GIB,
                base_tokens=100,
                min_tokens=10,
                mem_soft=soft,
                mem_hard=hard,
            ),
            55,
        )

    def test_format_makeflags(self) -> None:
        fifo = pathlib.Path("/tmp/test.fifo")
        self.assertEqual(
            jobserver.format_makeflags("", fifo),
            "--jobserver-auth=fifo:/tmp/test.fifo",
        )
        self.assertEqual(
            jobserver.format_makeflags(
                "-k --jobserver-auth=3,4 --jobserver-fds=3,4 -j8", fifo
            ),
            "-k -j8 --jobserver-auth=fifo:/tmp/test.fifo",
        )
        # Insert before `--` so GNU Make does not treat auth as a var override,
        # while keeping leading dashless short-option cluster first.
        self.assertEqual(
            jobserver.format_makeflags("k -- V=1", fifo),
            "k --jobserver-auth=fifo:/tmp/test.fifo -- V=1",
        )
        self.assertEqual(
            jobserver.format_makeflags(
                "rR --jobserver-auth=3,4 -- FOO=bar", fifo
            ),
            "rR --jobserver-auth=fifo:/tmp/test.fifo -- FOO=bar",
        )
        with self.assertRaises(ValueError):
            jobserver.format_makeflags("", pathlib.Path("/tmp/bad path.fifo"))

    def test_status_and_lock_path_naming(self) -> None:
        with_ext = pathlib.Path("/tmp/mock-runtime/build-jobserver.fifo")
        self.assertEqual(
            jobserver.default_status_path(with_ext),
            pathlib.Path("/tmp/mock-runtime/build-jobserver.status.json"),
        )
        self.assertEqual(
            jobserver.default_lock_path(with_ext),
            pathlib.Path("/tmp/mock-runtime/build-jobserver.lock"),
        )
        no_ext = pathlib.Path("/tmp/custom_jobserver")
        self.assertEqual(
            jobserver.default_status_path(no_ext),
            pathlib.Path("/tmp/custom_jobserver.status.json"),
        )
        self.assertEqual(
            jobserver.default_lock_path(no_ext),
            pathlib.Path("/tmp/custom_jobserver.lock"),
        )

    def test_default_runtime_and_config_dirs_hermetic(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            rt = root / "rt"
            rt.mkdir()
            cfg = root / "cfg"
            bins = root / "bins"
            fake_home = root / "home"
            with mock.patch.dict(
                os.environ,
                {
                    "XDG_RUNTIME_DIR": str(rt),
                    "XDG_CONFIG_HOME": str(cfg),
                    "XDG_BIN_HOME": str(bins),
                },
                clear=True,
            ):
                self.assertEqual(jobserver.default_runtime_dir(), rt)
                self.assertEqual(jobserver._xdg_config_home(fake_home), cfg)
                self.assertEqual(
                    jobserver.default_config_path(),
                    cfg / "build-jobserver" / "config.json",
                )
                self.assertEqual(jobserver.default_bin_dir(), bins)

            with mock.patch.dict(
                os.environ, {"HOME": str(fake_home)}, clear=True
            ):
                uid = os.getuid()
                self.assertEqual(
                    jobserver.default_runtime_dir(),
                    pathlib.Path(f"/tmp/build-jobserver-{uid}"),
                )
                self.assertEqual(
                    jobserver._xdg_config_home(fake_home),
                    fake_home / ".config",
                )
                self.assertEqual(
                    jobserver.default_config_path(),
                    fake_home / ".config" / "build-jobserver" / "config.json",
                )
                self.assertEqual(
                    jobserver.default_bin_dir(),
                    fake_home / ".local" / "bin",
                )

    def test_proc_parsers(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            proc_root = pathlib.Path(td)
            (proc_root / "meminfo").write_text(
                "MemTotal:       67108864 kB\n"
                "MemFree:         8388608 kB\n"
                "MemAvailable:   33554432 kB\n",
                encoding="utf-8",
            )
            (proc_root / "stat").write_text(
                "cpu  100 20 30 800 50 10 5 15 0 0\n"
                "cpu0 10 2 3 80 5 1 0 1 0 0\n",
                encoding="utf-8",
            )
            (proc_root / "loadavg").write_text(
                "4.25 3.50 2.75 7/1024 99999\n",
                encoding="utf-8",
            )

            mem_total, mem_avail = jobserver.read_meminfo(proc_root)
            self.assertEqual(mem_total, 64 * GIB)
            self.assertEqual(mem_avail, 32 * GIB)

            busy, total = jobserver.read_cpu_jiffies(proc_root)
            # busy = 100+20+30+10+5+15 = 180; idle_all = 800+50 = 850.
            self.assertEqual(busy, 180)
            self.assertEqual(total, 1030)

            l1, l5, l15, runnable = jobserver.read_loadavg_and_runnable(
                proc_root
            )
            self.assertEqual((l1, l5, l15, runnable), (4.25, 3.5, 2.75, 6))

            # Truncated /proc/stat line with only 7 numeric fields (8 tokens)
            # must return (0, 0) rather than raising IndexError.
            short_root = proc_root / "short"
            short_root.mkdir()
            (short_root / "stat").write_text(
                "cpu 1 2 3 4 5 6 7\n", encoding="utf-8"
            )
            self.assertEqual(jobserver.read_cpu_jiffies(short_root), (0, 0))

            # Missing files fall back cleanly to zeros.
            empty_root = proc_root / "missing"
            self.assertEqual(jobserver.read_meminfo(empty_root), (0, 0))
            self.assertEqual(jobserver.read_cpu_jiffies(empty_root), (0, 0))
            self.assertEqual(
                jobserver.read_loadavg_and_runnable(empty_root),
                (0.0, 0.0, 0.0, 0),
            )


class JobserverRegulationTest(unittest.TestCase):
    """Tests FIFO token regulation across RBE, CPU, and memory regimes."""

    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self._td.name)
        self.fifo = self.dir / "reg.fifo"
        os.mkfifo(self.fifo, 0o600)
        self.fd = os.open(self.fifo, os.O_RDWR | os.O_NONBLOCK)
        self.fifo_obj = jobserver.JobserverFifo(self.fifo)
        self.fifo_obj.fd = self.fd
        # Unlink via path before closing self.fd so shutil.rmtree's unlinkat()
        # never triggers fsatrace's blocking openat(O_RDONLY) on a writerless
        # FIFO during hermetic build-time test tracing.
        self.fifo.unlink(missing_ok=True)

    def tearDown(self) -> None:
        self.fifo.unlink(missing_ok=True)
        os.close(self.fd)
        self._td.cleanup()

    def test_elastic_rbe_minting_and_reclamation(self) -> None:
        base = 30
        max_tok = 120
        min_tok = 4
        soft = 16 * GIB
        hard = 6 * GIB

        issued = self.fifo_obj.write_tokens(base)
        self.assertEqual(issued, base)

        # Simulate an RBE build checking out 26 of 30 tokens (only 4 left in
        # FIFO < low_fifo_watermark=10) while CPU utilization is low (20%).
        checked_out = self.fifo_obj.read_tokens(26)
        self.assertEqual(checked_out, 26)
        self.assertEqual(self.fifo_obj.unread_bytes(), 4)

        issued = jobserver.regulate_tokens_step(
            fifo=self.fifo_obj,
            issued_tokens=issued,
            base_tokens=base,
            max_tokens=max_tok,
            min_tokens=min_tok,
            mem_avail=32 * GIB,
            mem_soft=soft,
            mem_hard=hard,
            cpu_util_pct=20.0,
            cpu_target_pct=85.0,
            cpu_high_pct=95.0,
            runnable=4,
            cpus=32,
        )
        self.assertGreater(issued, base)
        in_fifo = self.fifo_obj.unread_bytes()
        # Rate-limited minting never refills unclaimed tokens above
        # low_fifo_watermark (10) in a single step.
        self.assertLessEqual(in_fifo, 10)

        # Now simulate the client returning all 26 checked-out tokens at once.
        # Standing buffer exceeds base_tokens and must be immediately capped.
        self.fifo_obj.write_tokens(26)
        issued = jobserver.regulate_tokens_step(
            fifo=self.fifo_obj,
            issued_tokens=issued,
            base_tokens=base,
            max_tokens=max_tok,
            min_tokens=min_tok,
            mem_avail=32 * GIB,
            mem_soft=soft,
            mem_hard=hard,
            cpu_util_pct=20.0,
            cpu_target_pct=85.0,
            cpu_high_pct=95.0,
            runnable=4,
            cpus=32,
        )
        self.assertEqual(issued, base)
        self.assertEqual(self.fifo_obj.unread_bytes(), base)

    def test_cpu_overload_reclaims_elastic_tokens(self) -> None:
        base = 20
        max_tok = 100
        min_tok = 2
        soft = 16 * GIB
        hard = 6 * GIB

        # Start with 40 issued tokens (20 elastic), 30 checked out, 10 in FIFO.
        self.fifo_obj.write_tokens(10)
        issued = 40

        issued = jobserver.regulate_tokens_step(
            fifo=self.fifo_obj,
            issued_tokens=issued,
            base_tokens=base,
            max_tokens=max_tok,
            min_tokens=min_tok,
            mem_avail=32 * GIB,
            mem_soft=soft,
            mem_hard=hard,
            cpu_util_pct=98.0,
            cpu_target_pct=85.0,
            cpu_high_pct=95.0,
            runnable=30,
            cpus=20,
        )
        self.assertLess(issued, 40)
        self.assertGreaterEqual(issued, base)

    def test_memory_pressure_throttles_and_recovers(self) -> None:
        base = 20
        max_tok = 100
        min_tok = 2
        soft = 20 * GIB
        hard = 10 * GIB

        issued = self.fifo_obj.write_tokens(base)
        # Drop available memory to hard floor: tokens should drain to min_tok.
        issued = jobserver.regulate_tokens_step(
            fifo=self.fifo_obj,
            issued_tokens=issued,
            base_tokens=base,
            max_tokens=max_tok,
            min_tokens=min_tok,
            mem_avail=8 * GIB,
            mem_soft=soft,
            mem_hard=hard,
            cpu_util_pct=50.0,
            cpu_target_pct=85.0,
            cpu_high_pct=95.0,
            runnable=5,
            cpus=20,
        )
        self.assertEqual(issued, min_tok)
        self.assertEqual(self.fifo_obj.unread_bytes(), min_tok)

        # Recover memory above soft floor: tokens release back toward base.
        for _ in range(5):
            issued = jobserver.regulate_tokens_step(
                fifo=self.fifo_obj,
                issued_tokens=issued,
                base_tokens=base,
                max_tokens=max_tok,
                min_tokens=min_tok,
                mem_avail=30 * GIB,
                mem_soft=soft,
                mem_hard=hard,
                cpu_util_pct=90.0,
                cpu_target_pct=85.0,
                cpu_high_pct=95.0,
                runnable=20,
                cpus=20,
            )
        self.assertEqual(issued, base)
        self.assertEqual(self.fifo_obj.unread_bytes(), base)

    def test_surplus_fifo_tokens_and_max_tokens_reduction(self) -> None:
        base = 10
        # Put 18 tokens in FIFO while issued_tokens says 10 (e.g. returned from
        # a client across a daemon restart).
        self.fifo_obj.write_tokens(18)
        issued = jobserver.regulate_tokens_step(
            fifo=self.fifo_obj,
            issued_tokens=10,
            base_tokens=base,
            max_tokens=50,
            min_tokens=2,
            mem_avail=32 * GIB,
            mem_soft=16 * GIB,
            mem_hard=6 * GIB,
            cpu_util_pct=90.0,
            cpu_target_pct=85.0,
            cpu_high_pct=95.0,
            runnable=10,
            cpus=12,
        )
        self.assertEqual(issued, base)
        self.assertEqual(self.fifo_obj.unread_bytes(), base)


class JobserverCliAndDaemonTest(unittest.TestCase):
    """Tests CLI subcommands, file helpers, and daemon lifecycle."""

    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.dir = pathlib.Path(self._td.name)
        self.fifo = self.dir / "test.fifo"
        self.config = self.dir / "config.json"

        # Mock host /proc and CPU queries so tests are deterministic and do not
        # read outside the build root under GN's hermetic action_tracer.py.
        self._patches: list[Any] = [
            mock.patch.object(jobserver, "available_cpus", return_value=16),
            mock.patch.object(
                jobserver,
                "read_meminfo",
                return_value=(64 * GIB, 48 * GIB),
            ),
            mock.patch.object(
                jobserver, "read_cpu_jiffies", return_value=(100, 1000)
            ),
            mock.patch.object(
                jobserver,
                "read_loadavg_and_runnable",
                return_value=(1.0, 1.0, 1.0, 1),
            ),
            mock.patch.object(
                jobserver, "_scan_fifo_clients", return_value=([], True)
            ),
            mock.patch.object(jobserver, "_CFG_CHECK_INTERVAL_SEC", 0.02),
            mock.patch.object(jobserver, "_PROC_SCAN_INTERVAL_SEC", 0.02),
            mock.patch.object(jobserver, "_ACTIVE_SLEEP_SEC", 0.02),
            mock.patch.object(jobserver, "_IDLE_SLEEP_SEC", 0.02),
        ]
        for p in self._patches:
            p.start()

    def tearDown(self) -> None:
        for p in reversed(self._patches):
            p.stop()
        self.fifo.unlink(missing_ok=True)
        self._td.cleanup()

    def test_find_fifo_clients_synthetic_proc(self) -> None:
        target_file = self.dir / "target_fifo_node"
        target_file.write_text("x", encoding="utf-8")
        other_file = self.dir / "other_node"
        other_file.write_text("y", encoding="utf-8")

        proc_root = self.dir / "proc"
        # PID 101: holds target_file on fd 3.
        pid101 = proc_root / "101"
        (pid101 / "fd").mkdir(parents=True)
        (pid101 / "fd" / "3").symlink_to(target_file)
        (pid101 / "comm").write_text("ninja\n", encoding="utf-8")
        (pid101 / "cmdline").write_bytes(b"ninja\x00-C\x00out/default\x00")
        (pid101 / "cwd").symlink_to(self.dir)

        # PID 102: holds only other_file.
        pid102 = proc_root / "102"
        (pid102 / "fd").mkdir(parents=True)
        (pid102 / "fd" / "0").symlink_to(other_file)

        # PID 200: holds target_file but is excluded via exclude_pid=200.
        pid200 = proc_root / "200"
        (pid200 / "fd").mkdir(parents=True)
        (pid200 / "fd" / "4").symlink_to(target_file)

        # Stop the mock on _scan_fifo_clients temporarily to test real function.
        self._patches[4].stop()
        try:
            clients, complete = jobserver._scan_fifo_clients(
                target_file, exclude_pid=200, proc_root=proc_root
            )
        finally:
            self._patches[4].start()

        self.assertTrue(complete)
        self.assertEqual(len(clients), 1)
        self.assertEqual(clients[0]["pid"], 101)
        self.assertEqual(clients[0]["comm"], "ninja")
        self.assertEqual(clients[0]["cmdline"], "ninja -C out/default")
        self.assertEqual(clients[0]["cwd"], str(self.dir))

        # Write synthetic /proc/stat btime so starttime comparisons work.
        (proc_root / "stat").write_text("btime 1000\n", encoding="utf-8")

        # PID 103: non-dumpable process started BEFORE target_file's ctime
        # (e.g. gpg-agent / sd-pam) must NOT break client listing or mark
        # scan_complete=False.
        pid103 = proc_root / "103"
        (pid103 / "fd").mkdir(parents=True)
        (pid103 / "stat").write_text(
            "103 (gpg-agent) S " + " ".join(["0"] * 18) + " 100 0 0\n",
            encoding="utf-8",
        )
        os.chmod(pid103 / "fd", 0o000)
        self._patches[4].stop()
        try:
            clients2, complete2 = jobserver._scan_fifo_clients(
                target_file, exclude_pid=200, proc_root=proc_root
            )
            self.assertTrue(complete2)
            self.assertEqual(len(clients2), 1)

            # PID 104: live non-dumpable process started AFTER target_file's
            # ctime must still return readable clients while marking
            # scan_complete=False.
            pid104 = proc_root / "104"
            (pid104 / "fd").mkdir(parents=True)
            clk_tck = float(os.sysconf("SC_CLK_TCK"))
            future_ticks = int(
                (target_file.stat().st_ctime - 1000 + 60) * clk_tck
            )
            (pid104 / "stat").write_text(
                "104 (worker) S "
                + " ".join(["0"] * 18)
                + f" {future_ticks} 0 0\n",
                encoding="utf-8",
            )
            os.chmod(pid104 / "fd", 0o000)
            try:
                clients3, complete3 = jobserver._scan_fifo_clients(
                    target_file, exclude_pid=200, proc_root=proc_root
                )
                self.assertFalse(complete3)
                self.assertEqual(len(clients3), 1)

                # Explicit fixed `created_at` must remain fail-closed for a
                # live non-dumpable process started after `created_at`, even if
                # target_file's mutable st_ctime is newer than the process.
                earlier_ticks = int(
                    (target_file.stat().st_ctime - 1000 - 30) * clk_tck
                )
                (pid104 / "stat").write_text(
                    "104 (worker) S "
                    + " ".join(["0"] * 18)
                    + f" {earlier_ticks} 0 0\n",
                    encoding="utf-8",
                )
                clients3b, complete3b = jobserver._scan_fifo_clients(
                    target_file,
                    exclude_pid=200,
                    proc_root=proc_root,
                    created_at=target_file.stat().st_ctime - 60,
                )
                self.assertFalse(complete3b)
                self.assertEqual(len(clients3b), 1)

                # A zombie thread-group leader whose sibling threads are still
                # alive (num_threads > 1, field 20 / index 17 after comm ')')
                # may still share an open fd table, so fail closed.
                (pid104 / "stat").write_text(
                    "104 (worker) Z "
                    + " ".join(["0"] * 16)
                    + f" 2 0 {future_ticks} 0 0\n",
                    encoding="utf-8",
                )
                clients4a, complete4a = jobserver._scan_fifo_clients(
                    target_file,
                    exclude_pid=200,
                    proc_root=proc_root,
                    created_at=target_file.stat().st_ctime - 60,
                )
                self.assertFalse(complete4a)
                self.assertEqual(len(clients4a), 1)

                # Once PID 104 is a single-threaded zombie (State: Z,
                # num_threads == 1), exit_files() has closed all fds so EACCES
                # on /proc/<pid>/fd is ignorable.
                (pid104 / "stat").write_text(
                    "104 (worker) Z "
                    + " ".join(["0"] * 16)
                    + f" 1 0 {future_ticks} 0 0\n",
                    encoding="utf-8",
                )
                clients4, complete4 = jobserver._scan_fifo_clients(
                    target_file,
                    exclude_pid=200,
                    proc_root=proc_root,
                    created_at=target_file.stat().st_ctime - 60,
                )
                self.assertTrue(complete4)
                self.assertEqual(len(clients4), 1)
            finally:
                os.chmod(pid104 / "fd", 0o700)
        finally:
            os.chmod(pid103 / "fd", 0o700)
            self._patches[4].start()

    def test_scan_fifo_clients_ignores_live_unreaped_zombie(self) -> None:
        live_fifo = self.dir / "zombie_probe.fifo"
        os.mkfifo(live_fifo, 0o600)
        os.chmod(live_fifo, 0o600)
        # Spawn a short-lived child and leave it unreaped (State: Z) so its
        # /proc/<pid>/fd becomes non-dumpable (EACCES) AFTER live_fifo's ctime.
        zombie = subprocess.Popen(
            [sys.executable, "-c", "pass"],
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            stat_path = pathlib.Path(f"/proc/{zombie.pid}/stat")
            self.assertTrue(
                _wait_until(
                    lambda: stat_path.is_file()
                    and ") Z "
                    in stat_path.read_text(encoding="utf-8", errors="ignore"),
                    timeout=5.0,
                )
            )
            self._patches[4].stop()
            try:
                clients, complete = jobserver._scan_fifo_clients(live_fifo)
            finally:
                self._patches[4].start()
            self.assertSequenceEqual(clients, ())
            self.assertTrue(complete)
        finally:
            zombie.wait()
            live_fifo.unlink(missing_ok=True)

    def test_daemon_and_uninstall_refuse_regular_file_at_fifo_path(
        self,
    ) -> None:
        reg_file = self.dir / "not_a_fifo.txt"
        reg_file.write_text("keep me\n", encoding="utf-8")
        parser = jobserver.build_parser()
        daemon_args = parser.parse_args(
            ["daemon", "--fifo", str(reg_file), "--config", str(self.config)]
        )
        with contextlib.redirect_stderr(io.StringIO()) as err:
            rc = jobserver.cmd_daemon(daemon_args)
        self.assertEqual(rc, 1)
        self.assertIn("non-FIFO", err.getvalue())
        self.assertEqual(reg_file.read_text(encoding="utf-8"), "keep me\n")

        un_args = parser.parse_args(
            [
                "uninstall",
                "--fifo",
                str(reg_file),
                "--config",
                str(self.config),
                "--bin-dir",
                str(self.dir / "bin"),
            ]
        )
        with (
            mock.patch.dict(
                os.environ,
                {"HOME": str(self.dir / "home"), "XDG_CONFIG_HOME": ""},
            ),
            mock.patch.object(
                subprocess,
                "run",
                autospec=True,
                return_value=subprocess.CompletedProcess([], 0),
            ),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(jobserver.cmd_uninstall(un_args), 0)
        self.assertEqual(reg_file.read_text(encoding="utf-8"), "keep me\n")

    def test_load_config_file_warns_on_corrupt_or_non_dict(self) -> None:
        cfg_path = self.dir / "corrupt.json"
        cfg_path.write_text("{corrupt json", encoding="utf-8")
        err = io.StringIO()
        with contextlib.redirect_stderr(err):
            res = jobserver.load_config_file(cfg_path)
        self.assertEqual(res, jobserver.JobserverConfig())
        self.assertIn("Warning: failed to read", err.getvalue())

        cfg_path2 = self.dir / "non_dict.json"
        cfg_path2.write_text("[1, 2, 3]\n", encoding="utf-8")
        err2 = io.StringIO()
        with contextlib.redirect_stderr(err2):
            res2 = jobserver.load_config_file(cfg_path2)
        self.assertEqual(res2, jobserver.JobserverConfig())
        self.assertIn("must contain a JSON object", err2.getvalue())

    def test_cli_global_flags_before_and_after_subcommand(self) -> None:
        parser = jobserver.build_parser()
        before = parser.parse_args(
            [
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "status",
            ]
        )
        self.assertEqual(before.fifo, self.fifo)
        self.assertEqual(before.config, self.config)

        after = parser.parse_args(
            [
                "uninstall",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
            ]
        )
        self.assertEqual(after.fifo, self.fifo)
        self.assertEqual(after.config, self.config)

        override = parser.parse_args(
            [
                "--fifo",
                "/tmp/ignored.fifo",
                "status",
                "--fifo",
                str(self.fifo),
            ]
        )
        self.assertEqual(override.fifo, self.fifo)

    def test_get_live_daemon_pid_rejects_stale_and_permission_error(
        self,
    ) -> None:
        os.mkfifo(self.fifo, 0o600)
        status_path = jobserver.default_status_path(self.fifo)
        lock_path = jobserver.default_lock_path(self.fifo)

        # Non-dict JSON returns None cleanly.
        status_path.write_text("[1, 2, 3]\n", encoding="utf-8")
        self.assertIsNone(jobserver._get_live_daemon_pid(self.fifo))

        # Stale status.json with live PID but no flock returns None.
        status_path.write_text(
            json.dumps({"pid": os.getpid()}), encoding="utf-8"
        )
        self.assertIsNone(jobserver._get_live_daemon_pid(self.fifo))

        # PermissionError from os.kill (another user's PID) returns None.
        with mock.patch.object(os, "kill", side_effect=PermissionError):
            self.assertIsNone(jobserver._get_live_daemon_pid(self.fifo))

        # Holding flock without holding the FIFO fd returns None.
        lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            self.assertIsNone(jobserver._get_live_daemon_pid(self.fifo))

            # Holding both flock and the FIFO fd verifies the live daemon PID.
            fifo_fd = os.open(self.fifo, os.O_RDWR | os.O_NONBLOCK)
            try:
                self.assertEqual(
                    jobserver._get_live_daemon_pid(self.fifo), os.getpid()
                )
            finally:
                os.close(fifo_fd)
        finally:
            os.close(lock_fd)

    def test_cmd_config_persist_and_reset(self) -> None:
        parser = jobserver.build_parser()
        args = parser.parse_args(
            [
                "config",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--jobs",
                "32",
                "--max-jobs-mult",
                "8.0",
                "--json",
            ]
        )
        buf = io.StringIO()
        with contextlib.redirect_stdout(buf):
            rc = args.func(args)
        self.assertEqual(rc, 0)
        data = json.loads(buf.getvalue())
        self.assertEqual(data["saved_overrides"]["jobs"], 32)
        self.assertEqual(data["saved_overrides"]["max_jobs_mult"], 8.0)
        self.assertEqual(data["effective"]["base_tokens"], 32)

        # Setting --jobs-mult clears mutually exclusive --jobs.
        args2 = parser.parse_args(
            [
                "config",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--jobs-mult",
                "1.5",
                "--json",
            ]
        )
        buf2 = io.StringIO()
        with contextlib.redirect_stdout(buf2):
            args2.func(args2)
        data2 = json.loads(buf2.getvalue())
        self.assertNotIn("jobs", data2["saved_overrides"])
        self.assertEqual(data2["saved_overrides"]["jobs_mult"], 1.5)

        # Human-readable config output shows saved overrides.
        args_human = parser.parse_args(
            ["config", "--fifo", str(self.fifo), "--config", str(self.config)]
        )
        buf_human = io.StringIO()
        with contextlib.redirect_stdout(buf_human):
            self.assertEqual(args_human.func(args_human), 0)
        self.assertIn('"jobs_mult": 1.5', buf_human.getvalue())

        # Reset removes the config file and human output reports auto-scaled defaults.
        args3 = parser.parse_args(
            [
                "config",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--reset",
            ]
        )
        buf3 = io.StringIO()
        with contextlib.redirect_stdout(buf3):
            self.assertEqual(args3.func(args3), 0)
        self.assertFalse(self.config.exists())
        self.assertIn("(none - using auto-scaled defaults)", buf3.getvalue())

        # Non-finite float CLI arguments are rejected cleanly.
        with contextlib.redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                parser.parse_args(["config", "--jobs-mult", "inf"])
            with self.assertRaises(SystemExit):
                parser.parse_args(["config", "--mem-soft-gb", "nan"])

    def test_small_mem_soft_and_non_finite_thresholds(self) -> None:
        # Small mem_soft <= 1 GiB must still keep mem_hard < mem_soft so
        # memory throttling remains enabled.
        small = jobserver.resolve_thresholds(
            cpus=16,
            mem_total=64 * GIB,
            cfg=jobserver.JobserverConfig(mem_soft_gb=1.0),
        )
        self.assertEqual(small["mem_soft_bytes"], 1 * GIB)
        self.assertLess(small["mem_hard_bytes"], small["mem_soft_bytes"])
        self.assertEqual(small["mem_hard_bytes"], (1 * GIB) // 2)

        # Non-finite floats in config.json fall back safely without raising.
        bad = jobserver.resolve_thresholds(
            cpus=16,
            mem_total=64 * GIB,
            cfg=jobserver.JobserverConfig(
                jobs_mult=float("inf"),
                max_jobs_mult=float("nan"),
                mem_soft_gb=float("inf"),
                mem_hard_gb=float("-inf"),
                cpu_target_pct=float("nan"),
            ),
        )
        self.assertEqual(bad["base_tokens"], 15)
        self.assertGreaterEqual(bad["max_tokens"], 15)
        self.assertLess(bad["mem_hard_bytes"], bad["mem_soft_bytes"])

    def test_daemon_lifecycle_lock_reload_and_orphan_recovery(self) -> None:
        parser = jobserver.build_parser()
        daemon_args = parser.parse_args(
            [
                "daemon",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--max-jobs",
                "48",
            ]
        )
        handlers: dict[int, Any] = {}

        def fake_signal(sig: int, handler: Any) -> None:
            handlers[sig] = handler

        daemon_rc = -1

        def run_daemon() -> None:
            nonlocal daemon_rc
            with (
                contextlib.redirect_stdout(io.StringIO()),
                mock.patch.object(signal, "signal", fake_signal),
            ):
                daemon_rc = jobserver.cmd_daemon(daemon_args)

        t = threading.Thread(target=run_daemon, daemon=True)
        t.start()
        try:
            status_path = jobserver.default_status_path(self.fifo)
            self.assertTrue(
                _wait_until(lambda: self.fifo.exists() and status_path.exists())
            )

            # A second daemon on the same FIFO must fail immediately on lock.
            with (
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(io.StringIO()),
            ):
                dup_rc = jobserver.cmd_daemon(daemon_args)
            self.assertEqual(dup_rc, 1)

            # Status command reports active FIFO and 15 base tokens.
            st_args = parser.parse_args(
                [
                    "status",
                    "--fifo",
                    str(self.fifo),
                    "--config",
                    str(self.config),
                    "--json",
                ]
            )
            buf = io.StringIO()
            with contextlib.redirect_stdout(buf):
                rc = st_args.func(st_args)
            self.assertEqual(rc, 0)
            st_json = json.loads(buf.getvalue())
            self.assertTrue(st_json["fifo_active"])
            self.assertEqual(st_json["base_tokens"], 15)
            self.assertEqual(st_json["in_fifo_tokens"], 15)

            # 1. Test unconditional SIGHUP config reload even when mtime is
            #    unchanged.
            jobserver._atomic_write_text(
                self.config, json.dumps({"jobs": 20}) + "\n"
            )
            self.assertTrue(
                _wait_until(
                    lambda: json.loads(status_path.read_text(encoding="utf-8"))[
                        "base_tokens"
                    ]
                    == 20
                )
            )
            pinned_mtime = self.config.stat().st_mtime
            jobserver._atomic_write_text(
                self.config, json.dumps({"jobs": 12}) + "\n"
            )
            os.utime(self.config, (pinned_mtime, pinned_mtime))
            handlers[signal.SIGHUP](signal.SIGHUP, None)
            self.assertTrue(
                _wait_until(
                    lambda: json.loads(status_path.read_text(encoding="utf-8"))[
                        "base_tokens"
                    ]
                    == 12
                )
            )

            # 2. Test orphan / leaked-token recovery when no client holds the
            #    FIFO open (`find_fifo_clients` returns `[]`).
            client_fifo = jobserver.JobserverFifo(self.fifo)
            client_fifo.open(os.O_RDONLY | os.O_NONBLOCK)
            try:
                leaked = client_fifo.read_tokens(5)
                self.assertEqual(leaked, 5)
            finally:
                client_fifo.close()

            self.assertTrue(
                _wait_until(
                    lambda: json.loads(status_path.read_text(encoding="utf-8"))[
                        "recovered_tokens_total"
                    ]
                    >= 5
                )
            )
            recovered_st = json.loads(status_path.read_text(encoding="utf-8"))
            self.assertEqual(recovered_st["in_fifo_tokens"], 12)
        finally:
            if signal.SIGTERM in handlers:
                handlers[signal.SIGTERM](signal.SIGTERM, None)
            t.join(timeout=5.0)

        self.assertEqual(daemon_rc, 0)
        # On clean shutdown, FIFO and status file are unlinked, while lock file
        # is kept so concurrent daemons never lock distinct inodes.
        self.assertFalse(self.fifo.exists())
        self.assertFalse(jobserver.default_status_path(self.fifo).exists())
        self.assertTrue(jobserver.default_lock_path(self.fifo).exists())

    def test_ensure_daemon_running(self) -> None:
        script_path = pathlib.Path(jobserver.__file__).resolve()

        # When daemon is already ready, returns True without spawning.
        with mock.patch.object(
            jobserver, "_is_daemon_ready", return_value=True
        ):
            self.assertTrue(
                jobserver.ensure_daemon_running(
                    fifo_path=self.fifo,
                    script_path=script_path,
                    config_path=self.config,
                )
            )

        # When systemd unit matches this FIFO and is still activating, do NOT
        # spawn a competing detached Popen daemon.
        fake_svc_activating = mock.create_autospec(
            jobserver.SystemdUserService, instance=True
        )
        fake_svc_activating.matches_fifo.return_value = True
        fake_svc_activating.start.return_value = True
        fake_svc_activating.is_starting_or_active.return_value = True
        with (
            mock.patch.object(
                jobserver, "_is_daemon_ready", return_value=False
            ),
            mock.patch.object(subprocess, "Popen", autospec=True) as mock_popen,
            mock.patch.object(jobserver, "time", autospec=True),
        ):
            self.assertFalse(
                jobserver.ensure_daemon_running(
                    fifo_path=self.fifo,
                    script_path=script_path,
                    config_path=self.config,
                    systemd=fake_svc_activating,
                )
            )
            mock_popen.assert_not_called()

        # When systemd unit serves a DIFFERENT FIFO, bypass systemd and spawn
        # a detached daemon for the custom FIFO directly.
        fake_svc_other = mock.create_autospec(
            jobserver.SystemdUserService, instance=True
        )
        fake_svc_other.matches_fifo.return_value = False
        ready_custom = iter([False, True])
        with (
            mock.patch.object(
                jobserver,
                "_is_daemon_ready",
                side_effect=lambda _p: next(ready_custom),
            ),
            mock.patch.object(subprocess, "Popen", autospec=True) as mock_popen,
            mock.patch.object(jobserver, "time", autospec=True),
        ):
            self.assertTrue(
                jobserver.ensure_daemon_running(
                    fifo_path=self.fifo,
                    script_path=script_path,
                    config_path=self.config,
                    systemd=fake_svc_other,
                )
            )
            fake_svc_other.start.assert_not_called()
            mock_popen.assert_called_once()

        # When systemctl start fails, falls back to Popen.
        fake_svc_failed = mock.create_autospec(
            jobserver.SystemdUserService, instance=True
        )
        fake_svc_failed.matches_fifo.return_value = True
        fake_svc_failed.start.return_value = False
        ready_states = iter([False, False, True])
        with (
            mock.patch.object(
                jobserver,
                "_is_daemon_ready",
                side_effect=lambda _p: next(ready_states),
            ),
            mock.patch.object(subprocess, "Popen", autospec=True) as mock_popen,
            mock.patch.object(jobserver, "time", autospec=True),
        ):
            self.assertTrue(
                jobserver.ensure_daemon_running(
                    fifo_path=self.fifo,
                    script_path=script_path,
                    config_path=self.config,
                    systemd=fake_svc_failed,
                )
            )
            mock_popen.assert_called_once()

        # When detached Popen raises OSError, returns False cleanly.
        with (
            mock.patch.object(
                jobserver, "_is_daemon_ready", return_value=False
            ),
            mock.patch.object(
                subprocess, "Popen", autospec=True, side_effect=OSError("boom")
            ),
        ):
            self.assertFalse(
                jobserver.ensure_daemon_running(
                    fifo_path=self.fifo,
                    script_path=script_path,
                    config_path=self.config,
                    systemd=fake_svc_other,
                )
            )

    def test_cmd_env_returns_nonzero_when_daemon_fails(self) -> None:
        parser = jobserver.build_parser()
        env_args = parser.parse_args(
            ["env", "--fifo", str(self.fifo), "--config", str(self.config)]
        )
        out = io.StringIO()
        err = io.StringIO()
        with (
            mock.patch.object(
                jobserver, "ensure_daemon_running", return_value=False
            ),
            contextlib.redirect_stdout(out),
            contextlib.redirect_stderr(err),
        ):
            rc = jobserver.cmd_env(env_args)
        self.assertEqual(rc, 1)
        self.assertEqual(out.getvalue(), "")
        self.assertIn("Failed to start jobserver daemon", err.getvalue())

    def test_cmd_exec_behavior_and_error_handling(self) -> None:
        parser = jobserver.build_parser()

        # Empty command after `--` exits 2 cleanly.
        empty_args = parser.parse_args(
            [
                "exec",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--",
            ]
        )
        with contextlib.redirect_stderr(io.StringIO()) as err:
            self.assertEqual(jobserver.cmd_exec(empty_args), 2)
        self.assertIn("exec requires a command", err.getvalue())

        # Strips leading `--`, sets MAKEFLAGS, and execs command.
        ok_args = parser.parse_args(
            [
                "exec",
                "--fifo",
                str(self.fifo),
                "--config",
                str(self.config),
                "--",
                "echo",
                "hi",
            ]
        )
        with (
            mock.patch.dict(os.environ, {"MAKEFLAGS": "-k"}, clear=False),
            mock.patch.object(
                jobserver, "ensure_daemon_running", return_value=True
            ),
            mock.patch.object(
                os, "execvp", autospec=True, side_effect=OSError("no such file")
            ) as mock_exec,
            contextlib.redirect_stderr(io.StringIO()) as err_exec,
        ):
            rc = jobserver.cmd_exec(ok_args)
            self.assertEqual(
                os.environ["MAKEFLAGS"],
                f"-k --jobserver-auth=fifo:{self.fifo.resolve()}",
            )
        self.assertEqual(rc, 127)
        mock_exec.assert_called_once_with("echo", ["echo", "hi"])
        self.assertIn("Failed to exec echo", err_exec.getvalue())

        # Daemon failure emits warning and still attempts exec.
        with (
            mock.patch.object(
                jobserver, "ensure_daemon_running", return_value=False
            ),
            mock.patch.object(
                os, "execvp", autospec=True, side_effect=OSError("missing")
            ),
            contextlib.redirect_stderr(io.StringIO()) as err_warn,
        ):
            self.assertEqual(jobserver.cmd_exec(ok_args), 127)
        self.assertIn("running command without jobserver", err_warn.getvalue())

    def test_quoting_helpers(self) -> None:
        self.assertEqual(
            jobserver._quote_systemd_exec_arg("/usr/bin/python3"),
            "/usr/bin/python3",
        )
        self.assertEqual(
            jobserver._quote_systemd_exec_arg('/tmp/a b/%u/$HOME/"x"'),
            '"/tmp/a b/%%u/$$HOME/\\"x\\""',
        )
        self.assertEqual(
            jobserver._quote_env_d_value('/tmp/a "b" \\ c'),
            '"/tmp/a \\"b\\" \\\\ c"',
        )
        with self.assertRaises(ValueError):
            jobserver._quote_systemd_exec_arg("/tmp/bad\npath")
        with self.assertRaises(ValueError):
            jobserver._quote_env_d_value("/tmp/bad\npath")
        with self.assertRaises(ValueError):
            jobserver._quote_env_d_value("/tmp/bad$HOME/fifo")
        with self.assertRaises(ValueError):
            jobserver._quote_env_d_value("/tmp/bad`id`/fifo")

    def test_install_and_uninstall_redirected_home(self) -> None:
        fake_home = self.dir / "home"
        fake_bin = self.dir / "custom_bin"
        fake_fifo = self.dir / "runtime" / "build-jobserver.fifo"
        fake_cfg = fake_home / ".config" / "build-jobserver" / "config.json"

        os.makedirs(fake_fifo.parent, exist_ok=True)
        os.mkfifo(fake_fifo, 0o600)
        status_path = jobserver.default_status_path(fake_fifo)
        status_path.write_text(
            json.dumps({"pid": os.getpid(), "base_tokens": 15}),
            encoding="utf-8",
        )
        lock_path = jobserver.default_lock_path(fake_fifo)
        lock_fd = os.open(lock_path, os.O_CREAT | os.O_RDWR, 0o600)
        fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
        fifo_fd = os.open(fake_fifo, os.O_RDWR | os.O_NONBLOCK)

        parser = jobserver.build_parser()
        try:
            # 0. Refuse to overwrite unmanaged existing ninja binary.
            fake_bin.mkdir(parents=True, exist_ok=True)
            unmanaged_ninja = fake_bin / "ninja"
            unmanaged_ninja.write_text(
                "#!/bin/sh\necho real\n", encoding="utf-8"
            )
            refuse_args = parser.parse_args(
                [
                    "install",
                    "--fifo",
                    str(fake_fifo),
                    "--config",
                    str(fake_cfg),
                    "--bin-dir",
                    str(fake_bin),
                    "--install-ninja-shim",
                ]
            )
            with (
                mock.patch.dict(os.environ, {"HOME": str(fake_home)}),
                contextlib.redirect_stderr(io.StringIO()) as refuse_err,
            ):
                self.assertEqual(jobserver.cmd_install(refuse_args), 1)
            self.assertIn(
                "refusing to overwrite unmanaged", refuse_err.getvalue()
            )
            self.assertEqual(
                unmanaged_ninja.read_text(encoding="utf-8"),
                "#!/bin/sh\necho real\n",
            )
            unmanaged_ninja.unlink()

            # 1. --export-makeflags fails cleanly if GNU Make is < 4.4.
            bad_install_args = parser.parse_args(
                [
                    "install",
                    "--fifo",
                    str(fake_fifo),
                    "--config",
                    str(fake_cfg),
                    "--bin-dir",
                    str(fake_bin),
                    "--export-makeflags",
                ]
            )
            with (
                mock.patch.dict(os.environ, {"HOME": str(fake_home)}),
                mock.patch.object(
                    jobserver,
                    "_check_gnu_make_fifo_support",
                    return_value=(False, "GNU Make 4.3 (< 4.4)"),
                ),
                contextlib.redirect_stderr(io.StringIO()) as err_buf,
            ):
                rc = jobserver.cmd_install(bad_install_args)
            self.assertEqual(rc, 1)
            self.assertIn("GNU Make 4.4+", err_buf.getvalue())

            # 2. Install with --export-makeflags and --install-ninja-shim when
            #    GNU Make 4.4+ is present; caller MAKEFLAGS must NOT leak into
            #    90-build-jobserver.conf.
            install_args = parser.parse_args(
                [
                    "install",
                    "--fifo",
                    str(fake_fifo),
                    "--config",
                    str(fake_cfg),
                    "--bin-dir",
                    str(fake_bin),
                    "--export-makeflags",
                    "--install-ninja-shim",
                    "--jobs",
                    "15",
                ]
            )
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "HOME": str(fake_home),
                        "XDG_CONFIG_HOME": "",
                        "PATH": "/usr/bin:/bin",
                        "MAKEFLAGS": "-j4 -k V=1",
                    },
                ),
                mock.patch.object(
                    jobserver,
                    "_check_gnu_make_fifo_support",
                    return_value=(True, "GNU Make 4.4"),
                ),
                mock.patch.object(
                    subprocess,
                    "run",
                    autospec=True,
                    return_value=subprocess.CompletedProcess([], 0),
                ),
                contextlib.redirect_stdout(io.StringIO()) as out_buf,
            ):
                rc = jobserver.cmd_install(install_args)

            self.assertEqual(rc, 0)
            self.assertIn("PATH hint:", out_buf.getvalue())
            self.assertTrue((fake_cfg.parent / "jobserver.py").is_file())
            self.assertTrue((fake_bin / "build-jobserver").is_file())
            self.assertTrue((fake_bin / "ninja").is_file())
            cli_text = (fake_bin / "build-jobserver").read_text(
                encoding="utf-8"
            )
            self.assertIn("BUILD_JOBSERVER_CONFIG=", cli_text)
            ninja_text = (fake_bin / "ninja").read_text(encoding="utf-8")
            self.assertIn('--fifo "$FIFO" --config "$CFG"', ninja_text)
            self.assertSequenceEqual(
                sorted(p.name for p in (fake_home / ".config").iterdir()),
                ("build-jobserver", "environment.d", "systemd"),
            )
            unit_file = (
                fake_home
                / ".config"
                / "systemd"
                / "user"
                / jobserver.SERVICE_NAME
            )
            self.assertTrue(unit_file.is_file())
            self.assertNotIn(
                "After=default.target", unit_file.read_text(encoding="utf-8")
            )
            env_d = (
                fake_home
                / ".config"
                / "environment.d"
                / "90-build-jobserver.conf"
            )
            env_d_text = env_d.read_text(encoding="utf-8")
            self.assertIn(
                f'MAKEFLAGS="--jobserver-auth=fifo:{fake_fifo.resolve()}"',
                env_d_text,
            )
            self.assertNotIn("-j4", env_d_text)

            # 2b. Verify generated ninja shim works via a symlink without
            #     recursing or reordering PATH.
            real_bin = self.dir / "real_bin"
            real_bin.mkdir()
            (real_bin / "ninja").write_text(
                '#!/bin/sh\nprintf "PATH=%s\\nMAKEFLAGS=%s\\nARGS=%s\\n" '
                '"$PATH" "$MAKEFLAGS" "$*"\n',
                encoding="utf-8",
            )
            (real_bin / "ninja").chmod(0o755)
            symlink_bin = self.dir / "symlink_bin"
            symlink_bin.mkdir()
            (symlink_bin / "ninja").symlink_to(fake_bin / "ninja")
            test_path = f"{symlink_bin}:{fake_bin}:{real_bin}:/usr/bin:/bin"
            shim_res = subprocess.run(
                [str(symlink_bin / "ninja"), "-C", "out/test"],
                env={
                    "PATH": test_path,
                    "HOME": str(fake_home),
                },
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=True,
            )
            self.assertIn(f"PATH={test_path}\n", shim_res.stdout)
            self.assertIn(
                f"--jobserver-auth=fifo:{fake_fifo.resolve()}", shim_res.stdout
            )
            self.assertIn("ARGS=-C out/test\n", shim_res.stdout)

            # 3. Uninstall removes unit, env.d, and wrappers cleanly.
            uninstall_args = parser.parse_args(
                [
                    "uninstall",
                    "--fifo",
                    str(fake_fifo),
                    "--config",
                    str(fake_cfg),
                    "--bin-dir",
                    str(fake_bin),
                ]
            )
            with (
                mock.patch.dict(
                    os.environ, {"HOME": str(fake_home), "XDG_CONFIG_HOME": ""}
                ),
                mock.patch.object(
                    subprocess,
                    "run",
                    autospec=True,
                    return_value=subprocess.CompletedProcess([], 0),
                ),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                un_rc = jobserver.cmd_uninstall(uninstall_args)

            self.assertEqual(un_rc, 0)
            self.assertFalse(unit_file.exists())
            self.assertFalse(env_d.exists())
            self.assertFalse((fake_bin / "build-jobserver").exists())
            self.assertFalse((fake_bin / "ninja").exists())
            self.assertFalse(fake_fifo.exists())

            # 4. Install and uninstall also honor explicit XDG_CONFIG_HOME.
            os.close(fifo_fd)
            fifo_fd = -1
            custom_xdg = self.dir / "custom_xdg_cfg"
            xdg_cfg_file = custom_xdg / "build-jobserver" / "config.json"
            os.mkfifo(fake_fifo, 0o600)
            fifo_fd = os.open(fake_fifo, os.O_RDWR | os.O_NONBLOCK)
            status_path.write_text(
                json.dumps({"pid": os.getpid(), "base_tokens": 15}),
                encoding="utf-8",
            )
            xdg_install_args = parser.parse_args(
                [
                    "install",
                    "--fifo",
                    str(fake_fifo),
                    "--config",
                    str(xdg_cfg_file),
                    "--bin-dir",
                    str(fake_bin),
                ]
            )
            with (
                mock.patch.dict(
                    os.environ,
                    {
                        "HOME": str(fake_home),
                        "XDG_CONFIG_HOME": str(custom_xdg),
                        "PATH": str(fake_bin),
                    },
                ),
                mock.patch.object(
                    subprocess,
                    "run",
                    autospec=True,
                    return_value=subprocess.CompletedProcess([], 0),
                ),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(jobserver.cmd_install(xdg_install_args), 0)
                self.assertTrue(
                    (
                        custom_xdg / "systemd" / "user" / jobserver.SERVICE_NAME
                    ).is_file()
                )
                self.assertTrue(
                    (
                        custom_xdg / "environment.d" / "90-build-jobserver.conf"
                    ).is_file()
                )
                xdg_uninstall_args = parser.parse_args(
                    [
                        "uninstall",
                        "--fifo",
                        str(fake_fifo),
                        "--config",
                        str(xdg_cfg_file),
                        "--bin-dir",
                        str(fake_bin),
                    ]
                )
                self.assertEqual(jobserver.cmd_uninstall(xdg_uninstall_args), 0)
                self.assertFalse(
                    (
                        custom_xdg / "systemd" / "user" / jobserver.SERVICE_NAME
                    ).exists()
                )
        finally:
            if fifo_fd >= 0:
                os.close(fifo_fd)
            os.close(lock_fd)

    def test_env_and_exec_reject_whitespace_fifo_upfront(self) -> None:
        bad_fifo = self.dir / "has space" / "jobserver.fifo"
        parser = jobserver.build_parser()
        with mock.patch.object(
            jobserver, "ensure_daemon_running", autospec=True
        ) as ensure_mock:
            env_args = parser.parse_args(
                ["env", "--fifo", str(bad_fifo), "--config", str(self.config)]
            )
            with contextlib.redirect_stderr(io.StringIO()) as err1:
                self.assertEqual(jobserver.cmd_env(env_args), 1)
            self.assertIn("whitespace", err1.getvalue())

            exec_args = parser.parse_args(
                [
                    "exec",
                    "--fifo",
                    str(bad_fifo),
                    "--config",
                    str(self.config),
                    "--",
                    "true",
                ]
            )
            with contextlib.redirect_stderr(io.StringIO()) as err2:
                self.assertEqual(jobserver.cmd_exec(exec_args), 1)
            self.assertIn("whitespace", err2.getvalue())
            ensure_mock.assert_not_called()

    def test_uninstall_and_install_stop_detached_daemon(self) -> None:
        fake_home = self.dir / "home_detach"
        fake_bin = self.dir / "bin_detach"
        fake_fifo = self.dir / "detach.fifo"
        fake_cfg = fake_home / ".config" / "build-jobserver" / "config.json"
        parser = jobserver.build_parser()

        # Verify cmd_uninstall sends SIGTERM to a separate detached daemon PID
        # and waits until readiness clears.
        un_args = parser.parse_args(
            [
                "uninstall",
                "--fifo",
                str(fake_fifo),
                "--config",
                str(fake_cfg),
                "--bin-dir",
                str(fake_bin),
            ]
        )
        fake_svc = mock.create_autospec(
            jobserver.SystemdUserService, instance=True, spec_set=True
        )
        with (
            mock.patch.dict(os.environ, {"HOME": str(fake_home)}),
            mock.patch.object(
                jobserver,
                "SystemdUserService",
                autospec=True,
                return_value=fake_svc,
            ),
            mock.patch.object(
                jobserver,
                "_get_live_daemon_pid",
                autospec=True,
                return_value=999999,
            ),
            mock.patch.object(
                jobserver,
                "_is_daemon_ready",
                autospec=True,
                side_effect=[True, False],
            ) as ready_mock,
            mock.patch("jobserver.os.kill", autospec=True) as kill_mock,
            mock.patch("jobserver.time.sleep", autospec=True),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(jobserver.cmd_uninstall(un_args), 0)
        kill_mock.assert_called_once_with(999999, signal.SIGTERM)
        self.assertEqual(ready_mock.call_count, 2)

        # Verify cmd_install also stops a detached daemon before starting an
        # inactive systemd unit.
        fake_svc2 = mock.create_autospec(
            jobserver.SystemdUserService, instance=True, spec_set=True
        )
        fake_svc2.is_active.return_value = False
        in_args = parser.parse_args(
            [
                "install",
                "--fifo",
                str(fake_fifo),
                "--config",
                str(fake_cfg),
                "--bin-dir",
                str(fake_bin),
            ]
        )
        with (
            mock.patch.dict(os.environ, {"HOME": str(fake_home)}),
            mock.patch.object(
                jobserver,
                "SystemdUserService",
                autospec=True,
                return_value=fake_svc2,
            ),
            mock.patch.object(
                jobserver,
                "_get_live_daemon_pid",
                autospec=True,
                return_value=888888,
            ),
            mock.patch.object(
                jobserver,
                "_is_daemon_ready",
                autospec=True,
                side_effect=[False, True],
            ),
            mock.patch("jobserver.os.kill", autospec=True) as kill_mock2,
            mock.patch.object(
                jobserver, "cmd_status", autospec=True, return_value=0
            ),
            contextlib.redirect_stdout(io.StringIO()),
        ):
            self.assertEqual(jobserver.cmd_install(in_args), 0)
        kill_mock2.assert_called_once_with(888888, signal.SIGTERM)
        fake_svc2.enable.assert_called_once_with(now=True, check=True)

    def test_zipapp_entry_and_source_extraction(self) -> None:
        app_src = self.dir / "zipapp_src"
        app_src.mkdir()
        orig_text = jobserver._read_own_source_text()
        (app_src / "jobserver.py").write_text(orig_text, encoding="utf-8")
        (app_src / "__main__.py").write_text(
            "import sys, jobserver\nsys.exit(jobserver.main())\n",
            encoding="utf-8",
        )
        pyz_path = self.dir / "build-jobserver.pyz"
        zipapp.create_archive(app_src, target=pyz_path)

        # Verify both direct and symlinked .pyz archive paths work cleanly.
        pyz_link = self.dir / "build-jobserver-link.pyz"
        pyz_link.symlink_to(pyz_path)

        for archive_path in (pyz_path, pyz_link):
            importer = zipimport.zipimporter(str(archive_path))
            fake_file = str(archive_path / "jobserver.py")
            with mock.patch.dict(
                jobserver.__dict__,
                {"__loader__": importer, "__file__": fake_file},
            ):
                self.assertEqual(
                    jobserver._self_entry_path(), pyz_path.resolve()
                )
                self.assertEqual(jobserver._read_own_source_text(), orig_text)


if __name__ == "__main__":
    unittest.main()
