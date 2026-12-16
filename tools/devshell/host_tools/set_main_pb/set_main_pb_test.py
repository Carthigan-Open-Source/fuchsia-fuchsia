# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import shlex
import subprocess
import tempfile
import unittest
from pathlib import Path

_DEFAULT_PRODUCT_BUNDLES = [
    {
        "label": "//products/minimal:product_bundle.x64(//build/toolchain/fuchsia:x64)",
        "name": "minimal.x64",
        "path": "obj/products/minimal/product_bundle.x64",
    },
    {
        "label": "//products/core:product_bundle.x64(//build/toolchain/fuchsia:x64)",
        "name": "core.x64",
        "path": "obj/products/core/product_bundle.x64",
    },
]


def _find_tool_launcher() -> Path:
    rel = "tools/devshell/host_tools/set_main_pb/set-main-pb"
    candidates: list[Path] = []
    for env_var in ("TEST_SRCDIR", "RUNFILES_DIR"):
        base = os.environ.get(env_var)
        if base:
            candidates.append(Path(base) / "_main" / rel)
    candidates.extend((Path(rel), Path("_main") / rel))
    for candidate in candidates:
        if candidate.is_file():
            return candidate.resolve()
    raise FileNotFoundError(
        f"Could not find set-main-pb launcher in {candidates}"
    )


