#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import re
import shlex
import shutil
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from pathlib import Path
from unittest import mock

_SCRIPT_DIR = Path(__file__).parent

from build.bazel.scripts import (
    bazel_action_utils,
    bazel_tests_utils,
    build_utils,
)
from build.bazel.scripts.bazel_test_packages import export_path_for_manifest
from build.bazel.scripts.build_utils import BazelPaths, MockCommandRunner
from build.rbe import rbe_settings


def _make_jsonproto_rule(
    name: str,
    rule_class: str,
    constraints: Sequence[str] | None = None,
) -> Mapping[str, object]:
    attrs: tuple[Mapping[str, object], ...] = (
        (
            {
                "name": "target_compatible_with",
                "type": "LABEL_LIST",
                "stringListValue": constraints,
            },
        )
        if constraints is not None
        else ()
    )
    return {
        "target": {
            "type": "RULE",
            "rule": {
                "name": name,
                "ruleClass": rule_class,
                "attribute": attrs,
            },
        }
    }


def _push_mock_results_for_generate_tests_json(
    mock_runner: MockCommandRunner,
) -> None:
    # Include an own-incompatible target in both host and device cqueries so
    # `_check_incompatible_tests` jsonproto cqueries also run.
    # 1. Host starlark cquery
    mock_runner.push_result(
        stdout=json.dumps(
            {
                "incompatible": True,
                "label": "@@//src/host:skip_test",
            }
        )
    )
    # 2. Host jsonproto cquery (_check_incompatible_tests)
    mock_runner.push_result(
        stdout=json.dumps(
            {
                "results": (
                    _make_jsonproto_rule(
                        "//src/host:skip_test",
                        "host_test",
                        ("@platforms//:incompatible",),
                    ),
                )
            }
        )
    )
    # 3. Device starlark cquery
    mock_runner.push_result(
        stdout="\n".join(
            (
                json.dumps(
                    {
                        "label": "@@//src/top:top_test",
                        "package_manifest_execroot_path": "bazel-out/top_test/package_manifest.json",
                        "os": "fuchsia",
                        "cpu": "x64",
                        "test_components": (
                            {
                                "component_name": "top_test",
                                "package_url": "fuchsia-pkg://fuchsia.com/top#meta/top_test.cm",
                            },
                        ),
                    }
                ),
                json.dumps(
                    {
                        "incompatible": True,
                        "label": "@@//src/dev:skip_test",
                    }
                ),
            )
        )
    )
    # 4. Device jsonproto cquery (_check_incompatible_tests)
    mock_runner.push_result(
        stdout=json.dumps(
            {
                "results": (
                    _make_jsonproto_rule(
                        "//src/dev:skip_test",
                        "fx_test",
                        ("@platforms//:incompatible",),
                    ),
                )
            }
        )
    )


class BazelTestsUtilsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.fuchsia_dir = Path(self._td.name) / "fuchsia"
        self.fuchsia_dir.mkdir()
        (self.fuchsia_dir / ".jiri_manifest").write_text("")

        self.build_dir = self.fuchsia_dir / "out" / "build_dir"
        self.build_dir.mkdir(parents=True)

        BazelPaths.write_topdir_config_for_test(
            self.fuchsia_dir, "gen/build/bazel"
        )
        self.bazel_paths = BazelPaths(self.fuchsia_dir, self.build_dir)

        # Create the directories that BazelPaths properties expect
        self.bazel_paths.launcher.parent.mkdir(parents=True, exist_ok=True)
        self.bazel_paths.launcher.write_text("#!/bin/bash\nexit 0")
        self.bazel_paths.execroot.mkdir(parents=True, exist_ok=True)
        (
            self.bazel_paths.ninja_build_dir
            / "target_tests.gn_targets_manifest.json"
        ).write_text("[]")
        # BazelTestDiscoveryTest covers discovery, so the tests here fake it
        # and list the discovered tests directly.
        patcher = mock.patch.object(
            bazel_tests_utils, "_discover_tests", self._fake_discover_tests
        )
        patcher.start()
        self.addCleanup(patcher.stop)
        self._set_tests(host=["//fake:test1", "//fake:test2"])
        (
            self.bazel_paths.ninja_build_dir / "bazel_target_infos.json"
        ).write_text(
            json.dumps(
                [
                    {
                        "bazel_target": "//build/bazel/target_tests:target_tests_stamp",
                        "gn_targets_manifest": "target_tests.gn_targets_manifest.json",
                    }
                ]
            )
        )

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_generate_tests_json(self) -> None:
        mock_runner = MockCommandRunner()

        # Create some fake test info that matches what cquery would return
        test_info = {
            "label": "//src/my_test:my_test",
            "launcher_execroot_path": "bin/my_test",
            "runtime_deps_json_execroot_path": "bin/my_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }

        mock_runner.push_result(stdout=json.dumps(test_info))

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 1)
        entry = tests_json[0]
        self.assertEqual(entry["test"]["name"], "//src/my_test:my_test")
        self.assertEqual(entry["test"]["label"], "//src/my_test:my_test")
        self.assertEqual(entry["test"]["source_label"], "//src/my_test:my_test")

        # Verify path conversion
        # bazel_paths.execroot is fuchsia_dir/out/build_dir/gen/bazel/output_base/execroot/_main
        # path is relative to ninja_build_dir (fuchsia_dir/out/build_dir)
        expected_path = os.path.relpath(
            self.bazel_paths.execroot / "bin/my_test",
            self.bazel_paths.ninja_build_dir,
        )
        self.assertEqual(entry["test"]["path"], expected_path)

        expected_deps_path = os.path.relpath(
            self.bazel_paths.execroot / "bin/my_test.runtime_deps.json",
            self.bazel_paths.ninja_build_dir,
        )
        self.assertEqual(entry["test"]["runtime_deps"], expected_deps_path)

    def test_generate_tests_json_multiple_entries(self) -> None:
        mock_runner = MockCommandRunner()
        test1 = {
            "name": "test1",
            "label": "//t1",
            "source_label": "//t1",
            "launcher_execroot_path": "p1",
            "runtime_deps_json_execroot_path": "d1",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
        test2 = {
            "name": "test2",
            "label": "//t2",
            "source_label": "//t2",
            "launcher_execroot_path": "p2",
            "runtime_deps_json_execroot_path": "d2",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "list_mock_unittests",
        }

        mock_runner.push_result(
            stdout=json.dumps(test1) + "\n" + json.dumps(test2)
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(tests_json[0]["test"]["name"], "//t1")
        self.assertEqual(tests_json[1]["test"]["name"], "//t2")

        execroot_path = "gen/build/bazel/output_base/execroot/_main"
        self.assertEqual(
            tests_json[0],
            {
                "environments": [
                    {
                        "dimensions": {
                            "os": "Linux",
                            "cpu": "x64",
                        }
                    }
                ],
                "expects_ssh": False,
                "test": {
                    "name": "//t1",
                    "label": "//t1",
                    "source_label": "//t1",
                    "path": f"{execroot_path}/p1",
                    "runtime_deps": f"{execroot_path}/d1",
                    "os": "linux",
                    "cpu": "x64",
                },
            },
        )
        self.assertEqual(
            tests_json[1],
            {
                "environments": [
                    {
                        "dimensions": {
                            "os": "Linux",
                            "cpu": "x64",
                        }
                    }
                ],
                "expects_ssh": False,
                "test": {
                    "name": "//t2",
                    "label": "//t2",
                    "source_label": "//t2",
                    "path": f"{execroot_path}/p2",
                    "runtime_deps": f"{execroot_path}/d2",
                    "os": "linux",
                    "cpu": "x64",
                    "list_cases_argument": "list_mock_unittests",
                },
            },
        )

    def test_generate_tests_json_timeout_secs(self) -> None:
        mock_runner = MockCommandRunner()
        unset_timeout = {
            "label": "//src/host:unset_timeout_test",
            "launcher_execroot_path": "bin/unset_timeout_test",
            "runtime_deps_json_execroot_path": "bin/unset_timeout_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
        zero_timeout = {
            "label": "//src/host:zero_timeout_test",
            "launcher_execroot_path": "bin/zero_timeout_test",
            "runtime_deps_json_execroot_path": "bin/zero_timeout_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
            "timeout_secs": 0,
        }
        explicit_timeout = {
            "label": "//src/host:explicit_timeout_test",
            "launcher_execroot_path": "bin/explicit_timeout_test",
            "runtime_deps_json_execroot_path": "bin/explicit_timeout_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
            "timeout_secs": 900,
        }

        mock_runner.push_result(
            stdout="\n".join(
                (
                    json.dumps(unset_timeout),
                    json.dumps(zero_timeout),
                    json.dumps(explicit_timeout),
                )
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 3)
        self.assertNotIn("timeout_secs", tests_json[0]["test"])
        self.assertNotIn("timeout_secs", tests_json[1]["test"])
        self.assertEqual(tests_json[2]["test"]["timeout_secs"], 900)

    def test_generate_tests_json_skipped_test_exit_code(self) -> None:
        mock_runner = MockCommandRunner()
        unset_skip_code = {
            "label": "//src/host:unset_skip_code_test",
            "launcher_execroot_path": "bin/unset_skip_code_test",
            "runtime_deps_json_execroot_path": "bin/unset_skip_code_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
        zero_skip_code = {
            "label": "//src/host:zero_skip_code_test",
            "launcher_execroot_path": "bin/zero_skip_code_test",
            "runtime_deps_json_execroot_path": "bin/zero_skip_code_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
            "skipped_test_exit_code": 0,
        }
        explicit_skip_code = {
            "label": "//src/host:explicit_skip_code_test",
            "launcher_execroot_path": "bin/explicit_skip_code_test",
            "runtime_deps_json_execroot_path": "bin/explicit_skip_code_test.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
            "skipped_test_exit_code": 77,
        }

        mock_runner.push_result(
            stdout="\n".join(
                (
                    json.dumps(unset_skip_code),
                    json.dumps(zero_skip_code),
                    json.dumps(explicit_skip_code),
                )
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 3)
        self.assertNotIn("skipped_test_exit_code", tests_json[0]["test"])
        self.assertNotIn("skipped_test_exit_code", tests_json[1]["test"])
        self.assertEqual(tests_json[2]["test"]["skipped_test_exit_code"], 77)

    def _generate_e2e_host_tests_json(self) -> list[bazel_tests_utils.TestSpec]:
        mock_runner = MockCommandRunner()
        common = {
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
        no_environments: list[dict[str, object]] = []
        host_only = common | {
            "label": "//src/host:host_only_test",
            "launcher_execroot_path": "bin/host_only_test",
            "runtime_deps_json_execroot_path": "bin/host_only_test.runtime_deps.json",
            "environments": no_environments,
            "expects_ssh": False,
            "product_bundle": "",
        }
        e2e = common | {
            "label": "//src/e2e:e2e_test",
            "launcher_execroot_path": "bin/e2e_test",
            "runtime_deps_json_execroot_path": "bin/e2e_test.runtime_deps.json",
            "environments": [
                {"dimensions": {"device_type": "AEMU"}},
                {"dimensions": {"device_type": "Vim3"}},
            ],
            "expects_ssh": True,
            "product_bundle": "",
        }
        e2e_with_product_bundle = common | {
            "label": "//src/e2e:e2e_pb_test",
            "launcher_execroot_path": "bin/e2e_pb_test",
            "runtime_deps_json_execroot_path": "bin/e2e_pb_test.runtime_deps.json",
            "environments": [{"dimensions": {"device_type": "AEMU"}}],
            "expects_ssh": True,
            "product_bundle": "core.x64",
        }
        tests = (host_only, e2e, e2e_with_product_bundle)
        # Ungrouped, since E2E host tests are only ungrouped if they're found
        # outside every `tests_barrier`.
        self._set_tests(
            host=[
                "//src/host:host_only_test",
                "//src/e2e:e2e_test",
                "//src/e2e:e2e_pb_test",
            ]
        )
        mock_runner.push_result(
            stdout="\n".join(json.dumps(test) for test in tests)
        )
        return bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

    def test_generate_tests_json_e2e_host_tests(self) -> None:
        tests_json = self._generate_e2e_host_tests_json()

        self.assertEqual(len(tests_json), 3)
        host_only, e2e, e2e_with_product_bundle = tests_json

        # Host-only tests keep running on Linux hosts, without SSH.
        self.assertEqual(
            host_only["environments"],
            [{"dimensions": {"os": "Linux", "cpu": "x64"}}],
        )
        self.assertFalse(host_only["expects_ssh"])
        self.assertNotIn("product_bundle", host_only)

        # E2E tests only run in their device environments, with SSH.
        self.assertEqual(
            e2e["environments"],
            [
                {"dimensions": {"device_type": "AEMU"}},
                {"dimensions": {"device_type": "Vim3"}},
            ],
        )
        self.assertTrue(e2e["expects_ssh"])
        self.assertNotIn("product_bundle", e2e)

        self.assertEqual(
            e2e_with_product_bundle["environments"],
            [{"dimensions": {"device_type": "AEMU"}}],
        )
        self.assertTrue(e2e_with_product_bundle["expects_ssh"])
        self.assertEqual(e2e_with_product_bundle["product_bundle"], "core.x64")

    def test_generate_tests_json_custom_host_environments(self) -> None:
        mock_runner = MockCommandRunner()
        custom_host_env = {
            "dimensions": {"os": "Linux", "cpu": "x64"},
            "tags": ["custom-host"],
        }
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "//src/host:custom_env_test",
                    "launcher_execroot_path": "bin/custom_env_test",
                    "runtime_deps_json_execroot_path": "bin/custom_env_test.runtime_deps.json",
                    "os": "linux",
                    "cpu": "x64",
                    "list_cases_argument": "",
                    "environments": [custom_host_env],
                    "expects_ssh": False,
                    "product_bundle": "",
                }
            )
        )

        (test,) = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        # A host-only test's custom environments replace the default host
        # environment, without SSH.
        self.assertEqual(test["environments"], [custom_host_env])
        self.assertFalse(test["expects_ssh"])
        self.assertNotIn("product_bundle", test)

    def test_generate_tests_json_e2e_host_tests_on_arm64(self) -> None:
        (self.bazel_paths.ninja_build_dir / "args.json").write_text(
            json.dumps({"target_cpu": "arm64"})
        )

        host_only, e2e, _ = self._generate_e2e_host_tests_json()

        # Host-only tests only run on x64, but E2E tests still run against
        # their devices.
        self.assertEqual(host_only["environments"], [])
        self.assertEqual(
            e2e["environments"],
            [
                {"dimensions": {"device_type": "AEMU"}},
                {"dimensions": {"device_type": "Vim3"}},
            ],
        )

    def test_generate_tests_json_failure(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(returncode=1, stderr="Bazel error")

        with self.assertRaisesRegex(
            RuntimeError, "Failed to run bazel query: Bazel error"
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_tests_json_starlark_evaluation_error(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            returncode=0,
            stderr="ERROR: Starlark evaluation error for //foo:bar: "
            "'FuchsiaTestInfo' value has no field or method 'baz'",
        )

        with self.assertRaisesRegex(
            RuntimeError, "Starlark evaluation error for //foo:bar"
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_tests_json_missing_fuchsia_host_test_info(self) -> None:
        mock_runner = MockCommandRunner()
        missing_info = {
            "error": "missing_fuchsia_host_test_info",
            "label": "//tools/check-licenses:v2_config_test",
        }
        mock_runner.push_result(stdout=json.dumps(missing_info))

        with self.assertRaisesRegex(
            RuntimeError,
            r"Bazel host test target '//tools/check-licenses:v2_config_test' does not provide FuchsiaHostTestInfo",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_tests_json_multiple_missing_fuchsia_host_test_info(
        self,
    ) -> None:
        mock_runner = MockCommandRunner()
        missing_info1 = {
            "error": "missing_fuchsia_host_test_info",
            "label": "//tools/check-licenses:v2_config_test",
        }
        missing_info2 = {
            "error": "missing_fuchsia_host_test_info",
            "label": "//tools/whereiscl:whereiscl_test",
        }
        mock_runner.push_result(
            stdout=json.dumps(missing_info1) + "\n" + json.dumps(missing_info2)
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"The following Bazel host test targets do not provide FuchsiaHostTestInfo:\n  - //tools/check-licenses:v2_config_test\n  - //tools/whereiscl:whereiscl_test",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_tests_json_with_debug_symbols(self) -> None:
        mock_runner = MockCommandRunner()
        test_info = {
            "label": "//src/my_test:my_test",
            "launcher_execroot_path": "bin/my_test",
            "runtime_deps_json_execroot_path": "bin/my_test.runtime_deps.json",
            "unstripped_binary_execroot_path": "bin/my_test_unstripped",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
        mock_runner.push_result(stdout=json.dumps(test_info))

        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        manifest_file = (
            self.bazel_paths.ninja_build_dir
            / "bazel_host_tests.debug_symbols.json"
        )
        self.assertTrue(manifest_file.exists())
        execroot_path = "gen/build/bazel/output_base/execroot/_main"
        self.assertEqual(
            json.loads(manifest_file.read_text()),
            [
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bin/my_test_unstripped",
                    "label": "//src/my_test:my_test",
                    "os": "linux",
                }
            ],
        )

    def _set_tests(
        self,
        host: Sequence[str] = (),
        device: Sequence[str] = (),
        built_only_device: Sequence[str] = (),
    ) -> None:
        """Set the tests that `bazel_test_suite()`s find.

        Args:
            host: Labels of `host_test()`s.
            device: Labels of `fx_test()`s.
            built_only_device: Labels of `fx_test()`s behind a
                `tests_barrier`, which are built but aren't in tests.json.
        """
        self._host_tests = set(host)
        ungrouped = [*host, *device]
        groups = [
            (name, tests)
            for name, tests in (
                ("//fake:bazel_tests", ungrouped),
                ("//fake:barriered_bazel_tests", list(built_only_device)),
            )
            if tests
        ]
        ungrouped_groups: list[tuple[str, list[str]]] = (
            groups[:1] if ungrouped else []
        )
        for filename, file_groups in (
            ("ungrouped_bazel_tests.json", ungrouped_groups),
            ("bazel_tests_to_build.json", groups),
        ):
            (self.bazel_paths.ninja_build_dir / filename).write_text(
                json.dumps(
                    [
                        {"gn_label": name, "tests": tests}
                        for name, tests in file_groups
                    ]
                )
            )

    def _fake_discover_tests(
        self,
        bazel_launcher: build_utils.BazelLauncher,
        suites: Sequence[bazel_tests_utils._GNBazelTestSuite],
    ) -> bazel_tests_utils._DiscoveredTests:
        """Like `_discover_tests()`, but each suite only lists tests."""
        return bazel_tests_utils._DiscoveredTests(
            tests_by_suite={suite: suite.tests for suite in suites},
            kind_by_label={
                test: "host_test" if test in self._host_tests else "fx_test"
                for suite in suites
                for test in suite.tests
            },
            needs_assembly_tests=set(),
            build_files=(),
        )

    def _setUpDeviceTests(self, tests: Sequence[str]) -> None:
        """Make only the device cquery run, over the given test labels."""
        self._set_tests(device=tests)

    def _suite_file(self, gn_label: str, tests: Sequence[str]) -> Path:
        """Write a product bundle group's `bazel_test_suite()` metadata.

        This is what GN writes for the suites it finds by walking the group's
        `target_tests` or `host_tests`.
        """
        path = self.bazel_paths.ninja_build_dir / (
            gn_label.strip("/").replace("/", "_").replace(":", "_") + ".json"
        )
        path.write_text(json.dumps([{"gn_label": gn_label, "tests": tests}]))
        return path

    def _discover_tests_runner(
        self, query_stdout: str, host_stdout: str, device_stdout: str
    ) -> MockCommandRunner:
        """Return a runner that fakes discover_tests()'s Bazel commands.

        The query and cquery expressions are recorded in self.query_expression
        and self.cquery_expressions, keyed by --config flag, since they're
        passed in temporary files.
        """
        self.query_expression = ""
        self.cquery_expressions: dict[str, str] = {}

        def command_filter(args: list[str]) -> build_utils.CommandResult:
            query_file = next(
                a.removeprefix("--query_file=")
                for a in args
                if a.startswith("--query_file=")
            )
            if "cquery" not in args:
                self.query_expression = Path(query_file).read_text()
                return build_utils.CommandResult(0, query_stdout, "")
            config = next(a for a in args if a.startswith("--config="))
            self.cquery_expressions[config] = Path(query_file).read_text()
            stdout = host_stdout if config == "--config=host" else device_stdout
            return build_utils.CommandResult(0, stdout, "")

        mock_runner = MockCommandRunner()
        mock_runner.set_command_filter(command_filter)
        return mock_runner

    def test_discover_tests(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host_test\n"
            "fx_test rule //src/device:device_test\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host_test",
                    "launcher_execroot_path": "bin/host_test",
                    "runtime_deps_json_execroot_path": "bin/host_test.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout=json.dumps(
                {
                    "label": "@@//src/device:device_test",
                    "package_manifest_execroot_path": "bazel-out/device/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "test_components": [
                        {
                            "component_name": "device_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/device-test#meta/device_test.cm",
                        }
                    ],
                }
            ),
        )

        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            [
                "//src/host:host_test",
                "//src/device:device_test",
            ],
            command_runner=mock_runner,
        )

        self.assertEqual(
            [t["test"]["label"] for t in tests],
            ["@@//src/host:host_test", "@@//src/device:device_test"],
        )
        self.assertEqual(tests[1]["environments"], [])

        query, host_cquery, device_cquery = mock_runner.commands
        self.assertNotIn("--keep_going", query)
        self.assertEqual(
            self.query_expression,
            "set(//src/host:host_test //src/device:device_test)",
        )
        self.assertIn("--config=host", host_cquery)
        self.assertIn("--config=fuchsia_platform", device_cquery)
        self.assertEqual(
            self.cquery_expressions,
            {
                "--config=host": "set(//src/host:host_test)",
                "--config=fuchsia_platform": "set(//src/device:device_test)",
            },
        )
        gn_targets_dir = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json.gn_targets"
        )
        # Every command must override @gn_targets identically, or Bazel
        # reloads all packages that depend on it between commands.
        for command in (query, host_cquery, device_cquery):
            self.assertIn(
                f"--override_repository=gn_targets+={gn_targets_dir}",
                command,
            )

        # Unlike generate_tests_json(), this must not change what `fx build`
        # publishes.
        self.assertFalse(
            (
                self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
            ).exists()
        )

    def test_discover_tests_shorthand_label(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host",
                    "launcher_execroot_path": "bin/host",
                    "runtime_deps_json_execroot_path": "bin/host.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout="",
        )

        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths, ["@//src/host/"], command_runner=mock_runner
        )

        self.assertEqual(
            [t["test"]["label"] for t in tests], ["@@//src/host:host"]
        )
        self.assertEqual(
            self.query_expression,
            "set(//src/host:host)",
        )

    def test_discover_tests_pattern(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host_test\n"
            "fx_test rule //src/device:device_test\n"
            "fx_test rule //src/device:incompatible_test\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host_test",
                    "launcher_execroot_path": "bin/host_test",
                    "runtime_deps_json_execroot_path": "bin/host_test.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout="\n".join(
                [
                    json.dumps(
                        {
                            "label": "@@//src/device:device_test",
                            "package_manifest_execroot_path": "bazel-out/device/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "test_components": [
                                {
                                    "component_name": "device_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/device-test#meta/device_test.cm",
                                }
                            ],
                        }
                    ),
                    json.dumps(
                        {
                            "incompatible": True,
                            "label": "@@//src/device:incompatible_test",
                        }
                    ),
                ]
            ),
        )

        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            ["@//src/...", "//src/host:host_test"],
            command_runner=mock_runner,
        )

        # Incompatible tests matched by a pattern are skipped.
        self.assertEqual(
            [t["test"]["label"] for t in tests],
            ["@@//src/host:host_test", "@@//src/device:device_test"],
        )
        self.assertEqual(
            self.query_expression,
            "set(//src/host:host_test) + "
            '(let t = kind("^(fx_test|host_test) rule$", set(//src/...)) '
            'in $t except attr(tags, "[\\[ ]manual[,\\]]", $t))',
        )
        query_command = mock_runner.commands[0]
        self.assertNotIn("--keep_going", query_command)
        # The cqueries get the matched tests, not the pattern.
        self.assertEqual(
            self.cquery_expressions,
            {
                "--config=host": "set(//src/host:host_test)",
                "--config=fuchsia_platform": "set(//src/device:device_test //src/device:incompatible_test)",
            },
        )

    def test_discover_tests_pattern_overlapping_explicit_label(
        self,
    ) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host_test\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host_test",
                    "launcher_execroot_path": "bin/host_test",
                    "runtime_deps_json_execroot_path": "bin/host_test.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout="",
        )
        # The pattern only matches the explicit label, which is fine.
        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            ["//src/host:host_test", "//src/host/..."],
            command_runner=mock_runner,
        )
        self.assertEqual(
            [t["test"]["label"] for t in tests], ["@@//src/host:host_test"]
        )

    def test_discover_tests_pattern_skips_build_only(self) -> None:
        def device_test(name: str, build_only: bool) -> str:
            return json.dumps(
                {
                    "label": f"@@//src/device:{name}",
                    "package_manifest_execroot_path": "bazel-out/device/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "build_only": build_only,
                    "test_components": [
                        {
                            "component_name": "device_test",
                            "package_url": f"fuchsia-pkg://fuchsia.com/{name}#meta/device_test.cm",
                        }
                    ],
                }
            )

        mock_runner = self._discover_tests_runner(
            query_stdout="fx_test rule //src/device:a_build_only_test\n"
            "fx_test rule //src/device:b_test\n",
            host_stdout="",
            device_stdout=device_test("a_build_only_test", True)
            + "\n"
            + device_test("b_test", False),
        )
        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths, ["//src/device:all"], command_runner=mock_runner
        )
        self.assertEqual(
            [t["test"]["label"] for t in tests], ["@@//src/device:b_test"]
        )

        # A build-only test that's asked for by label isn't skipped.
        mock_runner = self._discover_tests_runner(
            query_stdout="fx_test rule //src/device:a_build_only_test\n",
            host_stdout="",
            device_stdout=device_test("a_build_only_test", True),
        )
        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            ["//src/device:a_build_only_test"],
            command_runner=mock_runner,
        )
        self.assertEqual(
            [t["test"]["label"] for t in tests],
            ["@@//src/device:a_build_only_test"],
        )

    def test_discover_tests_rejects_repeated_test_names(self) -> None:
        def device_test(name: str) -> str:
            return json.dumps(
                {
                    "label": f"@@//src/device:{name}",
                    "package_manifest_execroot_path": "bazel-out/device/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "test_components": [
                        {
                            "component_name": "device_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/device-test#meta/device_test.cm",
                        }
                    ],
                }
            )

        # Two fx_test() targets that wrap the same package produce tests with
        # the same name, which fx test can't load.
        mock_runner = self._discover_tests_runner(
            query_stdout="fx_test rule //src/device:a_test\n"
            "fx_test rule //src/device:b_test\n",
            host_stdout="",
            device_stdout=device_test("a_test") + "\n" + device_test("b_test"),
        )
        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape(
                "'//src/device:a_test' and '//src/device:b_test' both produce a "
                "test named 'fuchsia-pkg://fuchsia.com/device-test#meta/device_test.cm'"
            ),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/device/..."],
                command_runner=mock_runner,
            )

    def test_discover_tests_pattern_load_failure(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            returncode=3,
            stdout="host_test rule //src/a:a_test\n",
            stderr="ERROR: syntax error in src/b/BUILD.bazel\n",
        )
        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape("syntax error in src/b/BUILD.bazel"),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/..."],
                command_runner=mock_runner,
            )
        self.assertNotIn("--keep_going", mock_runner.commands[0])

    def test_discover_tests_pattern_without_tests(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="fx_test rule //src/device:device_test\n"
        )
        self.assertEqual(
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/...", "//foo:all"],
                test_os="host",
                command_runner=mock_runner,
            ),
            [],
        )

    def test_discover_tests_pattern_only_incompatible(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="fx_test rule //src/device:incompatible_test\n",
            host_stdout="",
            device_stdout=json.dumps(
                {
                    "incompatible": True,
                    "label": "@@//src/device:incompatible_test",
                }
            ),
        )
        self.assertEqual(
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/device:*"],
                command_runner=mock_runner,
            ),
            [],
        )

    def test_discover_tests_test_os_filter(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host_test\n"
            "fx_test rule //src/device:device_test\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host_test",
                    "launcher_execroot_path": "bin/host_test",
                    "runtime_deps_json_execroot_path": "bin/host_test.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout="",
        )

        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            ["//src/host:host_test"],
            test_os="host",
            command_runner=mock_runner,
        )
        self.assertEqual(
            [t["test"]["label"] for t in tests], ["@@//src/host:host_test"]
        )
        # Only the host cquery ran; switching to fuchsia_platform was avoided.
        self.assertEqual(list(self.cquery_expressions), ["--config=host"])

        device_only_runner = MockCommandRunner()
        device_only_runner.push_result(
            stdout="fx_test rule //src/device:device_test\n"
        )
        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape("'//src/device:device_test' is a device test."),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/device:device_test"],
                test_os="host",
                command_runner=device_only_runner,
            )

    def test_discover_tests_incompatible_target(self) -> None:
        explicit_runner = self._discover_tests_runner(
            query_stdout="fx_test rule //src/sys:profile_incompatible_test\n",
            host_stdout="",
            device_stdout=json.dumps(
                {
                    "incompatible": True,
                    "label": "@@//src/sys:profile_incompatible_test",
                }
            ),
        )
        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            "Target '//src/sys:profile_incompatible_test' is incompatible",
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/sys:profile_incompatible_test"],
                command_runner=explicit_runner,
            )

    def test_discover_tests_rejects_test_suite(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="test_suite rule //src/suite:my_suite\n")

        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape(
                "'//src/suite:my_suite' is a test_suite target, not an fx_test() or host_test()."
            ),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/suite:my_suite"],
                command_runner=mock_runner,
            )

    def test_discover_tests_not_a_test(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="host_test rule //src/host:host_test\n"
            "cc_test rule //src/host:cc_test\n"
        )

        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape(
                "'//src/host:cc_test' is a cc_test target, not an fx_test() or host_test()."
            ),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/host:host_test", "//src/host:cc_test"],
                command_runner=mock_runner,
            )

    def test_discover_tests_empty_labels(self) -> None:
        tests = bazel_tests_utils.discover_tests(
            self.bazel_paths,
            [],
        )
        self.assertEqual(tests, [])

    def test_discover_tests_rejects_relative_labels(self) -> None:
        for label in (
            "src/foo:bar_test",
            ":bar_test",
            "@repo//foo:bar",
            "//",
            "//:",
            "//foo:",
        ):
            with self.subTest(label=label):
                mock_runner = MockCommandRunner()
                with self.assertRaisesRegex(
                    bazel_tests_utils.TestDiscoveryError,
                    re.escape(
                        f"'{label}' must be an absolute label in the main repository"
                    ),
                ):
                    bazel_tests_utils.discover_tests(
                        self.bazel_paths, [label], command_runner=mock_runner
                    )
                self.assertEqual(mock_runner.commands, [])

    def test_discover_tests_malformed_query_output(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="unexpected\n")
        with self.assertRaisesRegex(RuntimeError, "Unexpected line"):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/foo:bar_test"],
                command_runner=mock_runner,
            )

    def test_discover_tests_analysis_failure(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="host_test rule //src/foo:bar_test\n")
        mock_runner.push_result(
            returncode=1,
            stderr="Loading: 0 packages loaded\n"
            "ERROR: /src/foo/BUILD.bazel:3:10: in host_test rule //src/foo:bar_test: oops\n",
        )
        with self.assertRaises(bazel_tests_utils.TestDiscoveryError) as cm:
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/foo:bar_test"],
                command_runner=mock_runner,
            )
        self.assertEqual(
            str(cm.exception),
            "/src/foo/BUILD.bazel:3:10: in host_test rule //src/foo:bar_test: oops",
        )

    def test_discover_tests_query_failure(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            returncode=7,
            stderr="WARNING: FX_BUILD_LOGDIR is not set.\n"
            "Loading: 0 packages loaded\n"
            "ERROR: no such target '//src/foo:bar_test'\n",
        )

        with self.assertRaises(bazel_tests_utils.TestDiscoveryError) as cm:
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ["//src/foo:bar_test"],
                command_runner=mock_runner,
            )
        # Only the error line is kept, without Bazel's progress output.
        self.assertEqual(
            str(cm.exception), "no such target '//src/foo:bar_test'"
        )

    def test_generate_device_tests_json(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        test_info = {
            "label": "@@//src/my_test:my_test",
            "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": "my_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                },
                {
                    "component_name": "my_other_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_other_test.cm",
                },
            ],
        }
        mock_runner.push_result(stdout=json.dumps(test_info))

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        package_manifest = export_path_for_manifest(
            "bazel-out/my_test/package_manifest.json"
        )
        self.assertEqual(
            tests_json,
            [
                {
                    "environments": [],
                    "expects_ssh": True,
                    "test": {
                        "build_rule": "fx_test",
                        "cpu": "x64",
                        "label": "@@//src/my_test:my_test",
                        "source_label": "//src/my_test:my_test",
                        "name": f"fuchsia-pkg://fuchsia.com/my-test-package#meta/{component}.cm",
                        "os": "fuchsia",
                        "package_url": f"fuchsia-pkg://fuchsia.com/my-test-package#meta/{component}.cm",
                        "package_manifests": [package_manifest],
                        "log_settings": {"max_severity": "WARN"},
                    },
                }
                for component in ("my_test", "my_other_test")
            ],
        )

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {"content": {"manifests": [package_manifest]}, "version": "1"},
        )

        query_command = mock_runner.commands[-1]
        self.assertIn("cquery", query_command)
        self.assertIn("--config=fuchsia_platform", query_command)
        self.assertIn("FuchsiaTestInfo.cquery", query_command)

    def test_generate_device_tests_json_package_deps(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        test_info = {
            "label": "@@//src/my_test:my_test",
            "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
            "package_dep_manifest_execroot_paths": [
                "bazel-out/my_test/dep_a.package_manifest.json",
                "bazel-out/my_test/dep_b.package_manifest.json",
                "bazel-out/my_test/dep_a.package_manifest.json",
                "bazel-out/my_test/package_manifest.json",
            ],
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": "my_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                },
                {
                    "component_name": "my_other_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_other_test.cm",
                },
            ],
        }
        mock_runner.push_result(stdout=json.dumps(test_info))

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        package_manifest = export_path_for_manifest(
            "bazel-out/my_test/package_manifest.json"
        )
        dep_a_manifest = export_path_for_manifest(
            "bazel-out/my_test/dep_a.package_manifest.json"
        )
        dep_b_manifest = export_path_for_manifest(
            "bazel-out/my_test/dep_b.package_manifest.json"
        )
        expected_manifests = [
            package_manifest,
            dep_a_manifest,
            dep_b_manifest,
        ]
        self.assertEqual(len(tests_json), 2)
        for entry in tests_json:
            self.assertEqual(
                entry["test"]["package_manifests"], expected_manifests
            )

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {
                "content": {"manifests": sorted(expected_manifests)},
                "version": "1",
            },
        )

    def test_generate_device_tests_json_with_debug_symbols(self) -> None:
        self._setUpDeviceTests(
            ["//src/my_test:my_test", "//src/other_test:other_test"]
        )

        mock_runner = MockCommandRunner()
        test1 = {
            "label": "@@//src/my_test:my_test",
            "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
            "unstripped_binary_execroot_paths": [
                "bazel-out/my_test/bin/my_test_bin",
                "bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
            ],
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": "my_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test#meta/my_test.cm",
                },
            ],
        }
        test2 = {
            "label": "@@//src/other_test:other_test",
            "package_manifest_execroot_path": "bazel-out/other_test/package_manifest.json",
            "unstripped_binary_execroot_paths": [
                "bazel-out/other_test/bin/other_test_bin",
                "bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
            ],
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": "other_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/other-test#meta/other_test.cm",
                },
            ],
        }
        mock_runner.push_result(
            stdout=json.dumps(test1) + "\n" + json.dumps(test2)
        )

        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        manifest_file = (
            self.bazel_paths.ninja_build_dir
            / "bazel_device_tests.debug_symbols.json"
        )
        self.assertTrue(manifest_file.exists())
        execroot_path = "gen/build/bazel/output_base/execroot/_main"
        # Shared libraries (e.g. libfdio.so) referenced by multiple test
        # packages must be deduplicated in bazel_device_tests.debug_symbols.json.
        self.assertEqual(
            json.loads(manifest_file.read_text()),
            [
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/my_test/bin/my_test_bin",
                    "label": "@@//src/my_test:my_test",
                    "os": "fuchsia",
                },
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
                    "label": "@@//src/my_test:my_test",
                    "os": "fuchsia",
                },
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/other_test/bin/other_test_bin",
                    "label": "@@//src/other_test:other_test",
                    "os": "fuchsia",
                },
            ],
        )

    def test_generate_device_tests_json_build_only(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "@@//src/my_test:my_test",
                    "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "build_only": True,
                    "test_components": [
                        {
                            "component_name": "my_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                        },
                    ],
                }
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests
        self.assertTrue(tests_json[0]["build_only"])
        self.assertNotIn("environments", tests_json[0])

    def test_generate_bootfs_tests_json(self) -> None:
        self._setUpDeviceTests(
            [
                "//src/my_bootfs_test:my-bootfs-test",
                "//src/my_bootfs_test:custom-bootfs-test",
                "//src/my_bootfs_test:build-only-bootfs-test",
            ]
        )

        mock_runner = MockCommandRunner()
        bootfs_default = {
            "label": "@@//src/my_bootfs_test:my-bootfs-test",
            "build_rule": "bootfs_test",
            "test_path": "/boot/test/my-bootfs-test",
            "os": "fuchsia",
            "cpu": "x64",
            "unstripped_binary_execroot_paths": [
                "bazel-out/my_bootfs_test/bin/my_bootfs_test_bin",
            ],
        }
        bootfs_custom: dict[str, object] = {
            "label": "@@//src/my_bootfs_test:custom-bootfs-test",
            "build_rule": "bootfs_test",
            "test_path": "/boot/test/custom-bin",
            "environments": [{"dimensions": {"device_type": "AEMU"}}],
            "os": "fuchsia",
            "cpu": "x64",
            "unstripped_binary_execroot_paths": [],
        }
        bootfs_build_only: dict[str, object] = {
            "label": "@@//src/my_bootfs_test:build-only-bootfs-test",
            "build_rule": "bootfs_test",
            "test_path": "/boot/test/build-only-bootfs-test",
            "build_only": True,
            "os": "fuchsia",
            "cpu": "x64",
            "unstripped_binary_execroot_paths": [],
        }
        mock_runner.push_result(
            stdout="\n".join(
                json.dumps(t)
                for t in (bootfs_default, bootfs_custom, bootfs_build_only)
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertSequenceEqual(
            tests_json,
            (
                {
                    "environments": [],
                    "expects_ssh": False,
                    "test": {
                        "build_rule": "bootfs_test",
                        "cpu": "x64",
                        "label": "@@//src/my_bootfs_test:my-bootfs-test",
                        "source_label": "//src/my_bootfs_test:my-bootfs-test",
                        "name": "/boot/test/my-bootfs-test",
                        "os": "fuchsia",
                        "path": "/boot/test/my-bootfs-test",
                        "log_settings": {"max_severity": "WARN"},
                    },
                },
                {
                    "environments": [{"dimensions": {"device_type": "AEMU"}}],
                    "expects_ssh": False,
                    "test": {
                        "build_rule": "bootfs_test",
                        "cpu": "x64",
                        "label": "@@//src/my_bootfs_test:custom-bootfs-test",
                        "source_label": "//src/my_bootfs_test:custom-bootfs-test",
                        "name": "/boot/test/custom-bin",
                        "os": "fuchsia",
                        "path": "/boot/test/custom-bin",
                        "log_settings": {"max_severity": "WARN"},
                    },
                },
                {
                    "build_only": True,
                    "expects_ssh": False,
                    "test": {
                        "build_rule": "bootfs_test",
                        "cpu": "x64",
                        "label": "@@//src/my_bootfs_test:build-only-bootfs-test",
                        "source_label": "//src/my_bootfs_test:build-only-bootfs-test",
                        "name": "/boot/test/build-only-bootfs-test",
                        "os": "fuchsia",
                        "path": "/boot/test/build-only-bootfs-test",
                        "log_settings": {"max_severity": "WARN"},
                    },
                },
            ),
        )

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {"content": {"manifests": []}, "version": "1"},
        )

        manifest_file = (
            self.bazel_paths.ninja_build_dir
            / "bazel_device_tests.debug_symbols.json"
        )
        execroot_path = "gen/build/bazel/output_base/execroot/_main"
        self.assertSequenceEqual(
            json.loads(manifest_file.read_text()),
            (
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/my_bootfs_test/bin/my_bootfs_test_bin",
                    "label": "@@//src/my_bootfs_test:my-bootfs-test",
                    "os": "fuchsia",
                },
            ),
        )

    def test_discover_tests_rejects_bootfs_test(self) -> None:
        mock_runner = self._discover_tests_runner(
            query_stdout="fx_bootfs_test rule //src/my_bootfs_test:my-bootfs-test\n",
            host_stdout="",
            device_stdout="",
        )
        with self.assertRaisesRegex(
            bazel_tests_utils.TestDiscoveryError,
            re.escape(
                "'//src/my_bootfs_test:my-bootfs-test' is a bootfs test and "
                "cannot be run with fx test."
            ),
        ):
            bazel_tests_utils.discover_tests(
                self.bazel_paths,
                ("//src/my_bootfs_test:my-bootfs-test",),
                command_runner=mock_runner,
            )
        # Only the `bazel query` for the rule kinds runs, no cquery.
        self.assertEqual(self.cquery_expressions, {})

    def test_generate_mixed_fx_and_bootfs_tests_json(self) -> None:
        self._setUpDeviceTests(
            ["//src/my_test:my_test", "//src/my_bootfs_test:my-bootfs-test"]
        )

        mock_runner = MockCommandRunner()
        fx_test_info = {
            "label": "@@//src/my_test:my_test",
            "build_rule": "fx_test",
            "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": "my_test",
                    "package_url": "fuchsia-pkg://fuchsia.com/my-test#meta/my_test.cm",
                },
            ],
            "unstripped_binary_execroot_paths": [
                "bazel-out/my_test/bin/my_test_bin",
                "bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
            ],
        }
        bootfs_info = {
            "label": "@@//src/my_bootfs_test:my-bootfs-test",
            "build_rule": "bootfs_test",
            "test_path": "/boot/test/my-bootfs-test",
            "os": "fuchsia",
            "cpu": "x64",
            "unstripped_binary_execroot_paths": [
                "bazel-out/my_bootfs_test/bin/my_bootfs_test_bin",
                "bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
            ],
        }
        mock_runner.push_result(
            stdout=json.dumps(fx_test_info) + "\n" + json.dumps(bootfs_info)
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(tests_json[0]["test"]["build_rule"], "fx_test")
        self.assertEqual(tests_json[1]["test"]["build_rule"], "bootfs_test")

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {
                "content": {
                    "manifests": [
                        export_path_for_manifest(
                            "bazel-out/my_test/package_manifest.json"
                        )
                    ]
                },
                "version": "1",
            },
        )

        manifest_file = (
            self.bazel_paths.ninja_build_dir
            / "bazel_device_tests.debug_symbols.json"
        )
        execroot_path = "gen/build/bazel/output_base/execroot/_main"
        self.assertSequenceEqual(
            json.loads(manifest_file.read_text()),
            (
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/my_test/bin/my_test_bin",
                    "label": "@@//src/my_test:my_test",
                    "os": "fuchsia",
                },
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/shared/bin/sdk/lib/fdio/libfdio.so",
                    "label": "@@//src/my_test:my_test",
                    "os": "fuchsia",
                },
                {
                    "cpu": "x64",
                    "debug": f"{execroot_path}/bazel-out/my_bootfs_test/bin/my_bootfs_test_bin",
                    "label": "@@//src/my_bootfs_test:my-bootfs-test",
                    "os": "fuchsia",
                },
            ),
        )

    def test_generate_device_tests_json_product_bundle_groups(self) -> None:
        self._setUpDeviceTests([])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "@@//src/my_test:my_test",
                    "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "test_components": [
                        {
                            "component_name": "my_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                        },
                    ],
                }
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=mock_runner,
            product_bundle_groups=(
                *(
                    bazel_tests_utils.ProductBundleGroupBazelInputs(
                        target_tests_file=self._suite_file(
                            gn_label, ["//src/my_test:my_test"]
                        )
                    )
                    for gn_label in ("//pb:group1", "//pb:group2")
                ),
                bazel_tests_utils.ProductBundleGroupBazelInputs(),
            ),
        )
        tests_json = result.tests
        (
            group1_tests,
            group2_tests,
            empty_group_tests,
        ) = result.product_bundle_tests

        self.assertEqual(tests_json, [])
        # Groups share a single cquery.
        self.assertEqual(len(mock_runner.commands), 1)
        self.assertSequenceEqual(empty_group_tests, ())
        self.assertEqual(len(group1_tests), 1)
        self.assertEqual(group1_tests, group2_tests)

        # Mutating one group's test entry must not affect the other group.
        group1_tests[0]["test"]["name"] = "mutated"
        self.assertEqual(
            group2_tests[0]["test"]["name"],
            "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
        )

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {
                "content": {
                    "manifests": [
                        export_path_for_manifest(
                            "bazel-out/my_test/package_manifest.json"
                        )
                    ]
                },
                "version": "1",
            },
        )

    def test_generate_device_tests_json_groups_and_barriered_tests(
        self,
    ) -> None:
        # The top-level test is also in group1, and a test behind a non-PB
        # `tests_barrier` (e.g. from additional_build_targets) is built but not
        # in any tests.json group.
        self._set_tests(
            device=["//src/top:top_test"],
            built_only_device=["//src/barriered:barriered_test"],
        )
        group1 = bazel_tests_utils.ProductBundleGroupBazelInputs(
            target_tests_file=self._suite_file(
                "//pb:group1",
                # List group_test first to check that the group's tests follow
                # the cquery's order rather than the order of the group's
                # labels.
                ["//src/group:group_test", "//src/top:top_test"],
            )
        )

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                _device_cquery_line(label)
                for label in (
                    "@@//src/top:top_test",
                    "@@//src/group:group_test",
                    "@@//src/barriered:barriered_test",
                )
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=mock_runner,
            product_bundle_groups=(group1,),
        )
        (group1_tests,) = result.product_bundle_tests

        self.assertEqual(len(mock_runner.commands), 1)
        self.assertEqual(
            [t["test"]["source_label"] for t in result.tests],
            ["//src/top:top_test"],
        )
        self.assertSequenceEqual(
            [t["test"]["source_label"] for t in group1_tests],
            ["//src/top:top_test", "//src/group:group_test"],
        )

        # The barriered test is excluded from tests.json and group1_tests, but
        # its package manifest is included in bazel_test_packages.list.
        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {
                "content": {
                    "manifests": [
                        export_path_for_manifest(
                            f"bazel-out/{name}/package_manifest.json"
                        )
                        for name in ("barriered_test", "group_test", "top_test")
                    ]
                },
                "version": "1",
            },
        )

    def test_generate_device_tests_json_log_settings(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "@@//src/my_test:my_test",
                    "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "riscv64",
                    "max_log_severity": "ERROR",
                    "min_log_severity": "TRACE",
                    "test_components": [
                        {
                            "component_name": "my_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                        },
                    ],
                }
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 1)
        self.assertEqual(
            tests_json[0]["test"]["log_settings"],
            {"max_severity": "ERROR", "min_severity": "TRACE"},
        )
        # Environments are resolved later by build_tests_json.py, for any CPU.
        self.assertEqual(tests_json[0]["environments"], [])
        self.assertEqual(tests_json[0]["test"]["cpu"], "riscv64")

    def test_generate_device_tests_json_environments(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        custom_envs = [
            {"dimensions": {"device_type": "AEMU"}},
            {"dimensions": {"device_type": "Intel NUC Kit NUC11TNHv5"}},
        ]
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "@@//src/my_test:my_test",
                    "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "environments": custom_envs,
                    "test_components": [
                        {
                            "component_name": "my_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_test.cm",
                        },
                        {
                            "component_name": "my_other_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/my_other_test.cm",
                        },
                    ],
                }
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(tests_json[0]["environments"], custom_envs)
        self.assertEqual(tests_json[1]["environments"], custom_envs)

    def test_generate_device_tests_json_realm(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "label": "@@//src/my_test:my_test",
                    "package_manifest_execroot_path": "bazel-out/my_test/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "test_components": [
                        {
                            "component_name": "starnix_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/starnix_test.cm",
                            "realm": "/core/testing/starnix-tests",
                        },
                        {
                            "component_name": "hermetic_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/my-test-package#meta/hermetic_test.cm",
                            "realm": None,
                        },
                    ],
                }
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(
            tests_json[0]["test"].get("realm"),
            "/core/testing/starnix-tests",
        )
        self.assertNotIn("realm", tests_json[1]["test"])

    def test_generate_device_tests_json_create_no_exception_channel(
        self,
    ) -> None:
        self._setUpDeviceTests(
            ["//src/my_test:no_exc_test", "//src/my_test:normal_test"]
        )

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                [
                    json.dumps(
                        {
                            "label": "@@//src/my_test:no_exc_test",
                            "package_manifest_execroot_path": "bazel-out/no_exc_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "create_no_exception_channel": True,
                            "test_components": [
                                {
                                    "component_name": "no_exc_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/no-exc-test#meta/no_exc_test.cm",
                                },
                            ],
                        }
                    ),
                    json.dumps(
                        {
                            "label": "@@//src/my_test:normal_test",
                            "package_manifest_execroot_path": "bazel-out/normal_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "create_no_exception_channel": False,
                            "test_components": [
                                {
                                    "component_name": "normal_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/normal-test#meta/normal_test.cm",
                                },
                            ],
                        }
                    ),
                ]
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertIs(
            tests_json[0]["test"].get("create_no_exception_channel"), True
        )
        self.assertNotIn("create_no_exception_channel", tests_json[1]["test"])

    def test_generate_device_tests_json_parallel(self) -> None:
        self._setUpDeviceTests(
            ["//src/my_test:serial_test", "//src/my_test:default_test"]
        )

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                [
                    json.dumps(
                        {
                            "label": "@@//src/my_test:serial_test",
                            "package_manifest_execroot_path": "bazel-out/serial_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "parallel": 1,
                            "test_components": [
                                {
                                    "component_name": "serial_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/serial-test#meta/serial_test.cm",
                                },
                            ],
                        }
                    ),
                    json.dumps(
                        {
                            "label": "@@//src/my_test:default_test",
                            "package_manifest_execroot_path": "bazel-out/default_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "parallel": 0,
                            "test_components": [
                                {
                                    "component_name": "default_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/default-test#meta/default_test.cm",
                                },
                            ],
                        }
                    ),
                ]
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(tests_json[0]["test"].get("parallel"), 1)
        self.assertNotIn("parallel", tests_json[1]["test"])

    def test_generate_device_tests_json_package_resolution_timeout_secs(
        self,
    ) -> None:
        self._setUpDeviceTests(
            ("//src/my_test:slow_test", "//src/my_test:default_test")
        )

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                (
                    json.dumps(
                        {
                            "label": "@@//src/my_test:slow_test",
                            "package_manifest_execroot_path": "bazel-out/slow_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "package_resolution_timeout_secs": 660,
                            "test_components": (
                                {
                                    "component_name": "slow_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/slow-test#meta/slow_test.cm",
                                },
                            ),
                        }
                    ),
                    json.dumps(
                        {
                            "label": "@@//src/my_test:default_test",
                            "package_manifest_execroot_path": "bazel-out/default_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "package_resolution_timeout_secs": 0,
                            "test_components": (
                                {
                                    "component_name": "default_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/default-test#meta/default_test.cm",
                                },
                            ),
                        }
                    ),
                )
            )
        )

        tests_json = bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        ).tests

        self.assertEqual(len(tests_json), 2)
        self.assertEqual(
            tests_json[0]["test"].get("package_resolution_timeout_secs"), 660
        )
        self.assertNotIn(
            "package_resolution_timeout_secs", tests_json[1]["test"]
        )

    def test_generate_device_tests_json_missing_test_info(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "error": "missing_fuchsia_test_info",
                    "label": "@@//src/my_test:my_test",
                }
            )
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"do not provide FuchsiaTestInfo:\n  - //src/my_test:my_test",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_device_tests_json_unexpected_error(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "error": "something_else",
                    "label": "@@//src/my_test:my_test",
                }
            )
        )

        with self.assertRaisesRegex(
            RuntimeError, r"Unexpected error in cquery output"
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_device_tests_json_skips_own_incompatible(self) -> None:
        for pkg_dir, target, rule_class in (
            ("src/my_test", "my_test", "fx_test"),
            ("src/my_bootfs_test", "my-bootfs-test", "fx_bootfs_test"),
        ):
            with self.subTest(rule_class=rule_class):
                self._setUpDeviceTests([f"//{pkg_dir}:{target}"])

                mock_runner = MockCommandRunner()
                mock_runner.push_result(
                    stdout=json.dumps(
                        {
                            "incompatible": True,
                            "label": f"@@//{pkg_dir}:{target}",
                        }
                    )
                )
                mock_runner.push_result(
                    stdout=json.dumps(
                        {
                            "results": (
                                _make_jsonproto_rule(
                                    f"//{pkg_dir}:{target}",
                                    rule_class,
                                    ("@platforms//:incompatible",),
                                ),
                            )
                        }
                    )
                )

                result = bazel_tests_utils.generate_tests_json(
                    self.bazel_paths, command_runner=mock_runner
                )
                self.assertSequenceEqual(result.tests, ())

    def test_generate_device_tests_json_fails_on_dep_incompatible(self) -> None:
        self._setUpDeviceTests(["//src/my_test:my_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "incompatible": True,
                    "label": "@@//src/my_test:my_test",
                }
            )
        )
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "results": (
                        _make_jsonproto_rule(
                            "//src/my_test:my_test", "fx_test"
                        ),
                    )
                }
            )
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"(?s)due to an incompatible dependency.*//src/my_test:my_test",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_host_tests_json_dep_incompatible_vs_own(self) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                (
                    json.dumps(
                        {
                            "incompatible": True,
                            "label": "@@//src/host:own_incompatible",
                        }
                    ),
                    json.dumps(
                        {
                            "incompatible": True,
                            "label": "@@//src/host:dep_incompatible",
                        }
                    ),
                )
            )
        )
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "results": (
                        _make_jsonproto_rule(
                            "//src/host:own_incompatible",
                            "host_test",
                            ("@platforms//:incompatible",),
                        ),
                        _make_jsonproto_rule(
                            "//src/host:dep_incompatible",
                            "host_test",
                            ("@platforms//os:linux",),
                        ),
                    )
                }
            )
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"due to an incompatible dependency.*\n  - //src/host:dep_incompatible$",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_device_tests_json_incompatible_wrong_rule_class(
        self,
    ) -> None:
        self._setUpDeviceTests(["//src/my_test:misplaced_host_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "incompatible": True,
                    "label": "@@//src/my_test:misplaced_host_test",
                }
            )
        )
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "results": (
                        _make_jsonproto_rule(
                            "//src/my_test:misplaced_host_test",
                            "host_test",
                            ("@platforms//:incompatible",),
                        ),
                    )
                }
            )
        )

        with self.assertRaisesRegex(
            RuntimeError,
            r"do not provide FuchsiaTestInfo:\n  - //src/my_test:misplaced_host_test",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

    def test_generate_device_tests_json_skipped_pb_test(self) -> None:
        self._setUpDeviceTests(["//src/my_test:other_test"])

        mock_runner = MockCommandRunner()
        mock_runner.push_result(
            stdout="\n".join(
                (
                    json.dumps(
                        {
                            "label": "@@//src/my_test:other_test",
                            "package_manifest_execroot_path": "bazel-out/other_test/package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "x64",
                            "test_components": (
                                {
                                    "component_name": "other_test",
                                    "package_url": "fuchsia-pkg://fuchsia.com/other-test#meta/other_test.cm",
                                },
                            ),
                        }
                    ),
                    json.dumps(
                        {
                            "incompatible": True,
                            "label": "@@//src/my_test:skipped_test",
                        }
                    ),
                )
            )
        )
        mock_runner.push_result(
            stdout=json.dumps(
                {
                    "results": (
                        _make_jsonproto_rule(
                            "//src/my_test:skipped_test",
                            "fx_test",
                            ("@platforms//:incompatible",),
                        ),
                    )
                }
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=mock_runner,
            product_bundle_groups=(
                bazel_tests_utils.ProductBundleGroupBazelInputs(
                    target_tests_file=self._suite_file(
                        "//pb:group", ["//src/my_test:skipped_test"]
                    )
                ),
            ),
        )
        self.assertSequenceEqual(
            [t["test"]["source_label"] for t in result.tests],
            ("//src/my_test:other_test",),
        )
        self.assertSequenceEqual(result.product_bundle_tests[0], ())
        self.assertEqual(len(mock_runner.commands), 2)

    def test_writes_test_targets_files(self) -> None:
        self._set_tests(
            host=["//fake:test1", "//fake:test2"],
            device=["//src/my_test:my_test"],
        )
        host_file = (
            self.bazel_paths.ninja_build_dir / "bazel_host_test_targets.txt"
        )
        target_file = (
            self.bazel_paths.ninja_build_dir / "bazel_target_test_targets.txt"
        )

        def generate() -> None:
            mock_runner = MockCommandRunner()
            mock_runner.push_result(stdout="")  # host cquery
            mock_runner.push_result(stdout="")  # device cquery
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=mock_runner
            )

        generate()
        self.assertEqual(host_file.read_text(), "//fake:test1\n//fake:test2\n")
        self.assertEqual(target_file.read_text(), "//src/my_test:my_test\n")

        # Unchanged files must keep their mtimes, so that rerunning
        # `regenerator.py` alone doesn't rerun //build/bazel/{host,target}_tests.
        os.utime(host_file, (0, 0))
        os.utime(target_file, (0, 0))
        generate()
        self.assertEqual(host_file.stat().st_mtime, 0)
        self.assertEqual(target_file.stat().st_mtime, 0)

    def test_bazel_test_packages_list_written_when_no_device_tests(
        self,
    ) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="")

        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        self.assertEqual(
            json.loads(packages_list.read_text()),
            {"content": {"manifests": []}, "version": "1"},
        )
        device_debug_manifest = (
            self.bazel_paths.ninja_build_dir
            / "bazel_device_tests.debug_symbols.json"
        )
        self.assertEqual(json.loads(device_debug_manifest.read_text()), [])
        # `build/bazel/tests_json.gn_targets` is also populated so that direct
        # `fx build --fuchsia_platform <label>` invocations can use it even when
        # there are no Bazel device tests.
        self.assertTrue(
            (
                self.bazel_paths.ninja_build_dir
                / "build/bazel/tests_json.gn_targets/BUILD.bazel"
            ).is_file()
        )

    def test_missing_target_tests_stamp_entry_raises(self) -> None:
        self._setUpDeviceTests([])
        (
            self.bazel_paths.ninja_build_dir / "bazel_target_infos.json"
        ).write_text("[]")

        with self.assertRaisesRegex(
            RuntimeError,
            r"No entry for //build/bazel/target_tests:target_tests_stamp found in",
        ):
            bazel_tests_utils.generate_tests_json(
                self.bazel_paths, command_runner=MockCommandRunner()
            )

    def test_merges_host_tests_gn_targets_manifest(self) -> None:
        self._setUpDeviceTests([])
        host_tool = self.bazel_paths.ninja_build_dir / "host-tools/ffx"
        host_tool.parent.mkdir(parents=True, exist_ok=True)
        host_tool.write_text("#!/bin/sh\n")
        host_spdx = self.bazel_paths.ninja_build_dir / "ffx.licenses.spdx.json"
        host_spdx.write_text("{}")
        (
            self.bazel_paths.ninja_build_dir
            / "host_tests.gn_targets_manifest.json"
        ).write_text(
            json.dumps(
                [
                    {
                        "bazel_name": "test_data",
                        "bazel_package": "toolchain_host_x64/src/developer/ffx",
                        "generator_label": "//src/developer/ffx:host(//build/toolchain:host_x64)",
                        "license_spdx_file": "ffx.licenses.spdx.json",
                        "output_files": ["host-tools/ffx"],
                    }
                ]
            )
        )
        (
            self.bazel_paths.ninja_build_dir / "bazel_target_infos.json"
        ).write_text(
            json.dumps(
                [
                    {
                        "bazel_target": "//build/bazel/target_tests:target_tests_stamp",
                        "gn_targets_manifest": "target_tests.gn_targets_manifest.json",
                    },
                    {
                        "bazel_target": "//build/bazel/host_tests:host_tests_stamp",
                        "gn_targets_manifest": "host_tests.gn_targets_manifest.json",
                    },
                ]
            )
        )

        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=MockCommandRunner()
        )

        ffx_gn_targets_build = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json.gn_targets/toolchain_host_x64/src/developer/ffx/BUILD.bazel"
        )
        self.assertTrue(ffx_gn_targets_build.is_file())
        self.assertIn("test_data", ffx_gn_targets_build.read_text())

    def test_write_bazel_test_packages_list_only_writes_if_changed(
        self,
    ) -> None:
        packages_list = (
            self.bazel_paths.ninja_build_dir / "bazel_test_packages.list"
        )
        bazel_tests_utils.write_bazel_test_packages_list(
            self.bazel_paths.ninja_build_dir, ["obj/foo/package_manifest.json"]
        )
        os.utime(packages_list, (1000, 1000))

        bazel_tests_utils.write_bazel_test_packages_list(
            self.bazel_paths.ninja_build_dir, ["obj/foo/package_manifest.json"]
        )
        self.assertEqual(packages_list.stat().st_mtime, 1000)

        bazel_tests_utils.write_bazel_test_packages_list(
            self.bazel_paths.ninja_build_dir, ["obj/bar/package_manifest.json"]
        )
        self.assertNotEqual(packages_list.stat().st_mtime, 1000)

    def test_generate_tests_json_preserves_gn_targets_when_unchanged(
        self,
    ) -> None:
        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="")
        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        gn_targets_dir = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json.gn_targets"
        )
        query_gn_targets_dir = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json_query.gn_targets"
        )
        module_bazel = gn_targets_dir / "MODULE.bazel"
        query_module_bazel = query_gn_targets_dir / "MODULE.bazel"
        os.utime(module_bazel, (1000, 1000))
        os.utime(query_module_bazel, (1000, 1000))

        gn_targets_symlink = (
            self.bazel_paths.workspace
            / "fuchsia_build_generated/gn_targets_dir"
        )
        self.assertTrue(gn_targets_symlink.is_symlink())
        self.assertEqual(
            gn_targets_symlink.resolve(), query_gn_targets_dir.resolve()
        )
        symlink_ino = gn_targets_symlink.lstat().st_ino

        mock_runner.push_result(stdout="")
        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        self.assertEqual(module_bazel.stat().st_mtime, 1000)
        self.assertEqual(query_module_bazel.stat().st_mtime, 1000)
        self.assertEqual(gn_targets_symlink.lstat().st_ino, symlink_ino)
        self.assertTrue((gn_targets_dir / "all_licenses.spdx.json").exists())
        self.assertTrue(
            (query_gn_targets_dir / "all_licenses.spdx.json").exists()
        )

        # Deleting `tests_json.gn_targets` while leaving its
        # `.generated-info.json` intact must still repopulate the directory.
        shutil.rmtree(gn_targets_dir)
        mock_runner.push_result(stdout="")
        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )
        self.assertTrue(module_bazel.is_file())
        self.assertTrue((gn_targets_dir / "all_licenses.spdx.json").exists())

    def test_generate_tests_json_uses_empty_output_directories_for_queries(
        self,
    ) -> None:
        manifest_path = (
            self.bazel_paths.ninja_build_dir
            / "target_tests.gn_targets_manifest.json"
        )
        manifest_path.write_text(
            json.dumps(
                [
                    {
                        "bazel_name": "inlined",
                        "bazel_package": "build/assembly/overrides",
                        "generator_label": "//build/assembly/overrides:inlined(//build/toolchain/fuchsia:x64)",
                        "license_spdx_file": "obj/build/assembly/overrides/inlined.spdx.json",
                        "output_directory": "gen/build/assembly/overrides/inlined",
                    }
                ]
            )
        )

        mock_runner = MockCommandRunner()
        mock_runner.push_result(stdout="")
        bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=mock_runner
        )

        build_gn_targets = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json.gn_targets/build/assembly/overrides/BUILD.bazel"
        ).read_text()
        self.assertIn(
            'srcs = glob(["_files/gen/build/assembly/overrides/inlined/**"]',
            build_gn_targets,
        )

        query_gn_targets_dir = (
            self.bazel_paths.ninja_build_dir
            / "build/bazel/tests_json_query.gn_targets"
        )
        query_gn_targets = (
            query_gn_targets_dir / "build/assembly/overrides/BUILD.bazel"
        ).read_text()
        self.assertIn("srcs = [],", query_gn_targets)
        self.assertNotIn("glob(", query_gn_targets)

        gn_targets_symlink = (
            self.bazel_paths.workspace
            / "fuchsia_build_generated/gn_targets_dir"
        )
        self.assertEqual(
            gn_targets_symlink.resolve(), query_gn_targets_dir.resolve()
        )

    def _write_rbe_settings(
        self, bazel_enable: bool, bazel_exec_strategy: str
    ) -> None:
        rbe_settings.save(
            self.bazel_paths.ninja_build_dir,
            rbe_settings.fake(
                bazel_enable=bazel_enable,
                bazel_exec_strategy=bazel_exec_strategy,
            ),
        )

    def test_generate_tests_json_passes_rbe_config_to_cqueries(self) -> None:
        self._set_tests(
            host=["//src/host:skip_test"],
            device=["//src/top:top_test", "//src/dev:skip_test"],
        )

        all_rbe_flags = frozenset(
            {
                "--config=_remote_analysis",
                "--config=remote",
                "--config=remote_cache_only",
                "--config=nocache",
            }
        )
        for bazel_enable, strategy in (
            (False, "remote"),
            (True, "remote"),
            (True, "local"),
            (True, "nocache"),
        ):
            with self.subTest(bazel_enable=bazel_enable, strategy=strategy):
                self._write_rbe_settings(bazel_enable, strategy)
                mock_runner = MockCommandRunner()
                _push_mock_results_for_generate_tests_json(mock_runner)

                bazel_tests_utils.generate_tests_json(
                    self.bazel_paths, command_runner=mock_runner
                )

                cquery_cmds = tuple(
                    c for c in mock_runner.commands if " cquery " in c
                )
                self.assertEqual(len(cquery_cmds), 4)

                bazel_rbe_settings = (
                    bazel_action_utils.BazelRbeSettings.create_from_build_dir(
                        self.bazel_paths.ninja_build_dir
                    )
                )
                expected_flags = bazel_rbe_settings.analysis_config_args

                for cmd in cquery_cmds:
                    cmd_args = shlex.split(cmd)
                    for flag in expected_flags:
                        self.assertIn(flag, cmd_args)
                    for flag in all_rbe_flags - set(expected_flags):
                        self.assertNotIn(flag, cmd_args)

    def test_discover_tests_passes_rbe_config_to_cqueries(self) -> None:
        self._write_rbe_settings(True, "remote")
        mock_runner = self._discover_tests_runner(
            query_stdout="host_test rule //src/host:host_test\n"
            "fx_test rule //src/device:device_test\n",
            host_stdout=json.dumps(
                {
                    "label": "@@//src/host:host_test",
                    "launcher_execroot_path": "bin/host_test",
                    "runtime_deps_json_execroot_path": "bin/host_test.json",
                    "os": "linux",
                    "cpu": "x86_64",
                    "list_cases_argument": "",
                }
            ),
            device_stdout=json.dumps(
                {
                    "label": "@@//src/device:device_test",
                    "package_manifest_execroot_path": "bazel-out/device/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "x64",
                    "test_components": (
                        {
                            "component_name": "device_test",
                            "package_url": "fuchsia-pkg://fuchsia.com/device-test#meta/device_test.cm",
                        },
                    ),
                }
            ),
        )

        bazel_tests_utils.discover_tests(
            self.bazel_paths,
            ["//src/host:host_test", "//src/device:device_test"],
            command_runner=mock_runner,
        )

        cquery_cmds = tuple(c for c in mock_runner.commands if " cquery " in c)
        query_cmds = tuple(c for c in mock_runner.commands if " query " in c)
        self.assertEqual(len(cquery_cmds), 2)
        self.assertEqual(len(query_cmds), 1)
        for cmd in cquery_cmds:
            cmd_args = shlex.split(cmd)
            self.assertIn("--config=_remote_analysis", cmd_args)
            self.assertNotIn("--config=remote", cmd_args)
        for cmd in query_cmds:
            cmd_args = shlex.split(cmd)
            self.assertNotIn("--config=_remote_analysis", cmd_args)
            self.assertNotIn("--config=remote", cmd_args)


