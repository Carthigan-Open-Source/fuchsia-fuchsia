// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERNAL_REQUEST_FIDL_H_
#define SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERNAL_REQUEST_FIDL_H_

#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>

// Figure out which logging runtime and function to use, and bind it to the FDF_LOG() macro where
// necessary. The possible cases are:
//   1. DFv2 runtime using the comapt shim. To link against the compat shim, build with
//      -DDFV2_COMPAT_LOGGING.
//   2. DFv1 runtime using the DDK. To use link against the DDK, build with -DDFV1_LOGGING.
//   3. Non-driver component runtime using syslog. Build with -DSYSLOG_LOGGING.
//   4. (default) DFv2 runtime using the native DFv2 logging runtime. With none of the above flags
//      in effect, link against the native DFv2 runtime.
//
// If building against the SDK, the binary must be linked against the native DFv2 logging runtime as
// neither the DDK nor compat shim are baked into the SDK.
#ifdef DFV2_COMPAT_LOGGING
#include <lib/driver/compat/cpp/logging.h>  // nogncheck
#elif defined(DFV1_LOGGING)
#include <lib/ddk/debug.h>  // nogncheck
#define FDF_LOG(args, ...) zxlogf(args, __VA_ARGS__)
#elif defined(SYSLOG_LOGGING)
#include <lib/syslog/cpp/macros.h>  // nogncheck
#include <zircon/compiler.h>

#include <cstdarg>
#include <cstdio>
#include <string>

namespace usb::internal {

inline std::string FormatSyslogPrintf(const char* fmt, ...) __PRINTFLIKE(1, 2);
inline std::string FormatSyslogPrintf(const char* fmt, ...) {
  va_list args;
  va_start(args, fmt);
  va_list args_copy;
  va_copy(args_copy, args);
  const int len = std::vsnprintf(nullptr, 0, fmt, args);
  va_end(args);
  if (len <= 0) {
    va_end(args_copy);
    return {};
  }
  std::string out(static_cast<size_t>(len), '\0');
  std::vsnprintf(out.data(), out.size() + 1, fmt, args_copy);
  va_end(args_copy);
  return out;
}

}  // namespace usb::internal

#define FDF_LOG(severity, ...) FX_LOGS(severity) << ::usb::internal::FormatSyslogPrintf(__VA_ARGS__)
#else
#include <lib/driver/logging/cpp/logger.h>  // nogncheck
#endif

#include <lib/zx/result.h>
#include <zircon/status.h>

#include <cstring>
#include <functional>
#include <limits>
#include <memory>
#include <optional>
#include <queue>
#include <span>
#include <utility>
#include <vector>

namespace usb::internal {

// EndpointType: One of 4 endpoint types as defined by USB.
enum EndpointType : uint8_t {
  UNKNOWN,

  CONTROL,
  BULK,
  ISOCHRONOUS,
  INTERRUPT,
};

// MappedVmo is a container that keeps track of the virtual address and size of the VMO mapped.
struct MappedVmo {
  // addr: virtual address.
  zx_vaddr_t addr;
  // size: size of VMO that was mapped to this virtual address.
  size_t size;
  // owner: optional shared ownership of the mapping.
  //  * When non-null, [addr, addr + size) stays mapped for as long as this MappedVmo or any copy of
  //    `owner` is alive, even if whoever produced the mapping concurrently drops its own reference
  //    (for example because the VMO was unregistered). Keep it alive for as long as `addr` is
  //    accessed, and release it promptly afterwards, since the mapping cannot be torn down while it
  //    is held.
  //  * When null, this MappedVmo does not keep the mapping alive. The producer must guarantee by
  //    other means that the mapping outlives every access through `addr` (for example, by keeping
  //    the VMO registered and mapped for as long as each in-flight request that refers to it).
  std::shared_ptr<void> owner = nullptr;
};

// Captures the active EndpointServer binding generation on the current thread during incoming
// FIDL QueueRequests dispatch so newly constructed FidlRequests retain their origin binding
// without heap allocation or atomic refcounting.
class ScopedOrigin {
 public:
  explicit ScopedOrigin(uint64_t generation) : previous_(std::exchange(Slot(), generation)) {}
  ~ScopedOrigin() { Slot() = previous_; }

