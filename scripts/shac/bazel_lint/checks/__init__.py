# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Imports all Bazel lint check modules to register them with the framework."""

# Ensure shac check registration (in //scripts/shac/bazel.star or, for
# migration-only checks, //scripts/shac/bazel_migration.star), Starlark tests,
# and test filegroups are updated when adding or removing checks.
# LINT.IfChange(all_checks)
from . import (
    build_settings,
    bzl_require_load_visibility,
    fuchsia_wrappers,
    fx_test_unique_package,
    host_constraints,
    load_visibility,
    migration_bazel2gn_overwrites,
    migration_unused_bazel2gn_metadata,
    no_test_suite_rollups,
    no_undiscovered_test_targets,
    package_default_visibility,
    registered_repository_labels,
    repository_paths,
    root_package_labels,
    target_visibility,
    test_visibility,
    vendor_paths,
    visibility_for_public_by_default_types,
)

# LINT.ThenChange(
#     //scripts/shac/bazel.star:register_all_checks,
#     //scripts/shac/bazel_lint/checks/BUILD.bazel:all_check_files,
#     //scripts/shac/bazel_lint/checks/tests/BUILD.bazel:all_check_test_files,
# )

# Importing the check modules registers them with the framework.
__all__ = [
    "build_settings",
    "bzl_require_load_visibility",
    "fuchsia_wrappers",
    "fx_test_unique_package",
    "host_constraints",
    "load_visibility",
    "migration_bazel2gn_overwrites",
    "migration_unused_bazel2gn_metadata",
    "no_test_suite_rollups",
    "no_undiscovered_test_targets",
    "package_default_visibility",
    "registered_repository_labels",
    "repository_paths",
    "root_package_labels",
    "target_visibility",
    "test_visibility",
    "vendor_paths",
    "visibility_for_public_by_default_types",
]
