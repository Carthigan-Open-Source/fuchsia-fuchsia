#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Tests for resolve_skills.py.

Run: python3 -B .agents/skills/review/scripts/resolve_skills_test.py
"""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

import resolve_skills  # pylint: disable=wrong-import-position

ROOT = "/repo"
CONFIG = r"""
# comment
configs: {
  id: "default"
  use_default_subagents: true
  include_filters: {
    project: "fuchsia"
    path_regex: ".*"
  }
}
configs: {
  id: "rust"
  skills: "rust_best_practices"
  include_filters: {
    project: "fuchsia"
    project: "vendor/google"
    path_regex: ".*\\.rs"
  }
}
configs: {
  id: "drivers"
  skills: "src/devices/skills/driver_file_structure"
  skills: "src/devices/skills/fuchsia-suspendable"
  include_filters: {
    project: "fuchsia"
    path_regex: "(.*/)?drivers/.*\\.(rs|cml)"
  }
}
configs: {
  id: "starnix"
  skills: "starnix-guidelines"
  include_filters: {
    path_regex: "(.*/)?starnix/.*"
  }
}
configs: {
  id: "lacewing"
  skills: "src/testing/end_to_end/.agents/skills/lacewing"
  include_filters: {
    project: "fuchsia"
    path_regex: "tests/end_to_end/.*\\.py"
  }
}
configs: {
  id: "docs"
  skills: "docs/skills/edit-fuchsia-doc/SKILL.md"
  include_filters: {
    project: "fuchsia"
    project: "vendor/google"
    path_regex: "docs/.*\\.md"
  }
  exclude_filters: {
    path_regex: "docs/gen/.*"
  }
  exclude_filters: {
    project: "vendor/google"
  }
}
"""

VENDOR_CONFIG = r"""
configs: {
  id: "turquoise-code-review-agent"
  use_default_subagents: true
  include_filters: {
    project: "vendor/google"
    path_regex: ".*"
  }
}
configs: {
  id: "modem"
  skills: "iris/modem/.agents/skills/mtk-t900"
  include_filters: {
    project: "vendor/google"
    path_regex: "iris/modem/.*"
  }
}
configs: {
  id: "bare"
  skills: "vendor-skill"
  include_filters: {
    path_regex: ".*\\.json5"
  }
}
"""


def _resolve(files, project="fuchsia"):
    return {
        r["skill_path"]: r["files"]
        for r in resolve_skills.resolve(CONFIG, files, ROOT, project=project)
    }


class ResolveSkillsTest(unittest.TestCase):
    def test_bare_skill_resolves_under_agents_skills(self):
        self.assertEqual(
            _resolve(["src/lib/foo.rs"]),
            {
                "/repo/.agents/skills/rust_best_practices/SKILL.md": [
                    "src/lib/foo.rs"
                ]
            },
        )

    def test_path_skill_resolves_from_repo_root_and_groups_files(self):
        out = _resolve(
            ["src/devices/x/drivers/a.rs", "src/devices/x/drivers/meta/a.cml"]
        )
        self.assertEqual(
            out["/repo/src/devices/skills/fuchsia-suspendable/SKILL.md"],
            ["src/devices/x/drivers/a.rs", "src/devices/x/drivers/meta/a.cml"],
        )
        self.assertEqual(
            out["/repo/.agents/skills/rust_best_practices/SKILL.md"],
            ["src/devices/x/drivers/a.rs"],
        )

    def test_full_match_not_search(self):
        # Like CRACS, path_regex must match the whole path.
        self.assertEqual(_resolve(["src/tests/end_to_end/foo.py"]), {})

    def test_entry_without_project_applies_to_any_project(self):
        out = _resolve(["starnix/kernel/a.rs"], project="vendor/google")
        self.assertIn("/repo/.agents/skills/starnix-guidelines/SKILL.md", out)

    def test_project_filter(self):
        self.assertEqual(
            _resolve(["a/drivers/b.rs"], project="vendor/google"),
            {
                "/repo/.agents/skills/rust_best_practices/SKILL.md": [
                    "a/drivers/b.rs"
                ]
            },
        )

    def test_entries_without_skills_add_nothing(self):
        self.assertEqual(_resolve(["docs/README.yaml"]), {})

    def test_manual_automatic_false_entry_is_skipped(self):
        cfg = (
            CONFIG
            + r"""
