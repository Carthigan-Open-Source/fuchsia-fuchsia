#!/usr/bin/env fuchsia-vendored-python
# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import contextlib
import dataclasses
import errno
import io
import json
import os
import shutil
import struct
import tempfile
import typing as T
import unittest
from collections.abc import Sequence
from pathlib import Path
from unittest import mock

from build.api import debug_symbols
from build.bazel.scripts import (
    bazel_action_impl,
    bazel_action_utils,
    bazel_build_events,
    bazel_compdb_utils,
    bazel_ninja_delayed_actions,
    build_utils,
)
from build.bazel.scripts.bazel_action_utils import (
    BazelTargetInfosMap,
)
from build.bazel.scripts.bazel_ninja_delayed_actions import (
    DelayedAction,
    DelayedActionsRequest,
    DelayedActionsResponse,
    DelayedActionStatus,
    TargetWithPlatform,
    _execute_delayed_actions,
    _format_bazel_action_error,
    compute_debug_symbols_by_owner,
    compute_per_action_statuses,
    compute_sources_by_owner,
    find_failed_action_ids,
    main,
    read_extra_bazel_targets,
    record_parent_action_ids_file,
    should_update_stamp,
    validate_export_test_packages_owners,
    validate_extra_bazel_targets,
)
from build.python.modules.depfile.depfile import DepFile
from build.rbe import rbe_settings
from build.resultstore import related_invocations as rel_inv
from build.resultstore import rsclient

_HOST = "//build/bazel/platforms:linux_x64"
_FUCHSIA = "//build/bazel/platforms:fuchsia_x64"


def _target_infos(
    *targets: tuple[str, str],
) -> BazelTargetInfosMap:
    """Builds a BazelTargetInfosMap from (bazel_target, platform) pairs."""
    return BazelTargetInfosMap(
        [
            {
                "bazel_target": target,
                "bazel_platform_label": platform,
                "bazel_platform_config": "host",
                "ninja_depfile": f"gen/{target}.d",
                "gn_targets_manifest": f"gen/{target}.manifest",
                "stamp_path": f"obj/{target}.stamp",
                "update_rust_project": False,
                "type": "file",
                "bazel_file": f"bazel-out/{target}",
                "ninja_file": f"obj/{target}",
            }
            for target, platform in targets
        ]
    )


def _generate_stripped_elf(build_id: bytes) -> bytes:
    """Generate a minimal stripped ELF64 file with a PT_NOTE program header."""
    note_name = b"GNU\x00"
    note_header = struct.pack("<III", len(note_name), len(build_id), 3)
    note_data = note_header + note_name + build_id
    elf_header_size = 64
    ph_size = 56
    ph_offset = elf_header_size
    note_offset = elf_header_size + ph_size
    elf_header = struct.pack(
        "<16sHHIQQQIHHHHHH",
        b"\x7fELF\x02\x01\x01\x00\x00\x00\x00\x00\x00\x00\x00\x00",
        2,
        0x3E,
        1,
        0,
        ph_offset,
        0,
        0,
        elf_header_size,
        ph_size,
        1,
        0,
        0,
        0,
    )
    ph = struct.pack(
        "<IIQQQQQQ",
        4,
        4,
        note_offset,
        0,
        0,
        len(note_data),
        len(note_data),
        4,
    )
    return elf_header + ph + note_data


class ReadExtraBazelTargetsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.addCleanup(self._td.cleanup)
        self.path = Path(self._td.name) / "suites.txt"

    def test_one_label_per_line(self) -> None:
        self.path.write_text("//foo:tests\n//bar:tests\n")
        self.assertEqual(
            read_extra_bazel_targets(self.path), ["//foo:tests", "//bar:tests"]
        )

    def test_missing_trailing_newline(self) -> None:
        self.path.write_text("//foo:tests\n//bar:tests")
        self.assertEqual(
            read_extra_bazel_targets(self.path), ["//foo:tests", "//bar:tests"]
        )

    def test_blank_lines_and_surrounding_whitespace_are_ignored(self) -> None:
        self.path.write_text("\n  //foo:tests  \n\n//bar:tests\n\n")
        self.assertEqual(
            read_extra_bazel_targets(self.path), ["//foo:tests", "//bar:tests"]
        )

    def test_empty_file(self) -> None:
        # A generated_file() whose metadata walk collected nothing still
        # exists, so an empty list must not be an error.
        self.path.write_text("")
        self.assertEqual(read_extra_bazel_targets(self.path), [])

    def test_missing_file_raises_value_error(self) -> None:
        with self.assertRaisesRegex(
            ValueError, r"extra_bazel_targets_file .* does not exist"
        ):
            read_extra_bazel_targets(self.path)


class ValidateExtraBazelTargetsTest(unittest.TestCase):
    def test_no_overlap(self) -> None:
        validate_extra_bazel_targets(
            {
                TargetWithPlatform("//build/bazel/host_tests:stamp", _HOST): [
                    "//foo:tests",
                    "//bar:tests",
                ]
            },
            _target_infos(("//build/bazel/host_tests:stamp", _HOST)),
        )

    def test_extra_target_also_declared_as_bazel_target(self) -> None:
        with self.assertRaisesRegex(
            ValueError, r"//foo:tests is both declared by a bazel_action\(\)"
        ):
            validate_extra_bazel_targets(
                {
                    TargetWithPlatform(
                        "//build/bazel/host_tests:stamp", _HOST
                    ): ["//foo:tests"]
                },
                _target_infos(
                    ("//build/bazel/host_tests:stamp", _HOST),
                    ("//foo:tests", _HOST),
                ),
            )

    def test_extra_target_claimed_by_two_actions(self) -> None:
        with self.assertRaisesRegex(
            ValueError, r"//foo:tests is named by the extra_bazel_targets_file"
        ):
            validate_extra_bazel_targets(
                {
                    TargetWithPlatform("//a:stamp", _HOST): ["//foo:tests"],
                    TargetWithPlatform("//b:stamp", _HOST): ["//foo:tests"],
                },
                _target_infos(("//a:stamp", _HOST), ("//b:stamp", _HOST)),
            )

    def test_same_label_on_different_platforms_is_allowed(self) -> None:
        # The same Bazel label built in two configurations is two distinct
        # builds, and each gets its own batch.
        validate_extra_bazel_targets(
            {
                TargetWithPlatform("//a:stamp", _HOST): ["//foo:tests"],
                TargetWithPlatform("//b:stamp", _FUCHSIA): ["//foo:tests"],
            },
            _target_infos(("//a:stamp", _HOST), ("//b:stamp", _FUCHSIA)),
        )

    def test_shorthand_and_qualified_labels_detected_as_overlap(self) -> None:
        with self.assertRaisesRegex(
            ValueError, r"is both declared by a bazel_action\(\)"
        ):
            validate_extra_bazel_targets(
                {
                    TargetWithPlatform(
                        "//build/bazel/host_tests:stamp", _HOST
                    ): ["//foo/tests"]
                },
                _target_infos(
                    ("//build/bazel/host_tests:stamp", _HOST),
                    ("//foo/tests:tests", _HOST),
                ),
            )

        with self.assertRaisesRegex(
            ValueError, r"is both declared by a bazel_action\(\)"
        ):
            validate_extra_bazel_targets(
                {
                    TargetWithPlatform(
                        "//build/bazel/host_tests:stamp", _HOST
                    ): ["@//foo/bar:bar"]
                },
                _target_infos(
                    ("//build/bazel/host_tests:stamp", _HOST),
                    ("//foo/bar", _HOST),
                ),
            )

        with self.assertRaisesRegex(
            ValueError, r"is named by the extra_bazel_targets_file"
        ):
            validate_extra_bazel_targets(
                {
                    TargetWithPlatform("//a:stamp", _HOST): ["//foo/tests"],
                    TargetWithPlatform("//b:stamp", _HOST): [
                        "@//foo/tests:tests"
                    ],
                },
                _target_infos(("//a:stamp", _HOST), ("//b:stamp", _HOST)),
            )

    def test_multiple_extra_targets_owners_on_same_platform_allowed(
        self,
    ) -> None:
        # E.g. //build/bazel/host_tests and //build/bazel/assembly_host_tests
        # both build on the host platform.
        validate_extra_bazel_targets(
            {
                TargetWithPlatform("//a:stamp", _HOST): ["//foo:foo_test"],
                TargetWithPlatform("//b:stamp", _HOST): ["//bar:bar_test"],
            },
            _target_infos(("//a:stamp", _HOST), ("//b:stamp", _HOST)),
        )


class ValidateExportTestPackagesOwnersTest(unittest.TestCase):
    def _infos(self, *exporters: str) -> BazelTargetInfosMap:
        return BazelTargetInfosMap(
            [
                {
                    "bazel_target": target,
                    "bazel_platform_label": _FUCHSIA,
                    "bazel_platform_config": "fuchsia",
                    "ninja_depfile": f"gen/{target}.d",
                    "gn_targets_manifest": f"gen/{target}.manifest",
                    "stamp_path": f"obj/{target}.stamp",
                    "update_rust_project": False,
                    "export_test_packages": True,
                    "type": "file",
                    "bazel_file": f"bazel-out/{target}",
                    "ninja_file": f"obj/{target}",
                }
                for target in exporters
            ]
        )

    def test_one_owner(self) -> None:
        validate_export_test_packages_owners(self._infos("//a:stamp"))

    def test_two_owners(self) -> None:
        with self.assertRaisesRegex(ValueError, "//a:stamp, //b:stamp"):
            validate_export_test_packages_owners(
                self._infos("//a:stamp", "//b:stamp")
            )


class ComputeSourcesByOwnerTest(unittest.TestCase):
    def test_requested_targets_own_their_own_sources(self) -> None:
        self.assertEqual(
            compute_sources_by_owner(
                {"//a:stamp": ["a.cc"], "//b:stamp": ["b.cc"]},
                ["//a:stamp", "//b:stamp"],
                {},
                _HOST,
            ),
            {
                TargetWithPlatform("//a:stamp", _HOST): {"a.cc"},
                TargetWithPlatform("//b:stamp", _HOST): {"b.cc"},
            },
        )

    def test_requested_target_without_sources_is_still_present(self) -> None:
        # The caller writes stamp files while iterating the result, so an
        # action whose suite list is empty still needs an entry.
        self.assertEqual(
            compute_sources_by_owner({}, ["//a:stamp"], {}, _HOST),
            {TargetWithPlatform("//a:stamp", _HOST): set()},
        )

    def test_directly_named_extra_targets_belong_only_to_their_owner(
        self,
    ) -> None:
        first = TargetWithPlatform("//a:stamp", _HOST)
        second = TargetWithPlatform("//b:stamp", _HOST)
        self.assertEqual(
            compute_sources_by_owner(
                {
                    "//foo:tests": ["foo/BUILD.bazel"],
                    "//bar:tests": ["bar/BUILD.bazel"],
                },
                ["//a:stamp", "//b:stamp"],
                {first: ["//foo:tests"], second: ["//bar:tests"]},
                _HOST,
            ),
            {
                first: {"foo/BUILD.bazel"},
                second: {"bar/BUILD.bazel"},
            },
        )

    def test_unaccountable_target_is_an_error(self) -> None:
        # Without this, the sources would be dropped and the depfile would
        # silently under-report the action's inputs.
        with self.assertRaisesRegex(
            ValueError, r"//foo:foo_test .* which no bazel_action\(\) requested"
        ):
            compute_sources_by_owner(
                {"//foo:foo_test": ["foo_test.cc"]},
                ["//a:stamp"],
                {},
                _HOST,
            )

    def test_unqualified_and_prefixed_labels_match_owners(self) -> None:
        bar_owner = TargetWithPlatform("//src/foo/bar", _FUCHSIA)
        tests_owner = TargetWithPlatform("//target_tests:stamp", _FUCHSIA)
        self.assertEqual(
            compute_sources_by_owner(
                {
                    "//src/foo/bar:bar": ["bar.cc"],
                    "//foo/tests:tests": ["foo/tests/BUILD.bazel", "shared.h"],
                    "//bar:tests": ["bar/BUILD.bazel", "shared.h"],
                },
                ["//src/foo/bar", "//target_tests:stamp"],
                {tests_owner: ["//foo/tests", "@//bar:tests"]},
                _FUCHSIA,
            ),
            {
                bar_owner: {"bar.cc"},
                tests_owner: {
                    "foo/tests/BUILD.bazel",
                    "bar/BUILD.bazel",
                    "shared.h",
                },
            },
        )


