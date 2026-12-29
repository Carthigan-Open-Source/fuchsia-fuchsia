#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for tools/devshell/fx_cli/set_args.py and metrics hostname check."""

import io
import pathlib
import tempfile
import unittest
from collections.abc import Sequence
from unittest import mock

import metrics
import set_args
import set_prewarm
import set_rbe
from tools.integration.fint.proto import static_pb2


def _write_file(path: pathlib.Path, content: str, mode: int = 0o644) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")
    path.chmod(mode)


class ParseArgsAndEnvTest(unittest.TestCase):
    """Tests for parse_args_and_env."""

    def _parse(
        self,
        args: Sequence[str],
        env: dict[str, str] | None = None,
        *,
        global_dir_set: bool = False,
    ) -> tuple[set_args.SetArgs, str, str, str]:
        with tempfile.TemporaryDirectory() as td:
            e = dict(env or {})
            e.setdefault(set_args.CHECKOUT_DIR_ENV_VAR, td)
            out = io.StringIO()
            err = io.StringIO()
            with (
                mock.patch.object(
                    set_args, "is_nudge_on", return_value=False, autospec=True
                ),
                mock.patch.object(
                    set_args.socket,
                    "gethostname",
                    return_value="dev.example.org",
                    autospec=True,
                ),
            ):
                parsed = set_args.parse_args_and_env(
                    args,
                    e,
                    global_dir_set=global_dir_set,
                    stdout=out,
                    stderr=err,
                )
            return (
                parsed,
                out.getvalue(),
                err.getvalue(),
                e[set_args.CHECKOUT_DIR_ENV_VAR],
            )

    def test_valid_cases_and_flag_syntax(self) -> None:
        parsed, out, _, _ = self._parse(["core.x64"])
        self.assertEqual((parsed.product, parsed.board), ("core", "x64"))
        self.assertEqual(parsed.build_dir, "out/core.x64-balanced")
        self.assertEqual(parsed.compilation_mode, "balanced")
        self.assertTrue(parsed.include_clippy)
        self.assertFalse(parsed.skip_local_args)
        self.assertEqual(parsed.rbe_mode, "auto")
        self.assertIn("out/core.x64-balanced", out)

        # CSV-splitting slice flags vs non-splitting --args with commas.
        parsed, _, _, _ = self._parse(
            [
                "--verbose",
                "core.x64",
                "--with",
                "u1,u2",
                "--with",
                "u3,u4",
                "--with-test",
                "t1,t2",
                "--with-host",
                "h1,h2",
                "--fuzz-with",
                "asan,ubsan",
                "--ide",
                "json,vs",
                "--json-ide-script",
                "//a.py",
                "--json-ide-script",
                "//b.py",
                "--assembly-override",
                "//local:main,//img/*=//local:ov",
                "--args",
                'foo=["bar", "baz"]',
                "--args",
                "x=5",
                "--cargo-toml-gen",
                "--skip-local-args",
                "--no-change-env",
                "--rbe-mode=cloudtop",
            ]
        )
        self.assertTrue(parsed.verbose)
        self.assertEqual(parsed.target_labels, ["u1", "u2", "u3", "u4"])
        self.assertEqual(parsed.test_labels, ["t1", "t2"])
        self.assertEqual(parsed.host_labels, ["h1", "h2"])
        self.assertEqual(parsed.fuzz_sanitizers, ["asan", "ubsan"])
        self.assertEqual(parsed.ide_files, ["json", "vs"])
        self.assertEqual(parsed.json_ide_scripts, ["//a.py", "//b.py"])
        self.assertEqual(
            parsed.assembly_override_strings,
            ["//local:main", "//img/*=//local:ov"],
        )
        self.assertEqual(parsed.gn_args, ['foo=["bar", "baz"]', "x=5"])
        self.assertTrue(parsed.cargo_toml_gen)
        self.assertTrue(parsed.skip_local_args)
        self.assertTrue(parsed.no_change_env)
        self.assertEqual(parsed.rbe_mode, "cloudtop")
        with self.assertRaisesRegex(ValueError, "--bes"):
            self._parse(["core.x64", "--bes=sponge"])

        # Empty CSV yields empty list; quoted comma stays intact.
        parsed, _, _, _ = self._parse(
            ["core.x64", "--with", "", "--variant", '"{a=1,b=2}",kasan']
        )
        self.assertEqual(parsed.target_labels, [])
        self.assertEqual(parsed.variants, ["{a=1,b=2}", "kasan"])

        # Mode flags do not consume positional args.
        for argv, want_mode in (
            (["--release", "core.x64"], "release"),
            (["--debug", "core.x64"], "debug"),
            (["--balanced", "core.x64"], "balanced"),
            (["--sanitizer", "core.x64"], "sanitizer"),
            (["--compilation-mode", "release", "core.x64"], "release"),
            (["--release", "--release", "core.x64"], "release"),
        ):
            with self.subTest(argv=argv):
                p, _, _, _ = self._parse(argv)
                self.assertEqual(p.compilation_mode, want_mode)
                self.assertEqual(p.build_dir, f"out/core.x64-{want_mode}")

        # Native BooleanOptionalAction --no-* flags and case-insensitive =bool.
        p_clip_off, _, _, _ = self._parse(
            ["core.x64", "--include-clippy=FALSE"]
        )
        self.assertFalse(p_clip_off.include_clippy)
        p_no_flags, _, _, _ = self._parse(
            [
                "core.x64",
                "--no-include-clippy",
                "--no-prewarm",
                "--no-skip-local-args",
            ]
        )
        self.assertFalse(p_no_flags.include_clippy)
        self.assertEqual(p_no_flags.prewarm, set_prewarm.PrewarmMode.OFF)
        self.assertFalse(p_no_flags.skip_local_args)

        # Variants auto-disable Clippy with warning unless explicitly set.
        p_var, out_var, _, _ = self._parse(
            ["core.x64", "--variant", "profile,kasan", "--variant", "ubsan"]
        )
        self.assertFalse(p_var.include_clippy)
        self.assertEqual(
            p_var.build_dir, "out/core.x64-profile-kasan-ubsan-balanced"
        )
        self.assertIn("auto-disabling Clippy", out_var)

        p_var_explicit, out_var_exp, _, _ = self._parse(
            ["core.x64", "--variant", "kasan", "--include-clippy=True"]
        )
        self.assertTrue(p_var_explicit.include_clippy)
        self.assertNotIn("auto-disabling Clippy", out_var_exp)

        # Absolute build dir rebasing and --fint-params-path.
        p_fint, _, _, _ = self._parse(
            ["--fint-params-path", "foo.textproto"],
            env={
                set_args.CHECKOUT_DIR_ENV_VAR: "/abs/fuchsia",
                set_args.BUILD_DIR_ENV_VAR: "/abs/fuchsia/out/ninja",
            },
        )
        self.assertEqual(p_fint.build_dir, "out/ninja")
        self.assertEqual(p_fint.fint_params_path, "foo.textproto")

        # --prewarm allows GN label --main-pb.
        p_pw, _, _, _ = self._parse(
            ["core.x64", "--prewarm", "--main-pb", "//products/core:core.x64"]
        )
        self.assertEqual(p_pw.prewarm, set_prewarm.PrewarmMode.EXPLICIT)

    def test_unlinks_out_default_symlink(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            out_dir = pathlib.Path(td) / "out"
            out_dir.mkdir()
            target = out_dir / "other"
            target.mkdir()
            link = out_dir / "default"
            link.symlink_to("other")
            with (
                mock.patch.object(
                    set_args, "is_nudge_on", return_value=False, autospec=True
                ),
                mock.patch.object(
                    set_args.socket,
                    "gethostname",
                    return_value="dev.example.org",
                    autospec=True,
                ),
            ):
                # Invalid invocation does not delete the existing symlink.
                with self.assertRaises(ValueError):
                    set_args.parse_args_and_env(
                        ["--dir", "out/default"],
                        {set_args.CHECKOUT_DIR_ENV_VAR: td},
                        stdout=io.StringIO(),
                        stderr=io.StringIO(),
                    )
                self.assertTrue(link.is_symlink())

                parsed = set_args.parse_args_and_env(
                    ["core.x64", "--dir", "out/default"],
                    {set_args.CHECKOUT_DIR_ENV_VAR: td},
                    stdout=io.StringIO(),
                    stderr=io.StringIO(),
                )
            self.assertEqual(parsed.build_dir, "out/default")
            self.assertFalse(link.is_symlink())
            self.assertTrue(target.is_dir())

    def test_error_cases(self) -> None:
        cases: list[tuple[str, list[str], dict[str, str], bool]] = [
            (
                "missing checkout env",
                ["core.x64"],
                {set_args.CHECKOUT_DIR_ENV_VAR: ""},
                False,
            ),
            ("missing PRODUCT.BOARD", [], {}, False),
            ("invalid PRODUCT.BOARD", ["corex64"], {}, False),
            (
                "multiple PRODUCT.BOARD",
                ["core.x64", "bringup.arm64"],
                {},
                False,
            ),
            (
                "mutually exclusive modes",
                ["core.x64", "--release", "--debug"],
                {},
                False,
            ),
            (
                "invalid mode",
                ["core.x64", "--compilation-mode=bogus"],
                {},
                False,
            ),
            (
                "invalid mode via NoOptDefVal",
                ["core.x64", "--release=bogus"],
                {},
                False,
            ),
            (
                "ccache conflict",
                ["core.x64", "--ccache", "--no-ccache"],
                {},
                False,
            ),
            (
                "cxx-rbe + ccache",
                ["core.x64", "--cxx-rbe", "--ccache"],
                {},
                False,
            ),
            (
                "cxx-rbe + no-cxx-rbe",
                ["core.x64", "--cxx-rbe", "--no-cxx-rbe"],
                {},
                False,
            ),
            (
                "conflicting --dir via env",
                ["core.x64", "--dir", "out/b"],
                {set_args.GLOBAL_BUILD_DIR_ENV_VAR: "out/a"},
                False,
            ),
            (
                "conflicting --dir via flag",
                ["core.x64", "--dir", "out/b"],
                {},
                True,
            ),
            (
                "abs build dir outside checkout",
                ["--fint-params-path", "a.textproto"],
                {
                    set_args.CHECKOUT_DIR_ENV_VAR: "/abs/fuchsia",
                    set_args.BUILD_DIR_ENV_VAR: "/other/out/x",
                },
                False,
            ),
            (
                "fint-params without dir",
                ["--fint-params-path", "a.textproto"],
                {},
                False,
            ),
            (
                "complex variant auto-dir",
                ["core.x64", "--variant", "asan/foo"],
                {},
                False,
            ),
            (
                "prewarm + fint-params",
                ["--fint-params-path", "a.textproto", "--prewarm"],
                {set_args.BUILD_DIR_ENV_VAR: "out/repro"},
                False,
            ),
            (
                "prewarm + ide",
                ["core.x64", "--prewarm", "--ide", "json"],
                {},
                False,
            ),
            (
                "prewarm + json-ide-script",
                ["core.x64", "--prewarm", "--json-ide-script", "//a.py"],
                {},
                False,
            ),
            (
                "prewarm + unresolved main-pb",
                ["core.x64", "--prewarm", "--main-pb", "core.x64"],
                {},
                False,
            ),
            (
                "prewarm + no-prewarm",
                ["core.x64", "--prewarm", "--no-prewarm"],
                {},
                False,
            ),
            (
                "prewarm + prewarm=false",
                ["core.x64", "--prewarm", "--prewarm=false"],
                {},
                False,
            ),
            (
                "no-prewarm + prewarm=true",
                ["core.x64", "--no-prewarm", "--prewarm=true"],
                {},
                False,
            ),
            ("unknown flag", ["core.x64", "--nonexistent"], {}, False),
            ("legacy --dev flag", ["core.x64", "--dev"], {}, False),
            ("unknown shorthand", ["core.x64", "-x"], {}, False),
            ("missing flag arg", ["core.x64", "--with"], {}, False),
            ("invalid bool", ["core.x64", "--include-clippy=maybe"], {}, False),
        ]
        for name, argv, env, global_dir in cases:
            with self.subTest(name=name):
                with self.assertRaises(ValueError):
                    self._parse(argv, env=env, global_dir_set=global_dir)

    def test_nudges(self) -> None:
        non_virtual_suffix = next(
            s
            for s in metrics._INTERNAL_HOST_SUFFIXES
            if not s.endswith("c.googlers.com")
        )
        with (
            tempfile.TemporaryDirectory() as td,
            mock.patch.object(
                set_args, "is_nudge_on", return_value=True, autospec=True
            ),
            mock.patch.object(
                set_args.os, "cpu_count", return_value=16, autospec=True
            ),
        ):
            out = io.StringIO()
            with mock.patch.object(
                set_args.socket,
                "gethostname",
                return_value="myvm.c.googlers.com",
                autospec=True,
            ):
                set_args.parse_args_and_env(
                    ["core.x64", "--release"],
                    {set_args.CHECKOUT_DIR_ENV_VAR: td},
                    stdout=out,
                    stderr=io.StringIO(),
                )
            text = out.getvalue()
            self.assertIn("resize your machine to at least 96 cores", text)
            self.assertIn("consider --balanced", text)

            # Hostname lookup failures skip the core-count nudge.
            out_empty = io.StringIO()
            with mock.patch.object(
                set_args.socket,
                "gethostname",
                side_effect=OSError("unavailable"),
                autospec=True,
            ):
                set_args.parse_args_and_env(
                    ["core.x64"],
                    {set_args.CHECKOUT_DIR_ENV_VAR: td},
                    stdout=out_empty,
                    stderr=io.StringIO(),
                    is_internal_hostname_fn=metrics.is_internal_hostname,
                )
            self.assertNotIn("96 cores", out_empty.getvalue())

            # Non-virtual internal hostname suggests upgrading cores.
            out_corp = io.StringIO()
            with mock.patch.object(
                set_args.socket,
                "gethostname",
                return_value=f"ws{non_virtual_suffix}",
                autospec=True,
            ):
                set_args.parse_args_and_env(
                    ["core.x64"],
                    {set_args.CHECKOUT_DIR_ENV_VAR: td},
                    stdout=out_corp,
                    stderr=io.StringIO(),
                    is_internal_hostname_fn=metrics.is_internal_hostname,
                )
            self.assertIn(
                "upgrade your machine to at least 96 cores",
                out_corp.getvalue(),
            )

    def test_bool_flag_equals_case_insensitive_true_false(self) -> None:
        # Case-insensitive true/false works on BooleanOptionalAction flags,
        # and later occurrences override earlier ones.
        parsed, _, _, _ = self._parse(
            [
                "core.x64",
                "--rust-rbe=true",
                "--rust-rbe=False",
                "--link-rbe=TRUE",
                "--bazel-rbe=tRuE",
                "--prewarm=FALSE",
                "--variant",
                "asan",
                "--include-clippy=True",
            ]
        )
        self.assertFalse(parsed.enable_rust_rbe)
        self.assertTrue(parsed.enable_link_rbe)
        self.assertTrue(parsed.enable_bazel_rbe)
        self.assertEqual(parsed.prewarm, set_prewarm.PrewarmMode.OFF)
        self.assertTrue(parsed.include_clippy)

        # Values outside case-insensitive true/false are rejected.
        for bad in (
            "--prewarm=1",
            "--prewarm=0",
            "--rust-rbe=t",
            "--rust-rbe=f",
            "--include-clippy=yes",
            "--include-clippy=2",
        ):
            with self.subTest(bad=bad), self.assertRaises(ValueError):
                self._parse(["core.x64", bad])

        # Values attached to value flags and tokens after `--` are untouched.
        parsed_args, _, _, _ = self._parse(["core.x64", "--args=--prewarm=1"])
        self.assertEqual(parsed_args.gn_args, ["--prewarm=1"])
        self.assertEqual(
            set_args._normalize_bool_equals(["--", "--prewarm=1"]),
            ["--", "--prewarm=1"],
        )


class PrewarmConfigTest(unittest.TestCase):
    """Tests for prewarm flag forwarding and auto-mode conflict handling."""

    def test_prewarm_flag_forwarding_and_auto_ide_bypass(self) -> None:
        cases: list[
            tuple[str, str | None, str, list[str], set_prewarm.PrewarmMode]
        ] = [
            (
                "default off",
                None,
                "",
                ["core.x64"],
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "--prewarm=false overrides config",
                "FX_SET_PREWARM=1\n",
                "",
                ["core.x64", "--prewarm=false"],
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "--no-prewarm overrides config",
                "FX_SET_PREWARM=1\n",
                "",
                ["core.x64", "--no-prewarm"],
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "--no-prewarm overrides env 1",
                None,
                "1",
                ["core.x64", "--no-prewarm"],
                set_prewarm.PrewarmMode.OFF,
            ),
            (
                "--prewarm overrides env 0",
                "FX_SET_PREWARM=0\n",
                "0",
                ["core.x64", "--prewarm"],
                set_prewarm.PrewarmMode.EXPLICIT,
            ),
            (
                "auto allows --ide for runtime fallback",
                "FX_SET_PREWARM=1\n",
                "",
                ["core.x64", "--ide", "json"],
                set_prewarm.PrewarmMode.AUTO,
            ),
        ]
        for name, cfg, env_val, argv, want in cases:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as td:
                if cfg is not None:
                    _write_file(
                        pathlib.Path(td) / ".fx" / "config" / "prewarm", cfg
                    )
                env = {set_args.CHECKOUT_DIR_ENV_VAR: td}
                if env_val:
                    env[set_prewarm.PREWARM_ENV_VAR] = env_val
                with (
                    mock.patch.object(
                        set_args,
                        "is_nudge_on",
                        return_value=False,
                        autospec=True,
                    ),
                    mock.patch.object(
                        set_args.socket,
                        "gethostname",
                        return_value="dev.example.org",
                        autospec=True,
                    ),
                ):
                    parsed = set_args.parse_args_and_env(
                        argv,
                        env,
                        stdout=io.StringIO(),
                        stderr=io.StringIO(),
                    )
                self.assertEqual(parsed.prewarm, want)


class ConstructStaticSpecAndHelpersTest(unittest.TestCase):
    """Tests for spec construction, GNI lookup, nudges, and mode/hostname helpers."""

    def test_construct_static_spec(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_file(root / "products" / "bringup.gni", "")
            _write_file(root / "boards" / "arm64.gni", "")
            args = set_args.SetArgs(
                checkout_dir=td,
                build_dir="out/test",
                product="bringup",
                board="arm64",
                compilation_mode="release",
                target_labels=["//t:1"],
                test_labels=["//test:1"],
                host_labels=["//h:1"],
                cargo_toml_gen=True,
                variants=["kasan"],
                fuzz_sanitizers=["asan"],
                ide_files=["json"],
                json_ide_scripts=["//foo.py"],
                gn_args=["foo=1"],
                include_clippy=True,
                rbe_mode="off",
                use_ccache=True,
                enable_rust_rbe=True,
                enable_link_rbe=True,
                enable_bazel_rbe=True,
            )
            with (
                mock.patch.object(
                    set_rbe,
                    "rbe_is_supported",
                    return_value=True,
                    autospec=True,
                ),
                mock.patch.object(
                    set_rbe,
                    "probe_xattr_support",
                    return_value=False,
                    autospec=True,
                ),
            ):
                spec = set_args.construct_static_spec(
                    root,
                    args,
                    can_use_rbe=True,
                    stdout=io.StringIO(),
                )
            self.assertEqual(spec.board, "boards/arm64.gni")
            self.assertEqual(spec.product, "products/bringup.gni")
            self.assertEqual(
                spec.compilation_mode,
                static_pb2.Static.COMPILATION_MODE_RELEASE,
            )
            self.assertEqual(list(spec.target_labels), ["//t:1", "//test:1"])
            self.assertEqual(
                list(spec.host_labels), ["//h:1", "//build/rust:cargo_toml_gen"]
            )
            self.assertEqual(
                list(spec.variants),
                ["kasan", *set_args.fuzzer_variants("asan")],
            )
            self.assertEqual(
                list(spec.gn_args),
                [
                    "foo=1",
                    "include_clippy=true",
                    "use_ccache=true",
                    'rbe_mode="off"',
                ],
            )
            self.assertTrue(spec.export_rust_project)
            self.assertTrue(spec.rust_rbe_enable)
            self.assertTrue(spec.link_rbe_enable)
            self.assertTrue(spec.bazel_rbe_enable)
            self.assertFalse(spec.cxx_rbe_enable)
            self.assertTrue(spec.disable_xattr_for_rbe)

            # Invalid compilation_mode raises KeyError rather than silently
            # falling back to balanced.
            with self.assertRaises(KeyError):
                set_args.construct_static_spec(
                    root,
                    set_args.SetArgs(
                        checkout_dir=td,
                        build_dir="out/test",
                        product="bringup",
                        board="arm64",
                        compilation_mode="invalid",
                        rbe_mode="off",
                    ),
                    can_use_rbe=False,
                )

    def test_find_gni_file_prefers_sorted_vendor(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            root = pathlib.Path(td)
            _write_file(root / "products" / "core.gni", "")
            _write_file(root / "vendor" / "b" / "products" / "core.gni", "")
            _write_file(root / "vendor" / "a" / "products" / "core.gni", "")
            self.assertEqual(
                set_args.find_gni_file(root, pathlib.Path("products"), "core"),
                "vendor/a/products/core.gni",
            )
            _write_file(root / "products" / "tests" / "only_test.gni", "")
            _write_file(root / "boards" / "x64.gni", "")
            with mock.patch.object(
                set_rbe,
                "probe_xattr_support",
                return_value=True,
                autospec=True,
            ):
                spec = set_args.construct_static_spec(
                    root,
                    set_args.SetArgs(
                        checkout_dir=td,
                        build_dir="out/t",
                        product="only_test",
                        board="x64",
                        rbe_mode="off",
                    ),
                    can_use_rbe=False,
                )
            self.assertEqual(spec.product, "products/tests/only_test.gni")

    def test_is_nudge_on_calls_ffx_directly(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            env = {
                set_args.CHECKOUT_DIR_ENV_VAR: td,
                "FFX_ISOLATE_DIR": "/custom/isolate",
            }
            # No build dir / no ffx -> defaults to True.
            self.assertTrue(set_args.is_nudge_on(env, "balanced"))
            ffx = pathlib.Path(td) / "out" / "b" / "host-tools" / "ffx"
            _write_file(
                ffx,
                '#!/bin/sh\n[ "$FFX_ISOLATE_DIR" = "/custom/isolate" ] && echo false || echo true\n',
                mode=0o755,
            )
            _write_file(pathlib.Path(td) / ".fx-build-dir", "out/b\n")
            self.assertFalse(set_args.is_nudge_on(env, "balanced"))
            _write_file(ffx, "#!/bin/sh\nexit 2\n", mode=0o755)
            self.assertTrue(set_args.is_nudge_on(env, "balanced"))

    def test_mode_conflicts_with_compilation_mode_and_rejects_equals(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            for argv in (
                ["--release", "--compilation-mode=release", "core.x64"],
                ["--release=debug", "core.x64"],
            ):
                with self.subTest(argv=argv), self.assertRaises(ValueError):
                    set_args.parse_args_and_env(
                        argv, {set_args.CHECKOUT_DIR_ENV_VAR: td}
                    )

    def test_is_internal_hostname(self) -> None:
        self.assertFalse(metrics.is_internal_hostname("dev.example.org"))
        for suffix in metrics._INTERNAL_HOST_SUFFIXES:
            with self.subTest(suffix=suffix):
                self.assertTrue(metrics.is_internal_hostname(f"host{suffix}"))


if __name__ == "__main__":
    unittest.main()
