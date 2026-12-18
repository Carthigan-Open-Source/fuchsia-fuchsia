# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for test_rules_utils."""

import ast
import tempfile
import unittest
from pathlib import Path

from framework import FileContext, FileKind
from test_rules_utils import (
    _BZL_EXPORTS_CACHE,
    loaded_test_rules,
    normalize_module_label,
)


def _make_file_context(
    rel_path: str,
    contents: str,
    root: Path,
    fuchsia_dir: Path | None = None,
    subrepo_prefix: str = "",
) -> FileContext:
    return FileContext(
        path=rel_path,
        kind=FileKind.BUILD,
        tree=ast.parse(contents),
        lines=contents.splitlines(),
        root=root,
        fuchsia_dir=fuchsia_dir,
        subrepo_prefix=subrepo_prefix,
    )


class TestRulesUtilsTest(unittest.TestCase):
    def setUp(self) -> None:
        _BZL_EXPORTS_CACHE.clear()

    def test_normalize_module_label(self) -> None:
        self.assertEqual(
            normalize_module_label(":fx_test.bzl", "build/bazel/rules/testing"),
            "//build/bazel/rules/testing:fx_test.bzl",
        )
        self.assertEqual(
            normalize_module_label(":root.bzl", "."),
            "//:root.bzl",
        )
        self.assertEqual(
            normalize_module_label(
                "@//build/bazel/rules/host_tests:host_test.bzl", "src/foo"
            ),
            "//build/bazel/rules/host_tests:host_test.bzl",
        )

    def test_direct_leaf_rules_and_aliases(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            fc = _make_file_context(
                "build/bazel/rules/testing/BUILD.bazel",
                """
load(":fx_test.bzl", "fx_test")
load("//build/bazel/rules/host_tests:host_test.bzl", my_host = "host_test")
load("//build/bazel/rules/testing:fx_bootfs_test.bzl", "fx_bootfs_test")
load("//build/bazel/rules/rust:rustc_library.bzl", "rustc_library")
""",
                root=Path(tmpdir),
            )
            self.assertEqual(
                loaded_test_rules(fc),
                {
                    "fx_test": "device",
                    "my_host": "host",
                    "fx_bootfs_test": "bootfs",
                },
            )

    def test_transitive_bzl_wrappers_and_exclusions(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            root = Path(tmpdir)
            (root / "src" / "wrappers").mkdir(parents=True)
            (root / "src" / "wrappers" / "base.bzl").write_text(
                """
load("//build/bazel/rules/host_tests:host_test.bzl", "host_test")
load("//build/bazel/rules/host_tests:test_tags.bzl", "E2E_TAG")

def _impl(name, **kwargs):
    host_test(name = name, **kwargs)

base_host_test = macro(implementation = _impl)

def kwargs_only_host_test(**kwargs):
    host_test(**kwargs)

def e2e_wrapper_test(name, tags = [], **kwargs):
    host_test(name = name, tags = tags + [E2E_TAG], **kwargs)

def manual_list_test(name):
    host_test(name = name, tags = ["manual"])

def manual_concat_test(name, tags = []):
    host_test(name = name, tags = tags + ["manual"])

# Library macros that create an auxiliary `<name>_test` subtarget must not be
# classified as test wrapper macros.
def my_library(name, with_unit_tests = False, **kwargs):
    if with_unit_tests:
        host_test(name = name + "_test")
""",
                encoding="utf-8",
            )
            (root / "src" / "wrappers" / "outer.bzl").write_text(
                """
load(":base.bzl", "base_host_test", "manual_list_test")

def outer_host_test(name, **kwargs):
    base_host_test(name = name, **kwargs)

outer_alias = outer_host_test
""",
                encoding="utf-8",
            )
            fc = _make_file_context(
                "src/app/BUILD.bazel",
                """
load(
    "//src/wrappers:base.bzl",
    "base_host_test",
    "e2e_wrapper_test",
    "host_test",
    "kwargs_only_host_test",
    "manual_concat_test",
    "manual_list_test",
    "my_library",
)
load("//src/wrappers:outer.bzl", "outer_alias", "outer_host_test")
""",
                root=root,
            )
            # `host_test` is loaded (not defined/assigned) in base.bzl, so it
            # is not re-exported by base.bzl.
            self.assertEqual(
                loaded_test_rules(fc),
                {
                    "base_host_test": "host",
                    "e2e_wrapper_test": "e2e",
                    "kwargs_only_host_test": "host",
                    "outer_host_test": "host",
                    "outer_alias": "host",
                },
            )

    def test_cycle_and_subrepo_resolution(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            fuchsia_dir = Path(tmpdir) / "fuchsia"
            vendor_root = fuchsia_dir / "vendor" / "google"
            (fuchsia_dir / "build" / "rules").mkdir(parents=True)
            (vendor_root / "build" / "rules").mkdir(parents=True)
            (vendor_root / "pkg").mkdir(parents=True)
            (fuchsia_dir / "build" / "rules" / "custom.bzl").write_text(
                """
load("//build/bazel/rules/testing:fx_test.bzl", "fx_test")

def platform_test(name, **kwargs):
    fx_test(name = name, **kwargs)
""",
                encoding="utf-8",
            )
            # Colliding path inside vendor_root must NOT shadow //build/rules:custom.bzl.
            (vendor_root / "build" / "rules" / "custom.bzl").write_text(
                "def platform_test(name, **kwargs): pass\n",
                encoding="utf-8",
            )
            (vendor_root / "pkg" / "vendor_test.bzl").write_text(
                """
load("//build/rules:custom.bzl", "platform_test")

def vendor_device_test(name, **kwargs):
    platform_test(name = name, **kwargs)
""",
                encoding="utf-8",
            )
            # Cycle in a.bzl <-> b.bzl must terminate cleanly.
            (vendor_root / "pkg" / "a.bzl").write_text(
                'load(":b.bzl", "b_fn")\ndef a_fn(): b_fn()\n',
                encoding="utf-8",
            )
            (vendor_root / "pkg" / "b.bzl").write_text(
                'load(":a.bzl", "a_fn")\ndef b_fn(): a_fn()\n',
                encoding="utf-8",
            )

            fc = _make_file_context(
                "pkg/BUILD.bazel",
                """
load(":vendor_test.bzl", "vendor_device_test")
load(":a.bzl", "a_fn")
""",
                root=vendor_root,
                fuchsia_dir=fuchsia_dir,
                subrepo_prefix="vendor/google",
            )
            self.assertEqual(
                loaded_test_rules(fc),
                {"vendor_device_test": "device"},
            )


if __name__ == "__main__":
    unittest.main()
