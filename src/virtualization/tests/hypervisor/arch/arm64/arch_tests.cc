// Copyright 2017 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.sysinfo/cpp/wire.h>
#include <lib/arch/intrin.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/zx/vcpu.h>
#include <zircon/features.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/hypervisor.h>
#include <zircon/syscalls/port.h>

#include <cstddef>
#include <cstdint>
#include <string>

#include <gtest/gtest.h>

#include "src/virtualization/tests/hypervisor/hypervisor_tests.h"

DECLARE_TEST_FUNCTION(vcpu_read_write_state)
DECLARE_TEST_FUNCTION(vcpu_interrupt)
DECLARE_TEST_FUNCTION(vcpu_wfi)
DECLARE_TEST_FUNCTION(vcpu_wfi_pending_interrupt_gicv2)
DECLARE_TEST_FUNCTION(vcpu_wfi_pending_interrupt_gicv3)
DECLARE_TEST_FUNCTION(vcpu_wfi_aarch32)
DECLARE_TEST_FUNCTION(vcpu_fp)
DECLARE_TEST_FUNCTION(vcpu_fp_aarch32)
DECLARE_TEST_FUNCTION(vcpu_sve)
DECLARE_TEST_FUNCTION(vcpu_sve_zcr)
DECLARE_TEST_FUNCTION(vcpu_psci_system_off)
DECLARE_TEST_FUNCTION(vcpu_psci_system_reset)
DECLARE_TEST_FUNCTION(vcpu_psci_cpu_on)
DECLARE_TEST_FUNCTION(vcpu_system_registers)
DECLARE_TEST_FUNCTION(vcpu_trapped_system_registers)
DECLARE_TEST_FUNCTION(vcpu_timer_registers)
DECLARE_TEST_FUNCTION(vcpu_el0_syscall)
DECLARE_TEST_FUNCTION(vcpu_dc_set_way_ops)
DECLARE_TEST_FUNCTION(vcpu_enable_mmu)
DECLARE_TEST_FUNCTION(vcpu_enable_disable_mmu)

