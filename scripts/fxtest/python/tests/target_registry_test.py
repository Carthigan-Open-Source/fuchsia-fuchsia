# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import gc
import json
import os
import pathlib
import stat
import sys
import tempfile
import textwrap
import unittest
import warnings
from collections.abc import Awaitable, Callable, Sequence
from typing import Any
from unittest import mock

import async_utils.command as command
import environment
import event
import execution
import target_registry
from parameterized import parameterized


def _make_exec_env(
    out_dir: str,
    *,
    fuchsia_dir: str = "/fuchsia",
    usb_socket_path: str | None = None,
) -> environment.ExecutionEnvironment:
    return environment.ExecutionEnvironment(
        fuchsia_dir=fuchsia_dir,
        out_dir=out_dir,
        test_json_file=os.path.join(out_dir, "tests.json"),
        disabled_ctf_tests_file=os.path.join(
            fuchsia_dir, "sdk/ctf/disabled_tests.json"
        ),
        usb_socket_path=usb_socket_path,
    )


def _cmd_out(
    stdout: str = "",
    stderr: str = "",
    return_code: int = 0,
    *,
    was_timeout: bool = False,
) -> command.CommandOutput:
    return command.CommandOutput(
        stdout, stderr, return_code, 0.1, None, was_timeout=was_timeout
    )


def _flatten_json(obj: dict[str, Any], prefix: str = "") -> dict[str, str]:
    flat: dict[str, str] = {}
    for k, v in obj.items():
        key = f"{prefix}.{k}" if prefix else k
        if isinstance(v, dict):
            flat.update(_flatten_json(v, key))
        else:
            flat[key] = str(v)
    return flat


def _extract_config_pairs(argv: Sequence[str]) -> dict[str, str]:
    configs: dict[str, str] = {}
    for i in range(len(argv) - 1):
        if argv[i] != "-c":
            continue
        val = argv[i + 1]
        if val.startswith("{"):
            configs.update(_flatten_json(json.loads(val)))
        else:
            k, _, v = val.partition("=")
            configs[k] = v
    return configs


def _subcommand_tail(argv: Sequence[str], marker: str) -> list[str]:
    return list(argv[argv.index(marker) + 1 :])


async def _collect_events(recorder: event.EventRecorder) -> list[event.Event]:
    recorder.end()
    return [e async for e in recorder.iter()]


class _FakeFfxRunner:
    """Configurable mock for `execution.run_command` across ffx registry calls."""

    def __init__(
        self,
        *,
        set_entries: Sequence[dict[str, Any]] | None = None,
        set_output: command.CommandOutput | None = None,
        set_returns_none: bool = False,
        watch_handler: Callable[..., Awaitable[command.CommandOutput | None]]
        | None = None,
    ) -> None:
        self.set_entries = (
            list(set_entries)
            if set_entries is not None
            else [
                {
                    "nodename": "fuchsia-emulator",
                    "id": "EMU-1",
                    "address": "127.0.0.1:8022",
                }
            ]
        )
        self.set_output = set_output
        self.set_returns_none = set_returns_none
        self.watch_handler = watch_handler
        self.seen_cmds: list[tuple[str, ...]] = []
        self.seen_kwargs: list[dict[str, Any]] = []
        self.created_reg_dirs: list[str] = []
        self.watch_started = asyncio.Event()
        self.watch_stopped = asyncio.Event()

    def cmd(self, *tokens: str) -> tuple[str, ...]:
        return next(c for c in self.seen_cmds if all(t in c for t in tokens))

    async def run(
        self, *cmd_args: str, **kwargs: Any
    ) -> command.CommandOutput | None:
        self.seen_cmds.append(cmd_args)
        self.seen_kwargs.append(kwargs)

        if "registry" in cmd_args and "set" in cmd_args:
            reg_path = _extract_config_pairs(cmd_args)[
                "target.registered_targets"
            ]
            self.created_reg_dirs.append(os.path.dirname(reg_path))
            if self.set_returns_none:
                return None
            if self.set_output is not None:
                return self.set_output
            payload = (
                json.dumps({"path": reg_path, "targets": self.set_entries})
                + "\n"
            )
            return _cmd_out(stdout=payload)
        if "registry" in cmd_args and "watch" in cmd_args:
            reg_path = _extract_config_pairs(cmd_args)[
                "target.registered_targets"
            ]
            if self.watch_handler is not None:
                return await self.watch_handler(cmd_args, reg_path, **kwargs)
            tail = _subcommand_tail(cmd_args, "watch")
            queries = tail[1:] if tail and tail[0] == "--" else tail
            watching_line = (
                json.dumps({"watching": {"path": reg_path, "queries": queries}})
                + "\n"
            )
            kwargs["on_event"](command.StdoutEvent(watching_line.encode()))
            self.watch_started.set()
            await kwargs["abort_signal"].wait()
            self.watch_stopped.set()
            kwargs["on_event"](command.TerminationEvent(-15, 0.1))
            return _cmd_out(stdout=watching_line, return_code=-15)
        raise AssertionError(f"Unexpected command: {cmd_args}")


