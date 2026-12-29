#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for build/prebuilt/fetch_cipd_prebuilt.sh."""

import os
import signal
import stat
import subprocess
import sys
import tempfile
import time
import unittest
from pathlib import Path


def _locate_script() -> Path:
    """Return the path to fetch_cipd_prebuilt.sh across direct and pyz runs."""
    candidates = (
        Path(sys.argv[0]).resolve().parent / "fetch_cipd_prebuilt.sh",
        Path(__file__).resolve().parent / "fetch_cipd_prebuilt.sh",
    )
    for candidate in candidates:
        if candidate.is_file():
            return candidate
    raise FileNotFoundError(
        f"fetch_cipd_prebuilt.sh not found in any of: {candidates}"
    )


class FetchCipdPrebuiltShTest(unittest.TestCase):
    def setUp(self) -> None:
        self.script = _locate_script()
        self._temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self._temp_dir.name)
        self.checkout_root = self.root / "checkout"
        self.checkout_root.mkdir()
        self.gen_root = self.root / "gen"
        self.jiri_bin = self.root / "bin" / "jiri"
        self.args_log = self.root / "jiri_args.txt"

    def tearDown(self) -> None:
        self._temp_dir.cleanup()

    def _write_fake_jiri(self, body: str) -> None:
        self.jiri_bin.parent.mkdir(parents=True, exist_ok=True)
        self.jiri_bin.write_text(f"#!/bin/sh\n{body}\n")
        self.jiri_bin.chmod(0o755)

    def _run_wrapper(self, *rel_paths: str) -> subprocess.CompletedProcess[str]:
        return subprocess.run(
            (
                "bash",
                str(self.script),
                str(self.jiri_bin),
                str(self.checkout_root),
                str(self.gen_root),
                *rel_paths,
            ),
            capture_output=True,
            text=True,
            check=False,
        )

    def test_directory_copy_strips_cache_hashes_and_cleans_stage(self) -> None:
        fixture_root = self.root / "fixtures"
        rel_dir = str(Path("prebuilt") / "drivers" / "bundle")
        pkg_dir = fixture_root / rel_dir
        (pkg_dir / "sub").mkdir(parents=True)
        (pkg_dir / ".jiri_cache_hash").write_text("root-hash")
        (pkg_dir / "config.json").write_text('{"name": "bundle"}')
        (pkg_dir / "sub" / ".jiri_cache_hash").write_text("sub-hash")
        (pkg_dir / "sub" / "driver.far").write_text("far-data")
        (pkg_dir / "sub" / "driver_link.far").symlink_to("driver.far")
        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
