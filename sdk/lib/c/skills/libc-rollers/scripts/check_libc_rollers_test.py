# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for pure CLI, checkout-free, and JSON monitor helpers in check_libc_rollers."""

import json
import os
import pathlib
import stat
import sys
import tempfile
import unittest
from unittest import mock

sys.path.insert(0, str(pathlib.Path(__file__).resolve().parent))
import check_libc_rollers  # noqa: E402


class CheckLibcRollersTest(unittest.TestCase):
    def setUp(self):
        self._orig_overrides = dict(check_libc_rollers._TOOL_OVERRIDES)
        check_libc_rollers._REMOTE_TEXT_CACHE.clear()

    def tearDown(self):
        check_libc_rollers._TOOL_OVERRIDES.clear()
        check_libc_rollers._TOOL_OVERRIDES.update(self._orig_overrides)
        check_libc_rollers._REMOTE_TEXT_CACHE.clear()

    def test_resolve_tool_bin_prefers_override_prebuilt_and_returns_none_when_missing(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            fake_bb = root / "custom-bb"
            fake_bb.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            fake_bb.chmod(fake_bb.stat().st_mode | stat.S_IXUSR)

            check_libc_rollers._TOOL_OVERRIDES["bb"] = fake_bb
            self.assertEqual(
                check_libc_rollers.resolve_tool_bin(root, "bb"),
                fake_bb.resolve(),
            )

            check_libc_rollers._TOOL_OVERRIDES["bb"] = None
            with mock.patch.dict(
                os.environ, {"BB_BIN": str(fake_bb)}, clear=False
            ):
                self.assertEqual(
                    check_libc_rollers.resolve_tool_bin(root, "bb"),
                    fake_bb.resolve(),
                )

            prebuilt_bb = root / "prebuilt" / "tools" / "buildbucket" / "bb"
            prebuilt_bb.parent.mkdir(parents=True)
            prebuilt_bb.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
            prebuilt_bb.chmod(prebuilt_bb.stat().st_mode | stat.S_IXUSR)
            with (
                mock.patch.object(pathlib.Path, "home", return_value=root),
                mock.patch.dict(
                    os.environ, {"BB_BIN": "", "PATH": ""}, clear=False
                ),
            ):
                self.assertEqual(
                    check_libc_rollers.resolve_tool_bin(root, "bb"),
                    prebuilt_bb,
                )
                self.assertIsNone(
                    check_libc_rollers.resolve_tool_bin(root, "luci-auth")
                )
                with self.assertRaises(FileNotFoundError):
                    check_libc_rollers.require_tool_bin(root, "luci-auth")

    def test_get_luci_token_falls_back_to_credential_helper_json(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            failing_luci_auth = root / "luci-auth"
            failing_luci_auth.write_text(
                "#!/bin/sh\nexit 1\n", encoding="utf-8"
            )
            failing_luci_auth.chmod(
                failing_luci_auth.stat().st_mode | stat.S_IXUSR
            )
            helper = root / "cred_helper.sh"
            helper.write_text(
                '#!/bin/sh\necho \'{"token":"tok-abc-123","expiry":1999999999}\'\n',
                encoding="utf-8",
            )
            helper.chmod(helper.stat().st_mode | stat.S_IXUSR)
            check_libc_rollers._TOOL_OVERRIDES["luci-auth"] = failing_luci_auth
            with mock.patch.dict(
                os.environ,
                {"LUCI_AUTH_CREDENTIAL_HELPER": str(helper)},
                clear=False,
            ):
                tok = check_libc_rollers.get_luci_token(root)
            self.assertEqual(tok, "tok-abc-123")

    @mock.patch.object(
        check_libc_rollers, "_fetch_remote_gob_text", autospec=True
    )
    @mock.patch.dict(os.environ, {"LUCI_PROJECT": ""}, clear=False)
    def test_checkout_free_gitiles_fallbacks(self, mock_fetch):
        fake_manual_roll = (
            "declare -r -A REPOS=(\n"
            "  [third_party/llvm-libc/src]=llvm-project/libc\n"
            "  [third_party/scudo/src]=scudo\n"
            ")\n"
        )
        mock_fetch.side_effect = (
            "[LUCI]: https://luci-milo.appspot.com/ui/p/customproj/g/global_roller/builders\n",
            fake_manual_roll,
        )
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            proj = check_libc_rollers.parse_default_luci_project(root)
            repos = check_libc_rollers.parse_manual_roll_repos(root)

        self.assertEqual(proj, "customproj")
        self.assertEqual(
            repos,
            {
                "third_party/llvm-libc/src": "llvm-project/libc",
                "third_party/scudo/src": "scudo",
            },
        )

    def test_real_failure_patterns_and_keyword_filtering(self):
        for real_target in (
            "1 test failed: boot-libc-unittests",
            "1 test failed: libc-sanitizer-tests",
            "1 test failed: core-tests-standalone",
            "1 test failed: core-tests-hpet",
            "FAILED: obj/sdk/lib/c/dlfcn/dl/libdl.a",
        ):
            self.assertRegex(
                real_target, check_libc_rollers.REAL_FAILURE_PATTERNS
            )

        for unrelated_target in (
            "1 test failed: starnix_core_tests",
            "1 test failed: fidl_tests",
            "1 test failed: build-tests",
        ):
            self.assertNotRegex(
                unrelated_target, check_libc_rollers.REAL_FAILURE_PATTERNS
            )

        kws = check_libc_rollers._extract_failure_keywords(
            [
                "test:core-integration-tests",
                "target:main_test",
                "test:pkg-resolver-integration-tests",
            ]
        )
        self.assertNotIn("core", kws)
        self.assertNotIn("main", kws)
        self.assertNotIn("test", kws)
        self.assertIn("pkg-resolver", kws)

    def test_run_monitor_actions_pure_json_and_preserves_caller_state_keys(
        self,
    ):
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            state_file = root / "monitor_state.json"
            state_file.write_text(
                json.dumps(
                    {
                        "caller_custom_key": {"issue-1": "handled"},
                        "retriggered_builds": {},
                        "flake_streaks": {},
                    }
                ),
                encoding="utf-8",
            )

            rollers = {
                "scudo-roller": {
                    "luci_project": "fuchsia",
                    "bucket": "global.roller",
                    "scheduler_job": "global.roller-scudo-roller-1234abcd",
                    "builder": "fuchsia/global.roller/scudo-roller",
                },
                "llvm-libc-roller": {
                    "luci_project": "fuchsia",
                    "bucket": "global.roller",
                    "scheduler_job": "global.roller-llvm-libc-roller-5678ef01",
                    "builder": "fuchsia/global.roller/llvm-libc-roller",
                },
            }
            report = {
                "scudo-roller": {
                    "luci_project": "fuchsia",
                    "bucket": "global.roller",
                    "scheduler_job": "global.roller-scudo-roller-1234abcd",
                    "recent_builds": [
                        {"id": "8700000001", "status": "FAILURE"}
                    ],
                    "failure_classification": {
                        "actionable": [],
                        "flakes": [
                            {
                                "builder": "core.x64",
                                "build_id": "8700000002",
                                "first_line": "Fastboot_error",
                            }
                        ],
                        "flake_signatures": ["step:Fastboot_error"],
                    },
                    "retrigger_policy": {
                        "should_retrigger": True,
                        "signatures": ["step:Fastboot_error"],
                        "same_roller_streak": 1,
                        "streak_count": 1,
                        "is_persistent": False,
                    },
                },
                "llvm-libc-roller": {
                    "luci_project": "fuchsia",
                    "bucket": "global.roller",
                    "scheduler_job": "global.roller-llvm-libc-roller-5678ef01",
                    "remote": "https://llvm.googlesource.com/llvm-project/libc",
                    "path": "third_party/llvm-libc/src",
                    "recent_builds": [
                        {"id": "8700000010", "status": "FAILURE"}
                    ],
                    "active_or_failed_cl": "https://fuchsia-review.googlesource.com/c/fuchsia/+/1999999/1",
                    "pending": {
                        "pinned_revision": "111111111111",
                        "upstream_head": "222222222222",
                        "pending_count": 23,
                        "pending_commits": [
                            {"short_sha": f"{i:012x}"} for i in range(23)
                        ],
                    },
                    "failure_classification": {
                        "actionable": [
                            {
                                "builder": "core.arm64-asan",
                                "build_id": "8700000011",
                                "first_line": "libc-unittests failed",
                            }
                        ],
                        "flakes": [],
                        "issue_key": "llvm-libc-roller:1999999:222222222222",
                        "issue_title": "[llvm-libc-roller] fxr/1999999: core.arm64-asan",
                    },
                },
            }
            state = check_libc_rollers.load_monitor_state(state_file)
            summary = check_libc_rollers.run_monitor_actions(
                root,
                rollers,
                report,
                state,
                state_file,
                disable_retrigger=True,
            )
            self.assertEqual(len(summary["retriggered"]), 0)
            self.assertEqual(len(summary["held_flakes"]), 1)
            self.assertEqual(len(summary["actionable_issues"]), 1)
            issue = summary["actionable_issues"][0]
            self.assertEqual(issue["roller"], "llvm-libc-roller")
            self.assertEqual(
                issue["builder"], "fuchsia/global.roller/llvm-libc-roller"
            )
            self.assertEqual(issue["pending_count"], 23)
            self.assertEqual(len(issue["pending_shas"]), 15)
            self.assertEqual(issue["roll_cl_num"], "1999999")
            self.assertEqual(len(issue["failing_builders"]), 1)

            persisted = json.loads(state_file.read_text(encoding="utf-8"))
            self.assertEqual(
                persisted["caller_custom_key"], {"issue-1": "handled"}
            )


if __name__ == "__main__":
    unittest.main()