class SetMainPbHostTests(unittest.TestCase):
    def _setup_workspace(
        self,
        td: Path,
        *,
        args_gn_text: str = "",
        product_bundles: list[dict[str, str]] | None = None,
        create_fake_fx: bool = True,
        gum_stdout: str = "",
        gum_exit_code: int = 0,
    ) -> tuple[Path, Path, Path]:
        fuchsia_dir = td / "fuchsia"
        build_dir = fuchsia_dir / "out" / "default"
        build_dir.mkdir(parents=True)
        (fuchsia_dir / ".fx-root").write_text("", encoding="utf-8")
        (fuchsia_dir / ".fx-build-dir").write_text(
            "out/default\n", encoding="utf-8"
        )
        (build_dir / "args.gn").write_text(args_gn_text, encoding="utf-8")
        pbs = (
            _DEFAULT_PRODUCT_BUNDLES
            if product_bundles is None
            else product_bundles
        )
        (build_dir / "product_bundles.json").write_text(
            json.dumps(pbs) + "\n", encoding="utf-8"
        )
        fx_calls_log = td / "fx_calls.log"
        if create_fake_fx:
            fx_script = fuchsia_dir / "scripts" / "fx"
            fx_script.parent.mkdir(parents=True, exist_ok=True)
            quoted_log = shlex.quote(str(fx_calls_log))
            quoted_gum = shlex.quote(gum_stdout)
            fx_script.write_text(
                "#!/bin/bash\n"
                f'printf "%s\\n" "$*" >> {quoted_log}\n'
                'if [[ "${1:-}" == "gum" ]]; then\n'
                f"  if [[ -n {quoted_gum} ]]; then\n"
                f'    printf "%s\\n" {quoted_gum}\n'
                "  fi\n"
                f"  exit {gum_exit_code}\n"
                "fi\n",
                encoding="utf-8",
            )
            fx_script.chmod(0o755)
        return fuchsia_dir, build_dir, fx_calls_log

    def _create_fake_ffx(
        self,
        build_dir: Path,
        config_values: dict[str, str],
    ) -> Path:
        ffx_path = build_dir / "host-tools" / "ffx"
        ffx_path.parent.mkdir(parents=True, exist_ok=True)
        cases = "\n".join(
            f"  {shlex.quote(key)}) printf '%s\\n' {shlex.quote(json.dumps(val))}; exit 0 ;;"
            for key, val in config_values.items()
        )
        script = (
            "#!/bin/bash\n"
            'if [[ "${1:-}" == "config" && "${2:-}" == "get" ]]; then\n'
            '  case "${3:-}" in\n'
            f"{cases}\n"
            "  esac\n"
            "  exit 2\n"
            "fi\n"
            "exit 1\n"
        )
        ffx_path.write_text(script, encoding="utf-8")
        ffx_path.chmod(0o755)
        return ffx_path

    def test_bundles_cipd_jq_and_ignores_poisoned_path(self) -> None:
        launcher = _find_tool_launcher()
        runtime_dir = launcher.parent / "set-main-pb.runtime_dir"
        jq_bin = runtime_dir / ".bin" / "jq"
        self.assertTrue(jq_bin.exists(), msg=f"Missing bundled jq: {jq_bin}")
        self.assertTrue(os.access(jq_bin, os.X_OK))

        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            fuchsia_dir, _, fx_calls_log = self._setup_workspace(td_path)
            poison_bin = td_path / "poison_bin"
            poison_bin.mkdir()
            poison_jq = poison_bin / "jq"
            poison_jq.write_text(
                "#!/bin/bash\necho 'POISON_JQ_INVOKED' >&2\nexit 99\n",
                encoding="utf-8",
            )
            poison_jq.chmod(0o755)

            proc = subprocess.run(
                [str(launcher), "--dry-run", "minimal.x64"],
                env={
                    "FUCHSIA_DIR": str(fuchsia_dir),
                    "PATH": f"{poison_bin}:/usr/bin:/bin",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertNotIn("POISON_JQ_INVOKED", proc.stderr)
            self.assertFalse(fx_calls_log.exists())

            raw_script = runtime_dir / "set_main_pb.sh"
            proc_no_runtime_tools = subprocess.run(
                [str(raw_script), "--dry-run", "minimal.x64"],
                env={
                    "FUCHSIA_DIR": str(fuchsia_dir),
                    "PATH": "/usr/bin:/bin",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc_no_runtime_tools.returncode, 0)
            self.assertIn("FX_RUNTIME_TOOLS_DIR", proc_no_runtime_tools.stderr)

    def test_help_without_build_dir(self) -> None:
        launcher = _find_tool_launcher()
        for flag in ("-h", "--help"):
            with self.subTest(flag=flag):
                proc = subprocess.run(
                    [str(launcher), flag],
                    env={"PATH": "/usr/bin:/bin"},
                    capture_output=True,
                    text=True,
                    check=False,
                )
                self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                self.assertIn(
                    "usage: fx set-main-pb [--dry-run] <product-bundle-name>",
                    proc.stdout,
                )
                self.assertIn("--dry-run", proc.stdout)

    def test_dry_run_add(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text="# initial args\n"
            )
            # Confirm dry-run succeeds without fx.config and never runs fx gen.
            self.assertFalse((build_dir / "fx.config").exists())
            proc = subprocess.run(
                [str(launcher), "--dry-run", "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                proc.stdout,
                "[dry-run] Would add to out/default/args.gn:\n"
                '  main_pb_label = "//products/minimal:product_bundle.x64"\n'
                "[dry-run] Would run: fx gen\n",
            )
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                "# initial args\n",
            )
            self.assertFalse((build_dir / "args.gn.tmp").exists())
            self.assertFalse(fx_calls_log.exists())

    def test_dry_run_update(self) -> None:
        launcher = _find_tool_launcher()
        initial = (
            "# comment\n"
            'main_pb_label = "//products/core:product_bundle.x64"\n'
        )
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text=initial
            )
            proc = subprocess.run(
                [str(launcher), "--dry-run", "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                proc.stdout,
                "[dry-run] Would update out/default/args.gn:\n"
                '  main_pb_label = "//products/minimal:product_bundle.x64"\n'
                "[dry-run] Would run: fx gen\n",
            )
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"), initial
            )
            self.assertFalse((build_dir / "args.gn.tmp").exists())
            self.assertFalse(fx_calls_log.exists())

    def test_dry_run_already_set_single_and_multiline(self) -> None:
        launcher = _find_tool_launcher()
        cases = [
            'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            'main_pb_label =\n  "//products/minimal:product_bundle.x64"\n',
        ]
        for args_gn_text in cases:
            with self.subTest(args_gn_text=args_gn_text):
                with tempfile.TemporaryDirectory() as td:
                    fuchsia_dir, _, fx_calls_log = self._setup_workspace(
                        Path(td), args_gn_text=args_gn_text
                    )
                    proc = subprocess.run(
                        [str(launcher), "--dry-run", "minimal.x64"],
                        env={
                            "FUCHSIA_DIR": str(fuchsia_dir),
                            "PATH": "/usr/bin:/bin",
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                    self.assertEqual(
                        proc.stdout,
                        "main_pb_label already set to //products/minimal:product_bundle.x64.\n"
                        "args.gn not changed.\n",
                    )
                    self.assertFalse(fx_calls_log.exists())

    def test_dry_run_by_label_and_flag_after_arg(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td)
            )
            proc = subprocess.run(
                [
                    str(launcher),
                    "//products/minimal:product_bundle.x64",
                    "--dry-run",
                ],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn(
                "[dry-run] Would add to out/default/args.gn:", proc.stdout
            )
            self.assertIn(
                'main_pb_label = "//products/minimal:product_bundle.x64"',
                proc.stdout,
            )
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"), ""
            )
            self.assertFalse(fx_calls_log.exists())

    def test_unknown_product_and_unknown_flag_fail(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, _, fx_calls_log = self._setup_workspace(Path(td))

            unknown_pb = subprocess.run(
                [str(launcher), "--dry-run", "nonexistent.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(unknown_pb.returncode, 0)
            self.assertIn(
                "product_bundles.json does not contain product: nonexistent.x64",
                unknown_pb.stdout,
            )
            self.assertIn("Available product bundles:", unknown_pb.stdout)
            self.assertIn("core.x64", unknown_pb.stdout)
            self.assertIn("minimal.x64", unknown_pb.stdout)

            unknown_flag = subprocess.run(
                [str(launcher), "--unknown-flag"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(unknown_flag.returncode, 0)
            self.assertIn(
                "Unknown argument: --unknown-flag", unknown_flag.stderr
            )
            self.assertFalse(fx_calls_log.exists())

    def test_add_mutates_args_gn_and_runs_fx_gen(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text="# initial args\n"
            )
            proc = subprocess.run(
                [str(launcher), "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn("Adding to out/default/args.gn:", proc.stdout)
            self.assertIn("Running 'fx gen'", proc.stdout)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                "# initial args\n"
                'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                f"--dir={build_dir} gen\n",
            )

    def test_update_single_line_args_gn(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td),
                args_gn_text='main_pb_label = "//products/core:product_bundle.x64"\n',
            )
            proc = subprocess.run(
                [str(launcher), "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                f"--dir={build_dir} gen\n",
            )

    def test_update_preserves_commented_label_and_handles_multiline(
        self,
    ) -> None:
        launcher = _find_tool_launcher()
        initial = (
            '# main_pb_label = "//products/commented:product_bundle.x64"\n'
            "main_pb_label =\n"
            '  "//products/core:product_bundle.x64"\n'
        )
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text=initial
            )
            proc = subprocess.run(
                [str(launcher), "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                '# main_pb_label = "//products/commented:product_bundle.x64"\n'
                'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                f"--dir={build_dir} gen\n",
            )

    def test_honors_fx_build_dir_override(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            td_path = Path(td)
            fuchsia_dir, _, _ = self._setup_workspace(td_path)
            custom_dir = fuchsia_dir / "out" / "custom"
            custom_dir.mkdir(parents=True)
            (custom_dir / "args.gn").write_text("", encoding="utf-8")
            (custom_dir / "product_bundles.json").write_text(
                json.dumps(_DEFAULT_PRODUCT_BUNDLES) + "\n", encoding="utf-8"
            )

            proc = subprocess.run(
                [str(launcher), "--dry-run", "core.x64"],
                env={
                    "FUCHSIA_DIR": str(fuchsia_dir),
                    "_FX_BUILD_DIR": "out/custom",
                    "PATH": "/usr/bin:/bin",
                },
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                proc.stdout,
                "[dry-run] Would add to out/custom/args.gn:\n"
                '  main_pb_label = "//products/core:product_bundle.x64"\n'
                "[dry-run] Would run: fx gen\n",
            )

    def test_update_preserves_trailing_inline_comments(self) -> None:
        launcher = _find_tool_launcher()
        cases = [
            (
                "single_line_inline_comment",
                "# top comment\n"
                'main_pb_label = "//products/core:product_bundle.x64"  # user "note"\n'
                "other_arg = true\n",
                "# top comment\n"
                'main_pb_label = "//products/minimal:product_bundle.x64"  # user "note"\n'
                "other_arg = true\n",
            ),
            (
                "multiline_inline_comment",
                "main_pb_label =\n"
                '  "//products/core:product_bundle.x64"  # wrapped note\n',
                'main_pb_label = "//products/minimal:product_bundle.x64"  # wrapped note\n',
            ),
        ]
        for name, initial, expected in cases:
            with self.subTest(case=name):
                with tempfile.TemporaryDirectory() as td:
                    (
                        fuchsia_dir,
                        build_dir,
                        fx_calls_log,
                    ) = self._setup_workspace(Path(td), args_gn_text=initial)
                    proc = subprocess.run(
                        [str(launcher), "minimal.x64"],
                        env={
                            "FUCHSIA_DIR": str(fuchsia_dir),
                            "PATH": "/usr/bin:/bin",
                        },
                        capture_output=True,
                        text=True,
                        check=False,
                    )
                    self.assertEqual(proc.returncode, 0, msg=proc.stderr)
                    self.assertEqual(
                        (build_dir / "args.gn").read_text(encoding="utf-8"),
                        expected,
                    )
                    self.assertEqual(
                        fx_calls_log.read_text(encoding="utf-8"),
                        f"--dir={build_dir} gen\n",
                    )

        with tempfile.TemporaryDirectory() as td:
            initial_match = 'main_pb_label = "//products/minimal:product_bundle.x64"  # keep\n'
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text=initial_match
            )
            proc = subprocess.run(
                [str(launcher), "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertIn(
                "main_pb_label already set to //products/minimal:product_bundle.x64.",
                proc.stdout,
            )
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                initial_match,
            )
            self.assertFalse(fx_calls_log.exists())

    def test_rejects_unreplaceable_main_pb_label_assignments(self) -> None:
        launcher = _find_tool_launcher()
        invalid_cases = [
            ("variable_rhs", "main_pb_label = my_pb_var\n"),
            ("comment_after_equals", "main_pb_label = # comment\n"),
            (
                "comment_after_equals_then_string",
                'main_pb_label = # comment\n  "//products/core:product_bundle.x64"\n',
            ),
            ("multiline_variable_rhs", "main_pb_label =\n  my_pb_var\n"),
            (
                "concat_expression",
                'main_pb_label = "//products/core:product_bundle.x64" + extra\n',
            ),
            ("dangling_equals_eof", "main_pb_label =\n"),
        ]
        extra_arg_sets: tuple[tuple[str, ...], ...] = ((), ("--dry-run",))
        for name, args_gn_text in invalid_cases:
            for extra_args in extra_arg_sets:
                with self.subTest(case=name, extra_args=extra_args):
                    with tempfile.TemporaryDirectory() as td:
                        (
                            fuchsia_dir,
                            build_dir,
                            fx_calls_log,
                        ) = self._setup_workspace(
                            Path(td), args_gn_text=args_gn_text
                        )
                        proc = subprocess.run(
                            [str(launcher), *extra_args, "minimal.x64"],
                            env={
                                "FUCHSIA_DIR": str(fuchsia_dir),
                                "PATH": "/usr/bin:/bin",
                            },
                            capture_output=True,
                            text=True,
                            check=False,
                        )
                        self.assertNotEqual(proc.returncode, 0)
                        self.assertIn(
                            "Cannot automatically update main_pb_label",
                            proc.stderr,
                        )
                        self.assertNotIn("Adding to", proc.stdout)
                        self.assertNotIn("Would update", proc.stdout)
                        self.assertEqual(
                            (build_dir / "args.gn").read_text(encoding="utf-8"),
                            args_gn_text,
                        )
                        self.assertFalse((build_dir / "args.gn.tmp").exists())
                        self.assertFalse(fx_calls_log.exists())

        # A distinct variable with `main_pb_label` as a prefix must not block updates.
        with tempfile.TemporaryDirectory() as td:
            initial = "main_pb_label_extra = some_var\n"
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text=initial
            )
            proc = subprocess.run(
                [str(launcher), "minimal.x64"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                initial
                + 'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                f"--dir={build_dir} gen\n",
            )

    def test_no_args_text_mode_fallback_lists_available_bundles(self) -> None:
        launcher = _find_tool_launcher()
        # Missing ffx binary falls back to text mode with a warning.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), args_gn_text="# initial\n"
            )
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Defaulting to 'text'", proc.stderr)
            self.assertIn("usage: fx set-main-pb", proc.stdout)
            self.assertIn(
                "Available product bundles:\n  core.x64\n  minimal.x64\n",
                proc.stdout,
            )
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                "# initial\n",
            )
            self.assertFalse(fx_calls_log.exists())

        # Explicit ffx.ui.mode = text lists available bundles without warning.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td)
            )
            self._create_fake_ffx(build_dir, {"ffx.ui.mode": "text"})
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertEqual(proc.stderr, "")
            self.assertIn(
                "Available product bundles:\n  core.x64\n  minimal.x64\n",
                proc.stdout,
            )
            self.assertFalse(fx_calls_log.exists())

        # --dry-run with no args never invokes TUI even when ffx.ui.mode = tui.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), gum_stdout="minimal.x64"
            )
            self._create_fake_ffx(build_dir, {"ffx.ui.mode": "tui"})
            proc = subprocess.run(
                [str(launcher), "--dry-run"],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn(
                "Available product bundles:\n  core.x64\n  minimal.x64\n",
                proc.stdout,
            )
            self.assertFalse(fx_calls_log.exists())

    def test_no_args_tui_mode_and_command_overrides(self) -> None:
        launcher = _find_tool_launcher()

        # ffx.ui.mode = tui launches fx gum filter and strips "(current)" suffix.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), gum_stdout="minimal.x64 (current)"
            )
            self._create_fake_ffx(build_dir, {"ffx.ui.mode": "tui"})
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                'main_pb_label = "//products/minimal:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                "gum filter minimal.x64 core.x64 --select-if-one"
                " --header=Select a product bundle:\n"
                f"--dir={build_dir} gen\n",
            )

        # Command-specific override to text suppresses TUI even when global mode is tui.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), gum_stdout="minimal.x64"
            )
            self._create_fake_ffx(
                build_dir,
                {
                    "ffx.ui.mode": "tui",
                    "ffx.ui.overrides.fx-set-main-pb": "text",
                },
            )
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Available product bundles:", proc.stdout)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"), ""
            )
            self.assertFalse(fx_calls_log.exists())

        # Command-specific override to tui enables TUI even when global mode is text.
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td), gum_stdout="core.x64"
            )
            self._create_fake_ffx(
                build_dir,
                {
                    "ffx.ui.mode": "text",
                    "ffx.ui.overrides.fx-set-main-pb": "tui",
                },
            )
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                'main_pb_label = "//products/core:product_bundle.x64"\n',
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                "gum filter minimal.x64 core.x64 --select-if-one"
                " --header=Select a product bundle:\n"
                f"--dir={build_dir} gen\n",
            )

    def test_no_args_tui_cancelled_reports_error(self) -> None:
        launcher = _find_tool_launcher()
        with tempfile.TemporaryDirectory() as td:
            fuchsia_dir, build_dir, fx_calls_log = self._setup_workspace(
                Path(td),
                args_gn_text="# unchanged\n",
                gum_stdout="",
                gum_exit_code=130,
            )
            self._create_fake_ffx(build_dir, {"ffx.ui.mode": "tui"})
            proc = subprocess.run(
                [str(launcher)],
                env={"FUCHSIA_DIR": str(fuchsia_dir), "PATH": "/usr/bin:/bin"},
                capture_output=True,
                text=True,
                check=False,
            )
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("No product bundle picked.", proc.stderr)
            self.assertEqual(
                (build_dir / "args.gn").read_text(encoding="utf-8"),
                "# unchanged\n",
            )
            self.assertEqual(
                fx_calls_log.read_text(encoding="utf-8"),
                "gum filter minimal.x64 core.x64 --select-if-one"
                " --header=Select a product bundle:\n",
            )


if __name__ == "__main__":
    unittest.main()