class TestTargetRegistryHelpers(unittest.TestCase):
    """Unit tests for ffx config formatting and `registry set` JSON parsing."""

    def test_ffx_config_args_and_json_escaping(self) -> None:
        args_list = target_registry._ffx_config_args(
            {
                "target.registered_targets": "/tmp/dir,with=special/targets.json",
                "connectivity.usb_socket_path": "/run/ffx_usb.sock",
                "emu.instance_dir": "/tmp/emu",
                "gce.instance_dir": None,
            }
        )
        self.assertEqual(
            _extract_config_pairs(args_list),
            {
                "target.registered_targets": "/tmp/dir,with=special/targets.json",
                "connectivity.usb_socket_path": "/run/ffx_usb.sock",
                "emu.instance_dir": "/tmp/emu",
            },
        )
        self.assertIn(
            '{"target":{"registered_targets":"/tmp/dir,with=special/targets.json"}}',
            args_list,
        )

    def test_extract_watch_queries_valid(self) -> None:
        raw = json.dumps(
            {
                "path": "/tmp/reg/targets.json",
                "targets": [
                    {
                        "nodename": "emu-1",
                        "id": "EM-1",
                        "address": "127.0.0.1:8022",
                    },
                    {
                        "nodename": "node-only",
                        "id": None,
                        "address": "[fe80::1%eth0]:22",
                    },
                    {"nodename": None, "id": "USB-3", "address": "usb:cid:3"},
                    {
                        "nodename": "192.168.1.10:22",
                        "id": None,
                        "address": "192.168.1.10",
                    },
                    {
                        "nodename": "[fe80::1%eth0]:22",
                        "id": None,
                        "address": "[fe80::1%eth0]",
                    },
                    {
                        "nodename": "usb:cid:5",
                        "id": None,
                        "address": "usb:cid:5",
                    },
                    {"nodename": None, "id": None, "address": "1.2.3.4:22"},
                ],
            }
        )
        self.assertSequenceEqual(
            target_registry._extract_watch_queries(raw),
            ("id:EM-1", "node-only", "id:USB-3"),
        )

    @parameterized.expand(
        (
            ("bad_json", "{not-json", "invalid JSON"),
            (
                "empty_targets",
                '{"path": "/tmp/t.json", "targets": []}',
                "no registered targets",
            ),
        )
    )
    def test_extract_watch_queries_rejects_invalid(
        self, _name: str, stdout: str, expected_substr: str
    ) -> None:
        with self.assertRaises(target_registry.TargetRegistryError) as ctx:
            target_registry._extract_watch_queries(stdout)
        self.assertIn(expected_substr, str(ctx.exception))


