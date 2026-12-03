// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/amlogic-display/rdma.h"

#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/mmio/cpp/mmio-buffer.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/inspect/cpp/inspect.h>
#include <lib/stdcompat/span.h>
#include <lib/zx/bti.h>
#include <lib/zx/interrupt.h>
#include <lib/zx/resource.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/graphics/display/drivers/amlogic-display/rdma-regs.h"
#include "src/graphics/display/drivers/amlogic-display/vpp-regs.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/lib/testing/predicates/status.h"

namespace amlogic_display {

namespace {

class RdmaTest : public ::testing::Test {
 protected:
  static constexpr size_t kMmioSize = 0x10000;
  static constexpr zx_paddr_t kRdmaBasePhysAddr = 0x8000'0000;
  static constexpr zx_paddr_t kAfbcRdmaBasePhysAddr = 0x8001'0000;

  void SetUp() override {
    zx::vmo mmio_vmo;
    ASSERT_OK(zx::vmo::create(kMmioSize, /*options=*/0u, &mmio_vmo));

    zx::vmo engine_mmio_vmo;
    ASSERT_OK(mmio_vmo.duplicate(ZX_RIGHT_SAME_RIGHTS, &engine_mmio_vmo));

    zx::result<fdf::MmioBuffer> mmio_result = fdf::MmioBuffer::Create(
        /*offset=*/0, kMmioSize, std::move(mmio_vmo), ZX_CACHE_POLICY_CACHED);
    ASSERT_OK(mmio_result);
    mmio_.emplace(std::move(mmio_result).value());

    zx::result<fdf::MmioBuffer> engine_mmio_result = fdf::MmioBuffer::Create(
        /*offset=*/0, kMmioSize, std::move(engine_mmio_vmo), ZX_CACHE_POLICY_CACHED);
    ASSERT_OK(engine_mmio_result);

    static constexpr std::array<zx_paddr_t, 2> kPinnedPaddrs = {
        kRdmaBasePhysAddr,
        kAfbcRdmaBasePhysAddr,
    };
    zx::result<zx::bti> bti_result =
        fake_bti::CreateFakeBtiWithPaddrs(cpp20::span<const zx_paddr_t>(kPinnedPaddrs));
    ASSERT_OK(bti_result);
    bti_ = std::move(bti_result).value();

    zx::bti engine_bti;
    ASSERT_OK(bti_.duplicate(ZX_RIGHT_SAME_RIGHTS, &engine_bti));

    zx::interrupt rdma_irq;
    ASSERT_OK(
        zx::interrupt::create(zx::resource(), /*vector=*/0u, ZX_INTERRUPT_VIRTUAL, &rdma_irq));

    zx::result<fdf::SynchronizedDispatcher> dispatcher_result = fdf::SynchronizedDispatcher::Create(
        fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "rdma-irq-test-thread",
        /*shutdown_handler=*/[](fdf_dispatcher_t*) {},
        /*scheduler_role=*/{});
    ASSERT_OK(dispatcher_result);

    node_ = inspector_.GetRoot().CreateChild("video_input_unit");
    rdma_ = std::make_unique<RdmaEngine>(std::move(engine_mmio_result).value(),
                                         std::move(engine_bti), std::move(rdma_irq),
                                         std::move(dispatcher_result).value(), &node_);
    ASSERT_OK(rdma_->SetupRdma());

    zx::result<std::vector<fake_bti::FakeBtiPinnedVmoInfo>> pinned_vmos_result =
        fake_bti::GetPinnedVmo(bti_.borrow());
    ASSERT_OK(pinned_vmos_result);
    ASSERT_EQ(pinned_vmos_result->size(), 2u);
    pinned_rdma_vmo_ = std::move(pinned_vmos_result.value()[0].vmo);
  }

  void TearDown() override {
    runtime_.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
    rdma_.reset();
  }

  static uint32_t SlotStartPhysAddr(uint32_t slot) {
    return static_cast<uint32_t>(kRdmaBasePhysAddr + (slot * kTableSize));
  }

