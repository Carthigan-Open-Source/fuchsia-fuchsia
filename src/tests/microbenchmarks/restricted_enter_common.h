// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_
#define SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_

#include <perftest/perftest.h>

// The restricted mode benchmarks, defined in restricted_enter_common.cc so
// that they can be shared by more than one benchmark executable.
bool RestrictedEnterAndExitViaSyscall(perftest::RepeatState* state);
bool RestrictedEnterAndExitViaException(perftest::RepeatState* state);

#endif  // SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_
