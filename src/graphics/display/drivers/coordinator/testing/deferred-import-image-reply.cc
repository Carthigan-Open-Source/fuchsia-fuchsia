// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/testing/deferred-import-image-reply.h"

#include <fidl/fuchsia.hardware.display.engine/cpp/driver/wire.h>
#include <lib/fdf/cpp/arena.h>
#include <zircon/assert.h>

#include <gtest/gtest.h>

namespace display_coordinator::testing {

DeferredImportImageReply::DeferredImportImageReply() = default;

DeferredImportImageReply::~DeferredImportImageReply() = default;

MockEngineFidl::ImportImageChecker DeferredImportImageReply::Checker(
    std::optional<Request> expected_request) {
  return [this, expected_request](
             fuchsia_hardware_display_engine::wire::EngineImportImageRequest* request,
             fdf::Arena& arena, MockEngineFidl::ImportImageCompleter::Sync& sync_completer) {
    if (expected_request.has_value()) {
      EXPECT_EQ(display::ImageMetadata(request->image_metadata), expected_request->image_metadata);
      EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id),
                expected_request->buffer_collection_id);
      EXPECT_EQ(request->buffer_collection_index, expected_request->buffer_index);
    }
    ZX_ASSERT(!completer_.has_value());
    completer_.emplace(sync_completer.ToAsync());
    received_.Signal();
  };
}

bool DeferredImportImageReply::received() const { return received_.signaled(); }

void DeferredImportImageReply::WaitUntilReceived() { received_.Wait(); }

void DeferredImportImageReply::ReplySuccess(display::DriverImageId driver_image_id) {
  received_.Wait();
  ZX_ASSERT(completer_.has_value());
  fdf::Arena arena('TEST');
  completer_->buffer(arena).ReplySuccess(driver_image_id.ToFidl());
  completer_.reset();
}

void DeferredImportImageReply::ReplyError(zx_status_t status) {
  received_.Wait();
  ZX_ASSERT(completer_.has_value());
  fdf::Arena arena('TEST');
  completer_->buffer(arena).ReplyError(status);
  completer_.reset();
}

}  // namespace display_coordinator::testing
