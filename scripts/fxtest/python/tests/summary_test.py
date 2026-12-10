# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import tempfile
import time
import unittest
from collections.abc import Sequence

import summary
from parameterized import parameterized


class TestSummary(unittest.TestCase):
    def test_run_summary_passed(self) -> None:
        run_summary = summary.RunSummary()
        run_summary.build = summary.BuildResult(status="PASSED")
        run_summary.add_test(
            summary.TestResult(
                name="host_x64/test1",
                type="host",
                outcome="PASSED",
                log_path="/tmp/logs/test1.stdout.log",
                stdout_log_path="/tmp/logs/test1.stdout.log",
                stderr_log_path="/tmp/logs/test1.stderr.log",
                duration_seconds=1.5,
            )
        )
        run_summary.finalize()

        self.assertEqual(run_summary.outcome, "PASSED")
        self.assertEqual(run_summary.total_passed, 1)
        self.assertEqual(run_summary.total_failed, 0)
        self.assertEqual(run_summary.total_skipped, 0)

        data = run_summary.to_dict()
        self.assertEqual(data["outcome"], "PASSED")
        self.assertEqual(len(data["tests"]), 1)
        self.assertEqual(data["tests"][0]["name"], "host_x64/test1")
        self.assertEqual(data["tests"][0]["outcome"], "PASSED")
        self.assertEqual(
            data["tests"][0]["log_path"], "/tmp/logs/test1.stdout.log"
        )
        self.assertEqual(
            data["tests"][0]["stdout_log_path"], "/tmp/logs/test1.stdout.log"
        )
        self.assertEqual(
            data["tests"][0]["stderr_log_path"], "/tmp/logs/test1.stderr.log"
        )

    def test_run_summary_failed_test(self) -> None:
        run_summary = summary.RunSummary()
        run_summary.build = summary.BuildResult(status="PASSED")
        run_summary.add_test(
            summary.TestResult(
                name="host_x64/test1",
                type="host",
                outcome="PASSED",
                log_path="/tmp/logs/test1.log",
            )
        )
        run_summary.add_test(
            summary.TestResult(
                name="fuchsia-pkg://fuchsia.com/test2#meta/test2.cm",
                type="device",
                outcome="FAILED",
                log_path="/tmp/logs/test2.log",
                message="Assertion failed",
            )
        )
        run_summary.finalize()

        self.assertEqual(run_summary.outcome, "FAILED")
        self.assertEqual(run_summary.total_passed, 1)
        self.assertEqual(run_summary.total_failed, 1)
        self.assertEqual(run_summary.total_skipped, 0)

    def test_run_summary_build_failed(self) -> None:
        run_summary = summary.RunSummary()
        run_summary.build = summary.BuildResult(
            status="FAILED",
            log_path="/tmp/logs/build.log",
            error="Compiler error in file.cc",
        )
        run_summary.finalize()

        self.assertEqual(run_summary.outcome, "BUILD_FAILED")
        self.assertEqual(run_summary.total_passed, 0)
        self.assertEqual(run_summary.total_failed, 0)

        data = run_summary.to_dict()
        self.assertEqual(data["outcome"], "BUILD_FAILED")
        self.assertIsNotNone(data.get("build"))
        self.assertEqual(data["build"]["status"], "FAILED")
        self.assertEqual(data["build"]["log_path"], "/tmp/logs/build.log")

    def test_write_to_file(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            target_path = os.path.join(td, "sub", "summary.json")
            run_summary = summary.RunSummary()
            run_summary.add_test(
                summary.TestResult(
                    name="host_x64/test1",
                    type="host",
                    outcome="PASSED",
                )
            )
            run_summary.finalize()
            run_summary.write_to_file(target_path)

            self.assertTrue(os.path.exists(target_path))
            with open(target_path, "r", encoding="utf-8") as f:
                loaded = json.load(f)
            self.assertEqual(loaded["outcome"], "PASSED")
            self.assertEqual(
                loaded["summary_path"], os.path.abspath(target_path)
            )

    def test_run_summary_with_structured_suggestions(self) -> None:
        run_summary = summary.RunSummary()
        run_summary.suggestions = [
            summary.Suggestion(
                name="summary_test",
                similarity=0.8889,
                build_includes="host_x64/obj/scripts/fxtest/python/summary_test.sh",
            ),
            summary.Suggestion(
                name="system-updater-tests",
                similarity=0.7698,
                add_test_command="fx add-test //src/sys/pkg/bin/system-updater:system-updater-tests",
            ),
        ]
        run_summary.finalize(error="No tests found matching criteria")

        self.assertEqual(run_summary.outcome, "ERROR")
        data = run_summary.to_dict()
        self.assertEqual(data["outcome"], "ERROR")
        self.assertEqual(data["error"], "No tests found matching criteria")
        self.assertIn("suggestions", data)
        self.assertEqual(len(data["suggestions"]), 2)
        self.assertEqual(data["suggestions"][0]["name"], "summary_test")
        self.assertEqual(data["suggestions"][0]["similarity"], 0.8889)
        self.assertEqual(
            data["suggestions"][0]["build_includes"],
            "host_x64/obj/scripts/fxtest/python/summary_test.sh",
        )
        self.assertEqual(
            data["suggestions"][1]["add_test_command"],
            "fx add-test //src/sys/pkg/bin/system-updater:system-updater-tests",
        )

    def test_run_summary_hints(self) -> None:
        run_summary = summary.RunSummary()
        run_summary.hints = [
            "To debug with fx debug cli: fx test --agent-debugging-mode host_x64/test1"
        ]
        run_summary.finalize()

        data = run_summary.to_dict()
        self.assertIn("hints", data)
        self.assertEqual(len(data["hints"]), 1)
        self.assertEqual(
            data["hints"][0],
            "To debug with fx debug cli: fx test --agent-debugging-mode host_x64/test1",
        )

        md = run_summary.to_markdown()
        self.assertIn("## Hints", md)
        self.assertIn(
            "- To debug with fx debug cli: fx test --agent-debugging-mode host_x64/test1",
            md,
        )

    @parameterized.expand(
        [
            (
                "skipped_build_no_build_flag",
                "SKIPPED",
                ("PASSED",),
                None,
                "# Test Run: PASSED",
                "PASSED",
            ),
            (
                "failed_build_unfinalized",
                "FAILED",
                (),
                None,
                "# Test Run: BUILD_FAILED",
                "BUILD_FAILED",
            ),
            (
                "passed_build_with_error",
                "PASSED",
                ("PASSED",),
                "Execution interrupted",
                "# Test Run: ERROR",
                "ERROR",
            ),
            (
                "passed_build_with_failed_suite_and_error",
                "PASSED",
                ("PASSED", "FAILED"),
                "Failed to run all tests",
                "# Test Run: FAILED",
                "FAILED",
            ),
        ]
    )
    def test_to_markdown_is_pure(
        self,
        _name: str,
        build_status: str,
        test_outcomes: Sequence[str],
        error: str | None,
        expected_header: str,
        expected_final_outcome: str,
    ) -> None:
        """Verify to_markdown() never mutates outcome before or after finalize()."""
        run_summary = summary.RunSummary(error=error)
        run_summary.build = summary.BuildResult(status=build_status)
        for idx, outcome in enumerate(test_outcomes):
            run_summary.add_test(
                summary.TestResult(
                    name=f"host_x64/test_{idx}", type="host", outcome=outcome
                )
            )

        self.assertEqual(run_summary.outcome, "PASSED")
        md_before = run_summary.to_markdown()
        self.assertEqual(run_summary.outcome, "PASSED")
        self.assertIn(expected_header, md_before)
        if expected_header != "# Test Run: BUILD_FAILED":
            self.assertNotIn("BUILD_FAILED", md_before)

        run_summary.finalize()
        self.assertEqual(run_summary.outcome, expected_final_outcome)
        md_after = run_summary.to_markdown()
        self.assertEqual(run_summary.outcome, expected_final_outcome)
        self.assertIn(expected_header, md_after)

    @parameterized.expand(
        [
            ("passed_clean", "PASSED", ("PASSED",), None, "PASSED"),
            (
                "zero_tests_error",
                "SKIPPED",
                (),
                "No tests found matching criteria",
                "ERROR",
            ),
            (
                "skipped_test_with_filter_error",
                "SKIPPED",
                ("SKIPPED",),
                "TestFilterUnsupported",
                "ERROR",
            ),
            (
                "passed_test_then_sigint_error",
                "PASSED",
                ("PASSED",),
                "Execution interrupted",
                "ERROR",
            ),
            (
                "failed_test_with_runner_error_stays_failed",
                "PASSED",
                ("PASSED", "FAILED"),
                "Failed to run all tests",
                "FAILED",
            ),
            (
                "aborted_test_with_runner_error_is_failed",
                "PASSED",
                ("PASSED", "ABORTED"),
                "Failed to run all tests",
                "FAILED",
            ),
            (
                "build_failed_overrides_all",
                "FAILED",
                ("FAILED",),
                "Build failed",
                "BUILD_FAILED",
            ),
        ]
    )
    def test_finalize_outcome_precedence(
        self,
        _name: str,
        build_status: str,
        test_outcomes: Sequence[str],
        error: str | None,
        expected_outcome: str,
    ) -> None:
        run_summary = summary.RunSummary()
        run_summary.build = summary.BuildResult(status=build_status)
        for idx, outcome in enumerate(test_outcomes):
            run_summary.add_test(
                summary.TestResult(
                    name=f"host_x64/suite_{idx}", type="host", outcome=outcome
                )
            )
        run_summary.finalize(error=error)
        self.assertEqual(run_summary.outcome, expected_outcome)

    @parameterized.expand(
        [
            (
                "build_includes_and_add_test",
                """summary_test (88.89% similar)
Build includes: host_x64/obj/scripts/fxtest/python/summary_test.sh
system-update-committer-tests (77.66% similar)
fx add-test //src/sys/pkg/bin/system-update-committer:system-update-committer-tests
(6 more matches not shown)""",
                (
                    summary.Suggestion(
                        name="summary_test",
                        similarity=0.8889,
                        build_includes="host_x64/obj/scripts/fxtest/python/summary_test.sh",
                    ),
                    summary.Suggestion(
                        name="system-update-committer-tests",
                        similarity=0.7766,
                        add_test_command="fx add-test //src/sys/pkg/bin/system-update-committer:system-update-committer-tests",
                    ),
                ),
            ),
            (
                "add_host_test",
                """my_host_test (85.00% similar)
fx add-host-test //scripts/fxtest:tests
(2 more matches not shown)""",
                (
                    summary.Suggestion(
                        name="my_host_test",
                        similarity=0.85,
                        add_test_command="fx add-host-test //scripts/fxtest:tests",
                    ),
                ),
            ),
            (
                "ansi_colored_search_tests_output",
                "\x1b[1msummary_test\x1b[0m (\x1b[32m88.89%\x1b[0m similar)\n"
                "  \x1b[2mBuild includes: host_x64/summary_test.sh\x1b[0m\n"
                "\x1b[2m(3 more matches not shown)\x1b[0m\n",
                (
                    summary.Suggestion(
                        name="summary_test",
                        similarity=0.8889,
                        build_includes="host_x64/summary_test.sh",
                    ),
                ),
            ),
            (
                "malformed_percentages_do_not_crash",
                "dots_pct (...% similar)\nmulti_dot (1.2.3% similar)\n",
                (
                    summary.Suggestion(name="dots_pct (...% similar)"),
                    summary.Suggestion(name="multi_dot (1.2.3% similar)"),
                ),
            ),
            (
                "nested_parens_and_bare_similarity_line",
                "(88.89% similar)\nnested(parens) (85.5% similar)\n",
                (
                    summary.Suggestion(name="(88.89% similar)"),
                    summary.Suggestion(name="nested(parens)", similarity=0.855),
                ),
            ),
            (
                "overflow_percentage_becomes_none",
                f"overflow_pct ({'9' * 400}% similar)\nfx add-test //src:overflow\n",
                (
                    summary.Suggestion(
                        name="overflow_pct",
                        similarity=None,
                        add_test_command="fx add-test //src:overflow",
                    ),
                ),
            ),
        ]
    )
    def test_parse_suggestions_from_output(
        self,
        _name: str,
        raw_output: str,
        expected: Sequence[summary.Suggestion],
    ) -> None:
        self.assertSequenceEqual(
            summary.parse_suggestions_from_output(raw_output), expected
        )

    def test_get_logs_dir_and_non_finite_duration(self) -> None:
        self.assertIsNone(summary.get_logs_dir())
        self.assertEqual(
            summary.get_logs_dir(artifact_output_directory="/tmp/fx_art"),
            "/tmp/fx_art/logs",
        )
        self.assertEqual(
            summary.get_logs_dir(
                summary_json="/tmp/custom/summary.json",
                artifact_output_directory="/tmp/fx_art",
            ),
            "/tmp/custom/logs",
        )

        self.assertEqual(
            summary.Suggestion("b", similarity=True).to_dict(), {"name": "b"}
        )
        self.assertEqual(
            summary.Suggestion("b", similarity=False).to_dict(), {"name": "b"}
        )
        nan_test = summary.TestResult(
            name="host_x64/nan_suite",
            type="host",
            outcome="PASSED",
            duration_seconds=float("nan"),
        )
        huge_int_test = summary.TestResult(
            name="host_x64/huge_int_suite",
            type="host",
            outcome="PASSED",
            duration_seconds=10**400,
        )
        bool_test = summary.TestResult(
            name="host_x64/bool_suite",
            type="host",
            outcome="PASSED",
            duration_seconds=True,
        )
        self.assertNotIn("duration_seconds", nan_test.to_dict())
        self.assertNotIn("duration_seconds", huge_int_test.to_dict())
        self.assertNotIn("duration_seconds", bool_test.to_dict())
        run_summary = summary.RunSummary()
        run_summary.add_test(nan_test)
        run_summary.add_test(huge_int_test)
        run_summary.add_test(bool_test)
        run_summary.suggestions = [
            summary.Suggestion(name="huge_sim", similarity=1e308),
            summary.Suggestion(name="huge_int_sim", similarity=10**400),
            summary.Suggestion(name="inf_sim", similarity=float("inf")),
            summary.Suggestion(name="nan_sim", similarity=float("nan")),
            summary.Suggestion(name="bool_sim", similarity=True),
        ]
        md = run_summary.to_markdown()
        self.assertEqual(md.count("(0.00s)"), 3)
        self.assertNotIn("(1.00s)", md)
        self.assertIn("- **huge_sim**", md)
        self.assertIn("- **huge_int_sim**", md)
        self.assertIn("- **inf_sim**", md)
        self.assertIn("- **nan_sim**", md)
        self.assertIn("- **bool_sim**", md)
        self.assertNotIn("match)", md)

        serialized = run_summary.to_dict()
        self.assertEqual(serialized["suggestions"][0]["similarity"], 1e308)
        for idx in (1, 2, 3, 4):
            self.assertNotIn("similarity", serialized["suggestions"][idx])
        self.assertIsInstance(json.dumps(serialized, allow_nan=False), str)

        start = time.perf_counter()
        redos_parsed = summary.parse_suggestions_from_output(
            "a" + " " * 40_000 + "X\na" + " " * 40_000 + "(not_pct)\n"
        )
        elapsed = time.perf_counter() - start
        self.assertLess(elapsed, 5.0)
        self.assertEqual(len(redos_parsed), 2)


if __name__ == "__main__":
    unittest.main()