  ScopedOrigin(const ScopedOrigin&) = delete;
  ScopedOrigin& operator=(const ScopedOrigin&) = delete;
  ScopedOrigin(ScopedOrigin&&) = delete;
  ScopedOrigin& operator=(ScopedOrigin&&) = delete;

  static uint64_t Current() { return Slot(); }

 private:
  static uint64_t& Slot() {
    thread_local uint64_t slot = 0;
    return slot;
  }

  uint64_t previous_;
};

// FidlRequest is a wrapper around a fuchsia_hardware_usb_request::Request implementing common
// functionality.
class FidlRequest {
 public:
  using get_mapped_func_t =
      std::function<zx::result<MappedVmo>(fuchsia_hardware_usb_request::VmoId vmo_id)>;

  FidlRequest() = default;
  explicit FidlRequest(EndpointType ep_type) {
    switch (ep_type) {
      case CONTROL:
        set_control();
        break;
      case BULK:
        set_bulk();
        break;
      case ISOCHRONOUS:
        set_isochronous();
        break;
      case INTERRUPT:
        set_interrupt();
        break;
      default:
        ZX_ASSERT(false);
    };
  }
  explicit FidlRequest(fuchsia_hardware_usb_request::Request request)
      : request_(std::move(request)) {}

  // Disallow copy and assign, allow move.
  FidlRequest(FidlRequest&& request) = default;
  FidlRequest& operator=(FidlRequest&& request) = delete;
  FidlRequest(const FidlRequest&) = delete;
  FidlRequest& operator=(const FidlRequest&) = delete;

  ~FidlRequest() = default;

  FidlRequest& set_control(fuchsia_hardware_usb_descriptor::UsbSetup setup = {}) {
    request_.information(fuchsia_hardware_usb_request::RequestInfo::WithControl(
        fuchsia_hardware_usb_request::ControlRequestInfo().setup(std::move(setup))));
    return *this;
  }
  FidlRequest& set_bulk() {
    request_.information(fuchsia_hardware_usb_request::RequestInfo::WithBulk(
        fuchsia_hardware_usb_request::BulkRequestInfo()));
    return *this;
  }
  FidlRequest& set_isochronous(uint64_t frame_id = 0) {
    request_.information(fuchsia_hardware_usb_request::RequestInfo::WithIsochronous(
        fuchsia_hardware_usb_request::IsochronousRequestInfo().frame_id(frame_id)));
    return *this;
  }
  FidlRequest& set_interrupt() {
    request_.information(fuchsia_hardware_usb_request::RequestInfo::WithInterrupt(
        fuchsia_hardware_usb_request::InterruptRequestInfo()));
    return *this;
  }

  FidlRequest& add_vmo_id(uint64_t vmo_id, size_t size = 0, size_t offset = 0) {
    _length.reset();
    if (!request_.data().has_value()) {
      request_.data().emplace();
    }

    request_.data()->emplace_back().vmo_id(vmo_id).offset(offset).size(size);
    return *this;
  }
  FidlRequest& clear_buffers() {
    _length.reset();
    if (!request_.data().has_value()) {
      return *this;
    }
    for (auto& d : *request_.data()) {
      d.offset(0);
      d.size(0);
    }
    return *this;
  }
  FidlRequest& reset_buffers(const get_mapped_func_t& get_mapped) {
    _length.reset();
    if (!request_.data().has_value()) {
      return *this;
    }
    for (auto& d : *request_.data()) {
      d.offset(0);
      if (!d.vmo_id().has_value()) {
        d.size(0);
        continue;
      }
      auto mapped = ResolveMapped(*d.vmo_id(), get_mapped);
      if (mapped.is_ok()) {
        d.size(mapped->size);
      } else {
        d.size(0);
      }
    }
    return *this;
  }

