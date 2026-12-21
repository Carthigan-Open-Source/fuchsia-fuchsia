#!/usr/bin/env fuchsia-vendored-python
# Copyright 2024 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import json
import os
import stat
import tempfile
import typing as T
import unittest
from pathlib import Path
from textwrap import dedent
from unittest import mock

from build.bazel.scripts import build_utils, workspace_utils
from build.bazel.scripts.workspace_utils import (
    BazelrcFromGnConfigGenerator,
    GnBuildArgs,
)


class TestWorkspaceShouldExcludeFile(unittest.TestCase):
    def test_workspace_should_exclude_file(self) -> None:
        _EXPECTED_EXCLUDED_PATHS = [
            "out",
            ".jiri",
            ".fx",
            ".git",
            ".jj",
            "bazel-bin",
            "bazel-repos",
            "bazel-out",
            "bazel-workspace",
            "compile_commands.json",
            "rust-project.json",
            "pyrightconfig.base.json",
            "go.mod",
            "go.sum",
        ]
        for path in _EXPECTED_EXCLUDED_PATHS:
            self.assertTrue(
                workspace_utils.workspace_should_exclude_file(path),
                msg=f"For path [{path}]",
            )

        _EXPECTED_INCLUDED_PATHS = [
            "out2",
            "src",
            ".clang-format",
            ".gn",
            "pyrightconfig.json",
        ]
        for path in _EXPECTED_INCLUDED_PATHS:
            self.assertFalse(
                workspace_utils.workspace_should_exclude_file(path),
                msg=f"For path [{path}]",
            )


