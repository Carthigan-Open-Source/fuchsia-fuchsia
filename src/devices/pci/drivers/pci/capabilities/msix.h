// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#ifndef SRC_DEVICES_PCI_DRIVERS_PCI_CAPABILITIES_MSIX_H_
#define SRC_DEVICES_PCI_DRIVERS_PCI_CAPABILITIES_MSIX_H_

#include <lib/driver/mmio/cpp/mmio.h>
#include <lib/pci/constants.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>

#include <algorithm>
#include <array>
#include <cstddef>
#include <cstdint>
#include <optional>
#include <span>
#include <utility>

#include <hwreg/bitfields.h>

#include "src/devices/pci/drivers/pci/bar_info.h"
#include "src/devices/pci/lib/cpp/capabilities.h"
#include "src/devices/pci/lib/cpp/config.h"

namespace pci {

struct MsixControlReg : public hwreg::RegisterBase<MsixControlReg, uint16_t> {
  DEF_BIT(15, enable);
  DEF_BIT(14, function_mask);
  DEF_FIELD(10, 0, table_size);
};

struct MsixTableReg : hwreg::RegisterBase<MsixTableReg, uint32_t> {
  DEF_UNSHIFTED_FIELD(31, 3, offset);
  DEF_FIELD(2, 0, bir);

  static auto Get() { return hwreg::RegisterAddr<MsixTableReg>(0); }
};

struct MsixPbaReg : hwreg::RegisterBase<MsixPbaReg, uint32_t> {
  DEF_UNSHIFTED_FIELD(31, 3, offset);
  DEF_FIELD(2, 0, bir);

  static auto Get() { return hwreg::RegisterAddr<MsixPbaReg>(0); }
};

struct MsixTable {
  uint32_t msg_addr;
  uint32_t msg_upper_addr;
  uint32_t msg_data;
  uint32_t vector_ctrl;
};
static_assert(sizeof(MsixTable) == 16);

// PCIe Base Spec r7.0, Section 7.7.2: MSI-X Capability and Table Structure.
class MsixCapability : public Capability {
 public:
  static constexpr size_t kMsixPbaBitsPerEntry = 64;
  static constexpr uint8_t kMsixControlRegisterOffset = 0x2;
  static constexpr uint8_t kMsixTableRegisterOffset = 0x4;
  static constexpr uint8_t kMsixPbaRegisterOffset = 0x8;

  MsixCapability(const Config& cfg, uint8_t base);

  zx_status_t Init(std::span<const std::optional<Bar>> bars);
  // Returns the prefix size of bar that a driver may map without exposing pages
  // containing the MSI-X vector table.
  zx::result<size_t> GetBarDataSize(const Bar& bar) const;
  // Returns true if [offset, offset + size) (or offset when size is zero) falls
  // within any host page containing the MSI-X vector table or pending bit array.
  bool OverlapsProtectedBarPages(uint8_t bar_id, size_t offset, size_t size) const;
  hwreg::RegisterAddr<MsixControlReg> ctrl() const { return ctrl_; }
  hwreg::RegisterAddr<MsixTableReg> table() const { return table_reg_; }
  hwreg::RegisterAddr<MsixPbaReg> pba() const { return pba_reg_; }
  uint8_t table_bar() const { return table_bar_; }
  uint32_t table_offset() const { return table_offset_; }
  zx::unowned_vmo table_vmo() { return table_mmio_->get_vmo(); }
  uint16_t table_size() const { return std::min(kMaxMsixVectors, table_size_); }
  uint8_t pba_bar() const { return pba_bar_; }
  uint32_t pba_offset() const { return pba_offset_; }

 private:
  struct BarSection {
    uint8_t bar_id;
    size_t page_start;
    size_t page_end;
  };

  size_t TableByteSize() const { return static_cast<size_t>(table_size_) * sizeof(MsixTable); }
  // The PBA packs one pending bit per table entry into QWORDs, so it spans
  // ceil(N / 64) QWORDs with the last partly filled (PCIe Base Spec 7.7.2, 7.7.2.9).
  size_t PbaByteSize() const {
    return ((static_cast<size_t>(table_size_) + (kMsixPbaBitsPerEntry - 1)) /
            kMsixPbaBitsPerEntry) *
           sizeof(uint64_t);
  }
  std::array<BarSection, 2> ProtectedBarSections() const;
  // MSI-X supports up to 2048 vectors, but our system only processes vectors on
  // the bootstrap cpu. There is a real risk that a given device function can
  // exhaust our IRQ pool, though it's unlikely outside of server class
  // hardware. For now, limit an individual function to 8 vectors by reporting
  // a limited table size.
  static constexpr uint16_t kMaxMsixVectors = 8u;
  // Mapped tables for the capability. They may share the same page, but it's impossible
  // to know until runtime.
  std::optional<fdf::MmioBuffer> table_mmio_;
  std::optional<fdf::MmioBuffer> pba_mmio_;
  MMIO_PTR MsixTable* table_;
  MMIO_PTR uint64_t* pba_;
  // Registers for capability configuration and control.
  const hwreg::RegisterAddr<MsixControlReg> ctrl_;
  const hwreg::RegisterAddr<MsixTableReg> table_reg_;
  const hwreg::RegisterAddr<MsixPbaReg> pba_reg_;
  // Read-only values cached at initialization.
  uint32_t table_offset_;
  uint32_t pba_offset_;
  uint16_t table_size_;
  uint8_t table_bar_;
  uint8_t pba_bar_;
  uint8_t max_bars_ = 0;
  bool inited_ = false;
};

}  // namespace pci

#endif  // SRC_DEVICES_PCI_DRIVERS_PCI_CAPABILITIES_MSIX_H_
