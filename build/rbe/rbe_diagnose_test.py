#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for rbe_diagnose."""

import contextlib
import io
import pathlib
import shutil
import socket
import ssl
import subprocess
import tempfile
import time
import unittest
from unittest import mock

from build.auth import auth_env
from build.rbe import rbe_diagnose, rbe_profile
from build.resultstore import rs_profile


class MeasureLatencyTests(unittest.TestCase):
    @mock.patch.object(time, "perf_counter")
    def test_latency_measured(self, mock_perf: mock.Mock) -> None:
        mock_perf.side_effect = [1.0, 3.5]
        with rbe_diagnose._measure_latency() as tracker:
            pass
        self.assertAlmostEqual(tracker.duration, 2.5)


class StatusEnumTests(unittest.TestCase):
    @mock.patch.object(rbe_diagnose, "IS_TTY", True)
    def test_status_str_ok(self) -> None:
        s = str(rbe_diagnose.Status.OK)
        self.assertIn("OK", s)
        self.assertIn(rbe_diagnose.GREEN, s)

    @mock.patch.object(rbe_diagnose, "IS_TTY", True)
    def test_status_str_warn(self) -> None:
        s = str(rbe_diagnose.Status.WARN)
        self.assertIn("WARN", s)
        self.assertIn(rbe_diagnose.YELLOW, s)

    @mock.patch.object(rbe_diagnose, "IS_TTY", True)
    def test_status_str_fail(self) -> None:
        s = str(rbe_diagnose.Status.FAIL)
        self.assertIn("FAIL", s)
        self.assertIn(rbe_diagnose.RED, s)

    @mock.patch.object(rbe_diagnose, "IS_TTY", False)
    def test_status_str_no_color(self) -> None:
        s = str(rbe_diagnose.Status.OK)
        self.assertEqual("[OK]", s)


class PrintStatusTests(unittest.TestCase):
    def test_print_status_no_duration(self) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            rbe_diagnose._print_status(rbe_diagnose.Status.OK, "Hello")
        self.assertIn("Hello", output.getvalue())
        self.assertNotIn("in", output.getvalue())

    def test_print_status_with_duration(self) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            rbe_diagnose._print_status(rbe_diagnose.Status.OK, "Hello", 1.25)
        self.assertIn("Hello", output.getvalue())
        self.assertIn("in 1.250s", output.getvalue())


class DiagnoseDnsTests(unittest.TestCase):
    @mock.patch.object(socket, "getaddrinfo")
    def test_dns_success(self, mock_dns: mock.Mock) -> None:
        mock_dns.return_value = [
            (socket.AF_INET, socket.SOCK_STREAM, 6, "", ("1.2.3.4", 0))
        ]
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = rbe_diagnose._diagnose_dns("example.com")
        self.assertIsNotNone(result)
        assert result is not None
        self.assertIsInstance(result, rbe_diagnose.DnsResult)
        self.assertEqual(result.ip, "1.2.3.4")
        self.assertEqual(result.family, socket.AF_INET)
        self.assertIn("DNS resolution", output.getvalue())

    @mock.patch.object(socket, "getaddrinfo")
    def test_dns_failed(self, mock_dns: mock.Mock) -> None:
        mock_dns.side_effect = socket.gaierror("DNS failed")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            result = rbe_diagnose._diagnose_dns("example.com")
        self.assertIsNone(result)
        self.assertIn("DNS resolution failed", output.getvalue())


class DiagnoseTcpTests(unittest.TestCase):
    @mock.patch.object(socket, "socket")
    def test_tcp_success(self, mock_sock: mock.Mock) -> None:
        mock_s = mock_sock.return_value
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            sock = rbe_diagnose._diagnose_tcp("1.2.3.4", 443, socket.AF_INET)
        self.assertEqual(sock, mock_s)
        self.assertIn("TCP connection established", output.getvalue())

    @mock.patch.object(socket, "socket")
    def test_tcp_timeout(self, mock_sock: mock.Mock) -> None:
        mock_s = mock_sock.return_value
        mock_s.connect.side_effect = socket.timeout("Timed out")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            sock = rbe_diagnose._diagnose_tcp("1.2.3.4", 443, socket.AF_INET)
        self.assertIsNone(sock)
        self.assertIn("TCP connection failed to 1.2.3.4", output.getvalue())