namespace {

zx::result<fuchsia_sysinfo::InterruptControllerType> GetInterruptControllerType() {
  auto client_end = component::Connect<fuchsia_sysinfo::SysInfo>();
  if (client_end.is_error()) {
    return client_end.take_error();
  }
  auto result = fidl::WireCall(*client_end)->GetInterruptControllerInfo();
  if (!result.ok()) {
    return zx::error(result.status());
  }
  if (result->status != ZX_OK) {
    return zx::error(result->status);
  }
  return zx::ok(result->info->type);
}

bool SupportsAarch32() {
  uint32_t features = 0;
  zx_status_t status = zx_system_get_features(ZX_FEATURE_KIND_CPU, &features);
  return status == ZX_OK && (features & ZX_ARM64_FEATURE_ISA_ARM32) != 0;
}

bool SupportsSve() {
  uint32_t features = 0;
  zx_status_t status = zx_system_get_features(ZX_FEATURE_KIND_CPU, &features);
  return status == ZX_OK && (features & ZX_ARM64_FEATURE_ISA_SVE) != 0;
}

TEST(Guest, VcpuReadWriteState) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_read_write_state_start, vcpu_read_write_state_end));

  zx_vcpu_state_t vcpu_state = {
      // clang-format off
      .x = {
           0u,  1u,  2u,  3u,  4u,  5u,  6u,  7u,  8u,  9u,
          10u, 11u, 12u, 13u, 14u, 15u, 16u, 17u, 18u, 19u,
          20u, 21u, 22u, 23u, 24u, 25u, 26u, 27u, 28u, 29u,
          30u,
      },
      // clang-format on
      .sp = 64u,
      .cpsr = 0,
      .padding1 = {},
  };

  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));

  ASSERT_EQ(test.vcpu.read_state(ZX_VCPU_STATE, &vcpu_state, sizeof(vcpu_state)), ZX_OK);

  EXPECT_EQ(vcpu_state.x[0], static_cast<uint64_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(vcpu_state.x[1], 2u);
  EXPECT_EQ(vcpu_state.x[2], 4u);
  EXPECT_EQ(vcpu_state.x[3], 6u);
  EXPECT_EQ(vcpu_state.x[4], 8u);
  EXPECT_EQ(vcpu_state.x[5], 10u);
  EXPECT_EQ(vcpu_state.x[6], 12u);
  EXPECT_EQ(vcpu_state.x[7], 14u);
  EXPECT_EQ(vcpu_state.x[8], 16u);
  EXPECT_EQ(vcpu_state.x[9], 18u);
  EXPECT_EQ(vcpu_state.x[10], 20u);
  EXPECT_EQ(vcpu_state.x[11], 22u);
  EXPECT_EQ(vcpu_state.x[12], 24u);
  EXPECT_EQ(vcpu_state.x[13], 26u);
  EXPECT_EQ(vcpu_state.x[14], 28u);
  EXPECT_EQ(vcpu_state.x[15], 30u);
  EXPECT_EQ(vcpu_state.x[16], 32u);
  EXPECT_EQ(vcpu_state.x[17], 34u);
  EXPECT_EQ(vcpu_state.x[18], 36u);
  EXPECT_EQ(vcpu_state.x[19], 38u);
  EXPECT_EQ(vcpu_state.x[20], 40u);
  EXPECT_EQ(vcpu_state.x[21], 42u);
  EXPECT_EQ(vcpu_state.x[22], 44u);
  EXPECT_EQ(vcpu_state.x[23], 46u);
  EXPECT_EQ(vcpu_state.x[24], 48u);
  EXPECT_EQ(vcpu_state.x[25], 50u);
  EXPECT_EQ(vcpu_state.x[26], 52u);
  EXPECT_EQ(vcpu_state.x[27], 54u);
  EXPECT_EQ(vcpu_state.x[28], 56u);
  EXPECT_EQ(vcpu_state.x[29], 58u);
  EXPECT_EQ(vcpu_state.x[30], 60u);
  EXPECT_EQ(vcpu_state.sp, 128u);
  EXPECT_EQ(vcpu_state.cpsr, 0b0110u << 28);
}

TEST(Guest, VcpuInterrupt) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_interrupt_start, vcpu_interrupt_end));
  test.interrupts_enabled = true;

  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector), ZX_OK);
  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuWfi) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_wfi_start, vcpu_wfi_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuWfiPendingInterrupt) {
  auto type = GetInterruptControllerType();
  ASSERT_EQ(ZX_OK, type.status_value());

  TestCase test;
  switch (*type) {
    case fuchsia_sysinfo::InterruptControllerType::kGicV2:
      ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_wfi_pending_interrupt_gicv2_start,
                                         vcpu_wfi_pending_interrupt_gicv2_end));
      break;
    case fuchsia_sysinfo::InterruptControllerType::kGicV3:
      ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_wfi_pending_interrupt_gicv3_start,
                                         vcpu_wfi_pending_interrupt_gicv3_end));
      break;
    default:
      ASSERT_TRUE(false) << "Unsupported GIC version";
  }

  // Inject two interrupts so that there will be one pending when the guest exits on wfi.
  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector), ZX_OK);
  ASSERT_EQ(test.vcpu.interrupt(kInterruptVector + 1), ZX_OK);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuWfiAarch32) {
  if (!SupportsAarch32()) {
    GTEST_SKIP();
  }

  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_wfi_aarch32_start, vcpu_wfi_aarch32_end));

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.read, false);
  EXPECT_EQ(packet.guest_mem.data, 0u);
}

struct ScopedFpcrFpsr {
  uint64_t fpcr = __arm_rsr64("fpcr");
  uint64_t fpsr = __arm_rsr64("fpsr");
  ~ScopedFpcrFpsr() {
    __arm_wsr64("fpcr", fpcr);
    __arm_wsr64("fpsr", fpsr);
    __isb(ARM_MB_SY);
  }
};

