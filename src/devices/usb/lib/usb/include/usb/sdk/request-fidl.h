// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_SDK_REQUEST_FIDL_H_
#define SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_SDK_REQUEST_FIDL_H_

#include <lib/dma-buffer/phys-iter.h>

#include "src/devices/usb/lib/usb/include/usb/internal/request-fidl.h"

namespace usb {

// Exposed to header users.
using internal::EndpointType;
using internal::MappedVmo;

using FidlRequest = internal::FidlRequest<dma_buffer::PhysIter>;
using FidlRequestPool = internal::FidlRequestPool<FidlRequest>;

// Template specialization for internal::FidlRequest<dma_buffer::PhysIter>.
// TODO(https://fxbug.dev/583939366): Return zx::result<dma_buffer::PhysIter> instead of asserting.
template <>
inline dma_buffer::PhysIter FidlRequest::phys_iter(size_t idx, size_t max_length) const {
  const auto& region = request_.data()->at(idx);
  ZX_ASSERT(region.size().has_value());
  const auto pinned_it = pinned_vmos_.find(idx);
  ZX_ASSERT(pinned_it != pinned_vmos_.end());
  const auto& pinned = pinned_it->second;
  const uint64_t length = region.size().value();
  const uint64_t offset = region.offset().value_or(0);
  // phys_iter is only called for Buffer::Tag::kData via PhysMap pinned_vmos_.
  // PhysMap pins page-aligned physical pages for [0, pinned.mapped.size) within a single page
  // (kMaxTransferSize < kPageSize); enforce bounds before applying the sub-page vmo_offset.
  ZX_ASSERT(offset < kPageSize);
  ZX_ASSERT(offset <= pinned.mapped.size);
  ZX_ASSERT(length <= pinned.mapped.size - offset);
  return dma_buffer::PhysIter{
      pinned.page_list, pinned.phys_count, offset, static_cast<size_t>(length), max_length,
      /*merge=*/true};
}

}  // namespace usb

#endif  // SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_SDK_REQUEST_FIDL_H_