  // RegionCapacity returns the writable capacity of a BufferRegion from its region offset.
  // When `d.size() > 0`, `d.size()` bounds the region capacity to the configured transfer size.
  // When `d.size() == 0` (such as after `clear_buffers()`), capacity resolves to the backing VMO
  // limit. `CopyTo` expands unpopulated (`d.size() == 0`) regions to this capacity only when
  // writing at local offset 0, and skips them as 0-length at positive offsets.
  size_t RegionCapacity(const fuchsia_hardware_usb_request::BufferRegion& d,
                        const get_mapped_func_t& get_mapped) const {
    if (!d.vmo_id().has_value()) {
      return 0;
    }
    auto mapped = ResolveMapped(*d.vmo_id(), get_mapped);
    if (mapped.is_error()) {
      return 0;
    }
    return RegionCapacity(d, mapped.value());
  }

  // CopyTo: tries to copy `size` bytes from `buffer` to contiguous `request` buffers from
  // `offset`. Returns the number of bytes copied for each buffer.
  //
  // Cache management is the responsibility of the user. See `CachedCopyTo` below for a
  // version of this method that performs cache management on the user's behalf.
  std::vector<size_t> CopyTo(size_t offset, const void* buffer, size_t size,
                             const get_mapped_func_t& get_mapped) {
    if (!request_.data().has_value()) {
      return {};
    }
    std::vector<size_t> cp_sizes(request_.data()->size(), 0);
    if (size == 0 || buffer == nullptr) {
      return cp_sizes;
    }
    size_t end_offset;
    if (__builtin_add_overflow(offset, size, &end_offset)) {
      return cp_sizes;
    }

    const uint8_t* start = static_cast<const uint8_t*>(buffer);
    size_t todo = size;
    size_t cur_offset = offset;
    for (size_t i = 0; i < request_.data()->size(); ++i) {
      auto& d = (*request_.data())[i];
      if (!d.vmo_id().has_value()) {
        continue;
      }
      if (d.size().value_or(0) == 0 && cur_offset > 0) {
        continue;
      }

      auto mapped_res = ResolveMapped(*d.vmo_id(), get_mapped);
      if (mapped_res.is_error()) {
        return cp_sizes;
      }
      const MappedVmo& mapped = mapped_res.value();

      const size_t reg_offset = d.offset().value_or(0);
      const size_t reg_cap = RegionCapacity(d, mapped);
      if (cur_offset >= reg_cap) {
        cur_offset -= reg_cap;
        continue;
      }

      const size_t cp_size = std::min(todo, reg_cap - cur_offset);
      uint8_t* dst_ptr =
          reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(mapped.addr)) + reg_offset + cur_offset;

      std::memcpy(dst_ptr, start, cp_size);
      const size_t written_end = cur_offset + cp_size;
      if (d.size().value_or(0) < written_end) {
        d.size(written_end);
        _length.reset();
      }
      cp_sizes[i] = cp_size;
      start += cp_size;
      todo -= cp_size;

      cur_offset = 0;
      if (todo == 0) {
        break;
      }
    }

    return cp_sizes;
  }

  std::vector<size_t> CopyTo(size_t offset, std::span<const uint8_t> buffer,
                             const get_mapped_func_t& get_mapped) {
    return CopyTo(offset, buffer.data(), buffer.size(), get_mapped);
  }

  // CopyFrom: tries to copy `size` bytes from `request` (starting from `offset`) to `buffer`.
  // Returns the number of bytes copied for each buffer.
  //
  // Cache management is the responsibility of the user. See `CachedCopyFrom` below for a
  // version of this method that performs cache management on the user's behalf.
  std::vector<size_t> CopyFrom(size_t offset, void* buffer, size_t size,
                               const get_mapped_func_t& get_mapped) {
    if (!request_.data().has_value()) {
      return {};
    }
    std::vector<size_t> cp_sizes(request_.data()->size(), 0);
    if (size == 0 || buffer == nullptr) {
      return cp_sizes;
    }
    size_t end_offset;
    if (__builtin_add_overflow(offset, size, &end_offset)) {
      return cp_sizes;
    }

    uint8_t* start = static_cast<uint8_t*>(buffer);
    size_t todo = size;
    size_t cur_offset = offset;
    for (size_t i = 0; i < request_.data()->size(); ++i) {
      const auto& d = (*request_.data())[i];
      if (!d.vmo_id().has_value()) {
        continue;
      }
      const size_t reg_size = d.size().value_or(0);
      if (cur_offset >= reg_size) {
        cur_offset -= reg_size;
        continue;
      }

      auto mapped = ResolveMapped(*d.vmo_id(), get_mapped);
      if (mapped.is_error()) {
        return cp_sizes;
      }

      const size_t reg_offset = d.offset().value_or(0);
      if (reg_offset >= mapped->size) {
        break;
      }
      const size_t avail_cap = mapped->size - reg_offset;
      const uint8_t* src_ptr =
          reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(mapped->addr)) + reg_offset;

      const size_t buffer_size = std::min(reg_size, avail_cap);
      if (cur_offset >= buffer_size) {
        break;
      }

      const size_t cp_size = std::min(todo, buffer_size - cur_offset);
      std::memcpy(start, src_ptr + cur_offset, cp_size);
      cp_sizes[i] = cp_size;
      start += cp_size;
      todo -= cp_size;

      cur_offset = 0;
      if (todo == 0) {
        break;
      }
    }

