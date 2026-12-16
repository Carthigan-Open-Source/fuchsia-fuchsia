# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import tempfile
import unittest
from typing import Any

import dataparse
from parameterized import parameterized
from test_list_file import Test, TestListEntry, TestListFile, TestListTagKV
from tests_json_file import (
    DimensionsEntry,
    EnvironmentEntry,
    TestEntry,
    TestSection,
)


def _make_test(
    name: str = "my_test",
    *,
    label: str = "//src:my_test",
    os_name: str = "linux",
    path: str | None = None,
    package_url: str | None = None,
    device_type: str | None = None,
    is_boot_test: bool | None = None,
    expects_ssh: bool | None = None,
    needs_package_server: bool | None = None,
) -> Test:
    environments = (
        [EnvironmentEntry(dimensions=DimensionsEntry(device_type=device_type))]
        if device_type is not None
        else None
    )
    return Test(
        TestEntry(
            test=TestSection(
                name=name,
                label=label,
                os=os_name,
                path=path,
                package_url=package_url,
            ),
            environments=environments,
            is_boot_test=is_boot_test,
            expects_ssh=expects_ssh,
            needs_package_server=needs_package_server,
        )
    )


class TestListFileParsingTest(unittest.TestCase):
    """Test processing test-list.json"""

    def test_from_file(self) -> None:
        """Test basic loading of a test-list.json file."""
        test_list = TestListFile(
            data=[
                TestListEntry("my_test", tags=[]),
                TestListEntry("my_test2", tags=[]),
            ]
        )
        # pyrefly: ignore[missing-attribute]
        contents: dict[str, Any] = test_list.to_dict()  # type: ignore[attr-defined]

        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "test-list.json")
            with open(path, "w") as f:
                json.dump(contents, f)

            entries = TestListFile.entries_from_file(path)
            self.assertSetEqual(set(entries.keys()), {"my_test", "my_test2"})

    @parameterized.expand(
        [
            ("null_data_list", '{"data": null}'),
            ("null_entry_tags", '{"data": [{"name": "t", "tags": null}]}'),
            ("non_str_entry_name", '{"data": [{"name": ["bad"], "tags": []}]}'),
        ]
    )
    def test_parse_errors(self, _name: str, raw_contents: str) -> None:
        """Ensure malformed test-list.json schemas raise DataParseError."""
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "test-list.json")
            with open(path, "w") as f:
                f.write(raw_contents)
            with self.assertRaises(dataparse.DataParseError):
                TestListFile.entries_from_file(path)

    def test_from_file_execution_null_optional_fields(self) -> None:
        """Test parsing test-list.json execution entries matching test_list_tool output.

        tools/test_list_tool serializes Rust Option<bool> no_cases_equals_success
        (and other optional fields) as explicit JSON null when unset.
        """
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "test-list.json")
            with open(path, "w") as f:
                json.dump(
                    {
                        "schema_id": "experimental",
                        "data": [
                            {
                                "name": "fuchsia-pkg://fuchsia.com/default-test#meta/default_test.cm",
                                "labels": [
                                    "//src/sys:default_test(//build/toolchain/fuchsia:x64)"
                                ],
                                "tags": [],
                                "execution": {
                                    "type": "fuchsia_component",
                                    "component_url": "fuchsia-pkg://fuchsia.com/default-test#meta/default_test.cm",
                                    "test_args": [],
                                    "timeout_seconds": None,
                                    "test_filters": None,
                                    "no_cases_equals_success": None,
                                    "also_run_disabled_tests": False,
                                    "parallel": None,
                                    "max_severity_logs": None,
                                    "min_severity_logs": None,
                                    "realm": None,
                                    "create_no_exception_channel": False,
                                },
                            },
                            {
                                "name": "fuchsia-pkg://fuchsia.com/true-test#meta/true_test.cm",
                                "labels": [],
                                "tags": [],
                                "execution": {
                                    "type": "fuchsia_component",
                                    "component_url": "fuchsia-pkg://fuchsia.com/true-test#meta/true_test.cm",
                                    "test_filters": ["-disabled_case"],
                                    "no_cases_equals_success": True,
                                },
                            },
                            {
                                "name": "fuchsia-pkg://fuchsia.com/false-test#meta/false_test.cm",
                                "labels": [],
                                "tags": [],
                                "execution": {
                                    "type": "fuchsia_component",
                                    "component_url": "fuchsia-pkg://fuchsia.com/false-test#meta/false_test.cm",
                                    "no_cases_equals_success": False,
                                },
                            },
                            {
                                "name": "fuchsia-pkg://fuchsia.com/omitted-test#meta/omitted_test.cm",
                                "labels": [],
                                "tags": [],
                                "execution": {
                                    "type": "fuchsia_component",
                                    "component_url": "fuchsia-pkg://fuchsia.com/omitted-test#meta/omitted_test.cm",
                                },
                            },
                        ],
                    },
                    f,
                )

            entries = TestListFile.entries_from_file(path)

            default_exec = entries[
                "fuchsia-pkg://fuchsia.com/default-test#meta/default_test.cm"
            ].execution
            assert default_exec is not None
            self.assertIsNone(default_exec.no_cases_equals_success)
            self.assertIsNone(default_exec.realm)
            self.assertIsNone(default_exec.test_filters)
            self.assertIsNone(default_exec.max_severity_logs)
            self.assertIsNone(default_exec.min_severity_logs)

            true_exec = entries[
                "fuchsia-pkg://fuchsia.com/true-test#meta/true_test.cm"
            ].execution
            assert true_exec is not None
            self.assertIs(true_exec.no_cases_equals_success, True)

            false_exec = entries[
                "fuchsia-pkg://fuchsia.com/false-test#meta/false_test.cm"
            ].execution
            assert false_exec is not None
            self.assertIs(false_exec.no_cases_equals_success, False)

            omitted_exec = entries[
                "fuchsia-pkg://fuchsia.com/omitted-test#meta/omitted_test.cm"
            ].execution
            assert omitted_exec is not None
            self.assertIsNone(omitted_exec.no_cases_equals_success)

            bad_path = os.path.join(tmp, "bad-test-list.json")
            with open(bad_path, "w") as f:
                json.dump(
                    {
                        "data": [
                            {
                                "name": "bad",
                                "tags": [],
                                "execution": {
                                    "component_url": "fuchsia-pkg://fuchsia.com/bad#meta/bad.cm",
                                    "no_cases_equals_success": "true",
                                },
                            }
                        ]
                    },
                    f,
                )
            with self.assertRaises(dataparse.DataParseError):
                TestListFile.entries_from_file(bad_path)


