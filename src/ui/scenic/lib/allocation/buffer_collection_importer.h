// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_ALLOCATION_BUFFER_COLLECTION_IMPORTER_H_
#define SRC_UI_SCENIC_LIB_ALLOCATION_BUFFER_COLLECTION_IMPORTER_H_

#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/fpromise/promise.h>

#include "src/ui/scenic/lib/allocation/id.h"

namespace allocation {

// Classifies the role of a buffer collection and of the images imported from it.
// `kClientImage` is for collections that contain textures.
// `kRenderTarget` is for collections that contain render targets.
// `kReadback` is for collections that are for copying from render targets. If the buffer collection
// is imported with this type, calling `flatland::Renderer::Render()` also copies the render output
// of the buffer. `kReadback` is passed only to `flatland::Renderer`'s collection and image methods,
// never to `BufferCollectionImporter`.
enum class BufferCollectionUsage { kClientImage, kRenderTarget, kReadback };

// This interface is used for importing Flatland buffer collections to external services
// that would like to also have access to the collection and set their own constraints. This
// interface allows Flatland to remain agnostic as to the implementation details of a buffer
// collection consumer.
//
// NOTE: `BufferCollectionImporter` methods are called exclusively on Scenic's main thread (matching
// `Allocator`).
class BufferCollectionImporter {
 public:
  // Allows the service to set its own constraints on the buffer collection. Must be set before
  // the buffer collection is fully allocated/validated. The return value indicates successful
  // importation via |true| and a failed importation via |false|. Returns false if |collection_id|
  // is already imported. The collection_id can be reused if the importation fails.
  // |token| must be a valid sysmem token.
  // |usage| determines the type of buffer collection to be imported.
  // The returned promise may complete asynchronously. `sysmem_allocator` must remain alive and
  // bound until the promise settles; dropping the promise does not cancel the borrow on all
  // implementations (for example, `VkRenderer`).
  virtual fpromise::promise<> ImportBufferCollection(
      GlobalBufferCollectionId collection_id,
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      BufferCollectionUsage usage) = 0;

  // Releases the buffer collection from the service. It may be called while there are associated
  // Images alive.
  virtual void ReleaseBufferCollection(GlobalBufferCollectionId collection_id,
                                       BufferCollectionUsage usage_type) = 0;

  virtual ~BufferCollectionImporter() = default;
};

}  // namespace allocation

#endif  // SRC_UI_SCENIC_LIB_ALLOCATION_BUFFER_COLLECTION_IMPORTER_H_
