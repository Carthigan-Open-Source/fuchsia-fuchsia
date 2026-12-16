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

    def test_main_cleans_up_empty_temps_dir(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            depfile = root / "bin.d"
            depfile.write_text("bin: main.rs\n", encoding="utf-8")
            temps_dir = root / "bin.rustc_temps"
            temps_dir.mkdir()

            rc = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--cleanup-temps-dir",
                    str(temps_dir),
                    "main.rs",
                )
            )
            self.assertEqual(rc, 0)
            self.assertFalse(temps_dir.exists())

    def test_main_cleans_up_temps_dir_when_exempt_or_verify_fails(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            exempt_temps_dir = root / "exempt.rustc_temps"
            exempt_temps_dir.mkdir()
            rc_exempt = finalize_rust_depfile.main(
                (
                    "--label",
                    "//third_party/rust_crates:foo",
                    "--depfile",
                    str(root / "unused.d"),
                    "--cleanup-temps-dir",
                    str(exempt_temps_dir),
                )
            )
            self.assertEqual(rc_exempt, 0)
            self.assertFalse(exempt_temps_dir.exists())

            depfile = root / "bin.d"
            depfile.write_text("bin: main.rs extra.rs\n", encoding="utf-8")
            fail_temps_dir = root / "fail.rustc_temps"
            fail_temps_dir.mkdir()
            rc_fail = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--cleanup-temps-dir",
                    str(fail_temps_dir),
                    "main.rs",
                )
            )
            self.assertEqual(rc_fail, 1)
            self.assertFalse(fail_temps_dir.exists())

    def test_main_cleanup_temps_dir_ignores_missing_and_nonempty(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            depfile = root / "bin.d"
            depfile.write_text("bin: main.rs\n", encoding="utf-8")

            rc_missing = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--cleanup-temps-dir",
                    str(root / "missing.rustc_temps"),
                    "main.rs",
                )
            )
            self.assertEqual(rc_missing, 0)

            nonempty_dir = root / "saved.rustc_temps"
            nonempty_dir.mkdir()
            saved_obj = nonempty_dir / "foo.rcgu.o"
            saved_obj.write_bytes(b"obj")
            rc_nonempty = finalize_rust_depfile.main(
                (
                    "--label",
                    "//src/foo:bin",
                    "--depfile",
                    str(depfile),
                    "--cleanup-temps-dir",
                    str(nonempty_dir),
                    "main.rs",
                )
            )
            self.assertEqual(rc_nonempty, 0)
            self.assertTrue(saved_obj.exists())

    def test_rustflags_enable_save_temps(self) -> None:
        enabled_cases: tuple[tuple[str, ...], ...] = (
            ("-Csave-temps",),
            ("-C", "save-temps"),
            ("-Csave_temps",),
            ("-C", "save_temps=yes"),
            ("-Csave-temps=true",),
            ("-Csave-temps=y",),
            ("-Csave-temps=on",),
            ("--codegen=save-temps",),
            ("--codegen", "save-temps=yes"),
            ("-Csave-temps=no", "-C", "save-temps"),
        )
        for flags in enabled_cases:
            with self.subTest(enabled=flags):
                self.assertTrue(
                    finalize_rust_depfile._rustflags_enable_save_temps(flags)
                )

        disabled_cases: tuple[tuple[str, ...], ...] = (
            (),
            ("--save-temps",),
            ("-Clink-arg=--save-temps",),
            ("-Cmetadata=save-temps",),
            ("-Csave-temps=no",),
            ("-Csave-temps=false",),
            ("-C", "save-temps=n"),
            ("-C", "save-temps=off"),
            ("--codegen=save_temps=false",),
            ("-C", "save-temps", "-Csave-temps=no"),
            ("--", "-C", "save-temps"),
            ("-C",),
        )
        for flags in disabled_cases:
            with self.subTest(disabled=flags):
                self.assertFalse(
                    finalize_rust_depfile._rustflags_enable_save_temps(flags)
                )

    def test_main_cleanup_temps_on_failure_removes_unless_save_temps(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)

            # Missing directory is ignored cleanly.
            rc_missing = finalize_rust_depfile.main(
                (
                    "--cleanup-temps-on-failure",
                    str(root / "missing.rustc_temps"),
                    "--",
                    "-Copt-level=2",
                )
            )
            self.assertEqual(rc_missing, 0)

            # Non-empty directory with leftover CGUs is removed when
            # `-C save-temps` is not enabled.
            stale_dir = root / "stale.rustc_temps"
            nested = stale_dir / "nested"
            nested.mkdir(parents=True)
            (nested / "foo.rcgu.o").write_bytes(b"obj")
            rc_removed = finalize_rust_depfile.main(
                (
                    "--cleanup-temps-on-failure",
                    str(stale_dir),
                    "--",
                    "--remote-flag=--label='//src/foo:bin'",
                    "-Copt-level=2",
                    "-Csave-temps=no",
                )
            )
            self.assertEqual(rc_removed, 0)
            self.assertFalse(stale_dir.exists())

            # Non-empty directory is preserved when `-C save-temps` is enabled.
            saved_dir = root / "saved.rustc_temps"
            saved_dir.mkdir()
            saved_obj = saved_dir / "foo.rcgu.o"
            saved_obj.write_bytes(b"obj")
            rc_preserved = finalize_rust_depfile.main(
                (
                    "--cleanup-temps-on-failure",
                    str(saved_dir),
                    "--",
                    "-Copt-level=2",
                    "-C",
                    "save-temps",
                    "--help",
                )
            )
            self.assertEqual(rc_preserved, 0)
            self.assertTrue(saved_obj.exists())


if __name__ == "__main__":
    unittest.main()
