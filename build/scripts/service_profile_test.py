#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import io
import json
import os
import tempfile
import unittest
from contextlib import redirect_stdout
from pathlib import Path
from unittest import mock

import service_profile


class FakeProfile:
    def __init__(
        self,
        endpoint: str,
        threads: int,
        name: str = "default",
        auth_type: str = "none",
    ) -> None:
        self.endpoint = endpoint
        self.threads = threads
        self.name = name
        self.auth_type = auth_type
        self.quota_project = "fake-quota-proj"

    @classmethod
    def from_dict(cls, data: service_profile.JSONObject) -> FakeProfile:
        return cls(
            endpoint=str(data.get("endpoint", "")),
            threads=int(str(data.get("threads", 0))),
            name=str(data.get("profile_name", "default")),
            auth_type=str(data.get("auth_type", "none")),
        )

    def to_env_dict(self, *, fuchsia_dir: Path | None = None) -> dict[str, str]:
        env = {"MY_ENDPOINT": self.endpoint}
        if fuchsia_dir is not None:
            env["MY_FUCHSIA_DIR"] = str(fuchsia_dir)
        return env


class TestServiceProfileManager(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = Path(self.temp_dir.name)

        # Setup template profiles directory
        self.profiles_relpath = Path("build/myservice/profiles")
        self.profiles_dir = self.fuchsia_dir / self.profiles_relpath
        self.profiles_dir.mkdir(parents=True, exist_ok=True)

        self.default_json = self.profiles_dir / "default.json"
        self.default_json.write_text(
            json.dumps(
                {"endpoint": "https://default.example.com", "threads": 4}
            )
        )

        self.custom_json = self.profiles_dir / "custom.json"
        self.custom_json.write_text(
            json.dumps({"endpoint": "https://custom.example.com", "threads": 8})
        )

        self.config_relpath = Path(".fx/config/myservice_profile.json")

        self.spec = service_profile.ServiceProfileSpec(
            service_name="myservice",
            env_profile_var="MYSERVICE_PROFILE",
            profiles_relpath=self.profiles_relpath,
            config_relpath=self.config_relpath,
            serialized_env_vars=frozenset({"MY_ENDPOINT", "MY_EXTRA"}),
        )
        self.manager = service_profile.ServiceProfileManager(
            FakeProfile, self.spec
        )

    def tearDown(self) -> None:
        self.temp_dir.cleanup()

    def test_resolve_paths_fallback_to_default_template(self) -> None:
        paths = self.manager.resolve_paths(self.fuchsia_dir, {})
        self.assertEqual(paths.active_name, "default")
        self.assertEqual(paths.active_json, self.default_json)
        self.assertEqual(paths.active_inputs, [self.default_json])
        self.assertEqual(
            paths.available_json, [self.custom_json, self.default_json]
        )

    def test_select_creates_single_combined_json(self) -> None:
        self.manager.select(self.fuchsia_dir, "custom")

        config_path = self.fuchsia_dir / self.config_relpath
        self.assertTrue(config_path.is_file())

        saved = json.loads(config_path.read_text())
        self.assertEqual(saved["profile_name"], "custom")
        self.assertEqual(saved["endpoint"], "https://custom.example.com")
        self.assertEqual(saved["threads"], 8)

        # Confirm path resolution now points to the single on-disk file
        paths = self.manager.resolve_paths(self.fuchsia_dir, {})
        self.assertEqual(paths.active_name, "custom")
        self.assertEqual(paths.active_json, config_path)
        self.assertEqual(paths.active_inputs, [config_path])

    def test_select_nonexistent_profile_raises_error(self) -> None:
        with self.assertRaises(FileNotFoundError):
            self.manager.select(self.fuchsia_dir, "does_not_exist")

    def test_env_override_has_highest_precedence(self) -> None:
        # Select 'custom' on disk
        self.manager.select(self.fuchsia_dir, "custom")

        # But set environment variable to 'default'
        paths = self.manager.resolve_paths(
            self.fuchsia_dir, {"MYSERVICE_PROFILE": "default"}
        )
        self.assertEqual(paths.active_name, "default")
        self.assertEqual(paths.active_json, self.default_json)
        self.assertEqual(paths.active_inputs, [self.default_json])

    def test_env_override_nonexistent_profile_raises_error(self) -> None:
        with self.assertRaises(FileNotFoundError) as ctx:
            self.manager.resolve_paths(
                self.fuchsia_dir, {"MYSERVICE_PROFILE": "nonexistent"}
            )
        self.assertIn("nonexistent", str(ctx.exception))

    def test_load_active_profile(self) -> None:
        # Load fallback default
        prof = self.manager.load(self.fuchsia_dir, {})
        self.assertEqual(prof.endpoint, "https://default.example.com")
        self.assertEqual(prof.name, "default")

        # Select custom and load
        self.manager.select(self.fuchsia_dir, "custom")
        prof = self.manager.load(self.fuchsia_dir, {})
        self.assertEqual(prof.endpoint, "https://custom.example.com")
        self.assertEqual(prof.name, "custom")

    def test_load_explicit_named_profile(self) -> None:
        prof = self.manager.load(self.fuchsia_dir, {}, name="custom")
        self.assertEqual(prof.endpoint, "https://custom.example.com")

    def test_main_argparser_structure(self) -> None:
        parser = self.manager._main_argparser(
            default_fuchsia_dir=self.fuchsia_dir
        )
        args = parser.parse_args(["list", "-v"])
        self.assertEqual(args.subcommand, "list")
        self.assertTrue(args.verbose)
        self.assertEqual(args.fuchsia_dir, self.fuchsia_dir)

    def test_cli_list_and_active(self) -> None:
        # Test 'list' subcommand
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "list"], {}
            )
        self.assertEqual(ret, 0)
        output = buf.getvalue().splitlines()
        self.assertIn("custom", output)
        self.assertIn("default", output)

        # Test 'active' subcommand before selection
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "active"], {}
            )
        self.assertEqual(ret, 0)
        self.assertEqual(buf.getvalue().strip(), "default")

        # Test 'select' subcommand
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "select", "custom"], {}
            )
        self.assertEqual(ret, 0)
        self.assertIn("MYSERVICE profile set to: custom", buf.getvalue())

        # Test 'active' after selection
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "active"], {}
            )
        self.assertEqual(ret, 0)
        self.assertEqual(buf.getvalue().strip(), "custom")

    def test_cli_run_subcommand(self) -> None:
        with mock.patch("os.execvpe") as mock_exec:
            self.manager.main(
                [
                    f"--fuchsia-dir={self.fuchsia_dir}",
                    "run",
                    "--",
                    "echo",
                    "hi",
                ],
                {"EXISTING": "1"},
            )
            mock_exec.assert_called_once()
            cmd, args, env = mock_exec.call_args[0]
            self.assertEqual(cmd, "echo")
            self.assertEqual(args, ["echo", "hi"])
            self.assertEqual(env["MY_ENDPOINT"], "https://default.example.com")
            self.assertEqual(env["EXISTING"], "1")

    def test_cli_auth_type_subcommand(self) -> None:
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "auth-type"], {}
            )
        self.assertEqual(ret, 0)
        self.assertEqual(buf.getvalue().strip(), "none")

    def test_cli_quota_project_subcommand(self) -> None:
        buf = io.StringIO()
        with redirect_stdout(buf):
            ret = self.manager.main(
                [f"--fuchsia-dir={self.fuchsia_dir}", "quota-project"], {}
            )
        self.assertEqual(ret, 0)
        self.assertEqual(buf.getvalue().strip(), "fake-quota-proj")

    @mock.patch.object(os, "execvpe", autospec=True)
    def test_run_with_profile_sets_profile_env_var(
        self, mock_exec: mock.MagicMock
    ) -> None:
        ret = self.manager.main(
            [
                f"--fuchsia-dir={self.fuchsia_dir}",
                "run",
                "-p",
                "custom",
                "--",
                "true",
            ],
            {},
        )
        self.assertEqual(ret, 0)
        mock_exec.assert_called_once()
        env = mock_exec.call_args.args[2]
        self.assertEqual(env["MY_ENDPOINT"], "https://custom.example.com")
        self.assertEqual(env["MYSERVICE_PROFILE"], "custom")

    @mock.patch.object(os, "execvpe", autospec=True)
    def test_run_without_profile_leaves_profile_env_var_unset(
        self, mock_exec: mock.MagicMock
    ) -> None:
        ret = self.manager.main(
            [f"--fuchsia-dir={self.fuchsia_dir}", "run", "--", "true"],
            {"MY_EXTRA": "stale", "UNRELATED": "keep"},
        )
        self.assertEqual(ret, 0)
        mock_exec.assert_called_once()
        env = mock_exec.call_args.args[2]
        self.assertNotIn("MYSERVICE_PROFILE", env)
        self.assertNotIn("MY_EXTRA", env)
        self.assertEqual(env["UNRELATED"], "keep")

    def test_has_profile(self) -> None:
        self.assertTrue(self.manager.has_profile(self.fuchsia_dir, "default"))
        self.assertTrue(self.manager.has_profile(self.fuchsia_dir, "custom"))
        self.assertFalse(self.manager.has_profile(self.fuchsia_dir, "missing"))
        self.assertFalse(self.manager.has_profile(self.fuchsia_dir, ""))
        self.assertFalse(self.manager.has_profile(self.fuchsia_dir, "."))
        self.assertFalse(self.manager.has_profile(self.fuchsia_dir, ".."))
        self.assertFalse(
            self.manager.has_profile(self.fuchsia_dir, "../default")
        )
        self.assertFalse(
            self.manager.has_profile(self.fuchsia_dir, "sub/default")
        )
        self.assertFalse(
            self.manager.has_profile(self.fuchsia_dir, "sub\\default")
        )

    def test_strip_env_and_apply_profile_override(self) -> None:
        original = {
            "MY_ENDPOINT": "https://ambient.example.com",
            "MY_EXTRA": "stale",
            "MYSERVICE_PROFILE": "old",
            "KEEP": "yes",
        }
        stripped = self.manager.strip_env(original)
        self.assertEqual(
            stripped,
            {"MYSERVICE_PROFILE": "old", "KEEP": "yes"},
        )
        # Does not mutate input.
        self.assertIn("MY_ENDPOINT", original)

        overridden = self.manager.apply_profile_override(original, "custom")
        self.assertEqual(
            overridden,
            {"MYSERVICE_PROFILE": "custom", "KEEP": "yes"},
        )
        self.assertEqual(original["MYSERVICE_PROFILE"], "old")

        with self.assertRaises(ValueError):
            self.manager.apply_profile_override(original, "")
        for bad_name in (
            ".",
            "..",
            "../default",
            "sub/default",
            "sub\\default",
        ):
            with self.subTest(bad_name=bad_name):
                with self.assertRaises(ValueError):
                    self.manager.apply_profile_override(original, bad_name)
                with self.assertRaises(ValueError):
                    self.manager.resolve_paths(
                        self.fuchsia_dir, {"MYSERVICE_PROFILE": bad_name}
                    )
                with self.assertRaises(ValueError):
                    self.manager.select(self.fuchsia_dir, bad_name)
                with self.assertRaises(ValueError):
                    self.manager.load(self.fuchsia_dir, {}, name=bad_name)

    def test_load_if_present(self) -> None:
        # Returns None when no default profile exists on disk.
        with tempfile.TemporaryDirectory() as empty_td:
            empty_dir = Path(empty_td)
            self.assertIsNone(self.manager.load_if_present(empty_dir, {}))
            # Explicit env override still raises FileNotFoundError when missing.
            with self.assertRaises(FileNotFoundError):
                self.manager.load_if_present(
                    empty_dir, {"MYSERVICE_PROFILE": "typo"}
                )
            # Malformed sticky config still raises ValueError.
            cfg = empty_dir / self.config_relpath
            cfg.parent.mkdir(parents=True)
            cfg.write_text("{not-json", encoding="utf-8")
            with self.assertRaises(ValueError):
                self.manager.load_if_present(empty_dir, {})

        # Returns loaded profile when default exists.
        prof = self.manager.load_if_present(self.fuchsia_dir, {})
        self.assertIsNotNone(prof)
        assert prof is not None
        self.assertEqual(prof.endpoint, "https://default.example.com")

    @mock.patch.object(os, "execvpe", autospec=True)
    def test_run_passes_fuchsia_dir_to_to_env_dict(
        self, mock_exec: mock.MagicMock
    ) -> None:
        ret = self.manager.main(
            [f"--fuchsia-dir={self.fuchsia_dir}", "run", "--", "true"], {}
        )
        self.assertEqual(ret, 0)
        self.assertEqual(
            mock_exec.call_args.args[2]["MY_FUCHSIA_DIR"], str(self.fuchsia_dir)
        )


