// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_TESTS_HWREG_ASM_HEADER_CONSUMER_H_
#define BUILD_BAZEL_RULES_TESTS_HWREG_ASM_HEADER_CONSUMER_H_

#include <stdint.h>

uint32_t GetNestedOffset();
uint32_t GetNestedExtra();
uint32_t GetFlatMagic();

#endif  // BUILD_BAZEL_RULES_TESTS_HWREG_ASM_HEADER_CONSUMER_H_
