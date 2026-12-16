# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for fx_cli.fx_builtins."""

import dataclasses
import errno
import io
import json
import os
import pathlib
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import unittest
from unittest import mock

import builder
import fx_builtins
import metadata
import metrics
import test_utils


class BuiltinsTest(unittest.TestCase):
    def setUp(self) -> None:
        env_patcher = mock.patch.dict(os.environ, {}, clear=False)
        env_patcher.start()
        self.addCleanup(env_patcher.stop)

        self._tmp = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self._tmp.name)
        (self.fuchsia_dir / ".fx-root").write_text("", encoding="utf-8")
        reg_dir = self.fuchsia_dir / "tools" / "devshell"
        reg_dir.mkdir(parents=True, exist_ok=True)
        (reg_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "get-src-dir": {
                        "category": "Build",
                        "summary": "print the root of the Fuchsia source tree",
                        "script": "//tools/devshell/host_tools/get_src_dir/get_src_dir.sh",
                    },
                    "registry": {
                        "category": "Build",
                        "summary": "query the fx host tools registry",
                        "script": "//tools/devshell/fx_cli/registry.py",
                    },
                }
            ),
            encoding="utf-8",
        )

        agent_vars = frozenset(
            fx_builtins.load_agent_env_vars(self.fuchsia_dir)
        )
        for key in tuple(os.environ):
            if (
                key.startswith(
                    (
                        "FUCHSIA_",
                        "FX_NO_BUILD",
                        "FX_FORCE_BUILD",
                        "_FX_LOADED_DEP_",
                    )
                )
                or key
                in (
                    "_FX_BUILD_DIR",
                    "FX_ON_DEMAND_PREBUILTS_LOG_FETCHES",
                    "FX_OUTPUT_REGISTRY_ACTIONS",
                    "_FX_TEST_STDERR_IS_TTY",
                )
                or key in agent_vars
            ):
                os.environ.pop(key, None)

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_get_src_dir(self) -> None:
        stdout_buf = io.StringIO()
        rc = fx_builtins.run_get_src_dir(
            self.fuchsia_dir, [], stdout=stdout_buf
        )
        self.assertEqual(rc, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(self.fuchsia_dir))

    def test_get_build_dir(self) -> None:
        # Missing build dir fails
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"_FX_BUILD_DIR": "", "FUCHSIA_BUILD_DIR": ""},
            clear=False,
        ):
            rc = fx_builtins.run_get_build_dir(
                self.fuchsia_dir, [], stdout=stdout_buf, stderr=stderr_buf
            )
        self.assertNotEqual(rc, 0)

        # Missing fx.config and args.gn fails even when directory exists
        build_dir = self.fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"_FX_BUILD_DIR": "", "FUCHSIA_BUILD_DIR": ""},
            clear=False,
        ):
            rc = fx_builtins.run_get_build_dir(
                self.fuchsia_dir, [], stdout=stdout_buf, stderr=stderr_buf
            )
        self.assertEqual(rc, 1)
        self.assertIn(
            f"ERROR: Build directory missing or removed. ({build_dir})",
            stderr_buf.getvalue(),
        )

        # Configured via .fx-build-dir with args.gn present
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        stdout_buf = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"_FX_BUILD_DIR": "", "FUCHSIA_BUILD_DIR": ""},
            clear=False,
        ):
            rc = fx_builtins.run_get_build_dir(
                self.fuchsia_dir, [], stdout=stdout_buf, stderr=stderr_buf
            )
        self.assertEqual(rc, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(build_dir))

        # FUCHSIA_BUILD_DIR takes precedence over .fx-build-dir (including out-of-tree paths)
        env_dir = self.fuchsia_dir / "out" / "from_env"
        env_dir.mkdir(parents=True, exist_ok=True)
        (env_dir / "fx.config").write_text("", encoding="utf-8")
        stdout_buf = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"_FX_BUILD_DIR": "", "FUCHSIA_BUILD_DIR": "out/from_env"},
            clear=False,
        ):
            rc = fx_builtins.run_get_build_dir(
                self.fuchsia_dir, [], stdout=stdout_buf, stderr=stderr_buf
            )
        self.assertEqual(rc, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(env_dir))

        # Overridden via build_dir_override (--dir)
        override_dir = self.fuchsia_dir / "out" / "custom"
        override_dir.mkdir(parents=True, exist_ok=True)
        (override_dir / "args.gn").write_text("", encoding="utf-8")
        stdout_buf = io.StringIO()
        rc = fx_builtins.run_get_build_dir(
            self.fuchsia_dir,
            [],
            build_dir_override="out/custom",
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        self.assertEqual(stdout_buf.getvalue().strip(), str(override_dir))

    def test_normalize_and_resolve_build_dir(self) -> None:
        self.assertFalse(hasattr(fx_builtins, "normalize_build_dir"))
        self.assertEqual(
            metadata.normalize_build_dir(self.fuchsia_dir, "///out/custom///"),
            self.fuchsia_dir / "out" / "custom",
        )
        self.assertEqual(
            metadata.normalize_build_dir(
                self.fuchsia_dir, "  //out/foo//bar/  "
            ),
            self.fuchsia_dir / "out" / "foo" / "bar",
        )
        self.assertEqual(
            metadata.normalize_build_dir(
                self.fuchsia_dir, "out//nested///dir/"
            ),
            self.fuchsia_dir / "out" / "nested" / "dir",
        )
        self.assertEqual(
            metadata.normalize_build_dir(self.fuchsia_dir, "/abs//path///"),
            pathlib.Path("/abs/path"),
        )
        for empty_raw in ("", "   ", "/", "//", "///", "  //  "):
            self.assertIsNone(
                metadata.normalize_build_dir(self.fuchsia_dir, empty_raw),
                msg=f"expected None for {empty_raw!r}",
            )

        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "  ///out/from_file///  \n", encoding="utf-8"
        )
        # Invalid/empty higher-priority candidates fall through to the next source.
        self.assertEqual(
            fx_builtins.resolve_build_dir(
                self.fuchsia_dir,
                build_dir_override="   ",
                env={"_FX_BUILD_DIR": "//", "FUCHSIA_BUILD_DIR": "/"},
            ),
            self.fuchsia_dir / "out" / "from_file",
        )
        self.assertEqual(
            fx_builtins.resolve_build_dir(
                self.fuchsia_dir,
                build_dir_override="///",
                env={
                    "_FX_BUILD_DIR": "  ",
                    "FUCHSIA_BUILD_DIR": "///out/from_env///",
                },
            ),
            self.fuchsia_dir / "out" / "from_env",
        )
        self.assertEqual(
            fx_builtins.resolve_build_dir(
                self.fuchsia_dir,
                build_dir_override="///out/override///",
                env={"_FX_BUILD_DIR": "out/ignored"},
            ),
            self.fuchsia_dir / "out" / "override",
        )

        # In-memory candidates resolve lazily without touching .fx-build-dir,
        # and a non-UTF-8 .fx-build-dir returns None cleanly on fallback.
        (self.fuchsia_dir / ".fx-build-dir").write_bytes(b"\xff\xfe\n")
        with mock.patch.object(
            pathlib.Path,
            "is_file",
            side_effect=AssertionError("unexpected .fx-build-dir stat"),
        ):
            self.assertEqual(
                fx_builtins.resolve_build_dir(
                    self.fuchsia_dir,
                    build_dir_override="out/override",
                    env={},
                ),
                self.fuchsia_dir / "out" / "override",
            )
            self.assertEqual(
                fx_builtins.resolve_build_dir(
                    self.fuchsia_dir,
                    env={"FUCHSIA_BUILD_DIR": "out/from_env"},
                ),
                self.fuchsia_dir / "out" / "from_env",
            )
        self.assertIsNone(
            fx_builtins.resolve_build_dir(self.fuchsia_dir, env={})
        )

    def test_registry_builtin_dispatch(self) -> None:
        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_builtins.run_registry(
            self.fuchsia_dir,
            ["list", "--format=names"],
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        names = stdout_buf.getvalue().splitlines()
        self.assertIn("get-src-dir", names)
        self.assertIn("registry", names)

    def test_help_builtin(self) -> None:
        script_path = (
            self.fuchsia_dir
            / "tools/devshell/host_tools/get_src_dir/get_src_dir.sh"
        )
        script_path.parent.mkdir(parents=True, exist_ok=True)
        script_path.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### print the root of the Fuchsia source tree\n"
            "## usage: fx get-src-dir\n",
            encoding="utf-8",
        )
        script_path.chmod(0o755)

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_builtins.run_help(
            self.fuchsia_dir,
            ["get-src-dir"],
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        self.assertIn("usage: fx get-src-dir", stdout_buf.getvalue())
        self.assertIn(
            "Global fx options: fx [OPTION] get-src-dir ...",
            stdout_buf.getvalue(),
        )

        # When the script itself prints "For global options, try `fx help`.",
        # run_help should not append _format_global_options a second time.
        script_path.write_text(
            "#!/bin/bash\n"
            'echo "usage: fx get-src-dir"\n'
            'echo "For global options, try `fx help`."\n',
            encoding="utf-8",
        )
        stdout_buf2 = io.StringIO()
        rc2 = fx_builtins.run_help(
            self.fuchsia_dir,
            ["get-src-dir"],
            stdout=stdout_buf2,
            stderr=stderr_buf,
        )
        self.assertEqual(rc2, 0)
        self.assertIn("usage: fx get-src-dir", stdout_buf2.getvalue())
        self.assertNotIn(
            "Global fx options: fx [OPTION] get-src-dir ...",
            stdout_buf2.getvalue(),
        )

        # When registered script is missing on disk, prints registry metadata summary.
        script_path.unlink()
        stdout_buf3 = io.StringIO()
        rc3 = fx_builtins.run_help(
            self.fuchsia_dir,
            ["get-src-dir"],
            stdout=stdout_buf3,
            stderr=stderr_buf,
        )
        self.assertEqual(rc3, 0)
        self.assertIn(
            "print the root of the Fuchsia source tree", stdout_buf3.getvalue()
        )
        self.assertIn("Category: Build", stdout_buf3.getvalue())
        self.assertIn(
            "Registry: script //tools/devshell/host_tools/get_src_dir/get_src_dir.sh",
            stdout_buf3.getvalue(),
        )

    def test_help_legacy_script_and_unknown_and_collision(self) -> None:
        legacy_path = self.fuchsia_dir / "tools" / "devshell" / "my-legacy"
        legacy_path.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### short summary\n"
            "## usage: fx my-legacy [--flag]\n"
            "##\n"
            "## Detailed help for my-legacy in _FX_BUILD_DIR.\n",
            encoding="utf-8",
        )
        legacy_path.chmod(0o755)

        stdout_buf = io.StringIO()
        stderr_buf = io.StringIO()
        rc = fx_builtins.run_help(
            self.fuchsia_dir,
            ["my-legacy"],
            build_dir_override="out/custom",
            stdout=stdout_buf,
            stderr=stderr_buf,
        )
        self.assertEqual(rc, 0)
        self.assertIn("usage: fx my-legacy [--flag]", stdout_buf.getvalue())
        self.assertIn(
            "Global fx options: fx [OPTION] my-legacy ...",
            stdout_buf.getvalue(),
        )

        # Unknown command prints to stdout and returns 0 without delegating to fx-legacy
        out_unk = io.StringIO()
        err_unk = io.StringIO()
        rc_unk = fx_builtins.run_help(
            self.fuchsia_dir,
            ["nonexistent-command-xyz"],
            stdout=out_unk,
            stderr=err_unk,
        )
        self.assertEqual(rc_unk, 0)
        self.assertIn(
            "Command nonexistent-command-xyz not found. Try `fx help`",
            out_unk.getvalue(),
        )
        self.assertEqual(err_unk.getvalue(), "")

    def test_help_legacy_sibling_fx_metadata(self) -> None:
        contrib_dir = self.fuchsia_dir / "tools" / "devshell" / "contrib"
        wrapper_dir = contrib_dir / "lib" / "test"
        wrapper_dir.mkdir(parents=True, exist_ok=True)
        wrapper = wrapper_dir / "python_wrapper.sh"
        wrapper.write_text(
            "#!/bin/bash\n### Shared wrapper without doc comments\n",
            encoding="utf-8",
        )
        wrapper.chmod(0o755)

        # Symlink wrapper paired with sibling .fx file containing ## doc comments.
        wrapped_cmd = contrib_dir / "wrapped-cmd"
        wrapped_cmd.symlink_to(pathlib.Path("lib/test/python_wrapper.sh"))
        (contrib_dir / "wrapped-cmd.fx").write_text(
            "#### CATEGORY=Test\n"
            "### Wrapped command summary\n"
            "## usage: fx wrapped-cmd [--verbose]\n"
            "##\n"
            "## Runs in _FX_BUILD_DIR.\n",
            encoding="utf-8",
        )
        out_wrapped = io.StringIO()
        err_wrapped = io.StringIO()
        rc_wrapped = fx_builtins.run_help(
            self.fuchsia_dir,
            ["wrapped-cmd"],
            build_dir_override="out/custom",
            stdout=out_wrapped,
            stderr=err_wrapped,
        )
        self.assertEqual(rc_wrapped, 0)
        self.assertEqual(err_wrapped.getvalue(), "")
        self.assertIn(
            "usage: fx wrapped-cmd [--verbose]", out_wrapped.getvalue()
        )
        self.assertIn(
            f"Runs in {self.fuchsia_dir / 'out' / 'custom'}.",
            out_wrapped.getvalue(),
        )
        self.assertNotIn("No help found", out_wrapped.getvalue())
        self.assertIn(
            "Global fx options: fx [OPTION] wrapped-cmd ...",
            out_wrapped.getvalue(),
        )

        # Binary executable paired with sibling .fx metadata uses the .fx docs.
        bin_cmd = contrib_dir / "bin-cmd"
        bin_cmd.write_bytes(b"\x7fELF\x00binary-tool")
        bin_cmd.chmod(0o755)
        (contrib_dir / "bin-cmd.fx").write_text(
            "#### CATEGORY=Diagnostic\n" "## usage: fx bin-cmd [--check]\n",
            encoding="utf-8",
        )
        out_bin = io.StringIO()
        err_bin = io.StringIO()
        rc_bin = fx_builtins.run_help(
            self.fuchsia_dir,
            ["bin-cmd"],
            stdout=out_bin,
            stderr=err_bin,
        )
        self.assertEqual(rc_bin, 0)
        self.assertEqual(err_bin.getvalue(), "")
        self.assertIn("usage: fx bin-cmd [--check]", out_bin.getvalue())
        self.assertNotIn("is a host tool and no metadata", out_bin.getvalue())
        self.assertIn(
            "Global fx options: fx [OPTION] bin-cmd ...",
            out_bin.getvalue(),
        )

        # Binary executable without sibling .fx reports host tool without metadata.
        bin_no_meta = contrib_dir / "bin-no-meta"
        bin_no_meta.write_bytes(b"\x7fELF\x00binary-tool")
        bin_no_meta.chmod(0o755)
        out_bin_no_meta = io.StringIO()
        rc_bin_no_meta = fx_builtins.run_help(
            self.fuchsia_dir,
            ["bin-no-meta"],
            stdout=out_bin_no_meta,
        )
        self.assertEqual(rc_bin_no_meta, 0)
        self.assertIn(
            "'//tools/devshell/contrib/bin-no-meta' is a host tool and no metadata was found. "
            "Try running `fx bin-no-meta -h`",
            out_bin_no_meta.getvalue(),
        )

        # Sibling .fx takes precedence when both <cmd> and <cmd>.fx exist.
        both_cmd = contrib_dir / "both-cmd"
        both_cmd.write_text(
            "#!/bin/bash\n## Script doc should be shadowed.\n",
            encoding="utf-8",
        )
        both_cmd.chmod(0o755)
        (contrib_dir / "both-cmd.fx").write_text(
            "## Metadata doc takes precedence.\n",
            encoding="utf-8",
        )
        out_both = io.StringIO()
        rc_both = fx_builtins.run_help(
            self.fuchsia_dir,
            ["both-cmd"],
            stdout=out_both,
        )
        self.assertEqual(rc_both, 0)
        self.assertIn("Metadata doc takes precedence.", out_both.getvalue())
        self.assertNotIn("Script doc should be shadowed.", out_both.getvalue())

        # Sibling .fx without ## lines prints "No help found" instead of wrapper docs.
        wrapper_with_docs = wrapper_dir / "documented_wrapper.sh"
        wrapper_with_docs.write_text(
            "#!/bin/bash\n## Generic wrapper doc should not leak.\n",
            encoding="utf-8",
        )
        wrapper_with_docs.chmod(0o755)
        nodoc_wrapped = contrib_dir / "nodoc-wrapped"
        nodoc_wrapped.symlink_to(pathlib.Path("lib/test/documented_wrapper.sh"))
        (contrib_dir / "nodoc-wrapped.fx").write_text(
            "#### CATEGORY=Documentation\n### Summary only\n",
            encoding="utf-8",
        )
        out_nodoc_wrapped = io.StringIO()
        rc_nodoc_wrapped = fx_builtins.run_help(
            self.fuchsia_dir,
            ["nodoc-wrapped"],
            stdout=out_nodoc_wrapped,
        )
        self.assertEqual(rc_nodoc_wrapped, 0)
        self.assertIn(
            "No help found. Try `fx nodoc-wrapped -h`",
            out_nodoc_wrapped.getvalue(),
        )
        self.assertNotIn(
            "Generic wrapper doc should not leak.",
            out_nodoc_wrapped.getvalue(),
        )

        # Vendor command paired with sibling .fx metadata uses the .fx docs.
        vendor_dir = (
            self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        )
        vendor_dir.mkdir(parents=True, exist_ok=True)
        vendor_cmd = vendor_dir / "acme-wrapped"
        vendor_cmd.write_text("#!/bin/bash\necho ok\n", encoding="utf-8")
        vendor_cmd.chmod(0o755)
        (vendor_dir / "acme-wrapped.fx").write_text(
            "## usage: fx acme-wrapped\n",
            encoding="utf-8",
        )
        out_vendor = io.StringIO()
        rc_vendor = fx_builtins.run_help(
            self.fuchsia_dir,
            ["acme-wrapped"],
            stdout=out_vendor,
        )
        self.assertEqual(rc_vendor, 0)
        self.assertIn("usage: fx acme-wrapped", out_vendor.getvalue())

        # Normal text script with no sibling .fx and no ## lines prints "No help found".
        plain_nodoc = contrib_dir / "plain-nodoc"
        plain_nodoc.write_text("#!/bin/bash\necho hi\n", encoding="utf-8")
        plain_nodoc.chmod(0o755)
        out_plain = io.StringIO()
        rc_plain = fx_builtins.run_help(
            self.fuchsia_dir,
            ["plain-nodoc"],
            stdout=out_plain,
        )
        self.assertEqual(rc_plain, 0)
        self.assertIn(
            "No help found. Try `fx plain-nodoc -h`", out_plain.getvalue()
        )
        self.assertIn(
            "Global fx options: fx [OPTION] plain-nodoc ...",
            out_plain.getvalue(),
        )

        # Standalone .fx metadata file (no sibling executable) still prints its docs.
        (contrib_dir / "only-meta.fx").write_text(
            "## usage: fx only-meta\n",
            encoding="utf-8",
        )
        out_only_meta = io.StringIO()
        rc_only_meta = fx_builtins.run_help(
            self.fuchsia_dir,
            ["only-meta"],
            stdout=out_only_meta,
        )
        self.assertEqual(rc_only_meta, 0)
        self.assertIn("usage: fx only-meta", out_only_meta.getvalue())

    @mock.patch.object(
        fx_builtins.help, "subprocess", autospec=True, spec_set=True
    )
    def test_help_bare_and_short_flags_print_usage_directly(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        out_bare = io.StringIO()
        err_bare = io.StringIO()
        rc_bare = fx_builtins.run_help(
            self.fuchsia_dir,
            [],
            stdout=out_bare,
            stderr=err_bare,
        )
        out_flag = io.StringIO()
        err_flag = io.StringIO()
        rc_flag = fx_builtins.run_help(
            self.fuchsia_dir,
            ["--no-contrib"],
            stdout=out_flag,
            stderr=err_flag,
        )
        self.assertEqual(rc_bare, 0)
        self.assertEqual(rc_flag, 0)
        self.assertEqual(err_bare.getvalue(), "")
        self.assertEqual(err_flag.getvalue(), "")
        mock_subprocess.run.assert_not_called()
        self.assertIn("usage: fx [--dir BUILD_DIR]", out_bare.getvalue())
        self.assertEqual(out_bare.getvalue(), out_flag.getvalue())

    def test_help_vendor_registered_command_via_top_level_help(self) -> None:
        vendor_reg_dir = (
            self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        )
        vendor_reg_dir.mkdir(parents=True, exist_ok=True)
        (vendor_reg_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "acme-target-cmd": {
                        "category": "Build",
                        "summary": "acme target command",
                        "target": "//vendor/acme/tools:acme_target_cmd",
                    },
                    "acme-script-cmd": {
                        "category": "Build",
                        "summary": "acme script command",
                        "script": "//vendor/acme/tools/acme_script_cmd.sh",
                    },
                }
            ),
            encoding="utf-8",
        )
        staged_vendor_bin = (
            self.fuchsia_dir
            / "out"
            / "_fx_host_tools"
            / "vendor"
            / "acme"
            / "acme-target-cmd"
        )
        staged_vendor_bin.parent.mkdir(parents=True, exist_ok=True)
        staged_vendor_bin.write_text(
            '#!/bin/bash\necho "acme-target-cmd detailed flag help"\n',
            encoding="utf-8",
        )
        staged_vendor_bin.chmod(0o755)

        out_target = io.StringIO()
        err_target = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {"FUCHSIA_OUT_DIR": str(self.fuchsia_dir / "out")},
            clear=False,
        ):
            rc_target = fx_builtins.run_help(
                self.fuchsia_dir,
                ["acme-target-cmd"],
                stdout=out_target,
                stderr=err_target,
            )
        self.assertEqual(rc_target, 0)
        self.assertIn(
            "acme-target-cmd detailed flag help",
            out_target.getvalue(),
        )

        script_file = (
            self.fuchsia_dir
            / "vendor"
            / "acme"
            / "tools"
            / "acme_script_cmd.sh"
        )
        script_file.parent.mkdir(parents=True, exist_ok=True)
        script_file.write_text(
            '#!/bin/bash\necho "acme-script-cmd help"\n', encoding="utf-8"
        )
        script_file.chmod(0o755)

        out_script = io.StringIO()
        err_script = io.StringIO()
        rc_script = fx_builtins.run_help(
            self.fuchsia_dir,
            ["acme-script-cmd"],
            stdout=out_script,
            stderr=err_script,
        )
        self.assertEqual(rc_script, 0)
        self.assertIn("acme-script-cmd help", out_script.getvalue())

    def test_help_registered_non_executable_script_fallbacks(self) -> None:
        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_data = json.loads(reg_path.read_text(encoding="utf-8"))
        reg_data["noexec-doc"] = {
            "category": "Other",
            "summary": "non-exec script with doc comments",
            "script": "//tools/devshell/noexec_doc.sh",
        }
        reg_data["noexec-nodoc"] = {
            "category": "Other",
            "summary": "non-exec script without doc comments",
            "script": "//tools/devshell/noexec_nodoc.sh",
        }
        reg_path.write_text(json.dumps(reg_data), encoding="utf-8")

        doc_script = self.fuchsia_dir / "tools" / "devshell" / "noexec_doc.sh"
        doc_script.write_text(
            "#!/bin/bash\n"
            "## usage: fx noexec-doc\n"
            "## Doc fallback works.\n",
            encoding="utf-8",
        )
        doc_script.chmod(0o644)

        nodoc_script = (
            self.fuchsia_dir / "tools" / "devshell" / "noexec_nodoc.sh"
        )
        nodoc_script.write_text("#!/bin/bash\necho hi\n", encoding="utf-8")
        nodoc_script.chmod(0o644)

        out_doc = io.StringIO()
        err_doc = io.StringIO()
        with mock.patch.object(
            builder,
            "ensure_registered_host_tool",
            autospec=True,
            spec_set=True,
        ) as mock_ensure:
            rc_doc = fx_builtins.run_help(
                self.fuchsia_dir,
                ["noexec-doc"],
                stdout=out_doc,
                stderr=err_doc,
            )
        self.assertEqual(rc_doc, 0)
        self.assertEqual(mock_ensure.call_count, 0)
        self.assertIn("usage: fx noexec-doc", out_doc.getvalue())
        self.assertIn("Doc fallback works.", out_doc.getvalue())
        self.assertIn(
            "Global fx options: fx [OPTION] noexec-doc ...",
            out_doc.getvalue(),
        )

        out_nodoc = io.StringIO()
        err_nodoc = io.StringIO()
        with mock.patch.object(
            builder,
            "ensure_registered_host_tool",
            autospec=True,
            spec_set=True,
        ) as mock_ensure2:
            rc_nodoc = fx_builtins.run_help(
                self.fuchsia_dir,
                ["noexec-nodoc"],
                stdout=out_nodoc,
                stderr=err_nodoc,
            )
        self.assertEqual(rc_nodoc, 0)
        self.assertEqual(mock_ensure2.call_count, 0)
        self.assertIn(
            "non-exec script without doc comments", out_nodoc.getvalue()
        )
        self.assertIn("Category: Other", out_nodoc.getvalue())
        self.assertIn(
            "Registry: script //tools/devshell/noexec_nodoc.sh",
            out_nodoc.getvalue(),
        )

    def test_help_registered_python_script_no_dash_s_and_pythonpath(
        self,
    ) -> None:
        (self.fuchsia_dir / "help_helper_mod.py").write_text(
            'MARKER = "from_fuchsia_dir"\n', encoding="utf-8"
        )
        py_script = self.fuchsia_dir / "tools" / "devshell" / "py_help_cmd.py"
        py_script.write_text(
            "import sys\n"
            "import help_helper_mod\n"
            'print(f"NO_SITE={sys.flags.no_site}:{help_helper_mod.MARKER}")\n',
            encoding="utf-8",
        )
        py_script.chmod(0o644)

        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_data = json.loads(reg_path.read_text(encoding="utf-8"))
        reg_data["py-help-cmd"] = {
            "category": "Other",
            "summary": "python help cmd",
            "script": "//tools/devshell/py_help_cmd.py",
        }
        reg_path.write_text(json.dumps(reg_data), encoding="utf-8")

        out_py = io.StringIO()
        err_py = io.StringIO()
        rc_py = fx_builtins.run_help(
            self.fuchsia_dir,
            ["py-help-cmd"],
            stdout=out_py,
            stderr=err_py,
        )
        self.assertEqual(rc_py, 0, msg=err_py.getvalue())
        self.assertIn("NO_SITE=0:from_fuchsia_dir", out_py.getvalue())

    def test_optional_features_meta_is_dataclass(self) -> None:
        self.assertTrue(dataclasses.is_dataclass(fx_builtins.OptionalFeature))
        features = fx_builtins.load_optional_features_meta(self.fuchsia_dir)
        self.assertTrue(len(features) >= 5)
        for feat in features:
            self.assertIsInstance(feat, fx_builtins.OptionalFeature)
            self.assertIsInstance(feat.name, str)
            self.assertIsInstance(feat.default_enabled, bool)
            self.assertIsInstance(feat.description, tuple)
            self.assertTrue(len(feat.description) > 0)

        lib_dir = self.fuchsia_dir / "tools" / "devshell" / "lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        features_sh = lib_dir / "fx-optional-features.sh"
        features_sh.write_text(
            "_FX_OPTIONAL_FEATURES_SPEC=(\n"
            '  "old_feat|enabled|Old description"\n'
            ")\n"
            "_FX_OPTIONAL_FEATURES_SPEC=(\n"
            '  "custom_feat|disabled|First line"\n'
            '  "custom_feat|disabled|Second line"\n'
            ")\n",
            encoding="utf-8",
        )
        custom_features = fx_builtins.load_optional_features_meta(
            self.fuchsia_dir
        )
        self.assertSequenceEqual(
            custom_features,
            (
                fx_builtins.OptionalFeature(
                    name="custom_feat",
                    default_enabled=False,
                    description=("First line", "Second line"),
                ),
            ),
        )

        # Empty file in fuchsia_dir must not fall back to embedded defaults.
        features_sh.write_text("", encoding="utf-8")
        self.assertSequenceEqual(
            fx_builtins.load_optional_features_meta(self.fuchsia_dir), ()
        )

    def test_load_agent_env_vars(self) -> None:
        lib_dir = self.fuchsia_dir / "tools" / "devshell" / "lib"
        lib_dir.mkdir(parents=True, exist_ok=True)
        (lib_dir / "agents.txt").write_text(
            "# comment\n\nCUSTOM_AGENT_ONE\nSHARED_VAR\n", encoding="utf-8"
        )
        (lib_dir / "agent_session_ids.txt").write_text(
            "SHARED_VAR\nCUSTOM_SESSION_ID\n", encoding="utf-8"
        )
        self.assertSequenceEqual(
            fx_builtins.load_agent_env_vars(self.fuchsia_dir),
            ("CUSTOM_AGENT_ONE", "SHARED_VAR", "CUSTOM_SESSION_ID"),
        )

    def test_builtins_registry(self) -> None:
        self.assertEqual(
            set(fx_builtins.BUILTINS.keys()),
            {
                "get-src-dir",
                "get-build-dir",
                "registry",
                "help",
                "use",
                "list-boards",
                "list-products",
                "host-tool",
                "vendor",
                "metrics",
            },
        )
        self.assertIsNone(fx_builtins.BUILTINS["help"].can_handle)
        for name, entry in fx_builtins.BUILTINS.items():
            self.assertIsInstance(entry, fx_builtins.BuiltinCommand)
            self.assertEqual(entry.name, name)
            self.assertTrue(callable(entry.handler))

    def test_compute_prebuilt_all_paths_matches_platform_sh(self) -> None:
        platform_sh_text = metadata.read_lib_text(
            self.fuchsia_dir, "platform.sh"
        )
        self.assertTrue(platform_sh_text)
        platform_sh_copy = self.fuchsia_dir / "platform_copy.sh"
        platform_sh_copy.write_text(platform_sh_text, encoding="utf-8")
        cp = subprocess.run(
            (
                "/bin/bash",
                "-c",
                'export FUCHSIA_DIR="$1"; source "$2" && printf "%s" "${!3}"',
                "bash",
                str(self.fuchsia_dir),
                str(platform_sh_copy),
                "PREBUILT_" + "ALL_PATHS",
            ),
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            check=True,
        )
        self.assertEqual(
            fx_builtins.compute_prebuilt_all_paths(self.fuchsia_dir),
            cp.stdout,
        )
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        self.assertEqual(platform_vars["FUCHSIA_DIR"], str(self.fuchsia_dir))
        self.assertEqual(
            platform_vars["PREBUILT_3P_DIR"],
            f"{self.fuchsia_dir}/prebuilt/third_party",
        )
        self.assertTrue(
            platform_vars["PREBUILT_PYTHON3"].endswith("/bin/python3")
        )
        self.assertTrue(platform_vars["PREBUILT_TOOL_PATHS"])

    @mock.patch.object(
        fx_builtins.help, "subprocess", autospec=True, spec_set=True
    )
    def test_help_full_core_vendor_legacy_builtins_and_host_tools(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_path.write_text(
            json.dumps(
                {
                    "get-src-dir": {
                        "category": "Build",
                        "script": "//tools/devshell/host_tools/get_src_dir/get_src_dir.sh",
                        "summary": "registered get-src-dir summary",
                    },
                    "reg-contrib": {
                        "category": "Testing",
                        "contrib": True,
                        "summary": "registered contrib tool",
                        "target": "//tools/foo:reg_contrib",
                    },
                    "reg-deprecated": {
                        "category": "Other",
                        "contrib": True,
                        "deprecated": True,
                        "summary": "registered deprecated contrib tool",
                        "target": "//tools/foo:reg_deprecated",
                    },
                    "registry": {
                        "category": "Source tree",
                        "script": "//tools/devshell/fx_cli/registry.py",
                        "summary": "query the fx host tools registry",
                    },
                }
            ),
            encoding="utf-8",
        )

        # Vendor registry + legacy vendor scripts (including shadowed entry).
        vendor_devshell = (
            self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        )
        vendor_contrib = vendor_devshell / "contrib"
        vendor_contrib.mkdir(parents=True, exist_ok=True)
        (vendor_devshell / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "acme-reg": {
                        "category": "Build",
                        "summary": "acme registered tool",
                        "target": "//vendor/acme/tools:acme_reg",
                    }
                }
            ),
            encoding="utf-8",
        )
        shadowed_vendor = vendor_devshell / "acme-reg"
        shadowed_vendor.write_text(
            "#!/bin/bash\n#### CATEGORY=Build\n### legacy shadowed summary\n",
            encoding="utf-8",
        )
        shadowed_vendor.chmod(0o755)

        vendor_legacy = vendor_devshell / "acme-legacy"
        vendor_legacy.write_text(
            "#!/bin/bash\n#### CATEGORY=Category UpperCASE 1\n### vendor legacy summary\n",
            encoding="utf-8",
        )
        vendor_legacy.chmod(0o755)

        vendor_contrib_cmd = vendor_contrib / "acme-contrib"
        vendor_contrib_cmd.write_text(
            "#!/bin/bash\n#### CATEGORY=Build\n### vendor contrib summary\n",
            encoding="utf-8",
        )
        vendor_contrib_cmd.chmod(0o755)

        # Core legacy + contrib + deprecated + .fx dedup + unannotated host-tools.
        core_devshell = self.fuchsia_dir / "tools" / "devshell"
        core_contrib = core_devshell / "contrib"
        core_contrib.mkdir(parents=True, exist_ok=True)

        legacy_dep = core_devshell / "old-cmd"
        legacy_dep.write_text(
            "#!/bin/bash\n#### CATEGORY=Build\n#### DEPRECATED\n### old build cmd\n",
            encoding="utf-8",
        )
        legacy_dep.chmod(0o755)

        legacy_nocat = core_devshell / "nocat-cmd"
        legacy_nocat.write_text(
            "#!/bin/bash\n### no category cmd\n", encoding="utf-8"
        )
        legacy_nocat.chmod(0o755)

        # Executable + sibling .fx should appear only once using .fx metadata.
        paired_exec = core_contrib / "paired-cmd"
        paired_exec.write_text(
            "#!/bin/bash\n#### CATEGORY=Other\n### wrong exec summary\n",
            encoding="utf-8",
        )
        paired_exec.chmod(0o755)
        (core_contrib / "paired-cmd.fx").write_text(
            "#### CATEGORY=Documentation\n### paired fx metadata summary\n",
            encoding="utf-8",
        )

        # Build dir with unannotated and annotated host-tools binaries.
        build_dir = self.fuchsia_dir / "out" / "default"
        host_tools_dir = build_dir / "host-tools"
        host_tools_dir.mkdir(parents=True, exist_ok=True)
        for ht_name in ("unannotated-bin", "get-src-dir", "use", "old-cmd"):
            ht_bin = host_tools_dir / ht_name
            ht_bin.write_text("#!/bin/bash\n", encoding="utf-8")
            ht_bin.chmod(0o755)

        out_default = io.StringIO()
        err_default = io.StringIO()
        rc_default = fx_builtins.run_help(
            self.fuchsia_dir,
            ("--full",),
            build_dir_override="out/default",
            stdout=out_default,
            stderr=err_default,
        )
        self.assertEqual(rc_default, 0)
        self.assertEqual(err_default.getvalue(), "")
        mock_subprocess.run.assert_not_called()
        full_text = out_default.getvalue()

        # Header starts without `usage: fx ...` (required by tools/devshell/helpdoc).
        self.assertTrue(
            full_text.startswith("Run Fuchsia development commands.")
        )
        # Known categories ordered before custom categories, and normalized.
        self.assertLess(
            full_text.index("Source tree:\n"),
            full_text.index("Documentation:\n"),
        )
        self.assertLess(
            full_text.index("Documentation:\n"),
            full_text.index("Build:\n"),
        )
        self.assertLess(
            full_text.index("Build:\n"),
            full_text.index("Category uppercase 1:\n"),
        )
        self.assertIn(
            "Category uppercase 1:\n  vendor acme acme-legacy", full_text
        )
        self.assertIn("unknown category:\n  nocat-cmd", full_text)

        # Deduplication: registered shadows legacy; .fx shadows exec; builtins appear once.
        self.assertEqual(full_text.count("vendor acme acme-reg"), 1)
        self.assertIn("acme registered tool", full_text)
        self.assertNotIn("legacy shadowed summary", full_text)
        self.assertEqual(full_text.count("paired-cmd"), 1)
        self.assertIn("(contrib) paired fx metadata summary", full_text)
        self.assertNotIn("wrong exec summary", full_text)
        self.assertEqual(full_text.count("  get-src-dir "), 1)
        self.assertIn("  use ", full_text)
        self.assertIn("  list-boards ", full_text)
        self.assertIn("  list-products ", full_text)
        self.assertIn("  host-tool ", full_text)
        self.assertNotIn("  help ", full_text)

        # Default hides deprecated, shows contrib.
        self.assertIn("(contrib) registered contrib tool", full_text)
        self.assertIn("(contrib) vendor contrib summary", full_text)
        self.assertNotIn("old-cmd", full_text)
        self.assertNotIn("reg-deprecated", full_text)

        # Unannotated host-tools binary appears, while known commands are excluded.
        self.assertIn(
            "Host binaries produced by the build with no metadata", full_text
        )
        host_section = full_text.split(
            "Host binaries produced by the build with no metadata"
        )[1].split("fx help flags:")[0]
        self.assertIn("  unannotated-bin", host_section)
        self.assertNotIn("  get-src-dir", host_section)
        self.assertNotIn("  use", host_section)
        self.assertNotIn("  old-cmd", host_section)
        self.assertIn("fx help flags: fx help [OPTION]", full_text)
        self.assertIn("Global fx options: fx [OPTION]  ...", full_text)

        # --no-contrib hides all contrib commands (core, vendor, registered).
        out_no_contrib = io.StringIO()
        rc_no_contrib = fx_builtins.run_help(
            self.fuchsia_dir,
            ("--full", "--no-contrib"),
            build_dir_override="out/default",
            stdout=out_no_contrib,
        )
        self.assertEqual(rc_no_contrib, 0)
        no_contrib_text = out_no_contrib.getvalue()
        self.assertNotIn("reg-contrib", no_contrib_text)
        self.assertNotIn("paired-cmd", no_contrib_text)
        self.assertNotIn("acme-contrib", no_contrib_text)
        self.assertIn("vendor acme acme-reg", no_contrib_text)

        # --deprecated includes deprecated commands with (DEPRECATED) prefix.
        out_dep = io.StringIO()
        rc_dep = fx_builtins.run_help(
            self.fuchsia_dir,
            ("--full", "--deprecated"),
            build_dir_override="out/default",
            stdout=out_dep,
        )
        self.assertEqual(rc_dep, 0)
        dep_text = out_dep.getvalue()
        self.assertIn("(DEPRECATED) old build cmd", dep_text)
        self.assertIn(
            "(DEPRECATED) (contrib) registered deprecated contrib tool",
            dep_text,
        )

    def test_help_vendor_subcommand_and_builtin_fallback(self) -> None:
        vendor_devshell = (
            self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        )
        vendor_devshell.mkdir(parents=True, exist_ok=True)
        vendor_cmd = vendor_devshell / "acme-tool"
        vendor_cmd.write_text(
            "#!/bin/bash\n"
            "## usage: fx vendor acme acme-tool [--check]\n"
            "## Runs acme-tool.\n",
            encoding="utf-8",
        )
        vendor_cmd.chmod(0o755)

        out_vendor = io.StringIO()
        rc_vendor = fx_builtins.run_help(
            self.fuchsia_dir,
            ("vendor", "acme", "acme-tool"),
            stdout=out_vendor,
        )
        self.assertEqual(rc_vendor, 0)
        self.assertIn(
            "usage: fx vendor acme acme-tool [--check]", out_vendor.getvalue()
        )
        self.assertIn(
            "Global fx options: fx [OPTION] vendor acme acme-tool ...",
            out_vendor.getvalue(),
        )

        # Built-in fallback works when legacy scripts are absent on disk.
        for cmd_name, expected_snippet in (
            ("use", "usage: fx use DIR"),
            ("list-boards", "usage: fx list-boards"),
            ("list-products", "usage: fx list-products"),
            ("host-tool", "usage: fx host-tool [--no-build] [--print]"),
            ("get-build-dir", "FUCHSIA_BUILD_DIR"),
        ):
            out_b = io.StringIO()
            rc_b = fx_builtins.run_help(
                self.fuchsia_dir, (cmd_name,), stdout=out_b
            )
            self.assertEqual(rc_b, 0)
            self.assertIn(expected_snippet, out_b.getvalue())
            self.assertIn(
                f"Global fx options: fx [OPTION] {cmd_name} ...",
                out_b.getvalue(),
            )

        # Unknown multi-word help prints not found cleanly.
        out_multi = io.StringIO()
        rc_multi = fx_builtins.run_help(
            self.fuchsia_dir, ("unknown", "extra"), stdout=out_multi
        )
        self.assertEqual(rc_multi, 0)
        self.assertIn(
            "Command unknown extra not found. Try `fx help`",
            out_multi.getvalue(),
        )

    def test_ensure_prebuilts_valid_dedup_logging_and_errors(self) -> None:
        log_file = self.fuchsia_dir / "out" / ".on-demand-fetch-log"
        base_env = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("_FX_LOADED_DEP_")
            and k != "FX_ON_DEMAND_PREBUILTS_LOG_FETCHES"
        }
        shac_rel = str(
            pathlib.PurePosixPath("prebuilt", "tools", "shac", "shac")
        )
        jq_rel = str(
            pathlib.PurePosixPath(
                "prebuilt", "third_party", "jq", "linux-x64", "bin", "jq"
            )
        )
        gn_rel = str(
            pathlib.PurePosixPath(
                "prebuilt", "third_party", "gn", "linux-x64", "gn"
            )
        )
        with mock.patch.dict(os.environ, base_env, clear=True):
            fx_builtins.common.ensure_prebuilts(
                self.fuchsia_dir,
                (
                    str(self.fuchsia_dir / shac_rel),
                    f"//{jq_rel}",
                    shac_rel,
                ),
            )
            self.assertEqual(
                os.environ.get("_FX_LOADED_DEP_prebuilt_tools_shac_shac"), "1"
            )
            self.assertEqual(
                os.environ.get(
                    "_FX_LOADED_DEP_prebuilt_third_party_jq_linux_x64_bin_jq"
                ),
                "1",
            )
            self.assertFalse(log_file.exists())

        with mock.patch.dict(
            os.environ,
            base_env | {"FX_ON_DEMAND_PREBUILTS_LOG_FETCHES": "1"},
            clear=True,
        ):
            fx_builtins.common.ensure_prebuilts(
                self.fuchsia_dir,
                (
                    f"//{shac_rel}",
                    gn_rel,
                ),
            )
            # Second call is deduplicated via _FX_LOADED_DEP_*.
            fx_builtins.common.ensure_prebuilts(
                self.fuchsia_dir, (f"//{shac_rel}",)
            )
        self.assertSequenceEqual(
            log_file.read_text(encoding="utf-8").splitlines(),
            (f"jiri fetch-package {shac_rel} {gn_rel}",),
        )

        with self.assertRaises(ValueError):
            fx_builtins.common.ensure_prebuilts(self.fuchsia_dir, ())
        with self.assertRaises(ValueError):
            fx_builtins.common.ensure_prebuilts(self.fuchsia_dir, ("",))
        with self.assertRaises(ValueError):
            fx_builtins.common.ensure_prebuilts(
                self.fuchsia_dir, (str(self.fuchsia_dir / "out/not-prebuilt"),)
            )

    def _make_stub_regenerator(self) -> tuple[pathlib.Path, pathlib.Path]:
        regen_log = self.fuchsia_dir / "regen.log"
        regen_script = self.fuchsia_dir / "build" / "regenerator"
        regen_script.parent.mkdir(parents=True, exist_ok=True)
        regen_script.write_text(
            "#!/bin/bash\n"
            f'echo "$*" >> "{regen_log}"\n'
            'for arg in "$@"; do\n'
            '  if [[ "$arg" == --fuchsia-build-dir=* ]]; then\n'
            '    bdir="${arg#--fuchsia-build-dir=}"\n'
            '    if [[ ! -f "${bdir}/fx.config" ]]; then\n'
            '      echo "FUCHSIA_ARCH=\'x64\'" > "${bdir}/fx.config"\n'
            "    fi\n"
            "  fi\n"
            "done\n",
            encoding="utf-8",
        )
        regen_script.chmod(0o755)
        return regen_script, regen_log

    def test_use_help_and_invalid_build_dir(self) -> None:
        out_help = io.StringIO()
        err_help = io.StringIO()
        rc_help = fx_builtins.run_use(
            self.fuchsia_dir, ("--help",), stdout=out_help, stderr=err_help
        )
        self.assertEqual(rc_help, 0)
        self.assertIn("usage: fx use DIR", out_help.getvalue())
        self.assertEqual(err_help.getvalue(), "")

        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )
        out_bad = io.StringIO()
        err_bad = io.StringIO()
        rc_bad = fx_builtins.run_use(
            self.fuchsia_dir,
            ("out/nonexistent",),
            stdout=out_bad,
            stderr=err_bad,
        )
        self.assertEqual(rc_bad, 1)
        self.assertIn(
            '"out/nonexistent" is not a valid build dir.', err_bad.getvalue()
        )
        self.assertIn("usage: fx use DIR", out_bad.getvalue())
        self.assertEqual(
            (self.fuchsia_dir / ".fx-build-dir")
            .read_text(encoding="utf-8")
            .strip(),
            "out/default",
        )

    def test_use_switches_build_dir_regenerator_and_device_warnings(
        self,
    ) -> None:
        _, regen_log = self._make_stub_regenerator()
        secondary = self.fuchsia_dir / "out" / "secondary"
        secondary.mkdir(parents=True, exist_ok=True)
        (secondary / "args.gn").write_text("", encoding="utf-8")
        # Deliberately omit fx.config on first switch to verify full regen + symlinks-only.
        with mock.patch.dict(
            os.environ,
            {
                "PATH": os.environ.get("PATH", ""),
                "FUCHSIA_NODENAME": "",
                "FUCHSIA_DEVICE_ADDR": "",
            },
            clear=False,
        ):
            out = io.StringIO()
            err = io.StringIO()
            rc = fx_builtins.run_use(
                self.fuchsia_dir,
                (f"{secondary}/",),
                stdout=out,
                stderr=err,
            )
            self.assertEqual(rc, 0, msg=err.getvalue())
            self.assertEqual(
                (self.fuchsia_dir / ".fx-build-dir").read_text(
                    encoding="utf-8"
                ),
                "out/secondary\n",
            )
            self.assertEqual(
                os.environ.get("FUCHSIA_BUILD_DIR"), str(secondary)
            )
            self.assertEqual(os.environ.get("FUCHSIA_ARCH"), "x64")
            self.assertEqual(err.getvalue(), "")

        regen_lines = regen_log.read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(regen_lines), 2)
        self.assertNotIn("--symlinks-only", regen_lines[0])
        self.assertIn("--symlinks-only", regen_lines[1])

        # With .device set and both FUCHSIA_NODENAME and FUCHSIA_DEVICE_ADDR overriding it.
        (self.fuchsia_dir / "out" / "secondary.device").write_text(
            "foo\n", encoding="utf-8"
        )
        regen_log.unlink()
        with mock.patch.dict(
            os.environ,
            {
                "FUCHSIA_NODENAME": "bar",
                "FUCHSIA_DEVICE_ADDR": "baz",
                "_FX_TEST_STDERR_IS_TTY": "0",
            },
            clear=False,
        ):
            out_warn = io.StringIO()
            err_warn = io.StringIO()
            rc_warn = fx_builtins.run_use(
                self.fuchsia_dir,
                (),
                build_dir_override="out/secondary",
                stdout=out_warn,
                stderr=err_warn,
            )
        self.assertEqual(rc_warn, 0)
        # fx.config already exists, so regenerator runs only once with --symlinks-only.
        self.assertEqual(
            len(regen_log.read_text(encoding="utf-8").splitlines()), 1
        )
        self.assertSequenceEqual(
            err_warn.getvalue().splitlines(),
            (
                'INFO: The default device for out/secondary is "foo".',
                'WARNING: However, you\'ve overridden this by setting $FUCHSIA_NODENAME="bar" and $FUCHSIA_DEVICE_ADDR="baz".',
                'WARNING: If you want to use "foo", please unset the $FUCHSIA_NODENAME and $FUCHSIA_DEVICE_ADDR environment variable.',
            ),
        )

        # Without .device set, env override prints unset-target status & warning.
        (self.fuchsia_dir / "out" / "secondary.device").unlink()
        with mock.patch.dict(
            os.environ,
            {
                "FUCHSIA_NODENAME": "bar",
                "FUCHSIA_DEVICE_ADDR": "",
                "_FX_TEST_STDERR_IS_TTY": "0",
            },
            clear=False,
        ):
            err_unset = io.StringIO()
            rc_unset = fx_builtins.run_use(
                self.fuchsia_dir,
                ("out/secondary",),
                stdout=io.StringIO(),
                stderr=err_unset,
            )
        self.assertEqual(rc_unset, 0)
        self.assertSequenceEqual(
            err_unset.getvalue().splitlines(),
            (
                "INFO: The default device for out/secondary is not set.",
                'WARNING: However, you\'ve overridden this by setting $FUCHSIA_NODENAME="bar".',
                "WARNING: If you want to use leave it unset, please unset the $FUCHSIA_NODENAME environment variable.",
            ),
        )

    def test_use_lists_build_dirs_non_tui_and_tui(self) -> None:
        self._make_stub_regenerator()
        out_root = self.fuchsia_dir / "out"
        for name in ("default", "secondary", "_build_caches", "rust-analyzer"):
            (out_root / name).mkdir(parents=True, exist_ok=True)
        for valid_dir in ("default", "secondary"):
            (out_root / valid_dir / "args.gn").write_text("", encoding="utf-8")
            (out_root / valid_dir / "fx.config").write_text(
                "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
            )
        for ignored_file in (
            "default.zircon",
            "default.device",
            "app.crash.log",
            "metrics.json",
            "repro_123.instructions",
            "default.build_lock",
            ".hidden",
        ):
            (out_root / ignored_file).write_text("", encoding="utf-8")
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )

        # Non-TUI default listing (ffx missing -> defaults to text, exits 1).
        out_list = io.StringIO()
        err_list = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {
                "_FX_BUILD_DIR": "",
                "FUCHSIA_BUILD_DIR": "",
                "_FX_TEST_STDERR_IS_TTY": "0",
            },
            clear=False,
        ):
            rc_list = fx_builtins.run_use(
                self.fuchsia_dir, (), stdout=out_list, stderr=err_list
            )
        self.assertEqual(rc_list, 1)
        self.assertSequenceEqual(
            out_list.getvalue().splitlines(),
            ("out/default (current)", "out/secondary"),
        )
        self.assertIn("INFO: listing build directories:", err_list.getvalue())

        # TUI mode via mock ffx + mock gum chooses out/secondary and switches.
        ffx_bin = out_root / "default" / "host-tools" / "ffx"
        ffx_bin.parent.mkdir(parents=True, exist_ok=True)
        ffx_bin.write_text(
            "#!/bin/bash\n"
            'if [[ "$3" == "ffx.ui.mode" ]]; then echo \'"text"\'; exit 0; fi\n'
            'if [[ "$3" == "ffx.ui.overrides" ]]; then echo \'{"fx-use": "tui"}\'; exit 0; fi\n',
            encoding="utf-8",
        )
        ffx_bin.chmod(0o755)

        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        gum_bin = (
            pathlib.Path(platform_vars["PREBUILT_3P_DIR"])
            / "gum"
            / platform_vars["HOST_PLATFORM"]
            / "gum"
        )
        gum_bin.parent.mkdir(parents=True, exist_ok=True)
        gum_bin.write_text(
            '#!/bin/bash\necho "out/secondary"\n', encoding="utf-8"
        )
        gum_bin.chmod(0o755)

        out_tui = io.StringIO()
        err_tui = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {
                "_FX_BUILD_DIR": "",
                "FUCHSIA_BUILD_DIR": "",
                "FUCHSIA_NODENAME": "",
                "FUCHSIA_DEVICE_ADDR": "",
                "_FX_TEST_STDERR_IS_TTY": "0",
            },
            clear=False,
        ):
            rc_tui = fx_builtins.run_use(
                self.fuchsia_dir, (), stdout=out_tui, stderr=err_tui
            )
        self.assertEqual(rc_tui, 0, msg=err_tui.getvalue())
        self.assertEqual(
            (self.fuchsia_dir / ".fx-build-dir")
            .read_text(encoding="utf-8")
            .strip(),
            "out/secondary",
        )

        # TUI picker canceled (empty selection) exits 1 with helpful error.
        gum_bin.write_text("#!/bin/bash\nexit 130\n", encoding="utf-8")
        err_cancel = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {
                "_FX_BUILD_DIR": "",
                "FUCHSIA_BUILD_DIR": "",
                "_FX_TEST_STDERR_IS_TTY": "0",
            },
            clear=False,
        ):
            (self.fuchsia_dir / ".fx-build-dir").write_text(
                "out/default\n", encoding="utf-8"
            )
            rc_cancel = fx_builtins.run_use(
                self.fuchsia_dir, (), stdout=io.StringIO(), stderr=err_cancel
            )
        self.assertEqual(rc_cancel, 1)
        self.assertIn("No build directory picked.", err_cancel.getvalue())

    def test_list_boards_and_list_products(self) -> None:
        (self.fuchsia_dir / "boards").mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / "vendor" / "acme" / "boards").mkdir(
            parents=True, exist_ok=True
        )
        for p in (
            self.fuchsia_dir / "boards" / "x64.gni",
            self.fuchsia_dir / "boards" / "x64-reduced-perf-variation.gni",
            self.fuchsia_dir / "boards" / ".hidden.gni",
            self.fuchsia_dir / "boards" / "README.md",
            self.fuchsia_dir / "vendor" / "acme" / "boards" / "x64.gni",
            self.fuchsia_dir / "vendor" / "acme" / "boards" / "alder.gni",
        ):
            p.write_text("", encoding="utf-8")

        out_boards = io.StringIO()
        rc_boards = fx_builtins.run_list_boards(
            self.fuchsia_dir, (), stdout=out_boards
        )
        self.assertEqual(rc_boards, 0)
        # Matches bash `sort -u` on `*.gni` basenames (`-` < `.`, deduplicated).
        self.assertSequenceEqual(
            out_boards.getvalue().splitlines(),
            ("alder", "x64-reduced-perf-variation", "x64"),
        )

        (self.fuchsia_dir / "products").mkdir(parents=True, exist_ok=True)
        (self.fuchsia_dir / "vendor" / "acme" / "products").mkdir(
            parents=True, exist_ok=True
        )
        for p in (
            self.fuchsia_dir / "products" / "core.gni",
            self.fuchsia_dir / "products" / "bringup.gni",
            self.fuchsia_dir / "products" / ".hidden.gni",
            self.fuchsia_dir / "vendor" / "acme" / "products" / "builder.gni",
        ):
            p.write_text("", encoding="utf-8")

        out_products = io.StringIO()
        rc_products = fx_builtins.run_list_products(
            self.fuchsia_dir, (), stdout=out_products
        )
        self.assertEqual(rc_products, 0)
        self.assertSequenceEqual(
            out_products.getvalue().splitlines(),
            ("bringup", "builder", "core"),
        )

    @unittest.skipIf(os.geteuid() == 0, "root ignores chmod 000 permissions")
    def test_list_boards_propagates_oserror(self) -> None:
        boards_dir = self.fuchsia_dir / "boards"
        boards_dir.mkdir(parents=True, exist_ok=True)
        boards_dir.chmod(0o000)
        try:
            with self.assertRaises(PermissionError):
                fx_builtins.run_list_boards(
                    self.fuchsia_dir, (), stdout=io.StringIO()
                )
        finally:
            boards_dir.chmod(0o755)

    def test_host_tool_help_and_invalid_syntax(self) -> None:
        for flag in ("-h", "--help"):
            out_h = io.StringIO()
            err_h = io.StringIO()
            rc_h = fx_builtins.run_host_tool(
                self.fuchsia_dir, (flag,), stdout=out_h, stderr=err_h
            )
            self.assertEqual(rc_h, 0)
            self.assertIn("usage: fx host-tool", out_h.getvalue())
            self.assertEqual(err_h.getvalue(), "")

        out_bad = io.StringIO()
        err_bad = io.StringIO()
        rc_bad = fx_builtins.run_host_tool(
            self.fuchsia_dir, ("--bogus", "gn"), stdout=out_bad, stderr=err_bad
        )
        self.assertEqual(rc_bad, 1)
        self.assertIn("Unrecognized option: --bogus", err_bad.getvalue())
        self.assertIn("usage: fx host-tool", out_bad.getvalue())

        err_empty = io.StringIO()
        rc_empty = fx_builtins.run_host_tool(
            self.fuchsia_dir, (), stdout=io.StringIO(), stderr=err_empty
        )
        self.assertEqual(rc_empty, 1)
        self.assertIn("Invalid syntax", err_empty.getvalue())

    def test_host_tool_registered_script_target_print_env_and_collision(
        self,
    ) -> None:
        probe_sh = self.fuchsia_dir / "tools" / "probe.sh"
        probe_sh.parent.mkdir(parents=True, exist_ok=True)
        probe_sh.write_text(
            "#!/bin/bash\n"
            'echo "INJECT=${FX_INJECT_PREBUILT_PATHS}|ASAN=${ASAN_SYMBOLIZER_PATH}|LLVM=${LLVM_SYMBOLIZER_OPTS}|ARGS=$*"\n',
            encoding="utf-8",
        )
        probe_sh.chmod(0o755)

        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_path.write_text(
            json.dumps(
                {
                    "probe-isolated": {
                        "category": "Build",
                        "script": "//tools/probe.sh",
                        "summary": "isolated probe",
                    },
                    "probe-injected": {
                        "category": "Build",
                        "inject_prebuilt_paths": True,
                        "script": "//tools/probe.sh",
                        "summary": "injected probe",
                    },
                    "unbuilt-target": {
                        "category": "Build",
                        "summary": "unbuilt target",
                        "target": "//tools/foo:bar",
                    },
                }
            ),
            encoding="utf-8",
        )

        build_dir = self.fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True, exist_ok=True)

        # --print returns script path without running.
        out_print = io.StringIO()
        rc_print = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("--print", "probe-isolated", "ignored-arg"),
            build_dir_override="out/default",
            stdout=out_print,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_print, 0)
        self.assertEqual(out_print.getvalue().strip(), str(probe_sh))

        # Execution sets host_symbolizer.sh vars and honors inject_prebuilt_paths.
        out_iso = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "0"}, clear=False
        ):
            rc_iso = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("probe-isolated", "a1", "a2"),
                build_dir_override="out/default",
                stdout=out_iso,
                stderr=io.StringIO(),
            )
        self.assertEqual(rc_iso, 0)
        self.assertIn("INJECT=0|", out_iso.getvalue())
        self.assertIn("/bin/llvm-symbolizer|", out_iso.getvalue())
        self.assertIn(
            f"LLVM=--debug-file-directory={build_dir}|", out_iso.getvalue()
        )
        self.assertIn("ARGS=a1 a2", out_iso.getvalue())

        out_inj = io.StringIO()
        rc_inj = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("probe-injected",),
            build_dir_override="out/default",
            stdout=out_inj,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_inj, 0)
        self.assertIn("INJECT=1|", out_inj.getvalue())

        # Unbuilt registered target in non-TTY non-agent mode fails with exit 2.
        err_nontty = io.StringIO()
        clean_env = {
            k: v
            for k, v in os.environ.items()
            if k not in fx_builtins.load_agent_env_vars(self.fuchsia_dir)
            and k
            not in (
                "FX_FORCE_BUILD_HOST_TOOL",
                "FX_NO_BUILD_HOST_TOOL",
                "FX_FORCE_BUILD",
                "FX_NO_BUILD",
            )
        }
        with mock.patch.dict(
            os.environ,
            clean_env
            | {
                "_FX_TEST_STDERR_IS_TTY": "0",
                "FUCHSIA_OUT_DIR": str(self.fuchsia_dir / "out"),
            },
            clear=True,
        ):
            rc_nontty = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("unbuilt-target",),
                build_dir_override="out/default",
                stdout=io.StringIO(),
                stderr=err_nontty,
            )
        self.assertEqual(rc_nontty, 2)
        self.assertIn(
            'Tool "unbuilt-target" is required by this command and has not been built.',
            err_nontty.getvalue(),
        )
        self.assertIn(
            "Please build it first: fx build --host @//tools/foo:bar",
            err_nontty.getvalue(),
        )

        # Multi-vendor collision returns exit 2.
        for vendor_name in ("acme", "beta"):
            vdir = (
                self.fuchsia_dir
                / "vendor"
                / vendor_name
                / "scripts"
                / "devshell"
            )
            vdir.mkdir(parents=True, exist_ok=True)
            (vdir / "fx_host_tools.json").write_text(
                json.dumps(
                    {
                        "shared-cmd": {
                            "category": "Build",
                            "summary": f"{vendor_name} shared",
                            "target": f"//vendor/{vendor_name}/tools:shared",
                        }
                    }
                ),
                encoding="utf-8",
            )
        err_coll = io.StringIO()
        rc_coll = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("shared-cmd",),
            stdout=io.StringIO(),
            stderr=err_coll,
        )
        self.assertEqual(rc_coll, 2)
        self.assertIn("multiple vendor repositories", err_coll.getvalue())

    def test_host_tool_gn_tool_paths_fallback(self) -> None:
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        host_os = platform_vars["HOST_OS"]
        host_cpu = platform_vars["HOST_CPU"]

        build_dir = self.fuchsia_dir / "out" / "default"
        host_tools_dir = build_dir / "host-tools"
        host_tools_dir.mkdir(parents=True, exist_ok=True)
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        (build_dir / "fx.config").write_text(
            "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
        )

        my_tool = host_tools_dir / "my-gn-tool"
        my_tool.write_text(
            '#!/bin/bash\necho "GN_TOOL_RAN|INJECT=${FX_INJECT_PREBUILT_PATHS}|ARGS=$*"\n',
            encoding="utf-8",
        )
        my_tool.chmod(0o755)

        prebuilt_tool = (
            self.fuchsia_dir / "prebuilt" / "third_party" / "fake" / "fakebin"
        )
        prebuilt_tool.parent.mkdir(parents=True, exist_ok=True)
        prebuilt_tool.write_text(
            '#!/bin/bash\necho "PREBUILT_RAN|$*"\n', encoding="utf-8"
        )
        prebuilt_tool.chmod(0o755)

        (build_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": host_cpu,
                        "label": f"//tools/my_gn_tool(//build/toolchain:host_{host_cpu})",
                        "name": "my-gn-tool",
                        "os": host_os,
                        "path": "host-tools/my-gn-tool",
                    },
                    {
                        "cpu": host_cpu,
                        "label": "//tools/fake_prebuilt",
                        "name": "fake-prebuilt",
                        "os": host_os,
                        "path": os.path.relpath(prebuilt_tool, build_dir),
                    },
                    {
                        "cpu": host_cpu,
                        "label": "//tools/missing_tool",
                        "name": "missing-gn-tool",
                        "os": host_os,
                        "path": "host-tools/missing-gn-tool",
                    },
                ]
            ),
            encoding="utf-8",
        )

        # --print returns build_dir/path without executing.
        out_print = io.StringIO()
        rc_print = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("--print", "my-gn-tool", "--ignored"),
            build_dir_override="out/default",
            stdout=out_print,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_print, 0)
        self.assertEqual(out_print.getvalue().strip(), str(my_tool))

        # Running existing GN tool sets FX_INJECT_PREBUILT_PATHS=1 and passes args.
        out_run = io.StringIO()
        rc_run = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("my-gn-tool", "--flag", "val"),
            build_dir_override="out/default",
            stdout=out_run,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_run, 0)
        self.assertEqual(
            out_run.getvalue().strip(), "GN_TOOL_RAN|INJECT=1|ARGS=--flag val"
        )

        # Prebuilt GN tool triggers ensure_prebuilts on realpath under prebuilt/.
        log_file = self.fuchsia_dir / "out" / ".on-demand-fetch-log"
        env_no_loaded = {
            k: v
            for k, v in os.environ.items()
            if not k.startswith("_FX_LOADED_DEP_")
        }
        out_pre = io.StringIO()
        with mock.patch.dict(
            os.environ,
            env_no_loaded | {"FX_ON_DEMAND_PREBUILTS_LOG_FETCHES": "1"},
            clear=True,
        ):
            rc_pre = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("fake-prebuilt", "ok"),
                build_dir_override="out/default",
                stdout=out_pre,
                stderr=io.StringIO(),
            )
        self.assertEqual(rc_pre, 0)
        self.assertEqual(out_pre.getvalue().strip(), "PREBUILT_RAN|ok")
        self.assertIn(
            str(prebuilt_tool.relative_to(self.fuchsia_dir)),
            log_file.read_text(encoding="utf-8"),
        )

        # Missing GN tool with --no-build exits 2 and prints fx build <label>.
        err_missing = io.StringIO()
        rc_missing = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("--no-build", "missing-gn-tool"),
            build_dir_override="out/default",
            stdout=io.StringIO(),
            stderr=err_missing,
        )
        self.assertEqual(rc_missing, 2)
        self.assertIn(
            "Please build it first: fx build //tools/missing_tool",
            err_missing.getvalue(),
        )

        # Missing GN tool builds via tools/devshell/build when stderr is a TTY.
        mock_build = self.fuchsia_dir / "tools" / "devshell" / "build"
        missing_bin = host_tools_dir / "missing-gn-tool"
        mock_build.write_text(
            "#!/bin/bash\n"
            'echo "BUILD_STDOUT_MUST_GO_TO_STDERR:$*"\n'
            f"cat > \"{missing_bin}\" <<'TOOL'\n"
            "#!/bin/bash\n"
            'echo "BUILT_AND_RAN:$*"\n'
            "TOOL\n"
            f'chmod +x "{missing_bin}"\n',
            encoding="utf-8",
        )
        mock_build.chmod(0o755)
        out_built = io.StringIO()
        err_built = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "1"}, clear=False
        ):
            rc_built = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("missing-gn-tool", "hello"),
                build_dir_override="out/default",
                stdout=out_built,
                stderr=err_built,
            )
        self.assertEqual(rc_built, 0, msg=err_built.getvalue())
        self.assertEqual(out_built.getvalue().strip(), "BUILT_AND_RAN:hello")
        self.assertIn(
            "BUILD_STDOUT_MUST_GO_TO_STDERR://tools/missing_tool",
            err_built.getvalue(),
        )

        # Unknown GN tool exits 1 with matching list-build-artifacts message.
        err_unk = io.StringIO()
        rc_unk = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("does-not-exist",),
            build_dir_override="out/default",
            stdout=io.StringIO(),
            stderr=err_unk,
        )
        self.assertEqual(rc_unk, 1)
        self.assertIn("found no artifacts", err_unk.getvalue())

    def test_host_tool_nonexistent_explicit_build_dir_does_not_fallback(
        self,
    ) -> None:
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        host_os = platform_vars["HOST_OS"]
        host_cpu = platform_vars["HOST_CPU"]

        # Valid .fx-build-dir that must NOT be used when explicit --dir or
        # FUCHSIA_BUILD_DIR points to a nonexistent directory.
        fallback_dir = self.fuchsia_dir / "out" / "from_file"
        (fallback_dir / "host-tools").mkdir(parents=True, exist_ok=True)
        (fallback_dir / "args.gn").write_text("", encoding="utf-8")
        (fallback_dir / "fx.config").write_text(
            "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
        )
        gn_tool = fallback_dir / "host-tools" / "only-in-fallback"
        gn_tool.write_text("#!/bin/bash\necho FALLBACK\n", encoding="utf-8")
        gn_tool.chmod(0o755)
        (fallback_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": host_cpu,
                        "label": "//tools/fallback_tool",
                        "name": "only-in-fallback",
                        "os": host_os,
                        "path": "host-tools/only-in-fallback",
                    }
                ]
            ),
            encoding="utf-8",
        )
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/from_file\n", encoding="utf-8"
        )

        # Register a target-mode host tool whose staged binary prints env vars.
        staged_probe = self.fuchsia_dir / "tools" / "staged_probe.sh"
        staged_probe.parent.mkdir(parents=True, exist_ok=True)
        staged_probe.write_text(
            "#!/bin/bash\n"
            'echo "BDIR=${FUCHSIA_BUILD_DIR}|LLVM=${LLVM_SYMBOLIZER_OPTS}"\n',
            encoding="utf-8",
        )
        staged_probe.chmod(0o755)
        (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        ).write_text(
            json.dumps(
                {
                    "reg-target": {
                        "category": "Build",
                        "summary": "registered target",
                        "target": "//tools/foo:bar",
                    }
                }
            ),
            encoding="utf-8",
        )

        nonexistent_dir = self.fuchsia_dir / "out" / "missing_explicit"
        seen_contexts: list[builder.BuildContext] = []

        def _fake_ensure(
            context: builder.BuildContext,
            cmd_name: str,
            *,
            entry: object | None = None,
            target: str = "",
            script_rel: str = "",
            vendor: str | None = None,
            no_build: bool | None = None,
            force_build: bool | None = None,
        ) -> pathlib.Path:
            del cmd_name, entry, target, script_rel
            del vendor, no_build, force_build
            seen_contexts.append(context)
            return staged_probe

        # 1a. Registered target with explicit nonexistent --dir.
        with mock.patch.object(
            builder,
            "ensure_registered_host_tool",
            autospec=True,
            spec_set=True,
            side_effect=_fake_ensure,
        ):
            out_dir_flag = io.StringIO()
            rc_dir_flag = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("reg-target",),
                build_dir_override="out/missing_explicit",
                stdout=out_dir_flag,
                stderr=io.StringIO(),
            )
        self.assertEqual(rc_dir_flag, 0)
        self.assertEqual(len(seen_contexts), 1)
        self.assertEqual(seen_contexts[0].build_dir, nonexistent_dir.resolve())
        self.assertEqual(
            seen_contexts[0].resolve_build_dir(), nonexistent_dir.resolve()
        )
        self.assertEqual(
            out_dir_flag.getvalue().strip(),
            f"BDIR={nonexistent_dir}|LLVM=--debug-file-directory={nonexistent_dir}",
        )

        # 1b. Registered target with explicit nonexistent FUCHSIA_BUILD_DIR.
        seen_contexts.clear()
        with mock.patch.dict(
            os.environ,
            {"FUCHSIA_BUILD_DIR": str(nonexistent_dir)},
            clear=False,
        ):
            with mock.patch.object(
                builder,
                "ensure_registered_host_tool",
                autospec=True,
                spec_set=True,
                side_effect=_fake_ensure,
            ):
                out_env = io.StringIO()
                rc_env = fx_builtins.run_host_tool(
                    self.fuchsia_dir,
                    ("reg-target",),
                    stdout=out_env,
                    stderr=io.StringIO(),
                )
        self.assertEqual(rc_env, 0)
        self.assertEqual(len(seen_contexts), 1)
        self.assertEqual(seen_contexts[0].build_dir, nonexistent_dir.resolve())
        self.assertEqual(
            seen_contexts[0].resolve_build_dir(), nonexistent_dir.resolve()
        )
        self.assertEqual(
            out_env.getvalue().strip(),
            f"BDIR={nonexistent_dir}|LLVM=--debug-file-directory={nonexistent_dir}",
        )

        # 2. GN fallback with nonexistent --dir or FUCHSIA_BUILD_DIR fails
        # instead of falling back to .fx-build-dir.
        err_gn_flag = io.StringIO()
        rc_gn_flag = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("only-in-fallback",),
            build_dir_override="out/missing_explicit",
            stdout=io.StringIO(),
            stderr=err_gn_flag,
        )
        self.assertEqual(rc_gn_flag, 1)
        self.assertIn(
            f"Build directory missing or removed. ({nonexistent_dir})",
            err_gn_flag.getvalue(),
        )

        with mock.patch.dict(
            os.environ,
            {"FUCHSIA_BUILD_DIR": str(nonexistent_dir)},
            clear=False,
        ):
            err_gn_env = io.StringIO()
            rc_gn_env = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("only-in-fallback",),
                stdout=io.StringIO(),
                stderr=err_gn_env,
            )
        self.assertEqual(rc_gn_env, 1)
        self.assertIn(
            f"Build directory missing or removed. ({nonexistent_dir})",
            err_gn_env.getvalue(),
        )

    def test_host_tool_gn_build_resolves_legacy_prebuilts_and_executable(
        self,
    ) -> None:
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        host_os = platform_vars["HOST_OS"]
        host_cpu = platform_vars["HOST_CPU"]

        build_dir = self.fuchsia_dir / "out" / "default"
        host_tools_dir = build_dir / "host-tools"
        host_tools_dir.mkdir(parents=True, exist_ok=True)
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        (build_dir / "fx.config").write_text(
            "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
        )
        missing_bin = host_tools_dir / "missing-gn-tool"
        (build_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": host_cpu,
                        "label": "//tools/missing_tool",
                        "name": "missing-gn-tool",
                        "os": host_os,
                        "path": "host-tools/missing-gn-tool",
                    }
                ]
            ),
            encoding="utf-8",
        )

        # Case A: legacy tools/devshell/build with #### PREBUILTS= header.
        gn_prebuilt_rel = str(
            pathlib.PurePosixPath("prebuilt", "tools", "gn", "gn")
        )
        mock_build = self.fuchsia_dir / "tools" / "devshell" / "build"
        mock_build.write_text(
            "#!/bin/bash\n"
            f"#### PREBUILTS=//{gn_prebuilt_rel}\n"
            'echo "DEP=${_FX_LOADED_DEP_prebuilt_tools_gn_gn:-unset}|ARGS=$*"\n'
            f"cat > \"{missing_bin}\" <<'TOOL'\n"
            "#!/bin/bash\n"
            'echo "BUILT_A:$*"\n'
            "TOOL\n"
            f'chmod +x "{missing_bin}"\n',
            encoding="utf-8",
        )
        mock_build.chmod(0o755)

        log_file = self.fuchsia_dir / "out" / ".on-demand-fetch-log"
        out_a = io.StringIO()
        err_a = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {
                "_FX_TEST_STDERR_IS_TTY": "1",
                "FX_ON_DEMAND_PREBUILTS_LOG_FETCHES": "1",
            },
            clear=False,
        ):
            rc_a = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("missing-gn-tool", "arg-a"),
                build_dir_override="out/default",
                stdout=out_a,
                stderr=err_a,
            )
        self.assertEqual(rc_a, 0, msg=err_a.getvalue())
        self.assertEqual(out_a.getvalue().strip(), "BUILT_A:arg-a")
        self.assertIn("DEP=1|ARGS=//tools/missing_tool", err_a.getvalue())
        self.assertIn(
            f"jiri fetch-package {gn_prebuilt_rel}",
            log_file.read_text(encoding="utf-8"),
        )

        # Case B: legacy tools/devshell/build.fx with #### EXECUTABLE= and #### PREBUILTS=.
        mock_build.unlink()
        missing_bin.unlink()
        ninja_prebuilt_rel = str(
            pathlib.PurePosixPath("prebuilt", "tools", "ninja", "ninja")
        )
        custom_runner = self.fuchsia_dir / "tools" / "custom_build_runner.sh"
        custom_runner.parent.mkdir(parents=True, exist_ok=True)
        custom_runner.write_text(
            "#!/bin/bash\n"
            'echo "RUNNER_DEP=${_FX_LOADED_DEP_prebuilt_tools_ninja_ninja:-unset}|ARGS=$*"\n'
            f"cat > \"{missing_bin}\" <<'TOOL'\n"
            "#!/bin/bash\n"
            'echo "BUILT_B:$*"\n'
            "TOOL\n"
            f'chmod +x "{missing_bin}"\n',
            encoding="utf-8",
        )
        custom_runner.chmod(0o755)
        (self.fuchsia_dir / "tools" / "devshell" / "build.fx").write_text(
            f"#### PREBUILTS=//{ninja_prebuilt_rel}\n"
            "#### EXECUTABLE=${FUCHSIA_DIR}/tools/custom_build_runner.sh --extra\n",
            encoding="utf-8",
        )

        out_b = io.StringIO()
        err_b = io.StringIO()
        with mock.patch.dict(
            os.environ,
            {
                "_FX_TEST_STDERR_IS_TTY": "1",
                "FX_ON_DEMAND_PREBUILTS_LOG_FETCHES": "1",
            },
            clear=False,
        ):
            rc_b = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("missing-gn-tool", "arg-b"),
                build_dir_override="out/default",
                stdout=out_b,
                stderr=err_b,
            )
        self.assertEqual(rc_b, 0, msg=err_b.getvalue())
        self.assertEqual(out_b.getvalue().strip(), "BUILT_B:arg-b")
        self.assertIn(
            "RUNNER_DEP=1|ARGS=--extra //tools/missing_tool", err_b.getvalue()
        )
        self.assertIn(
            f"jiri fetch-package {ninja_prebuilt_rel}",
            log_file.read_text(encoding="utf-8"),
        )

    def test_lookup_gn_tool_path_and_choose_tui_exceptions(self) -> None:
        build_dir = self.fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True, exist_ok=True)
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        (build_dir / "fx.config").write_text(
            "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
        )

        # Missing tool_paths.json raises _GnToolLookupError.
        with self.assertRaises(fx_builtins.host_tool._GnToolLookupError):
            fx_builtins.host_tool._lookup_gn_tool_path(
                build_dir, "any-tool", "linux", "x64", stderr=io.StringIO()
            )

        # Invalid JSON raises _GnToolLookupError and run_host_tool catches it.
        (build_dir / "tool_paths.json").write_text(
            "{not-json", encoding="utf-8"
        )
        with self.assertRaises(fx_builtins.host_tool._GnToolLookupError):
            fx_builtins.host_tool._lookup_gn_tool_path(
                build_dir, "any-tool", "linux", "x64", stderr=io.StringIO()
            )
        err_bad_json = io.StringIO()
        rc_bad_json = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("any-tool",),
            build_dir_override="out/default",
            stdout=io.StringIO(),
            stderr=err_bad_json,
        )
        self.assertEqual(rc_bad_json, 1)
        self.assertIn("Failed to read", err_bad_json.getvalue())

        # Non-list JSON raises _GnToolLookupError.
        (build_dir / "tool_paths.json").write_text("{}", encoding="utf-8")
        with self.assertRaises(fx_builtins.host_tool._GnToolLookupError):
            fx_builtins.host_tool._lookup_gn_tool_path(
                build_dir, "any-tool", "linux", "x64", stderr=io.StringIO()
            )

        # Missing or duplicate tool matches return None cleanly without raising.
        (build_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": "x64",
                        "label": "//a",
                        "name": "dup-tool",
                        "os": "linux",
                        "path": "host-tools/a",
                    },
                    {
                        "cpu": "x64",
                        "label": "//b",
                        "name": "dup-tool",
                        "os": "linux",
                        "path": "host-tools/b",
                    },
                ]
            ),
            encoding="utf-8",
        )
        err_none = io.StringIO()
        self.assertIsNone(
            fx_builtins.host_tool._lookup_gn_tool_path(
                build_dir, "absent", "linux", "x64", stderr=err_none
            )
        )
        self.assertIn("found no artifacts", err_none.getvalue())
        err_dup = io.StringIO()
        self.assertIsNone(
            fx_builtins.host_tool._lookup_gn_tool_path(
                build_dir, "dup-tool", "linux", "x64", stderr=err_dup
            )
        )
        self.assertIn("found multiple", err_dup.getvalue())

        # run_use catches _TuiChooserError and returns 1 with an error message.
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )
        ffx_bin = build_dir / "host-tools" / "ffx"
        ffx_bin.parent.mkdir(parents=True, exist_ok=True)
        ffx_bin.write_text(
            "#!/bin/bash\n"
            'if [[ "$3" == "ffx.ui.mode" ]]; then echo \'"tui"\'; exit 0; fi\n'
            "exit 2\n",
            encoding="utf-8",
        )
        ffx_bin.chmod(0o755)
        err_tui_fail = io.StringIO()
        with mock.patch.object(
            fx_builtins.use,
            "_choose_tui",
            autospec=True,
            spec_set=True,
            side_effect=fx_builtins.use._TuiChooserError("boom"),
        ):
            rc_tui_fail = fx_builtins.run_use(
                self.fuchsia_dir,
                (),
                stdout=io.StringIO(),
                stderr=err_tui_fail,
            )
        self.assertEqual(rc_tui_fail, 1)
        self.assertIn("ERROR: boom", err_tui_fail.getvalue())

    @mock.patch.object(
        fx_builtins.use, "subprocess", autospec=True, spec_set=True
    )
    def test_choose_tui_cancel_and_exec_error(
        self, mock_subprocess: mock.MagicMock
    ) -> None:
        mock_subprocess.run.return_value = subprocess.CompletedProcess(
            args=(), returncode=130, stdout="", stderr=""
        )
        self.assertIsNone(
            fx_builtins.use._choose_tui(
                self.fuchsia_dir, ("out/default",), header="Pick:"
            )
        )
        mock_subprocess.run.side_effect = OSError("exec failed")
        with self.assertRaises(fx_builtins.use._TuiChooserError):
            fx_builtins.use._choose_tui(
                self.fuchsia_dir, ("out/default",), header="Pick:"
            )

    @mock.patch.object(
        builder,
        "ensure_registered_host_tool",
        autospec=True,
        spec_set=True,
    )
    def test_host_tool_reports_unreported_build_errors(
        self, mock_ensure_tool: mock.MagicMock
    ) -> None:
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        host_os = platform_vars["HOST_OS"]
        host_cpu = platform_vars["HOST_CPU"]

        reg_path = (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        )
        reg_path.write_text(
            json.dumps(
                {
                    "build": {
                        "category": "Build",
                        "summary": "registered build command",
                        "target": "//tools/build:build",
                    },
                    "my-target-cmd": {
                        "category": "Build",
                        "summary": "target tool",
                        "target": "//tools/foo:bar",
                    },
                }
            ),
            encoding="utf-8",
        )

        # 1. Registered target path reports unreported HostToolBuildError once.
        mock_ensure_tool.side_effect = builder.HostToolBuildError(
            "Built host tool artifact not found in BEP output for @//tools/foo:bar"
        )
        stderr_reg_unreported = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "1"}, clear=False
        ):
            rc_reg_unreported = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("my-target-cmd",),
                stdout=io.StringIO(),
                stderr=stderr_reg_unreported,
            )
        self.assertEqual(rc_reg_unreported, 1)
        self.assertEqual(
            stderr_reg_unreported.getvalue().strip(),
            "ERROR: Built host tool artifact not found in BEP output for @//tools/foo:bar",
        )

        mock_ensure_tool.side_effect = builder.HostToolBuildError(
            "ERROR: already printed", reported=True
        )
        stderr_reg_reported = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "1"}, clear=False
        ):
            rc_reg_reported = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("my-target-cmd",),
                stdout=io.StringIO(),
                stderr=stderr_reg_reported,
            )
        self.assertEqual(rc_reg_reported, 1)
        self.assertEqual(stderr_reg_reported.getvalue(), "")

        mock_ensure_tool.side_effect = builder.HostToolBuildError(
            "Broken symlink in staged tool"
        )
        stderr_nobuild_unreported = io.StringIO()
        rc_nobuild_unreported = fx_builtins.run_host_tool(
            self.fuchsia_dir,
            ("--no-build", "my-target-cmd"),
            stdout=io.StringIO(),
            stderr=stderr_nobuild_unreported,
        )
        self.assertEqual(rc_nobuild_unreported, 2)
        self.assertEqual(
            stderr_nobuild_unreported.getvalue().strip(),
            "ERROR: Broken symlink in staged tool",
        )

        # 2. GN fallback build path reports unreported HostToolBuildError once.
        build_dir = self.fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True, exist_ok=True)
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        (build_dir / "fx.config").write_text(
            "FUCHSIA_ARCH='x64'\n", encoding="utf-8"
        )
        (build_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": host_cpu,
                        "label": "//tools/missing_tool",
                        "name": "missing-gn-tool",
                        "os": host_os,
                        "path": "host-tools/missing-gn-tool",
                    }
                ]
            ),
            encoding="utf-8",
        )
        mock_ensure_tool.side_effect = builder.HostToolBuildError(
            "GN build tool failed to stage"
        )
        stderr_gn_unreported = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "1"}, clear=False
        ):
            rc_gn_unreported = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("missing-gn-tool",),
                build_dir_override="out/default",
                stdout=io.StringIO(),
                stderr=stderr_gn_unreported,
            )
        self.assertEqual(rc_gn_unreported, 1)
        self.assertSequenceEqual(
            stderr_gn_unreported.getvalue().splitlines(),
            (
                "Building required tool 'missing-gn-tool' from \"//tools/missing_tool\"...",
                "ERROR: GN build tool failed to stage",
            ),
        )

        mock_ensure_tool.side_effect = builder.HostToolBuildError(
            "ERROR: already printed", reported=True
        )
        stderr_gn_reported = io.StringIO()
        with mock.patch.dict(
            os.environ, {"_FX_TEST_STDERR_IS_TTY": "1"}, clear=False
        ):
            rc_gn_reported = fx_builtins.run_host_tool(
                self.fuchsia_dir,
                ("missing-gn-tool",),
                build_dir_override="out/default",
                stdout=io.StringIO(),
                stderr=stderr_gn_reported,
            )
        self.assertEqual(rc_gn_reported, 1)
        self.assertSequenceEqual(
            stderr_gn_reported.getvalue().splitlines(),
            (
                "Building required tool 'missing-gn-tool' from \"//tools/missing_tool\"...",
            ),
        )

    def test_metadata_format_redacted_fx_help(self) -> None:
        redacted = metadata.format_redacted_fx_help(self.fuchsia_dir)
        self.assertTrue(
            redacted.startswith(
                "Run Fuchsia development commands. Must be run from a directory\n"
                "that is contained in a Platform Source Tree.\n\n"
                "fx help flags: fx help [OPTION]\n"
            )
        )
        self.assertIn("\nGlobal fx options: fx [OPTION]  ...\n", redacted)
        self.assertNotIn("host shell extensions:", redacted)

    def test_vendor_help_listing_and_direct_execution(self) -> None:
        # 1. -h / --help exits 0 with vendor usage.
        for flag in ("-h", "--help"):
            out_help = io.StringIO()
            err_help = io.StringIO()
            rc_help = fx_builtins.run_vendor(
                self.fuchsia_dir,
                (flag,),
                stdout=out_help,
                stderr=err_help,
            )
            self.assertEqual(rc_help, 0)
            self.assertIn(
                "usage: fx vendor <vendor-dir> [command]", out_help.getvalue()
            )
            self.assertIn(
                "For global options, try `fx help`.", out_help.getvalue()
            )
            self.assertEqual(err_help.getvalue(), "")

        # 2. Categorized listing deduplicates vendor fx_host_tools.json and
        #    backing scripts, and hides deprecated commands.
        v_dir = self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        v_dir.mkdir(parents=True, exist_ok=True)
        legacy_dup = v_dir / "flash-board"
        legacy_dup.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Build\n"
            "### legacy flash-board\n"
            'echo "LEGACY_FLASH|$*"\n',
            encoding="utf-8",
        )
        legacy_dup.chmod(0o755)
        reg_backing = v_dir / "reg_flash.sh"
        reg_backing.write_text(
            "#!/bin/bash\n"
            'echo "REG_FLASH|INJECT=${FX_INJECT_PREBUILT_PATHS}|ARGS=$*"\n',
            encoding="utf-8",
        )
        reg_backing.chmod(0o755)
        legacy_only = v_dir / "legacy-only"
        legacy_only.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### legacy only tool\n"
            'echo "LEGACY_ONLY|INJECT=${FX_INJECT_PREBUILT_PATHS}|ARGS=$*"\n',
            encoding="utf-8",
        )
        legacy_only.chmod(0o755)
        deprecated_cmd = v_dir / "old-tool"
        deprecated_cmd.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "#### DEPRECATED\n"
            "### deprecated tool\n",
            encoding="utf-8",
        )
        deprecated_cmd.chmod(0o755)
        (v_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "flash-board": {
                        "category": "Build",
                        "script": "//vendor/acme/scripts/devshell/reg_flash.sh",
                        "summary": "registered flash-board",
                    }
                }
            ),
            encoding="utf-8",
        )

        for list_args in ((), ("acme",)):
            out_list = io.StringIO()
            err_list = io.StringIO()
            rc_list = fx_builtins.run_vendor(
                self.fuchsia_dir,
                list_args,
                stdout=out_list,
                stderr=err_list,
            )
            self.assertEqual(rc_list, 1)
            self.assertIn("commands: ", err_list.getvalue())
            listing = out_list.getvalue()
            self.assertIn("vendor acme flash-board", listing)
            self.assertIn("registered flash-board", listing)
            self.assertEqual(listing.count("vendor acme flash-board"), 1)
            self.assertNotIn("reg_flash.sh", listing)
            self.assertIn("vendor acme legacy-only", listing)
            self.assertNotIn("old-tool", listing)

        # 3. Empty vendor name exits 1 with matching error.
        err_empty = io.StringIO()
        rc_empty = fx_builtins.run_vendor(
            self.fuchsia_dir,
            ("", "flash-board"),
            stdout=io.StringIO(),
            stderr=err_empty,
        )
        self.assertEqual(rc_empty, 1)
        self.assertIn(
            "Empty vendor directory passed to 'fx vendor'",
            err_empty.getvalue(),
        )

        # 4. Direct <v> <cmd> execution covers registered script, legacy script,
        #    .fx metadata command, and unknown command error.
        out_reg = io.StringIO()
        rc_reg = fx_builtins.run_vendor(
            self.fuchsia_dir,
            ("acme", "flash-board", "--fast"),
            stdout=out_reg,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_reg, 0)
        self.assertEqual(
            out_reg.getvalue().strip(), "REG_FLASH|INJECT=0|ARGS=--fast"
        )

        with mock.patch.object(
            builder,
            "ensure_registered_host_tool",
            autospec=True,
            spec_set=True,
        ) as mock_ensure_vendor_tool:
            mock_ensure_vendor_tool.side_effect = builder.HostToolBuildError(
                "vendor tool build failed"
            )
            err_unreported = io.StringIO()
            rc_unreported = fx_builtins.run_vendor(
                self.fuchsia_dir,
                ("acme", "flash-board"),
                stdout=io.StringIO(),
                stderr=err_unreported,
            )
            self.assertEqual(rc_unreported, 1)
            self.assertEqual(
                err_unreported.getvalue().strip(),
                "ERROR: vendor tool build failed",
            )

            mock_ensure_vendor_tool.side_effect = builder.HostToolBuildError(
                "ERROR: already printed", reported=True
            )
            err_reported = io.StringIO()
            rc_reported = fx_builtins.run_vendor(
                self.fuchsia_dir,
                ("acme", "flash-board"),
                stdout=io.StringIO(),
                stderr=err_reported,
            )
            self.assertEqual(rc_reported, 1)
            self.assertEqual(err_reported.getvalue(), "")

        out_leg = io.StringIO()
        rc_leg = fx_builtins.run_vendor(
            self.fuchsia_dir,
            ("acme", "legacy-only", "arg1"),
            stdout=out_leg,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_leg, 0)
        self.assertEqual(
            out_leg.getvalue().strip(), "LEGACY_ONLY|INJECT=1|ARGS=arg1"
        )

        fx_target = self.fuchsia_dir / "bin_tool.sh"
        fx_target.write_text(
            '#!/bin/bash\necho "FX_EXEC|$*"\n', encoding="utf-8"
        )
        fx_target.chmod(0o755)
        (v_dir / "meta-cmd.fx").write_text(
            "#### CATEGORY=Other\n"
            f"#### EXECUTABLE={fx_target}\n"
            "### metadata vendor cmd\n",
            encoding="utf-8",
        )
        out_fx = io.StringIO()
        rc_fx = fx_builtins.run_vendor(
            self.fuchsia_dir,
            ("acme", "meta-cmd", "hello"),
            stdout=out_fx,
            stderr=io.StringIO(),
        )
        self.assertEqual(rc_fx, 0)
        self.assertEqual(out_fx.getvalue().strip(), "FX_EXEC|hello")

        err_missing = io.StringIO()
        rc_missing = fx_builtins.run_vendor(
            self.fuchsia_dir,
            ("acme", "does-not-exist"),
            stdout=io.StringIO(),
            stderr=err_missing,
        )
        self.assertEqual(rc_missing, 1)
        self.assertIn(
            "command does-not-exist not found on vendor acme!",
            err_missing.getvalue(),
        )

    def test_vendor_shared_dispatch_parity_flush_and_fail_closed_registry(
        self,
    ) -> None:
        v_dir = self.fuchsia_dir / "vendor" / "acme" / "scripts" / "devshell"
        v_dir.mkdir(parents=True, exist_ok=True)
        legacy_only = v_dir / "legacy-only"
        legacy_only.write_text(
            "#!/bin/bash\n"
            "#### CATEGORY=Other\n"
            "### legacy only tool\n"
            'echo "LEGACY_ONLY_OK"\n',
            encoding="utf-8",
        )
        legacy_only.chmod(0o755)
        (v_dir / "fx_host_tools.json").write_text(
            json.dumps(
                {
                    "target-tool": {
                        "category": "Build",
                        "summary": "registered target tool",
                        "target": "//vendor/acme:target_tool",
                    }
                }
            ),
            encoding="utf-8",
        )

        # 1. Listing flushes stdout before printing 'commands: ' to stderr, and
        #    flushes stderr before writing categorized vendor commands, so
        #    combined 2>&1 redirection stays in order.
        events: list[tuple[str, str]] = []

        class _OrderRecordingStream(io.StringIO):
            def __init__(self, tag: str) -> None:
                super().__init__()
                self._tag = tag

            def write(self, s: str) -> int:
                events.append((self._tag, s))
                return super().write(s)

            def flush(self) -> None:
                events.append((f"flush_{self._tag}", ""))
                super().flush()

        out_order = _OrderRecordingStream("out")
        err_order = _OrderRecordingStream("err")
        rc_order = fx_builtins.run_vendor(
            self.fuchsia_dir, (), stdout=out_order, stderr=err_order
        )
        self.assertEqual(rc_order, 1)
        idx_flush_out = next(
            i for i, (tag, _) in enumerate(events) if tag == "flush_out"
        )
        idx_commands_err = next(
            i
            for i, (tag, txt) in enumerate(events)
            if tag == "err" and "commands:" in txt
        )
        idx_flush_err = next(
            i
            for i, (tag, _) in enumerate(events)
            if i > idx_commands_err and tag == "flush_err"
        )
        idx_listing_out = next(
            i
            for i, (tag, txt) in enumerate(events)
            if tag == "out" and "vendor acme target-tool" in txt
        )
        self.assertLess(idx_flush_out, idx_commands_err)
        self.assertLess(idx_commands_err, idx_flush_err)
        self.assertLess(idx_flush_err, idx_listing_out)

        # 2. Legacy fallback logs // -prefixed relative paths via public builder helper.
        out_leg = io.StringIO()
        err_leg = io.StringIO()
        with mock.patch.dict(
            os.environ, {"FX_OUTPUT_REGISTRY_ACTIONS": "1"}, clear=False
        ):
            rc_leg = fx_builtins.run_vendor(
                self.fuchsia_dir,
                ("acme", "legacy-only"),
                stdout=out_leg,
                stderr=err_leg,
            )
        self.assertEqual(rc_leg, 0)
        self.assertIn(
            "[fx-registry] lookup 'vendor acme legacy-only': not in vendor 'acme' registry; "
            "falling back to legacy vendor path //vendor/acme/scripts/devshell/legacy-only",
            err_leg.getvalue(),
        )

        # 3. Direct REGISTERED_TARGET execution respects resolved_bdir.is_dir(),
        #    exports FUCHSIA_BUILD_DIR and FUCHSIA_NODENAME (from .device), and
        #    forwards no_build / force_build to builder.ensure_registered_host_tool.
        staged_bin = self.fuchsia_dir / "staged_vendor_target.sh"
        staged_bin.write_text(
            "#!/bin/bash\n"
            'printf "BDIR=%s\\nNODE=%s\\nFROM_FILE=%s\\nARGS=%s\\n" '
            '"${FUCHSIA_BUILD_DIR-<unset>}" '
            '"${FUCHSIA_NODENAME-<unset>}" '
            '"${FUCHSIA_NODENAME_IS_FROM_FILE-<unset>}" '
            '"$*"\n',
            encoding="utf-8",
        )
        staged_bin.chmod(0o755)

        real_bdir = self.fuchsia_dir / "out" / "my_bdir"
        real_bdir.mkdir(parents=True, exist_ok=True)
        pathlib.Path(f"{real_bdir}.device").write_text(
            "acme-device-1\n", encoding="utf-8"
        )

        with mock.patch.object(
            builder,
            "ensure_registered_host_tool",
            autospec=True,
            spec_set=True,
            return_value=staged_bin,
        ) as mock_ensure:
            out_valid = io.StringIO()
            err_valid = io.StringIO()
            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("FUCHSIA_BUILD_DIR", None)
                os.environ.pop("FUCHSIA_NODENAME", None)
                os.environ.pop("FUCHSIA_NODENAME_SET_BY_FX_FLAG", None)
                os.environ.pop("FUCHSIA_NODENAME_IS_FROM_FILE", None)
                rc_valid = fx_builtins.run_vendor(
                    self.fuchsia_dir,
                    ("acme", "target-tool", "--arg1"),
                    build_dir_override="out/my_bdir",
                    no_build=True,
                    force_build=False,
                    stdout=out_valid,
                    stderr=err_valid,
                )
            self.assertEqual(rc_valid, 0, msg=err_valid.getvalue())
            self.assertEqual(mock_ensure.call_args.args[0].build_dir, real_bdir)
            self.assertIs(mock_ensure.call_args.kwargs["no_build"], True)
            self.assertIs(mock_ensure.call_args.kwargs["force_build"], False)
            self.assertSequenceEqual(
                out_valid.getvalue().splitlines(),
                [
                    f"BDIR={real_bdir}",
                    "NODE=acme-device-1",
                    "FROM_FILE=true",
                    "ARGS=--arg1",
                ],
            )

            # Nonexistent build_dir must be filtered out via is_dir().
            mock_ensure.reset_mock()
            out_missing_bdir = io.StringIO()
            with mock.patch.dict(os.environ, {}, clear=False):
                os.environ.pop("FUCHSIA_BUILD_DIR", None)
                os.environ.pop("FUCHSIA_NODENAME", None)
                rc_missing_bdir = fx_builtins.run_vendor(
                    self.fuchsia_dir,
                    ("acme", "target-tool"),
                    build_dir_override="out/does_not_exist",
                    stdout=out_missing_bdir,
                    stderr=io.StringIO(),
                )
            self.assertEqual(rc_missing_bdir, 0)
            self.assertIsNone(mock_ensure.call_args.args[0].build_dir)
            self.assertIn(
                "BDIR=<unset>", out_missing_bdir.getvalue().splitlines()
            )

        # 4. Malformed vendor fx_host_tools.json fails closed (exit 2 + stderr).
        broken_dir = (
            self.fuchsia_dir / "vendor" / "broken" / "scripts" / "devshell"
        )
        broken_dir.mkdir(parents=True, exist_ok=True)
        (broken_dir / "fx_host_tools.json").write_text(
            "{malformed-json", encoding="utf-8"
        )
        err_broken = io.StringIO()
        rc_broken = fx_builtins.run_vendor(
            self.fuchsia_dir, (), stdout=io.StringIO(), stderr=err_broken
        )
        self.assertEqual(rc_broken, 2)
        self.assertIn("ERROR:", err_broken.getvalue())
        self.assertIn("fx_host_tools.json", err_broken.getvalue())

    def test_metrics_builtin_lifecycle_and_errors(self) -> None:
        xdg_dir = self.fuchsia_dir / "xdg"
        xdg_dir.mkdir(parents=True, exist_ok=True)
        cfg_file = self.fuchsia_dir / ".fx" / "config" / "metrics"
        debug_log = self.fuchsia_dir / "metrics_debug.log"

        # 1. Googler hostname check blocks before arg parsing (including -h).
        for suffix in metrics._INTERNAL_HOST_SUFFIXES:
            host = f"workstation{suffix}"
            err_goog = io.StringIO()
            with mock.patch.dict(
                os.environ,
                {"HOSTNAME": host, "XDG_DATA_HOME": str(xdg_dir)},
                clear=True,
            ):
                rc_goog = fx_builtins.run_metrics(
                    self.fuchsia_dir,
                    ("-h",),
                    stdout=io.StringIO(),
                    stderr=err_goog,
                )
            self.assertEqual(rc_goog, 1)
            self.assertIn("identified as a Googler", err_goog.getvalue())
            self.assertIn(suffix.lstrip("."), err_goog.getvalue())

        base_env = {
            "HOSTNAME": "developer.local",
            "XDG_DATA_HOME": str(xdg_dir),
            "METRICS_CONFIG": str(cfg_file),
        }

        with mock.patch.dict(os.environ, base_env, clear=True):
            # 2. -h / --help prints only help text and exits 0.
            for flag in ("-h", "--help"):
                out_h = io.StringIO()
                err_h = io.StringIO()
                rc_h = fx_builtins.run_metrics(
                    self.fuchsia_dir, (flag,), stdout=out_h, stderr=err_h
                )
                self.assertEqual(rc_h, 0)
                self.assertIn(
                    "fx metrics [--log=LOG_FILE] enable", out_h.getvalue()
                )
                self.assertNotIn("For global options", out_h.getvalue())
                self.assertEqual(err_h.getvalue(), "")

            # 3. Bare `fx metrics` prints collected info + help and exits 1.
            out_bare = io.StringIO()
            rc_bare = fx_builtins.run_metrics(
                self.fuchsia_dir, (), stdout=out_bare, stderr=io.StringIO()
            )
            self.assertEqual(rc_bare, 1)
            self.assertIn(
                "3. Custom events for the subcommand(s): [test worktree]",
                out_bare.getvalue(),
            )
            self.assertIn(str(cfg_file), out_bare.getvalue())
            self.assertIn(
                "For global options, try `fx help`.", out_bare.getvalue()
            )

            # 4. Initial `status` shows disabled in ANSI red.
            out_st0 = io.StringIO()
            rc_st0 = fx_builtins.run_metrics(
                self.fuchsia_dir,
                ("status",),
                stdout=out_st0,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_st0, 0)
            self.assertIn("\033[1;91mdisabled\033[0m", out_st0.getvalue())
            self.assertNotIn("Custom events", out_st0.getvalue())

            # 5. `disable` when config missing rewrites config and exits 0.
            out_dis0 = io.StringIO()
            rc_dis0 = fx_builtins.run_metrics(
                self.fuchsia_dir,
                ("disable",),
                stdout=out_dis0,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_dis0, 0)
            self.assertIn(
                "Metrics collection is already disabled.", out_dis0.getvalue()
            )
            self.assertTrue(cfg_file.is_file())
            self.assertIn(
                "METRICS_ENABLED=0", cfg_file.read_text(encoding="utf-8")
            )

            # 6. `--log` with non-enable action fails with syntax error.
            err_log_bad = io.StringIO()
            rc_log_bad = fx_builtins.run_metrics(
                self.fuchsia_dir,
                (f"--log={debug_log}", "status"),
                stdout=io.StringIO(),
                stderr=err_log_bad,
            )
            self.assertEqual(rc_log_bad, 1)
            self.assertIn(
                "only specify --log when enabling metrics",
                err_log_bad.getvalue(),
            )

            # 7. Invalid syntax (including malformed `--help=foo`) fails cleanly.
            for bad_arg in ("bogus", "--help=foo"):
                err_bad = io.StringIO()
                rc_bad = fx_builtins.run_metrics(
                    self.fuchsia_dir,
                    (bad_arg,),
                    stdout=io.StringIO(),
                    stderr=err_bad,
                )
                self.assertEqual(rc_bad, 1)
                self.assertIn("Invalid syntax", err_bad.getvalue())

            # 8. `enable --log=<file>` generates UUID, writes config, logs message.
            out_en = io.StringIO()
            rc_en = fx_builtins.run_metrics(
                self.fuchsia_dir,
                (f"--log={debug_log}", "enable"),
                stdout=out_en,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_en, 0)
            self.assertIn(
                f"Logging metrics collection for debugging purposes to {debug_log}",
                out_en.getvalue(),
            )
            self.assertIn("Google privacy policy", out_en.getvalue())
            self.assertIn("\033[1;92menabled\033[0m", out_en.getvalue())
            cfg_text = cfg_file.read_text(encoding="utf-8")
            self.assertIn("METRICS_ENABLED=1", cfg_text)
            self.assertIn(f"_METRICS_DEBUG_LOG_FILE={debug_log}", cfg_text)
            self.assertIn(
                "Metrics collection enabled at user's request",
                debug_log.read_text(encoding="utf-8"),
            )

            # 9. `status` while enabled shows green status, logfile, and collected info.
            out_st1 = io.StringIO()
            rc_st1 = fx_builtins.run_metrics(
                self.fuchsia_dir,
                ("status",),
                stdout=out_st1,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_st1, 0)
            self.assertIn("\033[1;92menabled\033[0m", out_st1.getvalue())
            self.assertIn(str(debug_log), out_st1.getvalue())
            self.assertIn("Custom events", out_st1.getvalue())

            # 10. Repeated `enable` reports already enabled.
            out_en2 = io.StringIO()
            rc_en2 = fx_builtins.run_metrics(
                self.fuchsia_dir,
                ("enable",),
                stdout=out_en2,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_en2, 0)
            self.assertIn(
                "Metrics collection is already enabled.", out_en2.getvalue()
            )

            # 11. `disable` clears UUID, logs message, writes METRICS_ENABLED=0.
            out_dis1 = io.StringIO()
            rc_dis1 = fx_builtins.run_metrics(
                self.fuchsia_dir,
                ("disable",),
                stdout=out_dis1,
                stderr=io.StringIO(),
            )
            self.assertEqual(rc_dis1, 0)
            self.assertIn("\033[1;91mdisabled\033[0m", out_dis1.getvalue())
            cfg_dis = cfg_file.read_text(encoding="utf-8")
            self.assertIn("METRICS_ENABLED=0", cfg_dis)
            self.assertIn('METRICS_UUID=""', cfg_dis)
            self.assertIn(
                "Metrics collection disabled at user's request",
                debug_log.read_text(encoding="utf-8"),
            )

    def test_metrics_builtin_preserves_config_management_when_disabled_by_env(
        self,
    ) -> None:
        xdg_dir = self.fuchsia_dir / "xdg"
        xdg_dir.mkdir(parents=True, exist_ok=True)
        cfg_file = self.fuchsia_dir / ".fx" / "config" / "metrics"
        env_map = {
            "HOSTNAME": "developer.local",
            "XDG_DATA_HOME": str(xdg_dir),
            "FUCHSIA_ANALYTICS_DISABLED": "1",
        }
        with mock.patch.dict(os.environ, env_map, clear=True):
            for cmd, expected in (
                (("enable",), "\033[1;92menabled\033[0m"),
                (("status",), "\033[1;92menabled\033[0m"),
                (("disable",), "\033[1;91mdisabled\033[0m"),
                (("status",), "\033[1;91mdisabled\033[0m"),
            ):
                out_buf = io.StringIO()
                rc = fx_builtins.run_metrics(
                    self.fuchsia_dir, cmd, stdout=out_buf, stderr=io.StringIO()
                )
                self.assertEqual(rc, 0)
                self.assertIn(expected, out_buf.getvalue())
                if cmd == ("enable",):
                    self.assertIn(
                        "METRICS_ENABLED=1",
                        cfg_file.read_text(encoding="utf-8"),
                    )
                elif cmd == ("disable",):
                    self.assertIn(
                        "METRICS_ENABLED=0",
                        cfg_file.read_text(encoding="utf-8"),
                    )

    def test_exec_subprocess_fallbacks_and_errors(self) -> None:
        text_script = self.fuchsia_dir / "text_script.sh"
        text_script.write_text("echo hello-from-script\n", encoding="utf-8")
        binary_file = self.fuchsia_dir / "binary_tool"
        binary_file.write_bytes(b"\x7fELF\x00\x01\x02")

        # 1. Direct exec passes arguments and custom env cleanly.
        err_direct = io.StringIO()
        with mock.patch.object(
            os, "execvpe", autospec=True, spec_set=True
        ) as mock_exec:
            fx_builtins.exec_subprocess(
                (str(text_script), "--flag"),
                stderr=err_direct,
                env={"CUSTOM_VAR": "ok"},
            )
        mock_exec.assert_called_once()
        self.assertEqual(mock_exec.call_args.args[0], str(text_script))
        self.assertSequenceEqual(
            mock_exec.call_args.args[1], (str(text_script), "--flag")
        )
        self.assertEqual(mock_exec.call_args.args[2], {"CUSTOM_VAR": "ok"})
        self.assertEqual(err_direct.getvalue(), "")

        # 2. ENOEXEC on a text script falls back to bash (both shutil.which hit and /bin/bash fallback).
        for resolved_bash, expected_bash in (
            ("/usr/local/bin/bash", "/usr/local/bin/bash"),
            (None, "/bin/bash"),
        ):
            err_fallback = io.StringIO()
            with (
                mock.patch.object(
                    shutil,
                    "which",
                    autospec=True,
                    spec_set=True,
                    return_value=resolved_bash,
                ),
                mock.patch.object(
                    os,
                    "execvpe",
                    autospec=True,
                    spec_set=True,
                    side_effect=(
                        OSError(errno.ENOEXEC, "Exec format error"),
                        None,
                    ),
                ) as mock_exec_fallback,
            ):
                fx_builtins.exec_subprocess(
                    (str(text_script), "arg1"),
                    stderr=err_fallback,
                )
            self.assertEqual(mock_exec_fallback.call_count, 2)
            self.assertEqual(
                mock_exec_fallback.call_args_list[1].args[0], expected_bash
            )
            self.assertSequenceEqual(
                mock_exec_fallback.call_args_list[1].args[1],
                (expected_bash, str(text_script), "arg1"),
            )
            self.assertEqual(err_fallback.getvalue(), "")

        # 3. ENOEXEC bash fallback failures return 127 (FileNotFoundError) and 126 (OSError).
        for bash_exc, expected_rc in (
            (FileNotFoundError(errno.ENOENT, "No such bash"), 127),
            (PermissionError(errno.EACCES, "Permission denied"), 126),
        ):
            err_bash_fail = io.StringIO()
            with (
                mock.patch.object(
                    shutil,
                    "which",
                    autospec=True,
                    spec_set=True,
                    return_value="/custom/bash",
                ),
                mock.patch.object(
                    os,
                    "execvpe",
                    autospec=True,
                    spec_set=True,
                    side_effect=(
                        OSError(errno.ENOEXEC, "Exec format error"),
                        bash_exc,
                    ),
                ),
            ):
                rc_bash_fail = fx_builtins.exec_subprocess(
                    (str(text_script),),
                    stderr=err_bash_fail,
                )
            self.assertEqual(rc_bash_fail, expected_rc)
            self.assertIn(
                "ERROR: Failed to execute /custom/bash:",
                err_bash_fail.getvalue(),
            )

        # 4. ENOEXEC on a non-text binary does not invoke bash and returns 126.
        err_bin = io.StringIO()
        with mock.patch.object(
            os,
            "execvpe",
            autospec=True,
            spec_set=True,
            side_effect=OSError(errno.ENOEXEC, "Exec format error"),
        ) as mock_exec_bin:
            rc_bin = fx_builtins.exec_subprocess(
                (str(binary_file),),
                stderr=err_bin,
            )
        self.assertEqual(rc_bin, 126)
        mock_exec_bin.assert_called_once()
        self.assertIn(
            f"ERROR: Failed to execute {binary_file}:", err_bin.getvalue()
        )

        # 5. Direct FileNotFoundError returns 127 and other OSError returns 126.
        for direct_exc, expected_rc in (
            (FileNotFoundError(errno.ENOENT, "Not found"), 127),
            (PermissionError(errno.EACCES, "Denied"), 126),
        ):
            err_direct_fail = io.StringIO()
            with mock.patch.object(
                os,
                "execvpe",
                autospec=True,
                spec_set=True,
                side_effect=direct_exc,
            ):
                rc_direct_fail = fx_builtins.exec_subprocess(
                    ("/missing/tool",),
                    stderr=err_direct_fail,
                )
            self.assertEqual(rc_direct_fail, expected_rc)
            self.assertIn(
                "ERROR: Failed to execute /missing/tool:",
                err_direct_fail.getvalue(),
            )

    def test_exec_subprocess_resets_exec_signals(self) -> None:
        expected_sigs = tuple(
            sig
            for name in ("SIGPIPE", "SIGXFZ", "SIGXFSZ")
            if (sig := getattr(signal, name, None)) is not None
        )
        self.assertIn(signal.SIGPIPE, expected_sigs)
        orig_handlers = {sig: signal.getsignal(sig) for sig in expected_sigs}

        def _restore_handlers() -> None:
            for sig, handler in orig_handlers.items():
                if handler is not None:
                    signal.signal(sig, handler)

        self.addCleanup(_restore_handlers)
        for sig in expected_sigs:
            signal.signal(sig, signal.SIG_IGN)

        text_script = self.fuchsia_dir / "sigpipe_script.sh"
        text_script.write_text("echo ok\n", encoding="utf-8")

        # 1. Direct os.execvpe observes SIG_DFL and restores SIG_IGN on return.
        direct_observed: dict[int, object] = {}

        def _record_direct(
            _file: str, _args: tuple[str, ...], _env: dict[str, str]
        ) -> None:
            direct_observed.update(
                {sig: signal.getsignal(sig) for sig in expected_sigs}
            )

        err_direct = io.StringIO()
        with mock.patch.object(
            os,
            "execvpe",
            autospec=True,
            spec_set=True,
            side_effect=_record_direct,
        ) as mock_direct:
            fx_builtins.exec_subprocess(
                (str(text_script),),
                stderr=err_direct,
            )
        mock_direct.assert_called_once()
        for sig in expected_sigs:
            self.assertEqual(direct_observed[sig], signal.SIG_DFL)
            self.assertEqual(signal.getsignal(sig), signal.SIG_IGN)

        # 2. Both initial os.execvpe and ENOEXEC bash fallback observe SIG_DFL,
        #    and handlers are restored after exec failure.
        fallback_observed: list[dict[int, object]] = []

        def _record_fallback(
            _file: str, _args: tuple[str, ...], _env: dict[str, str]
        ) -> None:
            fallback_observed.append(
                {sig: signal.getsignal(sig) for sig in expected_sigs}
            )
            if len(fallback_observed) == 1:
                raise OSError(errno.ENOEXEC, "Exec format error")
            raise PermissionError(errno.EACCES, "Denied")

        err_fallback = io.StringIO()
        with (
            mock.patch.object(
                shutil,
                "which",
                autospec=True,
                spec_set=True,
                return_value="/custom/bash",
            ),
            mock.patch.object(
                os,
                "execvpe",
                autospec=True,
                spec_set=True,
                side_effect=_record_fallback,
            ),
        ):
            rc = fx_builtins.exec_subprocess(
                (str(text_script),),
                stderr=err_fallback,
            )
        self.assertEqual(rc, 126)
        self.assertEqual(len(fallback_observed), 2)
        for snapshot in fallback_observed:
            for sig in expected_sigs:
                self.assertEqual(snapshot[sig], signal.SIG_DFL)
        for sig in expected_sigs:
            self.assertEqual(signal.getsignal(sig), signal.SIG_IGN)

    def test_host_tool_forwards_sigterm_to_child_process(self) -> None:
        platform_vars = fx_builtins.compute_platform_vars(self.fuchsia_dir)
        host_os = platform_vars["HOST_OS"]
        host_cpu = platform_vars["HOST_CPU"]

        build_dir = self.fuchsia_dir / "out" / "default"
        (self.fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )
        (build_dir / "args.gn").parent.mkdir(parents=True, exist_ok=True)
        (build_dir / "args.gn").write_text("", encoding="utf-8")
        (build_dir / "fx.config").write_text("", encoding="utf-8")
        (
            self.fuchsia_dir / "tools" / "devshell" / "fx_host_tools.json"
        ).write_text("{}", encoding="utf-8")

        lock_file = self.fuchsia_dir / ".slow_tool.lock"
        cleaned_file = self.fuchsia_dir / ".slow_tool.cleaned"
        slow_tool = build_dir / "host-tools" / "slow_tool"
        slow_tool.parent.mkdir(parents=True, exist_ok=True)
        slow_tool.write_text(
            "#!/bin/bash\n"
            f'trap \'rm -f "{lock_file}"; touch "{cleaned_file}"; exit 0\' SIGTERM\n'
            f'touch "{lock_file}"\n'
            "c=0\n"
            "while (( c < 100 )); do\n"
            "  sleep 0.1\n"
            "  (( c++ ))\n"
            "done\n"
            "exit 1\n",
            encoding="utf-8",
        )
        slow_tool.chmod(0o755)
        (build_dir / "tool_paths.json").write_text(
            json.dumps(
                [
                    {
                        "cpu": host_cpu,
                        "label": f"//tools/slow_tool(//build/toolchain:host_{host_cpu})",
                        "name": "slow_tool",
                        "os": host_os,
                        "path": "host-tools/slow_tool",
                    },
                ]
            ),
            encoding="utf-8",
        )

        child_env = test_utils.fx_cli_subprocess_env()

        runner_code = (
            "import pathlib, sys, fx_builtins; "
            "rc = fx_builtins.run_host_tool("
            'pathlib.Path(sys.argv[1]), ("slow_tool",), exec_process=False); '
            "sys.exit(rc)"
        )
        proc = subprocess.Popen(
            (sys.executable, "-B", "-c", runner_code, str(self.fuchsia_dir)),
            env=child_env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
        )
        try:
            deadline = time.monotonic() + 10.0
            while time.monotonic() < deadline and not lock_file.is_file():
                if proc.poll() is not None:
                    out_text, err_text = proc.communicate()
                    self.fail(
                        f"runner exited early ({proc.returncode}): "
                        f"stdout={out_text!r} stderr={err_text!r}"
                    )
                time.sleep(0.05)
            self.assertTrue(lock_file.is_file(), "slow_tool did not start")
            proc.send_signal(signal.SIGTERM)
            _, err_text = proc.communicate(timeout=10.0)
        finally:
            if proc.poll() is None:
                proc.kill()
                proc.wait()

        self.assertEqual(proc.returncode, 0, msg=err_text)
        self.assertFalse(lock_file.exists())
        self.assertTrue(cleaned_file.is_file())

    def test_vendor_empty_oss_tree_and_collision(self) -> None:
        # 1. OSS checkout with no vendor/ directory prints clean usage/empty
        #    listing without failing on missing vendor/.
        out_empty = io.StringIO()
        err_empty = io.StringIO()
        rc_empty = fx_builtins.run_vendor(
            self.fuchsia_dir,
            (),
            stdout=out_empty,
            stderr=err_empty,
        )
        self.assertEqual(rc_empty, 1, msg=err_empty.getvalue())
        self.assertIn(
            "usage: fx vendor <vendor-dir> [command]", out_empty.getvalue()
        )
        self.assertEqual(err_empty.getvalue().strip(), "commands:")

        # 2. Multi-vendor registered collision fails with rc=2 on top-level
        #    dispatch/help, while explicit `fx vendor <vendor> <cmd>` succeeds.
        for vendor_name in ("acme", "google"):
            vdir = (
                self.fuchsia_dir
                / "vendor"
                / vendor_name
                / "scripts"
                / "devshell"
            )
            vdir.mkdir(parents=True, exist_ok=True)
            script = vdir / "shared_cmd.sh"
            script.write_text(
                f'#!/bin/bash\necho "VENDOR={vendor_name}|ARGS=$*"\n',
                encoding="utf-8",
            )
            script.chmod(0o755)
            (vdir / "fx_host_tools.json").write_text(
                json.dumps(
                    {
                        "shared-cmd": {
                            "category": "Other",
                            "summary": f"{vendor_name} shared command",
                            "script": f"//vendor/{vendor_name}/scripts/devshell/shared_cmd.sh",
                        }
                    }
                ),
                encoding="utf-8",
            )

        out_coll = io.StringIO()
        err_coll = io.StringIO()
        rc_coll = fx_builtins.dispatch_subcommand(
            self.fuchsia_dir,
            "shared-cmd",
            (),
            stdout=out_coll,
            stderr=err_coll,
        )
        self.assertEqual(rc_coll, 2)
        self.assertIn("acme", err_coll.getvalue())
        self.assertIn("google", err_coll.getvalue())

        out_help_coll = io.StringIO()
        err_help_coll = io.StringIO()
        rc_help_coll = fx_builtins.run_help(
            self.fuchsia_dir,
            ("shared-cmd",),
            stdout=out_help_coll,
            stderr=err_help_coll,
        )
        self.assertEqual(rc_help_coll, 2)
        self.assertIn("acme", err_help_coll.getvalue())
        self.assertIn("google", err_help_coll.getvalue())

        out_vendor = io.StringIO()
        err_vendor = io.StringIO()
        rc_vendor = fx_builtins.dispatch_subcommand(
            self.fuchsia_dir,
            "shared-cmd",
            ("arg1",),
            vendor="acme",
            stdout=out_vendor,
            stderr=err_vendor,
        )
        self.assertEqual(rc_vendor, 0, msg=err_vendor.getvalue())
        self.assertEqual(out_vendor.getvalue().strip(), "VENDOR=acme|ARGS=arg1")


if __name__ == "__main__":
    unittest.main()
