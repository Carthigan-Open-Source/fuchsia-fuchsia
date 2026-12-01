#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for related_invocations.py."""

import unittest

from build.resultstore import related_invocations as rel

_FAKE_RESULTS_URL = "http://go/fake-rs"


class ResolveRelatedInvocationsTest(unittest.TestCase):
    def test_resolve_empty_environ(self) -> None:
        linkage = rel.resolve(
            {},
            results_url=_FAKE_RESULTS_URL,
            invocation_id="fake-invocation-id-1",
        )
        self.assertEqual(linkage.invocation_id, "fake-invocation-id-1")
        self.assertEqual(
            linkage.metadata,
            {
                rel._KEY_SUB_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-invocation-id-1",
            },
        )
        self.assertEqual(
            linkage.child_env,
            {
                rel._ENV_PARENT_BUILD_ID: "fake-invocation-id-1",
                rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
                rel._ENV_PARENT_BUILD_LINK: "http://go/fake-rs/fake-invocation-id-1",
                rel._ENV_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-invocation-id-1",
            },
        )

    def test_resolve_top_level_fx_build_default_id(self) -> None:
        env = {
            rel.ENV_FX_BUILD_UUID: "fake-fx-uuid-1",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env)
        # Automatically resolves invocation_id to FX_BUILD_UUID for top-level fx builds
        self.assertEqual(linkage.invocation_id, "fake-fx-uuid-1")
        self.assertEqual(
            linkage.metadata,
            {
                rel._KEY_FX_BUILD_UUID: "fake-fx-uuid-1",
                rel._KEY_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=FX_BUILD_UUID:fake-fx-uuid-1",
                rel._KEY_SUB_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-fx-uuid-1",
            },
        )
        self.assertEqual(
            linkage.child_env[rel._ENV_PARENT_BUILD_ID], "fake-fx-uuid-1"
        )
        self.assertEqual(
            linkage.child_env[rel._ENV_PARENT_BUILD_LINK],
            "http://go/fake-rs/fake-fx-uuid-1",
        )

    def test_resolve_top_level_fx_build_explicit_id(self) -> None:
        env = {
            rel.ENV_FX_BUILD_UUID: "fake-fx-uuid-1",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="explicit-id-2")
        self.assertEqual(linkage.invocation_id, "explicit-id-2")
        self.assertEqual(
            linkage.metadata,
            {
                rel._KEY_FX_BUILD_UUID: "fake-fx-uuid-1",
                rel._KEY_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=FX_BUILD_UUID:fake-fx-uuid-1",
                rel._KEY_SUB_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:explicit-id-2",
            },
        )

    def test_resolve_top_level_infra_build(self) -> None:
        env = {
            rel.ENV_BUILDBUCKET_ID: "fake-bbid-999",
            rel._ENV_BUILDBUCKET_BUILDER: "fake-builder-name",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="fake-invocation-id-3")
        self.assertEqual(linkage.invocation_id, "fake-invocation-id-3")
        self.assertEqual(
            linkage.metadata,
            {
                rel._KEY_BUILDBUCKET_ID: "fake-bbid-999",
                rel._KEY_BUILDBUCKET_BUILDER: "fake-builder-name",
                rel._KEY_PARENT_BUILD_ID: "fake-bbid-999",
                rel._KEY_PARENT_BUILD_LINK: "http://go/bbid/fake-bbid-999",
                rel._KEY_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=BUILDBUCKET_ID:fake-bbid-999",
                rel._KEY_SUB_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-invocation-id-3",
            },
        )

    def test_resolve_infra_build_with_fx_build_uuid(self) -> None:
        """Verifies that when both BUILDBUCKET_ID and FX_BUILD_UUID are present, BUILDBUCKET_ID is parent_id."""
        env = {
            rel.ENV_FX_BUILD_UUID: "fake-uuid-1",
            rel.ENV_BUILDBUCKET_ID: "fake-bbid-999",
            rel._ENV_BUILDBUCKET_BUILDER: "fake-builder-name",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="fake-inv-1")
        self.assertEqual(linkage.invocation_id, "fake-inv-1")
        self.assertEqual(
            linkage.metadata[rel._KEY_PARENT_BUILD_ID], "fake-bbid-999"
        )
        self.assertEqual(
            linkage.metadata[rel._KEY_PARENT_BUILD_LINK],
            "http://go/bbid/fake-bbid-999",
        )
        self.assertEqual(
            linkage.metadata[rel._KEY_FX_BUILD_UUID], "fake-uuid-1"
        )
        self.assertEqual(
            linkage.metadata[rel._KEY_BUILDBUCKET_BUILDER], "fake-builder-name"
        )

    def test_resolve_led_infra_build(self) -> None:
        env = {
            rel.ENV_BUILDBUCKET_ID: "user/led/12345/+/build.proto",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="fake-invocation-id-4")
        self.assertEqual(
            linkage.metadata[rel._KEY_PARENT_BUILD_LINK],
            "http://go/lucibuild/user/led/12345/+/build.proto",
        )

        # Also test LED ID without the suffix:
        env_no_suffix = {
            rel.ENV_BUILDBUCKET_ID: "user/led/12345",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage_no_suffix = rel.resolve(
            env_no_suffix, invocation_id="fake-invocation-id-5"
        )
        self.assertEqual(
            linkage_no_suffix.metadata[rel._KEY_PARENT_BUILD_LINK],
            "http://go/lucibuild/user/led/12345/+/build.proto",
        )

    def test_resolve_sub_build(self) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "fake-parent-id-888",
            rel._ENV_PARENT_BUILD_LINK: "http://go/fake-rs/fake-parent-id-888",
            rel._ENV_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-parent-id-888",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="fake-child-id-555")
        self.assertEqual(linkage.invocation_id, "fake-child-id-555")
        self.assertEqual(
            linkage.metadata,
            {
                rel._KEY_PARENT_BUILD_ID: "fake-parent-id-888",
                rel._KEY_PARENT_BUILD_LINK: "http://go/fake-rs/fake-parent-id-888",
                rel._KEY_SIBLING_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-parent-id-888",
                rel._KEY_SUB_BUILDS_LINK: "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-child-id-555",
            },
        )

        # Check child environment generated for sub-sub-builds
        self.assertEqual(
            linkage.child_env[rel._ENV_PARENT_BUILD_ID], "fake-child-id-555"
        )
        self.assertEqual(
            linkage.child_env[rel._ENV_PARENT_BUILD_LINK],
            "http://go/fake-rs/fake-child-id-555",
        )
        self.assertEqual(
            linkage.child_env[rel.ENV_RESULTS_URL],
            _FAKE_RESULTS_URL,
        )
        self.assertEqual(
            linkage.child_env[rel._ENV_SIBLING_BUILDS_LINK],
            "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-child-id-555",
        )

    def test_resolve_clears_parent_action_variables(self) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "fake-parent-id-888",
            rel._ENV_PARENT_ACTION_ID: "obj/build/bazel/tests.stamp",
            rel._ENV_PARENT_ACTION_IDS_FILE: "/path/to/parent_actions.txt",
            rel.ENV_RESULTS_URL: _FAKE_RESULTS_URL,
        }
        linkage = rel.resolve(env, invocation_id="child-subbuild-1")
        self.assertEqual(linkage.child_env[rel._ENV_PARENT_ACTION_ID], "")
        self.assertEqual(linkage.child_env[rel._ENV_PARENT_ACTION_IDS_FILE], "")


