// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/driver/mmio/testing/cpp/test-helper.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/pci/constants.h>
#include <lib/pci/hw.h>
#include <lib/zx/vmo.h>
#include <zircon/limits.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <vector>

#include <fbl/algorithm.h>
#include <fbl/hard_int.h>
#include <fbl/ref_ptr.h>
#include <gtest/gtest.h>

#include "src/devices/pci/drivers/pci/capabilities/msix.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_allocator.h"
#include "src/devices/pci/drivers/pci/test/fakes/fake_config.h"
#include "src/devices/pci/lib/cpp/config.h"
#include "src/lib/testing/predicates/status.h"

namespace pci {

namespace {
class PciCapabilityTests : public ::testing::Test {
 public:
  PciCapabilityTests() = default;
  fdf::MmioBuffer& mmio() { return *mmio_; }
  fdf::MmioView view() { return mmio_->View(0, mmio_->get_size()); }
  static fuchsia_hardware_pci::wire::Bdf bdf() {
    return {.bus_id = 0, .device_id = 0, .function_id = 0};
  }
  static Bar CreateBar(uint8_t bar_id, size_t size, bool is_mmio = true) {
    Bar bar = {
        .size = size,
        .bar_id = bar_id,
        .is_mmio = is_mmio,
        .allocation = std::make_unique<FakeAllocation>(
            is_mmio ? fuchsia_hardware_pci_root::AddressSpace::kMemory
                    : fuchsia_hardware_pci_root::AddressSpace::kIo,
            std::nullopt, size),
    };
    return bar;
  }

  static void ConfigureMsixCapability(Config& cfg, uint8_t tbar, uint8_t pbar, zx_paddr_t toffset,
                                      zx_paddr_t poffset, size_t vectors = 8, uint8_t base = 0) {
    hwreg::RegisterAddr<MsixControlReg>(
        static_cast<uint16_t>(base + MsixCapability::kMsixControlRegisterOffset))
        .FromValue(0)
        .set_table_size(static_cast<uint16_t>(vectors - 1))
        .WriteTo(&cfg);
    hwreg::RegisterAddr<MsixTableReg>(
        static_cast<uint16_t>(base + MsixCapability::kMsixTableRegisterOffset))
        .FromValue(0)
        .set_offset(static_cast<uint32_t>(toffset))
        .set_bir(tbar)
        .WriteTo(&cfg);
    hwreg::RegisterAddr<MsixPbaReg>(
        static_cast<uint16_t>(base + MsixCapability::kMsixPbaRegisterOffset))
        .FromValue(0)
        .set_offset(static_cast<uint32_t>(poffset))
        .set_bir(pbar)
        .WriteTo(&cfg);
  }

 protected:
  void SetUp() final {
    zx::vmo vmo;
    mmio_ = fdf_testing::CreateMmioBuffer(pci::kBaseConfigSize, ZX_CACHE_POLICY_UNCACHED);
  }

  void TearDown() final { mmio_->reset(); }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  std::optional<fdf::MmioBuffer> mmio_;
};

TEST_F(PciCapabilityTests, FixtureTest) {
  MmioConfig cfg = FakeMmioConfig(bdf(), view());
  size_t vectors = 8;
  uint8_t tbar = 1;
  uint8_t pbar = 2;
  zx_paddr_t toffset = 0x4000;
  zx_paddr_t poffset = 0x8000;
  ConfigureMsixCapability(cfg, tbar, pbar, toffset, poffset, vectors);
  ASSERT_EQ(mmio().Read16(MsixCapability::kMsixControlRegisterOffset), vectors - 1u);
  ASSERT_EQ(mmio().Read32(MsixCapability::kMsixTableRegisterOffset), toffset | tbar);
  ASSERT_EQ(mmio().Read32(MsixCapability::kMsixPbaRegisterOffset), poffset | pbar);
}

TEST_F(PciCapabilityTests, InitTest) {
  MmioConfig cfg = FakeMmioConfig(bdf(), view());
  ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/0x4000, /*poffset=*/0x8000);
  MsixCapability msix(cfg, 0);
  std::vector<std::optional<Bar>> bars(kMaxBarCount);
  bars[1] = CreateBar(1, 0xC000);
  // Catch double initializations.
  ASSERT_OK(msix.Init(bars));
  ASSERT_STATUS(msix.Init(bars), ZX_ERR_BAD_STATE);
}

TEST_F(PciCapabilityTests, PbaSize) {
  MmioConfig cfg = FakeMmioConfig(bdf(), view());
  ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/2, /*toffset=*/0x0, /*poffset=*/0x0,
                          /*vectors=*/MsixCapability::kMsixPbaBitsPerEntry);
  MsixCapability msix(cfg, 0);
  std::vector<std::optional<Bar>> bars(kMaxBarCount);
  bars[1] = CreateBar(1, MsixCapability::kMsixPbaBitsPerEntry * sizeof(MsixTable));
  // A PBA BAR sized to exactly 1 QWORD (8 bytes) must succeed. Under the previous
  // ((vectors / 64) + 1) formula this would require 16 bytes and fail.
  bars[2] = CreateBar(2, sizeof(uint64_t));
  ASSERT_OK(msix.Init(bars));
}