class TestListFileJoiningTest(unittest.TestCase):
    """Test joining tests.json with test-list.json"""

    def test_joining_files(self) -> None:
        """Test joining the contents of tests.json and test-list.json into Test objects."""
        test_list = [
            _make_test("my_test", label="//src/my_test"),
            _make_test("my_test2", label="//src/my_test2"),
        ]
        with self.assertRaises(ValueError):
            _ = test_list[0].info

        test_list_file = {
            "my_test": TestListEntry("my_test", tags=[]),
            "my_test2": TestListEntry("my_test2", tags=[]),
            "extra_test": TestListEntry("extra_test", tags=[]),
        }

        Test.augment_tests_with_info(test_list, test_list_file)

        self.assertSetEqual(
            {t.name() for t in test_list}, {"my_test", "my_test2"}
        )

        # Names are consistent between build and info contents.
        for test in test_list:
            self.assertEqual(test.build.test.name, test.name())
            self.assertEqual(test.info.name, test.name())

        # Test implements equals and hash.
        self.assertNotEqual(test_list[0], test_list[1])
        self.assertEqual(test_list[0], test_list[0])
        self.assertEqual(len(set(test_list)), 2)

    def test_missing_from_test_list(self) -> None:
        """It is an error for tests.json to contain a test test-list.json omits."""
        test_list = [_make_test("my_test", label="//src/my_test")]
        test_list_file: dict[str, TestListEntry] = {}

        with self.assertRaises(ValueError) as ctx:
            Test.augment_tests_with_info(test_list, test_list_file)
        self.assertIn(
            "Test 'my_test' was found in tests.json", str(ctx.exception)
        )
        self.assertIsInstance(ctx.exception.__cause__, KeyError)

    def test_equality_distinct_instances(self) -> None:
        """Two distinct Test instances wrapping equal TestEntries must compare equal."""
        t1 = _make_test("my_test", label="//src/my_test")
        t2 = _make_test("my_test", label="//src/my_test")
        self.assertEqual(t1, t2)
        self.assertNotEqual(t1, "not_a_test")


class TestListEntryMethodTest(unittest.TestCase):
    """Test methods on TestListEntry"""

    @parameterized.expand(
        [
            ("hermetic_true", "true", True),
            ("hermetic_false", "false", False),
            ("hermetic_empty", "", False),
            ("no_tags", None, False),
        ]
    )
    def test_hermetic(
        self, _name: str, tag_value: str | None, expected: bool
    ) -> None:
        tags = (
            [TestListTagKV(key="hermetic", value=tag_value)]
            if tag_value is not None
            else []
        )
        entry = TestListEntry("foo", tags=tags)
        self.assertEqual(entry.is_hermetic(), expected)


