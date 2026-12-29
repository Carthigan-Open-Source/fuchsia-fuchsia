// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_FIFO_H_
#define SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_FIFO_H_

#include <lib/dma-buffer/buffer.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/memory_barriers/memory_barriers.h>
#include <lib/zx/result.h>

#include <cstring>

namespace dwc3 {

// Cacheability and coherency mode for controller-internal DMA FIFO buffers.
enum class DmaCacheMode : uint8_t {
  // Uncached device memory (ZX_CACHE_POLICY_UNCACHED_DEVICE). Used for non-coherent rings where
  // multiple descriptors share a CPU cache line (e.g. Bulk TRB rings on non-coherent SoCs).
  kUncached,
  // Cached memory with explicit CPU cache clean/invalidate maintenance for non-coherent DMA.
  kCachedNonCoherent,
  // Cached memory for hardware IO-coherent DMA (e.g. cacheable SMMU bypass/snooping). Matches
  // hardware cache attributes and replaces explicit cache maintenance with system-domain barriers.
  kCachedCoherent,
};

template <bool manage_lifetime, typename gtest_base>
class TestFixture;
class Dwc3TestHelper;

static inline const uint32_t kBufferSize = zx_system_get_page_size();
// 12 corresponds to 4KiB page alignment (1 << 12).
static inline constexpr uint32_t kAlignmentLog2 = 12;

template <typename T>
class Fifo {
  template <bool manage_lifetime, typename gtest_base>
  friend class TestFixture;
  friend class Dwc3TestHelper;

 public:
  virtual zx::result<> Init(zx::bti& bti, bool cached) {
    return Init(bti, cached ? DmaCacheMode::kCachedNonCoherent : DmaCacheMode::kUncached);
  }
  virtual zx::result<> Init(zx::bti& bti, DmaCacheMode cache_mode) {
    return zx::make_result(InitBuffer(bti, cache_mode).status_value());
  }
  virtual void Release() {
    first_ = write_ = read_ = last_ = nullptr;
    buffer_.reset();
    cache_mode_ = DmaCacheMode::kUncached;
  }

  DmaCacheMode cache_mode() const { return cache_mode_; }

  size_t TotalSlots() const { return first_ ? (last_ - first_) : 0; }
  size_t WriteOffset() const { return first_ ? (write_ - first_) : 0; }
  size_t ReadOffset() const { return first_ ? (read_ - first_) : 0; }
  bool IsEmpty() const { return read_ == write_; }

  size_t AvailableSlots() const {
    if (!first_ || !last_) {
      return 0;
    }
    size_t total_slots = last_ - first_;
    if (write_ >= read_) {
      return total_slots - (write_ - read_) - 1;
    }
    return (read_ - write_) - 1;
  }

  size_t GetActiveCount() const {
    if (!first_ || !last_) {
      return 0;
    }
    return TotalSlots() - AvailableSlots() - 1;
  }

  std::vector<T> Read(size_t count) {
    T* ptr = read_;
    return Read(ptr, count);
  }

  std::vector<T> Read(T*& ptr, size_t count) {
    ZX_ASSERT((ptr >= first_) && (ptr <= last_));
    if (count == 0) {
      return {};
    }
    if (count > TotalSlots()) {
      fdf::error("Read count {} exceeds total slots {}", count, TotalSlots());
      return {};
    }
    const size_t todo = std::min<size_t>(last_ - ptr, count);
    std::vector<T> values(count);
    if (cache_mode_ == DmaCacheMode::kCachedCoherent) {
      // Order prior MMIO status reads (e.g. GEVNTCOUNT) before reading coherent DMA memory.
      ReadDataSynchronizationBarrier();
      if (todo > 0) {
        std::memcpy(values.data(), ptr, todo * sizeof(T));
      }
      if (count > todo) {
        std::memcpy(values.data() + todo, first_, (count - todo) * sizeof(T));
      }
      return values;
    }

    const zx_off_t offset = (ptr - first_) * sizeof(T);
    if (auto status = buffer_->Read(offset, todo * sizeof(T), values.data()); status.is_error()) {
      fdf::error("Read failed: {}", status);
      return {};
    }
    if (count > todo) {
      if (auto status = buffer_->Read(0, (count - todo) * sizeof(T), values.data() + todo);
          status.is_error()) {
        fdf::error("Read failed: {}", status);
        return {};
      }
    }

    return values;
  }

