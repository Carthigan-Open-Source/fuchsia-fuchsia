# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for bazel_build_args.py."""

import io
import json
import sys
import tempfile
import unittest
from pathlib import Path

from build.bazel.scripts import bazel_build_args, build_utils


class PathInferenceTest(unittest.TestCase):
    def test_valid_path_inference(self) -> None:
        test_cases = [
            (
                "bazel-out/k8-fastbuild/bin/build/bazel/examples/hello_world/main.compile_common.build_flags",
                (
                    "@@//build/bazel/examples/hello_world:main.compile_common.build_flags",
                    "k8-fastbuild",
                ),
            ),
            (
                "bazel-out/k8-fastbuild/bin/build/bazel/examples/hello_world/main.cpp_compile.build_flags",
                (
                    "@@//build/bazel/examples/hello_world:main.cpp_compile.build_flags",
                    "k8-fastbuild",
                ),
            ),
            (
                "bazel-out/fuchsia_platform_arm64-fastbuild/bin/src/my_pkg/tool.cpp_link.build_flags",
                (
                    "@@//src/my_pkg:tool.cpp_link.build_flags",
                    "fuchsia_platform_arm64-fastbuild",
                ),
            ),
            (
                "execroot/_main/bazel-out/linux_x64-opt/bin/external/rules_rust/tool.rust_compile.build_flags",
                ("@@rules_rust//:tool.final_build_flags", "linux_x64-opt"),
            ),
            (
                "${pwd}/bazel-out/k8-fastbuild/bin/build/target.rust_default_compile.build_flags",
                ("@@//build:target.final_build_flags", "k8-fastbuild"),
            ),
            (
                "bazel-out/k8-fastbuild/bin/build/target.rustc_env_file.build_flags",
                ("@@//build:target.final_build_flags", "k8-fastbuild"),
            ),
        ]
        for path, expected in test_cases:
            result = bazel_build_args.infer_provider_label_from_response_path(
                path
            )
            self.assertEqual(result, expected, msg=f"For path [{path}]")

    def test_invalid_path_returns_none(self) -> None:
        test_cases = [
            "src/my_pkg/tool.cpp_compile.build_flags",
            "bazel-out/k8-fastbuild/bin/build/target.unknown_suffix",
            "bazel-out/bin/too_short.cpp_compile.build_flags",
            "",
        ]
        for path in test_cases:
            self.assertIsNone(
                bazel_build_args.infer_provider_label_from_response_path(path),
                msg=f"Expected None for [{path}]",
            )

    def test_slash_in_target_name_uses_target_label_package(self) -> None:
        self.assertEqual(
            bazel_build_args.infer_provider_label_from_response_path(
                "bazel-out/fuchsia_platform_x64-fastbuild/bin/src/starnix/kernel/vdso/vdso_lib.actual/vdso_lib.cpp_compile.build_flags",
                target_label="@@//src/starnix/kernel/vdso:vdso_lib.actual/vdso_lib",
            ),
            (
                "@@//src/starnix/kernel/vdso:vdso_lib.actual/vdso_lib.cpp_compile.build_flags",
                "fuchsia_platform_x64-fastbuild",
            ),
        )
        # Root package target with a slash still resolves cleanly while
        # unrelated subpackage response files fall back to standard splitting.
        self.assertEqual(
            bazel_build_args.infer_provider_label_from_response_path(
                "bazel-out/k8-fastbuild/bin/sub/tool.rust_compile.build_flags",
                target_label="//:sub/tool",
            ),
            (
                "@@//:sub/tool.final_build_flags",
                "k8-fastbuild",
            ),
        )
        self.assertEqual(
            bazel_build_args.infer_provider_label_from_response_path(
                "bazel-out/k8-fastbuild/bin/build/config/default.cpp_compile.build_flags",
                target_label="//:sub/tool",
            ),
            (
                "@@//build/config:default.cpp_compile.build_flags",
                "k8-fastbuild",
            ),
        )

    def test_is_build_flags_env_path(self) -> None:
        self.assertTrue(
            bazel_build_args.is_build_flags_env_path(
                "bazel-out/k8-fastbuild/bin/pkg/target.rustc_env_file.build_flags"
            )
        )
        for non_env_path in (
            "bazel-out/k8-fastbuild/bin/pkg/target.cpp_compile.build_flags",
            "bazel-out/k8-fastbuild/bin/pkg/target.cpp_link.build_flags",
            "bazel-out/k8-fastbuild/bin/pkg/target.rust_compile.build_flags",
            "bazel-out/k8-fastbuild/bin/pkg/target.rust_default_compile.build_flags",
            "bazel-out/k8-fastbuild/bin/pkg/user.env",
            "pkg/target.rustc_env_file.build_flags",
        ):
            self.assertFalse(
                bazel_build_args.is_build_flags_env_path(non_env_path),
                msg=f"Expected False for [{non_env_path}]",
            )