def _host_cquery_line(label: str) -> str:
    name = label.rsplit(":", 1)[-1]
    return json.dumps(
        {
            "label": label,
            "launcher_execroot_path": f"bin/{name}",
            "runtime_deps_json_execroot_path": f"bin/{name}.runtime_deps.json",
            "os": "linux",
            "cpu": "x64",
            "list_cases_argument": "",
        }
    )


def _device_cquery_line(label: str) -> str:
    name = label.rsplit(":", 1)[-1]
    return json.dumps(
        {
            "label": label,
            "package_manifest_execroot_path": f"bazel-out/{name}/package_manifest.json",
            "os": "fuchsia",
            "cpu": "x64",
            "test_components": [
                {
                    "component_name": name,
                    "package_url": f"fuchsia-pkg://fuchsia.com/{name}#meta/{name}.cm",
                }
            ],
        }
    )


def _query_output(
    *rules: str,
    manual: Sequence[str] = (),
    needs_assembly: Sequence[str] = (),
    e2e: Sequence[str] = (),
    source_files: Sequence[str] = (),
) -> str:
    """Fake `bazel query --output=streamed_jsonproto` output.

    Args:
        rules: Rules, as "<kind> <label>".
        manual: Labels of rules tagged "manual".
        needs_assembly: Labels of rules tagged "fuchsia:needs_assembly".
        e2e: Labels of rules tagged "fuchsia:e2e".
        source_files: Labels of source files, e.g. from `buildfiles()`.
    """
    lines = [
        json.dumps({"type": "SOURCE_FILE", "sourceFile": {"name": label}})
        for label in source_files
    ]
    for rule in rules:
        kind, label = rule.split()
        tags: dict[str, object] = {"name": "tags", "type": "STRING_LIST"}
        tag_values: list[str] = []
        if label in manual:
            tag_values.append("manual")
        if label in needs_assembly:
            tag_values.append("fuchsia:needs_assembly")
        if label in e2e:
            tag_values.append("fuchsia:e2e")
        if tag_values:
            tags["stringListValue"] = tag_values
        lines.append(
            json.dumps(
                {
                    "type": "RULE",
                    "rule": {
                        "name": label,
                        "ruleClass": kind,
                        "attribute": [tags],
                    },
                }
            )
        )
    return "\n".join(lines)


