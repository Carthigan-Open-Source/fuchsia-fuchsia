#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.
"""Unit tests for analyze_migration_dag.py."""

import pathlib
import subprocess
import sys
import tempfile
import textwrap
import unittest

import analyze_migration_dag as amd


def _write_build_file(root: pathlib.Path, rel_path: str, content: str) -> None:
    path = root / rel_path
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(textwrap.dedent(content))


class AnalyzeMigrationDagTest(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory()
        self.root = pathlib.Path(self._tmp.name)
        amd.load_third_party_map.cache_clear()
        amd.parse_build_gn_targets_and_tests.cache_clear()
        amd._read_clean_bazel_file.cache_clear()
        amd._parse_bazel_file.cache_clear()
        amd.load_known_bazel2gn_gn_templates.cache_clear()
        amd.load_bazel2gn_config_gn_templates.cache_clear()

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def test_kernel_package_preserves_intra_kernel_deps_and_flags_kernel_rust_mod(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "zircon/kernel/lib/debug/BUILD.gn",
            'source_set("debug") {}\n',
        )
        _write_build_file(
            self.root,
            "zircon/kernel/dev/pdev/power/BUILD.gn",
            """
            source_set("power") {
              deps = [
                ":power-rs",
                "//zircon/kernel/lib/debug",
                "//zircon/kernel/switch:asan",
              ]
            }
            kernel_rust_mod("power-rs") {
              deps = [ "//zircon/kernel/lib/debug" ]
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//zircon/kernel/dev/pdev/power:power"]
        )

        self.assertIn(
            "//zircon/kernel/lib/debug:debug",
            edges["//zircon/kernel/dev/pdev/power:power"],
        )
        self.assertNotIn(
            "//zircon/kernel/switch:asan",
            edges["//zircon/kernel/dev/pdev/power:power"],
        )
        self.assertEqual(
            statuses["//zircon/kernel/dev/pdev/power:power-rs"][0],
            "HARD_BLOCKER",
        )
        self.assertEqual(
            statuses["//zircon/kernel/lib/debug:debug"][0],
            "UNMIGRATED_IN_SCOPE",
        )

    def test_non_kernel_package_ignores_is_kernel_zircon_deps(self) -> None:
        _write_build_file(
            self.root,
            "zircon/kernel/lib/ktl/BUILD.gn",
            'source_set("ktl") {}\n',
        )
        _write_build_file(
            self.root,
            "sdk/lib/fit/BUILD.gn",
            """
            source_set("fit") {
              if (is_kernel) {
                deps = [ "//zircon/kernel/lib/ktl" ]
              }
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(self.root, ["//sdk/lib/fit:fit"])

        self.assertEqual(edges["//sdk/lib/fit:fit"], set())
        self.assertNotIn("//zircon/kernel/lib/ktl:ktl", statuses)

    def test_bazel_wrapper_templates_and_toolchain_qualified_labels(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/sys/pkg/BUILD.gn",
            'bazel_fuchsia_package("pkg") { bazel_target = "//src/sys/pkg:pkg" }\n',
        )
        _write_build_file(
            self.root,
            "tools/helper/BUILD.gn",
            'bazel_host_tool("helper") { bazel_target = "//tools/helper:helper" }\n',
        )
        _write_build_file(
            self.root,
            "src/consumer/BUILD.gn",
            """
            source_set("consumer") {
              deps = [
                "//src/sys/pkg:pkg",
                "//tools/helper:helper($host_toolchain)",
                "//src/$dynamic_dir:ignored",
              ]
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//src/consumer:consumer"]
        )

        self.assertEqual(
            edges["//src/consumer:consumer"],
            {"//src/sys/pkg:pkg", "//tools/helper:helper"},
        )
        self.assertEqual(statuses["//src/sys/pkg:pkg"][0], "MIGRATED_READY")
        self.assertEqual(statuses["//tools/helper:helper"][0], "MIGRATED_READY")

    def test_kernel_crate_templates_are_hard_blockers(self) -> None:
        _write_build_file(
            self.root,
            "zircon/kernel/lib/efi/BUILD.gn",
            """
            kernel_bindgen_crate("efi-bindings") {
              deps = [ "//third_party/rust_crates:zerocopy" ]
            }
            kernel_rust_crate("efi-rs") {
              deps = [ ":efi-bindings" ]
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//zircon/kernel/lib/efi:efi-rs"]
        )

        self.assertIn(
            "//zircon/kernel/lib/efi:efi-bindings",
            edges["//zircon/kernel/lib/efi:efi-rs"],
        )
        self.assertEqual(
            statuses["//zircon/kernel/lib/efi:efi-rs"][0], "HARD_BLOCKER"
        )
        self.assertIn(
            "kernel_rust_crate.gni",
            statuses["//zircon/kernel/lib/efi:efi-rs"][1],
        )
        self.assertEqual(
            statuses["//zircon/kernel/lib/efi:efi-bindings"][0],
            "HARD_BLOCKER",
        )
        self.assertIn(
            "kernel_bindgen_crate.gni",
            statuses["//zircon/kernel/lib/efi:efi-bindings"][1],
        )

    def test_bazel_ffx_tool_wrapper_without_build_bazel_is_migrated(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/developer/ffx/tools/echo/BUILD.gn",
            'bazel_ffx_tool("ffx_echo") { output_name = "ffx-echo" }\n',
        )
        _write_build_file(
            self.root,
            "src/consumer/BUILD.gn",
            """
            group("consumer") {
              deps = [
                "//src/developer/ffx/tools/echo:ffx_echo($host_toolchain)",
              ]
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//src/consumer:consumer"]
        )

        self.assertEqual(
            edges["//src/consumer:consumer"],
            {"//src/developer/ffx/tools/echo:ffx_echo"},
        )
        status = statuses["//src/developer/ffx/tools/echo:ffx_echo"]
        self.assertEqual(status[0], "MIGRATED_READY")
        self.assertIn("bazel_ffx_tool", status[1])

    def test_build_gn_cli_skips_test_aggregator_groups(self) -> None:
        _write_build_file(
            self.root,
            "src/lib/foo/BUILD.gn",
            """
            source_set("foo") {}
            group("tests") {
              testonly = true
              deps = [ "child:tests" ]
            }
            group("kernel-tests") {
              testonly = true
              deps = [ "child:kernel-tests" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/lib/foo/child/BUILD.gn",
            """
            test("child_test") {}
            group("tests") { testonly = true deps = [ ":child_test" ] }
            group("kernel-tests") { testonly = true deps = [ ":child_test" ] }
            """,
        )

        script_path = pathlib.Path(amd.__file__).resolve()
        completed = subprocess.run(
            [
                sys.executable,
                str(script_path),
                "//src/lib/foo/BUILD.gn",
                "--fuchsia-dir",
                str(self.root),
            ],
            capture_output=True,
            text=True,
            check=True,
        )

        self.assertIn("//src/lib/foo:foo", completed.stdout)
        self.assertNotIn("child_test", completed.stdout)

    def test_driver_templates_are_unmigrated_in_scope(self):
        _write_build_file(
            self.root,
            "src/devices/example/BUILD.gn",
            """
            fuchsia_cc_driver("cc_drv") {
              sources = [ "driver.cc" ]
            }
            fuchsia_rust_driver("rust_drv") {
              sources = [ "src/lib.rs" ]
            }
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/devices/example:cc_drv",
                "//src/devices/example:rust_drv",
            ],
        )

        self.assertEqual(
            statuses["//src/devices/example:cc_drv"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//src/devices/example:rust_drv"][0],
            "UNMIGRATED_IN_SCOPE",
        )

    def test_gn_targets_bridge_wrapper_is_not_migrated_and_expands_deps(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/dep/BUILD.gn",
            'rustc_library("dep") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/svc/BUILD.gn",
            """
            rustc_library("lib") {
              deps = [ "//src/example/dep:dep" ]
            }
            rustc_binary("svc_bin") {
              output_name = "svc"
              deps = [ ":lib" ]
            }
            fuchsia_component("svc_comp") {
              deps = [ ":svc_bin" ]
            }
            fuchsia_package("svc") {
              deps = [ ":svc_comp" ]
            }
            export_fuchsia_package_to_bazel("svc_for_bazel") {
              package = ":svc"
            }
            group("svc_group") {
              deps = [ ":svc" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/svc/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")

            exports_files(["config/settings"])

            fuchsia_prebuilt_package(
                name = "svc",
                applicable_licenses = ["@gn_targets//src/example/svc:svc.license"],
                archive = "@gn_targets//src/example/svc:svc",
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/consumer/BUILD.gn",
            """
            group("consumer") {
              deps = [
                "//src/example/svc:svc",
                "//src/example/svc:svc_for_bazel",
              ]
            }
            """,
        )

        (
            edges,
            gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//src/example/consumer:consumer"]
        )

        # The @gn_targets// wrapper must NOT be classified as MIGRATED_READY,
        # and its underlying GN dependencies must still be expanded.
        self.assertEqual(
            statuses["//src/example/svc:svc"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertIn("@gn_targets//", statuses["//src/example/svc:svc"][1])
        self.assertIn(
            "fuchsia_prebuilt_package", statuses["//src/example/svc:svc"][1]
        )
        self.assertEqual(
            statuses["//src/example/svc:svc_for_bazel"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertIn(
            "//src/example/svc:svc",
            edges["//src/example/svc:svc_for_bazel"],
        )
        # Sibling targets in a bridge-only @rules_fuchsia// BUILD.bazel must
        # also be flagged rather than scheduled for platform-rule mixing.
        self.assertEqual(
            statuses["//src/example/svc:svc_bin"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/svc:lib"][0], "SDK_BRIDGE_BLOCKER"
        )
        # Upstream dependencies outside the bridge package stay unblocked.
        self.assertEqual(
            statuses["//src/example/dep:dep"][0], "UNMIGRATED_IN_SCOPE"
        )

        waves, _prereqs, _indeg, _has_cycle = amd.kahn_topological_sort(
            edges, statuses
        )
        wave_of = {n: idx for idx, wave in enumerate(waves) for n in wave}
        phase_a, phase_b, _pkg_targets, _pkg_edges = amd.plan_stacked_cls(
            edges, statuses, wave_of, all_gn_info=gn_info
        )
        phase_a_pkgs = {p for _, pkgs in phase_a for p in pkgs}
        phase_b_pkgs = {p for _, pkgs in phase_b for p in pkgs}
        self.assertIn("//src/example/dep", phase_a_pkgs)
        self.assertIn("//src/example/svc", phase_b_pkgs)
        self.assertIn("//src/example/consumer", phase_b_pkgs)
        self.assertTrue(
            any(
                kind == "SDK_BRIDGE_BLOCKER" and "//src/example/svc" in pkgs
                for kind, pkgs in phase_b
            )
        )

    def test_bazel_input_and_alias_gn_targets_wrappers_are_bridge_blockers(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/bridge/BUILD.gn",
            """
            action("gen") {}
            action("var_gen") {}
            bazel_input_file("gen_input") {
              generator = ":gen"
            }
            group("gen_alias") {
              deps = [ ":gen" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/bridge/BUILD.bazel",
            """
            _VAR_TARGET = "@gn_targets//src/example/bridge:var_gen"

            bazel_input(
                name = "gen",
                src = "@gn_targets//src/example/bridge:gen",
            )

            bazel_input(
                name = "var_gen",
                src = _VAR_TARGET,
            )

            alias(
                name = "gen_alias",
                actual = ":gen",
            )
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/bridge:gen_input",
                "//src/example/bridge:gen_alias",
                "//src/example/bridge:var_gen",
            ],
        )

        self.assertIn(
            "//src/example/bridge:gen",
            edges["//src/example/bridge:gen_input"],
        )
        for label in (
            "//src/example/bridge:gen",
            "//src/example/bridge:var_gen",
            "//src/example/bridge:gen_input",
            "//src/example/bridge:gen_alias",
        ):
            self.assertEqual(statuses[label][0], "SDK_BRIDGE_BLOCKER", label)

    def test_mixed_platform_and_gn_targets_bridge_file(self) -> None:
        _write_build_file(
            self.root,
            "src/example/mixed/BUILD.gn",
            """
            source_set("lib") {}
            source_set("extra") {}
            fuchsia_driver_package("pkg") {
              deps = [ ":lib" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/mixed/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")
            load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

            fx_cc_library(
                name = "lib",
                srcs = ["lib.cc"],
            )

            fuchsia_prebuilt_package(
                name = "pkg",
                archive = "@gn_targets//src/example/mixed:pkg",
            )
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/mixed:lib",
                "//src/example/mixed:extra",
                "//src/example/mixed:pkg",
            ],
        )

        self.assertEqual(
            statuses["//src/example/mixed:lib"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//src/example/mixed:pkg"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/mixed:extra"][0], "UNMIGRATED_IN_SCOPE"
        )

    def test_rules_fuchsia_and_fuchsia_sdk_targets_vs_dual_mode_platform_targets(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/sdk_fidl/BUILD.gn",
            'fidl("example.proto") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/sdk_fidl/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_fidl_library")

            fuchsia_fidl_library(
                name = "example.proto",
                srcs = ["example.fidl"],
                cc_bindings = ["cpp"],
                deps = ["@fuchsia_sdk//fidl/zx"],
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_cc/BUILD.gn",
            """
            source_set("helper") {}
            source_set("sibling") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_cc/BUILD.bazel",
            """
            load("@rules_cc//cc:cc_library.bzl", "cc_library")

            cc_library(
                name = "helper",
                hdrs = ["helper.h"],
                deps = ["@fuchsia_sdk//pkg/fit"],
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_drv/BUILD.gn",
            """
            bazel_driver_package("drv") {
              bazel_target = "//src/example/sdk_drv:drv"
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_drv/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_package")

            fuchsia_package(name = "drv")
            """,
        )
        _write_build_file(
            self.root,
            "src/example/dual_cc/BUILD.gn",
            'source_set("dual") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/dual_cc/BUILD.bazel",
            """
            load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

            fx_cc_library(
                name = "dual",
                srcs = ["dual.cc"],
                deps = select({
                    "//build/bazel/platforms:is_fuchsia_platform": ["//sdk/lib/fit"],
                    "//build/bazel/platforms:is_fuchsia_with_sdk_rules": ["@fuchsia_sdk//pkg/fit"],
                    "//conditions:default": [],
                }),
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/dual_fidl/BUILD.gn",
            'fidl("example.dual") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/dual_fidl/BUILD.bazel",
            """
            load(
                "@rules_fuchsia//fuchsia:defs.bzl",
                "fuchsia_cc_library",
                "fuchsia_fidl_library",
            )
            load("//build/bazel/rules/fidl:fidl_library.bzl", "fidl_library")

            fidl_library(
                name = "example.dual",
                srcs = ["dual.fidl"],
            )

            fuchsia_fidl_library(
                name = "example.dual_sdk",
                srcs = ["dual.fidl"],
            )

            fuchsia_cc_library(
                name = "example.dual_cpp",
                deps = select({
                    "//build/bazel/platforms:is_fuchsia_with_sdk_rules": [":example.dual_sdk_cpp"],
                    "//conditions:default": [":example.dual_in_tree_cpp"],
                }),
            )
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/sdk_fidl:example.proto",
                "//src/example/sdk_cc:helper",
                "//src/example/sdk_cc:sibling",
                "//src/example/sdk_drv:drv",
                "//src/example/dual_cc:dual",
                "//src/example/dual_fidl:example.dual",
            ],
        )

        self.assertEqual(
            statuses["//src/example/sdk_fidl:example.proto"][0],
            "SDK_BRIDGE_BLOCKER",
        )
        self.assertIn(
            "@rules_fuchsia//fuchsia:defs.bzl",
            statuses["//src/example/sdk_fidl:example.proto"][1],
        )
        self.assertEqual(
            amd.check_bazel_status(
                self.root,
                "//src/example/sdk_fidl:example.proto_cpp",
                frozenset(),
                None,
            )[0],
            "SDK_BRIDGE_BLOCKER",
        )
        self.assertEqual(
            statuses["//src/example/sdk_cc:helper"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/sdk_cc:sibling"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/sdk_drv:drv"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//src/example/dual_cc:dual"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//src/example/dual_fidl:example.dual"][0],
            "MIGRATED_READY",
        )
        self.assertEqual(
            amd.check_bazel_status(
                self.root,
                "//src/example/dual_fidl:example.dual_cpp",
                frozenset(),
                None,
            )[0],
            "MIGRATED_READY",
        )

    def test_custom_gn_templates_respect_bazel2gn_json_mappings(self) -> None:
        _write_build_file(
            self.root,
            "vendor/example/.bazel2gn.json",
            """
            {
              "rules": {
                "custom_cc_library": {
                  "gn_template": "custom_source_set"
                },
                "bazel_only_macro": {
                  "gn_template": "__NO_GN_EQUIVALENT__"
                },
                "overridden_rule": {
                  "gn_template": "overridden_gn_template"
                }
              }
            }
            """,
        )
        _write_build_file(
            self.root,
            "vendor/example/sub/.bazel2gn.json",
            """
            {
              "rules": {
                "overridden_rule": {
                  "gn_template": "__NO_GN_EQUIVALENT__"
                },
                "sub_bazel_rule": {
                  "gn_template": "sub_gn_template"
                }
              }
            }
            """,
        )
        _write_build_file(
            self.root,
            "vendor/example/pkg/BUILD.gn",
            """
            custom_source_set("mapped") {}
            overridden_gn_template("parent_ok") {}
            unknown_custom_template("unmapped") {}
            bazel_only_macro("no_gn_equiv") {}
            """,
        )
        _write_build_file(
            self.root,
            "vendor/example/sub/pkg/BUILD.gn",
            """
            custom_source_set("inherited") {}
            sub_gn_template("child_mapped") {}
            overridden_gn_template("overridden_off") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/outside/BUILD.gn",
            'custom_source_set("outside") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/already_migrated/BUILD.gn",
            'unknown_custom_template("done") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/already_migrated/BUILD.bazel",
            """
            load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

            fx_cc_library(
                name = "done",
                srcs = ["done.cc"],
            )
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//vendor/example/pkg:mapped",
                "//vendor/example/pkg:parent_ok",
                "//vendor/example/pkg:unmapped",
                "//vendor/example/pkg:no_gn_equiv",
                "//vendor/example/sub/pkg:inherited",
                "//vendor/example/sub/pkg:child_mapped",
                "//vendor/example/sub/pkg:overridden_off",
                "//src/example/outside:outside",
                "//src/example/already_migrated:done",
            ],
        )

        self.assertEqual(
            statuses["//vendor/example/pkg:mapped"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//vendor/example/pkg:parent_ok"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//vendor/example/pkg:unmapped"][0], "HARD_BLOCKER"
        )
        self.assertIn(
            "unknown_custom_template",
            statuses["//vendor/example/pkg:unmapped"][1],
        )
        self.assertEqual(
            statuses["//vendor/example/pkg:no_gn_equiv"][0], "HARD_BLOCKER"
        )
        self.assertEqual(
            statuses["//vendor/example/sub/pkg:inherited"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//vendor/example/sub/pkg:child_mapped"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//vendor/example/sub/pkg:overridden_off"][0],
            "HARD_BLOCKER",
        )
        self.assertEqual(
            statuses["//src/example/outside:outside"][0], "HARD_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/already_migrated:done"][0],
            "MIGRATED_READY",
        )

    def test_cli_reports_sdk_bridge_and_custom_template_blockers(self) -> None:
        _write_build_file(
            self.root,
            "src/example/leaf/BUILD.gn",
            'rustc_library("leaf") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/app/BUILD.gn",
            """
            custom_codegen_rule("gen") {
              deps = [ "//src/example/leaf:leaf" ]
            }
            fuchsia_package("app") {
              deps = [ ":gen" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/app/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")

            fuchsia_prebuilt_package(
                name = "app",
                archive = "@gn_targets//src/example/app:app",
            )
            """,
        )

        script_path = pathlib.Path(amd.__file__).resolve()
        completed = subprocess.run(
            [
                sys.executable,
                str(script_path),
                "//src/example/app:app",
                "--fuchsia-dir",
                str(self.root),
            ],
            capture_output=True,
            text=True,
            check=True,
        )

        self.assertIn("`SDK_BRIDGE_BLOCKER`", completed.stdout)
        self.assertIn("`HARD_BLOCKER`", completed.stdout)
        self.assertIn("Phase A: Unblocked In-Tree Targets", completed.stdout)
        self.assertIn(
            "Phase B: Blockers & Blocked Downstream Stack", completed.stdout
        )
        self.assertIn("//src/example/leaf:leaf", completed.stdout)
        self.assertIn("//src/example/app:app", completed.stdout)
        self.assertIn("//src/example/app:gen", completed.stdout)

    def test_compiler_config_ignored_and_loadable_module_is_unmigrated(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/ld/BUILD.gn",
            """
            compiler_config("strict_flags") {
              cflags = [ "-Wall" ]
            }
            loadable_module("ld-stub") {
              sources = [ "stub.cc" ]
            }
            """,
        )

        pkg_targets = amd.parse_build_gn_targets_and_tests(
            self.root, "//src/example/ld"
        )
        self.assertNotIn("//src/example/ld:strict_flags", pkg_targets)
        self.assertIn("//src/example/ld:ld-stub", pkg_targets)

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//src/example/ld:ld-stub"]
        )
        self.assertEqual(
            statuses["//src/example/ld:ld-stub"][0], "UNMIGRATED_IN_SCOPE"
        )

    def test_bridge_export_templates_preserve_toolchain_qualified_labels(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/export/BUILD.gn",
            """
            executable("tool") {}
            fuchsia_package("pkg") {}
            bazel_input_file("tool_input") {
              generator = ":tool($host_toolchain)"
            }
            bazel_input_file("dynamic_input") {
              generator = "//src/$dynamic_dir:ignored($host_toolchain)"
            }
            export_fuchsia_package_to_bazel("pkg_export") {
              package = ":pkg($default_toolchain)"
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/export:tool_input",
                "//src/example/export:dynamic_input",
                "//src/example/export:pkg_export",
            ],
        )

        self.assertEqual(
            edges["//src/example/export:tool_input"],
            {"//src/example/export:tool"},
        )
        self.assertEqual(edges["//src/example/export:dynamic_input"], set())
        self.assertEqual(
            edges["//src/example/export:pkg_export"],
            {"//src/example/export:pkg"},
        )
        self.assertEqual(
            statuses["//src/example/export:tool_input"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/export:pkg_export"][0], "SDK_BRIDGE_BLOCKER"
        )

    def test_select_variable_dicts_and_augassign_var_tracking(self) -> None:
        _write_build_file(
            self.root,
            "src/example/vars/BUILD.gn",
            """
            source_set("sdk_select_var") {}
            source_set("dual_select_var") {}
            source_set("dual_fidl_var_cpp") {}
            source_set("aug_sdk") {}
            source_set("aug_bridge") {}
            source_set("aug_dict_sdk") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/vars/BUILD.bazel",
            """
            load("@rules_cc//cc:cc_library.bzl", "cc_library")
            load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_cc_library")
            load("//build/bazel/rules/cc:fx_cc_library.bzl", "fx_cc_library")

            _SDK_MAP = {
                ":fuchsia": ["@fuchsia_sdk//pkg/zx"],
                "//conditions:default": [],
            }

            _DUAL_MAP = {
                "//build/bazel/platforms:is_fuchsia_platform": ["//sdk/lib/fit"],
                "//build/bazel/platforms:is_fuchsia_with_sdk_rules": ["@fuchsia_sdk//pkg/fit"],
                "//conditions:default": [],
            }

            _DUAL_FIDL_MAP = {
                "//build/bazel/platforms:is_fuchsia_with_sdk_rules": [":sdk_cpp"],
                "//conditions:default": [":in_tree_cpp"],
            }

            _AUG_DEPS = ["//sdk/lib/fit"]
            _AUG_DEPS += ["@fuchsia_sdk//pkg/async"]

            _BRIDGE_SRCS = ["a.txt"]
            _BRIDGE_SRCS += ["@gn_targets//src/example/vars:aug_bridge"]

            _AUG_MAP = {"//conditions:default": []}
            _AUG_MAP |= {":fuchsia": ["@fuchsia_sdk//pkg/fdio"]}

            cc_library(
                name = "sdk_select_var",
                deps = select(_SDK_MAP),
            )

            fx_cc_library(
                name = "dual_select_var",
                deps = select(_DUAL_MAP),
            )

            fuchsia_cc_library(
                name = "dual_fidl_var_cpp",
                deps = select(_DUAL_FIDL_MAP),
            )

            cc_library(
                name = "aug_sdk",
                deps = _AUG_DEPS,
            )

            filegroup(
                name = "aug_bridge",
                srcs = _BRIDGE_SRCS,
            )

            cc_library(
                name = "aug_dict_sdk",
                deps = select(_AUG_MAP),
            )
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/vars:sdk_select_var",
                "//src/example/vars:dual_select_var",
                "//src/example/vars:dual_fidl_var_cpp",
                "//src/example/vars:aug_sdk",
                "//src/example/vars:aug_bridge",
                "//src/example/vars:aug_dict_sdk",
            ],
        )

        self.assertEqual(
            statuses["//src/example/vars:sdk_select_var"][0],
            "SDK_BRIDGE_BLOCKER",
        )
        self.assertEqual(
            statuses["//src/example/vars:dual_select_var"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//src/example/vars:dual_fidl_var_cpp"][0],
            "MIGRATED_READY",
        )
        self.assertEqual(
            statuses["//src/example/vars:aug_sdk"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/vars:aug_bridge"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertIn(
            "@gn_targets//", statuses["//src/example/vars:aug_bridge"][1]
        )
        self.assertEqual(
            statuses["//src/example/vars:aug_dict_sdk"][0],
            "SDK_BRIDGE_BLOCKER",
        )

    def test_sdk_alias_intrapackage_chains_and_filegroup_propagation(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/sdk_alias/BUILD.gn",
            """
            source_set("zx_alias") {}
            source_set("sibling") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_alias/BUILD.bazel",
            """
            alias(
                name = "zx_alias",
                actual = "@fuchsia_sdk//pkg/zx",
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_chain/BUILD.gn",
            """
            source_set("base") {}
            source_set("mid") {}
            source_set("top") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_chain/BUILD.bazel",
            """
            load("@rules_cc//cc:cc_library.bzl", "cc_library")

            cc_library(
                name = "base",
                deps = select({
                    ":fuchsia": ["@fuchsia_sdk//pkg/zx"],
                    "//conditions:default": [],
                }),
            )

            cc_library(
                name = "mid",
                deps = [":base"],
            )

            cc_library(
                name = "top",
                deps = ["//src/example/sdk_chain:mid"],
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_fg/BUILD.gn",
            """
            group("bundle") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/sdk_fg/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_package")

            fuchsia_package(name = "pkg")

            filegroup(
                name = "bundle",
                srcs = [":pkg"],
            )
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/sdk_alias:zx_alias",
                "//src/example/sdk_alias:sibling",
                "//src/example/sdk_chain:base",
                "//src/example/sdk_chain:mid",
                "//src/example/sdk_chain:top",
                "//src/example/sdk_fg:bundle",
            ],
        )

        for label in (
            "//src/example/sdk_alias:zx_alias",
            "//src/example/sdk_alias:sibling",
            "//src/example/sdk_chain:base",
            "//src/example/sdk_chain:mid",
            "//src/example/sdk_chain:top",
            "//src/example/sdk_fg:bundle",
        ):
            self.assertEqual(statuses[label][0], "SDK_BRIDGE_BLOCKER", label)

    def test_constants_go_strips_line_comments(self) -> None:
        _write_build_file(
            self.root,
            "build/tools/bazel2gn/constants.go",
            """
            package bazel2gn

            var bazelRuleToGNTemplate = map[string]string{
                // Commented out: "fake_rule": "commented_template",
                "real_rule": "real_const_template", // note: "trailing_comment_template"
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/consts/BUILD.gn",
            """
            real_const_template("real") {}
            commented_template("commented") {}
            trailing_comment_template("trailing") {}
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/consts:real",
                "//src/example/consts:commented",
                "//src/example/consts:trailing",
            ],
        )

        self.assertEqual(
            statuses["//src/example/consts:real"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//src/example/consts:commented"][0], "HARD_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/consts:trailing"][0], "HARD_BLOCKER"
        )

    def test_per_target_with_unit_tests_and_fallback_parser(self) -> None:
        _write_build_file(
            self.root,
            "src/example/ut/BUILD.gn",
            """
            rustc_test("tested_test") {}
            rustc_test("untested_test") {}
            rustc_test("svc_test") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/ut/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")
            load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")

            rustc_library(
                name = "tested",
                srcs = ["tested.rs"],
                with_unit_tests = True,
            )

            rustc_library(
                name = "untested",
                srcs = ["untested.rs"],
            )

            fuchsia_prebuilt_package(
                name = "svc",
                archive = "@gn_targets//src/example/ut:svc",
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/fallback/BUILD.gn",
            'rustc_test("lib_test") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/fallback/BUILD.bazel",
            """
            # Intentional syntax error to exercise regex fallback.
            rustc_library(
                name = "lib",
                with_unit_tests = True,
            ???
            """,
        )

        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/ut:tested_test",
                "//src/example/ut:untested_test",
                "//src/example/ut:svc_test",
                "//src/example/fallback:lib_test",
            ],
        )

        self.assertEqual(
            statuses["//src/example/ut:tested_test"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//src/example/ut:untested_test"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//src/example/ut:svc_test"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//src/example/fallback:lib_test"][0], "MIGRATED_READY"
        )

    def test_pre_gn_fast_paths_do_not_shadow_gn_wrappers_bridges_or_blockers(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/tp_dep/BUILD.gn",
            'source_set("dep") {}\n',
        )
        _write_build_file(
            self.root,
            "third_party/wrapped/BUILD.gn",
            'bazel_fuchsia_package("pkg") { bazel_target = "//third_party/wrapped:pkg" }\n',
        )
        _write_build_file(
            self.root,
            "third_party/wrapped/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:defs.bzl", "fuchsia_package")

            fuchsia_package(name = "pkg")
            """,
        )
        _write_build_file(
            self.root,
            "third_party/bridged/BUILD.gn",
            """
            fuchsia_package("pkg") {
              deps = [ "//src/example/tp_dep:dep" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "third_party/bridged/BUILD.bazel",
            """
            load("@rules_fuchsia//fuchsia:assembly.bzl", "fuchsia_prebuilt_package")

            fuchsia_prebuilt_package(
                name = "pkg",
                archive = "@gn_targets//third_party/bridged:pkg",
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/shadow/BUILD.gn",
            """
            action("real_gen") {}
            bazel_input_file("bridge_name") {
              generator = ":real_gen"
            }
            kernel_rust_mod("kern_name") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/shadow/BUILD.bazel",
            """
            filegroup(
                name = "bridge_name",
                srcs = ["a.txt"],
            )

            filegroup(
                name = "kern_name",
                srcs = ["b.rs"],
            )
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//third_party/wrapped:pkg",
                "//third_party/bridged:pkg",
                "//src/example/shadow:bridge_name",
                "//src/example/shadow:kern_name",
            ],
        )

        self.assertEqual(
            statuses["//third_party/wrapped:pkg"][0], "MIGRATED_READY"
        )
        self.assertEqual(
            statuses["//third_party/bridged:pkg"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertIn(
            "//src/example/tp_dep:dep",
            edges["//third_party/bridged:pkg"],
        )
        self.assertEqual(
            statuses["//src/example/tp_dep:dep"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//src/example/shadow:bridge_name"][0],
            "SDK_BRIDGE_BLOCKER",
        )
        self.assertIn(
            "//src/example/shadow:real_gen",
            edges["//src/example/shadow:bridge_name"],
        )
        self.assertEqual(
            statuses["//src/example/shadow:kern_name"][0], "HARD_BLOCKER"
        )

    def test_mapped_template_requires_backing_bzl_file_existence(self) -> None:
        _write_build_file(
            self.root,
            "build/tools/bazel2gn/constants.go",
            """
            package bazel2gn

            var bazelRuleToGNTemplate = map[string]string{
                "aidl":      "aidl",
                "aidl_cpp":  "aidl_cpp",
                "aidl_ndk":  "aidl_ndk",
                "aidl_rust": "aidl_rust",
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/aidl_pkg/BUILD.gn",
            """
            aidl("iface") {}
            aidl_cpp("iface_cpp") {}
            aidl_ndk("iface_ndk") {}
            aidl_rust("iface_rust") {}
            """,
        )
        labels = [
            "//src/example/aidl_pkg:iface",
            "//src/example/aidl_pkg:iface_cpp",
            "//src/example/aidl_pkg:iface_ndk",
            "//src/example/aidl_pkg:iface_rust",
        ]

        # When build/bazel/rules/aidl/aidl.bzl is missing on disk, mapped aidl*
        # templates must be classified as HARD_BLOCKER rather than UNMIGRATED_IN_SCOPE.
        (
            _edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(self.root, labels)
        for lbl in labels:
            self.assertEqual(statuses[lbl][0], "HARD_BLOCKER", lbl)
            self.assertIn("build/bazel/rules/aidl/aidl.bzl", statuses[lbl][1])

        # Once the backing .bzl rule file exists on disk, the templates become migratable.
        _write_build_file(
            self.root,
            "build/bazel/rules/aidl/aidl.bzl",
            "# Placeholder AIDL rules.\n",
        )
        amd.load_known_bazel2gn_gn_templates.cache_clear()
        (
            _edges,
            _gn_info,
            statuses_after,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(self.root, labels)
        for lbl in labels:
            self.assertEqual(statuses_after[lbl][0], "UNMIGRATED_IN_SCOPE", lbl)

    def test_extended_gn_dep_attrs_and_cross_package_main_source(self) -> None:
        _write_build_file(
            self.root,
            "src/example/py_dep/BUILD.gn",
            'python_library("py_dep") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/py_entry/BUILD.gn",
            'python_library("py_entry") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/data/BUILD.gn",
            'host_test_data("td") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/subpkg/BUILD.gn",
            'fuchsia_package("subpkg") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/pkgdep/BUILD.gn",
            'fuchsia_package("pkgdep") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/non_go/BUILD.gn",
            'source_set("non_go") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/consumer/BUILD.gn",
            """
            python_library("py_lib") {
              library_deps = [ "//src/example/py_dep" ]
            }
            python_binary("py_bin") {
              main_source = "local_main.py"
              library_deps = [ ":py_lib" ]
            }
            install_python_tool("install_py") {
              binary = ":py_bin"
            }
            python_mobly_test("mobly_test") {
              main_source = "//src/example/py_entry/entry.py"
              library_deps = [ ":py_lib" ]
              test_data_deps = [ "//src/example/data:td" ]
            }
            python_host_test("local_subdir_test") {
              main_source = "tests/local_test.py"
              library_deps = [ ":py_lib" ]
            }
            fuchsia_component("comp") {}
            fuchsia_test_component("tcomp") {}
            fuchsia_package("pkg") {
              subpackages = [ "//src/example/subpkg" ]
              package_deps = [ "//src/example/pkgdep" ]
            }
            fuchsia_test_package("tpkg") {
              test_components = [ ":tcomp" ]
            }
            go_library("go_lib") {
              non_go_deps = [ "//src/example/non_go" ]
            }
            fuchsia_driver_component("drv_comp") {}
            fuchsia_driver_package("drv_pkg") {
              driver_components = [ ":drv_comp" ]
            }
            """,
        )

        (
            edges,
            _gn_info,
            _statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/consumer:install_py",
                "//src/example/consumer:mobly_test",
                "//src/example/consumer:local_subdir_test",
                "//src/example/consumer:pkg",
                "//src/example/consumer:tpkg",
                "//src/example/consumer:go_lib",
                "//src/example/consumer:drv_pkg",
            ],
        )

        self.assertEqual(
            edges["//src/example/consumer:install_py"],
            {"//src/example/consumer:py_bin"},
        )
        self.assertEqual(
            edges["//src/example/consumer:py_bin"],
            {"//src/example/consumer:py_lib"},
        )
        self.assertEqual(
            edges["//src/example/consumer:py_lib"],
            {"//src/example/py_dep:py_dep"},
        )
        self.assertEqual(
            edges["//src/example/consumer:mobly_test"],
            {
                "//src/example/consumer:py_lib",
                "//src/example/data:td",
                "//src/example/py_entry:entry.py",
            },
        )
        # Same-package main_source in a subdirectory without its own BUILD.gn
        # must NOT produce a cross-package dependency.
        self.assertEqual(
            edges["//src/example/consumer:local_subdir_test"],
            {"//src/example/consumer:py_lib"},
        )
        self.assertEqual(
            edges["//src/example/consumer:pkg"],
            {
                "//src/example/subpkg:subpkg",
                "//src/example/pkgdep:pkgdep",
            },
        )
        self.assertEqual(
            edges["//src/example/consumer:tpkg"],
            {"//src/example/consumer:tcomp"},
        )
        self.assertEqual(
            edges["//src/example/consumer:go_lib"],
            {"//src/example/non_go:non_go"},
        )
        self.assertEqual(
            edges["//src/example/consumer:drv_pkg"],
            {"//src/example/consumer:drv_comp"},
        )

    def test_bazel_driver_package_expands_driver_components(self) -> None:
        _write_build_file(
            self.root,
            "src/example/drv/BUILD.gn",
            """
            fuchsia_driver_component("comp_bridge") {}
            fuchsia_driver_package("pkg_bridge") {
              driver_components = [ ":comp_bridge" ]
            }
            fuchsia_driver_component("comp_sdk") {}
            fuchsia_driver_package("pkg_sdk") {
              driver_components = [ ":comp_sdk" ]
            }
            fuchsia_driver_component("comp_plat") {}
            fuchsia_driver_package("pkg_plat") {
              driver_components = [ ":comp_plat" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/drv/BUILD.bazel",
            """
            load("//build/bazel/rules/drivers:driver_component.bzl", "driver_component")
            load("//build/bazel/rules/packages:fx_package.bzl", "fuchsia_driver_package")

            bazel_input(
                name = "comp_bridge",
                src = "@gn_targets//src/example/drv:comp_bridge",
            )

            fuchsia_driver_package(
                name = "pkg_bridge",
                driver_components = [":comp_bridge"],
            )

            driver_component(
                name = "comp_sdk",
                deps = ["@fuchsia_sdk//pkg/driver_component_cpp"],
            )

            fuchsia_driver_package(
                name = "pkg_sdk",
                driver_components = [":comp_sdk"],
            )

            driver_component(
                name = "comp_plat",
                deps = ["//sdk/lib/driver/component/cpp"],
            )

            fuchsia_driver_package(
                name = "pkg_plat",
                driver_components = [":comp_plat"],
            )
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/drv:pkg_bridge",
                "//src/example/drv:pkg_sdk",
                "//src/example/drv:pkg_plat",
            ],
        )

        self.assertEqual(
            statuses["//src/example/drv:pkg_bridge"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertIn(
            "//src/example/drv:comp_bridge",
            edges["//src/example/drv:pkg_bridge"],
        )
        self.assertEqual(
            statuses["//src/example/drv:pkg_sdk"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/drv:pkg_plat"][0], "MIGRATED_READY"
        )

    def test_foreach_block_extraction_static_and_dynamic(self) -> None:
        _write_build_file(
            self.root,
            "src/example/dep/BUILD.gn",
            'source_set("dep") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/shared_py/BUILD.gn",
            'python_library("shared_py") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/static_loop/BUILD.gn",
            """
            python_library("lib") {}

            _test_files = [
              "tests/test_alpha.py",
              "tests/test_beta.py",
            ]
            foreach(test_src, _test_files) {
              _tname = get_path_info(test_src, "name")
              python_host_test(_tname) {
                main_source = test_src
                libraries = [ ":lib" ]
              }
            }

            _scope_cases = [
              {
                name = "mobly_one"
                entry = "//src/example/shared_py/one.py"
                extra_deps = [ "//src/example/dep:dep" ]
              },
            ]
            foreach(case, _scope_cases) {
              python_mobly_test(case.name) {
                main_source = case.entry
                library_deps = [ ":lib" ] + case.extra_deps
              }
            }

            group("tests") {
              testonly = true
              deps = []
              foreach(test_src, _test_files) {
                _tname = get_path_info(test_src, "name")
                deps += [ ":$_tname" ]
              }
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/dynamic_loop/BUILD.gn",
            """
            foreach(item, imported_custom_cases) {
              custom_loop_template(item.name) {
                deps = [ "//src/example/dep:dep" ]
              }
            }
            group("tests") {
              testonly = true
              deps = []
            }
            """,
        )

        static_targets = amd.parse_build_gn_targets_and_tests(
            self.root, "//src/example/static_loop"
        )
        self.assertIn("//src/example/static_loop:test_alpha", static_targets)
        self.assertIn("//src/example/static_loop:test_beta", static_targets)
        self.assertTrue(
            static_targets["//src/example/static_loop:test_alpha"]["is_test"]
        )
        self.assertEqual(
            static_targets["//src/example/static_loop:tests"]["deps"],
            {
                "//src/example/static_loop:test_alpha",
                "//src/example/static_loop:test_beta",
            },
        )
        self.assertIn("//src/example/static_loop:mobly_one", static_targets)
        self.assertEqual(
            static_targets["//src/example/static_loop:mobly_one"]["deps"],
            {
                "//src/example/static_loop:lib",
                "//src/example/dep:dep",
                "//src/example/shared_py:one.py",
            },
        )

        # Dynamic foreach over an unresolvable imported variable must still
        # extract the inner custom template and its static deps.
        dyn_targets = amd.parse_build_gn_targets_and_tests(
            self.root, "//src/example/dynamic_loop"
        )
        dyn_custom_labels = [
            lbl
            for lbl, info in dyn_targets.items()
            if info["rule_type"] == "custom_loop_template"
        ]
        self.assertEqual(len(dyn_custom_labels), 1)
        self.assertEqual(
            dyn_targets[dyn_custom_labels[0]]["deps"],
            {"//src/example/dep:dep"},
        )

        script_path = pathlib.Path(amd.__file__).resolve()
        completed = subprocess.run(
            [
                sys.executable,
                str(script_path),
                "//src/example/dynamic_loop/BUILD.gn",
                "--fuchsia-dir",
                str(self.root),
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn("`HARD_BLOCKER`", completed.stdout)
        self.assertIn("custom_loop_template", completed.stdout)
        self.assertIn("//src/example/dep:dep", completed.stdout)

    def test_gn_var_interpolation_resolves_unambiguous_and_surfaces_unresolved(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/base/BUILD.gn",
            """
            source_set("lib") {}
            python_binary("bin") {}
            """,
        )
        _write_build_file(
            self.root,
            "src/example/base/sub/BUILD.gn",
            'source_set("tool") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/interp/BUILD.gn",
            """
            _base_dir = "//src/example/base"
            _sub_dir = "$_base_dir/sub"

            if (is_host) {
              _branch_dir = "//src/example/host_impl"
            } else {
              _branch_dir = "//src/example/target_impl"
            }

            source_set("resolved") {
              deps = [
                "$_base_dir:lib",
                "${_sub_dir}:tool($host_toolchain)",
              ]
            }

            install_python_tool("resolved_tool") {
              binary = "$_base_dir:bin"
            }

            source_set("unresolved") {
              deps = [
                "$_base_dir:lib",
                "$_branch_dir:ambig",
                "$external_root/foo:bar($host_toolchain)",
              ]
            }
            """,
        )

        (
            edges,
            gn_info,
            _statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/interp:resolved",
                "//src/example/interp:resolved_tool",
                "//src/example/interp:unresolved",
            ],
        )

        self.assertEqual(
            edges["//src/example/interp:resolved"],
            {
                "//src/example/base:lib",
                "//src/example/base/sub:tool",
            },
        )
        self.assertEqual(
            gn_info["//src/example/interp:resolved"]["unresolved_deps"],
            set(),
        )
        self.assertEqual(
            edges["//src/example/interp:resolved_tool"],
            {"//src/example/base:bin"},
        )
        # Ambiguous and unknown variables must not be silently guessed or dropped.
        self.assertEqual(
            edges["//src/example/interp:unresolved"],
            {"//src/example/base:lib"},
        )
        self.assertEqual(
            gn_info["//src/example/interp:unresolved"]["unresolved_deps"],
            {"$_branch_dir:ambig", "$external_root/foo:bar"},
        )

        script_path = pathlib.Path(amd.__file__).resolve()
        completed = subprocess.run(
            [
                sys.executable,
                str(script_path),
                "//src/example/interp:unresolved",
                "--fuchsia-dir",
                str(self.root),
            ],
            capture_output=True,
            text=True,
            check=True,
        )
        self.assertIn(
            "Unresolved Interpolated GN Dependencies", completed.stdout
        )
        self.assertIn("$_branch_dir:ambig", completed.stdout)
        self.assertIn("$external_root/foo:bar", completed.stdout)

    def test_sdk_host_tool_and_sdk_molecule_are_sdk_bridge_blockers(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/extra/BUILD.gn",
            'source_set("extra") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/idk/BUILD.gn",
            """
            executable("my_tool") {}
            sdk_host_tool("my_tool_sdk") {
              category = "partner"
              binary = "$root_out_dir/my_tool"
              deps = [ ":my_tool" ]
            }
            sdk_molecule("my_molecule") {
              deps = [ ":my_tool_sdk" ]
              non_sdk_deps = [ "//src/example/extra:extra" ]
            }
            """,
        )
        _write_build_file(
            self.root,
            "src/example/migrated_idk/BUILD.gn",
            'sdk_molecule("ready_molecule") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/migrated_idk/BUILD.bazel",
            """
            load("//build/bazel/rules/idk:idk_molecule.bzl", "idk_molecule")

            idk_molecule(
                name = "ready_molecule",
                deps = [],
            )
            """,
        )

        (
            edges,
            gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/idk:my_molecule",
                "//src/example/migrated_idk:ready_molecule",
            ],
        )

        self.assertEqual(
            statuses["//src/example/idk:my_molecule"][0], "SDK_BRIDGE_BLOCKER"
        )
        self.assertEqual(
            statuses["//src/example/idk:my_tool_sdk"][0], "SDK_BRIDGE_BLOCKER"
        )
        # sdk_host_tool's file-path `binary` must not be parsed as a GN dep or unresolved dep.
        self.assertEqual(
            gn_info["//src/example/idk:my_tool_sdk"]["unresolved_deps"],
            set(),
        )
        # Upstream production deps behind IDK templates are still expanded.
        self.assertIn(
            "//src/example/idk:my_tool",
            edges["//src/example/idk:my_tool_sdk"],
        )
        self.assertIn(
            "//src/example/extra:extra",
            edges["//src/example/idk:my_molecule"],
        )
        self.assertEqual(
            statuses["//src/example/idk:my_tool"][0], "UNMIGRATED_IN_SCOPE"
        )
        self.assertEqual(
            statuses["//src/example/extra:extra"][0], "UNMIGRATED_IN_SCOPE"
        )
        # Already-migrated platform idk_molecule targets remain MIGRATED_READY.
        self.assertEqual(
            statuses["//src/example/migrated_idk:ready_molecule"][0],
            "MIGRATED_READY",
        )

    def test_builtin_target_calls_via_gn_ast(self) -> None:
        _write_build_file(
            self.root,
            "src/example/target_call/BUILD.gn",
            """
            source_set("dep") {}
            _rule_kind = "rustc_library"
            _var_name = "var_target"

            target("source_set", "lit_target") {
              deps = [
                # inline comment inside list
                ":dep",
              ]
            }

            target(_rule_kind, _var_name) {
              deps = [ ":dep" ]
            }

            target(unknown_rule_var, "dyn_rule_target") {
              deps = [ ":dep" ]
            }
            """,
        )

        (
            edges,
            gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/target_call:lit_target",
                "//src/example/target_call:var_target",
                "//src/example/target_call:dyn_rule_target",
            ],
        )

        self.assertEqual(
            gn_info["//src/example/target_call:lit_target"]["rule_type"],
            "source_set",
        )
        self.assertEqual(
            gn_info["//src/example/target_call:var_target"]["rule_type"],
            "rustc_library",
        )
        self.assertEqual(
            statuses["//src/example/target_call:lit_target"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//src/example/target_call:var_target"][0],
            "UNMIGRATED_IN_SCOPE",
        )
        self.assertEqual(
            statuses["//src/example/target_call:dyn_rule_target"][0],
            "HARD_BLOCKER",
        )
        for lbl in (
            "//src/example/target_call:lit_target",
            "//src/example/target_call:var_target",
            "//src/example/target_call:dyn_rule_target",
        ):
            self.assertEqual(edges[lbl], {"//src/example/target_call:dep"}, lbl)

    def test_label_shape_rejects_interpolated_file_paths_generally(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/label_shape/BUILD.gn",
            """
            executable("real_bin") {}
            fuchsia_driver_component("real_drv") {}

            custom_tool_wrapper("build_dir_path") {
              binary = "$root_out_dir/my_tool"
            }
            custom_tool_wrapper("rel_interp_path") {
              binary = "bin/$tool_name"
            }
            custom_tool_wrapper("label_binary") {
              binary = ":real_bin"
            }
            custom_tool_wrapper("interp_label_binary") {
              binary = "$dynamic_dir:real_bin"
            }
            custom_bundle("bundle_with_manifest_path") {
              driver_components = [
                "meta/$driver_name.cm",
                ":real_drv",
              ]
            }
            """,
        )

        pkg_targets = amd.parse_build_gn_targets_and_tests(
            self.root, "//src/example/label_shape"
        )

        # Build-dir and relative interpolated file paths must not leak into
        # deps or unresolved_deps on any template (without special-casing).
        self.assertEqual(
            pkg_targets["//src/example/label_shape:build_dir_path"]["deps"],
            set(),
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:build_dir_path"][
                "unresolved_deps"
            ],
            set(),
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:rel_interp_path"]["deps"],
            set(),
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:rel_interp_path"][
                "unresolved_deps"
            ],
            set(),
        )
        # Actual GN labels and label-shaped interpolations are preserved.
        self.assertEqual(
            pkg_targets["//src/example/label_shape:label_binary"]["deps"],
            {"//src/example/label_shape:real_bin"},
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:interp_label_binary"][
                "unresolved_deps"
            ],
            {"$dynamic_dir:real_bin"},
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:bundle_with_manifest_path"][
                "deps"
            ],
            {"//src/example/label_shape:real_drv"},
        )
        self.assertEqual(
            pkg_targets["//src/example/label_shape:bundle_with_manifest_path"][
                "unresolved_deps"
            ],
            set(),
        )

    def test_cross_package_main_source_uses_file_label_and_exports_files(
        self,
    ) -> None:
        _write_build_file(
            self.root,
            "src/example/exported_pkg/BUILD.gn",
            # Define a target sharing the file stem (`script`) to verify that
            # `resolve_generated_subtarget` does not collapse `:script.py`.
            'action("script") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/exported_pkg/BUILD.bazel",
            """
            _MORE_FILES = ["nested/entry.py"]

            exports_files(
                [
                    "script.py",
                ] + _MORE_FILES,
                visibility = ["//visibility:public"],
            )
            """,
        )
        _write_build_file(
            self.root,
            "src/example/consumer_py/BUILD.gn",
            """
            python_binary("uses_exported") {
              main_source = "//src/example/exported_pkg/script.py"
            }
            python_binary("uses_nested_exported") {
              main_source = "//src/example/exported_pkg/nested/entry.py"
            }
            python_binary("uses_unexported") {
              main_source = "//src/example/exported_pkg/unexported.py"
            }
            """,
        )

        (
            edges,
            _gn_info,
            statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/consumer_py:uses_exported",
                "//src/example/consumer_py:uses_nested_exported",
                "//src/example/consumer_py:uses_unexported",
            ],
        )

        self.assertEqual(
            edges["//src/example/consumer_py:uses_exported"],
            {"//src/example/exported_pkg:script.py"},
        )
        self.assertEqual(
            statuses["//src/example/exported_pkg:script.py"][0],
            "MIGRATED_READY",
        )
        self.assertIn(
            "exports_files",
            statuses["//src/example/exported_pkg:script.py"][1],
        )
        self.assertEqual(
            edges["//src/example/consumer_py:uses_nested_exported"],
            {"//src/example/exported_pkg:nested/entry.py"},
        )
        self.assertEqual(
            statuses["//src/example/exported_pkg:nested/entry.py"][0],
            "MIGRATED_READY",
        )
        self.assertEqual(
            edges["//src/example/consumer_py:uses_unexported"],
            {"//src/example/exported_pkg:unexported.py"},
        )
        self.assertEqual(
            statuses["//src/example/exported_pkg:unexported.py"][0],
            "UNMIGRATED_IN_SCOPE",
        )

    def test_dynamic_foreach_propagates_outer_list_appends(self) -> None:
        _write_build_file(
            self.root,
            "src/example/static_dep/BUILD.gn",
            'source_set("static_dep") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/dyn_append/BUILD.gn",
            """
            roundtrip_test_deps = []
            foreach(info, external_cases) {
              validate_target = "validate.${info.name}"
              action(validate_target) {
                deps = [ "${info.target}($default_toolchain)" ]
              }
              roundtrip_test_deps += [
                ":$validate_target",
                "//src/example/static_dep:static_dep",
              ]
            }
            group("roundtrip_tests") {
              testonly = true
              deps = roundtrip_test_deps
            }
            """,
        )

        (
            edges,
            gn_info,
            _statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root, ["//src/example/dyn_append:roundtrip_tests"]
        )

        self.assertEqual(
            edges["//src/example/dyn_append:roundtrip_tests"],
            {"//src/example/static_dep:static_dep"},
        )
        self.assertEqual(
            gn_info["//src/example/dyn_append:roundtrip_tests"][
                "unresolved_deps"
            ],
            {":validate.${info.name}"},
        )

    def test_file_scope_vars_sharing_target_attr_names(self) -> None:
        _write_build_file(
            self.root,
            "src/example/exp/BUILD.gn",
            'source_set("comparer") {}\n',
        )
        _write_build_file(
            self.root,
            "src/example/file_scope_attrs/BUILD.gn",
            """
            host_test_data("tools") {}
            host_test_data("extra_tool") {}

            package_deps = [ "//src/example/exp:comparer" ]
            non_go_deps = [ ":tools" ]
            if (is_host) {
              non_go_deps += [ ":extra_tool" ]
            }

            group("non_go_deps") {
              testonly = true
              deps = non_go_deps
            }

            fuchsia_test_with_expectations_package("pkg_test") {
              deps = package_deps
            }
            """,
        )

        (
            edges,
            _gn_info,
            _statuses,
            _depths,
            _truncated,
        ) = amd.build_full_dag_with_tests(
            self.root,
            [
                "//src/example/file_scope_attrs:non_go_deps",
                "//src/example/file_scope_attrs:pkg_test",
            ],
        )

        self.assertEqual(
            edges["//src/example/file_scope_attrs:non_go_deps"],
            {
                "//src/example/file_scope_attrs:tools",
                "//src/example/file_scope_attrs:extra_tool",
            },
        )
        self.assertEqual(
            edges["//src/example/file_scope_attrs:pkg_test"],
            {"//src/example/exp:comparer"},
        )


if __name__ == "__main__":
    unittest.main()
