// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_ICU_TESTS_ICU_CPP_LIB_H_
#define BUILD_BAZEL_RULES_ICU_TESTS_ICU_CPP_LIB_H_

#include <cstdint>

namespace icu_rules_test {

// Queries ICU4C `u_getVersion()` at runtime and returns the major version.
uint8_t GetRuntimeIcuMajorVersion();

// Returns the compile-time `U_ICU_VERSION_MAJOR_NUM` macro from ICU headers.
uint8_t GetCompileTimeIcuMajorVersion();

}  // namespace icu_rules_test

#endif  // BUILD_BAZEL_RULES_ICU_TESTS_ICU_CPP_LIB_H_
