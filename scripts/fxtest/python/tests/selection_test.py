# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import asyncio
import os
import unittest
from collections.abc import Collection, Mapping, Sequence
from typing import Any
from unittest import mock

import args
import async_utils.command as command
import environment
import event
import execution
import selection
import selection_types
import test_list_file
import tests_json_file
from parameterized import parameterized

_DEVICE_URL = "fuchsia-pkg://fuchsia.com/foo-pkg#meta/bar-test.cm"


def _make_package_test(
    prefix: str,
    package: str,
    component: str,
    *,
    toolchain: str = "//build/toolchain/fuchsia:x64",
    package_url: str | None = None,
) -> test_list_file.Test:
    url = (
        package_url
        if package_url is not None
        else f"fuchsia-pkg://fuchsia.com/{package}#meta/{component}.cm"
    )
    return test_list_file.Test(
        build=tests_json_file.TestEntry(
            test=tests_json_file.TestSection(
                name=url,
                label=f"//{prefix}:{package}({toolchain})",
                os="fuchsia",
                package_url=url,
            )
        ),
    )


def _make_host_test(
    prefix: str,
    name: str,
    *,
    toolchain: str = "//build/toolchain/host:x64",
) -> test_list_file.Test:
    return test_list_file.Test(
        build=tests_json_file.TestEntry(
            test=tests_json_file.TestSection(
                name=f"host_x64/{name}",
                label=f"//{prefix}:{name}({toolchain})",
                os="linux",
                path=f"host_x64/{name}",
            )
        ),
    )


def _ok_cmd_output(stdout: str) -> command.CommandOutput:
    return command.CommandOutput(
        stdout=stdout,
        stderr="",
        return_code=0,
        runtime=0.0,
        wrapper_return_code=None,
    )


class MatchGroupTest(unittest.TestCase):
    """Test creating and printing MatchGroups."""

    def test_parse_empty(self) -> None:
        """Ensure that an empty selection produces no groups."""
        groups = selection._parse_selection_command_line([])
        self.assertEqual(len(groups), 0)

    def assertMatchContents(
        self,
        group: selection_types.MatchGroup,
        names: set[str],
        packages: set[str],
        components: set[str],
    ) -> None:
        self.assertSetEqual(group.names, names)
        self.assertSetEqual(group.packages, packages)
        self.assertSetEqual(group.components, components)

    def test_parse_single(self) -> None:
        """Test parsing and formatting single arguments."""
        name_group = selection._parse_selection_command_line(["name"])
        package_group = selection._parse_selection_command_line(
            ["--package", "name"]
        )
        component_group = selection._parse_selection_command_line(
            ["--component", "name"]
        )

        self.assertMatchContents(name_group[0], {"name"}, set(), set())
        self.assertMatchContents(package_group[0], set(), {"name"}, set())
        self.assertMatchContents(component_group[0], set(), set(), {"name"})

        self.assertEqual(str(name_group[0]), "name")
        self.assertEqual(str(package_group[0]), "--package name")
        self.assertEqual(str(component_group[0]), "--component name")

    def test_parse_and(self) -> None:
        """Test logical AND parsing and formatting."""
        groups = selection._parse_selection_command_line(
            [
                "name",
                "--and",
                "--component",
                "component",
                "--and",
                "--package",
                "package",
            ]
        )
        self.assertEqual(len(groups), 1)

        self.assertMatchContents(
            groups[0], {"name"}, {"package"}, {"component"}
        )
        self.assertEqual(
            str(groups[0]),
            "name --and --package package --and --component component",
        )

    def test_parse_or(self) -> None:
        """Test spreading arguments across multiple MatchGroups."""
        groups = selection._parse_selection_command_line(
            ["name", "--component", "component", "--package", "package"]
        )
        self.assertEqual(len(groups), 3)

        self.assertMatchContents(groups[0], {"name"}, set(), set())
        self.assertMatchContents(groups[1], set(), set(), {"component"})
        self.assertMatchContents(groups[2], set(), {"package"}, set())

    def test_all_together(self) -> None:
        """Test combination of values, ANDs, ORs, and deterministic formatting."""
        groups = selection._parse_selection_command_line(
            [
                "name2",
                "--and",
                "name",
                "--component",
                "component",
                "--and",
                "name3",
                "--package",
                "pkg_b",
                "--and",
                "--package",
                "pkg_a",
                "--and",
                "name4",
            ]
        )
        self.assertEqual(len(groups), 3)

        self.assertMatchContents(groups[0], {"name", "name2"}, set(), set())
        self.assertEqual(str(groups[0]), "name --and name2")
        self.assertMatchContents(groups[1], {"name3"}, set(), {"component"})
        self.assertMatchContents(
            groups[2], {"name4"}, {"pkg_a", "pkg_b"}, set()
        )
        self.assertEqual(
            str(groups[2]),
            "name4 --and --package pkg_a --and --package pkg_b",
        )

    @parameterized.expand(
        [
            ("leading_and", ["--and", "value"]),
            ("double_and", ["value", "--and", "--and"]),
            ("trailing_and", ["value", "--and"]),
            ("missing_component_arg", ["value", "--component"]),
            ("missing_package_arg", ["value", "--package"]),
            ("package_followed_by_and", ["--package", "--and", "value"]),
            (
                "component_followed_by_package",
                ["--component", "--package", "value"],
            ),
        ]
    )
    def test_parse_errors(self, _name: str, cli_args: Sequence[str]) -> None:
        """Test invalid selection command-line operator combinations."""
        with self.assertRaises(selection.SelectionError):
            selection._parse_selection_command_line(cli_args)


