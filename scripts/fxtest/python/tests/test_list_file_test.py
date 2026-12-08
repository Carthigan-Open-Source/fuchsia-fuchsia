# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import tempfile
import unittest

import dataparse
from test_list_file import Test, TestListEntry, TestListFile, TestListTagKV
from tests_json_file import (
    DimensionsEntry,
    EnvironmentEntry,
    TestEntry,
    TestSection,
)


class TestListFileParsingTest(unittest.TestCase):
    """Test processing test-list.json"""

    def test_from_file(self) -> None:
        """Test basic loading of a test-list.json file."""
        contents = TestListFile(
            data=[
                TestListEntry("my_test", tags=[]),
                TestListEntry("my_test2", tags=[]),
            ]
        ).to_dict()  # type:ignore

        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "test-list.json")
            with open(path, "w") as f:
                json.dump(contents, f)

            entries = TestListFile.entries_from_file(path)
            self.assertSetEqual(
                set(entries.keys()), set(["my_test", "my_test2"])
            )

    def test_from_file_execution_null_optional_fields(self) -> None:
        """Test parsing test-list.json execution entries matching test_list_tool output.

        tools/test_list_tool serializes Rust Option<bool> no_cases_equals_success
        (and other optional fields) as explicit JSON null when unset.
        """
        contents = {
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
        }

        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "test-list.json")
            with open(path, "w") as f:
                json.dump(contents, f)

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
            Test(
                TestEntry(
                    test=TestSection(
                        name="my_test", label="//src/my_test", os="linux"
                    )
                )
            ),
            Test(
                TestEntry(
                    test=TestSection(
                        name="my_test2", label="//src/my_test2", os="linux"
                    )
                )
            ),
        ]
        test_list_file = {
            "my_test": TestListEntry("my_test", tags=[]),
            "my_test2": TestListEntry("my_test2", tags=[]),
            "extra_test": TestListEntry("extra_test", tags=[]),
        }

        Test.augment_tests_with_info(test_list, test_list_file)

        self.assertSetEqual(
            set([t.name() for t in test_list]), set(["my_test", "my_test2"])
        )

        # Names are consistent between build and info contents.
        for test in test_list:
            self.assertEqual(test.build.test.name, test.name())

        # Test implements equals.
        self.assertNotEqual(test_list[0], test_list[1])
        self.assertEqual(test_list[0], test_list[0])
        self.assertEqual(test_list[1], test_list[1])

        # Test implements hash.
        set(test_list)

    def test_missing_from_test_list(self) -> None:
        """It is an error for tests.json to contain a test test-list.json omits."""

        test_list = [
            Test(
                TestEntry(
                    test=TestSection(
                        name="my_test", label="//src/my_test", os="linux"
                    )
                )
            ),
        ]
        test_list_file: dict[str, TestListEntry] = {}

        with self.assertRaises(ValueError) as ctx:
            Test.augment_tests_with_info(test_list, test_list_file)
        self.assertIn(
            "Test 'my_test' was found in tests.json", str(ctx.exception)
        )

    def test_equality_distinct_instances(self) -> None:
        """Two distinct Test instances wrapping equal TestEntries must compare equal."""
        t1 = Test(
            TestEntry(
                test=TestSection(
                    name="my_test", label="//src/my_test", os="linux"
                )
            )
        )
        t2 = Test(
            TestEntry(
                test=TestSection(
                    name="my_test", label="//src/my_test", os="linux"
                )
            )
        )
        self.assertEqual(t1, t2)
        self.assertFalse(t1 == "not_a_test")


class TestListEntryMethodTest(unittest.TestCase):
    """Test methods on TestListEntry"""

    def test_hermetic(self) -> None:
        hermetic = TestListEntry(
            "foo", tags=[TestListTagKV(key="hermetic", value="true")]
        )
        not_hermetic1 = TestListEntry(
            "foo", tags=[TestListTagKV(key="hermetic", value="false")]
        )
        not_hermetic2 = TestListEntry(
            "foo", tags=[TestListTagKV(key="hermetic", value="")]
        )
        not_hermetic3 = TestListEntry("foo", tags=[])

        self.assertTrue(hermetic.is_hermetic())
        self.assertFalse(not_hermetic1.is_hermetic())
        self.assertFalse(not_hermetic2.is_hermetic())
        self.assertFalse(not_hermetic3.is_hermetic())


