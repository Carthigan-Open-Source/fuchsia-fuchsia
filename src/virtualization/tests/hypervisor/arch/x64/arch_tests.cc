// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <cpuid.h>
#include <lib/fit/defer.h>
#include <lib/zx/port.h>
#include <lib/zx/time.h>
#include <lib/zx/vcpu.h>
#include <threads.h>
#include <zircon/syscalls/hypervisor.h>
#include <zircon/syscalls/port.h>
#include <zircon/types.h>

#include <array>
#include <cstddef>
#include <future>
#include <string>
#include <thread>

#include <gtest/gtest.h>

#include "src/virtualization/bin/vmm/bits.h"
#include "src/virtualization/tests/hypervisor/arch/x64/constants.h"
#include "src/virtualization/tests/hypervisor/hypervisor_tests.h"
#include "zircon/kernel/arch/x86/include/arch/x86/interrupts.h"

namespace {

constexpr uint32_t kNmiVector = 2u;
constexpr uint32_t kGpFaultVector = 13u;
constexpr uint32_t kExceptionVector = 16u;

struct HostExtRegs {
  alignas(16) uint64_t xmm0[2];
  uint32_t mxcsr;
  uint16_t fcw;
};
static_assert(offsetof(HostExtRegs, xmm0) == 0);
static_assert(offsetof(HostExtRegs, mxcsr) == 16);
static_assert(offsetof(HostExtRegs, fcw) == 20);

// Load and capture host xmm0, MXCSR, and x87 FCW in a standalone SysV x86-64 ABI assembly function
// around `zx_vcpu_enter` so compiler code generation cannot clobber caller-saved xmm0, reorder
// control-word accesses across the syscall, or run C++ epilogue/sanitizer code under a non-default
// rounding mode. `zx_vcpu_enter` is annotated `@blocking` (`zircon/vdso/vcpu.fidl`), so it is a
// compiled `BLOCKING_SYSCALL` retry wrapper (`zircon/kernel/lib/userabi/vdso/syscall-wrappers.cc`)
// with a normal stack frame rather than a bare `mov; syscall; ret` stub; pushing `%rbx` and
// subtracting 16 bytes aligns `%rsp` to 16 bytes before `call zx_vcpu_enter@PLT`, and saving and
// restoring the caller's callee-saved `MXCSR` and x87 `FCW` on the stack preserves the SysV ABI.
extern "C" [[gnu::visibility("hidden")]] zx_status_t EnterVcpuWithHostExtRegs(
    zx_handle_t vcpu, zx_port_packet_t* packet, const HostExtRegs* in, HostExtRegs* out);
__asm__(
    ".pushsection .text.EnterVcpuWithHostExtRegs, \"ax\", @progbits\n"
    ".balign 16\n"
    ".globl EnterVcpuWithHostExtRegs\n"
    ".hidden EnterVcpuWithHostExtRegs\n"
    ".type EnterVcpuWithHostExtRegs, @function\n"
    "EnterVcpuWithHostExtRegs:\n"
    ".cfi_startproc\n"
    "pushq %rbx\n"
    ".cfi_adjust_cfa_offset 8\n"
    ".cfi_rel_offset %rbx, 0\n"
    "subq $16, %rsp\n"
    ".cfi_adjust_cfa_offset 16\n"
    "stmxcsr 0(%rsp)\n"
    "fnstcw 4(%rsp)\n"
    "movq %rcx, %rbx\n"
    "movdqu 0(%rdx), %xmm0\n"
    "ldmxcsr 16(%rdx)\n"
    "fldcw 20(%rdx)\n"
    "call zx_vcpu_enter@PLT\n"
    "movdqu %xmm0, 0(%rbx)\n"
    "stmxcsr 16(%rbx)\n"
    "fnstcw 20(%rbx)\n"
    "ldmxcsr 0(%rsp)\n"
    "fldcw 4(%rsp)\n"
    "addq $16, %rsp\n"
    ".cfi_adjust_cfa_offset -16\n"
    "popq %rbx\n"
    ".cfi_adjust_cfa_offset -8\n"
    ".cfi_restore %rbx\n"
    "ret\n"
    ".cfi_endproc\n"
    ".size EnterVcpuWithHostExtRegs, . - EnterVcpuWithHostExtRegs\n"
    ".popsection\n");

bool IsAmdCpu() {
  unsigned int eax = 0;
  unsigned int ebx = 0;
  unsigned int ecx = 0;
  unsigned int edx = 0;
  if (__get_cpuid(0, &eax, &ebx, &ecx, &edx) == 0) {
    return false;
  }
  // "AuthenticAMD"
  return ebx == CPUID_VENDOR_AMD_EBX && edx == CPUID_VENDOR_AMD_EDX && ecx == CPUID_VENDOR_AMD_ECX;
}

DECLARE_TEST_FUNCTION(cpuid_features)
DECLARE_TEST_FUNCTION(amd_cpuid_features)
DECLARE_TEST_FUNCTION(vcpu_efer_svme)
DECLARE_TEST_FUNCTION(vcpu_read_write_state)
DECLARE_TEST_FUNCTION(vcpu_interrupt)
DECLARE_TEST_FUNCTION(vcpu_ipi)
DECLARE_TEST_FUNCTION(vcpu_hlt)
DECLARE_TEST_FUNCTION(vcpu_pause)
DECLARE_TEST_FUNCTION(vcpu_write_cr0)
DECLARE_TEST_FUNCTION(vcpu_write_invalid_cr0)
DECLARE_TEST_FUNCTION(vcpu_compat_mode)
DECLARE_TEST_FUNCTION(vcpu_syscall)
DECLARE_TEST_FUNCTION(vcpu_sysenter)
DECLARE_TEST_FUNCTION(vcpu_sysenter_compat)
DECLARE_TEST_FUNCTION(vcpu_vmcall_invalid_number)
DECLARE_TEST_FUNCTION(vcpu_vmcall_invalid_cpl)
DECLARE_TEST_FUNCTION(vcpu_extended_registers)
DECLARE_TEST_FUNCTION(vcpu_extended_registers_hlt)
DECLARE_TEST_FUNCTION(vcpu_xsetbv_persistence)
DECLARE_TEST_FUNCTION(guest_set_trap_with_io)

void SetupAndInterrupt(TestCase* test, const char* start, const char* end) {
  ASSERT_NO_FATAL_FAILURE(SetupGuest(test, start, end));
  test->interrupts_enabled = true;

  thrd_t thread;
  int ret = thrd_create(
      &thread,
      [](void* ctx) -> int {
        TestCase* test = static_cast<TestCase*>(ctx);
        return test->vcpu.interrupt(kInterruptVector) == ZX_OK ? thrd_success : thrd_error;
      },
      test);
  ASSERT_EQ(ret, thrd_success);
}

TEST(Guest, VcpuReadWriteState) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_read_write_state_start, vcpu_read_write_state_end));

  zx_vcpu_state_t vcpu_state = {
      .rax = 1u,
      .rcx = 2u,
      .rdx = 3u,
      .rbx = 4u,
      .rsp = 5u,
      .rbp = 6u,
      .rsi = 7u,
      .rdi = 8u,
      .r8 = 9u,
      .r9 = 10u,
      .r10 = 11u,
      .r11 = 12u,
      .r12 = 13u,
      .r13 = 14u,
      .r14 = 15u,
      .r15 = 16u,
      .rflags = 0,
  };

  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  EXPECT_EQ(vcpu_state.rax, 2u);
  EXPECT_EQ(vcpu_state.rcx, 4u);
  EXPECT_EQ(vcpu_state.rdx, 6u);
  EXPECT_EQ(vcpu_state.rbx, 8u);
  EXPECT_EQ(vcpu_state.rsp, 10u);
  EXPECT_EQ(vcpu_state.rbp, 12u);
  EXPECT_EQ(vcpu_state.rsi, 14u);
  EXPECT_EQ(vcpu_state.rdi, 16u);
  EXPECT_EQ(vcpu_state.r8, 18u);
  EXPECT_EQ(vcpu_state.r9, 20u);
  EXPECT_EQ(vcpu_state.r10, 22u);
  EXPECT_EQ(vcpu_state.r11, 24u);
  EXPECT_EQ(vcpu_state.r12, 26u);
  EXPECT_EQ(vcpu_state.r13, 28u);
  EXPECT_EQ(vcpu_state.r14, 30u);
  EXPECT_EQ(vcpu_state.r15, 32u);
  EXPECT_EQ(vcpu_state.rflags, (1u << 0) | (1u << 18));
}

