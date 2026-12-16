// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_ICU_TESTS_ICU_FFI_STATICLIB_H_
#define BUILD_BAZEL_RULES_ICU_TESTS_ICU_FFI_STATICLIB_H_

#include <stdbool.h>
#include <stdint.h>

#ifdef __cplusplus
extern "C" {
#endif

uint32_t icu_test_ffi_major_version(void);
bool icu_test_ffi_uloc_canonical_ok(void);

#ifdef __cplusplus
}
#endif

#endif  // BUILD_BAZEL_RULES_ICU_TESTS_ICU_FFI_STATICLIB_H_
