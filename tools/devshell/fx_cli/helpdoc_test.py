#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for fx_cli.helpdoc and tools/devshell/helpdoc."""

import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import pathlib
import platform
import shutil
import struct
import subprocess
import sys
import tarfile
import tempfile
import time
import unittest
import zipfile
from unittest import mock

import helpdoc
import metadata


def _locate_helpdoc_script() -> pathlib.Path | None:
    abs_file = pathlib.Path(__file__).absolute()
    for base_file in (abs_file, abs_file.resolve()):
        test_data_helpdoc = base_file.parent.parent / "test_data" / "helpdoc"
        if test_data_helpdoc.is_file():
            return test_data_helpdoc
        for parent in base_file.parents:
            candidate = parent / "tools" / "devshell" / "helpdoc"
            if candidate.is_file():
                return candidate
    runfiles_dir = os.environ.get("RUNFILES_DIR")
    if runfiles_dir:
        rf_root = pathlib.Path(runfiles_dir)
        for rel in (
            pathlib.Path("_main") / "tools" / "devshell" / "helpdoc",
            pathlib.Path("tools") / "devshell" / "helpdoc",
        ):
            candidate = rf_root / rel
            if candidate.is_file():
                return candidate
    env_fdir = os.environ.get("FUCHSIA_DIR")
    if env_fdir:
        candidate = pathlib.Path(env_fdir) / "tools" / "devshell" / "helpdoc"
        if candidate.is_file():
            return candidate
    return None