TEST(Guest, VcpuInterrupt) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  // Enter once and wait for the guest to set up an IDT.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kInterruptVector);
}

TEST(Guest, VcpuInterruptPriority) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  // Enter once and wait for the guest to set up an IDT.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Check that interrupts have higher priority than exceptions.
  ASSERT_EQ(test.vcpu.interrupt(kExceptionVector), ZX_OK);
  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kInterruptVector);

  // TODO(https://fxbug.dev/42076626): Check that the exception is cleared.
}

TEST(Guest, VcpuNmi) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  // Enter once and wait for the guest to set up an IDT.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Check that NMIs are handled.
  ASSERT_EQ(test.vcpu.interrupt(kNmiVector), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kNmiVector);
}

TEST(Guest, VcpuNmiPriority) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  // Enter once and wait for the guest to set up an IDT.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Check that NMIs have higher priority than interrupts.
  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector), ZX_OK);
  ASSERT_EQ(test.vcpu.interrupt(kNmiVector), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kNmiVector);

  // TODO(https://fxbug.dev/42076626): Check that the interrupt is queued.
}

TEST(Guest, VcpuException) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  // Enter once and wait for the guest to set up an IDT.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Check that exceptions are handled.
  ASSERT_EQ(test.vcpu.interrupt(kExceptionVector), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kExceptionVector);
}