class ParseAqueryOutputTest(unittest.TestCase):
    def test_parse_aquery_no_filter(self) -> None:
        aquery_output = """
{
  "targets": [
    { "id": 1, "label": "//src:main" },
    { "id": 2, "label": "//src:lib" }
  ],
  "configuration": [
    { "id": 1, "mnemonic": "k8-fastbuild" }
  ],
  "actions": [
    {
      "targetId": 1,
      "mnemonic": "CppCompile",
      "configurationId": 1,
      "arguments": ["exec", "clang", "-c", "src/main.cc", "@bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags", "-o", "main.o"],
      "environmentVariables": [
        { "key": "PATH", "value": "/bin" }
      ]
    },
    {
      "targetId": 1,
      "mnemonic": "CppLink",
      "configurationId": 1,
      "arguments": ["exec", "clang", "main.o", "-o", "bin", "@bazel-out/k8-fastbuild/bin/main.cpp_link.build_flags"]
    }
  ]
}
"""
        result = bazel_build_args.parse_aquery_output(aquery_output)

        self.assertEqual(len(result.actions), 2)
        self.assertEqual(result.actions[0].mnemonic, "CppCompile")
        self.assertEqual(result.actions[0].target, "//src:main")
        self.assertEqual(result.actions[0].env_vars, {"PATH": "/bin"})
        self.assertEqual(
            result.actions[0].build_flags_response_paths,
            frozenset(
                {"bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags"}
            ),
        )
        self.assertFalse(result.actions[0].uses_bazel_params_file)
        self.assertEqual(
            result.response_paths,
            {
                "bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags",
                "bazel-out/k8-fastbuild/bin/main.cpp_link.build_flags",
            },
        )

    def test_parse_aquery_with_mnemonic_filter(self) -> None:
        aquery_output = """
{
  "targets": [
    { "id": 1, "label": "//src:main" },
    { "id": 2, "label": "//src:lib" }
  ],
  "configuration": [
    { "id": 1, "mnemonic": "k8-fastbuild" }
  ],
  "actions": [
    {
      "targetId": 1,
      "mnemonic": "CppCompile",
      "configurationId": 1,
      "arguments": ["exec", "clang", "-c", "src/main.cc", "@bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags"]
    },
    {
      "targetId": 2,
      "mnemonic": "CppLink",
      "configurationId": 1,
      "arguments": ["exec", "clang", "main.o", "-o", "bin", "@bazel-out/k8-fastbuild/bin/main.cpp_link.build_flags"]
    }
  ]
}
"""
        result = bazel_build_args.parse_aquery_output(
            aquery_output,
            filter_mnemonics=["CppCompile"],
        )

        self.assertEqual(len(result.actions), 1)
        self.assertEqual(result.actions[0].mnemonic, "CppCompile")
        self.assertEqual(
            result.response_paths,
            {"bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags"},
        )

    def test_parse_aquery_malformed_json_returns_empty(self) -> None:
        suppressed_stderr = io.StringIO()
        orig_stderr = sys.stderr
        sys.stderr = suppressed_stderr
        try:
            result = bazel_build_args.parse_aquery_output("malformed { json }")
        finally:
            sys.stderr = orig_stderr

        self.assertEqual(len(result.actions), 0)
        self.assertEqual(len(result.response_paths), 0)

    def test_parse_aquery_build_flags_file_named_params_not_treated_as_params(
        self,
    ) -> None:
        response_path = (
            "bazel-out/k8-fastbuild/bin/src/foo.params.cpp_compile.build_flags"
        )
        aquery_output = json.dumps(
            {
                "targets": [{"id": 1, "label": "//src:foo.params"}],
                "configuration": [{"id": 1, "mnemonic": "k8-fastbuild"}],
                "actions": [
                    {
                        "targetId": 1,
                        "mnemonic": "CppCompile",
                        "configurationId": 1,
                        "arguments": ["clang++", f"@{response_path}"],
                    }
                ],
            }
        )
        result = bazel_build_args.parse_aquery_output(aquery_output)
        self.assertEqual(len(result.actions), 1)
        self.assertFalse(result.actions[0].uses_bazel_params_file)
        self.assertEqual(
            result.actions[0].build_flags_response_paths,
            frozenset({response_path}),
        )