class TestGrpcEndpointAndTlsHelpers(unittest.TestCase):
    def test_parse_grpc_uri_valid(self) -> None:
        cases = (
            (
                "grpcs://remotebuildexecution.googleapis.com:443",
                None,
                service_profile.GrpcEndpoint(
                    uri="grpcs://remotebuildexecution.googleapis.com:443",
                    host="remotebuildexecution.googleapis.com",
                    port=443,
                    host_port="remotebuildexecution.googleapis.com:443",
                    no_security=False,
                    tls_server_name=None,
                ),
            ),
            (
                "GRPCS://My-Host.Example.com/",
                "sni.example.com",
                service_profile.GrpcEndpoint(
                    uri="grpcs://my-host.example.com",
                    host="my-host.example.com",
                    port=443,
                    host_port="my-host.example.com:443",
                    no_security=False,
                    tls_server_name="sni.example.com",
                ),
            ),
            (
                "grpc://localhost:50051",
                None,
                service_profile.GrpcEndpoint(
                    uri="grpc://localhost:50051",
                    host="localhost",
                    port=50051,
                    host_port="localhost:50051",
                    no_security=True,
                    tls_server_name=None,
                ),
            ),
            (
                "grpc://[::1]:50051",
                None,
                service_profile.GrpcEndpoint(
                    uri="grpc://[::1]:50051",
                    host="::1",
                    port=50051,
                    host_port="[::1]:50051",
                    no_security=True,
                    tls_server_name=None,
                ),
            ),
            (
                "grpc://buildgrid.local",
                "",
                service_profile.GrpcEndpoint(
                    uri="grpc://buildgrid.local",
                    host="buildgrid.local",
                    port=80,
                    host_port="buildgrid.local:80",
                    no_security=True,
                    tls_server_name=None,
                ),
            ),
        )
        for raw_uri, sni, expected in cases:
            with self.subTest(raw_uri=raw_uri, sni=sni):
                got = service_profile.parse_grpc_uri(
                    raw_uri, field_name="test_service", tls_server_name=sni
                )
                self.assertEqual(got, expected)
                self.assertEqual(got.use_tls, not expected.no_security)
                self.assertEqual(
                    got.effective_tls_server_name,
                    expected.tls_server_name or expected.host,
                )

    def test_parse_grpc_uri_invalid(self) -> None:
        bad_uris = (
            "",
            "grpcs://host :443",
            "host:443",
            "https://host:443",
            "grpcs://",
            "grpc://:50051",
            "grpc://localhost:0",
            "grpc://localhost:99999",
            "grpc://localhost:abc",
            "grpcs://host:443/v2",
            "grpcs://user@host:443",
            "grpcs://@host:443",
            "grpcs://:@host:443",
            "grpcs://host:443?tls=1",
            "grpcs://host:443#frag",
        )
        for raw_uri in bad_uris:
            with self.subTest(raw_uri=raw_uri):
                with self.assertRaises(ValueError):
                    service_profile.parse_grpc_uri(
                        raw_uri, field_name="test_service"
                    )

    def test_tls_ca_cert_and_server_name_helpers(self) -> None:
        self.assertIsNone(
            service_profile.validate_tls_ca_cert(None, allow_tls=False)
        )
        self.assertIsNone(
            service_profile.validate_tls_ca_cert("", allow_tls=False)
        )
        self.assertEqual(
            service_profile.validate_tls_ca_cert(
                "certs/my ca.pem", allow_tls=True
            ),
            "certs/my ca.pem",
        )
        for bad in ("   ", "a\nb.pem", "a\rb.pem"):
            with self.assertRaises(ValueError):
                service_profile.validate_tls_ca_cert(bad, allow_tls=True)
        with self.assertRaises(ValueError):
            service_profile.validate_tls_ca_cert(
                "certs/ca.pem", allow_tls=False
            )

        fuchsia_dir = Path("/fake/fuchsia")
        self.assertIsNone(
            service_profile.resolve_tls_ca_cert(None, fuchsia_dir)
        )
        self.assertEqual(
            service_profile.resolve_tls_ca_cert("certs/ca.pem", fuchsia_dir),
            Path("/fake/fuchsia/certs/ca.pem"),
        )
        self.assertEqual(
            service_profile.resolve_tls_ca_cert("/etc/ssl/ca.pem", fuchsia_dir),
            Path("/etc/ssl/ca.pem"),
        )

        self.assertIsNone(
            service_profile.validate_tls_server_name("", allow_tls=False)
        )
        self.assertEqual(
            service_profile.validate_tls_server_name(
                "rbe.example.com", allow_tls=True
            ),
            "rbe.example.com",
        )
        for bad_sni in ("bad host", "host:443", "host/path"):
            with self.assertRaises(ValueError):
                service_profile.validate_tls_server_name(
                    bad_sni, allow_tls=True
                )
        with self.assertRaises(ValueError):
            service_profile.validate_tls_server_name(
                "rbe.example.com", allow_tls=False
            )

    def test_extract_gcp_project_id_and_optional_nonempty(self) -> None:
        self.assertEqual(service_profile.extract_gcp_project_id(""), "")
        self.assertEqual(service_profile.extract_gcp_project_id("default"), "")
        self.assertEqual(
            service_profile.extract_gcp_project_id("projects/"), ""
        )
        self.assertEqual(
            service_profile.extract_gcp_project_id("projects//instances/foo"),
            "",
        )
        self.assertEqual(
            service_profile.extract_gcp_project_id(
                "projects/custom-proj/instances/default"
            ),
            "custom-proj",
        )
        self.assertEqual(
            service_profile.extract_gcp_project_id("projects/only-proj"),
            "only-proj",
        )

        self.assertIsNone(service_profile.optional_nonempty({}, "KEY"))
        self.assertIsNone(service_profile.optional_nonempty({"KEY": ""}, "KEY"))
        self.assertEqual(
            service_profile.optional_nonempty({"KEY": "val"}, "KEY"),
            "val",
        )


if __name__ == "__main__":
    unittest.main()
