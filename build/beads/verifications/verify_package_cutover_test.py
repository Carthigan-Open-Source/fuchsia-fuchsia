# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import fcntl
import io
import json
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
import typing as T
import unittest
from unittest import mock

from build.api import gn_ninja_outputs
from build.beads.scripts import compare_utils
from build.beads.scripts import cutover_utils as cu
from build.beads.verifications import verify_package_cutover as vpc

_DIR = os.path.dirname(os.path.abspath(__file__))

ELF = {
    "arch": "Advanced Micro Devices X86-64",
    "needed": ["libc.so"],
    "soname": "",
    "interp": "ld.so.1",
    "relro": True,
    "stack": "RW",
    "sections": [".text"],
    "exports": [],
    "text_size": 1000,
    "stripped": True,
}


def facts(
    merkle: str = "m", opt: str = "-O2", **overrides: T.Any
) -> dict[str, T.Any]:
    f: dict[str, T.Any] = {
        "label": "//src/snap:pkg",
        "package_name": "snapshot",
        "meta_far_merkle": merkle,
        "abi_revision": "07",
        "subpackages": [],
        "blobs": {"bin/snapshot": {"merkle": "a", "size": 1, "elf": dict(ELF)}},
        "meta": {},
        "cm": {},
        "cvf": {},
        "commands": {
            "bin/snapshot cpp_compile": {
                "label": "x",
                "args": ["clang++", opt, "-c"],
            }
        },
        # Only x64 commands were found, so arm64 is reported as not covered.
        "command_cpus": ["x64", "arm64"],
        "own_binaries": ["bin/snapshot"],
    }
    f.update(overrides)
    return f


class NormalizationRegistryTest(unittest.TestCase):
    def setUp(self) -> None:
        self.entries = cu.load_normalizations(
            os.path.join(_DIR, "cutover_normalizations.json")
        )

    def test_ids_are_unique(self) -> None:
        ids = [e["id"] for e in self.entries]
        self.assertEqual(len(ids), len(set(ids)))

    def test_fixtures_match_their_entry(self) -> None:
        for e in self.entries:
            with self.subTest(e["id"]):
                self.assertIn(e["comparison"], cu.COMPARISONS)
                if "code" in e["match"]:
                    self.assertIsNone(e["fixture"])
                    continue
                fx = e["fixture"]
                d = cu.Diff(
                    fx["category"].removeprefix("cutover_diff_"),
                    fx.get("key", ""),
                    fx.get("gn", ""),
                    fx.get("bazel", ""),
                    item=fx.get("item", ""),
                    comparison=e["comparison"],
                    section=fx.get("section", ""),
                )
                self.assertIn(d.kind, cu.DIFF_KINDS)
                self.assertTrue(cu.normalization_matches(e, d))

    def test_generated_manifest_path_normalization(self) -> None:
        g = (
            "ComponentDecl {\n"
            "    debug_info: Some(\n"
            '        "obj/a/x_component_generated_manifest.cml",\n'
            "    ),\n"
            "}"
        )
        b = (
            "ComponentDecl {\n"
            "    debug_info: Some(\n"
            '        "bazel-out/k8/bin/a/x.component.generated_manifest.cml",\n'
            "    ),\n"
            "}"
        )
        diffs = cu.compare_facts(
            facts(cm={"meta/x.cm": g}), facts(cm={"meta/x.cm": b})
        )
        kept, applied = cu.apply_normalizations(diffs, self.entries)
        self.assertEqual(
            (kept, applied), ([], {"pkg_cm_generated_manifest_path": 2})
        )

        # DML-generated .cml paths in debug_info are also normalized.
        g_dml = (
            "ComponentDecl {\n"
            "    debug_info: Some(\n"
            '        "gen/src/devices/serial/drivers/serial/serial.cml",\n'
            "    ),\n"
            "}"
        )
        b_dml = (
            "ComponentDecl {\n"
            "    debug_info: Some(\n"
            '        "bazel-out/fuchsia_platform_x64-opt/bin/src/devices/serial/drivers/serial/serial.cml",\n'
            "    ),\n"
            "}"
        )
        dml_diffs = cu.compare_facts(
            facts(cm={"meta/serial.cm": g_dml}),
            facts(cm={"meta/serial.cm": b_dml}),
        )
        self.assertEqual(
            cu.apply_normalizations(dml_diffs, self.entries),
            ([], {"pkg_cm_generated_manifest_path": 2}),
        )

        # A .cml path outside debug_info (e.g. in program) is NOT normalized.
        g_prog = 'ComponentDecl {\n    program: Some(\n        "gen/a/x.cml",\n    ),\n}'
        b_prog = 'ComponentDecl {\n    program: Some(\n        "bazel-out/k8/bin/a/x.cml",\n    ),\n}'
        prog_diffs = cu.compare_facts(
            facts(cm={"meta/x.cm": g_prog}), facts(cm={"meta/x.cm": b_prog})
        )
        kept_prog, applied_prog = cu.apply_normalizations(
            prog_diffs, self.entries
        )
        self.assertEqual(len(kept_prog), 2)
        self.assertEqual(applied_prog, {})

    def test_dfv2_driver_compat_and_orphan_shlib_normalization(self) -> None:
        serial_elf = dict(ELF, needed=["libc.so"])
        spi_elf = dict(ELF, needed=["libtrace-engine.so", "libc.so"])
        compat_elf = dict(ELF, needed=["libtrace-engine.so", "libc.so"])
        trace_elf = dict(ELF, soname="libtrace-engine.so", needed=["libc.so"])
        libc_elf = dict(ELF, soname="libc.so", needed=[])
        dfv2_gn_cm = (
            "ComponentDecl {\n"
            '    program: Some(Program { binary: "driver/serial.so" }),\n'
            "    debug_info: Some(\n"
            '        "gen/src/devices/serial/drivers/serial/serial.cml",\n'
            "    ),\n"
            "}"
        )
        dfv2_bz_cm = (
            "ComponentDecl {\n"
            '    program: Some(Program { binary: "driver/serial.so" }),\n'
            "    debug_info: Some(\n"
            '        "bazel-out/fuchsia_platform_x64-opt/bin/src/devices/serial/drivers/serial/serial.cml",\n'
            "    ),\n"
            "}"
        )
        gn_serial = facts(
            blobs={
                "driver/serial.so": {
                    "merkle": "s",
                    "size": 10,
                    "elf": serial_elf,
                },
                "driver/compat.so": {
                    "merkle": "c",
                    "size": 10,
                    "elf": compat_elf,
                },
                "lib/libtrace-engine.so": {
                    "merkle": "t",
                    "size": 10,
                    "elf": trace_elf,
                },
                "lib/libc.so": {"merkle": "l", "size": 10, "elf": libc_elf},
            },
            cm={"meta/serial.cm": dfv2_gn_cm},
        )
        bz_serial = facts(
            blobs={
                "driver/serial.so": {
                    "merkle": "s",
                    "size": 10,
                    "elf": serial_elf,
                },
                "lib/libc.so": {"merkle": "l", "size": 10, "elf": libc_elf},
            },
            cm={"meta/serial.cm": dfv2_bz_cm},
        )
        findings, applied, counts = vpc.compare(
            gn_serial, bz_serial, self.entries, "f", "serial"
        )
        self.assertEqual(findings, [])
        self.assertEqual(
            applied,
            {
                "pkg_cm_generated_manifest_path": 2,
                "pkg_dfv2_driver_gn_compat_so": 2,
            },
        )
        self.assertEqual(counts["package_contents"], 0)

        # When the driver itself links libtrace-engine.so (SPI shape), missing
        # libtrace-engine.so is still reported.
        gn_spi = facts(
            blobs={
                "driver/spi.so": {"merkle": "s", "size": 10, "elf": spi_elf},
                "driver/compat.so": {
                    "merkle": "c",
                    "size": 10,
                    "elf": compat_elf,
                },
                "lib/libtrace-engine.so": {
                    "merkle": "t",
                    "size": 10,
                    "elf": trace_elf,
                },
                "lib/libc.so": {"merkle": "l", "size": 10, "elf": libc_elf},
            },
            cm={"meta/spi.cm": dfv2_gn_cm},
        )
        bz_spi = facts(
            blobs={
                "driver/spi.so": {"merkle": "s", "size": 10, "elf": spi_elf},
                "lib/libc.so": {"merkle": "l", "size": 10, "elf": libc_elf},
            },
            cm={"meta/spi.cm": dfv2_bz_cm},
        )
        spi_findings, spi_applied, _ = vpc.compare(
            gn_spi, bz_spi, self.entries, "f", "spi"
        )
        self.assertEqual(len(spi_findings), 1)
        self.assertIn("lib/libtrace-engine.so", spi_findings[0]["message"])
        self.assertEqual(
            spi_applied,
            {
                "pkg_cm_generated_manifest_path": 2,
                "pkg_dfv2_driver_gn_compat_so": 1,
            },
        )

        # DFv1 driver referencing driver/compat.so in .cm: neither compat.so
        # nor libtrace-engine.so is dropped.
        dfv1_cm = (
            "ComponentDecl {\n"
            '    program: Some(Program { binary: "driver/compat.so" }),\n'
            "}"
        )
        gn_dfv1 = facts(
            blobs=gn_serial["blobs"], cm={"meta/legacy.cm": dfv1_cm}
        )
        bz_dfv1 = facts(
            blobs=bz_serial["blobs"], cm={"meta/legacy.cm": dfv1_cm}
        )
        dfv1_findings, dfv1_applied, _ = vpc.compare(
            gn_dfv1, bz_dfv1, self.entries, "f", "legacy"
        )
        self.assertEqual(len(dfv1_findings), 2)
        self.assertEqual(dfv1_applied, {})

    def test_rustc_link_flags_use_their_own_normalization(self) -> None:
        def norm(item: str, key: str) -> dict[str, int]:
            d = cu.Diff(
                "cmd_flags",
                key,
                "present",
                "absent",
                item=item,
                comparison="build_commands",
            )
            return cu.apply_normalizations([d], self.entries)[1]

        self.assertEqual(
            norm("-L gen/zircon/public/sysroot/lib", "bin/x rustc"),
            {"cmd_rust_sysroot_search_path": 1},
        )
        rustc_link = {"cmd_rustc_link_library_flags": 1}
        # rules_rust spellings, and the split `-l <value>` form, which leaves
        # a bare `-l` next to the item pair_flag_values() re-attaches.
        for item in (
            "-ldylib=trace-engine",
            "-lstatic=sync",
            "-lfdio",
            "-l zircon",
            "-l",
        ):
            with self.subTest(item):
                self.assertEqual(norm(item, "bin/x rustc"), rustc_link)
        self.assertEqual(norm("-lfdio", "bin/x rustc arm64"), rustc_link)
        # Only library names: other link kinds, link modifiers and other
        # rustc flags stay reported.
        for item in (
            "-llink-arg=-Wl,--gc-sections",
            "-lstatic:+whole-archive=sync",
            "-Cdefault-linker-libraries",
            "--crate-name=x",
        ):
            with self.subTest(item):
                self.assertEqual(norm(item, "bin/x rustc"), {})
        # C++ link lines keep their own entry, which never claims rustc.
        self.assertEqual(
            norm("-lfdio", "bin/x cpp_link"), {"cmd_link_library_spelling": 1}
        )
        self.assertEqual(
            norm("-lfdio", "bin/x cpp_link arm64"),
            {"cmd_link_library_spelling": 1},
        )

    def test_fuchsia_link_pthread_normalization_only_matches_cpp_link(
        self,
    ) -> None:
        def norm(item: str, key: str) -> dict[str, int]:
            d = cu.Diff(
                "cmd_flags",
                key,
                "absent",
                "present",
                item=item,
                comparison="build_commands",
            )
            return cu.apply_normalizations([d], self.entries)[1]

        self.assertEqual(
            norm("-pthread", "bin/unit_tests cpp_link"),
            {"cmd_fuchsia_link_pthread": 1},
        )
        self.assertEqual(
            norm("-pthread", "bin/unit_tests cpp_link arm64"),
            {"cmd_fuchsia_link_pthread": 1},
        )
        self.assertEqual(norm("-pthread", "bin/unit_tests cpp_compile"), {})
        self.assertEqual(
            norm("-pthread", "bin/unit_tests cpp_compile arm64"), {}
        )
        self.assertEqual(norm("-pthread", "bin/unit_tests rustc"), {})

    def test_daily_abi_revisions_of_the_same_kind_are_normalized(self) -> None:
        def norm(gn: str, bazel: str) -> dict[str, int]:
            diffs = cu.compare_facts(
                facts(abi_revision=gn), facts(abi_revision=bazel)
            )
            return cu.apply_normalizations(diffs, self.entries)[1]

        # fxr/1983119: PLATFORM revisions of 2026-11-17 and 2026-11-19.
        self.assertEqual(
            norm("614a0b00814101ff", "634a0b003a0a01ff"),
            {"pkg_abi_revision_platform_daily": 1},
        )
        self.assertEqual(
            norm("614a0b00814100ff", "634a0b003a0a00ff"),
            {"pkg_abi_revision_unstable_daily": 1},
        )
        # Another kind on one side, or a numbered API level, is reported.
        self.assertEqual(norm("614a0b00814101ff", "634a0b003a0a00ff"), {})
        self.assertEqual(norm("0123456789abcdef", "634a0b003a0a01ff"), {})

    def test_markdown_is_up_to_date(self) -> None:
        with open(os.path.join(_DIR, "CUTOVER_NORMALIZATIONS.md")) as f:
            current = f.read()
        self.assertEqual(
            current,
            cu.registry_markdown(self.entries, cu.load_categories()),
            "CUTOVER_NORMALIZATIONS.md is stale; regenerate it with "
            "`verify_package_cutover.py --list-normalizations --markdown > CUTOVER_NORMALIZATIONS.md`",
        )