TEST(Guest, VcpuFp) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_fp_start, vcpu_fp_end));

  struct alignas(16) HostFpSnapshot {
    uint64_t q0[2];
    uint64_t q31[2];
    uint64_t d8_d15[8];
    uint64_t fpcr;
    uint64_t fpsr;
  };
  static_assert(offsetof(HostFpSnapshot, q0) == 0);
  static_assert(offsetof(HostFpSnapshot, q31) == 16);
  static_assert(offsetof(HostFpSnapshot, d8_d15) == 32);
  static_assert(offsetof(HostFpSnapshot, fpcr) == 96);
  static_assert(offsetof(HostFpSnapshot, fpsr) == 104);

  // Use distinct, universally writable non-zero FPCR and FPSR values (different
  // from each other and from the guest's values) to catch any FPCR/FPSR swap or
  // missing save/restore.
  constexpr uint64_t kHostFpcr = 1u << 22u;  // RMode = 0b01 (RP, round toward +Inf).
  constexpr uint64_t kHostFpsr = 1u << 4u;   // IXC (sticky inexact flag).
  static_assert(kHostFpcr != kHostFpsr);

  const HostFpSnapshot expected = {
      .q0 = {0x0123456789abcdefULL, 0xfedcba9876543210ULL},
      .q31 = {0x13579bdf2468ace0ULL, 0x0eca8642fdb97531ULL},
      .d8_d15 = {
          0x1111222233334408ULL,
          0x1111222233334409ULL,
          0x111122223333440aULL,
          0x111122223333440bULL,
          0x111122223333440cULL,
          0x111122223333440dULL,
          0x111122223333440eULL,
          0x111122223333440fULL,
      },
      .fpcr = kHostFpcr,
      .fpsr = kHostFpsr,
  };
  HostFpSnapshot actual = {};
  zx_port_packet_t packet = {};

  zx_status_t enter_status = ZX_ERR_INTERNAL;
  {
    ScopedFpcrFpsr restore_fp_ctrl;
    register uint64_t x0 __asm__("x0") = test.vcpu.get();
    register uint64_t x1 __asm__("x1") = reinterpret_cast<uint64_t>(&packet);
    // Note: zx_vcpu_enter is @blocking (a compiled user.basic C++ retry loop in
    // libzircon.so). Checking AAPCS64 caller-saved q0 and q31 across the call
    // relies on that wrapper and its PLT veneer emitting integer-only
    // instructions.
    __asm__ volatile(
        "ldr q0, [%[exp], #0]\n"
        "ldr q31, [%[exp], #16]\n"
        "ldp d8, d9, [%[exp], #32]\n"
        "ldp d10, d11, [%[exp], #48]\n"
        "ldp d12, d13, [%[exp], #64]\n"
        "ldp d14, d15, [%[exp], #80]\n"
        "ldr x2, [%[exp], #96]\n"
        "msr fpcr, x2\n"
        "ldr x2, [%[exp], #104]\n"
        "msr fpsr, x2\n"
        "isb\n"
        "bl zx_vcpu_enter\n"
        "mrs x2, fpcr\n"
        "str x2, [%[act], #96]\n"
        "mrs x2, fpsr\n"
        "str x2, [%[act], #104]\n"
        "str q0, [%[act], #0]\n"
        "str q31, [%[act], #16]\n"
        "stp d8, d9, [%[act], #32]\n"
        "stp d10, d11, [%[act], #48]\n"
        "stp d12, d13, [%[act], #64]\n"
        "stp d14, d15, [%[act], #80]\n"
        : [x0] "+r"(x0), [x1] "+r"(x1)
        : [exp] "r"(&expected), [act] "r"(&actual)
        : "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13", "x14", "x15",
          "x16", "x17", "lr", "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8", "v9", "v10",
          "v11", "v12", "v13", "v14", "v15", "v16", "v17", "v18", "v19", "v20", "v21", "v22", "v23",
          "v24", "v25", "v26", "v27", "v28", "v29", "v30", "v31", "cc", "memory");
    enter_status = static_cast<zx_status_t>(x0);
  }

  ASSERT_EQ(enter_status, ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.read, false);
  EXPECT_EQ(packet.guest_mem.data, 0u);
  EXPECT_EQ(actual.fpcr, expected.fpcr);
  EXPECT_EQ(actual.fpsr, expected.fpsr);
  EXPECT_EQ(actual.q0[0], expected.q0[0]);
  EXPECT_EQ(actual.q0[1], expected.q0[1]);
  EXPECT_EQ(actual.q31[0], expected.q31[0]);
  EXPECT_EQ(actual.q31[1], expected.q31[1]);
  for (size_t i = 0; i < 8; ++i) {
    EXPECT_EQ(actual.d8_d15[i], expected.d8_d15[i]) << "d" << (8 + i);
  }
}