  static uint32_t SlotEndPhysAddr(uint32_t slot) {
    return static_cast<uint32_t>(kRdmaBasePhysAddr + (slot * kTableSize) + kTableSize - 4);
  }

  void PopulateAndSubmitSlot(uint32_t slot, display::DriverConfigStamp stamp) {
    rdma_->SetRdmaTableValue(slot, IDX_RDMA_CFG_STAMP_HIGH,
                             static_cast<uint32_t>(stamp.value() >> 32));
    rdma_->SetRdmaTableValue(slot, IDX_RDMA_CFG_STAMP_LOW,
                             static_cast<uint32_t>(stamp.value() & 0xFFFF'FFFFu));
    rdma_->FlushRdmaTable(slot);
    rdma_->ExecRdmaTable(slot, stamp, /*use_afbc=*/false);
  }

  bool IsRdmaArmedInHardware() const {
    const uint32_t access_auto = mmio_->Read32(VPU_RDMA_ACCESS_AUTO);
    return (access_auto & RDMA_ACCESS_AUTO_INT_EN(kRdmaChannel)) != 0 &&
           (access_auto & RDMA_ACCESS_AUTO_WRITE(kRdmaChannel)) != 0;
  }

  void ExpectActiveRangeInvariants(uint32_t expected_start_idx, uint32_t expected_end_idx) {
    EXPECT_TRUE(IsRdmaArmedInHardware());

    const uint32_t start_addr = mmio_->Read32(VPU_RDMA_AHB_START_ADDR(kRdmaChannel));
    const uint32_t end_addr = mmio_->Read32(VPU_RDMA_AHB_END_ADDR(kRdmaChannel));
    EXPECT_LE(start_addr, end_addr);
    EXPECT_EQ(start_addr, SlotStartPhysAddr(expected_start_idx));
    EXPECT_EQ(end_addr, SlotEndPhysAddr(expected_end_idx));
  }

  // Simulates VSync-triggered hardware RDMA execution of channel 1 followed by
  // `DisplayEngine::OnVsync()` calling `RdmaEngine::GetLastConfigStampApplied()`.
  //
  // If `max_tables_to_execute` is set, only that many RDMA tables from
  // `START_ADDR` are replayed before flagging completion, simulating a partial
  // transfer where additional tables were appended while RDMA was in flight.
  display::DriverConfigStamp SimulateHardwareVsyncRdma(
      std::optional<size_t> max_tables_to_execute = std::nullopt) {
    if (!IsRdmaArmedInHardware()) {
      RdmaStatusReg::Get().ReadFrom(&*mmio_).set_done(0).WriteTo(&*mmio_);
      return rdma_->GetLastConfigStampApplied();
    }

    const uint32_t start_addr = mmio_->Read32(VPU_RDMA_AHB_START_ADDR(kRdmaChannel));
    const uint32_t end_addr = mmio_->Read32(VPU_RDMA_AHB_END_ADDR(kRdmaChannel));
    EXPECT_LE(start_addr, end_addr);
    if (start_addr > end_addr) {
      return display::kInvalidDriverConfigStamp;
    }

    EXPECT_GE(start_addr, static_cast<uint32_t>(kRdmaBasePhysAddr));
    const size_t vmo_offset = start_addr - static_cast<uint32_t>(kRdmaBasePhysAddr);
    const size_t total_bytes = static_cast<size_t>(end_addr - start_addr) + sizeof(uint32_t);
    EXPECT_EQ(vmo_offset % sizeof(RdmaTable), 0u);
    EXPECT_EQ(total_bytes % sizeof(RdmaTable), 0u);
    EXPECT_LE(vmo_offset + total_bytes, RdmaRegionSize());

    size_t bytes_to_execute = total_bytes;
    if (max_tables_to_execute.has_value()) {
      bytes_to_execute = std::min(bytes_to_execute, *max_tables_to_execute * kTableSize);
    }

    std::vector<RdmaTable> entries(bytes_to_execute / sizeof(RdmaTable));
    EXPECT_OK(pinned_rdma_vmo_.read(entries.data(), vmo_offset, bytes_to_execute));
    for (const RdmaTable& entry : entries) {
      const zx_off_t reg_offset = static_cast<zx_off_t>(entry.reg) << 2;
      if (entry.reg != 0 && reg_offset + sizeof(uint32_t) <= kMmioSize) {
        mmio_->Write32(entry.val, reg_offset);
      }
    }

    RdmaStatusReg::Get().ReadFrom(&*mmio_).set_done(1u << kRdmaChannel).WriteTo(&*mmio_);
    const display::DriverConfigStamp applied_stamp = rdma_->GetLastConfigStampApplied();

    // Emulate hardware clearing RDMA_STATUS.done when RDMA_CTRL.clear_done is written.
    const auto rdma_ctrl = RdmaCtrlReg::Get().ReadFrom(&*mmio_);
    if ((rdma_ctrl.clear_done() & (1u << kRdmaChannel)) != 0) {
      RdmaStatusReg::Get().ReadFrom(&*mmio_).set_done(0).WriteTo(&*mmio_);
      RdmaCtrlReg::Get().ReadFrom(&*mmio_).set_clear_done(0).WriteTo(&*mmio_);
    }

    return applied_stamp;
  }

  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime runtime_;

  inspect::Inspector inspector_;
  inspect::Node node_;

  std::optional<fdf::MmioBuffer> mmio_;
  zx::bti bti_;
  zx::vmo pinned_rdma_vmo_;
  std::unique_ptr<RdmaEngine> rdma_;
};

// Reproduces the lock-gap interleaving (https://fxbug.dev/520618782):
// 1. Commit #0 activates slot 0.
// 2. Commit #A allocates slot 1 via `TryReserveNextRdmaTableIndex()`.
// 3. Before Commit #A calls `ExecRdmaTable(1, ...)`, VSync completes slot 0.
// 4. Commit #A calls `ExecRdmaTable(1, ...)`.
// 5. Commit #B immediately allocates a slot and calls `ExecRdmaTable(...)`.
TEST_F(RdmaTest, VsyncInterleavedBetweenAllocateAndExecDoesNotInvertAddresses) {
  constexpr display::DriverConfigStamp kStamp0(0x1'0000'0001ull);
  constexpr display::DriverConfigStamp kStampA(0x1'0000'0002ull);
  constexpr display::DriverConfigStamp kStampB(0x1'0000'0003ull);

  const int slot0 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot0, 0);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot0), kStamp0);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/0);