class TestMethodTest(unittest.TestCase):
    """Test methods on Test"""

    def test_is_e2e_test(self) -> None:
        e2e_test = Test(
            TestEntry(
                test=TestSection(
                    name="e2e_test", label="//src/e2e_test", os="linux"
                ),
                environments=[
                    EnvironmentEntry(
                        dimensions=DimensionsEntry(device_type="AEMU")
                    )
                ],
            )
        )
        boot_test = Test(
            TestEntry(
                test=TestSection(
                    name="boot_test", label="//src/boot_test", os="linux"
                ),
                environments=[
                    EnvironmentEntry(
                        dimensions=DimensionsEntry(device_type="AEMU")
                    )
                ],
                is_boot_test=True,
            )
        )

        host_test = Test(
            TestEntry(
                test=TestSection(
                    name="host_test",
                    label="//src/host_test",
                    os="linux",
                    path="host_x64/host_test",
                ),
            )
        )

        self.assertTrue(e2e_test.is_e2e_test())
        self.assertFalse(e2e_test.is_host_test())
        self.assertTrue(boot_test.is_boot_test())
        self.assertFalse(boot_test.is_e2e_test())
        self.assertTrue(host_test.is_host_test())
        self.assertFalse(host_test.is_e2e_test())

        test_with_pkg_server_explicit_false = Test(
            TestEntry(
                test=TestSection(
                    name="e2e_no_pkg_server", label="//src/e2e", os="linux"
                ),
                environments=[
                    EnvironmentEntry(
                        dimensions=DimensionsEntry(device_type="AEMU")
                    )
                ],
                needs_package_server=False,
            )
        )
        test_with_pkg_server_explicit_true = Test(
            TestEntry(
                test=TestSection(
                    name="host_with_pkg_server", label="//src/host", os="linux"
                ),
                needs_package_server=True,
            )
        )
        test_default_device = Test(
            TestEntry(
                test=TestSection(
                    name="default_device",
                    label="//src/default_device",
                    os="fuchsia",
                    package_url="fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                ),
            )
        )
        test_default_host = Test(
            TestEntry(
                test=TestSection(
                    name="default_host", label="//src/default_host", os="linux"
                ),
            )
        )

        self.assertFalse(
            test_with_pkg_server_explicit_false.needs_package_server()
        )
        self.assertTrue(
            test_with_pkg_server_explicit_true.needs_package_server()
        )
        self.assertTrue(test_default_device.needs_package_server())
        self.assertFalse(test_default_host.needs_package_server())

    def test_is_host_test_classification(self) -> None:
        host_test = Test(
            TestEntry(
                test=TestSection(
                    name="host_test",
                    label="//src/host_test",
                    os="linux",
                    path="host_x64/host_test",
                ),
            )
        )
        pure_device_test_with_path = Test(
            TestEntry(
                test=TestSection(
                    name="fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                    label="//src/device_test",
                    os="linux",
                    package_url="fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                    path="pkg_test_test.sh",
                ),
                environments=[
                    EnvironmentEntry(
                        dimensions=DimensionsEntry(device_type="AEMU")
                    )
                ],
                expects_ssh=True,
            )
        )
        boot_test_with_path = Test(
            TestEntry(
                test=TestSection(
                    name="boot_test",
                    label="//src/boot_test",
                    os="linux",
                    path="boot_test.sh",
                ),
                environments=[
                    EnvironmentEntry(
                        dimensions=DimensionsEntry(device_type="AEMU")
                    )
                ],
                is_boot_test=True,
            )
        )
        bootfs_test = Test(
            TestEntry(
                test=TestSection(
                    name="bootfs_test",
                    label="//src/bootfs_test",
                    os="fuchsia",
                    path="/boot/test/bootfs_test",
                ),
                expects_ssh=False,
            )
        )

        self.assertTrue(host_test.is_host_test())
        self.assertFalse(host_test.needs_device())

        self.assertTrue(pure_device_test_with_path.is_pure_device_test())
        self.assertTrue(pure_device_test_with_path.needs_device())
        self.assertFalse(pure_device_test_with_path.is_host_test())
        self.assertFalse(pure_device_test_with_path.is_e2e_test())
        self.assertFalse(pure_device_test_with_path.is_boot_test())

        self.assertTrue(boot_test_with_path.is_boot_test())
        self.assertFalse(boot_test_with_path.is_host_test())
        self.assertFalse(boot_test_with_path.is_e2e_test())
        self.assertFalse(boot_test_with_path.is_pure_device_test())

        self.assertFalse(bootfs_test.is_host_test())
        self.assertFalse(bootfs_test.is_e2e_test())
        self.assertFalse(bootfs_test.is_pure_device_test())
        self.assertFalse(bootfs_test.is_boot_test())
