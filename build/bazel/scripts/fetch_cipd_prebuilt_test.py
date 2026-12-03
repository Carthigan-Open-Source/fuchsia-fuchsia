#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for fetch_cipd_prebuilt.py."""

import contextlib
import stat
import tempfile
import unittest
from pathlib import Path

from build.bazel.scripts import fetch_cipd_prebuilt


class FetchCipdPrebuiltTest(unittest.TestCase):
    def setUp(self) -> None:
        self._temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self._temp_dir.name)
        self.fuchsia_dir = self.root / "fuchsia"
        (self.fuchsia_dir / ".jiri_root").mkdir(parents=True, exist_ok=True)
        self.jiri_bin = (
            self.fuchsia_dir / "prebuilt" / "tools" / "jiri" / "jiri"
        )
        self.jiri_bin.parent.mkdir(parents=True, exist_ok=True)
        self.args_log = self.root / "jiri_args.txt"
        self._write_fake_jiri(exit_code=0)

    def tearDown(self) -> None:
        self._temp_dir.cleanup()

    def _write_fake_jiri(
        self, exit_code: int = 0, target: Path | None = None
    ) -> None:
        jiri_path = target if target is not None else self.jiri_bin
        jiri_path.parent.mkdir(parents=True, exist_ok=True)
        script = f"""#!/bin/sh
echo "$@" > "{self.args_log}"
exit {exit_code}
"""
        jiri_path.write_text(script)
        jiri_path.chmod(
            jiri_path.stat().st_mode
            | stat.S_IXUSR
            | stat.S_IXGRP
            | stat.S_IXOTH
        )

    def test_single_file_output(self) -> None:
        prebuilt_file = self.fuchsia_dir / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")

        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                "//prebuilt/foo/bar.bin",
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self.args_log.read_text().strip(),
            "fetch-package prebuilt/foo/bar.bin",
        )
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.read_text(), "binary-content")

    def test_fuchsia_dir_from_env(self) -> None:
        prebuilt_file = self.fuchsia_dir / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")

        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--path",
                str(Path("prebuilt") / "foo" / "bar.bin"),
                "--output-file",
                str(out_file),
            ],
            {"FUCHSIA_DIR": str(self.fuchsia_dir)},
        )
        self.assertEqual(rc, 0)
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.read_text(), "binary-content")

    def test_directory_output(self) -> None:
        prebuilt_dir = self.fuchsia_dir / "prebuilt" / "drivers" / "bundle"
        (prebuilt_dir / "sub").mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "config.json").write_text('{"name": "bundle"}')
        (prebuilt_dir / "sub" / "driver.far").write_text("far-data")
        (prebuilt_dir / "sub" / "driver_link.far").symlink_to("driver.far")

        out_dir = self.root / "bazel-out" / "bundle"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                "prebuilt/drivers/bundle",
                "--output-dir",
                str(out_dir),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self.args_log.read_text().strip(),
            "fetch-package prebuilt/drivers/bundle",
        )
        self.assertTrue((out_dir / "config.json").is_file())
        self.assertEqual(
            (out_dir / "config.json").read_text(), '{"name": "bundle"}'
        )
        self.assertEqual(
            (out_dir / "sub" / "driver.far").read_text(), "far-data"
        )
        self.assertTrue((out_dir / "sub" / "driver_link.far").is_symlink())
        self.assertEqual(
            (out_dir / "sub" / "driver_link.far").readlink(),
            Path("driver.far"),
        )

    def test_directory_output_dereferences_external_symlinks(self) -> None:
        # Simulate CIPD `install_mode=symlink` where entries under `prebuilt/`
        # are relative symlinks pointing into `<fuchsia_dir>/.cipd/pkgs/...`.
        cipd_pkg_dir = self.fuchsia_dir / ".cipd" / "pkgs" / "0" / "abc123"
        (cipd_pkg_dir / "nested").mkdir(parents=True, exist_ok=True)
        wheel_target = cipd_pkg_dir / "pkg-1.0.whl"
        wheel_target.write_text("wheel-bytes")
        (cipd_pkg_dir / "nested" / "data.txt").write_text("nested-data")
        (cipd_pkg_dir / "nested" / "data_link.txt").symlink_to("data.txt")

        prebuilt_dir = (
            self.fuchsia_dir / "prebuilt" / "third_party" / "wheel-pkg"
        )
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "pkg-1.0.whl").symlink_to(
            "../../../.cipd/pkgs/0/abc123/pkg-1.0.whl"
        )
        (prebuilt_dir / "nested").symlink_to(
            "../../../.cipd/pkgs/0/abc123/nested"
        )

        out_dir = self.root / "bazel-out" / "deep" / "path" / "wheel-pkg"
        rc = fetch_cipd_prebuilt.main(
            (
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "third_party" / "wheel-pkg"),
                "--output-dir",
                str(out_dir),
            ),
            {},
        )
        self.assertEqual(rc, 0)
        out_wheel = out_dir / "pkg-1.0.whl"
        self.assertFalse(out_wheel.is_symlink())
        self.assertTrue(out_wheel.is_file())
        self.assertEqual(out_wheel.read_text(), "wheel-bytes")
        out_nested = out_dir / "nested"
        self.assertFalse(out_nested.is_symlink())
        self.assertEqual((out_nested / "data.txt").read_text(), "nested-data")
        self.assertTrue((out_nested / "data_link.txt").is_symlink())
        self.assertEqual(
            (out_nested / "data_link.txt").readlink(), Path("data.txt")
        )

    def test_single_file_output_allows_jiri_packages_cipd_symlink(
        self,
    ) -> None:
        # Simulate Jiri's `.jiri_root/packages/.cipd/pkgs/...` symlink store.
        cipd_target = (
            self.fuchsia_dir
            / ".jiri_root"
            / "packages"
            / ".cipd"
            / "pkgs"
            / "222"
            / "abc123"
            / "system.img"
        )
        cipd_target.parent.mkdir(parents=True, exist_ok=True)
        cipd_target.write_text("img-bytes")

        prebuilt_file = self.fuchsia_dir / "prebuilt" / "starnix" / "system.img"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.symlink_to(
            "../../.jiri_root/packages/.cipd/pkgs/222/abc123/system.img"
        )

        out_file = self.root / "bazel-out" / "system.img"
        rc = fetch_cipd_prebuilt.main(
            (
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "starnix" / "system.img"),
                "--output-file",
                str(out_file),
            ),
            {},
        )
        self.assertEqual(rc, 0)
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.read_text(), "img-bytes")

    def test_directory_output_rejects_symlink_outside_allowed_roots(
        self,
    ) -> None:
        secret_file = self.root / "outside_secret.txt"
        secret_file.write_text("do-not-exfiltrate")

        prebuilt_dir = (
            self.fuchsia_dir / "prebuilt" / "third_party" / "malicious-pkg"
        )
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "escape.txt").symlink_to(secret_file)

        out_dir = self.root / "bazel-out" / "malicious-pkg"
        rc = fetch_cipd_prebuilt.main(
            (
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "third_party" / "malicious-pkg"),
                "--output-dir",
                str(out_dir),
            ),
            {},
        )
        self.assertEqual(rc, 1)
        self.assertFalse((out_dir / "escape.txt").exists())

    def test_directory_output_rejects_circular_symlinks(self) -> None:
        cipd_base = self.fuchsia_dir / ".cipd" / "pkgs" / "0"
        dir_a = cipd_base / "dir_a"
        dir_b = cipd_base / "dir_b"
        dir_a.mkdir(parents=True, exist_ok=True)
        dir_b.mkdir(parents=True, exist_ok=True)
        (dir_a / "to_b").symlink_to("../dir_b")
        (dir_b / "to_a").symlink_to("../dir_a")

        prebuilt_dir = (
            self.fuchsia_dir / "prebuilt" / "third_party" / "cycle-pkg"
        )
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "entry").symlink_to("../../../.cipd/pkgs/0/dir_a")

        out_dir = self.root / "bazel-out" / "cycle-pkg"
        rc = fetch_cipd_prebuilt.main(
            (
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "third_party" / "cycle-pkg"),
                "--output-dir",
                str(out_dir),
            ),
            {},
        )
        self.assertEqual(rc, 1)

    def test_single_file_output_rejects_symlink_outside_allowed_roots(
        self,
    ) -> None:
        secret_file = self.root / "outside_secret.txt"
        secret_file.write_text("do-not-exfiltrate")

        prebuilt_file = self.fuchsia_dir / "prebuilt" / "foo" / "escape.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.symlink_to(secret_file)

        out_file = self.root / "bazel-out" / "escape.bin"
        rc = fetch_cipd_prebuilt.main(
            (
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "foo" / "escape.bin"),
                "--output-file",
                str(out_file),
            ),
            {},
        )
        self.assertEqual(rc, 1)
        self.assertFalse(out_file.exists())

    def test_invalid_path_rejected(self) -> None:
        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                "src/not_prebuilt/bar.bin",
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertNotEqual(rc, 0)
        self.assertFalse(self.args_log.exists())

    def test_jiri_failure_propagated(self) -> None:
        self._write_fake_jiri(exit_code=2)
        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                "prebuilt/foo/bar.bin",
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 2)
        self.assertFalse(out_file.exists())

    def test_missing_jiri_root(self) -> None:
        empty_dir = self.root / "empty"
        empty_dir.mkdir()
        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(empty_dir),
                "--path",
                "prebuilt/foo/bar.bin",
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 1)

    def test_explicit_jiri_bin(self) -> None:
        self.jiri_bin.unlink()
        custom_jiri = self.root / "execroot" / "jiri"
        self._write_fake_jiri(exit_code=0, target=custom_jiri)

        prebuilt_file = self.fuchsia_dir / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")

        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--jiri-bin",
                str(custom_jiri),
                "--path",
                "//prebuilt/foo/bar.bin",
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self.args_log.read_text().strip(),
            "fetch-package prebuilt/foo/bar.bin",
        )
        self.assertEqual(out_file.read_text(), "binary-content")

    def test_explicit_relative_jiri_bin(self) -> None:
        self.jiri_bin.unlink()
        execroot = self.root / "execroot"
        custom_jiri = execroot / "tools" / "jiri"
        self._write_fake_jiri(exit_code=0, target=custom_jiri)

        prebuilt_file = self.fuchsia_dir / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")

        out_file = self.root / "bazel-out" / "bar.bin"
        with contextlib.chdir(execroot):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--jiri-bin",
                    str(Path("tools") / "jiri"),
                    "--path",
                    str(Path("prebuilt") / "foo" / "bar.bin"),
                    "--output-file",
                    str(out_file),
                ],
                {},
            )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self.args_log.read_text().strip(),
            "fetch-package prebuilt/foo/bar.bin",
        )
        self.assertEqual(out_file.read_text(), "binary-content")

    def test_missing_jiri_bin(self) -> None:
        missing_jiri = self.root / "nonexistent" / "jiri"
        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--jiri-bin",
                str(missing_jiri),
                "--path",
                str(Path("prebuilt") / "foo" / "bar.bin"),
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 1)
        self.assertFalse(self.args_log.exists())


if __name__ == "__main__":
    unittest.main()