TEST(Guest, VcpuIpi) {
  constexpr size_t kNumCpus = 4;
  std::promise<void> done;
  std::future<void> is_done = done.get_future();
  std::vector<std::thread> threads;

  // Create guest.
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_ipi_start, vcpu_ipi_end));

  // Create 3 more Vcpus, meaning the guest will have 4 in total.
  threads.reserve(kNumCpus - 1);
  for (size_t i = 0; i < kNumCpus; i++) {
    threads.emplace_back([&is_done, guest = test.guest.borrow()]() {
      // Create a CPU, and then wait until the test is over.
      zx::vcpu vcpu;
      ASSERT_EQ(zx::vcpu::create(*guest, /*options=*/0, /*entry=*/0, &vcpu), ZX_OK);
      is_done.wait();
    });
  }

  // The guest will attempt to send IPIs to sets of CPUs in the following order.
  //
  // Changes here will need to be synchronised with `vcpu_ipi`.
  struct ExpectedIpi {
    uint64_t mask;
    uint8_t vector;
  };
  std::array<ExpectedIpi, 10> expected_masks = {{
      {0b1111, INT_IPI_VECTOR},  // Shorthand all (including self)
      {0b0001, INT_IPI_VECTOR},  // Shorthand self
      {0b1110, INT_IPI_VECTOR},  // Shorthand all (excluding self)
      {0b0100, INT_IPI_VECTOR},  // CPU #2
      {0b1111, INT_IPI_VECTOR},  // Broadcast (all including self)
      {0b0000, INT_IPI_VECTOR},  // CPU #64 (invalid CPU)
      // NMI to self is undefined in the APIC. This is implemented by just
      // masking out self when generating destinations so destinations for
      // shortands including and excluding self are identical.
      {0b1110, X86_INT_NMI},  // NMI Shorthand all (including self)
      {0b0000, X86_INT_NMI},  // NMI Shorthand self
      {0b1110, X86_INT_NMI},  // NMI Shorthand all (excluding self)
      {0b0100, X86_INT_NMI},  // NMI to CPU #2
  }};

  // Each time an IPI is sent the hypervisor will return control to the VMM,
  // which is responsible for forwarding it to the correct Vcpu. We don't
  // bother forwarding it, but just allow the guest to keep sending new IPIs.
  for (const auto& expected_ipi : expected_masks) {
    // Run the guest.
    zx_port_packet_t packet = {};
    ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);

    // Exepct an exit indicating an IPI was sent to ourselves.
    EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_VCPU);
    EXPECT_EQ(packet.guest_vcpu.type, ZX_PKT_GUEST_VCPU_INTERRUPT);
    EXPECT_EQ(packet.guest_vcpu.interrupt.vector, expected_ipi.vector);
    EXPECT_EQ(packet.guest_vcpu.interrupt.mask & bit_mask<uint64_t>(kNumCpus), expected_ipi.mask);
  }

  // Enter once and wait for the guest to send an IPI.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Allow threads to exit.
  done.set_value();
  for (std::thread& t : threads) {
    t.join();
  }
}

