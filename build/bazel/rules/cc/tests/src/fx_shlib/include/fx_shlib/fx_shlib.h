// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_CC_TESTS_SRC_FX_SHLIB_INCLUDE_FX_SHLIB_FX_SHLIB_H_
#define BUILD_BAZEL_RULES_CC_TESTS_SRC_FX_SHLIB_INCLUDE_FX_SHLIB_FX_SHLIB_H_

#include <fx_shlib/internal.h>
#include <shared_lib/shared_lib.h>
#include <static_lib/static_lib.h>

extern "C" {
int FxShlibValue();
int FxShlibUnreferencedValue();
}

inline int FxShlibInlineValue() {
  return kFxShlibInternalConstant + SharedLibValue() + FX_SHLIB_PUBLIC_DEFINE;
}

#endif  // BUILD_BAZEL_RULES_CC_TESTS_SRC_FX_SHLIB_INCLUDE_FX_SHLIB_FX_SHLIB_H_
