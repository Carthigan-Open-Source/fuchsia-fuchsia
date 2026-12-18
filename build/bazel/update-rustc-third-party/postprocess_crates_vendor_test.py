#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Unit tests for postprocess_crates_vendor.py."""

import os
import pathlib
import sys
import tempfile
import textwrap
import unittest
from unittest import mock

sys.path.insert(0, os.path.dirname(__file__))

from postprocess_crates_vendor import (
    RESTRICTED_TARGET_VISIBILITY,
    UNRESTRICTED_TARGET_VISIBILITY,
    _apply_alias_visibility,
    apply_fuchsia_license,
    apply_icu_rustc_library,
    check_package_groups_exist,
    check_per_target_visibility,
    get_fuchsia_license_crate_packages,
    get_icu_rustc_library_crate_packages,
    get_icu_rustc_library_crates,
    get_restricted_crate_packages,
    get_rust_fuchsia_license_crates,
    get_rust_package_paths,
    get_rust_package_visibilities,
    is_generated_crate_build_file,
)
from postprocess_crates_vendor import main as postprocess_main
from postprocess_crates_vendor import (
    process_one,
    restrict_crate_package,
    rewrite_per_target_visibility,
    should_use_per_target_visibility,
)


class PostprocessCratesVendorTest(unittest.TestCase):
    def test_get_rust_package_paths_and_visibilities(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            cargo_dir = fuchsia_dir / "third_party/rust_crates"
            cargo_dir.mkdir(parents=True)
            (cargo_dir / "Cargo.toml").write_text(
                textwrap.dedent(
                    """\
                    [patch.crates-io]
                    zeroize = { path = "forks/zeroize" }

                    [gn.package.regex."1.13.1"]
                    group_visibility = { import = "//third_party/rust_crates/visibility.gni", variable = "regex_visibility" }

                    [gn.package.nix."0.31.3"]
                    group_visibility = { import = "//src/lib/fuchsia_nix/nix_visibility.gni", variable = "nix_visibility" }
                    """
                )
            )

            self.assertEqual(
                get_rust_package_paths(fuchsia_dir),
                {"zeroize": "third_party/rust_crates/forks/zeroize"},
            )
            self.assertEqual(
                get_rust_package_visibilities(fuchsia_dir),
                {
                    (
                        "regex",
                        "1.13.1",
                    ): "//third_party/rust_crates:regex_visibility",
                },
            )

    def test_process_one_fixes_paths_removes_missing_and_sets_visibility(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            (fuchsia_dir / "third_party/rust_crates/vendor/regex-1.13.1").mkdir(
                parents=True
            )
            (fuchsia_dir / "third_party/rust_crates/vendor/sha1-0.10.7").mkdir(
                parents=True
            )
            (fuchsia_dir / "third_party/rust_crates/vendor/sha1-0.11.0").mkdir(
                parents=True
            )
            (fuchsia_dir / "third_party/rust_crates/forks/zeroize").mkdir(
                parents=True
            )

            build_file = (
                fuchsia_dir / "third_party/rust_crates/vendor/BUILD.bazel"
            )
            build_file.write_text(
                textwrap.dedent(
                    """\
                    alias(
                        name = "missing-1.0.0",
                        actual = "//third_party/rust_crates/vendor/missing-1.0.0:missing",
                        tags = ["manual"],
                    )

                    alias(
                        name = "regex-1.13.1",
                        actual = "//third_party/rust_crates/vendor/regex-1.13.1:regex",
                        tags = ["manual"],
                    )

                    alias(
                        name = "regex",
                        actual = "//third_party/rust_crates/vendor/regex-1.13.1:regex",
                        tags = ["manual"],
                    )

                    alias(
                        name = "sha1-0.10.7",
                        actual = "//third_party/rust_crates/vendor/sha1-0.10.7:sha1",
                        tags = ["manual"],
                    )

                    alias(
                        name = "sha1-0.11.0",
                        actual = "//third_party/rust_crates/vendor/sha1-0.11.0:sha1",
                        tags = ["manual"],
                    )

                    alias(
                        name = "sha1",
                        actual = "//third_party/rust_crates/vendor/sha1-0.11.0:sha1",
                        tags = ["manual"],
                    )

                    alias(
                        name = "zeroize-1.9.0",
                        actual = "//third_party/rust_crates/vendor/zeroize-1.9.0:zeroize",
                        tags = ["manual"],
                    )

                    alias(
                        name = "zeroize",
                        actual = "//third_party/rust_crates/vendor/zeroize-1.9.0:zeroize",
                        tags = ["manual"],
                    )
                    """
                )
            )

            path_overrides = {
                "zeroize": "third_party/rust_crates/forks/zeroize",
            }
            visibilities = {
                (
                    "regex",
                    "1.13.1",
                ): "//third_party/rust_crates:regex_visibility",
                (
                    "sha1",
                    "0.11.0",
                ): "//third_party/rust_crates:sha1_visibility",
                (
                    "zeroize",
                    "1.9.0",
                ): "//third_party/rust_crates:zeroize_visibility",
            }

            process_one(build_file, fuchsia_dir, path_overrides, visibilities)
            expected = textwrap.dedent(
                """\
                alias(
                    name = "regex-1.13.1",
                    actual = "//third_party/rust_crates/vendor/regex-1.13.1:regex",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:regex_visibility"],
                )

                alias(
                    name = "regex",
                    actual = "//third_party/rust_crates/vendor/regex-1.13.1:regex",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:regex_visibility"],
                )

                alias(
                    name = "sha1-0.10.7",
                    actual = "//third_party/rust_crates/vendor/sha1-0.10.7:sha1",
                    tags = ["manual"],
                )

                alias(
                    name = "sha1-0.11.0",
                    actual = "//third_party/rust_crates/vendor/sha1-0.11.0:sha1",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:sha1_visibility"],
                )

                alias(
                    name = "sha1",
                    actual = "//third_party/rust_crates/vendor/sha1-0.11.0:sha1",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:sha1_visibility"],
                )

                alias(
                    name = "zeroize-1.9.0",
                    actual = "//third_party/rust_crates/forks/zeroize:zeroize",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:zeroize_visibility"],
                )

                alias(
                    name = "zeroize",
                    actual = "//third_party/rust_crates/forks/zeroize:zeroize",
                    tags = ["manual"],
                    visibility = ["//third_party/rust_crates:zeroize_visibility"],
                )
                """
            )
            self.assertEqual(build_file.read_text(), expected)

            # Re-running process_one on the already-processed file is idempotent.
            process_one(build_file, fuchsia_dir, path_overrides, visibilities)
            self.assertEqual(build_file.read_text(), expected)

            # Updating a visibility label in Cargo.toml updates the existing
            # visibility attribute in place on both vendored and forked aliases.
            updated_visibilities = {
                **visibilities,
                (
                    "zeroize",
                    "1.9.0",
                ): "//third_party/rust_crates:custom_zeroize_visibility",
            }
            process_one(
                build_file, fuchsia_dir, path_overrides, updated_visibilities
            )
            self.assertEqual(
                build_file.read_text(),
                expected.replace(
                    "//third_party/rust_crates:zeroize_visibility",
                    "//third_party/rust_crates:custom_zeroize_visibility",
                ),
            )

    def test_get_restricted_crate_packages(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            (
                fuchsia_dir
                / "third_party/rust_crates/vendor/ash-0.38.0-1.3.281"
            ).mkdir(parents=True)
            (fuchsia_dir / "third_party/rust_crates/forks/zeroize").mkdir(
                parents=True
            )
            path_overrides = {
                "zeroize": "third_party/rust_crates/forks/zeroize",
            }

            self.assertEqual(
                get_restricted_crate_packages(
                    fuchsia_dir,
                    path_overrides,
                    {
                        ("ash", "0.38.0+1.3.281"): "//:ash_visibility",
                        ("zeroize", "1.9.0"): "//:zeroize_visibility",
                    },
                ),
                {
                    "third_party/rust_crates/vendor/ash-0.38.0-1.3.281": "//:ash_visibility",
                    "third_party/rust_crates/forks/zeroize": "//:zeroize_visibility",
                },
            )

            # A stale version must not silently leave the crate public.
            with self.assertRaisesRegex(
                ValueError, "failed to find the package for restricted crate"
            ):
                get_restricted_crate_packages(
                    fuchsia_dir,
                    path_overrides,
                    {("regex", "1.12.0"): "//:regex_visibility"},
                )

    def test_apply_alias_visibility_fails_on_unexpected_format(self) -> None:
        with self.assertRaisesRegex(ValueError, "failed to set visibility"):
            _apply_alias_visibility(
                'alias(name = "regex", actual = ":regex")',
                "//third_party/rust_crates:regex_visibility",
            )

    def test_check_package_groups_exist(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            build_file = fuchsia_dir / "third_party/rust_crates/BUILD.bazel"
            build_file.parent.mkdir(parents=True)
            build_file.write_text(
                'package_group(\n    name = "regex_visibility",\n)\n'
            )
            check_package_groups_exist(
                fuchsia_dir,
                {
                    (
                        "regex",
                        "1.13.1",
                    ): "//third_party/rust_crates:regex_visibility"
                },
            )
            with self.assertRaisesRegex(ValueError, "md5_visibility"):
                check_package_groups_exist(
                    fuchsia_dir,
                    {
                        (
                            "md-5",
                            "0.11.0",
                        ): "//third_party/rust_crates:md5_visibility"
                    },
                )

    def test_restrict_crate_package(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            build_file = pathlib.Path(tmp) / "BUILD.bazel"
            build_file.write_text(
                textwrap.dedent(
                    """\
                    package(
                        default_visibility = ["//visibility:public"],
                    )
                    """
                )
            )
            restrict_crate_package(build_file)
            want = textwrap.dedent(
                """\
                package(
                    default_visibility = ["//third_party/rust_crates:__subpackages__"],
                )
                """
            )
            self.assertEqual(build_file.read_text(), want)

            # Rerunning is a no-op.
            restrict_crate_package(build_file)
            self.assertEqual(build_file.read_text(), want)

            build_file.write_text("package()\n")
            with self.assertRaisesRegex(ValueError, "failed to restrict"):
                restrict_crate_package(build_file)

    def test_uses_fuchsia_license_packages(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            cargo_dir = fuchsia_dir / "third_party/rust_crates"
            cargo_dir.mkdir(parents=True)
            (cargo_dir / "Cargo.toml").write_text(
                textwrap.dedent(
                    """\
                    [patch.crates-io]
                    zstd-sys = { path = "forks/zstd-sys" }
                    sapphire-async = { path = "intree/sunstone/sapphire-async" }

                    [gn.package.zstd-sys."2.1.2+zstd.1.5.7"]
                    uses_fuchsia_license = true

                    [gn.package.sapphire-async."0.1.0"]
                    uses_fuchsia_license = true
                    """
                )
            )
            (cargo_dir / "forks/zstd-sys").mkdir(parents=True)
            (cargo_dir / "intree/sunstone/sapphire-async").mkdir(parents=True)
            zstd_build = cargo_dir / "forks/zstd-sys/BUILD.bazel"
            zstd_build.write_text(
                textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )
                    """
                )
            )

            path_overrides = get_rust_package_paths(fuchsia_dir)
            crates = get_rust_fuchsia_license_crates(fuchsia_dir)
            self.assertEqual(
                crates,
                {
                    ("zstd-sys", "2.1.2+zstd.1.5.7"),
                    ("sapphire-async", "0.1.0"),
                },
            )
            pkgs = get_fuchsia_license_crate_packages(
                fuchsia_dir, path_overrides, crates
            )
            self.assertEqual(
                pkgs,
                {
                    "third_party/rust_crates/forks/zstd-sys",
                    "third_party/rust_crates/intree/sunstone/sapphire-async",
                },
            )

            apply_fuchsia_license(zstd_build)
            want = textwrap.dedent(
                """\
                package(
                    default_package_metadata = [
                        "//:license",
                        ":package_info",
                    ],
                    default_visibility = ["//visibility:public"],
                )
                """
            )
            self.assertEqual(zstd_build.read_text(), want)
            # Re-running is idempotent.
            apply_fuchsia_license(zstd_build)
            self.assertEqual(zstd_build.read_text(), want)

    def test_process_one_adds_fallback_license_text(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            ansi_dir = (
                fuchsia_dir / "third_party/rust_crates/vendor/ansi_term-0.12.1"
            )
            ansi_dir.mkdir(parents=True)
            (ansi_dir / "LICENCE").write_text("MIT")
            ansi_build = ansi_dir / "BUILD.bazel"
            ansi_build.write_text(
                textwrap.dedent(
                    """\
                    license(
                        name = "license",
                        license_kinds = ["@rules_license//licenses/spdx:MIT"],
                    )
                    """
                )
            )
            process_one(ansi_build, fuchsia_dir, {}, {})
            want = textwrap.dedent(
                """\
                license(
                    name = "license",
                    license_kinds = ["@rules_license//licenses/spdx:MIT"],
                    license_text = "LICENCE",
                )
                """
            )
            self.assertEqual(ansi_build.read_text(), want)
            # Idempotent on rerun.
            process_one(ansi_build, fuchsia_dir, {}, {})
            self.assertEqual(ansi_build.read_text(), want)

    def test_main_follows_intree_symlinks(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            rust_dir = fuchsia_dir / "third_party/rust_crates"
            rust_dir.mkdir(parents=True)
            (rust_dir / "Cargo.toml").write_text("")
            (rust_dir / "BUILD.bazel").write_text("")

            target_dir = fuchsia_dir / "src/intree_crate"
            target_dir.mkdir(parents=True)
            (target_dir / "LICENCE").write_text("MIT\n")
            build_file = target_dir / "BUILD.bazel"
            build_file.write_text(
                textwrap.dedent(
                    """\
                    license(
                        name = "license",
                        license_kinds = ["@rules_license//licenses/spdx:MIT"],
                    )
                    """
                )
            )
            intree_dir = rust_dir / "intree"
            intree_dir.mkdir()
            (intree_dir / "intree_crate").symlink_to(target_dir)

            with mock.patch.object(
                sys,
                "argv",
                [
                    "postprocess_crates_vendor.py",
                    "--search-dir",
                    str(intree_dir),
                    "--fuchsia-dir",
                    str(fuchsia_dir),
                ],
            ):
                self.assertEqual(postprocess_main(), 0)

            self.assertEqual(
                build_file.read_text(),
                textwrap.dedent(
                    """\
                    license(
                        name = "license",
                        license_kinds = ["@rules_license//licenses/spdx:MIT"],
                        license_text = "LICENCE",
                    )
                    """
                ),
            )

    def test_process_one_rewrites_directory_license_text(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            crate_dir = (
                fuchsia_dir / "third_party/rust_crates/vendor/crc-catalog-2.5.0"
            )
            (crate_dir / "LICENSES").mkdir(parents=True)
            (crate_dir / "LICENSES/Apache-2.0.txt").write_text("Apache-2.0")
            (crate_dir / "LICENSES/MIT.txt").write_text("MIT")
            build_file = crate_dir / "BUILD.bazel"
            build_file.write_text(
                textwrap.dedent(
                    """\
                    license(
                        name = "license",
                        license_kinds = [
                            "@rules_license//licenses/spdx:Apache-2.0",
                            "@rules_license//licenses/spdx:MIT",
                        ],
                        license_text = "LICENSES",
                    )
                    """
                )
            )
            process_one(
                build_file,
                fuchsia_dir,
                {},
                {},
                {
                    "third_party/rust_crates/vendor/crc-catalog-2.5.0": "LICENSES/MIT.txt",
                },
            )
            want = textwrap.dedent(
                """\
                license(
                    name = "license",
                    license_kinds = [
                        "@rules_license//licenses/spdx:Apache-2.0",
                        "@rules_license//licenses/spdx:MIT",
                    ],
                    license_text = "LICENSES/Apache-2.0.txt",
                )
                """
            )
            self.assertEqual(
                build_file.read_text(),
                want.replace('"LICENSES/Apache-2.0.txt"', '"LICENSES/MIT.txt"'),
            )
            # Without Cargo.toml override, LICENSES/ sorting picks Apache-2.0.txt.
            build_file.write_text(
                build_file.read_text().replace(
                    '"LICENSES/MIT.txt"', '"LICENSES"'
                )
            )
            process_one(build_file, fuchsia_dir, {}, {})
            self.assertEqual(build_file.read_text(), want)

    def test_apply_icu_rustc_library_rewrites_rule_and_icu_deps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            cargo_dir = fuchsia_dir / "third_party/rust_crates"
            cargo_dir.mkdir(parents=True)
            (cargo_dir / "Cargo.toml").write_text(
                textwrap.dedent(
                    """\
                    [gn.package.rust_icu_sys."5.8.0"]
                    target_renaming = { import = "//build/icu/icu_rustc_library.gni", rule_name = "icu_rustc_library" }

                    [gn.package.rust_icu_common."5.8.0"]
                    target_renaming = { import = "//build/icu/icu_rustc_library.gni", rule_name = "icu_rustc_library" }
                    """
                )
            )
            sys_dir = cargo_dir / "vendor/rust_icu_sys-5.8.0"
            common_dir = cargo_dir / "vendor/rust_icu_common-5.8.0"
            sys_dir.mkdir(parents=True)
            common_dir.mkdir(parents=True)

            crates = get_icu_rustc_library_crates(fuchsia_dir)
            self.assertEqual(
                crates,
                {
                    ("rust_icu_sys", "5.8.0"),
                    ("rust_icu_common", "5.8.0"),
                },
            )
            icu_pkgs = get_icu_rustc_library_crate_packages(
                fuchsia_dir, {}, crates
            )
            self.assertEqual(
                icu_pkgs,
                {
                    "third_party/rust_crates/vendor/rust_icu_sys-5.8.0",
                    "third_party/rust_crates/vendor/rust_icu_common-5.8.0",
                },
            )

            common_build = common_dir / "BUILD.bazel"
            common_build.write_text(
                textwrap.dedent(
                    """\
                    load("@rules_license//rules:license.bzl", "license")
                    load("@rules_rust//rust:defs.bzl", "rust_library")

                    rust_library(
                        name = "rust_icu_common",
                        edition = "2018",
                        version = "5.8.0",
                        deps = [
                            "//third_party/rust_crates/vendor/anyhow-1.0.104:anyhow",
                            "//third_party/rust_crates/vendor/rust_icu_sys-5.8.0:rust_icu_sys",
                        ],
                    )
                    """
                )
            )

            apply_icu_rustc_library(common_build, icu_pkgs)
            expected = textwrap.dedent(
                """\
                load("@rules_license//rules:license.bzl", "license")
                load("//build/bazel/rules/icu:icu_rustc_library.bzl", "icu_rustc_library")

                icu_rustc_library(
                    name = "rust_icu_common",
                    edition = "2018",
                    icu_deps = [
                        "//third_party/rust_crates/vendor/rust_icu_sys-5.8.0:rust_icu_sys",
                    ],
                    version = "5.8.0",
                    deps = [
                        "//third_party/rust_crates/vendor/anyhow-1.0.104:anyhow",
                    ],
                )
                """
            )
            self.assertEqual(common_build.read_text(), expected)
            # Idempotent on rerun.
            apply_icu_rustc_library(common_build, icu_pkgs)
            self.assertEqual(common_build.read_text(), expected)

    def test_non_vendor_per_target_visibility(self) -> None:
        banner = (
            "###############################################################################\n"
            "# @generated\n"
            "# DO NOT MODIFY: This file is auto-generated by a crate_universe tool. To\n"
            "# regenerate this file, run the following:\n"
            "#\n"
            "#     fx update-rustc-third-party\n"
            "###############################################################################\n\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            fuchsia_dir = pathlib.Path(tmp)
            rust_dir = fuchsia_dir / "third_party/rust_crates"
            rust_dir.mkdir(parents=True)
            (rust_dir / "Cargo.toml").write_text(
                textwrap.dedent(
                    """\
                    [patch.crates-io]
                    openssl = { path = "forks/openssl" }
                    memchr = { path = "ask2patch/memchr" }
                    stub = { path = "empty/stub" }
                    my-intree = { path = "intree/my-intree" }

                    [gn.package.openssl."0.10.81"]
                    group_visibility = { import = "//third_party/rust_crates/visibility.gni", variable = "openssl_visibility" }
                    """
                )
            )
            (rust_dir / "BUILD.bazel").write_text(
                'package_group(\n    name = "openssl_visibility",\n)\n'
            )

            # Restricted fork with cargo_build_script and private alias.
            openssl_build = rust_dir / "forks/openssl/BUILD.bazel"
            openssl_build.parent.mkdir(parents=True)
            openssl_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [
                            ":license",
                            ":package_info",
                        ],
                        default_visibility = ["//visibility:public"],
                    )

                    package_info(
                        name = "package_info",
                    )

                    license(
                        name = "license",
                        license_text = "LICENSE",
                    )

                    rust_library(
                        name = "openssl",
                        version = "0.10.81",
                        deps = [":build_script_build"],
                    )

                    cargo_build_script(
                        name = "_bs",
                        visibility = ["//visibility:private"],
                    )

                    alias(
                        name = "build_script_build",
                        actual = ":_bs",
                        tags = ["manual"],
                    )
                    """
                )
            )
            (openssl_build.parent / "LICENSE").write_text("Apache-2.0\n")

            # Unrestricted ask2patch and empty crates (one with deps, one without).
            memchr_build = rust_dir / "ask2patch/memchr/BUILD.bazel"
            memchr_build.parent.mkdir(parents=True)
            memchr_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_library(
                        name = "memchr",
                        version = "2.7.0",
                    )
                    """
                )
            )

            stub_build = rust_dir / "empty/stub/BUILD.bazel"
            stub_build.parent.mkdir(parents=True)
            stub_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_proc_macro(
                        name = "stub",
                        version = "0.1.0",
                        deps = ["//some:dep"],
                    )
                    """
                )
            )

            # Symlinked intree crate under src/ IS rewritten.
            src_crate_dir = fuchsia_dir / "src/my-intree"
            src_crate_dir.mkdir(parents=True)
            src_crate_build = src_crate_dir / "BUILD.bazel"
            src_crate_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_library(
                        name = "my_intree",
                        version = "0.1.0",
                    )
                    """
                )
            )
            intree_dir = rust_dir / "intree"
            intree_dir.mkdir(parents=True)
            (intree_dir / "my-intree").symlink_to(src_crate_dir)

            # Symlinked upstream crate under third_party/**/src/** is untouched.
            upstream_dir = fuchsia_dir / "third_party/boringssl/src/rust/bssl"
            upstream_dir.mkdir(parents=True)
            upstream_build = upstream_dir / "BUILD.bazel"
            upstream_orig = (
                banner
                + 'package(default_visibility = ["//visibility:public"])\n'
            )
            upstream_build.write_text(upstream_orig)
            (intree_dir / "bssl").symlink_to(upstream_dir)

            # Hand-edited fork (prefixed with copyright header) is untouched.
            tuf_build = rust_dir / "forks/tuf/BUILD.bazel"
            tuf_build.parent.mkdir(parents=True)
            tuf_orig = (
                "# Copyright 2026 The Fuchsia Authors.\n"
                + banner
                + 'package(default_applicable_licenses = ["//:license"])\n'
            )
            tuf_build.write_text(tuf_orig)

            # Vendor crate retains package(default_visibility = ...).
            vendor_build = rust_dir / "vendor/foo-1.0.0/BUILD.bazel"
            vendor_build.parent.mkdir(parents=True)
            vendor_orig = banner + textwrap.dedent(
                """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_library(
                        name = "foo",
                        version = "1.0.0",
                    )
                    """
            )
            vendor_build.write_text(vendor_orig)

            self.assertFalse(is_generated_crate_build_file(tuf_orig))
            self.assertFalse(
                should_use_per_target_visibility(
                    vendor_build, fuchsia_dir, vendor_orig
                )
            )
            self.assertFalse(
                should_use_per_target_visibility(
                    intree_dir / "bssl/BUILD.bazel", fuchsia_dir, upstream_orig
                )
            )

            argv = [
                "postprocess_crates_vendor.py",
                "--search-dir",
                str(rust_dir / "vendor"),
                str(rust_dir / "ask2patch"),
                str(rust_dir / "empty"),
                str(rust_dir / "forks"),
                str(intree_dir),
                "--fuchsia-dir",
                str(fuchsia_dir),
            ]
            with mock.patch.object(sys, "argv", argv):
                self.assertEqual(postprocess_main(), 0)

            want_openssl = banner + textwrap.dedent(
                """\
                package(
                    default_package_metadata = [
                        ":license",
                        ":package_info",
                    ],
                )

                package_info(
                    name = "package_info",
                )

                license(
                    name = "license",
                    license_text = "LICENSE",
                )

                rust_library(
                    name = "openssl",
                    version = "0.10.81",
                    visibility = ["//third_party/rust_crates:__subpackages__"],
                    deps = [":build_script_build"],
                )

                cargo_build_script(
                    name = "_bs",
                    visibility = ["//visibility:private"],
                )

                alias(
                    name = "build_script_build",
                    actual = ":_bs",
                    tags = ["manual"],
                )
                """
            )
            self.assertEqual(openssl_build.read_text(), want_openssl)
            self.assertEqual(
                check_per_target_visibility(
                    want_openssl, [RESTRICTED_TARGET_VISIBILITY]
                ),
                [],
            )

            want_memchr = banner + textwrap.dedent(
                """\
                package(
                    default_package_metadata = [":package_info"],
                )

                rust_library(
                    name = "memchr",
                    version = "2.7.0",
                    visibility = ["//:__subpackages__"],
                )
                """
            )
            self.assertEqual(memchr_build.read_text(), want_memchr)
            self.assertEqual(
                check_per_target_visibility(
                    want_memchr, [UNRESTRICTED_TARGET_VISIBILITY]
                ),
                [],
            )

            want_stub = banner + textwrap.dedent(
                """\
                package(
                    default_package_metadata = [":package_info"],
                )

                rust_proc_macro(
                    name = "stub",
                    version = "0.1.0",
                    visibility = ["//:__subpackages__"],
                    deps = ["//some:dep"],
                )
                """
            )
            self.assertEqual(stub_build.read_text(), want_stub)
            self.assertIn(
                'visibility = ["//:__subpackages__"]',
                src_crate_build.read_text(),
            )
            self.assertNotIn("default_visibility", src_crate_build.read_text())

            # Package-prefix scoped in-tree crates (via symlinks).
            cprng_dir = fuchsia_dir / "src/lib/fuchsia-cprng"
            cprng_dir.mkdir(parents=True)
            cprng_build = cprng_dir / "BUILD.bazel"
            cprng_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_library(
                        name = "fuchsia_cprng",
                        version = "0.1.1",
                    )
                    """
                )
            )
            (intree_dir / "fuchsia-cprng").symlink_to(cprng_dir)

            sunstone_dir = fuchsia_dir / "src/connectivity/bluetooth/sunstone"
            sapphire_dir = sunstone_dir / "sapphire-async"
            sapphire_dir.mkdir(parents=True)
            sapphire_build = sapphire_dir / "BUILD.bazel"
            sapphire_build.write_text(
                banner
                + textwrap.dedent(
                    """\
                    package(
                        default_package_metadata = [":package_info"],
                        default_visibility = ["//visibility:public"],
                    )

                    rust_library(
                        name = "sapphire_async",
                        version = "0.1.0",
                        deps = ["//some:dep"],
                    )
                    """
                )
            )
            (intree_dir / "sunstone").symlink_to(sunstone_dir)

            with mock.patch.object(sys, "argv", argv):
                self.assertEqual(postprocess_main(), 0)

            want_cprng = banner + textwrap.dedent(
                """\
                package(
                    default_package_metadata = [":package_info"],
                )

                rust_library(
                    name = "fuchsia_cprng",
                    version = "0.1.1",
                    visibility = ["//third_party/rust_crates:__subpackages__"],
                )
                """
            )
            self.assertEqual(cprng_build.read_text(), want_cprng)

            want_sapphire = banner + textwrap.dedent(
                """\
                package(
                    default_package_metadata = [":package_info"],
                )

                rust_library(
                    name = "sapphire_async",
                    version = "0.1.0",
                    visibility = [
                        "//src/connectivity/bluetooth:__subpackages__",
                        "//third_party/rust_crates:__subpackages__",
                    ],
                    deps = ["//some:dep"],
                )
                """
            )
            self.assertEqual(sapphire_build.read_text(), want_sapphire)
            self.assertEqual(
                check_per_target_visibility(
                    want_sapphire,
                    [
                        "//src/connectivity/bluetooth:__subpackages__",
                        "//third_party/rust_crates:__subpackages__",
                    ],
                ),
                [],
            )

            # Untouched files remain byte-for-byte identical.
            self.assertEqual(upstream_build.read_text(), upstream_orig)
            self.assertEqual(tuf_build.read_text(), tuf_orig)
            self.assertEqual(vendor_build.read_text(), vendor_orig)

            # Re-running is idempotent (including multi-entry visibility lists).
            with mock.patch.object(sys, "argv", argv):
                self.assertEqual(postprocess_main(), 0)
            self.assertEqual(openssl_build.read_text(), want_openssl)
            self.assertEqual(memchr_build.read_text(), want_memchr)
            self.assertEqual(stub_build.read_text(), want_stub)
            self.assertEqual(cprng_build.read_text(), want_cprng)
            self.assertEqual(sapphire_build.read_text(), want_sapphire)

            # Single-line package() preserves other UTF-8 kwargs via ast.get_source_segment.
            single_line = (
                banner
                + 'package(default_package_metadata = [":pkg_é"], default_visibility = ["//visibility:public"])\n\n'
                + 'rust_library(\n    name = "x",\n)\n'
            )
            self.assertEqual(
                rewrite_per_target_visibility(
                    single_line, [UNRESTRICTED_TARGET_VISIBILITY]
                ),
                banner
                + 'package(default_package_metadata = [":pkg_é"])\n\n'
                + 'rust_library(\n    name = "x",\n    visibility = ["//:__subpackages__"],\n)\n',
            )

            # Removing group_visibility updates existing target visibility in place.
            process_one(openssl_build, fuchsia_dir, {}, {})
            self.assertIn(
                'visibility = ["//:__subpackages__"]',
                openssl_build.read_text(),
            )
            # Re-restricting via restrict_crate_package restores restricted visibility.
            restrict_crate_package(openssl_build, fuchsia_dir=fuchsia_dir)
            self.assertEqual(openssl_build.read_text(), want_openssl)

            # Fails loudly when a generated file has no exported crate target.
            with self.assertRaisesRegex(ValueError, "exported crate targets"):
                rewrite_per_target_visibility(
                    banner + 'package_info(name = "package_info")\n',
                    [UNRESTRICTED_TARGET_VISIBILITY],
                )


if __name__ == "__main__":
    unittest.main()