TEST(Guest, VcpuHlt) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupAndInterrupt(&test, vcpu_hlt_start, vcpu_hlt_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuPause) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_pause_start, vcpu_pause_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuWriteCr0) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_write_cr0_start, vcpu_write_cr0_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  // Check that the initial value of cr0, which was read into rbx, has the
  // correct initial values for the bits in the guest/host mask.
  EXPECT_EQ(vcpu_state.rbx,
            static_cast<uint64_t>(X86_CR0_PE | X86_CR0_ET | X86_CR0_WP | X86_CR0_PG));

  // Check that the updated value of cr0, which was read into rax, correctly shadows the values in
  // the guest/host mask.
  EXPECT_EQ(vcpu_state.rax,
            static_cast<uint64_t>(X86_CR0_PE | X86_CR0_ET | X86_CR0_NE | X86_CR0_WP | X86_CR0_PG));
}

TEST(Guest, VcpuWriteInvalidCr0) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_write_invalid_cr0_start, vcpu_write_invalid_cr0_end));

  test.interrupts_enabled = true;

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kGpFaultVector);
}

TEST(Guest, VcpuCompatMode) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_compat_mode_start, vcpu_compat_mode_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rbx, 1u);
  EXPECT_EQ(vcpu_state.rcx, 2u);
}

TEST(Guest, VcpuSyscall) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_syscall_start, vcpu_syscall_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuSysenter) {
  if (IsAmdCpu()) {
    GTEST_SKIP() << "SYSENTER/SYSEXIT unconditionally #UD in Long Mode on AMD64.";
  }
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_sysenter_start, vcpu_sysenter_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuSysenterCompat) {
  if (IsAmdCpu()) {
    GTEST_SKIP() << "SYSENTER/SYSEXIT unconditionally #UD in Long Mode on AMD64.";
  }
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_sysenter_compat_start, vcpu_sysenter_compat_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuVmcallInvalidNumber) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_vmcall_invalid_number_start, vcpu_vmcall_invalid_number_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  const uint64_t kUnknownHypercall = -1000;
  EXPECT_EQ(vcpu_state.rax, kUnknownHypercall);
}

TEST(Guest, VcpuVmcallInvalidCpl) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_vmcall_invalid_cpl_start, vcpu_vmcall_invalid_cpl_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  const uint64_t kNotPermitted = -1;
  EXPECT_EQ(vcpu_state.rax, kNotPermitted);
}

