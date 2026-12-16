// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/screen_capture/screen_capture.h"

#include <lib/fit/result.h>
#include <lib/fpromise/bridge.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/ui/scenic/cpp/buffer_collection_import_export_tokens.h>

#include <optional>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/allocation/image_metadata.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"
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

  fit::result<ScreenCaptureError, FrameInfo> CaptureScreen(screen_capture::ScreenCapture& sc) {
    GetNextFrameArgs frame_args;
    zx::event event;
    zx::event::create(0, &event);
    frame_args.event(std::move(event));

    fit::result<ScreenCaptureError, FrameInfo> response =
        fit::error(ScreenCaptureError::kBadOperation);
    bool alloc_result = false;
    sc.GetNextFrame(std::move(frame_args), [&response, &alloc_result](auto result) {
      response = std::move(result);
      alloc_result = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(alloc_result);
    return response;
  }

  // Configures `sc` with one buffer whose import succeeds, and returns that image's ID. Tests call
  // this first so a later `Configure()` starts from a configured session: `GetNextFrame()` on a
  // never-configured session already returns `kBadOperation`, which would hide a `Configure()`
  // that fails to reset the configured state.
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

}  // namespace screen_capture::test
