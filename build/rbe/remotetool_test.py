#!/usr/bin/env fuchsia-vendored-python
# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path
from typing import Any
from unittest import mock

from build.auth import auth_env
from build.rbe import cl_utils, rbe_profile, reclient, remotetool


class DictionaryDiffTests(unittest.TestCase):
    def test_empty(self) -> None:
        left: dict[Any, Any] = dict()
        right: dict[Any, Any] = dict()
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, dict())
        self.assertEqual(d.right_only, dict())
        self.assertEqual(d.value_diffs, dict())
        self.assertEqual(d.matches, dict())
        self.assertEqual(list(d.report()), [])

    def test_left_only(self) -> None:
        left = {"a": 1}
        right: dict[Any, Any] = dict()
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, left)
        self.assertEqual(d.right_only, dict())
        self.assertEqual(d.value_diffs, dict())
        self.assertEqual(d.matches, dict())
        self.assertIn("left only", list(d.report())[0])

    def test_right_only(self) -> None:
        left: dict[Any, Any] = dict()
        right = {"b": 2}
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, dict())
        self.assertEqual(d.right_only, right)
        self.assertEqual(d.value_diffs, dict())
        self.assertEqual(d.matches, dict())
        self.assertIn("right only", list(d.report())[0])

    def test_matches(self) -> None:
        left = {"e": 5}
        right = left
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, dict())
        self.assertEqual(d.right_only, dict())
        self.assertEqual(d.value_diffs, dict())
        self.assertEqual(d.matches, right)
        self.assertEqual(list(d.report()), [])

    def test_value_diff(self) -> None:
        left = {"c": 3}
        right = {"c": 4}
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, dict())
        self.assertEqual(d.right_only, dict())
        self.assertEqual(d.value_diffs, {"c": (3, 4)})
        self.assertEqual(d.matches, dict())
        self.assertIn("different values", list(d.report())[0])

    def test_mixed(self) -> None:
        left = {"a": 1, "b": 2, "c": 3}
        right = {"b": 2, "c": 4, "d": 4}
        d = remotetool.DictionaryDiff(left, right)
        self.assertEqual(d.left_only, {"a": 1})
        self.assertEqual(d.right_only, {"d": 4})
        self.assertEqual(d.value_diffs, {"c": (3, 4)})
        self.assertEqual(d.matches, {"b": 2})
        self.assertEqual(len(list(d.report())), 3)


class ShowActionResultDiffTests(unittest.TestCase):
    def test_diff_empty(self) -> None:
        left = remotetool.ShowActionResult(
            command=[], platform=dict(), inputs=dict(), output_files=dict()
        )
        diff = left.diff(left)
        self.assertEqual(diff.command_unified_diffs, [])
        self.assertEqual(diff.platform_diffs.left_only, dict())
        self.assertEqual(diff.platform_diffs.right_only, dict())
        self.assertEqual(diff.platform_diffs.value_diffs, dict())
        self.assertEqual(diff.input_diffs.left_only, dict())
        self.assertEqual(diff.input_diffs.right_only, dict())
        self.assertEqual(diff.input_diffs.value_diffs, dict())

    def test_diff_platform(self) -> None:
        left = remotetool.ShowActionResult(
            command=[], platform=dict(), inputs=dict(), output_files=dict()
        )
        right = remotetool.ShowActionResult(
            command=[],
            platform={"xx": "yy"},
            inputs=dict(),
            output_files=dict(),
        )
        diff = left.diff(right)
        self.assertEqual(diff.command_unified_diffs, [])
        self.assertEqual(diff.platform_diffs.left_only, dict())
        self.assertEqual(diff.platform_diffs.right_only, {"xx": "yy"})
        self.assertEqual(diff.platform_diffs.value_diffs, dict())
        self.assertEqual(diff.input_diffs.left_only, dict())
        self.assertEqual(diff.input_diffs.right_only, dict())
        self.assertEqual(diff.input_diffs.value_diffs, dict())

    def test_diff_command(self) -> None:
        left = remotetool.ShowActionResult(
            command=["f", "g"],
            platform=dict(),
            inputs=dict(),
            output_files=dict(),
        )
        right = remotetool.ShowActionResult(
            command=["f", "h"],
            platform=dict(),
            inputs=dict(),
            output_files=dict(),
        )
        diff = left.diff(right)
        self.assertNotEqual(diff.command_unified_diffs, [])
        self.assertEqual(diff.platform_diffs.left_only, dict())
        self.assertEqual(diff.platform_diffs.right_only, dict())
        self.assertEqual(diff.platform_diffs.value_diffs, dict())
        self.assertEqual(diff.input_diffs.left_only, dict())
        self.assertEqual(diff.input_diffs.right_only, dict())
        self.assertEqual(diff.input_diffs.value_diffs, dict())

    def test_diff_platform_with_inputs(self) -> None:
        left = remotetool.ShowActionResult(
            command=[],
            platform=dict(),
            inputs={Path("j.k"): "0123/12"},
            output_files=dict(),
        )
        right = remotetool.ShowActionResult(
            command=[],
            platform=dict(),
            inputs={Path("j.k"): "5678/12"},
            output_files=dict(),
        )
        diff = left.diff(right)
        self.assertEqual(diff.command_unified_diffs, [])
        self.assertEqual(diff.platform_diffs.left_only, dict())
        self.assertEqual(diff.platform_diffs.right_only, dict())
        self.assertEqual(diff.platform_diffs.value_diffs, dict())
        self.assertEqual(diff.input_diffs.left_only, dict())
        self.assertEqual(diff.input_diffs.right_only, dict())
        self.assertEqual(
            diff.input_diffs.value_diffs, {Path("j.k"): ("0123/12", "5678/12")}
        )


