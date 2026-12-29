# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import json
import os
import selectors
import subprocess
import sys
import tempfile
import time
import typing
import unittest
import unittest.mock as mock
from collections.abc import Sequence

import args
import async_utils.command as command
import environment
import event
import execution
import gce
from parameterized import parameterized


def _cmd_out(
    stdout: str = "",
    stderr: str = "",
    return_code: int = 0,
    runtime: float = 0.01,
    wrapper_return_code: int | None = None,
    was_timeout: bool = False,
) -> command.CommandOutput:
    return command.CommandOutput(
        stdout=stdout,
        stderr=stderr,
        return_code=return_code,
        runtime=runtime,
        wrapper_return_code=wrapper_return_code,
        was_timeout=was_timeout,
    )


def _make_tempdir_mock(name: str) -> mock.MagicMock:
    mock_tempdir = mock.create_autospec(
        tempfile.TemporaryDirectory, instance=True
    )
    mock_tempdir.name = name
    return typing.cast(mock.MagicMock, mock_tempdir)


def _extract_warnings(recorder: event.EventRecorder) -> list[str]:
    return [
        e.payload.user_message.value
        for e in recorder._events
        if e.payload
        and e.payload.user_message
        and e.payload.user_message.level == event.MessageLevel.WARNING
    ]


def _wait_for_ready_line(
    proc: subprocess.Popen[str], *, timeout: float = 5.0
) -> None:
    """Wait until `proc.stdout` emits `'ready\\n'` within `timeout` seconds."""
    assert proc.stdout is not None
    deadline = time.monotonic() + timeout
    buf = ""
    with selectors.DefaultSelector() as selector:
        selector.register(proc.stdout, selectors.EVENT_READ)
        while "\n" not in buf:
            remaining = deadline - time.monotonic()
            if remaining <= 0 or not selector.select(timeout=remaining):
                raise TimeoutError(
                    f"Process {proc.pid} did not report ready within {timeout}s"
                )
            chunk = os.read(proc.stdout.fileno(), 64)
            if not chunk:
                raise RuntimeError(
                    f"Process {proc.pid} exited before reporting ready"
                )
            buf += chunk.decode("utf-8", errors="replace")
    if buf.splitlines()[0] != "ready":
        raise RuntimeError(
            f"Unexpected readiness line from process {proc.pid}: {buf!r}"
        )


