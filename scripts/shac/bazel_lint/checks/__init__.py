# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Imports all Bazel lint check modules to register them with the framework."""

# Ensure shac check registration (in //scripts/shac/bazel.star or, for
# migration-only checks, //scripts/shac/bazel_migration.star), Starlark tests,
# and test filegroups are updated when adding or removing checks.
# LINT.IfChange(all_checks)
from . import (
    bzl_files_have_load_visibility,
    fx_test_unique_package,
    load_visibility,
    migration_bazel2gn_overwrites,
    migration_no_unused_bazel2gn_metadata,
    no_colon_slash_labels,
    no_cpu_specific_host_constraints,
    no_disallowed_vendor_paths,
    no_implicit_public_target_visibility,
    no_local_build_settings,
    no_main_repo_labels_for_external_repos,
    no_public_target_visibility,
    no_root_package_labels,
    no_sdk_references_in_platform,
    no_test_suite_rollups,
    no_test_visibility,
    no_undiscovered_test_targets,
    no_unwrapped_upstream_rule_uses,
    package_default_visibility,
)

# LINT.ThenChange(
#     //scripts/shac/bazel.star:register_all_checks,
#     //scripts/shac/bazel_lint/checks/BUILD.bazel:all_check_files,
#     //scripts/shac/bazel_lint/checks/tests/BUILD.bazel:all_check_test_files,
# )

# Importing the check modules registers them with the framework.
__all__ = [
    "bzl_files_have_load_visibility",
    "fx_test_unique_package",
    "load_visibility",
    "migration_bazel2gn_overwrites",
    "migration_no_unused_bazel2gn_metadata",
    "no_colon_slash_labels",
    "no_cpu_specific_host_constraints",
    "no_disallowed_vendor_paths",
    "no_implicit_public_target_visibility",
    "no_local_build_settings",
    "no_main_repo_labels_for_external_repos",
    "no_public_target_visibility",
    "no_root_package_labels",
    "no_sdk_references_in_platform",
    "no_test_suite_rollups",
    "no_test_visibility",
    "no_undiscovered_test_targets",
    "no_unwrapped_upstream_rule_uses",
    "package_default_visibility",
]
