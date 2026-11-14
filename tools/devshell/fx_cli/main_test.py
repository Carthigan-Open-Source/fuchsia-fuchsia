# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for fx_cli.main."""

import io
import json
import os
import pathlib
import platform
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

import main as fx_main


def _locate_scripts_fx() -> pathlib.Path | None:
    resolved_file = pathlib.Path(__file__).resolve()
    test_data_fx = resolved_file.parent.parent / "test_data" / "fx"
    if test_data_fx.is_file():
        return test_data_fx
    for parent in resolved_file.parents:
        candidate = parent / "scripts" / "fx"
        if candidate.is_file():
            return candidate
    env_fdir = os.environ.get("FUCHSIA_DIR")
    if env_fdir:
        candidate = pathlib.Path(env_fdir) / "scripts" / "fx"
        if candidate.is_file():
            return candidate
    return None


class MainTest(unittest.TestCase):
    def setUp(self) -> None:
        env_patcher = mock.patch.dict(os.environ, os.environ.copy(), clear=True)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)

        self._tmp = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self._tmp.name)
        (self.fuchsia_dir / ".fx-root").write_text("", encoding="utf-8")
        reg_dir = self.fuchsia_dir / "tools" / "devshell"
        reg_dir.mkdir(parents=True, exist_ok=True)
        (reg_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "get-src-dir": {
                        "category": "Build",
                        "summary": "print the root of the Fuchsia source tree",
                        "script": "//tools/devshell/host_tools/get_src_dir/get_src_dir.sh",
                    },
                    "my-reg-cmd": {
                        "category": "Other",
                        "summary": "registered command",
                        "script": "//tools/my_reg_cmd.sh",
                    },
                }
            ),
            encoding="utf-8",
        )
        reg_cmd_script = self.fuchsia_dir / "tools" / "my_reg_cmd.sh"
        reg_cmd_script.write_text(
            '#!/bin/bash\necho "ran: $*"\n', encoding="utf-8"
        )
        reg_cmd_script.chmod(0o755)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_parse_global_args_all_options(self) -> None:
        parsed = fx_main.parse_global_args(
            [
                "--dir",
                "out/custom",
                "-t",
                "fuchsia-node",
                "-i",
                "-x",
                "-xx",
                "--no-build",
                "--build",
                "--enable=incremental",
                "--disable",
                "legacy_fastboot",
                "--invoker",
                "ffx_wrapper",
                "my-reg-cmd",
                "--flag",
                "arg1",
            ]
        )
        self.assertEqual(parsed.build_dir, "out/custom")
        self.assertEqual(parsed.target_device, "fuchsia-node")
        self.assertTrue(parsed.iterative)
        self.assertTrue(parsed.trace_x)
        self.assertTrue(parsed.trace_xx)
        self.assertFalse(parsed.no_build)
        self.assertTrue(parsed.force_build)
        self.assertIn(("enable", "incremental"), parsed.feature_flags)
        self.assertIn(("disable", "legacy_fastboot"), parsed.feature_flags)
        self.assertEqual(parsed.invoker, "ffx_wrapper")
        self.assertEqual(parsed.command_name, "my-reg-cmd")
        self.assertSequenceEqual(parsed.command_args, ("--flag", "arg1"))

    def test_parse_global_args_help_flag(self) -> None:
        parsed = fx_main.parse_global_args(["-h", "my-reg-cmd"])
        self.assertEqual(parsed.command_name, "help")
        self.assertSequenceEqual(parsed.command_args, ("my-reg-cmd",))

        parsed_h = fx_main.parse_global_args(["-h"])
        self.assertEqual(parsed_h.command_name, "help")
        self.assertSequenceEqual(parsed_h.command_args, ())

        parsed_h_full = fx_main.parse_global_args(["-h", "--full"])
        self.assertEqual(parsed_h_full.command_name, "help")
        self.assertSequenceEqual(parsed_h_full.command_args, ("--full",))

        with self.assertRaises(fx_main.GlobalArgError) as ctx_empty:
            fx_main.parse_global_args([])
        self.assertIn("Missing command name", str(ctx_empty.exception))
        self.assertTrue(ctx_empty.exception.show_usage)

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.object(
            fx_main, "exec_legacy_fx", autospec=True, return_value=0
        ) as mock_legacy:
            rc1 = fx_main.main(
                ["-h"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
            rc2 = fx_main.main(
                ["-h", "--full"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc1, 0)
        self.assertEqual(rc2, 0)
        self.assertEqual(mock_legacy.call_count, 2)

    def test_is_valid_device_supports_all_vars_sh_formats(self) -> None:
        valid_devices = (
            "serial:EM-C0B2F2D96",
            "id:EM-C0B2F2D96",
            "usb:cid:42",
            "vsock:cid:3",
            "uart:/dev/ttyUSB0",
            "[fe80::7:8%eth-0]",
            "[fe80::7:8%eth0]:5222",
            "192.168.3.1:8022",
            "strut-wind-ahead-turf",
            ":8022",
            ":8122",
        )
        for dev in valid_devices:
            self.assertTrue(
                fx_main.is_valid_device(dev), f"Expected valid device: {dev}"
            )
            parsed = fx_main.parse_global_args(["-t", dev, "my-reg-cmd"])
            self.assertEqual(parsed.target_device, dev)

        invalid_devices = (
            "",
            "invalid device with spaces",
            "AAbbb",
            "aa_bbb",
            ":122333",
        )
        for dev in invalid_devices:
            self.assertFalse(
                fx_main.is_valid_device(dev), f"Expected invalid device: {dev}"
            )

        parsed2 = fx_main.parse_global_args(["--help"])
        self.assertEqual(parsed2.command_name, "help")
        self.assertSequenceEqual(parsed2.command_args, ())

    def test_parse_global_args_rejects_deprecated_d_config_and_invalid_dir(
        self,
    ) -> None:
        with self.assertRaises(fx_main.GlobalArgError) as ctx:
            fx_main.parse_global_args(["-d", "device", "build"])
        self.assertIn("Unknown global argument -d", str(ctx.exception))

        with self.assertRaises(fx_main.GlobalArgError) as ctx_cfg:
            fx_main.parse_global_args(["--config", "my_cfg", "build"])
        self.assertIn(
            "Unknown global argument --config", str(ctx_cfg.exception)
        )

        with self.assertRaises(fx_main.GlobalArgError) as ctx2:
            fx_main.parse_global_args(["--dir", "not_out_dir", "build"])
        self.assertIn(
            "Build directory (--dir BUILD_DIR) must be a subdirectory of",
            str(ctx2.exception),
        )

    def test_fx_reentry_mode(self) -> None:
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        # Missing FX_ENTRY_CMD fails
        with mock.patch.dict(os.environ, {"FX_ENTRY_CMD": ""}, clear=False):
            rc = fx_main.run_fx_reentry(
                self.fuchsia_dir,
                ["get-src-dir"],
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertNotEqual(rc, 0)

        # With FX_ENTRY_CMD set, executes command
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(
            os.environ, {"FX_ENTRY_CMD": "parent-cmd"}, clear=False
        ):
            rc = fx_main.run_fx_reentry(
                self.fuchsia_dir,
                ["get-src-dir"],
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(self.fuchsia_dir))

        # Missing command prints error and returns 1
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(
            os.environ, {"FX_ENTRY_CMD": "parent-cmd"}, clear=False
        ):
            rc_missing = fx_main.run_fx_reentry(
                self.fuchsia_dir,
                [],
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc_missing, 1)
        self.assertIn(
            "ERROR: No command or function specified.", stderr_buf.getvalue()
        )

    def test_direct_dispatch_vs_legacy_fallback(self) -> None:
        # Built-in / registered command dispatches directly without calling legacy fallback
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.object(
            fx_main, "exec_legacy_fx", autospec=True
        ) as mock_legacy:
            rc = fx_main.main(
                ["get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc, 0)
        self.assertEqual(mock_legacy.call_count, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(self.fuchsia_dir))

        # Unmigrated legacy command delegates to scripts/fx-legacy
        legacy_script = self.fuchsia_dir / "tools" / "devshell" / "legacy-cmd"
        legacy_script.write_text("#!/bin/bash\n", encoding="utf-8")
        legacy_script.chmod(0o755)

        with mock.patch.object(
            fx_main, "exec_legacy_fx", autospec=True, return_value=0
        ) as mock_legacy2:
            rc2 = fx_main.main(
                ["--dir", "out/default", "legacy-cmd", "arg1"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc2, 0)
        self.assertEqual(mock_legacy2.call_count, 1)

    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_help_unknown_and_legacy_dispatched_directly(
        self, mock_legacy: mock.MagicMock
    ) -> None:
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_main.main(
            ["help", "nonexistent-command-xyz"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(mock_legacy.call_count, 0)
        self.assertIn(
            "Command nonexistent-command-xyz not found. Try `fx help`",
            stdout_buf.getvalue(),
        )
        self.assertEqual(stderr_buf.getvalue(), "")

    def test_agent_sandbox_check_blocks_sandboxed_execution(self) -> None:
        status_file = self.fuchsia_dir / "proc_status"
        status_file.write_text("Name:\tfx\nSeccomp:\t2\n", encoding="utf-8")

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()

        with mock.patch.dict(
            os.environ,
            {
                "ANTIGRAVITY_AGENT": "1",
                "_FX_PROC_STATUS": str(status_file),
            },
            clear=False,
        ):
            # Non-help command is blocked
            rc = fx_main.main(
                ["get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
            self.assertEqual(rc, 1)
            self.assertIn("BypassSandbox: true", stderr_buf.getvalue())

            # help command is allowed
            stdout_buf_help = io.StringIO()
            stderr_buf_help = io.StringIO()
            with mock.patch.object(
                fx_main, "exec_legacy_fx", autospec=True, return_value=0
            ) as mock_legacy:
                rc_help = fx_main.main(
                    ["help"],
                    fuchsia_dir=self.fuchsia_dir,
                    stdout=stdout_buf_help,
                    stderr=stderr_buf_help,
                )
            self.assertEqual(rc_help, 0)
            self.assertEqual(mock_legacy.call_count, 1)
            self.assertNotIn("BypassSandbox: true", stderr_buf_help.getvalue())

    def _setup_scripts_fx_sandbox(
        self,
        *,
        vars_sh_script: str,
        py3_script: str,
    ) -> pathlib.Path:
        real_fx = _locate_scripts_fx()
        if real_fx is None:
            self.skipTest("Could not locate //scripts/fx in test environment")
        scripts_dir = self.fuchsia_dir / "scripts"
        scripts_dir.mkdir(parents=True, exist_ok=True)
        fx_copy = scripts_dir / "fx"
        shutil.copy2(real_fx, fx_copy)
        fx_copy.chmod(0o755)

        vars_sh = self.fuchsia_dir / "tools" / "devshell" / "lib" / "vars.sh"
        vars_sh.parent.mkdir(parents=True, exist_ok=True)
        vars_sh.write_text(vars_sh_script, encoding="utf-8")

        host_os = "mac" if sys.platform == "darwin" else "linux"
        machine = platform.machine()
        host_cpu = "arm64" if machine in ("aarch64", "arm64") else "x64"
        host_platform = f"{host_os}-{host_cpu}"
        py3_bin = (
            self.fuchsia_dir
            / ("pre" + "built")
            / "third_party"
            / "python3"
            / host_platform
            / "bin"
            / "python3"
        )
        py3_bin.parent.mkdir(parents=True, exist_ok=True)
        py3_bin.write_text(py3_script, encoding="utf-8")
        py3_bin.chmod(0o755)

        (self.fuchsia_dir / ".git").mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".fxsync").mkdir(parents=True, exist_ok=True)
        sync_tool = self.fuchsia_dir / "tools" / "devshell" / "sync"
        sync_tool.parent.mkdir(parents=True, exist_ok=True)
        sync_tool.write_text('#!/bin/bash\necho "ran:sync"\n', encoding="utf-8")
        sync_tool.chmod(0o755)

        main_py = self.fuchsia_dir / "tools" / "devshell" / "fx_cli" / "main.py"
        main_py.parent.mkdir(parents=True, exist_ok=True)
        main_py.write_text("# stub main.py\n", encoding="utf-8")
        return fx_copy

    def test_scripts_fx_python_cli_gate(self) -> None:
        fx_copy = self._setup_scripts_fx_sandbox(
            vars_sh_script='echo "ran:fx-legacy:$*"\nexit 0\n',
            py3_script=(
                "#!/bin/bash\n"
                'echo "ran:python-main:$*"\n'
                'echo "PATH=$PATH"\n'
                'echo "PYCACHE=$PYTHONPYCACHEPREFIX"\n'
            ),
        )
        scripts_dir = fx_copy.parent

        base_env = os.environ | {"_FX_TEST_FUCHSIA_DIR": str(self.fuchsia_dir)}
        base_env.pop("PYTHONPYCACHEPREFIX", None)
        base_env.pop("FUCHSIA_OUT_DIR", None)

        env_off = base_env | {"FX_PYTHON_CLI": "0"}
        res_off = subprocess.run(
            [str(fx_copy), "get-src-dir"],
            cwd=str(self.fuchsia_dir),
            env=env_off,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_off.returncode, 0, msg=res_off.stderr)
        self.assertIn("ran:fx-legacy:get-src-dir", res_off.stdout)

        env_on = base_env | {"FX_PYTHON_CLI": "1"}
        res_on = subprocess.run(
            [str(fx_copy), "get-src-dir"],
            cwd=str(self.fuchsia_dir),
            env=env_on,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_on.returncode, 0, msg=res_on.stderr)
        self.assertIn("ran:sync", res_on.stdout)
        self.assertIn(f"PATH={scripts_dir}:", res_on.stdout)
        self.assertIn(
            f"PYCACHE={self.fuchsia_dir}/out/__pycache__", res_on.stdout
        )
        self.assertIn("ran:python-main:-S", res_on.stdout)
        self.assertIn("main.py get-src-dir", res_on.stdout)

        # //out/... in .fx-build-dir resolves under fuchsia_dir for PYTHONPYCACHEPREFIX
        from_file_dir = self.fuchsia_dir / "out" / "from_file"
        from_file_dir.mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "//out/from_file\n", encoding="utf-8"
        )
        res_ds = subprocess.run(
            [str(fx_copy), "get-src-dir"],
            cwd=str(self.fuchsia_dir),
            env=env_on,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_ds.returncode, 0, msg=res_ds.stderr)
        self.assertIn(f"PYCACHE={from_file_dir}/__pycache__", res_ds.stdout)

    def test_scripts_fx_legacy_fallback_sync_and_synthesized_pycache(
        self,
    ) -> None:
        fx_copy = self._setup_scripts_fx_sandbox(
            vars_sh_script=(
                'echo "LEGACY_PYCACHE=${PYTHONPYCACHEPREFIX-<unset>}"\n'
                'echo "LEGACY_START=${start_time}"\n'
                'echo "ran:fx-legacy:$*"\n'
                "exit 0\n"
            ),
            py3_script=(
                "#!/bin/bash\n"
                'echo "PY3_ARG1=$1"\n'
                'echo "PY3_ARG2=$2"\n'
                'echo "PY3_SYNTH=${_FX_SYNTHESIZED_PYCACHE-}"\n'
                'echo "PY3_PYCACHE=${PYTHONPYCACHEPREFIX-}"\n'
                'echo "PY3_START=${_FX_START_TIME_MICROS-}"\n'
                'if [[ "${3:-}" == "unregistered-cmd" ]]; then\n'
                '  if [[ "${_FX_SYNTHESIZED_PYCACHE:-}" == "1" ]]; then\n'
                "    unset PYTHONPYCACHEPREFIX\n"
                "  fi\n"
                "  unset _FX_SYNTHESIZED_PYCACHE\n"
                "  export _FX_LEGACY_FALLBACK=1\n"
                "  shift 2\n"
                '  exec "${_FX_TEST_FUCHSIA_DIR}/scripts/fx" "$@"\n'
                "fi\n"
            ),
        )

        base_env = os.environ | {"_FX_TEST_FUCHSIA_DIR": str(self.fuchsia_dir)}
        for var in (
            "PYTHONPYCACHEPREFIX",
            "FUCHSIA_OUT_DIR",
            "_FX_SYNTHESIZED_PYCACHE",
            "_FX_LEGACY_FALLBACK",
            "_FX_START_TIME_MICROS",
        ):
            base_env.pop(var, None)

        # Case A: legacy fallback runs sync once, synthesizes pycache, strips it before
        # fallback, and forwards start_time.
        env_a = base_env | {"FX_PYTHON_CLI": "1"}
        res_a = subprocess.run(
            [str(fx_copy), "unregistered-cmd"],
            cwd=str(self.fuchsia_dir),
            env=env_a,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_a.returncode, 0, msg=res_a.stderr)
        lines_a = res_a.stdout.splitlines()
        self.assertEqual(res_a.stdout.count("ran:sync"), 1, res_a.stdout)
        self.assertIn("PY3_ARG1=-S", lines_a)
        self.assertTrue(
            any(
                line.startswith("PY3_ARG2=")
                and line.endswith("/tools/devshell/fx_cli/main.py")
                for line in lines_a
            ),
            lines_a,
        )
        self.assertIn("PY3_SYNTH=1", lines_a)
        self.assertIn("LEGACY_PYCACHE=<unset>", lines_a)
        py3_start = next(
            (
                line.split("=", 1)[1]
                for line in lines_a
                if line.startswith("PY3_START=")
            ),
            "",
        )
        legacy_start = next(
            (
                line.split("=", 1)[1]
                for line in lines_a
                if line.startswith("LEGACY_START=")
            ),
            "",
        )
        self.assertTrue(bool(legacy_start), lines_a)
        self.assertEqual(py3_start, legacy_start)

        # Case B: caller-supplied PYTHONPYCACHEPREFIX clears stale _FX_SYNTHESIZED_PYCACHE.
        env_b = base_env | {
            "FX_PYTHON_CLI": "1",
            "PYTHONPYCACHEPREFIX": "/caller/custom/pycache",
            "_FX_SYNTHESIZED_PYCACHE": "1",
        }
        res_b = subprocess.run(
            [str(fx_copy), "get-src-dir"],
            cwd=str(self.fuchsia_dir),
            env=env_b,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(res_b.returncode, 0, msg=res_b.stderr)
        lines_b = res_b.stdout.splitlines()
        self.assertIn("PY3_PYCACHE=/caller/custom/pycache", lines_b)
        self.assertIn("PY3_SYNTH=", lines_b)

    def test_apply_global_env_clears_ambient_fuchsia_build_dir_on_dir_flag(
        self,
    ) -> None:
        parsed = fx_main.parse_global_args(["--dir", "out/new_dir", "set"])
        with mock.patch.dict(
            os.environ,
            {
                "FUCHSIA_BUILD_DIR": "/stale/out/old_dir",
                "PYTHONPYCACHEPREFIX": "",
                "DEBUGINFOD_URLS": "",
            },
            clear=False,
        ):
            fx_main._apply_global_env(
                self.fuchsia_dir, parsed, ["--dir", "out/new_dir", "set"]
            )
            self.assertNotIn("FUCHSIA_BUILD_DIR", os.environ)
            self.assertEqual(os.environ.get("_FX_BUILD_DIR"), "out/new_dir")
            self.assertEqual(
                os.environ.get("FUCHSIA_BUILD_DIR_FROM_FX"), "out/new_dir"
            )
            self.assertEqual(
                os.environ.get("FX_CACHE_DIR"), str(self.fuchsia_dir / ".fx")
            )
            self.assertIn(
                "https://storage.googleapis.com/fuchsia-artifacts",
                os.environ.get("DEBUGINFOD_URLS", ""),
            )
            self.assertTrue(
                os.environ.get("PYTHONPYCACHEPREFIX", "").endswith(
                    "/__pycache__"
                )
            )

    def test_vendor_command_registry_lookup_log_format(self) -> None:
        vendor_reg_dir = (
            self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        )
        vendor_reg_dir.mkdir(parents=True, exist_ok=True)
        (vendor_reg_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "acme-tool": {
                        "category": "Other",
                        "summary": "acme vendor tool",
                        "script": "//vendor/acme/tools/acme_tool.sh",
                    },
                }
            ),
            encoding="utf-8",
        )
        vendor_script = (
            self.fuchsia_dir / "vendor" / "acme" / "tools" / "acme_tool.sh"
        )
        vendor_script.parent.mkdir(parents=True, exist_ok=True)
        vendor_script.write_text(
            '#!/bin/bash\necho "acme-tool:$*"\n', encoding="utf-8"
        )
        vendor_script.chmod(0o755)

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(
            os.environ, {"FX_OUTPUT_REGISTRY_ACTIONS": "1"}, clear=False
        ):
            rc = fx_main._dispatch_direct_command(
                self.fuchsia_dir,
                "vendor",
                ["acme", "acme-tool", "--arg"],
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
        self.assertEqual(rc, 0)
        self.assertIn(
            "[fx-registry] lookup 'vendor acme acme-tool': found in vendor 'acme' registry (mode=script, script=//vendor/acme/tools/acme_tool.sh)",
            stderr_buf.getvalue(),
        )

    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_trace_flags_dispatch_directly_without_legacy_fallback(
        self, mock_legacy: mock.MagicMock
    ) -> None:
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(os.environ, {}, clear=False):
            os.environ.pop("FUCHSIA_DEVSHELL_VERBOSITY", None)
            rc_x = fx_main.main(
                ["-x", "get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
            self.assertEqual(os.environ.get("FUCHSIA_DEVSHELL_VERBOSITY"), "1")
            self.assertEqual(os.environ.get("FX_ENABLE_SHELL_TRACING"), "true")
            rc_xx = fx_main.main(
                ["-xx", "get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
            self.assertEqual(rc_x, 0)
            self.assertEqual(rc_xx, 0)
            self.assertEqual(mock_legacy.call_count, 0)

            # When falling back to fx-legacy, -x must not pre-set FUCHSIA_DEVSHELL_VERBOSITY=1
            os.environ.pop("FUCHSIA_DEVSHELL_VERBOSITY", None)
            mock_legacy.return_value = 0
            fx_main.main(
                ["-x", "unmigrated-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=stdout_buf,
                stderr=stderr_buf,
            )
            self.assertNotIn("FUCHSIA_DEVSHELL_VERBOSITY", os.environ)

    @mock.patch.object(fx_main, "shutil", autospec=True, spec_set=True)
    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_iterative_mode_missing_inotifywait(
        self, mock_legacy: mock.MagicMock, mock_shutil: mock.MagicMock
    ) -> None:
        mock_shutil.which.return_value = None
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_main.main(
            ["-i", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 1)
        self.assertEqual(mock_legacy.call_count, 0)
        self.assertEqual(os.environ.get("FUCHSIA_FX_ITERATIVE"), "1")
        out_text = stdout_buf.getvalue()
        self.assertIn(str(self.fuchsia_dir), out_text)
        self.assertIn("Missing inotifywait", out_text)
        self.assertIn("Try: sudo apt-get install inotify-tools", out_text)

    @mock.patch.object(fx_main, "subprocess", autospec=True, spec_set=True)
    @mock.patch.object(fx_main, "shutil", autospec=True, spec_set=True)
    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_iterative_mode_batches_events_and_reruns_command(
        self,
        mock_legacy: mock.MagicMock,
        mock_shutil: mock.MagicMock,
        mock_subprocess: mock.MagicMock,
    ) -> None:
        r_fd, w_fd = os.pipe()
        self.addCleanup(lambda: os.close(r_fd))
        os.write(w_fd, b"src/ MODIFY foo.cc\nsrc/ MODIFY bar.cc\n")
        os.close(w_fd)

        fake_proc = mock.create_autospec(subprocess.Popen, instance=True)
        fake_proc.stdout = mock.create_autospec(
            io.BufferedReader, instance=True
        )
        fake_proc.stdout.fileno.return_value = r_fd
        mock_shutil.which.return_value = "/usr/bin/inotifywait"
        mock_subprocess.Popen.return_value = fake_proc
        mock_subprocess.PIPE = subprocess.PIPE
        mock_subprocess.TimeoutExpired = subprocess.TimeoutExpired

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_main.main(
            ["-i", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(mock_legacy.call_count, 0)
        mock_subprocess.Popen.assert_called_once()
        popen_args = mock_subprocess.Popen.call_args.args[0]
        self.assertSequenceEqual(
            popen_args[:4],
            ("inotifywait", "-qrme", "modify", "--exclude"),
        )
        out_lines = stdout_buf.getvalue().splitlines()
        self.assertEqual(
            out_lines.count(str(self.fuchsia_dir)),
            2,
            f"Expected initial run + 1 batched rerun, got: {out_lines}",
        )
        self.assertTrue(any("fx -i get-src-dir" in line for line in out_lines))
        self.assertTrue(any("--- Done in " in line for line in out_lines))

    def test_forwards_sigterm_to_child_process(self) -> None:
        state_file = self.fuchsia_dir / "sig_state.txt"
        sig_script = self.fuchsia_dir / "tools" / "devshell" / "sig_tool.sh"
        sig_script.write_text(
            "#!/bin/bash\n"
            f"trap 'echo GOT_SIGTERM >> \"{state_file}\"; exit 143' TERM\n"
            f'echo "CHILD_PID=$$" > "{state_file}"\n'
            "while true; do sleep 0.05; done\n",
            encoding="utf-8",
        )
        sig_script.chmod(0o755)

        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        data = json.loads(reg_path.read_text(encoding="utf-8"))
        data["sig-tool"] = {
            "category": "Other",
            "summary": "signal test tool",
            "script": "//tools/devshell/sig_tool.sh",
        }
        reg_path.write_text(json.dumps(data), encoding="utf-8")

        main_py_path = pathlib.Path(fx_main.__file__).resolve()
        if main_py_path.is_file():
            pypath_entry = f"{main_py_path.parent}:{main_py_path.parents[3]}"
            cmd_argv = [sys.executable, str(main_py_path), "sig-tool"]
        else:
            archive_path = next(p for p in main_py_path.parents if p.is_file())
            pypath_entry = str(archive_path)
            cmd_argv = [
                sys.executable,
                "-c",
                "import sys, main; sys.exit(main.main(sys.argv[1:]))",
                "sig-tool",
            ]
        existing_pypath = os.environ.get("PYTHONPATH", "")
        new_pypath = (
            f"{pypath_entry}:{existing_pypath}"
            if existing_pypath
            else pypath_entry
        )
        env = os.environ | {
            "_FX_TEST_FUCHSIA_DIR": str(self.fuchsia_dir),
            "_FX_PROC_STATUS": str(self.fuchsia_dir / "nonexistent"),
            "PYTHONPATH": new_pypath,
        }
        env.pop("PYTHONSAFEPATH", None)
        proc = subprocess.Popen(
            cmd_argv,
            cwd=str(self.fuchsia_dir),
            env=env,
        )
        child_pid: int | None = None
        try:
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                if state_file.is_file():
                    text = state_file.read_text(encoding="utf-8")
                    if "CHILD_PID=" in text:
                        first_line = text.splitlines()[0]
                        child_pid = int(first_line.split("=", 1)[1])
                        break
                time.sleep(0.02)
            self.assertIsNotNone(child_pid, "sig-tool did not start in time")

            # Send SIGTERM only to main.py PID (not process group)
            proc.send_signal(signal.SIGTERM)
            proc.wait(timeout=5.0)

            deadline = time.monotonic() + 2.0
            got_sigterm = False
            while time.monotonic() < deadline:
                if "GOT_SIGTERM" in state_file.read_text(encoding="utf-8"):
                    got_sigterm = True
                    break
                time.sleep(0.02)
            self.assertTrue(
                got_sigterm,
                "Expected main.py to forward SIGTERM to child sig-tool process",
            )
            self.assertEqual(proc.returncode, 143)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()
            if child_pid is not None:
                try:
                    os.kill(child_pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass

    def test_parse_global_args_uses_runtime_fuchsia_dir_optional_features(
        self,
    ) -> None:
        lib_dir = self.fuchsia_dir / "tools" / "devshell" / "lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        (lib_dir / "fx-optional-features.sh").write_text(
            "_FX_OPTIONAL_FEATURES_SPEC=(\n"
            '  "runtime_only_feat|disabled|Runtime feature"\n'
            ")\n",
            encoding="utf-8",
        )
        parsed = fx_main.parse_global_args(
            ["--enable=runtime_only_feat", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
        )
        fx_main._apply_global_env(
            self.fuchsia_dir,
            parsed,
            ["--enable=runtime_only_feat", "get-src-dir"],
        )
        self.assertEqual(
            os.environ.get("FUCHSIA_DISABLED_runtime_only_feat"), "0"
        )
        with self.assertRaises(fx_main.GlobalArgError):
            fx_main.parse_global_args(
                ["--enable=incremental", "get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
            )

    def test_is_invoked_by_agent_empty_var_and_custom_agents_txt(self) -> None:
        lib_dir = self.fuchsia_dir / "tools" / "devshell" / "lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        (lib_dir / "agents.txt").write_text(
            "ANTIGRAVITY_AGENT\nCUSTOM_RUNTIME_AGENT\n", encoding="utf-8"
        )
        (lib_dir / "agent_session_ids.txt").write_text("", encoding="utf-8")

        with mock.patch.dict(os.environ, {"ANTIGRAVITY_AGENT": ""}, clear=True):
            self.assertFalse(fx_main._is_invoked_by_agent(self.fuchsia_dir))

        with mock.patch.dict(
            os.environ, {"CUSTOM_RUNTIME_AGENT": "1"}, clear=True
        ):
            self.assertTrue(fx_main._is_invoked_by_agent(self.fuchsia_dir))

    def test_apply_global_env_double_slash_build_dir_pycache(self) -> None:
        from_file = self.fuchsia_dir / "out" / "from_file"
        from_file.mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "//out/from_file\n", encoding="utf-8"
        )
        os.environ.pop("PYTHONPYCACHEPREFIX", None)
        parsed = fx_main.parse_global_args(
            ["get-src-dir"], fuchsia_dir=self.fuchsia_dir
        )
        fx_main._apply_global_env(self.fuchsia_dir, parsed, ["get-src-dir"])
        self.assertEqual(
            os.environ.get("PYTHONPYCACHEPREFIX"),
            f"{from_file}/__pycache__",
        )

        custom_dir = self.fuchsia_dir / "out" / "custom_ds"
        custom_dir.mkdir(parents=True, exist_ok=True)
        os.environ.pop("PYTHONPYCACHEPREFIX", None)
        parsed2 = fx_main.parse_global_args(
            ["--dir", "//out/custom_ds", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
        )
        fx_main._apply_global_env(
            self.fuchsia_dir,
            parsed2,
            ["--dir", "//out/custom_ds", "get-src-dir"],
        )
        self.assertEqual(
            os.environ.get("PYTHONPYCACHEPREFIX"),
            f"{custom_dir}/__pycache__",
        )

    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    @mock.patch.object(fx_main, "_run_iterative", autospec=True, spec_set=True)
    @mock.patch.object(
        fx_main, "_dispatch_direct_command", autospec=True, spec_set=True
    )
    def test_iterative_mode_ctrl_c_initial_and_help(
        self,
        mock_dispatch: mock.MagicMock,
        mock_iterative: mock.MagicMock,
        mock_legacy: mock.MagicMock,
    ) -> None:
        mock_dispatch.return_value = 130
        rc = fx_main.main(
            ["-i", "my-reg-cmd"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc, 130)
        self.assertEqual(mock_iterative.call_count, 0)
        self.assertEqual(mock_legacy.call_count, 0)

        mock_dispatch.return_value = 0
        rc_help = fx_main.main(
            ["-i", "-h", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_help, 0)
        self.assertEqual(mock_iterative.call_count, 0)

        rc_help2 = fx_main.main(
            ["-i", "help", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_help2, 0)
        self.assertEqual(mock_iterative.call_count, 0)

    @mock.patch.object(fx_main, "subprocess", autospec=True, spec_set=True)
    @mock.patch.object(fx_main, "shutil", autospec=True, spec_set=True)
    def test_iterative_mode_ctrl_c_during_rerun(
        self,
        mock_shutil: mock.MagicMock,
        mock_subprocess: mock.MagicMock,
    ) -> None:
        r_fd, w_fd = os.pipe()
        self.addCleanup(lambda: os.close(r_fd))
        os.write(w_fd, b"src/ MODIFY foo.cc\n")

        fake_proc = mock.create_autospec(subprocess.Popen, instance=True)
        fake_proc.stdout = mock.create_autospec(
            io.BufferedReader, instance=True
        )
        fake_proc.stdout.fileno.return_value = r_fd
        mock_shutil.which.return_value = "/usr/bin/inotifywait"
        mock_subprocess.Popen.return_value = fake_proc
        mock_subprocess.PIPE = subprocess.PIPE
        mock_subprocess.TimeoutExpired = subprocess.TimeoutExpired

        try:
            rc = fx_main._run_iterative(
                self.fuchsia_dir,
                "cmd",
                lambda: 130,
                stdout=io.StringIO(),
            )
        finally:
            os.close(w_fd)
        self.assertEqual(rc, 130)

    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_vendor_empty_name_falls_back_to_legacy(
        self, mock_legacy: mock.MagicMock
    ) -> None:
        mock_legacy.return_value = 1
        rc = fx_main.main(
            ["vendor", "", "get-src-dir"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc, 1)
        self.assertEqual(mock_legacy.call_count, 1)

    def test_registered_python_subcommand_no_dash_s_and_pythonpath(
        self,
    ) -> None:
        (self.fuchsia_dir / "fx_subcmd_helper.py").write_text(
            'VAL = "ok_from_tree"\n', encoding="utf-8"
        )
        py_cmd = self.fuchsia_dir / "tools" / "my_py_cmd.py"
        py_cmd.write_text(
            "import sys\n"
            "import fx_subcmd_helper\n"
            'print(f"NO_SITE={sys.flags.no_site}:{fx_subcmd_helper.VAL}")\n',
            encoding="utf-8",
        )
        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_data = json.loads(reg_path.read_text(encoding="utf-8"))
        reg_data["my-py-cmd"] = {
            "category": "Other",
            "summary": "registered python cmd",
            "script": "//tools/my_py_cmd.py",
        }
        reg_path.write_text(json.dumps(reg_data), encoding="utf-8")

        out_buf = io.StringIO()
        err_buf = io.StringIO()
        rc = fx_main.main(
            ["my-py-cmd"],
            fuchsia_dir=self.fuchsia_dir,
            stdout=out_buf,
            stderr=err_buf,
        )
        self.assertEqual(rc, 0, msg=err_buf.getvalue())
        self.assertIn("NO_SITE=0:ok_from_tree", out_buf.getvalue())

    def test_macos_platform_blocked_for_non_help_and_allowed_for_help(
        self,
    ) -> None:
        out_buf = io.StringIO()
        err_buf = io.StringIO()
        with mock.patch.object(fx_main.sys, "platform", "darwin"):
            rc_blocked = fx_main.main(
                ["get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=out_buf,
                stderr=err_buf,
            )
            self.assertEqual(rc_blocked, 1)
            self.assertIn(
                "This tool is no longer supported on macOS per go/fuchsia-on-mac.",
                err_buf.getvalue(),
            )

            out_help = io.StringIO()
            err_help = io.StringIO()
            with mock.patch.object(
                fx_main, "exec_legacy_fx", autospec=True, return_value=0
            ):
                rc_help = fx_main.main(
                    ["help"],
                    fuchsia_dir=self.fuchsia_dir,
                    stdout=out_help,
                    stderr=err_help,
                )
            self.assertEqual(rc_help, 0)

    @mock.patch.object(fx_main, "exec_legacy_fx", autospec=True, spec_set=True)
    def test_legacy_fallback_restores_env_no_fx_caller_no_duplicate_path(
        self, mock_legacy: mock.MagicMock
    ) -> None:
        scripts_dir = str(self.fuchsia_dir / "scripts")
        with mock.patch.dict(
            os.environ,
            {
                "PATH": f"{scripts_dir}:/usr/bin",
                "FUCHSIA_DEVICE_ADDR": "192.0.2.1",
            },
            clear=True,
        ):
            rc_direct = fx_main.main(
                ["get-src-dir"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_direct, 0)
            self.assertNotIn("FX_CALLER", os.environ)
            self.assertEqual(
                os.environ["PATH"].split(":").count(scripts_dir), 1
            )

        with mock.patch.dict(
            os.environ,
            {
                "PATH": f"{scripts_dir}:/usr/bin",
                "FUCHSIA_DEVICE_ADDR": "192.0.2.1",
            },
            clear=True,
        ):
            captured_env: dict[str, str] = {}

            def _capture_env(_fdir: pathlib.Path, _argv: object) -> int:
                captured_env.update(os.environ)
                return 0

            mock_legacy.side_effect = _capture_env
            rc_legacy = fx_main.main(
                ["-t", "my-node", "-xx", "--dir", "out/x", "unmigrated-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_legacy, 0)
            self.assertNotIn("FUCHSIA_NODENAME", captured_env)
            self.assertNotIn("_FX_NODENAME", captured_env)
            self.assertNotIn("FUCHSIA_NODENAME_SET_BY_FX_FLAG", captured_env)
            self.assertNotIn("FUCHSIA_DEVSHELL_VERBOSITY", captured_env)
            self.assertNotIn("_FX_BUILD_DIR", captured_env)
            self.assertEqual(
                captured_env.get("FUCHSIA_DEVICE_ADDR"), "192.0.2.1"
            )
            self.assertEqual(
                captured_env.get("PATH"), f"{scripts_dir}:/usr/bin"
            )

    def test_synthesized_pycache_recomputed_and_stripped_on_fallback(
        self,
    ) -> None:
        from_file = self.fuchsia_dir / "out" / "from_file"
        other_dir = self.fuchsia_dir / "out" / "other"
        env_dir = self.fuchsia_dir / "out" / "env_dir"
        for bdir in (from_file, other_dir, env_dir):
            bdir.mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "//out/from_file\n", encoding="utf-8"
        )
        base_env = {"PATH": os.environ.get("PATH", "")}

        with mock.patch.dict(
            os.environ,
            base_env
            | {
                "PYTHONPYCACHEPREFIX": f"{from_file}/__pycache__",
                "_FX_SYNTHESIZED_PYCACHE": "1",
            },
            clear=True,
        ):
            rc = fx_main.main(
                ["--dir", "out/other", "my-reg-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(rc, 0)
            self.assertEqual(
                os.environ.get("PYTHONPYCACHEPREFIX"),
                f"{other_dir}/__pycache__",
            )
            self.assertNotIn("_FX_SYNTHESIZED_PYCACHE", os.environ)

        with mock.patch.dict(
            os.environ,
            base_env
            | {
                "PYTHONPYCACHEPREFIX": f"{from_file}/__pycache__",
                "_FX_SYNTHESIZED_PYCACHE": "1",
                "FUCHSIA_BUILD_DIR": str(env_dir),
            },
            clear=True,
        ):
            rc = fx_main.main(
                ["my-reg-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(rc, 0)
            self.assertEqual(
                os.environ.get("PYTHONPYCACHEPREFIX"),
                f"{env_dir}/__pycache__",
            )
            self.assertNotIn("_FX_SYNTHESIZED_PYCACHE", os.environ)

        captured_env: dict[str, str] = {}

        def _capture_legacy(_fdir: pathlib.Path, _argv: object) -> int:
            captured_env.update(os.environ)
            return 0

        with mock.patch.dict(
            os.environ,
            base_env
            | {
                "PYTHONPYCACHEPREFIX": f"{from_file}/__pycache__",
                "_FX_SYNTHESIZED_PYCACHE": "1",
            },
            clear=True,
        ):
            with mock.patch.object(
                fx_main,
                "exec_legacy_fx",
                autospec=True,
                spec_set=True,
                side_effect=_capture_legacy,
            ):
                rc = fx_main.main(
                    ["--dir", "out/other", "unregistered-cmd"],
                    fuchsia_dir=self.fuchsia_dir,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            self.assertEqual(rc, 0)
            self.assertNotIn("PYTHONPYCACHEPREFIX", captured_env)
            self.assertNotIn("_FX_SYNTHESIZED_PYCACHE", captured_env)

        # Caller-supplied PYTHONPYCACHEPREFIX without _FX_SYNTHESIZED_PYCACHE is preserved.
        with mock.patch.dict(
            os.environ,
            base_env | {"PYTHONPYCACHEPREFIX": "/caller/custom/pycache"},
            clear=True,
        ):
            rc_direct = fx_main.main(
                ["--dir", "out/other", "my-reg-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=io.StringIO(),
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_direct, 0)
            self.assertEqual(
                os.environ.get("PYTHONPYCACHEPREFIX"), "/caller/custom/pycache"
            )

        captured_env.clear()
        with mock.patch.dict(
            os.environ,
            base_env | {"PYTHONPYCACHEPREFIX": "/caller/custom/pycache"},
            clear=True,
        ):
            with mock.patch.object(
                fx_main,
                "exec_legacy_fx",
                autospec=True,
                spec_set=True,
                side_effect=_capture_legacy,
            ):
                rc_legacy = fx_main.main(
                    ["--dir", "out/other", "unregistered-cmd"],
                    fuchsia_dir=self.fuchsia_dir,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            self.assertEqual(rc_legacy, 0)
            self.assertEqual(
                captured_env.get("PYTHONPYCACHEPREFIX"),
                "/caller/custom/pycache",
            )

    def test_start_time_micros_stripped_on_direct_and_reentry_preserved_on_legacy(
        self,
    ) -> None:
        reg_cmd_script = self.fuchsia_dir / "tools" / "my_reg_cmd.sh"
        reg_cmd_script.write_text(
            '#!/bin/bash\necho "START=${_FX_START_TIME_MICROS-<unset>}"\n',
            encoding="utf-8",
        )
        reg_cmd_script.chmod(0o755)
        base_env = {"PATH": os.environ.get("PATH", "")}

        out_direct = io.StringIO()
        with mock.patch.dict(
            os.environ,
            base_env | {"_FX_START_TIME_MICROS": "1700000000123456"},
            clear=True,
        ):
            rc = fx_main.main(
                ["my-reg-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=out_direct,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc, 0)
            self.assertNotIn("_FX_START_TIME_MICROS", os.environ)
            self.assertIn("START=<unset>", out_direct.getvalue().splitlines())

        out_reentry = io.StringIO()
        with mock.patch.dict(
            os.environ,
            base_env
            | {
                "FX_ENTRY_CMD": "parent-cmd",
                "_FX_START_TIME_MICROS": "1700000000123456",
            },
            clear=True,
        ):
            rc = fx_main.main(
                ["fx-reentry", "my-reg-cmd"],
                fuchsia_dir=self.fuchsia_dir,
                stdout=out_reentry,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc, 0)
            self.assertNotIn("_FX_START_TIME_MICROS", os.environ)
            self.assertIn("START=<unset>", out_reentry.getvalue().splitlines())

        captured_env: dict[str, str] = {}

        def _capture_legacy(_fdir: pathlib.Path, _argv: object) -> int:
            captured_env.update(os.environ)
            return 0

        with mock.patch.dict(
            os.environ,
            base_env | {"_FX_START_TIME_MICROS": "1700000000123456"},
            clear=True,
        ):
            with mock.patch.object(
                fx_main,
                "exec_legacy_fx",
                autospec=True,
                spec_set=True,
                side_effect=_capture_legacy,
            ):
                rc = fx_main.main(
                    ["unregistered-cmd"],
                    fuchsia_dir=self.fuchsia_dir,
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            self.assertEqual(rc, 0)
            self.assertEqual(
                captured_env.get("_FX_START_TIME_MICROS"),
                "1700000000123456",
            )


if __name__ == "__main__":
    unittest.main()
