#!/usr/bin/env python3
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from build.bazel.scripts import minimal_workspace, remote_services_utils
from build.rbe import rbe_profile


class MainTests(unittest.TestCase):
    def test_generate(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            topdir = td_path / "topdir"
            fuchsia_dir = td_path / "fuchsia"
            bazel_bin = td_path / "bazel_bin"
            bazel_bin.touch()

            # Create mock source directory tree expected by minimal_workspace
            (
                fuchsia_dir
                / "third_party"
                / "bazel_vendor"
                / "fuchsia_in_tree"
                / "bazel_skylib+"
            ).mkdir(parents=True)
            (fuchsia_dir / "LICENSE").touch()
            profiles_dir = fuchsia_dir / "build" / "rbe" / "profiles"
            profiles_dir.mkdir(parents=True)
            (profiles_dir / "default.json").write_text(
                json.dumps(
                    {
                        "rbe_instance": "projects/fake/instances/default",
                        "remote_exec_root": "/b/f/w",
                        "container_image": "docker://gcr.io/fake/image",
                        "worker_pools": {
                            "default": "Pool=default",
                            "large": "Pool=large",
                        },
                        "os_family": "Linux",
                        "auth_type": "google",
                    }
                ),
                encoding="utf-8",
            )

            ambient_env = rbe_profile.fake(
                remote_exec_root="/ambient/should-be-ignored"
            ).to_env_dict()
            with (
                mock.patch.dict("os.environ", ambient_env, clear=False),
                mock.patch.object(
                    remote_services_utils,
                    "generate_remote_services_bazelrc",
                    autospec=True,
                    return_value=set(),
                ) as mock_remote_services,
            ):
                status = minimal_workspace.main(
                    (
                        f"--topdir={topdir}",
                        f"--fuchsia-dir={fuchsia_dir}",
                        f"--bazel-bin={bazel_bin}",
                    ),
                    env={},
                )

            self.assertEqual(status, 0)
            mock_remote_services.assert_called_once()
            self.assertEqual(
                mock_remote_services.call_args.kwargs["environ"], {}
            )
            self.assertTrue((topdir / "bazel").is_symlink())
            self.assertTrue(
                (
                    topdir
                    / "workspace"
                    / "fuchsia_build_generated"
                    / "args.json"
                ).is_file()
            )

            self.assertEqual(
                (topdir / "workspace" / "expect_pwd_pattern.txt").read_text(),
                "/b/f/w\n",
            )
            check_pwd_link = topdir / "workspace" / "check_pwd.sh"
            self.assertTrue(check_pwd_link.is_symlink())
            self.assertEqual(
                check_pwd_link.readlink().name,
                "minimal_workspace_check_pwd.sh",
            )

            bazelrc_path = topdir / "workspace" / ".bazelrc"
            self.assertTrue(bazelrc_path.is_file())
            bazelrc_content = bazelrc_path.read_text()
            self.assertIn("import remote_services.bazelrc", bazelrc_content)
            self.assertIn(
                "--platforms=//build/bazel/platforms:common", bazelrc_content
            )
            self.assertIn(
                "--host_platform=//build/bazel/platforms:host", bazelrc_content
            )

            custom_env = rbe_profile.fake(
                remote_exec_root="/tmp/buildbox-*"
            ).to_env_dict()
            with mock.patch.object(
                remote_services_utils,
                "generate_remote_services_bazelrc",
                autospec=True,
                return_value=set(),
            ) as mock_custom_services:
                status = minimal_workspace.main(
                    (
                        f"--topdir={topdir}",
                        f"--fuchsia-dir={fuchsia_dir}",
                        f"--bazel-bin={bazel_bin}",
                    ),
                    env=custom_env,
                )
            self.assertEqual(status, 0)
            self.assertEqual(
                mock_custom_services.call_args.kwargs["environ"], custom_env
            )
            self.assertEqual(
                (topdir / "workspace" / "expect_pwd_pattern.txt").read_text(),
                "/tmp/buildbox-*\n",
            )


class CheckPwdScriptTest(unittest.TestCase):
    def test_pattern_matching(self) -> None:
        script = (
            Path(__file__).resolve().parent / "minimal_workspace_check_pwd.sh"
        )
        cases = (
            ("/b/f/w", "/b/f/w", True),
            ("/b/f/w", "/local/dir", False),
            ("/tmp/buildbox-*", "/tmp/buildbox-123", True),
            ("/tmp/buildbox-*", "/tmp/buildbox-123/sub", False),
            ("/", "/", True),
            ("/", "/worker", False),
            ("/*", "/worker", True),
            ("/*", "/", False),
            ("/*", "/a/b", False),
            ("/b/f/w", "", False),
        )
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            pat_file = td_path / "pat.txt"
            actual_file = td_path / "actual.txt"
            for pat, actual, expected_ok in cases:
                with self.subTest(pat=pat, actual=actual):
                    pat_file.write_text(f"{pat}\n", encoding="utf-8")
                    actual_file.write_text(
                        f"{actual}\n" if actual else "", encoding="utf-8"
                    )
                    res = subprocess.run(
                        (str(script), str(pat_file), str(actual_file)),
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    if expected_ok:
                        self.assertEqual(res.returncode, 0, msg=res.stderr)
                    else:
                        self.assertEqual(res.returncode, 1)
                        self.assertIn(f"expected pattern: {pat}", res.stderr)
                        self.assertIn(f"actual pwd: {actual}", res.stderr)


if __name__ == "__main__":
    unittest.main()
