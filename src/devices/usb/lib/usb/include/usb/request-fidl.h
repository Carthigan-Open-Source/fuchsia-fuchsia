// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_REQUEST_FIDL_H_
#define SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_REQUEST_FIDL_H_

#include <lib/io-buffer/phys-iter.h>

#include "src/devices/usb/lib/usb/include/usb/internal/request-fidl.h"

namespace usb {

// Exposed to header users.
using internal::EndpointType;
using internal::MappedVmo;

using FidlRequest = internal::FidlRequest<io_buffer::PhysIter>;
using FidlRequestPool = internal::FidlRequestPool<FidlRequest>;

// Template specialization for internal::FidlRequest<io_buffer::PhysIter>.
// TODO(https://fxbug.dev/583939366): Return zx::result<io_buffer::PhysIter> instead of asserting.
template <>
inline io_buffer::PhysIter FidlRequest::phys_iter(size_t idx, size_t max_length) const {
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
  phys_iter_buffer_t buf = {.phys = pinned.page_list,
                            .phys_count = pinned.phys_count,
                            .length = static_cast<size_t>(length),
                            .vmo_offset = offset,
                            .sg_list = nullptr,
                            .sg_count = 0};
  return io_buffer::PhysIter(buf, max_length);
}

}  // namespace usb

#endif  // SRC_DEVICES_USB_LIB_USB_INCLUDE_USB_REQUEST_FIDL_H_
