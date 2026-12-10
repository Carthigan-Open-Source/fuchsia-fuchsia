# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build.resultstore.rsproxy_wrap."""

import pathlib
import tempfile
import unittest
from unittest import mock

from build.auth import auth_env, select_auth_method
from build.resultstore import related_invocations, rs_profile, rsproxy_wrap


class IsResultstoreEnabledTest(unittest.TestCase):
    def test_disabled_by_default(self) -> None:
        self.assertFalse(rsproxy_wrap._is_resultstore_enabled({}))

    def test_disabled_when_zero(self) -> None:
        self.assertFalse(
            rsproxy_wrap._is_resultstore_enabled(
                {rs_profile.ENV_RESULTSTORE_NINJA: "0"}
            )
        )

    def test_enabled_via_env(self) -> None:
        self.assertTrue(
            rsproxy_wrap._is_resultstore_enabled(
                {rs_profile.ENV_RESULTSTORE_NINJA: "1"}
            )
        )

    def test_enabled_via_rs_service(self) -> None:
        self.assertTrue(
            rsproxy_wrap._is_resultstore_enabled(
                {"RS_rs_service": "unix:///tmp/rs.sock"}
            )
        )

    def test_explicit_zero_overrides_rs_service(self) -> None:
        # When ResultStore is enabled only for Bazel, main_build.py exports
        # RS_rs_service from RsProfile alongside FX_INTERNAL_RESULTSTORE_NINJA=0.
        self.assertFalse(
            rsproxy_wrap._is_resultstore_enabled(
                {
                    rs_profile.ENV_RESULTSTORE_NINJA: "0",
                    "RS_rs_service": "resultstore.googleapis.com:443",
                }
            )
        )


class ExtractSubbuildBaseTest(unittest.TestCase):
    def test_default_returns_top(self) -> None:
        self.assertEqual(
            rsproxy_wrap._extract_subbuild_base(["ninja", "target"]), "top"
        )

    def test_separate_c_flag(self) -> None:
        self.assertEqual(
            rsproxy_wrap._extract_subbuild_base(
                ["ninja", "-C", "out/core.x64-release", "target"]
            ),
            "core.x64-release",
        )

    def test_combined_c_flag(self) -> None:
        self.assertEqual(
            rsproxy_wrap._extract_subbuild_base(
                ["ninja", "-Cout/subbuild_arm64", "target"]
            ),
            "subbuild_arm64",
        )


class ResolveAuthTypeTest(unittest.TestCase):
    def setUp(self) -> None:
        super().setUp()
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        auth_env.detect_system_auth_type.cache_clear()
        self.addCleanup(auth_env.detect_system_auth_type.cache_clear)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()
        super().tearDown()

    def test_use_machine_credentials_overrides(self) -> None:
        auth = rsproxy_wrap._resolve_auth_type(
            auth_type=auth_env.AuthType.LOAS,
            use_machine_credentials=True,
            env={},
            fuchsia_dir=self.fuchsia_dir,
        )
        self.assertEqual(auth, auth_env.AuthType.MACHINE)

    def test_explicit_valid_auth(self) -> None:
        for val in (
            auth_env.AuthType.LOAS,
            auth_env.AuthType.OAUTH,
            auth_env.AuthType.MACHINE,
            auth_env.AuthType.NONE,
        ):
            auth = rsproxy_wrap._resolve_auth_type(
                auth_type=val,
                use_machine_credentials=False,
                env={},
                fuchsia_dir=self.fuchsia_dir,
            )
            self.assertEqual(auth, val)

    def test_auto_resolved_from_env(self) -> None:
        env = {auth_env.ENV_RS_AUTH_TYPE: "oauth"}
        auth = rsproxy_wrap._resolve_auth_type(
            auth_type=auth_env.AuthType.AUTO,
            use_machine_credentials=False,
            env=env,
            fuchsia_dir=self.fuchsia_dir,
        )
        self.assertEqual(auth, auth_env.AuthType.OAUTH)

    def test_auto_fallback_to_detect_system_auth_type(self) -> None:
        with mock.patch.object(
            select_auth_method,
            "select_auth_method",
            return_value=select_auth_method.AuthType.LOAS,
        ):
            auth = rsproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env={},
                fuchsia_dir=self.fuchsia_dir,
            )
            self.assertEqual(auth, auth_env.AuthType.LOAS)

    def test_invalid_auth_type_raises(self) -> None:
        with self.assertRaises(ValueError):
            rsproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env={auth_env.ENV_RS_AUTH_TYPE: "invalid_type"},
                fuchsia_dir=self.fuchsia_dir,
            )

    def test_auto_uses_none_when_rs_profile_disables_auth(self) -> None:
        profile = rs_profile.fake(auth_type="none")
        with mock.patch.object(
            select_auth_method, "select_auth_method", autospec=True
        ) as mock_select:
            auth = rsproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env=profile.to_env_dict(),
                fuchsia_dir=self.fuchsia_dir,
            )
        self.assertEqual(auth, auth_env.AuthType.NONE)
        mock_select.assert_not_called()


class ComposeRsproxyCommandTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        self.bin_dir = (
            self.fuchsia_dir / "prebuilt" / "rsclient" / "test-platform" / "bin"
        )
        self.bin_dir.mkdir(parents=True)
        self.log_dir = self.fuchsia_dir / "logs"
        self.log_dir.mkdir()

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_disabled_returns_original_command(self) -> None:
        cmd = ["ninja", "default"]
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env={},
            host_tag="test-platform",
        )
        self.assertEqual(wrapped.command, cmd)

    def test_loas_auth_flags(self) -> None:
        cmd = ["ninja", "default"]
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            auth_env.ENV_RS_AUTH_TYPE: "loas",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            log_dir=self.log_dir,
            host_tag="test-platform",
        )
        self.assertIn("--rsproxy_options", wrapped.command)
        self.assertTrue(any("--cfg=" in x for x in wrapped.command))
        self.assertTrue(
            any("--credentials_helper=" in x for x in wrapped.command)
        )
        self.assertIn(str(self.bin_dir / "rsproxy-wrap.sh"), wrapped.command[0])

    def test_oauth_auth_flags(self) -> None:
        cmd = ["ninja", "default"]
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            auth_env.ENV_RS_AUTH_TYPE: "oauth",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            host_tag="test-platform",
        )
        self.assertTrue(
            any("fuchsia-resultstore.cfg" in x for x in wrapped.command)
        )

    def test_machine_auth_env(self) -> None:
        cmd = ["ninja", "default"]
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            auth_env.ENV_RS_AUTH_TYPE: "machine",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            host_tag="test-platform",
        )
        self.assertEqual(
            wrapped.env.get("RS_use_application_default_credentials"), "false"
        )
        self.assertEqual(wrapped.env.get("RS_use_gce_credentials"), "true")

    def test_unix_service_socket_tls_overrides(self) -> None:
        cmd = ["ninja", "default"]
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            "RS_rs_service": "unix:///tmp/rs.sock",
            "RS_cas_service": "unix:///tmp/cas.sock",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            host_tag="test-platform",
        )
        self.assertIn(
            "--rs_tls_server_name=resultstore.googleapis.com", wrapped.command
        )
        self.assertIn(
            "--cas_tls_server_name=remotebuildexecution.googleapis.com",
            wrapped.command,
        )

    def test_pre_and_post_build_uploads(self) -> None:
        cmd = ["ninja", "default"]
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            auth_env.ENV_RS_AUTH_TYPE: "none",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            cmd,
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            pre_build_uploads=["/tmp/args.gn"],
            post_build_uploads=["/tmp/metrics.json"],
            host_tag="test-platform",
        )
        self.assertIn("/tmp/args.gn", wrapped.command)
        self.assertIn("/tmp/metrics.json", wrapped.command)

    def test_custom_unauthenticated_tls_profile(self) -> None:
        profile = rs_profile.fake(
            rs_service="grpcs://bes.example.com:8980",
            cas_service="grpcs://cas.example.com:8981",
            rs_tls_server_name="rs.internal.example.com",
            cas_tls_server_name="cas.internal.example.com",
            tls_ca_cert="certs/bes-ca.pem",
            auth_type="none",
        )
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            **profile.to_env_dict(),
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            ["ninja", "default"],
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            host_tag="test-platform",
        )
        self.assertIn(
            "--rs_tls_server_name=rs.internal.example.com", wrapped.command
        )
        self.assertIn(
            "--cas_tls_server_name=cas.internal.example.com", wrapped.command
        )
        self.assertEqual(wrapped.env["RS_service_no_auth"], "true")
        self.assertEqual(
            wrapped.env["RS_use_application_default_credentials"], "false"
        )
        self.assertEqual(wrapped.env["RS_use_gce_credentials"], "false")
        self.assertEqual(wrapped.env["RS_credentials_helper"], "")
        self.assertNotIn("RS_service_no_security", wrapped.env)
        self.assertEqual(
            wrapped.env["RS_tls_ca_cert"],
            str(self.fuchsia_dir.absolute() / "certs/bes-ca.pem"),
        )

    def test_custom_plaintext_profile_skips_sni_even_on_unix_socket(
        self,
    ) -> None:
        profile = rs_profile.fake(
            rs_service="grpc://localhost:1985",
            cas_service="grpc://localhost:50051",
            auth_type="none",
        )
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            **profile.to_env_dict(),
            "RS_rs_service": "unix:///tmp/rs.sock",
            "RS_cas_service": "unix:///tmp/cas.sock",
        }
        wrapped = rsproxy_wrap._compose_rsproxy_command(
            ["ninja", "default"],
            fuchsia_dir=self.fuchsia_dir,
            env=env,
            host_tag="test-platform",
        )
        self.assertEqual(wrapped.env["RS_service_no_security"], "true")
        self.assertEqual(wrapped.env["RS_service_no_auth"], "true")
        self.assertFalse(
            any("--rs_tls_server_name=" in x for x in wrapped.command)
        )
        self.assertFalse(
            any("--cas_tls_server_name=" in x for x in wrapped.command)
        )

    def test_invalid_profile_override_propagates_value_error(self) -> None:
        env = {
            rs_profile.ENV_RESULTSTORE_NINJA: "1",
            rs_profile.ENV_PROFILE_NAME: "nonexistent",
        }
        with self.assertRaises(ValueError):
            rsproxy_wrap._compose_rsproxy_command(
                ["ninja", "default"],
                fuchsia_dir=self.fuchsia_dir,
                env=env,
                host_tag="test-platform",
            )


class GenerateRsproxyPrefixTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)
        self.bin_dir = (
            self.fuchsia_dir / "prebuilt" / "rsclient" / "test-platform" / "bin"
        )
        self.bin_dir.mkdir(parents=True)
        self.log_dir = self.fuchsia_dir / "logs"
        self.log_dir.mkdir()

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_default_prefix(self) -> None:
        prefix = list(
            rsproxy_wrap.generate_rsproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                env={},
                log_dir=self.log_dir,
                auth_type=auth_env.AuthType.NONE,
                host_tag="test-platform",
            )
        )
        self.assertEqual(prefix[0], str(self.bin_dir / "rsproxy-wrap.sh"))
        self.assertIn("--rsproxy", prefix)
        self.assertIn(str(self.bin_dir / "rsproxy"), prefix)
        self.assertIn("--log-dir", prefix)
        self.assertIn(str(self.log_dir), prefix)
        self.assertEqual(prefix[-1], "--")

    def test_lineage_options_forwarded(self) -> None:
        lineage = related_invocations.ParentLineage(
            parent_invocation_id="parent-123",
            parent_action_id="action-456",
            parent_action_ids_file="/path/to/actions.txt",
        )
        env = lineage.to_environ()
        prefix = list(
            rsproxy_wrap.generate_rsproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                env=env,
                log_dir=self.log_dir,
                auth_type=auth_env.AuthType.NONE,
                host_tag="test-platform",
            )
        )
        self.assertIn("--parent_invocation_id=parent-123", prefix)
        self.assertIn("--parent_action_id=action-456", prefix)
        self.assertIn("--parent_action_ids_file=/path/to/actions.txt", prefix)

    def test_loas_prefix(self) -> None:
        prefix = list(
            rsproxy_wrap.generate_rsproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                env={},
                auth_type=auth_env.AuthType.LOAS,
                host_tag="test-platform",
            )
        )
        self.assertTrue(any("--cfg=" in x for x in prefix))
        self.assertTrue(any("--credentials_helper=" in x for x in prefix))

    def test_unix_service_socket_tls_overrides(self) -> None:
        env = {
            "RS_rs_service": "unix:///tmp/rs.sock",
            "RS_cas_service": "unix:///tmp/cas.sock",
        }
        prefix = list(
            rsproxy_wrap.generate_rsproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                env=env,
                auth_type=auth_env.AuthType.NONE,
                host_tag="test-platform",
            )
        )
        self.assertIn("--rs_tls_server_name=resultstore.googleapis.com", prefix)
        self.assertIn(
            "--cas_tls_server_name=remotebuildexecution.googleapis.com",
            prefix,
        )

    def test_pre_and_post_build_uploads(self) -> None:
        prefix = list(
            rsproxy_wrap.generate_rsproxy_prefix(
                fuchsia_dir=self.fuchsia_dir,
                env={},
                auth_type=auth_env.AuthType.NONE,
                pre_build_uploads=["/tmp/pre.txt"],
                post_build_uploads=["/tmp/post.txt"],
                host_tag="test-platform",
            )
        )
        self.assertIn("/tmp/pre.txt", prefix)
        self.assertIn("/tmp/post.txt", prefix)


