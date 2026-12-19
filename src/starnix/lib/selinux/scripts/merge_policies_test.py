#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import argparse
import io
import os
import pathlib
import subprocess
import tempfile
import unittest
from unittest import mock

import merge_policies


class MergePoliciesTests(unittest.TestCase):
    TESTDATA_DIR: pathlib.Path | None = None

    def test_merge_success(self) -> None:
        initial_sids_path = f"{MergePoliciesTests.TESTDATA_DIR}/initial_sids"
        a_policy_path = f"{MergePoliciesTests.TESTDATA_DIR}/a_policy.conf"
        b_policy_path = f"{MergePoliciesTests.TESTDATA_DIR}/b_policy.conf"
        golden_policy_path = (
            f"{MergePoliciesTests.TESTDATA_DIR}/golden_a_b_policy.conf"
        )
        with tempfile.TemporaryDirectory() as temporary_directory_name:
            merged_policy_path = f"{temporary_directory_name}/policy.conf"
            merge_policies.merge_text_policies(
                initial_sids_path,
                [a_policy_path, b_policy_path],
                merged_policy_path,
            )
            with (
                open(merged_policy_path) as merged_policy,
                open(golden_policy_path) as golden_policy,
            ):
                self.assertSequenceEqual(
                    tuple(merged_policy), tuple(golden_policy)
                )

    def test_merge_failure(self) -> None:
        initial_sids_path = f"{MergePoliciesTests.TESTDATA_DIR}/initial_sids"
        a_policy_path = f"{MergePoliciesTests.TESTDATA_DIR}/a_policy.conf"
        invalid_policy_path = (
            f"{MergePoliciesTests.TESTDATA_DIR}/invalid_policy.conf"
        )

        with tempfile.TemporaryDirectory() as temporary_directory_name:
            merged_policy_path = f"{temporary_directory_name}/policy.conf"
            with self.assertRaises(ValueError) as context:
                merge_policies.merge_text_policies(
                    initial_sids_path,
                    [a_policy_path, invalid_policy_path],
                    merged_policy_path,
                )

            self.assertIn("Expected policy with", str(context.exception))
            self.assertIn(
                "but filtered policy contains", str(context.exception)
            )

    def test_extract_statements(self) -> None:
        policy = """\
allow s0 s1: file read;
if (secure_mode) { # comment with { brace
    allow s0 s1: file write;
} else {
    deny s0 s1: file write;
}
allow s0 s2: file read;
if (single_line) { # Block continues until }
    allow s0 s3: file write;
}
if (single_line_inline) { allow s0 s4: file exec; }
"""
        statements = merge_policies.extract_statements(policy)
        self.assertEqual(len(statements), 5)
        self.assertEqual(statements[0], "allow s0 s1: file read;")
        self.assertEqual(
            statements[1],
            "if (secure_mode) { # comment with { brace\n"
            "    allow s0 s1: file write;\n"
            "} else {\n"
            "    deny s0 s1: file write;\n"
            "}",
        )
        self.assertEqual(statements[2], "allow s0 s2: file read;")
        self.assertEqual(
            statements[3],
            "if (single_line) { # Block continues until }\n"
            "    allow s0 s3: file write;\n"
            "}",
        )
        self.assertEqual(
            statements[4],
            "if (single_line_inline) { allow s0 s4: file exec; }",
        )

    def test_main_compile_standalone_source(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            source_path = os.path.join(tmpdir, "standalone.conf")
            output_path = os.path.join(tmpdir, "out", "policy.pp")
            pathlib.Path(source_path).write_text("# handle_unknown allow\n")

            with mock.patch.object(
                subprocess,
                "run",
                return_value=subprocess.CompletedProcess(
                    args=[],
                    returncode=0,
                    stdout="libsepol: benign warning\n",
                    stderr="",
                ),
            ) as mock_run:
                stderr = io.StringIO()
                with mock.patch("sys.stderr", stderr):
                    code = merge_policies.main(
                        [
                            "--checkpolicy",
                            "/path/to/checkpolicy",
                            "--source",
                            source_path,
                            "--output",
                            output_path,
                            "--handle-unknown",
                            "allow",
                        ]
                    )

            self.assertEqual(code, 0)
            self.assertEqual(stderr.getvalue(), "")
            mock_run.assert_called_once_with(
                [
                    "/path/to/checkpolicy",
                    "--mls",
                    "--sort",
                    "--optimize",
                    "-c",
                    "33",
                    "--output",
                    output_path,
                    "--handle-unknown",
                    "allow",
                    "-t",
                    "selinux",
                    source_path,
                ],
                check=False,
                capture_output=True,
                text=True,
            )

    def test_main_merge_and_compile_with_manifest_and_depfile(self) -> None:
        initial_sids_path = f"{MergePoliciesTests.TESTDATA_DIR}/initial_sids"
        a_policy_path = f"{MergePoliciesTests.TESTDATA_DIR}/a_policy.conf"
        b_policy_path = f"{MergePoliciesTests.TESTDATA_DIR}/b_policy.conf"
        golden_policy_path = (
            f"{MergePoliciesTests.TESTDATA_DIR}/golden_a_b_policy.conf"
        )

        with tempfile.TemporaryDirectory() as tmpdir:
            manifest_path = os.path.join(tmpdir, "fragments.manifest")
            output_path = os.path.join(tmpdir, "policy.pp")
            depfile_path = os.path.join(tmpdir, "policy.d")
            pathlib.Path(manifest_path).write_text(f"{a_policy_path}\n")

            captured_merged: list[str] = []

            def fake_run(
                cmd: list[str], **_kwargs: object
            ) -> subprocess.CompletedProcess[str]:
                captured_merged.append(pathlib.Path(cmd[-1]).read_text())
                return subprocess.CompletedProcess(
                    args=cmd, returncode=0, stdout="", stderr=""
                )

            with mock.patch.object(subprocess, "run", side_effect=fake_run):
                code = merge_policies.main(
                    [
                        "--checkpolicy",
                        "/path/to/checkpolicy",
                        "--initial-sids",
                        initial_sids_path,
                        "--fragments-manifest",
                        manifest_path,
                        "--inputs",
                        b_policy_path,
                        "--output",
                        output_path,
                        "--depfile",
                        depfile_path,
                    ]
                )

            self.assertEqual(code, 0)
            self.assertEqual(
                captured_merged, [pathlib.Path(golden_policy_path).read_text()]
            )
            self.assertEqual(
                pathlib.Path(depfile_path).read_text(),
                f"{output_path}: {initial_sids_path} {a_policy_path} {b_policy_path}\n",
            )

    def test_main_compile_failure_forwards_diagnostics(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            source_path = os.path.join(tmpdir, "bad.conf")
            output_path = os.path.join(tmpdir, "policy.pp")
            pathlib.Path(source_path).write_text("invalid\n")

            with mock.patch.object(
                subprocess,
                "run",
                return_value=subprocess.CompletedProcess(
                    args=[],
                    returncode=1,
                    stdout="checkpolicy stdout error\n",
                    stderr="syntax error on line 1\n",
                ),
            ):
                stderr = io.StringIO()
                with mock.patch("sys.stderr", stderr):
                    code = merge_policies.main(
                        [
                            "--checkpolicy",
                            "/path/to/checkpolicy",
                            "--source",
                            source_path,
                            "--output",
                            output_path,
                        ]
                    )

            self.assertEqual(code, 1)
            self.assertIn("checkpolicy stdout error", stderr.getvalue())
            self.assertIn("syntax error on line 1", stderr.getvalue())


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--testdata-dir",
        required=True,
        type=pathlib.Path,
        help="Path to testdata",
    )
    args = parser.parse_args()
    MergePoliciesTests.TESTDATA_DIR = args.testdata_dir
    unittest.main(argv=["-v"])


if __name__ == "__main__":
    main()