class CompareTest(unittest.TestCase):
    def test_clean(self) -> None:
        findings, applied, counts = vpc.compare(
            facts(),
            facts(merkle="other"),
            [],
            "src/snap/BUILD.bazel",
            "snapshot",
        )
        self.assertEqual(
            (findings, applied, counts),
            ([], {}, {"package_contents": 0, "build_commands": 0}),
        )

    def test_opt_level_is_a_b_finding(self) -> None:
        findings, _, counts = vpc.compare(
            facts(), facts(opt="-O0"), [], "src/snap/BUILD.bazel", "snapshot"
        )
        self.assertEqual(counts, {"package_contents": 0, "build_commands": 1})
        (f,) = findings
        self.assertEqual(f["category"], "cutover_diff_cmd_flags")
        lines = f["message"].splitlines()
        self.assertEqual(
            lines[0],
            "[snapshot:bin/snapshot cpp_compile] The compile or link flags differ (build command comparison).",
        )
        self.assertEqual(lines[1:3], ["GN: -O2", "Bazel: -O0"])
        self.assertIn("flag category:", lines[3])

    def test_normalization_drops_and_counts(self) -> None:
        norm = {
            "id": "n",
            "comparison": "build_commands",
            "match": {"category": "cutover_diff_cmd_flags", "item": "-O[02]"},
            "reason": "r",
            "source": "s",
        }
        findings, applied, _ = vpc.compare(
            facts(), facts(opt="-O0"), [norm], "f", "snapshot"
        )
        self.assertEqual((findings, applied), ([], {"n": 2}))

    def test_coverage_lists_unmatched_binaries_per_cpu(self) -> None:
        bazel = facts(commands={})
        self.assertEqual(
            vpc.command_coverage_gaps(facts(), bazel),
            [
                "arm64 build commands for bin/snapshot",
                "x64 build commands for bin/snapshot",
            ],
        )

    def test_coverage_reports_unmatched_elfs_when_own_binaries_empty(
        self,
    ) -> None:
        blobs = {
            "driver/serial.so": {"merkle": "s", "size": 10, "elf": ELF},
            "lib/libc.so": {"merkle": "l", "size": 10, "elf": ELF},
        }
        gn = facts(blobs=blobs, own_binaries=[], commands={})
        bazel = facts(blobs=blobs, own_binaries=[], commands={})
        self.assertEqual(
            vpc.command_coverage_gaps(gn, bazel),
            [
                "arm64 build commands for driver/serial.so",
                "x64 build commands for driver/serial.so",
            ],
        )
        not_cov = vpc.not_covered_findings(gn, bazel, "f", "quick")
        self.assertEqual(len(not_cov), 2)
        self.assertIn("driver/serial.so", not_cov[0]["message"])

        # Fallback to lib/ ELFs only when a package has no non-lib ELFs.
        lib_only = {"lib/libfoo.so": {"merkle": "f", "size": 10, "elf": ELF}}
        gn_lib = facts(blobs=lib_only, own_binaries=[], commands={})
        bz_lib = facts(blobs=lib_only, own_binaries=[], commands={})
        self.assertEqual(
            vpc.command_coverage_gaps(gn_lib, bz_lib),
            [
                "arm64 build commands for lib/libfoo.so",
                "x64 build commands for lib/libfoo.so",
            ],
        )

    def test_both_cpus_covered_means_no_not_covered_finding(self) -> None:
        both = {
            "bin/snapshot cpp_compile": {"label": "x", "args": ["-O2"]},
            "bin/snapshot cpp_compile arm64": {"label": "x", "args": ["-O2"]},
        }
        f = facts(commands=both)
        self.assertEqual(vpc.not_covered_findings(f, f, "f", "quick"), [])
        self.assertEqual(vpc.command_coverage_gaps(f, f), [])
        gn = facts(commands=both)
        bazel = facts(
            commands=dict(
                both,
                **{
                    "bin/snapshot cpp_compile arm64": {
                        "label": "x",
                        "args": ["-O0"],
                    }
                },
            )
        )
        findings, _, counts = vpc.compare(gn, bazel, [], "f", "snapshot")
        self.assertEqual(
            findings[0]["message"].splitlines()[0],
            "[snapshot:bin/snapshot cpp_compile arm64] The compile or link flags differ (build command comparison).",
        )
        self.assertEqual(counts["build_commands"], 1)

    def test_build_commands_not_run_is_not_zero(self) -> None:
        data = facts(blobs={"data/x": {"merkle": "d", "size": 1}}, commands={})
        self.assertEqual(
            vpc.compare(data, data, [], "f", "p")[2]["build_commands"],
            "not applicable (no binaries)",
        )
        contents = facts()
        del contents["commands"]
        self.assertEqual(
            vpc.compare(contents, contents, [], "f", "p")[2]["build_commands"],
            "not compared (--tier contents)",
        )


BAZEL_BUILD = """fx_cc_binary(name = "main", srcs = ["main.cc"])
fx_packaged_binary(name = "main_packaged", binary = ":main", binary_name = "snapshot")
rustc_binary(name = "bin", output_name = "tool")
fx_package(name = "pkg", package_name = "snapshot")
"""


ANCHOR_BUILD = """fx_cc_binary(name = "main", srcs = ["main.cc"])

fx_packaged_binary(name = "main_packaged", binary = ":main", binary_name = "snapshot")

fx_component_manifest(
    name = "manifest",
    component_name = "snapshot",
    manifest = "meta/snapshot.cml",
)

fx_package(
    name = "pkg",
    package_name = "snapshot",
)
"""


class AnchorTest(unittest.TestCase):
    def test_targets(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "src/snap"))
            with open(os.path.join(tmp, "src/snap/BUILD.bazel"), "w") as f:
                f.write(ANCHOR_BUILD)
            c = cu.Cutover(
                "snapshot", "//src/snap:pkg", "//src/snap:pkg", gn_state="gone"
            )
            anchor = vpc.make_anchor(tmp, c)
            file = "src/snap/BUILD.bazel"
            self.assertEqual(
                anchor(cu.Diff("missing_blob", "data/x", "", "")),
                (file, 11, "//src/snap:pkg"),
            )
            self.assertEqual(
                anchor(cu.Diff("cm", "meta/snapshot.cm", "", "")),
                (file, 5, "//src/snap:manifest"),
            )
            self.assertEqual(
                anchor(
                    cu.Diff(
                        "cmd_flags",
                        "bin/snapshot cpp_link",
                        "",
                        "",
                        comparison="build_commands",
                    )
                ),
                (file, 1, "//src/snap:main"),
            )
            # Unknown binary: keep the file, no line.
            self.assertEqual(
                anchor(
                    cu.Diff(
                        "cmd_flags",
                        "bin/other rustc",
                        "",
                        "",
                        comparison="build_commands",
                    )
                ),
                (file, 0, ""),
            )

    def test_driver_anchors(self) -> None:
        driver_build = """dml_outputs(
    name = "serial-dml",
    driver_name = "serial",
)

fx_component_manifest(
    name = "serial_manifest",
    component_name = "serial",
    manifest = "meta/serial.cml",
)

fx_cc_library(
    name = "common",
    srcs = ["serial.cc"],
)

cc_driver(
    name = "serial-driver",
    output_name = "serial",
    deps = [":common"],
)

driver_component(
    name = "serial",
    dml = ":serial-dml",
    deps = [":serial-driver"],
)

driver_component(
    name = "foo_bar",
    manifest = "meta/foo_bar.cml",
    deps = [":ramdisk-driver"],
)

rust_driver(
    name = "ramdisk-driver",
    output_name = "ramdisk",
    srcs = ["src/lib.rs"],
)

fx_package(
    name = "pkg",
    package_name = "serial",
    components = [":serial", ":foo_bar"],
)
"""
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "src/drv"))
            with open(os.path.join(tmp, "src/drv/BUILD.bazel"), "w") as f:
                f.write(driver_build)
            c = cu.Cutover(
                "serial", "//src/drv:pkg", "//src/drv:pkg", gn_state="gone"
            )
            anchor = vpc.make_anchor(tmp, c)
            file = "src/drv/BUILD.bazel"
            # DML target takes precedence over unrelated fx_component_manifest.
            self.assertEqual(
                anchor(cu.Diff("cm", "meta/serial.cm", "", "")),
                (file, 1, "//src/drv:serial-dml"),
            )
            # driver_component with '_' matches '-' component name.
            self.assertEqual(
                anchor(cu.Diff("cm", "meta/foo-bar.cm", "", "")),
                (file, 29, "//src/drv:foo_bar"),
            )
            # cc_driver cpp_link anchors on cc_driver; cpp_compile on :common.
            self.assertEqual(
                anchor(
                    cu.Diff(
                        "cmd_flags",
                        "driver/serial.so cpp_link",
                        "",
                        "",
                        comparison="build_commands",
                    )
                ),
                (file, 17, "//src/drv:serial-driver"),
            )
            self.assertEqual(
                anchor(
                    cu.Diff(
                        "cmd_flags",
                        "driver/serial.so cpp_compile arm64",
                        "",
                        "",
                        comparison="build_commands",
                    )
                ),
                (file, 12, "//src/drv:common"),
            )
            # rust_driver anchors on rust_driver, not synthetic _cdylib.
            self.assertEqual(
                anchor(
                    cu.Diff(
                        "cmd_flags",
                        "driver/ramdisk.so rustc",
                        "",
                        "",
                        comparison="build_commands",
                    )
                ),
                (file, 35, "//src/drv:ramdisk-driver"),
            )
            # dml_outputs with component_name override does not claim driver_name.
            override_build = """dml_outputs(
    name = "custom-dml",
    driver_name = "serial",
    component_name = "custom-serial",
)
fx_package(name = "pkg", package_name = "serial")
"""
            with open(os.path.join(tmp, "src/drv/BUILD.bazel"), "w") as f:
                f.write(override_build)
            override_anchor = vpc.make_anchor(tmp, c)
            self.assertEqual(
                override_anchor(cu.Diff("cm", "meta/custom-serial.cm", "", "")),
                (file, 1, "//src/drv:custom-dml"),
            )
            self.assertEqual(
                override_anchor(cu.Diff("cm", "meta/serial.cm", "", "")),
                (file, 6, "//src/drv:pkg"),
            )
            # Target names never match unless the rule emits that manifest:
            # dml_outputs emits `driver_name`, and a driver_component with
            # `component_name` emits only that name.
            names_build = """dml_outputs(
    name = "foo",
    driver_name = "foo-v2",
)
driver_component(
    name = "bar_baz",
    component_name = "qux",
    manifest = "meta/qux.cml",
)
fx_package(name = "pkg", package_name = "serial")
"""
            with open(os.path.join(tmp, "src/drv/BUILD.bazel"), "w") as f:
                f.write(names_build)
            names_anchor = vpc.make_anchor(tmp, c)
            package_anchor = (file, 10, "//src/drv:pkg")
            for stem, want in (
                ("foo", package_anchor),
                ("foo-v2", (file, 1, "//src/drv:foo")),
                ("bar_baz", package_anchor),
                ("bar-baz", package_anchor),
                ("qux", (file, 5, "//src/drv:bar_baz")),
            ):
                with self.subTest(stem):
                    self.assertEqual(
                        names_anchor(cu.Diff("cm", f"meta/{stem}.cm", "", "")),
                        want,
                    )


