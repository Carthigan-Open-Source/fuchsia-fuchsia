# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import dataclasses
import json
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest
from collections.abc import Callable, Mapping
from typing import Literal
from unittest import mock

import args
import environment
from parameterized import parameterized


def _noop(_tmp: str) -> None:
    pass


def _env_empty_fuchsia_dir(_tmp: str) -> Mapping[str, str]:
    return {"FUCHSIA_DIR": ""}


def _env_missing_fuchsia_dir(tmp: str) -> Mapping[str, str]:
    return {"FUCHSIA_DIR": os.path.join(tmp, "missing")}


def _env_tmp_fuchsia_dir(tmp: str) -> Mapping[str, str]:
    return {"FUCHSIA_DIR": tmp}


def _remove_build_dir_file(tmp: str) -> None:
    os.remove(os.path.join(tmp, ".fx-build-dir"))


def _write_empty_build_dir_file(tmp: str) -> None:
    pathlib.Path(tmp, ".fx-build-dir").write_text("   \n", encoding="utf-8")


def _write_invalid_utf8_build_dir_file(tmp: str) -> None:
    pathlib.Path(tmp, ".fx-build-dir").write_bytes(b"\xff\xfe")


def _remove_build_dir(tmp: str) -> None:
    shutil.rmtree(os.path.join(tmp, "out", "foo"))


def _remove_tests_json(tmp: str) -> None:
    os.remove(os.path.join(tmp, "out", "foo", "tests.json"))


def _remove_disabled_ctf_tests_json(tmp: str) -> None:
    os.remove(os.path.join(tmp, "sdk", "ctf", "disabled_tests.json"))