class RsproxyEnvTest(unittest.TestCase):
    def test_machine_auth_env(self) -> None:
        env = rsproxy_wrap._rsproxy_env(
            base_env={},
            auth_type=auth_env.AuthType.MACHINE,
        )
        self.assertEqual(
            env.get("RS_use_application_default_credentials"), "false"
        )
        self.assertEqual(env.get("RS_use_gce_credentials"), "true")

    def test_log_dir_env(self) -> None:
        env = rsproxy_wrap._rsproxy_env(
            base_env={},
            log_dir=pathlib.Path("/tmp/rsproxy_logs"),
        )
        self.assertEqual(env.get("RS_log_dir"), "/tmp/rsproxy_logs")

    def test_gce_metadata_host_env(self) -> None:
        env = rsproxy_wrap._rsproxy_env(
            base_env={"GCE_METADATA_HOST": "localhost:8080"},
        )
        self.assertEqual(env.get("GCE_METADATA_HOST"), "127.0.0.1:8080")

    def test_python_bindir_in_path(self) -> None:
        py_dir = pathlib.Path("/custom/python/bin")
        env = rsproxy_wrap._rsproxy_env(
            base_env={"PATH": "/usr/bin"},
            python_dir=py_dir,
        )
        self.assertEqual(env.get("PATH"), "/custom/python/bin:/usr/bin")

    def test_profile_populates_instances_results_url_and_clears_stale_vars(
        self,
    ) -> None:
        tls_profile = rs_profile.fake(
            rs_instance="projects/p/instances/rs",
            cas_instance="projects/p/instances/cas",
            results_url="http://results.example.com",
            rs_service="grpcs://rs.example.com:8980",
            cas_service="grpcs://cas.example.com:8981",
            tls_ca_cert="certs/rs-ca.pem",
            auth_type="google",
        )
        stale_env = {
            "RS_service_no_auth": "true",
            "RS_use_application_default_credentials": "false",
            "RS_use_gce_credentials": "false",
            "RS_credentials_helper": "",
            "RS_experimental_credentials_helper": "",
            "RS_service_no_security": "true",
        }
        env = rsproxy_wrap._rsproxy_env(
            base_env=stale_env,
            auth_type=auth_env.AuthType.LOAS,
            profile=tls_profile,
            fuchsia_dir=pathlib.Path("/fake/fuchsia"),
        )
        self.assertEqual(env["RS_rs_instance"], "projects/p/instances/rs")
        self.assertEqual(env["RS_cas_instance"], "projects/p/instances/cas")
        self.assertEqual(env["RS_results_url"], "http://results.example.com")
        self.assertEqual(env["RS_rs_service"], "rs.example.com:8980")
        self.assertEqual(env["RS_cas_service"], "cas.example.com:8981")
        self.assertEqual(env["RS_tls_ca_cert"], "/fake/fuchsia/certs/rs-ca.pem")
        for key in stale_env:
            self.assertNotIn(key, env)

        plaintext_profile = rs_profile.fake(
            rs_service="grpc://localhost:1985",
            cas_service="grpc://localhost:50051",
            auth_type="none",
        )
        plaintext_env = rsproxy_wrap._rsproxy_env(
            base_env={"RS_tls_ca_cert": "/stale/ca.pem"},
            auth_type=auth_env.AuthType.NONE,
            profile=plaintext_profile,
            fuchsia_dir=pathlib.Path("/fake/fuchsia"),
        )
        self.assertEqual(plaintext_env["RS_service_no_security"], "true")
        self.assertNotIn("RS_tls_ca_cert", plaintext_env)

    def test_auth_none_overrides_use_machine_credentials(self) -> None:
        env = rsproxy_wrap._rsproxy_env(
            base_env={},
            auth_type=auth_env.AuthType.NONE,
            use_machine_credentials=True,
        )
        self.assertEqual(env.get("RS_service_no_auth"), "true")
        self.assertEqual(
            env.get("RS_use_application_default_credentials"), "false"
        )
        self.assertEqual(env.get("RS_use_gce_credentials"), "false")

    def test_standalone_plaintext_env_preserved_without_profile(self) -> None:
        env = rsproxy_wrap._rsproxy_env(
            base_env={
                "RS_service_no_security": "true",
                "RS_tls_ca_cert": "/stale/ca.pem",
            },
            auth_type=auth_env.AuthType.NONE,
            profile=None,
        )
        self.assertEqual(env.get("RS_service_no_security"), "true")
        self.assertNotIn("RS_tls_ca_cert", env)


class ParseArgsTest(unittest.TestCase):
    def test_parse_options_and_command(self) -> None:
        argv = [
            "--auth-type",
            "oauth",
            "--log-dir",
            "/tmp/logs",
            "--unknown-proxy-flag",
            "--",
            "ninja",
            "target",
        ]
        args, extra_opts, cmd = rsproxy_wrap._parse_args(argv)
        self.assertEqual(args.auth_type, "oauth")
        self.assertEqual(args.log_dir, pathlib.Path("/tmp/logs"))
        self.assertEqual(extra_opts, ["--unknown-proxy-flag"])
        self.assertEqual(cmd, ["ninja", "target"])


class MainTest(unittest.TestCase):
    def test_missing_command_returns_error(self) -> None:
        with mock.patch("sys.stderr.write"):
            ret = rsproxy_wrap.main(["--log-dir", "/tmp/logs"], {})
            self.assertEqual(ret, 2)


if __name__ == "__main__":
    unittest.main()