class _QueryCapturingRunner(MockCommandRunner):
    """Records the contents of each `--query_file` before it's deleted."""

    def __init__(self) -> None:
        super().__init__()
        self.queries: list[str] = []

    def run_command_internal(
        self, cmd_args: Sequence[build_utils.FilePath], **kwargs: object
    ) -> build_utils.CommandResult:
        for arg in map(str, cmd_args):
            if arg.startswith("--query_file="):
                self.queries.append(
                    Path(arg.removeprefix("--query_file=")).read_text()
                )
        return super().run_command_internal(cmd_args, **kwargs)


class BazelTestDiscoveryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        fuchsia_dir = Path(self._td.name) / "fuchsia"
        fuchsia_dir.mkdir()
        (fuchsia_dir / ".jiri_manifest").write_text("")
        self.build_dir = fuchsia_dir / "out" / "build_dir"
        self.build_dir.mkdir(parents=True)
        BazelPaths.write_topdir_config_for_test(fuchsia_dir, "gen/build/bazel")
        self.bazel_paths = BazelPaths(fuchsia_dir, self.build_dir)
        self.bazel_paths.launcher.parent.mkdir(parents=True, exist_ok=True)
        self.bazel_paths.launcher.write_text("#!/bin/bash\nexit 0")
        self.bazel_paths.execroot.mkdir(parents=True, exist_ok=True)
        (self.build_dir / "target_tests.gn_targets_manifest.json").write_text(
            "[]"
        )
        (self.build_dir / "bazel_target_infos.json").write_text(
            json.dumps(
                [
                    {
                        "bazel_target": "//build/bazel/target_tests:target_tests_stamp",
                        "gn_targets_manifest": "target_tests.gn_targets_manifest.json",
                    }
                ]
            )
        )
        self._write_suites([], [])

    def tearDown(self) -> None:
        self._td.cleanup()

    def _write_suites(
        self,
        ungrouped: Sequence[tuple[str, Sequence[str]]],
        built: Sequence[tuple[str, Sequence[str]]],
        exclude_tests: Mapping[str, Sequence[str]] | None = None,
        test_kinds: Mapping[str, Sequence[str]] | None = None,
    ) -> None:
        """Write `bazel_test_suite()` metadata.

        Args:
            ungrouped: (GN label, tests) pairs for ungrouped_bazel_tests.json.
            built: (GN label, tests) pairs for bazel_tests_to_build.json.
            exclude_tests: The `exclude_tests` of each GN label.
            test_kinds: Optional `test_kinds` filter of each GN label.
        """
        for filename, suites in (
            ("ungrouped_bazel_tests.json", ungrouped),
            ("bazel_tests_to_build.json", built),
        ):
            entries = []
            for gn_label, tests in suites:
                entry = {
                    "gn_label": gn_label,
                    "tests": tests,
                    "exclude_tests": (
                        exclude_tests.get(gn_label, ())
                        if exclude_tests is not None
                        else ()
                    ),
                }
                if test_kinds is not None and gn_label in test_kinds:
                    entry["test_kinds"] = test_kinds[gn_label]
                entries.append(entry)
            (self.build_dir / filename).write_text(json.dumps(entries))

    def _generate(
        self, runner: MockCommandRunner
    ) -> bazel_tests_utils.BazelTestsJson:
        return bazel_tests_utils.generate_tests_json(
            self.bazel_paths, command_runner=runner
        )

    def test_routes_tests_by_kind(self) -> None:
        area_tests = ["//src/area/...", "//other:t"]
        self._write_suites(
            ungrouped=[("//src/area:bazel_tests", area_tests)],
            built=[
                ("//src/area:bazel_tests", area_tests),
                # Behind a `tests_barrier`, e.g. in a product_bundle_test_group().
                ("//src/barriered:bazel_tests", ["//src/barriered/..."]),
            ],
            exclude_tests={"//src/area:bazel_tests": ["//src/area/flaky/..."]},
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/area:host",
                "fx_test @@//src/area/sub:device",
                "host_test @@//src/area/flaky:host",
                # Only matched by a pattern, so it's ignored.
                "test_suite @@//src/area:tests",
                "host_test @@//other:t",
                "fx_test @@//src/barriered:device",
                "host_test @@//src/barriered:host",
            )
        )
        runner.push_result(
            stdout="\n".join(
                _host_cquery_line(label)
                for label in (
                    "@@//src/area:host",
                    "@@//other:t",
                    "@@//src/barriered:host",
                )
            )
        )
        runner.push_result(
            stdout="\n".join(
                _device_cquery_line(label)
                for label in (
                    "@@//src/area/sub:device",
                    "@@//src/barriered:device",
                )
            )
        )

        tests = self._generate(runner).tests

        query, host_cquery, device_cquery = runner.queries
        self.assertIn("--output=streamed_jsonproto", runner.commands[0])
        self.assertNotIn("--keep_going", runner.commands[0])
        self.assertIn(
            'kind("^(host_test|fx_test|fx_bootfs_test|test_suite) rule$", set(//other:t '
            "//src/area/... //src/area/flaky/... //src/barriered/...))",
            query,
        )
        self.assertIn("--config=host", runner.commands[1])
        self.assertEqual(
            host_cquery, "set(//other:t //src/area:host //src/barriered:host)"
        )
        self.assertIn("--config=fuchsia_platform", runner.commands[2])
        self.assertEqual(
            device_cquery, "set(//src/area/sub:device //src/barriered:device)"
        )
        self.assertEqual(
            (self.build_dir / "bazel_host_test_targets.txt").read_text(),
            "//other:t\n//src/area:host\n//src/barriered:host\n",
        )
        self.assertEqual(
            (
                self.build_dir / "bazel_assembly_host_test_targets.txt"
            ).read_text(),
            "",
        )
        self.assertEqual(
            (self.build_dir / "bazel_target_test_targets.txt").read_text(),
            "//src/area/sub:device\n//src/barriered:device\n",
        )
        # Host tests behind a `tests_barrier` still run, but barriered device
        # tests are only built.
        self.assertEqual(
            [t["test"]["label"] for t in tests],
            [
                "@@//src/area:host",
                "@@//other:t",
                "@@//src/barriered:host",
                "@@//src/area/sub:device",
            ],
        )

    def test_routes_needs_assembly_tests_to_assembly_host_targets_file(
        self,
    ) -> None:
        (
            self.build_dir / "assembly_host_tests.gn_targets_manifest.json"
        ).write_text("[]")
        (self.build_dir / "bazel_target_infos.json").write_text(
            json.dumps(
                [
                    {
                        "bazel_target": "//build/bazel/target_tests:target_tests_stamp",
                        "gn_targets_manifest": "target_tests.gn_targets_manifest.json",
                    },
                    {
                        "bazel_target": "//build/bazel/assembly_host_tests:assembly_host_tests_stamp",
                        "gn_targets_manifest": "assembly_host_tests.gn_targets_manifest.json",
                    },
                ]
            )
        )
        self._write_suites(
            ungrouped=[("//src/area:bazel_tests", ["//src/area/..."])],
            built=[("//src/area:bazel_tests", ["//src/area/..."])],
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/area:host",
                "host_test @@//src/area:e2e",
                needs_assembly=("@@//src/area:e2e",),
            )
        )
        runner.push_result(
            stdout="\n".join(
                _host_cquery_line(label)
                for label in ("@@//src/area:host", "@@//src/area:e2e")
            )
        )

        tests = self._generate(runner).tests
        self.assertEqual(
            (self.build_dir / "bazel_host_test_targets.txt").read_text(),
            "//src/area:host\n",
        )
        self.assertEqual(
            (
                self.build_dir / "bazel_assembly_host_test_targets.txt"
            ).read_text(),
            "//src/area:e2e\n",
        )
        self.assertEqual(
            [t["test"]["label"] for t in tests],
            ["@@//src/area:host", "@@//src/area:e2e"],
        )

    def test_needs_assembly_tests_fail_when_assembly_host_tests_action_absent(
        self,
    ) -> None:
        self._write_suites(
            ungrouped=[("//src/area:bazel_tests", ["//src/area/..."])],
            built=[("//src/area:bazel_tests", ["//src/area/..."])],
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/area:e2e",
                needs_assembly=("@@//src/area:e2e",),
            )
        )

        with self.assertRaisesRegex(RuntimeError, r"need Fuchsia assembly"):
            self._generate(runner)
        # It fails before `cquery`, which would hit missing @gn_targets.
        self.assertEqual(len(runner.commands), 1)

    def test_product_bundle_groups(self) -> None:
        area = ("//area:bazel_tests", ["//area/..."])
        # GN finds `area` by walking each group's `target_tests` or
        # `host_tests`, and also in `bazel_tests_to_build.json`, which doesn't
        # stop at the groups' `tests_barrier`.
        self._write_suites(ungrouped=[], built=[area])
        (self.build_dir / "area.json").write_text(
            json.dumps([{"gn_label": area[0], "tests": area[1]}])
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test //area:host",
                "fx_test //area:device",
            )
        )
        runner.push_result(
            stdout="\n".join(
                _host_cquery_line(label) for label in ("//area:host",)
            )
        )
        runner.push_result(
            stdout="\n".join(
                _device_cquery_line(label) for label in ("//area:device",)
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=runner,
            product_bundle_groups=(
                bazel_tests_utils.ProductBundleGroupBazelInputs(
                    target_tests_file=self.build_dir / "area.json"
                ),
                bazel_tests_utils.ProductBundleGroupBazelInputs(
                    host_tests_file=self.build_dir / "area.json"
                ),
            ),
        )

        self.assertSequenceEqual(
            [
                [t["test"]["label"] for t in tests]
                for tests in result.product_bundle_tests
            ],
            [
                ["//area:device"],
                ["//area:host"],
            ],
        )
        # Host tests that a group claims only run through that group. Device
        # tests in groups never run outside them.
        self.assertSequenceEqual(result.tests, [])
        self.assertEqual(
            (self.build_dir / "bazel_host_test_targets.txt").read_text(),
            "//area:host\n",
        )

    def test_claimed_host_test_also_found_outside_groups_runs(self) -> None:
        suite = ("//area:bazel_tests", ["//area/..."])
        self._write_suites(ungrouped=[suite], built=[suite])
        (self.build_dir / "area.json").write_text(
            json.dumps([{"gn_label": suite[0], "tests": suite[1]}])
        )
        runner = MockCommandRunner()
        runner.push_result(stdout=_query_output("host_test //area:host"))
        runner.push_result(
            stdout=json.dumps(
                {
                    **json.loads(_host_cquery_line("//area:host")),
                    # e.g. a select()ed alias.
                    "label": "//area:alias",
                    "target_label": "//area:host",
                }
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=runner,
            product_bundle_groups=(
                bazel_tests_utils.ProductBundleGroupBazelInputs(
                    host_tests_file=self.build_dir / "area.json"
                ),
            ),
        )

        self.assertSequenceEqual(
            [t["test"]["label"] for t in result.tests], ["//area:alias"]
        )
        self.assertSequenceEqual(
            [t["test"]["label"] for t in result.product_bundle_tests[0]],
            ["//area:alias"],
        )

    def test_e2e_host_tests_are_routed_like_device_tests(self) -> None:
        ungrouped = ("//u:bazel_tests", ["//u/..."])
        # In a group's `target_tests`.
        target = ("//t:bazel_tests", ["//t/..."])
        # In a group's `target_tests`, but not in bazel_tests_to_build.json,
        # e.g. if GN reaches the group outside the Bazel test suite roots.
        target_only = ("//o:bazel_tests", ["//o/..."])
        # In a group's `host_tests`.
        host = ("//h:bazel_tests", ["//h/..."])
        # Only behind a `tests_barrier`, e.g. in
        # //bundles/buildbot/fuchsia:additional_build_targets.
        barriered = ("//b:bazel_tests", ["//b/..."])
        all_suites = (ungrouped, target, target_only, host, barriered)
        self._write_suites(
            ungrouped=[ungrouped],
            built=[ungrouped, target, host, barriered],
            test_kinds={
                gn_label: ("host", "e2e") for gn_label, _ in all_suites
            },
        )
        # Also in a group's `target_tests`, so it's grouped and ungrouped.
        for name, suites in (
            ("target", (target, target_only, ungrouped)),
            ("host", (host,)),
        ):
            (self.build_dir / f"{name}.json").write_text(
                json.dumps(
                    [
                        {
                            "gn_label": gn_label,
                            "tests": tests,
                            "test_kinds": ["host", "e2e"],
                        }
                        for gn_label, tests in suites
                    ]
                )
            )
        labels = [
            f"//{pkg}:{name}" for pkg in "bhotu" for name in ("e2e", "host")
        ]
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                *(f"host_test {label}" for label in labels),
                e2e=[label for label in labels if label.endswith(":e2e")],
            )
        )
        runner.push_result(
            stdout="\n".join(
                json.dumps(
                    {
                        **json.loads(_host_cquery_line(label)),
                        "environments": [
                            {"dimensions": {"device_type": "QEMU"}}
                        ],
                        "expects_ssh": True,
                    }
                )
                if label.endswith(":e2e")
                else _host_cquery_line(label)
                for label in labels
            )
        )

        result = bazel_tests_utils.generate_tests_json(
            self.bazel_paths,
            command_runner=runner,
            product_bundle_groups=(
                bazel_tests_utils.ProductBundleGroupBazelInputs(
                    target_tests_file=self.build_dir / "target.json",
                    host_tests_file=self.build_dir / "host.json",
                ),
            ),
        )

        # E2E host tests are only ungrouped if they're found outside every
        # `tests_barrier`, but other host tests run if they're built, unless
        # a group's `host_tests` claims them.
        self.assertCountEqual(
            [t["test"]["label"] for t in result.tests],
            ["//b:host", "//t:host", "//u:e2e", "//u:host"],
        )
        # A group's `target_tests` claims E2E host tests, like device tests,
        # and its `host_tests` claims all host tests.
        self.assertCountEqual(
            [t["test"]["label"] for t in result.product_bundle_tests[0]],
            ["//h:e2e", "//h:host", "//o:e2e", "//t:e2e", "//u:e2e"],
        )
        # The host cquery tells E2E host tests apart, so every host test in a
        # group's `target_tests` is built.
        self.assertEqual(
            (self.build_dir / "bazel_host_test_targets.txt").read_text(),
            "".join(f"{label}\n" for label in labels),
        )

    def test_patterns_skip_manual_tests(self) -> None:
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test //src/area:t",
                "host_test //src/area/hw:manual_test",
                manual=["//src/area/hw:manual_test"],
            )
        )

        discovered = bazel_tests_utils._discover_tests(
            build_utils.BazelLauncher(self.bazel_paths.launcher, runner=runner),
            [
                bazel_tests_utils._GNBazelTestSuite(
                    "//src/area:bazel_tests", ("//src/area/...",)
                ),
                # Listing a manual test that another suite's pattern covers
                # mustn't add it to that suite.
                bazel_tests_utils._GNBazelTestSuite(
                    "//src/hw:bazel_tests", ("//src/area/hw:manual_test",)
                ),
            ],
        )

        self.assertEqual(
            tuple(discovered.tests_by_suite.values()),
            (("//src/area:t",), ("//src/area/hw:manual_test",)),
        )

    def test_fails_on_exclusion_without_tests(self) -> None:
        self._write_suites(
            ungrouped=[],
            built=[("//src/foo:bazel_tests", ["//src/foo/..."])],
            exclude_tests={"//src/foo:bazel_tests": ["//src/foo:typo"]},
        )
        runner = MockCommandRunner()
        runner.push_result(stdout=_query_output("host_test //src/foo:t"))
        with self.assertRaisesRegex(
            RuntimeError,
            r"^Excluded Bazel test pattern '//src/foo:typo' in "
            r"//src/foo:bazel_tests matched none of the suite's tests\.$",
        ):
            self._generate(runner)

    def test_tracks_build_files_under_patterns(self) -> None:
        self._write_suites(
            ungrouped=[],
            built=[
                (
                    "//src:bazel_tests",
                    ["//src/area/...", "//other:t", "//:root_test"],
                )
            ],
            exclude_tests={
                "//src:bazel_tests": [
                    "//src/area/vendored/...",
                    "//src/area/hw:t",
                ]
            },
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test //src/area/tests:t",
                "host_test //src/area/hw:t",
                "host_test //src/area/hw:u",
                "host_test //src/area/vendored:t",
                "host_test //other:t",
                "host_test //:root_test",
                source_files=(
                    # The workspace's top-level BUILD.bazel is a symlink.
                    "//:BUILD.bazel",
                    # A package with no tests yet still needs to be tracked,
                    # so that adding one regenerates tests.json.
                    "//src/area/lib:BUILD.bazel",
                    "//src/area/tests:BUILD.bazel",
                    # Only one test is excluded here, so the package is still
                    # covered.
                    "//src/area/hw:BUILD",
                    "//other:BUILD.bazel",
                    # Loaded .bzl files, the BUILD files of their packages
                    # outside the patterns, excluded packages and external
                    # repositories aren't tracked.
                    "//src/area/lib:defs.bzl",
                    "//build/bazel/rules:BUILD.bazel",
                    "//src/area/vendored:BUILD.bazel",
                    "@rules_cc//cc:BUILD",
                ),
            )
        )
        runner.push_result(
            stdout="\n".join(
                _host_cquery_line(label)
                for label in (
                    "//:root_test",
                    "//other:t",
                    "//src/area/hw:u",
                    "//src/area/tests:t",
                )
            )
        )

        inputs = self._generate(runner).inputs

        self.assertIn(
            " + buildfiles(set(//:root_test //other:t //src/area/...:*))",
            runner.queries[0],
        )
        fuchsia_dir = self.bazel_paths.fuchsia_dir
        self.assertEqual(
            {p for p in inputs if p.is_relative_to(fuchsia_dir)},
            {
                fuchsia_dir / "build/bazel/toplevel.BUILD.bazel",
                fuchsia_dir / "src/area/lib/BUILD.bazel",
                fuchsia_dir / "src/area/tests/BUILD.bazel",
                fuchsia_dir / "src/area/hw/BUILD",
                fuchsia_dir / "other/BUILD.bazel",
            },
        )

    def test_fails_on_exclusion_outside_tests(self) -> None:
        # A test that `tests` doesn't run can't be excluded, so that a stale
        # exclusion fails like a stale `tests` entry.
        for excluded in ("//src/other:t", "//src/foo:manual_test"):
            with self.subTest(excluded=excluded):
                self._write_suites(
                    ungrouped=[],
                    built=[("//src/foo:bazel_tests", ["//src/foo/..."])],
                    exclude_tests={"//src/foo:bazel_tests": [excluded]},
                )
                runner = MockCommandRunner()
                runner.push_result(
                    stdout=_query_output(
                        "host_test //src/foo:t",
                        "host_test //src/foo:manual_test",
                        "host_test //src/other:t",
                        manual=["//src/foo:manual_test"],
                    )
                )
                with self.assertRaisesRegex(
                    RuntimeError,
                    rf"^Excluded Bazel test pattern '{re.escape(excluded)}' "
                    r"in //src/foo:bazel_tests matched none of the suite's "
                    r"tests\.$",
                ):
                    self._generate(runner)

    def test_rejects_excluded_test_suite_label(self) -> None:
        self._write_suites(
            ungrouped=[],
            built=[("//src/foo:bazel_tests", ["//src/foo/..."])],
            exclude_tests={"//src/foo:bazel_tests": ["//src/foo:tests"]},
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test //src/foo:t", "test_suite @@//src/foo:tests"
            )
        )
        with self.assertRaisesRegex(
            RuntimeError,
            r"^//src/foo:tests \(listed by //src/foo:bazel_tests\) is a "
            r"test_suite\(\)",
        ):
            self._generate(runner)

    def test_rejects_test_suite_label(self) -> None:
        self._write_suites(
            ungrouped=[], built=[("//src/foo:bazel_tests", ["//src/foo:tests"])]
        )
        runner = MockCommandRunner()
        runner.push_result(stdout=_query_output("test_suite @@//src/foo:tests"))
        with self.assertRaisesRegex(
            RuntimeError,
            r"^//src/foo:tests \(listed by //src/foo:bazel_tests\) is a "
            r"test_suite\(\); list //src/foo/\.\.\. or the individual tests "
            r"instead\.$",
        ):
            self._generate(runner)

    def test_fails_on_pattern_without_tests(self) -> None:
        self._write_suites(
            ungrouped=[],
            built=[
                ("//src/foo:bazel_tests", ["//src/foo/...", "//src/bar/..."])
            ],
        )
        runner = MockCommandRunner()
        runner.push_result(stdout=_query_output("host_test //src/foo:t"))
        with self.assertRaisesRegex(
            RuntimeError,
            r"^Bazel test pattern '//src/bar/\.\.\.' in //src/foo:bazel_tests "
            r"matched no tests\.$",
        ):
            self._generate(runner)

    def test_query_failure_fails_fx_gen(self) -> None:
        self._write_suites(
            ungrouped=[], built=[("//src/foo:bazel_tests", ["//src/foo/..."])]
        )
        runner = MockCommandRunner()
        runner.push_result(returncode=1, stderr="ERROR: bad BUILD file")
        with self.assertRaisesRegex(RuntimeError, "ERROR: bad BUILD file"):
            self._generate(runner)

    def test_rejects_unsupported_patterns(self) -> None:
        for pattern in (
            "//src/foo",
            "//src/foo:all",
            "//src/foo:*",
            "//src/foo/...:t",
            "src/foo/...",
            "@repo//foo/...",
            "-//src/foo/...",
        ):
            with self.subTest(pattern=pattern):
                self._write_suites(
                    ungrouped=[],
                    built=[
                        ("//src/foo:bazel_tests", ["//src/foo/...", pattern])
                    ],
                )
                with self.assertRaisesRegex(
                    RuntimeError, "Unsupported Bazel test pattern"
                ):
                    self._generate(MockCommandRunner())

    def test_incompatible_discovered_tests_are_not_built(self) -> None:
        self._write_suites(
            ungrouped=[],
            built=[("//src/area:bazel_tests", ["//src/area/..."])],
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test //src/area:t", "host_test //src/area:incompatible"
            )
        )
        runner.push_result(
            stdout="\n".join(
                (
                    _host_cquery_line("@@//src/area:t"),
                    json.dumps(
                        {
                            "incompatible": True,
                            "label": "@@//src/area:incompatible",
                        }
                    ),
                )
            )
        )
        runner.push_result(
            stdout=json.dumps(
                {
                    "results": (
                        _make_jsonproto_rule(
                            "//src/area:incompatible",
                            "host_test",
                            ("@platforms//:incompatible",),
                        ),
                    )
                }
            )
        )

        self._generate(runner)

        # `bazel build` would fail on the incompatible test.
        self.assertEqual(
            (self.build_dir / "bazel_host_test_targets.txt").read_text(),
            "//src/area:t\n",
        )

    def test_filters_by_test_kinds(self):
        area_query = _query_output(
            "host_test @@//src/area:host",
            "fx_test @@//src/area:device",
            "fx_bootfs_test @@//src/area:bootfs",
        )
        bootfs_line = json.dumps(
            {
                "label": "@@//src/area:bootfs",
                "build_rule": "bootfs_test",
                "test_path": "/boot/test/bootfs",
                "os": "fuchsia",
                "cpu": "x64",
                "unstripped_binary_execroot_paths": [],
            }
        )
        all_device_lines = (
            _device_cquery_line("@@//src/area:device"),
            bootfs_line,
        )
        cases = (
            (("host", "host"), ("//src/area:host",), ()),
            (("device",), (), ("//src/area:device",)),
            (("bootfs",), (), ("//src/area:bootfs",)),
            (("device", "host"), ("//src/area:host",), ("//src/area:device",)),
        )
        for kinds, expected_host, expected_device in cases:
            with self.subTest(kinds=kinds):
                self._write_suites(
                    ungrouped=(
                        ("//src/area:bazel_tests", ("//src/area/...",)),
                    ),
                    built=(("//src/area:bazel_tests", ("//src/area/...",)),),
                    test_kinds={"//src/area:bazel_tests": kinds},
                )
                runner = _QueryCapturingRunner()
                runner.push_result(stdout=area_query)
                if expected_host:
                    runner.push_result(
                        stdout=_host_cquery_line("@@//src/area:host")
                    )
                if expected_device:
                    # Include both device and bootfs cquery records so any leak
                    # between device and bootfs targets fails assertions.
                    runner.push_result(stdout="\n".join(all_device_lines))

                tests = self._generate(runner).tests

                self.assertEqual(
                    (
                        self.build_dir / "bazel_host_test_targets.txt"
                    ).read_text(),
                    "".join(f"{t}\n" for t in expected_host),
                )
                self.assertEqual(
                    (
                        self.build_dir / "bazel_target_test_targets.txt"
                    ).read_text(),
                    "".join(f"{t}\n" for t in expected_device),
                )
                expected_cqueries = tuple(
                    f"set({' '.join(targets)})"
                    for targets in (expected_host, expected_device)
                    if targets
                )
                self.assertSequenceEqual(runner.queries[1:], expected_cqueries)
                self.assertSequenceEqual(
                    tuple(t["test"]["label"] for t in tests),
                    tuple(f"@@{t}" for t in (*expected_host, *expected_device)),
                )

    def test_test_kinds_rejects_filtered_exclusions_and_empty_matches(self):
        self._write_suites(
            ungrouped=(),
            built=(("//src/foo:bazel_tests", ("//src/foo/...",)),),
            exclude_tests={"//src/foo:bazel_tests": ("//src/foo:device",)},
            test_kinds={"//src/foo:bazel_tests": ("host",)},
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/foo:host",
                "fx_test @@//src/foo:device",
            )
        )
        with self.assertRaisesRegex(
            RuntimeError,
            r"^Excluded Bazel test pattern '//src/foo:device' in "
            r"//src/foo:bazel_tests for test_kinds \[host\] matched none of "
            r"the suite's tests\.$",
        ):
            self._generate(runner)

        self._write_suites(
            ungrouped=(),
            built=(("//src/foo:bazel_tests", ("//src/foo/...",)),),
            test_kinds={"//src/foo:bazel_tests": ("host",)},
        )
        runner = MockCommandRunner()
        runner.push_result(stdout=_query_output("fx_test @@//src/foo:device"))
        with self.assertRaisesRegex(
            RuntimeError,
            r"^Bazel test pattern '//src/foo/\.\.\.' in "
            r"//src/foo:bazel_tests for test_kinds \[host\] matched no tests\.$",
        ):
            self._generate(runner)

    def test_rejects_invalid_test_kinds(self):
        cases = (
            ((), r"must not be empty"),
            (("unknown",), r"Invalid test_kind 'unknown'"),
        )
        for kinds, error in cases:
            with self.subTest(kinds=kinds):
                self._write_suites(
                    ungrouped=(),
                    built=(("//src/foo:bazel_tests", ("//src/foo/...",)),),
                    test_kinds={"//src/foo:bazel_tests": kinds},
                )
                with self.assertRaisesRegex(RuntimeError, error):
                    self._generate(MockCommandRunner())

    def test_e2e_tests_excluded_by_default_and_selected_with_e2e_kind(self):
        # Default test_kinds skips `fuchsia:e2e` tests without needing
        # `exclude_tests`.
        self._write_suites(
            ungrouped=(("//src/area:bazel_tests", ("//src/area/...",)),),
            built=(("//src/area:bazel_tests", ("//src/area/...",)),),
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/area:host",
                "host_test @@//src/area:mobly_e2e",
                e2e=("@@//src/area:mobly_e2e",),
            )
        )
        runner.push_result(stdout=_host_cquery_line("@@//src/area:host"))
        tests = self._generate(runner).tests
        self.assertSequenceEqual(
            [t["test"]["label"] for t in tests], ["@@//src/area:host"]
        )

        # A pattern matching only E2E tests under default test_kinds fails
        # with a hint pointing to `"e2e"` in `test_kinds`.
        self._write_suites(
            ungrouped=(),
            built=(("//src/e2e:bazel_tests", ("//src/e2e/...",)),),
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/e2e:mobly_e2e",
                e2e=("@@//src/e2e:mobly_e2e",),
            )
        )
        with self.assertRaisesRegex(
            RuntimeError,
            r'matched no tests \(E2E tests require "e2e" in test_kinds\)\.$',
        ):
            self._generate(runner)

        # When `exclude_tests` is what emptied a pattern, don't emit the E2E
        # hint even if an E2E test also exists under the pattern.
        self._write_suites(
            ungrouped=(),
            built=(("//src/e2e:bazel_tests", ("//src/e2e/...",)),),
            exclude_tests={"//src/e2e:bazel_tests": ("//src/e2e:host",)},
        )
        runner = MockCommandRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/e2e:host",
                "host_test @@//src/e2e:mobly_e2e",
                e2e=("@@//src/e2e:mobly_e2e",),
            )
        )
        with self.assertRaisesRegex(
            RuntimeError,
            r"^Bazel test pattern '//src/e2e/\.\.\.' in "
            r"//src/e2e:bazel_tests matched no tests\.$",
        ):
            self._generate(runner)

        # Explicit `test_kinds = ["e2e"]` selects only E2E tests.
        self._write_suites(
            ungrouped=(("//src/area:e2e_tests", ("//src/area/...",)),),
            built=(("//src/area:e2e_tests", ("//src/area/...",)),),
            test_kinds={"//src/area:e2e_tests": ("e2e",)},
        )
        runner = _QueryCapturingRunner()
        runner.push_result(
            stdout=_query_output(
                "host_test @@//src/area:host",
                "host_test @@//src/area:mobly_e2e",
                e2e=("@@//src/area:mobly_e2e",),
            )
        )
        runner.push_result(
            stdout=json.dumps(
                {
                    **json.loads(_host_cquery_line("@@//src/area:mobly_e2e")),
                    "environments": [{"dimensions": {"device_type": "QEMU"}}],
                    "expects_ssh": True,
                }
            )
        )
        tests = self._generate(runner).tests
        self.assertSequenceEqual(
            [t["test"]["label"] for t in tests], ["@@//src/area:mobly_e2e"]
        )

    def test_recursive_patterns_covering(self) -> None:
        self.assertSequenceEqual(
            bazel_tests_utils._recursive_patterns_covering("//foo/bar"),
            ["//...", "//foo/...", "//foo/bar/..."],
        )
        self.assertSequenceEqual(
            bazel_tests_utils._recursive_patterns_covering("//"), ["//..."]
        )

    def test_set_expr_quotes_labels(self) -> None:
        # '+' would be parsed as the union operator, and the query lexer has
        # no escapes, so labels with ' must use double quotes.
        self.assertEqual(
            bazel_tests_utils._set_expr(
                ["//a:plain", "//a:c++_test", "//a:it's_test"]
            ),
            "set(//a:plain '//a:c++_test' \"//a:it's_test\")",
        )
        with self.assertRaisesRegex(RuntimeError, "contains both"):
            bazel_tests_utils._set_expr(['//a:it\'s_"bad"'])