class HelpdocTest(unittest.TestCase):
    def setUp(self) -> None:
        env_patcher = mock.patch.dict(os.environ, {}, clear=False)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)
        for key in tuple(os.environ):
            if key.startswith("FUCHSIA_"):
                os.environ.pop(key, None)

        self._tmpdir = tempfile.TemporaryDirectory()
        self.addCleanup(self._tmpdir.cleanup)
        self.fuchsia_dir = pathlib.Path(self._tmpdir.name)
        (self.fuchsia_dir / "tools" / "devshell" / "lib").mkdir(parents=True)
        (self.fuchsia_dir / "tools" / "devshell" / "contrib").mkdir(
            parents=True
        )
        (self.fuchsia_dir / "tools" / "devshell" / "fx_cli").mkdir(parents=True)
        opt_feat_src = metadata.find_lib_file(None, "fx-optional-features.sh")
        opt_feat_text = (
            opt_feat_src.read_text(encoding="utf-8")
            if opt_feat_src is not None
            else (
                "_FX_OPTIONAL_FEATURES_SPEC=(\n"
                '  "incremental|enabled|Incremental publishing"\n'
                ")\n"
            )
        )
        (
            self.fuchsia_dir
            / "tools"
            / "devshell"
            / "lib"
            / "fx-optional-features.sh"
        ).write_text(opt_feat_text, encoding="utf-8")

    def _write_exec(self, rel_path: str, content: str) -> pathlib.Path:
        path = self.fuchsia_dir / rel_path
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(content, encoding="utf-8")
        path.chmod(0o755)
        return path

    def test_cli_help_and_error_validation(self) -> None:
        for flag in ("-h", "--help"):
            out = io.StringIO()
            err = io.StringIO()
            rc = helpdoc.main(
                [flag], fuchsia_dir=self.fuchsia_dir, stdout=out, stderr=err
            )
            self.assertEqual(rc, 0)
            self.assertIn(
                "usage: fx helpdoc [OPTIONS] OUTPUT_PATH", out.getvalue()
            )
            self.assertIn("For global options, try `fx help`.", out.getvalue())
            self.assertEqual(err.getvalue(), "")

        error_cases: tuple[tuple[tuple[str, ...], str], ...] = (
            ((), "No output path specified"),
            (("--bogus", "out_dir"), "Unknown argument --bogus"),
            (("--toc-prefix",), "Invalid syntax"),
            (("--depfile",), "Invalid syntax"),
            (
                ("--archive", str(self.fuchsia_dir / "bad_ext.zip")),
                "OUTPUT_PATH must end with .tgz or .tar.gz",
            ),
            (
                (
                    "--depfile",
                    str(self.fuchsia_dir / "out.d"),
                    str(self.fuchsia_dir / "out_dir"),
                ),
                "depfile currently not supported without archive_output",
            ),
        )
        for argv, expected_err in error_cases:
            out = io.StringIO()
            err = io.StringIO()
            rc = helpdoc.main(
                argv, fuchsia_dir=self.fuchsia_dir, stdout=out, stderr=err
            )
            self.assertEqual(rc, 1, f"Expected exit 1 for {argv}")
            self.assertIn(expected_err, err.getvalue())
            self.assertIn("usage: fx helpdoc", out.getvalue())

    def test_generates_core_contrib_registered_and_builtin_docs(self) -> None:
        self._write_exec(
            "tools/devshell/doc-mid",
            "#!/bin/bash\n"
            "#### CATEGORY=Category UpperCASE 1\n"
            "### summary with _under_, *star*, and |pipe|\n"
            "## usage: fx doc-mid\n"
            "##\n"
            "## Detailed body.\n",
        )
        self._write_exec(
            "tools/devshell/contrib/my-contrib",
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### contrib helper\n"
            "## usage: fx my-contrib\n",
        )
        self._write_exec(
            "tools/devshell/reg_script_impl.sh",
            "#!/bin/bash\n"
            "## usage: fx doc-a --flag\n"
            "##\n"
            "## Script-backed registered doc.\n",
        )
        (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        ).write_text(
            json.dumps(
                {
                    "doc-a": {
                        "category": "Build",
                        "script": "//tools/devshell/reg_script_impl.sh",
                        "summary": "registered script tool",
                    },
                    "doc-z": {
                        "category": "Build",
                        "target": "//tools/example:doc_z",
                        "summary": "registered target tool",
                    },
                }
            ),
            encoding="utf-8",
        )
        # Vendor command should NOT appear in default (non-vendor) mode.
        self._write_exec(
            "vendor/acme/scripts/devshell/vendor-only",
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### vendor command\n"
            "## usage: fx vendor acme vendor-only\n",
        )

        out_dir = self.fuchsia_dir / "docs_out"
        out = io.StringIO()
        err = io.StringIO()
        rc = helpdoc.main(
            ["--toc-prefix", "/custom/fx", str(out_dir)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=out,
            stderr=err,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(err.getvalue(), "")

        # Redacted fx.md present and does not list subcommands.
        fx_md = (out_dir / "fx.md").read_text(encoding="utf-8")
        self.assertIn("Run Fuchsia development commands.", fx_md)
        self.assertIn("fx help flags: fx help [OPTION]", fx_md)
        self.assertIn("Global fx options: fx [OPTION]  ...", fx_md)
        self.assertNotIn("doc-mid", fx_md)

        # Category normalization and markdown summary escaping.
        index_md = (out_dir / "index.md").read_text(encoding="utf-8")
        self.assertIn(
            "[Category uppercase 1](category_uppercase_1/README.md)", index_md
        )
        self.assertIn(
            r"summary with \_under\_, \*star\*, and \|pipe\|", index_md
        )
        self.assertIn("## Contrib subcommands", index_md)
        self.assertIn("[my-contrib](cmd/my-contrib.md)", index_md)
        self.assertNotIn("vendor-only", index_md)
        # Backing script is deduplicated.
        self.assertFalse((out_dir / "cmd" / "reg_script_impl.sh.md").exists())

        # Registered script & target docs plus built-in doc when legacy file is absent.
        doc_a = (out_dir / "cmd" / "doc-a.md").read_text(encoding="utf-8")
        self.assertIn("usage: fx doc-a --flag", doc_a)
        self.assertIn("tools/devshell/reg_script_impl.sh", doc_a)
        doc_z = (out_dir / "cmd" / "doc-z.md").read_text(encoding="utf-8")
        self.assertIn("usage: fx doc-z [--help]", doc_z)
        self.assertIn("tools/example/BUILD.bazel", doc_z)
        use_doc = (out_dir / "cmd" / "use.md").read_text(encoding="utf-8")
        self.assertIn("usage: fx use DIR", use_doc)
        self.assertIn("tools/devshell/fx_cli/fx_builtins/use.py", use_doc)

        # TOC prefix applied consistently across all _toc.yaml files.
        for toc_file in out_dir.rglob("_toc.yaml"):
            for line in toc_file.read_text(encoding="utf-8").splitlines():
                stripped = line.strip()
                if stripped.startswith(("path:", "include:")):
                    self.assertIn("/custom/fx/", stripped)

        # Alphabetical order in build/README.md includes registered + built-ins.
        build_readme = (out_dir / "build" / "README.md").read_text(
            encoding="utf-8"
        )
        self.assertLess(
            build_readme.index("[doc-a]"), build_readme.index("[doc-z]")
        )
        self.assertLess(
            build_readme.index("[doc-z]"), build_readme.index("[use]")
        )

    def test_no_contrib_no_deprecated_and_escape_jinja(self) -> None:
        self._write_exec(
            "tools/devshell/jinja-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### prints jinja template\n"
            "## usage: fx jinja-cmd {% if true %}\n",
        )
        self._write_exec(
            "tools/devshell/old-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "#### DEPRECATED\n"
            "### deprecated command\n"
            "## usage: fx old-cmd\n",
        )
        self._write_exec(
            "tools/devshell/contrib/contrib-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### contrib command\n"
            "## usage: fx contrib-cmd\n",
        )

        out_dir = self.fuchsia_dir / "filtered_out"
        rc = helpdoc.main(
            [
                "--no-contrib",
                "--no-deprecated",
                "--escape-jinja",
                str(out_dir),
            ],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc, 0)
        self.assertFalse((out_dir / "cmd" / "contrib-cmd.md").exists())
        self.assertFalse((out_dir / "cmd" / "old-cmd.md").exists())
        jinja_md = (out_dir / "cmd" / "jinja-cmd.md").read_text(
            encoding="utf-8"
        )
        self.assertIn("{{ '{&ZeroWidthSpace;%' }}", jinja_md)
        self.assertNotIn("{% if", jinja_md)

    def test_vendor_mode(self) -> None:
        self._write_exec(
            "tools/devshell/core-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### core command\n"
            "## usage: fx core-cmd\n",
        )
        self._write_exec(
            "vendor/acme/scripts/devshell/vdoc.sh",
            "#!/bin/bash\n" "## usage: fx vendor acme vdoc --opt\n",
        )
        self._write_exec(
            "vendor/acme/scripts/devshell/vlegacy",
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### legacy vendor cmd\n"
            "## usage: fx vendor acme vlegacy\n",
        )
        (
            self.fuchsia_dir
            / "vendor"
            / "acme"
            / "scripts"
            / "devshell"
            / "fx_host_tools.json"
        ).write_text(
            json.dumps(
                {
                    "vdoc": {
                        "category": "Build",
                        "script": "//vendor/acme/scripts/devshell/vdoc.sh",
                        "summary": "vendor registered script",
                    }
                }
            ),
            encoding="utf-8",
        )

        out_dir = self.fuchsia_dir / "vendor_out"
        rc = helpdoc.main(
            ["--vendor", str(out_dir)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc, 0)
        self.assertFalse((out_dir / "cmd" / "core-cmd.md").exists())
        self.assertFalse((out_dir / "cmd" / "vdoc.sh.md").exists())
        vdoc_md = (out_dir / "cmd" / "vdoc.md").read_text(encoding="utf-8")
        self.assertIn("# fx vendor acme vdoc", vdoc_md)
        self.assertIn("usage: fx vendor acme vdoc --opt", vdoc_md)
        self.assertNotIn("cs.opensource.google", vdoc_md)
        self.assertTrue((out_dir / "cmd" / "vlegacy.md").is_file())
        build_readme = (out_dir / "build" / "README.md").read_text(
            encoding="utf-8"
        )
        self.assertIn("# Build fx subcommands for acme", build_readme)

    def test_archive_and_depfile_generation(self) -> None:
        # Place runtime files so depfile records them cleanly.
        for rel in (
            "tools/devshell/helpdoc",
            "tools/devshell/fx_cli/helpdoc.py",
            "tools/devshell/fx_cli/metadata.py",
            "tools/devshell/fx_cli/registry.py",
        ):
            p = self.fuchsia_dir / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text("# stub\n", encoding="utf-8")

        self._write_exec(
            "tools/devshell/sample-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### sample command\n"
            "## usage: fx sample-cmd\n",
        )
        self._write_exec(
            "tools/devshell/host_tools/sample_reg/run.sh",
            "#!/bin/bash\n" "## usage: fx sample-reg\n",
        )
        (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        ).write_text(
            json.dumps(
                {
                    "sample-reg": {
                        "category": "Build",
                        "script": "//tools/devshell/host_tools/sample_reg/run.sh",
                        "summary": "registered sample",
                    }
                }
            ),
            encoding="utf-8",
        )

        build_dir = self.fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True)
        archive_rel = "obj/tools/docsgen/helpdoc_out.tar.gz"
        depfile_rel = "obj/tools/docsgen/invoke_helpdoc.d"

        out = io.StringIO()
        err = io.StringIO()
        rc = helpdoc.main(
            ["--depfile", depfile_rel, "--archive", archive_rel],
            fuchsia_dir=self.fuchsia_dir,
            cwd=build_dir,
            stdout=out,
            stderr=err,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(err.getvalue(), "")

        archive_abs = build_dir / archive_rel
        self.assertTrue(archive_abs.is_file())
        with tarfile.open(archive_abs, "r:gz") as tar:
            names = set(tar.getnames())
        self.assertIn("./helpdoc/index.md", names)
        self.assertIn("./helpdoc/fx.md", names)
        self.assertIn("./helpdoc/_toc.yaml", names)
        self.assertIn("./helpdoc/cmd/sample-cmd.md", names)
        self.assertIn("./helpdoc/cmd/sample-reg.md", names)

        depfile_text = (build_dir / depfile_rel).read_text(encoding="utf-8")
        self.assertTrue(depfile_text.startswith(f"{archive_rel}: "))
        self.assertIn("../../tools/devshell/sample-cmd", depfile_text)
        self.assertIn("../../tools/devshell/fx_host_tools.json", depfile_text)
        self.assertIn(
            "../../tools/devshell/host_tools/sample_reg/run.sh", depfile_text
        )
        self.assertIn("../../tools/devshell/fx_cli/helpdoc.py", depfile_text)
        self.assertIn("../../tools/devshell/fx_cli/metadata.py", depfile_text)
        self.assertIn("../../tools/devshell/fx_cli/registry.py", depfile_text)
        self.assertNotIn("fx-help.awk", depfile_text)

    def test_standalone_helpdoc_entrypoint_no_pycache(self) -> None:
        helpdoc_entry = _locate_helpdoc_script()
        self.assertIsNotNone(helpdoc_entry)
        assert helpdoc_entry is not None

        fx_cli_src_dir = pathlib.Path(helpdoc.__file__).resolve().parent
        dst_devshell = self.fuchsia_dir / "tools" / "devshell"
        dst_fx_cli = dst_devshell / "fx_cli"
        shutil.copy2(helpdoc_entry, dst_devshell / "helpdoc")
        (dst_devshell / "helpdoc").chmod(0o755)
        if fx_cli_src_dir.is_dir():
            for mod_name in ("helpdoc.py", "metadata.py", "registry.py"):
                shutil.copy2(fx_cli_src_dir / mod_name, dst_fx_cli / mod_name)
        elif zipfile.is_zipfile(fx_cli_src_dir):
            with zipfile.ZipFile(fx_cli_src_dir, "r") as zf:
                for mod_name in ("helpdoc.py", "metadata.py", "registry.py"):
                    (dst_fx_cli / mod_name).write_bytes(zf.read(mod_name))
        else:
            self.fail(f"Unexpected helpdoc module container: {fx_cli_src_dir}")

        self._write_exec(
            "tools/devshell/hello",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### hello command\n"
            "## usage: fx hello\n",
        )

        out_dir = self.fuchsia_dir / "standalone_out"
        env = dict(os.environ)
        env.pop("PYTHONDONTWRITEBYTECODE", None)
        env.pop("FUCHSIA_DIR", None)
        proc = subprocess.run(
            [sys.executable, str(dst_devshell / "helpdoc"), str(out_dir)],
            env=env,
            capture_output=True,
            text=True,
            check=False,
        )
        self.assertEqual(proc.returncode, 0, proc.stderr)
        self.assertTrue((out_dir / "cmd" / "hello.md").is_file())
        self.assertTrue((out_dir / "cmd" / "helpdoc.md").is_file())
        self.assertFalse((dst_fx_cli / "__pycache__").exists())

    def test_rerun_non_archive_resets_category_files(self) -> None:
        self._write_exec(
            "tools/devshell/alpha",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### alpha command\n"
            "## usage: fx alpha\n",
        )
        beta = self._write_exec(
            "tools/devshell/beta",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### beta command\n"
            "## usage: fx beta\n",
        )
        out_dir = self.fuchsia_dir / "rerun_out"

        rc1 = helpdoc.main(
            [str(out_dir)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc1, 0)
        readme1 = (out_dir / "build" / "README.md").read_text(encoding="utf-8")
        toc1 = (out_dir / "build" / "_toc.yaml").read_text(encoding="utf-8")
        self.assertEqual(readme1.count("[alpha](../cmd/alpha.md)"), 1)
        self.assertEqual(readme1.count("[beta](../cmd/beta.md)"), 1)
        self.assertEqual(toc1.count('title: "alpha"'), 1)
        self.assertEqual(toc1.count('title: "beta"'), 1)

        # Remove beta, add gamma, and re-run against the same output directory.
        beta.unlink()
        self._write_exec(
            "tools/devshell/gamma",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### gamma command\n"
            "## usage: fx gamma\n",
        )
        rc2 = helpdoc.main(
            [str(out_dir)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc2, 0)
        readme2 = (out_dir / "build" / "README.md").read_text(encoding="utf-8")
        toc2 = (out_dir / "build" / "_toc.yaml").read_text(encoding="utf-8")
        self.assertEqual(readme2.count("[alpha](../cmd/alpha.md)"), 1)
        self.assertEqual(readme2.count("[gamma](../cmd/gamma.md)"), 1)
        self.assertNotIn("beta", readme2)
        self.assertEqual(toc2.count('title: "alpha"'), 1)
        self.assertEqual(toc2.count('title: "gamma"'), 1)
        self.assertNotIn("beta", toc2)

    def test_fx_metadata_overrides_text_wrapper_symlink(self) -> None:
        wrapper = self._write_exec(
            "tools/devshell/contrib/lib/python_wrapper.sh",
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### generic python wrapper\n"
            "## usage: python_wrapper.sh\n",
        )
        symlink_path = (
            self.fuchsia_dir / "tools" / "devshell" / "contrib" / "my-clippy"
        )
        symlink_path.symlink_to(os.path.relpath(wrapper, symlink_path.parent))
        (
            self.fuchsia_dir / "tools" / "devshell" / "contrib" / "my-clippy.fx"
        ).write_text(
            "#### CATEGORY=Source tree\n"
            "### run rust clippy lints\n"
            "## usage: fx my-clippy [--all]\n",
            encoding="utf-8",
        )

        out_dir = self.fuchsia_dir / "wrapper_out"
        rc = helpdoc.main(
            [str(out_dir)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=io.StringIO(),
        )
        self.assertEqual(rc, 0)
        cmd_doc = (out_dir / "cmd" / "my-clippy.md").read_text(encoding="utf-8")
        self.assertIn("run rust clippy lints", cmd_doc)
        self.assertIn("usage: fx my-clippy [--all]", cmd_doc)
        self.assertNotIn("generic python wrapper", cmd_doc)
        self.assertIn("tools/devshell/contrib/my-clippy.fx", cmd_doc)
        source_tree_readme = (out_dir / "source_tree" / "README.md").read_text(
            encoding="utf-8"
        )
        self.assertIn("[my-clippy](../cmd/my-clippy.md)", source_tree_readme)

    def test_maybe_reexec_vendored_python_direct_prebuilt_outside_fuchsia_dir(
        self,
    ) -> None:
        helpdoc_entry = _locate_helpdoc_script()
        self.assertIsNotNone(helpdoc_entry)
        assert helpdoc_entry is not None

        dst_script = self.fuchsia_dir / "tools" / "devshell" / "helpdoc"
        shutil.copy2(helpdoc_entry, dst_script)
        dst_script.chmod(0o755)

        loader = importlib.machinery.SourceFileLoader(
            "fx_helpdoc_entrypoint_test_mod", str(dst_script)
        )
        spec = importlib.util.spec_from_loader(loader.name, loader)
        self.assertIsNotNone(spec)
        assert spec is not None
        entry_mod = importlib.util.module_from_spec(spec)
        loader.exec_module(entry_mod)

        host_os = "mac" if sys.platform == "darwin" else "linux"
        machine = platform.machine().lower()
        host_cpu = "arm64" if machine in ("aarch64", "arm64") else "x64"
        host_platform = f"{host_os}-{host_cpu}"
        fake_py = (
            self.fuchsia_dir
            / "prebuilt"
            / "third_party"
            / "python3"
            / host_platform
            / "bin"
            / "python3"
        )
        fake_py.parent.mkdir(parents=True, exist_ok=True)
        fake_py.write_text("#!/bin/sh\n", encoding="utf-8")
        fake_py.chmod(0o755)

        # Re-exec invokes direct prebuilt python3 even when cwd is outside FUCHSIA_DIR.
        orig_cwd = os.getcwd()
        with tempfile.TemporaryDirectory() as outside_dir:
            os.chdir(outside_dir)
            try:
                with (
                    mock.patch.object(sys, "version_info", (3, 10, 12)),
                    mock.patch.object(sys, "argv", ["helpdoc", "--help"]),
                    mock.patch.dict(
                        os.environ,
                        {"PYTHONHOME": "/stale", "PYTHONSAFEPATH": "1"},
                        clear=False,
                    ),
                    mock.patch.object(os, "execv") as mock_execv,
                ):
                    os.environ.pop("_FX_HELPDOC_REEXEC", None)
                    entry_mod._maybe_reexec_vendored_python(self.fuchsia_dir)
                    self.assertEqual(os.environ.get("_FX_HELPDOC_REEXEC"), "1")
                    self.assertEqual(
                        os.environ.get("PYTHONDONTWRITEBYTECODE"), "1"
                    )
                    self.assertNotIn("PYTHONHOME", os.environ)
                    self.assertNotIn("PYTHONSAFEPATH", os.environ)
                    mock_execv.assert_called_once_with(
                        str(fake_py),
                        [
                            str(fake_py),
                            "-B",
                            str(dst_script.resolve()),
                            "--help",
                        ],
                    )
            finally:
                os.chdir(orig_cwd)

        # No re-exec on Python >= 3.11 or when already re-execed.
        with (
            mock.patch.object(sys, "version_info", (3, 11, 0)),
            mock.patch.object(os, "execv") as mock_execv_311,
        ):
            entry_mod._maybe_reexec_vendored_python(self.fuchsia_dir)
            mock_execv_311.assert_not_called()

        with (
            mock.patch.object(sys, "version_info", (3, 10, 12)),
            mock.patch.dict(
                os.environ, {"_FX_HELPDOC_REEXEC": "1"}, clear=False
            ),
            mock.patch.object(os, "execv") as mock_execv_guard,
        ):
            entry_mod._maybe_reexec_vendored_python(self.fuchsia_dir)
            mock_execv_guard.assert_not_called()

    def test_malformed_registry_fails_closed_for_core_and_vendor(self) -> None:
        core_reg = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        core_reg.write_text("{not-valid-json", encoding="utf-8")

        # Directory mode fails closed with exit 2 and ERROR on stderr.
        err_dir = io.StringIO()
        rc_dir = helpdoc.main(
            [str(self.fuchsia_dir / "out_bad_dir")],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=err_dir,
        )
        self.assertEqual(rc_dir, 2)
        self.assertIn("ERROR:", err_dir.getvalue())
        self.assertIn("fx_host_tools.json", err_dir.getvalue())

        # Archive + depfile mode fails closed without writing archive or depfile.
        bad_archive = self.fuchsia_dir / "bad_out.tar.gz"
        bad_dep = self.fuchsia_dir / "bad_out.d"
        err_arc = io.StringIO()
        rc_arc = helpdoc.main(
            ["--depfile", str(bad_dep), "--archive", str(bad_archive)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=err_arc,
        )
        self.assertEqual(rc_arc, 2)
        self.assertIn("ERROR:", err_arc.getvalue())
        self.assertFalse(bad_archive.exists())
        self.assertFalse(bad_dep.exists())

        # Vendor mode fails closed on malformed vendor fx_host_tools.json.
        core_reg.write_text("{}", encoding="utf-8")
        vendor_reg = (
            self.fuchsia_dir
            / "vendor"
            / "badcorp"
            / "scripts"
            / "devshell"
            / "fx_host_tools.json"
        )
        vendor_reg.parent.mkdir(parents=True, exist_ok=True)
        vendor_reg.write_text("{broken-vendor-json", encoding="utf-8")

        vendor_archive = self.fuchsia_dir / "vendor_bad.tar.gz"
        err_vendor = io.StringIO()
        rc_vendor = helpdoc.main(
            ["--vendor", "--archive", str(vendor_archive)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=io.StringIO(),
            stderr=err_vendor,
        )
        self.assertEqual(rc_vendor, 2)
        self.assertIn("ERROR:", err_vendor.getvalue())
        self.assertIn("fx_host_tools.json", err_vendor.getvalue())
        self.assertFalse(vendor_archive.exists())

    def test_archive_is_deterministic_normalized_atomic_and_has_root_entry(
        self,
    ) -> None:
        script_path = self._write_exec(
            "tools/devshell/repro-cmd",
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### reproducible command\n"
            "## usage: fx repro-cmd\n",
        )
        (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        ).write_text(
            json.dumps(
                {
                    "reg-repro": {
                        "category": "Testing",
                        "summary": "registered reproducible tool",
                        "target": "//tools/foo:bar",
                    }
                }
            ),
            encoding="utf-8",
        )

        archive_dir = self.fuchsia_dir / "archives"
        archive_1 = archive_dir / "run1.tar.gz"
        archive_2 = archive_dir / "run2.tar.gz"

        out_1 = io.StringIO()
        err_1 = io.StringIO()
        rc_1 = helpdoc.main(
            ["--archive", str(archive_1)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=out_1,
            stderr=err_1,
        )
        self.assertEqual(rc_1, 0, msg=err_1.getvalue())

        # Advance wall clock and touch source file mtime between runs.
        time.sleep(0.05)
        future_ts = time.time() + 1234.0
        os.utime(script_path, (future_ts, future_ts))

        out_2 = io.StringIO()
        err_2 = io.StringIO()
        rc_2 = helpdoc.main(
            ["--archive", str(archive_2)],
            fuchsia_dir=self.fuchsia_dir,
            stdout=out_2,
            stderr=err_2,
        )
        self.assertEqual(rc_2, 0, msg=err_2.getvalue())

        bytes_1 = archive_1.read_bytes()
        bytes_2 = archive_2.read_bytes()
        self.assertEqual(
            hashlib.sha256(bytes_1).hexdigest(),
            hashlib.sha256(bytes_2).hexdigest(),
        )
        self.assertEqual(out_1.getvalue(), out_2.getvalue())

        # Verify RFC 1952 gzip header has zero MTIME and no embedded FNAME.
        self.assertEqual(bytes_1[:2], b"\x1f\x8b")
        self.assertEqual(bytes_1[3] & 0x08, 0)
        self.assertEqual(struct.unpack("<I", bytes_1[4:8])[0], 0)

        # Verify tar members include root `./` entry and normalized metadata.
        stdout_lines = out_1.getvalue().splitlines()
        self.assertIn("./", stdout_lines)
        self.assertLess(
            stdout_lines.index("./"), stdout_lines.index("./helpdoc")
        )
        with tarfile.open(archive_1, "r:gz") as tar:
            members = tar.getmembers()
            self.assertGreater(len(members), 1)
            self.assertEqual(members[0].name, ".")
            self.assertTrue(members[0].isdir())
            member_names = {m.name for m in members}
            self.assertIn("./helpdoc", member_names)
            self.assertIn("./helpdoc/index.md", member_names)
            self.assertIn("./helpdoc/cmd/repro-cmd.md", member_names)
            self.assertIn("./helpdoc/cmd/reg-repro.md", member_names)
            for member in members:
                self.assertEqual(member.uid, 0)
                self.assertEqual(member.gid, 0)
                self.assertEqual(member.mtime, 0)
                self.assertEqual(member.uname, "")
                self.assertEqual(member.gname, "")
                self.assertEqual(member.pax_headers, {})
                self.assertEqual(
                    member.mode, 0o755 if member.isdir() else 0o644
                )

        # Verify failed write leaves destination untouched and cleans up temp file.
        sentinel = b"existing-archive-bytes"
        archive_1.write_bytes(sentinel)
        with tempfile.TemporaryDirectory() as tmp_src:
            tmp_root = pathlib.Path(tmp_src)
            (tmp_root / "helpdoc").mkdir()
            (tmp_root / "helpdoc" / "index.md").write_text(
                "hi\n", encoding="utf-8"
            )
            with mock.patch.object(
                helpdoc.tarfile, "open", side_effect=RuntimeError("boom")
            ):
                with self.assertRaisesRegex(RuntimeError, "boom"):
                    helpdoc._write_tar_archive(
                        tmp_root, archive_1, io.StringIO()
                    )
        self.assertEqual(archive_1.read_bytes(), sentinel)
        self.assertEqual(
            sorted(p.name for p in archive_dir.iterdir()),
            ["run1.tar.gz", "run2.tar.gz"],
        )


if __name__ == "__main__":
    unittest.main()