class ComputeDebugSymbolsByOwnerTest(unittest.TestCase):
    def test_requested_targets_own_their_own_debug_symbols(self) -> None:
        a_entry = {"debug": "obj/a", "elf_build_id": "aaaa"}
        b_entry = {"debug": "obj/b", "elf_build_id": "bbbb"}
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {"//a:stamp": [a_entry], "//b:stamp": [b_entry]},
                ["//a:stamp", "//b:stamp"],
                {},
                _HOST,
            ),
            {
                TargetWithPlatform("//a:stamp", _HOST): [a_entry],
                TargetWithPlatform("//b:stamp", _HOST): [b_entry],
            },
        )

    def test_unqualified_requested_owner_matches_bep_label(self) -> None:
        bar_entry = {"debug": "obj/bar", "elf_build_id": "bbbb"}
        test_entry = {"debug": "obj/test", "elf_build_id": "cccc"}
        bar_owner = TargetWithPlatform("//src/foo/bar", _FUCHSIA)
        tests_owner = TargetWithPlatform("//target_tests:stamp", _FUCHSIA)

        # Unbatched targeted build must match without raising ValueError.
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {"//src/foo/bar:bar": [bar_entry]},
                ["//src/foo/bar"],
                {},
                _FUCHSIA,
            ),
            {bar_owner: [bar_entry]},
        )

        # Batched alongside an extra_bazel_targets_file action must not leak
        # //src/foo/bar:bar into target_tests.
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {
                    "//src/foo/bar:bar": [bar_entry],
                    "//some/suite:test": [test_entry],
                },
                ["//src/foo/bar", "//target_tests:stamp"],
                {tests_owner: ["//some/suite:test"]},
                _FUCHSIA,
            ),
            {
                bar_owner: [bar_entry],
                tests_owner: [test_entry],
            },
        )

    def test_shorthand_extra_targets_match_bep_labels(self) -> None:
        first = TargetWithPlatform("//a:stamp", _HOST)
        tests_owner = TargetWithPlatform("//b:stamp", _HOST)
        a_entry = {"debug": "obj/a", "elf_build_id": "aaaa"}
        suite_entry = {"debug": "obj/suite", "elf_build_id": "bbbb"}
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {
                    "//a:stamp": [a_entry],
                    "//foo/tests:tests": [suite_entry],
                },
                ["//a:stamp", "//b:stamp"],
                {tests_owner: ["@//foo/tests"]},
                _HOST,
            ),
            {first: [a_entry], tests_owner: [suite_entry]},
        )

    def test_requested_target_without_debug_symbols_is_still_present(
        self,
    ) -> None:
        self.assertEqual(
            compute_debug_symbols_by_owner({}, ["//a:stamp"], {}, _HOST),
            {TargetWithPlatform("//a:stamp", _HOST): []},
        )

    def test_extra_targets_dedupe_and_merge_dest_path(self) -> None:
        owner = TargetWithPlatform("//target_tests:stamp", _FUCHSIA)
        shared_without_dest = {"debug": "obj/libfdio.so", "elf_build_id": "11"}
        shared_with_dest = {
            "debug": "obj/libfdio.so",
            "elf_build_id": "11",
            "dest_path": "lib/libfdio.so",
        }
        bar_entry = {"debug": "obj/bar", "elf_build_id": "22"}
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {
                    "//foo:foo_test": [shared_without_dest],
                    "//bar:bar_test": [shared_with_dest, bar_entry],
                },
                ["//target_tests:stamp"],
                {owner: ["//foo:foo_test", "//bar:bar_test"]},
                _FUCHSIA,
            ),
            {owner: [shared_with_dest, bar_entry]},
        )

    def test_deterministic_order_and_winner_across_bep_permutations(
        self,
    ) -> None:
        owner = TargetWithPlatform("//target_tests:stamp", _FUCHSIA)
        shared_a = {
            "debug": "obj/shared",
            "elf_build_id": "11",
            "label": "@@//a:a_test",
        }
        shared_z = {
            "debug": "obj/shared",
            "elf_build_id": "11",
            "label": "@@//z:z_test",
            "dest_path": "bin/z",
        }
        a_only = {"debug": "obj/a", "elf_build_id": "aa", "label": "@@//a:a"}
        z_only = {"debug": "obj/z", "elf_build_id": "zz", "label": "@@//z:z"}
        expected = {
            owner: [
                {
                    "debug": "obj/shared",
                    "elf_build_id": "11",
                    "label": "@@//a:a_test",
                    "dest_path": "bin/z",
                },
                a_only,
                z_only,
            ]
        }
        res_za = compute_debug_symbols_by_owner(
            {
                "//z:z_test": [shared_z, z_only],
                "//a:a_test": [shared_a, a_only],
            },
            ["//target_tests:stamp"],
            {owner: ["//a:a_test", "//z:z_test"]},
            _FUCHSIA,
        )
        res_az = compute_debug_symbols_by_owner(
            {
                "//a:a_test": [shared_a, a_only],
                "//z:z_test": [shared_z, z_only],
            },
            ["//target_tests:stamp"],
            {owner: ["//a:a_test", "//z:z_test"]},
            _FUCHSIA,
        )
        self.assertEqual(res_za, expected)
        self.assertEqual(res_az, expected)

    def test_directly_named_extra_targets_belong_only_to_their_owner(
        self,
    ) -> None:
        first = TargetWithPlatform("//a:stamp", _HOST)
        second = TargetWithPlatform("//b:stamp", _HOST)
        foo_entry = {"debug": "obj/foo", "elf_build_id": "aaaa"}
        bar_entry = {"debug": "obj/bar", "elf_build_id": "bbbb"}
        self.assertEqual(
            compute_debug_symbols_by_owner(
                {"//foo:tests": [foo_entry], "//bar:tests": [bar_entry]},
                ["//a:stamp", "//b:stamp"],
                {first: ["//foo:tests"], second: ["//bar:tests"]},
                _HOST,
            ),
            {first: [foo_entry], second: [bar_entry]},
        )

    def test_unaccountable_target_is_an_error(self) -> None:
        with self.assertRaisesRegex(
            ValueError, r"//foo:foo_test .* which no bazel_action\(\) requested"
        ):
            compute_debug_symbols_by_owner(
                {"//foo:foo_test": [{"debug": "obj/foo", "elf_build_id": "1"}]},
                ["//a:stamp"],
                {},
                _HOST,
            )


class ShouldUpdateStampTest(unittest.TestCase):
    def test_missing_stamp(self) -> None:
        self.assertTrue(
            should_update_stamp(
                stamp_exists=False,
                declared_outputs=["obj/foo"],
                updated_outputs=set(),
                has_extra_targets=False,
            )
        )

    def test_declared_output_updated(self) -> None:
        self.assertTrue(
            should_update_stamp(
                stamp_exists=True,
                declared_outputs=["obj/foo", "obj/bar"],
                updated_outputs={Path("obj/bar")},
                has_extra_targets=False,
            )
        )

    def test_no_declared_output_updated(self) -> None:
        # Leaving the stamp alone is what lets restat prune dependents.
        self.assertFalse(
            should_update_stamp(
                stamp_exists=True,
                declared_outputs=["obj/foo"],
                updated_outputs={Path("obj/unrelated")},
                has_extra_targets=False,
            )
        )

    def test_extra_targets_always_update(self) -> None:
        # Outputs of extra targets (e.g. a rebuilt test package's meta.far)
        # are never declared to Ninja, so their changes can't be detected
        # here and dependents reading them via depfiles must still rerun.
        self.assertTrue(
            should_update_stamp(
                stamp_exists=True,
                declared_outputs=["obj/foo"],
                updated_outputs=set(),
                has_extra_targets=True,
            )
        )


