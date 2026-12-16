// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/scheduler/role.h>
#include <lib/zx/process.h>
#include <lib/zx/resource.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>
#include <zircon/assert.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/threads.h>
#include <zircon/types.h>

#include <cstdint>
#include <thread>

#include <perftest/perftest.h>

#include "assert.h"
#include "restricted_enter_common.h"

// These benchmarks measure restricted mode entry and exit in a process with a
// split normal/restricted address space, where each transition also switches
// address spaces. See restricted_enter.cc for the regular process equivalents.
//
// This must run in a process created with ZX_PROCESS_SHARED, since such a
// process is required as the prototype for zx_process_create_shared().

#if defined(__x86_64__) || defined(__aarch64__)

namespace {

// Makes threads created by the calling thread start in `proc` for as long as
// this object is in scope.
class ScopedThreadProcess {
 public:
  explicit ScopedThreadProcess(zx_handle_t proc) : prev_proc_(thrd_set_zx_process(proc)) {}
  ScopedThreadProcess(const ScopedThreadProcess&) = delete;
  ScopedThreadProcess& operator=(const ScopedThreadProcess&) = delete;
  ~ScopedThreadProcess() { thrd_set_zx_process(prev_proc_); }

 private:
  zx_handle_t prev_proc_;
};

// Runs `loop_fn` on a thread in a new process that shares this process's
// normal address space but has its own restricted address space, into which
// the restricted mode code [`code_fn`, `code_end_fn`) and TLS are mapped.
void RunInSplitAddressSpace(perftest::RepeatState* state, void (*code_fn)(), void (*code_end_fn)(),
                            void (*loop_fn)(perftest::RepeatState*, uintptr_t, uintptr_t)) {
  static constexpr char kProcName[] = "restricted-bench";
  zx::process restricted_proc;
  zx::vmar restricted_vmar;
  ASSERT_OK(zx_process_create_shared(zx_process_self(), 0, kProcName, sizeof(kProcName) - 1,
                                     restricted_proc.reset_and_get_address(),
                                     restricted_vmar.reset_and_get_address()));

  // The normal address space is not accessible in restricted mode, so copy the
  // restricted mode code into the restricted address space.
  const size_t page_size = zx_system_get_page_size();
  const uintptr_t code_start = reinterpret_cast<uintptr_t>(code_fn);
  const uintptr_t code_end = reinterpret_cast<uintptr_t>(code_end_fn);
  ZX_ASSERT(code_end > code_start);
  const size_t code_size = code_end - code_start;
  ZX_ASSERT(code_size <= page_size);

  zx::vmo code_vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &code_vmo));
  ASSERT_OK(code_vmo.write(reinterpret_cast<const void*>(code_fn), 0, code_size));
  ASSERT_OK(code_vmo.replace_as_executable(zx::resource(), &code_vmo));

  zx_vaddr_t code_addr = 0;
  ASSERT_OK(restricted_vmar.map(ZX_VM_PERM_READ | ZX_VM_PERM_EXECUTE | ZX_VM_MAP_RANGE, 0, code_vmo,
                                0, page_size, &code_addr));

  // Likewise, the TLS that the restricted mode code writes to must be mapped
  // in the restricted address space.
  ZX_ASSERT(restricted_enter::kTlsSize <= page_size);
  zx::vmo tls_vmo;
  ASSERT_OK(zx::vmo::create(page_size, 0, &tls_vmo));
  ASSERT_OK(tls_vmo.op_range(ZX_VMO_OP_COMMIT, 0, page_size, nullptr, 0));

  zx_vaddr_t tls_addr = 0;
  ASSERT_OK(restricted_vmar.map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE | ZX_VM_MAP_RANGE, 0, tls_vmo, 0,
                                page_size, &tls_addr));

  std::thread worker;
  {
    ScopedThreadProcess scoped_proc(restricted_proc.get());
    worker = std::thread([state, code_addr, tls_addr, loop_fn] {
#if BOARD_IS_VIM3
      ASSERT_OK(
          fuchsia_scheduler::SetRoleForThisThread("fuchsia.microbenchmarks.pin_to_vim3_big_cores"));
#endif
      loop_fn(state, code_addr, tls_addr);
    });
  }
  worker.join();
}

bool RestrictedEnterAndExitViaSyscall(perftest::RepeatState* state) {
  RunInSplitAddressSpace(state, bounce, bounce_end, restricted_enter::RunSyscallLoop);
  return true;
}

bool RestrictedEnterAndExitViaException(perftest::RepeatState* state) {
  RunInSplitAddressSpace(state, generate_exception, generate_exception_end,
                         restricted_enter::RunExceptionLoop);
  return true;
}

void RegisterTests() {
  perftest::RegisterTest("RestrictedEnterAndExitViaSyscall", RestrictedEnterAndExitViaSyscall);
  perftest::RegisterTest("RestrictedEnterAndExitViaException", RestrictedEnterAndExitViaException);
}

PERFTEST_CTOR(RegisterTests)

}  // namespace

#endif  // __x86_64__ || __aarch64__
