# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build.rbe.reproxy_wrap."""

import contextlib
import io
import json
import os
import pathlib
import signal
import subprocess
import tempfile
import unittest
from collections.abc import Callable, Mapping
from unittest import mock

from build.auth import auth_env, select_auth_method
from build.rbe import rbe_profile, reproxy_wrap


class ReproxyArtifactsTest(unittest.TestCase):
    def test_reproxy_artifacts(self) -> None:
        log_dir = pathlib.Path("/tmp/reproxy_logs")
        artifacts = reproxy_wrap.reproxy_artifacts(log_dir)
        self.assertEqual(
            artifacts,
            {
                "metrics": log_dir / reproxy_wrap.METRICS_TXT_NAME,
                "rrpl": log_dir / reproxy_wrap.RRPL_NAME,
            },
        )


class ReproxyCacheDirTest(unittest.TestCase):
    def test_cache_dir_with_home(self) -> None:
        env = {"HOME": "/home/developer"}
        cache = reproxy_wrap._reproxy_cache_dir(env)
        self.assertEqual(
            cache, pathlib.Path("/home/developer/.cache/reproxy/deps")
        )

    def test_cache_dir_without_home(self) -> None:
        cache = reproxy_wrap._reproxy_cache_dir({})
        self.assertEqual(cache, pathlib.Path("/tmp/.cache/reproxy/deps"))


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
        auth = reproxy_wrap._resolve_auth_type(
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
            auth = reproxy_wrap._resolve_auth_type(
                auth_type=val,
                use_machine_credentials=False,
                env={},
                fuchsia_dir=self.fuchsia_dir,
            )
            self.assertEqual(auth, val)

    def test_auto_resolved_from_env(self) -> None:
        env = {auth_env.ENV_RBE_AUTH_TYPE: "oauth"}
        auth = reproxy_wrap._resolve_auth_type(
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
            auth = reproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env={},
                fuchsia_dir=self.fuchsia_dir,
            )
            self.assertEqual(auth, auth_env.AuthType.LOAS)

    def test_auto_uses_none_when_rbe_profile_disables_auth(self) -> None:
        unauthenticated_env = rbe_profile.fake(
            rbe_instance="main",
            remote_exec_root="/b/f/w",
            auth_type="none",
        ).to_env_dict()
        for env_rbe_auth in (None, "", "auto"):
            with self.subTest(env_rbe_auth=env_rbe_auth):
                if env_rbe_auth is not None:
                    test_env = unauthenticated_env | {
                        auth_env.ENV_RBE_AUTH_TYPE: env_rbe_auth
                    }
                else:
                    test_env = unauthenticated_env
                with mock.patch.object(
                    select_auth_method, "select_auth_method", autospec=True
                ) as mock_select:
                    auth = reproxy_wrap._resolve_auth_type(
                        auth_type=auth_env.AuthType.AUTO,
                        use_machine_credentials=False,
                        env=test_env,
                        fuchsia_dir=self.fuchsia_dir,
                    )
                self.assertEqual(auth, auth_env.AuthType.NONE)
                mock_select.assert_not_called()

    def test_standalone_rbe_instance_override_loads_on_disk_profile(
        self,
    ) -> None:
        config_path = self.fuchsia_dir / rbe_profile._CONFIG_PATH
        config_path.parent.mkdir(parents=True, exist_ok=True)
        config_path.write_text(
            json.dumps(
                {
                    "rbe_instance": "projects/disk/instances/default",
                    "remote_exec_root": "/b/f/w",
                    "container_image": "docker://gcr.io/fake/image",
                    "worker_pools": {
                        "default": "Pool=default",
                        "large": "Pool=large",
                    },
                    "os_family": "linux",
                    "auth_type": "none",
                }
            ),
            encoding="utf-8",
        )
        caller_env = {
            reproxy_wrap._ENV_RECLIENT_INSTANCE: "projects/caller/instances/custom",
        }
        profile = rbe_profile.load_if_present(self.fuchsia_dir, caller_env)
        self.assertIsNotNone(profile)
        with mock.patch.object(
            select_auth_method,
            "select_auth_method",
            autospec=True,
            spec_set=True,
        ) as mock_select:
            auth = reproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env=caller_env,
                fuchsia_dir=self.fuchsia_dir,
                profile=profile,
            )
        self.assertEqual(auth, auth_env.AuthType.NONE)
        mock_select.assert_not_called()
        boot_env = _make_bootstrap_env(
            auth_type=auth,
            base_env=caller_env,
            profile=profile,
        )
        self.assertEqual(
            boot_env[reproxy_wrap._ENV_RECLIENT_INSTANCE],
            "projects/caller/instances/custom",
        )

    def test_invalid_auth_type_raises(self) -> None:
        with self.assertRaises(ValueError):
            reproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env={auth_env.ENV_RBE_AUTH_TYPE: "invalid_type"},
                fuchsia_dir=self.fuchsia_dir,
            )

    def test_invalid_profile_raises(self) -> None:
        with self.assertRaises(ValueError):
            reproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.AUTO,
                use_machine_credentials=False,
                env={rbe_profile.ENV_PROFILE_NAME: "nonexistent"},
                fuchsia_dir=self.fuchsia_dir,
            )

    def test_explicit_none_profile_skips_reload(self) -> None:
        with mock.patch.object(
            rbe_profile, "load_if_present", autospec=True
        ) as mock_load:
            auth = reproxy_wrap._resolve_auth_type(
                auth_type=auth_env.AuthType.OAUTH,
                use_machine_credentials=False,
                env={},
                fuchsia_dir=self.fuchsia_dir,
                profile=None,
            )
        self.assertEqual(auth, auth_env.AuthType.OAUTH)
        mock_load.assert_not_called()