class TestExecutionEnvironment(unittest.TestCase):
    def _make_test_files(
        self,
        tmp: str,
        real_out_dir: str | None = None,
        out_dir_in_file: str | None = None,
    ) -> str:
        out_dir = (
            os.path.join(tmp, "out", "foo")
            if not real_out_dir
            else real_out_dir
        )
        os.makedirs(out_dir, exist_ok=True)
        with open(
            os.path.join(tmp, ".fx-build-dir"), "w", encoding="utf-8"
        ) as f:
            f.write(out_dir if out_dir_in_file is None else out_dir_in_file)

        for filename in (
            "tests.json",
            "test-list.json",
            "package-repositories.json",
        ):
            with open(os.path.join(out_dir, filename), "a", encoding="utf-8"):
                pass

        sdk_ctf_dir = os.path.join(tmp, "sdk", "ctf")
        os.makedirs(sdk_ctf_dir, exist_ok=True)
        with open(
            os.path.join(sdk_ctf_dir, "disabled_tests.json"),
            "a",
            encoding="utf-8",
        ):
            pass
        return out_dir

    @parameterized.expand(
        [
            ("from_fx_build_dir_file", None, []),
            ("from_fx_build_dir_file_utf8_bom", "bom", []),
            ("from_fx_env_absolute", "abs", []),
            ("from_fx_env_relative", "rel", []),
            ("no_log_flag", None, ["--no-log"]),
        ]
    )
    @mock.patch.object(environment, "subprocess", autospec=True, spec_set=True)
    def test_initialize_from_args_success(
        self,
        _name: str,
        fx_dir_mode: str | None,
        cli_args: list[str],
        mock_subprocess: mock.MagicMock,
    ) -> None:
        mock_subprocess.SubprocessError = subprocess.SubprocessError
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=["fx"], returncode=1, stdout="", stderr=""
        )
        with tempfile.TemporaryDirectory() as tmp:
            if fx_dir_mode in (None, "bom"):
                expected_out = self._make_test_files(tmp)
                if fx_dir_mode == "bom":
                    pathlib.Path(tmp, ".fx-build-dir").write_text(
                        f"{expected_out}\n", encoding="utf-8-sig"
                    )
                fx_env_val = ""
            else:
                expected_out = self._make_test_files(
                    tmp,
                    real_out_dir=os.path.join(tmp, "out", "baz"),
                    out_dir_in_file=os.path.join(tmp, "out", "unused"),
                )
                fx_env_val = (
                    expected_out
                    if fx_dir_mode == "abs"
                    else os.path.join("out", "baz")
                )

            parsed_flags = args.parse_args(cli_args)
            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_DIR": tmp,
                    "FUCHSIA_BUILD_DIR_FROM_FX": fx_env_val,
                    "GEMINI_API_KEY": "test-key",
                },
                clear=True,
            ):
                env = environment.ExecutionEnvironment.initialize_from_args(
                    parsed_flags
                )
                self.assertEqual(env.fuchsia_dir, tmp)
                self.assertEqual(env.out_dir, expected_out)
                self.assertTrue(os.path.isabs(env.out_dir))
                self.assertEqual(
                    env.test_json_file,
                    os.path.join(expected_out, "tests.json"),
                )
                self.assertEqual(env.gemini_api_key, "test-key")
                self.assertIsNone(env.test_list_file)
                self.assertEqual(
                    env.relative_to_root(os.path.join(tmp, "foo", "bar")),
                    os.path.join("foo", "bar"),
                )
                if "--no-log" in cli_args:
                    self.assertIsNone(env.log_file)
                else:
                    assert env.log_file is not None
                    self.assertTrue(env.log_file.startswith(expected_out))
                    self.assertIn("fxtest", env.log_file)

    def test_initialize_create_log_file_false_and_optional_repos(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = self._make_test_files(tmp)
            os.remove(os.path.join(out_dir, "package-repositories.json"))
            existing_log = os.path.join(out_dir, "existing.json.gz")
            with open(existing_log, "w", encoding="utf-8") as f:
                f.write("{}")

            with mock.patch.dict(os.environ, {"FUCHSIA_DIR": tmp}, clear=True):
                env_missing_log = (
                    environment.ExecutionEnvironment.initialize_from_args(
                        args.parse_args([]), create_log_file=False
                    )
                )
                self.assertIsNone(env_missing_log.log_file)
                self.assertIsNone(env_missing_log.package_repositories_file)

                env_existing_log = (
                    environment.ExecutionEnvironment.initialize_from_args(
                        args.parse_args(["--logpath", existing_log]),
                        create_log_file=False,
                    )
                )
                self.assertEqual(env_existing_log.log_file, existing_log)

    @parameterized.expand(
        [
            (
                "empty_fuchsia_dir",
                _noop,
                _env_empty_fuchsia_dir,
                r"FUCHSIA_DIR",
            ),
            (
                "nonexistent_fuchsia_dir",
                _noop,
                _env_missing_fuchsia_dir,
                r"FUCHSIA_DIR",
            ),
            (
                "missing_build_dir_file",
                _remove_build_dir_file,
                _env_tmp_fuchsia_dir,
                r"\.fx-build-dir",
            ),
            (
                "empty_build_dir_file",
                _write_empty_build_dir_file,
                _env_tmp_fuchsia_dir,
                r"Expected build directory path",
            ),
            (
                "invalid_utf8_build_dir_file",
                _write_invalid_utf8_build_dir_file,
                _env_tmp_fuchsia_dir,
                r"Failed to read .*\.fx-build-dir",
            ),
            (
                "missing_build_dir",
                _remove_build_dir,
                _env_tmp_fuchsia_dir,
                r"Expected directory at.*Ensure you have set up your build directory correctly using 'fx set'\.",
            ),
            (
                "missing_tests_json",
                _remove_tests_json,
                _env_tmp_fuchsia_dir,
                r"tests\.json",
            ),
            (
                "missing_disabled_ctf_tests_json",
                _remove_disabled_ctf_tests_json,
                _env_tmp_fuchsia_dir,
                r"disabled_tests\.json",
            ),
        ]
    )
    def test_initialize_from_args_errors(
        self,
        _name: str,
        mutate_fn: Callable[[str], object],
        env_fn: Callable[[str], Mapping[str, str]],
        expected_regex: str,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            self._make_test_files(tmp)
            mutate_fn(tmp)
            with mock.patch.dict(os.environ, env_fn(tmp), clear=True):
                with self.assertRaisesRegex(
                    environment.EnvironmentError, expected_regex
                ):
                    environment.ExecutionEnvironment.initialize_from_args(
                        args.parse_args([])
                    )

    @mock.patch.object(environment, "subprocess", autospec=True, spec_set=True)
    def test_usb_socket_path_and_environ_isolation(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        mock_subprocess.SubprocessError = subprocess.SubprocessError
        mock_run = mock_subprocess.run
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = self._make_test_files(tmp)
            host_tools = os.path.join(out_dir, "host-tools")
            os.makedirs(host_tools)
            ffx_bin = os.path.join(host_tools, "ffx")
            with open(ffx_bin, "w", encoding="utf-8") as f:
                f.write("#!/bin/sh\n")
            os.chmod(ffx_bin, 0o755)

            mock_run.return_value = subprocess.CompletedProcess(
                args=[ffx_bin],
                returncode=0,
                stdout='"/run/user/1000/ffx_usb.sock"\n',
                stderr="",
            )

            with mock.patch.dict(
                os.environ,
                {
                    "FUCHSIA_DIR": tmp,
                    "FUCHSIA_XDG_RUNTIME_DIR_FROM_FX": "/run/user/1000",
                },
                clear=True,
            ):
                env = environment.ExecutionEnvironment.initialize_from_args(
                    args.parse_args([])
                )
                self.assertEqual(
                    env.usb_socket_path, "/run/user/1000/ffx_usb.sock"
                )
                # Process-global os.environ must NOT be mutated!
                self.assertNotIn("XDG_RUNTIME_DIR", os.environ)

                mock_run.assert_called_once()
                call_args, call_kwargs = mock_run.call_args
                self.assertSequenceEqual(
                    call_args[0],
                    [ffx_bin, "config", "get", "connectivity.usb_socket_path"],
                )
                self.assertEqual(
                    call_kwargs["env"]["XDG_RUNTIME_DIR"], "/run/user/1000"
                )
                self.assertEqual(call_kwargs["timeout"], 10)

            # TimeoutExpired and OSError are handled without raising.
            for exc in (
                subprocess.TimeoutExpired(cmd=[ffx_bin], timeout=10),
                OSError("missing binary"),
            ):
                mock_run.reset_mock()
                mock_run.side_effect = exc
                with mock.patch.dict(
                    os.environ, {"FUCHSIA_DIR": tmp}, clear=True
                ):
                    env_err = (
                        environment.ExecutionEnvironment.initialize_from_args(
                            args.parse_args([])
                        )
                    )
                    self.assertIsNone(env_err.usb_socket_path)

            # Skips subprocess.run when --host, --dry, -pr, or explicit --ffx-usb-socket-path.
            mock_run.reset_mock()
            mock_run.side_effect = None
            with mock.patch.dict(os.environ, {"FUCHSIA_DIR": tmp}, clear=True):
                for skip_cli, expected_sock in (
                    (["--host"], None),
                    (["--dry"], None),
                    (["-pr", "log"], None),
                    (
                        ["--ffx-usb-socket-path", "/custom/usb.sock"],
                        "/custom/usb.sock",
                    ),
                ):
                    env_skip = (
                        environment.ExecutionEnvironment.initialize_from_args(
                            args.parse_args(skip_cli)
                        )
                    )
                    self.assertEqual(env_skip.usb_socket_path, expected_sock)
                mock_run.assert_not_called()

    @parameterized.expand(
        [
            (
                "unset_ffx",
                {},
                ["ffx", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "ffx",
                    "target",
                    "list",
                ],
            ),
            (
                "unset_serve",
                {},
                ["serve"],
                ["fx", "--dir", "/fuchsia/out/default", "serve"],
            ),
            (
                "unset_build",
                {},
                ["build", "test"],
                ["fx", "--dir", "/fuchsia/out/default", "build", "test"],
            ),
            ("unset_empty", {}, [], ["fx", "--dir", "/fuchsia/out/default"]),
            (
                "set_ffx",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "ffx",
                    "target",
                    "list",
                ],
            ),
            (
                "set_serve",
                {"FUCHSIA_NODENAME": "dev"},
                ["serve", "-v"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "serve",
                    "-v",
                ],
            ),
            (
                "set_build",
                {"FUCHSIA_NODENAME": "dev"},
                ["build", "test"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "build",
                    "test",
                ],
            ),
            (
                "has_short_flag",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "-t", "other", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "ffx",
                    "-t",
                    "other",
                    "target",
                    "list",
                ],
            ),
            (
                "has_long_flag",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "--target", "other", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "ffx",
                    "--target",
                    "other",
                    "target",
                    "list",
                ],
            ),
            (
                "has_short_equals_flag",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "-t=other", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "ffx",
                    "-t=other",
                    "target",
                    "list",
                ],
            ),
            (
                "has_long_equals_flag",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "--target=other", "target", "list"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "ffx",
                    "--target=other",
                    "target",
                    "list",
                ],
            ),
            (
                "has_global_fx_target",
                {"FUCHSIA_NODENAME": "dev"},
                ["--target=other", "serve"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "--target=other",
                    "serve",
                ],
            ),
            (
                "dash_t_after_double_dash_still_injects_target",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "test", "run", "fuchsia-pkg://foo", "--", "-t", "bar"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "ffx",
                    "test",
                    "run",
                    "fuchsia-pkg://foo",
                    "--",
                    "-t",
                    "bar",
                ],
            ),
            (
                "subcommand_timeout_dash_t_still_injects_target",
                {"FUCHSIA_NODENAME": "dev"},
                ["ffx", "target", "wait", "-t", "10"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "ffx",
                    "target",
                    "wait",
                    "-t",
                    "10",
                ],
            ),
            (
                "fx_shell_tty_dash_t_still_injects_target",
                {"FUCHSIA_NODENAME": "dev"},
                ["shell", "-t", "ls"],
                [
                    "fx",
                    "--dir",
                    "/fuchsia/out/default",
                    "-t",
                    "dev",
                    "shell",
                    "-t",
                    "ls",
                ],
            ),
        ]
    )
    def test_fx_cmd_line(
        self,
        _name: str,
        env_dict: dict[str, str],
        input_args: list[str],
        expected: list[str],
    ) -> None:
        env = environment.ExecutionEnvironment(
            fuchsia_dir="/fuchsia",
            out_dir="/fuchsia/out/default",
            test_json_file="/fuchsia/out/default/tests.json",
            disabled_ctf_tests_file="/fuchsia/sdk/ctf/disabled_tests.json",
        )
        with mock.patch.dict(os.environ, env_dict, clear=True):
            self.assertSequenceEqual(env.fx_cmd_line(*input_args), expected)

    def test_get_most_recent_log(self) -> None:
        """Tests get_most_recent_log with explicit path, stdout option, directories, and missing out_dir."""
        with tempfile.TemporaryDirectory() as tmp:
            explicit_env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=tmp,
                test_json_file=os.path.join(tmp, "tests.json"),
                disabled_ctf_tests_file="",
                log_file="/explicit/fxtest.json.gz",
            )
            self.assertEqual(
                explicit_env.get_most_recent_log(), "/explicit/fxtest.json.gz"
            )

            env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=tmp,
                test_json_file=os.path.join(tmp, "tests.json"),
                disabled_ctf_tests_file="",
                log_file=args.LOG_TO_STDOUT_OPTION,
            )
            with self.assertRaises(environment.EnvironmentError):
                env.get_most_recent_log()

            # A directory matching fxtest-*.json.gz must be ignored.
            impostor_dir = os.path.join(
                tmp, "fxtest-2099-01-01T00:00:00.json.gz"
            )
            os.mkdir(impostor_dir)
            with self.assertRaises(environment.EnvironmentError):
                env.get_most_recent_log()

            older_log = os.path.join(tmp, "fxtest-2026-01-01T00:00:00.json.gz")
            newer_log = os.path.join(tmp, "fxtest-2026-06-01T00:00:00.json.gz")
            for log_path in (older_log, newer_log):
                with open(log_path, "w", encoding="utf-8") as f:
                    f.write("test")
            self.assertEqual(env.get_most_recent_log(), newer_log)

            missing_dir_env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=os.path.join(tmp, "nonexistent_out"),
                test_json_file="",
                disabled_ctf_tests_file="",
                log_file=None,
            )
            with self.assertRaises(environment.EnvironmentError):
                missing_dir_env.get_most_recent_log()

    def test_fx_cmd_line_direct_ffx_and_host_tools(self) -> None:
        """When host-tools binaries exist in out_dir, fx_cmd_line invokes them directly."""
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = self._make_test_files(
                tmp, real_out_dir=os.path.join(tmp, "out", "default")
            )
            host_tools_dir = os.path.join(out_dir, "host-tools")
            os.makedirs(host_tools_dir)

            ffx_bin = os.path.join(host_tools_dir, "ffx")
            ffx_test_bin = os.path.join(host_tools_dir, "ffx-test")
            dldist_bin = os.path.join(host_tools_dir, "dldist")
            test_list_tool_bin = os.path.join(host_tools_dir, "test_list_tool")

            for p in (ffx_bin, ffx_test_bin, dldist_bin, test_list_tool_bin):
                with open(p, "w", encoding="utf-8") as f:
                    f.write("#!/bin/sh\n")
                os.chmod(p, 0o755)

            ffx_tools_path = os.path.join(out_dir, "ffx_tools.json")
            with open(ffx_tools_path, "w", encoding="utf-8") as f:
                f.write('[{"name": "ffx-test"}, {"name": "ffx-repository"}]')

            env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=out_dir,
                test_json_file=os.path.join(out_dir, "tests.json"),
                disabled_ctf_tests_file=os.path.join(
                    tmp, "sdk/ctf/disabled_tests.json"
                ),
            )

            with mock.patch.dict(os.environ, {}, clear=True):
                self.assertSequenceEqual(
                    env.fx_cmd_line(
                        "ffx", "--machine", "json", "target", "list"
                    ),
                    [ffx_bin, "--machine", "json", "target", "list"],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line("ffx", "test", "run", "fuchsia-pkg://foo"),
                    [ffx_bin, "test", "run", "fuchsia-pkg://foo"],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line("ffx", "repository", "publish"),
                    ["fx", "--dir", out_dir, "ffx", "repository", "publish"],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line("dldist", "--needle", "foo"),
                    [dldist_bin, "--needle", "foo"],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line("test_list_tool", "--build-dir", out_dir),
                    [test_list_tool_bin, "--build-dir", out_dir],
                )

            with mock.patch.dict(
                os.environ, {"FUCHSIA_NODENAME": "my-target"}, clear=True
            ):
                self.assertSequenceEqual(
                    env.fx_cmd_line("ffx", "test", "run", "fuchsia-pkg://foo"),
                    [
                        ffx_bin,
                        "-t",
                        "my-target",
                        "test",
                        "run",
                        "fuchsia-pkg://foo",
                    ],
                )
                for explicit_arg in (
                    ["ffx", "-t", "other", "target", "echo"],
                    ["ffx", "-t=other", "target", "echo"],
                    ["ffx", "--target=other", "target", "echo"],
                ):
                    self.assertSequenceEqual(
                        env.fx_cmd_line(*explicit_arg),
                        [ffx_bin, *explicit_arg[1:]],
                    )
                self.assertSequenceEqual(
                    env.fx_cmd_line("ffx", "target", "wait", "-t", "10"),
                    [ffx_bin, "-t", "my-target", "target", "wait", "-t", "10"],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line(
                        "ffx",
                        "test",
                        "run",
                        "fuchsia-pkg://foo",
                        "--",
                        "-t",
                        "x",
                    ),
                    [
                        ffx_bin,
                        "-t",
                        "my-target",
                        "test",
                        "run",
                        "fuchsia-pkg://foo",
                        "--",
                        "-t",
                        "x",
                    ],
                )
                self.assertSequenceEqual(
                    env.fx_cmd_line("dldist", "--needle", "foo"),
                    [dldist_bin, "--needle", "foo"],
                )

            rel_env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=os.path.relpath(out_dir),
                test_json_file=os.path.join(out_dir, "tests.json"),
                disabled_ctf_tests_file=os.path.join(
                    tmp, "sdk/ctf/disabled_tests.json"
                ),
            )
            with mock.patch.dict(os.environ, {}, clear=True):
                self.assertSequenceEqual(
                    rel_env.fx_cmd_line(
                        "ffx", "test", "run", "fuchsia-pkg://foo"
                    ),
                    [ffx_bin, "test", "run", "fuchsia-pkg://foo"],
                )
                self.assertSequenceEqual(
                    rel_env.fx_cmd_line("dldist", "--needle", "foo"),
                    [dldist_bin, "--needle", "foo"],
                )
                # Malformed, non-list, or invalid-UTF-8 ffx_tools.json falls back cleanly to fx.
                for bad_payload in (b"null", b"{invalid", b"\xff\xfe\x00\x00"):
                    pathlib.Path(ffx_tools_path).write_bytes(bad_payload)
                    self.assertSequenceEqual(
                        env.fx_cmd_line("ffx", "repository", "publish"),
                        [
                            "fx",
                            "--dir",
                            out_dir,
                            "ffx",
                            "repository",
                            "publish",
                        ],
                    )

    def test_device_environment_is_frozen(self) -> None:
        dev_env = environment.DeviceEnvironment(
            target_address=environment.NetworkAddress("::1", 8022),
            name="fuchsia-emulator",
            private_key_path="/keys/id_ed25519",
        )
        self.assertEqual(vars(dev_env)["name"], "fuchsia-emulator")
        with self.assertRaises(dataclasses.FrozenInstanceError):
            setattr(
                dev_env,
                "target_address",
                environment.NetworkAddress("::1", 22),
            )

    def test_fx_cmd_line_gce_subtool_direct_and_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = os.path.join(tmp, "out", "default")
            host_tools = os.path.join(out_dir, "host-tools")
            os.makedirs(host_tools)

            ffx_bin = os.path.join(host_tools, "ffx")
            pathlib.Path(ffx_bin).write_text("#!/bin/sh\n", encoding="utf-8")
            os.chmod(ffx_bin, 0o755)

            pathlib.Path(out_dir, "ffx_tools.json").write_text(
                json.dumps([{"name": "ffx-gce"}]),
                encoding="utf-8",
            )

            env = environment.ExecutionEnvironment(
                fuchsia_dir=tmp,
                out_dir=out_dir,
                test_json_file=os.path.join(out_dir, "tests.json"),
                disabled_ctf_tests_file=os.path.join(
                    tmp, "sdk/ctf/disabled_tests.json"
                ),
            )
            gce_args = (
                "ffx",
                "--machine",
                "json",
                "--config",
                "gce.instance_dir=/tmp/gce-iso",
                "gce",
                "start",
                "--name",
                "test-vm",
                "--reuse-image",
            )
            with mock.patch.dict(os.environ, {}, clear=True):
                self.assertSequenceEqual(
                    env.fx_cmd_line(*gce_args),
                    ["fx", "--dir", out_dir, *gce_args],
                )

                ffx_gce_bin = os.path.join(host_tools, "ffx-gce")
                pathlib.Path(ffx_gce_bin).write_text(
                    "#!/bin/sh\n", encoding="utf-8"
                )
                os.chmod(ffx_gce_bin, 0o755)

                self.assertSequenceEqual(
                    env.fx_cmd_line(*gce_args),
                    [ffx_bin, *gce_args[1:]],
                )