TEST(Guest, VcpuFpAarch32) {
  if (!SupportsAarch32()) {
    GTEST_SKIP();
  }

  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_fp_aarch32_start, vcpu_fp_aarch32_end));

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.read, false);
  EXPECT_EQ(packet.guest_mem.data, 0u);
}

TEST(Guest, VcpuPsciSystemOff) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_psci_system_off_start, vcpu_psci_system_off_end));

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_ERR_UNAVAILABLE);
}

TEST(Guest, VcpuPsciSystemRestart) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_psci_system_reset_start, vcpu_psci_system_reset_end));

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_ERR_CANCELED);
}

TEST(Guest, VcpuPsciCpuOn) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_psci_cpu_on_start, vcpu_psci_cpu_on_end));

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  ASSERT_EQ(packet.type, ZX_PKT_TYPE_GUEST_VCPU);
  ASSERT_EQ(packet.guest_vcpu.type, ZX_PKT_GUEST_VCPU_STARTUP);
  EXPECT_EQ(packet.guest_vcpu.startup.target, 1u);
  EXPECT_EQ(packet.guest_vcpu.startup.entry, 0x1000u);
  EXPECT_EQ(packet.guest_vcpu.startup.context, 0xfeedfacedeadbeeful);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuSystemRegisters) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_system_registers_start, vcpu_system_registers_end));

  ASSERT_EQ(test.guest.set_trap(ZX_GUEST_TRAP_MEM, TRAP_ADDR, zx_system_get_page_size(), zx::port(),
                                kTrapKey),
            ZX_OK);

  const uint64_t host_tpidr_el0 = __arm_rsr64("tpidr_el0");
  const uint64_t host_tpidrro_el0 = __arm_rsr64("tpidrro_el0");

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  ASSERT_EQ(packet.key, kTrapKey);
  ASSERT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  ASSERT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(TRAP_ADDR));
  EXPECT_EQ(__arm_rsr64("tpidr_el0"), host_tpidr_el0);
  EXPECT_EQ(__arm_rsr64("tpidrro_el0"), host_tpidrro_el0);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
  EXPECT_EQ(__arm_rsr64("tpidr_el0"), host_tpidr_el0);
  EXPECT_EQ(__arm_rsr64("tpidrro_el0"), host_tpidrro_el0);
}

