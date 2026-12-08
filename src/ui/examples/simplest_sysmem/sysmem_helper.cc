// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.
#include "src/ui/examples/simplest_sysmem/sysmem_helper.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/eventpair.h>
#include <lib/zx/vmar.h>
#include <lib/zx/vmo.h>

namespace sysmem_helper {

BufferCollectionImportExportTokens BufferCollectionImportExportTokens::New() {
  BufferCollectionImportExportTokens ref_pair;
  zx_status_t status =
      zx::eventpair::create(0, &ref_pair.export_token.value(), &ref_pair.import_token.value());
  FX_CHECK(status == ZX_OK);
  return ref_pair;
}

BufferCollectionConstraints CreateDefaultConstraints(BufferConstraint buffer_constraint) {
  BufferCollectionConstraints constraints;

  fuchsia_sysmem2::BufferMemoryConstraints mem_constraints;
  mem_constraints.cpu_domain_supported(true);
  mem_constraints.ram_domain_supported(true);
  constraints.buffer_memory_constraints(std::move(mem_constraints));

  fuchsia_sysmem2::BufferUsage usage;
  usage.cpu(fuchsia_sysmem2::kCpuUsageReadOften | fuchsia_sysmem2::kCpuUsageWriteOften);
  constraints.usage(std::move(usage));
  constraints.min_buffer_count(buffer_constraint.buffer_count);

  fuchsia_sysmem2::ImageFormatConstraints image_constraints;
  image_constraints.color_spaces({{fuchsia_images2::ColorSpace::kSrgb}});
  image_constraints.pixel_format(buffer_constraint.pixel_format_type);
  image_constraints.pixel_format_modifier(fuchsia_images2::PixelFormatModifier::kLinear);

  image_constraints.required_min_size(
      fuchsia_math::SizeU(buffer_constraint.image_width, buffer_constraint.image_height));
  image_constraints.required_max_size(
      fuchsia_math::SizeU(buffer_constraint.image_width, buffer_constraint.image_height));
  image_constraints.bytes_per_row_divisor(buffer_constraint.bytes_per_pixel);
  constraints.image_format_constraints().emplace().push_back(std::move(image_constraints));

  return constraints;
}

void MapHostPointer(const BufferCollectionInfo& collection_info, uint32_t vmo_idx,
                    std::function<void(uint8_t*, uint64_t)> callback) {
  // If the vmo idx is out of bounds pass in a nullptr and 0 bytes back to the caller.
  if (!collection_info.buffers().has_value() || vmo_idx >= collection_info.buffers()->size()) {
    callback(nullptr, 0);
    return;
  }

  FX_CHECK(collection_info.buffers()->at(vmo_idx).vmo().has_value());
  const zx::vmo& vmo = collection_info.buffers()->at(vmo_idx).vmo().value();
  FX_CHECK(collection_info.settings().has_value());
  FX_CHECK(collection_info.settings()->buffer_settings().has_value());
  FX_CHECK(collection_info.settings()->buffer_settings()->size_bytes().has_value());
  auto vmo_bytes = collection_info.settings()->buffer_settings()->size_bytes().value();
  FX_DCHECK(vmo_bytes > 0);

  uint8_t* vmo_host = nullptr;
  zx_status_t status = zx::vmar::root_self()->map(
      ZX_VM_PERM_WRITE | ZX_VM_PERM_READ, /*vmar_offset*/ 0, vmo, /*vmo_offset*/ 0, vmo_bytes,
      reinterpret_cast<uintptr_t*>(&vmo_host));
  FX_DCHECK(status == ZX_OK);

  // Flush the cache before reading back from host VMO.
  status = zx_cache_flush(vmo_host, vmo_bytes, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  FX_DCHECK(status == ZX_OK);

  callback(vmo_host, vmo_bytes);

  // Flush the cache after writing to host VMO.
  status = zx_cache_flush(vmo_host, vmo_bytes, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  FX_DCHECK(status == ZX_OK);

  // Unmap the pointer.
  uintptr_t address = reinterpret_cast<uintptr_t>(vmo_host);
  status = zx::vmar::root_self()->unmap(address, vmo_bytes);
  FX_DCHECK(status == ZX_OK);
}
}  // namespace sysmem_helper
