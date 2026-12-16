// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_
#define SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_

#include <cstddef>
#include <cstdint>

#include <perftest/perftest.h>

// Code shared by the restricted mode benchmarks that run in a regular process
// (restricted_enter.cc) and those that run in a process with a split
// normal/restricted address space (restricted_enter_shared_process.cc).

// Restricted mode code, defined in assembly in restricted_enter_common.cc.
// Each routine is position-independent, uses no stack, and spans
// [`name`, `name_end`), so it can be run in place or copied into another
// address space.
extern "C" {

// Loops forever making syscalls.
void bounce();
void bounce_end();

// Executes an undefined instruction.
void generate_exception();
void generate_exception_end();

}  // extern "C"

namespace restricted_enter {

// The number of bytes of writable memory that must be mapped at the `tls_addr`
// passed to the functions below.
inline constexpr size_t kTlsSize = 2 * sizeof(uint64_t);

// Binds restricted state to the calling thread and repeatedly enters
// restricted mode at `pc`, with the thread pointer register(s) pointing into
// `tls_addr`, until `state` says to stop. `pc` must be the address of a copy
// of `bounce`, so that each iteration exits restricted mode via a syscall.
void RunSyscallLoop(perftest::RepeatState* state, uintptr_t pc, uintptr_t tls_addr);

// Like RunSyscallLoop(), but `pc` must be the address of a copy of
// `generate_exception`, so that each iteration exits restricted mode via an
// undefined instruction exception.
void RunExceptionLoop(perftest::RepeatState* state, uintptr_t pc, uintptr_t tls_addr);

}  // namespace restricted_enter

#endif  // SRC_TESTS_MICROBENCHMARKS_RESTRICTED_ENTER_COMMON_H_
