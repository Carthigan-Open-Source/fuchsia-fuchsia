#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import pathlib
import struct
import tempfile
import unittest

from build.bazel.scripts import copy_bazel_debug_symbols


def _make_elf_with_build_id(build_id: bytes) -> bytes:
    """Create a minimal ELF64 binary containing a PT_NOTE GNU BuildID."""
    note_name = b"GNU\x00"
    note_header = struct.pack("<III", len(note_name), len(build_id), 3)
    note_data = note_header + note_name + build_id
    elf_header_size = 64
    ph_size = 56
    ph_offset = elf_header_size
    note_offset = elf_header_size + ph_size
    elf_header = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        2,
        0x3E,
        1,
        0,
        ph_offset,
        0,
        0,
        elf_header_size,
        ph_size,
        1,
        0,
        0,
        0,
    )
    ph = struct.pack(
        "<IIQQQQQQ",
        4,
        4,
        note_offset,
        0,
        0,
        len(note_data),
        len(note_data),
        4,
    )
    return elf_header + ph + note_data


class CopyBazelDebugSymbolsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.addCleanup(self._td.cleanup)
        self.root = pathlib.Path(self._td.name)
        self.fuchsia_dir = self.root / "fuchsia"
        self.build_dir = self.fuchsia_dir / "out" / "default"
        self.fuchsia_dir.mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".jiri_manifest").write_text("")
        (self.fuchsia_dir / "build" / "bazel" / "config").mkdir(
            parents=True, exist_ok=True
        )
        (
            self.fuchsia_dir / "build" / "bazel" / "config" / "bazel_top_dir"
        ).write_text("gen/build/bazel\n")
        self.execroot = (
            self.build_dir
            / "gen"
            / "build"
            / "bazel"
            / "output_base"
            / "execroot"
            / "_main"
        )
        self.execroot.mkdir(parents=True, exist_ok=True)
        self.build_dir.mkdir(parents=True, exist_ok=True)

    def test_missing_manifests_returns_error(self) -> None:
        self.assertEqual(
            copy_bazel_debug_symbols.main((str(self.build_dir),)), 1
        )

    def test_empty_test_manifests_returns_zero(self) -> None:
        (self.build_dir / "bazel_host_tests.debug_symbols.json").write_text(
            "[]\n"
        )
        (self.build_dir / "bazel_device_tests.debug_symbols.json").write_text(
            "[]\n"
        )
        self.assertEqual(
            copy_bazel_debug_symbols.main((str(self.build_dir),)), 0
        )
        self.assertFalse((self.build_dir / ".build-id").exists())

    def test_copies_from_test_manifests(self) -> None:
        build_id = bytes.fromhex("aabbccddeeff00112233")
        elf_rel = "bazel-out/x86_64-opt/bin/src/foo/my_test"
        elf_path = self.execroot / elf_rel
        elf_path.parent.mkdir(parents=True, exist_ok=True)
        elf_path.write_bytes(_make_elf_with_build_id(build_id))

        debug_rel = os.path.relpath(elf_path, self.build_dir)
        (self.build_dir / "bazel_host_tests.debug_symbols.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": "x64",
                        "debug": debug_rel,
                        "label": "//src/foo:my_test",
                        "os": "linux",
                    }
                ]
            )
        )
        (self.build_dir / "bazel_device_tests.debug_symbols.json").write_text(
            "[]\n"
        )

        self.assertEqual(
            copy_bazel_debug_symbols.main((str(self.build_dir),)), 0
        )
        copied = (
            self.build_dir
            / ".build-id"
            / build_id.hex()[:2]
            / f"{build_id.hex()[2:]}.debug"
        )
        self.assertTrue(copied.is_file())
        self.assertEqual(copied.read_bytes(), elf_path.read_bytes())
        self.assertTrue(os.path.samefile(copied, elf_path))
        self.assertEqual(copied.stat().st_nlink, 2)

    def test_bep_mode_missing_or_empty_returns_zero(self) -> None:
        missing_bep = self.root / "missing_bep.json"
        self.assertEqual(
            copy_bazel_debug_symbols.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--bep-file",
                    str(missing_bep),
                    str(self.build_dir),
                )
            ),
            0,
        )

        empty_bep = self.root / "empty_bep.json"
        empty_bep.write_text("")
        self.assertEqual(
            copy_bazel_debug_symbols.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--bep-file",
                    str(empty_bep),
                    str(self.build_dir),
                )
            ),
            0,
        )

    def test_bep_mode_no_manifests_returns_zero(self) -> None:
        bep_file = self.root / "no_manifests_bep.json"
        bep_file.write_text(
            json.dumps(
                {
                    "id": {"targetCompleted": {"label": "//src:no_elf"}},
                    "completed": {"success": True},
                }
            )
            + "\n"
        )
        self.assertEqual(
            copy_bazel_debug_symbols.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--bep-file",
                    str(bep_file),
                    str(self.build_dir),
                )
            ),
            0,
        )
        self.assertFalse((self.build_dir / ".build-id").exists())

    def test_bep_mode_copies_main_and_external_repo_symbols(self) -> None:
        main_bid = bytes.fromhex("112233445566778899aa")
        ext_bid = bytes.fromhex("fedcba98765432101122")

        main_elf_rel = "bazel-out/x86_64-opt/bin/src/bar/bar_bin"
        ext_elf_rel = "bazel-out/x86_64-opt/bin/external/some_repo+/ext_bin"
        main_manifest_rel = (
            "bazel-out/x86_64-opt/bin/src/bar/bar_bin.debug_symbols.json"
        )
        ext_manifest_rel = "bazel-out/x86_64-opt/bin/external/some_repo+/ext_bin.debug_symbols.json"

        for rel, bid in ((main_elf_rel, main_bid), (ext_elf_rel, ext_bid)):
            p = self.execroot / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(_make_elf_with_build_id(bid))

        (self.execroot / main_manifest_rel).write_text(
            json.dumps(
                [
                    {
                        "cpu": "x64",
                        "debug": main_elf_rel,
                        "label": "@@//src/bar:bar_bin",
                        "os": "linux",
                    }
                ]
            )
        )
        (self.execroot / ext_manifest_rel).write_text(
            json.dumps(
                [
                    {
                        "cpu": "x64",
                        "debug": ext_elf_rel,
                        "label": "@@some_repo+//:ext_bin",
                        "os": "linux",
                    }
                ]
            )
        )

        bep_events = (
            {
                "id": {"namedSet": {"id": "ns_main"}},
                "namedSetOfFiles": {
                    "files": [
                        {
                            "name": "src/bar/bar_bin.debug_symbols.json",
                            "pathPrefix": ["bazel-out", "x86_64-opt", "bin"],
                        }
                    ]
                },
            },
            {
                "id": {"namedSet": {"id": "ns_ext"}},
                "namedSetOfFiles": {
                    "files": [
                        {
                            "name": "external/some_repo+/ext_bin.debug_symbols.json",
                            "pathPrefix": ["bazel-out", "x86_64-opt", "bin"],
                        }
                    ]
                },
            },
            {
                "id": {
                    "targetCompleted": {
                        "label": "//src/bar:bar_bin",
                        "aspect": "//build/bazel/debug_symbols:aspects.bzl%generate_manifest",
                    }
                },
                "completed": {
                    "success": True,
                    "outputGroup": [
                        {
                            "name": "debug_symbol_manifest",
                            "fileSets": [{"id": "ns_main"}],
                        }
                    ],
                },
            },
            {
                "id": {
                    "targetCompleted": {
                        "label": "@@some_repo+//:ext_bin",
                        "aspect": "//build/bazel/debug_symbols:aspects.bzl%generate_manifest",
                    }
                },
                "completed": {
                    "success": True,
                    "outputGroup": [
                        {
                            "name": "debug_symbol_manifest",
                            "fileSets": [{"id": "ns_ext"}],
                        }
                    ],
                },
            },
        )
        bep_file = self.root / "symbols_bep.json"
        bep_file.write_text("\n".join(json.dumps(e) for e in bep_events) + "\n")

        self.assertEqual(
            copy_bazel_debug_symbols.main(
                (
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--bep-file",
                    str(bep_file),
                    str(self.build_dir),
                )
            ),
            0,
        )

        for rel, bid in ((main_elf_rel, main_bid), (ext_elf_rel, ext_bid)):
            copied = (
                self.build_dir
                / ".build-id"
                / bid.hex()[:2]
                / f"{bid.hex()[2:]}.debug"
            )
            src = self.execroot / rel
            self.assertTrue(copied.is_file(), msg=f"Missing {copied}")
            self.assertEqual(copied.read_bytes(), src.read_bytes())
            self.assertTrue(os.path.samefile(copied, src))
            self.assertEqual(copied.stat().st_nlink, 2)

    def test_relinks_when_source_replaced_with_same_build_id(self) -> None:
        build_id = bytes.fromhex("aabbccddeeff00112233")
        elf_rel = "bazel-out/x86_64-opt/bin/src/foo/my_test"
        elf_path = self.execroot / elf_rel
        elf_path.parent.mkdir(parents=True, exist_ok=True)
        elf_bytes = _make_elf_with_build_id(build_id)
        elf_path.write_bytes(elf_bytes)

        debug_rel = os.path.relpath(elf_path, self.build_dir)
        (self.build_dir / "bazel_host_tests.debug_symbols.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": "x64",
                        "debug": debug_rel,
                        "label": "//src/foo:my_test",
                        "os": "linux",
                    }
                ]
            )
        )
        (self.build_dir / "bazel_device_tests.debug_symbols.json").write_text(
            "[]\n"
        )

        self.assertEqual(
            copy_bazel_debug_symbols.main((str(self.build_dir),)), 0
        )
        linked = (
            self.build_dir
            / ".build-id"
            / build_id.hex()[:2]
            / f"{build_id.hex()[2:]}.debug"
        )
        self.assertTrue(os.path.samefile(linked, elf_path))
        self.assertEqual(linked.stat().st_nlink, 2)

        # Simulate Bazel replacing the output file with a new inode carrying
        # the same BuildID.
        elf_path.unlink()
        elf_path.write_bytes(elf_bytes)
        self.assertEqual(linked.stat().st_nlink, 1)

        self.assertEqual(
            copy_bazel_debug_symbols.main((str(self.build_dir),)), 0
        )
        self.assertTrue(os.path.samefile(linked, elf_path))
        self.assertEqual(linked.stat().st_nlink, 2)


if __name__ == "__main__":
    unittest.main()