class ParseShowActionOutputTests(unittest.TestCase):
    def test_example(self) -> None:
        command = "/usr/bin/env FOO=BAR echo hello world"
        inputs = [
            (Path("path/to/tool"), "1827b1bcd12d0/98"),
            (Path("build/out/obj/intermediate.o"), "bc098af8d8ee/1231"),
        ]
        output_files = [
            (Path("out/dir/lib.a"), "77debacd9001/634"),
            (Path("out/dir/dep.d"), "0efb76111212a/533"),
        ]
        platform = [
            ("OSFamily", "Linux"),
            (
                "container-image",
                "docker://gcr.io/cloud-marketplace/google/debian11@sha256:aaaaaaaaaaaaa5555555555555aaaaaaaaaaaaa555555555",
            ),
        ]
        result = remotetool.ShowActionResult(
            command=shlex.split(command),
            platform={k: v for k, v in platform},
            inputs={k: v for k, v in inputs},
            output_files={k: v for k, v in output_files},
        )
        lines = f"""
Timeout: 1h0m0s
Command
=======
Command Digest: eeeeeefffffffffffffbbbbbbbbbbaaaaaaaaa888888888/8799
	{command}

Platform
========
	{platform[0][0]}={platform[0][1]}
	{platform[1][0]}={platform[1][1]}

Inputs
======
[Root directory digest: 3adf46eb9e1c36bda72009a2a783b188a3c3d3ed48004f4f2cdfc90cbd451acd/248]
{inputs[0][0]}: [File digest: {inputs[0][1]}]
{inputs[1][0]}: [File digest: {inputs[1][1]}]

------------------------------------------------------------------------
Action Result

Exit code: 0

Output Files
============
{output_files[0][0]}, digest: {output_files[0][1]}
{output_files[1][0]}, digest: {output_files[1][1]}

Output Files From Directories
=============================
""".splitlines()
        actual = remotetool.parse_show_action_output(lines)
        self.assertEqual(actual.command, result.command)
        self.assertEqual(actual.platform, result.platform)
        self.assertEqual(actual.inputs, result.inputs)
        self.assertEqual(actual.output_files, result.output_files)
        self.assertEqual(actual, result)

    def test_missing_section(self) -> None:
        with self.assertRaises(remotetool.ParseError):
            remotetool.parse_show_action_output([])


_TEST_CFG = {
    "service": "other.remote.service.com:443",
    "instance": "projects/your-project/instance/default",
}