class ParseBootstrapCliFlagsTest(unittest.TestCase):
    def test_parses_equals_and_space_separated_service(self) -> None:
        eq_flags = reproxy_wrap._parse_bootstrap_cli_flags(
            [
                "--unknown-flag=1",
                "--service=unix:///tmp/proxy.sock",
                "--instance=foo",
                "--compression_threshold=-1",
            ]
        )
        self.assertEqual(eq_flags.service, "unix:///tmp/proxy.sock")
        self.assertEqual(eq_flags.instance, "foo")
        self.assertEqual(eq_flags.compression_threshold, "-1")
        self.assertIsNone(eq_flags.tls_ca_cert)
        self.assertTrue(eq_flags.has_unix_service)
        self.assertFalse(eq_flags.has_non_unix_service)

        sp_flags = reproxy_wrap._parse_bootstrap_cli_flags(
            [
                "--service",
                "unix:///tmp/proxy.sock",
                "--instance",
                "foo",
                "--compression_threshold",
                "-1",
            ]
        )
        self.assertEqual(sp_flags.service, "unix:///tmp/proxy.sock")
        self.assertEqual(sp_flags.instance, "foo")
        self.assertEqual(sp_flags.compression_threshold, "-1")
        self.assertTrue(sp_flags.has_unix_service)
        self.assertFalse(sp_flags.has_non_unix_service)

    def test_repeated_service_uses_last_value(self) -> None:
        flags = reproxy_wrap._parse_bootstrap_cli_flags(
            [
                "--service=unix:///tmp/proxy.sock",
                "--service",
                "rbe.example.com:443",
            ]
        )
        self.assertEqual(flags.service, "rbe.example.com:443")
        self.assertFalse(flags.has_unix_service)
        self.assertTrue(flags.has_non_unix_service)

        flags_reversed = reproxy_wrap._parse_bootstrap_cli_flags(
            [
                "--service=rbe.example.com:443",
                "--service",
                "unix:///tmp/proxy.sock",
            ]
        )
        self.assertEqual(flags_reversed.service, "unix:///tmp/proxy.sock")
        self.assertTrue(flags_reversed.has_unix_service)
        self.assertFalse(flags_reversed.has_non_unix_service)

    def test_missing_value_does_not_abort_scan(self) -> None:
        flags = reproxy_wrap._parse_bootstrap_cli_flags(
            ["--service", "--tls_ca_cert=/custom/ca.pem"]
        )
        self.assertEqual(flags.service, "")
        self.assertTrue(flags.has_non_unix_service)
        self.assertEqual(flags.tls_ca_cert, "/custom/ca.pem")


def _make_bootstrap_env(
    *,
    auth_type: auth_env.AuthType = auth_env.AuthType.OAUTH,
    casfs_virtualize: bool = False,
    base_env: Mapping[str, str] | None = None,
    profile: rbe_profile.RbeProfile | None = None,
    fuchsia_dir: pathlib.Path = pathlib.Path("/fake/fuchsia"),
    cli_flags: reproxy_wrap._CliBootstrapFlags | None = None,
) -> dict[str, str]:
    return reproxy_wrap._generate_bootstrap_env(
        server_address="unix:///tmp/sock",
        log_dir=pathlib.Path("/tmp/reproxy_logs"),
        tmp_dir=pathlib.Path("/tmp/reproxy_tmpdirs"),
        cache_dir=pathlib.Path("/tmp/cache"),
        auth_type=auth_type,
        casfs_virtualize=casfs_virtualize,
        base_env={} if base_env is None else base_env,
        profile=profile,
        fuchsia_dir=fuchsia_dir,
        cli_flags=(
            reproxy_wrap._CliBootstrapFlags()
            if cli_flags is None
            else cli_flags
        ),
    )