configs: {
  id: "manual-simplify"
  automatic: false
  skills: "code-simplification"
  include_filters: {
    project: "fuchsia"
    path_regex: ".*\\.rs"
  }
}
"""
        )
        resolved = {
            r["skill_path"]: r["files"]
            for r in resolve_skills.resolve(cfg, ["src/lib/foo.rs"], ROOT)
        }
        self.assertEqual(
            resolved,
            {
                "/repo/.agents/skills/rust_best_practices/SKILL.md": [
                    "src/lib/foo.rs"
                ]
            },
        )

    def test_exclude_filters(self):
        # Like CRACS, a file matching any exclude_filters block is dropped.
        self.assertEqual(
            _resolve(["docs/README.md", "docs/gen/api.md"]),
            {"/repo/docs/skills/edit-fuchsia-doc/SKILL.md": ["docs/README.md"]},
        )

    def test_exclude_filter_without_path_regex_excludes_project(self):
        self.assertEqual(
            _resolve(["docs/README.md"], project="vendor/google"), {}
        )

    def test_skill_ending_in_skill_md_is_not_doubled(self):
        self.assertEqual(
            resolve_skills.skill_file("docs/skills/x/SKILL.md", ROOT),
            "/repo/docs/skills/x/SKILL.md",
        )

    def test_extra_configs_resolve_from_their_own_root(self):
        out = {
            r["skill_path"]: r["files"]
            for r in resolve_skills.resolve(
                CONFIG,
                ["iris/modem/a.rs", "x/TESTING.json5"],
                ROOT,
                project="vendor/google",
                extra_configs=[(VENDOR_CONFIG, "/repo/vendor/google")],
            )
        }
        self.assertEqual(
            out,
            {
                "/repo/.agents/skills/rust_best_practices/SKILL.md": [
                    "iris/modem/a.rs"
                ],
                "/repo/vendor/google/iris/modem/.agents/skills/mtk-t900/"
                "SKILL.md": ["iris/modem/a.rs"],
                "/repo/vendor/google/.agents/skills/vendor-skill/SKILL.md": [
                    "x/TESTING.json5"
                ],
            },
        )

    def _write_tree(self, root, vendor=True):
        files = {resolve_skills.CONFIG: CONFIG}
        if vendor:
            files[
                os.path.join("vendor", "google", resolve_skills.CONFIG)
            ] = VENDOR_CONFIG
        for rel, text in files.items():
            path = os.path.join(root, rel)
            os.makedirs(os.path.dirname(path), exist_ok=True)
            with open(path, "w", encoding="utf-8") as f:
                f.write(text)

    def _main(self, root, files, project):
        out = io.StringIO()
        with contextlib.redirect_stdout(out), contextlib.redirect_stderr(
            io.StringIO()
        ):
            resolve_skills.main(
                [
                    f"--repo_root={root}",
                    f"--files={files}",
                    f"--project={project}",
                ]
            )
        return {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in json.loads(out.getvalue())
        }

    def test_main_loads_vendor_config_for_vendor_project(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root)
            self.assertEqual(
                self._main(root, "iris/modem/a.rs", "vendor/google"),
                {
                    ".agents/skills/rust_best_practices/SKILL.md": [
                        "iris/modem/a.rs"
                    ],
                    "vendor/google/iris/modem/.agents/skills/mtk-t900/"
                    "SKILL.md": ["iris/modem/a.rs"],
                },
            )

    def test_main_ignores_vendor_config_for_fuchsia_project(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root)
            self.assertEqual(self._main(root, "x/TESTING.json5", "fuchsia"), {})

    def test_main_without_vendor_config(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root, vendor=False)
            self.assertEqual(
                self._main(root, "iris/modem/a.rs", "vendor/google"),
                {
                    ".agents/skills/rust_best_practices/SKILL.md": [
                        "iris/modem/a.rs"
                    ]
                },
            )

    def test_repo_root_skips_vendor_google(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root)
            start = os.path.join(root, "vendor", "google", "iris")
            os.makedirs(start)
            self.assertEqual(
                os.path.realpath(resolve_skills._repo_root(start)),
                os.path.realpath(root),
            )

    def test_real_config_parses(self):
        root = os.path.abspath(
            os.path.join(os.path.dirname(__file__), "..", "..", "..", "..")
        )
        path = os.path.join(root, resolve_skills.CONFIG)
        if not os.path.isfile(path):
            self.skipTest("agent_configs.textproto not checked out")
        with open(path, encoding="utf-8") as f:
            text = f.read()
        configs = resolve_skills.parse_textproto(text)["configs"]
        self.assertTrue(all("id" in c for c in configs))
        for cfg in configs:
            if cfg.get("use_default_subagents") == ["true"]:
                self.assertIn("code-review-agent", cfg.get("tags", []))
            else:
                self.assertNotIn("code-review-agent", cfg.get("tags", []))
                self.assertIn(cfg.get("automatic"), (["true"], ["false"]))
        dts_files = [
            "src/devices/board/drivers/vim3/vim3.dts",
            "src/devices/board/drivers/vim3/vim3.dtsi",
            "src/devices/board/drivers/sorrel/sorrel.dts.S",
            "src/devices/board/drivers/sorrel/sorrel-common.dtsi.S",
        ]
        resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, dts_files, root, project="fuchsia"
            )
        }
        for skill in (
            "src/devices/skills/driver_bind_devicetree/SKILL.md",
            "src/devices/skills/driver_bind_find_instance_name/SKILL.md",
            "src/devices/skills/devicetree_schema/SKILL.md",
        ):
            self.assertEqual(resolved.get(skill), sorted(dts_files))
        rs_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, ["src/lib/foo.rs"], root, project="fuchsia"
            )
        }
        self.assertNotIn(
            ".agents/skills/code-simplification/SKILL.md", rs_resolved
        )
        bazel_files = [
            "BUILD.bazel",
            "src/connectivity/bluetooth/BUILD.bazel",
            "build/bazel/rules/cc/fx_cc_library.bzl",
            "build/bazel/bazel_sdk/rules.bzl",
            "src/foo/helper.bzl",
            "build/bazel_sdk/fuchsia_rules_common/bind/providers.bzl",
            "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/defs.bzl",
            "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/workspace/"
            "sdk_templates/package.BUILD.template",
            "third_party/rust_crates/BUILD.bazel",
            "third_party/mini_chromium/buildflags.bzl",
            "third_party/bazel_vendor/rules_cc/BUILD.bazel",
            "third_party/bazel_registries/bcr/defs.bzl",
            "third_party/rust_crates/vendor/serde/BUILD.bazel",
            "third_party/rust_crates/empty/foo/BUILD.bazel",
            "third_party/boringssl/BUILD.generated.bzl",
            "third_party/foo/src/defs.bzl",
        ]
        bazel_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, bazel_files, root, project="fuchsia"
            )
        }
        self.assertEqual(
            bazel_resolved.get(
                "build/bazel/.agents/skills/fuchsia-bazel-guidelines/SKILL.md"
            ),
            [
                "BUILD.bazel",
                "build/bazel/bazel_sdk/rules.bzl",
                "build/bazel/rules/cc/fx_cc_library.bzl",
                "src/connectivity/bluetooth/BUILD.bazel",
                "src/foo/helper.bzl",
                "third_party/mini_chromium/buildflags.bzl",
                "third_party/rust_crates/BUILD.bazel",
            ],
        )
        self.assertEqual(
            bazel_resolved.get(
                "build/bazel/.agents/skills/"
                "fuchsia-bzl-file-guidelines/SKILL.md"
            ),
            [
                "build/bazel/bazel_sdk/rules.bzl",
                "build/bazel/rules/cc/fx_cc_library.bzl",
                "src/foo/helper.bzl",
                "third_party/mini_chromium/buildflags.bzl",
            ],
        )
        self.assertEqual(
            bazel_resolved.get(
                "build/bazel/rules/.agents/skills/"
                "fuchsia-bazel-rules-and-macros-guidelines/SKILL.md"
            ),
            [
                "build/bazel/bazel_sdk/rules.bzl",
                "build/bazel/rules/cc/fx_cc_library.bzl",
                "build/bazel_sdk/fuchsia_rules_common/bind/providers.bzl",
                "src/foo/helper.bzl",
                "third_party/mini_chromium/buildflags.bzl",
            ],
        )
        self.assertEqual(
            bazel_resolved.get(
                "build/bazel_sdk/.agents/skills/"
                "fuchsia-bazel-sdk-guidelines/SKILL.md"
            ),
            [
                "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/defs.bzl",
                "build/bazel_sdk/bazel_rules_fuchsia/fuchsia/workspace/"
                "sdk_templates/package.BUILD.template",
                "build/bazel_sdk/fuchsia_rules_common/bind/providers.bzl",
            ],
        )
        for rel_skill in bazel_resolved:
            self.assertFalse(
                os.path.islink(os.path.join(root, rel_skill)),
                msg=f"CRACS skill path must not be a symlink: {rel_skill}",
            )
            self.assertTrue(
                os.path.isfile(os.path.join(root, rel_skill)),
                msg=f"missing resolved skill: {rel_skill}",
            )
        vendor_bazel_files = [
            "BUILD.bazel",
            "boards/example/BUILD.bazel",
            "drivers/example/BUILD.bazel",
            "build/bazel/helpers.bzl",
            "boards/example/post_processing.bzl",
        ]
        vendor_bazel_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, vendor_bazel_files, root, project="vendor/google"
            )
        }
        self.assertEqual(
            vendor_bazel_resolved.get(
                "build/bazel/.agents/skills/fuchsia-bazel-guidelines/SKILL.md"
            ),
            [
                "BUILD.bazel",
                "boards/example/BUILD.bazel",
                "boards/example/post_processing.bzl",
                "build/bazel/helpers.bzl",
                "drivers/example/BUILD.bazel",
            ],
        )
        self.assertEqual(
            vendor_bazel_resolved.get(
                "build/bazel/.agents/skills/"
                "fuchsia-bzl-file-guidelines/SKILL.md"
            ),
            [
                "boards/example/post_processing.bzl",
                "build/bazel/helpers.bzl",
            ],
        )
        self.assertEqual(
            vendor_bazel_resolved.get(
                "build/bazel/rules/.agents/skills/"
                "fuchsia-bazel-rules-and-macros-guidelines/SKILL.md"
            ),
            [
                "boards/example/post_processing.bzl",
                "build/bazel/helpers.bzl",
            ],
        )
        self.assertNotIn(
            "build/bazel_sdk/.agents/skills/"
            "fuchsia-bazel-sdk-guidelines/SKILL.md",
            vendor_bazel_resolved,
        )

        wlan_fuchsia_files = [
            "sdk/fidl/fuchsia.wlan.device.service/service.fidl",
            "src/connectivity/wlan/FIDL.md",
            "src/connectivity/wlan/BUILD.bazel",
            "src/connectivity/wlan/wlancfg/src/main.rs",
            "src/connectivity/wlan/drivers/third_party/intel/iwlwifi/mvm/mac.c",
            "src/connectivity/wlan/tests/core/BUILD.gn",
            "src/connectivity/wlan/tests/core/ConnectToApTest.py",
            "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/"
            "wlan/wlan_policy/wlan_policy.py",
            "src/testing/end_to_end/mobly_base_tests/fuchsia_wlan_base_test/"
            "__init__.py",
            "src/testing/end_to_end/mobly_controller/legacy_access_point/"
            "access_point.py",
        ]
        wlan_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, wlan_fuchsia_files, root, project="fuchsia"
            )
        }
        self.assertEqual(
            wlan_resolved.get(
                "src/connectivity/wlan/.agents/skills/wlan-review-api/SKILL.md"
            ),
            [
                "sdk/fidl/fuchsia.wlan.device.service/service.fidl",
                "src/connectivity/wlan/FIDL.md",
            ],
        )
        self.assertEqual(
            wlan_resolved.get(
                "src/connectivity/wlan/.agents/skills/"
                "wlan-review-stack/SKILL.md"
            ),
            [
                "src/connectivity/wlan/BUILD.bazel",
                "src/connectivity/wlan/drivers/third_party/intel/iwlwifi/"
                "mvm/mac.c",
                "src/connectivity/wlan/wlancfg/src/main.rs",
            ],
        )
        self.assertEqual(
            wlan_resolved.get(
                "src/connectivity/wlan/.agents/skills/wlan-review-e2e/SKILL.md"
            ),
            [
                "src/connectivity/wlan/tests/core/BUILD.gn",
                "src/connectivity/wlan/tests/core/ConnectToApTest.py",
                "src/testing/end_to_end/honeydew/honeydew/affordances/"
                "connectivity/wlan/wlan_policy/wlan_policy.py",
                "src/testing/end_to_end/mobly_base_tests/"
                "fuchsia_wlan_base_test/__init__.py",
                "src/testing/end_to_end/mobly_controller/legacy_access_point/"
                "access_point.py",
            ],
        )
        vendor_wlan_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                ["tests/end_to_end/wlan/base_functional_test.py"],
                root,
                project="vendor/google",
            )
        }
        self.assertEqual(
            vendor_wlan_resolved.get(
                "src/connectivity/wlan/.agents/skills/wlan-review-e2e/SKILL.md"
            ),
            ["tests/end_to_end/wlan/base_functional_test.py"],
        )

        wlan_simplify_skill = (
            "src/connectivity/wlan/.agents/skills/"
            "wlan-review-simplification/SKILL.md"
        )
        wlan_simplify_files = [
            "sdk/fidl/fuchsia.wlan.device.service/service.fidl",
            "src/connectivity/wlan/BUILD.bazel",
            "src/connectivity/wlan/.agents/skills/wlan-e2e-test-promotion/"
            "scripts/promote_e2e_tests.py",
            "src/connectivity/wlan/drivers/third_party/intel/iwlwifi/mvm/mac.c",
            "src/connectivity/wlan/drivers/wlansoftmac/rust_driver/src/lib.rs",
            "src/connectivity/wlan/lib/sme/src/lib.rs",
            "src/connectivity/wlan/tests/core/BUILD.gn",
            "src/connectivity/wlan/tests/core/ConnectToApTest.py",
            "src/connectivity/wlan/wlancfg/meta/wlancfg.cml",
            "src/connectivity/wlan/wlancfg/src/main.rs",
            "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/"
            "netstack/netstack.py",
            "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/"
            "wlan/wlan_policy/wlan_policy.py",
            "src/testing/end_to_end/mobly_base_tests/fuchsia_wlan_base_test/"
            "__init__.py",
            "src/testing/end_to_end/mobly_controller/legacy_access_point/"
            "access_point.py",
            "src/testing/end_to_end/mobly_controller/openwrt_access_point/"
            "__init__.py",
        ]
        wlan_simplify_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, wlan_simplify_files, root, project="fuchsia"
            )
        }
        self.assertEqual(
            wlan_simplify_resolved.get(wlan_simplify_skill),
            [
                "src/connectivity/wlan/drivers/wlansoftmac/rust_driver/src/"
                "lib.rs",
                "src/connectivity/wlan/lib/sme/src/lib.rs",
                "src/connectivity/wlan/tests/core/ConnectToApTest.py",
                "src/connectivity/wlan/wlancfg/src/main.rs",
                "src/testing/end_to_end/honeydew/honeydew/affordances/"
                "connectivity/wlan/wlan_policy/wlan_policy.py",
                "src/testing/end_to_end/mobly_base_tests/"
                "fuchsia_wlan_base_test/__init__.py",
                "src/testing/end_to_end/mobly_controller/legacy_access_point/"
                "access_point.py",
                "src/testing/end_to_end/mobly_controller/openwrt_access_point/"
                "__init__.py",
            ],
        )
        self.assertFalse(
            os.path.islink(os.path.join(root, wlan_simplify_skill)),
            msg=f"CRACS skill path must not be a symlink: {wlan_simplify_skill}",
        )
        self.assertTrue(
            os.path.isfile(os.path.join(root, wlan_simplify_skill)),
            msg=f"missing resolved skill: {wlan_simplify_skill}",
        )
        vendor_wlan_simplify_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                [
                    "drivers/wlan/broadcom/bcmdhd/src/driver.cc",
                    "tests/end_to_end/wlan/BUILD.gn",
                    "tests/end_to_end/wlan/base_functional_test.py",
                ],
                root,
                project="vendor/google",
            )
        }
        self.assertEqual(
            vendor_wlan_simplify_resolved.get(wlan_simplify_skill),
            ["tests/end_to_end/wlan/base_functional_test.py"],
        )

        wlan_commit_msg_skill = (
            "src/connectivity/wlan/.agents/skills/"
            "wlan-review-commit-message/SKILL.md"
        )
        self.assertEqual(
            wlan_simplify_resolved.get(wlan_commit_msg_skill),
            [
                "sdk/fidl/fuchsia.wlan.device.service/service.fidl",
                "src/connectivity/wlan/.agents/skills/wlan-e2e-test-promotion/"
                "scripts/promote_e2e_tests.py",
                "src/connectivity/wlan/BUILD.bazel",
                "src/connectivity/wlan/drivers/third_party/intel/iwlwifi/mvm/"
                "mac.c",
                "src/connectivity/wlan/drivers/wlansoftmac/rust_driver/src/"
                "lib.rs",
                "src/connectivity/wlan/lib/sme/src/lib.rs",
                "src/connectivity/wlan/tests/core/BUILD.gn",
                "src/connectivity/wlan/tests/core/ConnectToApTest.py",
                "src/connectivity/wlan/wlancfg/meta/wlancfg.cml",
                "src/connectivity/wlan/wlancfg/src/main.rs",
                "src/testing/end_to_end/honeydew/honeydew/affordances/"
                "connectivity/wlan/wlan_policy/wlan_policy.py",
                "src/testing/end_to_end/mobly_base_tests/"
                "fuchsia_wlan_base_test/__init__.py",
                "src/testing/end_to_end/mobly_controller/legacy_access_point/"
                "access_point.py",
                "src/testing/end_to_end/mobly_controller/openwrt_access_point/"
                "__init__.py",
            ],
        )
        self.assertFalse(
            os.path.islink(os.path.join(root, wlan_commit_msg_skill)),
            msg=f"CRACS skill path must not be a symlink: {wlan_commit_msg_skill}",
        )
        self.assertTrue(
            os.path.isfile(os.path.join(root, wlan_commit_msg_skill)),
            msg=f"missing resolved skill: {wlan_commit_msg_skill}",
        )
        vendor_wlan_commit_msg_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                [
                    "bundles/buildbot/wlan/BUILD.gn",
                    "connectivity/wlan/BUILD.gn",
                    "drivers/wlan/broadcom/bcmdhd/src/driver.cc",
                    "iris/modem/src/lib.rs",
                    "starnix/android/hal/bluetooth/src/main.rs",
                    "starnix/android/hal/wifi_aidl/src/main.rs",
                    "starnix/android/hal/wifi_supplicant_aidl/src/main.rs",
                    "tests/end_to_end/wlan/BUILD.gn",
                    "tests/end_to_end/wlan/base_functional_test.py",
                ],
                root,
                project="vendor/google",
            )
        }
        self.assertEqual(
            vendor_wlan_commit_msg_resolved.get(wlan_commit_msg_skill),
            [
                "bundles/buildbot/wlan/BUILD.gn",
                "connectivity/wlan/BUILD.gn",
                "drivers/wlan/broadcom/bcmdhd/src/driver.cc",
                "starnix/android/hal/wifi_aidl/src/main.rs",
                "starnix/android/hal/wifi_supplicant_aidl/src/main.rs",
                "tests/end_to_end/wlan/BUILD.gn",
                "tests/end_to_end/wlan/base_functional_test.py",
            ],
        )

        lacewing_fuchsia_files = [
            "src/connectivity/wlan/tests/core/ConnectToApTest.py",
            "src/testing/end_to_end/driver_stress_test/BUILD.gn",
            "src/testing/end_to_end/honeydew/honeydew/affordances/"
            "connectivity/wlan/errors.py",
            "src/testing/end_to_end/mobly_controller/openwrt_access_point/"
            "openwrt_access_point.py",
            "src/tests/end_to_end/battery/battery_test.py",
            "tests/end_to_end/battery/only_in_vendor.py",
        ]
        lacewing_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, lacewing_fuchsia_files, root, project="fuchsia"
            )
        }
        expected_fuchsia_lacewing = [
            "src/connectivity/wlan/tests/core/ConnectToApTest.py",
            "src/testing/end_to_end/driver_stress_test/BUILD.gn",
            "src/testing/end_to_end/honeydew/honeydew/affordances/"
            "connectivity/wlan/errors.py",
            "src/testing/end_to_end/mobly_controller/openwrt_access_point/"
            "openwrt_access_point.py",
            "src/tests/end_to_end/battery/battery_test.py",
        ]
        for skill in (
            "src/testing/end_to_end/.agents/skills/"
            "lacewing-timeouts-deadlines-cancellations/SKILL.md",
            "src/tests/end_to_end/.agents/skills/"
            "lacewing-hardware-e2e-tests/SKILL.md",
        ):
            self.assertEqual(
                lacewing_resolved.get(skill), expected_fuchsia_lacewing
            )
        vendor_lacewing_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                [
                    "src/tests/end_to_end/battery/battery_test.py",
                    "testing/lacewing/ghoneydew/BUILD.gn",
                    "tests/end_to_end/usb/usb_test.py",
                ],
                root,
                project="vendor/google",
            )
        }
        expected_vendor_lacewing = [
            "testing/lacewing/ghoneydew/BUILD.gn",
            "tests/end_to_end/usb/usb_test.py",
        ]
        for skill in (
            "src/testing/end_to_end/.agents/skills/"
            "lacewing-timeouts-deadlines-cancellations/SKILL.md",
            "src/tests/end_to_end/.agents/skills/"
            "lacewing-hardware-e2e-tests/SKILL.md",
        ):
            self.assertEqual(
                vendor_lacewing_resolved.get(skill), expected_vendor_lacewing
            )

        lacewing_framework_skill = (
            "src/testing/end_to_end/.agents/skills/"
            "lacewing-framework-guidelines/SKILL.md"
        )
        lacewing_e2e_skill = (
            "src/testing/end_to_end/.agents/skills/"
            "lacewing-e2e-guidelines/SKILL.md"
        )
        for rel_skill in (lacewing_framework_skill, lacewing_e2e_skill):
            self.assertFalse(
                os.path.islink(os.path.join(root, rel_skill)),
                msg=f"CRACS skill path must not be a symlink: {rel_skill}",
            )
            self.assertTrue(
                os.path.isfile(os.path.join(root, rel_skill)),
                msg=f"missing resolved skill: {rel_skill}",
            )

        lacewing_split_fuchsia_files = (
            "build/bazel/rules/host_tests/python_mobly_test.bzl",
            "build/python/python_mobly_test.gni",
            "src/connectivity/wlan/tests/core/ConnectToApTest.py",
            "src/testing/end_to_end/driver_stress_test/BUILD.gn",
            "src/testing/end_to_end/examples/test_hello_world/"
            "test_hello_world.py",
            "src/testing/end_to_end/honeydew/BUILD.bazel",
            "src/testing/end_to_end/honeydew/honeydew/affordances/connectivity/"
            "netstack/tests/functional_tests.py",
            "src/testing/end_to_end/honeydew/honeydew/affordances/usb/usb.py",
            "src/testing/end_to_end/honeydew/honeydew/affordances/usb/tests/"
            "functional_tests/test_usb.py",
            "src/testing/end_to_end/mobly_controller/fuchsia_device.py",
            "src/tests/end_to_end/battery/battery_test.py",
            "src/tests/end_to_end/power/BUILD.bazel",
            "testing/lacewing/ghoneydew/BUILD.gn",
            "tests/end_to_end/battery/only_in_vendor.py",
        )
        lacewing_split_fuchsia_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, lacewing_split_fuchsia_files, root, project="fuchsia"
            )
        }
        self.assertSequenceEqual(
            lacewing_split_fuchsia_resolved.get(lacewing_framework_skill, ()),
            (
                "build/bazel/rules/host_tests/python_mobly_test.bzl",
                "build/python/python_mobly_test.gni",
                "src/testing/end_to_end/driver_stress_test/BUILD.gn",
                "src/testing/end_to_end/honeydew/BUILD.bazel",
                "src/testing/end_to_end/honeydew/honeydew/affordances/usb/"
                "usb.py",
                "src/testing/end_to_end/mobly_controller/fuchsia_device.py",
            ),
        )
        self.assertSequenceEqual(
            lacewing_split_fuchsia_resolved.get(lacewing_e2e_skill, ()),
            (
                "src/connectivity/wlan/tests/core/ConnectToApTest.py",
                "src/testing/end_to_end/examples/test_hello_world/"
                "test_hello_world.py",
                "src/testing/end_to_end/honeydew/honeydew/affordances/"
                "connectivity/netstack/tests/functional_tests.py",
                "src/testing/end_to_end/honeydew/honeydew/affordances/usb/"
                "tests/functional_tests/test_usb.py",
                "src/tests/end_to_end/battery/battery_test.py",
                "src/tests/end_to_end/power/BUILD.bazel",
            ),
        )
        for on_demand_skill in (
            "src/testing/end_to_end/.agents/skills/"
            "ffx-to-honeydew-affordance/SKILL.md",
            "src/testing/end_to_end/.agents/skills/"
            "fidl-to-honeydew-affordance/SKILL.md",
        ):
            self.assertNotIn(on_demand_skill, lacewing_split_fuchsia_resolved)

        lacewing_split_vendor_files = (
            "build/bazel/rules/host_tests/python_mobly_test.bzl",
            "build/python/python_mobly_test.gni",
            "src/testing/end_to_end/honeydew/BUILD.gn",
            "src/tests/end_to_end/battery/battery_test.py",
            "testing/lacewing/examples/hello_world/test.py",
            "testing/lacewing/ghoneydew/BUILD.gn",
            "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/oobe.py",
            "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/tests/"
            "functional_tests.py",
            "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/tests/"
            "functional_tests/test_oobe.py",
            "tests/end_to_end/usb/usb_test.py",
        )
        lacewing_split_vendor_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                lacewing_split_vendor_files,
                root,
                project="vendor/google",
            )
        }
        self.assertSequenceEqual(
            lacewing_split_vendor_resolved.get(lacewing_framework_skill, ()),
            (
                "testing/lacewing/ghoneydew/BUILD.gn",
                "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/oobe.py",
            ),
        )
        self.assertSequenceEqual(
            lacewing_split_vendor_resolved.get(lacewing_e2e_skill, ()),
            (
                "testing/lacewing/examples/hello_world/test.py",
                "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/tests/"
                "functional_tests.py",
                "testing/lacewing/ghoneydew/ghoneydew/affordances/oobe/tests/"
                "functional_tests/test_oobe.py",
                "tests/end_to_end/usb/usb_test.py",
            ),
        )

        usb_guidelines_skill = (
            "src/devices/usb/.agents/skills/usb-guidelines/SKILL.md"
        )
        adb_guidelines_skill = (
            "src/developer/adb/.agents/skills/adb-guidelines/SKILL.md"
        )
        usb_test_evidence_skill = (
            "src/devices/usb/.agents/skills/usb-review-test-evidence/SKILL.md"
        )
        for skill in (
            usb_guidelines_skill,
            adb_guidelines_skill,
            usb_test_evidence_skill,
        ):
            self.assertFalse(
                os.path.islink(os.path.join(root, skill)),
                msg=f"CRACS skill path must not be a symlink: {skill}",
            )
            self.assertTrue(
                os.path.isfile(os.path.join(root, skill)),
                msg=f"missing resolved skill: {skill}",
            )

        usb_adb_fuchsia_files = (
            "sdk/banjo/fuchsia.hardware.usb/usb.fidl",
            "sdk/fidl/fuchsia.hardware.adb/adb.fidl",
            "sdk/fidl/fuchsia.hardware.power.usb/usb.fidl",
            "sdk/fidl/fuchsia.hardware.usb.dci/usb-dci.fidl",
            "sdk/fidl/fuchsia.usb.policy/policy.fidl",
            "src/connectivity/bluetooth/hci/transport/usb/bt_transport_usb.cc",
            "src/connectivity/ethernet/drivers/rndis-function/"
            "rndis_function.cc",
            "src/connectivity/ethernet/drivers/rndis-function/"
            "rndis_function_test.cc",
            "src/developer/adb/.agents/skills/adb-guidelines/scripts/helper.rs",
            "src/developer/adb/bin/adb/adb.cc",
            "src/developer/adb/drivers/usb-adb-function/adb-function.cc",
            "src/developer/ffx/lib/target/src/usb_connector.rs",
            "src/developer/ffx/lib/usb_vsock_host/src/lib.rs",
            "src/developer/lib/usb_vsock/src/connection.rs",
            "src/developer/remote-control/usb/vsock-usb/vsock_usb.cc",
            "src/devices/block/drivers/ums-function/ums-function-test.cc",
            "src/devices/block/drivers/ums-function/ums-function.cc",
            "src/devices/block/drivers/usb-mass-storage/tests/"
            "usb-mass-storage.cc",
            "src/devices/usb/.agents/skills/usb-guidelines/SKILL.md",
            "src/devices/usb/.agents/skills/usb-guidelines/scripts/helper.rs",
            "src/devices/usb/OWNERS",
            "src/devices/usb/bin/lsusb/test.cc",
            "src/devices/usb/drivers/dwc3/dwc3-test.cc",
            "src/devices/usb/drivers/dwc3/dwc3.cc",
            "src/devices/usb/drivers/dwc3/dwc3_test.cc",
            "src/devices/usb/drivers/dwc3/meta/dwc3.dml",
            "src/devices/usb/drivers/usb-bus/tests/common.cc",
            "src/devices/usb/drivers/usb-composite/test-helper.h",
            "src/devices/usb/drivers/usb-hub/fake-device.h",
            "src/devices/usb/drivers/usb-zero-function/src/tests.rs",
            "src/devices/usb/drivers/xhci/tests/test-endpoint.cc",
            "src/devices/usb/lib/fuchsia.hardware.usb.dwc2/dwc2.fidl",
            "src/devices/usb/lib/typec/src/tests/attach.rs",
            "src/devices/usb/lib/usb-endpoint/testing/"
            "fake-usb-endpoint-server.h",
            "src/devices/usb/lib/usb-endpoint/tests/BUILD.gn",
            "src/devices/usb/testing/usb-function-fidl-test/src/endpoint.rs",
            "src/devices/usb/tests/usb/usb-test.cc",
            "src/firmware/fastboot-usb/main.cc",
            "src/lib/assembly/platform_configuration/src/subsystems/usb.rs",
            "src/lib/usb_rs/src/bulk_interface.rs",
            "src/starnix/modules/android_usb/lib.rs",
            "src/starnix/modules/functionfs/lib.rs",
            "src/starnix/tools/adb_proxy/src/main.rs",
            "src/testing/end_to_end/honeydew/honeydew/affordances/power/"
            "system_power_state_controller/"
            "system_power_state_controller_using_usb_cli.py",
            "src/testing/end_to_end/honeydew/honeydew/affordances/usb/usb.py",
            "src/testing/end_to_end/honeydew/honeydew/device_classes/"
            "android_device.py",
            "src/testing/end_to_end/honeydew/honeydew/device_classes/tests/"
            "functional_tests/test_android_device.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/"
            "adb_impl.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/"
            "functional_tests/test_adb.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/"
            "unit_tests/adb_test.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/fastboot/"
            "fastboot_impl.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/ffx/"
            "ffx_impl.py",
            "src/testing/end_to_end/honeydew/scripts/create_adb_keys_tar.py",
            "src/tests/end_to_end/power/suspend_resume/"
            "no_suspend_on_usb_test.py",
            "src/tests/end_to_end/usb/functional/usb_enumeration_test.py",
            "src/tests/end_to_end/usb/lib/usb_config_test.py",
            "src/tests/end_to_end/usb/lib/usb_lib/usb_power_hub_base_test.py",
            "src/tests/end_to_end/usb/stress/test_adb_random_stress.py",
        )
        usb_adb_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, usb_adb_fuchsia_files, root, project="fuchsia"
            )
        }
        expected_fuchsia_guidelines = (
            "sdk/banjo/fuchsia.hardware.usb/usb.fidl",
            "sdk/fidl/fuchsia.hardware.adb/adb.fidl",
            "sdk/fidl/fuchsia.hardware.power.usb/usb.fidl",
            "sdk/fidl/fuchsia.hardware.usb.dci/usb-dci.fidl",
            "sdk/fidl/fuchsia.usb.policy/policy.fidl",
            "src/connectivity/bluetooth/hci/transport/usb/"
            "bt_transport_usb.cc",
            "src/connectivity/ethernet/drivers/rndis-function/"
            "rndis_function.cc",
            "src/connectivity/ethernet/drivers/rndis-function/"
            "rndis_function_test.cc",
            "src/developer/adb/bin/adb/adb.cc",
            "src/developer/adb/drivers/usb-adb-function/adb-function.cc",
            "src/developer/ffx/lib/target/src/usb_connector.rs",
            "src/developer/ffx/lib/usb_vsock_host/src/lib.rs",
            "src/developer/lib/usb_vsock/src/connection.rs",
            "src/developer/remote-control/usb/vsock-usb/vsock_usb.cc",
            "src/devices/block/drivers/ums-function/ums-function-test.cc",
            "src/devices/block/drivers/ums-function/ums-function.cc",
            "src/devices/block/drivers/usb-mass-storage/tests/"
            "usb-mass-storage.cc",
            "src/devices/usb/bin/lsusb/test.cc",
            "src/devices/usb/drivers/dwc3/dwc3-test.cc",
            "src/devices/usb/drivers/dwc3/dwc3.cc",
            "src/devices/usb/drivers/dwc3/dwc3_test.cc",
            "src/devices/usb/drivers/dwc3/meta/dwc3.dml",
            "src/devices/usb/drivers/usb-bus/tests/common.cc",
            "src/devices/usb/drivers/usb-composite/test-helper.h",
            "src/devices/usb/drivers/usb-hub/fake-device.h",
            "src/devices/usb/drivers/usb-zero-function/src/tests.rs",
            "src/devices/usb/drivers/xhci/tests/test-endpoint.cc",
            "src/devices/usb/lib/fuchsia.hardware.usb.dwc2/dwc2.fidl",
            "src/devices/usb/lib/typec/src/tests/attach.rs",
            "src/devices/usb/lib/usb-endpoint/testing/"
            "fake-usb-endpoint-server.h",
            "src/devices/usb/lib/usb-endpoint/tests/BUILD.gn",
            "src/devices/usb/testing/usb-function-fidl-test/src/endpoint.rs",
            "src/devices/usb/tests/usb/usb-test.cc",
            "src/firmware/fastboot-usb/main.cc",
            "src/lib/assembly/platform_configuration/src/subsystems/usb.rs",
            "src/lib/usb_rs/src/bulk_interface.rs",
            "src/starnix/modules/android_usb/lib.rs",
            "src/starnix/modules/functionfs/lib.rs",
            "src/starnix/tools/adb_proxy/src/main.rs",
            "src/testing/end_to_end/honeydew/honeydew/affordances/usb/usb.py",
            "src/testing/end_to_end/honeydew/honeydew/device_classes/"
            "android_device.py",
            "src/testing/end_to_end/honeydew/honeydew/device_classes/tests/"
            "functional_tests/test_android_device.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/"
            "adb_impl.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/"
            "functional_tests/test_adb.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/"
            "unit_tests/adb_test.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/fastboot/"
            "fastboot_impl.py",
            "src/testing/end_to_end/honeydew/honeydew/transports/ffx/"
            "ffx_impl.py",
            "src/tests/end_to_end/usb/functional/usb_enumeration_test.py",
            "src/tests/end_to_end/usb/lib/usb_config_test.py",
            "src/tests/end_to_end/usb/lib/usb_lib/usb_power_hub_base_test.py",
            "src/tests/end_to_end/usb/stress/test_adb_random_stress.py",
        )
        for skill in (usb_guidelines_skill, adb_guidelines_skill):
            self.assertSequenceEqual(
                usb_adb_resolved.get(skill, ()), expected_fuchsia_guidelines
            )
        self.assertSequenceEqual(
            usb_adb_resolved.get(usb_test_evidence_skill, ()),
            (
                "sdk/fidl/fuchsia.hardware.adb/adb.fidl",
                "sdk/fidl/fuchsia.hardware.power.usb/usb.fidl",
                "sdk/fidl/fuchsia.hardware.usb.dci/usb-dci.fidl",
                "sdk/fidl/fuchsia.usb.policy/policy.fidl",
                "src/connectivity/bluetooth/hci/transport/usb/"
                "bt_transport_usb.cc",
                "src/connectivity/ethernet/drivers/rndis-function/"
                "rndis_function.cc",
                "src/developer/adb/bin/adb/adb.cc",
                "src/developer/adb/drivers/usb-adb-function/adb-function.cc",
                "src/developer/ffx/lib/target/src/usb_connector.rs",
                "src/developer/ffx/lib/usb_vsock_host/src/lib.rs",
                "src/developer/lib/usb_vsock/src/connection.rs",
                "src/developer/remote-control/usb/vsock-usb/vsock_usb.cc",
                "src/devices/block/drivers/ums-function/ums-function.cc",
                "src/devices/usb/drivers/dwc3/dwc3.cc",
                "src/devices/usb/drivers/dwc3/meta/dwc3.dml",
                "src/devices/usb/lib/fuchsia.hardware.usb.dwc2/dwc2.fidl",
                "src/devices/usb/tests/usb/usb-test.cc",
                "src/firmware/fastboot-usb/main.cc",
                "src/lib/assembly/platform_configuration/src/subsystems/usb.rs",
                "src/lib/usb_rs/src/bulk_interface.rs",
                "src/starnix/modules/android_usb/lib.rs",
                "src/starnix/modules/functionfs/lib.rs",
                "src/starnix/tools/adb_proxy/src/main.rs",
                "src/testing/end_to_end/honeydew/honeydew/affordances/usb/"
                "usb.py",
                "src/testing/end_to_end/honeydew/honeydew/device_classes/"
                "android_device.py",
                "src/testing/end_to_end/honeydew/honeydew/device_classes/"
                "tests/functional_tests/test_android_device.py",
                "src/testing/end_to_end/honeydew/honeydew/transports/adb/"
                "adb_impl.py",
                "src/testing/end_to_end/honeydew/honeydew/transports/adb/tests/"
                "functional_tests/test_adb.py",
                "src/testing/end_to_end/honeydew/honeydew/transports/fastboot/"
                "fastboot_impl.py",
                "src/tests/end_to_end/usb/functional/usb_enumeration_test.py",
                "src/tests/end_to_end/usb/lib/usb_lib/"
                "usb_power_hub_base_test.py",
                "src/tests/end_to_end/usb/stress/test_adb_random_stress.py",
            ),
        )

        vendor_usb_adb_files = (
            ".agents/skills/usb-helper/scripts/check_usb.py",
            "board_a/board/drivers/board_a-dml/meta/usb.shard.dml",
            "board_a/drivers/pmic_tcpc/state.rs",
            "board_a/pmic/drivers/pmic_x/src/tcpc/state.rs",
            "board_a/usb/drivers/usb-phy/latest.cc",
            "board_a/usb/drivers/usb-phy/meta/usb_phy.dml",
            "board_a/usb/drivers/usb-phy/usb-phy-test.cc",
            "board_a/usb/drivers/usb-phy/usb-phy.cc",
            "board_a/usb/drivers/usb-phy/usb_test_mode.cc",
            "board_a/usb/testing/fake_usb.h",
            "drivers/usb_drv/tests/common.cc",
            "starnix/tests/usb/hermetic_adb_e2e/test.rs",
            "starnix/tests/usb/hermetic_usbfs_e2e/test.rs",
            "tests/end_to_end/usb/usb_test.py",
            "tests/end_to_end/wlan/utils/adb_utils.py",
            "tools/usb_check/usb_device.rs",
        )
        vendor_usb_adb_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, vendor_usb_adb_files, root, project="vendor/google"
            )
        }
        expected_vendor_guidelines = (
            "board_a/board/drivers/board_a-dml/meta/usb.shard.dml",
            "board_a/drivers/pmic_tcpc/state.rs",
            "board_a/pmic/drivers/pmic_x/src/tcpc/state.rs",
            "board_a/usb/drivers/usb-phy/latest.cc",
            "board_a/usb/drivers/usb-phy/meta/usb_phy.dml",
            "board_a/usb/drivers/usb-phy/usb-phy-test.cc",
            "board_a/usb/drivers/usb-phy/usb-phy.cc",
            "board_a/usb/drivers/usb-phy/usb_test_mode.cc",
            "board_a/usb/testing/fake_usb.h",
            "drivers/usb_drv/tests/common.cc",
            "starnix/tests/usb/hermetic_adb_e2e/test.rs",
            "starnix/tests/usb/hermetic_usbfs_e2e/test.rs",
            "tests/end_to_end/usb/usb_test.py",
        )
        for skill in (usb_guidelines_skill, adb_guidelines_skill):
            self.assertSequenceEqual(
                vendor_usb_adb_resolved.get(skill, ()),
                expected_vendor_guidelines,
            )
        self.assertSequenceEqual(
            vendor_usb_adb_resolved.get(usb_test_evidence_skill, ()),
            (
                "board_a/board/drivers/board_a-dml/meta/usb.shard.dml",
                "board_a/drivers/pmic_tcpc/state.rs",
                "board_a/pmic/drivers/pmic_x/src/tcpc/state.rs",
                "board_a/usb/drivers/usb-phy/latest.cc",
                "board_a/usb/drivers/usb-phy/meta/usb_phy.dml",
                "board_a/usb/drivers/usb-phy/usb-phy.cc",
                "board_a/usb/drivers/usb-phy/usb_test_mode.cc",
                "starnix/tests/usb/hermetic_adb_e2e/test.rs",
                "starnix/tests/usb/hermetic_usbfs_e2e/test.rs",
                "tests/end_to_end/usb/usb_test.py",
            ),
        )

        fidl_style_skill = "tools/fidl/skills/fidl-style-review/SKILL.md"
        fidl_files = [
            "docs/development/languages/fidl/guides/style.md",
            "examples/fidl/fuchsia.examples/echo.test.fidl",
            "sdk/banjo/fuchsia.hardware.ethernet/ethernet.fidl",
            "sdk/fidl/fuchsia.settings/BUILD.gn",
            "sdk/fidl/fuchsia.settings/light.fidl",
            "sdk/fidl/zbi/zbi.fidl",
            "sdk/lib/fidl/cpp/example.fidl",
            "sdk/lib/fidl/cpp/tests/hlcpp_conversion/fidl/protocols.test.fidl",
            "sdk/lib/fidl/cpp/wire/tests/integration/protocol.test.fidl",
            "sdk/lib/fidl_driver/example.fidl",
            "sdk/lib/fidl_driver/tests/transport/transport.test.fidl",
            "sdk/testing/fidl/frobinator.test.fidl",
            "sdk/testing/fidl/protocols_tests/unknown_interactions.test.fidl",
            "src/devices/tests/driver-runtime/test.fidl",
            "src/devices/tools/fidlgen_banjo/tests/fidl/alias.test.fidl",
            "src/lib/fidl/c/coding_tables_tests/coding_tables.test.fidl",
            "src/lib/fidl/c/walker_tests/messages.test.fidl",
            "src/lib/fidl/rust/external_tests/handle_rights.test.fidl",
            "src/lib/fidl/rust/fidl/example.fidl",
            "src/lib/fidl_codec/testdata/types.test.fidl",
            "src/sys/component_manager/src/main.rs",
            "src/sys/lib/routing/fidl/route_validator.fidl",
            "src/tests/benchmarks/fidl/benchmark_suite/"
            "bool_array.gen.test.fidl",
            "src/tests/fidl/conformance_suite/bits_flexible.test.fidl",
            "src/tests/fidl/dynsuite/client_suite/fidl/clientsuite.test.fidl",
            "tools/fidl/fidlc/testdata/bits.test.fidl",
            "tools/fidl/fidlc/tests/fidl/bad/fi-0001.noformat.test.fidl",
            "tools/fidl/fidlgen_python/tests/fidl/test.python.reserved/"
            "reserved.test.fidl",
            "tools/fidl/fidlgen_rust_next/benchmark/benchmark.test.fidl",
            "tools/fidl/fidlgen_rust_next/examples/calculator/calculator.fidl",
            "tools/fidl/measure-tape/testdata/measuretape.test.fidl",
            "zircon/tools/zither/testdata/bits/bits.test.fidl",
            "zircon/vdso/vmo.fidl",
        ]
        fidl_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, fidl_files, root, project="fuchsia"
            )
        }
        self.assertEqual(
            fidl_resolved.get(fidl_style_skill),
            [
                "sdk/fidl/fuchsia.settings/light.fidl",
                "sdk/lib/fidl/cpp/example.fidl",
                "sdk/lib/fidl_driver/example.fidl",
                "src/devices/tests/driver-runtime/test.fidl",
                "src/lib/fidl/rust/fidl/example.fidl",
                "src/sys/lib/routing/fidl/route_validator.fidl",
                "tools/fidl/fidlgen_rust_next/examples/calculator/"
                "calculator.fidl",
            ],
        )
        self.assertFalse(
            os.path.islink(os.path.join(root, fidl_style_skill)),
            msg=f"CRACS skill path must not be a symlink: {fidl_style_skill}",
        )
        self.assertTrue(
            os.path.isfile(os.path.join(root, fidl_style_skill)),
            msg=f"missing resolved skill: {fidl_style_skill}",
        )
        vendor_fidl_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text,
                ["sdk/fidl/fuchsia.vendor.example/example.fidl"],
                root,
                project="vendor/google",
            )
        }
        self.assertNotIn(fidl_style_skill, vendor_fidl_resolved)

        shutdown_reason_skill = (
            "src/developer/forensics/.agents/skills/add-shutdown-reason/"
            "SKILL.md"
        )
        self.assertFalse(
            os.path.islink(os.path.join(root, shutdown_reason_skill)),
            msg=(
                "CRACS skill path must not be a symlink: "
                f"{shutdown_reason_skill}"
            ),
        )
        self.assertTrue(
            os.path.isfile(os.path.join(root, shutdown_reason_skill)),
            msg=f"missing resolved skill: {shutdown_reason_skill}",
        )
        shutdown_reason_files = (
            "sdk/fidl/fuchsia.feedback/other.fidl",
            "sdk/fidl/fuchsia.feedback/last_reboot_info.fidl",
            "sdk/fidl/fuchsia.hardware.power.statecontrol/other.fidl",
            "sdk/fidl/fuchsia.hardware.power.statecontrol/shutdown_reason.fidl",
            "src/developer/forensics/other/foo.cc",
            "src/developer/forensics/feedback/reboot_log/foo.cc",
            "src/developer/forensics/feedback/reboot_log/tests/foo_unittest.cc",
        )
        shutdown_reason_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, shutdown_reason_files, root, project="fuchsia"
            )
        }
        self.assertSequenceEqual(
            shutdown_reason_resolved.get(shutdown_reason_skill, ()),
            (
                "sdk/fidl/fuchsia.feedback/last_reboot_info.fidl",
                "sdk/fidl/fuchsia.hardware.power.statecontrol/"
                "shutdown_reason.fidl",
                "src/developer/forensics/feedback/reboot_log/foo.cc",
                "src/developer/forensics/feedback/reboot_log/tests/"
                "foo_unittest.cc",
            ),
        )
        vendor_shutdown_reason_resolved = {
            os.path.relpath(r["skill_path"], root): r["files"]
            for r in resolve_skills.resolve(
                text, shutdown_reason_files, root, project="vendor/google"
            )
        }
        self.assertNotIn(shutdown_reason_skill, vendor_shutdown_reason_resolved)

    def test_filter_skipped_files_defaults_and_custom(self):
        retained, skipped = resolve_skills.filter_skipped_files(
            [
                "Cargo.lock",
                "third_party/rust_crates/Cargo.lock",
                "src/lib/depfile/src/depfile.rs",
                "src/lib/fsl/socket/socket_stats.pb.h",
                "tools/fidl/foo.golden",
                "docs/images/diagram.png",
                "out/default/args.gn",
                "src/developer/ffx/test_data/out/config.json",
                "docs/README.md",
            ],
            resolve_skills.DEFAULT_SKIP_GLOBS,
        )
        self.assertEqual(
            retained,
            [
                "src/lib/depfile/src/depfile.rs",
                "src/developer/ffx/test_data/out/config.json",
                "docs/README.md",
            ],
        )
        self.assertEqual(
            skipped,
            [
                "Cargo.lock",
                "third_party/rust_crates/Cargo.lock",
                "src/lib/fsl/socket/socket_stats.pb.h",
                "tools/fidl/foo.golden",
                "docs/images/diagram.png",
                "out/default/args.gn",
            ],
        )

    def test_main_envelope_and_skip_flags(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root)
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(
                io.StringIO()
            ):
                resolve_skills.main(
                    [
                        f"--repo_root={root}",
                        "--files=/src/lib/foo.rs,Cargo.lock,docs/ignore.md,"
                        "docs/slash.md",
                        "--project=fuchsia",
                        "--skip_globs=docs/ignore.md, //docs/slash.md",
                        "--output_format=envelope",
                    ]
                )
            envelope = json.loads(out.getvalue())
            self.assertEqual(envelope["retained_files"], ["src/lib/foo.rs"])
            self.assertEqual(
                envelope["skipped_files"],
                ["Cargo.lock", "docs/ignore.md", "docs/slash.md"],
            )
            self.assertEqual(
                [
                    os.path.relpath(t["skill_path"], root)
                    for t in envelope["tasks"]
                ],
                [".agents/skills/rust_best_practices/SKILL.md"],
            )

    def test_main_no_default_skips(self):
        with tempfile.TemporaryDirectory() as root:
            self._write_tree(root)
            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(
                io.StringIO()
            ):
                resolve_skills.main(
                    [
                        f"--repo_root={root}",
                        "--files=Cargo.lock",
                        "--no_default_skips",
                        "--output_format=envelope",
                    ]
                )
            envelope = json.loads(out.getvalue())
            self.assertEqual(envelope["retained_files"], ["Cargo.lock"])
            self.assertEqual(envelope["skipped_files"], [])

    def test_main_nested_jiri_project_envelope(self):
        nested_config = r"""
