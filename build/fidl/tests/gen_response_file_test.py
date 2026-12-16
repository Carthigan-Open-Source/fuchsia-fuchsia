#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for gen_response_file.py."""

import os
import pathlib
import tempfile
import unittest

import gen_response_file


class GenResponseFileTest(unittest.TestCase):
    def setUp(self) -> None:
        temp_dir = tempfile.TemporaryDirectory()
        self.addCleanup(temp_dir.cleanup)
        self.root = pathlib.Path(temp_dir.name)

    def test_generates_libraries_and_response_file(self) -> None:
        dep_a = self.root / "dep_a.libraries"
        dep_b = self.root / "dep_b.libraries"
        dep_a.write_text("a1.fidl a2.fidl\nshared.fidl\n")
        dep_b.write_text("shared.fidl\nb1.fidl\n")

        out_libraries = self.root / "out" / "foo.libraries"
        out_response = self.root / "out" / "foo.args"

        gen_response_file.main(
            (
                "--out-libraries",
                str(out_libraries),
                "--out-response-file",
                str(out_response),
                "--sources",
                "z.fidl",
                "a.fidl",
                "--dep-libraries",
                str(dep_a),
                str(dep_b),
                "--json",
                "foo.fidl.json",
                "--name",
                "fuchsia.foo",
            )
        )

        self.assertEqual(
            out_libraries.read_text(),
            "a1.fidl a2.fidl\nshared.fidl\nb1.fidl\na.fidl z.fidl\n",
        )
        self.assertEqual(
            out_response.read_text(),
            "--json foo.fidl.json --name fuchsia.foo "
            "--files a1.fidl a2.fidl --files shared.fidl "
            "--files b1.fidl --files a.fidl z.fidl\n",
        )

    def test_preserves_mtime_when_outputs_unchanged(self) -> None:
        dep = self.root / "dep.libraries"
        dep.write_text("dep.fidl\n")
        out_libraries = self.root / "out" / "foo.libraries"
        out_response = self.root / "out" / "foo.args"
        argv = (
            "--out-libraries",
            str(out_libraries),
            "--out-response-file",
            str(out_response),
            "--sources",
            "foo.fidl",
            "--dep-libraries",
            str(dep),
            "--name",
            "fuchsia.foo",
        )

        gen_response_file.main(argv)
        old_mtime_ns = 1_600_000_000_000_000_000
        os.utime(out_libraries, ns=(old_mtime_ns, old_mtime_ns))
        os.utime(out_response, ns=(old_mtime_ns, old_mtime_ns))

        # Re-run with identical inputs; both output mtimes must stay unchanged.
        gen_response_file.main(argv)

        self.assertEqual(out_libraries.stat().st_mtime_ns, old_mtime_ns)
        self.assertEqual(out_response.stat().st_mtime_ns, old_mtime_ns)

    def test_updates_only_changed_outputs(self) -> None:
        out_libraries = self.root / "out" / "foo.libraries"
        out_response = self.root / "out" / "foo.args"
        base_argv = (
            "--out-libraries",
            str(out_libraries),
            "--out-response-file",
            str(out_response),
            "--sources",
            "foo.fidl",
        )

        gen_response_file.main((*base_argv, "--name", "fuchsia.foo"))
        old_mtime_ns = 1_600_000_000_000_000_000
        os.utime(out_libraries, ns=(old_mtime_ns, old_mtime_ns))
        os.utime(out_response, ns=(old_mtime_ns, old_mtime_ns))

        # Changing only forwarded fidlc args updates out_response_file while
        # preserving out_libraries mtime.
        gen_response_file.main((*base_argv, "--name", "fuchsia.bar"))

        self.assertEqual(out_libraries.stat().st_mtime_ns, old_mtime_ns)
        self.assertGreater(out_response.stat().st_mtime_ns, old_mtime_ns)
        self.assertEqual(
            out_response.read_text(),
            "--name fuchsia.bar --files foo.fidl\n",
        )

        # Changing sources updates both outputs.
        os.utime(out_response, ns=(old_mtime_ns, old_mtime_ns))
        gen_response_file.main(
            (
                "--out-libraries",
                str(out_libraries),
                "--out-response-file",
                str(out_response),
                "--sources",
                "foo.fidl",
                "bar.fidl",
                "--name",
                "fuchsia.bar",
            )
        )
        self.assertGreater(out_libraries.stat().st_mtime_ns, old_mtime_ns)
        self.assertGreater(out_response.stat().st_mtime_ns, old_mtime_ns)
        self.assertEqual(out_libraries.read_text(), "bar.fidl foo.fidl\n")
        self.assertEqual(
            out_response.read_text(),
            "--name fuchsia.bar --files bar.fidl foo.fidl\n",
        )


if __name__ == "__main__":
    unittest.main()
