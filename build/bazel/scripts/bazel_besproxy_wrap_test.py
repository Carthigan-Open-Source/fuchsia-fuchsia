#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for bazel_besproxy_wrap.py."""

import os
import pathlib
import tempfile
import unittest
from unittest import mock

from build.auth import auth_env
from build.bazel.scripts import (
    bazel_besproxy_wrap,
    bazel_invocation,
    build_utils,
)
from build.rbe import rbe_profile
from build.resultstore import related_invocations as rel_inv
from build.resultstore import rs_profile, rsclient


class ShouldWrapWithBesproxyTest(unittest.TestCase):
    def test_empty_env_returns_false(self) -> None:
        self.assertFalse(bazel_besproxy_wrap.should_wrap_with_besproxy({}))

    def test_zero_or_empty_returns_false(self) -> None:
        self.assertFalse(
            bazel_besproxy_wrap.should_wrap_with_besproxy(
                {rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: ""}
            )
        )
        self.assertFalse(
            bazel_besproxy_wrap.should_wrap_with_besproxy(
                {rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "0"}
            )
        )

    def test_set_returns_true(self) -> None:
        self.assertTrue(
            bazel_besproxy_wrap.should_wrap_with_besproxy(
                {rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1"}
            )
        )


class GenerateBesproxyPrefixTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        self.rsclient_bin = rsclient.bin_dir(
            self.fuchsia_dir, build_utils.get_host_tag()
        )
        self.rsclient_bin.mkdir(parents=True)
        (self.rsclient_bin / rsclient.BESPROXY_WRAP_SH).write_text(
            "#!/bin/sh\n"
        )
        (self.rsclient_bin / rsclient.BESPROXY_BIN).write_text("#!/bin/sh\n")
        (self.rsclient_bin / rsclient.RS_BAZEL_SH).write_text("#!/bin/sh\n")
        self.log_dir = self.fuchsia_dir / "logs"
        self.log_dir.mkdir(parents=True)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_default_prefix_with_sink_mode(self) -> None:
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env={auth_env.ENV_RS_AUTH_TYPE: "none"},
            )
        )
        expected = [
            str(self.rsclient_bin / "besproxy-wrap.sh"),
            "--besproxy",
            str(self.rsclient_bin / "besproxy"),
            "--log-dir",
            str(self.log_dir / "besproxy"),
            "--besproxy_options",
            "--cas_backend=remotebuildexecution.googleapis.com:443",
            "--service_no_auth",
            "--bes_sink",
            "--",
            str(self.rsclient_bin / "rs-bazel.sh"),
        ]
        self.assertEqual(res, expected)

    def test_prefix_with_bes_socket(self) -> None:
        env = {
            bazel_invocation.ENV_BAZEL_RBE_SOCKET: "/tmp/rbe.sock",
            bazel_invocation.ENV_BAZEL_BES_SOCKET: "/tmp/bes.sock",
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "resultstore_infra",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        expected = [
            str(self.rsclient_bin / "besproxy-wrap.sh"),
            "--besproxy",
            str(self.rsclient_bin / "besproxy"),
            "--log-dir",
            str(self.log_dir / "besproxy"),
            "--besproxy_options",
            "--cas_backend=remotebuildexecution.googleapis.com:443",
            "--cas_proxy=unix:///tmp/rbe.sock",
            "--cas_tls_server_name=remotebuildexecution.googleapis.com",
            "--service_no_auth",
            "--bes_backend=buildeventservice.googleapis.com:443",
            "--bes_proxy=unix:///tmp/bes.sock",
            "--bes_tls_server_name=buildeventservice.googleapis.com",
            "--",
            str(self.rsclient_bin / "rs-bazel.sh"),
        ]
        self.assertEqual(res, expected)

    def test_prefix_with_resultstore_enabled_without_socket(self) -> None:
        env = {
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "resultstore",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        expected = [
            str(self.rsclient_bin / "besproxy-wrap.sh"),
            "--besproxy",
            str(self.rsclient_bin / "besproxy"),
            "--log-dir",
            str(self.log_dir / "besproxy"),
            "--besproxy_options",
            "--cas_backend=remotebuildexecution.googleapis.com:443",
            "--service_no_auth",
            "--bes_backend=buildeventservice.googleapis.com:443",
            "--bes_tls_server_name=buildeventservice.googleapis.com",
            "--",
            str(self.rsclient_bin / "rs-bazel.sh"),
        ]
        self.assertEqual(res, expected)

    def test_prefix_with_none(self) -> None:
        env = {auth_env.ENV_RS_AUTH_TYPE: "none"}
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        self.assertIn("--service_no_auth", res)

    def test_prefix_with_oauth(self) -> None:
        env = {auth_env.ENV_RS_AUTH_TYPE: "oauth"}
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        self.assertIn("--use_application_default_credentials", res)

    def test_prefix_with_machine(self) -> None:
        env = {auth_env.ENV_RS_AUTH_TYPE: "machine"}
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        self.assertIn("--use_gce_credentials", res)

    def test_prefix_with_loas(self) -> None:
        tag = build_utils.get_host_tag()
        credshelper = auth_env.reclient_credshelper_path(self.fuchsia_dir, tag)
        credshelper.parent.mkdir(parents=True, exist_ok=True)
        credshelper.write_text("#!/bin/sh\n")

        env = {auth_env.ENV_RS_AUTH_TYPE: "loas"}
        res = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        self.assertIn(f"--credentials_helper={credshelper}", res)
        self.assertIn(
            "--credentials_helper_args=--auth_source=automaticAuth --gcert_refresh_timeout=10",
            res,
        )

    @mock.patch.object(
        auth_env,
        "_probe_system_auth_type",
        autospec=True,
        spec_set=True,
    )
    def test_prefix_with_custom_tls_profile(
        self, mock_probe: mock.Mock
    ) -> None:
        profile = rs_profile.fake(
            rs_service="grpcs://rs.example.com:8980",
            cas_service="grpcs://cas.example.com:8981",
            bes_backend="grpcs://bes.example.com:8982",
            cas_tls_server_name="cas.internal.example.com",
            tls_ca_cert="certs/bes-ca.pem",
            auth_type="none",
        )
        env = profile.to_env_dict() | {
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "resultstore",
        }
        res = tuple(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        expected = (
            str(self.rsclient_bin / "besproxy-wrap.sh"),
            "--besproxy",
            str(self.rsclient_bin / "besproxy"),
            "--log-dir",
            str(self.log_dir / "besproxy"),
            "--besproxy_options",
            "--cas_backend=cas.example.com:8981",
            "--cas_tls_server_name=cas.internal.example.com",
            "--service_no_auth",
            f"--tls_ca_cert={self.fuchsia_dir.absolute() / 'certs/bes-ca.pem'}",
            "--bes_backend=bes.example.com:8982",
            "--bes_tls_server_name=bes.example.com",
            "--",
            str(self.rsclient_bin / "rs-bazel.sh"),
        )
        self.assertSequenceEqual(res, expected)
        mock_probe.assert_not_called()

    def test_prefix_with_custom_plaintext_profile(self) -> None:
        profile = rs_profile.fake(
            rs_service="grpc://localhost:1985",
            cas_service="grpc://localhost:50051",
            bes_backend="grpc://localhost:1986",
            auth_type="none",
        )
        env = profile.to_env_dict() | {
            bazel_invocation.ENV_BAZEL_RBE_SOCKET: "/tmp/rbe.sock",
            bazel_invocation.ENV_BAZEL_BES_SOCKET: "/tmp/bes.sock",
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "resultstore",
        }
        res = tuple(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=env,
            )
        )
        expected = (
            str(self.rsclient_bin / "besproxy-wrap.sh"),
            "--besproxy",
            str(self.rsclient_bin / "besproxy"),
            "--log-dir",
            str(self.log_dir / "besproxy"),
            "--besproxy_options",
            "--cas_backend=localhost:50051",
            "--cas_proxy=unix:///tmp/rbe.sock",
            "--service_no_auth",
            "--service_no_security",
            "--bes_backend=localhost:1986",
            "--bes_proxy=unix:///tmp/bes.sock",
            "--",
            str(self.rsclient_bin / "rs-bazel.sh"),
        )
        self.assertSequenceEqual(res, expected)

    def test_prefix_sink_mode_uses_rbe_profile_for_cas(self) -> None:
        # Even if a default ResultStore profile exists on disk, --bes_sink mode
        # (ResultStore disabled) uses the active RbeProfile for CAS settings
        # and RBE auth (matching main_build.py --resultstore=none --tui).
        rs_profiles_dir = (
            self.fuchsia_dir / "build" / "resultstore" / "profiles"
        )
        rs_profiles_dir.mkdir(parents=True)
        (rs_profiles_dir / "default.json").write_text(
            '{"rs_instance": "projects/p/instances/rs", '
            '"cas_instance": "projects/p/instances/cas", '
            '"results_url": "http://rs", "auth_type": "google"}\n',
            encoding="utf-8",
        )

        tls_rbe = rbe_profile.fake(
            rbe_service="grpcs://rbe.example.com:8980",
            cas_service="grpcs://cas.example.com:8981",
            tls_server_name="rbe.internal.example.com",
            tls_ca_cert="certs/rbe-ca.pem",
            auth_type="none",
        )
        tls_res = tuple(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=tls_rbe.to_env_dict()
                | {bazel_invocation.ENV_RESULTSTORE_BAZEL: "0"},
            )
        )
        self.assertSequenceEqual(
            tls_res,
            (
                str(self.rsclient_bin / "besproxy-wrap.sh"),
                "--besproxy",
                str(self.rsclient_bin / "besproxy"),
                "--log-dir",
                str(self.log_dir / "besproxy"),
                "--besproxy_options",
                "--cas_backend=cas.example.com:8981",
                "--cas_tls_server_name=rbe.internal.example.com",
                "--service_no_auth",
                f"--tls_ca_cert={self.fuchsia_dir.absolute() / 'certs/rbe-ca.pem'}",
                "--bes_sink",
                "--",
                str(self.rsclient_bin / "rs-bazel.sh"),
            ),
        )

        # Authenticated RbeProfile with --resultstore=none honors
        # FX_BUILD_RBE_AUTH_TYPE rather than FX_BUILD_RS_AUTH_TYPE=none.
        google_rbe = rbe_profile.fake(auth_type="google")
        oauth_res = tuple(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=google_rbe.to_env_dict()
                | {
                    bazel_invocation.ENV_RESULTSTORE_BAZEL: "0",
                    auth_env.ENV_RBE_AUTH_TYPE: "oauth",
                    auth_env.ENV_RS_AUTH_TYPE: "none",
                },
            )
        )
        self.assertIn("--use_application_default_credentials", oauth_res)
        self.assertNotIn("--service_no_auth", oauth_res)
        self.assertIn("--bes_sink", oauth_res)

    def test_prefix_mixed_schemes_allowed_in_sink_mode_but_rejected_when_forwarding(
        self,
    ) -> None:
        profile = rs_profile.fake(
            rs_service="grpc://localhost:1985",
            cas_service="grpc://localhost:50051",
            bes_backend="grpcs://bes.example.com:8982",
            auth_type="none",
        )
        sink_res = tuple(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                log_dir=self.log_dir,
                env=profile.to_env_dict()
                | {bazel_invocation.ENV_RESULTSTORE_BAZEL: "0"},
            )
        )
        self.assertIn("--cas_backend=localhost:50051", sink_res)
        self.assertIn("--service_no_security", sink_res)
        self.assertIn("--bes_sink", sink_res)
        self.assertFalse(
            any(arg.startswith("--bes_backend=") for arg in sink_res)
        )

        with self.assertRaises(ValueError) as ctx:
            tuple(
                bazel_besproxy_wrap._generate_besproxy_prefix(
                    fuchsia_dir=self.fuchsia_dir,
                    log_dir=self.log_dir,
                    env=profile.to_env_dict()
                    | {bazel_invocation.ENV_RESULTSTORE_BAZEL: "resultstore"},
                )
            )
        self.assertIn("same scheme", str(ctx.exception))

    def test_prefix_invalid_rs_profile_override_propagates_value_error(
        self,
    ) -> None:
        with self.assertRaises(ValueError):
            tuple(
                bazel_besproxy_wrap._generate_besproxy_prefix(
                    fuchsia_dir=self.fuchsia_dir,
                    log_dir=self.log_dir,
                    env={rs_profile.ENV_PROFILE_NAME: "nonexistent"},
                )
            )


class ComposeBesproxyCommandTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        self.log_dir = self.fuchsia_dir / "logs"
        self.log_dir.mkdir(parents=True)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_inactive_returns_original_command(self) -> None:
        cmd = ["bazel", "build", "//..."]
        res = bazel_besproxy_wrap.compose_besproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            log_dir=self.log_dir,
            env={"CUSTOM": "value"},
        )
        self.assertEqual(res.command, cmd)
        self.assertEqual(res.env, {"CUSTOM": "value"})

    def test_active_prepends_generated_prefix(self) -> None:
        cmd = ["bazel", "build", "//src:foo"]
        env = {
            rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1",
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "0",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        res = bazel_besproxy_wrap.compose_besproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            log_dir=self.log_dir,
            env=env,
        )
        expected_prefix = list(
            bazel_besproxy_wrap._generate_besproxy_prefix(
                self.fuchsia_dir, env=env, log_dir=self.log_dir
            )
        )
        self.assertEqual(res.command, expected_prefix + cmd)
        self.assertEqual(res.env, env)

    def test_compose_besproxy_command_removes_pythonpath(self) -> None:
        cmd = ["bazel", "build", "//..."]
        env = {
            "PYTHONPATH": "/usr/local/fuchsia",
            "CUSTOM": "value",
        }
        res = bazel_besproxy_wrap.compose_besproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
        )
        self.assertNotIn("PYTHONPATH", res.env)
        self.assertEqual(res.env["CUSTOM"], "value")


class ParseArgsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        self.log_dir = self.fuchsia_dir / "logs"
        self.log_dir.mkdir(parents=True)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_valid_args_with_command(self) -> None:
        argv = [
            "--fuchsia-dir",
            str(self.fuchsia_dir),
            "--log-dir",
            str(self.log_dir),
            "--",
            "bazel",
            "build",
            ":target",
        ]
        args, cmd = bazel_besproxy_wrap._parse_args(argv)
        self.assertEqual(args.fuchsia_dir, self.fuchsia_dir)
        self.assertEqual(args.log_dir, self.log_dir)
        self.assertEqual(cmd, ["bazel", "build", ":target"])

    def test_missing_command_raises_system_exit(self) -> None:
        with self.assertRaises(SystemExit):
            bazel_besproxy_wrap._parse_args(["--fuchsia-dir", "/tmp"])


class MainTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    @mock.patch.object(os, "execvpe")
    def test_main_delegates_to_execvpe(self, mock_execvpe: mock.Mock) -> None:
        argv = (
            "--fuchsia-dir",
            str(self.fuchsia_dir),
            "--",
            "bazel",
            "version",
        )
        env = {
            "FOO": "bar",
            "PYTHONPATH": "/usr/local/fuchsia",
            rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "0",
        }
        ret = bazel_besproxy_wrap.main(argv, env=env)
        self.assertEqual(ret, 0)
        mock_execvpe.assert_called_once_with(
            "bazel",
            ["bazel", "version"],
            {"FOO": "bar", rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "0"},
        )

    @mock.patch.object(os, "execvpe")
    def test_main_delegates_to_wrapped_when_active(
        self, mock_execvpe: mock.Mock
    ) -> None:
        argv = (
            "--fuchsia-dir",
            str(self.fuchsia_dir),
            "--",
            "bazel",
            "version",
        )
        env = {
            rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1",
            bazel_invocation.ENV_RESULTSTORE_BAZEL: "0",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        ret = bazel_besproxy_wrap.main(argv, env=env)
        self.assertEqual(ret, 0)
        mock_execvpe.assert_called_once()
        called_cmd = mock_execvpe.call_args[0][1]
        self.assertIn("besproxy-wrap.sh", called_cmd[0])

    def test_lineage_options_forwarded_to_besproxy(self) -> None:
        lineage = rel_inv.ParentLineage(
            parent_invocation_id="parent-123",
            parent_action_id="action-456",
            parent_action_ids_file="/path/to/actions.txt",
        )
        env = {
            rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1",
            auth_env.ENV_RS_AUTH_TYPE: "none",
            **lineage.to_environ(),
        }
        wrapped = bazel_besproxy_wrap.compose_besproxy_command(
            ["bazel", "build", "//..."],
            fuchsia_dir=self.fuchsia_dir,
            env=env,
        )
        cmd_str = " ".join(wrapped.command)
        self.assertIn("--parent_invocation_id=parent-123", cmd_str)
        self.assertIn("--parent_action_id=action-456", cmd_str)
        self.assertIn("--parent_action_ids_file=/path/to/actions.txt", cmd_str)

    def test_child_env_sets_parent_build_id_and_clears_action_ids(self) -> None:
        lineage = rel_inv.ParentLineage(
            parent_invocation_id="old-parent-123",
            parent_action_id="action-456",
            parent_action_ids_file="/path/to/actions.txt",
        )
        env = {
            rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1",
            auth_env.ENV_RS_AUTH_TYPE: "none",
            bazel_besproxy_wrap._ENV_RESULTSTORE_INVOCATION_ID: "this-bazel-invocation-999",
            **lineage.to_environ(),
        }
        wrapped = bazel_besproxy_wrap.compose_besproxy_command(
            ["bazel", "build", "//..."],
            fuchsia_dir=self.fuchsia_dir,
            env=env,
        )
        child_lineage = rel_inv.ParentLineage.from_environ(wrapped.env)
        self.assertEqual(
            child_lineage.parent_invocation_id, "this-bazel-invocation-999"
        )
        self.assertIsNone(child_lineage.parent_action_id)
        self.assertIsNone(child_lineage.parent_action_ids_file)


if __name__ == "__main__":
    unittest.main()