class MergeDebugSymbolManifestsTest(unittest.TestCase):
    def test_merge_debug_symbol_manifests_by_target(self) -> None:
        import json
        import tempfile
        from pathlib import Path
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmpdir:
            build_dir = Path(tmpdir)
            execroot = build_dir / "execroot"
            bin_dir = execroot / "bazel-out/x64/bin"
            bin_dir.mkdir(parents=True)

            (bin_dir / "foo.debug").write_bytes(b"")
            (bin_dir / "bar.debug").write_bytes(b"")

            (bin_dir / "foo_pkg.debug_symbols.json").write_text(
                json.dumps(
                    [
                        {
                            "label": "@@//src:foo_bin",
                            "debug": "bazel-out/x64/bin/foo.debug",
                            "os": "fuchsia",
                            "cpu": "x64",
                        }
                    ]
                )
            )
            (bin_dir / "bar_pkg.debug_symbols.json").write_text(
                json.dumps(
                    [
                        {
                            "label": "@@//src:foo_bin",
                            "debug": "bazel-out/x64/bin/foo.debug",
                            "dest_path": "bin/foo",
                            "os": "fuchsia",
                            "cpu": "x64",
                        },
                        {
                            "label": "@@//src:bar_bin",
                            "debug": "bazel-out/x64/bin/bar.debug",
                            "os": "fuchsia",
                            "cpu": "x64",
                        },
                    ]
                )
            )

            build_ids = {
                build_dir / "execroot/bazel-out/x64/bin/foo.debug": "11112222",
                build_dir / "execroot/bazel-out/x64/bin/bar.debug": "33334444",
            }

            with mock.patch.object(
                debug_symbols,
                "extract_gnu_build_id",
                # pyrefly: ignore[implicit-any-lambda]
                side_effect=lambda p: build_ids[Path(p)],
            ):
                (
                    merged,
                    by_target,
                ) = bazel_action_impl.merge_debug_symbol_manifests(
                    [
                        "@@//src:foo_pkg,bazel-out/x64/bin/foo_pkg.debug_symbols.json",
                        "@@//src:bar_pkg,bazel-out/x64/bin/bar_pkg.debug_symbols.json",
                    ],
                    bazel_execroot=execroot,
                    build_dir=build_dir,
                    prebuilt_build_id_dir=build_dir / "prebuilt/.build-id",
                    time_profile=build_utils.TimeProfile(),
                )

            expected_foo = {
                "label": "@@//src:foo_bin",
                "debug": "execroot/bazel-out/x64/bin/foo.debug",
                "dest_path": "bin/foo",
                "os": "fuchsia",
                "cpu": "x64",
                "elf_build_id": "11112222",
            }
            expected_bar = {
                "label": "@@//src:bar_bin",
                "debug": "execroot/bazel-out/x64/bin/bar.debug",
                "os": "fuchsia",
                "cpu": "x64",
                "elf_build_id": "33334444",
            }

            self.assertEqual(merged, [expected_foo, expected_bar])
            self.assertIsInstance(
                by_target, bazel_action_impl.BazelDebugSymbolMap
            )
            self.assertEqual(
                by_target,
                {
                    "//src:foo_pkg": [expected_foo],
                    "//src:bar_pkg": [expected_foo, expected_bar],
                },
            )

    def test_merge_debug_symbol_manifests_missing_comma_raises(self) -> None:
        import tempfile
        from pathlib import Path

        with tempfile.TemporaryDirectory() as tmpdir:
            build_dir = Path(tmpdir)
            with self.assertRaisesRegex(AssertionError, "missing comma"):
                bazel_action_impl.merge_debug_symbol_manifests(
                    ["no_comma_path.json"],
                    bazel_execroot=build_dir,
                    build_dir=build_dir,
                    prebuilt_build_id_dir=build_dir / "prebuilt/.build-id",
                    time_profile=build_utils.TimeProfile(),
                )

    def test_merge_debug_symbol_manifests_with_prebuilt_package(self) -> None:
        import json
        import tempfile
        from pathlib import Path
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            bin_dir = execroot / "bazel-out/arm64/bin"
            bin_dir.mkdir(parents=True)

            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            debug_file = prebuilt_build_id_dir / "ab/cdef0123.debug"
            debug_file.parent.mkdir(parents=True)
            debug_file.write_text("elf_debug")

            pkg_dir = bin_dir / "prebuilt_pkg"
            (pkg_dir / "blobs").mkdir(parents=True)
            blob_with_sym = pkg_dir / "blobs/libvulkan.so"
            blob_with_sym.write_text("elf_stripped_1")
            blob_missing_sym = pkg_dir / "blobs/libother.so"
            blob_missing_sym.write_text("elf_stripped_2")

            pkg_manifest_path = pkg_dir / "rebased_package_manifest.json"
            pkg_manifest_path.write_text(
                json.dumps(
                    {
                        "version": "1",
                        "blob_sources_relative": "file",
                        "blobs": [
                            {
                                "path": "meta/",
                                "source_path": "blobs/meta.far",
                            },
                            {
                                "path": "lib/libvulkan.so",
                                "source_path": "blobs/libvulkan.so",
                            },
                            {
                                "path": "lib/libother.so",
                                "source_path": "blobs/libother.so",
                            },
                        ],
                    }
                )
            )

            (bin_dir / "prebuilt_pkg.debug_symbols.json").write_text(
                json.dumps(
                    [
                        {
                            "package_manifest": "bazel-out/arm64/bin/prebuilt_pkg/rebased_package_manifest.json",
                            "os": "fuchsia",
                            "cpu": "arm64",
                            "label": "@@//src:prebuilt_pkg_fuchsia_package",
                        }
                    ]
                )
            )

            build_ids = {
                blob_with_sym: "abcdef0123",
                blob_missing_sym: "9999999999",
            }

            with mock.patch.object(
                bazel_action_impl.DebugSymbolsManifestParser,
                "extract_build_id",
                # pyrefly: ignore[implicit-any-lambda]
                side_effect=lambda p: build_ids.get(Path(p), ""),
            ):
                (
                    merged,
                    by_target,
                ) = bazel_action_impl.merge_debug_symbol_manifests(
                    [
                        "@@//src:prebuilt_pkg,bazel-out/arm64/bin/prebuilt_pkg.debug_symbols.json",
                    ],
                    bazel_execroot=execroot,
                    build_dir=build_dir,
                    time_profile=build_utils.TimeProfile(),
                    prebuilt_build_id_dir=prebuilt_build_id_dir,
                )

            expected_entry = {
                "debug": "../../prebuilt/.build-id/ab/cdef0123.debug",
                "elf_build_id": "abcdef0123",
                "dest_path": "lib/libvulkan.so",
                "os": "fuchsia",
                "cpu": "arm64",
                "label": "@@//src:prebuilt_pkg_fuchsia_package",
            }

            self.assertEqual(merged, [expected_entry])
            self.assertEqual(
                by_target,
                {
                    "//src:prebuilt_pkg": [expected_entry],
                },
            )

    def test_merge_debug_symbol_manifests_with_prebuilt_container(self) -> None:
        import json
        import tempfile
        from pathlib import Path
        from unittest import mock

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            container_dir = (
                execroot / "bazel-out/arm64/bin/smart_product_config"
            )
            packages_dir = container_dir / "packages"
            blobs_dir = container_dir / "blobs"
            packages_dir.mkdir(parents=True)
            blobs_dir.mkdir(parents=True)

            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            build_id = "a6d0f3618ca5fa790dd486b2f22cf3669964b272"
            debug_file = (
                prebuilt_build_id_dir / f"{build_id[:2]}/{build_id[2:]}.debug"
            )
            debug_file.parent.mkdir(parents=True)
            debug_file.write_text("DEBUG SYMBOLS")

            merkle = "e7d02d73177f1486e5b26ee5d5349bdd43be54817965e30d6a0e499146487f7b"
            blob_file = blobs_dir / merkle
            blob_file.write_text("ELF BINARY")

            manifest_content = [
                {
                    "container_dir": "bazel-out/arm64/bin/smart_product_config",
                    "os": "fuchsia",
                    "cpu": "arm64",
                    "label": "@@//vendor/smart:smart_product_config",
                }
            ]
            manifest_file = (
                execroot / "bazel-out/arm64/bin/smart.debug_symbols.json"
            )
            manifest_file.parent.mkdir(parents=True, exist_ok=True)
            manifest_file.write_text(json.dumps(manifest_content))

            with mock.patch.object(
                bazel_action_impl.DebugSymbolsManifestParser,
                "extract_build_id",
                return_value=build_id,
            ):
                (
                    merged,
                    by_target,
                ) = bazel_action_impl.merge_debug_symbol_manifests(
                    [
                        "@@//vendor/smart:smart_product_config,bazel-out/arm64/bin/smart.debug_symbols.json",
                    ],
                    bazel_execroot=execroot,
                    build_dir=build_dir,
                    time_profile=build_utils.TimeProfile(),
                    prebuilt_build_id_dir=prebuilt_build_id_dir,
                )

            expected_entry = {
                "debug": f"../../prebuilt/.build-id/{build_id[:2]}/{build_id[2:]}.debug",
                "elf_build_id": build_id,
                "dest_path": f"blobs/{merkle}",
                "os": "fuchsia",
                "cpu": "arm64",
                "label": "@@//vendor/smart:smart_product_config",
            }

            self.assertEqual(merged, [expected_entry])
            self.assertEqual(
                by_target,
                {
                    "//vendor/smart:smart_product_config": [expected_entry],
                },
            )

    def test_prebuilt_package_expander(self) -> None:
        import json
        import tempfile
        from pathlib import Path
        from unittest import mock

        import bazel_action_impl

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            bin_dir = execroot / "bazel-out/arm64/bin"
            bin_dir.mkdir(parents=True)

            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            debug_file = prebuilt_build_id_dir / "12/345678.debug"
            debug_file.parent.mkdir(parents=True)
            debug_file.write_text("elf_debug")

            pkg_dir = bin_dir / "my_pkg"
            (pkg_dir / "blobs").mkdir(parents=True)
            blob_file = pkg_dir / "blobs/libmy.so"
            blob_file.write_text("elf_blob")

            pkg_manifest_path = pkg_dir / "package_manifest.json"
            pkg_manifest_path.write_text(
                json.dumps(
                    {
                        "version": "1",
                        "blob_sources_relative": "file",
                        "blobs": [
                            {
                                "path": "lib/libmy.so",
                                "source_path": "blobs/libmy.so",
                            }
                        ],
                    }
                )
            )

            parser = bazel_action_impl.DebugSymbolsManifestParser(build_dir)
            with mock.patch.object(
                parser,
                "extract_build_id",
                return_value="12345678",
            ):
                expander = bazel_action_impl._PrebuiltPackageExpander(
                    execroot, prebuilt_build_id_dir, build_dir, parser
                )
                entry = {
                    "package_manifest": "bazel-out/arm64/bin/my_pkg/package_manifest.json",
                    "os": "fuchsia",
                    "cpu": "arm64",
                    "label": "@@//src:my_pkg",
                }
                expanded = expander.expand(entry)

            self.assertEqual(len(expanded), 1)
            self.assertEqual(expanded[0]["elf_build_id"], "12345678")
            self.assertEqual(expanded[0]["dest_path"], "lib/libmy.so")

            # Check that implicit input files were tracked.
            self.assertIn(pkg_manifest_path, expander.extra_input_files)
            self.assertIn(blob_file, expander.extra_input_files)
            self.assertIn(debug_file, expander.extra_input_files)

            # Check that parser.extra_input_files also tracked them.
            self.assertIn(pkg_manifest_path, parser.extra_input_files)
            self.assertIn(blob_file, parser.extra_input_files)
            self.assertIn(debug_file, parser.extra_input_files)

            # Check cache hit returns the same list.
            cached = expander.expand(entry)
            self.assertIs(cached, expanded)

    def test_prebuilt_container_expander(self) -> None:
        import json
        import tempfile
        from pathlib import Path
        from unittest import mock

        import bazel_action_impl

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            container_dir = (
                execroot / "bazel-out/arm64/bin/smart_product_config"
            )
            packages_dir = container_dir / "packages"
            blobs_dir = container_dir / "blobs"
            packages_dir.mkdir(parents=True)
            blobs_dir.mkdir(parents=True)

            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            build_id = "a6d0f3618ca5fa790dd486b2f22cf3669964b272"
            debug_file = (
                prebuilt_build_id_dir / f"{build_id[:2]}/{build_id[2:]}.debug"
            )
            debug_file.parent.mkdir(parents=True)
            debug_file.write_text("DEBUG SYMBOLS")

            merkle = "e7d02d73177f1486e5b26ee5d5349bdd43be54817965e30d6a0e499146487f7b"
            blob_file = blobs_dir / merkle
            blob_file.write_text("ELF BINARY")

            pkg_manifest_path = packages_dir / "smart_pkg"
            pkg_manifest = {
                "version": "1",
                "repository": "fuchsia.com",
                "package": {
                    "name": "smart_pkg",
                    "version": "0",
                },
                "blobs": [
                    {
                        "source_path": f"../../blobs/{merkle}",
                        "path": "bin/smart_daemon",
                        "merkle": merkle,
                        "size": 100,
                    }
                ],
                "blob_sources_relative": "file",
            }
            pkg_manifest_path.write_text(json.dumps(pkg_manifest))

            parser = bazel_action_impl.DebugSymbolsManifestParser(build_dir)
            with mock.patch.object(
                bazel_action_impl.DebugSymbolsManifestParser,
                "extract_build_id",
                return_value=build_id,
            ):
                expander = bazel_action_impl._PrebuiltPackageExpander(
                    execroot, prebuilt_build_id_dir, build_dir, parser
                )
                entry = {
                    "container_dir": "bazel-out/arm64/bin/smart_product_config",
                    "os": "fuchsia",
                    "cpu": "arm64",
                    "label": "@@//vendor/smart:smart_product_config",
                }
                expanded = expander.expand_container(entry)

            self.assertEqual(len(expanded), 1)
            self.assertEqual(expanded[0]["elf_build_id"], build_id)
            self.assertEqual(expanded[0]["dest_path"], "bin/smart_daemon")

            # Check that implicit input files were tracked.
            self.assertIn(pkg_manifest_path, expander.extra_input_files)
            self.assertIn(blob_file, expander.extra_input_files)
            self.assertIn(debug_file, expander.extra_input_files)

            # Check cache hit returns the same list.
            cached = expander.expand_container(entry)
            self.assertIs(cached, expanded)

    def test_prebuilt_container_expander_with_product_configuration_and_merkle_blob(
        self,
    ) -> None:
        import json

        import bazel_action_impl

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            container_dir = (
                execroot / "bazel-out/arm64/bin/smart_product_config"
            )
            blobs_dir = container_dir / "blobs"
            blobs_dir.mkdir(parents=True)

            build_id = "a6d0f3618ca5fa790dd486b2f22cf3669964b272"
            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            debug_file = (
                prebuilt_build_id_dir / f"{build_id[:2]}/{build_id[2:]}.debug"
            )
            debug_file.parent.mkdir(parents=True)
            debug_file.write_text("DEBUG")

            merkle = "e7d02d73177f1486e5b26ee5d5349bdd43be54817965e30d6a0e499146487f7b"
            blob_file = blobs_dir / merkle
            blob_file.write_bytes(
                _generate_stripped_elf(bytes.fromhex(build_id))
            )

            pkg_manifest_path = container_dir / "packages/amlogic_keys"
            pkg_manifest_path.parent.mkdir(parents=True)
            pkg_manifest = {
                "version": "1",
                "package": {"name": "amlogic-keys", "version": "0"},
                "blobs": [
                    {
                        "source_path": "bin/amlogic-netflix-keys",
                        "path": "bin/amlogic-netflix-keys",
                        "merkle": merkle,
                        "size": 1234,
                    }
                ],
                "blob_sources_relative": "file",
            }
            pkg_manifest_path.write_text(json.dumps(pkg_manifest))

            prod_config = {
                "packages": {"base": [{"manifest": "packages/amlogic_keys"}]}
            }
            (container_dir / "product_configuration.json").write_text(
                json.dumps(prod_config)
            )

            parser = bazel_action_impl.DebugSymbolsManifestParser(build_dir)
            expander = bazel_action_impl._PrebuiltPackageExpander(
                execroot, prebuilt_build_id_dir, build_dir, parser
            )
            entry = {
                "container_dir": "bazel-out/arm64/bin/smart_product_config",
                "os": "fuchsia",
                "cpu": "arm64",
                "label": "@@//vendor/smart:smart_product_config",
            }
            expanded = expander.expand_container(entry)
            self.assertEqual(len(expanded), 1)
            self.assertEqual(expanded[0]["elf_build_id"], build_id)
            self.assertEqual(
                expanded[0]["dest_path"], "bin/amlogic-netflix-keys"
            )

    def test_prebuilt_container_expander_with_image_assembly(
        self,
    ) -> None:
        import json

        import bazel_action_impl

        with tempfile.TemporaryDirectory() as tmp_dir_str:
            tmp_dir = Path(tmp_dir_str)
            build_dir = tmp_dir / "out/default"
            execroot = build_dir / "execroot"
            container_dir = execroot / "bazel-out/arm64/bin/assembly_out"
            container_dir.mkdir(parents=True)

            build_id1 = "1111222233334444555566667777888899990000"
            build_id2 = "aaaabbbbccccddddeeeeffff0000111122223333"
            prebuilt_build_id_dir = tmp_dir / "prebuilt/.build-id"
            for bid in (build_id1, build_id2):
                debug_file = (
                    prebuilt_build_id_dir / f"{bid[:2]}/{bid[2:]}.debug"
                )
                debug_file.parent.mkdir(parents=True, exist_ok=True)
                debug_file.write_text("DEBUG")

            pkg_manifest_path = container_dir / "base_pkg.json"
            blob_file = container_dir / "base_blob"
            blob_file.write_bytes(
                _generate_stripped_elf(bytes.fromhex(build_id1))
            )
            pkg_manifest = {
                "version": "1",
                "package": {"name": "base-pkg", "version": "0"},
                "blobs": [
                    {
                        "source_path": "base_blob",
                        "path": "bin/base_bin",
                        "merkle": "1234",
                        "size": 100,
                    }
                ],
                "blob_sources_relative": "file",
            }
            pkg_manifest_path.write_text(json.dumps(pkg_manifest))

            bootfs_bin = container_dir / "bootfs_bin"
            bootfs_bin.write_bytes(
                _generate_stripped_elf(bytes.fromhex(build_id2))
            )

            image_assembly = {
                "base": ["base_pkg.json"],
                "bootfs_files": [
                    {
                        "source": "bootfs_bin",
                        "destination": "bin/bootfs_bin",
                    }
                ],
            }
            (container_dir / "image_assembly.json").write_text(
                json.dumps(image_assembly)
            )

            parser = bazel_action_impl.DebugSymbolsManifestParser(build_dir)
            expander = bazel_action_impl._PrebuiltPackageExpander(
                execroot, prebuilt_build_id_dir, build_dir, parser
            )
            entry = {
                "container_dir": "bazel-out/arm64/bin/assembly_out",
                "os": "fuchsia",
                "cpu": "arm64",
                "label": "@@//products:assembly",
            }
            expanded = expander.expand_container(entry)
            self.assertEqual(len(expanded), 2)
            bids = {e["elf_build_id"] for e in expanded}
            self.assertEqual(bids, {build_id1, build_id2})