class DiagnoseTlsTests(unittest.TestCase):
    @mock.patch.object(rbe_diagnose, "ssl", autospec=True, spec_set=True)
    def test_tls_success_with_ca_cert_and_server_name(
        self, mock_ssl: mock.Mock
    ) -> None:
        mock_ssl.SSLError = ssl.SSLError
        mock_s = mock.create_autospec(
            socket.socket, instance=True, spec_set=True
        )
        ca_cert = pathlib.Path("/etc/ssl/certs/custom-ca.pem")
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            success = rbe_diagnose._diagnose_tls(
                mock_s,
                "127.0.0.1",
                ca_cert=ca_cert,
                server_hostname="rbe.example.com",
            )
        self.assertTrue(success)
        mock_ssl.create_default_context.assert_called_once_with(
            cafile="/etc/ssl/certs/custom-ca.pem"
        )
        mock_ssl.create_default_context.return_value.wrap_socket.assert_called_once_with(
            mock_s, server_hostname="rbe.example.com"
        )

    @mock.patch.object(rbe_diagnose, "_diagnose_tls", autospec=True)
    @mock.patch.object(rbe_diagnose, "_diagnose_tcp", autospec=True)
    @mock.patch.object(rbe_diagnose, "_diagnose_dns", autospec=True)
    def test_plaintext_endpoint_skips_tls(
        self,
        mock_dns: mock.Mock,
        mock_tcp: mock.Mock,
        mock_tls: mock.Mock,
    ) -> None:
        mock_dns.return_value = rbe_diagnose.DnsResult(
            ip="127.0.0.1", family=socket.AF_INET
        )
        mock_sock = mock.create_autospec(
            socket.socket, instance=True, spec_set=True
        )
        mock_tcp.return_value = mock_sock
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            ok = rbe_diagnose._diagnose_endpoint(
                "localhost", 50051, use_tls=False
            )
        self.assertTrue(ok)
        mock_sock.close.assert_called_once()
        mock_tls.assert_not_called()
        self.assertIn("Plaintext gRPC configured", output.getvalue())

    @mock.patch.object(
        rbe_diagnose, "_diagnose_tls", autospec=True, spec_set=True
    )
    @mock.patch.object(
        rbe_diagnose, "_diagnose_tcp", autospec=True, spec_set=True
    )
    @mock.patch.object(
        rbe_diagnose, "_diagnose_dns", autospec=True, spec_set=True
    )
    def test_diagnose_endpoint_prints_sni_override(
        self,
        mock_dns: mock.Mock,
        mock_tcp: mock.Mock,
        mock_tls: mock.Mock,
    ) -> None:
        mock_dns.return_value = rbe_diagnose.DnsResult(
            ip="127.0.0.1", family=socket.AF_INET
        )
        mock_sock = mock.create_autospec(
            socket.socket, instance=True, spec_set=True
        )
        mock_tcp.return_value = mock_sock
        mock_tls.return_value = True
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            ok = rbe_diagnose._diagnose_endpoint(
                "127.0.0.1",
                8980,
                use_tls=True,
                tls_server_name="rs.internal.example.com",
            )
        self.assertTrue(ok)
        self.assertIn("(SNI: rs.internal.example.com)", output.getvalue())

    @mock.patch.object(ssl, "create_default_context")
    def test_tls_failed(self, mock_ssl: mock.Mock) -> None:
        mock_ctx = mock_ssl.return_value
        mock_ctx.wrap_socket.side_effect = ssl.SSLError("SSL failed")
        mock_s = mock.Mock()
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            success = rbe_diagnose._diagnose_tls(mock_s, "example.com")
        self.assertFalse(success)
        self.assertIn("TLS handshake failed", output.getvalue())


class CheckGcloudAuthTests(unittest.TestCase):
    @mock.patch.object(shutil, "which")
    def test_gcloud_missing(self, mock_which: mock.Mock) -> None:
        mock_which.return_value = None
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            rbe_diagnose._check_gcloud_auth()
        self.assertIn("gcloud CLI not found on PATH", output.getvalue())

    @mock.patch.object(shutil, "which")
    @mock.patch.object(subprocess, "run")
    def test_gcloud_success(
        self, mock_run: mock.Mock, mock_which: mock.Mock
    ) -> None:
        mock_which.return_value = "/path/to/gcloud"
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            rbe_diagnose._check_gcloud_auth()
        self.assertIn("gcloud credential retrieval", output.getvalue())