class ConfigureRemotetoolTests(unittest.TestCase):
    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_configure_explicit_custom_cfg_overrides_service(
        self, mock_load: mock.Mock
    ) -> None:
        mock_load.return_value = rbe_profile.fake(
            rbe_service="grpc://localhost:50051",
            rbe_instance="main",
            remote_exec_root=Path("/test/root"),
            auth_type="none",
        )
        with mock.patch.object(Path, "is_file", return_value=True):
            with mock.patch.object(
                Path,
                "read_text",
                return_value="service=test-service:443\n",
            ):
                tool = remotetool.configure(Path("r.cfg"), env={})
        self.assertEqual(
            tool.config,
            {
                "service": "test-service:443",
                "instance": "main",
            },
        )

    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_configure_prioritizes_profile_over_default_reproxy_cfg(
        self, mock_load: mock.Mock
    ) -> None:
        mock_load.return_value = rbe_profile.fake(
            rbe_service="grpcs://my-rbe.example.com:8980",
            cas_service="grpcs://my-cas.example.com:8981",
            tls_ca_cert="/etc/ssl/certs/my-ca.pem",
            tls_server_name="rbe.internal.example.com",
            rbe_instance="main",
            auth_type="none",
        )
        # Both _REPROXY_CFG and equivalent un-normalized paths resolve to the
        # fallback config and must not override the profile's rbe_service.
        unnormalized_default = (
            remotetool._REPROXY_CFG.parent / "." / remotetool._REPROXY_CFG.name
        )
        for default_cfg in (remotetool._REPROXY_CFG, unnormalized_default):
            tool = remotetool.configure(default_cfg, env={})
            self.assertEqual(
                tool.config,
                {
                    "service": "my-rbe.example.com:8980",
                    "cas_service": "my-cas.example.com:8981",
                    "instance": "main",
                    "tls_ca_cert": "/etc/ssl/certs/my-ca.pem",
                    "tls_server_name": "rbe.internal.example.com",
                },
            )
        custom_env = {"CUSTOM_ENV": "1"}
        with mock.patch.object(
            cl_utils,
            "subprocess_call",
            autospec=True,
            return_value=cl_utils.SubprocessResult(0),
        ) as mock_call:
            tool.run(args=["--operation", "show_action"], env=custom_env)
        cmd = mock_call.call_args.args[0]
        self.assertIn("--cas_service=my-cas.example.com:8981", cmd)
        self.assertIn("--tls_ca_cert=/etc/ssl/certs/my-ca.pem", cmd)
        self.assertIn("--tls_server_name=rbe.internal.example.com", cmd)
        self.assertEqual(mock_call.call_args.kwargs["env"], custom_env)

    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_configure_plaintext_grpc_profile_sets_service_no_security(
        self, mock_load: mock.Mock
    ) -> None:
        mock_load.return_value = rbe_profile.fake(
            rbe_service="grpc://localhost:50051",
            rbe_instance="main",
            auth_type="none",
        )
        tool = remotetool.configure(remotetool._REPROXY_CFG, env={})
        self.assertEqual(
            tool.config,
            {
                "service": "localhost:50051",
                "instance": "main",
                "service_no_security": "true",
            },
        )


