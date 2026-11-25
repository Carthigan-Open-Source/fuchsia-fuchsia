// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/drivers/tests/test_config_driver_config.h"

// Intentionally included by bare header name to exercise `includes = ["."]` on
// `dml_parser_cc_library()`, matching `fuchsia_driver_dml_cpp_parser()` in GN.
#include "test_driver_parser.h"

namespace {
[[maybe_unused]] bool ReadDefaultConfig(test_config_driver_config::Config config) {
  return config.enabled();
}
}  // namespace

// NOLINTNEXTLINE(bugprone-reserved-identifier)
extern "C" __attribute__((visibility("default"))) const char __fuchsia_driver_registration__[] =
    "test_cc_driver";
