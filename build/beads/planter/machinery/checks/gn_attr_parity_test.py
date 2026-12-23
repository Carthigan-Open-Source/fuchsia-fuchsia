#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Tests for gn_attr_parity.sh."""

import json
import os
import subprocess
import tempfile
import unittest

CHECKS_DIR = os.path.dirname(os.path.abspath(__file__))
SCRIPT = os.path.join(CHECKS_DIR, "gn_attr_parity.sh")

HEADER = """\
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""


def _git(repo: str, *args: str) -> str:
    return subprocess.check_output(
        ["git", "-C", repo, *args], text=True
    ).strip()


def _write_file(repo: str, rel_path: str, content: str) -> None:
    full_path = os.path.join(repo, rel_path)
    os.makedirs(os.path.dirname(full_path), exist_ok=True)
    with open(full_path, "w", encoding="utf-8") as f:
        f.write(content)


def _init_repo(repo: str, files: dict[str, str]) -> str:
    _git(repo, "init", "-q")
    _git(repo, "config", "user.email", "test@example.com")
    _git(repo, "config", "user.name", "Test User")
    for rel_path, content in files.items():
        _write_file(repo, rel_path, content)
    _git(repo, "add", ".")
    _git(repo, "commit", "-q", "-m", "initial")
    return _git(repo, "rev-parse", "HEAD")


def _run_check(
    repo: str,
    pkg: str,
    base: str,
    changed_files: list[str] | None = None,
) -> list[dict[str, object]]:
    env = {k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")}
    env.update(
        {
            "PLANTER_WORKDIR": repo,
            "PLANTER_TARGET_DIR": pkg,
            "PLANTER_CHANGE_BASE": base,
            "PLANTER_RESOLVED_CHANGE_BASE": base,
            "PLANTER_SKIP_DIFF_COVERAGE": "1",
        }
    )
    if changed_files is not None:
        env["PLANTER_CHANGED_FILES"] = "\n".join(changed_files)
    res = subprocess.run(
        ["bash", SCRIPT],
        env=env,
        capture_output=True,
        text=True,
        check=True,
    )
    return json.loads(res.stdout)


def _test_args_findings(
    repo: str, pkg: str, base: str
) -> list[dict[str, object]]:
    return [
        f
        for f in _run_check(repo, pkg, base)
        if f["category"] == "test_args_dropped_or_modified"
    ]


class GnAttrParityTestArgsTest(unittest.TestCase):
    def _migrated_gn(self, pkg: str) -> str:
        return (
            "if (is_host) {\n"
            '  bazel_test_suite("host_tests") {\n'
            f'    bazel_test_suite_target = "//{pkg}:host_tests"\n'
            "  }\n"
            "}\n"
            'group("tests") {\n'
            "  testonly = true\n"
            '  deps = [ ":host_tests($host_toolchain)" ]\n'
            "}\n"
        )

    def _migrated_bazel(self, test_args: list[str] | None = None) -> str:
        args_line = (
            f"    test_args = {json.dumps(test_args)},\n"
            if test_args is not None
            else ""
        )
        return (
            HEADER
            + 'load("//build/bazel/rules/host_tests:defs.bzl", "host_py_test")\n\n'
            + "host_py_test(\n"
            + '    name = "wrapper_test",\n'
            + '    main = "test_wrapper.py",\n'
            + '    srcs = ["test_wrapper.py"],\n'
            + args_line
            + ")\n"
        )

    def test_ignores_host_test_wrapper_rebase_path_only(self) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        "if (is_host) {\n"
                        '  host_test("wrapper_test") {\n'
                        "    binary_path = python_exe_src\n"
                        "    args = [\n"
                        '      rebase_path("${target_out_dir}/test_wrapper.py", root_build_dir),\n'
                        "    ]\n"
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/test_wrapper.py": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(tmpdir, f"{pkg}/BUILD.bazel", self._migrated_bazel())
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

    def test_ignores_multiline_and_concatenated_rebase_path_and_interpolations(
        self,
    ) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        '_wrapper_name = "test_wrapper.py"\n'
                        '_rebased_var = rebase_path("fixture.json", root_build_dir)\n'
                        '_interp_var = "${target_out_dir}/generated.py"\n'
                        "if (is_host) {\n"
                        '  host_test("wrapper_test") {\n'
                        "    binary_path = python_exe_src\n"
                        "    args = [\n"
                        "      rebase_path(\n"
                        '          "${target_out_dir}/test_wrapper.py",\n'
                        "          root_build_dir,\n"
                        "      ),\n"
                        '      rebase_path("data/input.json", root_build_dir),\n'
                        '      rebase_path(get_label_info(":tool", "target_out_dir") + "/tool", root_build_dir),\n'
                        '      "--input=" + rebase_path("data/cfg.json", root_build_dir),\n'
                        '      rebase_path("data/dir", root_build_dir) + "/leaf",\n'
                        "      rebase_path(_wrapper_name, root_build_dir),\n"
                        "      _rebased_var,\n"
                        "      _interp_var,\n"
                        '      "${target_gen_dir}/direct.py",\n'
                        '      "--out=$target_gen_dir/out",\n'
                        '      "--strict",\n'
                        '      "--email=user@example.com",\n'
                        '      "--literal=rebase_path(x)",\n'
                        '      "--cost=100$",\n'
                        "    ]\n"
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/test_wrapper.py": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(
                    [
                        "--strict",
                        "--email=user@example.com",
                        "--literal=rebase_path(x)",
                        "--cost=100$",
                    ]
                ),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            # Dropping a real literal flag must still be reported, without
            # reporting ignored rebase_path or GN interpolation strings.
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(
                    [
                        "--email=user@example.com",
                        "--literal=rebase_path(x)",
                        "--cost=100$",
                    ]
                ),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)
            msg = str(findings[0]["message"])
            self.assertIn("--strict", msg)
            self.assertNotIn("test_wrapper.py", msg)
            self.assertNotIn("data/input.json", msg)
            self.assertNotIn("data/cfg.json", msg)
            self.assertNotIn("--input=", msg)
            self.assertNotIn("/leaf", msg)
            self.assertNotIn("fixture.json", msg)
            self.assertNotIn("target_gen_dir", msg)
            self.assertNotIn("target_out_dir", msg)

            # Dropping a literal flag that looks like a rebase_path substring
            # or contains an email `@` must also still be reported.
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(["--strict", "--cost=100$"]),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)
            msg = str(findings[0]["message"])
            self.assertIn("--email=user@example.com", msg)
            self.assertIn("--literal=rebase_path(x)", msg)

    def test_top_level_list_and_gn_string_escapes(self) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        "_common_args = [\n"
                        '  rebase_path("data/a.txt", root_build_dir),\n'
                        '  "--verbose",\n'
                        '  "--from-var=foo\\$bar",\n'
                        "]\n"
                        "_only_paths = rebase_path(\n"
                        '  [ "data/b.txt" ],\n'
                        "  root_build_dir,\n"
                        ")\n"
                        "if (is_host) {\n"
                        '  host_test("wrapper_test") {\n'
                        "    binary_path = python_exe_src\n"
                        "    args = _common_args + _only_paths + [\n"
                        '      "--extra",\n'
                        '      "--pat=foo\\$bar",\n'
                        '      "--msg=\\"hi\\"",\n'
                        '      "--sep=a\\\\b",\n'
                        '      "--both=\\\\\\$x",\n'
                        '      "--interp=\\\\$target_gen_dir/x",\n'
                        "    ]\n"
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/test_wrapper.py": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            expected_args = [
                "--verbose",
                "--from-var=foo$bar",
                "--extra",
                "--pat=foo$bar",
                '--msg="hi"',
                "--sep=a\\b",
                "--both=\\$x",
            ]
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(expected_args),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(
                    [a for a in expected_args if a != "--verbose"]
                ),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)
            msg = str(findings[0]["message"])
            self.assertIn("--verbose", msg)
            self.assertNotIn("data/a.txt", msg)
            self.assertNotIn("data/b.txt", msg)
            self.assertNotIn("target_gen_dir", msg)

            # Replacing GN `--pat=foo\$bar` (runtime `--pat=foo$bar`) with a
            # literal backslash in Bazel (`--pat=foo\$bar`) must still fail.
            for dropped in (
                "--from-var=foo$bar",
                "--pat=foo$bar",
                '--msg="hi"',
                "--sep=a\\b",
                "--both=\\$x",
            ):
                replacement = (
                    ["--pat=foo\\$bar"] if dropped == "--pat=foo$bar" else []
                )
                _write_file(
                    tmpdir,
                    f"{pkg}/BUILD.bazel",
                    self._migrated_bazel(
                        [a for a in expected_args if a != dropped] + replacement
                    ),
                )
                findings = _test_args_findings(tmpdir, pkg, base)
                self.assertEqual(len(findings), 1, (dropped, findings))
                self.assertIn(dropped, str(findings[0]["message"]))

    def test_ignores_affixes_concatenated_with_interpolations_and_stripped_vars(
        self,
    ) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        '_rebased_var = rebase_path("fixture.json", root_build_dir)\n'
                        '_interp_var = "${target_out_dir}/gen.json"\n'
                        "if (is_host) {\n"
                        '  host_test("wrapper_test") {\n'
                        "    binary_path = python_exe_src\n"
                        "    args = [\n"
                        '      "--out=" + "${target_gen_dir}/out",\n'
                        '      "${target_gen_dir}/dir" + "/leaf",\n'
                        '      "--input=" + _rebased_var,\n'
                        '      _rebased_var + "/sub",\n'
                        '      "--cfg=" + _interp_var,\n'
                        '      "--strict",\n'
                        "    ]\n"
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/test_wrapper.py": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(["--strict"]),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel([]),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)
            msg = str(findings[0]["message"])
            self.assertIn("--strict", msg)
            for leaked in ("--out=", "/leaf", "--input=", "/sub", "--cfg="):
                self.assertNotIn(leaked, msg)

    def test_empty_string_literal_does_not_corrupt_subsequent_args(
        self,
    ) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        "if (is_host) {\n"
                        '  host_test("wrapper_test") {\n'
                        "    binary_path = python_exe_src\n"
                        '    args = [ "", "--strict", "", "--verbose" ]\n'
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/test_wrapper.py": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(["--strict", "--verbose"]),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                self._migrated_bazel(["--verbose"]),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)
            msg = str(findings[0]["message"])
            self.assertIn('args = ["--strict", "--verbose"]', msg)

    def test_unescapes_make_variable_dollar_in_test_args(self) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        "if (is_host) {\n"
                        '  go_test("example_test") {\n'
                        "    args = [\n"
                        '      "-test.run",\n'
                        r'      "^TestExample\$",' + "\n"
                        '      "-flag",\n'
                        "    ]\n"
                        "  }\n"
                        "}\n"
                    ),
                    f"{pkg}/example_test.go": "package example\n",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                (
                    HEADER
                    + 'load("//build/bazel/rules/host_tests:host_go_test.bzl", "host_go_test")\n\n'
                    + "host_go_test(\n"
                    + '    name = "example_test",\n'
                    + '    srcs = ["example_test.go"],\n'
                    + "    test_args = [\n"
                    + '        "-test.run",\n'
                    + '        "^TestExample$$",\n'
                    + '        "-flag",\n'
                    + "    ],\n"
                    + ")\n"
                ),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                (
                    HEADER
                    + 'load("//build/bazel/rules/host_tests:host_go_test.bzl", "host_go_test")\n\n'
                    + "host_go_test(\n"
                    + '    name = "example_test",\n'
                    + '    srcs = ["example_test.go"],\n'
                    + "    test_args = [\n"
                    + '        "-test.run",\n'
                    + '        "^TestOther$$",\n'
                    + '        "-flag",\n'
                    + "    ],\n"
                    + ")\n"
                ),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)

    def test_unescapes_make_variable_dollar_in_args(self) -> None:
        pkg = "tools/example"
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(
                tmpdir,
                {
                    f"{pkg}/BUILD.gn": (
                        'rustc_test("example_test") {\n'
                        '  sources = [ "src/lib.rs" ]\n'
                        "  args = [\n"
                        '    "--",\n'
                        r'    "^TestExample\$",' + "\n"
                        '    "-flag",\n'
                        "  ]\n"
                        "}\n"
                    ),
                    f"{pkg}/src/lib.rs": "",
                },
            )
            _write_file(tmpdir, f"{pkg}/BUILD.gn", self._migrated_gn(pkg))
            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                (
                    HEADER
                    + 'load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")\n\n'
                    + "rustc_test(\n"
                    + '    name = "example_test",\n'
                    + '    srcs = ["src/lib.rs"],\n'
                    + "    args = [\n"
                    + '        "--",\n'
                    + '        "^TestExample$$",\n'
                    + '        "-flag",\n'
                    + "    ],\n"
                    + ")\n"
                ),
            )
            self.assertEqual(_test_args_findings(tmpdir, pkg, base), [])

            _write_file(
                tmpdir,
                f"{pkg}/BUILD.bazel",
                (
                    HEADER
                    + 'load("//build/bazel/rules/rust:rustc_test.bzl", "rustc_test")\n\n'
                    + "rustc_test(\n"
                    + '    name = "example_test",\n'
                    + '    srcs = ["src/lib.rs"],\n'
                    + "    args = [\n"
                    + '        "--",\n'
                    + '        "^TestOther$$",\n'
                    + '        "-flag",\n'
                    + "    ],\n"
                    + ")\n"
                ),
            )
            findings = _test_args_findings(tmpdir, pkg, base)
            self.assertEqual(len(findings), 1, findings)


class GnAttrParityStaleInnerGuardTest(unittest.TestCase):
    def _run_lib_migration(
        self, base_files: dict[str, str], bazel_text: str
    ) -> list[dict[str, object]]:
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, base_files)
            _write_file(tmpdir, "src/area/lib/BUILD.bazel", bazel_text)
            _write_file(
                tmpdir,
                "src/area/lib/BUILD.gn",
                HEADER
                + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
                + "if (is_fuchsia) {\n"
                + '  static_library("lib") {\n'
                + '    public = [ "api.h" ]\n'
                + '    sources = [ "api.cc" ]\n'
                + '    deps = [ "//src/area/dep" ]\n'
                + "  }\n"
                + "}\n",
            )
            findings = _run_check(
                tmpdir,
                "src/area/lib",
                base,
                ["src/area/lib/BUILD.bazel", "src/area/lib/BUILD.gn"],
            )
            return [
                f
                for f in findings
                if f["category"] == "unrequested_gn_condition"
            ]

    def test_stale_inner_is_fuchsia_with_unguarded_fuchsia_header_allowed(
        self,
    ) -> None:
        base_files = {
            "src/area/dep/BUILD.gn": HEADER
            + 'source_set("dep") {\n'
            + '  public = [ "common.h" ]\n'
            + "  if (is_fuchsia) {\n"
            + '    public += [ "f_only.h" ]\n'
            + "  }\n"
            + "}\n",
            "src/area/lib/api.h": '#include "src/area/dep/f_only.h"\n',
            "src/area/lib/api.cc": '#include "src/area/lib/api.h"\n',
            "src/area/lib/BUILD.gn": HEADER
            + 'static_library("lib") {\n'
            + '  public = [ "api.h" ]\n'
            + '  sources = [ "api.cc" ]\n'
            + '  deps = [ "//src/area/dep" ]\n'
            + "  if (is_fuchsia) {\n"
            + '    sources += [ "extra.cc" ]\n'
            + "  }\n"
            + "}\n",
        }
        bazel_text = (
            HEADER
            + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
            + "fx_cc_library(\n"
            + '    name = "lib",\n'
            + '    srcs = ["api.cc", "extra.cc"],\n'
            + '    hdrs = ["api.h"],\n'
            + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
            + '    deps = ["//src/area/dep"],\n'
            + ")\n"
        )
        self.assertEqual(self._run_lib_migration(base_files, bazel_text), [])

    def test_genuinely_multiplatform_inner_is_fuchsia_still_flagged(
        self,
    ) -> None:
        base_files = {
            "src/area/dep/BUILD.gn": HEADER
            + 'source_set("dep") {\n'
            + '  public = [ "common.h" ]\n'
            + "  if (is_fuchsia) {\n"
            + '    public += [ "f_only.h" ]\n'
            + "  }\n"
            + "}\n",
            "src/area/lib/api.h": (
                '#include "src/area/dep/common.h"\n'
                "#ifdef __Fuchsia__\n"
                '#include "src/area/dep/f_only.h"\n'
                "#endif\n"
            ),
            "src/area/lib/api.cc": '#include "src/area/lib/api.h"\n',
            "src/area/lib/BUILD.gn": HEADER
            + 'static_library("lib") {\n'
            + '  public = [ "api.h" ]\n'
            + '  sources = [ "api.cc" ]\n'
            + '  deps = [ "//src/area/dep" ]\n'
            + "  if (is_fuchsia) {\n"
            + '    sources += [ "extra.cc" ]\n'
            + "  }\n"
            + "}\n",
        }
        bazel_text = (
            HEADER
            + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
            + "fx_cc_library(\n"
            + '    name = "lib",\n'
            + '    srcs = ["api.cc", "extra.cc"],\n'
            + '    hdrs = ["api.h"],\n'
            + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
            + '    deps = ["//src/area/dep"],\n'
            + ")\n"
        )
        self.assertEqual(
            len(self._run_lib_migration(base_files, bazel_text)), 1
        )

    def test_stale_inner_is_fuchsia_with_unconditional_fuchsia_dep_allowed(
        self,
    ) -> None:
        base_files = {
            "src/area/dep/BUILD.gn": HEADER
            + "if (is_fuchsia) {\n"
            + '  source_set("dep") {\n'
            + '    public = [ "dep.h" ]\n'
            + "  }\n"
            + "}\n",
            "src/area/lib/api.h": "// header\n",
            "src/area/lib/api.cc": "// source\n",
            "src/area/lib/BUILD.gn": HEADER
            + 'static_library("lib") {\n'
            + '  public = [ "api.h" ]\n'
            + '  sources = [ "api.cc" ]\n'
            + '  deps = [ "//src/area/dep" ]\n'
            + "  if (is_fuchsia) {\n"
            + '    sources += [ "extra.cc" ]\n'
            + "  }\n"
            + "}\n",
        }
        bazel_text = (
            HEADER
            + 'load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")\n'
            + "fx_cc_library(\n"
            + '    name = "lib",\n'
            + '    srcs = ["api.cc", "extra.cc"],\n'
            + '    hdrs = ["api.h"],\n'
            + '    target_compatible_with = ["@platforms//os:fuchsia"],\n'
            + '    deps = ["//src/area/dep"],\n'
            + ")\n"
        )
        self.assertEqual(self._run_lib_migration(base_files, bazel_text), [])

    def test_default_toolchain_else_fallback_group_allowed(self) -> None:
        base_gn = (
            HEADER
            + 'fuchsia_package("pkg") {\n'
            + '  deps = [ ":comp" ]\n'
            + "}\n"
        )
        after_gn = (
            HEADER
            + "if (current_toolchain == default_toolchain) {\n"
            + '  bazel_fuchsia_package("pkg") {\n'
            + '    bazel_target = ":pkg"\n'
            + "  }\n"
            + "} else {\n"
            + '  group("pkg") {\n'
            + '    deps = [ ":pkg($default_toolchain)" ]\n'
            + "  }\n"
            + "}\n"
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, {"src/area/pkg/BUILD.gn": base_gn})
            _write_file(tmpdir, "src/area/pkg/BUILD.gn", after_gn)
            findings = _run_check(
                tmpdir, "src/area/pkg", base, ["src/area/pkg/BUILD.gn"]
            )
        unreq = [
            f for f in findings if f["category"] == "unrequested_gn_condition"
        ]
        self.assertEqual(unreq, [], unreq)

    def test_dual_template_if_else_kept_above_sentinel_allowed(self) -> None:
        shared_gn = (
            HEADER
            + "if (is_fuchsia) {\n"
            + '  source_set("dual") {\n'
            + '    sources = [ "f.cc" ]\n'
            + "  }\n"
            + "} else {\n"
            + '  group("dual") {\n'
            + "    deps = []\n"
            + "  }\n"
            + "}\n"
        )
        after_gn = (
            shared_gn
            + "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            + 'source_set("other") {}\n'
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, {"src/area/pkg/BUILD.gn": shared_gn})
            _write_file(tmpdir, "src/area/pkg/BUILD.gn", after_gn)
            findings = _run_check(
                tmpdir, "src/area/pkg", base, ["src/area/pkg/BUILD.gn"]
            )
        unreq = [
            f for f in findings if f["category"] == "unrequested_gn_condition"
        ]
        self.assertEqual(unreq, [], unreq)

    def test_e2e_test_rules_exempt_from_testonly_dropped_from_gn(self) -> None:
        base_gn = (
            HEADER
            + 'python_mobly_test("mobly_e2e") {\n'
            + "  testonly = true\n"
            + '  main_source = "t.py"\n'
            + "}\n"
            + 'go_test("emu_e2e") {\n'
            + "  testonly = true\n"
            + "}\n"
            + 'ffx_e2e_test("ffx_e2e") {\n'
            + "  testonly = true\n"
            + "}\n"
        )
        bazel_text = (
            HEADER
            + 'load("//build/bazel/rules/host_tests:python_mobly_test.bzl", "python_mobly_test")\n'
            + 'load("//build/bazel/rules/host_tests:emulator_go_test.bzl", "emulator_go_test")\n'
            + 'load("//src/developer/ffx/lib/e2e_emu:ffx_e2e_test.bzl", "ffx_e2e_test")\n'
            + 'python_mobly_test(name = "mobly_e2e", main = "t.py")\n'
            + 'emulator_go_test(name = "emu_e2e", product_bundle = ":pb")\n'
            + 'ffx_e2e_test(name = "ffx_e2e")\n'
        )
        with tempfile.TemporaryDirectory() as tmpdir:
            base = _init_repo(tmpdir, {"src/area/e2e/BUILD.gn": base_gn})
            os.remove(os.path.join(tmpdir, "src/area/e2e/BUILD.gn"))
            _write_file(tmpdir, "src/area/e2e/BUILD.bazel", bazel_text)
            findings = _run_check(
                tmpdir,
                "src/area/e2e",
                base,
                ["src/area/e2e/BUILD.gn", "src/area/e2e/BUILD.bazel"],
            )
        dropped = [
            f for f in findings if f["category"] == "testonly_dropped_from_gn"
        ]
        self.assertEqual(dropped, [], dropped)


if __name__ == "__main__":
    unittest.main()