class DelayedActionsResponseTest(unittest.TestCase):
    def test_response_v2_encoding(self) -> None:
        resp = DelayedActionsResponse(
            request_id=42,
            actions=[
                DelayedActionStatus(action_id=1, status=0, output=""),
                DelayedActionStatus(
                    action_id=2, status=1, output="error: compile failed\n"
                ),
            ],
        )
        data = json.loads(resp.to_json())
        self.assertEqual(
            data,
            {
                "version": 2,
                "request_id": 42,
                "actions": [
                    {
                        "action_id": 1,
                        "status": 0,
                        "output": "",
                    },
                    {
                        "action_id": 2,
                        "status": 1,
                        "output": "error: compile failed\n",
                    },
                ],
            },
        )

    def test_response_v2_empty_actions(self) -> None:
        resp = DelayedActionsResponse(request_id=42, actions=[])
        data = json.loads(resp.to_json())
        self.assertEqual(
            data,
            {
                "version": 2,
                "request_id": 42,
                "actions": [],
            },
        )


class ComputePerActionStatusesTest(unittest.TestCase):
    def test_all_outputs_present(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            out_file = build_dir / "out.stamp"
            out_file.write_text("ok")

            action = DelayedAction(
                action_id=1,
                command="cmd",
                description="desc",
                ninja_outputs=["out.stamp"],
                ninja_depfile=Path("out.d"),
            )
            statuses = compute_per_action_statuses([action], build_dir)
            self.assertEqual(
                statuses,
                [DelayedActionStatus(action_id=1, status=0, output="")],
            )

    def test_missing_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)

            action = DelayedAction(
                action_id=2,
                command="cmd",
                description="desc",
                ninja_outputs=["missing.stamp", "also_missing.o"],
                ninja_depfile=Path("out.d"),
            )
            statuses = compute_per_action_statuses([action], build_dir)
            self.assertEqual(len(statuses), 1)
            self.assertEqual(statuses[0].action_id, 2)
            self.assertEqual(statuses[0].status, 1)
            self.assertIn(
                f"missing output files (relative to {build_dir}): missing.stamp, also_missing.o",
                statuses[0].output,
            )

    def test_debugging_outputs_ignored(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            (build_dir / "actual.o").write_text("binary")

            # bazel_explain.txt is in _DEBUGGING_OUTPUT_SUFFIXES, so its absence
            # should not cause the action to be reported as failed.
            action = DelayedAction(
                action_id=3,
                command="cmd",
                description="desc",
                ninja_outputs=["actual.o", "bazel_explain.txt"],
                ninja_depfile=Path("out.d"),
            )
            statuses = compute_per_action_statuses([action], build_dir)
            self.assertEqual(
                statuses,
                [DelayedActionStatus(action_id=3, status=0, output="")],
            )

    def test_mixed_succeeded_and_failed_actions(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            (build_dir / "succeeded.stamp").write_text("ok")

            action_success = DelayedAction(
                action_id=1,
                command="cmd1",
                description="desc1",
                ninja_outputs=["succeeded.stamp"],
                ninja_depfile=Path("succeeded.d"),
            )
            action_fail = DelayedAction(
                action_id=2,
                command="cmd2",
                description="desc2",
                ninja_outputs=["failed.stamp"],
                ninja_depfile=Path("failed.d"),
            )
            statuses = compute_per_action_statuses(
                [action_success, action_fail], build_dir
            )
            self.assertEqual(len(statuses), 2)
            self.assertEqual(
                statuses[0],
                DelayedActionStatus(action_id=1, status=0, output=""),
            )
            self.assertEqual(statuses[1].action_id, 2)
            self.assertEqual(statuses[1].status, 1)
            self.assertIn(
                f"missing output files (relative to {build_dir}): failed.stamp",
                statuses[1].output,
            )

    def test_stale_outputs_with_completed_action_ids(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            # Both outputs exist on disk (action 2 has stale outputs from prior build)
            (build_dir / "action1.stamp").write_text("fresh")
            (build_dir / "action2.stamp").write_text("stale")

            action1 = DelayedAction(
                action_id=1,
                command="cmd1",
                description="desc1",
                ninja_outputs=["action1.stamp"],
                ninja_depfile=Path("a1.d"),
            )
            action2 = DelayedAction(
                action_id=2,
                command="cmd2",
                description="desc2",
                ninja_outputs=["action2.stamp"],
                ninja_depfile=Path("a2.d"),
            )
            # Only action 1 completed in this invocation
            completed_ids = {1}
            statuses = compute_per_action_statuses(
                [action1, action2],
                build_dir,
                completed_action_ids=completed_ids,
            )
            self.assertEqual(len(statuses), 2)
            self.assertEqual(
                statuses[0],
                DelayedActionStatus(action_id=1, status=0, output=""),
            )
            self.assertEqual(statuses[1].action_id, 2)
            self.assertEqual(statuses[1].status, 1)
            self.assertIn(
                "target failed or was not completed by Bazel",
                statuses[1].output,
            )

    def test_empty_ninja_outputs(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            action = DelayedAction(
                action_id=5,
                command="cmd",
                description="desc",
                ninja_outputs=[],
                ninja_depfile=Path("out.d"),
            )
            statuses = compute_per_action_statuses([action], build_dir)
            self.assertEqual(
                statuses,
                [DelayedActionStatus(action_id=5, status=0, output="")],
            )

    def test_clean_build_uncompleted_action_reports_target_failed(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            # On a clean build, the output file does NOT exist on disk.
            action = DelayedAction(
                action_id=1,
                command="cmd",
                description="desc",
                ninja_outputs=["clean_build_never_created.stamp"],
                ninja_depfile=Path("out.d"),
            )
            # Action was NOT completed
            statuses = compute_per_action_statuses(
                [action], build_dir, completed_action_ids=set()
            )
            self.assertEqual(len(statuses), 1)
            self.assertEqual(statuses[0].status, 1)
            # Must report "target failed or was not completed by Bazel", NOT "missing output files"
            self.assertIn(
                "target failed or was not completed by Bazel",
                statuses[0].output,
            )
            self.assertNotIn("missing output files", statuses[0].output)

    def test_completed_action_missing_outputs_reports_missing_files(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            # Target was marked completed, but expected output file is missing on disk
            action = DelayedAction(
                action_id=1,
                command="cmd",
                description="desc",
                ninja_outputs=["expected_output.txt"],
                ninja_depfile=Path("out.d"),
            )
            statuses = compute_per_action_statuses(
                [action], build_dir, completed_action_ids={1}
            )
            self.assertEqual(len(statuses), 1)
            self.assertEqual(statuses[0].status, 1)
            # Must report "missing output files"
            self.assertIn("missing output files", statuses[0].output)
            self.assertIn("expected_output.txt", statuses[0].output)

    def test_failure_output_attached_only_to_primary_failed_action(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            (build_dir / "a1.stamp").write_text("ok")

            actions = [
                DelayedAction(
                    action_id=i,
                    command=f"cmd{i}",
                    description=f"desc{i}",
                    ninja_outputs=[f"a{i}.stamp"],
                    ninja_depfile=Path(f"a{i}.d"),
                )
                for i in (1, 2, 3, 4)
            ]
            statuses = compute_per_action_statuses(
                actions,
                build_dir,
                completed_action_ids={1},
                failure_output="ERROR: boom\n",
                failed_action_ids={3},
            )
            self.assertEqual(
                statuses,
                [
                    DelayedActionStatus(action_id=1, status=0, output=""),
                    DelayedActionStatus(action_id=2, status=1, output=""),
                    DelayedActionStatus(
                        action_id=3, status=1, output="ERROR: boom\n"
                    ),
                    DelayedActionStatus(action_id=4, status=1, output=""),
                ],
            )

    def test_failure_output_falls_back_to_first_uncompleted_action(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            (build_dir / "a1.stamp").write_text("ok")

            actions = [
                DelayedAction(
                    action_id=i,
                    command=f"cmd{i}",
                    description=f"desc{i}",
                    ninja_outputs=[f"a{i}.stamp"],
                    ninja_depfile=Path(f"a{i}.d"),
                )
                for i in (1, 2, 3)
            ]
            statuses = compute_per_action_statuses(
                actions,
                build_dir,
                completed_action_ids={1},
                failure_output="ERROR: analysis failed\n",
                failed_action_ids=set(),
            )
            self.assertEqual(
                statuses,
                [
                    DelayedActionStatus(action_id=1, status=0, output=""),
                    DelayedActionStatus(
                        action_id=2,
                        status=1,
                        output="ERROR: analysis failed\n",
                    ),
                    DelayedActionStatus(action_id=3, status=1, output=""),
                ],
            )

    def test_empty_failure_output_attaches_placeholder_only_to_first_uncompleted(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as td:
            build_dir = Path(td)
            actions = [
                DelayedAction(
                    action_id=i,
                    command=f"cmd{i}",
                    description=f"desc{i}",
                    ninja_outputs=[f"a{i}.stamp"],
                    ninja_depfile=Path(f"a{i}.d"),
                )
                for i in (1, 2)
            ]
            statuses = compute_per_action_statuses(
                actions, build_dir, completed_action_ids=set()
            )
            self.assertEqual(statuses[0].status, 1)
            self.assertIn(
                "target failed or was not completed by Bazel",
                statuses[0].output,
            )
            self.assertEqual(
                statuses[1],
                DelayedActionStatus(action_id=2, status=1, output=""),
            )


class FindFailedActionIdsTest(unittest.TestCase):
    def _make_batch(
        self, targets: list[str]
    ) -> tuple[
        dict[str, bazel_action_utils.BazelTargetInfo],
        dict[TargetWithPlatform, tuple[DelayedAction, Path]],
    ]:
        infos_map = _target_infos(*((t, _HOST) for t in targets))
        platform_targets: dict[str, bazel_action_utils.BazelTargetInfo] = {}
        target_request_map: dict[
            TargetWithPlatform, tuple[DelayedAction, Path]
        ] = {}
        for idx, info in enumerate(infos_map.all_infos(), start=1):
            platform_targets[info.bazel_target] = info
            action = DelayedAction(
                action_id=idx,
                command=f"cmd{idx}",
                description=f"desc{idx}",
                ninja_outputs=[info.stamp_path],
                ninja_depfile=Path(info.ninja_depfile),
            )
            target_request_map[TargetWithPlatform(info.bazel_target, _HOST)] = (
                action,
                Path(info.stamp_path),
            )
        return platform_targets, target_request_map

    def test_matches_direct_failed_target(self) -> None:
        platform_targets, target_request_map = self._make_batch(
            ["//pkg:a", "//pkg:b"]
        )
        failed = find_failed_action_ids(
            _HOST,
            platform_targets,
            target_request_map,
            extra_targets_by_owner={},
            failed_targets={"@@//pkg:b"},
        )
        self.assertEqual(failed, {2})

    def test_matches_failed_extra_target_to_its_owner(self) -> None:
        platform_targets, target_request_map = self._make_batch(
            ["//tools:pkgstats", "//build/bazel/host_tests:host_tests_stamp"]
        )
        extra_targets_by_owner = {
            TargetWithPlatform(
                "//build/bazel/host_tests:host_tests_stamp", _HOST
            ): ["//tools/devshell/contrib:min_owners_test"]
        }
        failed = find_failed_action_ids(
            _HOST,
            platform_targets,
            target_request_map,
            extra_targets_by_owner=extra_targets_by_owner,
            failed_targets={"@@//tools/devshell/contrib:min_owners_test"},
        )
        self.assertEqual(failed, {2})

    def test_falls_back_to_all_platform_actions_for_unmatched_failure(
        self,
    ) -> None:
        platform_targets, target_request_map = self._make_batch(
            ["//pkg:a", "//pkg:b"]
        )
        failed = find_failed_action_ids(
            _HOST,
            platform_targets,
            target_request_map,
            extra_targets_by_owner={},
            failed_targets={"@@//other:target"},
        )
        self.assertEqual(failed, {1, 2})

    def test_falls_back_to_all_platform_actions_when_no_bep_failures(
        self,
    ) -> None:
        platform_targets, target_request_map = self._make_batch(
            ["//pkg:a", "//pkg:b"]
        )
        failed = find_failed_action_ids(
            _HOST,
            platform_targets,
            target_request_map,
            extra_targets_by_owner={},
            failed_targets=set(),
        )
        self.assertEqual(failed, {1, 2})


class FormatBazelActionErrorTest(unittest.TestCase):
    def test_both_bazel_output_and_message(self) -> None:
        err = bazel_action_impl.BazelActionError(
            "missing @gn_targets dep",
            bazel_output="ERROR: build failed\n\n",
        )
        self.assertEqual(
            _format_bazel_action_error(err),
            "ERROR: build failed\n\nmissing @gn_targets dep\n",
        )

    def test_bazel_output_only(self) -> None:
        err = bazel_action_impl.BazelActionError(
            "", bazel_output="ERROR: build failed"
        )
        self.assertEqual(
            _format_bazel_action_error(err), "ERROR: build failed\n"
        )

    def test_message_only(self) -> None:
        err = bazel_action_impl.BazelActionError("script error")
        self.assertEqual(_format_bazel_action_error(err), "script error\n")

    def test_whitespace_only_bazel_output_ignored(self) -> None:
        err = bazel_action_impl.BazelActionError("", bazel_output="   \n\t\n")
        self.assertEqual(_format_bazel_action_error(err), "")
        err_with_msg = bazel_action_impl.BazelActionError(
            "script error", bazel_output="\n"
        )
        self.assertEqual(
            _format_bazel_action_error(err_with_msg), "script error\n"
        )


class ExtractCompletedTargetsTest(unittest.TestCase):
    def test_extract_completed_targets_filtering(self) -> None:
        events = [
            # Successful target without aspect -> should be in successful_targets
            {
                "id": {"targetCompleted": {"label": "//pkg:target_ok"}},
                "completed": {"success": True},
            },
            # Aspect completion for a target that was not built -> MUST be ignored!
            {
                "id": {
                    "targetCompleted": {
                        "label": "//pkg:target_unbuilt",
                        "aspect": "//aspect:sample%manifest",
                    }
                },
                "completed": {"success": True},
            },
            # Failed target without aspect -> should be in failed_targets
            {
                "id": {"targetCompleted": {"label": "//pkg:target_failed"}},
                "completed": {"success": False},
            },
            # Aborted/skipped target (no "completed" field) -> must not be
            # treated as a failed target
            {
                "id": {"targetCompleted": {"label": "//pkg:target_aborted"}},
                "aborted": {"reason": "SKIPPED"},
            },
        ]
        stream = bazel_build_events.BuildEventStream.from_events(events)
        successful, failed = bazel_action_impl.extract_completed_targets(stream)

        self.assertIn("//pkg:target_ok", successful)
        # Verify aspect completion on unbuilt target is NOT in successful
        self.assertNotIn("//pkg:target_unbuilt", successful)
        self.assertNotIn("//pkg:target_unbuilt", failed)
        # Verify failed target is in failed
        self.assertIn("//pkg:target_failed", failed)
        self.assertNotIn("//pkg:target_failed", successful)
        # Verify aborted target is in neither successful nor failed
        self.assertNotIn("//pkg:target_aborted", successful)
        self.assertNotIn("//pkg:target_aborted", failed)

    def test_extract_completed_targets_filters_genqueries_and_disjoint(
        self,
    ) -> None:
        events = [
            # Real target success
            {
                "id": {"targetCompleted": {"label": "//pkg:real_target"}},
                "completed": {"success": True},
            },
            # Internal buildfiles_genquery success -> must be ignored!
            {
                "id": {
                    "targetCompleted": {
                        "label": "//buildfiles_genquery:real_target.buildfiles"
                    }
                },
                "completed": {"success": True},
            },
            {
                "id": {
                    "targetCompleted": {
                        "label": "@@//buildfiles_genquery:another.buildfiles"
                    }
                },
                "completed": {"success": True},
            },
            # Real target with failure event -> must not be in successful_targets even if earlier success event existed
            {
                "id": {"targetCompleted": {"label": "//pkg:flaky_failed"}},
                "completed": {"success": True},
            },
            {
                "id": {"targetCompleted": {"label": "//pkg:flaky_failed"}},
                "completed": {"success": False},
            },
        ]
        stream = bazel_build_events.BuildEventStream.from_events(events)
        successful, failed = bazel_action_impl.extract_completed_targets(stream)

        self.assertIn("//pkg:real_target", successful)
        # Verify buildfiles_genquery is completely filtered out
        self.assertNotIn(
            "//buildfiles_genquery:real_target.buildfiles", successful
        )
        self.assertNotIn(
            "@@//buildfiles_genquery:another.buildfiles", successful
        )
        # Verify failed target is NOT in successful_targets (disjoint)
        self.assertIn("//pkg:flaky_failed", failed)
        self.assertNotIn("//pkg:flaky_failed", successful)

    def test_extract_completed_targets_records_failed_aspect_completions(
        self,
    ) -> None:
        events = [
            # Main target succeeded, but a non-aborted aspect failed -> must be
            # recorded in failed_targets and dropped from successful_targets.
            {
                "id": {"targetCompleted": {"label": "//pkg:aspect_failed"}},
                "completed": {"success": True},
            },
            {
                "id": {
                    "targetCompleted": {
                        "label": "//pkg:aspect_failed",
                        "aspect": "//aspect:package_licenses_spdx.bzl%generate_package_licenses_spdx",
                    }
                },
                "completed": {"success": False},
            },
            # Main target succeeded and aspect was aborted -> must stay
            # successful and not be recorded as failed.
            {
                "id": {"targetCompleted": {"label": "//pkg:aspect_aborted"}},
                "completed": {"success": True},
            },
            {
                "id": {
                    "targetCompleted": {
                        "label": "//pkg:aspect_aborted",
                        "aspect": "//aspect:package_licenses_spdx.bzl%generate_package_licenses_spdx",
                    }
                },
                "aborted": {"reason": "SKIPPED"},
            },
            # Failed aspect on internal buildfiles_genquery -> must be ignored.
            {
                "id": {
                    "targetCompleted": {
                        "label": "@@//buildfiles_genquery:foo.buildfiles",
                        "aspect": "//aspect:package_licenses_spdx.bzl%generate_package_licenses_spdx",
                    }
                },
                "completed": {"success": False},
            },
        ]
        stream = bazel_build_events.BuildEventStream.from_events(events)
        successful, failed = bazel_action_impl.extract_completed_targets(stream)

        self.assertIn("//pkg:aspect_failed", failed)
        self.assertNotIn("//pkg:aspect_failed", successful)
        self.assertIn("//pkg:aspect_aborted", successful)
        self.assertNotIn("//pkg:aspect_aborted", failed)
        self.assertNotIn("@@//buildfiles_genquery:foo.buildfiles", failed)
        self.assertNotIn("@@//buildfiles_genquery:foo.buildfiles", successful)


class CreateBuildfilesGenqueriesTest(unittest.TestCase):
    def test_one_genquery_per_action(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            workspace = Path(tmpdir) / "workspace"
            workspace.mkdir()

            (
                genqueries,
                build_file,
            ) = bazel_action_impl._create_buildfiles_genqueries(
                workspace,
                {
                    "//tools/foo:bar": ("//tools/foo:bar",),
                    "//build/bazel/host_tests:host_tests_stamp": (
                        "//build/bazel/host_tests:host_tests_stamp",
                        "//src/a:c++_test",
                        "//src/b:test_2",
                        "//src/a:c++_test",
                    ),
                },
            )

            self.assertEqual(
                set(genqueries.keys()),
                {
                    "//tools/foo:bar",
                    "//build/bazel/host_tests:host_tests_stamp",
                },
            )
            content = build_file.read_text()
            self.assertEqual(content.count("genquery("), 2)
            self.assertIn(
                "expression = \"buildfiles(deps(set('//tools/foo:bar')))\"",
                content,
            )
            self.assertIn(
                "expression = \"buildfiles(deps(set('//build/bazel/host_tests:host_tests_stamp' '//src/a:c++_test' '//src/b:test_2')))\"",
                content,
            )
            self.assertIn(
                'scope = ["//build/bazel/host_tests:host_tests_stamp", "//src/a:c++_test", "//src/b:test_2"]',
                content,
            )

    def test_labels_with_quotes(self) -> None:
        with tempfile.TemporaryDirectory() as tmpdir:
            workspace = Path(tmpdir) / "workspace"
            workspace.mkdir()

            _, build_file = bazel_action_impl._create_buildfiles_genqueries(
                workspace, {"//src/a:it's_test": ("//src/a:it's_test",)}
            )
            # Bazel's query lexer has no escapes, so a label containing ' must
            # be double-quoted.
            self.assertIn(
                'expression = "buildfiles(deps(set(\\"//src/a:it\'s_test\\")))"',
                build_file.read_text(),
            )

            with self.assertRaisesRegex(ValueError, "contains both"):
                bazel_action_impl._create_buildfiles_genqueries(
                    workspace, {"//src/a:bad": ('//src/a:it\'s_"bad"',)}
                )


class BazelActionRunnerPartialFailureTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.addCleanup(self._td.cleanup)
        self.fuchsia_dir = Path(self._td.name) / "fuchsia"
        self.fuchsia_dir.mkdir()
        (self.fuchsia_dir / ".jiri_manifest").write_text("")
        build_utils.BazelPaths.write_topdir_config_for_test(
            self.fuchsia_dir, "gen/build/bazel"
        )

        self.build_dir = self.fuchsia_dir / "out/default"
        self.build_dir.mkdir(parents=True)
        (self.build_dir / "rbe_settings.json").write_text(
            json.dumps({"final": dataclasses.asdict(rbe_settings.fake())})
            if hasattr(rbe_settings, "fake")
            else "{}"
        )
        repo_mapping = (
            self.build_dir / "regenerator_outputs/root_repo_mapping.json"
        )
        repo_mapping.parent.mkdir(parents=True)
        repo_mapping.write_text("{}")

        self.bazel_paths = build_utils.BazelPaths(
            self.fuchsia_dir, self.build_dir
        )
        self.bazel_paths.workspace.mkdir(parents=True)
        self.bazel_paths.execroot.mkdir(parents=True)
        (self.bazel_paths.output_base / "external").mkdir(parents=True)

        self.global_args = bazel_action_utils.BazelGlobalArguments(
            quiet=True,
            sandbox_debug=False,
            auto_refresh_compdb=False,
            rust_sysroot=self.fuchsia_dir / "sysroot",
            package_tool="package-tool",
        )
        self.query_cache = build_utils.BazelQueryCache(
            self.bazel_paths.workspace / "query_cache"
        )
        self.runner = bazel_action_impl.BazelActionRunner(
            self.bazel_paths, self.global_args, self.query_cache
        )

    def _write_source(self, rel_path: str, content: str = "// src\n") -> None:
        for base in (self.fuchsia_dir, self.bazel_paths.workspace):
            p = base / rel_path
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_text(content)

    def _write_target_artifacts(
        self,
        label: str,
        *,
        bazel_out_rel: str | None = None,
        sources: list[str] | None = None,
        buildfiles: list[str] | None = None,
        write_genquery: bool = True,
        write_source_manifest: bool = True,
        write_bazel_output: bool = True,
        write_rust_manifest: bool = False,
    ) -> dict[str, str]:
        name = label.split(":")[-1]
        pkg = label.removeprefix("//").split(":")[0]
        gq_name = bazel_action_impl.filename_from_target_label(
            label, "buildfiles.txt"
        )
        gq_rel = f"bazel-out/k8-fastbuild/bin/buildfiles_genquery/{gq_name}"
        src_manifest_rel = (
            f"bazel-out/k8-fastbuild/bin/{pkg}/{name}.fuchsia_source_files.json"
        )
        rust_manifest_rel = f"bazel-out/k8-fastbuild/bin/{pkg}/{name}.fuchsia_rust_analyzer_manifest.json"

        if write_genquery:
            gq_file = self.bazel_paths.execroot / gq_rel
            gq_file.parent.mkdir(parents=True, exist_ok=True)
            gq_file.write_text("\n".join(buildfiles or []) + "\n")

        if write_source_manifest:
            sm_file = self.bazel_paths.execroot / src_manifest_rel
            sm_file.parent.mkdir(parents=True, exist_ok=True)
            sm_file.write_text(
                json.dumps(
                    {
                        "label": build_utils.canonicalize_label(label),
                        "sources": sources or [],
                    }
                )
            )

        if write_rust_manifest:
            spec_rel = f"bazel-out/k8-fastbuild/bin/{pkg}/{name}.rust_analyzer_crate_spec.json"
            spec_file = self.bazel_paths.execroot / spec_rel
            spec_file.parent.mkdir(parents=True, exist_ok=True)
            spec_file.write_text(
                json.dumps(
                    {
                        "crate_id": f"id-{name}",
                        "display_name": name,
                        "edition": "2024",
                        "root_module": f"__WORKSPACE__/{pkg}/{name}.rs",
                        "is_workspace_member": True,
                        "deps": [],
                        "cfg": [],
                        "env": {},
                        "target": "x86_64-unknown-linux-gnu",
                        "crate_type": "bin",
                        "is_test": False,
                    }
                )
            )
            rm_file = self.bazel_paths.execroot / rust_manifest_rel
            rm_file.parent.mkdir(parents=True, exist_ok=True)
            rm_file.write_text(
                json.dumps(
                    {
                        "label": build_utils.canonicalize_label(label),
                        "crate_specs": [spec_rel],
                    }
                )
            )

        if bazel_out_rel and write_bazel_output:
            out_file = self.bazel_paths.workspace / bazel_out_rel
            out_file.parent.mkdir(parents=True, exist_ok=True)
            out_file.write_text(f"built:{label}")

        return {
            "gq_label": f"@@//buildfiles_genquery:{gq_name}",
            "gq_rel": gq_rel,
            "src_manifest_rel": src_manifest_rel,
            "rust_manifest_rel": rust_manifest_rel,
        }

    @staticmethod
    def _bep_events_for_target(
        label: str,
        *,
        success: bool,
        gq_label: str | None = None,
        gq_rel: str | None = None,
        src_manifest_rel: str | None = None,
        rust_manifest_rel: str | None = None,
    ) -> list[dict[str, T.Any]]:
        events: list[dict[str, T.Any]] = [
            {
                "id": {"targetCompleted": {"label": label}},
                "completed": {"success": success},
            }
        ]
        if src_manifest_rel is not None:
            set_id = f"src-{label}"
            events.extend(
                [
                    {
                        "id": {"namedSet": {"id": set_id}},
                        "namedSetOfFiles": {
                            "files": [{"name": src_manifest_rel}]
                        },
                    },
                    {
                        "id": {
                            "targetCompleted": {
                                "label": label,
                                "aspect": "//build/bazel/aspects:source_files.bzl%generate_source_files_manifest",
                            }
                        },
                        "completed": {
                            "success": True,
                            "outputGroup": [
                                {
                                    "name": "fuchsia_sources_manifest",
                                    "fileSets": [{"id": set_id}],
                                }
                            ],
                        },
                    },
                ]
            )
        if rust_manifest_rel is not None:
            rust_set_id = f"rust-{label}"
            events.extend(
                [
                    {
                        "id": {"namedSet": {"id": rust_set_id}},
                        "namedSetOfFiles": {
                            "files": [{"name": rust_manifest_rel}]
                        },
                    },
                    {
                        "id": {
                            "targetCompleted": {
                                "label": label,
                                "aspect": "//build/bazel/aspects:rust_analyzer.bzl%generate_rust_analyzer_manifest",
                            }
                        },
                        "completed": {
                            "success": True,
                            "outputGroup": [
                                {
                                    "name": "fuchsia_rust_analyzer_manifest",
                                    "fileSets": [{"id": rust_set_id}],
                                }
                            ],
                        },
                    },
                ]
            )
        if gq_label is not None and gq_rel is not None:
            gq_set_id = f"gq-{label}"
            events.extend(
                [
                    {
                        "id": {"namedSet": {"id": gq_set_id}},
                        "namedSetOfFiles": {"files": [{"name": gq_rel}]},
                    },
                    {
                        "id": {"targetCompleted": {"label": gq_label}},
                        "completed": {
                            "success": True,
                            "outputGroup": [
                                {
                                    "name": "default",
                                    "fileSets": [{"id": gq_set_id}],
                                }
                            ],
                        },
                    },
                ]
            )
        return events

    def _mock_failed_bazel_run(
        self,
        events: list[dict[str, T.Any]],
        command_log_text: str | None = None,
        stderr_bytes: bytes = b"",
    ) -> T.Callable[..., build_utils.CommandResult]:
        def _fake_run(
            cmd_args: list[str], **kwargs: T.Any
        ) -> build_utils.CommandResult:
            for arg in cmd_args:
                if arg.startswith("--build_event_json_file="):
                    bep_path = Path(arg.partition("=")[2])
                    bep_path.write_text(
                        "\n".join(json.dumps(e) for e in events) + "\n"
                    )
            if command_log_text is not None:
                (self.bazel_paths.output_base / "command.log").write_text(
                    command_log_text
                )
            stderr_fd = kwargs.get("stderr")
            if stderr_bytes and isinstance(stderr_fd, int):
                os.write(stderr_fd, stderr_bytes)
            return build_utils.CommandResult(returncode=1)

        return _fake_run

    def test_partial_batch_failure_recovers_succeeded_target(self) -> None:
        self._write_source("pkg/BUILD.bazel")
        self._write_source("pkg/good.rs")
        self._write_source("pkg/bad.rs")

        good_meta = self._write_target_artifacts(
            "//pkg:good",
            bazel_out_rel="bazel-bin/pkg/good_bin",
            sources=["pkg/good.rs"],
            buildfiles=["//pkg:BUILD.bazel"],
            write_rust_manifest=True,
        )
        # Simulate source_files.bzl and rust_analyzer.bzl aspects succeeding for
        # //pkg:bad even though compiling //pkg:bad failed (reproducing b/588350904).
        bad_meta = self._write_target_artifacts(
            "//pkg:bad",
            bazel_out_rel="bazel-bin/pkg/bad_bin",
            sources=["pkg/bad.rs"],
            buildfiles=["//pkg:BUILD.bazel"],
            write_bazel_output=False,
            write_rust_manifest=True,
        )

        good_dst = self.build_dir / "obj/pkg/good_bin"
        bad_dst = self.build_dir / "obj/pkg/bad_bin"
        target_infos = [
            bazel_action_utils.BazelTargetInfo(
                bazel_target="//pkg:good",
                bazel_platform_label=_HOST,
                bazel_platform_config="host",
                ninja_depfile=str(self.build_dir / "gen/good.d"),
                gn_targets_manifest=str(self.build_dir / "gen/good.manifest"),
                stamp_path=str(self.build_dir / "obj/good.stamp"),
                copy_outputs=[
                    bazel_action_utils.FileOutput(
                        bazel_path="bazel-bin/pkg/good_bin",
                        ninja_path=str(good_dst),
                    )
                ],
            ),
            bazel_action_utils.BazelTargetInfo(
                bazel_target="//pkg:bad",
                bazel_platform_label=_HOST,
                bazel_platform_config="host",
                ninja_depfile=str(self.build_dir / "gen/bad.d"),
                gn_targets_manifest=str(self.build_dir / "gen/bad.manifest"),
                stamp_path=str(self.build_dir / "obj/bad.stamp"),
                copy_outputs=[
                    bazel_action_utils.FileOutput(
                        bazel_path="bazel-bin/pkg/bad_bin",
                        ninja_path=str(bad_dst),
                    )
                ],
            ),
        ]
        merged_outputs, _ = bazel_action_impl.merge_target_info_outputs(
            target_infos
        )

        events = self._bep_events_for_target(
            "//pkg:good",
            success=True,
            gq_label=good_meta["gq_label"],
            gq_rel=good_meta["gq_rel"],
            src_manifest_rel=good_meta["src_manifest_rel"],
            rust_manifest_rel=good_meta["rust_manifest_rel"],
        ) + self._bep_events_for_target(
            "//pkg:bad",
            success=False,
            gq_label=bad_meta["gq_label"],
            gq_rel=bad_meta["gq_rel"],
            src_manifest_rel=bad_meta["src_manifest_rel"],
            rust_manifest_rel=bad_meta["rust_manifest_rel"],
        )

        with mock.patch.object(
            self.runner.launcher,
            "run_bazel_command",
            autospec=True,
            side_effect=self._mock_failed_bazel_run(
                events,
                command_log_text="INFO: Invocation ID: 1234\nERROR: //pkg:bad failed\n",
            ),
        ):
            with self.assertRaises(bazel_action_impl.BazelActionError) as ctx:
                self.runner.run(
                    command="build",
                    platform_config="host",
                    platform_label=_HOST,
                    action_target_groups={
                        "//pkg:good": ("//pkg:good",),
                        "//pkg:bad": ("//pkg:bad",),
                    },
                    outputs=merged_outputs,
                    time_profile=build_utils.TimeProfile(),
                    target_infos=target_infos,
                )

        err = ctx.exception
        self.assertIn("ERROR: //pkg:bad failed", err.bazel_output)
        self.assertIsNotNone(err.partial_action_result)
        assert err.partial_action_result is not None
        self.assertTrue(good_dst.is_file())
        self.assertFalse(bad_dst.exists())
        self.assertIn("//pkg:good", err.successful_targets)
        self.assertNotIn("//pkg:bad", err.successful_targets)
        self.assertIn("//pkg:bad", err.failed_targets)
        self.assertIn("//pkg:good", err.partial_action_result.source_files)
        self.assertNotIn("//pkg:bad", err.partial_action_result.source_files)
        self.assertEqual(
            [c["display_name"] for c in err.partial_action_result.rust_crates],
            ["good"],
        )
        self.assertFalse(
            (self.bazel_paths.workspace / "buildfiles_genquery").exists()
        )

    def test_partial_batch_failure_drops_incomplete_targets(self) -> None:
        self._write_source("pkg/BUILD.bazel")
        self._write_source("pkg/src.rs")

        for case_name, artifact_kwargs in (
            ("missing_genquery", {"write_genquery": False}),
            ("missing_source_manifest", {"write_source_manifest": False}),
            ("missing_bazel_output", {"write_bazel_output": False}),
        ):
            with self.subTest(case=case_name):
                shutil.rmtree(
                    self.bazel_paths.execroot / "bazel-out", ignore_errors=True
                )
                shutil.rmtree(
                    self.bazel_paths.workspace / "bazel-bin", ignore_errors=True
                )
                inc_meta = self._write_target_artifacts(
                    "//pkg:incomplete",
                    bazel_out_rel="bazel-bin/pkg/inc_bin",
                    sources=["pkg/src.rs"],
                    buildfiles=["//pkg:BUILD.bazel"],
                    **artifact_kwargs,
                )
                inc_dst = self.build_dir / f"obj/pkg/{case_name}_bin"
                target_infos = [
                    bazel_action_utils.BazelTargetInfo(
                        bazel_target="//pkg:incomplete",
                        bazel_platform_label=_HOST,
                        bazel_platform_config="host",
                        ninja_depfile=str(self.build_dir / "gen/inc.d"),
                        gn_targets_manifest=str(
                            self.build_dir / "gen/inc.manifest"
                        ),
                        stamp_path=str(self.build_dir / "obj/inc.stamp"),
                        copy_outputs=[
                            bazel_action_utils.FileOutput(
                                bazel_path="bazel-bin/pkg/inc_bin",
                                ninja_path=str(inc_dst),
                            )
                        ],
                    ),
                ]
                merged_outputs, _ = bazel_action_impl.merge_target_info_outputs(
                    target_infos
                )
                events = self._bep_events_for_target(
                    "//pkg:incomplete",
                    success=True,
                    gq_label=inc_meta["gq_label"],
                    gq_rel=inc_meta["gq_rel"],
                    src_manifest_rel=inc_meta["src_manifest_rel"],
                ) + self._bep_events_for_target("//pkg:bad", success=False)

                with mock.patch.object(
                    self.runner.launcher,
                    "run_bazel_command",
                    autospec=True,
                    side_effect=self._mock_failed_bazel_run(events),
                ):
                    with self.assertRaises(
                        bazel_action_impl.BazelActionError
                    ) as ctx:
                        self.runner.run(
                            command="build",
                            platform_config="host",
                            platform_label=_HOST,
                            action_target_groups={
                                "//pkg:incomplete": ("//pkg:incomplete",),
                                "//pkg:bad": ("//pkg:bad",),
                            },
                            outputs=merged_outputs,
                            time_profile=build_utils.TimeProfile(),
                            target_infos=target_infos,
                        )

                self.assertIsNone(ctx.exception.partial_action_result)
                self.assertFalse(inc_dst.exists())

    def test_partial_batch_failure_excludes_extra_targets_and_test_package_export(
        self,
    ) -> None:
        self._write_source("pkg/BUILD.bazel")
        self._write_source("pkg/good.cc")

        good_meta = self._write_target_artifacts(
            "//pkg:good",
            bazel_out_rel="bazel-bin/pkg/good_bin",
            sources=["pkg/good.cc"],
            buildfiles=["//pkg:BUILD.bazel"],
        )
        stamp_meta = self._write_target_artifacts(
            "//build/bazel/target_tests:target_tests_stamp",
            bazel_out_rel="bazel-bin/target_tests.stamp",
            sources=[],
            buildfiles=["//pkg:BUILD.bazel"],
        )

        good_dst = self.build_dir / "obj/pkg/good_bin"
        stamp_dst = self.build_dir / "target_tests.stamp"
        target_infos = [
            bazel_action_utils.BazelTargetInfo(
                bazel_target="//pkg:good",
                bazel_platform_label=_FUCHSIA,
                bazel_platform_config="fuchsia",
                ninja_depfile=str(self.build_dir / "gen/good.d"),
                gn_targets_manifest=str(self.build_dir / "gen/good.manifest"),
                stamp_path=str(self.build_dir / "obj/good.stamp"),
                copy_outputs=[
                    bazel_action_utils.FileOutput(
                        bazel_path="bazel-bin/pkg/good_bin",
                        ninja_path=str(good_dst),
                    )
                ],
            ),
            bazel_action_utils.BazelTargetInfo(
                bazel_target="//build/bazel/target_tests:target_tests_stamp",
                bazel_platform_label=_FUCHSIA,
                bazel_platform_config="fuchsia",
                ninja_depfile=str(self.build_dir / "gen/tests.d"),
                gn_targets_manifest=str(self.build_dir / "gen/tests.manifest"),
                stamp_path=str(self.build_dir / "obj/tests.stamp"),
                extra_bazel_targets_file="bazel_test_targets.txt",
                export_test_packages=True,
                copy_outputs=[
                    bazel_action_utils.FileOutput(
                        bazel_path="bazel-bin/target_tests.stamp",
                        ninja_path=str(stamp_dst),
                    )
                ],
            ),
        ]
        merged_outputs, _ = bazel_action_impl.merge_target_info_outputs(
            target_infos
        )

        events = (
            self._bep_events_for_target(
                "//pkg:good",
                success=True,
                gq_label=good_meta["gq_label"],
                gq_rel=good_meta["gq_rel"],
                src_manifest_rel=good_meta["src_manifest_rel"],
            )
            + self._bep_events_for_target(
                "//build/bazel/target_tests:target_tests_stamp",
                success=True,
                gq_label=stamp_meta["gq_label"],
                gq_rel=stamp_meta["gq_rel"],
                src_manifest_rel=stamp_meta["src_manifest_rel"],
            )
            + self._bep_events_for_target("//suite:failing_test", success=False)
        )

        with mock.patch.object(
            self.runner.launcher,
            "run_bazel_command",
            autospec=True,
            side_effect=self._mock_failed_bazel_run(events),
        ):
            with self.assertRaises(bazel_action_impl.BazelActionError) as ctx:
                self.runner.run(
                    command="build",
                    platform_config="fuchsia",
                    platform_label=_FUCHSIA,
                    action_target_groups={
                        "//pkg:good": ("//pkg:good",),
                        "//build/bazel/target_tests:target_tests_stamp": (
                            "//build/bazel/target_tests:target_tests_stamp",
                            "//suite:tests",
                        ),
                    },
                    outputs=merged_outputs,
                    time_profile=build_utils.TimeProfile(),
                    target_infos=target_infos,
                )

        err = ctx.exception
        self.assertIsNotNone(err.partial_action_result)
        self.assertTrue(good_dst.is_file())
        self.assertFalse(stamp_dst.exists())
        self.assertIn("//pkg:good", err.successful_targets)
        self.assertNotIn(
            "//build/bazel/target_tests:target_tests_stamp",
            err.successful_targets,
        )

    def test_stale_command_log_unlinked_and_quiet_mode_uses_captured_output(
        self,
    ) -> None:
        self._write_source("pkg/BUILD.bazel")
        self._write_source("pkg/bad.rs")
        target_infos = list(_target_infos(("//pkg:bad", _HOST)).all_infos())
        merged_outputs, _ = bazel_action_impl.merge_target_info_outputs(
            target_infos
        )

        # Write a stale command.log from an earlier invocation; it must be
        # removed before the next Bazel invocation starts.
        command_log = self.bazel_paths.output_base / "command.log"
        command_log.write_text("INFO: Build completed successfully\n")

        with mock.patch.object(
            self.runner.launcher,
            "run_bazel_command",
            autospec=True,
            side_effect=self._mock_failed_bazel_run(events=[]),
        ):
            with self.assertRaises(bazel_action_impl.BazelActionError) as ctx:
                self.runner.run(
                    command="build",
                    platform_config="host",
                    platform_label=_HOST,
                    action_target_groups={"//pkg:bad": ("//pkg:bad",)},
                    outputs=merged_outputs,
                    time_profile=build_utils.TimeProfile(),
                    target_infos=target_infos,
                )
        self.assertEqual(ctx.exception.bazel_output, "")
        self.assertFalse(command_log.exists())

        # In quiet mode, captured subprocess output is returned even if
        # command.log is absent.
        self.runner.global_args = dataclasses.replace(
            self.runner.global_args, quiet=True
        )
        with mock.patch.object(
            self.runner.launcher,
            "run_bazel_command",
            autospec=True,
            side_effect=self._mock_failed_bazel_run(
                events=[],
                stderr_bytes=b"ERROR: launcher failed before writing command.log\n",
            ),
        ):
            with self.assertRaises(bazel_action_impl.BazelActionError) as ctx:
                self.runner.run(
                    command="build",
                    platform_config="host",
                    platform_label=_HOST,
                    action_target_groups={"//pkg:bad": ("//pkg:bad",)},
                    outputs=merged_outputs,
                    time_profile=build_utils.TimeProfile(),
                    target_infos=target_infos,
                )
        self.assertEqual(
            ctx.exception.bazel_output,
            "ERROR: launcher failed before writing command.log\n",
        )


class RecordParentActionIdsFileTest(unittest.TestCase):
    def test_record_parent_action_ids_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp_str:
            tmp_path = Path(tmp_str)
            logdir = tmp_path / "logs"

            req1 = DelayedAction(
                action_id=1,
                command="echo 1",
                description="desc 1",
                ninja_outputs=["obj/src/target1.stamp", "obj/src/target1.d"],
                ninja_depfile=Path("obj/src/target1.d"),
            )
            req2 = DelayedAction(
                action_id=2,
                command="echo 2",
                description="desc 2",
                ninja_outputs=["obj/src/target2.stamp"],
                ninja_depfile=Path("obj/src/target2.d"),
            )

            path = record_parent_action_ids_file(
                actions=[req1, req2],
                platform_config="fuchsia_x64",
                logdir=str(logdir),
            )

            self.assertTrue(path.is_file())
            content = path.read_text(encoding="utf-8")
            self.assertEqual(
                content,
                "obj/src/target1.stamp\nobj/src/target2.stamp\n",
            )

            # When logdir is None, a temporary file is created.
            path_tmp = record_parent_action_ids_file(
                actions=[req1, req2],
                platform_config="fuchsia_x64",
                logdir=None,
            )
            try:
                self.assertTrue(path_tmp.is_file())
                self.assertEqual(path_tmp.read_text(encoding="utf-8"), content)
            finally:
                path_tmp.unlink(missing_ok=True)


class ExecuteDelayedActionsTest(unittest.TestCase):
    def setUp(self) -> None:
        self._td = tempfile.TemporaryDirectory()
        self.addCleanup(self._td.cleanup)
        self.fuchsia_dir = Path(self._td.name) / "fuchsia"
        self.fuchsia_dir.mkdir()
        (self.fuchsia_dir / ".jiri_manifest").write_text("")
        build_utils.BazelPaths.write_topdir_config_for_test(
            self.fuchsia_dir, "gen/build/bazel"
        )
        self.build_dir = self.fuchsia_dir / "out/default"
        self.build_dir.mkdir(parents=True)
        self.bazel_paths = build_utils.BazelPaths(
            self.fuchsia_dir, self.build_dir
        )
        self.bazel_paths.workspace.mkdir(parents=True)
        self.global_args = bazel_action_utils.BazelGlobalArguments(
            quiet=True,
            sandbox_debug=False,
            auto_refresh_compdb=False,
            rust_sysroot=self.fuchsia_dir / "sysroot",
            package_tool="package-tool",
        )

    def _make_batch(
        self,
        specs: Sequence[tuple[int, str, str]],
    ) -> tuple[
        DelayedActionsRequest,
        dict[str, dict[str, bazel_action_utils.BazelTargetInfo]],
        dict[TargetWithPlatform, tuple[DelayedAction, Path]],
    ]:
        raw_infos = []
        actions = []
        for action_id, target, platform in specs:
            name = target.split(":")[-1]
            manifest_path = self.build_dir / f"gen/{name}.manifest"
            manifest_path.parent.mkdir(parents=True, exist_ok=True)
            manifest_path.write_text("[]")

            out_rel = f"obj/{name}.out"
            stamp_rel = f"obj/{name}.stamp"
            depfile_path = self.build_dir / f"gen/{name}.d"
            depfile_path.parent.mkdir(parents=True, exist_ok=True)
            (self.build_dir / out_rel).parent.mkdir(parents=True, exist_ok=True)
            (self.build_dir / out_rel).write_text("built")

            raw_infos.append(
                {
                    "bazel_target": target,
                    "bazel_platform_label": platform,
                    "bazel_platform_config": "host",
                    "ninja_depfile": str(depfile_path),
                    "gn_targets_manifest": str(manifest_path),
                    "stamp_path": stamp_rel,
                    "update_rust_project": False,
                    "type": "file",
                    "bazel_file": f"bazel-out/{name}",
                    "ninja_file": out_rel,
                }
            )
            actions.append(
                DelayedAction(
                    action_id=action_id,
                    command=f"cmd {name}",
                    description=f"BAZEL {target}",
                    ninja_outputs=[stamp_rel, out_rel],
                    ninja_depfile=depfile_path,
                )
            )

        infos_map = BazelTargetInfosMap(raw_infos)
        targets_by_platform: dict[
            str, dict[str, bazel_action_utils.BazelTargetInfo]
        ] = {}
        target_request_map: dict[
            TargetWithPlatform, tuple[DelayedAction, Path]
        ] = {}
        for action, info in zip(actions, infos_map.all_infos()):
            owner = TargetWithPlatform(
                info.bazel_target, info.bazel_platform_label
            )
            target_request_map[owner] = (
                action,
                self.build_dir / info.stamp_path,
            )
            targets_by_platform.setdefault(info.bazel_platform_label, {})[
                info.bazel_target
            ] = info

        return (
            DelayedActionsRequest(request_id=1, actions=actions),
            targets_by_platform,
            target_request_map,
        )

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_unreached_primary_target_skips_stamp_despite_successful_extras(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            ((1, "//pkg:tests_stamp", _HOST),)
        )
        owner = TargetWithPlatform("//pkg:tests_stamp", _HOST)
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        # Bazel built the extra target but never reached the action's own
        # target, e.g. because another target in the batch failed first.
        runner.run.return_value = bazel_action_impl.BazelActionResult(
            configured_args=[],
            output_files=[],
            source_files={"//pkg:some_test": ["src/some_test.cc"]},
            rust_crates=[],
            successful_targets={"//pkg:some_test"},
        )

        _execute_delayed_actions(
            ninja_request=request,
            targets_by_platform=targets_by_platform,
            target_request_map=target_request_map,
            extra_targets_by_owner={owner: ["//pkg:some_test"]},
            bazel_paths=self.bazel_paths,
            global_bazel_args=self.global_args,
            bazel_action_runner=runner,
            time_profile=build_utils.TimeProfile(),
            env={},
        )

        self.assertFalse((self.build_dir / "obj/tests_stamp.stamp").exists())

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_env_controls_besproxy_parent_action_ids_without_reading_os_environ(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            ((1, "//pkg:host_ok", _HOST),)
        )
        observed_extra_envs: list[dict[str, str]] = []
        observed_file_existed: list[bool] = []

        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )

        def fake_run(
            *, extra_env: dict[str, str], **kwargs: T.Any
        ) -> bazel_action_impl.BazelActionResult:
            observed_extra_envs.append(dict(extra_env))
            parent_file = rel_inv.ParentLineage.from_environ(
                extra_env
            ).parent_action_ids_file
            observed_file_existed.append(
                bool(parent_file and Path(parent_file).is_file())
            )
            return bazel_action_impl.BazelActionResult(
                configured_args=[],
                output_files=[Path("obj/host_ok.out")],
                source_files={"//pkg:host_ok": ["src/host_ok.cc"]},
                rust_crates=[],
                successful_targets={"//pkg:host_ok"},
            )

        runner.run.side_effect = fake_run

        # Ambient os.environ has besproxy enabled, but explicit env={} disables it.
        with mock.patch.dict(
            os.environ,
            {rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1"},
            clear=False,
        ):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(
            statuses, [DelayedActionStatus(action_id=1, status=0, output="")]
        )
        self.assertEqual(observed_extra_envs[0], {})
        self.assertFalse(observed_file_existed[0])

        # Explicit env enables besproxy even when ambient os.environ does not.
        logdir = self.build_dir / "besproxy_logs"
        with mock.patch.dict(
            os.environ,
            {rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "0"},
            clear=False,
        ):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={
                    rsclient.ENV_FX_INTERNAL_BAZEL_BESPROXY: "1",
                    "FX_BUILD_LOGDIR": str(logdir),
                },
            )

        self.assertEqual(
            statuses, [DelayedActionStatus(action_id=1, status=0, output="")]
        )
        parent_file_str = rel_inv.ParentLineage.from_environ(
            observed_extra_envs[1]
        ).parent_action_ids_file
        self.assertIsNotNone(parent_file_str)
        assert parent_file_str is not None
        self.assertTrue(observed_file_existed[1])
        self.assertEqual(
            Path(parent_file_str).parent,
            (logdir / "parent_action_ids").resolve(),
        )
        # Cleaned up in finally block after run completes.
        self.assertFalse(Path(parent_file_str).exists())

    def test_main_writes_v2_response_and_forwards_env(self) -> None:
        (self.build_dir / "bazel_args").mkdir(parents=True, exist_ok=True)
        (self.build_dir / "bazel_args/global_args.json").write_text(
            json.dumps(
                {
                    "auto_refresh_compdb": False,
                    "rust_sysroot": "sysroot",
                    "package_tool": "package-tool",
                }
            )
        )
        (self.build_dir / "bazel_target_infos.json").write_text(
            json.dumps(
                [
                    {
                        "bazel_target": "//pkg:host_ok",
                        "bazel_platform_label": _HOST,
                        "bazel_platform_config": "host",
                        "ninja_depfile": "gen/host_ok.d",
                        "gn_targets_manifest": "gen/host_ok.manifest",
                        "stamp_path": "obj/host_ok.stamp",
                        "update_rust_project": False,
                        "type": "file",
                        "bazel_file": "bazel-out/host_ok",
                        "ninja_file": "obj/host_ok.out",
                    }
                ]
            )
        )
        req_path = self.build_dir / "request.json"
        resp_path = self.build_dir / "response.json"
        req_path.write_text(
            json.dumps(
                {
                    "version": 2,
                    "request_id": 42,
                    "actions": [
                        {
                            "action_id": 1,
                            "command": "cmd host_ok",
                            "description": "BAZEL //pkg:host_ok",
                            "ninja_outputs": [
                                "obj/host_ok.stamp",
                                "obj/host_ok.out",
                            ],
                            "ninja_depfile": "gen/host_ok.d",
                        }
                    ],
                }
            )
        )

        custom_env = {"FX_BUILD_LOGDIR": "/tmp/custom_logs"}
        expected_statuses = [
            DelayedActionStatus(action_id=1, status=0, output="")
        ]
        with (
            mock.patch.object(
                bazel_action_impl, "BazelActionRunner", autospec=True
            ),
            mock.patch.object(
                bazel_ninja_delayed_actions,
                "_execute_delayed_actions",
                autospec=True,
                return_value=expected_statuses,
            ) as mock_exec,
        ):
            rc = main(
                [
                    "--fuchsia-dir",
                    str(self.fuchsia_dir),
                    "--build-dir",
                    str(self.build_dir),
                    "--delayed-actions-request",
                    str(req_path),
                    "--delayed-actions-response",
                    str(resp_path),
                ],
                custom_env,
            )

        self.assertEqual(rc, 0)
        mock_exec.assert_called_once()
        self.assertIs(mock_exec.call_args.kwargs["env"], custom_env)
        response_json = json.loads(resp_path.read_text())
        self.assertEqual(
            response_json,
            {
                "version": 2,
                "request_id": 42,
                "actions": [{"action_id": 1, "status": 0, "output": ""}],
            },
        )

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_depfile_enospc_preserves_earlier_actions_and_pinpoints_failure(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        arm64_platform = "//build/bazel/platforms:host_linux_arm64"
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:host_ok", _HOST),
                (2, "//pkg:target_ok", _FUCHSIA),
                (3, "//pkg:target_enospc", _FUCHSIA),
                (4, "//pkg:arm64_unstarted", arm64_platform),
            )
        )

        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )

        def fake_run(
            *, platform_label: str, **kwargs: T.Any
        ) -> bazel_action_impl.BazelActionResult:
            if platform_label == _HOST:
                return bazel_action_impl.BazelActionResult(
                    configured_args=[],
                    output_files=[Path("obj/host_ok.out")],
                    source_files={"//pkg:host_ok": ["src/host_ok.cc"]},
                    rust_crates=[],
                    successful_targets={"//pkg:host_ok"},
                )
            if platform_label == _FUCHSIA:
                return bazel_action_impl.BazelActionResult(
                    configured_args=[],
                    output_files=[
                        Path("obj/target_ok.out"),
                        Path("obj/target_enospc.out"),
                    ],
                    source_files={
                        "//pkg:target_ok": ["src/target_ok.cc"],
                        "//pkg:target_enospc": ["src/target_enospc.cc"],
                    },
                    rust_crates=[],
                    successful_targets={
                        "//pkg:target_ok",
                        "//pkg:target_enospc",
                    },
                )
            raise AssertionError(f"Unexpected platform run: {platform_label}")

        runner.run.side_effect = fake_run

        orig_write_to = DepFile.write_to

        def failing_write_to(
            depfile_self: DepFile,
            file_obj: T.TextIO,
        ) -> None:
            if "target_enospc" in str(depfile_self):
                raise OSError(errno.ENOSPC, "No space left on device")
            orig_write_to(depfile_self, file_obj)

        stderr_buf = io.StringIO()
        with (
            mock.patch.object(
                DepFile,
                "write_to",
                autospec=True,
                side_effect=failing_write_to,
            ),
            contextlib.redirect_stderr(stderr_buf),
        ):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(len(statuses), 4)
        self.assertEqual(
            statuses[0], DelayedActionStatus(action_id=1, status=0, output="")
        )
        self.assertEqual(
            statuses[1], DelayedActionStatus(action_id=2, status=0, output="")
        )
        self.assertEqual(statuses[2].action_id, 3)
        self.assertEqual(statuses[2].status, 1)
        self.assertIn("OSError", statuses[2].output)
        self.assertIn("No space left on device", statuses[2].output)
        self.assertEqual(
            statuses[3], DelayedActionStatus(action_id=4, status=1, output="")
        )
        self.assertIn("No space left on device", stderr_buf.getvalue())

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_unexpected_platform_error_preserves_earlier_platform(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:host_ok", _HOST),
                (2, "//pkg:target_a", _FUCHSIA),
                (3, "//pkg:target_b", _FUCHSIA),
            )
        )

        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )

        def fake_run(
            *, platform_label: str, **kwargs: T.Any
        ) -> bazel_action_impl.BazelActionResult:
            if platform_label == _HOST:
                return bazel_action_impl.BazelActionResult(
                    configured_args=[],
                    output_files=[Path("obj/host_ok.out")],
                    source_files={"//pkg:host_ok": ["src/host_ok.cc"]},
                    rust_crates=[],
                    successful_targets={"//pkg:host_ok"},
                )
            raise RuntimeError("unexpected runner crash")

        runner.run.side_effect = fake_run

        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(
            statuses[0], DelayedActionStatus(action_id=1, status=0, output="")
        )
        self.assertEqual(statuses[1].action_id, 2)
        self.assertEqual(statuses[1].status, 1)
        self.assertIn(
            "RuntimeError: unexpected runner crash", statuses[1].output
        )
        self.assertEqual(
            statuses[2], DelayedActionStatus(action_id=3, status=1, output="")
        )

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_keyboard_interrupt_propagates(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            ((1, "//pkg:host_ok", _HOST),)
        )
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        runner.run.side_effect = KeyboardInterrupt()

        with self.assertRaises(KeyboardInterrupt):
            _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_partial_bazel_failure_and_postprocessing_oserror_keeps_both_errors(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:good", _HOST),
                (2, "//pkg:bad", _HOST),
            )
        )
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        partial = bazel_action_impl.BazelActionResult(
            configured_args=[],
            output_files=[Path("obj/good.out")],
            source_files={"//pkg:good": ["src/good.cc"]},
            rust_crates=[],
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
        )
        runner.run.side_effect = bazel_action_impl.BazelActionError(
            msg="Bazel build failed",
            partial_action_result=partial,
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
            bazel_output="ERROR: compile failed in //pkg:bad\n",
        )

        stderr_buf = io.StringIO()
        with (
            mock.patch.object(
                DepFile,
                "write_to",
                autospec=True,
                side_effect=OSError(errno.ENOSPC, "No space left on device"),
            ),
            contextlib.redirect_stderr(stderr_buf),
        ):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(statuses[0].action_id, 1)
        self.assertEqual(statuses[0].status, 1)
        self.assertIn("ERROR: compile failed in //pkg:bad", statuses[0].output)
        self.assertIn("No space left on device", statuses[0].output)
        self.assertEqual(
            statuses[1], DelayedActionStatus(action_id=2, status=1, output="")
        )

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_partial_bazel_failure_and_platform_postprocessing_error_attributes_bazel_failure(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:good", _HOST),
                (2, "//pkg:bad", _HOST),
            )
        )
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        partial = bazel_action_impl.BazelActionResult(
            configured_args=[],
            output_files=[Path("obj/good.out")],
            source_files={"//pkg:good": ["src/good.cc"]},
            rust_crates=[],
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
        )
        runner.run.side_effect = bazel_action_impl.BazelActionError(
            msg="Bazel build failed",
            partial_action_result=partial,
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
            bazel_output="ERROR: compile failed in //pkg:bad\n",
        )
        compdb_args = dataclasses.replace(
            self.global_args, auto_refresh_compdb=True
        )

        stderr_buf = io.StringIO()
        with (
            mock.patch.object(
                bazel_compdb_utils,
                "compdb_for_labels",
                autospec=True,
                side_effect=OSError(errno.ENOSPC, "No space left on device"),
            ),
            contextlib.redirect_stderr(stderr_buf),
        ):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=compdb_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(
            statuses[0], DelayedActionStatus(action_id=1, status=1, output="")
        )
        self.assertEqual(statuses[1].action_id, 2)
        self.assertEqual(statuses[1].status, 1)
        self.assertIn("ERROR: compile failed in //pkg:bad", statuses[1].output)
        self.assertIn("No space left on device", statuses[1].output)

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_partial_bazel_failure_and_compute_sources_error_keeps_both_errors(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:good", _HOST),
                (2, "//pkg:bad", _HOST),
            )
        )
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        # Include an unaccountable label so compute_sources_by_owner raises
        # ValueError, which is wrapped into a distinct BazelActionError.
        partial = bazel_action_impl.BazelActionResult(
            configured_args=[],
            output_files=[Path("obj/good.out")],
            source_files={
                "//pkg:good": ["src/good.cc"],
                "//pkg:unaccounted": ["src/stray.cc"],
            },
            rust_crates=[],
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
        )
        runner.run.side_effect = bazel_action_impl.BazelActionError(
            msg="Bazel build failed",
            partial_action_result=partial,
            successful_targets={"//pkg:good"},
            failed_targets={"//pkg:bad"},
            bazel_output="ERROR: compile failed in //pkg:bad\n",
        )

        stderr_buf = io.StringIO()
        with contextlib.redirect_stderr(stderr_buf):
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual(
            statuses[0], DelayedActionStatus(action_id=1, status=1, output="")
        )
        self.assertEqual(statuses[1].action_id, 2)
        self.assertEqual(statuses[1].status, 1)
        self.assertIn("ERROR: compile failed in //pkg:bad", statuses[1].output)
        self.assertIn("//pkg:unaccounted", statuses[1].output)

    @mock.patch.object(
        bazel_ninja_delayed_actions,
        "update_gn_targets_symlink",
        autospec=True,
    )
    def test_caches_relpath_across_owners_in_batch(
        self, _mock_symlink: mock.MagicMock
    ) -> None:
        request, targets_by_platform, target_request_map = self._make_batch(
            (
                (1, "//pkg:first", _FUCHSIA),
                (2, "//pkg:second", _FUCHSIA),
            )
        )
        runner = mock.create_autospec(
            bazel_action_impl.BazelActionRunner, instance=True
        )
        shared_src = os.path.abspath("src/shared.cc")
        ignored_src = (
            "build/bazel/ninja_delayed_action.gn_targets/pkg/BUILD.bazel"
        )
        only_second_src = os.path.abspath("src/second.cc")
        runner.run.return_value = bazel_action_impl.BazelActionResult(
            configured_args=[],
            output_files=[Path("obj/first.out"), Path("obj/second.out")],
            source_files={
                "//pkg:first": [shared_src, ignored_src],
                "//pkg:second": [shared_src, only_second_src],
            },
            rust_crates=[],
            successful_targets={"//pkg:first", "//pkg:second"},
        )

        with mock.patch("os.path.relpath", wraps=os.path.relpath) as relpath:
            statuses = _execute_delayed_actions(
                ninja_request=request,
                targets_by_platform=targets_by_platform,
                target_request_map=target_request_map,
                extra_targets_by_owner={},
                bazel_paths=self.bazel_paths,
                global_bazel_args=self.global_args,
                bazel_action_runner=runner,
                time_profile=build_utils.TimeProfile(),
                env={},
            )

        self.assertEqual([s.status for s in statuses], [0, 0])
        source_calls = [
            call.args[0]
            for call in relpath.call_args_list
            if call.args[0] in (shared_src, only_second_src, ignored_src)
        ]
        self.assertEqual(source_calls, [shared_src, only_second_src])
        first_depfile = request.actions[0].ninja_depfile.read_text()
        second_depfile = request.actions[1].ninja_depfile.read_text()
        self.assertIn("src/shared.cc", first_depfile)
        self.assertNotIn(ignored_src, first_depfile)
        self.assertIn("src/shared.cc", second_depfile)
        self.assertIn("src/second.cc", second_depfile)


if __name__ == "__main__":
    unittest.main()