class TestGeneratedWorkspaceFiles(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.out = Path(self._td.name)
        (self.out / "elephant").write_text("trumpet!")
        self.input_file_path = self.out / "input_file"
        self.input_file_path.write_text("input")

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_with_no_file_hasher(self) -> None:
        ws_files = workspace_utils.GeneratedWorkspaceFiles()
        ws_files.record_file_content("zoo/lion", "roar!")
        ws_files.record_symlink("zoo/elephant", self.out / "elephant")
        ws_files.record_input_file_hash("no/such/file/exists")
        input_content = ws_files.read_text_file(self.input_file_path)

        expected_json = r"""{
  "zoo/elephant": {
    "target": "@OUT@/elephant",
    "type": "symlink"
  },
  "zoo/lion": {
    "content": "roar!",
    "type": "file"
  }
}""".replace(
            "@OUT@", str(self.out)
        )

        self.assertEqual(ws_files.to_json(), expected_json)
        self.assertEqual(ws_files.input_files, set([self.input_file_path]))
        self.assertEqual(input_content, "input")

        ws_files.write(self.out / "workspace")
        self.assertEqual(
            (self.out / "workspace" / "zoo" / "lion").read_text(), "roar!"
        )
        self.assertEqual(
            (self.out / "workspace" / "zoo" / "elephant").read_text(),
            "trumpet!",
        )
        self.assertEqual(
            str((self.out / "workspace" / "zoo" / "elephant").readlink()),
            "../../elephant",
        )

    def test_with_file_hasher(self) -> None:
        ws_files = workspace_utils.GeneratedWorkspaceFiles()
        ws_files.set_file_hasher(lambda path: f"SHA256[{path}]")
        ws_files.record_file_content("zoo/lion", "roar!")
        ws_files.record_symlink("zoo/elephant", self.out / "elephant")
        ws_files.record_input_file_hash("no/such/file/exists")
        input_content = ws_files.read_text_file(self.input_file_path)

        expected_json = r"""{
  "@INPUT_FILE_PATH@": {
    "hash": "SHA256[@INPUT_FILE_PATH@]",
    "type": "input_file"
  },
  "no/such/file/exists": {
    "hash": "SHA256[no/such/file/exists]",
    "type": "input_file"
  },
  "zoo/elephant": {
    "target": "@OUT@/elephant",
    "type": "symlink"
  },
  "zoo/lion": {
    "content": "roar!",
    "type": "file"
  }
}""".replace(
            "@OUT@", str(self.out)
        ).replace(
            "@INPUT_FILE_PATH@", str(self.input_file_path)
        )

        self.assertEqual(ws_files.to_json(), expected_json)
        self.assertEqual(ws_files.input_files, set([self.input_file_path]))
        self.assertEqual(input_content, "input")

        ws_files.write(self.out / "workspace")
        self.assertEqual(
            (self.out / "workspace" / "zoo" / "lion").read_text(), "roar!"
        )
        self.assertEqual(
            (self.out / "workspace" / "zoo" / "elephant").read_text(),
            "trumpet!",
        )
        self.assertEqual(
            str((self.out / "workspace" / "zoo" / "elephant").readlink()),
            "../../elephant",
        )
        self.assertFalse(
            (
                self.out / "workspace" / "no" / "such" / "file" / "exists"
            ).exists()
        )

    def test_update_if_needed(self) -> None:
        ws_files = workspace_utils.GeneratedWorkspaceFiles()
        ws_files.set_file_hasher(lambda path: f"SHA256[{path}]")
        ws_files.record_file_content("zoo/lion", "roar!")
        ws_files.record_symlink("zoo/elephant", self.out / "elephant")
        ws_files.record_input_file_hash("no/such/file/exists")

        ws_dir = self.out / "workspace"
        ws_manifest = self.out / "manifest"

        # The manifest file does not exist, so update the directory.
        self.assertTrue(ws_files.update_if_needed(ws_dir, ws_manifest))

        # A second call with the same inputs should do nothing.
        self.assertFalse(ws_files.update_if_needed(ws_dir, ws_manifest))

        # Modify the manifest file to an empty dict, verify that the output
        # directory is not empty.
        ws_manifest.write_text("{}")
        self.assertTrue(ws_files.update_if_needed(ws_dir, ws_manifest))
        self.assertListEqual(os.listdir(ws_dir), ["zoo"])

        # Now update the workspace to be empty. Verify that the manifest is now just "{}"
        # and that the output directory is empty.
        empty_files = workspace_utils.GeneratedWorkspaceFiles()
        self.assertTrue(empty_files.update_if_needed(ws_dir, ws_manifest))
        self.assertEqual(ws_manifest.read_text(), "{}")
        self.assertListEqual(os.listdir(ws_dir), [])

    def test_update_if_needed_preserves_unchanged_mtimes(self) -> None:
        ws_dir = self.out / "workspace"
        ws_manifest = self.out / "manifest"

        initial = workspace_utils.GeneratedWorkspaceFiles()
        initial.record_file_content("keep.bzl", "x = 1\n")
        initial.record_file_content("change.bzl", "y = 1\n")
        initial.record_file_content("stale/drop.bzl", "z = 1\n")
        initial.record_symlink("keep.link", self.out / "target")
        self.assertTrue(initial.update_if_needed(ws_dir, ws_manifest))

        keep_file = ws_dir / "keep.bzl"
        keep_link = ws_dir / "keep.link"
        old_ns = 1_700_000_000_000_000_000
        os.utime(keep_file, ns=(old_ns, old_ns))
        os.utime(keep_link, ns=(old_ns, old_ns), follow_symlinks=False)

        updated = workspace_utils.GeneratedWorkspaceFiles()
        updated.record_file_content("keep.bzl", "x = 1\n")
        updated.record_file_content("change.bzl", "y = 2\n")
        updated.record_file_content("added.bzl", "w = 3\n")
        updated.record_symlink("keep.link", self.out / "target")
        self.assertTrue(updated.update_if_needed(ws_dir, ws_manifest))

        self.assertEqual(keep_file.lstat().st_mtime_ns, old_ns)
        self.assertEqual(keep_link.lstat().st_mtime_ns, old_ns)
        self.assertEqual((ws_dir / "change.bzl").read_text(), "y = 2\n")
        self.assertEqual((ws_dir / "added.bzl").read_text(), "w = 3\n")
        self.assertFalse((ws_dir / "stale").exists())

    def test_update_if_needed_handles_kind_transitions_and_dir_symlinks(
        self,
    ) -> None:
        ws_dir = self.out / "workspace"
        ws_manifest = self.out / "manifest"
        external_dir = self.out / "external_dir"
        external_dir.mkdir()
        external_file = external_dir / "do_not_touch.txt"
        external_file.write_text("safe")

        initial = workspace_utils.GeneratedWorkspaceFiles()
        initial.record_raw_symlink("stale_ext_link", external_dir)
        initial.record_raw_symlink("broken_stale", self.out / "does_not_exist")
        initial.record_file_content("file_to_dir", "old\n")
        initial.record_file_content("dir_to_file/old.bzl", "old\n")
        initial.record_file_content("file_to_link", "old\n")
        initial.record_symlink("link_to_file", self.out / "elephant")
        self.assertTrue(initial.update_if_needed(ws_dir, ws_manifest))

        updated = workspace_utils.GeneratedWorkspaceFiles()
        updated.record_file_content("file_to_dir/nested.bzl", "new\n")
        updated.record_file_content("dir_to_file", "now a file\n")
        updated.record_symlink("file_to_link", self.out / "elephant")
        updated.record_file_content("link_to_file", "plain file\n")
        self.assertTrue(updated.update_if_needed(ws_dir, ws_manifest))

        self.assertFalse((ws_dir / "stale_ext_link").exists())
        self.assertFalse((ws_dir / "stale_ext_link").is_symlink())
        self.assertTrue(external_file.exists())
        self.assertEqual(external_file.read_text(), "safe")
        self.assertFalse((ws_dir / "broken_stale").is_symlink())
        self.assertEqual(
            (ws_dir / "file_to_dir/nested.bzl").read_text(), "new\n"
        )
        self.assertTrue((ws_dir / "dir_to_file").is_file())
        self.assertEqual((ws_dir / "dir_to_file").read_text(), "now a file\n")
        self.assertTrue((ws_dir / "file_to_link").is_symlink())
        self.assertFalse((ws_dir / "link_to_file").is_symlink())
        self.assertEqual((ws_dir / "link_to_file").read_text(), "plain file\n")

    def test_update_if_needed_handles_readonly_dirs_corrupt_bytes_and_modes(
        self,
    ) -> None:
        ws_dir = self.out / "workspace"
        ws_manifest = self.out / "manifest"

        initial = workspace_utils.GeneratedWorkspaceFiles()
        initial.record_file_content("ro_dir/stale.bzl", "drop\n")
        initial.record_file_content("ro_dir/change.bzl", "old\n")
        initial.record_file_content("crlf.bzl", "x = 1\n")
        initial.record_file_content("corrupt.bzl", "ok\n")
        initial.record_file_content(
            "to_exec.sh", "#!/bin/sh\n", executable=False
        )
        initial.record_file_content(
            "fix_exec.sh", "#!/bin/sh\n", executable=True
        )
        initial.record_file_content("drop_exec.bzl", "a = 1\n", executable=True)
        self.assertTrue(initial.update_if_needed(ws_dir, ws_manifest))

        # Corrupt on-disk state: CRLF bytes, invalid UTF-8, wrong mode, and
        # read-only directory/file permissions.
        (ws_dir / "crlf.bzl").write_bytes(b"x = 1\r\n")
        (ws_dir / "corrupt.bzl").write_bytes(b"\xff\xfe\x00")
        os.chmod(ws_dir / "fix_exec.sh", 0o700)
        os.chmod(ws_dir / "ro_dir/change.bzl", 0o444)
        os.chmod(ws_dir / "ro_dir", 0o555)

        try:
            updated = workspace_utils.GeneratedWorkspaceFiles()
            updated.record_file_content("ro_dir/change.bzl", "new\n")
            updated.record_file_content("ro_dir/new_sub/added.bzl", "added\n")
            updated.record_file_content("crlf.bzl", "x = 1\n")
            updated.record_file_content("corrupt.bzl", "ok\n")
            updated.record_file_content(
                "to_exec.sh", "#!/bin/sh\n", executable=True
            )
            updated.record_file_content(
                "fix_exec.sh", "#!/bin/sh\n", executable=True
            )
            updated.record_file_content(
                "drop_exec.bzl", "a = 1\n", executable=False
            )
            self.assertTrue(updated.update_if_needed(ws_dir, ws_manifest))
        finally:
            if (ws_dir / "ro_dir").exists():
                os.chmod(ws_dir / "ro_dir", 0o755)

        self.assertFalse((ws_dir / "ro_dir/stale.bzl").exists())
        self.assertEqual((ws_dir / "ro_dir/change.bzl").read_text(), "new\n")
        self.assertEqual(
            (ws_dir / "ro_dir/new_sub/added.bzl").read_text(), "added\n"
        )
        self.assertEqual((ws_dir / "crlf.bzl").read_bytes(), b"x = 1\n")
        self.assertEqual((ws_dir / "corrupt.bzl").read_bytes(), b"ok\n")
        self.assertEqual(
            stat.S_IMODE((ws_dir / "to_exec.sh").stat().st_mode), 0o755
        )
        self.assertEqual(
            stat.S_IMODE((ws_dir / "fix_exec.sh").stat().st_mode), 0o755
        )
        self.assertEqual((ws_dir / "drop_exec.bzl").stat().st_mode & 0o111, 0)

    def test_update_if_needed_invalidates_manifest_on_sync_failure(
        self,
    ) -> None:
        ws_dir = self.out / "workspace"
        ws_manifest = self.out / "manifest"

        first = workspace_utils.GeneratedWorkspaceFiles()
        first.record_file_content("a.bzl", "a = 1\n")
        self.assertTrue(first.update_if_needed(ws_dir, ws_manifest))

        second = workspace_utils.GeneratedWorkspaceFiles()
        second.record_file_content("a.bzl", "a = 2\n")
        with mock.patch.object(
            second, "_sync_in_place", side_effect=RuntimeError("interrupted")
        ):
            with self.assertRaisesRegex(RuntimeError, "interrupted"):
                second.update_if_needed(ws_dir, ws_manifest)

        # Manifest must be cleared on failure so even reverting to `first`
        # re-syncs instead of trusting a stale manifest.
        self.assertFalse(ws_manifest.exists())
        self.assertTrue(first.update_if_needed(ws_dir, ws_manifest))
        self.assertTrue(ws_manifest.exists())


class RemoveDirTests(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = self._td.name

    def tearDown(self) -> None:
        self._td.cleanup()

    def _run_checks(
        self, test_name: str, top_dir: str, all_paths: set[str]
    ) -> None:
        for p in all_paths:
            self.assertTrue(
                os.path.exists(p),
                f"{test_name} setup failure: {p} does not exist after test dir creation",
            )

        workspace_utils.remove_dir(top_dir)

        for p in all_paths:
            self.assertFalse(
                os.path.exists(p),
                f"{test_name}: {p} still exists after remove_dir({top_dir})",
            )

    def test_remove_empty_dir(self) -> None:
        dir = tempfile.mkdtemp(dir=self._root)
        self._run_checks("empty_dir", dir, {dir})

    def test_dir_with_file(self) -> None:
        dir = tempfile.mkdtemp(dir=self._root)
        _, f = tempfile.mkstemp(dir=dir)
        self._run_checks("dir_with_file", dir, {dir, f})

    def test_dir_with_symlink(self) -> None:
        dir = str(tempfile.mkdtemp(dir=self._root))
        _, f = tempfile.mkstemp(dir=dir)
        link = f"{f}_link"
        os.symlink(f, link)
        self._run_checks("dir_with_symlink", dir, {dir, f, link})

    def test_dir_with_subdir_symlink(self) -> None:
        dir = tempfile.mkdtemp(dir=self._root)
        subdir = tempfile.mkdtemp(dir=dir)
        _, f = tempfile.mkstemp(dir=subdir)
        link = f"{subdir}_link"
        os.symlink(subdir, link, target_is_directory=True)
        self._run_checks("dir_with_subdir_symlink", dir, {dir, subdir, f, link})


class GnBuildArgsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)
        self._build_dir = tempfile.TemporaryDirectory()
        self._build_root = Path(self._build_dir.name)

    def tearDown(self) -> None:
        self._td.cleanup()
        self._build_dir.cleanup()

    def test_find_all_gn_build_variables_for_bazel(self) -> None:
        # First, a ValueError is raised if the file for main build is missing.
        with self.assertRaises(ValueError) as cm:
            GnBuildArgs.find_all_gn_build_variables_for_bazel(
                self._root, self._build_root
            )

        self.assertEqual(
            str(cm.exception),
            f"Missing required build arguments file: {self._build_root}/gn_build_variables_for_bazel.json",
        )

        # Second, create a main `gn_build_variables_for_bazel.json`` file, and
        # a vendor-specific one.
        main_file_path = self._build_root / "gn_build_variables_for_bazel.json"
        main_file_path.write_text("foo!")

        vendor_source_path = self._root / "vendor/alice&bob"
        vendor_source_path.mkdir(parents=True)
        vendor_file_path = (
            self._build_root
            / "vendor_alice&bob_gn_build_variables_for_bazel.json"
        )
        vendor_file_path.write_text("BAR?")

        relative_paths = GnBuildArgs.find_all_gn_build_variables_for_bazel(
            self._root, self._build_root
        )
        self.assertEqual(
            relative_paths,
            [
                "gn_build_variables_for_bazel.json",
                "vendor_alice&bob_gn_build_variables_for_bazel.json",
            ],
        )

    def test_generate_args_bzl(self) -> None:
        gn_args_to_export: list[dict[str, T.Any]] = [
            {
                "location": "//bob.gni",
                "name": "foo",
                "type": "bool",
                "value": True,
            },
            {
                "location": "//alice.gni",
                "name": "bar",
                "type": "string",
                "value": "some string",
            },
            {
                "location": "//alice.gni",
                "name": "zoo",
                "type": "string_or_false",
                "value": False,
            },
            {
                "location": "//alice.gni",
                "name": "zoo2",
                "type": "string_or_false",
                "value": "non-false string",
            },
            {
                "location": "//build/baz.gni",
                "name": "baz",
                "type": "array_of_strings",
                "value": ["1", "2", "3", "40", "fuzz"],
            },
            {
                "location": "//build/fuzz.gni",
                "name": "fuzz",
                "type": "path",
                "value": "//prebuilt/third_party/fuzz",
            },
            {
                "location": "//build/fizz.gni",
                "name": "absolute_fizz",
                "type": "path",
                "value": "/path/to/prebuilt/third_party/fuzz",
            },
        ]

        args_bzl = GnBuildArgs.generate_args_bzl(
            gn_args_to_export, Path("path/to/gn_build_variables_for_bazel.json")
        )
        self.assertEqual(
            args_bzl,
            r'''# AUTO-GENERATED BY FUCHSIA BUILD - DO NOT EDIT
# Variables listed from path/to/gn_build_variables_for_bazel.json

"""A subset of GN args that are needed in the Bazel build."""

# From //bob.gni
foo = True

# From //alice.gni
bar = "some string"

# From //alice.gni
zoo = ""

# From //alice.gni
zoo2 = "non-false string"

# From //build/baz.gni
baz = ['1', '2', '3', '40', 'fuzz']

# From //build/fuzz.gni
fuzz = "prebuilt/third_party/fuzz"

# From //build/fizz.gni
absolute_fizz = "/path/to/prebuilt/third_party/fuzz"
''',
        )

    def test_record_fuchsia_build_info_dir(self) -> None:
        generated = workspace_utils.GeneratedWorkspaceFiles()

        # Create mock bazel_args JSON files
        bazel_args_dir = self._build_root / "bazel_args"
        bazel_args_dir.mkdir(parents=True, exist_ok=True)
        (bazel_args_dir / "host.json").write_text(
            json.dumps({"build": ["--host-flag"]})
        )
        (bazel_args_dir / "fuchsia.json").write_text(
            json.dumps({"build": ["--target-flag"]})
        )

        main_args_path = self._build_root / "gn_build_variables_for_bazel.json"
        main_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//bob.gni",
                        "name": "foo",
                        "type": "bool",
                        "value": True,
                    },
                ]
            )
        )

        vendor_source_path = self._root / "vendor/alice"
        vendor_source_path.mkdir(parents=True)
        vendor_args_path = (
            self._build_root / "vendor_alice_gn_build_variables_for_bazel.json"
        )
        vendor_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//alice.gni",
                        "name": "bar",
                        "type": "string",
                        "value": "some string",
                    },
                    {
                        "location": "//alice.gni",
                        "name": "zoo",
                        "type": "string_or_false",
                        "value": False,
                    },
                    {
                        "location": "//alice.gni",
                        "name": "zoo2",
                        "type": "string_or_false",
                        "value": "non-false string",
                    },
                ]
            )
        )

        default_configs_dir = self._build_root / "bazel_default_configs"
        default_configs_dir.mkdir(parents=True)
        (default_configs_dir / "fuchsia.json").write_text("{}")
        (default_configs_dir / "host.json").write_text("{}")

        GnBuildArgs.record_fuchsia_build_info_dir(
            self._root, self._build_root, generated
        )

        generated_json = json.loads(generated.to_json())

        EXPECTED_ARGS_BZL = r'''# AUTO-GENERATED BY FUCHSIA BUILD - DO NOT EDIT
# Variables listed from gn_build_variables_for_bazel.json

"""A subset of GN args that are needed in the Bazel build."""

# From //bob.gni
foo = True
'''

        EXPECTED_ALICE_ARGS_BZL = r'''# AUTO-GENERATED BY FUCHSIA BUILD - DO NOT EDIT
# Variables listed from vendor_alice_gn_build_variables_for_bazel.json

"""A subset of GN args that are needed in the Bazel build."""

# From //alice.gni
bar = "some string"

# From //alice.gni
zoo = ""

# From //alice.gni
zoo2 = "non-false string"
'''

        EXPECTED_MODULE_BAZEL = """\
module(name = "fuchsia_build_info", version = "1")

bazel_dep(name = "platforms", version = "1.0.0")
bazel_dep(name = "fuchsia_rules_common", version = "0.0")
"""

        EXPECTED_DEFAULT_BUILD_FLAGS_BUILD_BAZEL = """\
# Default build_flags() definition for C++ and Rust toolchains.

load("@fuchsia_rules_common//build_flags:toolchain.bzl", "build_flags_toolchain_instance")
load("@@//build/bazel/platforms:constraints.bzl", "HOST_OS_CONSTRAINTS")

build_flags_toolchain_instance(
    name = "fuchsia_default_build_flags",
    cxx_common_build_flags = [],
    cxx_executable_build_flags = [],
    cxx_shared_library_build_flags = [],
    rust_common_build_flags = [],
    rust_proc_macro_build_flags = [],
    rust_executable_build_flags = [],
    rust_shared_library_build_flags = [],
)

toolchain(
    name = "fuchsia_toolchain",
    target_compatible_with = ["@platforms//os:fuchsia"],
    toolchain = ":fuchsia_default_build_flags",
    toolchain_type = "@fuchsia_rules_common//build_flags:toolchain_type",
)

build_flags_toolchain_instance(
    name = "host_default_build_flags",
    cxx_common_build_flags = [],
    cxx_executable_build_flags = [],
    cxx_shared_library_build_flags = [],
    rust_common_build_flags = [],
    rust_proc_macro_build_flags = [],
    rust_executable_build_flags = [],
    rust_shared_library_build_flags = [],
)

toolchain(
    name = "host_toolchain",
    target_compatible_with = HOST_OS_CONSTRAINTS,
    toolchain = ":host_default_build_flags",
    toolchain_type = "@fuchsia_rules_common//build_flags:toolchain_type",
)
"""

        EXPECTED_PLATFORMS_FLAGS_BZL = r"""# AUTO-GENERATED BY FUCHSIA BUILD - DO NOT EDIT

fuchsia_has_lto = False
host_has_lto = False

platform_flags_map = {
    "linux_x64": [
        "--host-flag",
        "--cpu=x86_64",
    ],
    "linux_arm64": [
        "--host-flag",
        "--cpu=aarch64",
    ],
    "linux_starnix_x64": [
        "--host-flag",
        "--cpu=x86_64",
    ],
    "linux_starnix_arm64": [
        "--host-flag",
        "--cpu=aarch64",
    ],
    "linux_starnix_riscv64": [
        "--host-flag",
        "--cpu=riscv64",
    ],
    "fuchsia_sdk_x64": [
        "--target-flag",
        "--cpu=x86_64",
    ],
    "fuchsia_sdk_arm64": [
        "--target-flag",
        "--cpu=aarch64",
    ],
    "fuchsia_sdk_riscv64": [
        "--target-flag",
        "--cpu=riscv64",
    ],
    "fuchsia_platform_x64": [
        "--target-flag",
        "--cpu=x86_64",
    ],
    "fuchsia_platform_arm64": [
        "--target-flag",
        "--cpu=aarch64",
    ],
    "fuchsia_platform_riscv64": [
        "--target-flag",
        "--cpu=riscv64",
    ],
}
"""

        self.maxDiff = (
            None  # Ensure large dictionary differences are properly printed.
        )

        self.assertDictEqual(
            generated_json,
            {
                "BUILD.bazel": {
                    "content": 'exports_files(["pgo.profdata", "profile-cts.list", "profile-source-files.list"])\n',
                    "type": "file",
                },
                "MODULE.bazel": {
                    "content": EXPECTED_MODULE_BAZEL,
                    "type": "file",
                },
                "args.bzl": {
                    "content": EXPECTED_ARGS_BZL,
                    "type": "file",
                },
                "pgo.profdata": {
                    "content": "",
                    "type": "file",
                },
                "profile-cts.list": {
                    "content": "",
                    "type": "file",
                },
                "profile-source-files.list": {
                    "content": "",
                    "type": "file",
                },
                "vendor_alice_args.bzl": {
                    "content": EXPECTED_ALICE_ARGS_BZL,
                    "type": "file",
                },
                "default_build_flags/BUILD.bazel": {
                    "content": EXPECTED_DEFAULT_BUILD_FLAGS_BUILD_BAZEL,
                    "type": "file",
                },
                "platforms_flags.bzl": {
                    "content": EXPECTED_PLATFORMS_FLAGS_BZL,
                    "type": "file",
                },
            },
        )

    def test_record_fuchsia_build_info_dir_profile_and_pgo(self) -> None:
        generated = workspace_utils.GeneratedWorkspaceFiles()

        bazel_args_dir = self._build_root / "bazel_args"
        bazel_args_dir.mkdir(parents=True, exist_ok=True)
        (bazel_args_dir / "host.json").write_text(json.dumps({"build": []}))
        (bazel_args_dir / "fuchsia.json").write_text(json.dumps({"build": []}))

        pgo_file = self._build_root / "pgo.profdata.real"
        pgo_file.write_bytes(b"DATA")

        profile_list_file = self._root / "extra_profile.list"
        profile_list_file.write_text(
            "# Comment line\n"
            "source:extra/file.cc\n"
            "source:../../src/baz/*=skip\n"
            "source:fidling/gen/sdk/fidl/fuchsia.io/*\n"
        )

        cts_list_file = self._root / "build/config/profile/profile-cts.list"
        cts_list_file.parent.mkdir(parents=True, exist_ok=True)
        cts_list_file.write_text(
            "default:skip\n"
            "source:../../sdk/*\n"
            "source:../../zircon/system/ulib/*\n"
            "source:fidling/*\n"
        )

        main_args_path = self._build_root / "gn_build_variables_for_bazel.json"
        main_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "profile_source_files",
                        "type": "array_of_strings",
                        "value": ["//src/foo/*", "//src/{{tmpl}}/bar.cc"],
                    },
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "dont_profile_source_files",
                        "type": "array_of_strings",
                        "value": ["//prebuilt/*", "//vendor/{foo}/*"],
                    },
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "profile_source_files_list_files",
                        "type": "array_of_strings",
                        "value": ["extra_profile.list"],
                    },
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "pgo_profile_path",
                        "type": "string",
                        "value": str(pgo_file),
                    },
                ]
            )
        )

        default_configs_dir = self._build_root / "bazel_default_configs"
        default_configs_dir.mkdir(parents=True)
        (default_configs_dir / "fuchsia.json").write_text("{}")
        (default_configs_dir / "host.json").write_text("{}")

        GnBuildArgs.record_fuchsia_build_info_dir(
            self._root, self._build_root, generated
        )

        generated_json = json.loads(generated.to_json())
        self.assertEqual(
            generated_json["profile-source-files.list"]["content"],
            "\n".join(
                (
                    r"source:extra/file.cc",
                    r"source:src/baz/*=skip",
                    r"source:./src/baz/*=skip",
                    r"source:bazel-out/*/bin/src/baz/*=skip",
                    r"source:bazel-out/*/bin/sdk/fidl/fuchsia.io/*",
                    r"source:fuchsia_build_generated/fidling/gen/sdk/fidl/fuchsia.io/*",
                    r"default:skip",
                    r"source:src/foo/*",
                    r"source:./src/foo/*",
                    r"source:bazel-out/*/bin/src/foo/*",
                    r"source:src/\{\{tmpl\}\}/bar.cc",
                    r"source:./src/\{\{tmpl\}\}/bar.cc",
                    r"source:bazel-out/*/bin/src/\{\{tmpl\}\}/bar.cc",
                    r"source:prebuilt/*=skip",
                    r"source:./prebuilt/*=skip",
                    r"source:bazel-out/*/bin/prebuilt/*=skip",
                    r"source:vendor/\{foo\}/*=skip",
                    r"source:./vendor/\{foo\}/*=skip",
                    r"source:bazel-out/*/bin/vendor/\{foo\}/*=skip",
                )
            )
            + "\n",
        )
        self.assertEqual(
            generated_json["profile-cts.list"]["content"],
            "\n".join(
                (
                    "default:skip",
                    "source:sdk/*",
                    "source:./sdk/*",
                    "source:bazel-out/*/bin/sdk/*",
                    "source:external/*fuchsia_sdk/pkg/*",
                    "source:bazel-out/*/bin/external/*fuchsia_sdk/pkg/*",
                    "source:external/fuchsia_in_tree_idk+/pkg/*",
                    "source:bazel-out/*/bin/external/fuchsia_in_tree_idk+/pkg/*",
                    "source:zircon/system/ulib/*",
                    "source:./zircon/system/ulib/*",
                    "source:bazel-out/*/bin/zircon/system/ulib/*",
                    "source:bazel-out/*/bin/*bindings/cpp/*",
                    "source:bazel-out/*/bin/*bindings/hlcpp/*",
                    "source:bazel-out/*/bin/*/_virtual_includes/*_cpp/*",
                    "source:bazel-out/*/bin/*/_virtual_includes/*_hlcpp/*",
                    "source:bazel-out/*/bin/*_banjo_gen/*",
                    "source:bazel-out/*/bin/*/_virtual_includes/*_banjo_*/*",
                    "source:bazel-out/*/bin/external/*fuchsia_sdk/fidl/*",
                    "source:bazel-out/*/genfiles/external/*fuchsia_sdk/fidl/*",
                    "source:bazel-out/*/bin/external/fuchsia_in_tree_idk+/fidl/*",
                    "source:fuchsia_build_generated/fidling/*",
                )
            )
            + "\n",
        )
        self.assertEqual(
            generated_json["pgo.profdata"]["type"],
            "symlink",
        )

        # Full-tree profile_source_files == ["//*"] must guard bazel-out/* and
        # external/* from instrumentation, and a missing pgo_profile_path must
        # fail loudly instead of creating a 0-byte placeholder.
        main_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "profile_source_files",
                        "type": "array_of_strings",
                        "value": ["//*"],
                    },
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "dont_profile_source_files",
                        "type": "array_of_strings",
                        "value": ["//prebuilt/*"],
                    },
                ]
            )
        )
        full_generated = workspace_utils.GeneratedWorkspaceFiles()
        GnBuildArgs.record_fuchsia_build_info_dir(
            self._root, self._build_root, full_generated
        )
        full_json = json.loads(full_generated.to_json())
        self.assertEqual(
            full_json["profile-source-files.list"]["content"],
            "\n".join(
                (
                    "source:*",
                    "source:bazel-out/*=skip",
                    "source:./bazel-out/*=skip",
                    "source:external/*=skip",
                    "source:./external/*=skip",
                    "source:fuchsia_build_generated/*=skip",
                    "source:./fuchsia_build_generated/*=skip",
                    "source:prebuilt/*=skip",
                    "source:./prebuilt/*=skip",
                    "source:bazel-out/*/bin/prebuilt/*=skip",
                )
            )
            + "\n",
        )

        # Missing profile_source_files_list_files entry must also fail fast.
        main_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "profile_source_files_list_files",
                        "type": "array_of_strings",
                        "value": ["does_not_exist.list"],
                    },
                ]
            )
        )
        with self.assertRaises(FileNotFoundError):
            GnBuildArgs.record_fuchsia_build_info_dir(
                self._root,
                self._build_root,
                workspace_utils.GeneratedWorkspaceFiles(),
            )

        main_args_path.write_text(
            json.dumps(
                [
                    {
                        "location": "//build/config/profile/config.gni",
                        "name": "pgo_profile_path",
                        "type": "string",
                        "value": str(
                            self._build_root / "does_not_exist.profdata"
                        ),
                    },
                ]
            )
        )
        with self.assertRaises(FileNotFoundError):
            GnBuildArgs.record_fuchsia_build_info_dir(
                self._root,
                self._build_root,
                workspace_utils.GeneratedWorkspaceFiles(),
            )

    def test_generate_platforms_flags_bzl(self) -> None:
        bazel_args_dir = self._build_root / "bazel_args"
        bazel_args_dir.mkdir(parents=True, exist_ok=True)
        (bazel_args_dir / "host.json").write_text(
            json.dumps({"build": ["--host-flag1", "--host-flag2"]})
        )
        (bazel_args_dir / "fuchsia.json").write_text(
            json.dumps({"build": ["--target-flag1"]})
        )

        content = GnBuildArgs.generate_platforms_flags_bzl(self._build_root)
        expected = r"""# AUTO-GENERATED BY FUCHSIA BUILD - DO NOT EDIT

fuchsia_has_lto = False
host_has_lto = False

platform_flags_map = {
    "linux_x64": [
        "--host-flag1",
        "--host-flag2",
        "--cpu=x86_64",
    ],
    "linux_arm64": [
        "--host-flag1",
        "--host-flag2",
        "--cpu=aarch64",
    ],
    "linux_starnix_x64": [
        "--host-flag1",
        "--host-flag2",
        "--cpu=x86_64",
    ],
    "linux_starnix_arm64": [
        "--host-flag1",
        "--host-flag2",
        "--cpu=aarch64",
    ],
    "linux_starnix_riscv64": [
        "--host-flag1",
        "--host-flag2",
        "--cpu=riscv64",
    ],
    "fuchsia_sdk_x64": [
        "--target-flag1",
        "--cpu=x86_64",
    ],
    "fuchsia_sdk_arm64": [
        "--target-flag1",
        "--cpu=aarch64",
    ],
    "fuchsia_sdk_riscv64": [
        "--target-flag1",
        "--cpu=riscv64",
    ],
    "fuchsia_platform_x64": [
        "--target-flag1",
        "--cpu=x86_64",
    ],
    "fuchsia_platform_arm64": [
        "--target-flag1",
        "--cpu=aarch64",
    ],
    "fuchsia_platform_riscv64": [
        "--target-flag1",
        "--cpu=riscv64",
    ],
}
"""
        self.maxDiff = None
        self.assertEqual(content, expected)

        # Test when has_lto is enabled in fuchsia.json
        (bazel_args_dir / "fuchsia.json").write_text(
            json.dumps({"build": ["--target-flag1"], "has_lto": True})
        )
        content_lto = GnBuildArgs.generate_platforms_flags_bzl(self._build_root)
        expected_lto = expected.replace(
            "fuchsia_has_lto = False", "fuchsia_has_lto = True"
        )
        self.assertEqual(content_lto, expected_lto)

        # Test when has_lto is also enabled in host.json
        (bazel_args_dir / "host.json").write_text(
            json.dumps(
                {"build": ["--host-flag1", "--host-flag2"], "has_lto": True}
            )
        )
        content_both_lto = GnBuildArgs.generate_platforms_flags_bzl(
            self._build_root
        )
        expected_both_lto = expected_lto.replace(
            "host_has_lto = False", "host_has_lto = True"
        )
        self.assertEqual(content_both_lto, expected_both_lto)


class GnTargetsDirTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_simple(self) -> None:
        build_dir = self._root / "build"
        build_dir.mkdir()

        entries = workspace_utils.BazelPackageAndTargetToGnInputsEntriesMap(
            {
                "src/drivers/virtio": workspace_utils.BazelTargetGnInputsEntriesMap(
                    {
                        "package": workspace_utils.GnTargetsDirectoryManifestEntry(
                            bazel_name="package",
                            bazel_package="src/drivers/virtio",
                            generator_label="//src/drivers/virtio:package-archive(//build/toolchain/fuchsia:x64)",
                            output_files=["obj/src/drivers/virtio/package.far"],
                            license_spdx_file="obj/src/drivers/virtio/package-archive.licenses.spdx.json",
                        ),
                    }
                ),
                "bundles/assembly": workspace_utils.BazelTargetGnInputsEntriesMap(
                    {
                        "eng.bazel_inputs": workspace_utils.GnTargetsDirectoryManifestEntry(
                            bazel_name="eng.bazel_inputs",
                            bazel_package="bundles/assembly",
                            generator_label="//bundles/assembly:eng.platform_artifacts(//build/toolchain/fuchsia:x64)",
                            output_directory="obj/bundles/assembly/eng/platform_artifacts",
                            license_spdx_file="obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json",
                        ),
                    }
                ),
            }
        )

        all_licenses_path = self._root / "all_licenses.spdx.json"
        all_licenses_path.write_text("")

        generated = workspace_utils.GeneratedWorkspaceFiles()
        workspace_utils.record_gn_targets_dir_from_entries(
            generated, build_dir, entries, all_licenses_path
        )

        generated_json = json.loads(generated.to_json())
        self.maxDiff = None
        self.assertListEqual(
            sorted(generated_json.keys()),
            [
                "BUILD.bazel",
                "MODULE.bazel",
                "_files/obj/bundles/assembly/eng/platform_artifacts",
                "_files/obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json",
                "_files/obj/src/drivers/virtio/package-archive.licenses.spdx.json",
                "_files/obj/src/drivers/virtio/package.far",
                "all_license_files.txt",
                "all_licenses.spdx.json",
                "bundles/assembly/BUILD.bazel",
                "bundles/assembly/_files",
                "src/drivers/virtio/BUILD.bazel",
                "src/drivers/virtio/_files",
            ],
        )

        self.assertEqual(
            generated_json["BUILD.bazel"]["content"],
            dedent(
                """\
            # AUTO-GENERATED - DO NOT EDIT
            load("@rules_license//rules:license.bzl", "license")

            # This contains information about all the licenses of all
            # Ninja outputs exposed in this repository.
            # IMPORTANT: package_name *must* be "Legacy Ninja Build Outputs"
            # as several license pipeline exception files hard-code this under //vendor/...
            license(
                name = "all_licenses_spdx_json",
                package_name = "Legacy Ninja Build Outputs",
                license_text = "all_licenses.spdx.json",
                visibility = ["//visibility:public"]
            )
            """
            ),
        )

        self.assertEqual(
            generated_json["MODULE.bazel"]["content"],
            dedent(
                """\
                # AUTO-GENERATED - DO NOT EDIT

                module(name = "gn_targets", version = "1")

                bazel_dep(name = "rules_license", version = "1.0.0")"""
            ),
        )

        self.assertDictEqual(
            generated_json["all_licenses.spdx.json"],
            {
                "target": str(all_licenses_path.resolve()),
                "type": "symlink",
            },
        )

        self.assertDictEqual(
            generated_json[
                "_files/obj/src/drivers/virtio/package-archive.licenses.spdx.json"
            ],
            {
                "target": str(
                    build_dir
                    / "obj/src/drivers/virtio/package-archive.licenses.spdx.json"
                ),
                "type": "raw_symlink",
            },
        )

        self.assertDictEqual(
            generated_json["_files/obj/src/drivers/virtio/package.far"],
            {
                "target": str(build_dir / "obj/src/drivers/virtio/package.far"),
                "type": "raw_symlink",
            },
        )

        self.assertDictEqual(
            generated_json[
                "_files/obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json"
            ],
            {
                "target": str(
                    build_dir
                    / "obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json"
                ),
                "type": "raw_symlink",
            },
        )

        self.assertDictEqual(
            generated_json[
                "_files/obj/bundles/assembly/eng/platform_artifacts"
            ],
            {
                "target": str(
                    build_dir / "obj/bundles/assembly/eng/platform_artifacts"
                ),
                "type": "raw_symlink",
            },
        )

        self.assertDictEqual(
            generated_json["src/drivers/virtio/_files"],
            {
                "target": "../../../_files",
                "type": "raw_symlink",
            },
        )

        self.assertDictEqual(
            generated_json["bundles/assembly/_files"],
            {
                "target": "../../_files",
                "type": "raw_symlink",
            },
        )

        self.assertEqual(
            generated_json["bundles/assembly/BUILD.bazel"]["content"],
            dedent(
                """\
            # AUTO-GENERATED - DO NOT EDIT

            load("@rules_license//rules:license.bzl", "license")

            package(default_visibility = ["//visibility:public"])

            # From GN target: //bundles/assembly:eng.platform_artifacts(//build/toolchain/fuchsia:x64)
            license(
                name = "eng.bazel_inputs.license",
                package_name = "Legacy Ninja Build Outputs",
                license_text = "_files/obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json",
            )
            filegroup(
                name = "eng.bazel_inputs",
                applicable_licenses = [":eng.bazel_inputs.license"],
                srcs = glob(["_files/obj/bundles/assembly/eng/platform_artifacts/**"], exclude_directories=1, allow_empty=True),
            )
            alias(
                name = "eng.bazel_inputs.directory",
                actual = "_files/obj/bundles/assembly/eng/platform_artifacts",
            )
            """
            ),
        )

        empty_dir_generated = workspace_utils.GeneratedWorkspaceFiles()
        workspace_utils.record_gn_targets_dir_from_entries(
            empty_dir_generated,
            build_dir,
            entries,
            all_licenses_path,
            empty_output_directories=True,
        )
        empty_dir_json = json.loads(empty_dir_generated.to_json())
        self.assertEqual(
            empty_dir_json["bundles/assembly/BUILD.bazel"]["content"],
            dedent(
                """\
            # AUTO-GENERATED - DO NOT EDIT

            load("@rules_license//rules:license.bzl", "license")

            package(default_visibility = ["//visibility:public"])

            # From GN target: //bundles/assembly:eng.platform_artifacts(//build/toolchain/fuchsia:x64)
            license(
                name = "eng.bazel_inputs.license",
                package_name = "Legacy Ninja Build Outputs",
                license_text = "_files/obj/bundles/assembly/eng/platform_artifacts/eng.platform_artifacts.licenses.spdx.json",
            )
            filegroup(
                name = "eng.bazel_inputs",
                applicable_licenses = [":eng.bazel_inputs.license"],
                srcs = [],
            )
            alias(
                name = "eng.bazel_inputs.directory",
                actual = "_files/obj/bundles/assembly/eng/platform_artifacts",
            )
            """
            ),
        )
        self.assertEqual(
            empty_dir_json["src/drivers/virtio/BUILD.bazel"]["content"],
            generated_json["src/drivers/virtio/BUILD.bazel"]["content"],
        )

        self.assertEqual(
            generated_json["src/drivers/virtio/BUILD.bazel"]["content"],
            dedent(
                """\
            # AUTO-GENERATED - DO NOT EDIT

            load("@rules_license//rules:license.bzl", "license")

            package(default_visibility = ["//visibility:public"])

            # From GN target: //src/drivers/virtio:package-archive(//build/toolchain/fuchsia:x64)
            license(
                name = "package.license",
                package_name = "Legacy Ninja Build Outputs",
                license_text = "_files/obj/src/drivers/virtio/package-archive.licenses.spdx.json",
            )
            filegroup(
                name = "package",
                applicable_licenses = [":package.license"],
                srcs = ["_files/obj/src/drivers/virtio/package.far"],
            )
            """
            ),
        )


class CheckRegeneratorInputsUpdatesTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)
        self.build_dir = self._root / "build_dir"
        self.build_dir.mkdir()

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_missing_inputs_file(self) -> None:
        self.build_dir / "inputs.txt"
        updates = workspace_utils.check_regenerator_inputs_updates(
            self.build_dir, "inputs.txt"
        )
        self.assertSetEqual(updates, {"inputs.txt"})

    def test_no_inputs_changed(self) -> None:
        input1 = self._root / "input1"
        input1.write_text("hi")
        input2 = self._root / "input2"
        input2.write_text("hello")

        inputs_path = self.build_dir / "inputs.txt"
        inputs_path.write_text("../input1\n../input2\n")

        updates = workspace_utils.check_regenerator_inputs_updates(
            self.build_dir, "inputs.txt"
        )

        self.assertSetEqual(updates, set())

    def test_inputs_changed(self) -> None:
        input1 = self._root / "input1"
        input1.write_text("hi")
        input2 = self._root / "input2"
        input2.write_text("hello")

        inputs_path = self.build_dir / "inputs.txt"
        inputs_path.write_text("../input1\n../input2\n")

        inputs_ts = inputs_path.stat().st_mtime
        new_ts = inputs_ts + 1.5

        # Force a timestamp update on the first input file.
        os.utime(input1, times=(new_ts, new_ts))

        updates = workspace_utils.check_regenerator_inputs_updates(
            self.build_dir, "inputs.txt"
        )

        self.assertSetEqual(updates, {"../input1"})

        # Do the same for the second input file.
        os.utime(input2, times=(new_ts, new_ts))

        updates = workspace_utils.check_regenerator_inputs_updates(
            self.build_dir, "inputs.txt"
        )

        self.assertSetEqual(updates, {"../input1", "../input2"})

        # Update the inputs.txt timestamp too.
        os.utime(inputs_path, times=(new_ts, new_ts))

        updates = workspace_utils.check_regenerator_inputs_updates(
            self.build_dir, "inputs.txt"
        )

        self.assertSetEqual(updates, set())


