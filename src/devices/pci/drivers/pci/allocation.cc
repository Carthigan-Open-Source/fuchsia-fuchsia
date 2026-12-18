// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/pci/drivers/pci/allocation.h"

#include <err.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/zx/resource.h>
#include <lib/zx/result.h>
#include <lib/zx/vmo.h>
#include <zircon/rights.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/syscalls/resource.h>

#include <cassert>
#include <cstring>
#include <memory>
#include <optional>

#include <fbl/algorithm.h>

namespace pci {

zx::result<zx::vmo> PciAllocation::CreateVmo(size_t length) const {
  if (length == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (length > size()) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  if (!resource().is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }

  zx::vmo vmo;
  const size_t rounded_size = fbl::round_up<size_t>(length, zx_system_get_page_size());
  zx_status_t status = zx::vmo::create_physical(resource(), base(), rounded_size, &vmo);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  return zx::ok(std::move(vmo));
}

zx::result<zx::resource> PciAllocation::CreateResource() const {
  if (!resource_.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  zx::resource resource;
  // A BAR allocation will already be sized to the BAR, so we can simply
  // duplicate the resource rather than creating a sub-resource.
  zx_status_t status = resource_.duplicate(ZX_RIGHT_SAME_RIGHTS, &resource);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok(std::move(resource));
}

zx::result<std::unique_ptr<PciAllocation>> PciRootAllocator::Allocate(
    std::optional<zx_paddr_t> base, size_t size) {
  zx_paddr_t in_base = (base) ? *base : 0;
  const bool low = window_type_ == WindowType::kMmio32;
  fidl::WireResult result = root_->GetAddressSpace(in_base, size, type(), low);
  zx_status_t status = ZX_OK;
  if (!result.ok()) {
    status = result.status();
  } else if (result->is_error()) {
    status = result->error_value();
  }
  if (status != ZX_OK) {
    std::string_view window_name;
    switch (window_type_) {
      case WindowType::kIo:
        window_name = "io";
        break;
      case WindowType::kMmio32:
        window_name = "mmio32";
        break;
      case WindowType::kMmio64:
        window_name = "mmio64";
        break;
    }
    // This error may not be fatal, the Device probe/allocation methods will know for sure.
    fdf::debug("failed to allocate {} [{:#8x}, {:#8x}) from root: {}", window_name, in_base,
               in_base + size, zx_status_get_string(status));
    return zx::error(status);
  }

  zx_info_resource_t resource_info;
  status = result->value()->resource.get_info(ZX_INFO_RESOURCE, &resource_info,
                                              sizeof(resource_info), nullptr, nullptr);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  fuchsia_hardware_pci_root::AddressSpace elevation_type =
      (resource_info.kind == ZX_RSRC_KIND_MMIO) ? fuchsia_hardware_pci_root::AddressSpace::kMemory
                                                : fuchsia_hardware_pci_root::AddressSpace::kIo;

  auto allocation = std::unique_ptr<PciAllocation>(
      new PciRootAllocation(elevation_type, std::move(result->value()->resource),
                            std::move(result->value()->token), result->value()->base, size));
  return zx::ok(std::move(allocation));
}

zx::result<std::unique_ptr<PciAllocation>> PciRegionAllocator::Allocate(
    std::optional<zx_paddr_t> base, size_t size) {
  if (!parent_alloc_) {
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  if (size == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  RegionAllocator::Region::UPtr region_uptr;
  zx_status_t status = ZX_OK;
  // Only use base if it is non-zero. RegionAllocator's interface is overloaded so we have
  // to call it differently.
  // Due to how GetRegion is overloaded we need to use a different parameter set
  // if we'd like to request a specific base address. If no base address is
  // specified then we'll take anything as long as the returned region is
  // naturally aligned to the block's size.
  if (base) {
    status = allocator_.GetRegion({.base = base.value(), .size = size}, region_uptr);
  } else {
    status = allocator_.GetRegion(/*size=*/size, /* alignment=*/size, /*out_region=*/region_uptr);
  }

  if (status != ZX_OK) {
    return zx::error(status);
  }

  if (!parent_alloc_->resource().is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  zx::resource out_resource = {};
  // TODO(https://fxbug.dev/42108122): When the resource subset CL lands, make this a smaller
  // resource.
  status = parent_alloc_->resource().duplicate(ZX_DEFAULT_RESOURCE_RIGHTS, &out_resource);
  if (status != ZX_OK) {
    return zx::error(status);
  }

  fdf::trace("bridge: assigned [{:#x}, {:#x}) downstream", region_uptr->base,
             region_uptr->base + size);

  auto allocation = std::unique_ptr<PciAllocation>(
      new PciRegionAllocation(type(), std::move(out_resource), std::move(region_uptr)));
  return zx::ok(std::move(allocation));
}

zx_status_t PciRegionAllocator::SetParentAllocation(std::unique_ptr<PciAllocation> alloc) {
  ZX_DEBUG_ASSERT(!parent_alloc_);

  parent_alloc_ = std::move(alloc);
  auto base = parent_alloc_->base();
  auto size = parent_alloc_->size();
  return allocator_.AddRegion({.base = base, .size = size});
}

}  // namespace pci