configs: {
  id: "fuchsia-only"
  skills: "fuchsia-only"
  include_filters: {
    project: "fuchsia"
    path_regex: ".*\\.rs"
  }
}
configs: {
  id: "vendor-only"
  skills: "vendor-only"
  include_filters: {
    project: "vendor/google"
    path_regex: ".*\\.rs"
  }
}
configs: {
  id: "shared"
  skills: "shared-rust"
  include_filters: {
    path_regex: ".*\\.rs"
  }
}
"""
        with tempfile.TemporaryDirectory() as root:
            config_path = os.path.join(root, resolve_skills.CONFIG)
            os.makedirs(os.path.dirname(config_path), exist_ok=True)
            with open(config_path, "w", encoding="utf-8") as f:
                f.write(nested_config)
            for skill in ("fuchsia-only", "vendor-only", "shared-rust"):
                skill_path = os.path.join(
                    root, ".agents", "skills", skill, "SKILL.md"
                )
                os.makedirs(os.path.dirname(skill_path), exist_ok=True)
                with open(skill_path, "w", encoding="utf-8") as f:
                    f.write("---\nname: " + skill + "\n---\n")

            out = io.StringIO()
            with contextlib.redirect_stdout(out), contextlib.redirect_stderr(
                io.StringIO()
            ):
                resolve_skills.main(
                    [
                        f"--repo_root={root}",
                        "--files=src/foo.rs,src/bar.cc,Cargo.lock",
                        "--project=third_party/example",
                        "--output_format=envelope",
                    ]
                )
            envelope = json.loads(out.getvalue())
            self.assertEqual(
                envelope["retained_files"], ["src/foo.rs", "src/bar.cc"]
            )
            self.assertEqual(envelope["skipped_files"], ["Cargo.lock"])
            self.assertEqual(
                [
                    {
                        "skill_path": os.path.relpath(t["skill_path"], root),
                        "files": t["files"],
                    }
                    for t in envelope["tasks"]
                ],
                [
                    {
                        "skill_path": ".agents/skills/shared-rust/SKILL.md",
                        "files": ["src/foo.rs"],
                    }
                ],
            )

    def test_empty_filter_matches_nothing(self):
        self.assertFalse(
            resolve_skills._filter_matches({}, "src/lib/foo.rs", "fuchsia")
        )
        empty_include_cfg = r"""