class ExpandArgsFromDiskTest(unittest.TestCase):
    def test_recursive_disk_expansion(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            (execroot / "target.params").write_text(
                "-DCOMPILE_FLAG\n@nested.flags\n"
            )
            (execroot / "nested.flags").write_text(
                "-DNESTED_FLAG\n--env-file\nenv.vars\n"
            )
            (execroot / "env.vars").write_text("KEY=VAL\n")

            result = bazel_build_args.expand_args_from_disk(
                ["exec", "clang", "@target.params", "-o", "output"],
                {},
                str(execroot),
            )

            self.assertListEqual(
                result.expanded_args,
                [
                    "exec",
                    "clang",
                    "-DCOMPILE_FLAG",
                    "-DNESTED_FLAG",
                    "-o",
                    "output",
                ],
            )
            self.assertListEqual(result.env_vars, ["KEY=VAL"])
            self.assertEqual(len(result.warnings), 0)

    def test_cycle_detection(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            (execroot / "cycle.params").write_text("@cycle.params\n")

            result = bazel_build_args.expand_args_from_disk(
                ["@cycle.params"], {}, str(execroot)
            )

            self.assertListEqual(result.expanded_args, ["@cycle.params"])
            self.assertListEqual(result.env_vars, [])
            self.assertEqual(len(result.warnings), 1)
            self.assertEqual(
                result.warnings[0],
                "Cycle detected in response file @cycle.params: cycle.params -> cycle.params",
            )

    def test_missing_file_reports_warning(self) -> None:
        result = bazel_build_args.expand_args_from_disk(
            ["@missing.params"], {}, "/non_existent_root"
        )

        self.assertListEqual(result.expanded_args, ["@missing.params"])
        self.assertListEqual(result.env_vars, [])
        self.assertEqual(len(result.warnings), 1)
        self.assertIn("was not found on disk", result.warnings[0])

    def test_safe_path_normalization_prevents_false_positives(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            pwd_sub_dir = execroot / "mypwd"
            pwd_sub_dir.mkdir()
            (pwd_sub_dir / "target.params").write_text("-DCOMPILE_FLAG\n")

            result = bazel_build_args.expand_args_from_disk(
                ["@mypwd/target.params"], {}, str(execroot)
            )

            self.assertListEqual(result.expanded_args, ["-DCOMPILE_FLAG"])
            self.assertEqual(len(result.warnings), 0)

    def test_normalize_path_strips_env_pwd_but_keeps_folder_pwd(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            pwd_dir = execroot / "pwd"
            pwd_dir.mkdir()
            (pwd_dir / "target.params").write_text("-DPWD_FOLDER_FLAG\n")
            (execroot / "target.params").write_text("-DROOT_FLAG\n")

            result_stripped = bazel_build_args.expand_args_from_disk(
                ["@${pwd}/target.params"], {}, str(execroot)
            )
            self.assertListEqual(result_stripped.expanded_args, ["-DROOT_FLAG"])

            result_not_stripped = bazel_build_args.expand_args_from_disk(
                ["@pwd/target.params"], {}, str(execroot)
            )
            self.assertListEqual(
                result_not_stripped.expanded_args, ["-DPWD_FOLDER_FLAG"]
            )

    def test_rust_multiline_response_params_and_user_rsp_files(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "src"
            bin_dir.mkdir(parents=True)

            build_flags_file = bin_dir / "bin1.rust_default_compile.build_flags"
            build_flags_file.write_text(
                '--cfg=fuchsia_api_level_at_least="HEAD"\n'
                "-Clink-args=--push-state -Bstatic -lc++ --pop-state\n"
            )
            user_rsp_file = bin_dir / "user_flags.rsp"
            user_rsp_file.write_text('--cfg=feature="user_quoted"\n')
            params_file = bin_dir / "bin1.rust.params"
            params_file.write_text(
                f"@{build_flags_file.relative_to(execroot)}\n"
                f"@{user_rsp_file.relative_to(execroot)}\n"
                '--cfg=feature="quoted"\n'
            )

            result = bazel_build_args.expand_args_from_disk(
                ["rustc", f"@{params_file.relative_to(execroot)}"],
                {},
                str(execroot),
            )
            self.assertSequenceEqual(
                result.expanded_args,
                (
                    "rustc",
                    '--cfg=fuchsia_api_level_at_least="HEAD"',
                    "-Clink-args=--push-state -Bstatic -lc++ --pop-state",
                    '--cfg=feature="user_quoted"',
                    '--cfg=feature="quoted"',
                ),
            )
            self.assertListEqual(result.warnings, [])

    def test_rust_equals_env_file_from_disk(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            bin_dir = execroot / "bazel-out" / "k8-fastbuild" / "bin" / "src"
            bin_dir.mkdir(parents=True)

            env_file = bin_dir / "user.env"
            env_file.write_text("RUSTENV_FOO=bar\n")

            result = bazel_build_args.expand_args_from_disk(
                ["rustc", f"--env-file={env_file.relative_to(execroot)}"],
                {"EXISTING": "1"},
                str(execroot),
            )
            self.assertListEqual(result.expanded_args, ["rustc"])
            self.assertListEqual(
                result.env_vars, ["EXISTING=1", "RUSTENV_FOO=bar"]
            )
            self.assertListEqual(result.warnings, [])


class ExpandArgsStaticTest(unittest.TestCase):
    def test_static_expansion_exact_execpath_and_order(self) -> None:
        raw_args = [
            "exec",
            "clang++",
            "@bazel-out/k8-fastbuild/bin/src/main.compile_common.build_flags",
            "@bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags",
            "@bazel-out/k8-fastbuild/bin/target.params",
        ]
        contents = bazel_build_args.ResponseFileContentMap(
            files={
                "bazel-out/k8-fastbuild/bin/src/main.compile_common.build_flags": [
                    "-DFOO=1",
                    "-Isrc/inc",
                    "-O2",
                ],
                "bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags": [
                    "-std=c++20",
                ],
            }
        )

        result = bazel_build_args.expand_args_with_response_contents(
            raw_args, {"EXISTING": "1"}, contents
        )

        self.assertListEqual(
            result.expanded_args,
            [
                "exec",
                "clang++",
                "-DFOO=1",
                "-Isrc/inc",
                "-O2",
                "-std=c++20",
                "@bazel-out/k8-fastbuild/bin/target.params",
            ],
        )
        self.assertListEqual(result.env_vars, ["EXISTING=1"])
        self.assertEqual(len(result.warnings), 1)
        self.assertIn("cannot be expanded with queries", result.warnings[0])

    def test_static_expansion_never_falls_back_to_wrong_config(self) -> None:
        primary_path = (
            "bazel-out/k8-fastbuild/bin/pkg/lib.compile_common.build_flags"
        )
        st_path = "bazel-out/k8-fastbuild-ST-abc123/bin/pkg/lib.compile_common.build_flags"
        contents = bazel_build_args.ResponseFileContentMap(
            files={primary_path: ["-fsanitize=address"]}
        )

        result = bazel_build_args.expand_args_with_response_contents(
            ["clang++", f"@{st_path}"], {}, contents
        )
        self.assertListEqual(result.expanded_args, ["clang++", f"@{st_path}"])
        self.assertEqual(len(result.warnings), 1)
        self.assertIn("Could not resolve flags", result.warnings[0])

    def test_rust_default_and_target_compile_response_files(self) -> None:
        default_path = "bazel-out/k8-fastbuild/bin/pkg/lib.rust_default_compile.build_flags"
        target_path = (
            "bazel-out/k8-fastbuild/bin/pkg/lib.rust_compile.build_flags"
        )
        contents = bazel_build_args.ResponseFileContentMap(
            files={
                default_path: ["-Dwarnings", "-Lnative=out/default_lib"],
                target_path: [
                    "-Aunused_crate_dependencies",
                    "-Lnative=out/target_lib",
                ],
            }
        )

        result = bazel_build_args.expand_args_with_response_contents(
            [
                f"@{default_path}",
                "--warn=unused_crate_dependencies",
                f"@{target_path}",
            ],
            {},
            contents,
        )

        self.assertListEqual(
            result.expanded_args,
            [
                "-Dwarnings",
                "-Lnative=out/default_lib",
                "--warn=unused_crate_dependencies",
                "-Aunused_crate_dependencies",
                "-Lnative=out/target_lib",
            ],
        )
        self.assertEqual(result.warnings, [])

    def test_query_primary_vs_transitioned_and_exec_configs(self) -> None:
        primary_path = "bazel-out/fuchsia_platform_x64-fastbuild/bin/dep/lib.compile_common.build_flags"
        st_path = "bazel-out/fuchsia_platform_x64-fastbuild-ST-1234abcd/bin/dep/lib.compile_common.build_flags"
        exec_path = "bazel-out/k8-opt-exec-ST-9999/bin/tool/proc.rust_compile.build_flags"

        mock_launcher = build_utils.MockBazelLauncher()
        mock_launcher.push_expected_outputs(
            [
                "\n".join(
                    [
                        json.dumps(
                            {"files": {primary_path: ["-fsanitize=address"]}}
                        ),
                        json.dumps({"files": {st_path: ["-fno-rtti"]}}),
                        json.dumps({"files": {exec_path: ["--cfg=exec_flag"]}}),
                    ]
                )
            ]
        )

        aquery_expr = 'mnemonic("Rustc|CppCompile|CppLink", //pkg:mixed_bundle)'
        contents = bazel_build_args.query_response_file_contents_from_bazel(
            {primary_path, st_path, exec_path},
            mock_launcher,
            ["--config=fuchsia_platform"],
            bazel_target=aquery_expr,
        )

        self.assertEqual(len(mock_launcher.command_runner.results), 1)
        cquery_expr = mock_launcher.command_runner.results[0].args[-1]
        self.assertNotIn("mnemonic(", cquery_expr)
        self.assertEqual(
            cquery_expr,
            'filter("[.](build_flags|final_build_flags)$", deps((//pkg:mixed_bundle)))',
        )
        self.assertEqual(
            contents.lookup_file(primary_path), ["-fsanitize=address"]
        )
        self.assertEqual(contents.lookup_file(st_path), ["-fno-rtti"])
        self.assertEqual(contents.lookup_file(exec_path), ["--cfg=exec_flag"])

    def test_unwrap_aquery_target_expr_variants(self) -> None:
        cases = [
            (
                'mnemonic("CppCompile", //pkg:foo)',
                "//pkg:foo",
            ),
            (
                "mnemonic('CppCompile', //pkg:foo)",
                "//pkg:foo",
            ),
            (
                "mnemonic(CppCompile, //pkg:foo)",
                "//pkg:foo",
            ),
            (
                'inputs(".*\\.cc$", outputs(\'.*\\.o$\', mnemonic("CppCompile", //pkg:foo)))',
                "//pkg:foo",
            ),
            (
                'outputs("foo(1,2)", //pkg:bar)',
                "//pkg:bar",
            ),
            (
                "mnemonic('CppCompile', //pkg:a) + mnemonic(\"Rustc\", //pkg:b)",
                "(//pkg:a) + (//pkg:b)",
            ),
            (
                'deps(mnemonic("CppCompile", //pkg:a))',
                "deps((//pkg:a))",
            ),
            (
                "//pkg:inputs_lib + //pkg:mnemonic_tool",
                "//pkg:inputs_lib + //pkg:mnemonic_tool",
            ),
        ]
        for expr, expected in cases:
            self.assertEqual(
                bazel_build_args._unwrap_aquery_target_expr(expr),
                expected,
                msg=f"For expr [{expr}]",
            )

    def test_query_falls_back_to_deps_when_direct_set_cquery_fails(
        self,
    ) -> None:
        slash_path = "bazel-out/fuchsia_platform_x64-fastbuild/bin/src/starnix/kernel/vdso/vdso_lib.actual/vdso_lib.cpp_compile.build_flags"
        mock_launcher = build_utils.MockBazelLauncher()
        mock_launcher.command_runner.push_result(
            7,
            "",
            "ERROR: no such package 'src/starnix/kernel/vdso/vdso_lib.actual'",
        )
        mock_launcher.command_runner.push_result(
            0,
            json.dumps({"files": {slash_path: ["-fPIC"]}}),
            "",
        )

        contents = bazel_build_args.query_response_file_contents_from_bazel(
            {slash_path},
            mock_launcher,
            ["--config=fuchsia_platform"],
            bazel_target="//src/starnix/kernel/vdso:vdso_lib",
        )

        self.assertEqual(len(mock_launcher.command_runner.results), 2)
        self.assertEqual(
            mock_launcher.command_runner.results[1].args[-1],
            'filter("[.](build_flags|final_build_flags)$", deps((//src/starnix/kernel/vdso:vdso_lib)))',
        )
        self.assertEqual(contents.lookup_file(slash_path), ["-fPIC"])

    def test_query_reraises_direct_set_error_without_bazel_target(self) -> None:
        path = "bazel-out/k8-fastbuild/bin/src/foo.cpp_compile.build_flags"
        mock_launcher = build_utils.MockBazelLauncher()
        mock_launcher.command_runner.push_result(7, "", "ERROR: query failed")

        with self.assertRaises(RuntimeError):
            bazel_build_args.query_response_file_contents_from_bazel(
                {path},
                mock_launcher,
                ["--config=host"],
                bazel_target=None,
            )


class GetBazelExpandedActionsTest(unittest.TestCase):
    def test_params_file_only_uses_disk_for_that_action(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            (execroot / "link.params").write_text("-Wl,--as-needed\n")

            aquery_json = json.dumps(
                {
                    "targets": [{"id": 1, "label": "//src:main"}],
                    "configuration": [{"id": 1, "mnemonic": "k8-fastbuild"}],
                    "actions": [
                        {
                            "targetId": 1,
                            "mnemonic": "CppCompile",
                            "configurationId": 1,
                            "arguments": [
                                "clang++",
                                "@bazel-out/k8-fastbuild/bin/src/main.compile_common.build_flags",
                            ],
                        },
                        {
                            "targetId": 1,
                            "mnemonic": "CppLink",
                            "configurationId": 1,
                            "arguments": ["clang++", "@link.params"],
                        },
                    ],
                }
            )
            cquery_json = json.dumps(
                {
                    "files": {
                        "bazel-out/k8-fastbuild/bin/src/main.compile_common.build_flags": [
                            "-DSTATIC_FLAG"
                        ]
                    }
                }
            )
            mock_launcher = build_utils.MockBazelLauncher()
            mock_launcher.push_expected_outputs([aquery_json, cquery_json])

            expanded = bazel_build_args.get_bazel_expanded_actions(
                bazel_launcher=mock_launcher,
                bazel_execroot=str(execroot),
                bazel_target="//src:main",
                config_args=["--config=host"],
                read_response_files=False,
            )

            self.assertEqual(len(expanded), 2)
            # CppCompile used static cquery (no disk file created for it!)
            self.assertListEqual(expanded[0].args, ["clang++", "-DSTATIC_FLAG"])
            self.assertEqual(expanded[0].warnings, [])
            # CppLink expanded its .params file from disk without poisoning CppCompile
            self.assertListEqual(
                expanded[1].args, ["clang++", "-Wl,--as-needed"]
            )
            self.assertEqual(expanded[1].warnings, [])

    def test_get_bazel_expanded_actions_dynamic(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            flags_file = (
                execroot
                / "bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags"
            )
            flags_file.parent.mkdir(parents=True, exist_ok=True)
            flags_file.write_text("-DDYNAMIC_FLAG\n")

            aquery_json = json.dumps(
                {
                    "targets": [{"id": 1, "label": "//src:main"}],
                    "configuration": [{"id": 1, "mnemonic": "k8-fastbuild"}],
                    "actions": [
                        {
                            "targetId": 1,
                            "mnemonic": "CppCompile",
                            "configurationId": 1,
                            "arguments": [
                                "exec",
                                "clang",
                                "@bazel-out/k8-fastbuild/bin/src/main.cpp_compile.build_flags",
                            ],
                            "environmentVariables": [
                                {"key": "FOO", "value": "foo"}
                            ],
                        }
                    ],
                }
            )
            mock_launcher = build_utils.MockBazelLauncher()
            mock_launcher.push_expected_outputs([aquery_json])

            expanded = bazel_build_args.get_bazel_expanded_actions(
                bazel_launcher=mock_launcher,
                bazel_execroot=str(execroot),
                bazel_target="//src:main",
                config_args=["--config=fuchsia"],
                read_response_files=True,
            )

            self.assertEqual(len(expanded), 1)
            self.assertListEqual(
                expanded[0].args, ["exec", "clang", "-DDYNAMIC_FLAG"]
            )
            self.assertListEqual(expanded[0].env_vars, ["FOO=foo"])
            self.assertEqual(len(expanded[0].warnings), 0)

    def test_get_bazel_expanded_actions_slash_in_target_name(self) -> None:
        slash_path = "bazel-out/fuchsia_platform_x64-fastbuild/bin/src/starnix/kernel/vdso/vdso_lib.actual/vdso_lib.cpp_compile.build_flags"
        aquery_json = json.dumps(
            {
                "targets": [
                    {
                        "id": 1,
                        "label": "@@//src/starnix/kernel/vdso:vdso_lib.actual/vdso_lib",
                    }
                ],
                "configuration": [
                    {"id": 1, "mnemonic": "fuchsia_platform_x64-fastbuild"}
                ],
                "actions": [
                    {
                        "targetId": 1,
                        "mnemonic": "CppCompile",
                        "configurationId": 1,
                        "arguments": ["clang++", f"@{slash_path}"],
                    }
                ],
            }
        )
        cquery_json = json.dumps({"files": {slash_path: ["-fPIC"]}})
        mock_launcher = build_utils.MockBazelLauncher()
        mock_launcher.push_expected_outputs([aquery_json, cquery_json])

        expanded = bazel_build_args.get_bazel_expanded_actions(
            bazel_launcher=mock_launcher,
            bazel_execroot="/unused",
            bazel_target="//src/starnix/kernel/vdso:vdso_lib",
            config_args=["--config=fuchsia_platform"],
            read_response_files=False,
        )

        self.assertEqual(len(expanded), 1)
        self.assertListEqual(expanded[0].args, ["clang++", "-fPIC"])
        self.assertEqual(expanded[0].warnings, [])
        # Direct set(...) cquery used the exact package boundary without fallback.
        self.assertEqual(len(mock_launcher.command_runner.results), 2)
        self.assertEqual(
            mock_launcher.command_runner.results[1].args[-1],
            "set('@@//src/starnix/kernel/vdso:vdso_lib.actual/vdso_lib.cpp_compile.build_flags')",
        )

    def test_query_response_file_contents_quotes_plus_in_target_names(
        self,
    ) -> None:
        plus_path = (
            "bazel-out/k8-fastbuild/bin/sdk/lib/stdcompat/test/"
            "stdcompat-c++-17.cpp_compile.build_flags"
        )
        mock_launcher = build_utils.MockBazelLauncher()
        mock_launcher.push_expected_outputs(
            [json.dumps({"files": {plus_path: ["-std=c++17"]}})]
        )

        contents = bazel_build_args.query_response_file_contents_from_bazel(
            response_paths={plus_path},
            bazel_launcher=mock_launcher,
            config_args=["--config=host"],
            bazel_target=None,
        )

        self.assertEqual(contents.lookup_file(plus_path), ["-std=c++17"])
        self.assertEqual(
            mock_launcher.command_runner.results[0].args[-1],
            "set('@@//sdk/lib/stdcompat/test:stdcompat-c++-17.cpp_compile.build_flags')",
        )

    def test_cpp_link_outputting_process_wrapper_uses_shlex(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_dir:
            execroot = Path(tmp_dir)
            (execroot / "link.params").write_text(
                "-o\nbin/process_wrapper\n'-Wl,-z,relro'\n"
            )

            aquery_json = json.dumps(
                {
                    "targets": [
                        {"id": 1, "label": "//third_party:process_wrapper"}
                    ],
                    "configuration": [{"id": 1, "mnemonic": "k8-opt"}],
                    "actions": [
                        {
                            "targetId": 1,
                            "mnemonic": "CppLink",
                            "configurationId": 1,
                            "arguments": [
                                "clang++",
                                "bin/process_wrapper",
                                "@link.params",
                            ],
                        }
                    ],
                }
            )
            mock_launcher = build_utils.MockBazelLauncher()
            mock_launcher.push_expected_outputs([aquery_json])

            expanded = bazel_build_args.get_bazel_expanded_actions(
                bazel_launcher=mock_launcher,
                bazel_execroot=str(execroot),
                bazel_target="//third_party:process_wrapper",
                config_args=["--config=host"],
                read_response_files=False,
            )

            self.assertEqual(len(expanded), 1)
            self.assertListEqual(
                expanded[0].args,
                [
                    "clang++",
                    "bin/process_wrapper",
                    "-o",
                    "bin/process_wrapper",
                    "-Wl,-z,relro",
                ],
            )
            self.assertEqual(expanded[0].warnings, [])

    def test_static_env_file_expansion_and_warnings(self) -> None:
        resolved_sep_path = (
            "bazel-out/k8-fastbuild/bin/pkg/a.rustc_env_file.build_flags"
        )
        resolved_eq_path = (
            "bazel-out/k8-fastbuild/bin/pkg/b.rustc_env_file.build_flags"
        )
        unresolved_bf_path = (
            "bazel-out/k8-fastbuild/bin/pkg/missing.rustc_env_file.build_flags"
        )
        user_env_path = "bazel-out/k8-fastbuild/bin/pkg/user.env"
        contents = bazel_build_args.ResponseFileContentMap(
            env_files={
                resolved_sep_path: ["FOO=1"],
                resolved_eq_path: ["BAR=2"],
            }
        )

        result = bazel_build_args.expand_args_with_response_contents(
            [
                "rustc",
                "--env-file",
                resolved_sep_path,
                f"--env-file={resolved_eq_path}",
                "--env-file",
                unresolved_bf_path,
                f"--env-file={user_env_path}",
            ],
            {"EXISTING": "0"},
            contents,
        )

        self.assertListEqual(
            result.expanded_args,
            [
                "rustc",
                "--env-file",
                unresolved_bf_path,
                f"--env-file={user_env_path}",
            ],
        )
        self.assertListEqual(result.env_vars, ["EXISTING=0", "FOO=1", "BAR=2"])
        self.assertEqual(len(result.warnings), 2)
        self.assertIn("Could not resolve Rust env vars", result.warnings[0])
        self.assertIn("cannot be expanded with queries", result.warnings[1])


if __name__ == "__main__":
    unittest.main()