class TestTargetRegistryLifecycle(unittest.IsolatedAsyncioTestCase):
    """Async lifecycle tests (mocked and real subprocess) for TargetRegistry."""

    def setUp(self) -> None:
        self._warnings_cm = warnings.catch_warnings(record=True)
        self._caught_warnings = self._warnings_cm.__enter__()
        warnings.simplefilter("always", ResourceWarning)
        self._unraisable_events: list[Any] = []
        self._orig_unraisablehook = sys.unraisablehook
        sys.unraisablehook = self._unraisable_events.append
        self._loop_exceptions: list[dict[str, Any]] = []
        self.addCleanup(self._verify_no_leaks)

        self.tmp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp_dir.cleanup)
        self.out_dir = os.path.join(self.tmp_dir.name, "out")
        os.makedirs(os.path.join(self.out_dir, "host-tools"), exist_ok=True)

    async def asyncSetUp(self) -> None:
        asyncio.get_running_loop().set_exception_handler(
            lambda _loop, ctx: self._loop_exceptions.append(ctx)
        )

    def _verify_no_leaks(self) -> None:
        gc.collect()
        self._warnings_cm.__exit__(None, None, None)
        sys.unraisablehook = self._orig_unraisablehook
        res_warnings = tuple(
            w
            for w in self._caught_warnings
            if issubclass(w.category, ResourceWarning)
        )
        self.assertSequenceEqual(res_warnings, ())
        self.assertSequenceEqual(self._unraisable_events, ())
        self.assertSequenceEqual(self._loop_exceptions, ())

    async def test_single_device_lifecycle_forwards_configs_and_recorder(
        self,
    ) -> None:
        """Single-device run uses `--`, translates address to `id:<serial>`, forwards recorder, and cleans up."""
        exec_env = _make_exec_env(
            self.out_dir, usb_socket_path="/run/ffx_usb.sock"
        )
        recorder = event.EventRecorder()
        recorder.emit_init()
        runner = _FakeFfxRunner(
            set_entries=[
                {
                    "nodename": "-dash-emu",
                    "id": "EMU-SERIAL-1",
                    "address": "127.0.0.1:8022",
                }
            ]
        )

        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            reg = await target_registry.TargetRegistry.start(
                exec_env,
                recorder=recorder,
                single_target_query="127.0.0.1:8022",
                emu_instance_dir="/tmp/fxtest-emu-123",
                gce_instance_dir="/tmp/fxtest-gce-123",
            )
            try:
                self.assertTrue(runner.watch_started.is_set())
                self.assertTrue(os.path.isdir(os.path.dirname(reg.path)))
                self.assertEqual(os.path.basename(reg.path), "targets.json")
                self.assertEqual(len(runner.seen_cmds), 2)
                self.assertIs(runner.seen_kwargs[0]["recorder"], recorder)
                self.assertIsNotNone(runner.seen_kwargs[0]["parent"])
                self.assertIs(runner.seen_kwargs[1]["recorder"], recorder)

                set_cmd = runner.cmd("registry", "set")
                watch_cmd = runner.cmd("registry", "watch")
                self.assertEqual(
                    _subcommand_tail(set_cmd, "set"), ["--", "127.0.0.1:8022"]
                )
                self.assertEqual(
                    _subcommand_tail(watch_cmd, "watch"),
                    ["--", "id:EMU-SERIAL-1"],
                )
                for cmd in (set_cmd, watch_cmd):
                    self.assertNotIn("--strict", cmd)
                    cfgs = _extract_config_pairs(cmd)
                    self.assertEqual(
                        cfgs["target.registered_targets"], reg.path
                    )
                    self.assertEqual(
                        cfgs["connectivity.usb_socket_path"],
                        "/run/ffx_usb.sock",
                    )
                    self.assertEqual(
                        cfgs["emu.instance_dir"], "/tmp/fxtest-emu-123"
                    )
                    self.assertEqual(
                        cfgs["gce.instance_dir"], "/tmp/fxtest-gce-123"
                    )
            finally:
                await reg.stop()

        self.assertTrue(runner.watch_stopped.is_set())
        self.assertFalse(os.path.exists(os.path.dirname(reg.path)))
        await reg.stop()  # idempotent
        events = await _collect_events(recorder)
        self.assertTrue(
            any(
                e.payload is not None
                and e.payload.event_group is not None
                and e.payload.event_group.name == "Setting up target registry"
                for e in events
            )
        )

    async def test_multi_device_uses_registry_set_all(self) -> None:
        """Multi-device mode delegates discovery to `ffx target registry set --all`."""
        exec_env = _make_exec_env(
            self.out_dir, usb_socket_path="/run/user/1000/ffx_usb.sock"
        )
        runner = _FakeFfxRunner(
            set_entries=[
                {
                    "nodename": "dut-a",
                    "id": "SER-A",
                    "address": "192.168.1.10:22",
                },
                {"nodename": "dut-b", "id": None, "address": "192.168.1.11:22"},
            ]
        )

        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            reg = await target_registry.TargetRegistry.start(
                exec_env, multi_device=True
            )
            try:
                self.assertEqual(len(runner.seen_cmds), 2)
                self.assertEqual(
                    _subcommand_tail(runner.cmd("registry", "set"), "set"),
                    ["--all"],
                )
                self.assertEqual(
                    _subcommand_tail(runner.cmd("registry", "watch"), "watch"),
                    ["--", "id:SER-A", "dut-b"],
                )
                for cmd in (
                    runner.cmd("registry", "set"),
                    runner.cmd("registry", "watch"),
                ):
                    cfgs = _extract_config_pairs(cmd)
                    self.assertEqual(
                        cfgs["connectivity.usb_socket_path"],
                        "/run/user/1000/ffx_usb.sock",
                    )
                    self.assertNotIn("emu.instance_dir", cfgs)
                    self.assertNotIn("gce.instance_dir", cfgs)
            finally:
                await reg.stop()

    async def test_address_only_and_manual_targets_skip_watch(self) -> None:
        """Targets with only address identifiers keep `targets.json` without starting `watch`."""
        exec_env = _make_exec_env(self.out_dir)
        runner = _FakeFfxRunner(
            set_entries=[
                {
                    "nodename": "192.168.1.10:22",
                    "id": None,
                    "address": "192.168.1.10",
                },
                {"nodename": None, "id": None, "address": "10.0.0.5:8022"},
            ]
        )

        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            reg = await target_registry.TargetRegistry.start(
                exec_env, multi_device=True
            )
            try:
                self.assertEqual(len(runner.seen_cmds), 1)
                self.assertFalse(runner.watch_started.is_set())
                self.assertTrue(os.path.isdir(os.path.dirname(reg.path)))
            finally:
                await reg.stop()

        self.assertFalse(os.path.exists(os.path.dirname(reg.path)))

    @parameterized.expand(
        (
            (
                "set_nonzero",
                _cmd_out(stderr="No target found", return_code=1),
                False,
                None,
                "No target found",
            ),
            ("set_none", None, True, None, "command failed to execute"),
            (
                "set_bad_json",
                _cmd_out(stdout="not-json"),
                False,
                None,
                "invalid JSON",
            ),
            ("watch_early_exit", None, False, "early_stderr", "discovery boom"),
            ("watch_bad_json", None, False, "bad_json", "invalid JSON"),
            (
                "watch_wrong_event",
                None,
                False,
                "wrong_event",
                '{"watching": ...}',
            ),
            ("watch_timeout", None, False, "hang", "Timed out"),
        )
    )
    async def test_startup_failures_clean_up_temp_dir_and_watcher(
        self,
        _name: str,
        set_output: command.CommandOutput | None,
        set_returns_none: bool,
        watch_mode: str | None,
        expected_error: str,
    ) -> None:
        exec_env = _make_exec_env(self.out_dir)
        watch_cleaned_up = asyncio.Event()

        async def watch_handler(
            _argv: Sequence[str], _reg_path: str, **kwargs: Any
        ) -> command.CommandOutput:
            if watch_mode == "early_stderr":
                watch_cleaned_up.set()
                return _cmd_out(stderr="discovery boom", return_code=1)
            if watch_mode == "bad_json":
                kwargs["on_event"](command.StdoutEvent(b"not-json\n"))
            elif watch_mode == "wrong_event":
                kwargs["on_event"](
                    command.StdoutEvent(
                        b'{"registered":{"nodename":"foo","id":"S1","address":"127.0.0.1:8022"}}\n'
                    )
                )
            await kwargs["abort_signal"].wait()
            watch_cleaned_up.set()
            return _cmd_out(return_code=-15)

        runner = _FakeFfxRunner(
            set_output=set_output,
            set_returns_none=set_returns_none,
            watch_handler=watch_handler if watch_mode is not None else None,
        )
        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            with self.assertRaises(target_registry.TargetRegistryError) as ctx:
                await target_registry.TargetRegistry.start(
                    exec_env,
                    single_target_query="foo",
                    watch_startup_timeout=0.05,
                )
        self.assertIn(expected_error, str(ctx.exception))
        self.assertEqual(len(runner.created_reg_dirs), 1)
        self.assertFalse(os.path.exists(runner.created_reg_dirs[0]))
        if watch_mode is not None:
            self.assertTrue(watch_cleaned_up.is_set())

    async def test_watch_unexpected_exit_warns_and_utf8_chunks_decode(
        self,
    ) -> None:
        """Split multi-byte UTF-8 decodes cleanly (including EOF flush) and post-startup crashes warn."""
        exec_env = _make_exec_env(self.out_dir)

        err_bytes = json.dumps(
            {
                "type": "user",
                "message": "target € 日本語 unavailable",
                "code": 1,
            },
            ensure_ascii=False,
        ).encode()
        split = err_bytes.index("€".encode()) + 1

        async def split_err_watch(
            _argv: Sequence[str], _reg_path: str, **kwargs: Any
        ) -> command.CommandOutput:
            kwargs["on_event"](command.StdoutEvent(err_bytes[:split]))
            kwargs["on_event"](command.StdoutEvent(err_bytes[split:]))
            kwargs["on_event"](command.TerminationEvent(1, 0.05))
            return _cmd_out(return_code=1)

        runner = _FakeFfxRunner(watch_handler=split_err_watch)
        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            with self.assertRaises(target_registry.TargetRegistryError) as ctx:
                await target_registry.TargetRegistry.start(
                    exec_env, single_target_query="node-€"
                )
        self.assertIn("target € 日本語 unavailable", str(ctx.exception))
        self.assertNotIn("\ufffd", str(ctx.exception))

        recorder = event.EventRecorder()
        recorder.emit_init()
        release_crash = asyncio.Event()

        async def crashing_watch(
            _argv: Sequence[str], reg_path: str, **kwargs: Any
        ) -> command.CommandOutput:
            watching_bytes = (
                json.dumps(
                    {"watching": {"path": reg_path, "queries": ["id:EMU-1"]}},
                    ensure_ascii=False,
                )
                + "\n"
            ).encode()
            kwargs["on_event"](command.StdoutEvent(watching_bytes[:10]))
            kwargs["on_event"](command.StdoutEvent(watching_bytes[10:]))
            await release_crash.wait()
            return _cmd_out(stderr="Discovery stopped", return_code=1)

        runner2 = _FakeFfxRunner(watch_handler=crashing_watch)
        with mock.patch.object(
            execution, "run_command", side_effect=runner2.run
        ):
            reg = await target_registry.TargetRegistry.start(
                exec_env, recorder=recorder, single_target_query="foo"
            )
            release_crash.set()
            await asyncio.sleep(0.05)
            await reg.stop()

        events = await _collect_events(recorder)
        warning_msgs = [
            e.payload.user_message.value
            for e in events
            if e.payload is not None
            and e.payload.user_message is not None
            and e.payload.user_message.level == event.MessageLevel.WARNING
        ]
        self.assertTrue(any("Discovery stopped" in m for m in warning_msgs))

    async def test_failure_detail_preserves_timeout_and_exit_code_with_output(
        self,
    ) -> None:
        """Partial output does not mask timeout or unstructured exit-code failures."""
        timeout_out = _cmd_out(
            stdout='{"watching": {"path": "/tmp/targets.json"}}',
            stderr="still discovering",
            return_code=-9,
            was_timeout=True,
        )
        timeout_detail = target_registry._format_command_failure_detail(
            timeout_out
        )
        self.assertIn("command timed out", timeout_detail)
        self.assertIn("still discovering", timeout_detail)

        crash_out = _cmd_out(
            stdout='{"watching": {"path": "/tmp/targets.json"}}\n',
            return_code=-11,
        )
        crash_detail = target_registry._format_command_failure_detail(crash_out)
        self.assertIn("exit code -11", crash_detail)

    async def test_concurrent_stop_waits_for_watcher_before_temp_dir_cleanup(
        self,
    ) -> None:
        """A second concurrent stop() waits for watcher teardown before deleting temp_dir."""
        exec_env = _make_exec_env(self.out_dir)
        abort_seen = asyncio.Event()
        release_exit = asyncio.Event()
        dir_existed_during_exit: list[bool] = []

        async def slow_exit_watch(
            _argv: Sequence[str], reg_path: str, **kwargs: Any
        ) -> command.CommandOutput:
            kwargs["on_event"](
                command.StdoutEvent(
                    (
                        json.dumps(
                            {
                                "watching": {
                                    "path": reg_path,
                                    "queries": ["id:EMU-1"],
                                }
                            }
                        )
                        + "\n"
                    ).encode()
                )
            )
            await kwargs["abort_signal"].wait()
            abort_seen.set()
            await release_exit.wait()
            dir_existed_during_exit.append(
                os.path.isdir(os.path.dirname(reg_path))
            )
            return _cmd_out(return_code=0)

        runner = _FakeFfxRunner(watch_handler=slow_exit_watch)
        with mock.patch.object(
            execution, "run_command", side_effect=runner.run
        ):
            reg = await target_registry.TargetRegistry.start(
                exec_env, single_target_query="foo"
            )
            reg_dir = os.path.dirname(reg.path)
            stop1 = asyncio.create_task(reg.stop())
            await abort_seen.wait()
            stop2 = asyncio.create_task(reg.stop())
            await asyncio.sleep(0.02)
            self.assertTrue(os.path.isdir(reg_dir))
            release_exit.set()
            await asyncio.gather(stop1, stop2)

        self.assertEqual(dir_existed_during_exit, [True])
        self.assertFalse(os.path.exists(reg_dir))

    def _install_fake_ffx(
        self,
        pid_file: str,
        *,
        emit_watching: bool = True,
        started_marker: str | None = None,
    ) -> None:
        ffx_path = os.path.join(self.out_dir, "host-tools", "ffx")
        script = textwrap.dedent(
            f"""
            import json, os, signal, sys, time
            def atomic_write(path, text):
                tmp = path + ".tmp"
                with open(tmp, "w", encoding="utf-8") as f:
                    f.write(text)
                os.replace(tmp, path)
            argv = sys.argv[1:]
            reg_path = next(
                argv[i + 1].split("=", 1)[1]
                for i in range(len(argv) - 1)
                if argv[i] == "-c" and argv[i + 1].startswith("target.registered_targets=")
            )
            if "set" in argv:
                assert argv[argv.index("set") + 1] == "--"
                entries = [{{"nodename": "emu-real", "id": "REAL-1", "address": "127.0.0.1:8022"}}]
                atomic_write(reg_path, json.dumps(entries))
                print(json.dumps({{"path": reg_path, "targets": entries}}), flush=True)
                sys.exit(0)
            if "watch" in argv:
                signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))
                atomic_write({pid_file!r}, str(os.getpid()))
                started_marker = {started_marker!r}
                if started_marker is not None:
                    atomic_write(started_marker, os.path.dirname(reg_path))
                if {emit_watching!r}:
                    queries = argv[argv.index("watch") + 2:]
                    print(json.dumps({{"watching": {{"path": reg_path, "queries": queries}}}}), flush=True)
                    updated = {{"nodename": "emu-real", "id": "REAL-1", "address": "127.0.0.1:9022"}}
                    print(json.dumps({{"registered": updated}}), flush=True)
                    atomic_write(reg_path, json.dumps([updated]))
                while True:
                    time.sleep(0.05)
            sys.exit(2)
            """
        )
        pathlib.Path(ffx_path).write_text(
            f"#!{sys.executable}\n{script}", encoding="utf-8"
        )
        os.chmod(
            ffx_path,
            os.stat(ffx_path).st_mode
            | stat.S_IXUSR
            | stat.S_IXGRP
            | stat.S_IXOTH,
        )

    async def test_real_subprocess_watch_streams_updates_and_reaps_cleanly(
        self,
    ) -> None:
        """Real subprocess: populates targets.json, records output, streams updates, and reaps."""
        pid_file = os.path.join(self.tmp_dir.name, "watch.pid")
        self._install_fake_ffx(pid_file, emit_watching=True)
        recorder = event.EventRecorder()
        recorder.emit_init()

        reg = await target_registry.TargetRegistry.start(
            _make_exec_env(self.out_dir),
            recorder=recorder,
            single_target_query="127.0.0.1:8022",
        )
        reg_dir = os.path.dirname(reg.path)
        try:
            watch_pid = int(
                pathlib.Path(pid_file).read_text(encoding="utf-8").strip()
            )
            os.kill(watch_pid, 0)
            data: list[dict[str, Any]] = []
            for _ in range(40):
                data = json.loads(
                    pathlib.Path(reg.path).read_text(encoding="utf-8")
                )
                if data[0]["address"] == "127.0.0.1:9022":
                    break
                await asyncio.sleep(0.02)
            self.assertEqual(data[0]["address"], "127.0.0.1:9022")
        finally:
            await reg.stop()

        self.assertFalse(os.path.exists(reg_dir))
        with self.assertRaises(ProcessLookupError):
            os.kill(watch_pid, 0)

        events = await _collect_events(recorder)
        outputs = "".join(
            e.payload.program_output.data
            for e in events
            if e.payload is not None and e.payload.program_output is not None
        )
        self.assertIn("127.0.0.1:8022", outputs)
        self.assertIn('"watching"', outputs)
        self.assertIn("127.0.0.1:9022", outputs)

    async def test_real_subprocess_cancellation_reaps_watch_and_cleans_tempdir(
        self,
    ) -> None:
        """Cancelling TargetRegistry.start() mid-startup reaps watch and removes temp dir."""
        pid_file = os.path.join(self.tmp_dir.name, "cancel_watch.pid")
        started_marker = os.path.join(self.tmp_dir.name, "watch_started")
        self._install_fake_ffx(
            pid_file, emit_watching=False, started_marker=started_marker
        )
        start_task = asyncio.create_task(
            target_registry.TargetRegistry.start(
                _make_exec_env(self.out_dir),
                single_target_query="emu-cancel",
                watch_startup_timeout=10.0,
            )
        )
        for _ in range(100):
            if os.path.isfile(started_marker):
                break
            await asyncio.sleep(0.02)
        self.assertTrue(os.path.isfile(started_marker))
        reg_dir = (
            pathlib.Path(started_marker).read_text(encoding="utf-8").strip()
        )
        watch_pid = int(
            pathlib.Path(pid_file).read_text(encoding="utf-8").strip()
        )

        start_task.cancel()
        with self.assertRaises(asyncio.CancelledError):
            await start_task

        self.assertFalse(os.path.exists(reg_dir))
        with self.assertRaises(ProcessLookupError):
            os.kill(watch_pid, 0)


if __name__ == "__main__":
    unittest.main()
