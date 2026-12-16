// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_RUST_TESTS_TEST_BINDGEN_H_
#define BUILD_BAZEL_RULES_RUST_TESTS_TEST_BINDGEN_H_

#include <stdint.h>

#define TEST_BINDGEN_VALUE ((uint32_t)42)

typedef struct test_bindgen_struct {
  uint32_t value;
} test_bindgen_struct_t;

#endif  // BUILD_BAZEL_RULES_RUST_TESTS_TEST_BINDGEN_H_