class TestGceHelpers(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self.temp_dir = self.enterContext(tempfile.TemporaryDirectory())
        self.fuchsia_dir = os.path.join(self.temp_dir, "fuchsia")
        self.out_dir = os.path.join(self.fuchsia_dir, "out", "default")
        os.makedirs(self.out_dir, exist_ok=True)
        self.exec_env = environment.ExecutionEnvironment(
            fuchsia_dir=self.fuchsia_dir,
            out_dir=self.out_dir,
            test_json_file=os.path.join(self.out_dir, "tests.json"),
            disabled_ctf_tests_file=os.path.join(
                self.fuchsia_dir, "sdk/ctf/disabled_tests.json"
            ),
        )

    def test_parse_gce_start_result_valid(self) -> None:
        parsed = gce.parse_gce_start_result(
            json.dumps(
                {
                    "name": "workspace-vm-1",
                    "project": "my-proj",
                    "zone": "us-central1-a",
                    "status": "RUNNING",
                    "internalIp": "10.128.0.5",
                    "sshPort": 41234,
                }
            )
        )
        self.assertEqual(
            parsed,
            gce.GceStartResult(name="workspace-vm-1", ssh_port=41234),
        )

        snake_port = gce.parse_gce_start_result(
            json.dumps({"name": "vm-snake", "ssh_port": 41235})
        )
        self.assertEqual(
            snake_port,
            gce.GceStartResult(name="vm-snake", ssh_port=41235),
        )

        no_port = gce.parse_gce_start_result(json.dumps({"name": "vm-no-port"}))
        self.assertEqual(no_port, gce.GceStartResult(name="vm-no-port"))

    @parameterized.expand(
        [
            ("not_json", "not json"),
            ("list_payload", "[]"),
            ("empty_object", "{}"),
            ("blank_name", json.dumps({"name": "   "})),
            (
                "user_error_envelope",
                json.dumps({"user_error": {"message": "boom"}}),
            ),
            ("port_zero", json.dumps({"name": "vm", "sshPort": 0})),
            ("port_too_high", json.dumps({"name": "vm", "sshPort": 70000})),
            ("port_bool", json.dumps({"name": "vm", "sshPort": True})),
            ("port_string", json.dumps({"name": "vm", "sshPort": "41234"})),
        ]
    )
    def test_parse_gce_start_result_invalid(
        self, _name: str, payload: str
    ) -> None:
        self.assertIsNone(gce.parse_gce_start_result(payload))

    @parameterized.expand(
        [
            ("already_valid", "workspace-vm-1", "workspace-vm-1"),
            ("uppercase_and_underscores", "My_Test_VM", "my-test-vm"),
            ("leading_digits", "99_sandbox", "gce-99-sandbox"),
            ("punctuation_only", "___---!!!", None),
        ]
    )
    def test_sanitize_rfc1035_name(
        self, _name: str, raw: str, expected: str | None
    ) -> None:
        self.assertEqual(gce.sanitize_rfc1035_name(raw), expected)

    def test_sanitize_rfc1035_name_overlong_is_bounded_and_deterministic(
        self,
    ) -> None:
        raw = "99_Workspace_" + "X" * 70
        sanitized = gce.sanitize_rfc1035_name(raw)
        self.assertIsNotNone(sanitized)
        assert sanitized is not None
        self.assertTrue(args.is_valid_rfc1035_name(sanitized))
        self.assertLessEqual(len(sanitized), 63)
        self.assertEqual(sanitized, gce.sanitize_rfc1035_name(raw))

    def test_resolve_temporary_gce_name_precedence_and_sanitization(
        self,
    ) -> None:
        ws_fuchsia = os.path.join(
            self.temp_dir, "fuchsia-workspaces", "sandbox-ws-1234", "fuchsia"
        )
        os.makedirs(ws_fuchsia)
        link_fuchsia = os.path.join(self.temp_dir, "fuchsia-link")
        os.symlink(ws_fuchsia, link_fuchsia)
        ws_env = environment.ExecutionEnvironment(
            fuchsia_dir=link_fuchsia,
            out_dir=self.out_dir,
            test_json_file=os.path.join(self.out_dir, "tests.json"),
            disabled_ctf_tests_file=os.path.join(
                self.fuchsia_dir, "sdk/ctf/disabled_tests.json"
            ),
        )

        # 1. Explicit CLI flag wins over env var and workspace directory.
        cli_flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "session",
                "--temporary-gce-name",
                "explicit-cli-vm",
            ]
        )
        with mock.patch.dict(
            os.environ, {"FX_TEMPORARY_GCE_NAME": "env-override-vm"}
        ):
            self.assertEqual(
                gce.resolve_temporary_gce_name(cli_flags, ws_env),
                gce.ResolvedGceName("explicit-cli-vm", is_auto_generated=False),
            )

        # 2. Environment variable wins over workspace directory.
        session_flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "session",
            ]
        )
        with mock.patch.dict(
            os.environ, {"FX_TEMPORARY_GCE_NAME": "env-override-vm"}
        ):
            self.assertEqual(
                gce.resolve_temporary_gce_name(session_flags, ws_env),
                gce.ResolvedGceName("env-override-vm", is_auto_generated=False),
            )

        # Invalid env var fails clearly.
        with mock.patch.dict(
            os.environ, {"FX_TEMPORARY_GCE_NAME": "INVALID_NAME"}
        ):
            with self.assertRaisesRegex(
                ValueError, "FX_TEMPORARY_GCE_NAME must be a valid RFC 1035"
            ):
                gce.resolve_temporary_gce_name(session_flags, ws_env)

        # 3. Session mode derives workspace directory name via realpath.
        with mock.patch.dict(os.environ, {}, clear=True):
            self.assertEqual(
                gce.resolve_temporary_gce_name(session_flags, ws_env),
                gce.ResolvedGceName("sandbox-ws-1234", is_auto_generated=False),
            )

        # 3b. Non-workspace checkout falls back to deterministic hash in session mode.
        with mock.patch.dict(os.environ, {}, clear=True):
            fallback_a = gce.resolve_temporary_gce_name(
                session_flags, self.exec_env
            )
            fallback_b = gce.resolve_temporary_gce_name(
                session_flags, self.exec_env
            )
            self.assertFalse(fallback_a.is_auto_generated)
            self.assertTrue(args.is_valid_rfc1035_name(fallback_a.name))
            self.assertTrue(fallback_a.name.startswith("fxtest-gce-"))
            self.assertEqual(fallback_a, fallback_b)

        # 4. Invocation mode generates unique valid auto-generated names.
        inv_flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "invocation",
            ]
        )
        with mock.patch.dict(os.environ, {}, clear=True):
            inv_a = gce.resolve_temporary_gce_name(inv_flags, ws_env)
            inv_b = gce.resolve_temporary_gce_name(inv_flags, ws_env)
            self.assertTrue(inv_a.is_auto_generated)
            self.assertTrue(inv_b.is_auto_generated)
            self.assertTrue(args.is_valid_rfc1035_name(inv_a.name))
            self.assertTrue(args.is_valid_rfc1035_name(inv_b.name))
            self.assertNotEqual(inv_a.name, inv_b.name)

    def test_load_product_bundles_manifest_returns_immutable_tuple(
        self,
    ) -> None:
        self.assertEqual(gce.load_product_bundles_manifest(self.out_dir), ())
        manifest = [{"name": "minimal.arm64", "label": "//p:b"}, "ignored"]
        with open(
            os.path.join(self.out_dir, "product_bundles.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(manifest, f)
        loaded = gce.load_product_bundles_manifest(self.out_dir)
        self.assertIsInstance(loaded, tuple)
        self.assertSequenceEqual(
            loaded, ({"name": "minimal.arm64", "label": "//p:b"},)
        )

    def test_missing_product_bundle_error_matches_symlinked_checkout(
        self,
    ) -> None:
        real_out = os.path.join(
            self.temp_dir, "real_ws", "fuchsia", "out", "default"
        )
        os.makedirs(real_out)
        link_ws = os.path.join(self.temp_dir, "link_ws")
        os.symlink(os.path.join(self.temp_dir, "real_ws"), link_ws)
        symlink_out = os.path.join(link_ws, "fuchsia", "out", "default")

        unbuilt_rel = "obj/products/core/product_bundle.arm64/product_bundle"
        with open(
            os.path.join(real_out, "product_bundles.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                [
                    {
                        "name": "core.arm64",
                        "label": "//products/core:product_bundle.arm64(//build/toolchain/fuchsia:arm64)",
                        "path": unbuilt_rel,
                        "json": f"{unbuilt_rel}/product_bundle.json",
                    }
                ],
                f,
            )

        canonical_pb_path = os.path.join(
            os.path.realpath(real_out), unbuilt_rel
        )
        err = gce.format_missing_product_bundle_error(
            symlink_out, canonical_pb_path, canonical_pb_path
        )
        self.assertIn("fx build //products/core:product_bundle.arm64", err)

    @parameterized.expand(
        [
            (
                "prefers_minimal_arm64_over_hardcoded_x64",
                [
                    {
                        "name": "core.arm64",
                        "label": "//products/core:product_bundle.arm64(//build/toolchain/fuchsia:arm64)",
                        "path": "obj/products/core/pb",
                    },
                    {
                        "name": "minimal.arm64",
                        "label": "//products/minimal:product_bundle.arm64(//build/toolchain/fuchsia:arm64)",
                        "path": "obj/products/minimal/pb",
                    },
                ],
                "fx set-main-pb minimal.arm64 && "
                "fx build //products/minimal:product_bundle.arm64 "
                "//src/developer/ffx:ffx_build_dir_config_file",
            ),
            (
                "falls_back_to_first_valid_manifest_entry",
                [
                    {
                        "name": "core.arm64",
                        "label": "//products/core:product_bundle.arm64(//build/toolchain/fuchsia:arm64)",
                        "path": "obj/products/core/pb",
                    },
                    {
                        "name": "workbench.arm64",
                        "label": "//products/workbench:product_bundle.arm64(//build/toolchain/fuchsia:arm64)",
                        "path": "obj/products/workbench/pb",
                    },
                ],
                "fx set-main-pb core.arm64 && "
                "fx build //products/core:product_bundle.arm64 "
                "//src/developer/ffx:ffx_build_dir_config_file",
            ),
        ]
    )
    def test_missing_product_bundle_error_multi_product_non_x64(
        self,
        _name: str,
        manifest: list[dict[str, str]],
        expected_cmd: str,
    ) -> None:
        with open(
            os.path.join(self.out_dir, "product_bundles.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(manifest, f)

        self.assertIn(
            expected_cmd,
            gce.format_missing_product_bundle_error(self.out_dir, None),
        )
        self.assertIn(
            expected_cmd,
            gce.format_missing_product_bundle_error(
                self.out_dir, "/nonexistent/custom/pb", "/nonexistent/custom/pb"
            ),
        )

    @parameterized.expand(
        [
            ("none_output", None, None),
            (
                "timeout",
                _cmd_out(return_code=-15, was_timeout=True),
                "command timed out",
            ),
            (
                "serializable_user_error",
                _cmd_out(
                    stdout=json.dumps(
                        {
                            "type": "user",
                            "message": "missing project",
                            "code": 1,
                        }
                    ),
                    stderr="Progress line...\n",
                    return_code=1,
                ),
                "missing project",
            ),
            (
                "nested_user_error",
                _cmd_out(
                    stdout=json.dumps({"user_error": {"message": "nested"}}),
                    return_code=1,
                ),
                "nested",
            ),
            (
                "stderr_fallback",
                _cmd_out(stderr="  permission denied \n", return_code=1),
                "permission denied",
            ),
            (
                "stdout_fallback",
                _cmd_out(stdout="plain error\n", return_code=1),
                "plain error",
            ),
        ]
    )
    def test_extract_ffx_error_detail(
        self,
        _name: str,
        output: command.CommandOutput | None,
        expected: str | None,
    ) -> None:
        self.assertEqual(gce.extract_ffx_error_detail(output), expected)

    @parameterized.expand(
        [
            (
                "reused_flag_always_false_even_on_timeout_and_auto",
                True,
                _cmd_out(return_code=-15, was_timeout=True),
                True,
                True,
                False,
                False,
            ),
            (
                "reused_stderr_already_running_always_false",
                False,
                _cmd_out(
                    return_code=-15,
                    stderr="Instance 'vm' is already running in zone 'us-central1-a'.\n"
                    "Establishing local SSH tunnel...\n",
                    was_timeout=True,
                ),
                True,
                False,
                False,
                False,
            ),
            (
                "reused_stderr_stopped_instance_always_false",
                False,
                _cmd_out(
                    return_code=1,
                    stderr="Starting existing stopped instance 'vm' in zone 'us-central1-a'...\n"
                    "SSH tunnel failed\n",
                ),
                True,
                False,
                False,
                False,
            ),
            (
                "auto_generated_not_reused_returns_true",
                True,
                _cmd_out(return_code=1, stderr="early error"),
                False,
                False,
                False,
                True,
            ),
            (
                "explicit_creation_started_timeout_returns_true",
                False,
                _cmd_out(return_code=-15, was_timeout=True),
                False,
                False,
                True,
                True,
            ),
            (
                "explicit_timeout_before_creation_returns_false",
                False,
                _cmd_out(return_code=-15, was_timeout=True),
                False,
                False,
                False,
                False,
            ),
            (
                "explicit_early_conflict_returns_false",
                False,
                _cmd_out(
                    return_code=1,
                    stdout=json.dumps(
                        {
                            "type": "user",
                            "message": "transitional state 'STAGING'",
                        }
                    ),
                ),
                False,
                False,
                False,
                False,
            ),
            (
                "explicit_post_creation_stderr_returns_true",
                False,
                _cmd_out(
                    return_code=1,
                    stderr="Creating GCE instance 'vm'...\nSSH failed",
                ),
                False,
                False,
                False,
                True,
            ),
        ]
    )
    def test_should_cleanup_failed_gce_start(
        self,
        _name: str,
        is_auto_generated: bool,
        output: command.CommandOutput | None,
        write_metadata: bool,
        reused_existing: bool,
        creation_started: bool,
        expected: bool,
    ) -> None:
        inst_dir = os.path.join(self.temp_dir, "should-cleanup-dir")
        os.makedirs(inst_dir, exist_ok=True)
        if write_metadata:
            with open(
                os.path.join(inst_dir, "proj_zone_vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {"instance_name": "vm", "pid": 123, "ssh_port": 2222}, f
                )

        self.assertEqual(
            gce.should_cleanup_failed_gce_start(
                is_auto_generated=is_auto_generated,
                output=output,
                instance_dir=inst_dir,
                reused_existing=reused_existing,
                creation_started=creation_started,
            ),
            expected,
        )

    def test_terminate_recorded_tunnels_signals_only_verified_supervisors(
        self,
    ) -> None:
        """Recorded gce-tunnel-supervisor PIDs are terminated; unrelated PIDs are untouched."""
        inst_dir = os.path.join(self.temp_dir, "tunnels")
        os.makedirs(inst_dir)

        supervisor_proc = subprocess.Popen(
            [
                sys.executable,
                "-c",
                "import signal, sys, time\n"
                "signal.signal(signal.SIGTERM, lambda *_: sys.exit(0))\n"
                "sys.stdout.write('ready\\n')\n"
                "sys.stdout.flush()\n"
                "time.sleep(60)\n",
                "gce-tunnel-supervisor",
            ],
            start_new_session=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        unrelated_proc = subprocess.Popen(
            [
                sys.executable,
                "-c",
                "import sys, time\n"
                "sys.stdout.write('ready\\n')\n"
                "sys.stdout.flush()\n"
                "time.sleep(60)\n",
            ],
            start_new_session=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.DEVNULL,
            text=True,
        )
        try:
            _wait_for_ready_line(supervisor_proc)
            _wait_for_ready_line(unrelated_proc)

            with open(
                os.path.join(inst_dir, "proj_zone_sup-vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": "sup-vm",
                        "pid": supervisor_proc.pid,
                        "ssh_port": 41234,
                    },
                    f,
                )
            with open(
                os.path.join(inst_dir, "proj_zone_reused-pid.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": "reused-pid",
                        "pid": unrelated_proc.pid,
                        "ssh_port": 41235,
                    },
                    f,
                )

            signaled = gce.terminate_recorded_tunnels(inst_dir)
            self.assertIsInstance(signaled, tuple)
            self.assertEqual(signaled, (supervisor_proc.pid,))

            supervisor_proc.wait(timeout=5.0)
            self.assertEqual(supervisor_proc.returncode, 0)
            self.assertIsNone(unrelated_proc.poll())
        finally:
            for proc in (supervisor_proc, unrelated_proc):
                if proc.poll() is None:
                    proc.kill()
                    proc.wait(timeout=5.0)
                if proc.stdout is not None:
                    proc.stdout.close()

    def test_collection_helpers_return_immutable_tuples(self) -> None:
        """Read-only GCE collection helpers return immutable tuples."""
        missing_dir = os.path.join(self.temp_dir, "does-not-exist")
        missing_entries = gce._iter_instance_json_dicts(missing_dir)
        self.assertIsInstance(missing_entries, tuple)
        self.assertEqual(missing_entries, ())

        no_tunnels = gce.terminate_recorded_tunnels(None)
        self.assertIsInstance(no_tunnels, tuple)
        self.assertEqual(no_tunnels, ())

        state_home = os.path.join(self.temp_dir, "xdg-state")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir)
        with open(
            os.path.join(gce_dir, "proj_zone_tuple-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                {
                    "instance_name": "tuple-vm",
                    "pid": os.getpid(),
                    "ssh_port": 41234,
                },
                f,
            )

        entries = gce._iter_instance_json_dicts(gce_dir)
        self.assertIsInstance(entries, tuple)
        self.assertEqual(len(entries), 1)
        self.assertEqual(entries[0]["instance_name"], "tuple-vm")

        active = gce.read_active_gce_instances(gce_dir)
        self.assertIsInstance(active, tuple)
        self.assertEqual(
            active,
            (
                gce.GceInstanceMetadata(
                    instance_name="tuple-vm",
                    pid=os.getpid(),
                    ssh_port=41234,
                ),
            ),
        )

        with mock.patch.dict(
            os.environ,
            {"FFX_ISOLATE_DIR": os.path.join(self.temp_dir, "iso")},
            clear=True,
        ):
            isolated_cfg_paths = gce._ffx_user_config_paths()
        self.assertIsInstance(isolated_cfg_paths, tuple)
        self.assertEqual(
            isolated_cfg_paths,
            (os.path.join(self.temp_dir, "iso", ".ffx_user_config.json"),),
        )

        with mock.patch.dict(
            os.environ,
            {
                "HOME": self.temp_dir,
                "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "xdg-cfg"),
                "XDG_STATE_HOME": state_home,
            },
            clear=True,
        ):
            user_cfg_paths = gce._ffx_user_config_paths()
            instance_dirs = gce.find_gce_instance_dirs(self.exec_env)
        self.assertIsInstance(user_cfg_paths, tuple)
        self.assertEqual(len(user_cfg_paths), 1)
        self.assertIsInstance(instance_dirs, tuple)
        self.assertEqual(instance_dirs, (gce_dir,))


class TestGceAsync(unittest.IsolatedAsyncioTestCase):
    def setUp(self) -> None:
        super().setUp()
        self.temp_dir = self.enterContext(tempfile.TemporaryDirectory())
        self.fuchsia_dir = os.path.join(self.temp_dir, "fuchsia")
        self.out_dir = os.path.join(self.fuchsia_dir, "out", "default")
        os.makedirs(self.out_dir, exist_ok=True)
        self.exec_env = environment.ExecutionEnvironment(
            fuchsia_dir=self.fuchsia_dir,
            out_dir=self.out_dir,
            test_json_file=os.path.join(self.out_dir, "tests.json"),
            disabled_ctf_tests_file=os.path.join(
                self.fuchsia_dir, "sdk/ctf/disabled_tests.json"
            ),
        )
        self.recorder = event.EventRecorder()

    def _create_built_product_bundle(
        self,
        rel_path: str = "obj/products/minimal/product_bundle.x64/product_bundle",
    ) -> str:
        pb_dir = os.path.join(self.out_dir, rel_path)
        os.makedirs(pb_dir, exist_ok=True)
        with open(
            os.path.join(pb_dir, "product_bundle.json"), "w", encoding="utf-8"
        ) as f:
            json.dump({"version": "2"}, f)
        return rel_path

    def _write_product_bundles_manifest(self) -> None:
        with open(
            os.path.join(self.out_dir, "product_bundles.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                [
                    {
                        "name": "minimal.x64",
                        "label": "//products/minimal:product_bundle.x64(//build/toolchain/fuchsia:x64)",
                        "path": "obj/products/minimal/product_bundle.x64/product_bundle",
                        "json": "obj/products/minimal/product_bundle.x64/product_bundle/product_bundle.json",
                    },
                    {
                        "name": "core.x64",
                        "label": "//products/core:product_bundle.x64(//build/toolchain/fuchsia:x64)",
                        "path": "obj/products/core/product_bundle.x64/product_bundle",
                        "json": "obj/products/core/product_bundle.x64/product_bundle/product_bundle.json",
                    },
                ],
                f,
            )

    @parameterized.expand(
        [
            (
                "missing_key_exit_code_2",
                _cmd_out(stderr="Value not found", return_code=2),
                "fx set-main-pb minimal.x64 && "
                "fx build //products/minimal:product_bundle.x64 "
                "//src/developer/ffx:ffx_build_dir_config_file",
                (),
            ),
            (
                "empty_string_exit_code_0",
                _cmd_out(stdout='""\n', return_code=0),
                "fx set-main-pb minimal.x64 && "
                "fx build //products/minimal:product_bundle.x64 "
                "//src/developer/ffx:ffx_build_dir_config_file",
                (),
            ),
            (
                "configured_unbuilt_path",
                _cmd_out(
                    stdout=json.dumps(
                        "obj/products/core/product_bundle.x64/product_bundle"
                    )
                    + "\n",
                    return_code=0,
                ),
                "fx build //products/core:product_bundle.x64",
                ("fx set-main-pb",),
            ),
            (
                "timeout_surfaces_timeout_not_set_main_pb",
                _cmd_out(return_code=-15, was_timeout=True),
                "Timed out querying configured product bundle path",
                ("fx set-main-pb",),
            ),
            (
                "non_2_exit_code_surfaces_stderr_detail",
                _cmd_out(stderr="corrupt ffx config file", return_code=1),
                "exit code 1): corrupt ffx config file",
                ("fx set-main-pb",),
            ),
            (
                "none_output_surfaces_command_error",
                None,
                "Failed to query configured product bundle path",
                ("fx set-main-pb",),
            ),
        ]
    )
    async def test_check_product_bundle_ready_errors(
        self,
        _name: str,
        config_output: command.CommandOutput | None,
        expected_substring: str,
        forbidden_substrings: Sequence[str],
    ) -> None:
        self._write_product_bundles_manifest()
        with mock.patch.object(
            execution,
            "run_command",
            autospec=True,
            return_value=config_output,
        ):
            err = await gce.check_product_bundle_ready(
                self.exec_env, self.recorder
            )

        self.assertIsNotNone(err)
        assert err is not None
        self.assertIn(expected_substring, err)
        for forbidden in forbidden_substrings:
            self.assertNotIn(forbidden, err)

    async def test_check_product_bundle_ready_succeeds_when_built(self) -> None:
        pb_rel = self._create_built_product_bundle()
        with mock.patch.object(
            execution,
            "run_command",
            autospec=True,
            return_value=_cmd_out(stdout=json.dumps(pb_rel) + "\n"),
        ):
            self.assertIsNone(
                await gce.check_product_bundle_ready(
                    self.exec_env, self.recorder
                )
            )

    @parameterized.expand(
        [
            (
                "stop_fails_with_serializable_error",
                _cmd_out(
                    stdout=json.dumps(
                        {
                            "type": "user",
                            "message": "OAuth token expired; run gcert",
                            "code": 1,
                        }
                    ),
                    return_code=1,
                ),
                "OAuth token expired; run gcert",
            ),
            (
                "stop_fails_with_stderr",
                _cmd_out(stderr="network unreachable\n", return_code=1),
                "network unreachable",
            ),
            (
                "stop_times_out",
                _cmd_out(return_code=-15, was_timeout=True),
                "command timed out",
            ),
        ]
    )
    async def test_teardown_stop_failure_terminates_orphan_tunnel_and_surfaces_detail(
        self,
        _name: str,
        stop_output: command.CommandOutput,
        expected_detail: str,
    ) -> None:
        flags = args.parse_args(["--temporary-target-backend", "gce"])
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        events_order: list[str] = []
        mock_tempdir = _make_tempdir_mock("/tmp/fxtest-gce-stop-fail")
        mock_tempdir.cleanup.side_effect = lambda: events_order.append(
            "cleanup"
        )
        manager._invocation_state = gce.GceInvocationState(
            instance_name="orphan-vm",
            instance_dir=mock_tempdir,
            exec_env=self.exec_env,
            teardown_on_exit=True,
            reused_existing=False,
            atexit_registered=True,
        )

        def fake_terminate_tunnels(instance_dir: str | None) -> Sequence[int]:
            self.assertEqual(instance_dir, "/tmp/fxtest-gce-stop-fail")
            events_order.append("terminate_tunnels")
            return (4242,)

        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                return_value=stop_output,
            ),
            mock.patch.object(
                gce,
                "terminate_recorded_tunnels",
                autospec=True,
                side_effect=fake_terminate_tunnels,
            ) as mock_terminate_tunnels,
            mock.patch.object(
                gce, "atexit", autospec=True, spec_set=True
            ) as mock_atexit,
            mock.patch.dict(
                os.environ, {"FUCHSIA_NODENAME": "127.0.0.1:41234"}
            ),
        ):
            ok = await manager.teardown()
            self.assertNotIn("FUCHSIA_NODENAME", os.environ)

        self.assertFalse(ok)
        self.assertIsNone(manager.invocation_state)
        self.assertSequenceEqual(events_order, ["terminate_tunnels", "cleanup"])
        mock_terminate_tunnels.assert_called_once_with(
            "/tmp/fxtest-gce-stop-fail"
        )
        mock_atexit.unregister.assert_called_once_with(
            manager._fallback_stop_gce_target
        )
        warnings = _extract_warnings(self.recorder)
        self.assertTrue(
            any(
                "Failed to stop GCE target 'orphan-vm'" in w
                and expected_detail in w
                for w in warnings
            ),
            warnings,
        )

    @parameterized.expand(
        [
            (
                "newly_created_runs_stop_and_terminates_tunnels",
                True,
                False,
                True,
            ),
            (
                "reused_existing_skips_stop_and_terminates_tunnels",
                False,
                True,
                False,
            ),
        ]
    )
    def test_fallback_stop_gce_target(
        self,
        _name: str,
        teardown_on_exit: bool,
        reused_existing: bool,
        expect_subprocess_stop: bool,
    ) -> None:
        flags = args.parse_args(["--temporary-target-backend", "gce"])
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        events_order: list[str] = []
        mock_tempdir = _make_tempdir_mock("/tmp/fxtest-gce-atexit")
        mock_tempdir.cleanup.side_effect = lambda: events_order.append(
            "cleanup"
        )
        manager._invocation_state = gce.GceInvocationState(
            instance_name="atexit-vm",
            instance_dir=mock_tempdir,
            exec_env=self.exec_env,
            teardown_on_exit=teardown_on_exit,
            reused_existing=reused_existing,
            atexit_registered=True,
        )

        def record_terminate_tunnels(_d: str | None) -> Sequence[int]:
            events_order.append("terminate_tunnels")
            return ()

        with (
            mock.patch.object(
                gce, "subprocess", autospec=True, spec_set=True
            ) as mock_subprocess,
            mock.patch.object(
                gce,
                "terminate_recorded_tunnels",
                autospec=True,
                side_effect=record_terminate_tunnels,
            ) as mock_terminate_tunnels,
            mock.patch.dict(
                os.environ, {"FUCHSIA_NODENAME": "127.0.0.1:41234"}
            ),
        ):
            mock_subprocess.DEVNULL = subprocess.DEVNULL
            expected_cmd = tuple(
                self.exec_env.fx_cmd_line(
                    "ffx",
                    "--machine",
                    "json",
                    "--config",
                    "gce.instance_dir=/tmp/fxtest-gce-atexit",
                    "gce",
                    "stop",
                    "atexit-vm",
                )
            )
            manager._fallback_stop_gce_target()

            if expect_subprocess_stop:
                mock_subprocess.run.assert_called_once_with(
                    expected_cmd,
                    check=False,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                    timeout=120.0,
                )
            else:
                mock_subprocess.run.assert_not_called()

            mock_terminate_tunnels.assert_called_once_with(
                "/tmp/fxtest-gce-atexit"
            )
            self.assertSequenceEqual(
                events_order, ["terminate_tunnels", "cleanup"]
            )
            self.assertIsNone(manager.invocation_state)
            self.assertNotIn("FUCHSIA_NODENAME", os.environ)

    @parameterized.expand(
        [
            ("invocation", True),
            ("session", False),
        ]
    )
    async def test_start_and_teardown_lifecycle_by_lifetime(
        self, lifetime: str, expect_isolated_and_stop: bool
    ) -> None:
        calls: list[tuple[tuple[str, ...], dict[str, typing.Any]]] = []

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            calls.append((cmd_args, dict(kwargs)))
            if "gce" in cmd_args and "start" in cmd_args:
                return _cmd_out(
                    stdout=json.dumps({"name": "life-vm", "sshPort": 45678}),
                    stderr="Creating GCE instance 'life-vm' in zone 'us-central1-a'...\n",
                )
            return _cmd_out()

        flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                lifetime,
                "--temporary-gce-name",
                "life-vm",
            ]
        )
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        mock_tempdir = _make_tempdir_mock("/tmp/fxtest-gce-life")

        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.object(
                gce, "tempfile", autospec=True, spec_set=True
            ) as mock_tempfile,
            mock.patch.object(
                gce, "atexit", autospec=True, spec_set=True
            ) as mock_atexit,
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_tempfile.TemporaryDirectory.return_value = mock_tempdir
            ok = await manager.start(
                self.exec_env,
                resolve_target_ip=mock.AsyncMock(return_value=None),
            )
            self.assertTrue(ok)
            self.assertTrue(manager.started_gce_target)
            self.assertEqual(
                os.environ.get("FUCHSIA_NODENAME"), "127.0.0.1:45678"
            )

            await manager.teardown()
            if expect_isolated_and_stop:
                self.assertNotIn("FUCHSIA_NODENAME", os.environ)
            else:
                self.assertEqual(
                    os.environ.get("FUCHSIA_NODENAME"), "127.0.0.1:45678"
                )

        start_calls = [
            (c, kw) for c, kw in calls if "gce" in c and "start" in c
        ]
        self.assertEqual(len(start_calls), 1)
        start_cmd, start_kw = start_calls[0]
        self.assertEqual(start_kw.get("timeout"), 900.0)
        self.assertIn("--reuse-image", start_cmd)

        wait_calls = [
            (c, kw) for c, kw in calls if "target" in c and "wait" in c
        ]
        self.assertEqual(len(wait_calls), 1)
        wait_cmd, wait_kw = wait_calls[0]
        self.assertIn("127.0.0.1:45678", wait_cmd)
        self.assertEqual(wait_kw.get("timeout"), 120.0)

        stop_calls = [(c, kw) for c, kw in calls if "gce" in c and "stop" in c]
        if expect_isolated_and_stop:
            self.assertIn("gce.instance_dir=/tmp/fxtest-gce-life", start_cmd)
            self.assertEqual(len(stop_calls), 1)
            self.assertIn(
                "gce.instance_dir=/tmp/fxtest-gce-life", stop_calls[0][0]
            )
            self.assertEqual(stop_calls[0][0][-1], "life-vm")
            self.assertEqual(stop_calls[0][1].get("timeout"), 120.0)
            mock_tempdir.cleanup.assert_called_once()
            mock_atexit.register.assert_called_once()
            mock_atexit.unregister.assert_called_once()
        else:
            self.assertFalse(
                any(arg.startswith("gce.instance_dir=") for arg in start_cmd)
            )
            self.assertEqual(stop_calls, [])
            mock_atexit.register.assert_not_called()

    @parameterized.expand(
        [
            ("invocation", True),
            ("session", False),
        ]
    )
    async def test_wait_failure_teardown_gated_by_lifetime(
        self, lifetime: str, expect_stop: bool
    ) -> None:
        stop_called = False

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            nonlocal stop_called
            del kwargs
            if "gce" in cmd_args and "start" in cmd_args:
                return _cmd_out(
                    stdout=json.dumps(
                        {"name": "wait-fail-vm", "sshPort": 45680}
                    ),
                    stderr="Creating GCE instance 'wait-fail-vm'...\n",
                )
            if "target" in cmd_args and "wait" in cmd_args:
                return _cmd_out(
                    stderr="timed out", return_code=1, was_timeout=True
                )
            if "gce" in cmd_args and "stop" in cmd_args:
                stop_called = True
            return _cmd_out()

        flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                lifetime,
                "--temporary-gce-name",
                "wait-fail-vm",
            ]
        )
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            ok = await manager.start(
                self.exec_env,
                resolve_target_ip=mock.AsyncMock(return_value=None),
            )

        self.assertFalse(ok)
        self.assertEqual(stop_called, expect_stop)

    @parameterized.expand(
        [
            (
                "serializable_user_error_with_stderr_progress",
                json.dumps(
                    {
                        "type": "user",
                        "message": "gce.project is not configured; run ffx config set gce.project",
                        "code": 1,
                    }
                ),
                "Reusing existing GCE image...\nCreating GCE instance...\n",
                "gce.project is not configured; run ffx config set gce.project",
                ("Reusing existing GCE image", '"type"'),
            ),
            (
                "serializable_user_error_empty_stderr",
                json.dumps(
                    {
                        "type": "user",
                        "message": "SSH key not found; run gcert",
                        "code": 1,
                    }
                ),
                "",
                "SSH key not found; run gcert",
                ('"type"',),
            ),
            (
                "nested_user_error_json",
                json.dumps(
                    {"user_error": {"message": "nested envelope error message"}}
                ),
                "",
                "nested envelope error message",
                ('"user_error"',),
            ),
            (
                "stderr_fallback",
                "",
                "Permission denied (publickey) while establishing SSH tunnel\n",
                "Permission denied (publickey)",
                (),
            ),
        ]
    )
    async def test_start_failure_surfaces_error_detail(
        self,
        _name: str,
        start_stdout: str,
        start_stderr: str,
        expected_detail: str,
        forbidden_substrings: Sequence[str],
    ) -> None:
        flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "session",
                "--temporary-gce-name",
                "err-detail-vm",
            ]
        )
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                return_value=_cmd_out(
                    stdout=start_stdout, stderr=start_stderr, return_code=1
                ),
            ),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            ok = await manager.start(
                self.exec_env,
                resolve_target_ip=mock.AsyncMock(return_value=None),
            )

        self.assertFalse(ok)
        warnings = _extract_warnings(self.recorder)
        matching = [w for w in warnings if expected_detail in w]
        self.assertTrue(matching, warnings)
        for forbidden in forbidden_substrings:
            for warning in matching:
                self.assertNotIn(forbidden, warning)

    @parameterized.expand(
        [
            (
                "running_vm_normal_exit",
                "Instance 'existing-vm' is already running in zone 'us-central1-a'.\n"
                "Establishing local SSH tunnel to 'existing-vm' (us-central1-a)...\n",
                _cmd_out(
                    stdout=json.dumps({"name": "existing-vm", "sshPort": 45678})
                ),
                _cmd_out(),
                True,
            ),
            (
                "stopped_vm_normal_exit",
                "Starting existing stopped instance 'existing-vm' in zone 'us-central1-a'...\n"
                "Establishing local SSH tunnel to 'existing-vm' (us-central1-a)...\n",
                _cmd_out(
                    stdout=json.dumps({"name": "existing-vm", "sshPort": 45678})
                ),
                _cmd_out(),
                True,
            ),
            (
                "running_vm_tunnel_timeout_with_metadata",
                "Instance 'existing-vm' is already running in zone 'us-central1-a'.\n"
                "Establishing local SSH tunnel to 'existing-vm' (us-central1-a)...\n",
                _cmd_out(return_code=-15, was_timeout=True),
                _cmd_out(),
                False,
            ),
            (
                "running_vm_wait_failure",
                "Instance 'existing-vm' is already running in zone 'us-central1-a'.\n",
                _cmd_out(
                    stdout=json.dumps({"name": "existing-vm", "sshPort": 45678})
                ),
                _cmd_out(return_code=1, stderr="wait failed"),
                False,
            ),
            (
                "running_vm_unparseable_json",
                "Instance 'existing-vm' is already running in zone 'us-central1-a'.\n",
                _cmd_out(stdout="not-json", return_code=0),
                _cmd_out(),
                False,
            ),
        ]
    )
    async def test_invocation_reused_existing_vm_never_calls_gce_stop(
        self,
        _name: str,
        start_stderr: str,
        start_base_output: command.CommandOutput,
        wait_output: command.CommandOutput,
        expect_start_ok: bool,
    ) -> None:
        """Invocation mode NEVER calls `ffx gce stop` on a reused pre-existing VM."""
        stop_called = False
        events_order: list[str] = []

        with tempfile.TemporaryDirectory(
            prefix="fxtest-gce-reused-"
        ) as real_dir:
            mock_tempdir = _make_tempdir_mock(real_dir)
            mock_tempdir.cleanup.side_effect = lambda: events_order.append(
                "cleanup"
            )

            async def fake_run_command(
                *cmd_args: str, **kwargs: typing.Any
            ) -> command.CommandOutput:
                nonlocal stop_called
                if "gce" in cmd_args and "start" in cmd_args:
                    on_event = kwargs.get("on_event")
                    if on_event is not None:
                        on_event(
                            command.StderrEvent(
                                text=start_stderr.encode("utf-8")
                            )
                        )
                    with open(
                        os.path.join(real_dir, "proj_zone_existing-vm.json"),
                        "w",
                        encoding="utf-8",
                    ) as f:
                        json.dump(
                            {
                                "instance_name": "existing-vm",
                                "pid": 99999,
                                "ssh_port": 45678,
                            },
                            f,
                        )
                    return _cmd_out(
                        stdout=start_base_output.stdout,
                        stderr=start_stderr,
                        return_code=start_base_output.return_code,
                        was_timeout=start_base_output.was_timeout,
                    )
                if "target" in cmd_args and "wait" in cmd_args:
                    return wait_output
                if "gce" in cmd_args and "stop" in cmd_args:
                    stop_called = True
                return _cmd_out()

            flags = args.parse_args(
                [
                    "--temporary-target-backend",
                    "gce",
                    "--temporary-target-lifetime",
                    "invocation",
                    "--temporary-gce-name",
                    "existing-vm",
                ]
            )
            manager = gce.GceTargetManager(
                flags, self.recorder, asyncio.Event()
            )

            def record_terminate_tunnels(_d: str | None) -> Sequence[int]:
                events_order.append("terminate_tunnels")
                return (99999,)

            with (
                mock.patch.object(
                    execution,
                    "run_command",
                    autospec=True,
                    side_effect=fake_run_command,
                ),
                mock.patch.object(
                    gce, "tempfile", autospec=True, spec_set=True
                ) as mock_tempfile,
                mock.patch.object(
                    gce, "atexit", autospec=True, spec_set=True
                ) as mock_atexit,
                mock.patch.object(
                    gce,
                    "terminate_recorded_tunnels",
                    autospec=True,
                    side_effect=record_terminate_tunnels,
                ) as mock_terminate_tunnels,
                mock.patch.dict(os.environ, {}, clear=False),
            ):
                mock_tempfile.TemporaryDirectory.return_value = mock_tempdir
                ok = await manager.start(
                    self.exec_env,
                    resolve_target_ip=mock.AsyncMock(return_value=None),
                )
                self.assertEqual(ok, expect_start_ok)
                if ok:
                    self.assertIsNotNone(manager.invocation_state)
                    assert manager.invocation_state is not None
                    self.assertTrue(manager.invocation_state.reused_existing)
                    self.assertFalse(manager.invocation_state.teardown_on_exit)
                    await manager.teardown()

            self.assertFalse(stop_called)
            self.assertIsNone(manager.invocation_state)
            mock_terminate_tunnels.assert_called_once_with(real_dir)
            self.assertSequenceEqual(
                events_order, ["terminate_tunnels", "cleanup"]
            )
            mock_atexit.register.assert_called_once()
            mock_atexit.unregister.assert_called_once()

    @parameterized.expand(
        [
            (
                "auto_generated_tunnel_failure",
                [],
                _cmd_out(
                    stderr="Creating GCE instance...\nSSH tunnel failed",
                    return_code=1,
                ),
                False,
                True,
                True,
            ),
            (
                "auto_generated_cancelled_during_start",
                [],
                None,
                True,
                True,
                True,
            ),
            (
                "explicit_name_early_conflict_no_stop",
                ["--temporary-gce-name", "existing-vm"],
                _cmd_out(
                    stdout=json.dumps(
                        {
                            "type": "user",
                            "message": "Instance 'existing-vm' is in transitional state 'STAGING'.",
                            "code": 1,
                        }
                    ),
                    return_code=1,
                ),
                False,
                False,
                False,
            ),
            (
                "explicit_name_post_creation_failure_stops",
                ["--temporary-gce-name", "new-explicit-vm"],
                _cmd_out(
                    stderr="Creating GCE instance 'new-explicit-vm'...\nEstablishing local SSH tunnel...\nSSH failed",
                    return_code=1,
                ),
                False,
                True,
                True,
            ),
            (
                "explicit_name_timeout_after_creation_stops",
                ["--temporary-gce-name", "timeout-after-create"],
                _cmd_out(
                    stderr="Creating GCE instance 'timeout-after-create'...\n",
                    return_code=-15,
                    was_timeout=True,
                ),
                False,
                True,
                True,
            ),
            (
                "explicit_name_timeout_before_creation_no_stop",
                ["--temporary-gce-name", "timeout-before-create"],
                _cmd_out(return_code=-15, was_timeout=True),
                False,
                False,
                False,
            ),
        ]
    )
    async def test_invocation_partial_start_failure_timeout_and_cancel_cleanup(
        self,
        _name: str,
        extra_args: list[str],
        start_output: command.CommandOutput | None,
        raise_cancel: bool,
        expect_stop: bool,
        expect_atexit: bool,
    ) -> None:
        events_order: list[str] = []
        stop_cmds: list[tuple[str, ...]] = []
        mock_tempdir = _make_tempdir_mock("/tmp/fxtest-gce-partial")
        mock_tempdir.cleanup.side_effect = lambda: events_order.append(
            "cleanup"
        )

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            if "gce" in cmd_args and "start" in cmd_args:
                if raise_cancel:
                    raise asyncio.CancelledError()
                assert start_output is not None
                return start_output
            if "gce" in cmd_args and "stop" in cmd_args:
                events_order.append("stop")
                stop_cmds.append(cmd_args)
            return _cmd_out()

        flags = args.parse_args(
            [
                "--temporary-target-backend",
                "gce",
                "--temporary-target-lifetime",
                "invocation",
                *extra_args,
            ]
        )
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.object(
                gce, "tempfile", autospec=True, spec_set=True
            ) as mock_tempfile,
            mock.patch.object(
                gce, "atexit", autospec=True, spec_set=True
            ) as mock_atexit,
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            mock_tempfile.TemporaryDirectory.return_value = mock_tempdir
            if raise_cancel:
                with self.assertRaises(asyncio.CancelledError):
                    await manager.start(
                        self.exec_env,
                        resolve_target_ip=mock.AsyncMock(return_value=None),
                    )
                await manager.teardown()
            else:
                ok = await manager.start(
                    self.exec_env,
                    resolve_target_ip=mock.AsyncMock(return_value=None),
                )
                self.assertFalse(ok)

        if expect_stop:
            self.assertEqual(len(stop_cmds), 1)
            self.assertIn(
                "gce.instance_dir=/tmp/fxtest-gce-partial", stop_cmds[0]
            )
            self.assertSequenceEqual(events_order, ["stop", "cleanup"])
        else:
            self.assertEqual(stop_cmds, [])
            self.assertSequenceEqual(events_order, ["cleanup"])

        if expect_atexit:
            mock_atexit.register.assert_called_once()
            mock_atexit.unregister.assert_called_once()
        else:
            mock_atexit.register.assert_not_called()

    @parameterized.expand(
        [
            (
                "auto_generated_terminates_before_stop",
                [],
                None,
                None,
                ["start_terminated", "start_exited", "stop", "cleanup"],
                1,
            ),
            (
                "explicit_name_streams_creating_stderr_before_metadata_arms_stop",
                ["--temporary-gce-name", "explicit-cancel-vm"],
                b"Creating GCE instance 'explicit-cancel-vm' (n2-standard-4) in zone 'us-central1-a'...\n",
                None,
                [
                    "stderr_streamed",
                    "start_terminated",
                    "start_exited",
                    "stop",
                    "cleanup",
                ],
                1,
            ),
            (
                "explicit_name_drains_creating_stderr_on_cancel_arms_stop",
                ["--temporary-gce-name", "explicit-drain-vm"],
                None,
                b"Creating GCE instance 'explicit-drain-vm' (n2-standard-4) in zone 'us-central1-a'...\n",
                [
                    "start_terminated",
                    "stderr_drained",
                    "start_exited",
                    "stop",
                    "cleanup",
                ],
                1,
            ),
            (
                "explicit_name_streams_reused_existing_never_stops",
                ["--temporary-gce-name", "existing-cancel-vm"],
                b"Instance 'existing-cancel-vm' is already running in zone 'us-central1-a'.\n",
                None,
                [
                    "stderr_streamed",
                    "start_terminated",
                    "start_exited",
                    "cleanup",
                ],
                0,
            ),
            (
                "explicit_name_cancelled_before_creation_no_stop",
                ["--temporary-gce-name", "pre-create-cancel-vm"],
                b"Reusing existing GCE image 'fuchsia-image-abc'...\n",
                None,
                [
                    "stderr_streamed",
                    "start_terminated",
                    "start_exited",
                    "cleanup",
                ],
                0,
            ),
        ]
    )
    async def test_gce_start_cancel_terminates_subprocess_and_tracks_streamed_stderr(
        self,
        _name: str,
        extra_args: list[str],
        pre_cancel_stderr: bytes | None,
        drain_stderr: bytes | None,
        expected_order: list[str],
        expected_stop_count: int,
    ) -> None:
        """Cancellation terminates & awaits `ffx gce start`, tracking creation from streamed stderr without metadata."""
        events_order: list[str] = []
        stop_cmds: list[tuple[str, ...]] = []
        start_running = asyncio.Event()
        terminated = asyncio.Event()
        real_run_command = execution.run_command

        with tempfile.TemporaryDirectory(prefix="fxtest-gce-seq-") as real_dir:
            mock_tempdir = _make_tempdir_mock(real_dir)
            mock_tempdir.cleanup.side_effect = lambda: events_order.append(
                "cleanup"
            )

            mock_async_cmd = mock.create_autospec(
                command.AsyncCommand, instance=True
            )
            mock_async_cmd._done_iterating = False
            mock_async_cmd._runner_task = None

            def on_terminate() -> None:
                events_order.append("start_terminated")
                terminated.set()

            mock_async_cmd.terminate.side_effect = on_terminate

            async def fake_run_to_completion(
                callback: typing.Callable[[command.CommandEvent], None]
                | None = None,
            ) -> command.CommandOutput:
                if not terminated.is_set():
                    if pre_cancel_stderr is not None and callback is not None:
                        callback(command.StderrEvent(text=pre_cancel_stderr))
                        events_order.append("stderr_streamed")
                    start_running.set()
                    await asyncio.Future()
                await asyncio.sleep(0.02)
                if drain_stderr is not None and callback is not None:
                    callback(command.StderrEvent(text=drain_stderr))
                    events_order.append("stderr_drained")
                events_order.append("start_exited")
                mock_async_cmd._done_iterating = True
                return _cmd_out(return_code=-15)

            mock_async_cmd.run_to_completion.side_effect = (
                fake_run_to_completion
            )

            async def dispatch_run_command(
                *cmd_args: str, **kwargs: typing.Any
            ) -> command.CommandOutput | None:
                if "gce" in cmd_args and "start" in cmd_args:
                    return await real_run_command(*cmd_args, **kwargs)
                if "gce" in cmd_args and "stop" in cmd_args:
                    events_order.append("stop")
                    stop_cmds.append(cmd_args)
                return _cmd_out()

            flags = args.parse_args(
                [
                    "--temporary-target-backend",
                    "gce",
                    "--temporary-target-lifetime",
                    "invocation",
                    *extra_args,
                ]
            )
            manager = gce.GceTargetManager(
                flags, self.recorder, asyncio.Event()
            )

            with (
                mock.patch.object(
                    command.AsyncCommand,
                    "create",
                    autospec=True,
                    return_value=mock_async_cmd,
                ),
                mock.patch.object(
                    execution,
                    "run_command",
                    autospec=True,
                    side_effect=dispatch_run_command,
                ),
                mock.patch.object(
                    gce, "tempfile", autospec=True, spec_set=True
                ) as mock_tempfile,
                mock.patch.object(gce, "atexit", autospec=True, spec_set=True),
                mock.patch.dict(os.environ, {}, clear=False),
            ):
                mock_tempfile.TemporaryDirectory.return_value = mock_tempdir

                async def run_and_teardown() -> None:
                    try:
                        await manager.start(
                            self.exec_env,
                            resolve_target_ip=mock.AsyncMock(return_value=None),
                        )
                    finally:
                        await asyncio.shield(manager.teardown())

                task = asyncio.create_task(run_and_teardown())
                await asyncio.wait_for(start_running.wait(), timeout=2.0)
                # Verify no metadata file was written to gce.instance_dir.
                self.assertFalse(gce.has_gce_instance_metadata(real_dir))
                task.cancel()
                with self.assertRaises(asyncio.CancelledError):
                    await task

            self.assertEqual(len(stop_cmds), expected_stop_count)
            self.assertSequenceEqual(events_order, expected_order)

    async def test_teardown_cancelled_mid_stop_preserves_state(self) -> None:
        flags = args.parse_args(["--temporary-target-backend", "gce"])
        manager = gce.GceTargetManager(flags, self.recorder, asyncio.Event())
        mock_tempdir = _make_tempdir_mock("/tmp/fxtest-gce-cancel-stop")
        state = gce.GceInvocationState(
            instance_name="cancel-stop-vm",
            instance_dir=mock_tempdir,
            exec_env=self.exec_env,
            teardown_on_exit=True,
            reused_existing=False,
            atexit_registered=True,
        )
        manager._invocation_state = state

        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=asyncio.CancelledError(),
            ),
            mock.patch.object(
                gce, "atexit", autospec=True, spec_set=True
            ) as mock_atexit,
        ):
            with self.assertRaises(asyncio.CancelledError):
                await manager.teardown()

            self.assertIs(manager.invocation_state, state)
            self.assertTrue(state.teardown_on_exit)
            self.assertTrue(state.atexit_registered)
            mock_tempdir.cleanup.assert_not_called()
            mock_atexit.unregister.assert_not_called()

    @parameterized.expand(
        [
            (
                "explicit_gce_backend_flag",
                ["--temporary-target-backend", "gce"],
                False,
                False,
                {},
                "",
                [],
                True,
                "127.0.0.1",
            ),
            (
                "started_gce_target_true",
                [],
                True,
                False,
                {},
                "",
                [],
                False,
                "127.0.0.1",
            ),
            (
                "started_emu_target_never_binds_loopback",
                [],
                False,
                True,
                {"FUCHSIA_NODENAME": "session-gce-vm"},
                "",
                [],
                True,
                None,
            ),
            (
                "plain_followup_matches_nodename_env",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "session-gce-vm"},
                "",
                [],
                True,
                "127.0.0.1",
            ),
            (
                "plain_followup_matches_loopback_addr_env",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "127.0.0.1:41234"},
                "",
                [],
                True,
                "127.0.0.1",
            ),
            (
                "plain_followup_matches_serial_env",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "GC-SESSION123"},
                "",
                [],
                True,
                "127.0.0.1",
            ),
            (
                "plain_followup_matches_default_target",
                [],
                False,
                False,
                {},
                "session-gce-vm\n",
                [],
                True,
                "127.0.0.1",
            ),
            (
                "plain_followup_matches_single_active_device",
                [],
                False,
                False,
                {},
                "",
                [
                    {
                        "nodename": "session-gce-vm",
                        "rcs_state": "Y",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                True,
                "127.0.0.1",
            ),
            (
                "plain_followup_local_emulator_never_binds_loopback",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "fuchsia-emulator"},
                "",
                [],
                True,
                None,
            ),
            (
                "plain_followup_local_emulator_port_never_binds_loopback",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "127.0.0.1:49999"},
                "",
                [],
                True,
                None,
            ),
            (
                "plain_followup_physical_hardware_never_binds_loopback",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "fuchsia-5254-0063-5e7a"},
                "",
                [],
                True,
                None,
            ),
            (
                "plain_followup_dead_gce_pid_ignored",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "session-gce-vm"},
                "",
                [],
                False,
                None,
            ),
            (
                "plain_followup_matches_runtime_guest_nodename",
                [],
                False,
                False,
                {"FUCHSIA_NODENAME": "fuchsia-4201-0a80-0002"},
                "",
                [
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "rcs_state": "Y",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                True,
                "127.0.0.1",
            ),
            (
                "default_rcs_down_gce_vm_defers_to_sole_active_non_gce_device",
                [],
                False,
                False,
                {},
                "session-gce-vm\n",
                [
                    {
                        "nodename": "fuchsia-emulator",
                        "rcs_state": "Y",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 55555}],
                    }
                ],
                True,
                None,
            ),
        ]
    )
    async def test_resolve_package_server_bind_address(
        self,
        _name: str,
        cli_args: list[str],
        started_gce_target: bool,
        started_emu_target: bool,
        env_vars: dict[str, str],
        default_target_stdout: str,
        active_devices: list[dict[str, typing.Any]],
        live_gce_instance: bool,
        expected_address: str | None,
    ) -> None:
        state_home = os.path.join(self.temp_dir, "xdg-state")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir, exist_ok=True)
        with open(
            os.path.join(gce_dir, "proj_us-central1-a_session-gce-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                {
                    "instance_name": "session-gce-vm",
                    "project": "proj",
                    "zone": "us-central1-a",
                    "pid": os.getpid() if live_gce_instance else 99999999,
                    "ssh_port": 41234,
                    "serial_number": "GC-SESSION123",
                },
                f,
            )

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            if "default" in cmd_args and "get" in cmd_args:
                return _cmd_out(stdout=default_target_stdout)
            return _cmd_out()

        flags = args.parse_args(cli_args)
        patched_env = {
            "XDG_STATE_HOME": state_home,
            "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "xdg-config"),
            "HOME": self.temp_dir,
            **env_vars,
        }
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.object(
                gce,
                "is_pid_running",
                autospec=True,
                return_value=live_gce_instance,
            ),
            mock.patch.dict(os.environ, patched_env, clear=True),
        ):
            resolved = await gce.resolve_package_server_bind_address(
                self.exec_env,
                self.recorder,
                flags,
                started_gce_target=started_gce_target,
                started_emu_target=started_emu_target,
                get_active_devices=mock.AsyncMock(return_value=active_devices),
            )

        self.assertEqual(resolved, expected_address)

    async def test_resolve_package_server_bind_address_respects_custom_ffx_config_instance_dir(
        self,
    ) -> None:
        custom_dir = os.path.join(self.temp_dir, "custom-gce-instances")
        os.makedirs(custom_dir)
        with open(
            os.path.join(custom_dir, "proj_zone_custom-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                {
                    "instance_name": "custom-vm",
                    "pid": os.getpid(),
                    "ssh_port": 42222,
                },
                f,
            )
        with open(
            os.path.join(self.out_dir, "ffx-config.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump({"gce": {"instance_dir": custom_dir}}, f)

        flags = args.parse_args([])
        with (
            mock.patch.object(
                execution, "run_command", autospec=True
            ) as mock_run,
            mock.patch.dict(
                os.environ,
                {
                    "HOME": self.temp_dir,
                    "XDG_STATE_HOME": os.path.join(
                        self.temp_dir, "empty-state"
                    ),
                    "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "empty-cfg"),
                    "FUCHSIA_NODENAME": "custom-vm",
                },
                clear=True,
            ),
        ):
            resolved = await gce.resolve_package_server_bind_address(
                self.exec_env,
                self.recorder,
                flags,
            )

        self.assertEqual(resolved, "127.0.0.1")
        mock_run.assert_not_awaited()

    @parameterized.expand(
        [
            (
                "gce_instance_name_and_port_binds_loopback_addr",
                {
                    "nodename": "session-gce-vm",
                    "serial": "GC-SESSION123",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                },
                True,
                "127.0.0.1:41234",
            ),
            (
                "gce_instance_name_without_serial_binds_loopback_addr",
                {
                    "nodename": "session-gce-vm",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                },
                True,
                "127.0.0.1:41234",
            ),
            (
                "gce_guest_nodename_with_matching_serial_binds_loopback_addr",
                {
                    "nodename": "fuchsia-4201-0a80-0002",
                    "serial": "GC-SESSION123",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                },
                True,
                "127.0.0.1:41234",
            ),
            (
                "gce_mismatched_port_keeps_nodename",
                {
                    "nodename": "session-gce-vm",
                    "serial": "GC-SESSION123",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 49999}],
                },
                True,
                "session-gce-vm",
            ),
            (
                "non_gce_emulator_same_port_keeps_nodename",
                {
                    "nodename": "fuchsia-emulator",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                },
                True,
                "fuchsia-emulator",
            ),
            (
                "dead_gce_pid_keeps_nodename",
                {
                    "nodename": "session-gce-vm",
                    "serial": "GC-SESSION123",
                    "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                },
                False,
                "session-gce-vm",
            ),
            (
                "non_gce_hardware_keeps_nodename",
                {
                    "nodename": "fuchsia-5254-0063-5e7a",
                    "addresses": [{"ip": "fe80::1", "ssh_port": 22}],
                },
                True,
                "fuchsia-5254-0063-5e7a",
            ),
        ]
    )
    def test_resolve_active_device_target(
        self,
        _name: str,
        device: dict[str, typing.Any],
        live_gce_instance: bool,
        expected_target: str | None,
    ) -> None:
        state_home = os.path.join(self.temp_dir, "xdg-state")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir)
        with open(
            os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(
                {
                    "instance_name": "session-gce-vm",
                    "pid": os.getpid(),
                    "ssh_port": 41234,
                    "serial_number": "GC-SESSION123",
                },
                f,
            )

        with (
            mock.patch.dict(
                os.environ,
                {
                    "HOME": self.temp_dir,
                    "XDG_STATE_HOME": state_home,
                    "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "empty-cfg"),
                },
                clear=True,
            ),
            mock.patch.object(
                gce,
                "is_pid_running",
                autospec=True,
                return_value=live_gce_instance,
            ),
        ):
            self.assertEqual(
                gce.resolve_active_device_target(self.exec_env, device),
                expected_target,
            )

    @parameterized.expand(
        [
            ("nested_true", True, True),
            ("nested_false", False, False),
            ("nested_absent", None, None),
            ("nested_invalid_type", "true", None),
        ]
    )
    def test_read_active_gce_instances_nested_virtualization(
        self,
        _name: str,
        raw_value: typing.Any,
        expected: bool | None,
    ) -> None:
        gce_dir = os.path.join(self.temp_dir, "gce-nested")
        os.makedirs(gce_dir)
        payload: dict[str, typing.Any] = {
            "instance_name": "nested-vm",
            "pid": os.getpid(),
            "ssh_port": 41234,
        }
        if raw_value is not None:
            payload["enable_nested_virtualization"] = raw_value
        with open(
            os.path.join(gce_dir, "proj_zone_nested-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(payload, f)

        active = gce.read_active_gce_instances(gce_dir)
        self.assertEqual(
            active,
            (
                gce.GceInstanceMetadata(
                    instance_name="nested-vm",
                    pid=os.getpid(),
                    ssh_port=41234,
                    enable_nested_virtualization=expected,
                ),
            ),
        )

    @parameterized.expand(
        [
            ("enabled_forwards_flag", True),
            ("disabled_overrides_ffx_config", False),
            ("unset_defers_to_ffx_config", None),
        ]
    )
    async def test_start_forwards_enable_nested_virtualization_flag(
        self, _name: str, enable_nested: bool | None
    ) -> None:
        calls: list[tuple[str, ...]] = []

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            calls.append(cmd_args)
            if "gce" in cmd_args and "start" in cmd_args:
                return _cmd_out(
                    stdout=json.dumps(
                        {
                            "name": "nested-vm",
                            "sshPort": 45678,
                            "enableNestedVirtualization": bool(enable_nested),
                        }
                    ),
                    stderr="Creating GCE instance 'nested-vm' in zone 'us-central1-a'...\n",
                )
            return _cmd_out()

        cli = [
            "--temporary-target-backend",
            "gce",
            "--temporary-target-lifetime",
            "session",
            "--temporary-gce-name",
            "nested-vm",
        ]
        if enable_nested is True:
            cli.append("--temporary-gce-nested-virtualization")
        elif enable_nested is False:
            cli.append("--no-temporary-gce-nested-virtualization")

        manager = gce.GceTargetManager(
            args.parse_args(cli), self.recorder, asyncio.Event()
        )
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.dict(os.environ, {}, clear=False),
        ):
            ok = await manager.start(
                self.exec_env,
                resolve_target_ip=mock.AsyncMock(return_value=None),
            )

        self.assertTrue(ok)
        start_calls = [c for c in calls if "gce" in c and "start" in c]
        self.assertEqual(len(start_calls), 1)
        start_cmd = start_calls[0]
        if enable_nested is True:
            self.assertIn("--enable-nested-virtualization", start_cmd)
            self.assertNotIn(
                "gce.enable_nested_virtualization=false", start_cmd
            )
        elif enable_nested is False:
            self.assertNotIn("--enable-nested-virtualization", start_cmd)
            self.assertIn("--config", start_cmd)
            self.assertIn("gce.enable_nested_virtualization=false", start_cmd)
            self.assertLess(
                start_cmd.index("gce.enable_nested_virtualization=false"),
                start_cmd.index("gce"),
            )
        else:
            self.assertNotIn("--enable-nested-virtualization", start_cmd)
            self.assertNotIn(
                "gce.enable_nested_virtualization=false", start_cmd
            )

    @parameterized.expand(
        [
            (
                "flag_disabled_skips_guard",
                False,
                False,
                "session-gce-vm",
                "",
                "",
                [],
                "true\n",
                None,
                None,
            ),
            (
                "flag_unset_with_ffx_config_true_fails",
                None,
                False,
                "session-gce-vm",
                "",
                "",
                [],
                "true\n",
                "disabled",
                "gce.enable_nested_virtualization",
            ),
            (
                "flag_unset_with_ffx_config_string_true_fails",
                None,
                False,
                "session-gce-vm",
                "",
                "",
                [],
                '"true"\n',
                "disabled",
                "gce.enable_nested_virtualization",
            ),
            (
                "flag_unset_with_ffx_config_false_allowed",
                None,
                False,
                "session-gce-vm",
                "",
                "",
                [],
                "false\n",
                None,
                None,
            ),
            (
                "nested_true_allowed",
                True,
                True,
                "session-gce-vm",
                "",
                "",
                [],
                "false\n",
                None,
                None,
            ),
            (
                "nested_false_via_env_fails",
                True,
                False,
                "127.0.0.1:41234",
                "",
                "",
                [],
                "false\n",
                "disabled",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "nested_unknown_via_default_fails",
                True,
                None,
                "",
                "",
                "session-gce-vm",
                [],
                "false\n",
                "unknown",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "nested_false_via_single_active_device_fails",
                True,
                False,
                "",
                "",
                "",
                [
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                "false\n",
                "disabled",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "nested_false_via_runtime_nodename_env_fails",
                True,
                False,
                "fuchsia-4201-0a80-0002",
                "",
                "",
                [
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                "false\n",
                "disabled",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "default_absent_from_list_matches_single_active_device",
                True,
                False,
                "",
                "",
                "direct-ip-or-stale-default",
                [
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                "false\n",
                "disabled",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "fuchsia_device_addr_env_matches_single_active_device",
                True,
                False,
                "",
                "192.0.2.1:22",
                "",
                [
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    }
                ],
                "false\n",
                "disabled",
                "--temporary-gce-nested-virtualization",
            ),
            (
                "non_gce_default_present_in_list_allowed",
                True,
                False,
                "",
                "",
                "reachable-non-gce",
                [
                    {
                        "nodename": "reachable-non-gce",
                        "addresses": [{"ip": "192.0.2.1", "ssh_port": 22}],
                    },
                    {
                        "nodename": "fuchsia-4201-0a80-0002",
                        "serial": "GC-SESSION123",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 41234}],
                    },
                ],
                "false\n",
                None,
                None,
            ),
            (
                "non_gce_target_allowed",
                True,
                False,
                "fuchsia-emulator",
                "",
                "",
                [
                    {
                        "nodename": "fuchsia-emulator",
                        "addresses": [{"ip": "127.0.0.1", "ssh_port": 55555}],
                    }
                ],
                "false\n",
                None,
                None,
            ),
        ]
    )
    async def test_check_active_gce_nested_virtualization(
        self,
        _name: str,
        request_nested: bool | None,
        vm_nested: bool | None,
        env_nodename: str,
        env_device_addr: str,
        default_target_stdout: str,
        active_devices: list[dict[str, typing.Any]],
        ffx_config_nested_stdout: str,
        expected_error_state: str | None,
        expected_source: str | None,
    ) -> None:
        state_home = os.path.join(self.temp_dir, "xdg-state-guard")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir, exist_ok=True)
        payload: dict[str, typing.Any] = {
            "instance_name": "session-gce-vm",
            "pid": os.getpid(),
            "ssh_port": 41234,
            "serial_number": "GC-SESSION123",
        }
        if vm_nested is not None:
            payload["enable_nested_virtualization"] = vm_nested
        with open(
            os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
            "w",
            encoding="utf-8",
        ) as f:
            json.dump(payload, f)

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            if "default" in cmd_args and "get" in cmd_args:
                return _cmd_out(stdout=default_target_stdout)
            if (
                "config" in cmd_args
                and "get" in cmd_args
                and "gce.enable_nested_virtualization" in cmd_args
            ):
                return _cmd_out(stdout=ffx_config_nested_stdout)
            return _cmd_out()

        if request_nested is True:
            cli: list[str] = ["--temporary-gce-nested-virtualization"]
        elif request_nested is False:
            cli = ["--no-temporary-gce-nested-virtualization"]
        else:
            cli = []
        patched_env = {
            "XDG_STATE_HOME": state_home,
            "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "xdg-cfg-guard"),
            "HOME": self.temp_dir,
        }
        if env_nodename:
            patched_env["FUCHSIA_NODENAME"] = env_nodename
        if env_device_addr:
            patched_env["FUCHSIA_DEVICE_ADDR"] = env_device_addr

        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.dict(os.environ, patched_env, clear=True),
        ):
            err = await gce.check_active_gce_nested_virtualization(
                self.exec_env,
                self.recorder,
                args.parse_args(cli),
                get_active_devices=mock.AsyncMock(return_value=active_devices),
            )

        if expected_error_state is None:
            self.assertIsNone(err)
        else:
            assert err is not None
            assert expected_source is not None
            self.assertIn("session-gce-vm", err)
            self.assertIn(expected_error_state, err)
            self.assertIn(expected_source, err)
            self.assertIn("fx ffx gce stop session-gce-vm", err)
            self.assertIn("fx -t <target>", err)

    async def test_default_rcs_down_gce_vm_matches_sole_active_gce_vm(
        self,
    ) -> None:
        """Default pointing at an RCS-down GCE VM matches the sole RCS-active GCE VM."""
        state_home = os.path.join(self.temp_dir, "xdg-state-two-vms")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir, exist_ok=True)
        for name, port, serial, nested in (
            ("nested-rcs-down", 41111, "GC-DOWN", True),
            ("plain-rcs-up", 42222, "GC-UP", False),
        ):
            with open(
                os.path.join(gce_dir, f"proj_zone_{name}.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": name,
                        "pid": os.getpid(),
                        "ssh_port": port,
                        "serial_number": serial,
                        "enable_nested_virtualization": nested,
                    },
                    f,
                )

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            if "default" in cmd_args and "get" in cmd_args:
                return _cmd_out(stdout="nested-rcs-down\n")
            return _cmd_out()

        active_devices = [
            {
                "nodename": "fuchsia-4201-0a80-0009",
                "serial": "GC-UP",
                "addresses": [{"ip": "127.0.0.1", "ssh_port": 42222}],
            }
        ]
        patched_env = {
            "XDG_STATE_HOME": state_home,
            "XDG_CONFIG_HOME": os.path.join(self.temp_dir, "xdg-cfg-two-vms"),
            "HOME": self.temp_dir,
        }
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.dict(os.environ, patched_env, clear=True),
        ):
            err = await gce.check_active_gce_nested_virtualization(
                self.exec_env,
                self.recorder,
                args.parse_args(["--temporary-gce-nested-virtualization"]),
                get_active_devices=mock.AsyncMock(return_value=active_devices),
            )
            bind_addr = await gce.resolve_package_server_bind_address(
                self.exec_env,
                self.recorder,
                args.parse_args([]),
                get_active_devices=mock.AsyncMock(return_value=active_devices),
            )

        assert err is not None
        self.assertIn("plain-rcs-up", err)
        self.assertNotIn("nested-rcs-down", err)
        self.assertEqual(bind_addr, "127.0.0.1")

    @parameterized.expand(
        [
            ("non_gce_host_zero_subprocesses", None, False),
            ("all_nested_host_zero_subprocesses", True, False),
            ("default_non_nested_gce_skips_target_discovery", False, True),
        ]
    )
    async def test_check_active_gce_nested_virtualization_avoids_target_discovery(
        self,
        _name: str,
        vm_nested: bool | None,
        expect_config_get: bool,
    ) -> None:
        state_home = os.path.join(self.temp_dir, f"xdg-state-{_name}")
        gce_dir = os.path.join(
            state_home, "Fuchsia", "ffx", "shared", "gce_instances"
        )
        os.makedirs(gce_dir, exist_ok=True)
        if vm_nested is not None:
            with open(
                os.path.join(gce_dir, "proj_zone_session-gce-vm.json"),
                "w",
                encoding="utf-8",
            ) as f:
                json.dump(
                    {
                        "instance_name": "session-gce-vm",
                        "pid": os.getpid(),
                        "ssh_port": 41234,
                        "serial_number": "GC-SESSION123",
                        "enable_nested_virtualization": vm_nested,
                    },
                    f,
                )

        seen_commands: list[tuple[str, ...]] = []

        async def fake_run_command(
            *cmd_args: str, **kwargs: typing.Any
        ) -> command.CommandOutput:
            del kwargs
            seen_commands.append(cmd_args)
            if (
                "config" in cmd_args
                and "get" in cmd_args
                and "gce.enable_nested_virtualization" in cmd_args
            ):
                return _cmd_out(stdout="false\n")
            raise AssertionError(f"unexpected command: {cmd_args}")

        mock_get_devices = mock.AsyncMock(return_value=[])
        patched_env = {
            "XDG_STATE_HOME": state_home,
            "XDG_CONFIG_HOME": os.path.join(self.temp_dir, f"xdg-cfg-{_name}"),
            "HOME": self.temp_dir,
        }
        with (
            mock.patch.object(
                execution,
                "run_command",
                autospec=True,
                side_effect=fake_run_command,
            ),
            mock.patch.dict(os.environ, patched_env, clear=True),
        ):
            err = await gce.check_active_gce_nested_virtualization(
                self.exec_env,
                self.recorder,
                args.parse_args([]),
                get_active_devices=mock_get_devices,
            )

        self.assertIsNone(err)
        mock_get_devices.assert_not_awaited()
        if expect_config_get:
            self.assertEqual(len(seen_commands), 1)
            self.assertIn("gce.enable_nested_virtualization", seen_commands[0])
        else:
            self.assertEqual(seen_commands, [])


if __name__ == "__main__":
    unittest.main()