TEST(Guest, VcpuExtendedRegisters) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_extended_registers_start, vcpu_extended_registers_end));

  // Guest sets xmm0.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  // Clear host xmm0 and enter the guest directly through `EnterVcpuWithHostExtRegs` so compiler
  // code generation and gtest helpers cannot clobber caller-saved xmm0 around `zx_vcpu_enter`.
  // Zero xmm0 with default MXCSR (0x1f80) and x87 FCW (0x037f) keeps default host state covered
  // alongside the non-zero host state tests below.
  constexpr uint32_t kDefaultMxcsr = 0x1f80u;
  constexpr uint16_t kDefaultFcw = 0x037fu;
  const HostExtRegs host_in = {
      .xmm0 = {0u, 0u},
      .mxcsr = kDefaultMxcsr,
      .fcw = kDefaultFcw,
  };
  HostExtRegs host_out = {};
  zx_port_packet_t packet = {};

  // Guest reads xmm0 into rax:rbx.
  ASSERT_EQ(EnterVcpuWithHostExtRegs(test.vcpu.get(), &packet, &host_in, &host_out), ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.default_operand_size, 4u);

  // Check that host xmm0, MXCSR, and x87 FCW remain unchanged across the VM exit.
  EXPECT_EQ(host_out.xmm0[0], host_in.xmm0[0]);
  EXPECT_EQ(host_out.xmm0[1], host_in.xmm0[1]);
  EXPECT_EQ(host_out.mxcsr, host_in.mxcsr);
  EXPECT_EQ(host_out.fcw, host_in.fcw);

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, 0x89abcdef01234567u);
  EXPECT_EQ(vcpu_state.rbx, 0x76543210fedcba98u);

  // Guest disables SSE
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
  // Guest successfully runs again
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuExtendedRegistersAcrossHlt) {
  constexpr uint32_t kHostMxcsr = 0x3f80u;   // Round-down (RC=01), all exceptions masked.
  constexpr uint16_t kHostFcw = 0x077fu;     // Round-down (RC=01), 64-bit precision, all masked.
  constexpr uint32_t kGuestMxcsr = 0x5f80u;  // Round-up (RC=10), all exceptions masked.
  constexpr uint16_t kGuestFcw = 0x027fu;    // Round-nearest (RC=00), 53-bit precision, all masked.
  constexpr uint64_t kGuestXcr0X87Sse = 0x3u;

  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_extended_registers_hlt_start, vcpu_extended_registers_hlt_end));
  test.interrupts_enabled = true;

  zx::port bell_port;
  ASSERT_EQ(zx::port::create(0, &bell_port), ZX_OK);
  ASSERT_EQ(test.guest.set_trap(ZX_GUEST_TRAP_BELL, TRAP_ADDR, zx_system_get_page_size(), bell_port,
                                kTrapKey),
            ZX_OK);

  zx_status_t bell_status = ZX_ERR_INTERNAL;
  zx_port_packet_t bell_packet = {};
  zx_status_t interrupt_status = ZX_ERR_INTERNAL;
  std::thread helper(
      [&bell_port, &bell_status, &bell_packet, &interrupt_status, vcpu = test.vcpu.borrow()] {
        bell_status = bell_port.wait(zx::deadline_after(zx::sec(10)), &bell_packet);
        if (bell_status != ZX_OK || bell_packet.type != ZX_PKT_TYPE_GUEST_BELL) {
          vcpu->kick();
          return;
        }
        // Allow `handle_hlt` to block and switch the VCPU thread off-CPU via `arch_context_switch`
        // before waking it with the interrupt.
        zx::nanosleep(zx::deadline_after(zx::msec(20)));
        interrupt_status = vcpu->interrupt(kInterruptVector);
        if (interrupt_status != ZX_OK) {
          vcpu->kick();
        }
      });
  auto join_helper = fit::defer([&bell_port, &helper] {
    zx_port_packet_t cancel = {};
    cancel.type = ZX_PKT_TYPE_USER;
    bell_port.queue(&cancel);
    if (helper.joinable()) {
      helper.join();
    }
  });

  const HostExtRegs host_in = {
      .xmm0 = {0xa1b2c3d4e5f60718u, 0x293a4b5c6d7e8f90u},
      .mxcsr = kHostMxcsr,
      .fcw = kHostFcw,
  };
  HostExtRegs host_out = {};
  zx_port_packet_t packet = {};
  const zx_status_t enter_status =
      EnterVcpuWithHostExtRegs(test.vcpu.get(), &packet, &host_in, &host_out);

  join_helper.call();
  ASSERT_EQ(enter_status, ZX_OK);
  EXPECT_EQ(bell_status, ZX_OK);
  EXPECT_EQ(bell_packet.key, kTrapKey);
  EXPECT_EQ(bell_packet.type, ZX_PKT_TYPE_GUEST_BELL);
  EXPECT_EQ(bell_packet.guest_bell.addr, static_cast<zx_gpaddr_t>(TRAP_ADDR));
  EXPECT_EQ(interrupt_status, ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.default_operand_size, 4u);
  EXPECT_EQ(packet.guest_mem.instruction_size, 12u);

  // Host xmm0, MXCSR, and x87 FCW must remain unchanged across the blocking HLT exit.
  EXPECT_EQ(host_out.xmm0[0], host_in.xmm0[0]);
  EXPECT_EQ(host_out.xmm0[1], host_in.xmm0[1]);
  EXPECT_EQ(host_out.mxcsr, host_in.mxcsr);
  EXPECT_EQ(host_out.fcw, host_in.fcw);

  // Confirm the first exit came from the vector 32 wakeup handler after HLT (not an unexpected
  // exception stub from `init_interrupt_handling`), and that guest MXCSR (captured into `rdi`
  // before restoring `0x1f80`) survived across HLT.
  zx_vcpu_state_t vcpu_state = {};
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  ASSERT_EQ(vcpu_state.rax, kInterruptVector);
  EXPECT_EQ(vcpu_state.rdi, kGuestMxcsr);

  // Re-enter to confirm guest xmm0, x87 FCW, and narrowed XCR0 (when OSXSAVE is supported) also
  // survived across HLT and VM exit/re-entry.
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, 0x5566778811223344u);
  EXPECT_EQ(vcpu_state.rbx, 0xddeeff0099aabbccu);
  EXPECT_EQ(vcpu_state.rcx, kGuestFcw);
  EXPECT_TRUE(vcpu_state.rdx == 0u || vcpu_state.rdx == 1u);
  if (vcpu_state.rdx == 1u) {
    EXPECT_EQ(vcpu_state.rsi, kGuestXcr0X87Sse);
  } else {
    EXPECT_EQ(vcpu_state.rsi, 0u);
  }
}

