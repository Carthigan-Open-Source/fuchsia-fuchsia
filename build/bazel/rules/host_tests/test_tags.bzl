# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Bazel test tags that Fuchsia's test discovery treats specially."""

visibility(["//..."])

# Marks host tests that need Fuchsia assembly inputs, such as a product bundle
# built at build time, so `regenerator.py` routes them to
# //build/bazel/assembly_host_tests rather than //build/bazel/host_tests.
# LINT.IfChange(needs_assembly_tag)
NEEDS_ASSEMBLY_TAG = "fuchsia:needs_assembly"
# LINT.ThenChange(//build/bazel/scripts/bazel_tests_utils.py:needs_assembly_tag)

# Marks end-to-end host tests (such as `python_mobly_test()` and
# `emulator_go_test()`) so `bazel_test_suite()` only selects them when
# `test_kinds` explicitly includes `"e2e"`.
# LINT.IfChange(e2e_tag)
E2E_TAG = "fuchsia:e2e"
# LINT.ThenChange(
#     //build/bazel/scripts/bazel_tests_utils.py:e2e_tag,
#     //scripts/shac/bazel_lint/checks/test_rules_utils.py:e2e_tag,
# )
