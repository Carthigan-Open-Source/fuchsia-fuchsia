#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for `extraction.py`."""

import os
import pathlib
import tempfile
import unittest
from unittest import mock

import extraction


class ExtractionTest(unittest.TestCase):
    def test_default_extracted_lean_name(self) -> None:
        self.assertEqual(
            extraction.default_extracted_lean_name("ebpf_core"), "EbpfCore.lean"
        )
        self.assertEqual(
            extraction.default_extracted_lean_name("fuchsia_merkle_core"),
            "FuchsiaMerkleCore.lean",
        )

    def _create_fake_toolchain(
        self,
        root: pathlib.Path,
        *,
        charon_layout: str = "charon_bin",
    ) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path, pathlib.Path]:
        lean_bin = root / "lean_bin"
        aeneas_dir = root / "aeneas"
        aeneas_lean = aeneas_dir / "backends" / "lean"
        rust_dir = root / "rust"

        lean_bin.mkdir(parents=True)
        aeneas_lean.mkdir(parents=True)
        rust_dir.mkdir(parents=True)

        (lean_bin / "lean").write_text("")
        (lean_bin / "lake").write_text("")

        if charon_layout == "charon_bin":
            (aeneas_dir / "charon" / "bin").mkdir(parents=True)
            (aeneas_dir / "bin").mkdir(parents=True)
            (aeneas_dir / "charon" / "bin" / "charon").write_text("")
            (aeneas_dir / "charon" / "bin" / "charon-driver").write_text("")
            (aeneas_dir / "bin" / "aeneas").write_text("")
        elif charon_layout == "bin":
            (aeneas_dir / "bin").mkdir(parents=True)
            (aeneas_dir / "bin" / "charon").write_text("")
            (aeneas_dir / "bin" / "charon-driver").write_text("")
            (aeneas_dir / "bin" / "aeneas").write_text("")
        else:
            aeneas_dir.mkdir(parents=True, exist_ok=True)
            (aeneas_dir / "charon").write_text("")
            (aeneas_dir / "charon-driver").write_text("")
            (aeneas_dir / "aeneas").write_text("")

        return lean_bin, aeneas_dir, aeneas_lean, rust_dir

    def test_toolchain_config_resolve_returns_none_when_unset(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            clean_env = {
                "LEAN_BIN_DIR": "",
                "AENEAS_BIN_DIR": "",
                "AENEAS_LEAN_DIR": "",
                "CHARON_RUST_TOOLCHAIN_DIR": "",
                "FUCHSIA_DIR": tmp,
            }
            with mock.patch.dict(os.environ, clean_env, clear=False):
                self.assertIsNone(extraction.ToolchainConfig.resolve())

    def test_toolchain_config_resolve_validates_flat_and_nested_binaries(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            lean_bin, aeneas_dir, _, rust_dir = self._create_fake_toolchain(
                root / "nested", charon_layout="charon_bin"
            )
            cfg = extraction.ToolchainConfig.resolve(
                lean_bin_dir=str(lean_bin),
                aeneas_bin_dir=str(aeneas_dir),
                charon_rust_toolchain_dir=str(rust_dir),
            )
            self.assertIsNotNone(cfg)
            assert cfg is not None
            self.assertEqual(
                cfg.charon_bin, aeneas_dir / "charon" / "bin" / "charon"
            )
            self.assertEqual(cfg.aeneas_bin, aeneas_dir / "bin" / "aeneas")
            self.assertEqual(cfg.lean4checker_bin, lean_bin / "leanchecker")

            (lean_bin / "lean4checker").write_text("")
            self.assertEqual(cfg.lean4checker_bin, lean_bin / "lean4checker")

            lean_bin2, aeneas_dir2, _, rust_dir2 = self._create_fake_toolchain(
                root / "bin_layout", charon_layout="bin"
            )
            cfg2 = extraction.ToolchainConfig.resolve(
                lean_bin_dir=str(lean_bin2),
                aeneas_bin_dir=str(aeneas_dir2),
                charon_rust_toolchain_dir=str(rust_dir2),
            )
            self.assertIsNotNone(cfg2)
            assert cfg2 is not None
            self.assertEqual(cfg2.charon_bin, aeneas_dir2 / "bin" / "charon")
            self.assertEqual(
                cfg2.charon_driver_bin, aeneas_dir2 / "bin" / "charon-driver"
            )

    def test_toolchain_config_resolve_precedence_cli_over_env_over_prebuilts(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cli_lean, cli_aeneas, _, cli_rust = self._create_fake_toolchain(
                root / "cli"
            )
            env_lean, env_aeneas, _, env_rust = self._create_fake_toolchain(
                root / "env"
            )
            prebuilt_fuchsia = root / "fuchsia"
            aeneas_prebuilt = (
                prebuilt_fuchsia
                / "prebuilt"
                / "third_party"
                / "aeneas"
                / "linux-x64"
            )
            (aeneas_prebuilt / "lean" / "bin").mkdir(parents=True)
            (aeneas_prebuilt / "bin").mkdir(parents=True)
            (aeneas_prebuilt / "charon" / "bin").mkdir(parents=True)
            (aeneas_prebuilt / "backends" / "lean").mkdir(parents=True)
            (aeneas_prebuilt / "rust-toolchain").mkdir(parents=True)
            (aeneas_prebuilt / "lean" / "bin" / "lean").write_text("")
            (aeneas_prebuilt / "lean" / "bin" / "lake").write_text("")
            (aeneas_prebuilt / "bin" / "aeneas").write_text("")
            (aeneas_prebuilt / "charon" / "bin" / "charon").write_text("")
            (aeneas_prebuilt / "charon" / "bin" / "charon-driver").write_text(
                ""
            )

            with mock.patch.object(
                extraction, "_host_platform", return_value="linux-x64"
            ):
                # Tier 1: CLI beats env vars and in-tree prebuilts.
                with mock.patch.dict(
                    os.environ,
                    {
                        "LEAN_BIN_DIR": str(env_lean),
                        "AENEAS_BIN_DIR": str(env_aeneas),
                        "AENEAS_LEAN_DIR": "",
                        "CHARON_RUST_TOOLCHAIN_DIR": str(env_rust),
                        "FUCHSIA_DIR": str(prebuilt_fuchsia),
                    },
                    clear=False,
                ):
                    cfg_cli = extraction.ToolchainConfig.resolve(
                        lean_bin_dir=str(cli_lean),
                        aeneas_bin_dir=str(cli_aeneas),
                        charon_rust_toolchain_dir=str(cli_rust),
                    )
                    self.assertIsNotNone(cfg_cli)
                    assert cfg_cli is not None
                    self.assertEqual(cfg_cli.lean_bin_dir, cli_lean.resolve())
                    self.assertEqual(
                        cfg_cli.aeneas_bin_dir, cli_aeneas.resolve()
                    )

                    # Tier 2: Env vars beat in-tree prebuilts.
                    cfg_env = extraction.ToolchainConfig.resolve()
                    self.assertIsNotNone(cfg_env)
                    assert cfg_env is not None
                    self.assertEqual(cfg_env.lean_bin_dir, env_lean.resolve())
                    self.assertEqual(
                        cfg_env.aeneas_bin_dir, env_aeneas.resolve()
                    )

                # Tier 3: In-tree unified prebuilt when CLI and env vars are unset.
                with mock.patch.dict(
                    os.environ,
                    {
                        "LEAN_BIN_DIR": "",
                        "AENEAS_BIN_DIR": "",
                        "AENEAS_LEAN_DIR": "",
                        "CHARON_RUST_TOOLCHAIN_DIR": "",
                        "FUCHSIA_DIR": str(prebuilt_fuchsia),
                    },
                    clear=False,
                ):
                    cfg_prebuilt = extraction.ToolchainConfig.resolve()
                    self.assertIsNotNone(cfg_prebuilt)
                    assert cfg_prebuilt is not None
                    self.assertEqual(
                        cfg_prebuilt.lean_bin_dir,
                        (aeneas_prebuilt / "lean" / "bin").resolve(),
                    )
                    self.assertEqual(
                        cfg_prebuilt.aeneas_bin_dir, aeneas_prebuilt.resolve()
                    )
                    self.assertEqual(
                        cfg_prebuilt.aeneas_lean_dir,
                        (aeneas_prebuilt / "backends" / "lean").resolve(),
                    )
                    self.assertEqual(
                        cfg_prebuilt.charon_rust_toolchain_dir,
                        (aeneas_prebuilt / "rust-toolchain").resolve(),
                    )

    def test_toolchain_config_resolve_split_in_tree_prebuilts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            aeneas_root = (
                fuchsia_dir
                / "prebuilt"
                / "third_party"
                / "aeneas"
                / "linux-x64"
            )
            lean4_root = (
                fuchsia_dir / "prebuilt" / "third_party" / "lean4" / "linux-x64"
            )
            (lean4_root / "bin").mkdir(parents=True)
            (aeneas_root / "bin").mkdir(parents=True)
            (aeneas_root / "backends" / "lean").mkdir(parents=True)
            (aeneas_root / "rust-toolchain").mkdir(parents=True)
            (lean4_root / "bin" / "lean").write_text("")
            (lean4_root / "bin" / "lake").write_text("")
            (aeneas_root / "bin" / "aeneas").write_text("")
            (aeneas_root / "bin" / "charon").write_text("")
            (aeneas_root / "bin" / "charon-driver").write_text("")

            with (
                mock.patch.object(
                    extraction, "_host_platform", return_value="linux-x64"
                ),
                mock.patch.dict(
                    os.environ,
                    {
                        "LEAN_BIN_DIR": "",
                        "AENEAS_BIN_DIR": "",
                        "AENEAS_LEAN_DIR": "",
                        "CHARON_RUST_TOOLCHAIN_DIR": "",
                        "FUCHSIA_DIR": str(fuchsia_dir),
                    },
                    clear=False,
                ),
            ):
                cfg = extraction.ToolchainConfig.resolve()
                self.assertIsNotNone(cfg)
                assert cfg is not None
                self.assertEqual(
                    cfg.lean_bin_dir, (lean4_root / "bin").resolve()
                )
                self.assertEqual(cfg.aeneas_bin_dir, aeneas_root.resolve())

    def test_toolchain_config_resolve_fails_fast_on_partial_or_invalid_explicit(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            # Populate a valid in-tree prebuilt to prove partial explicit config
            # never silently falls back to prebuilts.
            aeneas_prebuilt = (
                root / "prebuilt" / "third_party" / "aeneas" / "linux-x64"
            )
            (aeneas_prebuilt / "lean" / "bin").mkdir(parents=True)
            (aeneas_prebuilt / "bin").mkdir(parents=True)
            (aeneas_prebuilt / "backends" / "lean").mkdir(parents=True)
            (aeneas_prebuilt / "rust-toolchain").mkdir(parents=True)
            (aeneas_prebuilt / "lean" / "bin" / "lean").write_text("")
            (aeneas_prebuilt / "lean" / "bin" / "lake").write_text("")
            (aeneas_prebuilt / "bin" / "aeneas").write_text("")
            (aeneas_prebuilt / "bin" / "charon").write_text("")
            (aeneas_prebuilt / "bin" / "charon-driver").write_text("")

            clean_env = {
                "LEAN_BIN_DIR": "",
                "AENEAS_BIN_DIR": "",
                "AENEAS_LEAN_DIR": "",
                "CHARON_RUST_TOOLCHAIN_DIR": "",
                "FUCHSIA_DIR": str(root),
            }
            with (
                mock.patch.object(
                    extraction, "_host_platform", return_value="linux-x64"
                ),
                mock.patch.dict(os.environ, clean_env, clear=False),
            ):
                # Partial CLI flag fails fast.
                with self.assertRaisesRegex(
                    ValueError, "Incomplete verification toolchain"
                ):
                    extraction.ToolchainConfig.resolve(
                        lean_bin_dir=str(aeneas_prebuilt / "lean" / "bin")
                    )

                # Partial env var fails fast (even AENEAS_LEAN_DIR alone).
                with mock.patch.dict(
                    os.environ,
                    {
                        "AENEAS_LEAN_DIR": str(
                            aeneas_prebuilt / "backends" / "lean"
                        )
                    },
                    clear=False,
                ):
                    with self.assertRaisesRegex(
                        ValueError, "Incomplete verification toolchain"
                    ):
                        extraction.ToolchainConfig.resolve()

                # Invalid explicit rust dir fails fast.
                with self.assertRaisesRegex(
                    ValueError, "Charon Rust toolchain directory does not exist"
                ):
                    extraction.ToolchainConfig.resolve(
                        lean_bin_dir=str(aeneas_prebuilt / "lean" / "bin"),
                        aeneas_bin_dir=str(aeneas_prebuilt),
                        charon_rust_toolchain_dir=str(
                            root / "nonexistent_rust"
                        ),
                    )

    def test_stage_lake_overlay_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            lakefile = root / "lakefile.lean"
            assumptions = root / "Assumptions.lean"
            spec = root / "Spec.lean"
            contract = root / "Contract.lean"
            proof = root / "proof" / "Proof.lean"
            sub_proof = root / "proof" / "Proof" / "LoopLemmas.lean"
            extracted = root / "EbpfCore.lean"
            aeneas_lean = root / "aeneas_lean"

            proof.parent.mkdir(parents=True)
            sub_proof.parent.mkdir(parents=True)
            lakefile.write_text("-- lakefile\n")
            assumptions.write_text("-- assumptions\n")
            spec.write_text("-- spec\n")
            contract.write_text("-- contract\n")
            proof.write_text("-- proof\n")
            sub_proof.write_text("-- loop lemmas\n")
            extracted.write_text("namespace ebpf_core\ndef x : Nat := 1\n")

            (aeneas_lean / "Aeneas").mkdir(parents=True)
            (aeneas_lean / "Aeneas.lean").write_text("-- Aeneas\n")
            (aeneas_lean / ".lake" / "packages").mkdir(parents=True)
            (aeneas_lean / ".lake" / "build").mkdir(parents=True)
            (aeneas_lean / ".lake" / "build" / "placeholder.olean").write_text(
                "olean"
            )

            overlay = root / "overlay"
            extraction.stage_lake_overlay_files(
                overlay_dir=overlay,
                lakefile_path=lakefile,
                assumptions_path=assumptions,
                spec_path=spec,
                contract_path=contract,
                proof_paths=[proof, sub_proof],
                extracted_lean_source=extracted,
                aeneas_lean_dir=aeneas_lean,
            )

            self.assertTrue((overlay / "proof" / "Extracted.lean").is_file())
            self.assertTrue((overlay / "spec" / "Assumptions.lean").is_file())
            self.assertTrue((overlay / "spec" / "Spec.lean").is_file())
            self.assertTrue((overlay / "spec" / "Contract.lean").is_file())
            self.assertTrue((overlay / "proof" / "Proof.lean").is_file())
            self.assertTrue(
                (overlay / "proof" / "Proof" / "LoopLemmas.lean").is_file()
            )
            self.assertTrue((overlay / "Aeneas.lean").is_symlink())
            self.assertTrue((overlay / ".lake" / "packages").is_symlink())
            self.assertFalse((overlay / ".lake" / "build").is_symlink())
            self.assertTrue(
                (overlay / ".lake" / "build" / "placeholder.olean").is_file()
            )

    def test_prepare_lake_overlay_passes_charon_sysroot_before_separator(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            lib_rs = root / "lib.rs"
            lakefile = root / "lakefile.lean"
            assumptions = root / "Assumptions.lean"
            spec = root / "Spec.lean"
            contract = root / "Contract.lean"
            proof = root / "Proof.lean"
            for p in (lib_rs, lakefile, assumptions, spec, contract, proof):
                p.write_text("-- placeholder\n")

            toolchains = extraction.ToolchainConfig(
                lean_bin_dir=root / "lean_bin",
                aeneas_bin_dir=root / "aeneas",
                aeneas_lean_dir=root / "aeneas" / "backends" / "lean",
                charon_rust_toolchain_dir=root / "rust",
            )
            toolchains.aeneas_lean_dir.mkdir(parents=True)
            workdir = root / "workdir"
            workdir.mkdir()

            def fake_run(
                cmd: list[str],
                cwd: pathlib.Path,
                env: dict[str, str],
                check: bool,
            ) -> None:
                del cwd, env, check
                if "aeneas" in pathlib.Path(cmd[0]).name:
                    (workdir / "extracted" / "EbpfCore.lean").write_text(
                        "namespace ebpf_core\n"
                    )

            with mock.patch(
                "extraction.subprocess.run", side_effect=fake_run
            ) as mock_run:
                extraction.prepare_lake_overlay(
                    workdir=workdir,
                    crate_name="ebpf_core",
                    rust_edition="2024",
                    crate_srcs=[lib_rs],
                    lakefile_path=lakefile,
                    assumptions_path=assumptions,
                    spec_path=spec,
                    contract_path=contract,
                    proof_paths=[proof],
                    toolchains=toolchains,
                    charon_excludes=["core::fmt"],
                    charon_extra_args=[],
                    aeneas_max_recdepth=8192,
                    aeneas_extra_args=[],
                    extracted_lean_name="EbpfCore.lean",
                )
                charon_cmd = mock_run.call_args_list[0].args[0]
                sep_idx = charon_cmd.index("--")
                sysroot_idx = charon_cmd.index("--sysroot")
                self.assertLess(sysroot_idx, sep_idx)
                self.assertEqual(charon_cmd[sysroot_idx + 1], "default")

    def test_prepare_lake_overlay_raises_without_lib_rs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            other_rs = root / "other.rs"
            lakefile = root / "lakefile.lean"
            assumptions = root / "Assumptions.lean"
            spec = root / "Spec.lean"
            contract = root / "Contract.lean"
            proof = root / "Proof.lean"
            for p in (other_rs, lakefile, assumptions, spec, contract, proof):
                p.write_text("-- placeholder\n")

            toolchains = extraction.ToolchainConfig(
                lean_bin_dir=root / "lean_bin",
                aeneas_bin_dir=root / "aeneas",
                aeneas_lean_dir=root / "aeneas" / "backends" / "lean",
                charon_rust_toolchain_dir=root / "rust",
            )
            workdir = root / "workdir"
            workdir.mkdir()

            with self.assertRaisesRegex(
                ValueError, "No `lib.rs` found in crate sources"
            ):
                extraction.prepare_lake_overlay(
                    workdir=workdir,
                    crate_name="ebpf_core",
                    rust_edition="2024",
                    crate_srcs=[other_rs],
                    lakefile_path=lakefile,
                    assumptions_path=assumptions,
                    spec_path=spec,
                    contract_path=contract,
                    proof_paths=[proof],
                    toolchains=toolchains,
                    charon_excludes=[],
                    charon_extra_args=[],
                    aeneas_max_recdepth=8192,
                    aeneas_extra_args=[],
                    extracted_lean_name="EbpfCore.lean",
                )


if __name__ == "__main__":
    unittest.main()
