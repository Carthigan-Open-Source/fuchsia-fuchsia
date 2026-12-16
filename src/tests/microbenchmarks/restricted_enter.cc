// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cstdint>

#include <perftest/perftest.h>

#include "restricted_enter_common.h"

// These benchmarks measure restricted mode entry and exit in a regular
// process, where normal mode and restricted mode use the same address space.
// See restricted_enter_shared_process.cc for the split address space
// equivalents.

#if defined(__x86_64__) || defined(__aarch64__)

namespace {

bool RestrictedEnterAndExitViaSyscall(perftest::RepeatState* state) {
  uint64_t tls_storage[restricted_enter::kTlsSize / sizeof(uint64_t)] = {};
  restricted_enter::RunSyscallLoop(state, reinterpret_cast<uintptr_t>(bounce),
                                   reinterpret_cast<uintptr_t>(tls_storage));
  return true;
}

bool RestrictedEnterAndExitViaException(perftest::RepeatState* state) {
  uint64_t tls_storage[restricted_enter::kTlsSize / sizeof(uint64_t)] = {};
  restricted_enter::RunExceptionLoop(state, reinterpret_cast<uintptr_t>(generate_exception),
                                     reinterpret_cast<uintptr_t>(tls_storage));
  return true;
}

void RegisterTests() {
  perftest::RegisterTest("RestrictedEnterAndExitViaSyscall", RestrictedEnterAndExitViaSyscall);
  perftest::RegisterTest("RestrictedEnterAndExitViaException", RestrictedEnterAndExitViaException);
}

PERFTEST_CTOR(RegisterTests)

}  // namespace

#endif  // __x86_64__ || __aarch64