out_dir="$3"
rel="$4"
mkdir -p "$(dirname "$out_dir/$rel")"
cp -a "{fixture_root}/$rel" "$out_dir/$rel"
"""
        )

        result = self._run_wrapper(rel_dir)
        self.assertEqual(result.returncode, 0, msg=result.stderr)

        recorded = self.args_log.read_text().splitlines()
        self.assertSequenceEqual(recorded[:2], ("fetch-package", "-output-dir"))
        stage_dir = Path(recorded[2])
        self.assertEqual(stage_dir.parent, self.gen_root)
        self.assertFalse(stage_dir.exists())
        self.assertSequenceEqual(recorded[3:], (rel_dir,))

        out_dir = self.gen_root / rel_dir
        self.assertFalse((self.checkout_root / rel_dir).exists())
        self.assertFalse((out_dir / ".jiri_cache_hash").exists())
        self.assertFalse((out_dir / "sub" / ".jiri_cache_hash").exists())
        self.assertEqual(
            (out_dir / "config.json").read_text(), '{"name": "bundle"}'
        )
        link_copy = out_dir / "sub" / "driver_link.far"
        self.assertFalse(link_copy.is_symlink())
        self.assertEqual(link_copy.read_text(), "far-data")

    def test_readonly_cleanup_preserves_hardlink_and_symlink_targets(
        self,
    ) -> None:
        rel_dir = str(Path("prebuilt") / "tools" / "pkg")
        external_dir = self.root / "external_dir"
        external_dir.mkdir()
        external_file = external_dir / "keep.txt"
        external_file.write_text("external")
        external_file.chmod(0o444)

        cache_file = self.root / "cache.bin"
        cache_file.write_text("payload")
        cache_file.chmod(0o444)

        out_dir = self.gen_root / rel_dir
        out_dir.mkdir(parents=True)
        (out_dir / "stale.txt").write_text("old")
        (out_dir / "ext_dir_link").symlink_to(external_dir)

        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
out_dir="$3"
target="$out_dir/$4"
mkdir -p "$target"
ln "{cache_file}" "$target/item.bin"
printf 'hash' > "$target/.jiri_cache_hash"
ln -s "{external_dir}" "$out_dir/staged_ext_link"
chmod 0555 "$target"
"""
        )

        external_dir.chmod(0o555)
        out_dir.chmod(0o555)
        try:
            result = self._run_wrapper(rel_dir)
            self.assertEqual(result.returncode, 0, msg=result.stderr)

            stage_dir = Path(self.args_log.read_text().splitlines()[2])
            self.assertFalse(stage_dir.exists())
            self.assertEqual((out_dir / "item.bin").read_text(), "payload")
            self.assertFalse((out_dir / "stale.txt").exists())
            self.assertFalse((out_dir / ".jiri_cache_hash").exists())
            self.assertEqual(stat.S_IMODE(cache_file.stat().st_mode), 0o444)
            self.assertEqual(stat.S_IMODE(external_dir.stat().st_mode), 0o555)
            self.assertEqual(stat.S_IMODE(external_file.stat().st_mode), 0o444)
            self.assertEqual(external_file.read_text(), "external")
        finally:
            external_dir.chmod(0o755)
            if out_dir.exists():
                out_dir.chmod(0o755)

    def test_replaces_existing_directory_symlink_without_mutating_target(
        self,
    ) -> None:
        rel_file = str(Path("prebuilt") / "tools" / "tool")
        external_dir = self.root / "external_target"
        external_dir.mkdir()
        external_file = external_dir / "keep.txt"
        external_file.write_text("untouched")

        out_path = self.gen_root / rel_file
        out_path.parent.mkdir(parents=True)
        out_path.symlink_to(external_dir)

        self._write_fake_jiri(
            """out_dir="$3"
target="$out_dir/$4"
mkdir -p "$(dirname "$target")"
printf 'new-tool' > "$target"
"""
        )

        external_dir.chmod(0o555)
        try:
            result = self._run_wrapper(rel_file)
            self.assertEqual(result.returncode, 0, msg=result.stderr)
            self.assertFalse(out_path.is_symlink())
            self.assertEqual(out_path.read_text(), "new-tool")
            self.assertEqual(stat.S_IMODE(external_dir.stat().st_mode), 0o555)
            self.assertEqual(external_file.read_text(), "untouched")
        finally:
            external_dir.chmod(0o755)

    def test_jiri_failure_propagates_and_cleans_stage(self) -> None:
        rel_file = str(Path("prebuilt") / "tools" / "tool")
        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
