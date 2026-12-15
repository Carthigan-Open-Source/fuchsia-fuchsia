#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for rbe_profile.py."""

import dataclasses
import pathlib
import tempfile
import unittest
from unittest import mock

from build.rbe import rbe_profile


class RbeProfileTest(unittest.TestCase):
    """Tests targeting the RbeProfile dataclass properties, serialization, and loader."""

    def test_rbe_profile_instantiation(self) -> None:
        profile = rbe_profile.RbeProfile(
            rbe_instance="projects/fake-project/instances/fake-instance",
            remote_exec_root=pathlib.PurePosixPath("/fake/root"),
            container_image="docker://gcr.io/fake/image",
            worker_pools={
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            profile_name="fake-profile",
            os_family="fake-os",
            auth_type="fake-auth",
        )
        self.assertEqual(
            profile.rbe_instance,
            "projects/fake-project/instances/fake-instance",
        )
        self.assertIsInstance(profile.remote_exec_root, pathlib.PurePosixPath)
        self.assertEqual(
            profile.remote_exec_root, pathlib.PurePosixPath("/fake/root")
        )
        self.assertEqual(profile.container_image, "docker://gcr.io/fake/image")
        self.assertEqual(
            profile.worker_pools,
            {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
        )
        self.assertEqual(profile.profile_name, "fake-profile")
        self.assertEqual(profile.os_family, "fake-os")
        self.assertEqual(profile.auth_type, "fake-auth")
        self.assertEqual(profile.rbe_service, rbe_profile.DEFAULT_RBE_SERVICE)
        self.assertEqual(profile.rbe_endpoint.port, 443)
        self.assertEqual(
            profile.rbe_endpoint.host_port,
            "remotebuildexecution.googleapis.com:443",
        )
        self.assertFalse(profile.rbe_endpoint.no_security)
        self.assertEqual(profile.quota_project, "fake-project")
        self.assertFalse(profile.uses_google_auth)
        self.assertFalse(profile.auth_disabled)
        self.assertTrue(rbe_profile.fake(auth_type="google").uses_google_auth)
        self.assertFalse(rbe_profile.fake(auth_type="google").auth_disabled)
        self.assertTrue(rbe_profile.fake(auth_type="none").auth_disabled)
        self.assertFalse(rbe_profile.fake(auth_type="none").uses_google_auth)

    def test_rbe_profile_from_dict_success(self) -> None:
        data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/default",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            "profile_name": "default",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        profile = rbe_profile.RbeProfile.from_dict(data)
        self.assertEqual(
            profile.rbe_instance, "projects/fake-project/instances/default"
        )
        self.assertIsInstance(profile.remote_exec_root, pathlib.PurePosixPath)
        self.assertEqual(
            profile.remote_exec_root, pathlib.PurePosixPath("/fake/root")
        )
        self.assertEqual(profile.container_image, "docker://gcr.io/fake/image")
        self.assertEqual(
            profile.worker_pools,
            {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
        )
        self.assertEqual(profile.profile_name, "default")
        self.assertEqual(profile.os_family, "fake-os")
        self.assertEqual(profile.auth_type, "fake-auth")

    def test_rbe_profile_from_dict_missing_fields_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            # "worker_pools" is missing
            "profile_name": "fake-profile",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("worker_pools", str(ctx.exception))

    def test_rbe_profile_from_dict_missing_profile_name_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            # "profile_name" is missing
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("profile_name", str(ctx.exception))

    def test_rbe_profile_from_dict_missing_container_image_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            # "container_image" is missing
            "worker_pools": {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            "profile_name": "fake-profile",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("container_image", str(ctx.exception))

    def test_rbe_profile_from_dict_missing_os_family_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            "profile_name": "fake-profile",
            # "os_family" is missing
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("os_family", str(ctx.exception))

    def test_rbe_profile_worker_pools_missing_default_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {"large": "Pool=fake-large-pool"},
            "profile_name": "fake-profile",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("missing required pool entries", str(ctx.exception))
        self.assertIn("'default'", str(ctx.exception))

    def test_rbe_profile_worker_pools_missing_large_raises(self) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {"default": "Pool=fake-default-pool"},
            "profile_name": "fake-profile",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn("missing required pool entries", str(ctx.exception))
        self.assertIn("'large'", str(ctx.exception))

    def test_rbe_profile_worker_pools_invalid_platform_variable_raises(
        self,
    ) -> None:
        invalid_data: rbe_profile.JSONObject = {
            "rbe_instance": "projects/fake-project/instances/fake-instance",
            "remote_exec_root": "/fake/root",
            "container_image": "docker://gcr.io/fake/image",
            "worker_pools": {
                "default": "no_equals_sign",
                "large": "Pool=fake-large-pool",
            },
            "profile_name": "fake-profile",
            "os_family": "fake-os",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_dict(invalid_data)
        self.assertIn(
            "must be a 'key=value' platform property string", str(ctx.exception)
        )

    def test_rbe_profile_env_round_trip(self) -> None:
        profile = rbe_profile.RbeProfile(
            rbe_instance="projects/test-project/instances/default",
            remote_exec_root=pathlib.PurePosixPath("/test/exec/root"),
            container_image="docker://gcr.io/fake/image",
            worker_pools={
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
            profile_name="default",
            os_family="fake-os",
            auth_type="fake-auth",
            rbe_service="grpc://localhost:50051",
        )
        env_dict = profile.to_env_dict()
        self.assertDictEqual(
            env_dict,
            {
                rbe_profile._ENV_RBE_INSTANCE: "projects/test-project/instances/default",
                rbe_profile._ENV_RBE_SERVICE_URI: "grpc://localhost:50051",
                rbe_profile._ENV_RECLIENT_SERVICE: "localhost:50051",
                rbe_profile._ENV_RECLIENT_SERVICE_NO_SECURITY: "true",
                rbe_profile._ENV_EXEC_ROOT: "/test/exec/root",
                rbe_profile._ENV_CONTAINER_IMAGE: "docker://gcr.io/fake/image",
                rbe_profile._ENV_OS_FAMILY: "fake-os",
                rbe_profile._ENV_WORKER_POOLS: '{"default": "Pool=fake-default-pool", "large": "Pool=fake-large-pool"}',
                rbe_profile._ENV_AUTH_TYPE: "fake-auth",
                rbe_profile._ENV_INTERNAL_PROFILE_NAME: "default",
                rbe_profile._ENV_RBE_PLATFORM: "container-image=docker://gcr.io/fake/image,Pool=fake-default-pool",
            },
        )

        # Test direct from_env_dict deserialization
        reconstructed = rbe_profile.RbeProfile.from_env_dict(env_dict)
        self.assertEqual(reconstructed, profile)

        # Fast path: load reconstructs this exact profile directly from env without disk I/O
        loaded = rbe_profile.load(pathlib.Path("/nonexistent"), env_dict)
        self.assertEqual(loaded, profile)

        tls_profile = rbe_profile.fake(
            rbe_service="grpcs://my-rbe.example.com:8980",
            tls_ca_cert="build/rbe/certs/ca.pem",
        )
        tls_env = tls_profile.to_env_dict()
        self.assertEqual(
            tls_env[rbe_profile._ENV_RECLIENT_SERVICE],
            "my-rbe.example.com:8980",
        )
        self.assertEqual(
            tls_env[rbe_profile._ENV_RECLIENT_SERVICE_NO_SECURITY], "false"
        )
        self.assertEqual(
            tls_env[rbe_profile._ENV_TLS_CA_CERT], "build/rbe/certs/ca.pem"
        )
        self.assertNotIn(rbe_profile._ENV_RECLIENT_TLS_CA_CERT, tls_env)
        tls_env_resolved = tls_profile.to_env_dict(
            fuchsia_dir=pathlib.Path("/fake/fuchsia")
        )
        self.assertEqual(
            tls_env_resolved[rbe_profile._ENV_RECLIENT_TLS_CA_CERT],
            "/fake/fuchsia/build/rbe/certs/ca.pem",
        )
        self.assertEqual(
            rbe_profile.RbeProfile.from_env_dict(tls_env), tls_profile
        )

    def test_from_env_dict_missing_rbe_instance_raises(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.RbeProfile.from_env_dict({})
        self.assertIn("RBE_instance", str(ctx.exception))

    @mock.patch.object(rbe_profile._MANAGER, "load")
    def test_load_with_malformed_worker_pools_json(
        self, mock_load: mock.Mock
    ) -> None:
        env_dict = {
            rbe_profile._ENV_RBE_INSTANCE: "projects/env-project/instances/env-rbe",
            rbe_profile._ENV_EXEC_ROOT: "/env/exec/root",
            rbe_profile._ENV_CONTAINER_IMAGE: "docker://gcr.io/fake/image",
            rbe_profile._ENV_OS_FAMILY: "fake-os",
            rbe_profile._ENV_WORKER_POOLS: "{malformed_json",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.load(pathlib.Path("/fake"), env_dict)
        self.assertIn(
            "Failed to decode worker pools JSON from environment",
            str(ctx.exception),
        )
        mock_load.assert_not_called()

    def test_load_with_relative_exec_root_raises(self) -> None:
        env_dict = {
            rbe_profile._ENV_RBE_INSTANCE: "projects/env-project/instances/env-rbe",
            rbe_profile._ENV_EXEC_ROOT: "relative/path",
        }
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.load(pathlib.Path("/fake"), env_dict)
        self.assertIn("must be an absolute path", str(ctx.exception))

    @mock.patch.object(rbe_profile._MANAGER, "load")
    def test_load_delegates_to_manager(self, mock_load: mock.Mock) -> None:
        expected = rbe_profile.fake()
        mock_load.return_value = expected
        loaded = rbe_profile.load(pathlib.Path("/fake"), {})
        self.assertEqual(loaded, expected)
        mock_load.assert_called_once_with(pathlib.Path("/fake"), {}, name=None)

    @mock.patch.object(
        rbe_profile._MANAGER, "load_if_present", autospec=True, spec_set=True
    )
    @mock.patch.object(
        rbe_profile._MANAGER, "load", autospec=True, spec_set=True
    )
    def test_load_standalone_rbe_instance_delegates_to_manager(
        self, mock_load: mock.Mock, mock_load_if_present: mock.Mock
    ) -> None:
        expected = rbe_profile.fake()
        mock_load.return_value = expected
        mock_load_if_present.return_value = expected
        standalone_env = {
            rbe_profile._ENV_RBE_INSTANCE: "projects/override/instances/custom",
        }
        self.assertEqual(
            rbe_profile.load(pathlib.Path("/fake"), standalone_env), expected
        )
        self.assertEqual(
            rbe_profile.load_if_present(pathlib.Path("/fake"), standalone_env),
            expected,
        )
        mock_load.assert_called_once_with(
            pathlib.Path("/fake"), standalone_env, name=None
        )
        mock_load_if_present.assert_called_once_with(
            pathlib.Path("/fake"), standalone_env
        )

    def test_fake(self) -> None:
        # Default fake
        p = rbe_profile.fake()
        self.assertEqual(
            p.rbe_instance, "projects/fake-project/instances/fake-instance"
        )
        self.assertIsInstance(p.remote_exec_root, pathlib.PurePosixPath)
        self.assertEqual(
            p.remote_exec_root, pathlib.PurePosixPath("/fake/root")
        )
        self.assertEqual(p.container_image, "docker://gcr.io/fake/image")
        self.assertEqual(
            p.worker_pools,
            {
                "default": "Pool=fake-default-pool",
                "large": "Pool=fake-large-pool",
            },
        )
        self.assertEqual(p.profile_name, "fake-profile")
        self.assertEqual(p.os_family, "fake-os")
        self.assertEqual(p.auth_type, "fake-auth")

        # Overrides
        p_custom = rbe_profile.fake(
            rbe_instance="projects/custom-project/instances/custom-inst",
            auth_type="google",
        )
        self.assertEqual(
            p_custom.rbe_instance,
            "projects/custom-project/instances/custom-inst",
        )
        self.assertEqual(p_custom.auth_type, "google")

        # Unknown override raises ValueError
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.fake(nonexistent_key=True)
        self.assertIn("nonexistent_key", str(ctx.exception))

    def test_rbe_instance_validation_depends_on_auth_type(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.fake(rbe_instance="main", auth_type="google")
        self.assertIn("projects/", str(ctx.exception))

        for non_gcp_instance in ("", "main", "default"):
            with self.subTest(instance=non_gcp_instance):
                profile = rbe_profile.fake(
                    rbe_instance=non_gcp_instance,
                    auth_type="none",
                )
                self.assertEqual(profile.rbe_instance, non_gcp_instance)
                self.assertEqual(profile.quota_project, "")
                reconstructed = rbe_profile.load(
                    pathlib.Path("/nonexistent"), profile.to_env_dict()
                )
                self.assertEqual(reconstructed, profile)

    def test_validate_remote_exec_root(self) -> None:
        for raw_root, expected_norm in (
            ("/", pathlib.PurePosixPath("/")),
            ("/b/f/w", pathlib.PurePosixPath("/b/f/w")),
            ("/b/./f/w/", pathlib.PurePosixPath("/b/f/w")),
            ("///b///f///w///", pathlib.PurePosixPath("/b/f/w")),
            ("/tmp/buildbox-*", pathlib.PurePosixPath("/tmp/buildbox-*")),
            ("/*/*/*", pathlib.PurePosixPath("/*/*/*")),
        ):
            with self.subTest(valid_root=raw_root):
                validated = rbe_profile._validate_remote_exec_root(
                    pathlib.PurePosixPath(raw_root)
                )
                self.assertIsInstance(validated, pathlib.PurePosixPath)
                self.assertEqual(validated, expected_norm)
                prof = rbe_profile.fake(remote_exec_root=raw_root)
                self.assertEqual(prof.remote_exec_root, expected_norm)

        for invalid_root, expected_msg in (
            ("relative/root", "must be an absolute path"),
            ("//double/slash", "must be an absolute path"),
            ("/b/../w", "must not contain '..'"),
            ("/tmp/**", "does not support recursive '**'"),
            ("/tmp/**/work", "does not support recursive '**'"),
            ("/tmp/buildbox-**", "does not support recursive '**'"),
        ):
            with self.subTest(invalid_root=invalid_root):
                with self.assertRaises(ValueError) as ctx:
                    rbe_profile._validate_remote_exec_root(
                        pathlib.PurePosixPath(invalid_root)
                    )
                self.assertIn(expected_msg, str(ctx.exception))
                with self.assertRaises(ValueError):
                    rbe_profile.fake(remote_exec_root=invalid_root)

    def test_has_glob_magic_and_remote_exec_root_has_wildcards(self) -> None:
        self.assertFalse(rbe_profile._has_glob_magic("plain-dir_1.0"))
        self.assertTrue(rbe_profile._has_glob_magic("buildbox-*"))
        self.assertTrue(rbe_profile._has_glob_magic("worker-?"))
        self.assertTrue(rbe_profile._has_glob_magic("worker-[0-9]"))

        self.assertFalse(
            rbe_profile.fake(
                remote_exec_root="/"
            ).remote_exec_root_has_wildcards
        )
        self.assertFalse(
            rbe_profile.fake(
                remote_exec_root="/b/f/w"
            ).remote_exec_root_has_wildcards
        )
        self.assertTrue(
            rbe_profile.fake(
                remote_exec_root="/tmp/buildbox-*"
            ).remote_exec_root_has_wildcards
        )
        self.assertTrue(
            rbe_profile.fake(
                remote_exec_root="/worker-[0-9]/sandbox"
            ).remote_exec_root_has_wildcards
        )

    def test_matches_remote_exec_root(self) -> None:
        root_slash = rbe_profile.fake(remote_exec_root="/")
        self.assertTrue(root_slash.matches_remote_exec_root("/"))
        self.assertTrue(
            root_slash.matches_remote_exec_root(pathlib.PurePosixPath("/"))
        )
        self.assertFalse(root_slash.matches_remote_exec_root("/b"))
        self.assertFalse(root_slash.matches_remote_exec_root("rel"))
        self.assertFalse(root_slash.matches_remote_exec_root("//double"))

        fixed = rbe_profile.fake(remote_exec_root="/b/f/w")
        self.assertTrue(fixed.matches_remote_exec_root(pathlib.Path("/b/f/w")))
        self.assertTrue(fixed.matches_remote_exec_root("/b/f/../f/w"))
        self.assertFalse(fixed.matches_remote_exec_root("/b/f"))
        self.assertFalse(fixed.matches_remote_exec_root("/b/f/w/sub"))
        self.assertFalse(fixed.matches_remote_exec_root("/b/f/../../etc"))

        wildcard = rbe_profile.fake(remote_exec_root="/tmp/buildbox-*")
        self.assertTrue(
            wildcard.matches_remote_exec_root("/tmp/buildbox-12345")
        )
        self.assertTrue(
            wildcard.matches_remote_exec_root("/tmp/other/../buildbox-12345")
        )
        self.assertFalse(
            wildcard.matches_remote_exec_root("/tmp/buildbox-12345/sub")
        )
        self.assertFalse(wildcard.matches_remote_exec_root("/tmp/other"))
        self.assertFalse(
            wildcard.matches_remote_exec_root("/tmp/BUILDBOX-12345")
        )

    def test_strip_remote_exec_root(self) -> None:
        root_slash = rbe_profile.fake(remote_exec_root="/")
        self.assertIsNone(root_slash.strip_remote_exec_root("/"))
        self.assertEqual(
            root_slash.strip_remote_exec_root(
                pathlib.Path("/tools/fidl/fidlgen_rust_next/askama.toml")
            ),
            pathlib.PurePosixPath("tools/fidl/fidlgen_rust_next/askama.toml"),
        )

        fixed = rbe_profile.fake(remote_exec_root="/b/f/w")
        self.assertIsNone(fixed.strip_remote_exec_root("/b/f/w"))
        self.assertIsNone(fixed.strip_remote_exec_root("relative/foo.h"))
        self.assertIsNone(fixed.strip_remote_exec_root("//double/slash/foo.h"))
        self.assertEqual(
            fixed.strip_remote_exec_root("/b/f/w/src/foo.h"),
            pathlib.PurePosixPath("src/foo.h"),
        )

        wildcard = rbe_profile.fake(remote_exec_root="/tmp/buildbox-*")
        self.assertIsNone(wildcard.strip_remote_exec_root("/tmp/buildbox-abc"))
        self.assertEqual(
            wildcard.strip_remote_exec_root(
                "/tmp/buildbox-abc/out/default/gen/foo.h"
            ),
            pathlib.PurePosixPath("out/default/gen/foo.h"),
        )
        # In-sandbox '..' segments collapse within the sandbox.
        self.assertEqual(
            wildcard.strip_remote_exec_root(
                "/tmp/buildbox-abc/set_by_reclient/a/../../tools/foo.rs"
            ),
            pathlib.PurePosixPath("tools/foo.rs"),
        )
        # '..' segments that escape out of the sandbox are rejected.
        self.assertIsNone(
            wildcard.strip_remote_exec_root(
                "/tmp/buildbox-abc/../../usr/include/stdio.h"
            )
        )

    def test_format_remote_exec_root_mismatch(self) -> None:
        profile = rbe_profile.fake(
            remote_exec_root="/tmp/buildbox-*",
            profile_name="buildgrid",
        )
        msg = profile.format_remote_exec_root_mismatch("/b/f/w")
        self.assertIn("/b/f/w", msg)
        self.assertIn("/tmp/buildbox-*", msg)
        self.assertIn("buildgrid", msg)
        self.assertIn("recursive '**' wildcards are not supported", msg)

    def test_serialized_env_vars_and_profile_override_helpers(self) -> None:
        full_profile = rbe_profile.fake(
            cas_service="grpcs://cas.example.com:443",
            tls_ca_cert="certs/ca.pem",
            tls_server_name="rbe.example.com",
            compression_threshold=0,
        )
        ambient_env = full_profile.to_env_dict() | {"KEEP": "1"}
        self.assertTrue(
            set(full_profile.to_env_dict().keys()).issubset(
                rbe_profile._SERIALIZED_ENV_VARS
            )
        )
        self.assertEqual(rbe_profile.strip_env(ambient_env), {"KEEP": "1"})
        overridden = rbe_profile.apply_profile_override(ambient_env, "custom")
        self.assertEqual(
            overridden,
            {"KEEP": "1", rbe_profile.ENV_PROFILE_NAME: "custom"},
        )

        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir = pathlib.Path(td)
            profiles_dir = fuchsia_dir / rbe_profile._PROFILES_DIR
            profiles_dir.mkdir(parents=True)
            (profiles_dir / "custom.json").write_text("{}", encoding="utf-8")
            self.assertTrue(rbe_profile.has_profile(fuchsia_dir, "custom"))
            self.assertFalse(rbe_profile.has_profile(fuchsia_dir, "missing"))
            self.assertFalse(rbe_profile.has_profile(fuchsia_dir, "../custom"))
            self.assertIsNone(rbe_profile.load_if_present(fuchsia_dir, {}))
            with self.assertRaises(ValueError):
                rbe_profile.load_if_present(
                    fuchsia_dir, {rbe_profile.ENV_PROFILE_NAME: "missing"}
                )
            self.assertEqual(
                rbe_profile.load_if_present(fuchsia_dir, ambient_env),
                full_profile,
            )
            with self.assertRaises(AttributeError):
                setattr(rbe_profile.fake(), "rbe_instance", "mutated")

    def test_rbe_service_parsing_and_validation(self) -> None:
        for (
            raw_uri,
            expected_uri,
            expected_host,
            expected_reclient,
            expected_no_sec,
        ) in (
            (
                "grpcs://remotebuildexecution.googleapis.com:443",
                "grpcs://remotebuildexecution.googleapis.com:443",
                "remotebuildexecution.googleapis.com",
                "remotebuildexecution.googleapis.com:443",
                False,
            ),
            (
                "grpcs://remotebuildexecution.googleapis.com",
                "grpcs://remotebuildexecution.googleapis.com",
                "remotebuildexecution.googleapis.com",
                "remotebuildexecution.googleapis.com:443",
                False,
            ),
            (
                "GRPCS://My-RBE.Example.com:8980/",
                "grpcs://my-rbe.example.com:8980",
                "my-rbe.example.com",
                "my-rbe.example.com:8980",
                False,
            ),
            (
                "grpc://localhost:50051",
                "grpc://localhost:50051",
                "localhost",
                "localhost:50051",
                True,
            ),
            (
                "grpc://buildgrid.local",
                "grpc://buildgrid.local",
                "buildgrid.local",
                "buildgrid.local:80",
                True,
            ),
            (
                "grpc://[::1]:50051",
                "grpc://[::1]:50051",
                "::1",
                "[::1]:50051",
                True,
            ),
        ):
            with self.subTest(valid_service=raw_uri):
                prof = rbe_profile.fake(rbe_service=raw_uri)
                self.assertEqual(prof.rbe_service, expected_uri)
                self.assertEqual(prof.rbe_endpoint.uri, expected_uri)
                self.assertEqual(prof.rbe_endpoint.host, expected_host)
                self.assertEqual(prof.rbe_endpoint.host_port, expected_reclient)
                self.assertEqual(prof.rbe_endpoint.no_security, expected_no_sec)
                self.assertEqual(prof.rbe_endpoint.use_tls, not expected_no_sec)

        replaced = dataclasses.replace(
            rbe_profile.fake(rbe_service="grpcs://old.example.com:443"),
            rbe_service="grpc://new.example.com:50051",
        )
        self.assertEqual(
            replaced.rbe_endpoint.host_port, "new.example.com:50051"
        )
        self.assertTrue(replaced.rbe_endpoint.no_security)

        for invalid_uri, expected_msg in (
            ("", "non-empty URI"),
            ("grpcs://host :443", "without whitespace"),
            ("remotebuildexecution.googleapis.com:443", "scheme"),
            ("https://remotebuildexecution.googleapis.com:443", "scheme"),
            ("grpcs://", "hostname"),
            ("grpc://:50051", "hostname"),
            ("grpc://localhost:0", "port 0"),
            ("grpc://localhost:99999", "Invalid port"),
            ("grpc://localhost:abc", "Invalid port"),
            ("grpcs://host:443/v2", "path"),
            ("grpcs://user@host:443", "credentials"),
            ("grpcs://@host:443", "credentials"),
            ("grpcs://host:443?tls=1", "query"),
        ):
            with self.subTest(invalid_service=invalid_uri):
                with self.assertRaises(ValueError) as ctx:
                    rbe_profile.fake(rbe_service=invalid_uri)
                self.assertIn(expected_msg, str(ctx.exception))

        with self.assertRaises(ValueError) as ctx:
            rbe_profile.fake(
                rbe_service="grpc://localhost:50051", auth_type="google"
            )
        self.assertIn("Plaintext 'grpc://'", str(ctx.exception))

    def test_tls_ca_cert_resolution_and_validation(self) -> None:
        fuchsia_dir = pathlib.Path("/fake/fuchsia")
        self.assertIsNone(rbe_profile.fake().resolve_tls_ca_cert(fuchsia_dir))
        self.assertIsNone(
            rbe_profile.fake(tls_ca_cert="").resolve_tls_ca_cert(fuchsia_dir)
        )

        abs_prof = rbe_profile.fake(tls_ca_cert="/etc/ssl/certs/ca.pem")
        self.assertEqual(
            abs_prof.resolve_tls_ca_cert(fuchsia_dir),
            pathlib.Path("/etc/ssl/certs/ca.pem"),
        )

        rel_prof = rbe_profile.fake(tls_ca_cert="build/rbe/certs/ca.pem")
        self.assertEqual(
            rel_prof.resolve_tls_ca_cert(fuchsia_dir),
            pathlib.Path("/fake/fuchsia/build/rbe/certs/ca.pem"),
        )
        # Even when fuchsia_dir itself is relative, the resolved certificate
        # path must be absolute so Bazel and reclient remain cwd-independent.
        rel_fuchsia_resolved = rel_prof.resolve_tls_ca_cert(
            pathlib.Path("rel/fuchsia")
        )
        assert rel_fuchsia_resolved is not None
        self.assertTrue(rel_fuchsia_resolved.is_absolute())
        self.assertEqual(
            rel_fuchsia_resolved,
            pathlib.Path("rel/fuchsia").absolute() / "build/rbe/certs/ca.pem",
        )

        with mock.patch.dict("os.environ", {"HOME": "/home/tester"}):
            tilde_prof = rbe_profile.fake(tls_ca_cert="~/certs/ca.pem")
            self.assertEqual(
                tilde_prof.resolve_tls_ca_cert(fuchsia_dir),
                pathlib.Path("/home/tester/certs/ca.pem"),
            )

        with mock.patch.object(
            pathlib.Path,
            "expanduser",
            autospec=True,
            side_effect=RuntimeError("no home directory"),
        ):
            with self.assertRaises(ValueError) as ctx:
                rbe_profile.fake(
                    tls_ca_cert="~/certs/ca.pem"
                ).resolve_tls_ca_cert(fuchsia_dir)
            self.assertIn(
                "Failed to expand TLS CA cert path", str(ctx.exception)
            )

        with self.assertRaises(ValueError) as ctx:
            rbe_profile.fake(
                rbe_service="grpc://localhost:50051",
                tls_ca_cert="/etc/ssl/certs/ca.pem",
            )
        self.assertIn("plaintext 'grpc://'", str(ctx.exception))

        for bad_cert in ("   ", "/etc/ssl/ca.pem\ninjected"):
            with self.subTest(bad_cert=bad_cert):
                with self.assertRaises(ValueError):
                    rbe_profile.fake(tls_ca_cert=bad_cert)

    def test_cas_service_tls_server_name_and_compression_threshold(
        self,
    ) -> None:
        default_prof = rbe_profile.fake()
        self.assertIsNone(default_prof.cas_service)
        self.assertIsNone(default_prof.cas_endpoint)
        self.assertEqual(
            default_prof.effective_cas_endpoint.uri,
            rbe_profile.DEFAULT_RBE_SERVICE,
        )
        self.assertEqual(
            default_prof.effective_cas_endpoint.host,
            "remotebuildexecution.googleapis.com",
        )
        self.assertEqual(default_prof.effective_cas_endpoint.port, 443)
        self.assertIsNone(default_prof.tls_server_name)
        self.assertEqual(
            default_prof.rbe_endpoint.effective_tls_server_name,
            "remotebuildexecution.googleapis.com",
        )
        self.assertIsNone(default_prof.compression_threshold)
        default_env = default_prof.to_env_dict()
        self.assertNotIn(rbe_profile._ENV_CAS_SERVICE_URI, default_env)
        self.assertNotIn(rbe_profile._ENV_RECLIENT_CAS_SERVICE, default_env)
        self.assertNotIn(rbe_profile._ENV_TLS_SERVER_NAME, default_env)
        self.assertNotIn(rbe_profile._ENV_RECLIENT_TLS_SERVER_NAME, default_env)
        self.assertNotIn(
            rbe_profile._ENV_RECLIENT_COMPRESSION_THRESHOLD, default_env
        )

        # Full round-trip with split cas_service, explicit SNI, and compression=-1.
        custom = rbe_profile.RbeProfile.from_dict(
            {
                "rbe_instance": "main",
                "remote_exec_root": "/b/f/w",
                "container_image": "docker://gcr.io/fake/image",
                "worker_pools": {
                    "default": "Pool=default",
                    "large": "Pool=large",
                },
                "profile_name": "custom",
                "os_family": "Linux",
                "auth_type": "none",
                "rbe_service": "grpcs://127.0.0.1:8980",
                "cas_service": "GRPCS://CAS.Example.com:8981/",
                "tls_server_name": "rbe.internal.example.com",
                "compression_threshold": -1,
            }
        )
        self.assertEqual(custom.cas_service, "grpcs://cas.example.com:8981")
        self.assertIsNotNone(custom.cas_endpoint)
        assert custom.cas_endpoint is not None
        self.assertEqual(
            custom.effective_cas_endpoint.uri, "grpcs://cas.example.com:8981"
        )
        self.assertEqual(custom.effective_cas_endpoint.host, "cas.example.com")
        self.assertEqual(custom.effective_cas_endpoint.port, 8981)
        self.assertEqual(custom.cas_endpoint.host_port, "cas.example.com:8981")
        self.assertEqual(
            custom.rbe_endpoint.effective_tls_server_name,
            "rbe.internal.example.com",
        )
        self.assertEqual(
            custom.effective_cas_endpoint.effective_tls_server_name,
            "rbe.internal.example.com",
        )
        self.assertEqual(custom.compression_threshold, -1)

        custom_env = custom.to_env_dict()
        self.assertEqual(
            custom_env[rbe_profile._ENV_CAS_SERVICE_URI],
            "grpcs://cas.example.com:8981",
        )
        self.assertEqual(
            custom_env[rbe_profile._ENV_RECLIENT_CAS_SERVICE],
            "cas.example.com:8981",
        )
        self.assertEqual(
            custom_env[rbe_profile._ENV_TLS_SERVER_NAME],
            "rbe.internal.example.com",
        )
        self.assertEqual(
            custom_env[rbe_profile._ENV_RECLIENT_TLS_SERVER_NAME],
            "rbe.internal.example.com",
        )
        self.assertEqual(
            custom_env[rbe_profile._ENV_RECLIENT_COMPRESSION_THRESHOLD], "-1"
        )
        self.assertEqual(
            rbe_profile.RbeProfile.from_env_dict(custom_env), custom
        )

        # Scheme mismatch between rbe_service and cas_service is rejected.
        with self.assertRaises(ValueError) as ctx:
            rbe_profile.fake(
                rbe_service="grpcs://exec.example.com:443",
                cas_service="grpc://cas.example.com:8980",
                auth_type="none",
            )
        self.assertIn("same scheme", str(ctx.exception))

        # Invalid tls_server_name cases.
        with self.assertRaises(ValueError):
            rbe_profile.fake(
                rbe_service="grpc://localhost:50051",
                tls_server_name="rbe.example.com",
                auth_type="none",
            )
        with self.assertRaises(ValueError):
            rbe_profile.fake(tls_server_name="bad name")

        # Invalid compression_threshold cases (including JSON bool/float/str
        # before serialization.instance_from_dict int() coercion).
        with self.assertRaises(ValueError):
            rbe_profile.fake(compression_threshold=True)
        for bad_threshold in (False, True, 1.5, "1024"):
            with self.subTest(bad_threshold=bad_threshold):
                with self.assertRaises(ValueError) as ctx:
                    rbe_profile.RbeProfile.from_dict(
                        {
                            "rbe_instance": "main",
                            "remote_exec_root": "/b/f/w",
                            "container_image": "docker://gcr.io/fake/image",
                            "worker_pools": {
                                "default": "Pool=default",
                                "large": "Pool=large",
                            },
                            "profile_name": "custom",
                            "os_family": "Linux",
                            "auth_type": "none",
                            "compression_threshold": bad_threshold,
                        }
                    )
                self.assertIn("compression_threshold", str(ctx.exception))
        with self.assertRaises(ValueError):
            bad_env = custom_env | {
                rbe_profile._ENV_RECLIENT_COMPRESSION_THRESHOLD: "not-an-int"
            }
            rbe_profile.RbeProfile.from_env_dict(bad_env)


if __name__ == "__main__":
    unittest.main()