class SelectTestsTest(unittest.IsolatedAsyncioTestCase):
    """Tests related to the selection of test entries to execute."""

    def _make_exec_env(self) -> environment.ExecutionEnvironment:
        """Create an execution environment for test."""
        exec_env = environment.ExecutionEnvironment(
            fuchsia_dir="",
            out_dir="",
            test_json_file="",
            disabled_ctf_tests_file="",
            log_file=None,
            test_list_file="",
        )

        # Override the return value when retrieving the command line
        # for the matching script. This will be relative to the test
        # directory which includes dldist as test data under "bin".
        #
        # Note we need to go up two levels because the parent of __file__
        # is the .pyz file path itself.
        cur_path = os.path.dirname(os.path.dirname(__file__))
        dldist_path = os.path.join(cur_path, "bin", "dldist")

        env_patch = mock.patch.object(
            exec_env,
            "fx_cmd_line",
            return_value=[dldist_path],
            autospec=True,
        )
        env_patch.start()
        self.addCleanup(env_patch.stop)

        return exec_env

    async def test_select_all(self) -> None:
        """Test that empty selection selects all mode-matching tests with perfect scores."""
        e2e_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="host_x64/e2e_test",
                    label="//src/e2e:e2e_test(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/e2e_test",
                ),
                environments=[
                    tests_json_file.EnvironmentEntry(
                        dimensions=tests_json_file.DimensionsEntry(
                            device_type="AEMU"
                        )
                    )
                ],
            )
        )
        tests = [
            _make_package_test("src/tests", "foo", "bar"),
            _make_host_test("src/tests2", "baz"),
            e2e_test,
        ]

        exec_env = self._make_exec_env()

        selected = await selection.select_tests(tests, [], exec_env)
        self.assertEqual(len(selected.selected), 3)
        for score in selected.best_score.values():
            self.assertEqual(score, selection.PERFECT_MATCH_DISTANCE)
        self.assertTrue(selected.has_device_test())
        self.assertTrue(selected.needs_package_server())
        self.assertTrue(selected.has_e2e_test())

        host_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.HOST
        )
        self.assertSequenceEqual(
            [t.name() for t in host_selected.selected], ["host_x64/baz"]
        )
        self.assertEqual(
            host_selected.best_score["host_x64/baz"],
            selection.PERFECT_MATCH_DISTANCE,
        )
        self.assertEqual(
            host_selected.best_score[
                "fuchsia-pkg://fuchsia.com/foo#meta/bar.cm"
            ],
            selection.NO_MATCH_DISTANCE,
        )
        self.assertFalse(host_selected.has_device_test())
        self.assertFalse(host_selected.needs_package_server())
        self.assertFalse(host_selected.has_e2e_test())

        device_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.DEVICE
        )
        self.assertSequenceEqual(
            [t.name() for t in device_selected.selected],
            ["fuchsia-pkg://fuchsia.com/foo#meta/bar.cm"],
        )
        self.assertEqual(
            device_selected.best_score[
                "fuchsia-pkg://fuchsia.com/foo#meta/bar.cm"
            ],
            selection.PERFECT_MATCH_DISTANCE,
        )
        self.assertEqual(
            device_selected.best_score["host_x64/baz"],
            selection.NO_MATCH_DISTANCE,
        )
        self.assertTrue(device_selected.has_device_test())
        self.assertFalse(device_selected.has_e2e_test())

        e2e_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.E2E
        )
        self.assertSequenceEqual(
            [t.name() for t in e2e_selected.selected], ["host_x64/e2e_test"]
        )
        self.assertTrue(e2e_selected.has_e2e_test())

    async def test_select_host_and_device_with_pure_device_test_path(
        self,
    ) -> None:
        """Test selection modes and matching across test_pilot, Bazel, E2E, host, and boot tests."""
        pilot_device_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="fuchsia-pkg://fuchsia.com/foo#meta/bar.cm",
                    label="//src/tests:foo(//build/toolchain/fuchsia:x64)",
                    os="linux",
                    package_url="fuchsia-pkg://fuchsia.com/foo#meta/bar.cm",
                    path="obj/src/tests/pilot_wrapper_test.sh",
                ),
                environments=[
                    tests_json_file.EnvironmentEntry(
                        dimensions=tests_json_file.DimensionsEntry(
                            device_type="AEMU"
                        )
                    )
                ],
                expects_ssh=True,
            ),
        )
        shared_pilot_device_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="fuchsia-pkg://fuchsia.com/shared-pkg#meta/shared.cm",
                    label="//src/shared:shared-pkg(//build/toolchain/fuchsia:x64)",
                    os="linux",
                    package_url="fuchsia-pkg://fuchsia.com/shared-pkg#meta/shared.cm",
                    path="host_x64/test-pilot",
                ),
                environments=[
                    tests_json_file.EnvironmentEntry(
                        dimensions=tests_json_file.DimensionsEntry(
                            device_type="AEMU"
                        )
                    )
                ],
                expects_ssh=True,
            ),
        )
        bazel_device_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="fuchsia-pkg://fuchsia.com/bazel-pkg#meta/bazel-comp.cm",
                    label="@@//src/bazel:device_test",
                    os="linux",
                    package_url="fuchsia-pkg://fuchsia.com/bazel-pkg#meta/bazel-comp.cm",
                    path="bazel-out/k8-opt/bin/src/bazel/device_wrapper.sh",
                ),
                environments=[
                    tests_json_file.EnvironmentEntry(
                        dimensions=tests_json_file.DimensionsEntry(
                            device_type="AEMU"
                        )
                    )
                ],
            ),
        )
        bazel_host_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="//src/bazel:host_unit_test",
                    label="@@//src/bazel:host_unit_test",
                    os="linux",
                    path="bazel-out/k8-opt/bin/src/bazel/host_unit_test",
                ),
            ),
        )
        e2e_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="host_x64/my_e2e_test",
                    label="//src/e2e:my_e2e_test(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/my_e2e_test",
                ),
                environments=[
                    tests_json_file.EnvironmentEntry(
                        dimensions=tests_json_file.DimensionsEntry(
                            device_type="AEMU"
                        )
                    )
                ],
            ),
        )
        boot_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="host_x64/my_boot_test",
                    label="//src/boot:my_boot_test(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/my_boot_test",
                ),
                is_boot_test=True,
            ),
        )
        gn_host_test = _make_host_test("src/tests2", "baz")
        tests = [
            pilot_device_test,
            shared_pilot_device_test,
            bazel_device_test,
            gn_host_test,
            bazel_host_test,
            e2e_test,
            boot_test,
        ]

        exec_env = self._make_exec_env()

        host_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.HOST
        )
        self.assertSequenceEqual(
            [t.name() for t in host_selected.selected],
            ["host_x64/baz", "//src/bazel:host_unit_test"],
        )
        self.assertFalse(host_selected.has_device_test())
        self.assertFalse(host_selected.has_e2e_test())

        device_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.DEVICE
        )
        self.assertSequenceEqual(
            [t.name() for t in device_selected.selected],
            [
                "fuchsia-pkg://fuchsia.com/foo#meta/bar.cm",
                "fuchsia-pkg://fuchsia.com/shared-pkg#meta/shared.cm",
                "fuchsia-pkg://fuchsia.com/bazel-pkg#meta/bazel-comp.cm",
            ],
        )
        self.assertTrue(device_selected.has_device_test())
        self.assertTrue(device_selected.needs_package_server())
        self.assertFalse(device_selected.has_e2e_test())

        e2e_selected = await selection.select_tests(
            tests, [], exec_env, selection.SelectionMode.E2E
        )
        self.assertSequenceEqual(
            [t.name() for t in e2e_selected.selected], ["host_x64/my_e2e_test"]
        )
        self.assertTrue(e2e_selected.has_device_test())
        self.assertTrue(e2e_selected.has_e2e_test())

        # Pure device tests wrapped by test_pilot must not match by their
        # internal host wrapper path (neither exact nor fuzzy), while host
        # and E2E tests still match by trailing path segment.
        for wrapper_query in (
            "test-pilot",
            "pilot_wrapper_test.sh",
            "device_wrapper.sh",
        ):
            for exact in (True, False):
                res = await selection.select_tests(
                    tests, [wrapper_query], exec_env, exact_match=exact
                )
                self.assertSequenceEqual(res.selected, [])

        # Device tests with paths still match cleanly by label, package, and component.
        for query, expected in (
            (
                ["//src/tests:foo"],
                ["fuchsia-pkg://fuchsia.com/foo#meta/bar.cm"],
            ),
            (
                ["//src/bazel:device_test"],
                ["fuchsia-pkg://fuchsia.com/bazel-pkg#meta/bazel-comp.cm"],
            ),
            (
                ["--package", "shared-pkg"],
                ["fuchsia-pkg://fuchsia.com/shared-pkg#meta/shared.cm"],
            ),
            (
                ["--component", "bazel-comp"],
                ["fuchsia-pkg://fuchsia.com/bazel-pkg#meta/bazel-comp.cm"],
            ),
            (["baz"], ["host_x64/baz"]),
            (["host_unit_test"], ["//src/bazel:host_unit_test"]),
            (["my_e2e_test"], ["host_x64/my_e2e_test"]),
        ):
            res = await selection.select_tests(
                tests, query, exec_env, exact_match=True
            )
            self.assertSequenceEqual([t.name() for t in res.selected], expected)

    async def test_select_all_fails_on_exact(self) -> None:
        """Test that empty selection fails if exact_match is used."""
        tests = [
            _make_package_test("src/tests", "foo", "bar"),
            _make_host_test("src/tests2", "baz"),
        ]
        exec_env = self._make_exec_env()
        with self.assertRaises(selection.SelectionError):
            await selection.select_tests(tests, [], exec_env, exact_match=True)

    @parameterized.expand(
        [
            ("prefix_label_dir", ["//src/tests"], [_DEVICE_URL]),
            ("prefix_pkg_positional", ["foo-pkg"], [_DEVICE_URL]),
            ("prefix_cm_positional", ["bar-test"], [_DEVICE_URL]),
            ("prefix_pkg_flag", ["--package", "foo-pkg"], [_DEVICE_URL]),
            ("prefix_cm_flag", ["--component", "bar-test"], [_DEVICE_URL]),
            (
                "prefix_url",
                ["fuchsia-pkg://fuchsia.com/foo-pkg"],
                [_DEVICE_URL],
            ),
            ("prefix_host_trailing", ["binary_test"], ["host_x64/binary_test"]),
            (
                "prefix_all_src",
                ["//src"],
                [_DEVICE_URL, "host_x64/binary_test"],
            ),
            ("contains_label_sub", ["rc/te"], [_DEVICE_URL]),
            ("contains_pkg_positional", ["o-pk"], [_DEVICE_URL]),
            ("contains_cm_positional", ["ar-test"], [_DEVICE_URL]),
            ("contains_pkg_flag", ["--package", "o-pk"], [_DEVICE_URL]),
            ("contains_cm_flag", ["--component", "ar-test"], [_DEVICE_URL]),
            ("contains_url_domain", ["fuchsia.com/foo"], [_DEVICE_URL]),
            ("contains_host_sub", ["ary_test"], ["host_x64/binary_test"]),
            (
                "contains_all_src",
                ["src"],
                [_DEVICE_URL, "host_x64/binary_test"],
            ),
        ]
    )
    async def test_substring_and_prefix_matches(
        self, _name: str, query: Sequence[str], expected_names: Sequence[str]
    ) -> None:
        """Test that selecting prefixes and substrings yields perfect matches."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_host_test("src/other-tests", "binary_test"),
        ]
        exec_env = self._make_exec_env()
        selected = await selection.select_tests(tests, query, exec_env)
        self.assertSequenceEqual(
            [s.name() for s in selected.selected], expected_names
        )
        for matched_name in expected_names:
            self.assertEqual(
                selected.best_score[matched_name],
                selection.PERFECT_MATCH_DISTANCE,
            )
        self.assertEqual(len(selected.group_matches), 1)
        self.assertTrue(
            set(expected_names).issubset(selected.group_matches[0][1])
        )

    async def test_approximate_matches(self) -> None:
        """Test that fuzzy matching catches common issues."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_host_test("src/other-tests", "binary_test"),
        ]
        exec_env = self._make_exec_env()
        host_fuzzy = await selection.select_tests(
            tests, ["binaryytest"], exec_env
        )
        self.assertSequenceEqual(
            [s.name() for s in host_fuzzy.selected], ["host_x64/binary_test"]
        )
        self.assertEqual(host_fuzzy.best_score["host_x64/binary_test"], 1)
        self.assertEqual(host_fuzzy.fuzzy_distance_threshold, 3)

    async def test_exact_does_not_match(self) -> None:
        """Test that fuzzy matches are rejected in exact mode."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_host_test("src/other-tests", "binary_test"),
        ]
        exec_env = self._make_exec_env()
        host_exact = await selection.select_tests(
            tests,
            ["binaryytest"],
            exec_env,
            exact_match=True,
        )
        self.assertEqual(0, len(host_exact.selected))
        self.assertEqual(
            host_exact.best_score["host_x64/binary_test"],
            selection.NO_MATCH_DISTANCE,
        )

    async def test_group_matches_isolation(self) -> None:
        """Test that multiple match groups have isolated match lists."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_host_test("src/other-tests", "binary_test"),
        ]
        exec_env = self._make_exec_env()
        result = await selection.select_tests(
            tests,
            ["bar-test", "non_existent_test"],
            exec_env,
        )
        self.assertEqual(len(result.group_matches), 2)
        _, matches1 = result.group_matches[0]
        _, matches2 = result.group_matches[1]
        self.assertEqual(len(matches1), 1)
        self.assertEqual(len(matches2), 0)

    @parameterized.expand(
        [
            (
                "package_match",
                ["--package", "foo-pkg"],
                False,
                [
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/bar-test.cm",
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/other-baz-test.cm",
                ],
            ),
            (
                "component_match",
                ["--component", "other-baz-test"],
                False,
                [
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/other-baz-test.cm",
                    "fuchsia-pkg://fuchsia.com/other-bar-pkg#meta/other-baz-test.cm",
                ],
            ),
            (
                "package_prefix_and_component",
                ["--package", "foo", "--and", "--component", "other-baz-test"],
                False,
                ["fuchsia-pkg://fuchsia.com/foo-pkg#meta/other-baz-test.cm"],
            ),
            (
                "package_prefix_rejected_in_exact",
                ["--package", "foo", "--and", "--component", "other-baz-test"],
                True,
                [],
            ),
            (
                "dotted_package_exact",
                ["--package", "my.dotted.pkg"],
                True,
                [
                    "fuchsia-pkg://fuchsia.com/my.dotted.pkg#meta/sub/dir/my.comp.cm"
                ],
            ),
            (
                "dotted_nested_component_exact",
                ["--component", "my.comp"],
                True,
                [
                    "fuchsia-pkg://fuchsia.com/my.dotted.pkg#meta/sub/dir/my.comp.cm"
                ],
            ),
            (
                "variant_hashed_package_and_nested_comp_exact",
                [
                    "--package",
                    "my.hashed.pkg",
                    "--and",
                    "--component",
                    "my.hashed.comp",
                ],
                True,
                [
                    "fuchsia-pkg://fuchsia.com/my.hashed.pkg/0?hash=deadbeef#meta/nested/my.hashed.comp.cm"
                ],
            ),
            (
                "bootfs_component_exact",
                ["--component", "bootfs-comp"],
                True,
                ["fuchsia-boot:///bootfs-pkg#meta/bootfs-comp.cm"],
            ),
            (
                "bootfs_root_component_exact",
                ["--component", "root-bootfs-comp"],
                True,
                ["fuchsia-boot:///#meta/root-bootfs-comp.cm"],
            ),
            (
                "two_positional_names_and_conjunction",
                ["foo-pkg", "--and", "other-baz-test"],
                False,
                ["fuchsia-pkg://fuchsia.com/foo-pkg#meta/other-baz-test.cm"],
            ),
            (
                "two_positional_names_and_nonexistent",
                ["foo-pkg", "--and", "zzz_nonexistent"],
                False,
                [],
            ),
            (
                "positional_and_package_excludes_host_test",
                ["//src", "--and", "--package", "foo-pkg"],
                False,
                [
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/bar-test.cm",
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/other-baz-test.cm",
                ],
            ),
        ]
    )
    async def test_package_component_and_conjunctions(
        self,
        _name: str,
        query: Sequence[str],
        exact_match: bool,
        expected_names: Sequence[str],
    ) -> None:
        """Test --package, --component, dotted/nested URLs, and --and conjunctions."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_package_test("src/tests", "foo-pkg", "other-baz-test"),
            _make_package_test("src/tests", "other-bar-pkg", "other-baz-test"),
            _make_package_test(
                "src/dotted",
                "my.dotted.pkg",
                "my.comp",
                package_url="fuchsia-pkg://fuchsia.com/my.dotted.pkg#meta/sub/dir/my.comp.cm",
            ),
            _make_package_test(
                "src/hashed",
                "my.hashed.pkg",
                "my.hashed.comp",
                package_url="fuchsia-pkg://fuchsia.com/my.hashed.pkg/0?hash=deadbeef#meta/nested/my.hashed.comp.cm",
            ),
            _make_package_test(
                "src/bootfs",
                "bootfs-pkg",
                "bootfs-comp",
                package_url="fuchsia-boot:///bootfs-pkg#meta/bootfs-comp.cm",
            ),
            _make_package_test(
                "src/bootfs",
                "root-bootfs-pkg",
                "root-bootfs-comp",
                package_url="fuchsia-boot:///#meta/root-bootfs-comp.cm",
            ),
            _make_host_test("src/other-tests", "binary_test"),
        ]
        exec_env = self._make_exec_env()
        selected = await selection.select_tests(
            tests, query, exec_env, exact_match=exact_match
        )
        self.assertSequenceEqual(
            [t.name() for t in selected.selected], expected_names
        )

    @parameterized.expand(
        [
            (
                "exact_rejects_bare_pkg",
                ["foo-pkg"],
                True,
                None,
                [],
                _DEVICE_URL,
                selection.NO_MATCH_DISTANCE,
            ),
            (
                "exact_rejects_bare_comp",
                ["bar-test"],
                True,
                None,
                [],
                _DEVICE_URL,
                selection.NO_MATCH_DISTANCE,
            ),
            (
                "fuzzy_accepts_bare_pkg",
                ["foo-pkg"],
                False,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "fuzzy_accepts_bare_comp",
                ["bar-test"],
                False,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_full_url",
                [_DEVICE_URL],
                True,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_package_flag",
                ["--package", "foo-pkg"],
                True,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_component_flag",
                ["--component", "bar-test"],
                True,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_host_full_path",
                ["host_x64/binary_test"],
                True,
                None,
                ["host_x64/binary_test"],
                "host_x64/binary_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_host_trailing_segment",
                ["binary_test"],
                True,
                None,
                ["host_x64/binary_test"],
                "host_x64/binary_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_gn_host_label_stripped",
                ["//src/other-tests:binary_test"],
                True,
                None,
                ["host_x64/binary_test"],
                "host_x64/binary_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_gn_device_label_stripped",
                ["//src/tests:foo-pkg"],
                True,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_gn_device_label_with_toolchain",
                ["//src/tests:foo-pkg(//build/toolchain/fuchsia:x64)"],
                True,
                None,
                [_DEVICE_URL],
                _DEVICE_URL,
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_bazel_normalized_label",
                ["//src/bazel:static_test"],
                True,
                None,
                ["bazel_static_test"],
                "bazel_static_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_bazel_single_at_label",
                ["@//src/bazel:static_test"],
                True,
                None,
                ["bazel_static_test"],
                "bazel_static_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "exact_bazel_double_at_label",
                ["@@//src/bazel:static_test"],
                True,
                None,
                ["bazel_static_test"],
                "bazel_static_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
            (
                "on_demand_exact_bazel_label_map",
                ["//src/bazel:all"],
                False,
                {"//src/bazel:all": {"@@//src/bazel:static_test"}},
                ["bazel_static_test"],
                "bazel_static_test",
                selection.PERFECT_MATCH_DISTANCE,
            ),
        ]
    )
    async def test_exact_matches(
        self,
        _name: str,
        query: Sequence[str],
        exact_match: bool,
        exact_label_matches: Mapping[str, Collection[str]] | None,
        expected_selected: Sequence[str],
        score_key: str,
        expected_score: int,
    ) -> None:
        """Test exact_match mode across GN toolchain labels, Bazel @@// labels, and flags."""
        bazel_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="bazel_static_test",
                    label="@@//src/bazel:static_test",
                    os="linux",
                    path="bazel-out/k8-opt/bin/src/bazel/static_test",
                )
            )
        )
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_host_test("src/other-tests", "binary_test"),
            bazel_test,
        ]
        exec_env = self._make_exec_env()
        result = await selection.select_tests(
            tests,
            query,
            exec_env,
            exact_match=exact_match,
            exact_label_matches=exact_label_matches,
        )
        self.assertSequenceEqual(
            [t.name() for t in result.selected], expected_selected
        )
        self.assertEqual(result.best_score[score_key], expected_score)

    async def test_perfect_match_omits_approximate_match(self) -> None:
        """Test that fuzzy matching is not used if there is a perfect match."""
        tests = [
            _make_host_test("src/other-tests", "binary_test"),
            _make_host_test("src/more-tests", "binaryytest"),
        ]
        exec_env = self._make_exec_env()
        host_fuzzy = await selection.select_tests(
            tests, ["binaryytest"], exec_env
        )
        self.assertSequenceEqual(
            [s.name() for s in host_fuzzy.selected], ["host_x64/binaryytest"]
        )
        self.assertEqual(host_fuzzy.best_score["host_x64/binaryytest"], 0)
        self.assertEqual(host_fuzzy.best_score["host_x64/binary_test"], 1)
        self.assertSequenceEqual(
            [s.name() for s in host_fuzzy.selected_but_not_run],
            ["host_x64/binary_test"],
        )
        self.assertEqual(host_fuzzy.fuzzy_distance_threshold, 3)

    async def test_approximate_match_multiple(self) -> None:
        """Test that fuzzy matching matches multiple imperfect matches if there is no perfect match."""
        tests = [
            _make_host_test("src/other-tests", "binary_test"),
            _make_host_test("src/more-tests", "binaryytest"),
        ]
        exec_env = self._make_exec_env()
        host_fuzzy = await selection.select_tests(
            tests, ["binary0test"], exec_env
        )
        self.assertSetEqual(
            {s.name() for s in host_fuzzy.selected},
            {"host_x64/binary_test", "host_x64/binaryytest"},
        )
        self.assertEqual(host_fuzzy.best_score["host_x64/binaryytest"], 1)
        self.assertEqual(host_fuzzy.best_score["host_x64/binary_test"], 1)

    @parameterized.expand(
        [
            (
                "limit_only",
                ["--limit=3"],
                None,
                None,
                [
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/bar-test.cm",
                    "fuchsia-pkg://fuchsia.com/bar-pkg#meta/baz-test.cm",
                    "host_x64/binary_test",
                ],
                1,
            ),
            ("limit_zero", ["--limit=0"], None, None, [], 4),
            (
                "offset_only",
                ["--offset=3"],
                None,
                None,
                ["host_x64/script_test"],
                3,
            ),
            ("offset_at_len", ["--offset=4"], None, None, [], 4),
            ("offset_beyond_len", ["--offset=10"], None, None, [], 4),
            (
                "offset_and_limit",
                ["--offset=1", "--limit=2"],
                None,
                None,
                [
                    "fuchsia-pkg://fuchsia.com/bar-pkg#meta/baz-test.cm",
                    "host_x64/binary_test",
                ],
                2,
            ),
            (
                "negative_offset_clamped",
                [],
                -2,
                None,
                [
                    "fuchsia-pkg://fuchsia.com/foo-pkg#meta/bar-test.cm",
                    "fuchsia-pkg://fuchsia.com/bar-pkg#meta/baz-test.cm",
                    "host_x64/binary_test",
                    "host_x64/script_test",
                ],
                0,
            ),
            ("negative_limit_clamped", [], None, -1, [], 4),
        ]
    )
    async def test_flag_mutation(
        self,
        _name: str,
        cli_flags: Sequence[str],
        offset_override: int | None,
        limit_override: int | None,
        expected_selected: Sequence[str],
        expected_not_run_count: int,
    ) -> None:
        """Test applying --limit and --offset (including defensive negative clamping) to selections."""
        tests = [
            _make_package_test("src/tests", "foo-pkg", "bar-test"),
            _make_package_test("src/tests", "bar-pkg", "baz-test"),
            _make_host_test("src/other-tests", "binary_test"),
            _make_host_test("src/other-tests", "script_test"),
        ]
        exec_env = self._make_exec_env()
        select_all = await selection.select_tests(tests, [], exec_env)
        parsed_flags = args.parse_args(list(cli_flags))
        if offset_override is not None:
            parsed_flags.offset = offset_override
        if limit_override is not None:
            parsed_flags.limit = limit_override
        select_all.apply_flags(parsed_flags)
        self.assertSequenceEqual(
            [x.name() for x in select_all.selected], expected_selected
        )
        self.assertEqual(
            len(select_all.selected_but_not_run), expected_not_run_count
        )

    async def test_apply_flags_preserves_omitted_and_random(self) -> None:
        """Test apply_flags appends to pre-existing selected_but_not_run and supports --random."""
        tests = [
            _make_host_test("src/a", "binary_test"),
            _make_host_test("src/b", "binaryytest"),
            _make_host_test("src/c", "binaryytest_extra"),
        ]
        exec_env = self._make_exec_env()
        fuzzy = await selection.select_tests(tests, ["binaryytest"], exec_env)
        # "binaryytest" is a substring of both binaryytest and binaryytest_extra (score 0),
        # while binary_test has score 1 (already in selected_but_not_run).
        self.assertSequenceEqual(
            [t.name() for t in fuzzy.selected_but_not_run],
            ["host_x64/binary_test"],
        )
        fuzzy.apply_flags(args.parse_args(["--random", "--limit=1"]))
        self.assertEqual(len(fuzzy.selected), 1)
        self.assertEqual(len(fuzzy.selected_but_not_run), 2)
        self.assertEqual(
            fuzzy.selected_but_not_run[0].name(), "host_x64/binary_test"
        )

    async def test_logs_will_not_contain_dldist(self) -> None:
        """Test that we omit process output from dldist in the logs."""
        tests = [_make_host_test("src/other-tests", "binary_test")]
        exec_env = self._make_exec_env()
        recorder = event.EventRecorder()
        recorder.emit_init()
        await selection.select_tests(
            tests, ["binary"], exec_env, recorder=recorder
        )
        recorder.emit_end()

        output_events = [
            e
            async for e in recorder.iter()
            if e.payload is not None and e.payload.program_output is not None
        ]
        self.assertEqual(len(output_events), 0)

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_distance_matcher_does_not_pass_verbose_flag(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test that _TestDistanceMeasurer does not pass -v to dldist to avoid stderr spam."""
        mock_run_cmd.return_value = _ok_cmd_output("0\n")
        with selection._TestDistanceMeasurer(
            [_make_host_test("src", "foo")],
            lambda t: t.name(),
            ["dldist"],
        ) as matcher:
            await matcher.distances("foo", None, None)
        mock_run_cmd.assert_called_once()
        cmd_args = mock_run_cmd.call_args[0]
        self.assertNotIn("-v", cmd_args)

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_distance_matcher_reuses_input_file_across_queries(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test that _TestDistanceMeasurer reuses the generated input file and cleans it up."""
        mock_run_cmd.return_value = _ok_cmd_output("0\n")
        with selection._TestDistanceMeasurer(
            [_make_host_test("src", "foo")],
            lambda t: t.name(),
            ["dldist"],
        ) as matcher:
            await matcher.distances("foo", None, None)
            await matcher.distances("bar", None, None)
            self.assertEqual(mock_run_cmd.call_count, 2)
            call1_args = mock_run_cmd.call_args_list[0][0]
            call2_args = mock_run_cmd.call_args_list[1][0]
            input_file_1 = call1_args[call1_args.index("--input") + 1]
            input_file_2 = call2_args[call2_args.index("--input") + 1]
            self.assertEqual(input_file_1, input_file_2)
            self.assertTrue(os.path.exists(input_file_1))
        self.assertFalse(os.path.exists(input_file_1))

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_empty_haystack_and_exact_skip_dldist_and_cleanup_tempdirs(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test empty extractors and exact_match skip dldist, share measurers, and clean temp dirs."""
        seen_inputs: list[str] = []
        seen_binaries: list[str] = []

        async def fake_run_cmd(
            *cmd_args: str, **_kwargs: Any
        ) -> command.CommandOutput:
            seen_binaries.append(cmd_args[0])
            input_path = cmd_args[cmd_args.index("--input") + 1]
            self.assertTrue(os.path.isfile(input_path))
            seen_inputs.append(input_path)
            return _ok_cmd_output("0\n")

        mock_run_cmd.side_effect = fake_run_cmd
        tests = [_make_host_test("src", "foo")]
        exec_env = self._make_exec_env()

        # Under HOST mode on 1 host test with 2 OR groups: only label, name, and
        # trailing_path are non-empty -> 3 * 2 = 6 calls sharing 3 temp files.
        await selection.select_tests(
            tests,
            ["foo", "bar"],
            exec_env,
            mode=selection.SelectionMode.HOST,
            override_matcher_path=["custom_dldist"],
        )
        self.assertEqual(mock_run_cmd.call_count, 6)
        self.assertSetEqual(set(seen_binaries), {"custom_dldist"})
        unique_inputs = set(seen_inputs)
        self.assertEqual(len(unique_inputs), 3)
        for path in unique_inputs:
            self.assertFalse(os.path.exists(path))

        # Exact match performs in-memory comparisons with 0 subprocess spawns.
        mock_run_cmd.reset_mock()
        exact_res = await selection.select_tests(
            tests,
            ["foo"],
            exec_env,
            exact_match=True,
        )
        mock_run_cmd.assert_not_called()
        self.assertSequenceEqual(
            [t.name() for t in exact_res.selected], ["host_x64/foo"]
        )

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_exception_closes_event_groups_and_awaits_cancelled_tasks(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test exception cancels both cross-group and intra-group sibling tasks before cleanup."""
        sibling_started = asyncio.Event()
        intra_group_sibling_started = asyncio.Event()
        cancelled_cross_group = False
        cancelled_intra_group = False
        temp_files_alive_on_cancel: list[bool] = []
        boom_calls = 0

        async def fake_run_cmd(
            *cmd_args: str, **_kwargs: Any
        ) -> command.CommandOutput:
            nonlocal boom_calls, cancelled_cross_group, cancelled_intra_group
            needle = cmd_args[cmd_args.index("--needle") + 1]
            input_path = cmd_args[cmd_args.index("--input") + 1]
            if needle == "boom_group":
                boom_calls += 1
                if boom_calls == 1:
                    await sibling_started.wait()
                    await intra_group_sibling_started.wait()
                    raise RuntimeError("dldist exploded")
                intra_group_sibling_started.set()
                try:
                    await asyncio.Future()
                except asyncio.CancelledError:
                    cancelled_intra_group = True
                    temp_files_alive_on_cancel.append(
                        os.path.isfile(input_path)
                    )
                    raise
            sibling_started.set()
            try:
                await asyncio.Future()
            except asyncio.CancelledError:
                cancelled_cross_group = True
                temp_files_alive_on_cancel.append(os.path.isfile(input_path))
                raise
            return _ok_cmd_output("0\n")

        mock_run_cmd.side_effect = fake_run_cmd
        tests = [_make_host_test("src", "foo")]
        exec_env = self._make_exec_env()
        recorder = event.EventRecorder()
        recorder.emit_init()

        with self.assertRaisesRegex(RuntimeError, "dldist exploded"):
            await selection.select_tests(
                tests,
                ["boom_group", "slow_group"],
                exec_env,
                recorder=recorder,
            )

        recorder.emit_end()
        self.assertTrue(cancelled_cross_group)
        self.assertTrue(cancelled_intra_group)
        self.assertTrue(temp_files_alive_on_cancel)
        self.assertTrue(all(temp_files_alive_on_cancel))

        started_groups: set[event.Id] = set()
        ended_ids: set[event.Id] = set()
        async for ev in recorder.iter():
            if (
                ev.id is not None
                and ev.payload is not None
                and ev.payload.event_group is not None
            ):
                started_groups.add(ev.id)
            if ev.id is not None and ev.ending:
                ended_ids.add(ev.id)
        self.assertTrue(started_groups)
        self.assertTrue(started_groups.issubset(ended_ids))

        # Multiple simultaneous failures must all have exceptions retrieved cleanly
        # without triggering "Task exception was never retrieved" warnings.
        unhandled: list[dict[str, Any]] = []

        def _record_unhandled(
            _loop: asyncio.AbstractEventLoop, ctx: dict[str, Any]
        ) -> None:
            unhandled.append(ctx)

        loop = asyncio.get_running_loop()
        orig_handler = loop.get_exception_handler()
        loop.set_exception_handler(_record_unhandled)
        try:

            async def fail_both(
                *cmd_args: str, **_kwargs: Any
            ) -> command.CommandOutput:
                needle = cmd_args[cmd_args.index("--needle") + 1]
                raise RuntimeError(f"failed:{needle}")

            mock_run_cmd.side_effect = fail_both
            with self.assertRaisesRegex(RuntimeError, r"^failed:first$"):
                await selection.select_tests(
                    tests, ["first", "second"], exec_env
                )
        finally:
            loop.set_exception_handler(orig_handler)
        self.assertEqual(unhandled, [])

    @mock.patch.object(execution, "run_command", autospec=True)
    async def test_group_matches_preserves_input_order(
        self, mock_run_cmd: mock.AsyncMock
    ) -> None:
        """Test group_matches preserves CLI input order even when later groups finish first."""

        async def fake_run_cmd(
            *cmd_args: str, **_kwargs: Any
        ) -> command.CommandOutput:
            needle = cmd_args[cmd_args.index("--needle") + 1]
            if needle == "slow_first":
                await asyncio.sleep(0)
                await asyncio.sleep(0)
                return _ok_cmd_output("0\n10\n")
            return _ok_cmd_output("10\n10\n")

        mock_run_cmd.side_effect = fake_run_cmd
        bazel_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="bazel_fast",
                    label="@@//src/bazel:fast",
                    os="linux",
                    path="bazel-out/fast",
                )
            )
        )
        tests = [_make_host_test("src", "slow_first"), bazel_test]
        exec_env = self._make_exec_env()

        selections = await selection.select_tests(
            tests,
            ["slow_first", "//src/bazel:fast", "fast_miss"],
            exec_env,
            exact_label_matches={"//src/bazel:fast": {"@@//src/bazel:fast"}},
        )
        self.assertSequenceEqual(
            [str(g) for g, _ in selections.group_matches],
            ["slow_first", "//src/bazel:fast", "fast_miss"],
        )

    async def test_duplicate_name_distinct_paths_omits_fuzzy_match(
        self,
    ) -> None:
        """Test per-entry fuzzy omission when two host tests share name with distinct paths."""
        dup_exact = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="dup_name",
                    label="//src/a:dup(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/alpha_bin",
                )
            )
        )
        dup_fuzzy = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="dup_name",
                    label="//src/b:dup(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/alphe_bin",
                )
            )
        )
        exec_env = self._make_exec_env()
        selections = await selection.select_tests(
            [dup_exact, dup_fuzzy], ["alpha_bin"], exec_env
        )
        self.assertSequenceEqual(
            [t.build.test.path for t in selections.selected],
            ["host_x64/alpha_bin"],
        )
        self.assertSequenceEqual(
            [t.build.test.path for t in selections.selected_but_not_run],
            ["host_x64/alphe_bin"],
        )

    async def test_empty_and_newline_labels_and_malformed_component_urls(
        self,
    ) -> None:
        """Test empty/newline normalized labels & needles and malformed component URL rejection."""
        empty_label_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="unrelated_xyz_test",
                    label="(//build/toolchain/host:x64)",
                    os="linux",
                    path="host_x64/unrelated_xyz_test",
                )
            )
        )
        newline_label_test = test_list_file.Test(
            build=tests_json_file.TestEntry(
                test=tests_json_file.TestSection(
                    name="newline_bad_test",
                    label="//src:bad\n//src:victim",
                    os="linux",
                    path="host_x64/newline_bad_test",
                )
            )
        )
        innocent_test = _make_host_test("src/other", "innocent_target")
        exec_env = self._make_exec_env()

        for order in (
            [empty_label_test, innocent_test],
            [innocent_test, empty_label_test],
        ):
            selections = await selection.select_tests(order, ["abc"], exec_env)
            self.assertSequenceEqual(selections.selected, [])

        victim_selections = await selection.select_tests(
            [newline_label_test, innocent_test], ["//src:victim"], exec_env
        )
        self.assertSequenceEqual(victim_selections.selected, [])

        for bad_needle in (
            "",
            "(//build/toolchain/host:x64)",
            "innocent\ntarget",
        ):
            needle_selections = await selection.select_tests(
                [innocent_test], [bad_needle], exec_env
            )
            self.assertSequenceEqual(needle_selections.selected, [])

        for bad_url in (
            "http://example.com/pkg#meta/comp.cm",
            "fuchsia-pkg://fuchsia.com/pkg#meta/my comp.cm",
            "fuchsia-pkg://fuchsia.com/pkg#meta/comp.cm\n",
            "fuchsia-pkg://fuchsia.com/pkg#meta/comp.cm?hash=1234",
            "fuchsia-pkg://fuchsia.com/..#meta/comp.cm",
            "fuchsia-boot:///..#meta/comp.cm",
        ):
            bad_test = _make_package_test(
                "src/bad", "pkg", "comp", package_url=bad_url
            )
            self.assertIsNone(selection._extract_component(bad_test))