class ParentLineageTest(unittest.TestCase):
    def test_from_environ(self) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "parent-build-123",
            rel._ENV_PARENT_ACTION_ID: "obj/foo.stamp",
            rel._ENV_PARENT_ACTION_IDS_FILE: "/tmp/actions.txt",
        }
        lineage = rel.ParentLineage.from_environ(env)
        self.assertEqual(lineage.parent_invocation_id, "parent-build-123")
        self.assertEqual(lineage.parent_action_id, "obj/foo.stamp")
        self.assertEqual(lineage.parent_action_ids_file, "/tmp/actions.txt")

    def test_from_empty_environ(self) -> None:
        lineage = rel.ParentLineage.from_environ({})
        self.assertIsNone(lineage.parent_invocation_id)
        self.assertIsNone(lineage.parent_action_id)
        self.assertIsNone(lineage.parent_action_ids_file)
        self.assertSequenceEqual(lineage.to_proxy_cli_options(), ())

    def test_from_environ_normalizes_empty_strings_to_none(self) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "",
            rel._ENV_PARENT_ACTION_ID: "",
            rel._ENV_PARENT_ACTION_IDS_FILE: "",
        }
        lineage = rel.ParentLineage.from_environ(env)
        self.assertIsNone(lineage.parent_invocation_id)
        self.assertIsNone(lineage.parent_action_id)
        self.assertIsNone(lineage.parent_action_ids_file)
        self.assertSequenceEqual(lineage.to_proxy_cli_options(), ())

    def test_to_proxy_cli_options(self) -> None:
        lineage = rel.ParentLineage(
            parent_invocation_id="parent-123",
            parent_action_id="action-456",
            parent_action_ids_file="/path/to/file.txt",
        )
        self.assertSequenceEqual(
            lineage.to_proxy_cli_options(),
            (
                "--parent_invocation_id=parent-123",
                "--parent_action_id=action-456",
                "--parent_action_ids_file=/path/to/file.txt",
            ),
        )

    def test_to_environ_default(self) -> None:
        lineage = rel.ParentLineage(
            parent_invocation_id="parent-123",
            parent_action_id="action-456",
        )
        env = lineage.to_environ()
        self.assertEqual(
            env,
            {
                rel._ENV_PARENT_BUILD_ID: "parent-123",
                rel._ENV_PARENT_ACTION_ID: "action-456",
            },
        )

    def test_to_environ_clear_unset_actions(self) -> None:
        lineage = rel.ParentLineage(
            parent_invocation_id="parent-123",
            parent_action_ids_file="/path/to/file.txt",
        )
        env = lineage.to_environ(clear_unset_actions=True)
        self.assertEqual(
            env,
            {
                rel._ENV_PARENT_BUILD_ID: "parent-123",
                rel._ENV_PARENT_ACTION_ID: "",
                rel._ENV_PARENT_ACTION_IDS_FILE: "/path/to/file.txt",
            },
        )

    def test_sanitize_child_environ_without_child_id(self) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "old-parent-1",
            rel._ENV_PARENT_ACTION_ID: "action-1",
            rel._ENV_PARENT_ACTION_IDS_FILE: "/path/file",
            "OTHER_VAR": "val",
        }
        sanitized = rel.sanitize_child_environ(env)
        self.assertEqual(
            sanitized,
            {
                rel._ENV_PARENT_BUILD_ID: "old-parent-1",
                "OTHER_VAR": "val",
            },
        )

    def test_sanitize_child_environ_updates_parent_id_and_recomputes_links(
        self,
    ) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "old-parent-1",
            rel._ENV_PARENT_ACTION_ID: "action-1",
            rel._ENV_PARENT_ACTION_IDS_FILE: "/path/file",
            rel.ENV_RESULTS_URL: "http://go/results",
            rel._ENV_PARENT_BUILD_LINK: "http://go/results/old-parent-1",
            rel._ENV_SIBLING_BUILDS_LINK: "http://go/results/?q=PARENT_BUILD_ID:old-parent-1",
            "OTHER_VAR": "val",
        }
        sanitized = rel.sanitize_child_environ(
            env, child_invocation_id="new-parent-2"
        )
        self.assertEqual(
            sanitized,
            {
                rel._ENV_PARENT_BUILD_ID: "new-parent-2",
                rel.ENV_RESULTS_URL: "http://go/results",
                rel._ENV_PARENT_BUILD_LINK: "http://go/results/new-parent-2",
                rel._ENV_SIBLING_BUILDS_LINK: "http://go/results/?q=PARENT_BUILD_ID:new-parent-2",
                "OTHER_VAR": "val",
            },
        )

    def test_sanitize_child_environ_clears_stale_links_when_no_results_url(
        self,
    ) -> None:
        env = {
            rel._ENV_PARENT_BUILD_ID: "old-parent-1",
            rel._ENV_PARENT_ACTION_ID: "action-1",
            rel._ENV_PARENT_ACTION_IDS_FILE: "/path/file",
            rel._ENV_PARENT_BUILD_LINK: "http://go/results/old-parent-1",
            rel._ENV_SIBLING_BUILDS_LINK: "http://go/results/?q=PARENT_BUILD_ID:old-parent-1",
            "OTHER_VAR": "val",
        }
        sanitized = rel.sanitize_child_environ(
            env, child_invocation_id="new-parent-2"
        )
        self.assertEqual(
            sanitized,
            {
                rel._ENV_PARENT_BUILD_ID: "new-parent-2",
                "OTHER_VAR": "val",
            },
        )


if __name__ == "__main__":
    unittest.main()
