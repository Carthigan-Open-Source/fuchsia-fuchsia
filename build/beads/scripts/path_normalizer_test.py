# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

import pathlib
import tempfile
import unittest

from build.bazel.scripts import build_utils
from build.beads.scripts import path_normalizer


class PathNormalizerTest(unittest.TestCase):
    def setUp(self) -> None:
        self.temp_dir = tempfile.TemporaryDirectory()
        self.fuchsia_dir = pathlib.Path(self.temp_dir.name) / "fuchsia"
        self.build_dir = self.fuchsia_dir / "out" / "default"
        self.fuchsia_dir.mkdir(parents=True)
        self.build_dir.mkdir(parents=True)

        self.gn_normalizer = path_normalizer.GnPathNormalizer(
            self.fuchsia_dir, self.build_dir
        )

        (self.fuchsia_dir / ".jiri_manifest").touch()
        build_utils.BazelPaths.write_topdir_config_for_test(
            self.fuchsia_dir, "gen/build/bazel"
        )
        bazel_paths = build_utils.BazelPaths(self.fuchsia_dir, self.build_dir)
        self.bazel_normalizer = path_normalizer.BazelPathNormalizer(bazel_paths)

    def tearDown(self) -> None:
        self.temp_dir.cleanup()

    def test_gn_path_normalizer(self) -> None:
        # Relative source root paths
        self.assertEqual(
            self.gn_normalizer.normalize_path("../../src/foo.cc"),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path("../.."),
            "{SOURCE_ROOT}",
        )
        # Relative out root
        self.assertEqual(
            self.gn_normalizer.normalize_path(".."),
            "{OUT_ROOT}",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path("../obj/foo"),
            "{OUT_ROOT}/obj/foo",
        )
        # Relative build dir / current dir
        self.assertEqual(
            self.gn_normalizer.normalize_path("."),
            "{BUILD_DIR}",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path("./obj/foo.o"),
            "obj/foo.o",
        )
        # Absolute paths
        self.assertEqual(
            self.gn_normalizer.normalize_path(str(self.fuchsia_dir)),
            "{SOURCE_ROOT}",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path(
                str(self.fuchsia_dir / "src/foo.cc")
            ),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path(str(self.build_dir)),
            "{BUILD_DIR}",
        )
        self.assertEqual(
            self.gn_normalizer.normalize_path(
                str(self.build_dir / "obj/foo.o")
            ),
            "obj/foo.o",
        )

        # Unresolved ../ should raise ValueError
        with self.assertRaises(ValueError):
            self.gn_normalizer.normalize_path("../../../outside/file.txt")

    def test_bazel_path_normalizer(self) -> None:
        # Relative paths in execroot
        self.assertEqual(
            self.bazel_normalizer.normalize_path("src/foo.cc"),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path("./src/foo.cc"),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                "bazel-out/k8-fastbuild/bin/foo"
            ),
            "{BAZEL_OUT}/k8-fastbuild/bin/foo",
        )
        # In-tree source file symlinked into bazel-out bin directory
        test_src = self.fuchsia_dir / "src" / "bar.rs"
        test_src.parent.mkdir(parents=True, exist_ok=True)
        test_src.write_text("// test")
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                "bazel-out/k8-fastbuild/bin/src/bar.rs"
            ),
            "{SOURCE_ROOT}/src/bar.rs",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                "external/+rules_rust+rules_rust/foo.rs"
            ),
            "{OUTPUT_BASE}/external/+rules_rust+rules_rust/foo.rs",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                "./external/fuchsia_sdk/include/foo.h"
            ),
            "{OUTPUT_BASE}/external/fuchsia_sdk/include/foo.h",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path("."),
            "{SOURCE_ROOT}",
        )
        # Absolute paths
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                str(self.bazel_normalizer._execroot / "src/foo.cc")
            ),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                str(self.fuchsia_dir / "src/foo.cc")
            ),
            "{SOURCE_ROOT}/src/foo.cc",
        )
        self.assertEqual(
            self.bazel_normalizer.normalize_path(
                str(
                    self.bazel_normalizer._output_base
                    / "external/foo_pkg/bar.cc"
                )
            ),
            "{OUTPUT_BASE}/external/foo_pkg/bar.cc",
        )

        # Unresolved ../ should raise ValueError
        with self.assertRaises(ValueError):
            self.bazel_normalizer.normalize_path("../unknown/repo/file.txt")

    def test_normalize_pgo_profile_path(self) -> None:
        # BazelPathNormalizer maps only the generated @fuchsia_build_info//:pgo.profdata
        # symlink target (either execroot-relative or absolute) to <GENERATED>/pgo.profdata.
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                "external/fuchsia_build_info+/pgo.profdata",
                self.bazel_normalizer,
            ),
            "<GENERATED>/pgo.profdata",
        )
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                str(
                    self.bazel_normalizer._output_base
                    / "external/fuchsia_build_info+/pgo.profdata"
                ),
                self.bazel_normalizer,
            ),
            "<GENERATED>/pgo.profdata",
        )
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                "src/other/profile.profdata",
                self.bazel_normalizer,
            ),
            "{SOURCE_ROOT}/src/other/profile.profdata",
        )

        # GnPathNormalizer(pgo_profile_path=...) matches paths that normalize to the
        # configured GN pgo_profile_path and preserves mismatched paths.
        gn_with_pgo = path_normalizer.GnPathNormalizer(
            self.fuchsia_dir,
            self.build_dir,
            pgo_profile_path="../../vendor/pgo/app.profdata",
        )
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                "../../vendor/pgo/app.profdata",
                gn_with_pgo,
            ),
            "<GENERATED>/pgo.profdata",
        )
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                str(self.fuchsia_dir / "vendor/pgo/app.profdata"),
                gn_with_pgo,
            ),
            "<GENERATED>/pgo.profdata",
        )
        self.assertEqual(
            path_normalizer.normalize_pgo_profile_path(
                "../../vendor/pgo/other.profdata",
                gn_with_pgo,
            ),
            "{SOURCE_ROOT}/vendor/pgo/other.profdata",
        )


if __name__ == "__main__":
    unittest.main()