class TestTargetAddress(unittest.TestCase):
    @parameterized.expand(
        (
            ("ipv4", "127.0.0.1", 39259, "127.0.0.1:39259"),
            (
                "bracketed_ipv6_with_scope",
                "[fe80::1%eth0]",
                8022,
                "[fe80::1%eth0]:8022",
            ),
            ("unbracketed_ipv6", "fe80::1", 8022, "[fe80::1]:8022"),
            (
                "unbracketed_ipv6_with_scope",
                "fe80::1%eth0",
                8022,
                "[fe80::1%eth0]:8022",
            ),
            ("hostname", "localhost", 8022, "localhost:8022"),
        )
    )
    def test_network_address_ffx_target(
        self,
        _name: str,
        address: str,
        port: int,
        expected: str,
    ) -> None:
        self.assertEqual(
            environment.NetworkAddress(address=address, port=port).ffx_target(),
            expected,
        )

    @parameterized.expand(
        (
            ("empty", ""),
            ("whitespace", "   "),
            ("leading_whitespace", " 127.0.0.1"),
            ("trailing_whitespace", "127.0.0.1 "),
        )
    )
    def test_network_address_rejects_invalid_address(
        self,
        _name: str,
        address: str,
    ) -> None:
        with self.assertRaises(ValueError):
            environment.NetworkAddress(address=address, port=22)

    @parameterized.expand(
        (
            ("port_zero", 0),
            ("port_negative", -1),
            ("port_too_large", 65536),
            ("port_bool_true", True),
            ("port_bool_false", False),
        )
    )
    def test_network_address_rejects_invalid_port(
        self,
        _name: str,
        port: int,
    ) -> None:
        with self.assertRaises(ValueError):
            environment.NetworkAddress(address="127.0.0.1", port=port)

    @parameterized.expand(
        (
            ("usb_cid", "usb", 3, "usb:cid:3"),
            ("usb_cid_zero", "usb", 0, "usb:cid:0"),
            ("vsock_cid", "vsock", 4, "vsock:cid:4"),
        )
    )
    def test_cid_address_ffx_target(
        self,
        _name: str,
        transport: Literal["usb", "vsock"],
        cid: int,
        expected: str,
    ) -> None:
        self.assertEqual(
            environment.CidAddress(
                transport=transport,
                cid=cid,
            ).ffx_target(),
            expected,
        )

    @parameterized.expand(
        (
            ("negative_cid", -1),
            ("bool_true", True),
            ("bool_false", False),
        )
    )
    def test_cid_address_rejects_invalid_cid(
        self,
        _name: str,
        cid: int,
    ) -> None:
        with self.assertRaises(ValueError):
            environment.CidAddress(transport="usb", cid=cid)
