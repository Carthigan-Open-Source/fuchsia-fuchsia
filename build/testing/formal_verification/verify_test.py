#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for `verify.py`."""

import contextlib
import io
import os
import pathlib
import tempfile
import unittest
from unittest import mock

import extraction
import lake_audit
import verify


class VerifyTest(unittest.TestCase):
    def _create_placeholder_inputs(self, root: pathlib.Path) -> list[str]:
        lib_rs = root / "lib.rs"
        lakefile = root / "lakefile.lean"
        assumptions = root / "Assumptions.lean"
        spec = root / "Spec.lean"
        contract = root / "Contract.lean"
        proof = root / "Proof.lean"

        for p in (lib_rs, lakefile, assumptions, spec, contract, proof):
            p.write_text("-- placeholder\n")

        return [
            "--crate-name",
            "ebpf_core",
            "--crate-src",
            str(lib_rs),
            "--lakefile",
            str(lakefile),
            "--assumptions-lean",
            str(assumptions),
            "--spec-lean",
            str(spec),
            "--contract-lean",
            str(contract),
            "--proof-lean",
            str(proof),
            "--contract-lean-target",
            "StarnixEbpfContract",
        ]

    def _clean_env(self, fuchsia_dir: pathlib.Path) -> dict[str, str]:
        return {
            "LEAN_BIN_DIR": "",
            "AENEAS_BIN_DIR": "",
            "AENEAS_LEAN_DIR": "",
            "CHARON_RUST_TOOLCHAIN_DIR": "",
            "FUCHSIA_DIR": str(fuchsia_dir),
            "SWARMING_TASK_ID": "",
            "LUCI_CONTEXT": "",
            "TEST_OUTPUT_SUMMARY_PATH": "",
            "FUCHSIA_FX_TEST_RUN": "",
        }

    def test_skips_with_exit_77_locally_when_if_toolchains_present_and_unconfigured(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root) + [
                "--if-toolchains-present"
            ]
            stdout = io.StringIO()
            with (
                mock.patch.dict(os.environ, self._clean_env(root), clear=False),
                contextlib.redirect_stdout(stdout),
            ):
                self.assertEqual(verify.main(argv), 77)
            self.assertIn("TOOLCHAIN_SETUP.md", stdout.getvalue())

    def test_skips_with_exit_77_when_fx_test_overrides_ci_env_vars(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root) + [
                "--if-toolchains-present"
            ]
            env = self._clean_env(root) | {
                "SWARMING_TASK_ID": "devbox",
                "FUCHSIA_FX_TEST_RUN": "1",
            }
            stdout = io.StringIO()
            with (
                mock.patch.dict(os.environ, env, clear=False),
                contextlib.redirect_stdout(stdout),
            ):
                self.assertEqual(verify.main(argv), 77)
            self.assertIn("TOOLCHAIN_SETUP.md", stdout.getvalue())

    def test_exits_0_on_cq_swarming_when_if_toolchains_present_and_unconfigured(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root) + [
                "--if-toolchains-present"
            ]
            for ci_var in (
                "SWARMING_TASK_ID",
                "LUCI_CONTEXT",
                "TEST_OUTPUT_SUMMARY_PATH",
            ):
                with self.subTest(ci_var=ci_var):
                    env = self._clean_env(root) | {ci_var: "1"}
                    stdout = io.StringIO()
                    with (
                        mock.patch.dict(os.environ, env, clear=False),
                        contextlib.redirect_stdout(stdout),
                    ):
                        self.assertEqual(verify.main(argv), 0)
                    self.assertIn(
                        "https://fxbug.dev/583932648", stdout.getvalue()
                    )

    def test_raises_when_toolchains_missing_without_flag(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root)
            with mock.patch.dict(
                os.environ, self._clean_env(root), clear=False
            ):
                with self.assertRaisesRegex(
                    ValueError, "Verification toolchains .* must be configured"
                ):
                    verify.main(argv)

    def test_orchestrates_extraction_and_lake_audit_when_toolchains_present(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root) + [
                "--allow-sorry-in-proof"
            ]
            fake_toolchains = extraction.ToolchainConfig(
                lean_bin_dir=root / "lean",
                aeneas_bin_dir=root / "aeneas",
                aeneas_lean_dir=root / "aeneas" / "backends" / "lean",
                charon_rust_toolchain_dir=root / "rust",
            )
            with (
                mock.patch.object(
                    extraction.ToolchainConfig,
                    "resolve",
                    return_value=fake_toolchains,
                ),
                mock.patch.object(
                    extraction,
                    "prepare_lake_overlay",
                    return_value=root / "overlay",
                ) as mock_prepare,
                mock.patch.object(
                    lake_audit,
                    "run_lake_and_audit",
                ) as mock_audit,
            ):
                rc = verify.main(argv)
                self.assertEqual(rc, 0)
                mock_prepare.assert_called_once()
                mock_audit.assert_called_once_with(
                    overlay_dir=root / "overlay",
                    contract_target="StarnixEbpfContract",
                    checker_module="Contract",
                    allow_sorry_in_proof=True,
                    toolchains=fake_toolchains,
                )

    def test_if_toolchains_present_checks_forbidden_lean_constructs(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._create_placeholder_inputs(root) + [
                "--if-toolchains-present"
            ]
            (root / "Proof.lean").write_text(
                "theorem t : True := by sorry\n", encoding="utf-8"
            )
            with (
                mock.patch.object(
                    extraction.ToolchainConfig, "resolve", return_value=None
                ),
                mock.patch.dict(os.environ, self._clean_env(root), clear=False),
            ):
                with self.assertRaisesRegex(ValueError, "Forbidden `sorry`"):
                    verify.main(argv)
                self.assertEqual(
                    verify.main(argv + ["--allow-sorry-in-proof"]), 77
                )

                (root / "Spec.lean").write_text(
                    "axiom spoof : False\n", encoding="utf-8"
                )
                with self.assertRaisesRegex(
                    ValueError, "Forbidden construct `axiom`"
                ):
                    verify.main(argv + ["--allow-sorry-in-proof"])

    def test_prepare_only_requires_keep_workdir(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            argv = self._create_placeholder_inputs(pathlib.Path(tmp)) + [
                "--prepare-only"
            ]
            with self.assertRaises(SystemExit):
                verify.parse_args(argv)

    def test_prepare_only_with_keep_workdir_skips_lake_audit(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            workdir = root / "persisted"
            argv = self._create_placeholder_inputs(root) + [
                "--prepare-only",
                "--keep-workdir",
                str(workdir),
            ]
            fake_toolchains = extraction.ToolchainConfig(
                lean_bin_dir=root / "lean",
                aeneas_bin_dir=root / "aeneas",
                aeneas_lean_dir=root / "aeneas" / "backends" / "lean",
                charon_rust_toolchain_dir=root / "rust",
            )
            with (
                mock.patch.object(
                    extraction.ToolchainConfig,
                    "resolve",
                    return_value=fake_toolchains,
                ),
                mock.patch.object(
                    extraction,
                    "prepare_lake_overlay",
                    return_value=workdir / "lean-overlay",
                ) as mock_prepare,
                mock.patch.object(
                    lake_audit,
                    "run_lake_and_audit",
                ) as mock_audit,
            ):
                self.assertEqual(verify.main(argv), 0)
                mock_prepare.assert_called_once()
                mock_audit.assert_not_called()

    def test_parse_args_defaults_and_checker_module_opt_out(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            argv = self._create_placeholder_inputs(pathlib.Path(tmp))
            args = verify.parse_args(argv)
            self.assertIsNone(args.charon_excludes)
            self.assertIsNone(args.charon_args)
            self.assertIsNone(args.aeneas_args)
            self.assertEqual(args.checker_module, "Contract")

            args_opt_out = verify.parse_args(argv + ["--checker-module="])
            self.assertEqual(args_opt_out.checker_module, "")

    def test_resolve_input_path_uses_runfiles_env_vars(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            rel_path = "src/example/Spec.lean"
            for env_var in ("RUNFILES_DIR", "TEST_SRCDIR"):
                runfiles_dir = root / f"{env_var.lower()}.runfiles"
                target = runfiles_dir / "_main" / rel_path
                target.parent.mkdir(parents=True)
                target.write_text("-- spec\n", encoding="utf-8")
                with mock.patch.dict(
                    os.environ,
                    {env_var: str(runfiles_dir)},
                    clear=False,
                ):
                    if env_var == "TEST_SRCDIR":
                        with mock.patch.dict(
                            os.environ, {"RUNFILES_DIR": ""}, clear=False
                        ):
                            self.assertEqual(
                                verify._resolve_input_path(rel_path), target
                            )
                    else:
                        self.assertEqual(
                            verify._resolve_input_path(rel_path), target
                        )


if __name__ == "__main__":
    unittest.main()
