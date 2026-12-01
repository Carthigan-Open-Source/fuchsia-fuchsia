#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit-tests for strip_host_tool.py."""

import os
import stat
import tempfile
import unittest
from pathlib import Path
from unittest import mock

from build.bazel.scripts import strip_host_tool


class StripHostToolTest(unittest.TestCase):
    def setUp(self) -> None:
        self._temp_dir = tempfile.TemporaryDirectory()
        self.root = Path(self._temp_dir.name)
        self.fake_objcopy = self.root / "fake-llvm-objcopy"
        self.calls_log = self.root / "objcopy_calls.log"
        self.env_log = self.root / "objcopy_env.log"
        self._write_fake_objcopy()

    def tearDown(self) -> None:
        self._temp_dir.cleanup()

    def _write_fake_objcopy(self, fail_if_called: bool = False) -> None:
        if fail_if_called:
            script = (
                "#!/bin/sh\necho 'objcopy should not be called' >&2\nexit 1\n"
            )
        else:
            script = f"""#!/bin/sh
set -eu
echo "$@" >> "{self.calls_log}"
printf 'RUNFILES_DIR=%s\\nRUNFILES_MANIFEST_FILE=%s\\n' "${{RUNFILES_DIR:-}}" "${{RUNFILES_MANIFEST_FILE:-}}" > "{self.env_log}"
flag="$1"
src="$2"
dst="$3"
if [ "$flag" != "--strip-all" ]; then
  echo "unexpected flag: $flag" >&2
  exit 1
fi
printf '\\177ELFstripped' > "$dst"
chmod 0555 "$dst"
"""
        self.fake_objcopy.write_text(script)
        self.fake_objcopy.chmod(0o755)

    def test_strips_elf_to_single_output(self) -> None:
        src = self.root / "unstripped" / "tool"
        src.parent.mkdir(parents=True)
        src.write_bytes(b"\x7fELF" + b"debug-data" * 16)
        src.chmod(0o555)

        dst = self.root / "out" / "tool"
        rc = strip_host_tool.main(
            [
                "--objcopy",
                str(self.fake_objcopy),
                "--input",
                str(src),
                "--output",
                str(dst),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(dst.read_bytes(), b"\x7fELFstripped")
        mode = dst.stat().st_mode
        self.assertTrue(mode & stat.S_IXUSR)
        self.assertTrue(mode & stat.S_IWUSR)
        self.assertEqual(
            self.calls_log.read_text().splitlines(),
            [f"--strip-all {src} {dst}"],
        )

    def test_strips_elf_to_multiple_outputs_replacing_readonly(self) -> None:
        src = self.root / "unstripped" / "tool"
        src.parent.mkdir(parents=True)
        src.write_bytes(b"\x7fELFpayload")
        src.chmod(0o755)

        dst1 = self.root / "dir1" / "tool"
        dst2 = self.root / "dir2" / "tool"
        dst1.parent.mkdir(parents=True)
        dst2.parent.mkdir(parents=True)
        dst1.write_bytes(b"stale1")
        dst1.chmod(0o444)
        dst2.write_bytes(b"stale2")
        dst2.chmod(0o444)

        rc = strip_host_tool.main(
            [
                "--objcopy",
                str(self.fake_objcopy),
                "--input",
                str(src),
                "--output",
                str(dst1),
                "--output",
                str(dst2),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(dst1.read_bytes(), b"\x7fELFstripped")
        self.assertEqual(dst2.read_bytes(), b"\x7fELFstripped")
        self.assertEqual(dst1.stat().st_ino, dst2.stat().st_ino)
        self.assertEqual(len(self.calls_log.read_text().splitlines()), 1)

    def test_copies_non_elf_without_invoking_objcopy(self) -> None:
        self._write_fake_objcopy(fail_if_called=True)
        src = self.root / "unstripped" / "script_tool"
        src.parent.mkdir(parents=True)
        src.write_text("#!/bin/sh\necho hello\n")
        src.chmod(0o555)

        dst1 = self.root / "out1" / "script_tool"
        dst2 = self.root / "out2" / "script_tool"
        rc = strip_host_tool.main(
            [
                "--objcopy",
                str(self.fake_objcopy),
                "--input",
                str(src),
                "--output",
                str(dst1),
                "--output",
                str(dst2),
            ]
        )
        self.assertEqual(rc, 0)
        self.assertEqual(dst1.read_text(), "#!/bin/sh\necho hello\n")
        self.assertEqual(dst2.read_text(), "#!/bin/sh\necho hello\n")
        self.assertTrue(dst1.stat().st_mode & stat.S_IXUSR)
        self.assertTrue(dst1.stat().st_mode & stat.S_IWUSR)

    def test_sanitizes_runfiles_env_vars(self) -> None:
        src = self.root / "unstripped" / "tool"
        src.parent.mkdir(parents=True)
        src.write_bytes(b"\x7fELFpayload")
        dst = self.root / "out" / "tool"

        with mock.patch.dict(
            os.environ,
            {
                "RUNFILES_DIR": "/fake/runfiles",
                "RUNFILES_MANIFEST_FILE": "/fake/manifest",
            },
        ):
            rc = strip_host_tool.main(
                [
                    "--objcopy",
                    str(self.fake_objcopy),
                    "--input",
                    str(src),
                    "--output",
                    str(dst),
                ]
            )
        self.assertEqual(rc, 0)
        self.assertEqual(
            self.env_log.read_text(),
            "RUNFILES_DIR=\nRUNFILES_MANIFEST_FILE=\n",
        )


if __name__ == "__main__":
    unittest.main()