TEST(Guest, VcpuXsetbvPersistence) {
  constexpr uint32_t kHostMxcsr = 0x3f80u;  // Round-down (RC=01), all exceptions masked.
  constexpr uint16_t kHostFcw = 0x077fu;    // Round-down (RC=01), 64-bit precision, all masked.

  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_xsetbv_persistence_start, vcpu_xsetbv_persistence_end));

  auto enter_and_check_host_ext_regs = [&test](const HostExtRegs& host_in) {
    HostExtRegs host_out = {};
    zx_port_packet_t packet = {};
    const zx_status_t enter_status =
        EnterVcpuWithHostExtRegs(test.vcpu.get(), &packet, &host_in, &host_out);
    ASSERT_EQ(enter_status, ZX_OK);
    EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
    EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
    EXPECT_EQ(packet.guest_mem.default_operand_size, 4u);
    EXPECT_EQ(host_out.xmm0[0], host_in.xmm0[0]);
    EXPECT_EQ(host_out.xmm0[1], host_in.xmm0[1]);
    EXPECT_EQ(host_out.mxcsr, host_in.mxcsr);
    EXPECT_EQ(host_out.fcw, host_in.fcw);
  };

  const HostExtRegs host_in = {
      .xmm0 = {0x1020304050607080u, 0x90a0b0c0d0e0f001u},
      .mxcsr = kHostMxcsr,
      .fcw = kHostFcw,
  };
  {
    SCOPED_TRACE("first enter");
    ASSERT_NO_FATAL_FAILURE(enter_and_check_host_ext_regs(host_in));
  }

  zx_vcpu_state_t vcpu_state = {};
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  if (vcpu_state.rax == 0u) {
    GTEST_SKIP() << "Guest does not advertise CPUID.01H:ECX.XSAVE/OSXSAVE.";
  }
  ASSERT_EQ(vcpu_state.rax, 1u);

  // Re-enter with distinct non-zero host xmm0/MXCSR/FCW to confirm guest XCR0 = 0x1 and xmm0
  // survived across VM exit/re-entry while host state remained intact.
  const HostExtRegs host_in_second = {
      .xmm0 = {0x0102030405060708u, 0x090a0b0c0d0e0f10u},
      .mxcsr = kHostMxcsr,
      .fcw = kHostFcw,
  };
  {
    SCOPED_TRACE("second enter");
    ASSERT_NO_FATAL_FAILURE(enter_and_check_host_ext_regs(host_in_second));
  }

  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, 1u);
  EXPECT_EQ(vcpu_state.rbx, 0x7766554433221100u);
  EXPECT_EQ(vcpu_state.rcx, 0xffeeddccbbaa9988u);
}