configs: {
  id: "empty-include"
  skills: "rust_best_practices"
  include_filters: {}
}
"""
        self.assertEqual(
            resolve_skills.resolve(empty_include_cfg, ["src/lib/foo.rs"], ROOT),
            [],
        )
        empty_exclude_cfg = r"""
configs: {
  id: "empty-exclude"
  skills: "rust_best_practices"
  include_filters: {
    project: "fuchsia"
    path_regex: ".*\\.rs"
  }
  exclude_filters: {}
}
"""
        self.assertEqual(
            resolve_skills.resolve(empty_exclude_cfg, ["src/lib/foo.rs"], ROOT),
            [
                {
                    "skill_path": (
                        "/repo/.agents/skills/rust_best_practices/SKILL.md"
                    ),
                    "files": ["src/lib/foo.rs"],
                }
            ],
        )

    def test_skill_file_normalizes_trailing_slashes(self):
        self.assertEqual(
            resolve_skills.skill_file("foo/", ROOT),
            "/repo/.agents/skills/foo/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("  ./foo/  ", ROOT),
            "/repo/foo/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file(".//foo", ROOT),
            "/repo/foo/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("./src/devices/skills/foo/", ROOT),
            "/repo/src/devices/skills/foo/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("./docs/skills/x/SKILL.md/", ROOT),
            "/repo/docs/skills/x/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("./SKILL.md", ROOT),
            "/repo/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("SKILL.md", ROOT),
            "/repo/.agents/skills/SKILL.md/SKILL.md",
        )
        self.assertEqual(
            resolve_skills.skill_file("foo..bar", ROOT),
            "/repo/.agents/skills/foo..bar/SKILL.md",
        )

    def test_skill_file_rejects_empty_and_escaping_paths(self):
        for bad in (
            "",
            "   ",
            ".",
            "./",
            "/",
            "..",
            "../outside",
            "a/../b",
            "a/../../outside",
            "/etc/passwd",
        ):
            with self.subTest(skill=bad):
                with self.assertRaises(ValueError):
                    resolve_skills.skill_file(bad, ROOT)

        with tempfile.TemporaryDirectory() as outer:
            repo = os.path.join(outer, "repo")
            outside = os.path.join(outer, "outside")
            sibling = os.path.join(outer, "repo-outside")
            skills_dir = os.path.join(repo, ".agents", "skills")
            in_repo_target = os.path.join(
                repo,
                "build",
                "bazel",
                ".agents",
                "skills",
                "fuchsia-bazel-guidelines",
            )
            os.makedirs(skills_dir)
            os.makedirs(outside)
            os.makedirs(sibling)
            os.makedirs(in_repo_target)
            os.symlink(outside, os.path.join(skills_dir, "escape"))
            os.symlink(sibling, os.path.join(skills_dir, "sibling-escape"))
            os.symlink(
                in_repo_target,
                os.path.join(skills_dir, "fuchsia-bazel-guidelines"),
            )
            with self.assertRaises(ValueError):
                resolve_skills.skill_file("escape", repo)
            with self.assertRaises(ValueError):
                resolve_skills.skill_file("sibling-escape", repo)
            self.assertEqual(
                resolve_skills.skill_file("fuchsia-bazel-guidelines", repo),
                os.path.join(
                    skills_dir, "fuchsia-bazel-guidelines", "SKILL.md"
                ),
            )


if __name__ == "__main__":
    unittest.main()
