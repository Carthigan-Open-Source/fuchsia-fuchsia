// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/fit/defer.h>
#include <lib/zx/channel.h>
#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <lib/zx/resource.h>
#include <lib/zx/result.h>
#include <lib/zx/thread.h>
#include <lib/zx/vmo.h>
#include <zircon/syscalls-next.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>
#include <zircon/threads.h>

#include <cstddef>
#include <thread>

#include <zxtest/zxtest.h>

#include "helpers.h"
#include "write_to_stack_blob.h"

namespace {

void RunRestrictedMode(zx_vaddr_t cs_addr, zx_vaddr_t stack_addr, bool write_stack_from_normal_mode,
                       std::optional<zx_excp_type_t> expected_exception, zx_status_t* result) {
  // Set up the restricted state.
  zx::vmo restricted;
  *result = zx_restricted_bind_state(0, restricted.reset_and_get_address(), nullptr);
  if (*result != ZX_OK) {
    return;
  }
  zx_restricted_state_t state{};
#if defined(__x86_64__)
  state.rsp = reinterpret_cast<uintptr_t>(stack_addr);
  state.ip = reinterpret_cast<uintptr_t>(cs_addr);
#elif defined(__aarch64__) || defined(__riscv)  // defined(__x86_64__)
  state.sp = reinterpret_cast<uintptr_t>(stack_addr);
  state.pc = reinterpret_cast<uintptr_t>(cs_addr);
#endif                                          // defined(__arch64__) || defined(__riscv)
  *result = restricted.write(&state, 0, sizeof(state));
  if (*result != ZX_OK) {
    return;
  }

  if (write_stack_from_normal_mode) {
    // Write to the slot that the restricted mode routine writes to. Unless this thread is
    // preempted first, normal mode's translation of the stack's address is still in this CPU's
    // TLB when restricted mode starts.
    *reinterpret_cast<volatile uint64_t*>(stack_addr - 8) = 0;
  }

  // Enter restricted mode.
  zx_restricted_reason_t exit_reason = 99;
  *result = restricted_enter_wrapper(0, &exit_reason);
  if (*result != ZX_OK) {
    return;
  }

  if (expected_exception) {
    // If we expected an exception, check that we got that exception and return.
    if (exit_reason != ZX_RESTRICTED_REASON_EXCEPTION) {
      *result = ZX_ERR_INTERNAL;
      return;
    }
    zx_restricted_exception_t exception_state{};
    *result = restricted.read(&exception_state, 0, sizeof(exception_state));
    if (*result != ZX_OK) {
      return;
    }
    if (exception_state.exception.header.type != expected_exception) {
      *result = ZX_ERR_INTERNAL;
    }
    return;
  } else if (exit_reason != ZX_RESTRICTED_REASON_SYSCALL) {
    // Otherwise, verify that we exited due to a syscall.
    *result = ZX_ERR_INTERNAL;
    return;
  }

  // Validate that the restricted mode routine wrote the right value to the stack without going
  // through zx_vmo_read.
  uint8_t expected[8] = {0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa};
  uint8_t* stack_values = reinterpret_cast<uint8_t*>(stack_addr - 8);
  for (size_t i = 0; i < sizeof(expected); i++) {
    if (expected[i] != stack_values[i]) {
      *result = ZX_ERR_INTERNAL;
      return;
    }
  }
}

#if defined(__x86_64__) || defined(__aarch64__)
// Invokes a runtime-mapped code blob with no arguments.
// Disables UBSan function-signature and CFI indirect-call checks because the runtime blob sits at
// a page boundary with no compiler-emitted prologue signature and is not a compiled CFI target.
[[gnu::noinline, clang::no_sanitize("function", "cfi")]]
void CallRestrictedCode(zx_vaddr_t target) {
  using RestrictedFn = void (*)();
  reinterpret_cast<RestrictedFn>(target)();
  // Prevent tail-call optimization so the call always records a return address (`call` pushes onto
  // RSP on x86-64; `blr` sets LR on AArch64).
  asm volatile("" ::: "memory");
}
#endif  // defined(__x86_64__) || defined(__aarch64__)

}  // namespace

