// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef BUILD_BAZEL_RULES_CC_TESTS_SRC_INCLUDE_PREFIX_LIB_INCLUDE_CHECKED_IN_H_
#define BUILD_BAZEL_RULES_CC_TESTS_SRC_INCLUDE_PREFIX_LIB_INCLUDE_CHECKED_IN_H_

// Included by a path relative to this file, which must keep working when this
// header is reached through a forwarding header.
#include "neighbor.h"

inline int CheckedIn() { return Neighbor() + 1; }

#endif  // BUILD_BAZEL_RULES_CC_TESTS_SRC_INCLUDE_PREFIX_LIB_INCLUDE_CHECKED_IN_H_