TEST(Guest, VcpuTrappedSystemRegisters) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_trapped_system_registers_start, vcpu_trapped_system_registers_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuSve) {
  if (!SupportsSve()) {
    GTEST_SKIP();
  }

  {
    TestCase test;
    ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_sve_start, vcpu_sve_end));

    zx_port_packet_t packet = {};
    ASSERT_EQ(test.vcpu.enter(&packet), ZX_ERR_NOT_SUPPORTED);
  }

  {
    TestCase test;
    ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_sve_zcr_start, vcpu_sve_zcr_end));

    zx_port_packet_t packet = {};
    ASSERT_EQ(test.vcpu.enter(&packet), ZX_ERR_NOT_SUPPORTED);
  }

  // Verify that host CPACR_EL1.ZEN was restored on guest exit and host SVE
  // instructions continue to execute without trapping.
  uint64_t vl = 0;
  __asm__ volatile(
      R"""(
      .arch_extension sve
      rdvl %[vl], #1
      .arch_extension nosve
      )"""
      : [vl] "=r"(vl));
  ASSERT_EQ(vl, 16u);

  // Verify that a guest FP-using entry leaves live hardware host p0, p1, and
  // ffr undisturbed both immediately after zx_vcpu_enter and after a subsequent
  // zx_thread_legacy_yield(0). Userspace cannot detect an in-memory overwrite
  // of current_thread->arch.fpstate.{p_regs, ffr} past fpstate.fpsr here: yield
  // may not context-switch when no sibling thread is runnable, and even when a
  // switch occurs, arch_context_switch calls arm64_fpu_save_state before
  // arm64_fpu_restore_state, overwriting fpstate from live hardware registers.
  // Checking fpstate.{p_regs, ffr} in-memory bytes directly would require a
  // kernel unit test.
  TestCase fp_test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&fp_test, vcpu_fp_start, vcpu_fp_end));

  struct SveInput {
    uint16_t p0;
    uint16_t p1;
    uint16_t ffr;
  };
  struct SveOutput {
    uint16_t enter_p0;
    uint16_t enter_p1;
    uint16_t enter_ffr;
    uint16_t yield_p0;
    uint16_t yield_p1;
    uint16_t yield_ffr;
    int32_t enter_status;
    int32_t yield_status;
  };
  static_assert(offsetof(SveInput, p0) == 0);
  static_assert(offsetof(SveInput, p1) == 2);
  static_assert(offsetof(SveInput, ffr) == 4);
  static_assert(offsetof(SveOutput, enter_p0) == 0);
  static_assert(offsetof(SveOutput, enter_p1) == 2);
  static_assert(offsetof(SveOutput, enter_ffr) == 4);
  static_assert(offsetof(SveOutput, yield_p0) == 6);
  static_assert(offsetof(SveOutput, yield_p1) == 8);
  static_assert(offsetof(SveOutput, yield_ffr) == 10);
  static_assert(offsetof(SveOutput, enter_status) == 12);
  static_assert(offsetof(SveOutput, yield_status) == 16);

  const SveInput expected = {
      .p0 = 0x5aa5u,
      .p1 = 0xc33cu,
      .ffr = 0x00ffu,
  };
  SveOutput actual = {};
  zx_port_packet_t packet = {};

  {
    ScopedFpcrFpsr restore_fp_ctrl;
    register uint64_t x0 __asm__("x0") = fp_test.vcpu.get();
    register uint64_t x1 __asm__("x1") = reinterpret_cast<uint64_t>(&packet);
    // Note: zx_vcpu_enter is @blocking (a compiled user.basic C++ retry loop in
    // libzircon.so). Checking AAPCS64 caller-saved p0, p1, and ffr across
    // zx_vcpu_enter (and zx_thread_legacy_yield) relies on libzircon.so's
    // wrappers and PLT veneers emitting integer-only instructions.
    __asm__ volatile(
        ".arch_extension sve\n"
        "ldr p0, [%[in], #2, mul vl]\n"
        "wrffr p0.b\n"
        "ldr p0, [%[in], #0, mul vl]\n"
        "ldr p1, [%[in], #1, mul vl]\n"
        "bl zx_vcpu_enter\n"
        "str w0, [%[out], #12]\n"
        "str p0, [%[out], #0, mul vl]\n"
        "str p1, [%[out], #1, mul vl]\n"
        "rdffr p0.b\n"
        "str p0, [%[out], #2, mul vl]\n"
        // rdffr overwrote p0; reload p0 and verify live hardware p0, p1, and
        // ffr remain undisturbed across zx_thread_legacy_yield(0).
        "ldr p0, [%[in], #0, mul vl]\n"
        "mov x0, #0\n"
        "bl zx_thread_legacy_yield\n"
        "str w0, [%[out], #16]\n"
        "str p0, [%[out], #3, mul vl]\n"
        "str p1, [%[out], #4, mul vl]\n"
        "rdffr p0.b\n"
        "str p0, [%[out], #5, mul vl]\n"
        ".arch_extension nosve\n"
        : [x0] "+r"(x0), [x1] "+r"(x1)
        : [in] "r"(&expected), [out] "r"(&actual)
        : "x2", "x3", "x4", "x5", "x6", "x7", "x8", "x9", "x10", "x11", "x12", "x13", "x14", "x15",
          "x16", "x17", "lr", "v0", "v1", "v2", "v3", "v4", "v5", "v6", "v7", "v8", "v9", "v10",
          "v11", "v12", "v13", "v14", "v15", "v16", "v17", "v18", "v19", "v20", "v21", "v22", "v23",
          "v24", "v25", "v26", "v27", "v28", "v29", "v30", "v31", "p0", "p1", "cc", "memory");
  }

  ASSERT_EQ(actual.enter_status, ZX_OK);
  ASSERT_EQ(actual.yield_status, ZX_OK);
  EXPECT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  EXPECT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(EXIT_TEST_ADDR));
  EXPECT_EQ(packet.guest_mem.read, false);
  EXPECT_EQ(packet.guest_mem.data, 0u);
  EXPECT_EQ(actual.enter_p0, expected.p0);
  EXPECT_EQ(actual.enter_p1, expected.p1);
  EXPECT_EQ(actual.enter_ffr, expected.ffr);
  EXPECT_EQ(actual.yield_p0, expected.p0);
  EXPECT_EQ(actual.yield_p1, expected.p1);
  EXPECT_EQ(actual.yield_ffr, expected.ffr);
}