class RepositoryNameTest(unittest.TestCase):
    def test_repository_name(self) -> None:
        for label, expected_repo_name in [
            ("@foo//path/to:target", "foo"),
            ("@@bar//:root", "bar"),
            ("@@rules_python+//path:to/target", "rules_python+"),
            ("@@rules_rust+1.3//:root", "rules_rust+1.3"),
            ("@@foo+bar+baz//extension:target", "foo+bar+baz"),
        ]:
            self.assertEqual(
                workspace_utils.repository_name(label), expected_repo_name
            )

    def test_innermost_repository_name(self) -> None:
        for label, expected_repo_name in [
            ("@foo//path/to:target", "foo"),
            ("@@bar//:root", "bar"),
            ("@@rules_python+//path:to/target", "rules_python+"),
            ("@@rules_rust+1.3//:root", "rules_rust+1.3"),
            ("@@rules_java++toolchains+local_jdk//some:path", "local_jdk"),
            (
                "@@bazel_tools+remote_coverage_tools_extension+remote_coverage_tools//:root",
                "remote_coverage_tools",
            ),
        ]:
            self.assertEqual(
                workspace_utils.innermost_repository_name(label),
                expected_repo_name,
            )


class BazelrcFromGnConfigGeneratorTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_1(self) -> None:
        # Generate mock version of the config JSON files.
        bazel_args_dir = self._root / "bazel_args"
        bazel_args_dir.mkdir()

        # Create configurations and their content.
        platforms = [
            "host",
            "fuchsia",  # Legacy alias for "fuchsia_sdk".
            "fuchsia_sdk",
            "fuchsia_platform",
            "linux_first_cpu",
            "fuchsia_sdk_second_cpu",
        ]

        configs = {
            "host": {
                "common": ["--first_flag", "--second_flag"],
                "build": ["--third_flag", "--fourth_flag"],
                "remote_build": ["--remote_flag"],
                "current_os": "linux",
                "current_cpu": "first_cpu",
            },
            "fuchsia": {
                "common": ["--common_flag"],
                "build": ["--configured_flag"],
                "remote_build": ["--remote_flag2"],
                "current_os": "fuchsia",
                "current_cpu": "second_cpu",
            },
        }
        for config_name, values in configs.items():
            config_file = bazel_args_dir / f"{config_name}.json"
            with config_file.open("w") as f:
                json.dump(values, f)

        generator = BazelrcFromGnConfigGenerator(platforms)
        output = generator.generate_bazelrc(self._root)

        self.maxDiff = None
        self.assertEqual(
            output,
            r"""# Auto-generated lists of --config=<name> settings, do not edit!
common:host_config_args --first_flag --second_flag
common:fuchsia_config_args --common_flag
common:host --config=host_config_args --platforms=//build/bazel/platforms:host
common:fuchsia --config=fuchsia_config_args --platforms=//build/bazel/platforms:fuchsia_sdk_second_cpu
common:fuchsia_sdk --config=fuchsia_config_args --platforms=//build/bazel/platforms:fuchsia_sdk_second_cpu
common:fuchsia_platform --config=fuchsia_config_args --platforms=//build/bazel/platforms:fuchsia_platform_second_cpu
common:linux_first_cpu --config=host_config_args --platforms=//build/bazel/platforms:linux_first_cpu
common:fuchsia_sdk_second_cpu --config=fuchsia_config_args --platforms=//build/bazel/platforms:fuchsia_sdk_second_cpu
""",
        )