    return cp_sizes;
  }

  std::vector<size_t> CopyFrom(size_t offset, std::span<uint8_t> buffer,
                               const get_mapped_func_t& get_mapped) {
    return CopyFrom(offset, buffer.data(), buffer.size(), get_mapped);
  }

  // About CacheFlush and CacheFlushInvalidate: CacheFlush or CacheFlush invalidate MUST always be
  // called after data is written to the VMO and before the data is processed on schedule (see
  // comment in endpoint.fidl on `RequestQueue`).
  // CacheFlush should be called for operations where data is to be written out, but not read in
  // and CacheFlushInvalidate should be called for operations where data needs to be read in.
  // CacheFlush and CacheFlushInvalidate flush and invalidate cache for all buffer regions of a
  // request.
  zx_status_t CacheFlushInvalidate(const get_mapped_func_t& get_mapped) {
    return CacheRangeHelper(0, length(), ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE,
                            get_mapped);
  }

  zx_status_t CacheFlushInvalidate(const get_mapped_func_t& get_mapped, size_t offset,
                                   size_t size) {
    return CacheRangeHelper(offset, size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE,
                            get_mapped);
  }

  zx_status_t CacheFlush(const get_mapped_func_t& get_mapped) {
    return CacheRangeHelper(0, length(), ZX_CACHE_FLUSH_DATA, get_mapped);
  }

  zx_status_t CacheFlush(const get_mapped_func_t& get_mapped, size_t offset, size_t size) {
    return CacheRangeHelper(offset, size, ZX_CACHE_FLUSH_DATA, get_mapped);
  }

  // Similar to `CopyTo`, copies `size` bytes from `buffer` to contiguous request buffers starting
  // at `offset`, and flushes the cache for `[offset, offset + size)` after copying.
  //
  // For multi-part writes into a request buffer (such as copying a header followed by payload
  // data), call `CopyTo` for intermediate writes and call `CachedCopyTo` on the final write (or
  // call `CacheFlush` at the end) to avoid flushing cache lines multiple times.
  //
  // For multi-region scatter-gather requests, `CopyTo` expands unpopulated (`d.size() == 0`)
  // regions to capacity only when writing into them at local offset 0. Both `CopyTo` and
  // `CacheFlush` treat unpopulated regions as 0-length when skipping past them at a positive
  // `offset`.
  //
  // Parameters:
  //  * offset: Byte offset into the request buffers to start writing.
  //  * buffer: Source buffer to read data from.
  //  * size: Number of bytes to copy.
  //  * get_mapped: Callback to resolve virtual mapping information for VMO IDs.
  // Returns a vector of byte counts copied to each request buffer on success, or an error status
  // if `CacheFlush` fails, mapping resolution fails, or `offset` is out of bounds
  // (`ZX_ERR_OUT_OF_RANGE`).
  zx::result<std::vector<size_t>> CachedCopyTo(size_t offset, const void* buffer, size_t size,
                                               const get_mapped_func_t& get_mapped) {
    if (!request_.data().has_value()) {
      return zx::ok(std::vector<size_t>{});
    }
    if (size == 0) {
      return zx::ok(std::vector<size_t>(request_.data()->size(), 0));
    }
    SingleEntryMappedCache cache(get_mapped);
    const get_mapped_func_t cached_get_mapped = [&cache](fuchsia_hardware_usb_request::VmoId id) {
      return cache(id);
    };
    auto cp_sizes = CopyTo(offset, buffer, size, cached_get_mapped);
    if (zx_status_t status = CacheFlush(cached_get_mapped, offset, size); status != ZX_OK) {
      FDF_LOG(ERROR, "CacheFlush(): %s", zx_status_get_string(status));
      return zx::error(status);
    }
    return zx::ok(std::move(cp_sizes));
  }

  // Similar to `CopyFrom`, copies `size` bytes from contiguous request buffers starting at
  // `offset` into `buffer`. To ensure cache coherency, this method invalidates the cache before
  // copying.
  //
  // Only the range `[offset, offset + size)` is invalidated.
  //
  // For multi-part reads from a request buffer (such as reading a header followed by payload
  // data), call `CachedCopyFrom` on the first read (or use an explicit `CacheFlushInvalidate`
  // before reading) and use `CopyFrom` for subsequent reads to avoid invalidating cache lines
  // multiple times.
  //
  // Parameters:
  //  * offset: Byte offset into the request buffers to start reading.
  //  * buffer: Destination buffer to write data into.
  //  * size: Number of bytes to copy.
  //  * get_mapped: Callback to resolve virtual mapping information for VMO IDs.
  //
  // Returns a vector of byte counts copied from each request buffer on success, or an error status
  // if `CacheFlushInvalidate` fails, mapping resolution fails, or `offset` is out of bounds
  // (`ZX_ERR_OUT_OF_RANGE`).
  zx::result<std::vector<size_t>> CachedCopyFrom(size_t offset, void* buffer, size_t size,
                                                 const get_mapped_func_t& get_mapped) {
    if (!request_.data().has_value()) {
      return zx::ok(std::vector<size_t>{});
    }
    if (size == 0) {
      return zx::ok(std::vector<size_t>(request_.data()->size(), 0));
    }
    if (offset >= length()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    SingleEntryMappedCache cache(get_mapped);
    const get_mapped_func_t cached_get_mapped = [&cache](fuchsia_hardware_usb_request::VmoId id) {
      return cache(id);
    };
    if (zx_status_t status = CacheFlushInvalidate(cached_get_mapped, offset, size);
        status != ZX_OK) {
      FDF_LOG(ERROR, "CacheFlushInvalidate(): %s", zx_status_get_string(status));
      return zx::error(status);
    }
    return zx::ok(CopyFrom(offset, buffer, size, cached_get_mapped));
  }

  zx::result<std::vector<size_t>> CachedCopyTo(size_t offset, std::span<const uint8_t> buffer,
                                               const get_mapped_func_t& get_mapped) {
    return CachedCopyTo(offset, buffer.data(), buffer.size(), get_mapped);
  }

  zx::result<std::vector<size_t>> CachedCopyFrom(size_t offset, std::span<uint8_t> buffer,
                                                 const get_mapped_func_t& get_mapped) {
    return CachedCopyFrom(offset, buffer.data(), buffer.size(), get_mapped);
  }

  // CacheHelper flushes and invalidates cache for a slice of a specified buffer region.
  zx_status_t CacheHelper(const fuchsia_hardware_usb_request::BufferRegion& buffer,
                          size_t offset_in_region, size_t flush_size, uint32_t options,
                          const get_mapped_func_t& get_mapped) {
    if (flush_size == 0 || buffer.size().value_or(0) == 0 || !buffer.vmo_id().has_value()) {
      return ZX_OK;
    }
    auto mapped = ResolveMapped(*buffer.vmo_id(), get_mapped);
    if (mapped.is_error()) {
      return mapped.error_value();
    }

    const size_t reg_offset = buffer.offset().value_or(0);
    size_t flush_offset;
    size_t flush_end;
    if (__builtin_add_overflow(reg_offset, offset_in_region, &flush_offset) ||
        __builtin_add_overflow(flush_offset, flush_size, &flush_end) || flush_end > mapped->size) {
      return ZX_ERR_OUT_OF_RANGE;
    }

    zx_status_t status =
        zx_cache_flush(reinterpret_cast<void*>(static_cast<uintptr_t>(mapped->addr) + flush_offset),
                       flush_size, options);
    if (status != ZX_OK) {
      return status;
    }
    return ZX_OK;
  }

  // CacheRangeHelper iterates across populated `BufferRegion` segments (`d.size() > 0`) in the
  // request and performs cache maintenance (flushing or invalidation) on the byte slice
  // `[offset, offset + size)`. Ranges starting within `length()` that extend past the end of the
  // populated regions are clamped to the available bytes.
  zx_status_t CacheRangeHelper(size_t offset, size_t size, uint32_t options,
                               const get_mapped_func_t& get_mapped) {
    if (!request_.data().has_value()) {
      return ZX_OK;
    }
    for (const auto& d : *request_.data()) {
      if (d.vmo_id().has_value() && !d.size().has_value()) {
        return ZX_ERR_INVALID_ARGS;
      }
    }
    if (size == 0) {
      return ZX_OK;
    }
    if (offset >= length()) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    zx_status_t ret_status = ZX_OK;
    size_t todo = size;
    size_t cur_offset = offset;
    for (const auto& d : *request_.data()) {
      const size_t reg_size = d.size().value_or(0);
      if (reg_size == 0) {
        continue;
      }
      if (cur_offset >= reg_size) {
        cur_offset -= reg_size;
        continue;
      }
      size_t flush_size = std::min(todo, reg_size - cur_offset);
      zx_status_t status = CacheHelper(d, cur_offset, flush_size, options, get_mapped);
      if (status != ZX_OK) {
        ret_status = status;
      }
      cur_offset = 0;
      todo -= flush_size;
      if (todo == 0) {
        break;
      }
    }
    return ret_status;
  }

  void add_shared_context(std::shared_ptr<void> ctx) {
    if (ctx.use_count() == 0 || FindSharedContextSlot(ctx) != nullptr) {
      return;
    }
    if (!primary_shared_context_.has_ctx()) {
      primary_shared_context_.ctx = std::move(ctx);
      return;
    }
    extra_shared_contexts_.push_back(SharedContextSlot{.ctx = std::move(ctx)});
  }

  // Retains |ctx| for the lifetime of this in-flight request and caches the resolved virtual
  // mapping for |vmo_id| inline alongside |ctx| so cache/copy helpers remain pinned and isolated
  // from VmoId reuse without a second per-request vector allocation.
  void add_shared_vmo_context(uint64_t vmo_id, std::shared_ptr<void> ctx, MappedVmo mapped) {
    ClearMappedVmo(vmo_id);
    if (mapped.addr == 0) {
      add_shared_context(std::move(ctx));
      return;
    }
    const bool has_ctx = ctx.use_count() != 0;
    SharedContextSlot* existing = has_ctx ? FindSharedContextSlot(ctx) : nullptr;
    SharedContextSlot* slot =
        (existing != nullptr && !existing->mapped_vmo.has_value()) ? existing : nullptr;
    if (slot == nullptr) {
      slot = primary_shared_context_.empty() ? &primary_shared_context_
                                             : &extra_shared_contexts_.emplace_back();
      if (has_ctx && existing == nullptr) {
        slot->ctx = std::move(ctx);
      }
    }
    slot->mapped_vmo = SharedMappedVmo{.vmo_id = vmo_id, .mapped = mapped};
  }

  void set_origin_generation(uint64_t generation) { origin_generation_ = generation; }

  uint64_t origin_generation() const { return origin_generation_; }
  fuchsia_hardware_usb_request::Request* operator->() {
    _length.reset();
    return &request_;
  }
  const fuchsia_hardware_usb_request::Request* operator->() const { return &request_; }
  const fuchsia_hardware_usb_request::Request& request() const { return request_; }
  // Ensures any removal of `request` is intentional.
  fuchsia_hardware_usb_request::Request take_request() {
    primary_shared_context_.reset();
    extra_shared_contexts_.clear();
    origin_generation_ = 0;
    _length.reset();
    return std::move(request_);
  }
  // Returns the total length of all data in the request. Saves to a variable for future use.
  size_t length() const {
    if (!_length.has_value()) {
      size_t len = 0;
      if (request_.data().has_value()) {
        for (const auto& d : *request_.data()) {
          size_t next_len;
          if (__builtin_add_overflow(len, d.size().value_or(0), &next_len)) {
            len = std::numeric_limits<size_t>::max();
            break;
          }
          len = next_len;
        }
      }
      _length = len;
    }
    return *_length;
  }

  // Returns the total capacity of all buffers in the request.
  size_t capacity(const get_mapped_func_t& get_mapped) const {
    size_t cap = 0;
    if (!request_.data().has_value()) {
      return 0;
    }
    for (const auto& d : *request_.data()) {
      size_t next_cap;
      if (__builtin_add_overflow(cap, RegionCapacity(d, get_mapped), &next_cap)) {
        return std::numeric_limits<size_t>::max();
      }
      cap = next_cap;
    }
    return cap;
  }

 private:
  class SingleEntryMappedCache {
   public:
    explicit SingleEntryMappedCache(const get_mapped_func_t& underlying)
        : underlying_(underlying) {}

    SingleEntryMappedCache(const SingleEntryMappedCache&) = delete;
    SingleEntryMappedCache& operator=(const SingleEntryMappedCache&) = delete;
    SingleEntryMappedCache(SingleEntryMappedCache&&) = delete;
    SingleEntryMappedCache& operator=(SingleEntryMappedCache&&) = delete;

    // Returns a non-owning view of the cached mapping: |cached_mapped_| holds the owner, so the
    // view stays valid until this cache is destroyed or looks up a different VMO ID. Callers
    // (CachedCopyTo() and CachedCopyFrom()) finish with each view before the next lookup, and the
    // cache outlives the whole call, so this avoids a refcount round trip per lookup.
    zx::result<MappedVmo> operator()(fuchsia_hardware_usb_request::VmoId id) {
      if (!cached_vmo_id_.has_value() || *cached_vmo_id_ != id) {
        cached_vmo_id_ = id;
        cached_mapped_ = underlying_(id);
      }
      if (cached_mapped_.is_error()) {
        return zx::error(cached_mapped_.error_value());
      }
      return zx::ok(MappedVmo{.addr = cached_mapped_->addr, .size = cached_mapped_->size});
    }

   private:
    const get_mapped_func_t& underlying_;
    std::optional<fuchsia_hardware_usb_request::VmoId> cached_vmo_id_;
    zx::result<MappedVmo> cached_mapped_ = zx::error(ZX_ERR_BAD_STATE);
  };

  zx::result<MappedVmo> ResolveMapped(uint64_t vmo_id, const get_mapped_func_t& get_mapped) const {
    if (primary_shared_context_.has_mapped_vmo(vmo_id)) {
      return zx::ok(primary_shared_context_.mapped_vmo->mapped);
    }
    for (const auto& entry : extra_shared_contexts_) {
      if (entry.has_mapped_vmo(vmo_id)) {
        return zx::ok(entry.mapped_vmo->mapped);
      }
    }
    return get_mapped(vmo_id);
  }

  size_t RegionCapacity(const fuchsia_hardware_usb_request::BufferRegion& d,
                        const MappedVmo& mapped) const {
    const size_t reg_offset = d.offset().value_or(0);
    if (reg_offset >= mapped.size) {
      return 0;
    }
    const size_t vmo_avail = mapped.size - reg_offset;
    if (d.size().has_value() && d.size().value() > 0) {
      return std::min(d.size().value(), vmo_avail);
    }
    return vmo_avail;
  }

  struct SharedMappedVmo {
    uint64_t vmo_id;
    MappedVmo mapped;
  };
  struct SharedContextSlot {
    std::shared_ptr<void> ctx;
    std::optional<SharedMappedVmo> mapped_vmo;

    bool has_ctx() const { return ctx.use_count() != 0; }
    bool empty() const { return !has_ctx() && !mapped_vmo.has_value(); }
    bool has_mapped_vmo(uint64_t id) const {
      return mapped_vmo.has_value() && mapped_vmo->vmo_id == id;
    }
    void clear_mapped_vmo(uint64_t id) {
      if (mapped_vmo.has_value() && mapped_vmo->vmo_id == id) {
        mapped_vmo.reset();
      }
    }
    void reset() {
      ctx.reset();
      mapped_vmo.reset();
    }
  };

  static bool SameControlBlock(const std::shared_ptr<void>& a, const std::shared_ptr<void>& b) {
    return !a.owner_before(b) && !b.owner_before(a);
  }

  SharedContextSlot* FindSharedContextSlot(const std::shared_ptr<void>& ctx) {
    if (primary_shared_context_.has_ctx() && SameControlBlock(primary_shared_context_.ctx, ctx)) {
      return &primary_shared_context_;
    }
    for (auto& existing : extra_shared_contexts_) {
      if (existing.has_ctx() && SameControlBlock(existing.ctx, ctx)) {
        return &existing;
      }
    }
    return nullptr;
  }

  void ClearMappedVmo(uint64_t vmo_id) {
    primary_shared_context_.clear_mapped_vmo(vmo_id);
    for (auto& entry : extra_shared_contexts_) {
      entry.clear_mapped_vmo(vmo_id);
    }
    std::erase_if(extra_shared_contexts_,
                  [](const SharedContextSlot& entry) { return entry.empty(); });
  }

  // request_: FIDL request object.
  fuchsia_hardware_usb_request::Request request_;

  // _length: Total length saved so calculation doesn't have to be done multiple times.
  mutable std::optional<size_t> _length = std::nullopt;

  // primary_shared_context_ + extra_shared_contexts_: Reference-counted external objects (such as
  // registered VMOs) and their request-scoped virtual mappings. The first slot is stored inline
  // to avoid heap allocations on common single-VMO transfers.
  SharedContextSlot primary_shared_context_;
  std::vector<SharedContextSlot> extra_shared_contexts_;

  // origin_generation_: Monotonic EndpointServer binding generation that accepted this request
  // (0 if constructed outside QueueRequests), so delayed completions or get_iter calls from a
  // retired binding are dropped after Disconnect/OnUnbound + TryConnect.
  uint64_t origin_generation_ = ScopedOrigin::Current();
};

