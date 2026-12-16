// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "lib/elfldltl/vmar-loader.h"

#include <lib/zx/vmar.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <charconv>
#include <span>

namespace {

constexpr std::string_view kVmoNameUnknown = "<unknown ELF file>";

constexpr std::string_view kVmoNamePrefixData = "data";
constexpr std::string_view kVmoNamePrefixBss = "bss";

template <const std::string_view& Prefix>
void SetVmoName(zx::unowned_vmo vmo, std::string_view base_name, size_t n) {
  // The worst case "dataffffffffffffffff:" (21) fits in ZX_MAX_NAME_LEN (32).
  static_assert(Prefix.size() + (sizeof(n) * 2) + 1 < ZX_MAX_NAME_LEN);

  std::array<char, ZX_MAX_NAME_LEN> buffer{};
  std::span vmo_name(buffer);

  // First, "data" or "bss".
  std::span avail = vmo_name.subspan(Prefix.copy(vmo_name.data(), vmo_name.size()));

  // Then the ordinal in hex (almost surely just one digit, but who knows).
  auto [ptr, ec] = std::to_chars(avail.data(), avail.data() + avail.size(), n, 16);
  ZX_DEBUG_ASSERT(ec == std::errc{});
  avail = avail.subspan(static_cast<size_t>(ptr - avail.data()));

  // Then `:`.
  avail.front() = ':';
  avail = avail.subspan(1);

  // Finally append the original VMO name, however much fits.
  base_name.copy(avail.data(), avail.size());

  vmo->set_property(ZX_PROP_NAME, vmo_name.data(), vmo_name.size());
}

}  // namespace

namespace elfldltl {

VmarLoader::VmoName VmarLoader::GetVmoName(zx::unowned_vmo vmo) {
  ZX_DEBUG_ASSERT(vmo->is_valid());
  VmarLoader::VmoName base_vmo_name{};
  zx_status_t status = vmo->get_property(ZX_PROP_NAME, base_vmo_name.data(), base_vmo_name.size());

  if (status != ZX_OK || base_vmo_name.front() == '\0') {
    kVmoNameUnknown.copy(base_vmo_name.data(), base_vmo_name.size());
  }

  return base_vmo_name;
}

zx_status_t VmarLoader::AllocateVmar(size_t vaddr_start, size_t vaddr_size,
                                     std::optional<size_t> vmar_offset) {
  ZX_DEBUG_ASSERT_MSG(!load_image_vmar_, "AllocateVmar called twice");
  ZX_DEBUG_ASSERT(vmar_->is_valid());
  zx_vaddr_t child_addr;
  constexpr zx_vm_option_t kFlags =
      ZX_VM_CAN_MAP_READ | ZX_VM_CAN_MAP_WRITE | ZX_VM_CAN_MAP_EXECUTE | ZX_VM_CAN_MAP_SPECIFIC;
  zx_status_t status =
      vmar_->allocate(kFlags | (vmar_offset ? ZX_VM_SPECIFIC : 0), vmar_offset.value_or(0),
                      vaddr_size, &load_image_vmar_, &child_addr);

  if (status == ZX_OK) {
    // Convert the absolute address of the child VMAR to the load bias relative
    // to the link-time vaddr.
    load_bias_ = child_addr - vaddr_start;
  }

  return status;
}

// This has both explicit instantiations below.
template <bool ZeroInVmo>
zx_status_t VmarLoader::MapWritable(uintptr_t vmar_offset, zx::unowned_vmo vmo, bool copy_vmo,
                                    std::string_view base_name, uint64_t vmo_offset, size_t size,
                                    size_t& num_data_segments) {
  if constexpr (!ZeroInVmo) {
    ZX_DEBUG_ASSERT((size & (page_size() - 1)) == 0);
  }
  ZX_DEBUG_ASSERT(vmo->is_valid());

  zx::vmo writable_vmo;
  zx::unowned_vmo map_vmo;
  if (copy_vmo) {
    zx_status_t status =
        vmo->create_child(ZX_VMO_CHILD_SNAPSHOT_AT_LEAST_ON_WRITE, vmo_offset, size, &writable_vmo);
    if (status != ZX_OK) [[unlikely]] {
      return status;
    }
    map_vmo = writable_vmo.borrow();
  } else {
    map_vmo = vmo->borrow();
  }

  // If the size is not page-aligned, zero the last page beyond the size.
  if constexpr (ZeroInVmo) {
    const size_t subpage_size = size & (page_size() - 1);
    if (subpage_size > 0) {
      const size_t zero_offset = size;
      const size_t zero_size = page_size() - subpage_size;
      zx_status_t status = map_vmo->op_range(ZX_VMO_OP_ZERO, zero_offset, zero_size, nullptr, 0);
      if (status != ZX_OK) [[unlikely]] {
        return status;
      }
    }
  }

  SetVmoName<kVmoNamePrefixData>(map_vmo->borrow(), base_name, num_data_segments++);

  return Map(vmar_offset, kMapWritable, map_vmo->borrow(), 0, size);
}

// Explicitly instantiate both flavors.

template zx_status_t VmarLoader::MapWritable<false>(  //
    uintptr_t vmar_offset, zx::unowned_vmo vmo, bool copy_vmo, std::string_view base_name,
    uint64_t vmo_offset, size_t size, size_t& num_data_segments);

template zx_status_t VmarLoader::MapWritable<true>(  //
    uintptr_t vmar_offset, zx::unowned_vmo vmo, bool copy_vmo, std::string_view base_name,
    uint64_t vmo_offset, size_t size, size_t& num_data_segments);

zx_status_t VmarLoader::MapZeroFill(uintptr_t vmar_offset, std::string_view base_name, size_t size,
                                    size_t& num_zero_segments) {
  zx::vmo vmo;
  zx_status_t status = zx::vmo::create(size, 0, &vmo);
  if (status != ZX_OK) [[unlikely]] {
    return status;
  }

  SetVmoName<kVmoNamePrefixBss>(vmo.borrow(), base_name, num_zero_segments++);

  return Map(vmar_offset, kMapWritable, vmo.borrow(), 0, size);
}

}  // namespace elfldltl
