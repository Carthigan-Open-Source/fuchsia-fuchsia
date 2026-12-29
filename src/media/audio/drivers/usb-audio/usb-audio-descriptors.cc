// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-audio-descriptors.h"

#include <lib/fit/defer.h>
#include <zircon/status.h>

#include <utility>

#include <fbl/alloc_checker.h>
#include <pretty/hexdump.h>

#include "debug-logging.h"

namespace audio {
namespace usb {

zx::result<fbl::RefPtr<DescriptorListMemory>> DescriptorListMemory::Create(
    fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb) {
  ZX_DEBUG_ASSERT(usb.is_valid());

  fbl::AllocChecker ac;
  auto ret = fbl::AdoptRef(new (&ac) DescriptorListMemory());
  if (!ac.check()) {
    GLOBAL_LOG(ERROR, "Failed to allocate descriptor list memory!");
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  const fidl::WireResult result = fidl::WireCall(usb)->GetDescriptors();
  if (!result.ok()) {
    GLOBAL_LOG(ERROR, "GetDescriptors FIDL call failed: %s", result.FormatDescription().c_str());
    return zx::error(result.status());
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    const zx_status_t status = err == ZX_OK ? ZX_ERR_INTERNAL : err;
    GLOBAL_LOG(ERROR, "GetDescriptors returned error: %s", zx_status_get_string(status));
    return zx::error(status);
  }

  const fidl::VectorView<uint8_t>& descriptors = result->value()->descriptors;
  ret->data_.assign(descriptors.begin(), descriptors.end());

  if (zxlog_level_enabled(TRACE)) {
    GLOBAL_LOG(TRACE, "Descriptor List is %zu bytes long", ret->size());
    hexdump8_ex(ret->data(), ret->size(), 0u);
  }

  return zx::ok(std::move(ret));
}

DescriptorListMemory::Iterator::Iterator(fbl::RefPtr<DescriptorListMemory> mem)
    : mem_(std::move(mem)) {
  ZX_DEBUG_ASSERT(mem_ != nullptr);
  // Make sure our offset is valid, or go ahead and invalidate it right from
  // the start.
  ValidateOffset();
}

bool DescriptorListMemory::Iterator::Next() {
  auto h = hdr();

  // Have we already run out of headers?
  if (h == nullptr) {
    return false;
  }

  // Advance to the next header, then validate our offset.  Note that there is
  // no overflow check here.  If we overflow a 64 bit size_t, the implication
  // is that we are holding a USB descriptor list in RAM whose size is within
  // 256 bytes of our entire 64 bit address space.  This really should be
  // impossible, so we don't bother to check.
  offset_ += h->b_length;
  return ValidateOffset();
}

bool DescriptorListMemory::Iterator::ValidateOffset() {
  ZX_DEBUG_ASSERT(offset_ <= mem_->size());
  size_t space = mem_->size() - offset_;

  if (!space) {
    return false;
  }

  // If anything goes wrong from here on out, make sure to invalidate our offset.
  auto cleanup = fit::defer([this] { offset_ = mem_->size(); });

  if (space < sizeof(usb_descriptor_header_t)) {
    GLOBAL_LOG(WARNING,
               "Insufficient space at offset %zu to contain even the most basic USB descriptor "
               "(space needed %zu, space left %zu)",
               offset_, sizeof(usb_descriptor_header_t), space);
    return false;
  }

  auto tmp = reinterpret_cast<uintptr_t>(mem_->data());
  auto h = reinterpret_cast<const usb_descriptor_header_t*>(tmp + offset_);
  if (h->b_length > space) {
    GLOBAL_LOG(WARNING,
               "Malformed USB descriptor header (type %u) at offset %zu.  "
               "Header indicates that it is %u bytes long, but there %zu bytes remaining",
               h->b_descriptor_type, offset_, h->b_length, space);
    return false;
  }

  GLOBAL_LOG(TRACE, "Found Descriptor [type 0x%02x, len 0x%02x] at offset 0x%zx/0x%zx",
             h->b_descriptor_type, h->b_length, offset_, mem_->size());

  cleanup.cancel();
  return true;
}

}  // namespace usb
}  // namespace audio
