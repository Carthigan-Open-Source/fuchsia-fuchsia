// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

// Design: DESIGN.md in this directory. A change that contradicts a rule
// there amends the rule in the same CL, with the reason (DESIGN.md#changing).

#include "src/ui/scenic/lib/flatland/image_import/imported_collection.h"

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>

namespace flatland {

ImportedCollection::ImportedCollection(allocation::GlobalBufferCollectionId id) : id_(id) {}

ImportedCollection::~ImportedCollection() {
  FX_CHECK(!gpu_collection_);
  FX_CHECK(!allocation_participant_.is_valid());
  FX_CHECK(!display_participant_.is_valid());
  FX_CHECK(waiting_for_allocation_.empty());
  FX_CHECK(live_images_ == 0);
}

uint32_t ImportedCollection::tiling_type() const {
  FX_CHECK(state() == State::kDisplayCapable);
  return tiling_type_;
}

uint64_t ImportedCollection::per_buffer_bytes() const {
  const State s = state();
  FX_CHECK(s == State::kDisplayCapable || s == State::kGpuOnly);
  FX_DCHECK(image_constraints_.has_value());
  return image_constraints_->raw_vmo_size();
}

bool ImportedCollection::is_subsampled_yuv() const {
  const State s = state();
  if (s != State::kDisplayCapable && s != State::kGpuOnly) {
    return false;
  }
  FX_DCHECK(image_constraints_.has_value());
  switch (image_constraints_->pixel_format()) {
    // Known non-subsampled formats do not need YUV chroma padding.
    case fuchsia_images2::PixelFormat::kR8G8B8A8:
    case fuchsia_images2::PixelFormat::kR8G8B8X8:
    case fuchsia_images2::PixelFormat::kB8G8R8A8:
    case fuchsia_images2::PixelFormat::kB8G8R8X8:
    case fuchsia_images2::PixelFormat::kB8G8R8:
    case fuchsia_images2::PixelFormat::kR8G8B8:
    case fuchsia_images2::PixelFormat::kR5G6B5:
    case fuchsia_images2::PixelFormat::kR3G3B2:
    case fuchsia_images2::PixelFormat::kR2G2B2X2:
    case fuchsia_images2::PixelFormat::kL8:
    case fuchsia_images2::PixelFormat::kR8:
    case fuchsia_images2::PixelFormat::kR8G8:
    case fuchsia_images2::PixelFormat::kA2R10G10B10:
    case fuchsia_images2::PixelFormat::kA2B10G10R10:
    case fuchsia_images2::PixelFormat::kR16:
      return false;
    // Known chroma-subsampled YUV formats (plus fail-closed default for unrecognized formats so
    // newly added subsampled YUV formats never silently under-damage).
    case fuchsia_images2::PixelFormat::kI420:
    case fuchsia_images2::PixelFormat::kM420:
    case fuchsia_images2::PixelFormat::kNv12:
    case fuchsia_images2::PixelFormat::kYuy2:
    case fuchsia_images2::PixelFormat::kYv12:
    case fuchsia_images2::PixelFormat::kP010:
    default:
      return true;
  }
}

}  // namespace flatland
