#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for rsninja.py."""

import contextlib
import io
import unittest
from pathlib import Path
from unittest import mock

from build.resultstore import related_invocations as rel_inv
from build.resultstore import rs_profile, rsninja


class PrepareNinjaInvocationTest(unittest.TestCase):
    def test_top_level_fx_build(self) -> None:
        environ = {
            "FX_BUILD_UUID": "fake-fx-uuid-1",
            "RS_results_url": "http://go/fake-rs",
        }
        cmd, child_env = rsninja.prepare_ninja_invocation(
            wrapper="/path/to/rs-ninja.sh",
            ninja_bin="/path/to/ninja",
            ninja_args=["-C", "out/default", "target"],
            environ=environ,
        )

        self.assertEqual(
            cmd,
            [
                "/path/to/rs-ninja.sh",
                "/path/to/ninja",
                "--bes_metadata=FX_BUILD_UUID=fake-fx-uuid-1",
                "--bes_metadata=SIBLING_BUILDS_LINK=http://go/fake-rs/?q=FX_BUILD_UUID:fake-fx-uuid-1",
                "--bes_metadata=SUB_BUILDS_LINK=http://go/fake-rs/?q=PARENT_BUILD_ID:fake-fx-uuid-1",
                "-C",
                "out/default",
                "target",
            ],
        )

        linkage = rel_inv.resolve(environ)
        self.assertEqual(child_env["NINJA_BUILD_ID"], "fake-fx-uuid-1")
        self.assertLessEqual(linkage.child_env.items(), child_env.items())

    def test_sub_build(self) -> None:
        environ = {
            "RESULTSTORE_PARENT_BUILD_ID": "fake-parent-id",
            "RESULTSTORE_PARENT_BUILD_LINK": "http://go/fake-rs/fake-parent-id",
            "RESULTSTORE_SIBLING_BUILDS_LINK": "http://go/fake-rs/?q=PARENT_BUILD_ID:fake-parent-id",
            "RS_results_url": "http://go/fake-rs",
        }
        cmd, child_env = rsninja.prepare_ninja_invocation(
            wrapper="/path/to/rs-ninja.sh",
            ninja_bin="/path/to/ninja",
            ninja_args=["target"],
            environ=environ,
        )

        sub_build_id = child_env["NINJA_BUILD_ID"]
        self.assertNotEqual(sub_build_id, "fake-parent-id")
        self.assertEqual(
            cmd,
            [
                "/path/to/rs-ninja.sh",
                "/path/to/ninja",
                "--bes_metadata=PARENT_BUILD_ID=fake-parent-id",
                "--bes_metadata=PARENT_BUILD_LINK=http://go/fake-rs/fake-parent-id",
                "--bes_metadata=SIBLING_BUILDS_LINK=http://go/fake-rs/?q=PARENT_BUILD_ID:fake-parent-id",
                f"--bes_metadata=SUB_BUILDS_LINK=http://go/fake-rs/?q=PARENT_BUILD_ID:{sub_build_id}",
                "target",
            ],
        )

        # Sub-build gets its own new UUID for NINJA_BUILD_ID
        linkage = rel_inv.resolve(environ, invocation_id=sub_build_id)
        self.assertLessEqual(linkage.child_env.items(), child_env.items())

    def test_parent_action_lineage(self) -> None:
        lineage = rel_inv.ParentLineage(
            parent_invocation_id="fake-parent-id",
            parent_action_id="obj/subbuild.stamp",
        )
        environ = {
            rel_inv.ENV_RESULTS_URL: "http://go/fake-rs",
            **lineage.to_environ(),
        }
        cmd, child_env = rsninja.prepare_ninja_invocation(
            wrapper="/path/to/rs-ninja.sh",
            ninja_bin="/path/to/ninja",
            ninja_args=["target"],
            environ=environ,
        )

        child_lineage = rel_inv.ParentLineage.from_environ(child_env)
        self.assertIsNone(child_lineage.parent_action_id)

    @mock.patch.object(rs_profile, "load_if_present", autospec=True)
    def test_fallback_to_rs_profile_when_results_url_missing(
        self, mock_load: mock.MagicMock
    ) -> None:
        mock_load.return_value = rs_profile.fake(
            results_url="http://go/profile-rs"
        )
        environ = {
            "FX_BUILD_UUID": "fake-fx-uuid-2",
        }
        cmd, child_env = rsninja.prepare_ninja_invocation(
            wrapper="/path/to/rs-ninja.sh",
            ninja_bin="/path/to/ninja",
            ninja_args=["target"],
            environ=environ,
            fuchsia_dir=Path("/fake/fuchsia"),
        )
        linkage = rel_inv.resolve(environ, results_url="http://go/profile-rs")
        self.assertLessEqual(linkage.child_env.items(), child_env.items())

    @mock.patch.object(rs_profile, "load_if_present", autospec=True)
    def test_empty_results_url_from_headless_profile_succeeds(
        self, mock_load: mock.MagicMock
    ) -> None:
        mock_load.return_value = rs_profile.fake(
            results_url="",
            auth_type="none",
        )
        environ = {
            "RSPROXY_FIFO": "/tmp/fake-fifo",
            "FX_BUILD_UUID": "fake-fx-uuid-3",
        }
        cmd, child_env = rsninja.prepare_ninja_invocation(
            wrapper="/path/to/rs-ninja.sh",
            ninja_bin="/path/to/ninja",
            ninja_args=["target"],
            environ=environ,
            fuchsia_dir=Path("/fake/fuchsia"),
        )
        self.assertEqual(child_env["RS_results_url"], "")
        self.assertEqual(child_env["NINJA_BUILD_ID"], "fake-fx-uuid-3")
        self.assertIn("--bes_metadata=FX_BUILD_UUID=fake-fx-uuid-3", cmd)
        self.assertFalse(any("SIBLING_BUILDS_LINK" in arg for arg in cmd))

    @mock.patch.object(rs_profile, "load_if_present", autospec=True)
    def test_missing_results_url_with_rsproxy_fifo_raises(
        self, mock_load: mock.MagicMock
    ) -> None:
        mock_load.return_value = None
        environ = {
            "RSPROXY_FIFO": "/tmp/fake-fifo",
            "FX_BUILD_UUID": "fake-fx-uuid-2",
        }
        with self.assertRaises(RuntimeError) as cm:
            rsninja.prepare_ninja_invocation(
                wrapper="/path/to/rs-ninja.sh",
                ninja_bin="/path/to/ninja",
                ninja_args=["target"],
                environ=environ,
                fuchsia_dir=Path("/fake/fuchsia"),
            )
        self.assertIn("Unable to determine ResultStore URL", str(cm.exception))

    @mock.patch.object(rs_profile, "load_if_present", autospec=True)
    def test_malformed_profile_error_propagates(
        self, mock_load: mock.MagicMock
    ) -> None:
        mock_load.side_effect = ValueError("Unknown ResultStore profile 'typo'")
        environ = {
            "RSPROXY_FIFO": "/tmp/fake-fifo",
            "FX_BUILD_UUID": "fake-fx-uuid-2",
        }
        with self.assertRaisesRegex(
            ValueError, "Unknown ResultStore profile 'typo'"
        ):
            rsninja.prepare_ninja_invocation(
                wrapper="/path/to/rs-ninja.sh",
                ninja_bin="/path/to/ninja",
                ninja_args=["target"],
                environ=environ,
                fuchsia_dir=Path("/fake/fuchsia"),
            )

        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            rc = rsninja.main(
                [
                    "--wrapper=/path/to/rs-ninja.sh",
                    "--ninja-bin=/path/to/ninja",
                    "--",
                    "target",
                ],
                environ,
            )
        self.assertEqual(rc, 1)
        self.assertIn(
            "Unknown ResultStore profile 'typo'",
            stderr_buf.getvalue(),
        )


class MainTest(unittest.TestCase):
    @mock.patch.object(rsninja, "os", autospec=True, spec_set=True)
    def test_main_execs_ninja_wrapper(self, mock_os: mock.MagicMock) -> None:
        rsninja.main(
            [
                "--wrapper=/path/to/rs-ninja.sh",
                "--ninja-bin=/path/to/ninja",
                "--",
                "-C",
                "out/default",
                "target",
            ],
            {"RS_results_url": "http://go/fake-rs"},
        )
        mock_os.execvpe.assert_called_once()
        cmd = mock_os.execvpe.call_args[0][1]
        self.assertSequenceEqual(
            cmd[:2], ["/path/to/rs-ninja.sh", "/path/to/ninja"]
        )


if __name__ == "__main__":
    unittest.main()