class GenerateBootstrapEnvTest(unittest.TestCase):
    def test_bootstrap_env(self) -> None:
        env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.MACHINE,
            casfs_virtualize=True,
            base_env={
                "CUSTOM_VAR": "value",
                reproxy_wrap._ENV_RECLIENT_SERVICE: "unix:///tmp/proxy.sock",
            },
        )
        self.assertEqual(env["CUSTOM_VAR"], "value")
        self.assertEqual(env["TMPDIR"], "/tmp/reproxy_tmpdirs")
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_PROXY_LOG_DIR], "/tmp/reproxy_logs"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_SERVER_ADDRESS], "unix:///tmp/sock"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_USE_APPLICATION_DEFAULT_CREDENTIALS],
            "false",
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_USE_GCE_CREDENTIALS], "true"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "remotebuildexecution.googleapis.com",
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_XATTR_DIGEST], "casfs.rbe_ari_hash"
        )

    def test_bootstrap_env_disable_credentials(self) -> None:
        env = _make_bootstrap_env(auth_type=auth_env.AuthType.NONE)
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_SERVICE_NO_AUTH], "true"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_USE_APPLICATION_DEFAULT_CREDENTIALS],
            "false",
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_USE_GCE_CREDENTIALS], "false"
        )
        self.assertEqual(env[reproxy_wrap._ENV_RECLIENT_CREDENTIALS_HELPER], "")

        # Authenticated builds clear stale no-auth and credential-disabling vars.
        authed_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.OAUTH,
            base_env={
                reproxy_wrap._ENV_RECLIENT_SERVICE_NO_AUTH: "true",
                reproxy_wrap._ENV_RECLIENT_USE_APPLICATION_DEFAULT_CREDENTIALS: "false",
                reproxy_wrap._ENV_RECLIENT_USE_GCE_CREDENTIALS: "false",
                reproxy_wrap._ENV_RECLIENT_CREDENTIALS_HELPER: "",
            },
        )
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_SERVICE_NO_AUTH, authed_env)
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_USE_APPLICATION_DEFAULT_CREDENTIALS,
            authed_env,
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_USE_GCE_CREDENTIALS, authed_env
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_CREDENTIALS_HELPER, authed_env
        )

    def test_bootstrap_env_populates_rbe_instance_from_profile(self) -> None:
        profile = rbe_profile.fake(
            rbe_instance="",
            remote_exec_root="/b/f/w",
            auth_type="none",
        )
        env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=profile,
        )
        self.assertEqual(env[reproxy_wrap._ENV_RECLIENT_INSTANCE], "")

        # Caller-provided RBE_instance in env takes precedence.
        env_with_override = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={reproxy_wrap._ENV_RECLIENT_INSTANCE: "custom-instance"},
            profile=profile,
        )
        self.assertEqual(
            env_with_override[reproxy_wrap._ENV_RECLIENT_INSTANCE],
            "custom-instance",
        )

        # Explicit --instance CLI flag suppresses env injection.
        env_with_cli = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ["--instance", "cli-instance"]
            ),
        )
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_INSTANCE, env_with_cli)

    def test_bootstrap_env_space_separated_unix_socket_sets_sni(self) -> None:
        env = _make_bootstrap_env(
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ["--service", "unix:///tmp/proxy.sock"]
            ),
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "remotebuildexecution.googleapis.com",
        )

    def test_bootstrap_env_custom_tls_service_and_proxy_sni(self) -> None:
        custom_tls_profile = rbe_profile.fake(
            rbe_service="grpcs://my-rbe.example.com:8980",
            tls_ca_cert="/etc/ssl/certs/my-ca.pem",
            rbe_instance="main",
            auth_type="none",
        )
        direct_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=custom_tls_profile,
        )
        self.assertEqual(
            direct_env[reproxy_wrap._ENV_RECLIENT_SERVICE],
            "my-rbe.example.com:8980",
        )
        self.assertEqual(
            direct_env[reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT],
            "/etc/ssl/certs/my-ca.pem",
        )
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, direct_env)
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY, direct_env
        )

        # Explicit --tls_ca_cert CLI flag suppresses env injection.
        cli_ca_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=custom_tls_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ["--tls_ca_cert=/override/ca.pem"]
            ),
        )
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT, cli_ca_env)

        # When RBE_service is already overridden to a unix:// proxy socket,
        # base_env["RBE_service"] is preserved and TLS SNI uses the profile host.
        proxied_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={"RBE_service": "unix:///tmp/rbe_proxy.sock"},
            profile=custom_tls_profile,
        )
        self.assertEqual(
            proxied_env[reproxy_wrap._ENV_RECLIENT_SERVICE],
            "unix:///tmp/rbe_proxy.sock",
        )
        self.assertEqual(
            proxied_env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "my-rbe.example.com",
        )

        # Space-separated `--service unix://...` CLI flag also sets TLS SNI
        # from the profile host, preserves the profile CA cert, and suppresses
        # RBE_service injection.
        cli_proxied_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=custom_tls_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ["--service", "unix:///tmp/rbe_proxy.sock"]
            ),
        )
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_SERVICE, cli_proxied_env)
        self.assertEqual(
            cli_proxied_env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "my-rbe.example.com",
        )
        self.assertEqual(
            cli_proxied_env[reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT],
            "/etc/ssl/certs/my-ca.pem",
        )

    def test_bootstrap_env_plaintext_grpc_service(self) -> None:
        plaintext_profile = rbe_profile.fake(
            rbe_service="grpc://localhost:50051",
            rbe_instance="main",
            auth_type="none",
        )
        for cli_opts in ((), ("--service", "unix:///tmp/proxy.sock")):
            with self.subTest(cli_opts=cli_opts):
                env = _make_bootstrap_env(
                    auth_type=auth_env.AuthType.NONE,
                    base_env={
                        reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME: "stale.example.com",
                        reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT: "/stale/ca.pem",
                    },
                    profile=plaintext_profile,
                    cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(cli_opts),
                )
                self.assertEqual(
                    env[reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY], "true"
                )
                self.assertNotIn(
                    reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, env
                )
                self.assertNotIn(reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT, env)

        # When a non-unix CLI `--service` overrides a plaintext profile (even
        # after an earlier unix socket flag), inherited RBE_service_no_security
        # is cleared.
        cleared_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={"RBE_service_no_security": "true"},
            profile=plaintext_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                [
                    "--service=unix:///tmp/proxy.sock",
                    "--service",
                    "tls-rbe.example.com:443",
                ]
            ),
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY, cleared_env
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, cleared_env
        )

        # Env-based RBE_service override to a different non-unix host also
        # suppresses plaintext service_no_security from the active profile.
        env_override = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={
                reproxy_wrap._ENV_RECLIENT_SERVICE: "tls-rbe.example.com:443",
            },
            profile=plaintext_profile,
        )
        self.assertEqual(
            env_override[reproxy_wrap._ENV_RECLIENT_SERVICE],
            "tls-rbe.example.com:443",
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY, env_override
        )

    def test_bootstrap_env_cas_service_sni_and_compression(self) -> None:
        split_profile = rbe_profile.fake(
            rbe_service="grpcs://127.0.0.1:8980",
            cas_service="grpcs://127.0.0.1:8981",
            tls_ca_cert="/etc/ssl/certs/split-ca.pem",
            tls_server_name="rbe.internal.example.com",
            compression_threshold=-1,
            rbe_instance="main",
            auth_type="none",
        )
        direct_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=split_profile,
        )
        self.assertEqual(
            direct_env[reproxy_wrap._ENV_RECLIENT_CAS_SERVICE], "127.0.0.1:8981"
        )
        self.assertEqual(
            direct_env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "rbe.internal.example.com",
        )
        self.assertEqual(
            direct_env[reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD], "-1"
        )

        # When dialed through a unix:// proxy socket (via env or space-separated
        # CLI flag), even an inherited RBE_cas_service from serialized profile
        # env is cleared so CAS stays routed through the proxy socket.
        inherited_env = split_profile.to_env_dict()
        for base_override, cli_opts in (
            (
                inherited_env | {"RBE_service": "unix:///tmp/rbe_proxy.sock"},
                (),
            ),
            (
                inherited_env,
                ("--service", "unix:///tmp/rbe_proxy.sock"),
            ),
        ):
            with self.subTest(cli_opts=cli_opts):
                proxied_env = _make_bootstrap_env(
                    auth_type=auth_env.AuthType.NONE,
                    base_env=base_override,
                    profile=split_profile,
                    cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(cli_opts),
                )
                self.assertNotIn(
                    reproxy_wrap._ENV_RECLIENT_CAS_SERVICE, proxied_env
                )
                self.assertEqual(
                    proxied_env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
                    "rbe.internal.example.com",
                )

        # Non-unix `--service` override suppresses profile CAS, TLS SNI/CA, and
        # compression injection so active-profile backend settings do not bleed
        # onto the overridden service.
        override_service_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=split_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ("--service", "other-rbe.example.com:443")
            ),
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_CAS_SERVICE, override_service_env
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, override_service_env
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT, override_service_env
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD,
            override_service_env,
        )

        # Env-based RBE_service override to a different non-unix host also
        # suppresses profile CAS, TLS SNI/CA, and compression injection, while
        # matching RBE_service preserves them.
        env_override_service = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={
                reproxy_wrap._ENV_RECLIENT_SERVICE: "other-rbe.example.com:443",
            },
            profile=split_profile,
        )
        self.assertEqual(
            env_override_service[reproxy_wrap._ENV_RECLIENT_SERVICE],
            "other-rbe.example.com:443",
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_CAS_SERVICE, env_override_service
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, env_override_service
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT, env_override_service
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD,
            env_override_service,
        )

        matching_env_service = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={
                reproxy_wrap._ENV_RECLIENT_SERVICE: "127.0.0.1:8980",
            },
            profile=split_profile,
        )
        self.assertEqual(
            matching_env_service[reproxy_wrap._ENV_RECLIENT_CAS_SERVICE],
            "127.0.0.1:8981",
        )
        self.assertEqual(
            matching_env_service[reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT],
            "/etc/ssl/certs/split-ca.pem",
        )
        self.assertEqual(
            matching_env_service[
                reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD
            ],
            "-1",
        )

        # Caller-provided RBE_tls_ca_cert in env is still preserved with a
        # non-unix `--service` CLI override.
        caller_ca_override_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={
                reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT: "/caller/override-ca.pem",
            },
            profile=split_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ("--service=other-rbe.example.com:443",)
            ),
        )
        self.assertEqual(
            caller_ca_override_env[reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT],
            "/caller/override-ca.pem",
        )

        # Caller-supplied RBE_tls_server_name in env is preserved over profile SNI.
        caller_sni_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={
                reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME: "caller.sni.example.com",
            },
            profile=split_profile,
        )
        self.assertEqual(
            caller_sni_env[reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME],
            "caller.sni.example.com",
        )

        # Explicit `--tls_server_name` CLI flag suppresses env injection even with
        # a `unix://` proxy socket.
        cli_sni_proxied_env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=split_profile,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                (
                    "--service",
                    "unix:///tmp/rbe_proxy.sock",
                    "--tls_server_name=cli.sni.example.com",
                )
            ),
        )
        self.assertNotIn(
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, cli_sni_proxied_env
        )

    def test_empty_env_rbe_service_acts_as_override(self) -> None:
        split_profile = rbe_profile.fake(
            rbe_service="grpcs://127.0.0.1:8980",
            cas_service="grpcs://127.0.0.1:8981",
            tls_ca_cert="/etc/ssl/certs/split-ca.pem",
            tls_server_name="rbe.internal.example.com",
            compression_threshold=-1,
            auth_type="none",
        )
        env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env={reproxy_wrap._ENV_RECLIENT_SERVICE: ""},
            profile=split_profile,
        )
        self.assertEqual(env[reproxy_wrap._ENV_RECLIENT_SERVICE], "")
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_CAS_SERVICE, env)
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME, env)
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT, env)
        self.assertNotIn(reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD, env)

    def test_serialized_profile_env_cleared_on_service_override(self) -> None:
        fuchsia_dir = pathlib.Path("/fake/fuchsia")
        split_profile = rbe_profile.fake(
            rbe_service="grpcs://127.0.0.1:8980",
            cas_service="grpcs://127.0.0.1:8981",
            tls_ca_cert="certs/split-ca.pem",
            tls_server_name="rbe.internal.example.com",
            compression_threshold=-1,
            auth_type="none",
        )
        serialized = split_profile.to_env_dict(fuchsia_dir=fuchsia_dir)

        # CLI `--service` override inside a serialized profile env clears all
        # matching inherited endpoint vars (including serialized RBE_service).
        cli_override = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env=serialized,
            profile=split_profile,
            fuchsia_dir=fuchsia_dir,
            cli_flags=reproxy_wrap._parse_bootstrap_cli_flags(
                ("--service=other-rbe.example.com:443",)
            ),
        )
        for key in (
            reproxy_wrap._ENV_RECLIENT_SERVICE,
            reproxy_wrap._ENV_RECLIENT_CAS_SERVICE,
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME,
            reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT,
            reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD,
            reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY,
        ):
            self.assertNotIn(key, cli_override)

        # Env `RBE_service` override clears inherited profile endpoint vars
        # while preserving an explicit caller `RBE_tls_ca_cert` override.
        env_override = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            base_env=serialized
            | {
                reproxy_wrap._ENV_RECLIENT_SERVICE: "other-rbe.example.com:443",
                reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT: "/caller/override-ca.pem",
            },
            profile=split_profile,
            fuchsia_dir=fuchsia_dir,
        )
        self.assertEqual(
            env_override[reproxy_wrap._ENV_RECLIENT_SERVICE],
            "other-rbe.example.com:443",
        )
        self.assertEqual(
            env_override[reproxy_wrap._ENV_RECLIENT_TLS_CA_CERT],
            "/caller/override-ca.pem",
        )
        for key in (
            reproxy_wrap._ENV_RECLIENT_CAS_SERVICE,
            reproxy_wrap._ENV_RECLIENT_TLS_SERVER_NAME,
            reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD,
            reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY,
        ):
            self.assertNotIn(key, env_override)

    def test_plaintext_profile_still_applies_compression_threshold(
        self,
    ) -> None:
        plaintext_profile = rbe_profile.fake(
            rbe_service="grpc://localhost:50051",
            compression_threshold=-1,
            auth_type="none",
        )
        env = _make_bootstrap_env(
            auth_type=auth_env.AuthType.NONE,
            profile=plaintext_profile,
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_SERVICE_NO_SECURITY], "true"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_COMPRESSION_THRESHOLD], "-1"
        )