class RemotetoolRunTests(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self._resolve_auth_patcher = mock.patch.object(
            auth_env,
            "resolve_build_auth_type",
            return_value=auth_env.AuthType.OAUTH,
        )
        self.mock_resolve_auth = self._resolve_auth_patcher.start()
        self.addCleanup(self._resolve_auth_patcher.stop)

    @property
    def tool(self) -> remotetool.RemoteTool:
        return remotetool.RemoteTool(reproxy_cfg=_TEST_CFG)

    def test_missing_params(self) -> None:
        tool = remotetool.RemoteTool(reproxy_cfg={})
        with self.assertRaises(KeyError):
            tool.run(args=[], env={})

    def test_run_success(self) -> None:
        exit_code = 0
        with (
            mock.patch.object(
                reclient,
                "adc_auth_flags",
                return_value=["--fake_adc_flag"],
            ) as mock_adc_flags,
            mock.patch.object(
                cl_utils,
                "subprocess_call",
                return_value=cl_utils.SubprocessResult(exit_code),
            ) as mock_call,
        ):
            result = self.tool.run(
                args=[
                    "--operation",
                    "show_action",
                    "--digest",
                    "198273aaabbef87/323",
                ],
                env={},
            )
        self.assertEqual(result.returncode, exit_code)
        mock_adc_flags.assert_called_once_with()
        mock_call.assert_called_once()
        cmd = mock_call.call_args.args[0]
        self.assertIn("--fake_adc_flag", cmd)

    def test_run_loas_uses_credential_helper(self) -> None:
        self.mock_resolve_auth.return_value = auth_env.AuthType.LOAS
        with (
            mock.patch.object(
                reclient,
                "gcert_auth_flags",
                return_value=["--fake_gcert_flag_1", "--fake_gcert_flag_2"],
            ) as mock_gcert_flags,
            mock.patch.object(
                cl_utils,
                "subprocess_call",
                return_value=cl_utils.SubprocessResult(0),
            ) as mock_call,
        ):
            self.tool.run(args=["--operation", "show_action"], env={})
        mock_gcert_flags.assert_called_once_with()
        cmd = mock_call.call_args.args[0]
        self.assertIn("--fake_gcert_flag_1", cmd)
        self.assertIn("--fake_gcert_flag_2", cmd)

    def test_run_machine_uses_gce_credentials(self) -> None:
        self.mock_resolve_auth.return_value = auth_env.AuthType.MACHINE
        with (
            mock.patch.object(
                reclient,
                "gce_auth_flags",
                return_value=["--fake_gce_flag"],
            ) as mock_gce_flags,
            mock.patch.object(
                cl_utils,
                "subprocess_call",
                return_value=cl_utils.SubprocessResult(0),
            ) as mock_call,
        ):
            self.tool.run(args=["--operation", "show_action"], env={})
        mock_gce_flags.assert_called_once_with()
        cmd = mock_call.call_args.args[0]
        self.assertIn("--fake_gce_flag", cmd)

    @mock.patch.object(
        reclient,
        "no_auth_flags",
        return_value=("--use_application_default_credentials=false",),
        autospec=True,
    )
    @mock.patch.object(
        cl_utils,
        "subprocess_call",
        return_value=cl_utils.SubprocessResult(0),
        autospec=True,
    )
    def test_run_none_disables_adc_credentials(
        self, mock_call: mock.Mock, mock_no_auth_flags: mock.Mock
    ) -> None:
        self.mock_resolve_auth.return_value = auth_env.AuthType.NONE
        self.tool.run(args=["--operation", "show_action"], env={})
        mock_no_auth_flags.assert_called_once_with()
        cmd = mock_call.call_args.args[0]
        self.assertIn("--use_application_default_credentials=false", cmd)

    @mock.patch.object(
        auth_env,
        "_probe_system_auth_type",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        cl_utils,
        "subprocess_call",
        return_value=cl_utils.SubprocessResult(0),
        autospec=True,
    )
    def test_run_profile_auth_none_skips_auth_probe(
        self, mock_call: mock.Mock, mock_probe: mock.Mock
    ) -> None:
        self._resolve_auth_patcher.stop()
        tool = remotetool.RemoteTool(
            reproxy_cfg={
                "service": "localhost:50051",
                "instance": "main",
                "service_no_security": "true",
            },
            auth_type="none",
        )
        tool.run(args=["--operation", "show_action"], env={})
        mock_probe.assert_not_called()
        cmd = mock_call.call_args.args[0]
        self.assertIn("--service=localhost:50051", cmd)
        self.assertIn("--service_no_security=true", cmd)
        self.assertIn("--service_no_auth=true", cmd)
        self.assertIn("--use_application_default_credentials=false", cmd)
        self.assertIn("--use_gce_credentials=false", cmd)
        self.assertIn("--credentials_helper=", cmd)

    def test_run_failure(self) -> None:
        exit_code = 1
        with mock.patch.object(
            cl_utils,
            "subprocess_call",
            return_value=cl_utils.SubprocessResult(exit_code),
        ) as mock_call:
            with self.assertRaises(subprocess.CalledProcessError):
                self.tool.run(
                    args=[
                        "--operation",
                        "show_action",  # missing '--digest'
                    ],
                    env={},
                )
        mock_call.assert_called_once()

    def test_show_action_uncached(self) -> None:
        exit_code = 0
        action_result = remotetool.ShowActionResult(
            command=[], platform=dict(), inputs=dict(), output_files=dict()
        )
        with tempfile.TemporaryDirectory() as td:
            # Use a temporary directory for the cache, not the real cache dir.
            with mock.patch.object(
                tempfile, "gettempdir", return_value=td
            ) as mock_tempdir:
                with mock.patch.object(
                    cl_utils,
                    "subprocess_call",
                    return_value=cl_utils.SubprocessResult(exit_code),
                ) as mock_call:
                    with mock.patch.object(
                        remotetool,
                        "parse_show_action_output",
                        return_value=action_result,
                    ) as mock_parse:
                        with mock.patch.object(
                            Path, "exists", return_value=False
                        ) as mock_exists:
                            result = self.tool.show_action(
                                digest="0abb771b3198273aaabbef87/323"
                            )
        self.assertEqual(result, action_result)
        mock_tempdir.assert_called_once_with()
        mock_call.assert_called_once()
        mock_parse.assert_called_once()
        mock_exists.assert_called_once_with()

    def test_show_action_cached(self) -> None:
        action_result = remotetool.ShowActionResult(
            command=[], platform=dict(), inputs=dict(), output_files=dict()
        )
        with tempfile.TemporaryDirectory() as td:
            # Use a temporary directory for the cache, not the real cache dir.
            with mock.patch.object(
                tempfile, "gettempdir", return_value=td
            ) as mock_tempdir:
                with mock.patch.object(
                    remotetool,
                    "parse_show_action_output",
                    return_value=action_result,
                ) as mock_parse:
                    with mock.patch.object(
                        Path, "exists", return_value=True
                    ) as mock_exists:
                        with mock.patch.object(
                            Path, "read_text", return_value="\n"
                        ) as mock_read:
                            result = self.tool.show_action(
                                digest="cc8a65a0abb771b3143abbef87/997"
                            )
        self.assertEqual(result, action_result)
        mock_tempdir.assert_called_once_with()
        mock_parse.assert_called_once()
        mock_exists.assert_called_once_with()
        mock_read.assert_called_once_with()

    def test_download_blob(self) -> None:
        exit_code = 0
        with mock.patch.object(
            cl_utils,
            "subprocess_call",
            return_value=cl_utils.SubprocessResult(exit_code),
        ) as mock_call:
            result = self.tool.download_blob(
                path=Path("stash/me/here.txt"),
                digest="17177bbbbe81001bccc/9696",
            )
        mock_call.assert_called_once()
        self.assertEqual(result.returncode, exit_code)

    def test_download_dir(self) -> None:
        exit_code = 0
        with mock.patch.object(
            cl_utils,
            "subprocess_call",
            return_value=cl_utils.SubprocessResult(exit_code),
        ) as mock_call:
            result = self.tool.download_dir(
                path=Path("stash/me/dir"),
                digest="000abe888ecedbb11/6936",
            )
        mock_call.assert_called_once()
        self.assertEqual(result.returncode, exit_code)


class MainTests(unittest.TestCase):
    def test_main_success(self) -> None:
        fake_tool = mock.create_autospec(remotetool.RemoteTool, instance=True)
        fake_tool.run.return_value = cl_utils.SubprocessResult(0)
        env = {"FOO": "bar"}
        argv = ["--operation", "show_action", "--digest", "abc/123"]
        with mock.patch.object(
            remotetool,
            "configure",
            return_value=fake_tool,
        ) as mock_configure:
            rc = remotetool.main(argv, env=env)
        self.assertEqual(rc, 0)
        mock_configure.assert_called_once_with(remotetool._REPROXY_CFG, env=env)
        fake_tool.run.assert_called_once_with(
            argv, env=env, show_command=True, quiet=False
        )

    def test_main_called_process_error(self) -> None:
        fake_tool = mock.create_autospec(remotetool.RemoteTool, instance=True)
        fake_tool.run.side_effect = subprocess.CalledProcessError(
            42, ["remotetool"]
        )
        with mock.patch.object(
            remotetool,
            "configure",
            return_value=fake_tool,
        ):
            rc = remotetool.main(["--operation", "show_action"], env={})
        self.assertEqual(rc, 42)


if __name__ == "__main__":
    unittest.main()