class TestMethodTest(unittest.TestCase):
    """Test methods on Test"""

    @parameterized.expand(
        [
            (
                "host_test",
                {"os_name": "linux", "path": "host_x64/host_test"},
                (True, False, False, False, False),
            ),
            (
                "e2e_device_env",
                {"os_name": "linux", "device_type": "AEMU"},
                (False, False, True, False, True),
            ),
            (
                "e2e_expects_ssh",
                {"os_name": "linux", "expects_ssh": True},
                (False, False, True, False, True),
            ),
            (
                "pure_device",
                {
                    "os_name": "fuchsia",
                    "package_url": "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                },
                (False, True, False, False, True),
            ),
            (
                "pure_device_with_path",
                {
                    "os_name": "linux",
                    "package_url": "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                    "path": "pkg_test_test.sh",
                    "device_type": "AEMU",
                    "expects_ssh": True,
                },
                (False, True, False, False, True),
            ),
            (
                "boot_test_with_path",
                {
                    "os_name": "linux",
                    "path": "boot_test.sh",
                    "device_type": "AEMU",
                    "is_boot_test": True,
                },
                (False, False, False, True, False),
            ),
            (
                "bootfs_test",
                {
                    "os_name": "fuchsia",
                    "path": "/boot/test/bootfs_test",
                    "expects_ssh": False,
                },
                (False, False, False, False, False),
            ),
        ]
    )
    def test_classification(
        self,
        _name: str,
        kwargs: dict[str, Any],
        expected: tuple[bool, bool, bool, bool, bool],
    ) -> None:
        test = _make_test(**kwargs)
        actual = (
            test.is_host_test(),
            test.is_pure_device_test(),
            test.is_e2e_test(),
            test.is_boot_test(),
            test.needs_device(),
        )
        self.assertEqual(actual, expected)

    @parameterized.expand(
        [
            (
                "e2e_explicit_false",
                {"device_type": "AEMU", "needs_package_server": False},
                False,
            ),
            (
                "host_explicit_true",
                {"needs_package_server": True},
                True,
            ),
            (
                "default_device",
                {
                    "os_name": "fuchsia",
                    "package_url": "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                },
                True,
            ),
            ("default_host", {}, False),
        ]
    )
    def test_needs_package_server(
        self, _name: str, kwargs: dict[str, Any], expected: bool
    ) -> None:
        self.assertEqual(_make_test(**kwargs).needs_package_server(), expected)

    @parameterized.expand(
        [
            (
                "standard_url",
                "fuchsia-pkg://fuchsia.com/my-pkg#meta/test.cm",
                "my-pkg",
            ),
            (
                "dotted_pkg_and_nested_cm",
                "fuchsia-pkg://fuchsia.com/my.pkg.name#meta/sub/my.comp.cm",
                "my.pkg.name",
            ),
            (
                "variant_zero",
                "fuchsia-pkg://fuchsia.com/my.pkg/0#meta/test.cm",
                "my.pkg",
            ),
            (
                "hash_query",
                "fuchsia-pkg://fuchsia.com/my.pkg?hash=deadbeef#meta/test.cm",
                "my.pkg",
            ),
            (
                "variant_and_hash",
                "fuchsia-pkg://custom.org/my.pkg/0?hash=deadbeef#meta/test.cm",
                "my.pkg",
            ),
            (
                "package_only_url",
                "fuchsia-pkg://fuchsia.com/my.pkg",
                "my.pkg",
            ),
            ("host_none_url", None, None),
            ("malformed_url", "not_a_url", None),
            ("dot_package", "fuchsia-pkg://fuchsia.com/.#meta/test.cm", None),
            (
                "dotdot_package",
                "fuchsia-pkg://fuchsia.com/..#meta/test.cm",
                None,
            ),
            (
                "dotdot_variant",
                "fuchsia-pkg://fuchsia.com/my.pkg/..#meta/test.cm",
                None,
            ),
            (
                "whitespace_in_resource",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/my comp.cm",
                None,
            ),
            (
                "trailing_newline",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/test.cm\n",
                None,
            ),
            (
                "query_after_fragment",
                "fuchsia-pkg://fuchsia.com/my.pkg#meta/test.cm?hash=1234",
                None,
            ),
        ]
    )
    def test_package_name(
        self, _name: str, package_url: str | None, expected: str | None
    ) -> None:
        self.assertEqual(
            _make_test(package_url=package_url).package_name(), expected
        )