  // Reserve slot 1, then simulate VSync completing slot 0 before ExecRdmaTable().
  const int slot_a = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot_a, 1);
  EXPECT_EQ(SimulateHardwareVsyncRdma(), kStamp0);
  EXPECT_FALSE(IsRdmaArmedInHardware());

  PopulateAndSubmitSlot(static_cast<uint32_t>(slot_a), kStampA);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/1, /*expected_end_idx=*/1);

  // Commit #B must receive contiguous slot 2 rather than wrapping backward to slot 0.
  const int slot_b = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot_b, 2);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot_b), kStampB);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/1, /*expected_end_idx=*/2);

  EXPECT_EQ(SimulateHardwareVsyncRdma(), kStampB);
  EXPECT_FALSE(IsRdmaArmedInHardware());
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), 0);
}

TEST_F(RdmaTest, RejectsConcurrentReservation) {
  constexpr display::DriverConfigStamp kStamp0(0x1'0000'0001ull);
  constexpr display::DriverConfigStamp kStamp1(0x1'0000'0002ull);

  const int slot0 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot0, 0);

  // Attempting to reserve another slot before slot 0 is submitted must fail with -1.
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), -1);

  // Once slot 0 is submitted via ExecRdmaTable(), subsequent allocations succeed.
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot0), kStamp0);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/0);

  const int slot1 = rdma_->TryReserveNextRdmaTableIndex();
  EXPECT_EQ(slot1, 1);
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), -1);

  PopulateAndSubmitSlot(static_cast<uint32_t>(slot1), kStamp1);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/1);

  EXPECT_EQ(SimulateHardwareVsyncRdma(), kStamp1);
  EXPECT_FALSE(IsRdmaArmedInHardware());
}