TEST(Guest, VcpuTimerRegisters) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_timer_registers_start, vcpu_timer_registers_end));

  ASSERT_EQ(test.guest.set_trap(ZX_GUEST_TRAP_MEM, TRAP_ADDR, zx_system_get_page_size(), zx::port(),
                                kTrapKey),
            ZX_OK);

  zx_port_packet_t packet = {};
  ASSERT_EQ(test.vcpu.enter(&packet), ZX_OK);
  ASSERT_EQ(packet.key, kTrapKey);
  ASSERT_EQ(packet.type, ZX_PKT_TYPE_GUEST_MEM);
  ASSERT_EQ(packet.guest_mem.addr, static_cast<zx_gpaddr_t>(TRAP_ADDR));
  EXPECT_GT(__arm_rsr64("cntpct_el0"), 0u);
  EXPECT_GT(__arm_rsr64("cntvct_el0"), 0u);

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
  EXPECT_GT(__arm_rsr64("cntpct_el0"), 0u);
  EXPECT_GT(__arm_rsr64("cntvct_el0"), 0u);
}

TEST(Guest, VcpuEl0SyscallExceptionRouting) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_el0_syscall_start, vcpu_el0_syscall_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, VcpuWriteStateIoAarch32) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, nullptr, nullptr));

  // ZX_VCPU_IO is not supported on arm64.
  zx_vcpu_io_t io{};
  io.access_size = 1;
  ASSERT_EQ(test.vcpu.write_state(ZX_VCPU_IO, &io, sizeof(io)), ZX_ERR_INVALID_ARGS);
}

TEST(Guest, DataCacheSetWayOperations) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_dc_set_way_ops_start, vcpu_dc_set_way_ops_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, EnableMmu) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(SetupGuest(&test, vcpu_enable_mmu_start, vcpu_enable_mmu_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

TEST(Guest, DisableMmu) {
  TestCase test;
  ASSERT_NO_FATAL_FAILURE(
      SetupGuest(&test, vcpu_enable_disable_mmu_start, vcpu_enable_disable_mmu_end));

  ASSERT_NO_FATAL_FAILURE(EnterAndCleanExit(&test));
}

}  // namespace
