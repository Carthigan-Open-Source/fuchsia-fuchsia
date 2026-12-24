// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/screen_capture/screen_capture.h"

#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async/default.h>
#include <lib/fit/defer.h>
#include <lib/fit/result.h>
#include <lib/fpromise/bridge.h>
#include <lib/sys/cpp/testing/component_context_provider.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/buffer_collection_import_export_tokens.h>

#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/fsl/handles/object_info.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/allocation/allocator.h"
#include "src/ui/scenic/lib/allocation/buffer_collection_importer.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/buffers/buffer_collection.h"
#include "src/ui/scenic/lib/flatland/buffers/util.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_manager.h"
#include "src/ui/scenic/lib/screen_capture/tests/fallback_expectations.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/tests/utils/promise.h"

using flatland::SrcToDest;
using fuchsia_ui_composition::FrameInfo;
using fuchsia_ui_composition::GetNextFrameArgs;
using fuchsia_ui_composition::ScreenCaptureConfig;
using fuchsia_ui_composition::ScreenCaptureError;
using integration_tests::ReturnPromise;
using testing::_;

namespace screen_capture::test {

class MockScreenCaptureBufferCollectionImporter : public ScreenCaptureBufferCollectionImporter {
 public:
  MockScreenCaptureBufferCollectionImporter()
      : ScreenCaptureBufferCollectionImporter({}, nullptr) {}

  MOCK_METHOD(fpromise::promise<>, ImportBufferImage, (const allocation::ImageMetadata&),
              (override));
  MOCK_METHOD(void, ReleaseBufferImage, (allocation::GlobalImageId), (override));
};

class ScreenCaptureTest : public gtest::TestLoopFixture {
 public:
  ScreenCaptureTest() = default;
  void SetUp() override {
    renderer_ = std::make_shared<flatland::MockRenderer>();
    buffer_collection_importer_ = std::make_shared<MockScreenCaptureBufferCollectionImporter>();

    // Empty vector.
    renderables_ = {};
  }

  void TearDown() override { RunLoopUntilIdle(); }

  fit::result<ScreenCaptureError, FrameInfo> GetNextFrameWithEvent(
      screen_capture::ScreenCapture& sc, zx::event event) {
    GetNextFrameArgs frame_args;
    frame_args.event(std::move(event));

    fit::result<ScreenCaptureError, FrameInfo> response =
        fit::error(ScreenCaptureError::kBadOperation);
    bool callback_called = false;
    sc.GetNextFrame(std::move(frame_args), [&response, &callback_called](auto result) {
      response = std::move(result);
      callback_called = true;
    });
    EXPECT_TRUE(callback_called);
    return response;
  }

  fit::result<ScreenCaptureError, FrameInfo> CaptureScreen(screen_capture::ScreenCapture& sc) {
    zx::event event;
    zx::event::create(0, &event);
    auto response = GetNextFrameWithEvent(sc, std::move(event));
    RunLoopUntilIdle();
    return response;
  }

  // Configures `sc` with one buffer whose import succeeds, and returns that image's ID.
  // Reconfiguration tests call this first so a later `Configure()` starts from a configured
  // session: `GetNextFrame()` on a never-configured session already returns `kBadOperation`, which
  // would hide a `Configure()` that fails to reset the configured state.
  allocation::GlobalImageId ConfigureOneBufferSuccessfully(screen_capture::ScreenCapture& sc) {
    allocation::cpp::BufferCollectionImportExportTokens ref_pair =
        allocation::cpp::BufferCollectionImportExportTokens::New();
    ScreenCaptureConfig args;
    args.import_token(std::move(ref_pair.import_token));
    args.size(fuchsia_math::SizeU{1, 1});
    args.buffer_count(1);

    allocation::ImageMetadata metadata;
    EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
        .WillOnce(testing::DoAll(testing::SaveArg<0>(&metadata), ReturnPromise(fpromise::ok())))
        .RetiresOnSaturation();

    std::optional<fit::result<ScreenCaptureError>> configure_result;
    sc.Configure(std::move(args),
                 [&configure_result](auto result) { configure_result = std::move(result); });
    RunLoopUntilIdle();
    EXPECT_TRUE(configure_result.has_value() && configure_result->is_ok());
    EXPECT_NE(metadata.identifier, allocation::kInvalidImageId);
    return metadata.identifier;
  }

  std::vector<flatland::ResolvedLayer> GetRenderables() { return renderables_; }

 protected:
  std::shared_ptr<MockScreenCaptureBufferCollectionImporter> buffer_collection_importer_;
  std::shared_ptr<flatland::MockRenderer> renderer_;

 private:
  std::vector<flatland::ResolvedLayer> renderables_;
};

TEST_F(ScreenCaptureTest, ConfigureSuccess) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  // Check that immediately consecutive call to configure fails.
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_TRUE(result.is_error());
    configure = false;
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(configure);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, ConfigureImportFailure) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::error()));

  std::optional<fit::result<ScreenCaptureError>> configure_result;
  sc.Configure(std::move(args),
               [&configure_result](auto result) { configure_result = std::move(result); });
  RunLoopUntilIdle();
  ASSERT_TRUE(configure_result.has_value());
  ASSERT_TRUE(configure_result->is_error());
  EXPECT_EQ(configure_result->error_value(), ScreenCaptureError::kBadOperation);
}