TEST_F(RdmaTest, PartialRdmaTransferReschedulesRemainingTables) {
  constexpr display::DriverConfigStamp kStamp0(0x1'0000'0001ull);
  constexpr display::DriverConfigStamp kStamp1(0x1'0000'0002ull);
  constexpr display::DriverConfigStamp kStamp2(0x1'0000'0003ull);

  // Queue up slots 0, 1, and 2 in an active batch.
  const int slot0 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot0, 0);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot0), kStamp0);

  const int slot1 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot1, 1);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot1), kStamp1);

  const int slot2 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot2, 2);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot2), kStamp2);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/2);

  // Simulate hardware executing only slot 0 during this VSync period.
  // ProcessRdmaUsageTable() must reschedule the remaining batch [1, 2].
  const display::DriverConfigStamp partial_stamp =
      SimulateHardwareVsyncRdma(/*max_tables_to_execute=*/1);
  EXPECT_EQ(partial_stamp, kStamp0);
  EXPECT_TRUE(IsRdmaArmedInHardware());
  ExpectActiveRangeInvariants(/*expected_start_idx=*/1, /*expected_end_idx=*/2);

  // Simulate next VSync executing the remaining slots to completion.
  const display::DriverConfigStamp final_stamp = SimulateHardwareVsyncRdma();
  EXPECT_EQ(final_stamp, kStamp2);
  EXPECT_FALSE(IsRdmaArmedInHardware());
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), 0);
}

TEST_F(RdmaTest, TableExhaustionAndRecycle) {
  // Allocate and submit all kNumberOfTables slots sequentially.
  for (uint32_t i = 0; i < kNumberOfTables; ++i) {
    const int slot = rdma_->TryReserveNextRdmaTableIndex();
    ASSERT_EQ(slot, static_cast<int>(i));
    const display::DriverConfigStamp stamp(0x2'0000'0000ull + i);
    PopulateAndSubmitSlot(static_cast<uint32_t>(slot), stamp);
    ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/i);
  }

  // With all slots active, further allocations must be rejected with -1.
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), -1);

  // Completing the entire active range frees all slots and resets to slot 0.
  const display::DriverConfigStamp last_stamp(0x2'0000'0000ull + kNumberOfTables - 1);
  EXPECT_EQ(SimulateHardwareVsyncRdma(), last_stamp);
  EXPECT_FALSE(IsRdmaArmedInHardware());

  const int recycled_slot = rdma_->TryReserveNextRdmaTableIndex();
  EXPECT_EQ(recycled_slot, 0);
}

TEST_F(RdmaTest, UnrecognizedStampInHardwareRecoversGracefully) {
  constexpr display::DriverConfigStamp kStamp0(0x1'0000'0001ull);

  const int slot0 = rdma_->TryReserveNextRdmaTableIndex();
  ASSERT_EQ(slot0, 0);
  PopulateAndSubmitSlot(static_cast<uint32_t>(slot0), kStamp0);
  ExpectActiveRangeInvariants(/*expected_start_idx=*/0, /*expected_end_idx=*/0);

  // Set RDMA status to done, but put an unrecognized stamp in the scratch registers.
  RdmaStatusReg::Get().ReadFrom(&*mmio_).set_done(1u << kRdmaChannel).WriteTo(&*mmio_);
  mmio_->Write32(0xdead'beef, VPP_DUMMY_DATA1);
  mmio_->Write32(0xcafe'fade, VPP_OSD_SC_DUMMY_DATA);

  // GetLastConfigStampApplied() must handle the missing stamp gracefully without
  // crashing, inverting bounds, or hanging.
  EXPECT_EQ(rdma_->GetLastConfigStampApplied(), display::kInvalidDriverConfigStamp);
  EXPECT_FALSE(IsRdmaArmedInHardware());

  // Recovery resets the table so slot 0 can be reused cleanly.
  EXPECT_EQ(rdma_->TryReserveNextRdmaTableIndex(), 0);
}

}  // namespace

}  // namespace amlogic_display