TEST(RestrictedModeUnified, Basic) {
  // Create the shared process that will run restricted mode.
  static constexpr char kProcName[] = "restricted-shared-test";
  zx::process restricted_proc;
  zx::vmar restricted_vmar;
  ASSERT_OK(zx_process_create_shared(zx_process_self(), 0, kProcName, sizeof(kProcName),
                                     restricted_proc.reset_and_get_address(),
                                     restricted_vmar.reset_and_get_address()));

  // Set up the restricted mode stack.
  zx::vmo stack;
  const uint32_t stack_size = zx_system_get_page_size();
  zx::result<zx_vaddr_t> res = SetupStack(restricted_vmar.get(), stack_size, &stack);
  ASSERT_OK(res.status_value());
  zx_vaddr_t stack_addr = res.value();

  // Set up the restricted mode code segment.
  res = SetupCodeSegment(restricted_vmar.get(), write_to_stack_blob());
  ASSERT_OK(res.status_value());
  zx_vaddr_t cs_addr = res.value();

  // Spawn a thread inside the shared process that executes `RunRestrictedMode`. We want this
  // thread to have all of the functionality provided by the C runtime (safe stack, libraries,
  // etc.) but we don't want to have to do this ourselves. We accomplish this by setting the
  // current thread's process handle to the shared process' handle, and then spawning a thread
  // using C++ primitives.
  auto prev_proc = thrd_set_zx_process(restricted_proc.get());
  zx_status_t result = ZX_ERR_INTERNAL;
  std::thread restricted_thread(RunRestrictedMode, cs_addr, stack_addr,
                                /*write_stack_from_normal_mode=*/false, std::nullopt, &result);
  thrd_set_zx_process(prev_proc);

  // Wait for the restricted thread to complete.
  restricted_thread.join();
  ASSERT_OK(result);

  // Validate that the restricted mode routine wrote the right value to the stack using a
  // zx_vmo_read.
  uint8_t buffer[8];
  ASSERT_OK(stack.read(buffer, stack_size - 8, 8));
  uint8_t expected[8] = {0xdd, 0xdd, 0xcc, 0xcc, 0xbb, 0xbb, 0xaa, 0xaa};
  for (size_t i = 0; i < sizeof(buffer); i++) {
    EXPECT_EQ(expected[i], buffer[i]);
  }
}

TEST(RestrictedModeUnified, TestRestrictedAccessToSharedRegion) {
  // Create the shared process that will run restricted mode.
  static constexpr char kProcName[] = "restricted-shared-test";
  zx::process restricted_proc;
  zx::vmar restricted_vmar;
  ASSERT_OK(zx_process_create_shared(zx_process_self(), 0, kProcName, sizeof(kProcName),
                                     restricted_proc.reset_and_get_address(),
                                     restricted_vmar.reset_and_get_address()));

  // Set up the restricted mode stack. Note that this stack is in the shared region, so
  // we expect restricted mode to fail with a page fault exception.
  zx::vmo stack;
  const uint32_t stack_size = zx_system_get_page_size();
  zx::result<zx_vaddr_t> res = SetupStack(zx::vmar::root_self()->get(), stack_size, &stack);
  ASSERT_OK(res.status_value());
  zx_vaddr_t stack_addr = res.value();
  auto cleanup_stack = fit::defer([&stack_addr, &stack_size]() {
    zx::vmar::root_self()->unmap(stack_addr - stack_size, stack_size);
  });

  // Set up the restricted mode code segment.
  res = SetupCodeSegment(restricted_vmar.get(), write_to_stack_blob());
  ASSERT_OK(res.status_value());
  zx_vaddr_t cs_addr = res.value();

  // Spawn a thread inside the shared process that executes `RunRestrictedMode`. We want this
  // thread to have all of the functionality provided by the C runtime (safe stack, libraries,
  // etc.) but we don't want to have to do this ourselves. We accomplish this by setting the
  // current thread's process handle to the shared process' handle, and then spawning a thread
  // using C++ primitives.
  //
  // The thread writes to the stack from normal mode, where that is allowed, right before it enters
  // restricted mode. The restricted mode routine's write then comes just after this CPU has cached
  // a translation of the same address, which restricted mode must not be able to use.
  auto prev_proc = thrd_set_zx_process(restricted_proc.get());
  zx_status_t result = ZX_ERR_INTERNAL;
  std::thread restricted_thread(RunRestrictedMode, cs_addr, stack_addr,
                                /*write_stack_from_normal_mode=*/true,
                                std::optional<zx_excp_type_t>(ZX_EXCP_FATAL_PAGE_FAULT), &result);
  thrd_set_zx_process(prev_proc);

  // Wait for the restricted thread to complete.
  restricted_thread.join();
  ASSERT_OK(result);
}

