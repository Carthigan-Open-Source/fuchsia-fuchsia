// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_CC_TESTS_SRC_TOP_SHLIB_INCLUDE_TOP_SHLIB_TOP_SHLIB_H_
#define BUILD_BAZEL_RULES_CC_TESTS_SRC_TOP_SHLIB_INCLUDE_TOP_SHLIB_TOP_SHLIB_H_

// `<shared_lib/shared_lib.h>` and `<static_lib/static_lib.h>` (the latter
// unused in this header) exercise propagation of `hdrs` and `includes` from
// shared and static public `deps`; `<top_shlib/internal.h>` exercises internal
// headers in `srcs`.
#include <shared_lib/shared_lib.h>
#include <static_lib/static_lib.h>
#include <top_shlib/internal.h>

int TopSharedValue();

inline int TopInlineValue() { return kInternalConstant + SharedLibValue(); }

#endif  // BUILD_BAZEL_RULES_CC_TESTS_SRC_TOP_SHLIB_INCLUDE_TOP_SHLIB_TOP_SHLIB_H_