// Verify that write_state with ZX_VCPU_IO only accepts valid access sizes.
TEST(Guest, VcpuWriteStateIoInvalidSize) {
  TestCase test;
  // Passing nullptr for start and end since we don't need to actually run the guest for this test.
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, nullptr, nullptr));

  // valid access sizes
  zx_vcpu_io_t io{};
  io.access_size = 1;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_OK);
  io.access_size = 2;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_OK);
  io.access_size = 4;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_OK);

  // invalid access sizes
  io.access_size = 0;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_ERR_INVALID_ARGS);
  io.access_size = 3;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_ERR_INVALID_ARGS);
  io.access_size = 5;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_ERR_INVALID_ARGS);
  io.access_size = 255;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_ERR_INVALID_ARGS);
}

TEST(Guest, GuestSetTrapWithIo) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, guest_set_trap_with_io_start, guest_set_trap_with_io_end));

  // Trap on writes to TRAP_PORT.
  ASSERT_EQ(test.guest.set_trap(ZX_GUEST_TRAP_IO, TRAP_PORT, 1, zx::port(), kTrapKey), ZX_OK);

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  EXPECT_EQ(packet.key, kTrapKey);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_IO);
  EXPECT_EQ(packet.guest_io.port, TRAP_PORT);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, CpuidFeatures) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, cpuid_features_start, cpuid_features_end));
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, AmdCpuidFeatures) {
  if (!IsAmdCpu()) {
    GTEST_SKIP() << "AMD-specific CPUID masking test requires an AuthenticAMD host.";
  }
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, amd_cpuid_features_start, amd_cpuid_features_end));
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

// Intentionally cross-vendor:
// - On AMD SVM (IA32_EFER intercepted), verifies EFER.SVME (bit 12) stays hidden on RDMSR and
//   preserved internally across guest WRMSR while writing bit 12 injects #GP(0).
// - On Intel VMX (ignore_msr(IA32_EFER)), verifies native hardware/VMCS #GP(0) when writing
//   reserved bit 12.
TEST(Guest, VcpuEferSvme) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_efer_svme_start, vcpu_efer_svme_end));

  test.interrupts_enabled = true;

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  zx_vcpu_state_t vcpu_state;
  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);
  EXPECT_EQ(vcpu_state.rax, kGpFaultVector);
  EXPECT_EQ(vcpu_state.r10, 1u);
}

}  // namespace
