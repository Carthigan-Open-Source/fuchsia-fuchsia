// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/icu/tests/icu_cpp_lib.h"

#include "build/bazel/rules/icu/tests/test_icu_headers.h"

namespace icu_rules_test {

uint8_t GetRuntimeIcuMajorVersion() {
  UVersionInfo version_info = {};
  u_getVersion(version_info);
  return version_info[0];
}

uint8_t GetCompileTimeIcuMajorVersion() { return U_ICU_VERSION_MAJOR_NUM; }

}  // namespace icu_rules_test