#if defined(__x86_64__) || defined(__aarch64__)
// Assembled code blob copied into the restricted VMAR by
// `NormalModeCannotExecuteRestrictedRegion`:
//   - `kRestrictedNxBlobStart`: `syscall` / `svc #0` (executed in restricted mode to fault the
//     page in and populate restricted mode's TLB with an executable translation).
//   - `kRestrictedNxBlobNop`: `nop; nop; ud2` / `nop; nop; udf #0` (called from normal mode before
//     and after restricted execution; if NX/UXNTable fails, execution reaches the undefined
//     instruction and traps with `ZX_EXCP_UNDEFINED_INSTRUCTION` instead of faulting at the first
//     `nop`).
extern "C" const std::byte kRestrictedNxBlobStart[];
extern "C" const std::byte kRestrictedNxBlobNop[];
extern "C" const std::byte kRestrictedNxBlobEnd[];
__asm__(
    ".pushsection .rodata.restricted_nx_blob,\"a\",@progbits\n"
    ".globl kRestrictedNxBlobStart, kRestrictedNxBlobNop, kRestrictedNxBlobEnd\n"
    ".hidden kRestrictedNxBlobStart, kRestrictedNxBlobNop, kRestrictedNxBlobEnd\n"
#ifdef __aarch64__
    ".balign 4\n"
#endif
    "kRestrictedNxBlobStart:\n"
#ifdef __x86_64__
    "  syscall\n"
    "kRestrictedNxBlobNop:\n"
    "  nop\n"
    "  nop\n"
    "  ud2\n"
#elifdef __aarch64__
    "  svc #0\n"
    "kRestrictedNxBlobNop:\n"
    "  nop\n"
    "  nop\n"
    "  udf #0\n"
#endif
    "kRestrictedNxBlobEnd:\n"
    ".popsection\n");

TEST(RestrictedModeUnified, NormalModeCannotExecuteRestrictedRegion) {
  // Create the shared process that will run restricted mode.
  static constexpr char kProcName[] = "restricted-nx-test";
  zx::process restricted_proc;
  zx::vmar restricted_vmar;
  ASSERT_OK(zx_process_create_shared(zx_process_self(), 0, kProcName, sizeof(kProcName),
                                     restricted_proc.reset_and_get_address(),
                                     restricted_vmar.reset_and_get_address()));

  const size_t blob_size = reinterpret_cast<uintptr_t>(kRestrictedNxBlobEnd) -
                           reinterpret_cast<uintptr_t>(kRestrictedNxBlobStart);
  const size_t nop_offset = reinterpret_cast<uintptr_t>(kRestrictedNxBlobNop) -
                            reinterpret_cast<uintptr_t>(kRestrictedNxBlobStart);
  zx::result<zx_vaddr_t> res =
      SetupCodeSegment(restricted_vmar.get(), {kRestrictedNxBlobStart, blob_size});
  ASSERT_OK(res.status_value());
  const zx_vaddr_t code_addr = res.value();
  const zx_vaddr_t fn_addr = code_addr + nop_offset;

  zx::channel exception_channel;
  ASSERT_OK(restricted_proc.create_exception_channel(0, &exception_channel));

  uint8_t read_opcode = 0;
  zx_status_t thread_result = ZX_OK;

  auto prev_proc = thrd_set_zx_process(restricted_proc.get());
  std::thread test_thread([&] {
    // 1. Attempt to execute the untouched restricted code page from normal mode.
    CallRestrictedCode(fn_addr);

    // 2. Bind restricted state and execute `syscall` / `svc #0` at `code_addr` in restricted mode
    //    so the page is mapped and cached as executable in restricted mode's TLB.
    zx::vmo restricted_state;
    auto run_restricted = [&] {
#ifdef __x86_64__
      zx_restricted_state_t state{.ip = code_addr};
#elifdef __aarch64__
      zx_restricted_state_t state{.pc = code_addr};
#endif
      if (zx_status_t st = restricted_state.write(&state, 0, sizeof(state)); st != ZX_OK) {
        return st;
      }
      zx_restricted_reason_t exit_reason = 99;
      if (zx_status_t st = restricted_enter_wrapper(0, &exit_reason); st != ZX_OK) {
        return st;
      }
      return exit_reason == ZX_RESTRICTED_REASON_SYSCALL ? ZX_OK : ZX_ERR_INTERNAL;
    };

    thread_result = zx_restricted_bind_state(0, restricted_state.reset_and_get_address(), nullptr);
    if (thread_result != ZX_OK) {
      return;
    }
    thread_result = run_restricted();
    if (thread_result != ZX_OK) {
      return;
    }

    // 3. Normal mode must still be able to read data directly from the restricted mapping.
    read_opcode = *reinterpret_cast<const volatile uint8_t*>(fn_addr);

    // 4. Attempting to execute the already-mapped restricted code page from normal mode must fault
    //    due to NX / UXNTable on the unified top-level entry rather than executing or livelocking.
    CallRestrictedCode(fn_addr);

    // 5. Re-enter restricted mode after the normal-mode fault to verify that any non-executable
    //    translation cached under the unified ASID/PCID is not reused in restricted mode.
    thread_result = run_restricted();
  });
  thrd_set_zx_process(prev_proc);

  // If an assertion fails early while `test_thread` is paused or running, terminate
  // `restricted_proc` before detaching so `test_thread` cannot touch locals after scope exit and
  // `~std::thread()` cannot terminate the test binary.
  auto cleanup_thread = fit::defer([&] {
    restricted_proc.kill();
    restricted_proc.wait_one(ZX_TASK_TERMINATED, zx::time::infinite(), nullptr);
    test_thread.detach();
  });

  // Waits for one normal-mode instruction-fetch page fault at `fn_addr`, validates its report, and
  // simulates `ret` so `test_thread` unwinds cleanly.
  auto expect_nx_fault = [&](bool expect_present) {
    zx_signals_t pending = 0;
    ASSERT_OK(exception_channel.wait_one(ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED,
                                         zx::time::infinite(), &pending));
    ASSERT_NE(0u, pending & ZX_CHANNEL_READABLE);

    zx_exception_info_t info{};
    zx::exception exception;
    ASSERT_OK(exception_channel.read(0, &info, exception.reset_and_get_address(), sizeof(info), 1,
                                     nullptr, nullptr));

    zx::thread faulting_thread;
    ASSERT_OK(exception.get_thread(&faulting_thread));

    zx_thread_state_general_regs_t regs{};
    ASSERT_OK(faulting_thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)));
