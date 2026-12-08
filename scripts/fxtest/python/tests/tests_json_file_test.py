# Copyright 2023 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import pathlib
import tempfile
import unittest
from collections.abc import Mapping, Sequence
from typing import Any

import dataparse
from parameterized import parameterized
from tests_json_file import TestEntry, TestFileError, TestSection


def _entry_dict(
    name: str, label: str, path: str | None = None
) -> dict[str, Any]:
    entry = TestEntry(test=TestSection(name, label, "linux", path=path))
    # pyrefly: ignore[missing-attribute]
    serialized_entry: dict[str, Any] = entry.to_dict()  # type: ignore[attr-defined]
    return serialized_entry


class TestFileTest(unittest.TestCase):
    """Test processing tests.json"""

    def _write_and_parse(
        self, contents: Sequence[Mapping[str, Any]]
    ) -> list[TestEntry]:
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "tests.json")
            with open(path, "w") as f:
                json.dump(list(contents), f)
            return TestEntry.from_file(path)

    def _write_raw_and_parse(self, raw_contents: str) -> list[TestEntry]:
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "tests.json")
            with open(path, "w") as f:
                f.write(raw_contents)
            return TestEntry.from_file(path)

    def test_from_file(self) -> None:
        """Test basic loading of a tests.json file (str and PathLike)."""
        contents = [
            _entry_dict("my_test", "//src:my_test"),
            _entry_dict("my_test2", "//src:my_test2"),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            path = pathlib.Path(tmp) / "tests.json"
            path.write_text(json.dumps(contents))
            entries = TestEntry.from_file(path)
            self.assertSequenceEqual(
                [t.test.name for t in entries], ["my_test", "my_test2"]
            )

    def test_duplicate_name_error(self) -> None:
        """Ensure that loading a tests.json file with duplicate names raises an exception."""
        contents = [
            _entry_dict("my_test", "//src:my_test"),
            _entry_dict("my_test", "//src:my_test2"),
        ]
        with self.assertRaises(TestFileError):
            self._write_and_parse(contents)

    def test_duplicate_name_path_ok(self) -> None:
        """Ensure that loading a tests.json file with duplicate names but without duplicate paths is OK."""
        contents = [
            _entry_dict("my_test", "//src:my_test", path="foo.sh"),
            _entry_dict("my_test", "//src:my_test2", path="bar.sh"),
        ]
        self.assertEqual(len(self._write_and_parse(contents)), 2)

    @parameterized.expand(
        [
            ("non_list_top_level", "{}", TestFileError),
            ("invalid_json", "3 {}", json.JSONDecodeError),
            ("missing_required_test_field", "[{}]", dataparse.DataParseError),
            ("non_mapping_entry", "[123]", dataparse.DataParseError),
            ("null_test_section", '[{"test": null}]', dataparse.DataParseError),
            (
                "null_required_os",
                '[{"test": {"name": "t1", "label": "//a:b", "os": null}}]',
                dataparse.DataParseError,
            ),
            (
                "unhashable_list_name",
                '[{"test": {"name": ["bad"], "label": "//a:b", "os": "linux"}}]',
                dataparse.DataParseError,
            ),
        ]
    )
    def test_parse_errors(
        self,
        _name: str,
        raw_contents: str,
        expected_error: type[Exception],
    ) -> None:
        """Ensure malformed tests.json contents raise the expected error."""
        with self.assertRaises(expected_error):
            self._write_raw_and_parse(raw_contents)

    def test_missing_file(self) -> None:
        """Ensure an exception is raised if the file does not exist."""
        with tempfile.TemporaryDirectory() as tmp:
            path = os.path.join(tmp, "tests.json")
            with self.assertRaises(OSError):
                TestEntry.from_file(path)

    def test_ignores_unknown_fields(self) -> None:
        """Ensure unknown properties in tests.json are ignored when parsing."""
        entries = self._write_and_parse(
            [
                {
                    "test": {
                        "name": "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                        "label": "//src:pkg",
                        "os": "linux",
                        "package_url": "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
                        "path": "pkg_test_test.sh",
                        "unknown_extra_field": "pkg_test_test.sh",
                    },
                }
            ]
        )
        self.assertEqual(len(entries), 1)
        self.assertEqual(
            entries[0].test.package_url,
            "fuchsia-pkg://fuchsia.com/pkg#meta/test.cm",
        )
        self.assertEqual(entries[0].test.path, "pkg_test_test.sh")

    @parameterized.expand(
        [
            ("needs_package_server", False, True, False),
            ("skipped_test_exit_code", True, 77, 0),
            ("package_resolution_timeout_secs", True, 660, 0),
        ]
    )
    def test_optional_field_parsing(
        self,
        field_name: str,
        nested_in_test_section: bool,
        first_val: Any,
        second_val: Any,
    ) -> None:
        """Ensure optional entry and test-section fields parse explicit and unset values."""

        def build_item(suffix: str, value: Any = None) -> dict[str, Any]:
            test_dict: dict[str, Any] = {
                "name": f"test_{suffix}",
                "label": f"//src:test_{suffix}",
                "os": "linux",
            }
            entry_dict: dict[str, Any] = {"test": test_dict}
            if value is not None:
                target = test_dict if nested_in_test_section else entry_dict
                target[field_name] = value
            return entry_dict

        entries = self._write_and_parse(
            (
                build_item("first", first_val),
                build_item("second", second_val),
                build_item("unset"),
            )
        )
        actual = [
            getattr(e.test if nested_in_test_section else e, field_name)
            for e in entries
        ]
        self.assertSequenceEqual(actual, [first_val, second_val, None])
