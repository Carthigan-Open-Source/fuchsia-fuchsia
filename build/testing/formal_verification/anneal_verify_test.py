#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit and smoke tests for `anneal_verify.py`."""

import contextlib
import io
import json
import os
import pathlib
import stat
import subprocess
import tempfile
import unittest
from typing import Any
from unittest import mock

import anneal_verify


def _make_executable(path: pathlib.Path, content: str = "#!/bin/sh\n") -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(path.stat().st_mode | stat.S_IXUSR)


def _isolated_env(root: pathlib.Path, **overrides: str) -> dict[str, str]:
    """Returns an environment that hides any host-installed Anneal toolchain."""
    empty_bin = root / "empty-bin"
    empty_bin.mkdir(parents=True, exist_ok=True)
    env = {
        "PATH": str(empty_bin),
        "HOME": str(root / "home"),
        "ELAN_HOME": "",
        "RUSTUP_HOME": "",
        "CARGO_ANNEAL_BIN": "",
        "ANNEAL_CARGO_ANNEAL_BIN": "",
        "ANNEAL_CAPTURE_BIN": "",
        "ANNEAL_RUST_SYSROOT": "",
        "ANNEAL_LEAN_BIN_DIR": "",
        "ANNEAL_ALLOW_UNPINNED_LEAN": "",
        "LEAN_BIN_DIR": "",
        "SWARMING_TASK_ID": "",
        "LUCI_CONTEXT": "",
        "TEST_OUTPUT_SUMMARY_PATH": "",
        "FUCHSIA_FX_TEST_RUN": "",
        "TEST_UNDECLARED_OUTPUTS_DIR": "",
        "TEST_TMPDIR": "",
        "XDG_CACHE_HOME": "",
        "ANNEAL_OLEAN_CACHE_DIR": "",
    }
    env.update(overrides)
    return env


def _passing_receipt(tainted: bool = False) -> dict[str, Any]:
    receipt: dict[str, Any] = {
        "schema_version": 3,
        "status": (
            "tainted_selected_unit_verified"
            if tainted
            else "selected_unit_verified"
        ),
        "taint_reasons": ["unpinned_lean"] if tainted else [],
        "elaboration_sandbox": "linux_bwrap",
        "experimental": True,
        "candidate_features": ["mir_ast", "mir_semantics"],
        "spec_warnings": [],
        "audit": {
            "replay": True,
            "exactType": True,
            "sorryDeclarations": [],
            "axioms": ["Classical.choice", "Quot.sound", "propext"],
        },
        "census": [
            {
                "def_id": 0,
                "path": "ebpf_core::api::apply_endianness",
                "kind": "fn",
                "has_body": True,
                "selected": True,
                "required": True,
            }
        ],
    }
    if tainted:
        receipt["unpinned_lean"] = {"observed_version": "4.36.0"}
    return receipt