#ifdef __x86_64__
    EXPECT_EQ(fn_addr, regs.rip);
#elifdef __aarch64__
    EXPECT_EQ(fn_addr, regs.pc);
#endif
    ASSERT_EQ(ZX_EXCP_FATAL_PAGE_FAULT, info.type);

    zx_exception_report_t report{};
    ASSERT_OK(faulting_thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report, sizeof(report),
                                       nullptr, nullptr));
    EXPECT_EQ(ZX_ERR_ACCESS_DENIED, static_cast<zx_status_t>(report.context.synth_code));
#ifdef __x86_64__
    EXPECT_EQ(fn_addr, report.context.arch.u.x86_64.cr2);

    constexpr uint64_t kPfexPresent = 0x1;
    constexpr uint64_t kPfexUser = 0x4;
    constexpr uint64_t kPfexInstruction = 0x10;
    const uint64_t expected_err =
        (expect_present ? kPfexPresent : 0) | kPfexUser | kPfexInstruction;
    EXPECT_EQ(expected_err, report.context.arch.u.x86_64.err_code &
                                (kPfexPresent | kPfexUser | kPfexInstruction));

    uint64_t return_rip = 0;
    size_t actual_read = 0;
    ASSERT_OK(restricted_proc.read_memory(regs.rsp, &return_rip, sizeof(return_rip), &actual_read));
    ASSERT_EQ(sizeof(return_rip), actual_read);

    regs.rip = return_rip;
    regs.rsp += sizeof(return_rip);
#elifdef __aarch64__
    EXPECT_EQ(fn_addr, report.context.arch.u.arm_64.far);

    // Instruction Abort from a lower Exception level (EC == 0x20), with Translation fault
    // (IFSC == 0b0001xx) when unmapped or Permission fault (IFSC == 0b0011xx, UXNTable) when
    // mapped.
    constexpr uint32_t kEsrEcInstructionAbortLowerEl = 0x20;
    constexpr uint32_t kEsrIfscTypeMask = 0x3c;
    constexpr uint32_t kEsrIfscTranslation = 0x04;
    constexpr uint32_t kEsrIfscPermission = 0x0c;
    const uint32_t esr = report.context.arch.u.arm_64.esr;
    EXPECT_EQ(kEsrEcInstructionAbortLowerEl, (esr >> 26) & 0x3fu);
    EXPECT_EQ(expect_present ? kEsrIfscPermission : kEsrIfscTranslation, esr & kEsrIfscTypeMask);

    // Simulate `ret` and clear `CPSR.BTYPE` (bits 11:10) left set by `blr` so resuming at the
    // return address in `CallRestrictedCode` will not trigger a BTI fault when BTI is enabled.
    constexpr uint64_t kCpsrBtypeMask = 0x3ull << 10;
    regs.pc = regs.lr;
    regs.cpsr &= ~kCpsrBtypeMask;
#endif
    ASSERT_OK(faulting_thread.write_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs)));

    uint32_t handled = ZX_EXCEPTION_STATE_HANDLED;
    ASSERT_OK(exception.set_property(ZX_PROP_EXCEPTION_STATE, &handled, sizeof(handled)));
  };

  // Fault 0: untouched restricted code page called from normal mode.
  ASSERT_NO_FATAL_FAILURE(expect_nx_fault(/*expect_present=*/false));
  // Fault 1: mapped & previously restricted-executed code page called from normal mode
  // (hardware top-level NX / UXNTable violation).
  ASSERT_NO_FATAL_FAILURE(expect_nx_fault(/*expect_present=*/true));

  cleanup_thread.cancel();
  test_thread.join();

  ASSERT_OK(thread_result);
  EXPECT_EQ(std::to_integer<uint8_t>(*kRestrictedNxBlobNop), read_opcode);
}
#endif  // defined(__x86_64__) || defined(__aarch64__)