class GenerateFuchsiaPlatformSysrootRepositoryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)
        (self._root / ".jiri_manifest").write_text("")
        self._sysroot_json_path = self._root / "sysroot.json"
        self._repository_dir = self._root / "repository"
        self._build_dir = self._root / "build_dir"
        self._build_dir.mkdir()

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_generate_fuchsia_platform_sysroot_repository_with_dist_targets(
        self,
    ) -> None:
        sysroot_entries = [
            {"source": "../src/foo.h", "dest": "include/foo.h"},
            {"source": "obj/libfoo.so", "dest": "lib/libfoo.so"},
            {"source": "user.libc_x64/libc.so", "dest": "dist/lib/ld.so.1"},
            {"source": "user.libc_x64/libc.so.debug", "dest": "debug/libc.so"},
            {
                "source": "user.libc_x64-asan/libc.so",
                "dest": "dist/lib/asan/ld.so.1",
            },
            {
                "source": "user.libc_x64-asan/libc.so.debug",
                "dest": "debug/asan/libc.so",
            },
        ]
        with self._sysroot_json_path.open("w") as f:
            json.dump(sysroot_entries, f)

        workspace_utils.generate_fuchsia_platform_sysroot_repository(
            self._repository_dir,
            "test_sysroot_repo_name",
            self._sysroot_json_path,
            "x64",
            self._build_dir,
        )

        build_bazel = self._repository_dir / "BUILD.bazel"
        self.assertTrue(build_bazel.exists())
        self.assertTrue((self._repository_dir / "LICENSE").is_symlink())

        self.maxDiff = None
        self.assertEqual(
            build_bazel.read_text(),
            """# AUTO-GENERATED - DO NOT EDIT

load(
    "@fuchsia_rules_common//debug_symbols:debug_symbols.bzl",
    "fuchsia_unstripped_binary",
)
load("@rules_license//rules:license.bzl", "license")

package(default_applicable_licenses = [":license"])

license(
    name = "license",
    license_kinds = ["@rules_license//licenses/spdx:BSD-2-Clause"],
    license_text = "LICENSE",
)

exports_files(["sysroot/empty"])

filegroup(
    name = "sysroot_header_files",
    srcs = [
        "sysroot/include/foo.h",
    ],
    visibility = ["//visibility:public"]
)

filegroup(
    name = "sysroot_library_files",
    srcs = [
        "sysroot/lib/libfoo.so",
    ],
    visibility = ["//visibility:public"]
)

fuchsia_unstripped_binary(
    name = "sysroot_library_dist.novariant",
    dest = "lib/ld.so.1",
    stripped_file = "sysroot/dist/lib/ld.so.1",
    unstripped_file = "sysroot/debug/libc.so",
    target_compatible_with = [
        "@platforms//os:fuchsia",
        "@platforms//cpu:x86_64",
    ],
    visibility = ["//visibility:public"],
)

fuchsia_unstripped_binary(
    name = "sysroot_library_dist.asan",
    dest = "lib/asan/ld.so.1",
    stripped_file = "sysroot/dist/lib/asan/ld.so.1",
    unstripped_file = "sysroot/debug/asan/libc.so",
    target_compatible_with = [
        "@platforms//os:fuchsia",
        "@platforms//cpu:x86_64",
    ],
    visibility = ["//visibility:public"],
)

alias(
    name = "sysroot_library_dist",
    actual = select({
        "@@//build/bazel/toolchains/clang:asan_variant": ":sysroot_library_dist.asan",
        "@@//build/bazel/toolchains/clang:novariant": ":sysroot_library_dist.novariant",
    }),
    visibility = ["//visibility:public"],
)
""",
        )

        module_bazel = self._repository_dir / "MODULE.bazel"
        self.assertEqual(
            module_bazel.read_text(),
            dedent(
                f"""\
                module(name = "test_sysroot_repo_name")

                bazel_dep(name = "fuchsia_rules_common", version = "")
                local_path_override(
                    module_name = "fuchsia_rules_common",
                    path = "{self._root}/build/bazel_sdk/fuchsia_rules_common",
                )
                bazel_dep(name = "platforms", version = "1.1.0")
                bazel_dep(name = "rules_license", version = "1.0.0")
                """
            ),
        )

        os.utime(build_bazel, (1000, 1000))
        os.utime(module_bazel, (1000, 1000))
        workspace_utils.generate_fuchsia_platform_sysroot_repository(
            self._repository_dir,
            "test_sysroot_repo_name",
            self._sysroot_json_path,
            "x64",
            self._build_dir,
        )
        self.assertEqual(build_bazel.stat().st_mtime, 1000)
        self.assertEqual(module_bazel.stat().st_mtime, 1000)

        # Changing an input should rewrite only the affected file.
        self._sysroot_json_path.write_text("[]")
        workspace_utils.generate_fuchsia_platform_sysroot_repository(
            self._repository_dir,
            "test_sysroot_repo_name",
            self._sysroot_json_path,
            "x64",
            self._build_dir,
        )
        self.assertNotEqual(build_bazel.stat().st_mtime, 1000)
        self.assertEqual(module_bazel.stat().st_mtime, 1000)

    def test_generate_fuchsia_platform_sysroot_repository_maps_all_newly_added_variants(
        self,
    ) -> None:
        sysroot_entries = [
            {"source": "user.libc_x64/libc.so", "dest": "dist/lib/ld.so.1"},
            {"source": "user.libc_x64/libc.so.debug", "dest": "debug/libc.so"},
            {
                "source": "user.libc_x64-asan/libc.so",
                "dest": "dist/lib/asan/ld.so.1",
            },
            {
                "source": "user.libc_x64-asan/libc.so.debug",
                "dest": "debug/asan/libc.so",
            },
            {
                "source": "user.libc_x64/libc.so",
                "dest": "dist/lib/heapdump/ld.so.1",
            },
            {
                "source": "user.libc_x64/libc.so.debug",
                "dest": "debug/heapdump/libc.so",
            },
            {
                "source": "user.libc_x64-coverage-cts/libc.so",
                "dest": "dist/lib/coverage-cts/ld.so.1",
            },
            {
                "source": "user.libc_x64-coverage-cts/libc.so.debug",
                "dest": "debug/coverage-cts/libc.so",
            },
            {
                "source": "user.libc_x64-profile-use/libc.so",
                "dest": "dist/lib/profile-use/ld.so.1",
            },
            {
                "source": "user.libc_x64-profile-use/libc.so.debug",
                "dest": "debug/profile-use/libc.so",
            },
            {
                "source": "user.libc_x64-profile-use-rust/libc.so",
                "dest": "dist/lib/profile-use-rust/ld.so.1",
            },
            {
                "source": "user.libc_x64-profile-use-rust/libc.so.debug",
                "dest": "debug/profile-use-rust/libc.so",
            },
        ]
        with self._sysroot_json_path.open("w") as f:
            json.dump(sysroot_entries, f)

        workspace_utils.generate_fuchsia_platform_sysroot_repository(
            self._repository_dir,
            "test_sysroot_repo_name",
            self._sysroot_json_path,
            "x64",
            self._build_dir,
        )

        build_bazel_content = (self._repository_dir / "BUILD.bazel").read_text()
        self.assertIn("sysroot_library_dist.novariant", build_bazel_content)
        self.assertIn("sysroot_library_dist.asan", build_bazel_content)
        self.assertIn("sysroot_library_dist.heapdump", build_bazel_content)
        self.assertIn("sysroot_library_dist.coverage-cts", build_bazel_content)
        self.assertIn("sysroot_library_dist.profile-use", build_bazel_content)
        self.assertIn(
            "sysroot_library_dist.profile-use-rust", build_bazel_content
        )

    def test_generate_fuchsia_platform_sysroot_repository_rejects_unmapped_variant(
        self,
    ) -> None:
        sysroot_entries = [
            {
                "source": "user.libc_x64-unmapped/libc.so",
                "dest": "dist/lib/unmapped-variant/ld.so.1",
            },
            {
                "source": "user.libc_x64-unmapped/libc.so.debug",
                "dest": "debug/unmapped-variant/libc.so",
            },
        ]
        with self._sysroot_json_path.open("w") as f:
            json.dump(sysroot_entries, f)

        with self.assertRaisesRegex(
            ValueError, "Unmapped sysroot variant 'unmapped-variant'"
        ):
            workspace_utils.generate_fuchsia_platform_sysroot_repository(
                self._repository_dir,
                "test_sysroot_repo_name",
                self._sysroot_json_path,
                "x64",
                self._build_dir,
            )


class GenerateFuchsiaWorkspaceTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)
        self._fuchsia_dir = self._root / "fuchsia"
        self._fuchsia_dir.mkdir()
        self._build_dir = self._root / "out"
        self._top_dir = self._build_dir / "gen/build/bazel"
        self._workspace_dir = self._top_dir / "workspace"
        self._external_dir = self._top_dir / "output_base/external"
        self._file_content = "initial"

        def fake_record_fuchsia_workspace(
            generated: workspace_utils.GeneratedWorkspaceFiles,
            **kwargs: T.Any,
        ) -> None:
            generated.record_file_content(
                "workspace/MODULE.bazel", self._file_content
            )

        record_patch = mock.patch.object(
            workspace_utils,
            "record_fuchsia_workspace",
            side_effect=fake_record_fuchsia_workspace,
            autospec=True,
            spec_set=True,
        )
        patches = [
            mock.patch.object(
                build_utils,
                "find_host_binary_path",
                return_value="/bin/git",
            ),
            mock.patch.object(
                build_utils,
                "get_bazel_relative_topdir",
                return_value=("gen/build/bazel", set()),
            ),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)
        self._record_fuchsia_workspace_mock = record_patch.start()
        self.addCleanup(record_patch.stop)

    def tearDown(self) -> None:
        self._td.cleanup()

    def _generate(self) -> None:
        workspace_utils.generate_fuchsia_workspace(
            self._fuchsia_dir, self._build_dir
        )

    def test_regenerates_only_when_inputs_change(self) -> None:
        self._generate()
        module_bazel = self._workspace_dir / "MODULE.bazel"
        self.assertEqual(module_bazel.read_text(), "initial")

        # Simulate state created by a running Bazel server.
        workspace_marker = self._workspace_dir / "marker"
        workspace_marker.write_text("")
        external_marker = self._external_dir / "marker"
        external_marker.parent.mkdir(parents=True, exist_ok=True)
        external_marker.write_text("")

        # The workspace and external repositories must be preserved when
        # nothing changed, otherwise the Bazel server's working directory is
        # deleted and all external repositories must be re-fetched.
        self._generate()
        self.assertTrue(workspace_marker.exists())
        self.assertTrue(external_marker.exists())

        self._file_content = "updated"
        self._generate()
        self.assertEqual(module_bazel.read_text(), "updated")
        self.assertFalse(workspace_marker.exists())
        self.assertFalse(external_marker.exists())

    def test_ignores_convenience_symlinks_added_after_initial_generation(
        self,
    ) -> None:
        (self._fuchsia_dir / "src").mkdir()
        self._generate()
        workspace_marker = self._workspace_dir / "marker"
        workspace_marker.write_text("")
        external_marker = self._external_dir / "marker"
        external_marker.parent.mkdir(parents=True, exist_ok=True)
        external_marker.write_text("")

        # Simulate convenience symlinks created by //build/regenerator.py and
        # `fx setup-go` after the initial workspace generation.
        for name in (
            "compile_commands.json",
            "rust-project.json",
            "pyrightconfig.base.json",
            "go.mod",
            "go.sum",
            "bazel-workspace",
            "bazel-bin",
            "bazel-out",
            "bazel-repos",
        ):
            (self._fuchsia_dir / name).symlink_to(self._build_dir / name)

        self._generate()
        self.assertTrue(workspace_marker.exists())
        self.assertTrue(external_marker.exists())
        for name in (
            "compile_commands.json",
            "rust-project.json",
            "pyrightconfig.base.json",
            "go.mod",
            "go.sum",
        ):
            self.assertFalse(os.path.lexists(self._workspace_dir / name))

    def test_toplevel_listing_change_preserves_workspace_and_external(
        self,
    ) -> None:
        (self._fuchsia_dir / "src").mkdir()
        self._generate()

        module_bazel = self._workspace_dir / "MODULE.bazel"
        os.utime(module_bazel, ns=(1000, 1000))
        external_marker = self._external_dir / "marker"
        external_marker.parent.mkdir(parents=True, exist_ok=True)
        external_marker.write_text("")
        # Bazel's own convenience symlink in workspace/ must not be pruned.
        bazel_bin_target = self._top_dir / "output_base/execroot/_main/bin"
        bazel_bin_link = self._workspace_dir / "bazel-bin"
        bazel_bin_link.symlink_to(bazel_bin_target)
        # Broken top-level checkout link (e.g. from another machine) must be pruned.
        stale_link = self._workspace_dir / "__action_home__old"
        build_utils.force_symlink(
            stale_link, self._fuchsia_dir / "__action_home__old"
        )

        # Transient top-level entries (editor settings, temporary action HOME
        # dirs) and colliding names must not invalidate generated-info.json.
        (self._fuchsia_dir / "__action_home__123").mkdir()
        (self._fuchsia_dir / ".vscode").mkdir()
        (self._fuchsia_dir / "MODULE.bazel").write_text("stray")
        self._generate()

        self.assertTrue(external_marker.exists())
        self.assertEqual(module_bazel.stat().st_mtime_ns, 1000)
        self.assertEqual(module_bazel.read_text(), "initial")
        self.assertTrue(os.path.islink(self._workspace_dir / ".vscode"))
        self.assertTrue(
            os.path.islink(self._workspace_dir / "__action_home__123")
        )
        self.assertTrue(os.path.islink(self._workspace_dir / "src"))
        self.assertTrue(os.path.islink(bazel_bin_link))
        self.assertFalse(os.path.lexists(stale_link))

        # Removing a top-level checkout dir prunes only its symlink.
        (self._fuchsia_dir / "__action_home__123").rmdir()
        self._generate()
        self.assertTrue(external_marker.exists())
        self.assertEqual(module_bazel.stat().st_mtime_ns, 1000)
        self.assertFalse(
            os.path.lexists(self._workspace_dir / "__action_home__123")
        )
        self.assertTrue(os.path.islink(self._workspace_dir / ".vscode"))
        self.assertTrue(os.path.islink(bazel_bin_link))

        # A real manifest change still cleans workspace/ and externals and
        # re-syncs top-level symlinks.
        self._file_content = "updated"
        self._generate()
        self.assertFalse(external_marker.exists())
        self.assertEqual(module_bazel.read_text(), "updated")
        self.assertTrue(os.path.islink(self._workspace_dir / ".vscode"))
        self.assertTrue(os.path.islink(self._workspace_dir / "src"))


class RecordAbseilCppRepositoryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_record_abseil_cpp_repository(self) -> None:
        abseil_src = self._root / "third_party/abseil-cpp/src"
        cctz_dir = abseil_src / "absl/time/internal/cctz"
        cctz_dir.mkdir(parents=True)
        (abseil_src / "MODULE.bazel").write_text(
            "module(name = 'abseil-cpp')\n"
        )
        (abseil_src / "absl/base").mkdir(parents=True)
        (cctz_dir / "src").mkdir()
        (cctz_dir / "BUILD.bazel").write_text(
            dedent(
                """\
                cc_library(
                    name = "time_zone",
                    deps = [
                        ":civil_time",
                        "//absl/base:config",
                    ] + select(
                        {
                            "//conditions:default": [],
                        },
                    ),
                )
                """
            )
        )

        generated = workspace_utils.GeneratedWorkspaceFiles()
        workspace_utils._record_abseil_cpp_repository(generated, self._root)
        generated_json = json.loads(generated.to_json())

        prefix = "workspace/fuchsia_build_generated/abseil-cpp"
        self.assertEqual(
            generated_json[f"{prefix}/MODULE.bazel"]["type"],
            "symlink",
        )
        self.assertEqual(
            generated_json[f"{prefix}/absl/base"]["type"],
            "symlink",
        )
        self.assertEqual(
            generated_json[f"{prefix}/absl/time/internal/cctz/src"]["type"],
            "symlink",
        )
        cctz_content = generated_json[
            f"{prefix}/absl/time/internal/cctz/BUILD.bazel"
        ]["content"]
        self.assertIn(
            '"@@//sdk/fidl/fuchsia.intl:fuchsia.intl_hlcpp"', cctz_content
        )
        self.assertIn('"@@//sdk/lib/async-loop:async-loop-cpp"', cctz_content)
        self.assertIn('"@@//sdk/lib/fdio:directory_headers"', cctz_content)


class RecordZlibRepositoryTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self._root = Path(self._td.name)

    def tearDown(self) -> None:
        self._td.cleanup()

    def test_record_zlib_repository(self) -> None:
        zlib_src = self._root / "third_party/zlib"
        zlib_src.mkdir(parents=True)
        (zlib_src / ".git").mkdir()
        (zlib_src / "MODULE.bazel").write_text("module(name = 'zlib')\n")
        (zlib_src / "BUILD.bazel").write_text("# upstream BUILD.bazel\n")
        (zlib_src / "zlib.h").write_text("/* header */\n")
        (zlib_src / "contrib").mkdir()

        overlay = self._root / "build/bazel/zlib.BUILD.bazel"
        overlay.parent.mkdir(parents=True)
        overlay.write_text("# fuchsia overlay\n")

        generated = workspace_utils.GeneratedWorkspaceFiles()
        workspace_utils._record_zlib_repository(generated, self._root)
        generated_json = json.loads(generated.to_json())

        prefix = "workspace/fuchsia_build_generated/zlib"
        self.assertNotIn(f"{prefix}/.git", generated_json)
        self.assertEqual(
            generated_json[f"{prefix}/MODULE.bazel"],
            {"type": "symlink", "target": str(zlib_src / "MODULE.bazel")},
        )
        self.assertEqual(
            generated_json[f"{prefix}/zlib.h"],
            {"type": "symlink", "target": str(zlib_src / "zlib.h")},
        )
        self.assertEqual(
            generated_json[f"{prefix}/contrib"],
            {"type": "symlink", "target": str(zlib_src / "contrib")},
        )
        self.assertEqual(
            generated_json[f"{prefix}/BUILD.bazel"],
            {"type": "symlink", "target": str(overlay)},
        )

    def test_record_zlib_repository_without_upstream_build_file(self) -> None:
        zlib_src = self._root / "third_party/zlib"
        zlib_src.mkdir(parents=True)
        (zlib_src / "MODULE.bazel").write_text("module(name = 'zlib')\n")

        overlay = self._root / "build/bazel/zlib.BUILD.bazel"
        overlay.parent.mkdir(parents=True)
        overlay.write_text("# fuchsia overlay\n")

        generated = workspace_utils.GeneratedWorkspaceFiles()
        workspace_utils._record_zlib_repository(generated, self._root)
        generated_json = json.loads(generated.to_json())

        prefix = "workspace/fuchsia_build_generated/zlib"
        self.assertEqual(
            generated_json[f"{prefix}/BUILD.bazel"],
            {"type": "symlink", "target": str(overlay)},
        )


if __name__ == "__main__":
    unittest.main()