class FuchsiaTestInfoCqueryTest(unittest.TestCase):
    """Checks that FuchsiaTestInfo.cquery only reads declared provider fields.

    Reading an undeclared field makes `bazel cquery` skip the target while
    still exiting 0. Bazel doesn't allow load() in cquery formatter files, so
    the formatter can't be exercised against the real provider at build time;
    compare the field names textually instead. The provider's `init` already
    guarantees that every declared field is set.

    This is admittedly a hack: it regex-matches source text rather than
    parsing Starlark, so it only sees direct `test_info.<field>` reads. It
    misses aliases (`info = test_info; info.foo`), `getattr()` calls, and
    fields of the nested `test_components` structs, and it depends on the
    formatting of `_FUCHSIA_TEST_INFO_FIELDS`. The cquery stderr check in
    `bazel_tests_utils._check_starlark_cquery_result()` is the backstop for
    anything this test can't see.
    """

    def test_cquery_reads_only_declared_fields(self) -> None:
        fx_test_bzl = (_SCRIPT_DIR / "../rules/testing/fx_test.bzl").read_text()
        fields_block = re.search(
            r"^_FUCHSIA_TEST_INFO_FIELDS = \{\n(.*?)^\}",
            fx_test_bzl,
            re.MULTILINE | re.DOTALL,
        )
        assert fields_block, "_FUCHSIA_TEST_INFO_FIELDS not found"
        declared = set(
            re.findall(r'^    "(\w+)":', fields_block.group(1), re.MULTILINE)
        )
        self.assertIn("test_label", declared)

        cquery = (
            _SCRIPT_DIR / "../starlark/FuchsiaTestInfo.cquery"
        ).read_text()
        read = set(re.findall(r"\btest_info\.(\w+)", cquery))
        self.assertIn("test_label", read)

        self.assertEqual(read - declared, set())


if __name__ == "__main__":
    unittest.main()