class ReplayMainTest(unittest.TestCase):
    def test_compare_captured_facts(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            for name, f in (
                ("gn.json", facts()),
                ("bazel.json", facts(opt="-O0")),
            ):
                with open(os.path.join(tmp, name), "w") as facts_file:
                    json.dump(f, facts_file)
            out = io.StringIO()
            argv = [
                "vpc",
                "--json",
                "--workdir",
                tmp,
                "--gn-facts",
                os.path.join(tmp, "gn.json"),
                "--bazel-facts",
                os.path.join(tmp, "bazel.json"),
            ]
            with mock.patch.object(sys, "argv", argv), mock.patch(
                "sys.stdout", out
            ):
                self.assertEqual(vpc.main(), 0)
        findings = json.loads(out.getvalue())
        self.assertEqual(
            [f["category"] for f in findings],
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertIn(
            "Differences: package contents 0, build commands 1.",
            findings[-1]["message"],
        )
        for f in findings:
            self.assertNotIn("approach", f["message"].lower())


class CpuTest(unittest.TestCase):
    def test_cpu_dir_regenerates_when_args_change(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            build = os.path.join(tmp, "out", "x")
            os.makedirs(build)
            with open(os.path.join(build, "args.gn"), "w") as f:
                f.write('import("//boards/x64.gni")\nfoo = true\n')
            with open(os.path.join(build, "args.json"), "w") as f:
                json.dump({"target_cpu": "x64"}, f)
            other = build + ".cutover-arm64"
            os.makedirs(other)
            for name, text in (
                ("build.ninja", ""),
                ("args.gn", 'import("//boards/arm64.gni")\n'),
            ):
                with open(os.path.join(other, name), "w") as f:
                    f.write(text)
            checkout = vpc.Checkout(tmp, build)
            with mock.patch.object(checkout, "lock"), mock.patch.object(
                checkout, "run", return_value=(0, "")
            ) as run:
                self.assertEqual(checkout.cpu_dir("arm64"), other)
            run.assert_called_once_with(["--dir", other, "gen"])
            self.assertEqual(
                cu.read_text(os.path.join(other, "args.gn")),
                'import("//boards/arm64.gni")\nfoo = true\n',
            )

    def test_bazel_manifest_next_to_unlisted_outputs(self) -> None:
        # `fx_bootfs_files_package` does not list its package_manifest.json.
        checkout = vpc.Checkout("/w", "/w/out/x")
        outs = {
            "cquery": "bazel-out/k/bin/src/clock/bootfs_pkg/manifest\n"
            "bazel-out/k/bin/src/clock/bootfs.far\n",
            "info": "/exec\n",
        }

        def run(args: list[str]) -> tuple[int, str]:
            return 0, next(v for k, v in outs.items() if k in args)

        with mock.patch.object(
            vpc.Checkout, "package_dir", "/w/out/x"
        ), mock.patch.object(checkout, "run", side_effect=run):
            self.assertEqual(
                checkout.manifest("bazel", "//src/clock:bootfs"),
                "/exec/bazel-out/k/bin/src/clock/bootfs_pkg/package_manifest.json",
            )

    def test_cpu_args_swaps_the_board(self) -> None:
        args = 'import("//boards/x64.gni")\nimport("//products/minimal.gni")\nbuild_info_board = "x64"\n'
        self.assertEqual(
            vpc.cpu_args(args, "x64", "arm64"),
            'import("//boards/arm64.gni")\nimport("//products/minimal.gni")\nbuild_info_board = "arm64"\n',
        )

    def test_cpu_args_without_a_board_sets_target_cpu(self) -> None:
        self.assertEqual(
            vpc.cpu_args("a = 1\n", "x64", "arm64"),
            'a = 1\ntarget_cpu = "arm64"\n',
        )

    def test_swap_toolchain_cpu(self) -> None:
        self.assertEqual(
            vpc.swap_toolchain_cpu(
                "//sdk/lib/fdio:fdio(//build/toolchain/fuchsia:x64-shared)",
                "x64",
                "arm64",
            ),
            "//sdk/lib/fdio:fdio(//build/toolchain/fuchsia:arm64-shared)",
        )
        self.assertEqual(
            vpc.swap_toolchain_cpu("//src/x:bin", "x64", "arm64"), "//src/x:bin"
        )


class PairFlagValuesTest(unittest.TestCase):
    def test_pairs_bare_values_with_their_flag(self) -> None:
        raw = "rustc -L gen/zircon/public/sysroot/lib -o out main.rs"
        self.assertEqual(
            vpc.pair_flag_values(
                ["gen/zircon/public/sysroot/lib", "main.rs", "-Copt-level=z"],
                raw,
            ),
            ["-L gen/zircon/public/sysroot/lib", "main.rs", "-Copt-level=z"],
        )

    def test_env_assignments_are_not_paired(self) -> None:
        raw = "FOO=bar rustc -L dir/bar main.rs"
        self.assertSequenceEqual(
            vpc.pair_flag_values(["FOO=bar", "main.rs"], raw),
            ("FOO=bar", "main.rs"),
        )


class RustcCommandCaptureAndOrderTest(unittest.TestCase):
    @mock.patch.object(
        gn_ninja_outputs,
        "load_from_build_dir",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        compare_utils,
        "query_ninja_commands",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        compare_utils,
        "query_bazel_commands",
        autospec=True,
        spec_set=True,
    )
    def test_capture_commands_preserves_bazel_env_and_opt_override(
        self,
        mock_query_bazel: mock.MagicMock,
        mock_query_ninja: mock.MagicMock,
        mock_load_db: mock.MagicMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = os.path.join(tmp, "fuchsia")
            build_dir = os.path.join(fuchsia_dir, "out", "default")
            os.makedirs(os.path.join(fuchsia_dir, "build/bazel/config"))
            os.makedirs(build_dir)
            with open(os.path.join(fuchsia_dir, ".jiri_manifest"), "w") as f:
                f.write("")
            with open(
                os.path.join(fuchsia_dir, "build/bazel/config/bazel_top_dir"),
                "w",
            ) as f:
                f.write("gen/build/bazel\n")
            with open(os.path.join(build_dir, "args.json"), "w") as f:
                json.dump({"target_cpu": "x64"}, f)

            checkout = vpc.Checkout(fuchsia_dir, build_dir)
            checkout.execroot = os.path.join(tmp, "execroot")
            facts_arg = {
                "blobs": {"bin/tool": {"elf": dict(ELF)}},
                "sources": {
                    "bin/tool": os.path.join(build_dir, "exe.unstripped/tool")
                },
            }
            binaries = {
                "tool": {
                    "label": "//src/snap:bin",
                    "actions": ["rustc"],
                    "source": None,
                }
            }
            fake_db = mock.create_autospec(
                gn_ninja_outputs.NinjaOutputsTabular,
                instance=True,
                spec_set=True,
            )
            fake_db.path_to_gn_label.return_value = "//src/snap:bin"

            gn_cmd = (
                "wrapper.sh -- OTHER=yes ../../prebuilt/third_party/rust/bin/rustc "
                "-Copt-level=1 -O ../../src/snap/main.rs"
            )
            bazel_cmd = (
                "OTHER=yes REPOSITORY_NAME=main /usr/bin/env -C workdir "
                "process_wrapper -- prebuilt/third_party/rust/bin/rustc "
                "-Copt-level=1 -O src/snap/main.rs"
            )

            mock_load_db.return_value = fake_db
            mock_query_ninja.return_value = {"//src/snap:bin": gn_cmd}
            mock_query_bazel.side_effect = lambda _launcher, _execroot, qs: {
                qs[0].bazel: bazel_cmd
            }

            gn_cmds, gn_errs = vpc.capture_commands(
                "gn", checkout, facts_arg, binaries, "x64"
            )
            bazel_cmds, bazel_errs = vpc.capture_commands(
                "bazel", checkout, facts_arg, binaries, "x64"
            )

            self.assertSequenceEqual(gn_errs, ())
            self.assertSequenceEqual(bazel_errs, ())
            self.assertEqual(
                gn_cmds["bin/tool rustc"]["args"],
                bazel_cmds["bin/tool rustc"]["args"],
            )
            self.assertIn("OTHER=yes", bazel_cmds["bin/tool rustc"]["args"])
            self.assertIn("-Copt-level=2", bazel_cmds["bin/tool rustc"]["args"])
            self.assertNotIn(
                "-Copt-level=1", bazel_cmds["bin/tool rustc"]["args"]
            )

    def test_compare_commands_reports_lint_and_remap_order_diffs(self) -> None:
        gn = {
            "bin/tool rustc": {
                "label": "gn",
                "args": [
                    "--remap-path-prefix=/a=/x",
                    "--remap-path-prefix=/b=/y",
                    "-Dunused",
                    "-Aunused_imports",
                ],
            }
        }
        bazel = {
            "bin/tool rustc": {
                "label": "bazel",
                "args": [
                    "--remap-path-prefix=/b=/y",
                    "--remap-path-prefix=/a=/x",
                    "-Aunused_imports",
                    "-Dunused",
                ],
            }
        }
        diffs = vpc.compare_commands(gn, bazel)
        self.assertEqual(len(diffs), 2)
        self.assertEqual(
            vpc.flag_category(diffs[0]),
            "flag category: Prefix Mappings / Determinism",
        )
        self.assertEqual(
            vpc.flag_category(diffs[1]),
            "flag category: Lints / Warnings",
        )

    def test_compare_commands_detects_secondary_cpu_rustc_and_ignores_binary_name(
        self,
    ) -> None:
        gn = {
            "bin/tool rustc arm64": {
                "label": "gn",
                "args": [
                    "--edition=2021",
                    "-Dunused",
                    "-Aunused_imports",
                    "-Clto=thin",
                ],
            },
            "bin/rustc_helper cpp_link arm64": {
                "label": "gn_cpp",
                "args": ["-Wunused", "-DFOO"],
            },
        }
        bazel = {
            "bin/tool rustc arm64": {
                "label": "bazel",
                "args": [
                    "--edition=2021",
                    "--edition=2021",
                    "-Aunused_imports",
                    "-Dunused",
                    "-Clto=fat",
                ],
            },
            "bin/rustc_helper cpp_link arm64": {
                "label": "bazel_cpp",
                "args": ["-DFOO", "-Wunused"],
            },
        }
        diffs = vpc.compare_commands(gn, bazel)
        self.assertEqual(len(diffs), 4)
        self.assertTrue(all(d.key == "bin/tool rustc arm64" for d in diffs))
        self.assertEqual(
            vpc.flag_category(diffs[0]),
            "flag category: Codegen Options (-C)",
        )
        self.assertEqual(
            vpc.flag_category(diffs[2]),
            "flag category: Lints / Warnings",
        )
        self.assertEqual(
            vpc.flag_category(diffs[3]),
            "flag category: Language Edition (--edition)",
        )
        clang_diff = vpc.cu.Diff(
            "cmd_flags",
            "bin/rustc_helper cpp_link arm64",
            "present",
            "absent",
            item="-DFOO",
            comparison="build_commands",
        )
        self.assertEqual(
            vpc.flag_category(clang_diff),
            "flag category: Defines (-D)",
        )


class BazelBinariesTest(unittest.TestCase):
    def test_mapping(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "src/snap"))
            with open(os.path.join(tmp, "src/snap/BUILD.bazel"), "w") as f:
                f.write(BAZEL_BUILD)
            bins = vpc.bazel_binaries(tmp, "//src/snap:pkg")
        self.assertEqual(
            bins,
            {
                "snapshot": {
                    "label": "//src/snap:main",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "main.cc",
                },
                "main": {
                    "label": "//src/snap:main",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "main.cc",
                },
                "tool": {
                    "label": "//src/snap:bin",
                    "actions": ["rustc"],
                    "source": None,
                },
            },
        )

    def test_driver_mapping(self) -> None:
        driver_build = """fx_cc_library(name = "common", srcs = ["serial.cc"])
cc_driver(name = "serial-driver", output_name = "serial", deps = [":common"])
cc_driver(name = "inline-driver", srcs = ["inline.cc"])
deprecated_do_not_use_legacy_dfv1_cc_driver(name = "legacy", output_name = "old", srcs = ["old.cc"])
rust_driver(name = "ramdisk-driver", output_name = "ramdisk", srcs = ["src/lib.rs"])
fx_cc_static_library_zx(name = "zx_common", srcs = ["zx.cc"])
cc_driver(name = "zx-driver", implementation_deps = [":zx_common"])
fx_package(name = "pkg", package_name = "drivers")
"""
        with tempfile.TemporaryDirectory() as tmp:
            os.makedirs(os.path.join(tmp, "src/drv"))
            with open(os.path.join(tmp, "src/drv/BUILD.bazel"), "w") as f:
                f.write(driver_build)
            bins = vpc.bazel_binaries(tmp, "//src/drv:pkg")
        self.assertEqual(
            bins,
            {
                "serial.so": {
                    "label": "//src/drv:serial-driver",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "serial.cc",
                    "action_labels": {
                        "cpp_link": "//src/drv:serial-driver.shlib",
                        "cpp_compile": "//src/drv:common",
                    },
                    "use_pic": True,
                    "action_anchor_labels": {"cpp_compile": "//src/drv:common"},
                    "compile_gn_label": "//src/drv:common",
                },
                "inline-driver.so": {
                    "label": "//src/drv:inline-driver",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "inline.cc",
                    "action_labels": {
                        "cpp_link": "//src/drv:inline-driver.shlib",
                        "cpp_compile": "//src/drv:inline-driver.impl",
                    },
                    "use_pic": True,
                },
                "old.so": {
                    "label": "//src/drv:legacy",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "old.cc",
                    "action_labels": {
                        "cpp_link": "//src/drv:legacy.shlib",
                        "cpp_compile": "//src/drv:legacy.impl",
                    },
                    "use_pic": True,
                },
                "ramdisk.so": {
                    "label": "//src/drv:ramdisk-driver",
                    "actions": ["rustc"],
                    "source": None,
                    "action_labels": {
                        "rustc": "//src/drv:ramdisk-driver_cdylib",
                    },
                },
                # The local library is found in `implementation_deps`, and
                # the Bazel `_zx` library macros count as C++ libraries.
                "zx-driver.so": {
                    "label": "//src/drv:zx-driver",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "zx.cc",
                    "action_labels": {
                        "cpp_link": "//src/drv:zx-driver.shlib",
                        "cpp_compile": "//src/drv:zx_common",
                    },
                    "use_pic": True,
                    "action_anchor_labels": {
                        "cpp_compile": "//src/drv:zx_common"
                    },
                    "compile_gn_label": "//src/drv:zx_common",
                },
            },
        )

    @mock.patch.object(
        vpc.Checkout,
        "cpu_dir",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        gn_ninja_outputs,
        "load_from_build_dir",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        compare_utils,
        "query_ninja_commands",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        compare_utils,
        "query_bazel_commands",
        autospec=True,
        spec_set=True,
    )
    def test_capture_commands_for_cc_driver_uses_pic_and_lib_gn_target(
        self,
        mock_query_bazel: mock.MagicMock,
        mock_query_ninja: mock.MagicMock,
        mock_load_db: mock.MagicMock,
        mock_cpu_dir: mock.MagicMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = os.path.join(tmp, "fuchsia")
            build_dir = os.path.join(fuchsia_dir, "out", "default")
            arm64_dir = os.path.join(
                fuchsia_dir, "out", "default.cutover-arm64"
            )
            os.makedirs(os.path.join(fuchsia_dir, "build/bazel/config"))
            os.makedirs(build_dir)
            os.makedirs(arm64_dir)
            with open(os.path.join(fuchsia_dir, ".jiri_manifest"), "w") as f:
                f.write("")
            with open(
                os.path.join(fuchsia_dir, "build/bazel/config/bazel_top_dir"),
                "w",
            ) as f:
                f.write("gen/build/bazel\n")
            with open(os.path.join(build_dir, "args.json"), "w") as f:
                json.dump({"target_cpu": "x64"}, f)

            checkout = vpc.Checkout(fuchsia_dir, build_dir)
            checkout.execroot = os.path.join(tmp, "execroot")
            mock_cpu_dir.return_value = arm64_dir

            bins = {
                "serial.so": {
                    "label": "//src/drv:serial-driver",
                    "actions": ["cpp_link", "cpp_compile"],
                    "source": "serial.cc",
                    "action_labels": {
                        "cpp_link": "//src/drv:serial-driver.shlib",
                        "cpp_compile": "//src/drv:common",
                    },
                    "use_pic": True,
                    "compile_gn_label": "//src/drv:common",
                }
            }
            pkg_facts = {
                "blobs": {"driver/serial.so": {"elf": ELF}},
                "sources": {
                    "driver/serial.so": os.path.join(
                        build_dir, "x64-shared/serial.so"
                    )
                },
            }

            gn_queries: list[compare_utils.CompareCommandsQuery] = []
            bz_queries: list[compare_utils.CompareCommandsQuery] = []

            def fake_ninja(
                _runner: T.Any,
                qs: list[compare_utils.CompareCommandsQuery],
                **_kwargs: T.Any,
            ) -> dict[str, str]:
                gn_queries.extend(qs)
                return {qs[0].gn: "clang++ -Os -fPIC"}

            def fake_bazel(
                _launcher: T.Any,
                _execroot: T.Any,
                qs: list[compare_utils.CompareCommandsQuery],
                **_kwargs: T.Any,
            ) -> dict[T.Any, str]:
                bz_queries.extend(qs)
                return {qs[0].bazel: "clang++ -Os -fPIC"}

            fake_db = mock.create_autospec(
                gn_ninja_outputs.NinjaOutputsTabular,
                instance=True,
                spec_set=True,
            )
            fake_db.path_to_gn_label.return_value = (
                "//src/drv:serial-driver(//build/toolchain/fuchsia:x64-shared)"
            )
            mock_load_db.return_value = fake_db
            mock_query_ninja.side_effect = fake_ninja
            mock_query_bazel.side_effect = fake_bazel

            gn_cmds, gn_errs = vpc.capture_commands(
                "gn", checkout, pkg_facts, bins, "arm64"
            )
            bz_cmds, bz_errs = vpc.capture_commands(
                "bazel", checkout, pkg_facts, bins, "arm64"
            )

            self.assertEqual(gn_errs, [])
            self.assertEqual(bz_errs, [])
            self.assertEqual(
                sorted(gn_cmds),
                [
                    "driver/serial.so cpp_compile arm64",
                    "driver/serial.so cpp_link arm64",
                ],
            )
            self.assertEqual(sorted(bz_cmds), sorted(gn_cmds))
            self.assertEqual(
                [(q.action_type, q.gn) for q in gn_queries],
                [
                    (
                        "cpp_link",
                        "//src/drv:serial-driver(//build/toolchain/fuchsia:arm64-shared)",
                    ),
                    (
                        "cpp_compile",
                        "//src/drv:common(//build/toolchain/fuchsia:arm64-shared)",
                    ),
                ],
            )
            self.assertEqual(
                [
                    (q.action_type, q.bazel.label, q.bazel.cpu, q.bazel.use_pic)
                    for q in bz_queries
                ],
                [
                    (
                        "cpp_link",
                        "//src/drv:serial-driver.shlib",
                        "arm64",
                        False,
                    ),
                    ("cpp_compile", "//src/drv:common", "arm64", True),
                ],
            )

    @mock.patch.object(
        gn_ninja_outputs,
        "load_from_build_dir",
        autospec=True,
        spec_set=True,
    )
    @mock.patch.object(
        compare_utils,
        "query_ninja_commands",
        autospec=True,
        spec_set=True,
    )
    def test_capture_commands_falls_back_to_driver_gn_label(
        self,
        mock_query_ninja: mock.MagicMock,
        mock_load_db: mock.MagicMock,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = os.path.join(tmp, "fuchsia")
            build_dir = os.path.join(fuchsia_dir, "out", "default")
            os.makedirs(os.path.join(fuchsia_dir, "build/bazel/config"))
            os.makedirs(build_dir)
            with open(os.path.join(fuchsia_dir, ".jiri_manifest"), "w") as f:
                f.write("")
            with open(
                os.path.join(fuchsia_dir, "build/bazel/config/bazel_top_dir"),
                "w",
            ) as f:
                f.write("gen/build/bazel\n")
            with open(os.path.join(build_dir, "args.json"), "w") as f:
                json.dump({"target_cpu": "x64"}, f)
            checkout = vpc.Checkout(fuchsia_dir, build_dir)

            driver = (
                "//src/drv:serial-driver(//build/toolchain/fuchsia:x64-shared)"
            )
            bins = {
                "serial.so": {
                    "label": "//src/drv:serial-driver",
                    "actions": ["cpp_compile"],
                    "source": "serial.cc",
                    "compile_gn_label": "//src/drv:common",
                }
            }
            pkg_facts = {
                "blobs": {"driver/serial.so": {"elf": ELF}},
                "sources": {
                    "driver/serial.so": os.path.join(
                        build_dir, "x64-shared/serial.so"
                    )
                },
            }
            fake_db = mock.create_autospec(
                gn_ninja_outputs.NinjaOutputsTabular,
                instance=True,
                spec_set=True,
            )
            fake_db.path_to_gn_label.return_value = driver
            mock_load_db.return_value = fake_db
            tried: list[str] = []

            def fake_ninja(
                _runner: T.Any,
                qs: list[compare_utils.CompareCommandsQuery],
                **_kwargs: T.Any,
            ) -> dict[str, str]:
                tried.append(qs[0].gn)
                if qs[0].gn != driver:
                    # GN names its source_set differently from Bazel.
                    raise ValueError(f"Could not find outputs for {qs[0].gn}")
                return {qs[0].gn: "clang++ -Os -fPIC -c serial.cc"}

            mock_query_ninja.side_effect = fake_ninja
            cmds, errs = vpc.capture_commands("gn", checkout, pkg_facts, bins)

            self.assertEqual(
                tried,
                [
                    "//src/drv:common(//build/toolchain/fuchsia:x64-shared)",
                    driver,
                ],
            )
            self.assertEqual(errs, [])
            self.assertEqual(
                cmds["driver/serial.so cpp_compile"]["label"], driver
            )

            # When every candidate fails, one error names all the failures.
            mock_query_ninja.side_effect = ValueError("no outputs")
            cmds, errs = vpc.capture_commands("gn", checkout, pkg_facts, bins)
            self.assertEqual(cmds, {})
            self.assertEqual(
                errs,
                ["driver/serial.so cpp_compile: no outputs; no outputs"],
            )


GN_BUILD = 'fuchsia_package("pkg") {\n  package_name = "snapshot"\n}\n'
BAZEL_PKG = 'fx_package(name = "pkg", package_name = "snapshot")\n'


class BaseSwapTest(unittest.TestCase):
    """BaseSwap on a tiny git repo."""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.addCleanup(self.tmp.cleanup)
        self.git("init", "-q")
        self.write("a/f.txt", "base")
        self.write("a/gone.txt", "base only")
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "base",
        )
        self.write("a/f.txt", "changed")
        os.remove(os.path.join(self.dir, "a/gone.txt"))
        self.write("b/new.txt", "added")
        self.paths = ["a/f.txt", "a/gone.txt", "b/new.txt"]

    def git(self, *args: str) -> None:
        subprocess.check_call(["git", "-C", self.dir] + list(args))

    def write(self, path: str, text: str) -> None:
        full = os.path.join(self.dir, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(text)

    def read(self, path: str) -> T.Optional[str]:
        return cu.read_text(os.path.join(self.dir, path))

    def assert_changed_tree(self) -> None:
        self.assertEqual(
            [self.read(p) for p in self.paths], ["changed", None, "added"]
        )

    def test_swap_and_restore(self) -> None:
        with vpc.BaseSwap(self.dir, "HEAD", self.paths) as swap:
            self.assertEqual(
                [self.read(p) for p in self.paths], ["base", "base only", None]
            )
            self.assertTrue(os.path.exists(swap.journal))
        self.assert_changed_tree()
        self.assertFalse(os.path.exists(swap.journal))
        self.assertFalse(os.path.exists(swap.backup_dir))

    def test_restores_after_an_exception(self) -> None:
        with self.assertRaises(RuntimeError):
            with vpc.BaseSwap(self.dir, "HEAD", self.paths):
                raise RuntimeError("build crashed")
        self.assert_changed_tree()

    def test_restores_on_sigterm(self) -> None:
        with self.assertRaises(SystemExit):
            with vpc.BaseSwap(self.dir, "HEAD", self.paths):
                os.kill(os.getpid(), signal.SIGTERM)
                time.sleep(5)  # The handler raises before this ends.
        self.assert_changed_tree()

    def test_never_overwrites_a_file_edited_during_the_swap(self) -> None:
        swap = vpc.BaseSwap(self.dir, "HEAD", self.paths)
        with self.assertRaises(vpc.BaseSwapRestoreError):
            with swap:
                self.write("a/f.txt", "edited meanwhile")
        self.assertEqual(self.read("a/f.txt"), "edited meanwhile")
        # The others are restored; the journal keeps the conflict.
        self.assertEqual(self.read("b/new.txt"), "added")
        with open(swap.journal) as f:
            self.assertEqual(
                [e["path"] for e in json.load(f)["paths"]], ["a/f.txt"]
            )
        # A pending journal blocks the next swap.
        with self.assertRaises(vpc.BaseSwapError):
            with vpc.BaseSwap(self.dir, "HEAD", self.paths):
                pass

    def test_mode_only_change_survives(self) -> None:
        path = os.path.join(self.dir, "a/f.txt")
        self.write("a/f.txt", "base")
        os.chmod(path, 0o755)
        with vpc.BaseSwap(self.dir, "HEAD", self.paths):
            pass
        self.assertTrue(os.access(path, os.X_OK))

    def test_committed_rename_reverts_its_old_path(self) -> None:
        # `git diff --name-only` lists only the new path of a rename.
        self.git("checkout", "-q", "--", ".")
        self.git("clean", "-qfd")
        self.git("mv", "a/gone.txt", "a/moved.txt")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "mv",
        )
        with vpc.BaseSwap(self.dir, "HEAD~1", ["a/moved.txt"]):
            self.assertEqual(self.read("a/gone.txt"), "base only")
            self.assertIsNone(self.read("a/moved.txt"))
        self.assertIsNone(self.read("a/gone.txt"))
        self.assertEqual(self.read("a/moved.txt"), "base only")

    def test_leaves_unlisted_and_checker_files_alone(self) -> None:
        self.write("c/unrelated.txt", "edited")
        self.write("build/beads/checker.py", "edited")
        self.git("add", "c/unrelated.txt", "build/beads/checker.py")
        with vpc.BaseSwap(
            self.dir, "HEAD", self.paths + ["build/beads/checker.py"]
        ):
            self.assertEqual(self.read("c/unrelated.txt"), "edited")
            self.assertEqual(self.read("build/beads/checker.py"), "edited")
        self.assert_changed_tree()

    def test_busy_parity_lock_is_an_error_not_a_wait(self) -> None:
        # tests_json_parity holds it while it waits for the build lock.
        swap = vpc.BaseSwap(self.dir, "HEAD", self.paths)
        os.makedirs(swap.state_dir, exist_ok=True)
        with open(os.path.join(swap.state_dir, "lock"), "a+") as held:
            fcntl.flock(held.fileno(), fcntl.LOCK_EX)
            with self.assertRaises(vpc.BaseSwapError):
                with swap:
                    pass
        self.assert_changed_tree()

    def test_refuses_too_many_files(self) -> None:
        with mock.patch.object(vpc, "MAX_SWAPPED_PATHS", 2):
            with self.assertRaises(vpc.BaseSwapError):
                with vpc.BaseSwap(self.dir, "HEAD", self.paths):
                    pass
        self.assert_changed_tree()

    def test_an_interrupted_swap_is_restored_before_checks_read_the_tree(
        self,
    ) -> None:
        # A SIGKILL leaves the journal; static checks call
        # wait_for_tests_json_parity_restore() first, which restores it.
        swap = vpc.BaseSwap(self.dir, "HEAD", self.paths)
        swap.__enter__()
        for sig, handler in swap._old_handlers.items():
            signal.signal(sig, handler)
        assert swap._lock is not None
        os.close(swap._lock)  # The killed process's lock goes away.
        self.assertEqual(self.read("a/f.txt"), "base")
        checks = os.path.join(_DIR, "..", "planter", "machinery", "checks")
        sys.path.insert(0, checks)
        self.addCleanup(sys.path.remove, checks)
        import planter_check_lib as pcl

        path = os.path.dirname(sys.executable) + os.pathsep + os.environ["PATH"]
        with mock.patch.dict(os.environ, {"PATH": path}):
            pcl.wait_for_tests_json_parity_restore(self.dir)
        self.assert_changed_tree()
        self.assertFalse(os.path.exists(swap.journal))


class RunDetectedTest(unittest.TestCase):
    """Runs the Planter flow on a tiny git repo with `capture` mocked."""

    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.dir = self.tmp.name
        self.git("init", "-q")
        self.write("src/snap/BUILD.gn", GN_BUILD)
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "base",
        )
        self.args = argparse.Namespace(
            workdir=self.dir,
            build_dir=self.dir,
            base="HEAD",
            phase="auto",
            tier="quick",
            no_build=False,
        )
        env = {
            k: v for k, v in os.environ.items() if not k.startswith("PLANTER_")
        }
        self.env = mock.patch.dict(os.environ, env, clear=True)
        self.env.start()
        # Each run makes a Checkout that holds the build lock for the life
        # of the process; a second run in one test would wait for the first.
        lock = mock.patch.object(vpc.Checkout, "lock")
        lock.start()
        self.addCleanup(lock.stop)

    def tearDown(self) -> None:
        self.env.stop()
        self.tmp.cleanup()

    def git(self, *args: str) -> None:
        subprocess.check_call(["git", "-C", self.dir] + list(args))

    def write(self, path: str, text: str) -> None:
        full = os.path.join(self.dir, path)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "w") as f:
            f.write(text)

    def run_with(self, gn: T.Any, bazel: T.Any) -> list[dict[str, T.Any]]:
        """Runs the flow; passing GN facts means Planter's phase-1 run."""

        def fake_capture(side: str, *args: T.Any, **kwargs: T.Any) -> T.Any:
            return (gn if side == "gn" else bazel), []

        env = {"PLANTER_CUTOVER_PHASE": "parallel"} if gn is not None else {}
        with mock.patch.object(
            vpc, "capture", side_effect=fake_capture
        ), mock.patch.dict(os.environ, env):
            return vpc.run_detected(self.args, [])

    def categories(self, findings: list[dict[str, T.Any]]) -> list[str]:
        return [f["category"] for f in findings]

    def test_no_cutover_prints_nothing(self) -> None:
        self.write("src/snap/README.md", "x")
        self.assertEqual(self.run_with(facts(), facts()), [])

    def test_parallel_then_final(self) -> None:
        self.write(
            "src/snap/BUILD.bazel",
            'fx_package(name = "pkg", package_name = "snapshot")\n',
        )
        findings = self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertTrue(all(f["severity"] == "INFO" for f in findings))
        self.assertIn("phase-1 record written", findings[-1]["message"])
        self.assertTrue(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )

        # Final: GN package deleted, Bazel package unchanged. The packages are
        # compared again with the same result.
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertNotIn("(Recorded in phase 1.)", findings[0]["message"])
        self.assertIn(
            "Guard: passed: the Bazel package is unchanged since phase 1 "
            "(meta.far p1)",
            findings[-1]["message"],
        )
        self.assertIn(
            "Not covered: arm64 build commands for bin/snapshot",
            findings[-1]["message"],
        )

        # Final with a changed Bazel package: the recompare reports the real
        # difference, the summary names the changed file, and the guard
        # flags the difference that phase 1 did not report.
        bazel = facts(merkle="p2", blobs={})
        findings = self.run_with(None, bazel)
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_missing_blob",
                "cutover_diff_guard",
                "cutover_summary",
            ],
        )
        self.assertTrue(
            findings[0]["message"].startswith("[snapshot:bin/snapshot] ")
        )
        summary = findings[-1]["message"]
        self.assertIn("the Bazel package changed since phase 1", summary)
        self.assertIn("Changed files: bin/snapshot removed", summary)
        self.assertIn("Guard: FAILED: 1 difference(s)", summary)

    def record(self) -> dict[str, T.Any]:
        record = cu.read_record(cu.record_path(self.dir, "snapshot", "pkg"))
        assert record is not None
        return record

    def rewrite_record(self, record: dict[str, T.Any]) -> None:
        with open(cu.record_path(self.dir, "snapshot", "pkg"), "w") as f:
            json.dump(record, f)

    def make_v1_record(self) -> None:
        record = self.record()
        del record["gn_facts"], record["build_cpu"]
        record["schema_version"] = 1
        self.rewrite_record(record)

    def test_record_keeps_gn_facts_and_commands(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        gn = facts(sources={"bin/snapshot": "/out/exe.unstripped/snapshot"})
        self.run_with(gn, facts(merkle="p1"))
        record = self.record()
        self.assertEqual(record["schema_version"], 2)
        self.assertEqual(record["build_cpu"], "x64")
        expected = dict(gn)
        del expected["sources"]
        self.assertEqual(record["gn_facts"], expected)

    def test_final_recompares_changed_commands(self) -> None:
        # Live-run bug (fxr/1971475): `crate_name` was removed after phase 1
        # and the final phase did not report the `--crate-name` difference.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        rustc = {
            "bin/snapshot rustc": {
                "label": "x",
                "args": ["--crate-name reachability", "-Copt-level=z"],
            },
        }
        self.run_with(facts(commands=rustc), facts(merkle="p1", commands=rustc))
        self.write("src/snap/BUILD.gn", "")
        changed_elf = dict(ELF, needed=[])
        changed = facts(
            merkle="p2",
            blobs={
                "bin/snapshot": {"merkle": "b", "size": 1, "elf": changed_elf}
            },
            commands={
                "bin/snapshot rustc": {
                    "label": "x",
                    "args": ["--crate-name bin", "-Copt-level=z"],
                },
            },
        )
        findings = self.run_with(None, changed)
        # New differences after a Bazel change: the guard asks for a verdict.
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_diff_elf_needed",
                "cutover_diff_guard",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        guard = findings[2]["message"]
        self.assertTrue(guard.startswith("[snapshot:meta.far] "))
        self.assertIn(
            "New or changed differences (reported above): [snapshot:bin/snapshot], "
            "[snapshot:bin/snapshot rustc]",
            guard,
        )
        self.assertEqual(findings[2]["severity"], "INFO")
        self.assertIn("Guard: FAILED: 2 difference(s)", findings[-1]["message"])
        self.assertIn("GN: --crate-name reachability", findings[0]["message"])
        self.assertIn("Bazel: --crate-name bin", findings[0]["message"])
        self.assertIn("GN: libc.so", findings[1]["message"])
        self.assertIn(
            "Changed files: bin/snapshot a -> b", findings[-1]["message"]
        )
        self.assertIn(
            "Differences: package contents 1, build commands 1.",
            findings[-1]["message"],
        )

    def test_unchanged_package_gives_phase_one_findings(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        bazel = facts(opt="-O0", merkle="p1", blobs={})
        phase1 = self.run_with(facts(), bazel)
        self.write("src/snap/BUILD.gn", "")
        final = self.run_with(None, bazel)
        self.assertEqual(final[:-1], phase1[:-1])
        self.assertNotIn("cutover_diff_guard", self.categories(final))
        self.assertIn("unchanged since phase 1", final[-1]["message"])

    def test_rebase_is_noted_not_failed(self) -> None:
        bazel_build = 'fx_package(name = "pkg", package_name = "snapshot")\n'
        self.write("src/snap/BUILD.bazel", bazel_build)
        self.run_with(facts(), facts(merkle="p1"))
        self.rebase(bazel_build)
        findings = self.run_with(None, facts(merkle="p2"))
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_not_covered", "cutover_summary"],
        )
        self.assertIn("the change base moved", findings[-1]["message"])
        self.assertIn("Guard: passed: no difference", findings[-1]["message"])
        self.assertIn("Changed files: none found", findings[-1]["message"])

    def rebase(self, bazel_build: str) -> None:
        """Moves the change onto a new base, then finishes the cutover."""
        os.remove(os.path.join(self.dir, "src/snap/BUILD.bazel"))
        self.write("other.txt", "x")
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "upstream",
        )
        self.write("src/snap/BUILD.bazel", bazel_build)
        self.write("src/snap/BUILD.gn", "")

    def test_v1_record_replays_and_guards(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.make_v1_record()
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            ["cutover_diff_cmd_flags", "cutover_summary"],
        )
        self.assertIn("(Recorded in phase 1.)", findings[0]["message"])
        self.assertIn(
            "Guard: record predates recompare (v1); passed",
            findings[-1]["message"],
        )

        findings = self.run_with(None, facts(merkle="p2", blobs={}))
        self.assertEqual(
            self.categories(findings),
            ["cutover_diff_cmd_flags", "cutover_diff_guard", "cutover_summary"],
        )
        guard = findings[1]["message"]
        self.assertTrue(guard.startswith("[snapshot:meta.far] "))
        self.assertIn("Changed files: bin/snapshot removed", guard)
        self.assertIn(
            "Changed facts: cutover_diff_missing_blob bin/snapshot", guard
        )
        self.assertNotIn("non-deterministic", guard)
        self.assertIn(
            "Guard: record predates recompare (v1); FAILED",
            findings[-1]["message"],
        )

    def test_v1_record_rebase_turns_guard_into_info(self) -> None:
        bazel_build = 'fx_package(name = "pkg", package_name = "snapshot")\n'
        self.write("src/snap/BUILD.bazel", bazel_build)
        self.run_with(facts(), facts(merkle="p1"))
        self.make_v1_record()
        self.rebase(bazel_build)
        findings = self.run_with(None, facts(merkle="p2", blobs={}))
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_guard_rebased", "cutover_summary"],
        )
        self.assertIn(
            "cutover_diff_missing_blob bin/snapshot", findings[0]["message"]
        )
        self.assertIn("skipped (rebased", findings[-1]["message"])

    def test_harness_record_dir(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                stale = os.path.join(records, "stale.json")
                with open(stale, "w") as f:
                    json.dump(
                        {"schema_version": 2, "timestamp": 0, "workdir": "/x"},
                        f,
                    )
                self.run_with(facts(), facts(opt="-O0", merkle="p1"))
                path = os.path.join(records, "snapshot--pkg.json")
                self.assertEqual(
                    cu.record_path(self.dir, "snapshot", "pkg"), path
                )
                self.assertTrue(os.path.exists(path))
                # Planter owns the directory: nothing is pruned there.
                self.assertTrue(os.path.exists(stale))
                # A task resumed in another checkout still finds its record.
                record = self.record()
                record["workdir"] = "/some/other/worktree"
                self.rewrite_record(record)
                self.write("src/snap/BUILD.gn", "")
                findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
                self.assertEqual(
                    self.categories(findings),
                    [
                        "cutover_diff_cmd_flags",
                        "cutover_info_not_covered",
                        "cutover_summary",
                    ],
                )
                # Another cutover's record is still ignored.
                record["gn_label"] = "//src/other:pkg"
                self.rewrite_record(record)
                findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
                self.assertEqual(
                    self.categories(findings),
                    ["cutover_info_phase1_missing", "cutover_summary"],
                )
        # Nothing was written to the git common dir.
        self.assertFalse(
            os.path.exists(os.path.join(self.dir, ".git", "planter-cutover"))
        )

    def test_harness_record_dir_adopts_a_local_record(self) -> None:
        # A task that was mid-cutover when Planter started passing the
        # directory: its record is in the git common dir.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        local = cu.record_path(self.dir, "snapshot", "pkg")
        self.write("src/snap/BUILD.gn", "")
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
                self.assertEqual(
                    self.categories(findings),
                    [
                        "cutover_diff_cmd_flags",
                        "cutover_info_not_covered",
                        "cutover_summary",
                    ],
                )
                # Copied, so Planter stores it in the ledger.
                copied = cu.read_record(
                    os.path.join(records, "snapshot--pkg.json")
                )
                self.assertEqual(copied, cu.read_record(local))
                self.assertEqual(os.listdir(records), ["snapshot--pkg.json"])

    def test_harness_record_dir_never_adopts_an_expired_record(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        record = self.record()
        record["timestamp"] = 0
        self.rewrite_record(record)
        local = cu.record_path(self.dir, "snapshot", "pkg")
        self.write("src/snap/BUILD.gn", "")
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                findings = self.run_with(None, facts(merkle="p1"))
                self.assertEqual(os.listdir(records), [])
        self.assertFalse(os.path.exists(local))
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )

    def test_harness_record_dir_keeps_another_cutovers_record(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        with tempfile.TemporaryDirectory() as records:
            # An old-style record of another cutover with the same name.
            other = os.path.join(records, "snapshot.json")
            with open(other, "w") as f:
                json.dump({"schema_version": 2, "gn_label": "//x:y"}, f)
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                findings = self.run_with(None, facts(merkle="p1"))
            with open(other) as f:
                self.assertEqual(json.load(f)["gn_label"], "//x:y")
            self.assertEqual(
                sorted(os.listdir(records)),
                ["snapshot--pkg.json", "snapshot.json"],
            )
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_not_covered", "cutover_summary"],
        )

    def commit_file(self, path: str, text: str, subject: str) -> str:
        """Commits only `path`, moving the change base. Returns its sha."""
        self.write(path, text)
        self.git("add", path)
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            subject,
        )
        return subprocess.check_output(
            ["git", "-C", self.dir, "rev-parse", "--short=12", "HEAD"],
            text=True,
        ).strip()

    def test_base_drift_names_the_commit_behind_a_new_flag(self) -> None:
        # fxr/1983119 shape: after phase 1 the change is rebased onto a tree
        # that allows a lint for both GN and Bazel. Only the Bazel command
        # is rebuilt, so the flag reads as a new difference.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        flag = "-Auncommon_codepoints"
        bazel = facts(
            merkle="p2",
            commands={
                "bin/snapshot cpp_compile": {
                    "label": "x",
                    "args": ["clang++", "-O2", "-c", flag],
                }
            },
        )

        # A commit outside the build config paths is not named.
        self.commit_file(
            "docs/lints.md", f'rustflags = [ "{flag}" ]\n', "Document lints"
        )
        outside = {f["category"]: f for f in self.run_with(None, bazel)}
        self.assertIn("cutover_diff_guard", outside)
        self.assertNotIn(
            "Base drift", outside["cutover_diff_cmd_flags"]["message"]
        )
        self.assertNotIn("Base drift", outside["cutover_diff_guard"]["message"])

        self.write(
            "build/config/rust/lints/lint_configs.bzl",
            '{"uncommon_codepoints": "allow"}\n',
        )
        self.git("add", "build/config/rust/lints/lint_configs.bzl")
        sha = self.commit_file(
            "build/config/rust/lints/BUILD.gn",
            f'rustflags = [ "{flag}" ]\n',
            "[build][rust] Temporarily allow uncommon_codepoints",
        )
        drifted = {f["category"]: f for f in self.run_with(None, bazel)}
        note = (
            f"Base drift: {flag} (bin/snapshot cpp_compile) was added or "
            f"removed in GN and Bazel files by {sha}"
        )
        flags = drifted["cutover_diff_cmd_flags"]["message"].splitlines()
        self.assertTrue(
            any(
                flag.startswith(note) and "allow uncommon_codepoints" in flag
                for flag in flags
            ),
            flags,
        )
        self.assertTrue(flags[-1].startswith("Device impact: "))
        self.assertIn(note, drifted["cutover_diff_guard"]["message"])
        # The notes are not content: verdicts and the guard match as before.
        for category in ("cutover_diff_cmd_flags", "cutover_diff_guard"):
            self.assertEqual(
                drifted[category]["fingerprint"],
                outside[category]["fingerprint"],
            )

    def test_base_drift_looks_up_flags_new_on_the_bazel_side(self) -> None:
        def flag(item: str, gn: str, bazel: str) -> cu.Diff:
            return cu.Diff(
                "cmd_flags",
                "bin/x rustc",
                gn,
                bazel,
                item=item,
                comparison="build_commands",
            )

        new_flag = flag("-Anew", "absent", "present")
        # Phase 1 already reported -Cold (GN only) and -Cbazel (Bazel only).
        old_gn_only = flag("-Cold", "present", "absent")
        old_bazel_only = flag("-Cbazel", "absent", "present")
        phase1 = {"bin/x rustc": {"label": "x", "args": ["rustc", "-Cbazel"]}}
        diffs = [old_gn_only, old_bazel_only, new_flag]
        log = "\x01abc subject\n\nbuild/bazel/flags.bzl\n"
        with mock.patch.object(
            cu, "git", autospec=True, return_value=log
        ) as git:
            # A key phase 1 reported the same way is not looked up.
            self.assertEqual(
                vpc.base_drift(
                    self.dir, "a", "b", diffs, phase1, "p", ["p:other"]
                ),
                {},
            )
            git.assert_not_called()
            # Under a new key, only the flag whose Bazel side changed.
            self.assertEqual(
                vpc.base_drift(
                    self.dir, "a", "b", diffs, phase1, "p", ["p:bin/x rustc"]
                ),
                {
                    "p:bin/x rustc": [
                        "Base drift: -Anew (bin/x rustc) was added or removed in "
                        "Bazel files only (GN at this base still lacks it) by "
                        "abc subject, between the phase-1 base a and this "
                        "base b."
                    ]
                },
            )
            git.assert_called_once_with(
                self.dir,
                [
                    "log",
                    "--abbrev=12",
                    "--format=%x01%h %s",
                    "--name-only",
                    "--pickaxe-all",
                    '-S"-Anew"',
                    "--end-of-options",
                    "a..b",
                    "--",
                    "build/config",
                    "build/bazel",
                    "build/bazel_sdk",
                ],
            )

    def test_base_drift_words_removals_and_skips_unknown_keys(self) -> None:
        # The Bazel command dropped a flag that GN and Bazel both had.
        gone = cu.Diff(
            "cmd_flags",
            "bin/x rustc",
            "present",
            "absent",
            item="-Agone",
            comparison="build_commands",
        )
        phase1 = {"bin/x rustc": {"label": "x", "args": ["rustc", "-Agone"]}}
        log = "\x01abc subject\n\nbuild/bazel/flags.bzl\n"
        with mock.patch.object(
            cu, "git", autospec=True, return_value=log
        ) as git:
            (note,) = vpc.base_drift(
                self.dir, "a", "b", [gone], phase1, "p", ["p:bin/x rustc"]
            )["p:bin/x rustc"]
            self.assertIn(
                "Bazel files only (GN at this base still has it)", note
            )
            git.reset_mock()
            # Phase 1 has no Bazel command under the key: nothing to compare.
            self.assertEqual(
                vpc.base_drift(
                    self.dir, "a", "b", [gone], {}, "p", ["p:bin/x rustc"]
                ),
                {},
            )
            git.assert_not_called()

    def test_drift_notes_only_go_on_build_command_findings(self) -> None:
        findings = [
            {
                "category": category,
                "message": "[p:bin/x rustc] x\nDevice impact: y",
            }
            for category in ("cutover_diff_cmd_flags", "cutover_diff_guard")
        ]
        vpc.add_drift_notes(findings, {"p:bin/x rustc": ["Base drift: z"]})
        self.assertEqual(
            [f["message"] for f in findings],
            [
                "[p:bin/x rustc] x\nBase drift: z\nDevice impact: y",
                "[p:bin/x rustc] x\nDevice impact: y",
            ],
        )

    def test_base_drift_needs_a_moved_base(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        bazel = facts(
            merkle="p2",
            commands={
                "bin/snapshot cpp_compile": {
                    "label": "x",
                    "args": ["clang++", "-O2", "-c", "-Anew"],
                }
            },
        )
        with mock.patch.object(vpc, "base_drift", autospec=True) as drift:
            findings = self.run_with(None, bazel)
        self.assertIn("cutover_diff_guard", self.categories(findings))
        drift.assert_not_called()

    def test_changed_details_under_a_reported_key_trip_the_guard(self) -> None:
        # Phase 1 reported a flag difference under `bin/snapshot cpp_compile`
        # and the uploader may have called it benign; after phase 1 another
        # flag differs under the same key. That is new content: the guard
        # asks again instead of letting the old verdict cover it (G3).
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        phase1 = self.record()["findings"]
        self.assertTrue(all(f.get("fingerprint") for f in phase1))
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(opt="-O3", merkle="p2"))
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_diff_guard",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertIn(
            "[snapshot:bin/snapshot cpp_compile]", findings[1]["message"]
        )
        self.assertNotEqual(
            findings[0]["fingerprint"], phase1[0]["fingerprint"]
        )
        self.assertIn("Guard: FAILED: 1 difference(s)", findings[-1]["message"])

    def test_record_from_another_build_cpu_keeps_guard_keys(self) -> None:
        # Phase 1 ran in an x64 checkout; the final phase runs in an arm64
        # one (records move with PLANTER_CUTOVER_RECORD_DIR). The recorded
        # x64 commands are now keyed `... x64`, and so must the recorded
        # findings be, or an unchanged flag difference reads as new.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        with open(os.path.join(self.dir, "args.json"), "w") as f:
            json.dump({"target_cpu": "arm64"}, f)
        bazel = facts(
            opt="-O0",
            merkle="p2",
            commands={
                "bin/snapshot cpp_compile x64": {
                    "label": "x",
                    "args": ["clang++", "-O0", "-c"],
                }
            },
        )
        findings = self.run_with(None, bazel)
        self.assertNotIn("cutover_diff_guard", self.categories(findings))
        self.assertTrue(
            findings[0]["message"].startswith(
                "[snapshot:bin/snapshot cpp_compile x64] "
            )
        )
        self.assertIn("Guard: passed: no difference", findings[-1]["message"])

    def test_new_difference_keys_compares_content(self) -> None:
        def f(key: str, fp: str = "", body: str = "GN: a") -> dict[str, T.Any]:
            out = {
                "category": "cutover_diff_cmd_flags",
                "message": f"[snapshot:{key}] x\nTarget: //t\n{body}",
            }
            if fp:
                out["fingerprint"] = fp
            return out

        self.assertEqual(
            vpc.new_difference_keys([f("k", "1")], [f("k", "1")]), []
        )
        self.assertEqual(
            vpc.new_difference_keys([f("k", "1")], [f("k", "2")]),
            ["snapshot:k"],
        )
        self.assertEqual(
            vpc.new_difference_keys([f("k", "1")], [f("j", "1")]),
            ["snapshot:j"],
        )
        # A record from before fingerprints compares the messages, without
        # the key and target lines.
        old = f("k")
        self.assertEqual(vpc.new_difference_keys([old], [f("k", "9")]), [])
        self.assertEqual(
            vpc.new_difference_keys([old], [f("k", "9", body="GN: b")]),
            ["snapshot:k"],
        )

    def test_unpaired_gn_package_deletion_is_not_compared(self) -> None:
        # D1: the GN package is deleted, but the Bazel package that replaces
        # it landed earlier, so no cutover is detected; it was not compared.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "bazel",
        )
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts())
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_not_compared", "cutover_summary"],
        )
        note, summary = findings
        self.assertEqual(note["file"], "src/snap/BUILD.gn")
        self.assertTrue(note["message"].startswith("[//src/snap:pkg] "))
        self.assertIn("is deleted", note["message"])
        self.assertRegex(note["fingerprint"], r"^[0-9a-f]{16}$")
        self.assertIn(
            "(GN `//src/snap:pkg` -> Bazel `none paired`)", summary["message"]
        )
        self.assertIn(
            "Package contents: not compared (no paired Bazel package)",
            summary["message"],
        )
        self.assertEqual(note["reason"], "no paired Bazel package (gone)")
        self.assertIn("in the same directory", note["message"])

    def test_unpaired_bazel_inputs_package_advice(self) -> None:
        # A GN package next to the assembly has no Bazel package in the
        # same directory to add.
        self.write(
            "bundles/assembly/bazel_inputs/BUILD.gn",
            'fuchsia_package("x.bootfs_files_package") {\n}\n',
        )
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "flat",
        )
        self.write("bundles/assembly/bazel_inputs/BUILD.gn", "")
        note, _ = self.run_with(None, facts())
        self.assertTrue(
            note["message"].startswith(
                "[//bundles/assembly/bazel_inputs:x.bootfs_files_package] "
            )
        )
        self.assertNotIn("in the same directory", note["message"])
        self.assertIn("same package name", note["message"])

    def test_unverified_notes_have_stable_fingerprints(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write("src/snap/BUILD.gn", "")
        first = self.run_with(None, facts())
        self.assertEqual(
            self.categories(first),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )
        # The message names the record path, which differs per checkout;
        # the fingerprint does not.
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                second = self.run_with(None, facts())
        self.assertNotEqual(first[0]["message"], second[0]["message"])
        self.assertEqual(first[0]["fingerprint"], second[0]["fingerprint"])

    def test_jiri_sync_shape_has_no_guard(self) -> None:
        # fxr/1972034 shape: the Bazel package changed after phase 1 (e.g.
        # a jiri sync), but no difference is new.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        resynced = facts(
            opt="-O0",
            merkle="p2",
            blobs={
                "bin/snapshot": {"merkle": "z", "size": 1, "elf": dict(ELF)}
            },
        )
        findings = self.run_with(None, resynced)
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        summary = findings[-1]["message"]
        self.assertIn("Guard: passed: no difference", summary)
        self.assertIn("Changed files: bin/snapshot a -> z", summary)

    def test_shared_package_names_get_their_own_records_and_keys(self) -> None:
        gn = (
            'fuchsia_package("package-debug") {\n'
            '  package_name = "snapshot"\n}\n'
            'fuchsia_package("package-debug-less-logs") {\n'
            '  package_name = "snapshot"\n}\n'
        )
        self.write("src/snap/BUILD.gn", gn)
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "two",
        )
        self.write(
            "src/snap/BUILD.bazel",
            'fx_package(name = "package-debug", package_name = "snapshot")\n'
            'fx_package(name = "package-debug-less-logs", package_name = "snapshot")\n',
        )
        findings = self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        flags = [
            f["message"].splitlines()[0]
            for f in findings
            if f["category"] == "cutover_diff_cmd_flags"
        ]
        self.assertEqual(
            [m.split("]")[0] for m in flags],
            [
                "[snapshot--package-debug:bin/snapshot cpp_compile",
                "[snapshot--package-debug-less-logs:bin/snapshot cpp_compile",
            ],
        )
        for target in ("package-debug", "package-debug-less-logs"):
            self.assertTrue(
                os.path.exists(cu.record_path(self.dir, "snapshot", target))
            )

    def test_ambiguous_gn_package_is_not_compared(self) -> None:
        gn = (
            'fuchsia_package("a") {\n  package_name = "snapshot"\n}\n'
            'fuchsia_package("b") {\n  package_name = "snapshot"\n}\n'
        )
        self.write("src/snap/BUILD.gn", gn)
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "two",
        )
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        findings = self.run_with(facts(), facts())
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_info_ambiguous",
                "cutover_info_not_compared",
                "cutover_summary",
            ],
        )
        self.assertIn("`//src/snap:a`, `//src/snap:b`", findings[0]["message"])
        self.assertIn("Not covered: everything", findings[-1]["message"])

    def test_bridge_in_place_is_a_cutover(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write(
            "src/snap/BUILD.gn",
            'bazel_fuchsia_package("pkg") {\n  package_name = "snapshot"\n}\n',
        )
        findings = self.run_with(None, facts())
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )
        self.assertIn("phase `final`", findings[-1]["message"])

    def test_dual_build_reported_once_with_reason(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        findings = self.run_with(None, facts())
        (f,) = findings
        self.assertEqual(f["category"], "cutover_info_dual_build_only")
        self.assertIn(
            "`snapshot` (held back: the hand-written GN package still exists)",
            f["message"],
        )

    def test_old_record_name_is_read_and_migrated(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        new = cu.record_path(self.dir, "snapshot", "pkg")
        old = cu.record_path(self.dir, "snapshot")
        os.rename(new, old)
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertTrue(os.path.exists(new))
        # An old unsuffixed `[snapshot:...]` finding key matches a suffixed
        # `[snapshot--pkg:...]` key when another cutover shares the name.
        self.assertEqual(
            vpc.new_difference_keys(
                [
                    {
                        "category": "cutover_diff_cmd_flags",
                        "message": "[snapshot:bin/snapshot cpp_compile] x",
                    }
                ],
                [
                    {
                        "category": "cutover_diff_cmd_flags",
                        "message": "[snapshot--pkg:bin/snapshot cpp_compile] x",
                    }
                ],
            ),
            [],
        )

    def test_harness_record_dir_ignores_other_checkouts_local_record(
        self,
    ) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        record = self.record()
        record["workdir"] = "/some/other/worktree"
        self.rewrite_record(record)
        self.write("src/snap/BUILD.gn", "")
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                findings = self.run_with(None, facts(merkle="p1"))
                self.assertEqual(os.listdir(records), [])
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )

    def test_harness_phase_one_replaces_the_local_record(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        local = cu.record_path(self.dir, "snapshot", "pkg")
        with tempfile.TemporaryDirectory() as records:
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                # A phase 1 that fails must not leave the old record to be
                # adopted by the final phase.
                self.args.phase = "parallel"
                self.run_with(None, None)
                self.assertFalse(os.path.exists(local))
                self.assertEqual(os.listdir(records), [])
                self.run_with(facts(), facts(merkle="p2"))
                # Only the compact record: no manifest copy.
                self.assertEqual(os.listdir(records), ["snapshot--pkg.json"])
                with open(os.path.join(records, "snapshot--pkg.json")) as f:
                    self.assertNotIn("\n", f.read())

    def test_error_in_one_cutover_keeps_recorded_findings(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.write("src/snap/BUILD.gn", "")
        with mock.patch.object(vpc, "capture", side_effect=ValueError("boom")):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_tool_unavailable",
                "cutover_info_not_compared",
                "cutover_summary",
            ],
        )
        self.assertIn("internal error", findings[-1]["message"])

    def test_record_from_another_checkout_is_ignored(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        path = cu.record_path(self.dir, "snapshot", "pkg")
        record = cu.read_record(path)
        assert record is not None
        record["workdir"] = "/some/other/worktree"
        with open(path, "w") as f:
            json.dump(record, f)
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )

    def test_guard_uses_the_recorded_package_cpu(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        path = cu.record_path(self.dir, "snapshot", "pkg")
        record = cu.read_record(path)
        assert record is not None
        self.assertEqual(record["package_cpu"], "x64")
        record["package_cpu"] = "arm64"
        with open(path, "w") as f:
            json.dump(record, f)
        self.write("src/snap/BUILD.gn", "")
        cpus = []

        def fake_capture(side: str, checkout: T.Any, *a: T.Any) -> T.Any:
            cpus.append(checkout.package_cpu)
            return facts(merkle="p1"), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual(cpus, ["arm64"])
        self.assertIn("compared on arm64", findings[-1]["message"])

        # A record naming an unknown CPU (it names an out dir) is not trusted.
        record["package_cpu"] = "../evil"
        with open(path, "w") as f:
            json.dump(record, f)
        cpus.clear()
        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            vpc.run_detected(self.args, [])
        self.assertEqual(cpus, ["x64"])

    def test_package_cpu_does_not_leak_between_cutovers(self) -> None:
        seen = []

        def fake_run(c: T.Any, args: T.Any, checkout: T.Any, *a: T.Any) -> None:
            seen.append(checkout.package_cpu)
            checkout.package_cpu = "arm64"  # As a final phase may do.

        with mock.patch.object(
            cu, "detect_cutovers", return_value=[mock.Mock(), mock.Mock()]
        ), mock.patch.object(
            cu, "unpaired_gn_packages", return_value=[]
        ), mock.patch.object(
            vpc, "select_phase", return_value="final"
        ), mock.patch.object(
            vpc, "_run_cutover", side_effect=fake_run
        ):
            vpc.run_detected(self.args, [])
        self.assertEqual(seen, ["x64", "x64"])

    def test_failed_parallel_build_drops_stale_record(self) -> None:
        self.args.phase = "parallel"
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        self.assertTrue(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )
        self.run_with(None, None)
        self.assertFalse(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )

    def test_bad_normalizations_do_not_block(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = os.path.join(tmp, "bad.json")
            with open(bad, "w") as f:
                f.write('[{"id": "x"}]')
            out = io.StringIO()
            with mock.patch.object(
                vpc, "NORMALIZATIONS_JSON", bad
            ), mock.patch.object(
                sys, "argv", ["vpc", "--json", "--workdir", self.dir]
            ), mock.patch(
                "sys.stdout", out
            ):
                self.assertEqual(vpc.main(), 0)
        self.assertEqual(json.loads(out.getvalue()), [])

    def test_skipped_builds_write_no_record(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.args.no_build = True
        findings = self.run_with(facts(), facts())
        self.assertIn("record not written", findings[-1]["message"])
        self.assertFalse(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )

    def test_exception_in_parallel_drops_stale_record(self) -> None:
        self.args.phase = "parallel"
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        with mock.patch.object(vpc, "capture", side_effect=ValueError("boom")):
            vpc.run_detected(self.args, [])
        self.assertFalse(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )

    def test_unittest_package_builds_inner_target(self) -> None:
        self.args.phase = "parallel"
        self.write("src/snap/BUILD.gn", 'fuchsia_unittest_package("t") {\n}\n')
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qam",
            "t",
        )
        self.write("src/snap/BUILD.bazel", 'fx_unittest_package(name = "t")\n')
        labels = []

        def fake_capture(
            side: str, checkout: T.Any, label: str, *a: T.Any
        ) -> T.Any:
            labels.append(label)
            return facts(package_name="t"), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            vpc.run_detected(self.args, [])
        self.assertEqual(labels, ["//src/snap:t", "//src/snap:t.package"])

    def test_bad_normalizations_are_reported_on_a_cutover(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            bad = os.path.join(tmp, "bad.json")
            with open(bad, "w") as f:
                f.write("not json")
            out = io.StringIO()
            summary = cu.new_finding(
                "cutover_consistency", "cutover_summary", "f", "s"
            )
            with mock.patch.object(
                vpc, "NORMALIZATIONS_JSON", bad
            ), mock.patch.object(
                vpc, "run_detected", return_value=[summary]
            ), mock.patch.object(
                sys, "argv", ["vpc", "--json", "--workdir", self.dir]
            ), mock.patch(
                "sys.stdout", out
            ):
                self.assertEqual(vpc.main(), 0)
        cats = [f["category"] for f in json.loads(out.getvalue())]
        self.assertEqual(
            cats, ["cutover_summary", "cutover_info_tool_unavailable"]
        )

    def test_skipped_builds_keep_planters_record(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        self.args.no_build = True
        self.run_with(facts(), facts(merkle="p1"))
        self.assertTrue(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )

    def test_malformed_registry_does_not_block(self) -> None:
        for content in ('["oops"]', '{"id": "x"}'):
            with tempfile.TemporaryDirectory() as tmp:
                bad = os.path.join(tmp, "bad.json")
                with open(bad, "w") as f:
                    f.write(content)
                out = io.StringIO()
                with mock.patch.object(
                    vpc, "NORMALIZATIONS_JSON", bad
                ), mock.patch.object(
                    sys, "argv", ["vpc", "--json", "--workdir", self.dir]
                ), mock.patch(
                    "sys.stdout", out
                ):
                    self.assertEqual(vpc.main(), 0)
                self.assertEqual(json.loads(out.getvalue()), [])

    def test_dual_built_package_is_not_compared(self) -> None:
        # A migrated test package next to its bazel2gn mirror is not a cutover.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write(
            "src/snap/BUILD.gn",
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'fuchsia_package("pkg") {\n  package_name = "snapshot-gn"\n}\n',
        )
        findings = self.run_with(None, facts())
        self.assertEqual(
            self.categories(findings), ["cutover_info_dual_build_only"]
        )
        self.assertIn("`snapshot`", findings[0]["message"])

    def test_mirror_is_not_compared_in_the_parallel_phase(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write(
            "src/snap/BUILD.gn",
            "## BAZEL2GN SENTINEL - DO NOT EDIT BELOW THIS LINE ##\n"
            'fuchsia_package("pkg") {\n  package_name = "snapshot-gn"\n}\n',
        )
        findings = self.run_with(facts(), facts())
        self.assertEqual(
            self.categories(findings), ["cutover_info_dual_build_only"]
        )

    def test_data_only_package_has_no_arm64_note(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        data = facts(blobs={"data/x": {"merkle": "d", "size": 1}}, commands={})
        findings = self.run_with(data, data)
        self.assertEqual(self.categories(findings), ["cutover_summary"])
        self.assertIn("Not covered: nothing", findings[0]["message"])

    def test_final_reanchors_recorded_findings(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        data = facts(blobs={"data/x": {"merkle": "d", "size": 1}}, commands={})
        missing = facts(blobs={}, commands={})
        self.run_with(data, missing)  # Records a missing_blob at line 1.
        # Phase 2 moves the package rule down two lines.
        self.write("src/snap/BUILD.bazel", "# a\n# b\n" + BAZEL_PKG)
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, missing)
        (f,) = [
            f for f in findings if f["category"] == "cutover_diff_missing_blob"
        ]
        self.assertEqual((f["file"], f["line"]), ("src/snap/BUILD.bazel", 3))

    def test_final_without_record_compares_with_the_base(self) -> None:
        # fxr/2027240: the coder skipped phase 1, so there is no record.
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write("src/snap/BUILD.gn", "")
        self.write("src/snap/new.txt", "added")
        seen: list[tuple[str, T.Optional[str], bool]] = []

        def fake_capture(side: str, *a: T.Any, **kw: T.Any) -> T.Any:
            seen.append(
                (
                    side,
                    cu.read_text(os.path.join(self.dir, "src/snap/BUILD.gn")),
                    os.path.exists(os.path.join(self.dir, "src/snap/new.txt")),
                )
            )
            if side == "gn":
                # The binaries come from the working tree's BUILD.bazel.
                self.assertIn("binaries", kw)
                return facts(), []
            return facts(opt="-O0", merkle="p1"), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        # The GN package was built with the base files, the Bazel package
        # with the change; the change is back afterwards.
        self.assertEqual(seen, [("bazel", "", True), ("gn", GN_BUILD, False)])
        self.assertEqual(
            cu.read_text(os.path.join(self.dir, "src/snap/BUILD.gn")), ""
        )
        self.assertEqual(
            cu.read_text(os.path.join(self.dir, "src/snap/new.txt")), "added"
        )
        self.assertFalse(
            os.path.exists(
                os.path.join(
                    self.dir, ".git", vpc.SWAP_STATE_DIRNAME, "restore.json"
                )
            )
        )
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
            ],
        )
        self.assertIn(
            "compared live with the GN package built at the change base",
            findings[-1]["message"],
        )
        # Later runs recompare against the record.
        self.assertTrue(
            os.path.exists(cu.record_path(self.dir, "snapshot", "pkg"))
        )
        findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
        self.assertIn(
            "Guard: passed: the Bazel package is unchanged",
            findings[-1]["message"],
        )

    def test_base_build_failure_is_one_unverified_note(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write("src/snap/BUILD.gn", "")
        failed = vpc.unverified_finding(
            "cutover_info_not_compared",
            "f",
            "k",
            "the gn package did not build",
            "ninja: build stopped: subcommand failed.",
        )

        def fake_capture(side: str, *a: T.Any, **kw: T.Any) -> T.Any:
            return (None, [failed]) if side == "gn" else (facts(), [])

        with mock.patch.dict(
            os.environ, {"PLANTER_CUTOVER_PHASE": "parallel"}
        ), mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        # Neither capture()'s note nor the phase-1 fallthrough note: one
        # unverified note, saying why.
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )
        self.assertEqual(
            findings[0]["reason"],
            "no phase-1 record; the GN package did not build at the change base",
        )
        # The build log stays visible.
        self.assertIn("ninja: build stopped", findings[0]["message"])
        self.assertEqual(
            cu.read_text(os.path.join(self.dir, "src/snap/BUILD.gn")), ""
        )

    def test_base_swap_restores_after_an_error(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write("src/snap/BUILD.gn", "")

        def fake_capture(side: str, *a: T.Any, **kw: T.Any) -> T.Any:
            if side == "gn":
                raise RuntimeError("ninja crashed")
            return facts(), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        self.assertIn(
            "cutover_info_tool_unavailable", self.categories(findings)
        )
        self.assertEqual(
            cu.read_text(os.path.join(self.dir, "src/snap/BUILD.gn")), ""
        )

    def setup_siblings(self) -> None:
        self.write(
            "src/snap/BUILD.gn",
            GN_BUILD + 'fuchsia_package("snapshot") {\n}\n',
        )
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "sibling",
        )
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.write(
            "src/snap/BUILD.gn",
            'bazel_fuchsia_package("snapshot") {\n  bazel_target = ":pkg"\n}\n',
        )

    def run_siblings(self, sibling: T.Any) -> list[dict[str, T.Any]]:
        def fake_capture(
            side: str, checkout: T.Any, label: str, *a: T.Any, **kw: T.Any
        ) -> T.Any:
            if side == "bazel":
                return facts(opt="-O0", merkle="p1"), []
            return (sibling if label.endswith(":snapshot") else facts()), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            return vpc.run_detected(self.args, [])

    def test_identical_sibling_is_covered(self) -> None:
        # fxr/2029985: GN `:bt-device-id` built the same package as the
        # primary GN package at the base.
        self.setup_siblings()
        findings = self.run_siblings(facts())
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_diff_cmd_flags",
                "cutover_info_not_covered",
                "cutover_summary",
                "cutover_info_sibling_covered",
            ],
        )
        self.assertTrue(
            findings[-1]["message"].startswith("[snapshot--pkg--gn-snapshot] ")
        )
        self.assertIn("covers it", findings[-1]["message"])

    def test_different_sibling_is_compared_with_the_bazel_package(
        self,
    ) -> None:
        self.setup_siblings()
        sibling = facts(
            blobs={
                "bin/snapshot": {"merkle": "a", "size": 1, "elf": dict(ELF)},
                "data/extra": {"merkle": "e", "size": 1},
            }
        )
        findings = self.run_siblings(sibling)
        keys = [
            f["message"].split("]")[0]
            for f in findings
            if f["category"].startswith("cutover_diff_")
        ]
        self.assertIn("[snapshot--pkg--gn-snapshot:data/extra", keys)
        self.assertNotIn(
            "cutover_info_sibling_covered", self.categories(findings)
        )

    def test_parallel_phase_does_not_build_siblings(self) -> None:
        self.setup_siblings()
        # Keep the primary GN package so phase 1 stays parallel.
        self.write(
            "src/snap/BUILD.gn",
            GN_BUILD
            + 'bazel_fuchsia_package("snapshot") {\n  bazel_target = ":pkg"\n}\n',
        )
        with mock.patch.object(vpc, "BaseSwap") as swap:
            findings = self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        swap.assert_not_called()
        notes = [
            f for f in findings if f["category"] == "cutover_info_not_compared"
        ]
        self.assertEqual(
            [f["reason"] for f in notes],
            [
                "sibling GN package not compared (only checked in the final phase)"
            ],
        )

    def test_sibling_cache_rekeys_commands_across_build_cpus(self) -> None:
        self.setup_siblings()
        # Final run on x64 caches the sibling on x64.
        self.run_siblings(facts())
        # Next final run from an arm64 build dir rekeys both primary and
        # sibling commands to arm64, so they still match.
        arm = os.path.join(self.dir, "out-arm")
        os.makedirs(arm, exist_ok=True)
        self.write("out-arm/args.json", '{"target_cpu": "arm64"}\n')
        self.args.build_dir = arm
        with mock.patch.object(vpc, "BaseSwap") as swap:
            findings = self.run_siblings(facts())
        swap.assert_not_called()
        self.assertEqual(
            self.categories(findings)[-1], "cutover_info_sibling_covered"
        )

    def test_sibling_of_a_dual_built_package_gets_a_note(self) -> None:
        self.setup_siblings()
        # The primary GN package is kept: only the sibling is bridged.
        self.write(
            "src/snap/BUILD.gn",
            GN_BUILD
            + 'bazel_fuchsia_package("snapshot") {\n  bazel_target = ":pkg"\n}\n',
        )
        findings = self.run_siblings(facts())
        notes = [
            f for f in findings if f["category"] == "cutover_info_not_compared"
        ]
        self.assertEqual(
            [f["reason"] for f in notes],
            [
                "sibling GN package not compared (the primary GN package is "
                "still dual-built)"
            ],
        )

    def test_failed_sibling_is_not_retried(self) -> None:
        self.setup_siblings()
        self.run_siblings(None)  # Base path: records the failure.
        built: list[str] = []

        def fake_capture(
            side: str, checkout: T.Any, label: str, *a: T.Any, **kw: T.Any
        ) -> T.Any:
            built.append(label)
            return (
                facts(opt="-O0", merkle="p1") if side == "bazel" else facts()
            ), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual(built, ["//src/snap:pkg"])
        self.assertIn(
            "sibling GN package not compared (it did not build at the change base)",
            [f.get("reason") for f in findings],
        )

    def test_sibling_that_did_not_build_is_not_compared(self) -> None:
        self.setup_siblings()
        findings = self.run_siblings(None)
        (note,) = [
            f for f in findings if f["category"] == "cutover_info_not_compared"
        ]
        self.assertEqual(
            note["reason"],
            "sibling GN package not compared (it did not build at the change base)",
        )
        self.assertNotIn(
            "//src/snap:snapshot",
            [f["message"].split("]")[0][1:] for f in findings],
        )  # Not reported as an unpaired GN package.

    def test_sibling_after_a_phase_one_record(self) -> None:
        # Phase 1 can't know which sibling the change will bridge; the
        # final phase builds it at the base on its own.
        self.write(
            "src/snap/BUILD.gn",
            GN_BUILD + 'fuchsia_package("snapshot") {\n}\n',
        )
        self.git("add", "-A")
        self.git(
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "commit",
            "-qm",
            "sibling",
        )
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(opt="-O0", merkle="p1"))
        self.write(
            "src/snap/BUILD.gn",
            'bazel_fuchsia_package("snapshot") {\n  bazel_target = ":pkg"\n}\n',
        )
        built: list[tuple[str, T.Optional[str]]] = []

        def fake_capture(
            side: str, checkout: T.Any, label: str, *a: T.Any, **kw: T.Any
        ) -> T.Any:
            built.append(
                (
                    label,
                    cu.read_text(os.path.join(self.dir, "src/snap/BUILD.gn")),
                )
            )
            if side == "bazel":
                return facts(opt="-O0", merkle="p1"), []
            return facts(), []

        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual(
            built[-1],
            (
                "//src/snap:snapshot",
                GN_BUILD + 'fuchsia_package("snapshot") {\n}\n',
            ),
        )
        self.assertEqual(
            self.categories(findings)[-1], "cutover_info_sibling_covered"
        )
        # The record keeps the sibling: a rerun builds only the Bazel side.
        built.clear()
        with mock.patch.object(vpc, "capture", side_effect=fake_capture):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual([label for label, _ in built], ["//src/snap:pkg"])
        self.assertEqual(
            self.categories(findings)[-1], "cutover_info_sibling_covered"
        )

    def test_final_without_record(self) -> None:
        self.args.no_build = True
        self.write(
            "src/snap/BUILD.bazel",
            'fx_package(name = "pkg", package_name = "snapshot")\n',
        )
        self.write("src/snap/BUILD.gn", "")
        with mock.patch.object(vpc, "BaseSwap") as swap:
            findings = self.run_with(None, facts())
        swap.assert_not_called()
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )
        self.assertEqual(findings[0]["reason"], "no phase-1 record")
        self.assertIn("unverified", findings[-1]["message"])

    def test_phase_env_override(self) -> None:
        self.args.no_build = True
        self.write(
            "src/snap/BUILD.bazel",
            'fx_package(name = "pkg", package_name = "snapshot")\n',
        )
        with mock.patch.dict(os.environ, {"PLANTER_CUTOVER_PHASE": "final"}):
            findings = self.run_with(None, facts())
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )

    def test_build_failure_is_not_compared(self) -> None:
        # Live-run bug: a failed build was summarized as "package contents 0".
        self.args.phase = "parallel"
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        tail = "ERROR: no such package '@gn_targets//src/lib/icu/tzdata'"
        with mock.patch.object(vpc.Checkout, "build", return_value=tail):
            findings = vpc.run_detected(self.args, [])
        self.assertEqual(
            self.categories(findings),
            [
                "cutover_info_not_compared",
                "cutover_info_not_compared",
                "cutover_summary",
            ],
        )
        self.assertIn(tail, findings[0]["message"])
        summary = findings[-1]["message"]
        self.assertIn(
            "- Package contents: not compared (build failed).", summary
        )
        self.assertIn("- Not covered: everything (build failed).", summary)
        self.assertIn("- Normalizations: n/a.", summary)
        self.assertNotIn("compared on", summary)
        self.assertNotIn(" 0,", summary)

    def _stage_check_workdir(self) -> str:
        """Populates `self.dir` with the cutover CLI and an `env -i` python wrapper."""
        verif_dir = os.path.join(self.dir, "build/beads/verifications")
        scripts_dir = os.path.join(self.dir, "build/beads/scripts")
        os.makedirs(verif_dir, exist_ok=True)
        os.makedirs(scripts_dir, exist_ok=True)
        for init_dir in (
            os.path.join(self.dir, "build"),
            os.path.join(self.dir, "build/beads"),
            verif_dir,
            scripts_dir,
        ):
            with open(os.path.join(init_dir, "__init__.py"), "w"):
                pass
        assert vpc.__file__ is not None
        assert cu.__file__ is not None
        shutil.copyfile(
            os.path.abspath(vpc.__file__),
            os.path.join(verif_dir, "verify_package_cutover.py"),
        )
        for name in ("cutover_normalizations.json", "cutover_categories.json"):
            shutil.copyfile(
                os.path.join(_DIR, name), os.path.join(verif_dir, name)
            )
        shutil.copyfile(
            os.path.abspath(cu.__file__),
            os.path.join(scripts_dir, "cutover_utils.py"),
        )
        wrapper = os.path.join(self.dir, "scripts/fuchsia-vendored-python")
        os.makedirs(os.path.dirname(wrapper), exist_ok=True)
        with open(wrapper, "w") as f:
            f.write(
                "#!/usr/bin/env bash\n"
                'exec /usr/bin/env -i PATH="$PATH" HOME="${HOME:-/tmp}" '
                f'{shlex.quote(sys.executable)} "$@"\n'
            )
        os.chmod(wrapper, 0o755)
        fx = os.path.join(self.dir, "scripts/fx")
        with open(fx, "w") as f:
            f.write("#!/usr/bin/env bash\nexit 1\n")
        os.chmod(fx, 0o755)
        return os.path.abspath(
            os.path.join(
                _DIR, "../planter/machinery/checks/cutover_consistency.sh"
            )
        )

    @mock.patch.object(vpc, "capture", autospec=True, spec_set=True)
    def test_main_record_dir_flag_sets_and_restores_env(
        self, mock_capture: mock.MagicMock
    ) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        data = facts(blobs={"data/x": {"merkle": "d", "size": 1}}, commands={})
        mock_capture.return_value = (data, [])
        with tempfile.TemporaryDirectory() as records:
            out = io.StringIO()
            with mock.patch.dict(
                os.environ, {cu.RECORD_DIR_ENV: "/prior/records"}
            ), mock.patch.object(
                sys,
                "argv",
                [
                    "vpc",
                    "--workdir",
                    self.dir,
                    "--build-dir",
                    self.dir,
                    "--phase",
                    "parallel",
                    "--record-dir",
                    records,
                    "--json",
                ],
            ), mock.patch.object(
                sys, "stdout", out
            ):
                self.assertEqual(vpc.main(), 0)
                self.assertEqual(
                    os.environ.get(cu.RECORD_DIR_ENV), "/prior/records"
                )
            self.assertTrue(
                os.path.exists(os.path.join(records, "snapshot--pkg.json"))
            )
            self.assertFalse(
                os.path.exists(
                    cu.record_path(self.dir, "snapshot", "pkg", local=True)
                )
            )

    def test_cutover_consistency_script_forwards_record_dir_across_hermetic_env(
        self,
    ) -> None:
        check_script = self._stage_check_workdir()
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        data = facts(blobs={"data/x": {"merkle": "d", "size": 1}}, commands={})
        with tempfile.TemporaryDirectory() as caller_cwd:
            records = os.path.join(caller_cwd, "rel-records")
            with mock.patch.dict(os.environ, {cu.RECORD_DIR_ENV: records}):
                self.run_with(data, facts(merkle="p1", blobs={}, commands={}))
                rec = self.record()
                rec["workdir"] = "/some/other/worktree"
                self.rewrite_record(rec)
            self.write("src/snap/BUILD.gn", "")
            env = dict(
                os.environ,
                PLANTER_WORKDIR=self.dir,
                PLANTER_CUTOVER_PHASE="final",
                PLANTER_SKIP_BUILD="1",
                PLANTER_CUTOVER_RECORD_DIR="rel-records",
            )
            proc = subprocess.run(
                ("bash", check_script),
                cwd=caller_cwd,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            findings = json.loads(proc.stdout)
            cats = self.categories(findings)
            self.assertNotIn("cutover_info_phase1_missing", cats)
            self.assertIn("cutover_diff_missing_blob", cats)
            self.assertIn(
                "the differences shown are from phase 1",
                findings[-1]["message"],
            )

    def test_cutover_consistency_script_omits_record_dir_for_legacy_cli(
        self,
    ) -> None:
        check_script = self._stage_check_workdir()
        self.write(
            "build/beads/verifications/verify_package_cutover.py",
            "import argparse\n"
            "p = argparse.ArgumentParser()\n"
            "p.add_argument('--workdir')\n"
            "p.add_argument('--json', action='store_true')\n"
            "p.add_argument('--base')\n"
            "p.add_argument('--phase')\n"
            "p.add_argument('--no-build', action='store_true')\n"
            "p.parse_args()\n"
            "print('[]')\n",
        )
        with tempfile.TemporaryDirectory() as records:
            env = dict(
                os.environ,
                PLANTER_WORKDIR=self.dir,
                PLANTER_CUTOVER_PHASE="final",
                PLANTER_SKIP_BUILD="1",
                PLANTER_CUTOVER_RECORD_DIR=records,
            )
            proc = subprocess.run(
                ("bash", check_script),
                cwd=self.dir,
                env=env,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
                check=False,
            )
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertEqual(json.loads(proc.stdout), [])


if __name__ == "__main__":
    unittest.main()
