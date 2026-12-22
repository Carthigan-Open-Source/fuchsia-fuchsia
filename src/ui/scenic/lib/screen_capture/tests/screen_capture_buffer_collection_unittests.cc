// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/executor.h>
#include <lib/fpromise/bridge.h>
#include <lib/syslog/cpp/macros.h>

#include <cstddef>
#include <optional>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/ui/lib/escher/test/common/gtest_vulkan.h"
#include "src/ui/scenic/lib/allocation/id.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/lib/flatland/renderer/tests/common.h"
#include "src/ui/scenic/lib/flatland/renderer/vk_renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"
#include "src/ui/scenic/lib/screen_capture/tests/fallback_expectations.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/tests/utils/promise.h"

namespace screen_capture::test {

using allocation::BufferCollectionUsage;
using fuchsia_images2::PixelFormat;
using integration_tests::ReturnPromise;
using testing::_;
using testing::Return;

class ScreenCaptureBufferCollectionTest : public flatland::RendererTest {
 public:
  void SetUp() {
    RendererTest::SetUp();
    renderer_ = std::make_shared<flatland::VkRenderer>(escher::test::GetEscher()->GetWeakPtr());
    importer_ = std::make_unique<ScreenCaptureBufferCollectionImporter>(
        utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "SCBCTest::Setup"), renderer_);
  }

  fuchsia_sysmem2::BufferCollectionInfo CreateBufferCollectionInfoWithConstraints(
      fuchsia_sysmem2::BufferCollectionConstraints constraints,
      allocation::GlobalBufferCollectionId collection_id) {
    fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator =
        utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "CreateBCInfo2WithConstraints");
    // Create Sysmem tokens.

    auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator);

    // Import into ScreenCaptureBufferCollectionImporter.
    auto promise =
        importer_->ImportBufferCollection(collection_id, sysmem_allocator, std::move(dup_token),
                                          BufferCollectionUsage::kRenderTarget);
    EXPECT_TRUE(RunPromise(std::move(promise)));

    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection;
    {
      auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
      fidl::Arena arena;
      fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
          fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
              .token(std::move(local_token))
              .buffer_collection_request(std::move(server_end))
              .Build());
      EXPECT_TRUE(result.ok());
      buffer_collection.Bind(std::move(client_end));
    }

    fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
    set_constraints_request.constraints(std::move(constraints));
    auto set_status = buffer_collection->SetConstraints(std::move(set_constraints_request));
    EXPECT_TRUE(set_status.is_ok());

    // Wait for allocation.
    auto wait_result = buffer_collection->WaitForAllBuffersAllocated();
    EXPECT_TRUE(wait_result.is_ok());
    auto release_status = buffer_collection->Release();
    EXPECT_TRUE(release_status.is_ok());
    return std::move(wait_result.value().buffer_collection_info().value());
  }

 protected:
  // Run promise on this test case's loop.
  // Return true if result is_ok().
  bool RunPromise(fpromise::promise<> promise) {
    bool done = false;
    return integration_tests::RunPromise(
        loop_.dispatcher(),
        [this, &done] {
          while (!done) {
            loop_.RunUntilIdle();
          }
        },
        promise.then([&done](fpromise::result<>& result) {
          done = true;
          return result;
        }));
  }

  async::Loop loop_{&kAsyncLoopConfigAttachToCurrentThread};
  std::shared_ptr<flatland::VkRenderer> renderer_;
  std::shared_ptr<ScreenCaptureBufferCollectionImporter> importer_;
};

class ScreenCaptureBCTestParameterized : public ScreenCaptureBufferCollectionTest,
                                         public testing::WithParamInterface<PixelFormat> {};

// TODO(https://fxbug.dev/42158284): we don't want to "warm up" render passes and pipelines for
// multiple framebuffer formats, so we allow only BGRA framebuffers.  This is supported by all
// current platforms, including the emulator.
INSTANTIATE_TEST_SUITE_P(, ScreenCaptureBCTestParameterized,
                         testing::Values(PixelFormat::kB8G8R8A8));

VK_TEST_F(ScreenCaptureBufferCollectionTest, ImportAndReleaseBufferCollection) {
  // Create Sysmem tokens.
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator =
      utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "SCBCTest-ImportAndReleaseBC");
  // Create Sysmem tokens.

  auto [_, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator);

  // Import into ScreenCaptureBufferCollectionImporter.
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto promise = importer_->ImportBufferCollection(
      collection_id, sysmem_allocator, std::move(dup_token), BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(std::move(promise)));

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

VK_TEST_P(ScreenCaptureBCTestParameterized, ImportBufferImage) {
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  // Set constraints.
  const auto pixel_format = GetParam();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  fuchsia_sysmem2::BufferCollectionConstraints constraints =
      utils::CreateDefaultConstraints(buffer_count, kWidth, kHeight, pixel_format);

  CreateBufferCollectionInfoWithConstraints(std::move(constraints), collection_id);
  // Extract image into the first Session.
  allocation::ImageMetadata metadata;
  metadata.width = kWidth;
  metadata.height = kHeight;
  metadata.vmo_index = 0;
  metadata.collection_id = collection_id;
  metadata.identifier = display::ImageId(1);

  // Verify image has been imported correctly.
  auto promise = importer_->ImportBufferImage(metadata);
  EXPECT_TRUE(RunPromise(std::move(promise)));

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

VK_TEST_P(ScreenCaptureBCTestParameterized, GetBufferCountFromCollectionId) {
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  // Set constraints.
  const auto pixel_format = GetParam();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  fuchsia_sysmem2::BufferCollectionConstraints constraints =
      utils::CreateDefaultConstraints(buffer_count, kWidth, kHeight, pixel_format);

  fuchsia_sysmem2::BufferCollectionInfo buffer_collection_info =
      CreateBufferCollectionInfoWithConstraints(std::move(constraints), collection_id);

  std::optional<uint32_t> info = importer_->GetBufferCollectionBufferCount(collection_id);

  EXPECT_NE(info, std::nullopt);
  EXPECT_EQ(info.value(), buffer_count);

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

VK_TEST_F(ScreenCaptureBufferCollectionTest, ImportBufferCollection_ErrorCases) {
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator =
      utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "SCBCTest-ImportBC_ErrorCases");

  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();

  {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(token_server))
            .Build());
    EXPECT_TRUE(result.ok());
    auto promise =
        importer_->ImportBufferCollection(collection_id, sysmem_allocator, std::move(token_client),
                                          BufferCollectionUsage::kRenderTarget);
    EXPECT_TRUE(RunPromise(std::move(promise)));
  }

  // Buffer collection id dup.
  {
    auto [token_client, token_server] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator->AllocateSharedCollection(
        fuchsia_sysmem2::wire::AllocatorAllocateSharedCollectionRequest::Builder(arena)
            .token_request(std::move(token_server))
            .Build());
    EXPECT_TRUE(result.ok());
    auto promise =
        importer_->ImportBufferCollection(collection_id, sysmem_allocator, std::move(token_client),
                                          BufferCollectionUsage::kRenderTarget);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }
}