TEST_F(ScreenCaptureTest, ConfigureMultipleBuffersPartialImportFailure) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  // Start from a configured session; reconfiguring releases its image.
  const allocation::GlobalImageId initial_image_id = ConfigureOneBufferSuccessfully(sc);
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(initial_image_id)).Times(1);

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(3);

  allocation::ImageMetadata metadata0;
  allocation::ImageMetadata metadata1;
  allocation::ImageMetadata metadata2;
  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillOnce(testing::DoAll(testing::SaveArg<0>(&metadata0), ReturnPromise(fpromise::ok())))
      .WillOnce(testing::DoAll(testing::SaveArg<0>(&metadata1), ReturnPromise(fpromise::error())))
      .WillOnce(testing::DoAll(testing::SaveArg<0>(&metadata2), ReturnPromise(fpromise::ok())));

  std::optional<fit::result<ScreenCaptureError>> configure_result;
  sc.Configure(std::move(args),
               [&configure_result](auto result) { configure_result = std::move(result); });

  // `Configure()` issues all three imports synchronously; set exact rollback expectations on the
  // two succeeded IDs (`metadata0` and `metadata2`) before `ClearImages()` runs on the executor.
  EXPECT_NE(metadata0.identifier, allocation::kInvalidImageId);
  EXPECT_NE(metadata1.identifier, allocation::kInvalidImageId);
  EXPECT_NE(metadata2.identifier, allocation::kInvalidImageId);
  EXPECT_EQ(metadata0.vmo_index, 0u);
  EXPECT_EQ(metadata1.vmo_index, 1u);
  EXPECT_EQ(metadata2.vmo_index, 2u);
  EXPECT_NE(metadata0.identifier, metadata1.identifier);
  EXPECT_NE(metadata0.identifier, metadata2.identifier);
  EXPECT_NE(metadata1.identifier, metadata2.identifier);
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(metadata0.identifier)).Times(1);
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(metadata1.identifier)).Times(0);
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(metadata2.identifier)).Times(1);

  RunLoopUntilIdle();
  ASSERT_TRUE(configure_result.has_value());
  ASSERT_TRUE(configure_result->is_error());
  EXPECT_EQ(configure_result->error_value(), ScreenCaptureError::kBadOperation);

  // The rollback must leave the session unconfigured (`kBadOperation`). A session that still
  // counted as configured, with no buffers left, would return `kBufferFull` instead.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);
  const auto& capture_result = CaptureScreen(sc);
  ASSERT_TRUE(capture_result.is_error());
  EXPECT_EQ(capture_result.error_value(), ScreenCaptureError::kBadOperation);

  // `~ScreenCapture()`'s `ClearImages()` must not release the already rolled-back images a second
  // time.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(0);
}

TEST_F(ScreenCaptureTest, ConfigureAsyncSequencingAndPendingState) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  // Start from a configured session; reconfiguring releases its image.
  const allocation::GlobalImageId initial_image_id = ConfigureOneBufferSuccessfully(sc);
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(initial_image_id)).Times(1);

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(3);

  fpromise::bridge<> bridge0;
  fpromise::bridge<> bridge1;
  fpromise::bridge<> bridge2;
  // Records when buffer 1's import promise is first polled, to check that `Configure()` does not
  // poll a later buffer's import (and its readback fallback) while buffer 0's is still pending.
  bool buffer1_polled = false;
  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillOnce(testing::Return(testing::ByMove(fpromise::promise<>(bridge0.consumer.promise()))))
      .WillOnce(testing::Return(testing::ByMove(fpromise::promise<>(
          fpromise::make_promise([&buffer1_polled, promise = bridge1.consumer.promise()]() mutable {
            buffer1_polled = true;
            return std::move(promise);
          })))))
      .WillOnce(testing::Return(testing::ByMove(fpromise::promise<>(bridge2.consumer.promise()))));

  std::optional<fit::result<ScreenCaptureError>> configure_result;
  sc.Configure(std::move(args),
               [&configure_result](auto result) { configure_result = std::move(result); });
  RunLoopUntilIdle();
  ASSERT_FALSE(configure_result.has_value());
  EXPECT_FALSE(buffer1_polled);

  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);

  // Complete buffer 2 first. Its continuation is sequenced after buffers 0 and 1, so no buffer is
  // available yet and `GetNextFrame()` fails with `kBadOperation` while still configuring.
  bridge2.completer.complete_ok();
  RunLoopUntilIdle();
  ASSERT_FALSE(configure_result.has_value());
  EXPECT_FALSE(buffer1_polled);
  {
    const auto& pending_capture = CaptureScreen(sc);
    ASSERT_TRUE(pending_capture.is_error());
    EXPECT_EQ(pending_capture.error_value(), ScreenCaptureError::kBadOperation);
  }

  // Complete buffer 0 while buffer 1 is still pending. Buffer 1's import is polled only now.
  // Buffer 0 is available, but `GetNextFrame()` must still fail without rendering, because the
  // collection is only partially imported.
  bridge0.completer.complete_ok();
  RunLoopUntilIdle();
  ASSERT_FALSE(configure_result.has_value());
  EXPECT_TRUE(buffer1_polled);
  {
    const auto& pending_capture = CaptureScreen(sc);
    ASSERT_TRUE(pending_capture.is_error());
    EXPECT_EQ(pending_capture.error_value(), ScreenCaptureError::kBadOperation);
  }

  bridge1.completer.complete_ok();
  RunLoopUntilIdle();
  ASSERT_TRUE(configure_result.has_value());
  ASSERT_TRUE(configure_result->is_ok());

  // Buffers become available in buffer order, not completion order.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(3);
  for (uint32_t expected_buffer_id = 0; expected_buffer_id < 3; ++expected_buffer_id) {
    const auto& capture = CaptureScreen(sc);
    ASSERT_TRUE(capture.is_ok());
    EXPECT_EQ(capture.value().buffer_id(), expected_buffer_id);
  }

  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(3);
}

TEST_F(ScreenCaptureTest, ConfigureWithMissingArguments) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });
  sc.Configure(ScreenCaptureConfig{}, [](auto result) {
    EXPECT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ScreenCaptureError::kMissingArgs);
  });
  RunLoopUntilIdle();
}

TEST_F(ScreenCaptureTest, ConfigureNoBuffers) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(0);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_)).Times(0);

  sc.Configure(std::move(args), [](auto result) {
    EXPECT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ScreenCaptureError::kInvalidArgs);
  });
  RunLoopUntilIdle();
}

