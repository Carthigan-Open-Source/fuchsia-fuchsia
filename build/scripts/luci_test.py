#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build/scripts/luci.py."""

import os
import unittest
from collections.abc import Mapping, Sequence
from unittest import mock

from build.scripts import luci


class LuciTest(unittest.TestCase):
    def test_env_var_groups(self) -> None:
        self.assertSequenceEqual(
            luci.INFRA_ENV_VARS,
            (
                "BUILDBUCKET_ID",
                "BUILDBUCKET_BUILDER",
                "SWARMING_TASK_ID",
            ),
        )
        self.assertSequenceEqual(
            luci.AUTH_ENV_VARS,
            (
                "LUCI_AUTH_CREDENTIAL_HELPER",
                "LUCI_CONTEXT",
            ),
        )

    def test_accessors(self) -> None:
        self.assertIsNone(luci.buildbucket_id({}))
        self.assertIsNone(luci.buildbucket_id({"BUILDBUCKET_ID": ""}))
        self.assertEqual(
            luci.buildbucket_id({"BUILDBUCKET_ID": "12345"}), "12345"
        )

        self.assertIsNone(luci.buildbucket_builder({}))
        self.assertIsNone(luci.buildbucket_builder({"BUILDBUCKET_BUILDER": ""}))
        self.assertEqual(
            luci.buildbucket_builder({"BUILDBUCKET_BUILDER": "core.x64"}),
            "core.x64",
        )

    def test_is_buildbucket_and_infra_env(self) -> None:
        self.assertFalse(luci.is_buildbucket_env({}))
        self.assertFalse(luci.is_buildbucket_env({"SWARMING_TASK_ID": "1"}))
        self.assertFalse(luci.is_buildbucket_env({"BUILDBUCKET_ID": ""}))
        self.assertTrue(luci.is_buildbucket_env({"BUILDBUCKET_ID": "1"}))

        self.assertFalse(luci.is_infra_env({}))
        self.assertFalse(luci.is_infra_env({"BUILDBUCKET_ID": ""}))
        self.assertFalse(luci.is_infra_env({"SWARMING_TASK_ID": ""}))
        self.assertTrue(luci.is_infra_env({"BUILDBUCKET_ID": "1"}))
        self.assertTrue(luci.is_infra_env({"SWARMING_TASK_ID": "1"}))
        self.assertTrue(
            luci.is_infra_env({"BUILDBUCKET_ID": "1", "SWARMING_TASK_ID": "2"})
        )

    def test_display_info(self) -> None:
        self.assertEqual(
            luci.display_info({}), "BUILDBUCKET_ID=, SWARMING_TASK_ID="
        )
        self.assertEqual(
            luci.display_info({"BUILDBUCKET_ID": "123"}),
            "BUILDBUCKET_ID=123, SWARMING_TASK_ID=",
        )
        self.assertEqual(
            luci.display_info(
                {"BUILDBUCKET_ID": "123", "SWARMING_TASK_ID": "456"}
            ),
            "BUILDBUCKET_ID=123, SWARMING_TASK_ID=456",
        )

    @mock.patch.object(luci, "shutil", autospec=True, spec_set=True)
    def test_detect_credential_helper(
        self, mock_shutil: mock.MagicMock
    ) -> None:
        cases: Sequence[tuple[str, Mapping[str, str], str | None, str]] = (
            (
                "explicit_path_found",
                {"PATH": "/bin:/usr/bin:/usr/local/bin"},
                "/usr/bin/sso-cred-helper",
                "/bin:/usr/bin:/usr/local/bin",
            ),
            (
                "default_path_not_found",
                {},
                None,
                os.defpath,
            ),
            (
                "empty_path_uses_default",
                {"PATH": ""},
                "/usr/bin/sso-cred-helper",
                os.defpath,
            ),
            (
                "empty_luci_context_still_detects",
                {"LUCI_CONTEXT": ""},
                "/usr/bin/sso-cred-helper",
                os.defpath,
            ),
        )
        for name, env, which_result, expected_path in cases:
            with self.subTest(name):
                mock_shutil.which.reset_mock()
                mock_shutil.which.return_value = which_result

                self.assertEqual(
                    luci.detect_credential_helper(env), which_result
                )
                mock_shutil.which.assert_called_once_with(
                    "sso-cred-helper", path=expected_path
                )

    @mock.patch.object(luci, "shutil", autospec=True, spec_set=True)
    def test_detect_credential_helper_skips_when_already_configured(
        self, mock_shutil: mock.MagicMock
    ) -> None:
        cases = (
            (
                "explicit_helper",
                {"LUCI_AUTH_CREDENTIAL_HELPER": "/custom/helper"},
            ),
            (
                "empty_helper_disables_detection",
                {"LUCI_AUTH_CREDENTIAL_HELPER": ""},
            ),
            (
                "luci_context_present",
                {"LUCI_CONTEXT": "/tmp/luci_context.json"},
            ),
        )
        for name, env in cases:
            with self.subTest(name):
                mock_shutil.which.reset_mock()
                self.assertIsNone(luci.detect_credential_helper(env))
                mock_shutil.which.assert_not_called()


if __name__ == "__main__":
    unittest.main()
