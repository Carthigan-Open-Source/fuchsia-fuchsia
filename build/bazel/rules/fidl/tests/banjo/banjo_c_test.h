// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_FIDL_TESTS_BANJO_BANJO_C_TEST_H_
#define BUILD_BAZEL_RULES_FIDL_TESTS_BANJO_BANJO_C_TEST_H_

#include <stdint.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

__BEGIN_CDECLS

zx_status_t run_banjo_c_roundtrip(uint32_t input_id, uint32_t* out_applied_id,
                                  uint32_t* out_version);

__END_CDECLS

#endif  // BUILD_BAZEL_RULES_FIDL_TESTS_BANJO_BANJO_C_TEST_H_