class GenerateRewrapperEnvTest(unittest.TestCase):
    def test_rewrapper_env(self) -> None:
        log_dir = pathlib.Path("/tmp/reproxy_logs")
        env = reproxy_wrap._generate_rewrapper_env(
            server_address="unix:///tmp/sock",
            log_dir=log_dir,
            build_uuid="uuid-1234",
            casfs_virtualize=True,
            base_env={"PATH": "/bin"},
        )
        self.assertEqual(env["PATH"], "/bin")
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_SERVER_ADDRESS], "unix:///tmp/sock"
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_LOG_DIR],
            str(log_dir / "rewrapper-logs"),
        )
        self.assertEqual(
            env[reproxy_wrap._ENV_RECLIENT_INVOCATION_ID], "user:uuid-1234"
        )
        self.assertEqual(env["FX_BUILD_INTERNAL_RBE_CASFS_VIRTUALIZE"], "1")


class LinkDeterministicRrplTest(unittest.TestCase):
    def test_symlinks_found_rrpl(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            log_dir = pathlib.Path(tmpdir)
            rrpl_file = log_dir / "invocation_123.rrpl"
            rrpl_file.write_text("data")
            reproxy_wrap._link_deterministic_rrpl(log_dir)
            symlink = log_dir / reproxy_wrap.RRPL_NAME
            self.assertTrue(symlink.is_symlink())
            self.assertEqual(symlink.read_text(), "data")


class ParseArgsTest(unittest.TestCase):
    def test_parse_options_and_command(self) -> None:
        argv = [
            "--auth-type",
            "oauth",
            "--logdir",
            "/tmp/logs",
            "--extra-bootstrap-flag",
            "--",
            "ninja",
            "target",
        ]
        args, extra_opts, cmd = reproxy_wrap._parse_args(argv)
        self.assertEqual(args.auth_type, "oauth")
        self.assertEqual(args.logdir, pathlib.Path("/tmp/logs"))
        self.assertEqual(extra_opts, ["--extra-bootstrap-flag"])
        self.assertEqual(cmd, ["ninja", "target"])


class ReproxyActiveTest(unittest.TestCase):
    def test_inactive_when_empty_env(self) -> None:
        self.assertFalse(reproxy_wrap.is_active({}))
        self.assertIsNone(reproxy_wrap.reproxy_log_dir({}))
        self.assertIsNone(reproxy_wrap.rewrapper_log_dir({}))

    def test_active_when_both_dirs_set(self) -> None:
        env = {
            reproxy_wrap._ENV_RECLIENT_PROXY_LOG_DIR: "/tmp/proxy_logs",
            reproxy_wrap._ENV_RECLIENT_LOG_DIR: "/tmp/rewrapper_logs",
        }
        self.assertTrue(reproxy_wrap.is_active(env))
        self.assertEqual(
            reproxy_wrap.reproxy_log_dir(env), pathlib.Path("/tmp/proxy_logs")
        )
        self.assertEqual(
            reproxy_wrap.rewrapper_log_dir(env),
            pathlib.Path("/tmp/rewrapper_logs"),
        )


class RelaunchCommandTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name)

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def test_relaunch_cmd_and_env_propagates_machine_auth(self) -> None:
        script = pathlib.Path("/path/to/script.py")
        cmd, env = reproxy_wrap.relaunch_cmd_and_env(
            script=script,
            argv=["--opt", "val"],
            fuchsia_dir=self.fuchsia_dir,
            env={auth_env.ENV_RBE_AUTH_TYPE: "machine"},
            verbose=True,
        )
        self.assertIn("python", cmd[0])
        self.assertEqual(cmd[1], "-S")
        self.assertTrue(cmd[2].endswith("reproxy_wrap.py"))
        self.assertIn("-v", cmd)
        self.assertIn("--auth-type", cmd)
        self.assertIn("machine", cmd)
        self.assertIn("--use-machine-credentials", cmd)
        self.assertIn("--", cmd)
        self.assertEqual(cmd[-1], "val")
        self.assertEqual(env["PYTHONPATH"], str(self.fuchsia_dir))