VK_TEST_P(ScreenCaptureBCTestParameterized, ImportBufferImage_ErrorCases) {
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  // Set constraints.
  const auto pixel_format = GetParam();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  fuchsia_sysmem2::BufferCollectionConstraints constraints =
      utils::CreateDefaultConstraints(buffer_count, kWidth, kHeight, pixel_format);

  fuchsia_sysmem2::BufferCollectionInfo buffer_collection_info =
      CreateBufferCollectionInfoWithConstraints(std::move(constraints), collection_id);

  // Buffer collection id mismatch. A valid identifier and dimensions ensure the import fails on the
  // collection lookup rather than on earlier metadata checks.
  {
    allocation::ImageMetadata metadata;
    metadata.collection_id = allocation::GenerateUniqueBufferCollectionId();
    metadata.identifier = allocation::GenerateUniqueImageId();
    metadata.width = kWidth;
    metadata.height = kHeight;
    auto promise = importer_->ImportBufferImage(metadata);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }

  // Buffer collection id invalid.
  {
    allocation::ImageMetadata metadata;
    metadata.collection_id = 0;
    auto promise = importer_->ImportBufferImage(metadata);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }

  // Buffer collection has 0 width and height.
  {
    allocation::ImageMetadata metadata;
    metadata.collection_id = collection_id;
    metadata.identifier = allocation::GenerateUniqueImageId();
    metadata.width = 0;
    metadata.height = 0;
    auto promise = importer_->ImportBufferImage(metadata);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }

  // Buffer count is does not correspond with vmo_index
  {
    allocation::ImageMetadata metadata;
    metadata.collection_id = collection_id;
    metadata.identifier = allocation::GenerateUniqueImageId();
    metadata.width = 32;
    metadata.height = 32;
    metadata.vmo_index = 3;
    auto promise = importer_->ImportBufferImage(metadata);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }

  // Image dimensions exceed the allocated buffer collection dimensions (32x32).
  {
    allocation::ImageMetadata metadata;
    metadata.collection_id = collection_id;
    metadata.identifier = allocation::GenerateUniqueImageId();
    metadata.width = kWidth * 2;
    metadata.height = kHeight * 2;
    metadata.vmo_index = 0;
    auto promise = importer_->ImportBufferImage(metadata);
    EXPECT_FALSE(RunPromise(std::move(promise)));
  }

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

VK_TEST_P(ScreenCaptureBCTestParameterized, GetBufferCollectionBufferCount_ErrorCases) {
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  // Set constraints.
  const auto pixel_format = GetParam();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  fuchsia_sysmem2::BufferCollectionConstraints constraints =
      utils::CreateDefaultConstraints(buffer_count, kWidth, kHeight, pixel_format);

  fuchsia_sysmem2::BufferCollectionInfo buffer_collection_info =
      CreateBufferCollectionInfoWithConstraints(std::move(constraints), collection_id);

  // collection_id does not exist
  {
    auto new_collection_id = allocation::GenerateUniqueBufferCollectionId();
    std::optional<uint32_t> info = importer_->GetBufferCollectionBufferCount(new_collection_id);
    EXPECT_EQ(info, std::nullopt);
  }

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

VK_TEST_P(ScreenCaptureBCTestParameterized, GetBufferCollectionBufferCount_BuffersNotAllocated) {
  auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator =
      utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "GetBCBC_BuffersNotAllocated");
  // Create Sysmem tokens.
  auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator);
  // Import into ScreenCaptureBufferCollectionImporter.
  auto promise = importer_->ImportBufferCollection(
      collection_id, sysmem_allocator, std::move(dup_token), BufferCollectionUsage::kRenderTarget);
  EXPECT_TRUE(RunPromise(std::move(promise)));

  auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
  fidl::Arena arena;
  fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
      fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
          .token(std::move(local_token))
          .buffer_collection_request(std::move(server_end))
          .Build());
  EXPECT_TRUE(result.ok());

  // Repeated calls before allocation must return std::nullopt without closing or asserting on the
  // SyncClient so a subsequent retry succeeds once buffers are allocated.
  EXPECT_EQ(importer_->GetBufferCollectionBufferCount(collection_id), std::nullopt);
  EXPECT_EQ(importer_->GetBufferCollectionBufferCount(collection_id), std::nullopt);

  const auto pixel_format = GetParam();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> buffer_collection(std::move(client_end));
  fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
  set_constraints_request.constraints(
      utils::CreateDefaultConstraints(buffer_count, kWidth, kHeight, pixel_format));
  EXPECT_TRUE(buffer_collection->SetConstraints(std::move(set_constraints_request)).is_ok());

  auto wait_result = buffer_collection->WaitForAllBuffersAllocated();
  EXPECT_TRUE(wait_result.is_ok());
  EXPECT_TRUE(buffer_collection->Release().is_ok());

  std::optional<BufferCount> info = importer_->GetBufferCollectionBufferCount(collection_id);
  ASSERT_TRUE(info.has_value());
  EXPECT_EQ(info.value(), buffer_count);

  // Cleanup.
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

