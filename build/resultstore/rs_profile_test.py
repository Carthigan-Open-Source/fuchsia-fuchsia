#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for rs_profile.py."""

import tempfile
import unittest
from pathlib import Path
from unittest import mock

from build.resultstore import rs_profile


class RsProfileTest(unittest.TestCase):
    """Tests targeting the RsProfile dataclass properties, serialization, and loader."""

    def test_rs_profile_instantiation(self) -> None:
        profile = rs_profile.RsProfile(
            rs_instance="projects/fake-project/instances/fake-rs",
            cas_instance="projects/fake-project/instances/fake-cas",
            results_url="http://fake-results-url",
            profile_name="fake-profile",
            auth_type="fake-auth",
        )
        self.assertEqual(
            profile.rs_instance,
            "projects/fake-project/instances/fake-rs",
        )
        self.assertEqual(
            profile.cas_instance,
            "projects/fake-project/instances/fake-cas",
        )
        self.assertEqual(profile.results_url, "http://fake-results-url")
        self.assertEqual(profile.profile_name, "fake-profile")
        self.assertEqual(profile.auth_type, "fake-auth")

    def test_rs_project_validation(self) -> None:
        # Valid format
        p1 = rs_profile.RsProfile(
            rs_instance="projects/valid-project/instances/default",
            cas_instance="projects/valid-project/instances/default",
            results_url="http://fake",
            profile_name="valid",
            auth_type="fake-auth",
        )
        self.assertEqual(p1.rs_project, "valid-project")
        self.assertEqual(p1.quota_project, "valid-project")

        # Invalid format - missing projects prefix
        p2 = rs_profile.RsProfile(
            rs_instance="invalid-project/instances/default",
            cas_instance="invalid-project/instances/default",
            results_url="http://fake",
            profile_name="valid",
            auth_type="fake-auth",
        )
        self.assertEqual(p2.rs_project, "")

        # Invalid format - empty string
        p3 = rs_profile.RsProfile(
            rs_instance="",
            cas_instance="",
            results_url="http://fake",
            profile_name="valid",
            auth_type="fake-auth",
        )
        self.assertEqual(p3.rs_project, "")

    def test_rs_profile_from_dict_success(self) -> None:
        data: rs_profile.JSONObject = {
            "rs_instance": "projects/fake-project/instances/default",
            "cas_instance": "projects/fake-project/instances/default-cas",
            "results_url": "http://fake-results-url/",  # trailing slash should be normalized
            "profile_name": "default",
            "auth_type": "fake-auth",
        }
        profile = rs_profile.RsProfile.from_dict(data)
        self.assertEqual(
            profile.rs_instance, "projects/fake-project/instances/default"
        )
        self.assertEqual(
            profile.cas_instance,
            "projects/fake-project/instances/default-cas",
        )
        self.assertEqual(profile.results_url, "http://fake-results-url")
        self.assertEqual(profile.profile_name, "default")
        self.assertEqual(profile.auth_type, "fake-auth")

    def test_rs_profile_from_dict_missing_fields_raises(self) -> None:
        invalid_data: rs_profile.JSONObject = {
            "rs_instance": "projects/fake-project/instances/fake-instance",
            "cas_instance": "projects/fake-project/instances/fake-cas",
            # "results_url" is missing
            "profile_name": "fake-profile",
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rs_profile.RsProfile.from_dict(invalid_data)
        self.assertIn("results_url", str(ctx.exception))

    def test_rs_profile_from_dict_missing_profile_name_raises(self) -> None:
        invalid_data: rs_profile.JSONObject = {
            "rs_instance": "projects/fake-project/instances/fake-instance",
            "cas_instance": "projects/fake-project/instances/fake-cas",
            "results_url": "http://fake",
            # "profile_name" is missing
            "auth_type": "fake-auth",
        }
        with self.assertRaises(ValueError) as ctx:
            rs_profile.RsProfile.from_dict(invalid_data)
        self.assertIn("profile_name", str(ctx.exception))

    def test_rs_profile_env_round_trip(self) -> None:
        profile = rs_profile.RsProfile(
            rs_instance="projects/test-rs/instances/default",
            cas_instance="projects/test-cas/instances/default",
            results_url="http://fake-results-url/",
            profile_name="default",
            auth_type="fake-auth",
        )
        env_dict = profile.to_env_dict()
        self.assertDictEqual(
            env_dict,
            {
                rs_profile._ENV_RS_INSTANCE: "projects/test-rs/instances/default",
                rs_profile._ENV_CAS_INSTANCE: "projects/test-cas/instances/default",
                rs_profile._ENV_RESULTS_URL: "http://fake-results-url",
                rs_profile._ENV_AUTH_TYPE: "fake-auth",
                rs_profile._ENV_INTERNAL_PROFILE_NAME: "default",
            },
        )
        self.assertNotIn(rs_profile.ENV_PROFILE_NAME, env_dict)

        # Test direct from_env_dict deserialization
        reconstructed = rs_profile.RsProfile.from_env_dict(env_dict)
        self.assertEqual(reconstructed, profile)

        # Fast path: load reconstructs this exact profile directly from env without disk I/O
        loaded = rs_profile.load(Path("/nonexistent"), env_dict)
        self.assertEqual(loaded, profile)

    def test_from_env_dict_missing_rs_instance_raises(self) -> None:
        with self.assertRaises(ValueError) as ctx:
            rs_profile.RsProfile.from_env_dict({})
        self.assertIn("RS_rs_instance", str(ctx.exception))

    def test_load_with_missing_cas_or_url_raises(self) -> None:
        env_dict = {
            rs_profile._ENV_RS_INSTANCE: "projects/env-project/instances/env-rs",
            rs_profile._ENV_INTERNAL_PROFILE_NAME: "default",
        }
        with self.assertRaises(ValueError) as ctx:
            rs_profile.load(Path("/fake"), env_dict)
        self.assertIn("RS_cas_instance", str(ctx.exception))

    @mock.patch.object(rs_profile._MANAGER, "load")
    def test_load_delegates_to_manager(self, mock_load: mock.Mock) -> None:
        expected = rs_profile.fake()
        mock_load.return_value = expected
        loaded = rs_profile.load(Path("/fake"), {})
        self.assertEqual(loaded, expected)
        mock_load.assert_called_once_with(Path("/fake"), {}, name=None)

    @mock.patch.object(
        rs_profile._MANAGER, "load_if_present", autospec=True, spec_set=True
    )
    @mock.patch.object(
        rs_profile._MANAGER, "load", autospec=True, spec_set=True
    )
    def test_load_standalone_rs_instance_delegates_to_manager(
        self, mock_load: mock.Mock, mock_load_if_present: mock.Mock
    ) -> None:
        expected = rs_profile.fake()
        mock_load.return_value = expected
        mock_load_if_present.return_value = expected
        standalone_env = {
            rs_profile._ENV_RS_INSTANCE: "projects/override/instances/custom",
        }
        self.assertEqual(
            rs_profile.load(Path("/fake"), standalone_env), expected
        )
        self.assertEqual(
            rs_profile.load_if_present(Path("/fake"), standalone_env),
            expected,
        )
        mock_load.assert_called_once_with(
            Path("/fake"), standalone_env, name=None
        )
        mock_load_if_present.assert_called_once_with(
            Path("/fake"), standalone_env
        )

    def test_load_with_rs_triple_deserializes_from_env(self) -> None:
        loaded = rs_profile.load(
            Path("/nonexistent"),
            {
                rs_profile._ENV_RS_INSTANCE: "projects/env-proj/instances/rs",
                rs_profile._ENV_CAS_INSTANCE: "projects/env-proj/instances/cas",
                rs_profile._ENV_RESULTS_URL: "http://env-results/",
            },
        )
        self.assertEqual(loaded.rs_instance, "projects/env-proj/instances/rs")
        self.assertEqual(loaded.cas_instance, "projects/env-proj/instances/cas")
        self.assertEqual(loaded.results_url, "http://env-results")

    def test_fake(self) -> None:
        # Default fake
        p = rs_profile.fake()
        self.assertEqual(
            p.rs_instance, "projects/fake-project/instances/fake-rs"
        )
        self.assertEqual(
            p.cas_instance, "projects/fake-project/instances/fake-cas"
        )
        self.assertEqual(p.results_url, "http://fake-results-url")
        self.assertEqual(p.profile_name, "fake-profile")
        self.assertEqual(p.auth_type, "fake-auth")

        # Overrides
        p_custom = rs_profile.fake(
            rs_instance="custom-rs",
            auth_type="google",
        )
        self.assertEqual(p_custom.rs_instance, "custom-rs")
        self.assertEqual(p_custom.auth_type, "google")

        # Unknown override raises ValueError
        with self.assertRaises(ValueError) as ctx:
            rs_profile.fake(nonexistent_key=True)
        self.assertIn("nonexistent_key", str(ctx.exception))

    def test_serialized_env_vars_and_profile_override_helpers(self) -> None:
        ambient_env = rs_profile.fake().to_env_dict() | {"KEEP": "1"}
        self.assertTrue(
            set(rs_profile.fake().to_env_dict().keys()).issubset(
                rs_profile._SERIALIZED_ENV_VARS
            )
        )
        self.assertEqual(rs_profile.strip_env(ambient_env), {"KEEP": "1"})
        overridden = rs_profile.apply_profile_override(ambient_env, "custom")
        self.assertEqual(
            overridden,
            {"KEEP": "1", rs_profile.ENV_PROFILE_NAME: "custom"},
        )

        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir = Path(td)
            profiles_dir = fuchsia_dir / rs_profile._PROFILES_DIR
            profiles_dir.mkdir(parents=True)
            (profiles_dir / "custom.json").write_text("{}", encoding="utf-8")
            self.assertTrue(rs_profile.has_profile(fuchsia_dir, "custom"))
            self.assertFalse(rs_profile.has_profile(fuchsia_dir, "missing"))
            self.assertFalse(rs_profile.has_profile(fuchsia_dir, "../custom"))
            self.assertIsNone(rs_profile.load_if_present(fuchsia_dir, {}))
            with self.assertRaises(ValueError):
                rs_profile.load_if_present(
                    fuchsia_dir, {rs_profile.ENV_PROFILE_NAME: "missing"}
                )
            self.assertEqual(
                rs_profile.load_if_present(fuchsia_dir, ambient_env),
                rs_profile.fake(),
            )
            with self.assertRaises(AttributeError):
                setattr(rs_profile.fake(), "rs_instance", "mutated")

    def test_is_fx_resultstore_enabled(self) -> None:
        self.assertFalse(rs_profile.is_fx_resultstore_enabled({}))
        for disabled in ("none", "NONE", "false", "0", "no"):
            self.assertFalse(
                rs_profile.is_fx_resultstore_enabled(
                    {"CONFIG_RESULTSTORE_ENABLED": disabled}
                )
            )
            self.assertFalse(
                rs_profile.is_fx_resultstore_enabled(
                    {
                        "CONFIG_RESULTSTORE_ENABLED": "all",
                        "FX_BUILD_RESULTSTORE_OVERRIDE": disabled,
                    }
                )
            )
        for enabled in ("all", "ninja", "bazel", "ALL"):
            self.assertTrue(
                rs_profile.is_fx_resultstore_enabled(
                    {"CONFIG_RESULTSTORE_ENABLED": enabled}
                )
            )
            self.assertTrue(
                rs_profile.is_fx_resultstore_enabled(
                    {
                        "CONFIG_RESULTSTORE_ENABLED": "none",
                        "FX_BUILD_RESULTSTORE_OVERRIDE": enabled,
                    }
                )
            )
        # Empty override falls back to CONFIG_RESULTSTORE_ENABLED.
        self.assertTrue(
            rs_profile.is_fx_resultstore_enabled(
                {
                    "FX_BUILD_RESULTSTORE_OVERRIDE": "",
                    "CONFIG_RESULTSTORE_ENABLED": "all",
                }
            )
        )


if __name__ == "__main__":
    unittest.main()