class VerifyTest(unittest.TestCase):
    def _create_fake_toolchains(
        self, root: pathlib.Path
    ) -> tuple[pathlib.Path, pathlib.Path, pathlib.Path, pathlib.Path]:
        cargo_anneal = root / "tools" / "cargo-anneal"
        capture = root / "tools" / "anneal-rustc-capture"
        sysroot = root / "tools" / "rust"
        rustc = sysroot / "bin" / "rustc"
        lean = root / "tools" / "lean" / "bin" / "lean"
        for binary in (cargo_anneal, capture, rustc, lean):
            _make_executable(binary)
        return cargo_anneal, capture, sysroot, lean

    def _create_suite(
        self, root: pathlib.Path
    ) -> tuple[list[pathlib.Path], list[str], list[str]]:
        lib_rs = root / "crate" / "src" / "lib.rs"
        api_rs = root / "crate" / "src" / "api.rs"
        spec_lean = root / "suite" / "spec" / "Spec.lean"
        endian_lean = root / "suite" / "spec" / "Endianness.lean"
        proof_lean = root / "suite" / "proof" / "Proof.lean"
        helper_lean = root / "suite" / "proof" / "Helper" / "SymExec.lean"
        for path in (
            lib_rs,
            api_rs,
            spec_lean,
            endian_lean,
            proof_lean,
            helper_lean,
        ):
            path.parent.mkdir(parents=True, exist_ok=True)
            path.write_text("// placeholder\n", encoding="utf-8")
        return (
            [api_rs, lib_rs],
            [f"Spec={spec_lean}", f"Endianness={endian_lean}"],
            [f"Proof={proof_lean}", f"Helper.SymExec={helper_lean}"],
        )

    def _base_argv(
        self,
        crate_srcs: list[pathlib.Path],
        spec_files: list[str],
        proof_files: list[str],
        cargo_anneal: pathlib.Path,
        capture: pathlib.Path,
        sysroot: pathlib.Path,
        lean: pathlib.Path,
    ) -> list[str]:
        argv = [
            "--crate-name",
            "ebpf_core",
            "--edition",
            "2024",
            "--cargo-anneal",
            str(cargo_anneal),
            "--capture",
            str(capture),
            "--sysroot",
            str(sysroot),
            "--lean",
            str(lean),
        ]
        for src in crate_srcs:
            argv.extend(["--crate-src", str(src)])
        for spec in spec_files:
            argv.extend(["--spec-file", spec])
        for proof in proof_files:
            argv.extend(["--proof-file", proof])
        return argv

    def test_cargo_anneal_bin_env_override_and_smoke(self) -> None:
        """Verifies `CARGO_ANNEAL_BIN` env resolution and, when configured, runs smoke checks."""
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            env_patch = {
                "CARGO_ANNEAL_BIN": str(cargo_anneal),
                "ANNEAL_CARGO_ANNEAL_BIN": "",
                "ANNEAL_CAPTURE_BIN": str(capture),
                "ANNEAL_RUST_SYSROOT": str(sysroot),
                "ANNEAL_LEAN_BIN_DIR": str(lean.parent),
            }
            with mock.patch.dict(os.environ, env_patch, clear=False):
                cfg = anneal_verify.ToolchainConfig.resolve()
            self.assertEqual(cfg.cargo_anneal_bin, cargo_anneal)

        env_bin = os.environ.get("CARGO_ANNEAL_BIN") or os.environ.get(
            "ANNEAL_CARGO_ANNEAL_BIN"
        )
        if env_bin:
            cargo_anneal = anneal_verify._resolve_logical_path(env_bin)
            self.assertTrue(
                cargo_anneal.is_file(),
                f"Expected cargo-anneal binary at {cargo_anneal}",
            )
            version_proc = subprocess.run(
                [str(cargo_anneal), "--version"],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertIn("cargo-anneal", version_proc.stdout)

            help_proc = subprocess.run(
                [str(cargo_anneal), "verify", "rustc", "--help"],
                check=True,
                capture_output=True,
                text=True,
            )
            self.assertIn("--spec-file", help_proc.stdout)
            self.assertIn("--allow-unpinned-lean", help_proc.stdout)

    def test_fails_closed_when_toolchains_missing(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            env_patch = _isolated_env(root)
            crate_srcs, spec_files, proof_files = self._create_suite(root)
            argv = [
                "--crate-name",
                "ebpf_core",
                "--edition",
                "2024",
                "--crate-src",
                str(crate_srcs[0]),
                "--crate-src",
                str(crate_srcs[1]),
                "--spec-file",
                spec_files[0],
                "--proof-file",
                proof_files[0],
            ]
            with mock.patch.dict(os.environ, env_patch, clear=False):
                with self.assertRaisesRegex(
                    ValueError, "Missing required Anneal verification toolchain"
                ):
                    anneal_verify.main(argv)

    def test_rustc_derives_sysroot_lexically_without_dereferencing_symlinks(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cas_dir = root / "cas"
            real_cargo_anneal = cas_dir / "obj_cargo_anneal"
            real_capture = cas_dir / "obj_capture"
            real_rustc = cas_dir / "obj_rustc"
            real_lean = cas_dir / "obj_lean"
            for binary in (
                real_cargo_anneal,
                real_capture,
                real_rustc,
                real_lean,
            ):
                _make_executable(binary)

            # Build a Bazel-like symlink forest where `rust/bin/rustc` is a
            # symlink to an unrelated CAS path.
            forest = root / "runfiles" / "_main"
            cargo_link = forest / "test_data" / "cargo-anneal"
            capture_link = forest / "prebuilt" / "bin" / "anneal-rustc-capture"
            rustc_link = forest / "prebuilt" / "rust" / "bin" / "rustc"
            lean_link = forest / "prebuilt" / "lean" / "bin" / "lean"
            for link, target in (
                (cargo_link, real_cargo_anneal),
                (capture_link, real_capture),
                (rustc_link, real_rustc),
                (lean_link, real_lean),
            ):
                link.parent.mkdir(parents=True, exist_ok=True)
                link.symlink_to(target)

            cfg = anneal_verify.ToolchainConfig.resolve(
                cargo_anneal=str(cargo_link),
                capture=str(capture_link),
                rustc=str(rustc_link),
                lean=str(lean_link),
            )
            self.assertEqual(cfg.rust_sysroot, forest / "prebuilt" / "rust")
            self.assertEqual(cfg.cargo_anneal_bin, cargo_link)
            self.assertEqual(cfg.capture_bin, capture_link)
            self.assertEqual(cfg.lean_bin, lean_link)

    def test_select_crate_root_default_and_failures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            a_rs = root / "a.rs"
            lib1 = root / "src" / "lib.rs"
            lib2 = root / "other" / "lib.rs"
            for p in (a_rs, lib1, lib2):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("", encoding="utf-8")

            chosen, extras = anneal_verify.select_crate_root([a_rs, lib1])
            self.assertEqual(chosen, lib1)
            self.assertEqual(extras, [a_rs])

            with self.assertRaisesRegex(ValueError, "no `lib.rs`"):
                anneal_verify.select_crate_root([a_rs])

            with self.assertRaisesRegex(ValueError, "multiple `lib.rs`"):
                anneal_verify.select_crate_root([lib1, lib2])

            explicit, explicit_extras = anneal_verify.select_crate_root(
                [lib1, lib2], explicit_root=lib2
            )
            self.assertEqual(explicit, lib2)
            self.assertEqual(explicit_extras, [lib1])

    def test_parse_module_file_args_validates_syntax_collisions_and_symlinks(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cas_spec = root / "cas" / "spec_obj"
            cas_proof = root / "cas" / "proof_obj"
            for p in (cas_spec, cas_proof):
                p.parent.mkdir(parents=True, exist_ok=True)
                p.write_text("-- lean\n", encoding="utf-8")

            spec_link = root / "runfiles" / "spec" / "Spec.lean"
            proof_link = root / "runfiles" / "proof" / "Sub" / "Proof.lean"
            spec_link.parent.mkdir(parents=True, exist_ok=True)
            proof_link.parent.mkdir(parents=True, exist_ok=True)
            spec_link.symlink_to(cas_spec)
            proof_link.symlink_to(cas_proof)

            specs, proofs = anneal_verify.parse_module_file_args(
                [f"Spec={spec_link}"], [f"Sub.Proof={proof_link}"]
            )
            self.assertEqual(specs, [("Spec", spec_link)])
            self.assertEqual(proofs, [("Sub.Proof", proof_link)])

            with self.assertRaisesRegex(ValueError, "Expected `MOD=PATH`"):
                anneal_verify.parse_module_file_args(
                    [str(spec_link)], [f"Proof={proof_link}"]
                )

            with self.assertRaisesRegex(ValueError, "Invalid Lean module name"):
                anneal_verify.parse_module_file_args(
                    [f"Bad-Mod={spec_link}"], [f"Proof={proof_link}"]
                )

            with self.assertRaisesRegex(ValueError, "collision for `Spec`"):
                anneal_verify.parse_module_file_args(
                    [f"Spec={spec_link}"], [f"Spec={proof_link}"]
                )

    def test_validate_receipt_pinned_and_tainted_contracts(self) -> None:
        pinned_crate = _passing_receipt(tainted=False)
        pinned_crate["status"] = "crate_verified"
        anneal_verify.validate_receipt(
            pinned_crate, selected=False, allow_unpinned_lean=False
        )

        pinned_selected = _passing_receipt(tainted=False)
        pinned_selected["elaboration_sandbox"] = "linux_landlock_seccomp"
        anneal_verify.validate_receipt(
            pinned_selected, selected=True, allow_unpinned_lean=False
        )

        tainted_selected = _passing_receipt(tainted=True)
        anneal_verify.validate_receipt(
            tainted_selected, selected=True, allow_unpinned_lean=True
        )

        # Reject tainted receipt when pinned was requested.
        with self.assertRaisesRegex(
            ValueError, "Unexpected Anneal receipt status"
        ):
            anneal_verify.validate_receipt(
                tainted_selected, selected=True, allow_unpinned_lean=False
            )

        # Reject pinned receipt when tainted was requested.
        with self.assertRaisesRegex(
            ValueError, "Unexpected Anneal receipt status"
        ):
            anneal_verify.validate_receipt(
                pinned_selected, selected=True, allow_unpinned_lean=True
            )

        # Reject schema version mismatch (including legacy schema v2).
        bad_schema = dict(pinned_crate, schema_version=2)
        with self.assertRaisesRegex(ValueError, "schema_version"):
            anneal_verify.validate_receipt(
                bad_schema, selected=False, allow_unpinned_lean=False
            )

        # Reject wrong taint_reasons.
        no_taint: list[str] = []
        bad_taint = dict(tainted_selected, taint_reasons=no_taint)
        with self.assertRaisesRegex(ValueError, "taint_reasons"):
            anneal_verify.validate_receipt(
                bad_taint, selected=True, allow_unpinned_lean=True
            )

        # Reject unsandboxed or missing elaboration_sandbox.
        unsandboxed = dict(pinned_crate, elaboration_sandbox="none")
        with self.assertRaisesRegex(ValueError, "elaboration_sandbox"):
            anneal_verify.validate_receipt(
                unsandboxed, selected=False, allow_unpinned_lean=False
            )

        missing_sandbox = dict(pinned_crate)
        del missing_sandbox["elaboration_sandbox"]
        with self.assertRaisesRegex(ValueError, "elaboration_sandbox"):
            anneal_verify.validate_receipt(
                missing_sandbox, selected=False, allow_unpinned_lean=False
            )

    def test_cq_run_uses_undeclared_outputs_cleans_child_only_and_no_export(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            crate_srcs, spec_files, proof_files = self._create_suite(root)
            outputs_dir = root / "undeclared_outputs"
            outputs_dir.mkdir()
            sibling = outputs_dir / "keep_me.txt"
            sibling.write_text("preserve", encoding="utf-8")
            stale_child = outputs_dir / "anneal-artifacts"
            stale_child.mkdir()
            (stale_child / "old.json").write_text("{}", encoding="utf-8")

            argv = self._base_argv(
                crate_srcs,
                spec_files,
                proof_files,
                cargo_anneal,
                capture,
                sysroot,
                lean,
            ) + [
                "--allow-unpinned-lean",
                "--cfg",
                'feature="foo"',
                "--select",
                "api::apply_endianness",
            ]

            captured_cmds: list[list[str]] = []

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                captured_cmds.append(cmd)
                artifacts_idx = cmd.index("--artifacts") + 1
                artifacts_path = pathlib.Path(cmd[artifacts_idx])
                # anneal_verify.py must delete stale anneal-artifacts before invoking.
                self.assertFalse(artifacts_path.exists())
                artifacts_path.mkdir()
                receipt = _passing_receipt(tainted=True)
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps(receipt), stderr=""
                )

            with (
                mock.patch.dict(
                    os.environ,
                    {"TEST_UNDECLARED_OUTPUTS_DIR": str(outputs_dir)},
                    clear=False,
                ),
                mock.patch.object(subprocess, "run", side_effect=fake_run),
            ):
                rc = anneal_verify.main(argv)

            self.assertEqual(rc, 0)
            self.assertTrue(sibling.is_file())
            self.assertEqual(len(captured_cmds), 1)
            cmd = captured_cmds[0]
            self.assertNotIn("--export-lean-lib", cmd)
            self.assertIn("--allow-unpinned-lean", cmd)
            self.assertIn("--cfg", cmd)
            self.assertIn('feature="foo"', cmd)
            self.assertIn("--select", cmd)
            self.assertIn("api::apply_endianness", cmd)
            format_idx = cmd.index("--format")
            self.assertEqual(cmd[format_idx + 1], "json")

    def test_keep_workdir_exports_lean_lib_and_prints_lean_path_on_proof_failed(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            crate_srcs, spec_files, proof_files = self._create_suite(root)
            workdir = root / "workdir"
            argv = self._base_argv(
                crate_srcs,
                spec_files,
                proof_files,
                cargo_anneal,
                capture,
                sysroot,
                lean,
            ) + ["--keep-workdir", str(workdir)]

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                if cmd == [str(lean), "--print-libdir"]:
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout="/resolved/lean/lib/lean\n", stderr=""
                    )
                self.assertIn("--export-lean-lib", cmd)
                artifacts_path = pathlib.Path(cmd[cmd.index("--artifacts") + 1])
                (artifacts_path / "lean-lib").mkdir(parents=True)
                failure_receipt: dict[str, object] = {
                    "schema_version": 3,
                    "taint_reasons": [],
                    "status": "proof_failed",
                    "phase": "proof",
                    "detail": "unsolved goals",
                }
                return subprocess.CompletedProcess(
                    cmd, 1, stdout=json.dumps(failure_receipt), stderr=""
                )

            stdout_buf = io.StringIO()
            with (
                mock.patch.object(subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stdout(stdout_buf),
            ):
                with self.assertRaisesRegex(
                    RuntimeError, "status='proof_failed'"
                ):
                    anneal_verify.main(argv)

            expected_export = workdir / "anneal-artifacts" / "lean-lib"
            self.assertIn(
                f"LEAN_PATH={expected_export}:/resolved/lean/lib/lean",
                stdout_buf.getvalue(),
            )

    def test_non_executable_sysroot_rustc_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            rustc = sysroot / "bin" / "rustc"
            rustc.chmod(stat.S_IRUSR | stat.S_IWUSR)

            with self.assertRaisesRegex(
                ValueError, "rustc binary in sysroot is not executable"
            ):
                anneal_verify.ToolchainConfig.resolve(
                    cargo_anneal=str(cargo_anneal),
                    capture=str(capture),
                    sysroot=str(sysroot),
                    lean=str(lean),
                )

    def test_keep_workdir_libdir_error_does_not_mask_cargo_anneal_failure(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            crate_srcs, spec_files, proof_files = self._create_suite(root)
            workdir = root / "workdir"
            argv = self._base_argv(
                crate_srcs,
                spec_files,
                proof_files,
                cargo_anneal,
                capture,
                sysroot,
                lean,
            ) + ["--keep-workdir", str(workdir)]

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                if cmd == [str(lean), "--print-libdir"]:
                    raise subprocess.CalledProcessError(
                        1, cmd, stderr="lean --print-libdir failed"
                    )
                artifacts_path = pathlib.Path(cmd[cmd.index("--artifacts") + 1])
                (artifacts_path / "lean-lib").mkdir(parents=True)
                failure_receipt: dict[str, object] = {
                    "schema_version": 3,
                    "taint_reasons": [],
                    "status": "proof_failed",
                    "phase": "proof",
                    "detail": "unsolved goals",
                }
                return subprocess.CompletedProcess(
                    cmd,
                    1,
                    stdout=json.dumps(failure_receipt),
                    stderr="lean diagnostic line\n",
                )

            stderr_buf = io.StringIO()
            with (
                mock.patch.object(subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stderr(stderr_buf),
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    anneal_verify.main(argv)

            err_msg = str(ctx.exception)
            self.assertIn("status='proof_failed'", err_msg)
            self.assertIn("unsolved goals", err_msg)
            self.assertIn("lean diagnostic line", err_msg)
            stderr_out = stderr_buf.getvalue()
            self.assertIn(
                "Warning: failed to compute exported LEAN_PATH", stderr_out
            )
            self.assertIn("lean diagnostic line", stderr_out)

    def test_failure_receipt_preserves_stderr_diagnostics(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            crate_srcs, spec_files, proof_files = self._create_suite(root)
            argv = self._base_argv(
                crate_srcs,
                spec_files,
                proof_files,
                cargo_anneal,
                capture,
                sysroot,
                lean,
            )

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                failure_receipt: dict[str, object] = {
                    "schema_version": 3,
                    "taint_reasons": [],
                    "status": "capture_failed",
                    "phase": "capture",
                    "detail": "rustc exited with status 1",
                }
                return subprocess.CompletedProcess(
                    cmd,
                    1,
                    stdout=json.dumps(failure_receipt),
                    stderr="error[E0425]: cannot find value `x`",
                )

            stderr_buf = io.StringIO()
            with (
                mock.patch.object(subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stderr(stderr_buf),
            ):
                with self.assertRaises(RuntimeError) as ctx:
                    anneal_verify.main(argv)

            self.assertIn("status='capture_failed'", str(ctx.exception))
            self.assertIn(
                "error[E0425]: cannot find value `x`", str(ctx.exception)
            )
            self.assertEqual(
                stderr_buf.getvalue(), "error[E0425]: cannot find value `x`\n"
            )

    def _suite_argv(self, root: pathlib.Path) -> list[str]:
        crate_srcs, spec_files, proof_files = self._create_suite(root)
        argv = ["--crate-name", "ebpf_core", "--edition", "2024"]
        for src in crate_srcs:
            argv.extend(["--crate-src", str(src)])
        for spec in spec_files:
            argv.extend(["--spec-file", spec])
        for proof in proof_files:
            argv.extend(["--proof-file", proof])
        return argv + ["--select", "api::apply_endianness"]

    def test_skips_when_unconfigured_locally_and_passes_on_ci(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._suite_argv(root) + ["--if-toolchains-present"]
            cases: tuple[tuple[dict[str, str], int], ...] = (
                ({}, 77),
                ({"SWARMING_TASK_ID": "1"}, 0),
                ({"LUCI_CONTEXT": "/ctx"}, 0),
                ({"SWARMING_TASK_ID": "1", "FUCHSIA_FX_TEST_RUN": "1"}, 77),
            )
            for overrides, expected in cases:
                with (
                    self.subTest(overrides=overrides),
                    mock.patch.dict(
                        os.environ,
                        _isolated_env(root, **overrides),
                        clear=False,
                    ),
                    mock.patch.object(
                        subprocess, "run", side_effect=AssertionError("ran")
                    ),
                    contextlib.redirect_stdout(io.StringIO()) as out,
                ):
                    self.assertEqual(anneal_verify.main(argv), expected)
                self.assertIn("SKIPPED", out.getvalue())

    def test_lean_bin_dir_is_not_an_anneal_toolchain(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            other_lean = root / "other-lean" / "bin" / "lean"
            _make_executable(other_lean)
            env = _isolated_env(root, LEAN_BIN_DIR=str(other_lean.parent))
            with mock.patch.dict(os.environ, env, clear=False):
                self.assertIsNone(
                    anneal_verify.ToolchainConfig.resolve_if_configured()
                )

    def test_partial_configuration_fails_closed_with_if_toolchains_present(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._suite_argv(root) + ["--if-toolchains-present"]
            lean = root / "lean" / "bin" / "lean"
            _make_executable(lean)
            env = _isolated_env(root, ANNEAL_LEAN_BIN_DIR=str(lean.parent))
            with mock.patch.dict(os.environ, env, clear=False):
                with self.assertRaisesRegex(
                    ValueError, "Missing required Anneal verification toolchain"
                ):
                    anneal_verify.main(argv)

    def test_static_checks_reject_forbidden_constructs_when_skipping(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            argv = self._suite_argv(root) + ["--if-toolchains-present"]
            proof = root / "suite" / "proof" / "Proof.lean"
            env = _isolated_env(root)
            proof.write_text(
                "-- sorry in a comment\n/- nested /- sorry -/ -/\n"
                'def s : String := "sorry"\n',
                encoding="utf-8",
            )
            with (
                mock.patch.dict(os.environ, env, clear=False),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(anneal_verify.main(argv), 77)
            # A qualified name that merely ends in a forbidden word is fine.
            proof.write_text("def x := Foo.sorry\n", encoding="utf-8")
            with (
                mock.patch.dict(os.environ, env, clear=False),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(anneal_verify.main(argv), 77)
            rejected: tuple[tuple[str, str], ...] = (
                ("theorem t : True := by sorry\n", "sorry"),
                ("theorem t : True := by admit\n", "admit"),
                ("axiom a : False\n", "axiom"),
                ("theorem t : True := by native_decide\n", "native_decide"),
                ("theorem t : True := sorryAx _\n", "sorryAx"),
                # Removing a comment must not glue its neighbors together.
                ("theorem t : False := by sorry/- -/trivial\n", "sorry"),
            )
            for source, construct in rejected:
                with self.subTest(source=source):
                    proof.write_text(source, encoding="utf-8")
                    with mock.patch.dict(os.environ, env, clear=False):
                        with self.assertRaisesRegex(
                            ValueError, f"`{construct}`"
                        ):
                            anneal_verify.main(argv)

    def test_defaults_to_package_layout_and_pinned_elan_lean(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            package = root / "anneal-pkg"
            for name in ("cargo-anneal", "anneal-rustc-capture", "rustc"):
                _make_executable(package / "bin" / name)
            lean = (
                root
                / "home"
                / ".elan"
                / "toolchains"
                / "leanprover--lean4---v4.35.0"
                / "bin"
                / "lean"
            )
            _make_executable(lean)
            env = _isolated_env(root, PATH=str(package / "bin"))
            with mock.patch.dict(os.environ, env, clear=False):
                cfg = anneal_verify.ToolchainConfig.resolve_if_configured()
            assert cfg is not None
            self.assertEqual(
                cfg.cargo_anneal_bin, package / "bin" / "cargo-anneal"
            )
            self.assertEqual(
                cfg.capture_bin, package / "bin" / "anneal-rustc-capture"
            )
            self.assertEqual(cfg.rust_sysroot, package)
            self.assertEqual(cfg.lean_bin, lean)

    def test_defaults_to_rustup_pinned_sysroot_for_source_builds(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            target = root / "target" / "debug"
            for name in ("cargo-anneal", "anneal-rustc-capture"):
                _make_executable(target / name)
            sysroot = (
                root
                / "home"
                / ".rustup"
                / "toolchains"
                / "nightly-2026-05-31-x86_64-unknown-linux-gnu"
            )
            _make_executable(sysroot / "bin" / "rustc")
            lean = root / "lean" / "bin" / "lean"
            _make_executable(lean)
            env = _isolated_env(
                root,
                CARGO_ANNEAL_BIN=str(target / "cargo-anneal"),
                ANNEAL_LEAN_BIN_DIR=str(lean.parent),
            )
            with mock.patch.dict(os.environ, env, clear=False):
                cfg = anneal_verify.ToolchainConfig.resolve()
            assert cfg is not None
            self.assertEqual(cfg.capture_bin, target / "anneal-rustc-capture")
            self.assertEqual(cfg.rust_sysroot, sysroot)
            self.assertEqual(cfg.lean_bin, lean)

    def test_unsupported_host_or_missing_sandbox_skips(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            argv = self._suite_argv(root) + [
                "--if-toolchains-present",
                "--cargo-anneal",
                str(cargo_anneal),
                "--capture",
                str(capture),
                "--sysroot",
                str(sysroot),
                "--lean",
                str(lean),
            ]
            env = _isolated_env(root)
            for host_ok, sandbox_ok in ((False, True), (True, False)):
                with (
                    self.subTest(host_ok=host_ok, sandbox_ok=sandbox_ok),
                    mock.patch.dict(os.environ, env, clear=False),
                    mock.patch.object(
                        anneal_verify, "_host_supported", return_value=host_ok
                    ),
                    mock.patch.object(
                        anneal_verify,
                        "_elaboration_sandbox_available",
                        return_value=sandbox_ok,
                    ),
                    mock.patch.object(
                        subprocess, "run", side_effect=AssertionError("ran")
                    ),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(anneal_verify.main(argv), 77)

    def test_pinned_lean_by_default_and_unpinned_only_on_request(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            argv = self._suite_argv(root) + [
                "--cargo-anneal",
                str(cargo_anneal),
                "--capture",
                str(capture),
                "--sysroot",
                str(sysroot),
                "--lean",
                str(lean),
            ]
            outputs_dir = root / "undeclared_outputs"
            outputs_dir.mkdir()
            for allow_env, tainted in (("", False), ("1", True)):
                captured: list[list[str]] = []

                def fake_run(
                    cmd: list[str], **_kwargs: Any
                ) -> subprocess.CompletedProcess[str]:
                    captured.append(cmd)
                    return subprocess.CompletedProcess(
                        cmd,
                        0,
                        stdout=json.dumps(_passing_receipt(tainted)),
                        stderr="",
                    )

                env = _isolated_env(
                    root,
                    ANNEAL_ALLOW_UNPINNED_LEAN=allow_env,
                    TEST_UNDECLARED_OUTPUTS_DIR=str(outputs_dir),
                )
                with (
                    self.subTest(tainted=tainted),
                    mock.patch.dict(os.environ, env, clear=False),
                    mock.patch.object(subprocess, "run", side_effect=fake_run),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(anneal_verify.main(argv), 0)
                self.assertEqual(
                    "--allow-unpinned-lean" in captured[0], tainted
                )

    def test_panic_strategy_is_forwarded_only_when_set(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            outputs_dir = root / "undeclared_outputs"
            outputs_dir.mkdir()
            base_argv = self._suite_argv(root) + [
                "--cargo-anneal",
                str(cargo_anneal),
                "--capture",
                str(capture),
                "--sysroot",
                str(sysroot),
                "--lean",
                str(lean),
            ]
            captured: list[list[str]] = []

            def fake_run(
                cmd: list[str], **_kwargs: Any
            ) -> subprocess.CompletedProcess[str]:
                captured.append(cmd)
                return subprocess.CompletedProcess(
                    cmd, 0, stdout=json.dumps(_passing_receipt()), stderr=""
                )

            env = _isolated_env(
                root, TEST_UNDECLARED_OUTPUTS_DIR=str(outputs_dir)
            )
            with (
                mock.patch.dict(os.environ, env, clear=False),
                mock.patch.object(subprocess, "run", side_effect=fake_run),
                contextlib.redirect_stdout(io.StringIO()),
            ):
                self.assertEqual(anneal_verify.main(base_argv), 0)
                self.assertEqual(
                    anneal_verify.main(base_argv + ["--panic", "abort"]), 0
                )
                with contextlib.redirect_stderr(io.StringIO()):
                    with self.assertRaises(SystemExit):
                        anneal_verify.main(base_argv + ["--panic", "bogus"])

            self.assertEqual(len(captured), 2)
            self.assertNotIn("--panic", captured[0])
            panic_idx = captured[1].index("--panic")
            self.assertEqual(captured[1][panic_idx + 1], "abort")

    def test_olean_cache_dir_precedence_and_no_precreate(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = pathlib.Path(tmp)
            cargo_anneal, capture, sysroot, lean = self._create_fake_toolchains(
                root
            )
            outputs_dir = root / "undeclared_outputs"
            outputs_dir.mkdir()
            test_tmpdir = root / "bazel_tmp"
            test_tmpdir.mkdir()
            env_cache = root / "env_cache"
            cli_cache = root / "cli_cache"
            base_argv = self._suite_argv(root) + [
                "--cargo-anneal",
                str(cargo_anneal),
                "--capture",
                str(capture),
                "--sysroot",
                str(sysroot),
                "--lean",
                str(lean),
            ]

            def capture_cmd(
                argv: list[str], env_overrides: dict[str, str]
            ) -> list[str]:
                captured: list[list[str]] = []

                def fake_run(
                    cmd: list[str], **_kwargs: Any
                ) -> subprocess.CompletedProcess[str]:
                    captured.append(cmd)
                    return subprocess.CompletedProcess(
                        cmd, 0, stdout=json.dumps(_passing_receipt()), stderr=""
                    )

                env = _isolated_env(
                    root,
                    TEST_UNDECLARED_OUTPUTS_DIR=str(outputs_dir),
                    **env_overrides,
                )
                with (
                    mock.patch.dict(os.environ, env, clear=False),
                    mock.patch.object(subprocess, "run", side_effect=fake_run),
                    contextlib.redirect_stdout(io.StringIO()),
                ):
                    self.assertEqual(anneal_verify.main(argv), 0)
                self.assertEqual(len(captured), 1)
                return captured[0]

            # 1. No flag, no ANNEAL_OLEAN_CACHE_DIR, no TEST_TMPDIR -> omit flag.
            cmd_default = capture_cmd(base_argv, {})
            self.assertNotIn("--olean-cache-dir", cmd_default)

            # 2. TEST_TMPDIR set -> pass <TEST_TMPDIR>/anneal-olean-cache without pre-creating.
            cmd_tmp = capture_cmd(base_argv, {"TEST_TMPDIR": str(test_tmpdir)})
            idx = cmd_tmp.index("--olean-cache-dir")
            expected_fallback = test_tmpdir / "anneal-olean-cache"
            self.assertEqual(cmd_tmp[idx + 1], str(expected_fallback))
            self.assertFalse(expected_fallback.exists())

            # 3. ANNEAL_OLEAN_CACHE_DIR beats TEST_TMPDIR.
            cmd_env = capture_cmd(
                base_argv,
                {
                    "TEST_TMPDIR": str(test_tmpdir),
                    "ANNEAL_OLEAN_CACHE_DIR": str(env_cache),
                },
            )
            idx = cmd_env.index("--olean-cache-dir")
            self.assertEqual(cmd_env[idx + 1], str(env_cache))

            # 4. Explicit --olean-cache-dir beats ANNEAL_OLEAN_CACHE_DIR and TEST_TMPDIR.
            cmd_cli = capture_cmd(
                base_argv + ["--olean-cache-dir", str(cli_cache)],
                {
                    "TEST_TMPDIR": str(test_tmpdir),
                    "ANNEAL_OLEAN_CACHE_DIR": str(env_cache),
                },
            )
            idx = cmd_cli.index("--olean-cache-dir")
            self.assertEqual(cmd_cli[idx + 1], str(cli_cache))

    def test_validate_receipt_hardened_checks(self) -> None:
        # Baseline selected-unit and whole-crate receipts pass.
        anneal_verify.validate_receipt(
            _passing_receipt(), selected=True, allow_unpinned_lean=False
        )
        crate_receipt = _passing_receipt()
        crate_receipt["status"] = "crate_verified"
        crate_receipt["census"] = [
            {
                "def_id": 0,
                "path": "crate::f",
                "kind": "fn",
                "has_body": True,
                "selected": True,
                "required": True,
            }
        ]
        anneal_verify.validate_receipt(
            crate_receipt, selected=False, allow_unpinned_lean=False
        )

        # Empty whole-crate census is rejected.
        empty_census_receipt = _passing_receipt()
        empty_census_receipt["status"] = "crate_verified"
        empty_census_list: list[dict[str, Any]] = []
        empty_census_receipt["census"] = empty_census_list
        with self.assertRaisesRegex(ValueError, "empty `census`"):
            anneal_verify.validate_receipt(
                empty_census_receipt, selected=False, allow_unpinned_lean=False
            )

        # Non-allowlisted axiom fails even with empty taint_reasons.
        bad_axiom = _passing_receipt()
        bad_axiom["audit"]["axioms"] = ["propext", "Lean.ofReduceBool"]
        with self.assertRaisesRegex(ValueError, "unallowed axioms"):
            anneal_verify.validate_receipt(
                bad_axiom, selected=True, allow_unpinned_lean=False
            )

        # Missing or false audit.replay / audit.exactType / non-empty sorryDeclarations.
        for key, bad_val, pattern in (
            ("replay", False, "audit.replay"),
            ("exactType", False, "audit.exactType"),
            ("sorryDeclarations", ["Proof.foo"], "audit.sorryDeclarations"),
        ):
            with self.subTest(audit_key=key):
                r = _passing_receipt()
                r["audit"][key] = bad_val
                with self.assertRaisesRegex(ValueError, pattern):
                    anneal_verify.validate_receipt(
                        r, selected=True, allow_unpinned_lean=False
                    )

        # Top-level sorry_declarations (even empty!) or unstable_features rejected.
        bad_sorry_cases: tuple[list[str], ...] = ([], ["Proof.bad"])
        for bad_sorry_val in bad_sorry_cases:
            with self.subTest(sorry_declarations=bad_sorry_val):
                bad_sorry = _passing_receipt()
                bad_sorry["sorry_declarations"] = bad_sorry_val
                with self.assertRaisesRegex(ValueError, "sorry_declarations"):
                    anneal_verify.validate_receipt(
                        bad_sorry, selected=True, allow_unpinned_lean=False
                    )

        bad_unstable = _passing_receipt()
        bad_unstable["unstable_features"] = {
            "allowed": ["x"],
            "observed": ["x"],
        }
        with self.assertRaisesRegex(ValueError, "unstable_features"):
            anneal_verify.validate_receipt(
                bad_unstable, selected=True, allow_unpinned_lean=False
            )

        # Assumed stubs rejected even in selected mode.
        bad_stubs = _passing_receipt()
        bad_stubs["configuration"] = {"assumed_stubs": ["crate::stubbed"]}
        with self.assertRaisesRegex(ValueError, "assumed_stubs"):
            anneal_verify.validate_receipt(
                bad_stubs, selected=True, allow_unpinned_lean=False
            )

        # Candidate features & experimental must be present and consistent.
        for missing_key in ("candidate_features", "experimental"):
            with self.subTest(missing_key=missing_key):
                r = _passing_receipt()
                del r[missing_key]
                with self.assertRaisesRegex(ValueError, missing_key):
                    anneal_verify.validate_receipt(
                        r, selected=True, allow_unpinned_lean=False
                    )

        bad_feat = _passing_receipt()
        bad_feat["candidate_features"] = ["mir_semantics", "refinement"]
        with self.assertRaisesRegex(ValueError, "unallowed candidate_features"):
            anneal_verify.validate_receipt(
                bad_feat, selected=True, allow_unpinned_lean=False
            )

        unnamed_exp = _passing_receipt()
        empty_features: list[str] = []
        unnamed_exp["candidate_features"] = empty_features
        unnamed_exp["experimental"] = True
        with self.assertRaisesRegex(ValueError, "experimental.*disagrees"):
            anneal_verify.validate_receipt(
                unnamed_exp, selected=True, allow_unpinned_lean=False
            )

        # spec_warnings: required on pinned runs; fatal anti-vacuity codes fail closed;
        # advisory warnings are returned and printed visibly to stderr.
        missing_sw = _passing_receipt()
        del missing_sw["spec_warnings"]
        with self.assertRaisesRegex(ValueError, "missing `spec_warnings`"):
            anneal_verify.validate_receipt(
                missing_sw, selected=True, allow_unpinned_lean=False
            )
        tainted_missing_sw = _passing_receipt(tainted=True)
        del tainted_missing_sw["spec_warnings"]
        self.assertEqual(
            anneal_verify.validate_receipt(
                tainted_missing_sw, selected=True, allow_unpinned_lean=True
            ),
            [],
        )
        for fatal_code in (
            "trivial_property",
            "unsatisfiable_safety",
            "vacuity_check_truncated",
        ):
            with self.subTest(fatal_spec_warning=fatal_code):
                r = _passing_receipt()
                r["spec_warnings"] = [
                    {
                        "code": fatal_code,
                        "declaration": "Spec.specs",
                        "message": "vacuous",
                    }
                ]
                with self.assertRaisesRegex(ValueError, fatal_code):
                    anneal_verify.validate_receipt(
                        r, selected=True, allow_unpinned_lean=False
                    )
        advisory = _passing_receipt()
        advisory["spec_warnings"] = [
            {
                "code": "advisory_note",
                "declaration": "Spec.specs",
                "message": "check helper",
            }
        ]
        self.assertEqual(
            len(
                anneal_verify.validate_receipt(
                    advisory, selected=True, allow_unpinned_lean=False
                )
            ),
            1,
        )

        # Whole-crate mode rejects required-but-unselected census item; selected mode allows it.
        unverified_required = _passing_receipt()
        unverified_required["census"].append(
            {
                "def_id": 1,
                "path": "crate::g",
                "kind": "fn",
                "has_body": True,
                "selected": False,
                "required": True,
            }
        )
        anneal_verify.validate_receipt(
            unverified_required, selected=True, allow_unpinned_lean=False
        )
        unverified_required["status"] = "crate_verified"
        with self.assertRaisesRegex(ValueError, "unverified required census"):
            anneal_verify.validate_receipt(
                unverified_required, selected=False, allow_unpinned_lean=False
            )


if __name__ == "__main__":
    unittest.main()
