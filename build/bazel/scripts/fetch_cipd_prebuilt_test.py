#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for fetch_cipd_prebuilt.py."""

import contextlib
import errno
import io
import os
import pwd
import shutil
import signal
import stat
import subprocess
import tempfile
import types
import unittest
from collections.abc import Callable, Mapping, Sequence
from pathlib import Path
from unittest import mock

from build.bazel.scripts import fetch_cipd_prebuilt

_REAL_RMTREE_READONLY = fetch_cipd_prebuilt._rmtree_readonly


def _prebuilt_rel(*parts: str) -> Path:
    return Path("prebuilt", *parts)


def _prebuilt_arg(*parts: str) -> str:
    return f"//{_prebuilt_rel(*parts).as_posix()}"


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
        self,
        exit_code: int = 0,
        fixture_root: Path | None = None,
        target: Path | None = None,
    ) -> None:
        fixture = str(fixture_root) if fixture_root is not None else ""
        jiri_path = target if target is not None else self.jiri_bin
        jiri_path.parent.mkdir(parents=True, exist_ok=True)
        script = f"""#!/bin/sh
printf '%s\\n' "$@" > "{self.args_log}"
out_dir=""
path=""
if [ "$1" = "fetch-package" ]; then
  shift
  if [ "$1" = "-output-dir" ]; then
    out_dir="$2"
    shift 2
  fi
  path="$1"
fi
if [ "{exit_code}" -ne 0 ]; then
  exit {exit_code}
fi
if [ -n "{fixture}" ] && [ -n "$out_dir" ] && [ -n "$path" ]; then
  if [ -d "{fixture}/.cipd" ]; then
    cp -a "{fixture}/.cipd" "$out_dir/.cipd"
  fi
  src="{fixture}/$path"
  dst="$out_dir/$path"
  mkdir -p "$(dirname "$dst")"
  cp -a "$src" "$dst"
fi
exit 0
"""
        jiri_path.write_text(script)
        jiri_path.chmod(
            jiri_path.stat().st_mode
            | stat.S_IXUSR
            | stat.S_IXGRP
            | stat.S_IXOTH
        )

    def test_single_file_output(self) -> None:
        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        prebuilt_file.chmod(0o444)
        self._write_fake_jiri(fixture_root=fixture_root)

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
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(recorded[:2], ["fetch-package", "-output-dir"])
        self.assertEqual(
            recorded[3:], [str(Path("prebuilt") / "foo" / "bar.bin")]
        )
        self.assertFalse(Path(recorded[2]).exists())
        self.assertEqual(Path(recorded[2]).parent, out_file.parent)
        self.assertFalse((self.fuchsia_dir / "prebuilt" / "foo").exists())
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.read_text(), "binary-content")
        self.assertEqual(stat.S_IMODE(out_file.stat().st_mode), 0o444)

    def test_fuchsia_dir_from_env(self) -> None:
        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        self._write_fake_jiri(fixture_root=fixture_root)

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
        fixture_root = self.root / "fixtures"
        prebuilt_dir = fixture_root / "prebuilt" / "drivers" / "bundle"
        (prebuilt_dir / "sub").mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / ".jiri_cache_hash").write_text("root-hash")
        (prebuilt_dir / "config.json").write_text('{"name": "bundle"}')
        (prebuilt_dir / "sub" / ".jiri_cache_hash").write_text("sub-hash")
        (prebuilt_dir / "sub" / "driver.far").write_text("far-data")
        (prebuilt_dir / "sub" / "driver_link.far").symlink_to("driver.far")
        self._write_fake_jiri(fixture_root=fixture_root)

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
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(recorded[:2], ["fetch-package", "-output-dir"])
        self.assertEqual(
            recorded[3:], [str(Path("prebuilt") / "drivers" / "bundle")]
        )
        self.assertFalse(Path(recorded[2]).exists())
        self.assertFalse((out_dir / ".jiri_cache_hash").exists())
        self.assertFalse((out_dir / "sub" / ".jiri_cache_hash").exists())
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
        # are relative symlinks pointing into `<stage_dir>/.cipd/pkgs/...`.
        fixture_root = self.root / "fixtures"
        cipd_pkg_dir = fixture_root / ".cipd" / "pkgs" / "0" / "abc123"
        (cipd_pkg_dir / "nested").mkdir(parents=True, exist_ok=True)
        wheel_target = cipd_pkg_dir / "pkg-1.0.whl"
        wheel_target.write_text("wheel-bytes")
        (cipd_pkg_dir / "nested" / "data.txt").write_text("nested-data")
        (cipd_pkg_dir / "nested" / "data_link.txt").symlink_to("data.txt")

        prebuilt_dir = fixture_root / "prebuilt" / "third_party" / "wheel-pkg"
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "pkg-1.0.whl").symlink_to(
            "../../../.cipd/pkgs/0/abc123/pkg-1.0.whl"
        )
        (prebuilt_dir / "nested").symlink_to(
            "../../../.cipd/pkgs/0/abc123/nested"
        )
        self._write_fake_jiri(fixture_root=fixture_root)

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

        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "starnix" / "system.img"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.symlink_to(cipd_target)
        self._write_fake_jiri(fixture_root=fixture_root)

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

        fixture_root = self.root / "fixtures"
        prebuilt_dir = (
            fixture_root / "prebuilt" / "third_party" / "malicious-pkg"
        )
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "escape.txt").symlink_to(secret_file)
        self._write_fake_jiri(fixture_root=fixture_root)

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

        fixture_root = self.root / "fixtures"
        prebuilt_dir = fixture_root / "prebuilt" / "third_party" / "cycle-pkg"
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "entry").symlink_to(dir_a)
        self._write_fake_jiri(fixture_root=fixture_root)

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

        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "escape.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.symlink_to(secret_file)
        self._write_fake_jiri(fixture_root=fixture_root)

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

    def test_parent_traversal_path_rejected(self) -> None:
        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(Path("prebuilt") / "foo" / ".." / ".." / "etc" / "passwd"),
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
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(recorded[:2], ["fetch-package", "-output-dir"])
        self.assertFalse(Path(recorded[2]).exists())

    def test_rmtree_readonly_preserves_modes_and_symlink_targets(self) -> None:
        external_file = self.root / "external.txt"
        external_file.write_text("keep-readonly")
        external_file.chmod(0o444)

        external_dir = self.root / "external_dir"
        external_dir.mkdir()
        external_dir_file = external_dir / "keep.txt"
        external_dir_file.write_text("keep-dir-content")
        external_dir_file.chmod(0o444)

        hardlinked_output = self.root / "hardlinked_out.txt"
        tree = self.root / "readonly_tree"
        dir_555 = tree / "d555"
        dir_400 = dir_555 / "d400"
        dir_000 = dir_555 / "d000"
        dir_400.mkdir(parents=True)
        dir_000.mkdir(parents=True)

        src_file = dir_555 / "item.bin"
        src_file.write_text("data")
        src_file.chmod(0o444)
        hardlinked_output.hardlink_to(src_file)

        (dir_400 / "inner.txt").write_text("inner")
        (dir_000 / "deep.txt").write_text("deep")
        (dir_555 / "ext_link").symlink_to(external_file)
        (dir_555 / "ext_dir_link").symlink_to(external_dir)

        external_dir.chmod(0o555)
        try:
            dir_000.chmod(0o000)
            dir_400.chmod(0o400)
            dir_555.chmod(0o555)
            tree.chmod(0o555)

            fetch_cipd_prebuilt._rmtree_readonly(tree)
            self.assertFalse(tree.exists())
            self.assertEqual(
                stat.S_IMODE(hardlinked_output.stat().st_mode), 0o444
            )
            self.assertEqual(stat.S_IMODE(external_file.stat().st_mode), 0o444)
            self.assertEqual(stat.S_IMODE(external_dir.stat().st_mode), 0o555)
            self.assertEqual(
                stat.S_IMODE(external_dir_file.stat().st_mode), 0o444
            )
            self.assertEqual(external_dir_file.read_text(), "keep-dir-content")
        finally:
            external_dir.chmod(0o755)

    def test_readonly_stage_dir_cleanup(self) -> None:
        rel_dir = Path("prebuilt") / "foo"
        script = f"""#!/bin/sh
printf '%s\\n' "$@" > "{self.args_log}"
out_dir="$3"
target_dir="$out_dir/{rel_dir}"
mkdir -p "$target_dir"
printf 'payload' > "$target_dir/bar.bin"
chmod 0444 "$target_dir/bar.bin"
chmod 0555 "$target_dir"
"""
        self.jiri_bin.write_text(script)
        self.jiri_bin.chmod(0o755)

        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                str(rel_dir / "bar.bin"),
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        recorded = self.args_log.read_text().splitlines()
        self.assertFalse(Path(recorded[2]).exists())
        self.assertEqual(out_file.read_text(), "payload")
        self.assertEqual(stat.S_IMODE(out_file.stat().st_mode), 0o444)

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
        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        self._write_fake_jiri(
            exit_code=0, fixture_root=fixture_root, target=custom_jiri
        )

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
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(recorded[:2], ["fetch-package", "-output-dir"])
        self.assertEqual(
            recorded[3:], [str(Path("prebuilt") / "foo" / "bar.bin")]
        )
        self.assertFalse(Path(recorded[2]).exists())
        self.assertEqual(out_file.read_text(), "binary-content")

    def test_explicit_relative_jiri_bin(self) -> None:
        self.jiri_bin.unlink()
        execroot = self.root / "execroot"
        custom_jiri = execroot / "tools" / "jiri"
        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        self._write_fake_jiri(
            exit_code=0, fixture_root=fixture_root, target=custom_jiri
        )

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
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(recorded[:2], ["fetch-package", "-output-dir"])
        self.assertEqual(
            recorded[3:], [str(Path("prebuilt") / "foo" / "bar.bin")]
        )
        self.assertFalse(Path(recorded[2]).exists())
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

    @mock.patch.object(subprocess, "Popen", autospec=True)
    @mock.patch.object(fetch_cipd_prebuilt, "_rmtree_readonly", autospec=True)
    def test_sigterm_masks_during_cleanup_and_restores_handler(
        self,
        mock_rmtree: mock.MagicMock,
        mock_popen: mock.MagicMock,
    ) -> None:
        if not hasattr(signal, "SIGTERM"):
            self.skipTest("SIGTERM unavailable on this platform")

        captured_stage_dir: list[Path] = []
        handler_during_wait: list[object] = []
        handler_during_rmtree: list[object] = []
        fake_proc = mock.MagicMock()

        def fake_popen(cmd: Sequence[str], **kwargs: object) -> mock.MagicMock:
            stage_dir = Path(cmd[3])
            captured_stage_dir.append(stage_dir)
            (stage_dir / "marker").write_text("partial")

            def fake_communicate() -> tuple[str, str]:
                os.kill(os.getpid(), signal.SIGTERM)
                return ("", "")

            def fake_wait(timeout: float | None = None) -> int:
                handler_during_wait.append(signal.getsignal(signal.SIGTERM))
                return -signal.SIGTERM

            fake_proc.__enter__.return_value = fake_proc
            fake_proc.__exit__.return_value = False
            fake_proc.communicate.side_effect = fake_communicate
            fake_proc.wait.side_effect = fake_wait
            return fake_proc

        def spy_rmtree(path: Path) -> None:
            handler_during_rmtree.append(signal.getsignal(signal.SIGTERM))
            _REAL_RMTREE_READONLY(path)

        mock_popen.side_effect = fake_popen
        mock_rmtree.side_effect = spy_rmtree

        prev_handler = signal.getsignal(signal.SIGTERM)
        out_file = self.root / "bazel-out" / "bar.bin"
        with self.assertRaises(SystemExit) as ctx:
            fetch_cipd_prebuilt.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    str(Path("prebuilt") / "foo" / "bar.bin"),
                    "--output-file",
                    str(out_file),
                ),
                {},
            )

        self.assertEqual(ctx.exception.code, 143)
        self.assertEqual(len(captured_stage_dir), 1)
        self.assertFalse(captured_stage_dir[0].exists())
        fake_proc.stdout.close.assert_called_once()
        fake_proc.stderr.close.assert_called_once()
        fake_proc.terminate.assert_called_once()
        fake_proc.kill.assert_not_called()
        self.assertSequenceEqual(handler_during_wait, (signal.SIG_IGN,))
        self.assertSequenceEqual(handler_during_rmtree, (signal.SIG_IGN,))
        self.assertEqual(signal.getsignal(signal.SIGTERM), prev_handler)

    @mock.patch.object(subprocess, "Popen", autospec=True)
    def test_sigterm_escalates_to_sigkill_on_timeout(
        self,
        mock_popen: mock.MagicMock,
    ) -> None:
        if not hasattr(signal, "SIGTERM"):
            self.skipTest("SIGTERM unavailable on this platform")

        captured_stage_dir: list[Path] = []
        fake_proc = mock.MagicMock()

        def fake_popen(cmd: Sequence[str], **kwargs: object) -> mock.MagicMock:
            stage_dir = Path(cmd[3])
            captured_stage_dir.append(stage_dir)

            def fake_communicate() -> tuple[str, str]:
                os.kill(os.getpid(), signal.SIGTERM)
                return ("", "")

            fake_proc.__enter__.return_value = fake_proc
            fake_proc.__exit__.return_value = False
            fake_proc.communicate.side_effect = fake_communicate
            fake_proc.wait.side_effect = (
                subprocess.TimeoutExpired(cmd=cmd, timeout=5.0),
                -signal.SIGKILL,
            )
            return fake_proc

        mock_popen.side_effect = fake_popen
        prev_handler = signal.getsignal(signal.SIGTERM)
        out_file = self.root / "bazel-out" / "bar.bin"
        with self.assertRaises(SystemExit) as ctx:
            fetch_cipd_prebuilt.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    str(Path("prebuilt") / "foo" / "bar.bin"),
                    "--output-file",
                    str(out_file),
                ),
                {},
            )

        self.assertEqual(ctx.exception.code, 143)
        self.assertEqual(len(captured_stage_dir), 1)
        self.assertFalse(captured_stage_dir[0].exists())
        fake_proc.terminate.assert_called_once()
        fake_proc.kill.assert_called_once()
        self.assertEqual(fake_proc.wait.call_count, 2)
        self.assertEqual(signal.getsignal(signal.SIGTERM), prev_handler)

    def test_build_jiri_env_restores_home_and_sso_cred_helper(self) -> None:
        fake_pw = mock.Mock(pw_dir="/home/devuser")
        with (
            mock.patch.object(pwd, "getpwuid", return_value=fake_pw),
            mock.patch.object(
                shutil,
                "which",
                return_value="/usr/bin/sso-cred-helper",
            ) as mock_which,
        ):
            jiri_env = fetch_cipd_prebuilt._build_jiri_env(
                {"PATH": "/bin:/usr/bin:/usr/local/bin"}
            )

        self.assertEqual(jiri_env["HOME"], "/home/devuser")
        self.assertEqual(
            jiri_env["LUCI_AUTH_CREDENTIAL_HELPER"],
            "/usr/bin/sso-cred-helper",
        )
        mock_which.assert_called_once_with(
            "sso-cred-helper", path="/bin:/usr/bin:/usr/local/bin"
        )

    def test_build_jiri_env_preserves_existing_auth_and_home(self) -> None:
        with (
            mock.patch.object(pwd, "getpwuid") as mock_getpwuid,
            mock.patch.object(shutil, "which") as mock_which,
        ):
            jiri_env = fetch_cipd_prebuilt._build_jiri_env(
                {
                    "HOME": "/custom/home",
                    "LUCI_AUTH_CREDENTIAL_HELPER": "/custom/helper",
                }
            )

        self.assertEqual(jiri_env["HOME"], "/custom/home")
        self.assertEqual(
            jiri_env["LUCI_AUTH_CREDENTIAL_HELPER"], "/custom/helper"
        )
        mock_getpwuid.assert_not_called()
        mock_which.assert_not_called()

    def test_build_jiri_env_skips_sso_when_luci_context_or_empty(
        self,
    ) -> None:
        fake_pw = mock.Mock(pw_dir="/home/bot")
        with (
            mock.patch.object(pwd, "getpwuid", return_value=fake_pw),
            mock.patch.object(shutil, "which") as mock_which,
        ):
            bot_env = fetch_cipd_prebuilt._build_jiri_env(
                {"LUCI_CONTEXT": "/tmp/luci_context.json"}
            )
            disabled_env = fetch_cipd_prebuilt._build_jiri_env(
                {"LUCI_AUTH_CREDENTIAL_HELPER": ""}
            )

        self.assertEqual(bot_env["HOME"], "/home/bot")
        self.assertEqual(bot_env["LUCI_CONTEXT"], "/tmp/luci_context.json")
        self.assertNotIn("LUCI_AUTH_CREDENTIAL_HELPER", bot_env)
        self.assertEqual(disabled_env["LUCI_AUTH_CREDENTIAL_HELPER"], "")
        mock_which.assert_not_called()

    def test_build_jiri_env_handles_missing_passwd_and_sso_helper(self) -> None:
        with (
            mock.patch.object(pwd, "getpwuid", side_effect=KeyError("missing")),
            mock.patch.object(shutil, "which", return_value=None),
        ):
            jiri_env = fetch_cipd_prebuilt._build_jiri_env(
                {"PATH": "/empty/bin"}
            )

        self.assertEqual(jiri_env, {"PATH": "/empty/bin"})

    def test_main_passes_resolved_auth_env_to_jiri(self) -> None:
        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        env_log = self.root / "jiri_env.txt"
        self._write_fake_jiri(fixture_root=fixture_root)
        # Prepend env recording right after the shebang in the fake jiri script.
        orig_script = self.jiri_bin.read_text()
        shebang, rest = orig_script.split("\n", 1)
        self.jiri_bin.write_text(
            f"{shebang}\n"
            f'printf "HOME=%s\\nHELPER=%s\\n"'
            f' "$HOME" "$LUCI_AUTH_CREDENTIAL_HELPER" > "{env_log}"\n'
            f"{rest}"
        )

        out_file = self.root / "bazel-out" / "bar.bin"
        fake_pw = mock.Mock(pw_dir="/home/workstation")
        with (
            mock.patch.object(pwd, "getpwuid", return_value=fake_pw),
            mock.patch.object(
                shutil,
                "which",
                return_value="/usr/bin/sso-cred-helper",
            ),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    str(Path("prebuilt") / "foo" / "bar.bin"),
                    "--output-file",
                    str(out_file),
                ],
                {"PATH": "/bin:/usr/bin:/usr/local/bin"},
            )

        self.assertEqual(rc, 0)
        self.assertEqual(
            env_log.read_text().splitlines(),
            [
                "HOME=/home/workstation",
                "HELPER=/usr/bin/sso-cred-helper",
            ],
        )

    def test_is_machine_build_auth(self) -> None:
        self.assertFalse(
            fetch_cipd_prebuilt._is_machine_build_auth(self.fuchsia_dir)
        )
        cfg = self.fuchsia_dir / ".fx" / "config" / "build-auth"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        for content, expected in (
            ("auth_type=machine\n", True),
            ("# comment\nauth_type = 'machine' # inline\n", True),
            ("auth_type=auto\nauth_type=machine\n", True),
            ("auth_type=loas\n", False),
            ("auth_type=oauth\n", False),
            ("auth_type=auto\n", False),
            ("", False),
        ):
            with self.subTest(content=content):
                cfg.write_text(content, encoding="utf-8")
                self.assertEqual(
                    fetch_cipd_prebuilt._is_machine_build_auth(
                        self.fuchsia_dir
                    ),
                    expected,
                )

    def test_jiri_env_uses_gce_helper_for_machine_auth_without_sso(
        self,
    ) -> None:
        cfg = self.fuchsia_dir / ".fx" / "config" / "build-auth"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text("auth_type=machine\n", encoding="utf-8")

        fake_pw = mock.Mock(pw_dir="/home/tbi")
        with (
            mock.patch.object(pwd, "getpwuid", return_value=fake_pw),
            mock.patch.object(shutil, "which", return_value=None),
            mock.patch.object(
                fetch_cipd_prebuilt.luci,
                "has_gce_metadata_credentials",
                autospec=True,
                return_value=True,
            ) as mock_probe,
        ):
            with fetch_cipd_prebuilt._jiri_env(
                {"PATH": "/usr/bin"}, self.fuchsia_dir
            ) as jiri_env:
                helper = Path(jiri_env["LUCI_AUTH_CREDENTIAL_HELPER"])
                self.assertTrue(helper.is_file())
                self.assertEqual(stat.S_IMODE(helper.stat().st_mode), 0o700)
                helper_dir = helper.parent
            self.assertFalse(helper_dir.exists())
            mock_probe.assert_called_once_with()

    def test_jiri_env_skips_gce_probe_unless_machine_auth_and_no_other_auth(
        self,
    ) -> None:
        cfg = self.fuchsia_dir / ".fx" / "config" / "build-auth"
        cfg.parent.mkdir(parents=True, exist_ok=True)

        # Non-machine build-auth skips GCE probe.
        cfg.write_text("auth_type=loas\n", encoding="utf-8")
        with (
            mock.patch.object(shutil, "which", return_value=None),
            mock.patch.object(
                fetch_cipd_prebuilt.luci,
                "has_gce_metadata_credentials",
                autospec=True,
            ) as mock_probe,
        ):
            with fetch_cipd_prebuilt._jiri_env(
                {"HOME": "/home/dev"}, self.fuchsia_dir
            ) as jiri_env:
                self.assertNotIn("LUCI_AUTH_CREDENTIAL_HELPER", jiri_env)
            mock_probe.assert_not_called()

        # Machine build-auth still prefers sso-cred-helper, LUCI_CONTEXT, or
        # explicit LUCI_AUTH_CREDENTIAL_HELPER without probing GCE metadata.
        cfg.write_text("auth_type=machine\n", encoding="utf-8")
        with (
            mock.patch.object(
                shutil, "which", return_value="/usr/bin/sso-cred-helper"
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.luci,
                "has_gce_metadata_credentials",
                autospec=True,
            ) as mock_probe,
        ):
            with fetch_cipd_prebuilt._jiri_env(
                {"HOME": "/home/dev"}, self.fuchsia_dir
            ) as jiri_env:
                self.assertEqual(
                    jiri_env["LUCI_AUTH_CREDENTIAL_HELPER"],
                    "/usr/bin/sso-cred-helper",
                )
            mock_probe.assert_not_called()

        for preset_env in (
            {"HOME": "/home/bot", "LUCI_CONTEXT": "/tmp/luci.json"},
            {"HOME": "/home/bot", "LUCI_AUTH_CREDENTIAL_HELPER": ""},
            {"HOME": "/home/bot", "LUCI_AUTH_CREDENTIAL_HELPER": "/custom"},
        ):
            with self.subTest(preset_env=preset_env):
                with (
                    mock.patch.object(shutil, "which", return_value=None),
                    mock.patch.object(
                        fetch_cipd_prebuilt.luci,
                        "has_gce_metadata_credentials",
                        autospec=True,
                    ) as mock_probe,
                ):
                    with fetch_cipd_prebuilt._jiri_env(
                        preset_env, self.fuchsia_dir
                    ) as jiri_env:
                        self.assertEqual(jiri_env, preset_env)
                    mock_probe.assert_not_called()

        # Machine build-auth with failed GCE probe leaves helper unset.
        with (
            mock.patch.object(shutil, "which", return_value=None),
            mock.patch.object(
                fetch_cipd_prebuilt.luci,
                "has_gce_metadata_credentials",
                autospec=True,
                return_value=False,
            ) as mock_probe,
        ):
            with fetch_cipd_prebuilt._jiri_env(
                {"HOME": "/home/tbi"}, self.fuchsia_dir
            ) as jiri_env:
                self.assertNotIn("LUCI_AUTH_CREDENTIAL_HELPER", jiri_env)
            mock_probe.assert_called_once_with()

    def test_main_passes_gce_helper_under_machine_auth_and_cleans_up(
        self,
    ) -> None:
        cfg = self.fuchsia_dir / ".fx" / "config" / "build-auth"
        cfg.parent.mkdir(parents=True, exist_ok=True)
        cfg.write_text("auth_type=machine\n", encoding="utf-8")

        fixture_root = self.root / "fixtures"
        prebuilt_file = fixture_root / "prebuilt" / "foo" / "bar.bin"
        prebuilt_file.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_file.write_text("binary-content")
        env_log = self.root / "jiri_gce_env.txt"
        self._write_fake_jiri(fixture_root=fixture_root)
        orig_script = self.jiri_bin.read_text()
        shebang, rest = orig_script.split("\n", 1)
        self.jiri_bin.write_text(
            f"{shebang}\n"
            f'printf "%s\\n" "$LUCI_AUTH_CREDENTIAL_HELPER" > "{env_log}"\n'
            f'test -x "$LUCI_AUTH_CREDENTIAL_HELPER" || exit 99\n'
            f"{rest}"
        )

        out_file = self.root / "bazel-out" / "bar.bin"
        with (
            mock.patch.object(shutil, "which", return_value=None),
            mock.patch.object(
                fetch_cipd_prebuilt.luci,
                "has_gce_metadata_credentials",
                autospec=True,
                return_value=True,
            ),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    str(Path("prebuilt") / "foo" / "bar.bin"),
                    "--output-file",
                    str(out_file),
                ],
                {"HOME": "/home/tbi", "PATH": "/usr/bin"},
            )

        self.assertEqual(rc, 0)
        helper_path = Path(env_log.read_text().strip())
        self.assertEqual(helper_path.name, "gce-cred-helper")
        self.assertFalse(helper_path.parent.exists())

    def test_jiri_failure_prints_auth_hint_only_when_unauthenticated(
        self,
    ) -> None:
        self._write_fake_jiri(exit_code=2)
        out_file = self.root / "bazel-out" / "bar.bin"
        argv = [
            "--fuchsia-dir",
            str(self.fuchsia_dir),
            "--path",
            str(Path("prebuilt") / "foo" / "bar.bin"),
            "--output-file",
            str(out_file),
        ]

        stderr_no_auth = io.StringIO()
        with (
            mock.patch.object(shutil, "which", return_value=None),
            contextlib.redirect_stderr(stderr_no_auth),
        ):
            rc = fetch_cipd_prebuilt.main(argv, {"HOME": "/home/tbi"})
        self.assertEqual(rc, 2)
        self.assertIn(
            "No LUCI credentials were configured", stderr_no_auth.getvalue()
        )
        self.assertIn("auth_type=machine", stderr_no_auth.getvalue())

        stderr_with_auth = io.StringIO()
        with contextlib.redirect_stderr(stderr_with_auth):
            rc = fetch_cipd_prebuilt.main(
                argv,
                {
                    "HOME": "/home/dev",
                    "LUCI_AUTH_CREDENTIAL_HELPER": "/usr/bin/sso-cred-helper",
                },
            )
        self.assertEqual(rc, 2)
        self.assertNotIn(
            "No LUCI credentials were configured", stderr_with_auth.getvalue()
        )

    def test_is_casfs_path_matches_device_id(self) -> None:
        real_dev = os.stat(self.root).st_dev
        dev_str = f"{os.major(real_dev)}:{os.minor(real_dev)}"
        other_dev_str = f"{os.major(real_dev) + 1}:{os.minor(real_dev)}"
        mountinfo = self.root / "mountinfo"

        mountinfo.write_text(
            f"34 28 {other_dev_str} / /dev/shm rw - tmpfs tmpfs rw\n"
            f"255 33 {dev_str} / /ws/my - space rw,relatime - casfs none rw\n",
            encoding="utf-8",
        )
        with mock.patch.object(
            fetch_cipd_prebuilt, "_MOUNTINFO_PATH", mountinfo
        ):
            self.assertTrue(fetch_cipd_prebuilt._is_casfs_path(self.root))

        mountinfo.write_text(
            f"29 1 {dev_str} / / rw - ext4 /dev/sda1 rw\n",
            encoding="utf-8",
        )
        with mock.patch.object(
            fetch_cipd_prebuilt, "_MOUNTINFO_PATH", mountinfo
        ):
            self.assertFalse(fetch_cipd_prebuilt._is_casfs_path(self.root))

        missing_mountinfo = self.root / "missing_mountinfo"
        with mock.patch.object(
            fetch_cipd_prebuilt, "_MOUNTINFO_PATH", missing_mountinfo
        ):
            self.assertFalse(fetch_cipd_prebuilt._is_casfs_path(self.root))

    def test_select_stage_parent_uses_tempdir_only_when_casfs(self) -> None:
        output_parent = self.root / "out"
        output_parent.mkdir(parents=True, exist_ok=True)
        temp_root = self.root / "local_tmp"
        temp_root.mkdir(parents=True, exist_ok=True)

        def _only_output_parent(path: Path) -> bool:
            return path == output_parent

        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                side_effect=_only_output_parent,
            ),
            mock.patch.object(
                tempfile, "gettempdir", return_value=str(temp_root)
            ),
            mock.patch.object(
                shutil,
                "disk_usage",
                return_value=types.SimpleNamespace(free=90 * 1024**3),
            ),
        ):
            self.assertEqual(
                fetch_cipd_prebuilt._select_stage_parent(output_parent),
                temp_root,
            )

        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=True,
            ),
            mock.patch.object(
                tempfile, "gettempdir", return_value=str(temp_root)
            ),
        ):
            self.assertEqual(
                fetch_cipd_prebuilt._select_stage_parent(output_parent),
                output_parent,
            )

        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                side_effect=_only_output_parent,
            ),
            mock.patch.object(
                tempfile, "gettempdir", return_value=str(temp_root)
            ),
            mock.patch.object(
                shutil,
                "disk_usage",
                return_value=types.SimpleNamespace(free=1 * 1024**3),
            ),
        ):
            self.assertEqual(
                fetch_cipd_prebuilt._select_stage_parent(output_parent),
                output_parent,
            )

    def test_directory_output_falls_back_to_copy_on_exdev_and_custom_stage(
        self,
    ) -> None:
        fixture_root = self.root / "fixtures"
        prebuilt_rel = Path("prebuilt") / "foo" / "bin"
        prebuilt_dir = fixture_root / prebuilt_rel
        prebuilt_dir.mkdir(parents=True, exist_ok=True)
        (prebuilt_dir / "tool").write_text("tool-bin")
        (prebuilt_dir / "tool-sub").write_text("sub-bin")
        (prebuilt_dir / "tool-link").symlink_to("tool")
        (prebuilt_dir / ".jiri_cache_hash").write_text("hash")
        self._write_fake_jiri(fixture_root=fixture_root)

        alt_stage_parent = self.root / "alt_stage"
        alt_stage_parent.mkdir(parents=True, exist_ok=True)
        out_dir = self.root / "bazel-out" / "bin"

        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_select_stage_parent",
                autospec=True,
                return_value=alt_stage_parent,
            ),
            mock.patch.object(
                os,
                "link",
                side_effect=OSError(errno.EXDEV, "Invalid cross-device link"),
            ) as mock_link,
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    str(prebuilt_rel),
                    "--output-dir",
                    str(out_dir),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        recorded = self.args_log.read_text().splitlines()
        self.assertEqual(Path(recorded[2]).parent, alt_stage_parent)
        self.assertFalse(Path(recorded[2]).exists())
        # EXDEV on the first file should disable further os.link attempts.
        self.assertEqual(mock_link.call_count, 1)
        self.assertEqual((out_dir / "tool").read_text(), "tool-bin")
        self.assertEqual((out_dir / "tool-sub").read_text(), "sub-bin")
        self.assertTrue((out_dir / "tool-link").is_symlink())
        self.assertFalse((out_dir / ".jiri_cache_hash").exists())

    def test_in_source_file_skips_jiri(self) -> None:
        in_source_file = self.fuchsia_dir / _prebuilt_rel("foo", "bar.bin")
        in_source_file.parent.mkdir(parents=True, exist_ok=True)
        in_source_file.write_text("in-source-content")
        in_source_file.chmod(0o444)
        # Fake jiri fails if called, ensuring the fast path skips it.
        self._write_fake_jiri(exit_code=99)

        out_file = self.root / "bazel-out" / "bar.bin"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                _prebuilt_arg("foo", "bar.bin"),
                "--output-file",
                str(out_file),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        self.assertFalse(self.args_log.exists())
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.read_text(), "in-source-content")
        # In-source files must be copied, not hardlinked, so Bazel's
        # --experimental_writable_outputs chmod cannot mutate source/CIPD files.
        self.assertNotEqual(
            os.stat(out_file).st_ino, os.stat(in_source_file).st_ino
        )
        out_file.chmod(0o755)
        self.assertEqual(stat.S_IMODE(in_source_file.stat().st_mode), 0o444)
        self.assertEqual(list(out_file.parent.glob(".cipd_stage_*")), [])

    def test_in_source_directory_skips_jiri_and_strips_cache_hash(self) -> None:
        in_source_dir = self.fuchsia_dir / _prebuilt_rel("drivers", "bundle")
        (in_source_dir / "sub").mkdir(parents=True, exist_ok=True)
        (in_source_dir / ".jiri_cache_hash").write_text("hash")
        config_file = in_source_dir / "config.json"
        config_file.write_text('{"name": "bundle"}')
        config_file.chmod(0o444)
        (in_source_dir / "sub" / "driver.far").write_text("far-data")
        (in_source_dir / "sub" / "driver_link.far").symlink_to("driver.far")
        self._write_fake_jiri(exit_code=99)

        out_dir = self.root / "bazel-out" / "bundle"
        rc = fetch_cipd_prebuilt.main(
            [
                "--fuchsia-dir",
                str(self.fuchsia_dir),
                "--path",
                _prebuilt_arg("drivers", "bundle"),
                "--output-dir",
                str(out_dir),
            ],
            {},
        )
        self.assertEqual(rc, 0)
        self.assertFalse(self.args_log.exists())
        self.assertFalse((out_dir / ".jiri_cache_hash").exists())
        out_config = out_dir / "config.json"
        self.assertEqual(out_config.read_text(), '{"name": "bundle"}')
        self.assertNotEqual(
            os.stat(out_config).st_ino, os.stat(config_file).st_ino
        )
        self.assertTrue((out_dir / "sub" / "driver_link.far").is_symlink())
        self.assertEqual(
            os.readlink(out_dir / "sub" / "driver_link.far"), "driver.far"
        )

    def test_in_source_empty_or_cache_hash_only_dir_falls_back_to_jiri(
        self,
    ) -> None:
        fixture_root = self.root / "fixtures"
        fetched_dir = fixture_root / _prebuilt_rel("drivers", "optional")
        fetched_dir.mkdir(parents=True, exist_ok=True)
        (fetched_dir / "driver.far").write_text("from-jiri")
        self._write_fake_jiri(fixture_root=fixture_root)

        for label, write_cache_hash in (
            ("empty_dir", False),
            ("cache_hash_only_dir", True),
        ):
            with self.subTest(case=label):
                in_source_dir = self.fuchsia_dir / _prebuilt_rel(
                    "drivers", "optional"
                )
                if in_source_dir.exists():
                    shutil.rmtree(in_source_dir)
                in_source_dir.mkdir(parents=True, exist_ok=True)
                if write_cache_hash:
                    (in_source_dir / ".jiri_cache_hash").write_text("stale")
                if self.args_log.exists():
                    self.args_log.unlink()

                out_dir = self.root / "bazel-out" / label
                rc = fetch_cipd_prebuilt.main(
                    [
                        "--fuchsia-dir",
                        str(self.fuchsia_dir),
                        "--path",
                        _prebuilt_arg("drivers", "optional"),
                        "--output-dir",
                        str(out_dir),
                    ],
                    {},
                )
                self.assertEqual(rc, 0)
                self.assertTrue(self.args_log.exists())
                self.assertEqual(
                    (out_dir / "driver.far").read_text(), "from-jiri"
                )

    def test_in_source_rejects_external_symlink_escape(self) -> None:
        outside_file = self.root / "outside.txt"
        outside_file.write_text("secret")
        escape_link = self.fuchsia_dir / _prebuilt_rel("foo", "escape.txt")
        escape_link.parent.mkdir(parents=True, exist_ok=True)
        escape_link.symlink_to(outside_file)
        self._write_fake_jiri(exit_code=99)

        out_file = self.root / "bazel-out" / "escape.txt"
        stderr = io.StringIO()
        with contextlib.redirect_stderr(stderr):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("foo", "escape.txt"),
                    "--output-file",
                    str(out_file),
                ],
                {},
            )
        self.assertEqual(rc, 1)
        self.assertFalse(self.args_log.exists())
        self.assertIn("outside allowed prebuilt/CIPD roots", stderr.getvalue())

    def _make_getxattr(
        self,
        attrs: Mapping[str, bytes] | None = None,
        *,
        by_path: Mapping[Path, Mapping[str, bytes]] | None = None,
        expected_path: Path | None = None,
    ) -> Callable[..., bytes]:
        resolved_by_path = (
            {p.resolve(): mapping for p, mapping in by_path.items()}
            if by_path is not None
            else None
        )
        resolved_expected = (
            expected_path.resolve() if expected_path is not None else None
        )

        def _fake_getxattr(
            path: str | os.PathLike[str],
            attr: str,
            *,
            follow_symlinks: bool = True,
        ) -> bytes:
            self.assertFalse(follow_symlinks)
            resolved = Path(path).resolve()
            if resolved_expected is not None:
                self.assertEqual(resolved, resolved_expected)
            if resolved_by_path is not None:
                entry_attrs = resolved_by_path.get(resolved, {})
            else:
                entry_attrs = attrs or {}
            if attr in entry_attrs:
                return entry_attrs[attr]
            raise OSError(errno.ENODATA, "No data available")

        return _fake_getxattr

    def test_in_source_clean_casfs_stub_file_clones_without_copying(
        self,
    ) -> None:
        in_source_file = self.fuchsia_dir / _prebuilt_rel("foo", "stub.bin")
        in_source_file.parent.mkdir(parents=True, exist_ok=True)
        in_source_file.write_bytes(b"stub-backing-bytes")
        os.utime(
            in_source_file,
            ns=(1_700_000_000_000_000_000, 1_700_000_001_000_000_000),
        )
        in_source_file.chmod(0o444)
        self._write_fake_jiri(exit_code=99)

        digest_hex = "A" * 64
        expected_ari = f"rbe:{'a' * 64}:4096:4096".encode("ascii")
        setxattr_calls: list[tuple[int, str, bytes, int]] = []

        def fake_setxattr(fd: int, attr: str, value: bytes) -> None:
            # File must be writable while setting xattr so read-only (0o444)
            # sources do not trigger EACCES on casfs.
            self.assertIsInstance(fd, int)
            fd_mode = stat.S_IMODE(os.fstat(fd).st_mode)
            self.assertTrue(fd_mode & stat.S_IWUSR)
            setxattr_calls.append((fd, attr, value, fd_mode))

        out_file = self.root / "bazel-out" / "stub.bin"
        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=True,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "getxattr",
                side_effect=self._make_getxattr(
                    {
                        "casfs.dirty": b"0",
                        "casfs.ari_size": f"rbe:{digest_hex}:4096:4096".encode(
                            "ascii"
                        ),
                    },
                    expected_path=in_source_file,
                ),
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "setxattr",
                side_effect=fake_setxattr,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.shutil,
                "copy2",
                autospec=True,
            ) as mock_copy2,
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("foo", "stub.bin"),
                    "--output-file",
                    str(out_file),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        self.assertFalse(self.args_log.exists())
        mock_copy2.assert_not_called()
        self.assertEqual(len(setxattr_calls), 1)
        self.assertEqual(setxattr_calls[0][1], "casfs.ari_size")
        self.assertEqual(setxattr_calls[0][2], expected_ari)
        self.assertTrue(out_file.is_file())
        self.assertEqual(out_file.stat().st_size, 0)
        self.assertNotEqual(
            out_file.stat().st_ino, in_source_file.stat().st_ino
        )
        self.assertEqual(stat.S_IMODE(out_file.stat().st_mode), 0o444)
        self.assertEqual(
            out_file.stat().st_mtime_ns, in_source_file.stat().st_mtime_ns
        )
        out_file.chmod(0o755)
        self.assertEqual(stat.S_IMODE(in_source_file.stat().st_mode), 0o444)

    def test_in_source_casfs_directory_clones_clean_stubs_and_copies_others(
        self,
    ) -> None:
        in_source_dir = self.fuchsia_dir / _prebuilt_rel("drivers", "casfs_pkg")
        (in_source_dir / "sub").mkdir(parents=True, exist_ok=True)
        (in_source_dir / ".jiri_cache_hash").write_text("stamp")
        ari_stub = in_source_dir / "a_stub.far"
        ari_stub.write_bytes(b"ari-stub-source")
        ari_stub.chmod(0o444)
        hash_only_file = in_source_dir / "sub" / "b_hash_only.bin"
        hash_only_file.write_bytes(b"1234567")
        hash_only_file.chmod(0o755)
        dirty_file = in_source_dir / "sub" / "c_dirty.txt"
        dirty_file.write_text("locally-modified")
        (in_source_dir / "sub" / "link.bin").symlink_to("b_hash_only.bin")
        self._write_fake_jiri(exit_code=99)

        ari_digest = "1" * 64
        hash_digest = "2" * 64
        cloned_aris: list[bytes] = []

        def fake_setxattr(fd: int, attr: str, value: bytes) -> None:
            self.assertEqual(attr, "casfs.ari_size")
            self.assertTrue(stat.S_IMODE(os.fstat(fd).st_mode) & stat.S_IWUSR)
            cloned_aris.append(value)

        out_dir = self.root / "bazel-out" / "casfs_pkg"
        real_copy2 = shutil.copy2
        copied_srcs: list[Path] = []

        def spy_copy2(
            src: str | os.PathLike[str], dst: str | os.PathLike[str]
        ) -> str | os.PathLike[str]:
            copied_srcs.append(Path(src).resolve())
            return real_copy2(src, dst)

        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=True,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "getxattr",
                side_effect=self._make_getxattr(
                    by_path={
                        ari_stub: {
                            "casfs.dirty": b"0",
                            "casfs.ari_size": f"rbe:{ari_digest}:9999:9999".encode(
                                "ascii"
                            ),
                        },
                        # Clean files exposing only casfs.rbe_ari_hash (without
                        # casfs.ari_size) must copy instead of emitting RBE stubs.
                        hash_only_file: {
                            "casfs.dirty": b"0",
                            "casfs.rbe_ari_hash": hash_digest.encode("ascii"),
                        },
                        dirty_file: {
                            "casfs.dirty": b"1",
                        },
                    }
                ),
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "setxattr",
                side_effect=fake_setxattr,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.shutil,
                "copy2",
                side_effect=spy_copy2,
            ),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("drivers", "casfs_pkg"),
                    "--output-dir",
                    str(out_dir),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        self.assertFalse(self.args_log.exists())
        self.assertFalse((out_dir / ".jiri_cache_hash").exists())
        self.assertSequenceEqual(
            cloned_aris,
            (f"rbe:{ari_digest}:9999:9999".encode("ascii"),),
        )
        self.assertCountEqual(
            copied_srcs,
            (hash_only_file.resolve(), dirty_file.resolve()),
        )
        self.assertEqual(
            stat.S_IMODE((out_dir / "a_stub.far").stat().st_mode), 0o444
        )
        self.assertEqual(
            stat.S_IMODE((out_dir / "sub" / "b_hash_only.bin").stat().st_mode),
            0o755,
        )
        self.assertEqual(
            (out_dir / "sub" / "b_hash_only.bin").read_bytes(), b"1234567"
        )
        self.assertEqual(
            (out_dir / "sub" / "c_dirty.txt").read_text(), "locally-modified"
        )
        self.assertTrue((out_dir / "sub" / "link.bin").is_symlink())

    def test_casfs_stub_clone_disables_after_eopnotsupp_and_warns_once(
        self,
    ) -> None:
        in_source_dir = self.fuchsia_dir / _prebuilt_rel("foo", "unsupported")
        in_source_dir.mkdir(parents=True, exist_ok=True)
        (in_source_dir / "first.bin").write_text("first-data")
        (in_source_dir / "second.bin").write_text("second-data")
        self._write_fake_jiri(exit_code=99)

        digest_hex = "b" * 64
        out_dir = self.root / "bazel-out" / "unsupported"
        stderr = io.StringIO()
        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=True,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "getxattr",
                side_effect=self._make_getxattr(
                    {
                        "casfs.dirty": b"0",
                        "casfs.ari_size": f"rbe:{digest_hex}:10:10".encode(
                            "ascii"
                        ),
                    }
                ),
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "setxattr",
                side_effect=OSError(errno.EOPNOTSUPP, "Not supported"),
            ) as mock_setxattr,
            contextlib.redirect_stderr(stderr),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("foo", "unsupported"),
                    "--output-dir",
                    str(out_dir),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        # EOPNOTSUPP on the first file disables further setxattr attempts.
        self.assertEqual(mock_setxattr.call_count, 1)
        self.assertEqual((out_dir / "first.bin").read_text(), "first-data")
        self.assertEqual((out_dir / "second.bin").read_text(), "second-data")
        warning_text = stderr.getvalue()
        self.assertEqual(warning_text.count("WARNING:"), 1)
        self.assertIn(f"errno={errno.EOPNOTSUPP}", warning_text)
        self.assertIn(
            "disabling casfs stub cloning for remaining files", warning_text
        )

    def test_casfs_stub_clone_per_file_error_warns_once_without_disabling_siblings(
        self,
    ) -> None:
        in_source_dir = self.fuchsia_dir / _prebuilt_rel("foo", "partial_err")
        in_source_dir.mkdir(parents=True, exist_ok=True)
        (in_source_dir / "a.bin").write_text("alpha")
        (in_source_dir / "b.bin").write_text("beta")
        (in_source_dir / "c.bin").write_text("gamma")
        self._write_fake_jiri(exit_code=99)

        digest_hex = "c" * 64
        attempts = 0

        def fail_first_two(fd: int, attr: str, value: bytes) -> None:
            nonlocal attempts
            attempts += 1
            if attempts <= 2:
                raise OSError(errno.EACCES, "Permission denied")

        out_dir = self.root / "bazel-out" / "partial_err"
        stderr = io.StringIO()
        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=True,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "getxattr",
                side_effect=self._make_getxattr(
                    {
                        "casfs.dirty": b"0",
                        "casfs.ari_size": f"rbe:{digest_hex}:5:5".encode(
                            "ascii"
                        ),
                    }
                ),
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "setxattr",
                side_effect=fail_first_two,
            ),
            contextlib.redirect_stderr(stderr),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("foo", "partial_err"),
                    "--output-dir",
                    str(out_dir),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        # Transient EACCES on the first two files falls back to copy2 while
        # still attempting (and succeeding on) the third sibling, emitting at
        # most one warning per invocation.
        self.assertEqual(attempts, 3)
        sizes = sorted(
            (
                (out_dir / "a.bin").stat().st_size,
                (out_dir / "b.bin").stat().st_size,
                (out_dir / "c.bin").stat().st_size,
            )
        )
        self.assertEqual(sizes[0], 0)
        self.assertGreater(sizes[1], 0)
        self.assertGreater(sizes[2], 0)
        warning_text = stderr.getvalue()
        self.assertEqual(warning_text.count("WARNING:"), 1)
        self.assertIn(f"errno={errno.EACCES}", warning_text)
        self.assertIn("suppressing further warnings", warning_text)

    def test_in_source_non_casfs_dest_skips_xattr_probes(self) -> None:
        in_source_file = self.fuchsia_dir / _prebuilt_rel("foo", "plain.bin")
        in_source_file.parent.mkdir(parents=True, exist_ok=True)
        in_source_file.write_text("plain-content")
        self._write_fake_jiri(exit_code=99)

        out_file = self.root / "bazel-out" / "plain.bin"
        with (
            mock.patch.object(
                fetch_cipd_prebuilt,
                "_is_casfs_path",
                autospec=True,
                return_value=False,
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "getxattr",
                side_effect=AssertionError("getxattr should not be called"),
            ),
            mock.patch.object(
                fetch_cipd_prebuilt.os,
                "setxattr",
                side_effect=AssertionError("setxattr should not be called"),
            ),
        ):
            rc = fetch_cipd_prebuilt.main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--path",
                    _prebuilt_arg("foo", "plain.bin"),
                    "--output-file",
                    str(out_file),
                ],
                {},
            )

        self.assertEqual(rc, 0)
        self.assertEqual(out_file.read_text(), "plain-content")

    def test_read_clean_casfs_rbe_ari_rejects_malformed_xattrs(self) -> None:
        sample = self.root / "sample.bin"
        sample.write_bytes(b"hello")
        st = os.lstat(sample)
        valid_hex = b"a" * 64

        for label, attrs in (
            (
                "non_rbe_scheme",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"git:" + valid_hex + b":5:5",
                },
            ),
            (
                "non_hex_digest",
                {"casfs.dirty": b"0", "casfs.ari_size": b"rbe:not-hex:5:5"},
            ),
            (
                "three_segments",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":5",
                },
            ),
            (
                "extra_segment",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":5:5:extra",
                },
            ),
            (
                "mismatched_sizes",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":5:6",
                },
            ),
            (
                "negative_size",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":-1:-1",
                },
            ),
            (
                "plus_signed_size",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":+5:+5",
                },
            ),
            (
                "leading_zero_size",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":05:05",
                },
            ),
            (
                "non_ascii_bytes",
                {
                    "casfs.dirty": b"0",
                    "casfs.ari_size": b"rbe:" + valid_hex + b":5:5\xff",
                },
            ),
            (
                "rbe_ari_hash_only",
                {"casfs.dirty": b"0", "casfs.rbe_ari_hash": valid_hex},
            ),
        ):
            with self.subTest(case=label):
                with mock.patch.object(
                    fetch_cipd_prebuilt.os,
                    "getxattr",
                    side_effect=self._make_getxattr(attrs),
                ):
                    self.assertIsNone(
                        fetch_cipd_prebuilt._read_clean_casfs_rbe_ari(
                            sample, st
                        )
                    )


if __name__ == "__main__":
    unittest.main()
