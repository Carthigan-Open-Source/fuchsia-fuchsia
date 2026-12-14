#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import os
import pathlib
import tempfile
import unittest

import finalize_rust_depfile


class FinalizeRustDepfileTest(unittest.TestCase):
    def test_merge_filters_ephemeral_and_deduplicates(self) -> None:
        with (
            tempfile.TemporaryDirectory() as td,
            tempfile.TemporaryDirectory() as build_td,
        ):
            root = pathlib.Path(td)
            scrt1 = root / "Scrt1.o"
            libc = root / "libc.so"
            rlib = root / "libstd.rlib"
            ephemeral_rcgu = root / "foo.1234-cgu.0.rcgu.o"
            ephemeral_tmp = root / "rustc_tmp_list"

            scrt1.write_bytes(b"scrt1")
            libc.write_bytes(b"libc")
            rlib.write_bytes(b"rlib")

            depfile_text = (
                f"exe.unstripped/foo: src/main.rs {os.path.relpath(rlib, build_td)}\n\n"
                "src/main.rs:\n"
            )
            link_depfile_text = (
                "exe.unstripped/foo: \\\n"
                f" {scrt1} \\\n"
                f" {ephemeral_rcgu} \\\n"
                f" {ephemeral_tmp} \\\n"
                f" {rlib} \\\n"
                f" {libc} \\\n"
                f" {scrt1}\n\n"
                f"{scrt1}:\n\n"
                f"{libc}:\n"
            )

            merged = finalize_rust_depfile._merge_link_depfile_text(
                depfile_text, link_depfile_text, cwd=build_td
            )
            self.assertEqual(
                merged,
                f"{depfile_text}exe.unstripped/foo: {scrt1} {libc}\n",
            )

    def test_merge_prefers_rustc_primary_target_and_relativizes_in_tree_paths(
        self,
    ) -> None:
        with (
            tempfile.TemporaryDirectory() as checkout_td,
            tempfile.TemporaryDirectory() as external_td,
        ):
            checkout = pathlib.Path(checkout_td)
            build_dir = checkout / "out" / "default"
            scrt1 = build_dir / "gen" / "sysroot" / "Scrt1.o"
            prebuilt = checkout / "prebuilt" / "clang" / "libbuiltins.a"
            external = pathlib.Path(external_td) / "system_libc.so"

            scrt1.parent.mkdir(parents=True)
            prebuilt.parent.mkdir(parents=True)
            scrt1.write_bytes(b"scrt1")
            prebuilt.write_bytes(b"builtins")
            external.write_bytes(b"ext")

            depfile_text = "exe.unstripped/foo: ../../src/main.rs\n"
            link_depfile_text = (
                f"{build_dir / 'exe.unstripped' / 'foo'}: \\\n"
                f"  {scrt1} \\\n"
                f"  {prebuilt} \\\n"
                f"  {external}\n"
            )

            merged = finalize_rust_depfile._merge_link_depfile_text(
                depfile_text,
                link_depfile_text,
                cwd=str(build_dir),
                source_root=str(checkout),
            )
            self.assertEqual(
                merged,
                "exe.unstripped/foo: ../../src/main.rs\n"
                f"exe.unstripped/foo: gen/sysroot/Scrt1.o ../../prebuilt/clang/libbuiltins.a {external}\n",
            )

    def test_merge_excludes_edge_targets_to_avoid_self_cycles(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = pathlib.Path(td)
            out_bin = build_dir / "exe.unstripped" / "foo"
            alt_out = build_dir / "foo.rmeta"
            scrt1 = build_dir / "Scrt1.o"
            out_bin.parent.mkdir(parents=True)
            out_bin.write_bytes(b"bin")
            alt_out.write_bytes(b"rmeta")
            scrt1.write_bytes(b"scrt1")

            depfile_text = "exe.unstripped/foo: src/main.rs\n"
            link_depfile_text = (
                f"{out_bin} {alt_out}: \\\n"
                f"  {out_bin} \\\n"
                f"  {alt_out} \\\n"
                f"  {scrt1}\n"
            )

            merged = finalize_rust_depfile._merge_link_depfile_text(
                depfile_text,
                link_depfile_text,
                cwd=str(build_dir),
            )
            self.assertEqual(
                merged,
                "exe.unstripped/foo: src/main.rs\n"
                "exe.unstripped/foo: Scrt1.o\n",
            )

    def test_merge_handles_escaped_spaces_and_special_chars(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            spaced = root / "dir with space" / "Scrt1$1.o"
            spaced.parent.mkdir(parents=True)
            spaced.write_bytes(b"obj")

            depfile_text = "out/bin: src/main.rs"
            escaped_in = r"dir\ with\ space/Scrt1$$1.o"
            link_depfile_text = f"out/bin: \\\n  {escaped_in}\n"

            merged = finalize_rust_depfile._merge_link_depfile_text(
                depfile_text, link_depfile_text, cwd=str(root)
            )
            self.assertEqual(
                merged,
                f"out/bin: src/main.rs\nout/bin: {escaped_in}\n",
            )

    def test_merge_noop_when_all_deps_filtered(self) -> None:
        depfile_text = "out/bin: src/main.rs\n"
        link_depfile_text = "out/bin: /nonexistent/foo.rcgu.o\n"
        merged = finalize_rust_depfile._merge_link_depfile_text(
            depfile_text, link_depfile_text
        )
        self.assertEqual(merged, depfile_text)

    def test_merge_skips_existing_rcgu_object(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            scrt1 = root / "Scrt1.o"
            scrt1.write_bytes(b"scrt1")
            rcgu = root / "foo.rustc_link_symbols.rcgu.o"
            rcgu.write_bytes(b"ephemeral")

            depfile_text = "exe.unstripped/foo: src/main.rs\n"
            link_depfile_text = (
                f"exe.unstripped/foo: \\\n  {scrt1} \\\n  {rcgu}\n"
            )
            merged = finalize_rust_depfile._merge_link_depfile_text(
                depfile_text, link_depfile_text, cwd=str(root)
            )
            self.assertEqual(
                merged,
                "exe.unstripped/foo: src/main.rs\n"
                "exe.unstripped/foo: Scrt1.o\n",
            )

    def test_main_verifies_then_merges_and_unlinks_link_depfile(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            scrt1 = root / "Scrt1.o"
            scrt1.write_bytes(b"scrt1")
            depfile = root / "bin.d"
            link_depfile = root / "bin.link.d"
            depfile.write_text(
                "exe.unstripped/bin: main.rs\n", encoding="utf-8"
            )
            link_depfile.write_text(
                f"exe.unstripped/bin: \\\n  {scrt1} \\\n  {root / 'gone.rcgu.o'}\n",
                encoding="utf-8",
            )

            rc = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--link-depfile",
                    str(link_depfile),
                    "main.rs",
                )
            )
            self.assertEqual(rc, 0)
            self.assertFalse(link_depfile.exists())
            expected_scrt1 = (
                os.path.relpath(scrt1)
                if os.path.commonpath((os.getcwd(), str(scrt1))) == os.getcwd()
                else str(scrt1)
            )
            self.assertEqual(
                depfile.read_text(encoding="utf-8"),
                f"exe.unstripped/bin: main.rs\nexe.unstripped/bin: {expected_scrt1}\n",
            )

    def test_main_rejects_unlisted_source_before_merge(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            scrt1 = root / "Scrt1.o"
            scrt1.write_bytes(b"scrt1")
            depfile = root / "bin.d"
            link_depfile = root / "bin.link.d"
            depfile.write_text(
                "exe.unstripped/bin: main.rs extra.rs\n", encoding="utf-8"
            )
            link_depfile.write_text(
                f"exe.unstripped/bin: {scrt1}\n", encoding="utf-8"
            )

            rc = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--link-depfile",
                    str(link_depfile),
                    "main.rs",
                )
            )
            self.assertEqual(rc, 1)
            self.assertTrue(link_depfile.exists())

    def test_main_merges_even_when_verification_exempt(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            scrt1 = root / "Scrt1.o"
            scrt1.write_bytes(b"scrt1")
            depfile = root / "bin.d"
            link_depfile = root / "bin.link.d"
            depfile.write_text(
                "exe.unstripped/bin: unlisted.rs\n", encoding="utf-8"
            )
            link_depfile.write_text(
                f"exe.unstripped/bin: {scrt1}\n", encoding="utf-8"
            )

            rc = finalize_rust_depfile.main(
                (
                    "--label",
                    "//third_party/rust_crates:foo",
                    "--depfile",
                    str(depfile),
                    "--link-depfile",
                    str(link_depfile),
                )
            )
            self.assertEqual(rc, 0)
            self.assertFalse(link_depfile.exists())
            self.assertIn("Scrt1.o", depfile.read_text(encoding="utf-8"))

    def test_parse_stop_after_first_non_phony(self) -> None:
        text = (
            "# leading comment\n"
            "phony_only:\n"
            "out.rlib: a.rs \\\n"
            "  b.rs\n"
            "a.rs:\n"
            "b.rs:\n"
            "second.rlib: c.rs\n"
        )
        rules = finalize_rust_depfile._parse_depfile_rules(
            text, stop_after_first_non_phony=True
        )
        self.assertSequenceEqual(
            rules,
            (
                (("phony_only",), ()),
                (("out.rlib",), ("a.rs", "b.rs")),
            ),
        )

    def test_parse_unescaped_colon_in_target_and_phony(self) -> None:
        text = (
            "/tmp/out:1/a.out: /tmp/user@host:1/dep.o\n"
            "/tmp/user@host:1/dep.o:\n"
        )
        rules = finalize_rust_depfile._parse_depfile_rules(text)
        self.assertSequenceEqual(
            rules,
            (
                (("/tmp/out:1/a.out",), ("/tmp/user@host:1/dep.o",)),
                (("/tmp/user@host:1/dep.o",), ()),
            ),
        )

    def test_escape_depfile_path_doubles_backslash_before_space(self) -> None:
        for raw, escaped in (
            ("dir\\ with\\ space.o", "dir\\\\\\ with\\\\\\ space.o"),
            ("two\\\\ spaces.o", "two\\\\\\\\\\ spaces.o"),
            ("a\\#1\\:2.o", "a\\\\\\#1\\\\\\:2.o"),
        ):
            self.assertEqual(
                finalize_rust_depfile._escape_depfile_path(raw), escaped
            )
            self.assertSequenceEqual(
                finalize_rust_depfile._split_depfile_tokens(escaped), (raw,)
            )

    def test_main_exempt_skips_depfile_read_without_link_depfile(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            missing_depfile = pathlib.Path(td) / "nonexistent.d"
            rc = finalize_rust_depfile.main(
                (
                    "--label",
                    "//third_party/rust_crates:foo",
                    "--depfile",
                    str(missing_depfile),
                )
            )
            self.assertEqual(rc, 0)
            rc_skip = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:rlib",
                    "--depfile",
                    str(missing_depfile),
                    "../../build/rust/__SKIP_ENFORCEMENT__.rs",
                )
            )
            self.assertEqual(rc_skip, 0)
            sources_file = pathlib.Path(td) / "foo.rust_sources"
            sources_file.write_text(
                "../../build/rust/__SKIP_ENFORCEMENT__.rs\n", encoding="utf-8"
            )
            rc_file_skip = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(missing_depfile),
                    "--sources-file",
                    str(sources_file),
                )
            )
            self.assertEqual(rc_file_skip, 0)

    def test_main_fails_if_link_depfile_missing(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            depfile = root / "bin.d"
            depfile.write_text("bin: main.rs\n", encoding="utf-8")

            with self.assertRaises(FileNotFoundError):
                finalize_rust_depfile.main(
                    (
                        "--label",
                        "//src/foo:bin",
                        "--depfile",
                        str(depfile),
                        "--link-depfile",
                        str(root / "missing.link.d"),
                        "main.rs",
                    )
                )


if __name__ == "__main__":
    unittest.main()