class ScreenCaptureBufferCollectionMockTest : public testing::Test {
 public:
  void SetUp() override {
    sysmem_allocator_ =
        utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "SCBCMockTest::Setup");
    mock_renderer_ = std::make_shared<flatland::MockRenderer>();
    importer_ = std::make_unique<ScreenCaptureBufferCollectionImporter>(
        utils::CreateSysmemAllocatorClient(loop_.dispatcher(), "SCBCMockTest::Importer"),
        mock_renderer_);
  }

  void TearDown() override {
    for (auto& collection : renderer_collections_) {
      if (collection.is_valid()) {
        EXPECT_TRUE(collection->Release().is_ok());
      }
    }
    renderer_collections_.clear();
  }

 protected:
  bool RunPromise(fpromise::promise<> promise) {
    bool done = false;
    return integration_tests::RunPromise(
        loop_.dispatcher(),
        [this, &done] {
          while (!done) {
            loop_.RunUntilIdle();
          }
        },
        promise.then([&done](fpromise::result<>& result) {
          done = true;
          return result;
        }));
  }

  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> BindWithConstraints(
      fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
      std::optional<fuchsia_sysmem2::BufferCollectionConstraints> constraints) {
    // Sync the token before binding so sysmem2 has processed any pending Duplicate() on its
    // parent token (e.g. from ResetRenderTargetsForReadback()).
    fidl::SyncClient<fuchsia_sysmem2::BufferCollectionToken> sync_token(std::move(token));
    EXPECT_TRUE(sync_token->Sync().is_ok());

    auto [client_end, server_end] = fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
    fidl::Arena arena;
    fidl::OneWayStatus result = sysmem_allocator->BindSharedCollection(
        fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
            .token(sync_token.TakeClientEnd())
            .buffer_collection_request(std::move(server_end))
            .Build());
    EXPECT_TRUE(result.ok());

    fidl::SyncClient<fuchsia_sysmem2::BufferCollection> collection(std::move(client_end));
    fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
    if (constraints.has_value()) {
      set_constraints_request.constraints(std::move(*constraints));
    }
    EXPECT_TRUE(collection->SetConstraints(std::move(set_constraints_request)).is_ok());
    return collection;
  }

  void ImportCollectionWithMockRenderer(allocation::GlobalBufferCollectionId collection_id,
                                        uint32_t buffer_count, uint32_t width, uint32_t height) {
    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(collection_id, testing::_, testing::_,
                                                        BufferCollectionUsage::kRenderTarget,
                                                        testing::Eq(std::nullopt)))
        .WillOnce([this](allocation::GlobalBufferCollectionId,
                         fidl::WireClient<fuchsia_sysmem2::Allocator>& allocator,
                         fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                         allocation::BufferCollectionUsage, std::optional<fuchsia_math::SizeU>) {
          renderer_collections_.push_back(
              BindWithConstraints(allocator, std::move(token), std::nullopt));
          return fpromise::make_ok_promise();
        });
    EXPECT_CALL(*mock_renderer_,
                ImportBufferCollection(collection_id, testing::_, testing::_,
                                       BufferCollectionUsage::kReadback, testing::Eq(std::nullopt)))
        .WillOnce([this](allocation::GlobalBufferCollectionId,
                         fidl::WireClient<fuchsia_sysmem2::Allocator>& allocator,
                         fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                         allocation::BufferCollectionUsage, std::optional<fuchsia_math::SizeU>) {
          renderer_collections_.push_back(
              BindWithConstraints(allocator, std::move(token), std::nullopt));
          return fpromise::make_ok_promise();
        });

    auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator_);
    EXPECT_TRUE(RunPromise(
        importer_->ImportBufferCollection(collection_id, sysmem_allocator_, std::move(dup_token),
                                          BufferCollectionUsage::kRenderTarget)));

    auto client_collection = BindWithConstraints(
        sysmem_allocator_, std::move(local_token),
        utils::CreateDefaultConstraints(buffer_count, width, height, PixelFormat::kB8G8R8A8));
    auto wait_result = client_collection->WaitForAllBuffersAllocated();
    ASSERT_TRUE(wait_result.is_ok());
    EXPECT_TRUE(client_collection->Release().is_ok());
  }

  async::Loop loop_{&kAsyncLoopConfigAttachToCurrentThread};
  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  std::shared_ptr<flatland::MockRenderer> mock_renderer_;
  std::unique_ptr<ScreenCaptureBufferCollectionImporter> importer_;
  std::vector<fidl::SyncClient<fuchsia_sysmem2::BufferCollection>> renderer_collections_;
};

