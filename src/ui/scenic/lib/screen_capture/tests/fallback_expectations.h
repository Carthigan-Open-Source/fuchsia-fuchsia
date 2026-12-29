// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_TESTS_FALLBACK_EXPECTATIONS_H_
#define SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_TESTS_FALLBACK_EXPECTATIONS_H_

#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/syslog/cpp/macros.h>

#include <memory>
#include <optional>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/tests/utils/promise.h"

// `flatland::MockRenderer` expectations for the readback fallback of
// `ScreenCaptureBufferCollectionImporter::ImportBufferImage()`, shared by the screen capture tests
// so the fallback protocol is mocked in one place.
namespace screen_capture::test {

// How the mocked fallback `Renderer::ImportBufferCollection()` call behaves. In every mode the
// import promise handed to the importer starts out pending.
enum class FallbackImport {
  // Sets constraints on the fallback token and releases it, so the fallback collection can
  // allocate once the test completes the import.
  kAllocatable,
  // Closes the fallback token without `Release()`, so sysmem fails the fallback collection.
  kUnallocatable,
  // Drops the import's completer, so the import promise is abandoned and never completes.
  kAbandoned,
};

// Expects one fallback `ImportBufferCollection()` call for `collection_id` on `mock_renderer` and
// answers it according to `mode`, setting `constraints` on the fallback token for `kAllocatable`.
// Returns the completer of the import promise; it is empty until the mock runs, and stays empty for
// `kAbandoned`.
inline std::shared_ptr<fpromise::completer<>> ExpectFallbackCollectionImport(
    flatland::MockRenderer& mock_renderer, allocation::GlobalBufferCollectionId collection_id,
    FallbackImport mode,
    std::optional<fuchsia_sysmem2::BufferCollectionConstraints> constraints = std::nullopt) {
  auto completer = std::make_shared<fpromise::completer<>>();
  EXPECT_CALL(mock_renderer,
              ImportBufferCollection(collection_id, testing::_, testing::_,
                                     allocation::BufferCollectionUsage::kRenderTarget, testing::_))
      .WillOnce([completer, mode, constraints = std::move(constraints)](
                    allocation::GlobalBufferCollectionId,
                    fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                    fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                    allocation::BufferCollectionUsage, std::optional<fuchsia_math::SizeU>) {
        // Like `VkRenderer::ImportBufferCollection()`, round-trip on the duplicated token first so
        // sysmem has processed the `Duplicate()` that created it.
        EXPECT_TRUE(fidl::WireCall(token)->Sync().ok());
        if (mode == FallbackImport::kAllocatable) {
          FX_CHECK(constraints.has_value()) << "kAllocatable requires constraints";
          auto [client_end, server_end] =
              fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
          fidl::Arena arena;
          EXPECT_TRUE(
              sysmem_allocator
                  ->BindSharedCollection(
                      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
                          .token(std::move(token))
                          .buffer_collection_request(std::move(server_end))
                          .Build())
                  .ok());
          fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection(std::move(client_end));
          fuchsia_sysmem2::BufferCollectionSetConstraintsRequest request;
          request.constraints(*constraints);
          EXPECT_TRUE(collection->SetConstraints(std::move(request)).is_ok());
          EXPECT_TRUE(collection->Release().is_ok());
        }
        fpromise::bridge<> bridge;
        if (mode != FallbackImport::kAbandoned) {
          *completer = std::move(bridge.completer);
        }
        return bridge.consumer.promise();
      });
  return completer;
}

// Expects, in order, the renderer calls that `ImportBufferImage()` makes up to the fallback
// collection import when the initial render-target import of `image` fails on a collection that has
// not been reset: the failed `ImportBufferImage()`, the release of the original `kRenderTarget`
// collection, and the fallback `ImportBufferCollection()` (see `ExpectFallbackCollectionImport()`,
// whose completer this returns).
inline std::shared_ptr<fpromise::completer<>> ExpectRenderTargetFailureThenFallback(
    flatland::MockRenderer& mock_renderer,
    const testing::Matcher<const allocation::ImageMetadata&>& image,
    allocation::GlobalBufferCollectionId collection_id, FallbackImport mode,
    std::optional<fuchsia_sysmem2::BufferCollectionConstraints> constraints = std::nullopt) {
  testing::InSequence sequence;
  EXPECT_CALL(mock_renderer,
              ImportBufferImage(image, allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(integration_tests::ReturnPromise(fpromise::error()));
  EXPECT_CALL(mock_renderer, ReleaseBufferCollection(
                                 collection_id, allocation::BufferCollectionUsage::kRenderTarget));
  return ExpectFallbackCollectionImport(mock_renderer, collection_id, mode, std::move(constraints));
}

}  // namespace screen_capture::test

#endif  // SRC_UI_SCENIC_LIB_SCREEN_CAPTURE_TESTS_FALLBACK_EXPECTATIONS_H_