class CheckLoasCertTests(unittest.TestCase):
    @mock.patch.object(rbe_diagnose, "shutil", autospec=True)
    def test_gcertstatus_missing(self, mock_shutil: mock.Mock) -> None:
        mock_shutil.which.return_value = None
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            valid = rbe_diagnose._check_loas_cert()
        self.assertFalse(valid)
        self.assertEqual(output.getvalue(), "")

    @mock.patch.object(rbe_diagnose, "shutil", autospec=True)
    @mock.patch.object(rbe_diagnose, "subprocess", autospec=True)
    def test_gcertstatus_valid(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/path/to/gcertstatus"
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(),
            returncode=0,
        )
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            valid = rbe_diagnose._check_loas_cert()
        self.assertTrue(valid)
        self.assertIn(
            "LOAS certificate valid and active",
            output.getvalue(),
        )

    @mock.patch.object(rbe_diagnose, "shutil", autospec=True)
    @mock.patch.object(rbe_diagnose, "subprocess", autospec=True)
    def test_gcertstatus_expired(
        self, mock_subprocess: mock.Mock, mock_shutil: mock.Mock
    ) -> None:
        mock_shutil.which.return_value = "/path/to/gcertstatus"
        mock_subprocess.CalledProcessError = subprocess.CalledProcessError
        mock_subprocess.TimeoutExpired = subprocess.TimeoutExpired
        mock_subprocess.run.side_effect = subprocess.CalledProcessError(
            1, "gcertstatus"
        )
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            valid = rbe_diagnose._check_loas_cert()
        self.assertFalse(valid)
        self.assertIn(
            "LOAS certificate is expired, invalid, or missing",
            output.getvalue(),
        )


class DiagnoseCredentialsTests(unittest.TestCase):
    @mock.patch.object(rbe_diagnose, "_check_bazel_cred_helper", autospec=True)
    @mock.patch.object(rbe_diagnose, "_check_gcloud_auth", autospec=True)
    @mock.patch.object(
        rbe_diagnose,
        "_check_loas_cert",
        autospec=True,
        return_value=True,
    )
    @mock.patch.object(
        auth_env,
        "resolve_build_auth_type",
        autospec=True,
        return_value=auth_env.AuthType.LOAS,
    )
    def test_loas_skips_gcloud_auth(
        self,
        _mock_resolve: mock.Mock,
        mock_loas: mock.Mock,
        mock_gcloud: mock.Mock,
        mock_helper: mock.Mock,
    ) -> None:
        rbe_diagnose._diagnose_credentials(env={})
        mock_loas.assert_called_once()
        mock_gcloud.assert_not_called()
        mock_helper.assert_called_once()

    @mock.patch.object(rbe_diagnose, "_check_bazel_cred_helper", autospec=True)
    @mock.patch.object(rbe_diagnose, "_check_gcloud_auth", autospec=True)
    @mock.patch.object(
        rbe_diagnose, "_check_loas_cert", autospec=True, return_value=False
    )
    @mock.patch.object(
        auth_env,
        "resolve_build_auth_type",
        autospec=True,
        return_value=auth_env.AuthType.OAUTH,
    )
    @mock.patch.object(rbe_diagnose, "shutil", autospec=True)
    def test_oauth_runs_gcloud_auth_and_skips_cred_helper(
        self,
        mock_shutil: mock.Mock,
        _mock_resolve: mock.Mock,
        mock_loas: mock.Mock,
        mock_gcloud: mock.Mock,
        mock_helper: mock.Mock,
    ) -> None:
        mock_shutil.which.return_value = None
        rbe_diagnose._diagnose_credentials(env={})
        mock_loas.assert_called_once()
        mock_gcloud.assert_called_once()
        mock_helper.assert_not_called()

    @mock.patch.object(rbe_diagnose, "_check_bazel_cred_helper", autospec=True)
    @mock.patch.object(rbe_diagnose, "_check_gcloud_auth", autospec=True)
    @mock.patch.object(
        rbe_diagnose, "_check_loas_cert", autospec=True, return_value=False
    )
    @mock.patch.object(
        auth_env, "cached_auth_type", autospec=True, return_value=None
    )
    @mock.patch.object(auth_env, "resolve_build_auth_type", autospec=True)
    @mock.patch.object(rbe_diagnose, "shutil", autospec=True)
    def test_expired_loas_corp_skips_resolve_and_gcloud(
        self,
        mock_shutil: mock.Mock,
        mock_resolve: mock.Mock,
        _mock_cached: mock.Mock,
        mock_loas: mock.Mock,
        mock_gcloud: mock.Mock,
        mock_helper: mock.Mock,
    ) -> None:
        mock_shutil.which.return_value = "/path/to/gcertstatus"
        rbe_diagnose._diagnose_credentials(env={})
        mock_loas.assert_called_once()
        mock_resolve.assert_not_called()
        mock_gcloud.assert_not_called()
        mock_helper.assert_called_once()


