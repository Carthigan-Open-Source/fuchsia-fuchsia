# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import io
import json
import os
import subprocess
import sys
import tempfile
import typing as T
import unittest
from unittest import mock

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
                )
                self.assertIn(d.kind, cu.DIFF_KINDS)
                self.assertTrue(cu.normalization_matches(e, d))

    def test_generated_manifest_path_normalization(self) -> None:
        g = 'C {\n    sources: [\n        "obj/a/x_component_generated_manifest.cml",\n    ],\n}'
        b = 'C {\n    sources: [\n        "bazel-out/k8/bin/a/x.component.generated_manifest.cml",\n    ],\n}'
        diffs = cu.compare_facts(
            facts(cm={"meta/x.cm": g}), facts(cm={"meta/x.cm": b})
        )
        kept, applied = cu.apply_normalizations(diffs, self.entries)
        self.assertEqual(
            (kept, applied), ([], {"pkg_cm_generated_manifest_path": 2})
        )

    def test_rustc_search_paths_are_not_hidden_by_link_spelling(self) -> None:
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
        self.assertEqual(norm("-l zircon", "bin/x rustc"), {})
        self.assertEqual(
            norm("-lfdio", "bin/x cpp_link"), {"cmd_link_library_spelling": 1}
        )
        self.assertEqual(
            norm("-lfdio", "bin/x cpp_link arm64"),
            {"cmd_link_library_spelling": 1},
        )
        self.assertEqual(norm("-lfdio", "bin/x rustc arm64"), {})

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


GN_BUILD = 'fuchsia_package("pkg") {\n  package_name = "snapshot"\n}\n'
BAZEL_PKG = 'fx_package(name = "pkg", package_name = "snapshot")\n'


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
        self.assertTrue(os.path.exists(cu.record_path(self.dir, "snapshot")))

        # Final: GN package deleted, Bazel package unchanged.
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts(opt="-O0", merkle="p1"))
        self.assertEqual(
            self.categories(findings),
            ["cutover_diff_cmd_flags", "cutover_summary"],
        )
        self.assertIn("(Recorded in phase 1.)", findings[0]["message"])
        self.assertIn("Guard: passed", findings[-1]["message"])
        # The summary repeats phase 1's coverage gaps, not "nothing".
        self.assertIn(
            "Not covered: arm64 build commands for bin/snapshot",
            findings[-1]["message"],
        )

        # Final with a changed Bazel package: the guard fires and says what changed.
        bazel = facts(merkle="p2", blobs={})
        findings = self.run_with(None, bazel)
        self.assertEqual(
            self.categories(findings),
            ["cutover_diff_cmd_flags", "cutover_diff_guard", "cutover_summary"],
        )
        self.assertIn(
            "cutover_diff_missing_blob bin/snapshot", findings[1]["message"]
        )
        self.assertIn("Guard: FAILED", findings[-1]["message"])
        self.assertTrue(
            findings[1]["message"].startswith("[snapshot:meta.far] ")
        )

    def test_rebase_turns_guard_into_info(self) -> None:
        bazel_build = 'fx_package(name = "pkg", package_name = "snapshot")\n'
        self.write("src/snap/BUILD.bazel", bazel_build)
        self.run_with(facts(), facts(merkle="p1"))
        # Rebase onto a new base, then finish the cutover.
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
        findings = self.run_with(None, facts(merkle="p2", blobs={}))
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_guard_rebased", "cutover_summary"],
        )
        self.assertIn(
            "cutover_diff_missing_blob bin/snapshot", findings[0]["message"]
        )
        self.assertIn("Guard: skipped (rebased", findings[-1]["message"])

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
                "cutover_summary",
            ],
        )
        self.assertIn("internal error", findings[-1]["message"])

    def test_record_from_another_checkout_is_ignored(self) -> None:
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        path = cu.record_path(self.dir, "snapshot")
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
        path = cu.record_path(self.dir, "snapshot")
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
        self.assertTrue(os.path.exists(cu.record_path(self.dir, "snapshot")))
        self.run_with(None, None)
        self.assertFalse(os.path.exists(cu.record_path(self.dir, "snapshot")))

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
        self.assertFalse(os.path.exists(cu.record_path(self.dir, "snapshot")))

    def test_exception_in_parallel_drops_stale_record(self) -> None:
        self.args.phase = "parallel"
        self.write("src/snap/BUILD.bazel", BAZEL_PKG)
        self.run_with(facts(), facts(merkle="p1"))
        with mock.patch.object(vpc, "capture", side_effect=ValueError("boom")):
            vpc.run_detected(self.args, [])
        self.assertFalse(os.path.exists(cu.record_path(self.dir, "snapshot")))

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
        self.assertTrue(os.path.exists(cu.record_path(self.dir, "snapshot")))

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

    def test_final_without_record(self) -> None:
        self.write(
            "src/snap/BUILD.bazel",
            'fx_package(name = "pkg", package_name = "snapshot")\n',
        )
        self.write("src/snap/BUILD.gn", "")
        findings = self.run_with(None, facts())
        self.assertEqual(
            self.categories(findings),
            ["cutover_info_phase1_missing", "cutover_summary"],
        )
        self.assertIn("unverified", findings[-1]["message"])

    def test_phase_env_override(self) -> None:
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
            "Differences: package contents not compared (build failed), "
            "build commands not compared (build failed).",
            summary,
        )
        self.assertNotIn(" 0,", summary)


if __name__ == "__main__":
    unittest.main()
