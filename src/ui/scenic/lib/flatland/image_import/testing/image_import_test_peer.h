// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: ../DESIGN.md. A change that contradicts a rule there amends the rule
// in the same CL, with the reason (../DESIGN.md#changing).

#ifndef SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORT_TEST_PEER_H_
#define SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORT_TEST_PEER_H_

#include <fidl/fuchsia.hardware.display.types/cpp/wire.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <zircon/assert.h>

#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"
#include "src/ui/scenic/lib/flatland/image_import/imported_image.h"

namespace flatland {

// Test-only friend granting unit tests and fakes direct access to
// `ImportedImage` and `ImportedCollection` internals (../DESIGN.md#ownership).
class ImageImportTestPeer {
 public:
  static void SetCollection(ImportedImage& image, std::shared_ptr<ImportedCollection> collection) {
    image.collection_ = std::move(collection);
  }

  static void SetWord(ImportedImage& image, ImportWord word) {
    image.word_.store(ImportWord::ToBits(word), std::memory_order_release);
  }

  static void SetFrameStamp(ImportedImage& image, uint64_t stamp) {
    image.frame_stamp_.store(stamp, std::memory_order_relaxed);
  }

  static void SetReadyGpuImage(ImportedImage& image,
                               std::unique_ptr<ImportedImage::GpuImage> gpu_image,
                               std::optional<ImportState> display_state = std::nullopt) {
    image.gpu_image_ = std::move(gpu_image);
    image.on_failure_ = nullptr;
    image.reply_dispatcher_.reset();
    ImportWord next = image.word();
    if (display_state.has_value()) {
      next.display = *display_state;
    }
    next.gpu = ImportState::kReady;
    next.allocated = true;
    SetWord(image, next);
  }

  static void SetGpuFailed(ImportedImage& image,
                           ImportImageError error = ImportImageError::kGpuImportFailed,
                           std::optional<ImportState> display_state = std::nullopt) {
    image.gpu_image_.reset();
    image.gpu_error_ = error;
    image.on_failure_ = nullptr;
    image.reply_dispatcher_.reset();
    ImportWord next = image.word();
    if (display_state.has_value()) {
      next.display = *display_state;
    }
    next.gpu = ImportState::kFailed;
    SetWord(image, next);
  }

  static void AddPendingEntry(ImportedImage& image, PendingEntry entry) {
    image.pending_.push_back(std::move(entry));
  }

  static void ClearForDestruction(ImportedImage& image) {
    image.gpu_image_.reset();
    image.pending_.clear();
    image.on_failure_ = nullptr;
    image.reply_dispatcher_.reset();
    SetWord(image, ImportWord{
                       .display = ImportState::kReleased,
                       .gpu = ImportState::kReleased,
                       .released = true,
                       .allocated = image.word().allocated,
                   });
  }

  static uintptr_t WordAddress(const ImportedImage& image) {
    return reinterpret_cast<uintptr_t>(&image.word_);
  }

  static uintptr_t FrameStampAddress(const ImportedImage& image) {
    return reinterpret_cast<uintptr_t>(&image.frame_stamp_);
  }

  static uintptr_t PolicyAddress(const ImportedImage& image) {
    return reinterpret_cast<uintptr_t>(&image.policy_);
  }

  static uintptr_t LastColdFieldEndAddress(const ImportedImage& image) {
    return reinterpret_cast<uintptr_t>(&image.gpu_omission_logged_) +
           sizeof(image.gpu_omission_logged_);
  }

  // Sets `collection`'s state for unit tests. Allocated states (`kDisplayCapable` and `kGpuOnly`)
  // populate `image_constraints_` with minimal 1x1, 1-buffer placeholder constraints solely so
  // `per_buffer_bytes()` is valid; this helper is not intended for `ValidateImageForCollection()`.
  static void SetCollectionState(
      ImportedCollection& collection, ImportedCollection::State state,
      uint32_t tiling_type = fuchsia_hardware_display_types::wire::kImageTilingTypeLinear,
      uint64_t per_buffer_bytes = 4096,
      fuchsia_images2::PixelFormat pixel_format = fuchsia_images2::PixelFormat::kB8G8R8A8) {
    collection.tiling_type_ = tiling_type;
    if (state == ImportedCollection::State::kDisplayCapable ||
        state == ImportedCollection::State::kGpuOnly) {
      ZX_ASSERT(per_buffer_bytes > 0);
      fuchsia_sysmem2::BufferCollectionInfo info;
      info.buffers() = std::vector<fuchsia_sysmem2::VmoBuffer>(1);
      fuchsia_sysmem2::BufferMemorySettings buffer_settings;
      buffer_settings.size_bytes() = per_buffer_bytes;
      buffer_settings.raw_vmo_size() = per_buffer_bytes;
      fuchsia_sysmem2::ImageFormatConstraints image_constraints;
      image_constraints.pixel_format() = pixel_format;
      image_constraints.pixel_format_modifier() = fuchsia_images2::PixelFormatModifier::kLinear;
      image_constraints.min_size() = fuchsia_math::SizeU(1, 1);
      image_constraints.max_size() = fuchsia_math::SizeU(1, 1);
      image_constraints.size_alignment() = fuchsia_math::SizeU(1, 1);
      image_constraints.max_width_times_height() = 1;
      image_constraints.min_bytes_per_row() = 0;
      image_constraints.max_bytes_per_row() = 4;
      image_constraints.bytes_per_row_divisor() = 1;
      fuchsia_sysmem2::SingleBufferSettings settings;
      settings.buffer_settings() = std::move(buffer_settings);
      settings.image_format_constraints() = std::move(image_constraints);
      info.settings() = std::move(settings);
      collection.image_constraints_ = ExtractValidatedSysmemImageConstraints(info);
      ZX_ASSERT(collection.image_constraints_.has_value());
    } else {
      collection.image_constraints_.reset();
    }
    collection.state_.store(state, std::memory_order_release);
  }

  static void SetGpuCollection(ImportedCollection& collection,
                               std::unique_ptr<ImportedCollection::GpuCollection> gpu_collection) {
    collection.gpu_collection_ = std::move(gpu_collection);
  }

  static void SetCollectionLiveImages(ImportedCollection& collection, uint32_t live_images) {
    collection.live_images_ = live_images;
  }

  static void ClearCollectionForDestruction(ImportedCollection& collection) {
    collection.gpu_collection_.reset();
    collection.waiting_for_allocation_.clear();
    collection.live_images_ = 0;
    collection.state_.store(ImportedCollection::State::kReleased, std::memory_order_release);
  }
};

}  // namespace flatland

#endif  // SRC_UI_SCENIC_LIB_FLATLAND_IMAGE_IMPORT_TESTING_IMAGE_IMPORT_TEST_PEER_H_