// FidlRequestPool: pool of FidlRequests.
class FidlRequestPool {
 public:
  // Add: called when adding a new request to the pool.
  void Add(FidlRequest&& request) __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    size_++;
    PutLocked(std::move(request));
  }

  // Remove: called when removing a request from the pool.
  std::optional<FidlRequest> Remove() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    auto req = GetLocked();
    if (req.has_value()) {
      size_--;
    }
    return req;
  }

  std::optional<FidlRequest> Get() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return GetLocked();
  }

  // Put: called when a request (originally obtained from `get`) is returned to the pool.
  void Put(FidlRequest&& request) __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    PutLocked(std::move(request));
  }

  bool Full() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return free_reqs_.size() == size_;
  }

  bool Empty() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return free_reqs_.empty();
  }

  size_t GetInFlightCount() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return size_ - free_reqs_.size();
  }

  size_t GetTotalCount() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return size_;
  }

  std::pair<size_t, size_t> GetPoolCounts() __TA_EXCLUDES(mutex_) {
    std::scoped_lock _(mutex_);
    return {size_ - free_reqs_.size(), size_};
  }

 private:
  std::optional<FidlRequest> GetLocked() __TA_REQUIRES(mutex_) {
    if (free_reqs_.empty()) {
      return std::nullopt;
    }

    auto req = std::move(free_reqs_.front());
    free_reqs_.pop();
    return std::move(req);
  }

  void PutLocked(FidlRequest&& request) __TA_REQUIRES(mutex_) {
    free_reqs_.emplace(std::move(request));
    ZX_DEBUG_ASSERT(free_reqs_.size() <= size_);
  }

  std::mutex mutex_;
  std::queue<FidlRequest> free_reqs_ __TA_GUARDED(mutex_);
  uint32_t size_ __TA_GUARDED(mutex_) = 0;
};

}  // namespace usb::internal

#endif  // SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_INTERNAL_REQUEST_FIDL_H_
