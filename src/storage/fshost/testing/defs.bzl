# Copyright 2026 The Fuchsia Authors. All rights reserved.
# Use of this source code is governed by a BSD-style license that can be
# found in the LICENSE file.

"""Component lists for Bazel tests using test-fshost."""

visibility(["//..."])

# Runtime components required in any fx_package / fx_test that launches
# `#meta/test-fshost.cm` and `#meta/test-fshost_config.cm` (mirroring GN's
# `//src/storage/fshost/testing:test-fshost`).
# LINT.IfChange(test_fshost_components)
TEST_FSHOST_COMPONENTS = [
    "//src/storage/fshost/testing:test-fshost.comp",
    "//src/storage/fshost/testing:test-fshost.config",
    "//src/storage/fshost/testing:gpt_component",
    "//src/storage/fshost/testing:memfs_component",
    "//src/storage/fshost/testing:fxfs_crypt",
    "//src/storage/fxfs:fxfs_component",
]
# LINT.ThenChange(//src/storage/fshost/fshost.gni:test_fshost_components)
