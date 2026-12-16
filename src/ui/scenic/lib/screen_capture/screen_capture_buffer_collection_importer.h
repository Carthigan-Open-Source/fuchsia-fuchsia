// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_BUFFER_COLLECTION_IMPORTER_H_
#define SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_BUFFER_COLLECTION_IMPORTER_H_

#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/async/cpp/executor.h>

#include <unordered_map>
#include <unordered_set>

#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/renderer/renderer.h"

#include <vulkan/vulkan.hpp>

namespace screen_capture {

using BufferCount = uint64_t;

class ScreenCaptureBufferCollectionImporter : public allocation::BufferCollectionImporter {
 public:
  ScreenCaptureBufferCollectionImporter(
      fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator,
      std::shared_ptr<flatland::Renderer> renderer);
  ~ScreenCaptureBufferCollectionImporter() override;

  // |BufferCollectionImporter|
  fpromise::promise<> ImportBufferCollection(
      allocation::GlobalBufferCollectionId collection_id,
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      allocation::BufferCollectionUsage usage) override;

  // |BufferCollectionImporter|
  void ReleaseBufferCollection(allocation::GlobalBufferCollectionId collection_id,
                               allocation::BufferCollectionUsage usage) override;

  // Main thread only. Imports a render-target image into the renderer, falling back to readback.
  // Virtual only so `screen_capture_unittest.cc` can mock both image methods.
  virtual fpromise::promise<> ImportBufferImage(const allocation::ImageMetadata& metadata);

  // Main thread only. Releases a render-target image (and any paired readback image imported with
  // the same ID) imported via `ImportBufferImage()`; `image_id` must not be `kInvalidImageId`.
  // Callers must release only completed imports because the readback fallback import may finish
  // asynchronously.
  virtual void ReleaseBufferImage(allocation::GlobalImageId image_id);

  // Returns the `BufferCount` if `collection_id` exists, all buffers have been allocated, and the
  // allocated sysmem settings are valid. Otherwise, returns `std::nullopt`.
  std::optional<BufferCount> GetBufferCollectionBufferCount(
      allocation::GlobalBufferCollectionId collection_id);

 private:
  // Returns the validated sysmem image constraints for `collection_id` if all buffers have been
  // allocated and their settings are valid, or `nullptr` otherwise. The pointer stays valid until
  // `ReleaseBufferCollection()` is called for `collection_id`.
  const flatland::ValidatedSysmemImageConstraints* GetBufferCollectionConstraints(
      allocation::GlobalBufferCollectionId collection_id);

  // Re-allocates and re-registers new render targets. Sometimes there is no overlap between the
  // client's constraints and renderer's render target constraints. As a fallback, we allocate
  // render target buffers by *only* using the renderer's render target constraints, which should
  // succeed. We then copy these render targets to the client's screen capture buffers.
  fpromise::promise<> ResetRenderTargetsForReadback(const allocation::ImageMetadata& metadata,
                                                    uint32_t buffer_count);

  // Allocator used to allocate readback images.
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;

  std::shared_ptr<flatland::Renderer> renderer_;

  // `buffer_collection_sync_clients_` is populated during the call to `ImportBufferCollection()`.
  // `buffer_collection_constraints_` is lazily populated with plain-data constraints (retaining no
  // VMO handles) after buffers are allocated, during a call to `GetBufferCollectionBufferCount()`
  // or `ImportBufferImage()`. If the `GlobalBufferCollectionId` key exists in one map, it does not
  // exist in the other.
  std::unordered_map<allocation::GlobalBufferCollectionId,
                     fidl::SyncClient<fuchsia_sysmem2::BufferCollection>>
      buffer_collection_sync_clients_;
  std::unordered_map<allocation::GlobalBufferCollectionId,
                     flatland::ValidatedSysmemImageConstraints>
      buffer_collection_constraints_;

  // Resetting render target for readback only should happen once at the first ImportBufferImage
  // from that BufferCollection. This set keeps track of BufferCollections that have been reset.
  std::unordered_set<allocation::GlobalBufferCollectionId> reset_render_targets_;

  // Store all registered buffer collections.
  std::unordered_set<allocation::GlobalBufferCollectionId> buffer_collections_;
};

}  // namespace screen_capture

#endif  // SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_SCREEN_CAPTURE_BUFFER_COLLECTION_IMPORTER_H_
