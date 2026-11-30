// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_FUZZING_TESTS_TEST_FUZZER_SHLIB_H_
#define BUILD_BAZEL_RULES_FUZZING_TESTS_TEST_FUZZER_SHLIB_H_

#include <stdint.h>

__attribute__((visibility("default"))) uint32_t TestFuzzerMix(uint32_t value);

#endif  // BUILD_BAZEL_RULES_FUZZING_TESTS_TEST_FUZZER_SHLIB_H_