TEST_F(ScreenCaptureBufferCollectionMockTest,
       ResetRenderTargetsForReadback_FallbackSuccessAndReuse) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  ImportCollectionWithMockRenderer(collection_id, buffer_count, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  allocation::ImageMetadata metadata1;
  metadata1.collection_id = collection_id;
  metadata1.identifier = display::ImageId(1);
  metadata1.vmo_index = 0;
  metadata1.width = kWidth;
  metadata1.height = kHeight;

  fidl::SyncClient<fuchsia_sysmem2::BufferCollection> fallback_collection;
  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata1, BufferCollectionUsage::kRenderTarget))
        .WillOnce(integration_tests::ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferCollection(collection_id, testing::_, testing::_,
                                       BufferCollectionUsage::kRenderTarget,
                                       testing::Optional(fuchsia_math::SizeU{kWidth, kHeight})))
        .WillOnce([this, &fallback_collection](
                      allocation::GlobalBufferCollectionId,
                      fidl::WireClient<fuchsia_sysmem2::Allocator>& allocator,
                      fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                      allocation::BufferCollectionUsage, std::optional<fuchsia_math::SizeU>) {
          // Set min_buffer_count(1) so WaitForAllBuffersAllocated() only produces |buffer_count|
          // buffers if ResetRenderTargetsForReadback() supplies the client buffer count.
          fallback_collection =
              BindWithConstraints(allocator, std::move(token),
                                  utils::CreateDefaultConstraints(/*buffer_count=*/1, kWidth,
                                                                  kHeight, PixelFormat::kB8G8R8A8));
          return fpromise::make_ok_promise();
        });
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata1, BufferCollectionUsage::kReadback))
        .WillOnce(integration_tests::ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata1, BufferCollectionUsage::kRenderTarget))
        .WillOnce(integration_tests::ReturnPromise(fpromise::ok()));
  }

  EXPECT_TRUE(RunPromise(importer_->ImportBufferImage(metadata1)));

  ASSERT_TRUE(fallback_collection.is_valid());
  auto wait_result = fallback_collection->WaitForAllBuffersAllocated();
  ASSERT_TRUE(wait_result.is_ok());
  ASSERT_TRUE(wait_result->buffer_collection_info().has_value());
  ASSERT_TRUE(wait_result->buffer_collection_info()->buffers().has_value());
  EXPECT_EQ(wait_result->buffer_collection_info()->buffers()->size(), buffer_count);
  EXPECT_TRUE(fallback_collection->Release().is_ok());

  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Importing a second image from the same collection should reuse the fallback render targets
  // without calling ImportBufferCollection() again.
  allocation::ImageMetadata metadata2;
  metadata2.collection_id = collection_id;
  metadata2.identifier = display::ImageId(2);
  metadata2.vmo_index = 1;
  metadata2.width = kWidth;
  metadata2.height = kHeight;

  EXPECT_CALL(*mock_renderer_,
              ImportBufferCollection(testing::_, testing::_, testing::_, testing::_, testing::_))
      .Times(0);
  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata2, BufferCollectionUsage::kRenderTarget))
        .WillOnce(integration_tests::ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata2, BufferCollectionUsage::kReadback))
        .WillOnce(integration_tests::ReturnPromise(fpromise::ok()));
  }

  EXPECT_TRUE(RunPromise(importer_->ImportBufferImage(metadata2)));

  // The fallback keeps the `kReadback` registration, so releasing the collection releases it along
  // with the fallback `kRenderTarget` registration.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback));
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

TEST_F(ScreenCaptureBufferCollectionMockTest, ResetRenderTargetsForReadback_FallbackFailure) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t buffer_count = 2;
  ImportCollectionWithMockRenderer(collection_id, buffer_count, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  allocation::ImageMetadata metadata;
  metadata.collection_id = collection_id;
  metadata.identifier = display::ImageId(1);
  metadata.vmo_index = 0;
  metadata.width = kWidth;
  metadata.height = kHeight;

  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(metadata, BufferCollectionUsage::kRenderTarget))
        .WillOnce(integration_tests::ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferCollection(collection_id, testing::_, testing::_,
                                       BufferCollectionUsage::kRenderTarget,
                                       testing::Optional(fuchsia_math::SizeU{kWidth, kHeight})))
        .WillOnce(integration_tests::ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback));
  }

  EXPECT_FALSE(RunPromise(importer_->ImportBufferImage(metadata)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // The failed fallback already released both registrations, so releasing the collection must not
  // release either of them again.
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

// An image whose dimensions do not fit the allocated buffers must be rejected before any renderer
// import, so it cannot trigger the readback fallback (which would release the original
// `kRenderTarget` collection and allocate a fallback one of the requested size).
TEST_F(ScreenCaptureBufferCollectionMockTest,
       ImportBufferImageRejectsOversizedDimensionsWithoutResettingRenderTargets) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  constexpr uint32_t kAllocatedWidth = 32;
  constexpr uint32_t kAllocatedHeight = 32;
  constexpr uint32_t kBufferCount = 1;
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kAllocatedWidth, kAllocatedHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(testing::_, testing::_)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ImportBufferCollection(testing::_, testing::_, testing::_, testing::_, testing::_))
      .Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(testing::_, testing::_)).Times(0);
  const allocation::ImageMetadata oversized_image = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = 64,
      .height = 64,
  };
  EXPECT_FALSE(RunPromise(importer_->ImportBufferImage(oversized_image)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // A subsequent import with the allocated 32x32 dimensions still succeeds directly on the original
  // `kRenderTarget` collection and releases the unused `kReadback` registration.
  const allocation::ImageMetadata valid_image = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kAllocatedWidth,
      .height = kAllocatedHeight,
  };
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(valid_image, BufferCollectionUsage::kRenderTarget))
      .WillOnce(integration_tests::ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback));
  EXPECT_TRUE(RunPromise(importer_->ImportBufferImage(valid_image)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget));
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
}

TEST_F(ScreenCaptureBufferCollectionMockTest,
       ImportBufferCollectionRollsBackPartialRendererRegistration) {
  // Case 1: `kRenderTarget` succeeds, `kReadback` fails -> `kRenderTarget` is released.
  {
    const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
    auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator_);

    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(collection_id, _, _,
                                                        BufferCollectionUsage::kRenderTarget, _))
        .Times(1)
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferCollection(collection_id, _, _, BufferCollectionUsage::kReadback, _))
        .Times(1)
        .WillOnce(ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .Times(1)
        .WillOnce(Return());
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .Times(0);

    EXPECT_FALSE(RunPromise(
        importer_->ImportBufferCollection(collection_id, sysmem_allocator_, std::move(dup_token),
                                          BufferCollectionUsage::kRenderTarget)));
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  }

  // Case 2: `kRenderTarget` fails, `kReadback` succeeds -> `kReadback` is released.
  {
    const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
    auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator_);

    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(collection_id, _, _,
                                                        BufferCollectionUsage::kRenderTarget, _))
        .Times(1)
        .WillOnce(ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferCollection(collection_id, _, _, BufferCollectionUsage::kReadback, _))
        .Times(1)
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .Times(0);
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .Times(1)
        .WillOnce(Return());

    EXPECT_FALSE(RunPromise(
        importer_->ImportBufferCollection(collection_id, sysmem_allocator_, std::move(dup_token),
                                          BufferCollectionUsage::kRenderTarget)));
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  }
}