TEST_F(PciCapabilityTests, InitInvalidBars) {
  MmioConfig cfg = FakeMmioConfig(bdf(), view());
  std::vector<std::optional<Bar>> bars(kMaxBarCount);
  bars[0] = Bar{.size = 0x1000, .bar_id = 0, .is_mmio = true};  // no allocation
  bars[1] = CreateBar(1, 0x1000);
  bars[2] = CreateBar(2, 0x1000);
  bars[4] = CreateBar(4, 0x1000, /*is_mmio=*/false);

  // Type 0 endpoint: Table BIR exceeds kMaxBarCount (6).
  {
    ConfigureMsixCapability(cfg, /*tbar=*/6, /*pbar=*/1, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // Type 0 endpoint: PBA BIR exceeds kMaxBarCount (6).
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/6, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // Type 1 bridge: Table BIR (2) exceeds kBarRegsPerBridge (2), even with populated bars[2].
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypePciBridge).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/2, /*pbar=*/1, /*toffset=*/0x0, /*poffset=*/0x0,
                            /*vectors=*/8, /*base=*/0x20);
    MsixCapability msix(cfg, 0x20);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // Type 1 bridge: PBA BIR (2) exceeds kBarRegsPerBridge (2), even with populated bars[2].
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypePciBridge).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/2, /*toffset=*/0x0, /*poffset=*/0x0,
                            /*vectors=*/8, /*base=*/0x20);
    MsixCapability msix(cfg, 0x20);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // Unimplemented BAR (std::nullopt at index 3).
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypeStandard).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/3, /*pbar=*/1, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // Unallocated BAR (bars[0] has no allocation).
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypeStandard).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/0, /*pbar=*/1, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // I/O BAR for MSI-X table (PCIe Base Spec 7.7.2 requires Memory Space).
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypeStandard).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/4, /*pbar=*/1, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
  // I/O BAR for MSI-X PBA (PCIe Base Spec 7.7.2 requires Memory Space).
  {
    config::HeaderType.ReadFrom(&cfg).set_type(kHeaderTypeStandard).WriteTo(&cfg);
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/4, /*toffset=*/0x0, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    EXPECT_EQ(msix.Init(bars), ZX_ERR_BAD_STATE);
  }
}

TEST_F(PciCapabilityTests, GetBarDataSize) {
  const size_t page_size = zx_system_get_page_size();
  std::vector<std::optional<Bar>> bars(kMaxBarCount);
  const Bar& bar1 = bars[1].emplace(CreateBar(1, 4 * page_size));
  const Bar& bar2 = bars[2].emplace(CreateBar(2, page_size));
  const Bar& bar3 = bars[3].emplace(CreateBar(3, 8 * page_size));

  MmioConfig cfg = FakeMmioConfig(bdf(), view());
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/2 * page_size,
                            /*poffset=*/3 * page_size);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    zx::result<size_t> bar1_size = msix.GetBarDataSize(bar1);
    ASSERT_OK(bar1_size);
    EXPECT_EQ(bar1_size.value(), 2 * page_size);
    zx::result<size_t> bar3_size = msix.GetBarDataSize(bar3);
    ASSERT_OK(bar3_size);
    EXPECT_EQ(bar3_size.value(), 8 * page_size);
  }

  // PBA placed before the table does not cause earlier truncation.
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/3 * page_size,
                            /*poffset=*/2 * page_size);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    zx::result<size_t> bar1_size = msix.GetBarDataSize(bar1);
    ASSERT_OK(bar1_size);
    EXPECT_EQ(bar1_size.value(), 3 * page_size);
  }

  // Separate BARs: bar1 truncates before the table while bar2 holding only the PBA at offset 0 is
  // not denied.
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/2, /*toffset=*/page_size, /*poffset=*/0x0);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    zx::result<size_t> bar1_size = msix.GetBarDataSize(bar1);
    ASSERT_OK(bar1_size);
    EXPECT_EQ(bar1_size.value(), page_size);
    zx::result<size_t> bar2_size = msix.GetBarDataSize(bar2);
    ASSERT_OK(bar2_size);
    EXPECT_EQ(bar2_size.value(), bar2.size);
  }

  // Table sharing page 0 denies mapping the BAR.
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/0x800, /*poffset=*/page_size);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    EXPECT_STATUS(msix.GetBarDataSize(bar1), ZX_ERR_ACCESS_DENIED);
  }

  // PBA sharing page 0 with the table on a later page does not deny mapping the BAR.
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/page_size, /*poffset=*/0xf80);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    zx::result<size_t> bar1_size = msix.GetBarDataSize(bar1);
    ASSERT_OK(bar1_size);
    EXPECT_EQ(bar1_size.value(), page_size);
  }

  // Unaligned table offset rounds down to the nearest host page boundary.
  {
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/page_size + 0x100,
                            /*poffset=*/page_size + 0x200);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    zx::result<size_t> bar1_size = msix.GetBarDataSize(bar1);
    ASSERT_OK(bar1_size);
    EXPECT_EQ(bar1_size.value(), page_size);
  }
}

