// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "build/bazel/rules/icu/tests/icu_cpp_lib.h"
#include "build/bazel/rules/icu/tests/icu_ffi_staticlib.h"

int main() {
  const uint8_t runtime_major = icu_rules_test::GetRuntimeIcuMajorVersion();
  const uint8_t compile_major = icu_rules_test::GetCompileTimeIcuMajorVersion();
  if (runtime_major < 70 || runtime_major != compile_major) {
    return 1;
  }
  if (icu_test_ffi_major_version() != runtime_major) {
    return 2;
  }
  if (!icu_test_ffi_uloc_canonical_ok()) {
    return 3;
  }
  return 0;
}