TEST_F(ScreenCaptureTest, ConfigureTwice) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  // Configure a buffer collection with two (2) VMOs to render into for GetNextFrame().
  allocation::cpp::BufferCollectionImportExportTokens ref_pair1 =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args1;
  args1.import_token(std::move(ref_pair1.import_token));
  args1.size(fuchsia_math::SizeU{1, 1});
  args1.buffer_count(2);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool alloc_result = false;
  sc.Configure(std::move(args1), [&alloc_result](auto result) {
    EXPECT_FALSE(result.is_error());
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Request a frame in the buffer.
  const auto& response_buffer1 = CaptureScreen(sc);
  EXPECT_TRUE(response_buffer1.is_ok());

  // Create another buffer collection to render into for GetNextFrame(). This collection only has
  // one (1) VMO.
  allocation::cpp::BufferCollectionImportExportTokens ref_pair2 =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args2;
  args2.import_token(std::move(ref_pair2.import_token));
  args2.size(fuchsia_math::SizeU{1, 1});
  args2.buffer_count(1);

  // We expect that the two images created for the buffer collection will be released when we
  // configure our new buffer collection.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(2);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  alloc_result = false;
  sc.Configure(std::move(args2), [&alloc_result](auto result) {
    EXPECT_FALSE(result.is_error());
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Request a frame into new buffer.
  const auto& response1_buffer2 = CaptureScreen(sc);
  EXPECT_TRUE(response1_buffer2.is_ok());

  // As the new buffer we configured only contained 1 VMO we expect a buffer full error
  // when we request another frame without freeing the first one we got.
  const auto& response2_buffer2 = CaptureScreen(sc);
  EXPECT_TRUE(response2_buffer2.is_error());
  EXPECT_EQ(response2_buffer2.error_value(), ScreenCaptureError::kBufferFull);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, GetNextFrameNoBuffers) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });

  // Request a frame without configuring the buffers.
  const auto& result = CaptureScreen(sc);
  EXPECT_TRUE(result.is_error());
  EXPECT_EQ(result.error_value(), ScreenCaptureError::kBadOperation);
}

TEST_F(ScreenCaptureTest, GetNextFrameSuccess) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  const auto& result = CaptureScreen(sc);
  EXPECT_TRUE(result.is_ok());

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, GetNextFrameBufferFullError) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Request frame. This will use up the only buffer in the collection.
  const auto& result1 = CaptureScreen(sc);
  EXPECT_TRUE(result1.is_ok());

  // Request another frame. This should cause a buffer full error.
  const auto& result2 = CaptureScreen(sc);
  EXPECT_TRUE(result2.is_error());
  EXPECT_EQ(result2.error_value(), ScreenCaptureError::kBufferFull);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, GetNextFrameMultipleBuffers) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(2);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Request frame.
  const auto& result1 = CaptureScreen(sc);
  EXPECT_TRUE(result1.is_ok());

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Request another frame. This should fill the second buffer.
  const auto& result2 = CaptureScreen(sc);
  EXPECT_TRUE(result2.is_ok());
  EXPECT_NE(result1.value().buffer_id(), result2.value().buffer_id());

  // Ensure that the buffer images are released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(2);
}

