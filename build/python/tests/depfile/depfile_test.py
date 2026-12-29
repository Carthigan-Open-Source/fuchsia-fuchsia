#!/usr/bin/env fuchsia-vendored-python
# Copyright 2021 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import io
import os
import tempfile
import unittest
from unittest import mock

from depfile import DepFile


class DepFileTests(unittest.TestCase):
    """Validate the depfile generation relative to the current working dir."""

    expected = "baz/output: \\\n  ../input_c \\\n  things/input_a \\\n  things/input_b\n"

    def test_inferred_cwd(self) -> None:
        """Validate the standard behavior, with a mix of absolute and relative paths."""

        # make the output absolute (from a path relative to the cwd)
        output = os.path.abspath("baz/output")
        input_a = os.path.abspath("things/input_a")
        input_b = "things/input_b"
        input_c = os.path.abspath("../input_c")

        depfile = DepFile(output)
        depfile.add_input(input_a)
        depfile.add_input(input_b)
        depfile.update([input_b, input_c])

        self.assertEqual(str(depfile), DepFileTests.expected)

    def test_from_deps(self) -> None:
        depfile = DepFile.from_deps(
            os.path.abspath("baz/output"),
            [
                os.path.abspath("things/input_a"),
                "things/input_b",
                os.path.abspath("../input_c"),
            ],
        )

        self.assertEqual(str(depfile), DepFileTests.expected)

    def test_update_from_depfile_and_deduplicates_across_calls(self) -> None:
        other = DepFile.from_deps("other/output", ["things/input_a"])
        depfile = DepFile("baz/output")
        depfile.add_input("things/input_b")

        with mock.patch("os.path.relpath", wraps=os.path.relpath) as relpath:
            depfile.update(other)
            depfile.add_input("things/input_a")
            depfile.update(["things/input_a", "things/input_b", "../input_c"])

        # Only the new input ("../input_c") should invoke os.path.relpath().
        relpath.assert_called_once_with("../input_c")
        self.assertEqual(str(depfile), DepFileTests.expected)

    def test_depfile_writing(self) -> None:
        depfile = DepFile(os.path.abspath("baz/output"))
        depfile.update(
            [
                os.path.abspath("things/input_a"),
                os.path.abspath("things/input_b"),
                os.path.abspath("../input_c"),
            ]
        )

        with tempfile.TemporaryFile("w+") as outfile:
            # Write out the depfile
            depfile.write_to(outfile)

            # Read the contents back in
            outfile.seek(0)
            contents = outfile.read()
            self.assertEqual(contents, DepFileTests.expected)

    def test_empty(self) -> None:
        depfile = DepFile("foo/bar/baz/output")
        self.assertEqual(str(depfile), "foo/bar/baz/output:\n")

    def test_extra_outputs(self) -> None:
        depfile = DepFile("foo/bar/baz/output")
        depfile.add_output("some/other/output")
        self.assertEqual(
            str(depfile), "foo/bar/baz/output some/other/output:\n"
        )

    def test_spaces_in_paths(self) -> None:
        depfile = DepFile("foo/bar/output with space")
        depfile.add_input("things/input with space")
        self.assertEqual(
            str(depfile),
            "foo/bar/output\\ with\\ space: \\\n  things/input\\ with\\ space\n",
        )

    def test_update_with_set(self) -> None:
        depfile = DepFile("baz/output")
        with mock.patch("os.path.relpath", wraps=os.path.relpath) as relpath:
            depfile.update({"things/input_a", "things/input_b", "../input_c"})
        self.assertEqual(relpath.call_count, 3)
        self.assertEqual(str(depfile), DepFileTests.expected)

    def test_update_deduplicates_before_relpath(self) -> None:
        depfile = DepFile("baz/output")
        with mock.patch("os.path.relpath", wraps=os.path.relpath) as relpath:
            depfile.update(
                [
                    "things/input_a",
                    "things/input_b",
                    "things/input_a",
                    "../input_c",
                    "things/input_b",
                    "../input_c",
                ]
            )
        self.assertEqual(relpath.call_count, 3)
        self.assertEqual(str(depfile), DepFileTests.expected)


class DepFileSingleLineReadingTests(unittest.TestCase):
    def test_single_output_and_input(self) -> None:
        raw = "some/output: some/input"
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output"])
        self.assertEqual(depfile.deps, set(["some/input"]))

    def test_spaces_in_paths(self) -> None:
        raw = "some/output\\ with\\ space: some/input\\ with\\ space"
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output with space"])
        self.assertEqual(depfile.deps, set(["some/input with space"]))

    def test_single_output_and_multiple_inputs(self) -> None:
        raw = "some/output: some/input1 some/input2"
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output"])
        self.assertEqual(depfile.deps, set(["some/input1", "some/input2"]))

    def test_multiple_outputs_and_multiple_inputs(self) -> None:
        raw = "some/output1 some/output2: some/input1 some/input2"
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output1", "some/output2"])
        self.assertEqual(depfile.deps, set(["some/input1", "some/input2"]))


class DepFileMultiLineReadingTests(unittest.TestCase):
    def test_single_output_and_input(self) -> None:
        raw = """some/output: \
some/input """
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output"])
        self.assertEqual(depfile.deps, set(["some/input"]))

    def test_single_output_and_input_with_trailing_continuation(self) -> None:
        raw = """some/output: \
some/input \
"""
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output"])
        self.assertEqual(depfile.deps, set(["some/input"]))

    def test_multiple_outputs_and_inputs(self) -> None:
        raw = """some/output1 some/output2: some/input1 some/input2 \
some/input3 \
"""
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output1", "some/output2"])
        self.assertEqual(
            depfile.deps, set(["some/input1", "some/input2", "some/input3"])
        )

    def test_literal_backslash_continuation(self) -> None:
        raw = "some/output: \\\n  some/input1 \\\n  some/input2\n"
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(depfile.outputs, ["some/output"])
        self.assertEqual(depfile.deps, set(["some/input1", "some/input2"]))

    def test_multiple_rules(self) -> None:
        raw = """some/output1.d: some/input1 some/input2
some/output1.rmeta: \\
  some/input1 \\
  some/input3
"""
        depfile = DepFile.read_from(io.StringIO(raw))
        self.assertEqual(
            depfile.outputs, ["some/output1.d", "some/output1.rmeta"]
        )
        self.assertEqual(
            depfile.deps, set(["some/input1", "some/input2", "some/input3"])
        )


if __name__ == "__main__":
    unittest.main()
