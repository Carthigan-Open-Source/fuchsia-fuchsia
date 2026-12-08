// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_SYSMEM_HELPER_H_
#define SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_SYSMEM_HELPER_H_

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>

#include <cstdint>
#include <functional>

namespace sysmem_helper {

using fuchsia_ui_composition::BufferCollectionExportToken;
using fuchsia_ui_composition::BufferCollectionImportToken;

using fuchsia_images2::PixelFormat;
using fuchsia_sysmem2::BufferCollectionConstraints;
using fuchsia_sysmem2::BufferCollectionInfo;

// Convenience function which allows clients to easily create a valid |BufferCollectionExportToken|
// |BufferCollectionImportToken| pair for use between Allocator and Flatland.
struct BufferCollectionImportExportTokens {
  static BufferCollectionImportExportTokens New();

  BufferCollectionExportToken export_token;
  BufferCollectionImportToken import_token;
};

struct BufferConstraint {
  uint32_t buffer_count;
  uint32_t image_width;
  uint32_t image_height;
  uint32_t bytes_per_pixel;
  PixelFormat pixel_format_type;
};

// Create default constraints used to allocate a sysmem buffer.
BufferCollectionConstraints CreateDefaultConstraints(BufferConstraint buffer_constraint);

// Maps the VMO at `vmo_idx` in `collection_info` and invokes `callback` with the mapped pointer
// and its size in bytes.
//
// Preconditions and behavior:
// - `callback` must be non-empty.
// - The mapped pointer is valid only during `callback` (it is unmapped on return).
// - If `collection_info.buffers()` is unset or `vmo_idx` is out of bounds, invokes
//   `callback(nullptr, 0)` without mapping.
// - Otherwise, `buffers()[vmo_idx].vmo()` and `settings().buffer_settings().size_bytes()` must be
//   set, with `size_bytes` non-zero (checked via `FX_CHECK`/`FX_DCHECK`).
void MapHostPointer(const BufferCollectionInfo& collection_info, uint32_t vmo_idx,
                    std::function<void(uint8_t*, uint64_t)> callback);

}  // namespace sysmem_helper
#endif  // SRC_UI_EXAMPLES_SIMPLEST_SYSMEM_SYSMEM_HELPER_H_