  zx_paddr_t Write(T*& ptr, size_t count = 1) {
    ZX_ASSERT((ptr >= first_) && (ptr <= last_));
    if (cache_mode_ == DmaCacheMode::kCachedCoherent) {
      // Callers order TRB writes before TRB_HWO (dmb st) and DEPCMD MMIO doorbells (dsb st).
      return GetPhys(ptr);
    }
    const zx_off_t offset = (ptr - first_) * sizeof(T);
    const size_t todo = std::min<size_t>(last_ - ptr, count);
    if (auto status = buffer_->CacheFlush(offset, todo * sizeof(T)); status.is_error()) {
      fdf::error("CacheFlush failed: {}", status);
      return 0;
    }
    if (count > todo) {
      if (auto status = buffer_->CacheFlush(0, (count - todo) * sizeof(T)); status.is_error()) {
        fdf::error("CacheFlush failed: {}", status);
        return 0;
      }
    }
    return GetPhys(ptr);
  }

  T* Advance(T*& ptr, size_t count = 1) {
    T* cur = ptr;
    ptr += count;
    if (ptr >= last_) {
      ptr = ptr - last_ + first_;
    }
    return cur;
  }

  const T* Advance(const T*& ptr, size_t count = 1) const {
    const T* cur = ptr;
    ptr += count;
    if (ptr >= last_) {
      ptr = ptr - last_ + first_;
    }
    return cur;
  }

 protected:
  zx::result<bool> InitBuffer(zx::bti& bti, DmaCacheMode cache_mode) {
    const dma_buffer::CacheOptions cache_options = (cache_mode == DmaCacheMode::kUncached)
                                                       ? dma_buffer::CacheOptions::kDisabled
                                                       : dma_buffer::CacheOptions::kEnabled;
    if (buffer_ && buffer_->cache_options() != cache_options) {
      Release();
    }
    const bool allocated = !buffer_;
    if (allocated) {
      zx_status_t status = dma_buffer::CreateBufferFactory()->CreateContiguous(
          bti, kBufferSize, kAlignmentLog2, cache_options, &buffer_);
      if (status != ZX_OK) {
        fdf::error("dma_buffer init fails: {}", zx_status_get_string(status));
        return zx::error(status);
      }

      first_ = static_cast<T*>(buffer_->virt());
      last_ = first_ + (kBufferSize / sizeof(T));
    }
    cache_mode_ = cache_mode;

    if (cache_mode == DmaCacheMode::kCachedNonCoherent) {
      // Clean and invalidate the entire FIFO buffer before handing its physical address to
      // non-coherent DMA hardware (such as the DWC3 event ring GEVNTADR), preventing dirty CPU
      // cache lines (e.g. from kernel page zeroing at VMO allocation) from evicting over and
      // zeroing out hardware-written DMA events.
      if (auto status = buffer_->CacheFlushInvalidate(0, kBufferSize); status.is_error()) {
        fdf::error("CacheFlushInvalidate failed: {}", status);
        if (allocated) {
          Release();
        }
        return status.take_error();
      }
    } else if (cache_mode == DmaCacheMode::kCachedCoherent && allocated) {
      // Order initial VMO zero-fill writes before callers expose the FIFO physical address to
      // hardware via MMIO (such as GEVNTADR).
      WriteDataSynchronizationBarrier();
    }

    write_ = first_;
    read_ = write_;
    return zx::ok(allocated);
  }

  zx_paddr_t GetPhys(T* ptr) const {
    ZX_ASSERT((ptr >= first_) && (ptr <= last_));
    return buffer_->phys() + ((ptr - first_) * sizeof(T));
  }

  std::unique_ptr<dma_buffer::ContiguousBuffer> buffer_;
  DmaCacheMode cache_mode_{DmaCacheMode::kUncached};

  T* first_{nullptr};  // first slot in the fifo
  T* write_{nullptr};  // next free write slot in the fifo
  T* read_{nullptr};   // next read slot in the fifo
  T* last_{nullptr};   // last slot in the fifo
};

}  // namespace dwc3

#endif  // SRC_DEVICES_USB_DRIVERS_DWC3_DWC3_FIFO_H_