TEST_F(PciCapabilityTests, OverlapsProtectedBarPages) {
  const size_t page_size = zx_system_get_page_size();
  MmioConfig cfg = FakeMmioConfig(bdf(), view());

  // Place the table on page 1 and PBA on page 3 of a 5-page BAR, leaving pages 0, 2, and 4 free.
  {
    std::vector<std::optional<Bar>> bars(kMaxBarCount);
    bars[1] = CreateBar(1, 5 * page_size);
    bars[2] = CreateBar(2, 2 * page_size);
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, /*toffset=*/page_size + 0x80,
                            /*poffset=*/(3 * page_size) + 0x40, /*vectors=*/8);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));

    // Pages before, between, and after the table and PBA aren't protected.
    EXPECT_FALSE(msix.OverlapsProtectedBarPages(1, 0, page_size));
    EXPECT_FALSE(msix.OverlapsProtectedBarPages(1, 2 * page_size, page_size));
    EXPECT_FALSE(msix.OverlapsProtectedBarPages(1, 4 * page_size, page_size));

    // The table's offset in a different BAR isn't protected.
    EXPECT_FALSE(msix.OverlapsProtectedBarPages(2, page_size + 0x80, 16));

    // An offset outside the table but on the same page is protected.
    EXPECT_TRUE(msix.OverlapsProtectedBarPages(1, page_size, 16));

    // A read starting on a safe page and ending on a protected page is protected.
    EXPECT_TRUE(msix.OverlapsProtectedBarPages(1, page_size - 4, 8));

    // A zero-size access checks the page containing its offset.
    EXPECT_TRUE(msix.OverlapsProtectedBarPages(1, 3 * page_size, 0));

    // Non-zero offset in page 0 so unchecked offset + size would wrap within page 0 instead of
    // covering the protected pages after the offset.
    constexpr size_t kPageZeroProbeOffset = 64;
    EXPECT_TRUE(msix.OverlapsProtectedBarPages(1, kPageZeroProbeOffset,
                                               std::numeric_limits<size_t>::max()));
  }

  // Init limits the table to kMaxMsixVectors (8), but pages holding the remaining entries of a
  // 512-vector table are still protected.
  {
    constexpr size_t kVectors = 512;
    constexpr size_t kTableBytes = kVectors * sizeof(MsixTable);
    std::vector<std::optional<Bar>> bars(kMaxBarCount);
    bars[1] = CreateBar(1, 8 * page_size);

    const size_t toffset = (2 * page_size) - (8 * sizeof(MsixTable));
    const size_t table_end_page = fbl::round_up<size_t>(toffset + kTableBytes, page_size);
    ConfigureMsixCapability(cfg, /*tbar=*/1, /*pbar=*/1, toffset, /*poffset=*/6 * page_size,
                            kVectors);
    MsixCapability msix(cfg, 0);
    ASSERT_OK(msix.Init(bars));
    EXPECT_EQ(msix.table_size(), 8u);

    EXPECT_TRUE(msix.OverlapsProtectedBarPages(1, table_end_page - page_size, 16));
  }
}

}  // namespace
}  // namespace pci
