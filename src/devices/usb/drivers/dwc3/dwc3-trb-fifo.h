// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_TRB_FIFO_H_
#define SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_TRB_FIFO_H_

#include <lib/memory_barriers/memory_barriers.h>

#include <cstddef>
#include <cstdint>
#include <memory>

#include "src/devices/usb/drivers/dwc3/dwc3-fifo.h"
#include "src/devices/usb/drivers/dwc3/dwc3-types.h"

namespace dwc3 {

class TrbFifo : public Fifo<dwc3_trb_t> {
 public:
  zx::result<> Init(zx::bti& bti, bool cached) override {
    return Init(bti, cached ? DmaCacheMode::kCachedNonCoherent : DmaCacheMode::kUncached);
  }

  zx::result<> Init(zx::bti& bti, DmaCacheMode cache_mode) override {
    zx::result<bool> result = InitBuffer(bti, cache_mode);
    if (result.is_error()) {
      fdf::error("Failed to init FIFO {}", result);
      return result.take_error();
    }

    if (*result) {
      // set up link TRB pointing back to the start of the fifo
      zx_paddr_t trb_phys = Fifo::GetPhys(first_);
      last_--;
      auto write_link_trb = [trb_phys](dwc3_trb_t* link_trb) {
        link_trb->ptr_low = static_cast<uint32_t>(trb_phys);
        link_trb->ptr_high = static_cast<uint32_t>(trb_phys >> 32);
        link_trb->status = 0;
        static_cast<volatile dwc3_trb_t*>(link_trb)->control = TRB_TRBCTL_LINK | TRB_HWO | TRB_CHN;
      };
      if (cache_mode_ == DmaCacheMode::kCachedCoherent) {
        write_link_trb(last_);
        // Order the link TRB writes above before any subsequent DEPSTRTXFER MMIO write hands this
        // newly allocated ring to hardware.
        WriteDataSynchronizationBarrier();
      } else {
        const zx_off_t offset = (last_ - first_) * sizeof(dwc3_trb_t);
        if (auto status = buffer_->ExecuteWriteOps(
                offset, sizeof(dwc3_trb_t),
                [&](uint8_t* ptr) { write_link_trb(reinterpret_cast<dwc3_trb_t*>(ptr)); });
            status.is_error()) {
          fdf::error("ExecuteWriteOps failed: {}", status);
          Release();
          return status.take_error();
        }
      }
    } else {
      const size_t slot_count = static_cast<size_t>(last_ - first_);
      auto clear_controls = [slot_count](dwc3_trb_t* trbs) {
        for (size_t i = 0; i < slot_count; i++) {
          static_cast<volatile dwc3_trb_t*>(&trbs[i])->control = 0;
        }
      };
      if (cache_mode_ == DmaCacheMode::kCachedCoherent) {
        clear_controls(first_);
        // Order the cleared TRB control writes above before any subsequent DEPSTRTXFER MMIO write
        // hands the reused ring back to hardware.
        WriteDataSynchronizationBarrier();
      } else {
        const size_t len = slot_count * sizeof(dwc3_trb_t);
        if (auto status = buffer_->ExecuteWriteOps(
                0, len, [&](uint8_t* ptr) { clear_controls(reinterpret_cast<dwc3_trb_t*>(ptr)); });
            status.is_error()) {
          fdf::error("ExecuteWriteOps failed: {}", status);
          return status.take_error();
        }
      }
    }
    trb_sizes_ = std::make_unique<uint32_t[]>(TotalSlots());
    return zx::ok();
  }

  void Release() override {
    trb_sizes_.reset();
    Fifo::Release();
  }

  zx::result<dwc3_trb_t> ReadOne() {
    ZX_ASSERT(read_ != nullptr && read_ >= first_ && read_ < last_);
    if (cache_mode_ == DmaCacheMode::kCachedCoherent) {
      static_assert(sizeof(dwc3_trb_t) == 16);
      static_assert(alignof(dwc3_trb_t) >= alignof(uint32_t));
      static_assert(offsetof(dwc3_trb_t, ptr_low) == 0);
      static_assert(offsetof(dwc3_trb_t, ptr_high) == 4);
      static_assert(offsetof(dwc3_trb_t, status) == 8);
      static_assert(offsetof(dwc3_trb_t, control) == 12);

      // Load control (TRB_HWO) first, followed by a system-domain read barrier, so ARM64 cannot
      // speculatively read stale status or payload bytes ahead of observing TRB_HWO == 0.
      const volatile dwc3_trb_t* src = read_;
      const uint32_t control = src->control;
      ReadDataMemoryBarrier();
      dwc3_trb_t trb{
          .ptr_low = src->ptr_low,
          .ptr_high = src->ptr_high,
          .status = src->status,
          .control = control,
      };
      return zx::ok(trb);
    }

    const zx_off_t offset = (read_ - first_) * sizeof(dwc3_trb_t);
    if (auto status = buffer_->CacheFlushInvalidate(offset, sizeof(dwc3_trb_t));
        status.is_error()) {
      fdf::error("CacheFlushInvalidate failed: {}", status);
      return status.take_error();
    }
    return zx::ok(*read_);
  }

  dwc3_trb_t* current_read() { return read_; }

  // Returns the requested transfer size recorded for the TRB at |read_|.
  uint32_t current_read_size() const {
    ZX_DEBUG_ASSERT(trb_sizes_ != nullptr);
    return trb_sizes_[read_ - first_];
  }

  // Advances the write pointer, recording |trb_size| for the allocated TRB
  // slot so completed bytes can be computed after hardware overwrites the TRB
  // status field with the residual byte count.
  dwc3_trb_t* AdvanceWrite(uint32_t trb_size = 0) {
    ZX_DEBUG_ASSERT(trb_sizes_ != nullptr);
    trb_sizes_[write_ - first_] = trb_size;
    return Fifo::Advance(write_);
  }
  void AdvanceRead() {
    if (read_ == write_) {
      fdf::error("Advancing read_ past write_. Invalid!");
      return;
    }
    Fifo::Advance(read_);
  }

  // Retires `count` active TRBs from the ring after hardware DMA on those descriptors has ended,
  // clearing TRB_HWO, flushing the descriptor write to memory, and advancing `read_`.
  void SkipTrbs(size_t count) {
    for (size_t i = 0; i < count; ++i) {
      ZX_ASSERT_MSG(!IsEmpty(), "Skipping more TRBs than queued in FIFO (%zu/%zu)", i, count);
      dwc3_trb_t* trb = current_read();
      auto* vtrb = static_cast<volatile dwc3_trb_t*>(trb);
      vtrb->control = vtrb->control & ~TRB_HWO;
      if (cache_mode_ != DmaCacheMode::kCachedCoherent) {
        Write(trb);
      }
      AdvanceRead();
    }
    if (cache_mode_ == DmaCacheMode::kCachedCoherent && count > 0) {
      // Order the cleared TRB_HWO writes above before any subsequent DEPCMD MMIO write hands this
      // ring back to hardware.
      WriteDataSynchronizationBarrier();
    }
  }

  size_t MaxAvailableSlots() const { return TotalSlots() - 1; }

 private:
  // Stores the requested transfer size for each TRB slot in the FIFO.
  std::unique_ptr<uint32_t[]> trb_sizes_;
};

}  // namespace dwc3

#endif  // SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_TRB_FIFO_H_
