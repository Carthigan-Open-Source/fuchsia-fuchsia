#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import pathlib
import subprocess
import sys
import tempfile
import unittest
from unittest import mock

import export_rules_fuchsia


class ExportRulesFuchsiaTest(unittest.TestCase):
    def test_copy_tree_excludes_agents_skills_and_readmes(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            src = root / "src"
            dst = root / "dst"

            (src / "subdir").mkdir(parents=True)
            (src / "subdir/rules.bzl").write_text("# rules")
            (src / "README.md").write_text("# top readme")
            (src / "subdir/README.md").write_text("# sub readme")
            (src / ".agents/skills/my-skill").mkdir(parents=True)
            (src / ".agents/skills/my-skill/SKILL.md").write_text("skill")
            (src / "subdir/.agents/skills/nested-skill").mkdir(parents=True)
            (src / "subdir/.agents/skills/nested-skill/SKILL.md").write_text(
                "nested skill"
            )
            (src / "skills/other-skill").mkdir(parents=True)
            (src / "skills/other-skill/SKILL.md").write_text("other")
            (src / "subdir/skills/nested").mkdir(parents=True)
            (src / "subdir/skills/nested/file.txt").write_text("nested")

            inputs = export_rules_fuchsia.copy_tree(src, dst)

            self.assertEqual(inputs, {src / "subdir/rules.bzl"})
            self.assertTrue((dst / "subdir/rules.bzl").is_file())
            self.assertFalse((dst / "README.md").exists())
            self.assertFalse((dst / "subdir/README.md").exists())
            self.assertFalse((dst / ".agents").exists())
            self.assertFalse((dst / "subdir/.agents").exists())
            self.assertFalse((dst / "skills").exists())
            self.assertFalse((dst / "subdir/skills").exists())

    def test_main_excludes_in_tree_docs_and_skills_from_export_and_depfile(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            fuchsia_dir = root / "fuchsia"
            sdk_dir = fuchsia_dir / "build/bazel_sdk/bazel_rules_fuchsia"
            common_dir = fuchsia_dir / "build/bazel_sdk/fuchsia_rules_common"
            output_dir = root / "out/rules_fuchsia"
            depfile = root / "out/rules_fuchsia.d"
            stamp = root / "out/rules_fuchsia.stamp"

            sdk_dir.mkdir(parents=True)
            (sdk_dir / "MODULE.bazel").write_text(
                'module(name = "rules_fuchsia")\n'
                "# BEGIN_FUCHSIA_IN_TREE_ONLY\n"
                'bazel_dep(name = "fuchsia_rules_common")\n'
                "# END_FUCHSIA_IN_TREE_ONLY\n"
            )
            (sdk_dir / "README.md").write_text("# sdk readme")
            (sdk_dir / "fuchsia/defs.bzl").parent.mkdir(parents=True)
            (sdk_dir / "fuchsia/defs.bzl").write_text(
                'load("@fuchsia_rules_common//bind:bindc.bzl", "bind")\n'
            )
            (sdk_dir / ".agents/skills/sdk-skill").mkdir(parents=True)
            (sdk_dir / ".agents/skills/sdk-skill/SKILL.md").write_text("sdk")

            (common_dir / "bind").mkdir(parents=True)
            (common_dir / "bind/bindc.bzl").write_text("bind = 1\n")
            (common_dir / "README.md").write_text("# common readme")
            (common_dir / ".agents/skills/common-skill").mkdir(parents=True)
            (common_dir / ".agents/skills/common-skill/SKILL.md").write_text(
                "common"
            )
            (common_dir / "skills/extra").mkdir(parents=True)
            (common_dir / "skills/extra/SKILL.md").write_text("extra")

            argv = [
                "export_rules_fuchsia.py",
                "--fuchsia-dir",
                str(fuchsia_dir),
                "--output-dir",
                str(output_dir),
                "--depfile",
                str(depfile),
                "--stamp",
                str(stamp),
            ]
            with mock.patch.object(sys, "argv", argv):
                rc = export_rules_fuchsia.main()

            self.assertEqual(rc, 0)
            self.assertTrue((output_dir / "fuchsia/defs.bzl").is_file())
            self.assertTrue(
                (output_dir / "fuchsia_rules_common/bind/bindc.bzl").is_file()
            )
            self.assertIn(
                "@rules_fuchsia//fuchsia_rules_common/bind:bindc.bzl",
                (output_dir / "fuchsia/defs.bzl").read_text(),
            )
            self.assertFalse((output_dir / "README.md").exists())
            self.assertFalse((output_dir / ".agents").exists())
            self.assertFalse(
                (output_dir / "fuchsia_rules_common/README.md").exists()
            )
            self.assertFalse(
                (output_dir / "fuchsia_rules_common/.agents").exists()
            )
            self.assertFalse(
                (output_dir / "fuchsia_rules_common/skills").exists()
            )

            depfile_text = depfile.read_text()
            self.assertNotIn("README.md", depfile_text)
            self.assertNotIn(".agents", depfile_text)
            self.assertNotIn("skills", depfile_text)
            self.assertTrue(stamp.is_file())

    def test_strip_ifttt_directives_single_and_multiline(self) -> None:
        source = (
            "# Regular comment mentioning LINT.IfChange stays.\n"
            "# LINT.IfChange\n"
            'VALUE = "# LINT.IfChange"\n'
            "# LINT.ThenChange(//build/foo.py)\n"
            "def f():\n"
            "    # LINT.IfChange(my_block)\n"
            "    x = 1\n"
            "    # LINT.ThenChange(\n"
            "    #   //build/config/BUILD.bazel:my_block,\n"
            "    #   //build/config/BUILD.gn:my_block,\n"
            "    # )\n"
            "    # LINT.IfChange(inline_close)\n"
            "    y = 2\n"
            "    # LINT.ThenChange(\n"
            "    #   //build/other.py:inline_close)\n"
            "    return x + y\n"
        )
        expected = (
            "# Regular comment mentioning LINT.IfChange stays.\n"
            'VALUE = "# LINT.IfChange"\n'
            "def f():\n"
            "    x = 1\n"
            "    y = 2\n"
            "    return x + y\n"
        )
        stripped = export_rules_fuchsia._strip_ifttt_directives(
            source, pathlib.Path("test.bzl")
        )
        self.assertEqual(stripped, expected)

    def test_strip_ifttt_directives_rejects_unterminated_multiline(
        self,
    ) -> None:
        unterminated_code = (
            "# LINT.ThenChange(\n" "#   //build/foo.py,\n" "REAL_CODE = 1\n"
        )
        with self.assertRaises(ValueError):
            export_rules_fuchsia._strip_ifttt_directives(
                unterminated_code, pathlib.Path("bad.bzl")
            )

        unterminated_eof = "# LINT.ThenChange(\n#   //build/foo.py,\n"
        with self.assertRaises(ValueError):
            export_rules_fuchsia._strip_ifttt_directives(
                unterminated_eof, pathlib.Path("eof.bzl")
            )

    def test_strip_ifttt_directives_does_not_split_unicode_separators(
        self,
    ) -> None:
        source = (
            "before = 1\n"
            "# LINT.IfChange\u2028injected_ls()\n"
            "# LINT.IfChange(a)\u2029injected_ps()\n"
            "# LINT.ThenChange(//foo)\x85injected_nel()\n"
            "# LINT.IfChange\rinjected_cr()\n"
            "# LINT.IfChange\r\n"
            "after = 2\r\n"
        )
        stripped = export_rules_fuchsia._strip_ifttt_directives(
            source, pathlib.Path("trojan.py")
        )
        self.assertEqual(stripped, "before = 1\nafter = 2\r\n")

        marked = (
            "keep = 1\n"
            "# BEGIN_FUCHSIA_IN_TREE_ONLY\u2028injected()\n"
            "dropped = 2\n"
            "# END_FUCHSIA_IN_TREE_ONLY\u2028also_injected()\n"
            "keep = 3\n"
        )
        self.assertEqual(
            export_rules_fuchsia.remove_marked_section_lines(
                marked,
                "BEGIN_FUCHSIA_IN_TREE_ONLY",
                "END_FUCHSIA_IN_TREE_ONLY",
            ),
            "keep = 1\nkeep = 3\n",
        )

    @mock.patch.object(
        export_rules_fuchsia, "subprocess", autospec=True, spec_set=True
    )
    def test_main_strips_ifttt_and_runs_buildifier_only_on_bazel_files(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=0
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            root = pathlib.Path(tmpdir)
            fuchsia_dir = root / "fuchsia"
            sdk_dir = fuchsia_dir / "build/bazel_sdk/bazel_rules_fuchsia"
            common_dir = fuchsia_dir / "build/bazel_sdk/fuchsia_rules_common"
            output_dir = root / "out/rules_fuchsia"
            fake_buildifier = root / "buildifier"
            fake_buildifier.write_text("")

            sdk_dir.mkdir(parents=True)
            (sdk_dir / "MODULE.bazel").write_text(
                'module(name = "rules_fuchsia")\n'
                "# BEGIN_FUCHSIA_IN_TREE_ONLY\n"
                'bazel_dep(name = "fuchsia_rules_common")\n'
                "# END_FUCHSIA_IN_TREE_ONLY\n"
            )
            (sdk_dir / "flags.template").write_text(
                "flag(\n"
                "    # LINT.IfChange\n"
                '    name = "api_level",\n'
                "    # LINT.ThenChange(//build/api.bzl)\n"
                ")\n"
            )

            (common_dir / "build_flags").mkdir(parents=True)
            (common_dir / "build_flags/providers.bzl").write_text(
                "# LINT.IfChange(Providers)\n"
                "Providers = provider()\n"
                "# LINT.ThenChange(\n"
                "#   //build/bazel/scripts/flags.py:Providers,\n"
                "# )\n"
            )

            argv = [
                "export_rules_fuchsia.py",
                "--fuchsia-dir",
                str(fuchsia_dir),
                "--output-dir",
                str(output_dir),
                "--buildifier",
                str(fake_buildifier),
            ]
            with mock.patch.object(sys, "argv", argv):
                rc = export_rules_fuchsia.main()

            self.assertEqual(rc, 0)
            self.assertEqual(
                (output_dir / "flags.template").read_text(),
                'flag(\n    name = "api_level",\n)\n',
            )
            self.assertEqual(
                (
                    output_dir
                    / "fuchsia_rules_common/build_flags/providers.bzl"
                ).read_text(),
                "Providers = provider()\n",
            )

            mock_subprocess.run.assert_called_once()
            buildifier_cmd = mock_subprocess.run.call_args.args[0]
            self.assertSequenceEqual(
                buildifier_cmd,
                (
                    str(fake_buildifier.resolve()),
                    "-mode=fix",
                    "-lint=off",
                    str((output_dir / "MODULE.bazel").resolve()),
                    str(
                        (
                            output_dir
                            / "fuchsia_rules_common/build_flags/providers.bzl"
                        ).resolve()
                    ),
                ),
            )


if __name__ == "__main__":
    unittest.main()