mkdir -p "$3/partial"
chmod 0555 "$3/partial"
exit 7
"""
        )

        result = self._run_wrapper(rel_file)
        self.assertEqual(result.returncode, 7)
        stage_dir = Path(self.args_log.read_text().splitlines()[2])
        self.assertFalse(stage_dir.exists())
        self.assertFalse((self.gen_root / rel_file).exists())

    def test_sigterm_cleans_stage_dir(self) -> None:
        rel_file = str(Path("prebuilt") / "tools" / "tool")
        ready_file = self.root / "ready"
        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
mkdir -p "$3/partial"
chmod 0555 "$3/partial"
: > "{ready_file}"
sleep 30
"""
        )

        with subprocess.Popen(
            (
                "bash",
                str(self.script),
                str(self.jiri_bin),
                str(self.checkout_root),
                str(self.gen_root),
                rel_file,
            ),
            start_new_session=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        ) as proc:
            deadline = time.monotonic() + 10.0
            while not ready_file.exists():
                if time.monotonic() >= deadline:
                    os.killpg(proc.pid, signal.SIGKILL)
                    self.fail("Timed out waiting for fake jiri to start")
                time.sleep(0.02)
            os.killpg(proc.pid, signal.SIGTERM)
            rc = proc.wait(timeout=10.0)

        self.assertEqual(rc, 143)
        stage_dir = Path(self.args_log.read_text().splitlines()[2])
        self.assertFalse(stage_dir.exists())

    def test_in_source_file_and_dir_skip_jiri(self) -> None:
        rel_file = str(Path("prebuilt") / "tools" / "tool")
        rel_dir = str(Path("prebuilt") / "drivers" / "bundle")
        src_file = self.checkout_root / rel_file
        src_file.parent.mkdir(parents=True, exist_ok=True)
        src_file.write_text("in-source-tool")

        src_dir = self.checkout_root / rel_dir
        (src_dir / "sub").mkdir(parents=True, exist_ok=True)
        (src_dir / ".jiri_cache_hash").write_text("hash")
        (src_dir / "config.json").write_text('{"ok": true}')
        (src_dir / "sub" / "blob.bin").write_text("blob")
        self._write_fake_jiri(
            f'printf "%s\\n" "$@" > "{self.args_log}"\nexit 99'
        )

        result = self._run_wrapper(rel_file, rel_dir)
        self.assertEqual(result.returncode, 0, msg=result.stderr)
        self.assertFalse(self.args_log.exists())
        self.assertEqual(
            (self.gen_root / rel_file).read_text(), "in-source-tool"
        )
        self.assertEqual(
            (self.gen_root / rel_dir / "config.json").read_text(),
            '{"ok": true}',
        )
        self.assertFalse(
            (self.gen_root / rel_dir / ".jiri_cache_hash").exists()
        )

    def test_in_source_mixed_paths_fetches_only_missing(self) -> None:
        kept_rel = str(Path("prebuilt") / "other" / "kept.bin")
        missing_rel = str(Path("prebuilt") / "firmware" / "vim3" / "u-boot.bin")

        kept = self.checkout_root / kept_rel
        kept.parent.mkdir(parents=True, exist_ok=True)
        kept.write_text("in-source")

        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
out_dir="$3"
shift 3
for rel in "$@"; do
  target="$out_dir/$rel"
  mkdir -p "$(dirname "$target")"
  printf 'from-jiri:%s' "$rel" > "$target"
done
"""
        )

        result = self._run_wrapper(kept_rel, missing_rel)
        self.assertEqual(result.returncode, 0, msg=result.stderr)
        recorded = self.args_log.read_text().splitlines()
        self.assertSequenceEqual(recorded[:2], ("fetch-package", "-output-dir"))
        self.assertSequenceEqual(recorded[3:], (missing_rel,))
        self.assertEqual((self.gen_root / kept_rel).read_text(), "in-source")
        self.assertEqual(
            (self.gen_root / missing_rel).read_text(),
            f"from-jiri:{missing_rel}",
        )

    def test_in_source_empty_or_cache_hash_only_dir_falls_back_to_jiri(
        self,
    ) -> None:
        empty_rel = str(Path("prebuilt") / "drivers" / "empty_pkg")
        stamp_rel = str(Path("prebuilt") / "drivers" / "stamp_only_pkg")
        (self.checkout_root / empty_rel).mkdir(parents=True, exist_ok=True)
        stamp_dir = self.checkout_root / stamp_rel
        stamp_dir.mkdir(parents=True, exist_ok=True)
        (stamp_dir / ".jiri_cache_hash").write_text("stale")

        self._write_fake_jiri(
            f"""printf '%s\\n' "$@" > "{self.args_log}"
out_dir="$3"
shift 3
for rel in "$@"; do
  mkdir -p "$out_dir/$rel"
  printf 'from-jiri:%s' "$rel" > "$out_dir/$rel/item.bin"
done
"""
        )

        result = self._run_wrapper(empty_rel, stamp_rel)
        self.assertEqual(result.returncode, 0, msg=result.stderr)
        recorded = self.args_log.read_text().splitlines()
        self.assertSequenceEqual(recorded[:2], ("fetch-package", "-output-dir"))
        self.assertSequenceEqual(recorded[3:], (empty_rel, stamp_rel))
        self.assertEqual(
            (self.gen_root / empty_rel / "item.bin").read_text(),
            f"from-jiri:{empty_rel}",
        )
        self.assertEqual(
            (self.gen_root / stamp_rel / "item.bin").read_text(),
            f"from-jiri:{stamp_rel}",
        )


if __name__ == "__main__":
    unittest.main()