class MaybeUploadReproxyLogsTest(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.log_dir = pathlib.Path(self.tmpdir.name) / "logs"
        self.log_dir.mkdir(parents=True)
        self.fuchsia_dir = pathlib.Path(self.tmpdir.name) / "fuchsia"
        self.fuchsia_dir.mkdir(parents=True)
        self.bindir = pathlib.Path("/mock/reclient/bin")
        self.uuid = "mock-uuid-1234"

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def _enable_build_metrics(self) -> None:
        config_file = self.fuchsia_dir / reproxy_wrap._BUILD_METRICS_CONFIG
        config_file.parent.mkdir(parents=True, exist_ok=True)
        config_file.write_text("BUILD_METRICS_ENABLED=1\n")

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=True
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_disabled_by_default(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        reproxy_wrap._maybe_upload_reproxy_logs(
            log_dir=self.log_dir,
            bindir=self.bindir,
            build_uuid=self.uuid,
            env={},
            fuchsia_dir=self.fuchsia_dir,
        )
        mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=True
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_disabled_when_config_not_enabled(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        config_file = self.fuchsia_dir / reproxy_wrap._BUILD_METRICS_CONFIG
        config_file.parent.mkdir(parents=True, exist_ok=True)
        config_file.write_text("BUILD_METRICS_ENABLED=0\n")
        reproxy_wrap._maybe_upload_reproxy_logs(
            log_dir=self.log_dir,
            bindir=self.bindir,
            build_uuid=self.uuid,
            env={},
            fuchsia_dir=self.fuchsia_dir,
        )
        mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=True
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_disabled_explicit_zero_env_override(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        self._enable_build_metrics()
        reproxy_wrap._maybe_upload_reproxy_logs(
            log_dir=self.log_dir,
            bindir=self.bindir,
            build_uuid=self.uuid,
            env={"FX_REMOTE_BUILD_METRICS": "0"},
            fuchsia_dir=self.fuchsia_dir,
        )
        mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=False
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_disabled_script_missing(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        self._enable_build_metrics()
        reproxy_wrap._maybe_upload_reproxy_logs(
            log_dir=self.log_dir,
            bindir=self.bindir,
            build_uuid=self.uuid,
            env={},
            fuchsia_dir=self.fuchsia_dir,
        )
        mock_subprocess.run.assert_not_called()

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=True
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_enabled_when_opted_in(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        self._enable_build_metrics()
        reproxy_wrap._maybe_upload_reproxy_logs(
            log_dir=self.log_dir,
            bindir=self.bindir,
            build_uuid=self.uuid,
            env={},
            fuchsia_dir=self.fuchsia_dir,
        )
        mock_subprocess.run.assert_called_once()
        args, kwargs = mock_subprocess.run.call_args
        cmd = args[0]
        self.assertTrue(cmd[0].endswith("upload_reproxy_logs.sh"))
        self.assertIn(f"--reclient-bindir={self.bindir}", cmd)
        self.assertIn(f"--uuid={self.uuid}", cmd)
        self.assertIn(str(self.log_dir), cmd)
        self.assertFalse(kwargs.get("check", True))

    @mock.patch.object(
        pathlib.Path, "is_file", autospec=True, return_value=True
    )
    @mock.patch.object(reproxy_wrap, "subprocess", autospec=True, spec_set=True)
    def test_warning_on_oserror(
        self, mock_subprocess: mock.MagicMock, mock_is_file: mock.MagicMock
    ) -> None:
        self._enable_build_metrics()
        mock_subprocess.run.side_effect = OSError("permission denied")
        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            reproxy_wrap._maybe_upload_reproxy_logs(
                log_dir=self.log_dir,
                bindir=self.bindir,
                build_uuid=self.uuid,
                env={},
                fuchsia_dir=self.fuchsia_dir,
            )
        output = stderr_buf.getvalue()
        self.assertIn("Warning: Failed to invoke metrics upload script", output)
        self.assertIn("permission denied", output)


class BootstrapStartTest(unittest.TestCase):
    @mock.patch.object(
        reproxy_wrap.managed_process.ManagedProcess, "spawn", autospec=True
    )
    def test_starts_in_new_session(self, mock_spawn: mock.MagicMock) -> None:
        fake_proc = mock.MagicMock(
            spec=reproxy_wrap.managed_process.ManagedProcess,
            pid=4242,
            pgid=4242,
            is_group_leader=True,
            returncode=0,
        )
        fake_proc.wait.return_value = 0
        mock_spawn.return_value = fake_proc
        with tempfile.TemporaryDirectory() as tmpdir:
            rc, proc = reproxy_wrap._bootstrap_start(
                bootstrap_bin=pathlib.Path("/bin/bootstrap"),
                reproxy_bin=pathlib.Path("/bin/reproxy"),
                cfg_path=pathlib.Path("/etc/reproxy.cfg"),
                bootstrap_env={"K": "V"},
                log_dir=pathlib.Path(tmpdir),
            )
        self.assertEqual(rc, 0)
        self.assertIs(proc, fake_proc)
        mock_spawn.assert_called_once()
        self.assertTrue(mock_spawn.call_args.kwargs["start_new_session"])

    @mock.patch.object(
        reproxy_wrap.managed_process.ManagedProcess, "spawn", autospec=True
    )
    def test_forwards_all_termination_signals_as_sigterm(
        self, mock_spawn: mock.MagicMock
    ) -> None:
        for sig in reproxy_wrap.signal_utils.TERMINATION_SIGNALS:
            with self.subTest(sig=signal.Signals(sig).name):

                def send_sig_and_wait(*_args: object, s: int = sig) -> int:
                    os.kill(os.getpid(), s)
                    return 0

                fake_proc = mock.MagicMock(
                    spec=reproxy_wrap.managed_process.ManagedProcess,
                    pid=4242,
                    pgid=4242,
                    is_group_leader=True,
                    returncode=0,
                )
                fake_proc.wait.side_effect = send_sig_and_wait
                mock_spawn.return_value = fake_proc

                prev_handler = signal.getsignal(sig)
                with tempfile.TemporaryDirectory() as tmpdir:
                    rc, proc = reproxy_wrap._bootstrap_start(
                        bootstrap_bin=pathlib.Path("/bin/bootstrap"),
                        reproxy_bin=pathlib.Path("/bin/reproxy"),
                        cfg_path=pathlib.Path("/etc/reproxy.cfg"),
                        bootstrap_env={"K": "V"},
                        log_dir=pathlib.Path(tmpdir),
                    )
                self.assertEqual(rc, 128 + sig)
                self.assertIs(proc, fake_proc)
                self.assertEqual(signal.getsignal(sig), prev_handler)
                fake_proc.send_signal.assert_called_with(
                    signal.SIGTERM,
                    reproxy_wrap.managed_process.ProcessTarget.GROUP,
                )


class BootstrapShutdownTest(unittest.TestCase):
    @mock.patch.object(
        reproxy_wrap.managed_process.ManagedProcess, "spawn", autospec=True
    )
    def test_starts_in_new_session_with_timeout(
        self, mock_spawn: mock.MagicMock
    ) -> None:
        fake_proc = mock.MagicMock(
            spec=reproxy_wrap.managed_process.ManagedProcess
        )
        fake_proc.wait.return_value = 0
        mock_spawn.return_value = fake_proc
        with tempfile.TemporaryDirectory() as tmpdir:
            rc = reproxy_wrap._bootstrap_shutdown(
                bootstrap_bin=pathlib.Path("/bin/bootstrap"),
                cfg_path=pathlib.Path("/etc/reproxy.cfg"),
                bootstrap_env={"K": "V"},
                log_dir=pathlib.Path(tmpdir),
            )
        self.assertEqual(rc, 0)
        mock_spawn.assert_called_once()
        self.assertTrue(mock_spawn.call_args.kwargs["start_new_session"])
        fake_proc.wait.assert_called_once_with(
            timeout=reproxy_wrap._BOOTSTRAP_SHUTDOWN_TIMEOUT_SECONDS
        )

    @mock.patch.object(
        reproxy_wrap.managed_process.ManagedProcess, "spawn", autospec=True
    )
    def test_kills_shutdown_and_reproxy_groups_on_timeout(
        self, mock_spawn: mock.MagicMock
    ) -> None:
        fake_shutdown = mock.MagicMock(
            spec=reproxy_wrap.managed_process.ManagedProcess
        )
        fake_shutdown.wait.side_effect = [
            subprocess.TimeoutExpired(
                cmd="/bin/bootstrap",
                timeout=reproxy_wrap._BOOTSTRAP_SHUTDOWN_TIMEOUT_SECONDS,
            ),
            -signal.SIGKILL,
        ]
        mock_spawn.return_value = fake_shutdown
        fake_reproxy = mock.MagicMock(
            spec=reproxy_wrap.managed_process.ManagedProcess
        )
        stderr_buf = io.StringIO()
        with (
            tempfile.TemporaryDirectory() as tmpdir,
            contextlib.redirect_stderr(stderr_buf),
        ):
            rc = reproxy_wrap._bootstrap_shutdown(
                bootstrap_bin=pathlib.Path("/bin/bootstrap"),
                cfg_path=pathlib.Path("/etc/reproxy.cfg"),
                bootstrap_env={"K": "V"},
                log_dir=pathlib.Path(tmpdir),
                reproxy_proc=fake_reproxy,
            )
        self.assertEqual(rc, 124)
        self.assertIn("timed out", stderr_buf.getvalue())
        fake_shutdown.send_signal.assert_called_once_with(
            signal.SIGKILL, reproxy_wrap.managed_process.ProcessTarget.GROUP
        )
        fake_reproxy.send_signal.assert_called_once_with(
            signal.SIGTERM, reproxy_wrap.managed_process.ProcessTarget.GROUP
        )


class MainTest(unittest.TestCase):
    def test_missing_command_returns_error(self) -> None:
        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            ret = reproxy_wrap.main(["--logdir", "/tmp/logs"], {})
        self.assertEqual(ret, 2)
        self.assertIn(
            "error: A command must be specified after '--'",
            stderr_buf.getvalue(),
        )

    def _run_main(
        self,
        tmp: pathlib.Path,
        *,
        boot_status: int = 0,
        boot_side_effect: Callable[..., tuple[int, object]] | None = None,
        run_side_effect: BaseException | None = None,
        shutdown_side_effect: Callable[..., int] | None = None,
    ) -> tuple[int, mock.MagicMock, mock.MagicMock, mock.MagicMock]:
        cfg_path = tmp / "reproxy.cfg"
        cfg_path.write_text("", encoding="utf-8")
        fake_reproxy_proc = mock.MagicMock(
            spec=reproxy_wrap.managed_process.ManagedProcess
        )
        boot_patch = (
            mock.patch.object(
                reproxy_wrap, "_bootstrap_start", side_effect=boot_side_effect
            )
            if boot_side_effect is not None
            else mock.patch.object(
                reproxy_wrap,
                "_bootstrap_start",
                return_value=(boot_status, fake_reproxy_proc),
            )
        )
        with (
            mock.patch.object(
                reproxy_wrap.rbe_profile,
                "load_if_present",
                return_value=None,
            ),
            mock.patch.object(
                reproxy_wrap,
                "_resolve_auth_type",
                return_value=reproxy_wrap.auth_env.AuthType.NONE,
            ),
            boot_patch,
            mock.patch.object(
                reproxy_wrap.signal_utils,
                "run_command",
                side_effect=run_side_effect,
            ) as mock_run,
            mock.patch.object(
                reproxy_wrap,
                "_bootstrap_shutdown",
                side_effect=shutdown_side_effect,
            ) as mock_shutdown,
        ):
            ret = reproxy_wrap.main(
                [
                    "--bindir",
                    "/mock/bin",
                    "--logdir",
                    str(tmp / "logs"),
                    "--tmpdir",
                    str(tmp / "tmp"),
                    "--cfg",
                    str(cfg_path),
                    "--auth-type",
                    "none",
                    "--",
                    "ninja",
                ],
                {"HOME": str(tmp), "FX_REMOTE_BUILD_METRICS": "0"},
            )
        return ret, mock_run, mock_shutdown, fake_reproxy_proc

    def test_cleans_tmp_dir_when_bootstrap_start_interrupted(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = pathlib.Path(tmpdir)
            ret, mock_run, mock_shutdown, _ = self._run_main(
                tmp, boot_status=130
            )
            self.assertEqual(ret, 130)
            self.assertFalse((tmp / "tmp").exists())
            mock_run.assert_not_called()
            mock_shutdown.assert_not_called()

    def test_signal_during_handoff_skips_command_and_shuts_down(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            tmp = pathlib.Path(tmpdir)
            fake_reproxy_proc = mock.MagicMock(
                spec=reproxy_wrap.managed_process.ManagedProcess
            )

            def start_then_signal(**_kwargs: object) -> tuple[int, object]:
                os.kill(os.getpid(), signal.SIGTERM)
                return 0, fake_reproxy_proc

            ret, mock_run, mock_shutdown, _ = self._run_main(
                tmp, boot_side_effect=start_then_signal
            )
            self.assertEqual(ret, 128 + signal.SIGTERM)
            self.assertFalse((tmp / "tmp").exists())
            mock_run.assert_not_called()
            mock_shutdown.assert_called_once()
            self.assertIs(
                mock_shutdown.call_args.kwargs["reproxy_proc"],
                fake_reproxy_proc,
            )

    def test_shutdown_shielded_from_termination_signals_after_interrupt(
        self,
    ) -> None:
        for err in (
            reproxy_wrap.signal_utils.BuildInterruptedError(130, signal.SIGINT),
            KeyboardInterrupt(),
        ):
            with (
                self.subTest(err=type(err).__name__),
                tempfile.TemporaryDirectory() as tmpdir,
            ):
                tmp = pathlib.Path(tmpdir)
                log_dir = tmp / "logs"
                log_dir.mkdir()
                (log_dir / "rbe_20261218.rrpl").write_text(
                    "rrpl", encoding="utf-8"
                )

                def fake_shutdown(**_kwargs: object) -> int:
                    for sig in reproxy_wrap.signal_utils.TERMINATION_SIGNALS:
                        os.kill(os.getpid(), sig)
                    return 0

                prev_handlers = {
                    sig: signal.getsignal(sig)
                    for sig in reproxy_wrap.signal_utils.TERMINATION_SIGNALS
                }
                ret, _, mock_shutdown, fake_reproxy_proc = self._run_main(
                    tmp,
                    run_side_effect=err,
                    shutdown_side_effect=fake_shutdown,
                )

                self.assertEqual(ret, 130)
                mock_shutdown.assert_called_once()
                self.assertIs(
                    mock_shutdown.call_args.kwargs["reproxy_proc"],
                    fake_reproxy_proc,
                )
                for sig, prev_h in prev_handlers.items():
                    self.assertEqual(signal.getsignal(sig), prev_h)
                self.assertTrue((log_dir / reproxy_wrap.RRPL_NAME).is_symlink())


if __name__ == "__main__":
    unittest.main()