class MainTests(unittest.TestCase):
    @mock.patch.object(rbe_diagnose, "_diagnose_credentials", autospec=True)
    @mock.patch.object(
        rbe_diagnose, "_diagnose_endpoints", autospec=True, return_value=True
    )
    def test_main_passed(
        self, mock_endpoints: mock.Mock, mock_creds: mock.Mock
    ) -> None:
        output = io.StringIO()
        env = {"FOO": "bar"}
        with contextlib.redirect_stdout(output):
            rc = rbe_diagnose.main((), env=env)
        self.assertEqual(rc, 0)
        mock_endpoints.assert_called_once_with(
            fuchsia_dir=rbe_diagnose._FUCHSIA_DIR, env=env
        )
        mock_creds.assert_called_once_with(
            env=env, fuchsia_dir=rbe_diagnose._FUCHSIA_DIR
        )
        self.assertIn("PASSED", output.getvalue())

    @mock.patch.object(rbe_diagnose, "_diagnose_credentials", autospec=True)
    @mock.patch.object(
        rbe_diagnose, "_diagnose_endpoints", autospec=True, return_value=False
    )
    def test_main_failed_endpoints(
        self, mock_endpoints: mock.Mock, mock_creds: mock.Mock
    ) -> None:
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            rc = rbe_diagnose.main((), env={})
        self.assertEqual(rc, 0)
        mock_endpoints.assert_called_once_with(
            fuchsia_dir=rbe_diagnose._FUCHSIA_DIR, env={}
        )
        mock_creds.assert_called_once_with(
            env={}, fuchsia_dir=rbe_diagnose._FUCHSIA_DIR
        )
        self.assertIn("FAILED", output.getvalue())

    @mock.patch.object(rbe_diagnose, "_check_loas_cert", autospec=True)
    def test_resolve_endpoints_and_skip_creds_for_custom_profile(
        self, mock_loas: mock.Mock
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir = pathlib.Path(td)
            custom_prof = rbe_profile.fake(
                profile_name="buildgrid",
                rbe_service="grpc://localhost:50051",
                rbe_instance="main",
                auth_type="none",
            )
            env = custom_prof.to_env_dict()
            specs = rbe_diagnose._resolve_endpoints(fuchsia_dir, env)
            self.assertSequenceEqual(
                specs,
                (
                    rbe_diagnose._EndpointSpec(
                        host="localhost",
                        port=50051,
                        use_tls=False,
                        ca_cert=None,
                    ),
                ),
            )
            output = io.StringIO()
            with contextlib.redirect_stdout(output):
                rbe_diagnose._diagnose_credentials(
                    env=env, fuchsia_dir=fuchsia_dir
                )
            mock_loas.assert_not_called()
            self.assertIn("auth_type='none'", output.getvalue())

            split_prof = rbe_profile.fake(
                profile_name="split",
                rbe_service="grpcs://127.0.0.1:8980",
                cas_service="grpcs://127.0.0.1:8981",
                tls_server_name="rbe.example.com",
                rbe_instance="main",
                auth_type="none",
            )
            split_specs = rbe_diagnose._resolve_endpoints(
                fuchsia_dir, split_prof.to_env_dict()
            )
            self.assertSequenceEqual(
                split_specs,
                (
                    rbe_diagnose._EndpointSpec(
                        host="127.0.0.1",
                        port=8980,
                        use_tls=True,
                        ca_cert=None,
                        tls_server_name="rbe.example.com",
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="127.0.0.1",
                        port=8981,
                        use_tls=True,
                        ca_cert=None,
                        tls_server_name="rbe.example.com",
                    ),
                ),
            )

            # Custom unauthenticated RsProfile endpoints are included when
            # ResultStore is enabled, without pulling in Google BES hosts.
            custom_rs = rs_profile.fake(
                rs_service="grpc://localhost:1985",
                cas_service="grpc://localhost:50051",
                bes_backend="grpc://localhost:1986",
                auth_type="none",
            )
            rs_env = (
                custom_prof.to_env_dict()
                | custom_rs.to_env_dict()
                | {"FX_BUILD_RESULTSTORE_OVERRIDE": "all"}
            )
            rs_specs = rbe_diagnose._resolve_endpoints(fuchsia_dir, rs_env)
            self.assertSequenceEqual(
                rs_specs,
                (
                    rbe_diagnose._EndpointSpec(
                        host="localhost",
                        port=50051,
                        use_tls=False,
                        ca_cert=None,
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="localhost",
                        port=1986,
                        use_tls=False,
                        ca_cert=None,
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="localhost",
                        port=1985,
                        use_tls=False,
                        ca_cert=None,
                    ),
                ),
            )

            # Shared host/port with distinct TLS SNI overrides and CA cert are
            # all preserved rather than deduplicated by (host, port) alone.
            tls_shared_rs = rs_profile.fake(
                rs_service="grpcs://proxy.example.com:8443",
                cas_service="grpcs://proxy.example.com:8443",
                bes_backend="grpcs://proxy.example.com:8443",
                rs_tls_server_name="rs.internal.example.com",
                cas_tls_server_name="cas.internal.example.com",
                tls_ca_cert="certs/rs-ca.pem",
                auth_type="none",
            )
            tls_rs_env = (
                custom_prof.to_env_dict()
                | tls_shared_rs.to_env_dict()
                | {"FX_BUILD_RESULTSTORE_OVERRIDE": "all"}
            )
            expected_rs_ca = fuchsia_dir.absolute() / "certs/rs-ca.pem"
            self.assertSequenceEqual(
                rbe_diagnose._resolve_endpoints(fuchsia_dir, tls_rs_env),
                (
                    rbe_diagnose._EndpointSpec(
                        host="localhost",
                        port=50051,
                        use_tls=False,
                        ca_cert=None,
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="proxy.example.com",
                        port=8443,
                        use_tls=True,
                        ca_cert=expected_rs_ca,
                        tls_server_name=None,
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="proxy.example.com",
                        port=8443,
                        use_tls=True,
                        ca_cert=expected_rs_ca,
                        tls_server_name="rs.internal.example.com",
                    ),
                    rbe_diagnose._EndpointSpec(
                        host="proxy.example.com",
                        port=8443,
                        use_tls=True,
                        ca_cert=expected_rs_ca,
                        tls_server_name="cas.internal.example.com",
                    ),
                ),
            )

            # Invalid FX_BUILD_RS_PROFILE surfaces as an error instead of
            # silently falling back when ResultStore is enabled.
            err = io.StringIO()
            with (
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(err),
            ):
                rc = rbe_diagnose.main(
                    ["--fuchsia-dir", str(fuchsia_dir)],
                    env=custom_prof.to_env_dict()
                    | {
                        "FX_BUILD_RESULTSTORE_OVERRIDE": "all",
                        rs_profile.ENV_PROFILE_NAME: "nonexistent",
                    },
                )
            self.assertEqual(rc, 1)
            self.assertIn("nonexistent", err.getvalue())

    @mock.patch.object(rbe_diagnose, "_diagnose_credentials", autospec=True)
    @mock.patch.object(
        rbe_diagnose, "_diagnose_endpoints", autospec=True, return_value=True
    )
    @mock.patch.object(rbe_profile, "load", autospec=True)
    def test_main_override_profile_strips_ambient_rbe_instance_and_preserves_rs_profile(
        self,
        mock_load: mock.Mock,
        mock_endpoints: mock.Mock,
        mock_creds: mock.Mock,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir = pathlib.Path(td)
            mock_load.return_value = rbe_profile.fake(
                profile_name="buildgrid",
                rbe_service="grpc://localhost:50051",
                rbe_instance="main",
                auth_type="none",
            )
            ambient_rbe_env = rbe_profile.fake(
                rbe_instance="projects/ambient/instances/default"
            ).to_env_dict()
            with contextlib.redirect_stdout(io.StringIO()):
                rc = rbe_diagnose.main(
                    ("--fuchsia-dir", str(fuchsia_dir), "-p", "buildgrid"),
                    env=ambient_rbe_env
                    | {"FX_BUILD_RESULTSTORE_OVERRIDE": "all"},
                )
            self.assertEqual(rc, 0)
            mock_load.assert_called_once_with(
                fuchsia_dir, mock.ANY, name="buildgrid"
            )
            passed_env = mock_endpoints.call_args.kwargs["env"]
            self.assertEqual(
                passed_env[rbe_profile.ENV_PROFILE_NAME], "buildgrid"
            )
            for key in ambient_rbe_env:
                self.assertNotIn(key, passed_env)
            self.assertNotIn(rs_profile.ENV_PROFILE_NAME, passed_env)
            mock_creds.assert_called_once_with(
                env=passed_env, fuchsia_dir=fuchsia_dir
            )

    def test_main_invalid_env_profile_fails_visibly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir = pathlib.Path(td)
            stderr = io.StringIO()
            with (
                contextlib.redirect_stdout(io.StringIO()),
                contextlib.redirect_stderr(stderr),
            ):
                rc = rbe_diagnose.main(
                    ("--fuchsia-dir", str(fuchsia_dir)),
                    env={rbe_profile.ENV_PROFILE_NAME: "nonexistent"},
                )
            self.assertEqual(rc, 1)
            self.assertIn("Unknown RBE profile", stderr.getvalue())


if __name__ == "__main__":
    unittest.main()