TEST_F(ScreenCaptureTest, GetNextFrameMissingArgs) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, nullptr,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  GetNextFrameArgs frame_args;

  // Request a frame. We have not set the frame args so we expect an error.
  bool alloc_result = false;
  sc.GetNextFrame(std::move(frame_args), [&alloc_result](auto result) {
    EXPECT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ScreenCaptureError::kMissingArgs);
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, ReleaseAvailableFrame) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool alloc_result = false;
  sc.Configure(std::move(args), [&alloc_result](auto result) {
    EXPECT_FALSE(result.is_error());
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Attempt to release a frame that is not used.
  alloc_result = false;
  sc.ReleaseFrame(/*buffer_id=*/0, [&alloc_result](auto result) {
    EXPECT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ScreenCaptureError::kInvalidArgs);
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, ReleaseOutOfRangeFrame) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(1);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool alloc_result = false;
  sc.Configure(std::move(args), [&alloc_result](auto result) {
    EXPECT_FALSE(result.is_error());
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Attempt to release an index that is not within the range of valid indices for the buffer
  // collection.
  alloc_result = false;
  sc.ReleaseFrame(/*buffer_id=*/1, [&alloc_result](auto result) {
    EXPECT_TRUE(result.is_error());
    EXPECT_EQ(result.error_value(), ScreenCaptureError::kInvalidArgs);
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Ensure that the buffer image is released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCaptureTest, ReleaseFrameFromFullBuffer) {
  const uint32_t kNumBuffers = 3;
  const uint32_t kFreedBufferId = 1;
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(kNumBuffers);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillRepeatedly(ReturnPromise(fpromise::ok()));

  bool configure = false;
  sc.Configure(std::move(args), [&configure](auto result) {
    EXPECT_FALSE(result.is_error());
    configure = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(configure);

  // Fill buffers.
  for (uint32_t i = 0; i < kNumBuffers; i++) {
    // Capture call to renderer.
    EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);
    const auto& result = CaptureScreen(sc);
    EXPECT_TRUE(result.is_ok());
  }

  // Capture screen again without freeing a buffer. This should cause an error.
  const auto& result_full = CaptureScreen(sc);
  EXPECT_TRUE(result_full.is_error());
  EXPECT_EQ(result_full.error_value(), ScreenCaptureError::kBufferFull);

  // Release a buffer. After this we can call GetNextFrame() successfully again, and it should
  // fill the buffer we released.
  bool alloc_result = false;
  sc.ReleaseFrame(/*buffer_id=*/kFreedBufferId, [&alloc_result](auto result) {
    EXPECT_TRUE(result.is_ok());
    alloc_result = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(alloc_result);

  // Capture call to renderer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);

  // Now we request another frame. This should be rendered to the VMO at the index we just released.
  const auto& result_after_release = CaptureScreen(sc);
  EXPECT_TRUE(result_after_release.is_ok());
  EXPECT_EQ(kFreedBufferId, result_after_release.value().buffer_id());

  // Ensure that the buffer images are released.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(3);
}

class ScreenCaptureRealImporterTest : public gtest::TestLoopFixture {
 public:
  void SetUp() override {
    sysmem_allocator_ = utils::CreateSysmemAllocatorClient(dispatcher(), "SCTest");
    mock_renderer_ = std::make_shared<flatland::MockRenderer>();
    importer_ = std::make_shared<ScreenCaptureBufferCollectionImporter>(
        utils::CreateSysmemAllocatorClient(dispatcher(), "SCTest-importer"), mock_renderer_);
    flatland_allocator_ = std::make_shared<allocation::Allocator>(
        dispatcher(), context_provider_.context(),
        std::vector<std::shared_ptr<allocation::BufferCollectionImporter>>{},
        std::vector<std::shared_ptr<allocation::BufferCollectionImporter>>{importer_},
        utils::CreateSysmemAllocatorClient(dispatcher(), "SCTest-allocator"));
  }

  void TearDown() override { RunLoopUntilIdle(); }

 protected:
  struct AllocatedCollection {
    allocation::GlobalBufferCollectionId collection_id;
    fuchsia_ui_composition::BufferCollectionImportToken import_token;
  };

  AllocatedCollection CreateAllocatedCollection(uint32_t buffer_count, uint32_t width,
                                                uint32_t height) {
    allocation::cpp::BufferCollectionImportExportTokens ref_pair =
        allocation::cpp::BufferCollectionImportExportTokens::New();
    const allocation::GlobalBufferCollectionId collection_id =
        fsl::GetKoid(ref_pair.export_token.value().get());

    EXPECT_CALL(*mock_renderer_, ImportBufferCollection(collection_id, _, _, _, _))
        .Times(2)
        .WillRepeatedly([](allocation::GlobalBufferCollectionId,
                           fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                           fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                           allocation::BufferCollectionUsage, std::optional<fuchsia_math::SizeU>) {
          auto result = flatland::BufferCollectionInfo::New(sysmem_allocator, std::move(token));
          EXPECT_TRUE(result.is_ok());
          return fpromise::make_ok_promise();
        });

    auto [local_token, dup_token] = flatland::SysmemTokens::Create(sysmem_allocator_);
    fuchsia_ui_composition::RegisterBufferCollectionArgs rbc_args;
    rbc_args.export_token(std::move(ref_pair.export_token));
    rbc_args.buffer_collection_token2(std::move(dup_token));
    rbc_args.usages(fuchsia_ui_composition::RegisterBufferCollectionUsages::kScreenshot);

    auto [collection_client_end, collection_server_end] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollection>::Create();
    fidl::Client<fuchsia_sysmem2::BufferCollection> buffer_collection(
        std::move(collection_client_end), dispatcher());

    fidl::Arena arena;
    EXPECT_TRUE(sysmem_allocator_
                    ->BindSharedCollection(
                        fuchsia_sysmem2::wire::AllocatorBindSharedCollectionRequest::Builder(arena)
                            .token(std::move(local_token))
                            .buffer_collection_request(std::move(collection_server_end))
                            .Build())
                    .ok());

    fuchsia_sysmem2::BufferCollectionSetConstraintsRequest set_constraints_request;
    set_constraints_request.constraints(
        utils::CreateDefaultConstraints(buffer_count, width, height));
    EXPECT_TRUE(buffer_collection->SetConstraints(std::move(set_constraints_request)).is_ok());

    bool registered = false;
    flatland_allocator_->RegisterBufferCollection(std::move(rbc_args), [&registered](auto result) {
      EXPECT_TRUE(result.is_ok());
      registered = true;
    });

    bool allocated = false;
    buffer_collection->WaitForAllBuffersAllocated().Then([&allocated](auto& result) {
      EXPECT_TRUE(result.is_ok());
      EXPECT_TRUE(result.is_ok() && result->buffer_collection_info().has_value());
      allocated = true;
    });

    while (!registered || !allocated) {
      RunLoopUntilIdle();
    }
    EXPECT_TRUE(buffer_collection->Release().is_ok());
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    return {
        .collection_id = collection_id,
        .import_token = std::move(ref_pair.import_token),
    };
  }

  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  std::shared_ptr<flatland::MockRenderer> mock_renderer_;
  std::shared_ptr<ScreenCaptureBufferCollectionImporter> importer_;
  sys::testing::ComponentContextProvider context_provider_;
  // Declared after `importer_` and `context_provider_` so `~Allocator()` releases any remaining
  // collections while `importer_` and the dispatcher are still alive.
  std::shared_ptr<allocation::Allocator> flatland_allocator_;
};

// Destroying `ScreenCapture` after `Configure()` schedules `join_promise`, before that task polls,
// must release prior images with zero `ImportBufferImage()` calls for the new collection and drop
// `keepalive_import_token` so `Allocator` releases both registrations of the new collection.
TEST_F(ScreenCaptureRealImporterTest, DestroyBeforeConfigureImportTaskRuns) {
  auto sc = std::make_unique<screen_capture::ScreenCapture>(
      importer_, mock_renderer_, []() { return std::vector<flatland::ResolvedLayer>{}; });

  constexpr uint32_t kWidth = 1;
  constexpr uint32_t kHeight = 1;
  const auto in_collection = [](allocation::GlobalBufferCollectionId collection_id,
                                uint32_t vmo_index) {
    return testing::AllOf(testing::Field(&allocation::ImageMetadata::collection_id, collection_id),
                          testing::Field(&allocation::ImageMetadata::vmo_index, vmo_index));
  };

  AllocatedCollection first = CreateAllocatedCollection(1, kWidth, kHeight);
  allocation::GlobalImageId first_image_id = allocation::kInvalidImageId;
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(in_collection(first.collection_id, 0u),
                                                 allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce([&first_image_id](const allocation::ImageMetadata& metadata,
                                  allocation::BufferCollectionUsage) {
        first_image_id = metadata.identifier;
        return fpromise::make_ok_promise();
      });
  EXPECT_CALL(
      *mock_renderer_,
      ReleaseBufferCollection(first.collection_id, allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(first.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());

  bool first_configured = false;
  {
    ScreenCaptureConfig args;
    args.import_token(std::move(first.import_token));
    args.size(fuchsia_math::SizeU{kWidth, kHeight});
    args.buffer_count(1);
    sc->Configure(std::move(args), [&first_configured](auto result) {
      EXPECT_TRUE(result.is_ok());
      first_configured = true;
    });
  }
  RunLoopUntilIdle();
  ASSERT_TRUE(first_configured);
  ASSERT_NE(first_image_id, allocation::kInvalidImageId);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Reconfigure with a second collection: `Configure()` synchronously releases `first_image_id` and
  // queues `join_promise` without invoking `renderer_->ImportBufferImage()`.
  AllocatedCollection second = CreateAllocatedCollection(2, kWidth, kHeight);
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(first_image_id)).WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);
  {
    ScreenCaptureConfig args;
    args.import_token(std::move(second.import_token));
    args.size(fuchsia_math::SizeU{kWidth, kHeight});
    args.buffer_count(2);
    sc->Configure(std::move(args), [](auto) {});
  }
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Destroying `sc` before `join_promise` polls cancels the task with zero `ImportBufferImage()`
  // calls and drops `keepalive_import_token` so `Allocator` releases `second`'s registrations.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(second.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());
  EXPECT_CALL(
      *mock_renderer_,
      ReleaseBufferCollection(second.collection_id, allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());

  sc.reset();
  RunLoopUntilIdle();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// Destroying `ScreenCapture` while buffer 0's fallback `ImportBufferCollection()` is pending must
// cancel the fallback completer, release `kReadback` once, and never import buffer 1 or leak a
// fallback `kRenderTarget` registration.
TEST_F(ScreenCaptureRealImporterTest, DestroyDuringPendingFallbackImport) {
  auto sc = std::make_unique<screen_capture::ScreenCapture>(
      importer_, mock_renderer_, []() { return std::vector<flatland::ResolvedLayer>{}; });

  constexpr uint32_t kBufferCount = 2;
  constexpr uint32_t kWidth = 1;
  constexpr uint32_t kHeight = 1;
  AllocatedCollection collection = CreateAllocatedCollection(kBufferCount, kWidth, kHeight);

  auto fallback_completer = ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
      collection.collection_id, FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(kBufferCount, kWidth, kHeight));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .Times(0);

  bool configure_completed = false;
  {
    ScreenCaptureConfig args;
    args.import_token(std::move(collection.import_token));
    args.size(fuchsia_math::SizeU{kWidth, kHeight});
    args.buffer_count(kBufferCount);
    sc->Configure(std::move(args), [&configure_completed](auto) { configure_completed = true; });
  }
  RunLoopUntilIdle();
  EXPECT_FALSE(configure_completed);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .Times(0);

  sc.reset();
  EXPECT_TRUE(fallback_completer->was_canceled());
  RunLoopUntilIdle();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

TEST_F(ScreenCaptureTest, GetNextFrameIsolatesRendererReleaseFenceFromClientEvent) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.size(fuchsia_math::SizeU{1, 1});
  args.buffer_count(2);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  std::optional<fit::result<ScreenCaptureError>> configure_result;
  sc.Configure(std::move(args),
               [&configure_result](auto result) { configure_result = std::move(result); });
  RunLoopUntilIdle();
  ASSERT_TRUE(configure_result.has_value() && configure_result->is_ok());

  zx::event client_event_1;
  ASSERT_EQ(zx::event::create(0, &client_event_1), ZX_OK);
  zx::event client_event_1_dup;
  ASSERT_EQ(client_event_1.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_1_dup), ZX_OK);

  zx::event client_event_2;
  ASSERT_EQ(zx::event::create(0, &client_event_2), ZX_OK);
  zx::event client_event_2_dup;
  ASSERT_EQ(client_event_2.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_2_dup), ZX_OK);

  // Pre-signal `client_event_1` before calling `GetNextFrame()` to verify `GetNextFrame()` clears
  // any pre-existing signal before starting the frame.
  ASSERT_EQ(client_event_1_dup.signal(0, ZX_EVENT_SIGNALED), ZX_OK);

  zx::event fence_1;
  zx::event fence_2;
  EXPECT_CALL(*renderer_, Render(_, _, _))
      .WillOnce([&fence_1](const allocation::ImageMetadata&,
                           std::span<const flatland::ResolvedLayer>,
                           const flatland::Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 1u);
        ASSERT_EQ(render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS, &fence_1), ZX_OK);
      })
      .WillOnce([&fence_2](const allocation::ImageMetadata&,
                           std::span<const flatland::ResolvedLayer>,
                           const flatland::Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 1u);
        ASSERT_EQ(render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS, &fence_2), ZX_OK);
      });

  ASSERT_TRUE(GetNextFrameWithEvent(sc, std::move(client_event_1)).is_ok());
  RunLoopUntilIdle();
  ASSERT_TRUE(fence_1.is_valid());
  EXPECT_EQ(sc.pending_frame_waits_for_testing(), 1u);

  // The renderer must receive a private release fence distinct from the client's event handle, and
  // the client event must have been unsignaled prior to rendering completion.
  EXPECT_NE(fsl::GetKoid(fence_1.get()), fsl::GetKoid(client_event_1_dup.get()));
  EXPECT_EQ(client_event_1_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);

  // Signaling the client's event handle from the client side must not signal the renderer's
  // internal release fence.
  ASSERT_EQ(client_event_1_dup.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  EXPECT_EQ(fence_1.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
  ASSERT_EQ(client_event_1_dup.signal(ZX_EVENT_SIGNALED, 0), ZX_OK);

  // Start a second frame while the first is still in flight so both waits are tracked concurrently.
  ASSERT_TRUE(GetNextFrameWithEvent(sc, std::move(client_event_2)).is_ok());
  ASSERT_TRUE(fence_2.is_valid());
  EXPECT_EQ(sc.pending_frame_waits_for_testing(), 2u);

  // Signal the second internal release fence before the first to verify each wait erases its own
  // entry rather than popping the front of the list.
  ASSERT_EQ(fence_2.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(client_event_2_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(client_event_1_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
  EXPECT_EQ(sc.pending_frame_waits_for_testing(), 1u);

  ASSERT_EQ(fence_1.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(client_event_1_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(sc.pending_frame_waits_for_testing(), 0u);

  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(2);
}

TEST_F(ScreenCaptureTest, GetNextFrameForwardsSynchronousRendererSignal) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });
  const allocation::GlobalImageId image_id = ConfigureOneBufferSuccessfully(sc);

  zx::event client_event;
  ASSERT_EQ(zx::event::create(0, &client_event), ZX_OK);
  zx::event client_event_dup;
  ASSERT_EQ(client_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_dup), ZX_OK);

  EXPECT_CALL(*renderer_, Render(_, _, _))
      .WillOnce([](const allocation::ImageMetadata&, std::span<const flatland::ResolvedLayer>,
                   const flatland::Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 1u);
        ASSERT_EQ(render_args.release_fences[0].signal(0, ZX_EVENT_SIGNALED), ZX_OK);
      });

  GetNextFrameArgs frame_args;
  frame_args.event(std::move(client_event));
  bool callback_called = false;
  sc.GetNextFrame(std::move(frame_args), [&client_event_dup, &callback_called](auto result) {
    callback_called = true;
    EXPECT_TRUE(result.is_ok());
    // Synchronous completion must be forwarded to `client_event` before `callback` runs.
    EXPECT_EQ(client_event_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
              ZX_OK);
  });
  EXPECT_TRUE(callback_called);
  EXPECT_EQ(sc.pending_frame_waits_for_testing(), 0u);

  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
}

TEST_F(ScreenCaptureTest, GetNextFrameRejectsUnsignalableEvent) {
  screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                   [this]() { return this->GetRenderables(); });
  const allocation::GlobalImageId image_id = ConfigureOneBufferSuccessfully(sc);

  zx::event event;
  ASSERT_EQ(zx::event::create(0, &event), ZX_OK);
  zx::event event_without_signal;
  ASSERT_EQ(event.duplicate(ZX_DEFAULT_EVENT_RIGHTS & ~ZX_RIGHT_SIGNAL, &event_without_signal),
            ZX_OK);

  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(0);

  // Both an event lacking `ZX_RIGHT_SIGNAL` and an invalid event handle must be rejected.
  struct RejectedEventCase {
    const char* name;
    zx::event event;
  };
  std::vector<RejectedEventCase> rejected_cases;
  rejected_cases.push_back({"missing_signal_right", std::move(event_without_signal)});
  rejected_cases.push_back({"invalid_handle", zx::event()});
  for (auto& test_case : rejected_cases) {
    SCOPED_TRACE(test_case.name);
    const auto response = GetNextFrameWithEvent(sc, std::move(test_case.event));
    RunLoopUntilIdle();
    ASSERT_TRUE(response.is_error());
    EXPECT_EQ(response.error_value(), ScreenCaptureError::kInvalidArgs);
  }

  // Because the invalid calls were rejected before consuming a buffer, a subsequent valid call must
  // still succeed with the single configured buffer.
  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(1);
  const auto valid_result = CaptureScreen(sc);
  EXPECT_TRUE(valid_result.is_ok());

  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
}

TEST_F(ScreenCaptureTest, DestructionCancelsPendingFrameWaitCleanly) {
  zx::event client_event;
  ASSERT_EQ(zx::event::create(0, &client_event), ZX_OK);
  zx::event client_event_dup;
  ASSERT_EQ(client_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_dup), ZX_OK);
  zx::event captured_renderer_fence;

  {
    screen_capture::ScreenCapture sc(buffer_collection_importer_, renderer_,
                                     [this]() { return this->GetRenderables(); });
    const allocation::GlobalImageId image_id = ConfigureOneBufferSuccessfully(sc);

    EXPECT_CALL(*renderer_, Render(_, _, _))
        .WillOnce([&captured_renderer_fence](const allocation::ImageMetadata&,
                                             std::span<const flatland::ResolvedLayer>,
                                             const flatland::Renderer::RenderArgs& render_args) {
          ASSERT_EQ(render_args.release_fences.size(), 1u);
          ASSERT_EQ(render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS,
                                                            &captured_renderer_fence),
                    ZX_OK);
        });

    const auto response = GetNextFrameWithEvent(sc, std::move(client_event));
    ASSERT_TRUE(response.is_ok());
    ASSERT_TRUE(captured_renderer_fence.is_valid());

    EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
  }

  // Signaling the renderer's release fence after `ScreenCapture` is destroyed must not cause a
  // use-after-free or signal `client_event_dup`.
  ASSERT_EQ(captured_renderer_fence.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(client_event_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
}

TEST_F(ScreenCaptureTest, ClientDestructionPreservesSharedPendingFrameWait) {
  screen_capture::ScreenCapture::PendingFrameWaits shared_pending_waits;

  zx::event client_event;
  ASSERT_EQ(zx::event::create(0, &client_event), ZX_OK);
  zx::event client_event_dup;
  ASSERT_EQ(client_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_dup), ZX_OK);
  zx::event captured_renderer_fence;

  {
    screen_capture::ScreenCapture sc(
        buffer_collection_importer_, renderer_, [this]() { return this->GetRenderables(); },
        &shared_pending_waits);
    const allocation::GlobalImageId image_id = ConfigureOneBufferSuccessfully(sc);

    EXPECT_CALL(*renderer_, Render(_, _, _))
        .WillOnce([&captured_renderer_fence](const allocation::ImageMetadata&,
                                             std::span<const flatland::ResolvedLayer>,
                                             const flatland::Renderer::RenderArgs& render_args) {
          ASSERT_EQ(render_args.release_fences.size(), 1u);
          ASSERT_EQ(render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS,
                                                            &captured_renderer_fence),
                    ZX_OK);
        });

    const auto response = GetNextFrameWithEvent(sc, std::move(client_event));
    ASSERT_TRUE(response.is_ok());
    ASSERT_TRUE(captured_renderer_fence.is_valid());

    EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
  }

  // Destroying a manager-created `ScreenCapture` while a wait is in flight must keep the wait alive
  // in the shared container so one-shot clients closing their channel still receive the completion
  // signal.
  EXPECT_EQ(shared_pending_waits.size_for_testing(), 1u);
  ASSERT_EQ(captured_renderer_fence.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(client_event_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(shared_pending_waits.size_for_testing(), 0u);
}

TEST_F(ScreenCaptureTest, GetNextFrameHandlesDispatcherShutdownAndWaitBeginFailure) {
  async::Loop temp_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  async_dispatcher_t* prev_dispatcher = async_get_default_dispatcher();
  std::optional<screen_capture::ScreenCapture> sc;
  {
    async_set_default_dispatcher(temp_loop.dispatcher());
    auto restore_dispatcher =
        fit::defer([prev_dispatcher]() { async_set_default_dispatcher(prev_dispatcher); });
    sc.emplace(buffer_collection_importer_, renderer_, [this]() { return this->GetRenderables(); });
  }
  // Restore the live test dispatcher before `temp_loop.Shutdown()` so lazy `LogSink` setup during
  // `FX_LOGS(ERROR)` binds to a live dispatcher while `sc`'s `async::Executor` keeps using
  // `temp_loop.dispatcher()`.

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig config_args;
  config_args.import_token(std::move(ref_pair.import_token));
  config_args.size(fuchsia_math::SizeU{1, 1});
  config_args.buffer_count(2);

  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .Times(2)
      .WillRepeatedly(ReturnPromise(fpromise::ok()));
  std::optional<fit::result<ScreenCaptureError>> configure_result;
  sc->Configure(std::move(config_args),
                [&configure_result](auto result) { configure_result = std::move(result); });
  temp_loop.RunUntilIdle();
  ASSERT_TRUE(configure_result.has_value() && configure_result->is_ok());

  zx::event client_event_1;
  ASSERT_EQ(zx::event::create(0, &client_event_1), ZX_OK);
  zx::event client_event_1_dup;
  ASSERT_EQ(client_event_1.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_1_dup), ZX_OK);

  EXPECT_CALL(*renderer_, Render(_, _, _)).Times(2);

  ASSERT_TRUE(GetNextFrameWithEvent(*sc, std::move(client_event_1)).is_ok());
  EXPECT_EQ(sc->pending_frame_waits_for_testing(), 1u);

  // Shutting down the dispatcher invokes the armed wait with `ZX_ERR_CANCELED`: `client_event_1`
  // must stay unsignaled and the pending wait entry must be erased.
  temp_loop.Shutdown();
  EXPECT_EQ(client_event_1_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_ERR_TIMED_OUT);
  EXPECT_EQ(sc->pending_frame_waits_for_testing(), 0u);

  // Calling `GetNextFrame()` after dispatcher shutdown fails `wait.Begin()`, erases the entry, and
  // reports `kBadOperation`.
  zx::event client_event_2;
  ASSERT_EQ(zx::event::create(0, &client_event_2), ZX_OK);
  const auto post_shutdown_result = GetNextFrameWithEvent(*sc, std::move(client_event_2));
  ASSERT_TRUE(post_shutdown_result.is_error());
  EXPECT_EQ(post_shutdown_result.error_value(), ScreenCaptureError::kBadOperation);
  EXPECT_EQ(sc->pending_frame_waits_for_testing(), 0u);

  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(_)).Times(2);
}

TEST_F(ScreenCaptureTest, ScreenCaptureManagerForwardsSignalAfterClientDisconnect) {
  ScreenCaptureManager manager(renderer_, buffer_collection_importer_,
                               [this]() { return this->GetRenderables(); });

  auto [client_end, server_end] = fidl::Endpoints<fuchsia_ui_composition::ScreenCapture>::Create();
  manager.CreateClient(std::move(server_end));
  fidl::Client<fuchsia_ui_composition::ScreenCapture> client(std::move(client_end), dispatcher());

  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();
  ScreenCaptureConfig config_args;
  config_args.import_token(std::move(ref_pair.import_token));
  config_args.size(fuchsia_math::SizeU{1, 1});
  config_args.buffer_count(1);

  allocation::GlobalImageId image_id = allocation::kInvalidImageId;
  EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
      .WillOnce([&image_id](const allocation::ImageMetadata& metadata) {
        image_id = metadata.identifier;
        return fpromise::make_ok_promise();
      });
  std::optional<bool> configure_ok;
  client->Configure(std::move(config_args)).Then([&configure_ok](auto& result) {
    configure_ok = result.is_ok();
  });
  RunLoopUntilIdle();
  ASSERT_EQ(configure_ok, std::optional<bool>(true));

  zx::event client_event;
  ASSERT_EQ(zx::event::create(0, &client_event), ZX_OK);
  zx::event client_event_dup;
  ASSERT_EQ(client_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_dup), ZX_OK);
  zx::event renderer_fence;
  EXPECT_CALL(*renderer_, Render(_, _, _))
      .WillOnce([&renderer_fence](const allocation::ImageMetadata&,
                                  std::span<const flatland::ResolvedLayer>,
                                  const flatland::Renderer::RenderArgs& render_args) {
        ASSERT_EQ(render_args.release_fences.size(), 1u);
        ASSERT_EQ(render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS, &renderer_fence),
                  ZX_OK);
      });

  GetNextFrameArgs frame_args;
  frame_args.event(std::move(client_event));
  std::optional<bool> frame_ok;
  client->GetNextFrame(std::move(frame_args)).Then([&frame_ok](auto& result) {
    frame_ok = result.is_ok();
  });
  RunLoopUntilIdle();
  ASSERT_EQ(frame_ok, std::optional<bool>(true));
  ASSERT_TRUE(renderer_fence.is_valid());
  EXPECT_EQ(manager.pending_frame_waits_for_testing(), 1u);

  // Close the FIDL client channel before `renderer_fence` signals: the manager's shared wait must
  // survive `ScreenCapture` destruction and still forward the signal to `client_event_dup`.
  EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
  client = {};
  RunLoopUntilIdle();
  EXPECT_EQ(manager.pending_frame_waits_for_testing(), 1u);

  ASSERT_EQ(renderer_fence.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
  RunLoopUntilIdle();
  EXPECT_EQ(client_event_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
            ZX_OK);
  EXPECT_EQ(manager.pending_frame_waits_for_testing(), 0u);
}

TEST_F(ScreenCaptureTest, ScreenCaptureManagerDestructionCancelsPendingWaits) {
  for (const bool disconnect_before_destroy : {false, true}) {
    SCOPED_TRACE(disconnect_before_destroy ? "after_disconnect" : "while_connected");

    zx::event client_event;
    ASSERT_EQ(zx::event::create(0, &client_event), ZX_OK);
    zx::event client_event_dup;
    ASSERT_EQ(client_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &client_event_dup), ZX_OK);
    zx::event renderer_fence;
    fidl::Client<fuchsia_ui_composition::ScreenCapture> client;
    allocation::GlobalImageId image_id = allocation::kInvalidImageId;
    std::weak_ptr<int> renderables_token_weak;

    {
      auto renderables_token = std::make_shared<int>(0);
      renderables_token_weak = renderables_token;
      ScreenCaptureManager manager(
          renderer_, buffer_collection_importer_,
          [this, token = std::move(renderables_token)]() { return this->GetRenderables(); });
      auto [client_end, server_end] =
          fidl::Endpoints<fuchsia_ui_composition::ScreenCapture>::Create();
      manager.CreateClient(std::move(server_end));
      client.Bind(std::move(client_end), dispatcher());

      allocation::cpp::BufferCollectionImportExportTokens ref_pair =
          allocation::cpp::BufferCollectionImportExportTokens::New();
      ScreenCaptureConfig config_args;
      config_args.import_token(std::move(ref_pair.import_token));
      config_args.size(fuchsia_math::SizeU{1, 1});
      config_args.buffer_count(1);

      EXPECT_CALL(*buffer_collection_importer_, ImportBufferImage(_))
          .WillOnce([&image_id](const allocation::ImageMetadata& metadata) {
            image_id = metadata.identifier;
            return fpromise::make_ok_promise();
          });
      std::optional<bool> configure_ok;
      client->Configure(std::move(config_args)).Then([&configure_ok](auto& result) {
        configure_ok = result.is_ok();
      });
      RunLoopUntilIdle();
      ASSERT_EQ(configure_ok, std::optional<bool>(true));

      EXPECT_CALL(*renderer_, Render(_, _, _))
          .WillOnce([&renderer_fence](const allocation::ImageMetadata&,
                                      std::span<const flatland::ResolvedLayer>,
                                      const flatland::Renderer::RenderArgs& render_args) {
            ASSERT_EQ(render_args.release_fences.size(), 1u);
            ASSERT_EQ(
                render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS, &renderer_fence),
                ZX_OK);
          });

      GetNextFrameArgs frame_args;
      frame_args.event(std::move(client_event));
      std::optional<bool> frame_ok;
      client->GetNextFrame(std::move(frame_args)).Then([&frame_ok](auto& result) {
        frame_ok = result.is_ok();
      });
      RunLoopUntilIdle();
      ASSERT_EQ(frame_ok, std::optional<bool>(true));
      ASSERT_TRUE(renderer_fence.is_valid());
      EXPECT_EQ(manager.pending_frame_waits_for_testing(), 1u);

      EXPECT_CALL(*buffer_collection_importer_, ReleaseBufferImage(image_id)).Times(1);
      if (disconnect_before_destroy) {
        client = {};
        RunLoopUntilIdle();
        EXPECT_EQ(manager.pending_frame_waits_for_testing(), 1u);
      }
    }

    // `GetRenderables` captures (such as `Engine` and `FlatlandManager`) must be released
    // synchronously when `manager` is destroyed, before asynchronous FIDL teardown runs.
    EXPECT_TRUE(renderables_token_weak.expired());

    // Drain asynchronous FIDL binding teardown (`~ScreenCapture()`) after `~ScreenCaptureManager()`
    // has destroyed `pending_frame_waits_`, then signal `renderer_fence`: neither crashes nor
    // signals `client_event_dup`.
    RunLoopUntilIdle();
    ASSERT_EQ(renderer_fence.signal(0, ZX_EVENT_SIGNALED), ZX_OK);
    RunLoopUntilIdle();
    EXPECT_EQ(client_event_dup.wait_one(ZX_EVENT_SIGNALED, zx::time::infinite_past(), nullptr),
              ZX_ERR_TIMED_OUT);
  }
}

}  // namespace screen_capture::test