TEST_F(ScreenCaptureBufferCollectionMockTest,
       ReleaseBufferCollectionReleasesReadbackWhenNotYetReleased) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator_);

  EXPECT_CALL(*mock_renderer_,
              ImportBufferCollection(collection_id, _, _, BufferCollectionUsage::kRenderTarget, _))
      .Times(1)
      .WillOnce(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_renderer_,
              ImportBufferCollection(collection_id, _, _, BufferCollectionUsage::kReadback, _))
      .Times(1)
      .WillOnce(ReturnPromise(fpromise::ok()));

  EXPECT_TRUE(RunPromise(importer_->ImportBufferCollection(collection_id, sysmem_allocator_,
                                                           std::move(dup_token),
                                                           BufferCollectionUsage::kRenderTarget)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Releasing the collection before any image import has released `kReadback` must release both
  // `kRenderTarget` and `kReadback` from `renderer_`.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(1)
      .WillOnce(Return());
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

TEST_F(ScreenCaptureBufferCollectionMockTest, ImportBufferImageRollsBackPartialImageImports) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  const allocation::ImageMetadata image1 = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };

  // Initial `kRenderTarget` import fails -> `ResetRenderTargetsForReadback()` releases the original
  // `kRenderTarget` collection and imports the fallback `kRenderTarget` collection -> fallback
  // `kReadback` image import succeeds -> fallback `kRenderTarget` image import fails ->
  // `ReleaseBufferImage(image1.identifier)` rolls back the `kReadback` image.
  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, image1, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  bool import_ok = true;
  executor.schedule_task(importer_->ImportBufferImage(image1).then([&](fpromise::result<>& res) {
    import_done = true;
    import_ok = res.is_ok();
  }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(import_done);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(image1, BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(image1, BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(image1.identifier)).WillOnce(Return());
  }
  fallback_completer->complete_ok();
  loop_.RunUntilIdle();
  EXPECT_TRUE(import_done);
  EXPECT_FALSE(import_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // On a second image in the now-reset collection, if `kRenderTarget` succeeds and `kReadback`
  // fails, `ReleaseBufferImage(image2.identifier)` must be called to roll back `kRenderTarget`
  // without re-entering `ResetRenderTargetsForReadback()`.
  const allocation::ImageMetadata image2 = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 1,
      .width = kWidth,
      .height = kHeight,
  };
  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(image2, BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(image2, BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(image2.identifier)).WillOnce(Return());
  }
  EXPECT_FALSE(RunPromise(importer_->ImportBufferImage(image2)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // A failed `kRenderTarget` import on the already-reset collection must fail immediately, without
  // retrying the readback fallback or calling `ReleaseBufferImage()` on its identifier.
  const allocation::ImageMetadata image3 = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(image3, BufferCollectionUsage::kRenderTarget))
      .WillOnce(ReturnPromise(fpromise::error()));
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(image3, BufferCollectionUsage::kReadback))
      .Times(0);
  EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);
  EXPECT_FALSE(RunPromise(importer_->ImportBufferImage(image3)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Destroying the importer releases the registrations that are still live.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(1)
      .WillOnce(Return());
  importer_.reset();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// `ImportBufferImage()` must not import into the renderer until its promise is polled, so dropping
// the promise unpolled leaks no `kRenderTarget` image, and releasing the collection before the
// first poll fails the import without touching the renderer.
TEST_F(ScreenCaptureBufferCollectionMockTest, ImportBufferImageDefersRendererImportUntilPolled) {
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  const allocation::ImageMetadata metadata = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  {
    auto dropped = importer_->ImportBufferImage(metadata);
  }
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto pending = importer_->ImportBufferImage(metadata);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  EXPECT_FALSE(RunPromise(std::move(pending)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// On the zero-copy path, the first image import releases `kReadback` once; a later failed image
// import does not tear down `kRenderTarget` or enter fallback, and `ReleaseBufferCollection()`
// releases only `kRenderTarget`.
TEST_F(ScreenCaptureBufferCollectionMockTest, ZeroCopyImportReleasesReadbackOnce) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .Times(kBufferCount)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(1)
      .WillOnce(Return());
  for (uint32_t i = 0; i < kBufferCount; ++i) {
    EXPECT_TRUE(
        RunPromise(importer_->ImportBufferImage({.collection_id = collection_id,
                                                 .identifier = allocation::GenerateUniqueImageId(),
                                                 .vmo_index = i,
                                                 .width = kWidth,
                                                 .height = kHeight})));
  }
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Once zero-copy succeeded and released `kReadback`, a later failed `ImportBufferImage()` on
  // `collection_id` must fail without tearing down `kRenderTarget` or entering readback fallback,
  // keeping `collection_id` usable for subsequent valid imports.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .WillOnce(ReturnPromise(fpromise::error()));
  EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  EXPECT_FALSE(
      RunPromise(importer_->ImportBufferImage({.collection_id = collection_id,
                                               .identifier = allocation::GenerateUniqueImageId(),
                                               .vmo_index = 0,
                                               .width = kWidth,
                                               .height = kHeight})));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, BufferCollectionUsage::kRenderTarget))
      .WillOnce(ReturnPromise(fpromise::ok()));
  EXPECT_TRUE(
      RunPromise(importer_->ImportBufferImage({.collection_id = collection_id,
                                               .identifier = allocation::GenerateUniqueImageId(),
                                               .vmo_index = 0,
                                               .width = kWidth,
                                               .height = kHeight})));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(1)
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// When the fallback `ImportBufferCollection()` fails, `ResetRenderTargetsForReadback()` releases
// `kReadback` once, and neither a second `ImportBufferImage()` nor `ReleaseBufferCollection()`
// re-enters fallback or double-releases either registration.
TEST_F(ScreenCaptureBufferCollectionMockTest, FailedFallbackImportReleasesReadbackOnce) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(*mock_renderer_, _, collection_id,
                                                                  FallbackImport::kUnallocatable);
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  bool import_ok = true;
  executor.schedule_task(importer_
                             ->ImportBufferImage({.collection_id = collection_id,
                                                  .identifier = allocation::GenerateUniqueImageId(),
                                                  .vmo_index = 0,
                                                  .width = kWidth,
                                                  .height = kHeight})
                             .then([&](fpromise::result<>& res) {
                               import_done = true;
                               import_ok = res.is_ok();
                             }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(import_done);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  fallback_completer->complete_error();
  loop_.RunUntilIdle();
  EXPECT_TRUE(import_done);
  EXPECT_FALSE(import_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // A subsequent `ImportBufferImage()` on the failed collection must fail immediately without
  // calling the renderer or re-entering `ResetRenderTargetsForReadback()`.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  EXPECT_FALSE(
      RunPromise(importer_->ImportBufferImage({.collection_id = collection_id,
                                               .identifier = allocation::GenerateUniqueImageId(),
                                               .vmo_index = 1,
                                               .width = kWidth,
                                               .height = kHeight})));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// When fallback `ImportBufferCollection()` succeeds but sysmem allocation of the fallback
// collection fails, both the fallback `kRenderTarget` registration and `kReadback` are released
// once, and a later `ReleaseBufferCollection()` releases neither.
TEST_F(ScreenCaptureBufferCollectionMockTest,
       FallbackAllocationFailureRollsBackRenderTargetAndReadback) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(*mock_renderer_, _, collection_id,
                                                                  FallbackImport::kUnallocatable);
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  bool import_ok = true;
  executor.schedule_task(importer_
                             ->ImportBufferImage({.collection_id = collection_id,
                                                  .identifier = allocation::GenerateUniqueImageId(),
                                                  .vmo_index = 0,
                                                  .width = kWidth,
                                                  .height = kHeight})
                             .then([&](fpromise::result<>& res) {
                               import_done = true;
                               import_ok = res.is_ok();
                             }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(import_done);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  fallback_completer->complete_ok();
  loop_.RunUntilIdle();
  EXPECT_TRUE(import_done);
  EXPECT_FALSE(import_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// When `ReleaseBufferCollection()` runs while fallback `ImportBufferCollection()` is pending, the
// fallback continuation must see that the collection was released and roll back the newly
// registered `kRenderTarget` without double-releasing `kReadback`.
TEST_F(ScreenCaptureBufferCollectionMockTest,
       ReleaseDuringPendingFallbackRollsBackCompletedFallback) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  bool import_ok = true;
  executor.schedule_task(importer_
                             ->ImportBufferImage({.collection_id = collection_id,
                                                  .identifier = allocation::GenerateUniqueImageId(),
                                                  .vmo_index = 0,
                                                  .width = kWidth,
                                                  .height = kHeight})
                             .then([&](fpromise::result<>& res) {
                               import_done = true;
                               import_ok = res.is_ok();
                             }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(import_done);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Release the collection while fallback `ImportBufferCollection()` is still pending: `kReadback`
  // is released now, and `kRenderTarget` is not double-released.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // When the pending fallback `ImportBufferCollection()` completes `ok()`, the continuation sees
  // the collection was released and immediately rolls back the newly registered `kRenderTarget`
  // without releasing `kReadback` a second time.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(0);
  fallback_completer->complete_ok();
  loop_.RunUntilIdle();
  EXPECT_TRUE(import_done);
  EXPECT_FALSE(import_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// While a fallback `ImportBufferCollection()` is pending (`kReadback` still registered,
// `kRenderTarget` already removed), a second `ImportBufferImage()` must fail immediately without
// calling the renderer, releasing `kRenderTarget` again, or starting a second fallback.
TEST_F(ScreenCaptureBufferCollectionMockTest,
       SecondImportDuringPendingFallbackFailsWithoutStartingAnotherFallback) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  {
    async::Executor executor(loop_.dispatcher());
    executor.schedule_task(
        importer_->ImportBufferImage({.collection_id = collection_id,
                                      .identifier = allocation::GenerateUniqueImageId(),
                                      .vmo_index = 0,
                                      .width = kWidth,
                                      .height = kHeight}));
    loop_.RunUntilIdle();
    ASSERT_TRUE(*fallback_completer);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
    EXPECT_FALSE(
        RunPromise(importer_->ImportBufferImage({.collection_id = collection_id,
                                                 .identifier = allocation::GenerateUniqueImageId(),
                                                 .vmo_index = 1,
                                                 .width = kWidth,
                                                 .height = kHeight})));
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Tear down the pending first import when `executor` goes out of scope.
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .Times(0);
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .WillOnce(Return());
  }
  EXPECT_TRUE(fallback_completer->was_canceled());
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// Canceling `ImportBufferImage()` while fallback `ImportBufferCollection()` is still pending
// (or after `complete_error()`) must release `kReadback` once without calling
// `ReleaseBufferCollection(..., kRenderTarget)` a second time.
TEST_F(ScreenCaptureBufferCollectionMockTest, CanceledPendingFallbackReleasesReadbackOnly) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;

  for (const bool complete_with_error : {false, true}) {
    SCOPED_TRACE(::testing::Message() << "complete_with_error=" << complete_with_error);
    const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
    ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
    auto fallback_completer = ExpectRenderTargetFailureThenFallback(
        *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
        utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
    {
      async::Executor executor(loop_.dispatcher());
      executor.schedule_task(
          importer_->ImportBufferImage({.collection_id = collection_id,
                                        .identifier = allocation::GenerateUniqueImageId(),
                                        .vmo_index = 0,
                                        .width = kWidth,
                                        .height = kHeight}));
      loop_.RunUntilIdle();
      ASSERT_TRUE(*fallback_completer);
      testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

      if (complete_with_error) {
        fallback_completer->complete_error();
      }
      EXPECT_CALL(*mock_renderer_,
                  ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
          .Times(0);
      EXPECT_CALL(*mock_renderer_,
                  ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
          .WillOnce(Return());
    }
    if (!complete_with_error) {
      EXPECT_TRUE(fallback_completer->was_canceled());
    }
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .Times(0);
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .Times(0);
    importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  }
}

// Canceling `ImportBufferImage()` (e.g. `~ScreenCapture()` destroying its `executor_` on client
// disconnect) after fallback `ImportBufferCollection()` completed `ok()` before the executor
// re-polls the import task must still release both the fallback `kRenderTarget` registration and
// `kReadback`.
TEST_F(ScreenCaptureBufferCollectionMockTest, CanceledCompletedFallbackReleasesBothRegistrations) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  {
    async::Executor executor(loop_.dispatcher());
    executor.schedule_task(
        importer_->ImportBufferImage({.collection_id = collection_id,
                                      .identifier = allocation::GenerateUniqueImageId(),
                                      .vmo_index = 0,
                                      .width = kWidth,
                                      .height = kHeight}));
    loop_.RunUntilIdle();
    ASSERT_TRUE(*fallback_completer);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // `complete_ok()` posts a wakeup task on `loop_`, but `executor` is destroyed before it
    // re-polls the import task, so the task never observes the completed fallback import.
    fallback_completer->complete_ok();
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .WillOnce(Return());
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .WillOnce(Return());
  }
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// If the renderer abandons the fallback `ImportBufferCollection()` (drops its completer without
// completing), the executor destroys the import task. Tearing it down must not poll the abandoned
// fallback promise again, must release `kReadback`, and must not release a fallback `kRenderTarget`
// registration that never completed.
TEST_F(ScreenCaptureBufferCollectionMockTest, RendererAbandonedFallbackIsNotRepolled) {
  const uint32_t kWidth = 32;
  const uint32_t kHeight = 32;
  const uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  {
    testing::InSequence seq;
    (void)ExpectRenderTargetFailureThenFallback(*mock_renderer_, _, collection_id,
                                                FallbackImport::kAbandoned);
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .WillOnce(Return());
  }
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  executor.schedule_task(importer_
                             ->ImportBufferImage({.collection_id = collection_id,
                                                  .identifier = allocation::GenerateUniqueImageId(),
                                                  .vmo_index = 0,
                                                  .width = kWidth,
                                                  .height = kHeight})
                             .then([&import_done](fpromise::result<>&) { import_done = true; }));
  loop_.RunUntilIdle();
  EXPECT_FALSE(import_done);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// Releasing and re-importing the same `collection_id` while an earlier generation's fallback
// import is pending (or a queued `ImportBufferImage()` promise from the earlier generation has not
// yet been polled) must leave the re-imported collection's renderer registrations intact.
TEST_F(ScreenCaptureBufferCollectionMockTest,
       ReleaseAndReimportDuringPendingFallbackLeavesNewCollectionIntact) {
  constexpr uint32_t kWidth = 32;
  constexpr uint32_t kHeight = 32;
  constexpr uint32_t kBufferCount = 2;

  for (const bool cancel_stale_fallback : {false, true}) {
    SCOPED_TRACE(::testing::Message() << "cancel_stale_fallback=" << cancel_stale_fallback);
    const auto collection_id = allocation::GenerateUniqueBufferCollectionId();
    ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Queue an unpolled image import against generation 1 before buffer 0 starts its fallback.
    auto queued_stale_import =
        importer_->ImportBufferImage({.collection_id = collection_id,
                                      .identifier = allocation::GenerateUniqueImageId(),
                                      .vmo_index = 1,
                                      .width = kWidth,
                                      .height = kHeight});

    auto fallback_completer = ExpectRenderTargetFailureThenFallback(
        *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
        utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
    bool stale_fallback_done = false;
    bool stale_fallback_ok = true;
    std::optional<async::Executor> executor(std::in_place, loop_.dispatcher());
    executor->schedule_task(
        importer_
            ->ImportBufferImage({.collection_id = collection_id,
                                 .identifier = allocation::GenerateUniqueImageId(),
                                 .vmo_index = 0,
                                 .width = kWidth,
                                 .height = kHeight})
            .then([&](fpromise::result<>& res) {
              stale_fallback_done = true;
              stale_fallback_ok = res.is_ok();
            }));
    loop_.RunUntilIdle();
    ASSERT_FALSE(stale_fallback_done);
    ASSERT_TRUE(*fallback_completer);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Release generation 1 while its fallback is pending: releases only `kReadback`.
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .Times(0);
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .WillOnce(Return());
    importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Re-import the same `collection_id` as generation 2.
    ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Polling generation 1's queued `ImportBufferImage()` must fail without touching generation 2.
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
    EXPECT_FALSE(RunPromise(std::move(queued_stale_import)));
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Completing (with error, matching `VkRenderer` rejecting a duplicate `(collection_id,
    // kRenderTarget)` once generation 2 owns it) or canceling generation 1's pending fallback must
    // not strip generation 2's `kReadback` or `kRenderTarget` registrations.
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
    if (cancel_stale_fallback) {
      executor.reset();
      EXPECT_TRUE(fallback_completer->was_canceled());
    } else {
      fallback_completer->complete_error();
      loop_.RunUntilIdle();
      EXPECT_TRUE(stale_fallback_done);
      EXPECT_FALSE(stale_fallback_ok);
    }
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Generation 2 still has both `kRenderTarget` and `kReadback` registered: a zero-copy image
    // import succeeds and releases generation 2's `kReadback`, and releasing generation 2 then
    // releases its `kRenderTarget`.
    const allocation::ImageMetadata gen2_image = {
        .collection_id = collection_id,
        .identifier = allocation::GenerateUniqueImageId(),
        .vmo_index = 0,
        .width = kWidth,
        .height = kHeight,
    };
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(gen2_image, BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .WillOnce(Return());
    EXPECT_TRUE(RunPromise(importer_->ImportBufferImage(gen2_image)));
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
        .WillOnce(Return());
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
        .Times(0);
    importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
  }
}

// If generation 1's pending fallback completes `ok()` after generation 1 was released, re-imported
// under the same `collection_id` as generation 2, and generation 2 also entered fallback (leaving
// `(collection_id, kRenderTarget)` vacant in the renderer), generation 1's continuation must see
// the generation mismatch, roll back only its own fallback `kRenderTarget`, and leave generation
// 2's pending fallback and `kReadback` intact.
TEST_F(ScreenCaptureBufferCollectionMockTest,
       StaleCompletedFallbackRollsBackWithoutAffectingReimportedFallback) {
  constexpr uint32_t kWidth = 32;
  constexpr uint32_t kHeight = 32;
  constexpr uint32_t kBufferCount = 2;
  const auto collection_id = allocation::GenerateUniqueBufferCollectionId();

  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto gen1_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, _, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  bool gen1_done = false;
  bool gen1_ok = true;
  async::Executor gen1_executor(loop_.dispatcher());
  gen1_executor.schedule_task(
      importer_
          ->ImportBufferImage({.collection_id = collection_id,
                               .identifier = allocation::GenerateUniqueImageId(),
                               .vmo_index = 0,
                               .width = kWidth,
                               .height = kHeight})
          .then([&](fpromise::result<>& res) {
            gen1_done = true;
            gen1_ok = res.is_ok();
          }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(gen1_done);
  ASSERT_TRUE(*gen1_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Release generation 1 while its fallback is pending and re-import `collection_id` as generation
  // 2.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  ImportCollectionWithMockRenderer(collection_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Start generation 2's own fallback, vacating `(collection_id, kRenderTarget)` in `renderer_`.
  const allocation::ImageMetadata gen2_image = {
      .collection_id = collection_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };
  auto gen2_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, gen2_image, collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight, PixelFormat::kB8G8R8A8));
  bool gen2_done = false;
  bool gen2_ok = false;
  async::Executor gen2_executor(loop_.dispatcher());
  gen2_executor.schedule_task(
      importer_->ImportBufferImage(gen2_image).then([&](fpromise::result<>& res) {
        gen2_done = true;
        gen2_ok = res.is_ok();
      }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(gen2_done);
  ASSERT_TRUE(*gen2_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Generation 1's fallback now completes `ok()`: its continuation must fail on the generation
  // mismatch, roll back only its own fallback `kRenderTarget` registration, and leave generation
  // 2's `kReadback` and pending fallback intact.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .Times(0);
  gen1_completer->complete_ok();
  loop_.RunUntilIdle();
  EXPECT_TRUE(gen1_done);
  EXPECT_FALSE(gen1_ok);
  EXPECT_FALSE(gen2_done);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Generation 2's fallback completes cleanly and imports both readback and render-target images.
  {
    testing::InSequence seq;
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(gen2_image, BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(gen2_image, BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
  }
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  gen2_completer->complete_ok();
  loop_.RunUntilIdle();
  EXPECT_TRUE(gen2_done);
  EXPECT_TRUE(gen2_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  importer_->ReleaseBufferCollection(collection_id, BufferCollectionUsage::kRenderTarget);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// Destroying `importer_` without explicit `ReleaseBufferCollection()` calls must release only the
// renderer registrations still live for each collection, rather than iterating
// `buffer_collections_` and double-releasing already-released `kReadback` or failed-fallback
// registrations.
TEST_F(ScreenCaptureBufferCollectionMockTest, DestructorReleasesOnlyLiveRendererRegistrations) {
  constexpr uint32_t kWidth = 32;
  constexpr uint32_t kHeight = 32;
  constexpr uint32_t kBufferCount = 1;

  // Collection 1 (zero-copy): `kReadback` is released during `ImportBufferImage()`, leaving only
  // `kRenderTarget` live at teardown.
  const auto zero_copy_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(zero_copy_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  const allocation::ImageMetadata zero_copy_image = {
      .collection_id = zero_copy_id,
      .identifier = allocation::GenerateUniqueImageId(),
      .vmo_index = 0,
      .width = kWidth,
      .height = kHeight,
  };
  EXPECT_CALL(*mock_renderer_,
              ImportBufferImage(zero_copy_image, BufferCollectionUsage::kRenderTarget))
      .WillOnce(ReturnPromise(fpromise::ok()));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(zero_copy_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  EXPECT_TRUE(RunPromise(importer_->ImportBufferImage(zero_copy_image)));
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Collection 2 (failed fallback): `ResetRenderTargetsForReadback()` releases `kRenderTarget` and
  // rolls back `kReadback` on failure, leaving neither renderer registration live at teardown.
  const auto failed_fallback_id = allocation::GenerateUniqueBufferCollectionId();
  ImportCollectionWithMockRenderer(failed_fallback_id, kBufferCount, kWidth, kHeight);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, _, failed_fallback_id, FallbackImport::kUnallocatable);
  async::Executor executor(loop_.dispatcher());
  bool import_done = false;
  bool import_ok = true;
  executor.schedule_task(importer_
                             ->ImportBufferImage({.collection_id = failed_fallback_id,
                                                  .identifier = allocation::GenerateUniqueImageId(),
                                                  .vmo_index = 0,
                                                  .width = kWidth,
                                                  .height = kHeight})
                             .then([&](fpromise::result<>& res) {
                               import_done = true;
                               import_ok = res.is_ok();
                             }));
  loop_.RunUntilIdle();
  ASSERT_FALSE(import_done);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(failed_fallback_id, BufferCollectionUsage::kReadback))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(failed_fallback_id, BufferCollectionUsage::kRenderTarget))
      .Times(0);
  fallback_completer->complete_error();
  loop_.RunUntilIdle();
  EXPECT_TRUE(import_done);
  EXPECT_FALSE(import_ok);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Teardown must release only `zero_copy_id`'s live `kRenderTarget` registration.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(zero_copy_id, BufferCollectionUsage::kRenderTarget))
      .WillOnce(Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(zero_copy_id, BufferCollectionUsage::kReadback))
      .Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(failed_fallback_id, _)).Times(0);
  importer_.reset();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

}  // namespace screen_capture::test
