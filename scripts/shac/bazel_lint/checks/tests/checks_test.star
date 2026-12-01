# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Runs all Starlark tests for bazel_lint checks."""

load("./build_settings_test.star", "run_build_settings_tests")
load("./bzl_require_load_visibility_test.star", "run_bzl_require_load_visibility_tests")
load("./fuchsia_wrappers_test.star", "run_fuchsia_wrappers_tests")
load("./fx_test_unique_package_test.star", "run_fx_test_unique_package_tests")
load("./host_constraints_test.star", "run_host_constraints_tests")
load("./load_visibility_test.star", "run_load_visibility_tests")
load("./migration_bazel2gn_overwrites_test.star", "run_migration_bazel2gn_overwrites_tests")
load("./package_default_visibility_test.star", "run_package_default_visibility_tests")
load("./repository_paths_test.star", "run_repository_paths_tests")
load("./root_package_labels_test.star", "run_root_package_labels_tests")
load("./target_visibility_test.star", "run_target_visibility_tests")
load("./test_suite_target_compatible_with_test.star", "run_test_suite_target_compatible_with_tests")
load("./vendor_paths_test.star", "run_vendor_paths_tests")
load("./visibility_for_public_by_default_types_test.star", "run_visibility_for_public_by_default_types_tests")

def test_bazel_lint_checks():
    """Executes all registered bazel_lint check test suites."""

    # LINT.IfChange(run_all_check_tests)
    run_build_settings_tests()
    run_bzl_require_load_visibility_tests()
    run_fuchsia_wrappers_tests()
    run_fx_test_unique_package_tests()
    run_host_constraints_tests()
    run_load_visibility_tests()
    run_migration_bazel2gn_overwrites_tests()
    run_package_default_visibility_tests()
    run_repository_paths_tests()
    run_root_package_labels_tests()
    run_target_visibility_tests()
    run_test_suite_target_compatible_with_tests()
    run_vendor_paths_tests()
    run_visibility_for_public_by_default_types_tests()
    # LINT.ThenChange(//scripts/shac/bazel_lint/checks/__init__.py:all_checks)
