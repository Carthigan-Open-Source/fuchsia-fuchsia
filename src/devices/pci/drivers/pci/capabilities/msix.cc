// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/devices/pci/drivers/pci/capabilities/msix.h"

#include <lib/driver/logging/cpp/logger.h>
#include <lib/pci/hw.h>
#include <lib/zx/result.h>
#include <zircon/compiler.h>
#include <zircon/errors.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <array>
#include <limits>

#include <fbl/algorithm.h>

#include "src/devices/pci/lib/cpp/config.h"

namespace pci {

MsixCapability::MsixCapability(const Config& cfg, uint8_t base)
    : Capability(static_cast<uint8_t>(Capability::Id::kMsiX), base, cfg.addr()),
      ctrl_(static_cast<uint16_t>(base + kMsixControlRegisterOffset)),
      table_reg_(static_cast<uint16_t>(base + kMsixTableRegisterOffset)),
      pba_reg_(static_cast<uint16_t>(base + kMsixPbaRegisterOffset)) {
  uint8_t header_type = config::HeaderType.ReadFrom(&cfg).type();
  max_bars_ = (header_type == kHeaderTypePciBridge) ? kBarRegsPerBridge : kMaxBarCount;

  auto ctrl = ctrl_.ReadFrom(&cfg);
  // Table size is stored in the register as N-1 (PCIe Base Spec 7.7.2.2)
  table_size_ = static_cast<uint16_t>(ctrl.table_size() + 1);

  // Offset assumes a full 32bit width and is handled by the unshifted
  // field in the register structures.
  auto table = table_reg_.ReadFrom(&cfg);
  table_bar_ = static_cast<uint8_t>(table.bir());
  table_offset_ = table.offset();

  auto pba = pba_reg_.ReadFrom(&cfg);
  pba_bar_ = static_cast<uint8_t>(pba.bir());
  pba_offset_ = pba.offset();
}

zx_status_t MsixCapability::Init(std::span<const std::optional<Bar>> bars) {
  if (inited_) {
    return ZX_ERR_BAD_STATE;
  }

  const size_t table_bytes = TableByteSize();
  const size_t pba_bytes = PbaByteSize();
  fdf::trace("[{}] MSI-X supports {} vector{}", addr(), table_size_, (table_size_ == 1) ? "" : "s");
  fdf::trace("[{}] MSI-X mask table bar {} @ {:#x}-{:#x}", addr(), table_bar_, table_offset_,
             table_offset_ + table_bytes);
  fdf::trace("[{}] MSI-X pending table bar {} @ {:#x}-{:#x}", addr(), pba_bar_, pba_offset_,
             pba_offset_ + pba_bytes);

  // Reject reserved BIRs (2-7 on Type 1 bridge headers, 6-7 on Type 0 endpoint headers;
  // PCIe Base Spec 7.7.2.3-4) as well as unimplemented or unallocated BARs.
  if (table_bar_ >= max_bars_ || table_bar_ >= bars.size() || !bars[table_bar_].has_value() ||
      !bars[table_bar_]->allocation) {
    fdf::error("[{}] MSI-X table BAR {} is not allocated", addr(), table_bar_);
    return ZX_ERR_BAD_STATE;
  }
  const Bar& tbar = *bars[table_bar_];
  // PCIe Base Spec 7.7.2 requires MSI-X Table and PBA BARs to map Memory Space.
  if (!tbar.is_mmio) {
    fdf::error("[{}] MSI-X table BAR {} is not MMIO", addr(), table_bar_);
    return ZX_ERR_BAD_STATE;
  }
  if (tbar.size < table_offset_ + table_bytes) {
    fdf::error("[{}] MSI-X table doesn't fit within BAR {} size of {:#x}", addr(), table_bar_,
               tbar.size);
    return ZX_ERR_BAD_STATE;
  }

  if (pba_bar_ >= max_bars_ || pba_bar_ >= bars.size() || !bars[pba_bar_].has_value() ||
      !bars[pba_bar_]->allocation) {
    fdf::error("[{}] MSI-X pba BAR {} is not allocated", addr(), pba_bar_);
    return ZX_ERR_BAD_STATE;
  }
  const Bar& pbar = *bars[pba_bar_];
  if (!pbar.is_mmio) {
    fdf::error("[{}] MSI-X pba BAR {} is not MMIO", addr(), pba_bar_);
    return ZX_ERR_BAD_STATE;
  }
  if (pbar.size < pba_offset_ + pba_bytes) {
    fdf::error("[{}] MSI-X pba doesn't fit within BAR {} size of {:#x}", addr(), pba_bar_,
               pbar.size);
    return ZX_ERR_BAD_STATE;
  }

  zx::result<zx::vmo> vmo_result = tbar.allocation->CreateVmo();
  if (!vmo_result.is_ok()) {
    fdf::error("[{}] Couldn't allocate VMO for MSI-X table bar: {}", addr(), vmo_result);
    return vmo_result.status_value();
  }
  zx::vmo table_vmo(std::move(vmo_result.value()));

  vmo_result = pbar.allocation->CreateVmo();
  if (!vmo_result.is_ok()) {
    fdf::error("[{}] Couldn't allocate VMO for MSI-X pba bar: {}", addr(), vmo_result);
    return vmo_result.status_value();
  }
  zx::vmo pba_vmo(std::move(vmo_result.value()));

  zx::result<fdf::MmioBuffer> mmio_result = fdf::MmioBuffer::Create(
      table_offset_, table_bytes, std::move(table_vmo), ZX_CACHE_POLICY_UNCACHED_DEVICE);
  if (mmio_result.is_error()) {
    fdf::error("[{}] Couldn't map MSI-X table: {}", addr(), mmio_result);
    return mmio_result.status_value();
  }
  table_mmio_ = std::move(mmio_result.value());
  table_ = static_cast<MMIO_PTR MsixTable*>(table_mmio_->get());

  mmio_result = fdf::MmioBuffer::Create(pba_offset_, pba_bytes, std::move(pba_vmo),
                                        ZX_CACHE_POLICY_UNCACHED_DEVICE);
  if (mmio_result.is_error()) {
    fdf::error("[{}] Couldn't map MSI-X pba: {}", addr(), mmio_result);
    return mmio_result.status_value();
  }
  pba_mmio_ = std::move(mmio_result.value());
  pba_ = static_cast<MMIO_PTR uint64_t*>(pba_mmio_->get());

  inited_ = true;
  return ZX_OK;
}

std::array<MsixCapability::BarSection, 2> MsixCapability::ProtectedBarSections() const {
  const size_t page_size = zx_system_get_page_size();
  const auto page_span = [page_size](uint8_t bar_id, size_t offset, size_t bytes) -> BarSection {
    return {
        .bar_id = bar_id,
        .page_start = fbl::round_down<size_t>(offset, page_size),
        .page_end = fbl::round_up<size_t>(offset + bytes, page_size),
    };
  };
  return {
      page_span(table_bar_, table_offset_, TableByteSize()),
      page_span(pba_bar_, pba_offset_, PbaByteSize()),
  };
}

zx::result<size_t> MsixCapability::GetBarDataSize(const Bar& bar) const {
  if (bar.bar_id != table_bar_) {
    return zx::ok(bar.size);
  }

  // PCI Local Bus Spec 3.0 section 6.8.2 and PCIe Base Spec section 7.7.2 don't
  // allow device registers to share a 4 KiB range with the vector table, but
  // some devices do. VMOs map whole host pages, so the BAR prefix given to a
  // driver stops before the first page holding the table. A table in page 0
  // leaves nothing to map. The PBA is left unrestricted because it holds only
  // pending bits (no interrupt address or data fields) and some devices place
  // it in page 0 alongside device registers.
  const size_t table_page_start = fbl::round_down<size_t>(table_offset_, zx_system_get_page_size());
  if (table_page_start == 0) {
    return zx::error(ZX_ERR_ACCESS_DENIED);
  }

  return zx::ok(std::min(bar.size, table_page_start));
}

bool MsixCapability::OverlapsProtectedBarPages(uint8_t bar_id, size_t offset, size_t size) const {
  // A zero-length read still probes the page at offset.
  size_t read_end = 0;
  if (add_overflow(offset, std::max<size_t>(size, 1), &read_end)) {
    read_end = std::numeric_limits<size_t>::max();
  }

  const auto sections = ProtectedBarSections();
  return std::ranges::any_of(sections, [&](const BarSection& section) {
    return bar_id == section.bar_id && offset < section.page_end && read_end > section.page_start;
  });
}

}  // namespace pci
