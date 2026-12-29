// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/engine-driver-client-fidl.h"

#include <fidl/fuchsia.hardware.display.types/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>

#include <optional>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/graphics/display/drivers/coordinator/driver-display-config.h"
#include "src/graphics/display/drivers/coordinator/testing/deferred-import-image-reply.h"
#include "src/graphics/display/drivers/coordinator/testing/mock-engine-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/color-conversion.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-layer.h"
#include "src/graphics/display/lib/api-types/cpp/mode-id.h"
#include "src/lib/testing/predicates/status.h"

namespace display_coordinator {

namespace {

class EngineDriverClientFidlTest : public ::testing::Test {
 public:
  void TearDown() override { mock_.CheckAllCallsReplayed(); }

  fdf::ClientEnd<fuchsia_hardware_display_engine::Engine> Connect() {
    auto [client, server] = fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
    fdf::BindServer(engine_dispatcher_->get(), std::move(server), &mock_);
    return std::move(client);
  }

  // Runs `task` on the client's dispatcher, the way the coordinator uses the
  // client, and returns after `task` has run.
  //
  // Unlike `fdf::RunOnDispatcherSync()`, this checks that the task was posted,
  // so a failed post fails the test instead of hanging it.
  void RunOnClientDispatcher(fit::closure task) {
    bool task_done = false;
    ASSERT_OK(async::PostTask(driver_runtime_.GetForegroundDispatcher()->async_dispatcher(), [&] {
      task();
      task_done = true;
    }));
    driver_runtime_.RunUntil([&] { return task_done; });
  }

  // Calls the asynchronous `ImportImage()` from a task on the client's
  // dispatcher, and returns the result passed to its callback.
  //
  // Once the client's dispatcher is idle, the driver runtime may deliver the
  // reply on the mock engine's thread. `callback_called` orders the write to
  // `result` before this method reads it.
  zx::result<display::DriverImageId> ImportImageOnClientDispatcher(
      const display::ImageMetadata& image_metadata, display::DriverBufferCollectionId collection_id,
      uint32_t index) {
    fdf_dispatcher_t* const client_dispatcher = driver_runtime_.GetForegroundDispatcher()->get();
    std::optional<zx::result<display::DriverImageId>> result;
    libsync::Completion callback_called;
    RunOnClientDispatcher([&] {
      fidl_client_.ImportImage(image_metadata, collection_id, index,
                               [&](zx::result<display::DriverImageId> import_result) {
                                 EXPECT_EQ(fdf_dispatcher_get_current_dispatcher(),
                                           client_dispatcher);
                                 EXPECT_FALSE(callback_called.signaled());
                                 result = import_result;
                                 callback_called.Signal();
                               });
      EXPECT_FALSE(callback_called.signaled());
    });

    driver_runtime_.RunUntil([&] { return callback_called.signaled(); });
    return *result;
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;

  // The client under test is bound to the foreground dispatcher, which runs on
  // the test thread. The mock engine runs on a background dispatcher, so it can
  // reply while a blocking call holds the test thread.
  fdf::UnownedSynchronizedDispatcher engine_dispatcher_{
      driver_runtime_.StartBackgroundDispatcher()};

  testing::MockEngineFidl mock_;
  EngineDriverClientFidl fidl_client_{Connect(), driver_runtime_.GetForegroundDispatcher()};
};

TEST_F(EngineDriverClientFidlTest, CompleteCoordinatorConnection) {
  constexpr display::EngineInfo kEngineInfo({
      .max_layer_count = 3,
      .max_connected_display_count = 1,
      .is_capture_supported = true,
      .is_split_vsync_supported = true,
  });

  mock_.ExpectCompleteCoordinatorConnection(
      [kEngineInfo](
          fuchsia_hardware_display_engine::wire::EngineCompleteCoordinatorConnectionRequest*
              request,
          fdf::Arena& arena,
          testing::MockEngineFidl::CompleteCoordinatorConnectionCompleter::Sync& completer) {
        completer.buffer(arena).Reply(kEngineInfo.ToFidl());
      });

  auto [listener_client, listener_server] =
      fdf::Endpoints<fuchsia_hardware_display_engine::EngineListener>::Create();
  display::EngineInfo result =
      fidl_client_.CompleteCoordinatorConnection(std::move(listener_client));
  EXPECT_EQ(result, kEngineInfo);
}

TEST_F(EngineDriverClientFidlTest, DestroyAfterDispatcherShutdown) {
  std::optional<EngineDriverClientFidl> fidl_client;
  fidl_client.emplace(Connect(), driver_runtime_.GetForegroundDispatcher());

  driver_runtime_.ResetForegroundDispatcher(/*post_shutdown=*/[] {});
  fidl_client.reset();
}

TEST_F(EngineDriverClientFidlTest, UnsetListener) {
  mock_.ExpectUnsetListener(
      [](fdf::Arena& arena, testing::MockEngineFidl::UnsetListenerCompleter::Sync& completer) {});

  fidl_client_.UnsetListener();
}

TEST_F(EngineDriverClientFidlTest, ImportBufferCollection) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();

  mock_.ExpectImportBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineImportBufferCollectionRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ImportBufferCollectionCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.ImportBufferCollection(kCollectionId, std::move(token_client)));
}

TEST_F(EngineDriverClientFidlTest, ReleaseBufferCollectionSuccess) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);

  mock_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.ReleaseBufferCollection(kCollectionId));
}

TEST_F(EngineDriverClientFidlTest, ReleaseBufferCollectionFailure) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);

  mock_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<> result = fidl_client_.ReleaseBufferCollection(kCollectionId);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncSuccess) {
  static constexpr display::DriverImageId kImageId(1);
  static constexpr display::DriverBufferCollectionId kCollectionId(2);
  static constexpr uint32_t kIndex = 3;
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  mock_.ExpectImportImage(
      [](fuchsia_hardware_display_engine::wire::EngineImportImageRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::ImportImageCompleter::Sync& completer) {
        EXPECT_EQ(request->image_metadata.dimensions.width,
                  static_cast<uint32_t>(kMetadata.dimensions().width()));
        EXPECT_EQ(request->image_metadata.dimensions.height,
                  static_cast<uint32_t>(kMetadata.dimensions().height()));
        EXPECT_EQ(display::ImageTilingType(request->image_metadata.tiling_type),
                  kMetadata.tiling_type());
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(request->buffer_collection_index, kIndex);
        completer.buffer(arena).ReplySuccess(kImageId.ToFidl());
      });

  zx::result<display::DriverImageId> result =
      ImportImageOnClientDispatcher(kMetadata, kCollectionId, kIndex);
  ASSERT_OK(result);
  EXPECT_EQ(result.value(), kImageId);
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncFailure) {
  static constexpr display::DriverBufferCollectionId kCollectionId(2);
  static constexpr uint32_t kIndex = 3;
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  mock_.ExpectImportImage(
      [](fuchsia_hardware_display_engine::wire::EngineImportImageRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::ImportImageCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(request->buffer_collection_index, kIndex);
        completer.buffer(arena).ReplyError(ZX_ERR_SHOULD_WAIT);
      });

  zx::result<display::DriverImageId> result =
      ImportImageOnClientDispatcher(kMetadata, kCollectionId, kIndex);
  EXPECT_STATUS(result, zx::error(ZX_ERR_SHOULD_WAIT));
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncRepliesInAnyOrder) {
  static constexpr display::DriverImageId kFirstImageId(1);
  static constexpr display::DriverImageId kSecondImageId(2);
  static constexpr display::DriverBufferCollectionId kCollectionId(3);
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  testing::DeferredImportImageReply first_import;
  testing::DeferredImportImageReply second_import;
  mock_.ExpectImportImage(first_import.Checker());
  mock_.ExpectImportImage(second_import.Checker());

  std::optional<zx::result<display::DriverImageId>> first_result;
  std::optional<zx::result<display::DriverImageId>> second_result;
  fidl_client_.ImportImage(
      kMetadata, kCollectionId, /*index=*/0,
      [&](zx::result<display::DriverImageId> result) { first_result = result; });
  fidl_client_.ImportImage(
      kMetadata, kCollectionId, /*index=*/1,
      [&](zx::result<display::DriverImageId> result) { second_result = result; });

  first_import.WaitUntilReceived();
  second_import.ReplySuccess(kSecondImageId);
  driver_runtime_.RunUntil([&] { return second_result.has_value(); });
  EXPECT_FALSE(first_result.has_value());
  ASSERT_OK(*second_result);
  EXPECT_EQ(second_result->value(), kSecondImageId);

  first_import.ReplySuccess(kFirstImageId);
  driver_runtime_.RunUntil([&] { return first_result.has_value(); });
  ASSERT_OK(*first_result);
  EXPECT_EQ(first_result->value(), kFirstImageId);
}

TEST_F(EngineDriverClientFidlTest, CallsCompleteWhileImportImageAsyncOutstanding) {
  static constexpr display::DriverImageId kImportedImageId(1);
  static constexpr display::DriverImageId kReleasedImageId(2);
  static constexpr display::DriverBufferCollectionId kCollectionId(3);
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};
  static constexpr display::DriverConfigStamp kConfigStamp(4);
  const display::DriverLayer kLayers[] = {
      display::DriverLayer({
          .display_destination = display::Rectangle({.x = 0, .y = 0, .width = 1024, .height = 768}),
          .image_source = display::Rectangle({.x = 0, .y = 0, .width = 1024, .height = 768}),
          .image_id = kImportedImageId,
          .image_metadata = kMetadata,
          .fallback_color = display::Color({.format = display::PixelFormat::kR8G8B8A8,
                                            .bytes = {{0xff, 0, 0, 0xff, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .alpha_coefficient = 1.0f,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }),
  };
  const DriverDisplayConfig kDisplayConfig = {
      .display_id = display::DisplayId(5),
      .mode_id = display::ModeId(6),
      .layer_count = 1,
  };

  testing::DeferredImportImageReply deferred_import;
  mock_.ExpectImportImage(deferred_import.Checker());
  mock_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
  mock_.ExpectSubmitConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverConfigStamp(request->config_stamp), kConfigStamp);
        completer.buffer(arena).Reply();
      });
  libsync::Completion release_image_received;
  mock_.ExpectReleaseImage(
      [&](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
          fdf::Arena& arena) {
        EXPECT_EQ(display::DriverImageId(request->image_id), kReleasedImageId);
        release_image_received.Signal();
      });

  std::optional<zx::result<display::DriverImageId>> import_result;
  fidl_client_.ImportImage(
      kMetadata, kCollectionId, /*index=*/0,
      [&](zx::result<display::DriverImageId> result) { import_result = result; });
  deferred_import.WaitUntilReceived();

  EXPECT_EQ(fidl_client_.CheckConfiguration(kDisplayConfig, kLayers),
            display::ConfigCheckResult::kOk);
  fidl_client_.SubmitConfiguration(kDisplayConfig, kLayers, kConfigStamp);
  fidl_client_.ReleaseImage(kReleasedImageId);
  release_image_received.Wait();

  driver_runtime_.RunUntilIdle();
  EXPECT_FALSE(import_result.has_value());

  deferred_import.ReplySuccess(kImportedImageId);
  driver_runtime_.RunUntil([&] { return import_result.has_value(); });
  ASSERT_OK(*import_result);
  EXPECT_EQ(import_result->value(), kImportedImageId);
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncReplyArrivesDuringSynchronousCall) {
  static constexpr display::DriverImageId kImportedImageId(1);
  static constexpr display::DriverBufferCollectionId kCollectionId(2);
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};
  const display::DriverLayer kLayers[] = {
      display::DriverLayer({
          .display_destination = display::Rectangle({.x = 0, .y = 0, .width = 1024, .height = 768}),
          .image_source = display::Rectangle({.x = 0, .y = 0, .width = 1024, .height = 768}),
          .image_id = kImportedImageId,
          .image_metadata = kMetadata,
          .fallback_color = display::Color({.format = display::PixelFormat::kR8G8B8A8,
                                            .bytes = {{0xff, 0, 0, 0xff, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .alpha_coefficient = 1.0f,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }),
  };
  const DriverDisplayConfig kDisplayConfig = {
      .display_id = display::DisplayId(3),
      .mode_id = display::ModeId(4),
      .layer_count = 1,
  };

  // The mock replies to the import from inside its `CheckConfiguration()`
  // handler, so the client is known to be blocked in the synchronous call when
  // the import's reply is written.
  testing::DeferredImportImageReply deferred_import;
  mock_.ExpectImportImage(deferred_import.Checker());
  mock_.ExpectCheckConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        deferred_import.ReplySuccess(kImportedImageId);
        completer.buffer(arena).ReplySuccess();
      });

  // The reply is written on the mock engine's thread while the
  // `RunOnClientDispatcher()` task occupies the client's dispatcher, so the
  // driver runtime queues it, and the callback runs on the test thread.
  std::optional<zx::result<display::DriverImageId>> import_result;
  RunOnClientDispatcher([&] {
    fidl_client_.ImportImage(
        kMetadata, kCollectionId, /*index=*/0,
        [&](zx::result<display::DriverImageId> result) { import_result = result; });
    EXPECT_EQ(fidl_client_.CheckConfiguration(kDisplayConfig, kLayers),
              display::ConfigCheckResult::kOk);
    EXPECT_FALSE(import_result.has_value());
  });

  driver_runtime_.RunUntil([&] { return import_result.has_value(); });
  ASSERT_OK(*import_result);
  EXPECT_EQ(import_result->value(), kImportedImageId);
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncCallbackDroppedWhenClientDestroyed) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  testing::DeferredImportImageReply deferred_import;
  mock_.ExpectImportImage(deferred_import.Checker());

  std::optional<EngineDriverClientFidl> fidl_client;
  fidl_client.emplace(Connect(), driver_runtime_.GetForegroundDispatcher());

  bool callback_called = false;
  bool callback_destroyed = false;
  fidl_client->ImportImage(
      kMetadata, kCollectionId, /*index=*/0,
      [&, on_destroyed = fit::defer([&] { callback_destroyed = true; })](
          zx::result<display::DriverImageId> result) { callback_called = true; });
  deferred_import.WaitUntilReceived();

  fidl_client.reset();
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(callback_destroyed);

  // The client end is closed, so the reply is dropped.
  deferred_import.ReplySuccess(display::DriverImageId(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_FALSE(callback_called);
}

TEST_F(EngineDriverClientFidlTest, ImportImageAsyncCallbackDroppedWhenDispatcherShutDown) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  static constexpr display::ImageMetadata kMetadata = {{
      .width = 1024,
      .height = 768,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  testing::DeferredImportImageReply deferred_import;
  mock_.ExpectImportImage(deferred_import.Checker());

  bool callback_called = false;
  bool callback_destroyed = false;
  fidl_client_.ImportImage(
      kMetadata, kCollectionId, /*index=*/0,
      [&, on_destroyed = fit::defer([&] { callback_destroyed = true; })](
          zx::result<display::DriverImageId> result) { callback_called = true; });
  deferred_import.WaitUntilReceived();

  // Only shut down the client's dispatcher. The mock engine keeps running, so
  // the client does not see its peer close.
  libsync::Completion dispatcher_shut_down;
  driver_runtime_.ResetForegroundDispatcher([&] { dispatcher_shut_down.Signal(); });
  ASSERT_TRUE(dispatcher_shut_down.signaled());
  EXPECT_TRUE(callback_destroyed);

  // The client's binding is torn down, so the reply is dropped.
  deferred_import.ReplySuccess(display::DriverImageId(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_FALSE(callback_called);
}

TEST_F(EngineDriverClientFidlTest, ImportImageForCaptureSuccess) {
  static constexpr display::DriverCaptureImageId kImageId(1);
  static constexpr display::DriverBufferCollectionId kCollectionId(2);
  static constexpr uint32_t kIndex = 3;

  mock_.ExpectImportImageForCapture(
      [](fuchsia_hardware_display_engine::wire::EngineImportImageForCaptureRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ImportImageForCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(request->buffer_collection_index, kIndex);
        completer.buffer(arena).ReplySuccess(kImageId.ToFidl());
      });

  zx::result<display::DriverCaptureImageId> result =
      fidl_client_.ImportImageForCapture(kCollectionId, kIndex);
  ASSERT_OK(result);
  EXPECT_EQ(result.value(), kImageId);
}

TEST_F(EngineDriverClientFidlTest, ImportImageForCaptureFailure) {
  static constexpr display::DriverBufferCollectionId kCollectionId(2);
  static constexpr uint32_t kIndex = 3;

  mock_.ExpectImportImageForCapture(
      [](fuchsia_hardware_display_engine::wire::EngineImportImageForCaptureRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ImportImageForCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(request->buffer_collection_index, kIndex);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<display::DriverCaptureImageId> result =
      fidl_client_.ImportImageForCapture(kCollectionId, kIndex);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, ReleaseImage) {
  static constexpr display::DriverImageId kImageId(1);

  mock_.ExpectReleaseImage(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
         fdf::Arena& arena) { EXPECT_EQ(display::DriverImageId(request->image_id), kImageId); });

  fidl_client_.ReleaseImage(kImageId);
}

TEST_F(EngineDriverClientFidlTest, CheckConfigurationOk) {
  const display::DriverLayer kLayer0({
      .display_destination = display::Rectangle({.x = 10, .y = 20, .width = 300, .height = 400}),
      .image_source = display::Rectangle({.x = 30, .y = 40, .width = 500, .height = 600}),
      .image_id = display::DriverImageId(4242),
      .image_metadata = display::ImageMetadata(
          {.width = 700, .height = 800, .tiling_type = display::ImageTilingType::kLinear}),
      .fallback_color = display::Color({.format = display::PixelFormat::kR8G8B8A8,
                                        .bytes = {{0xff, 0, 0xff, 0xff, 0, 0, 0, 0}}}),
      .alpha_mode = display::AlphaMode::kPremultiplied,
      .alpha_coefficient = 0.25f,
      .image_source_transformation = display::CoordinateTransformation::kReflectX,
  });
  const display::DriverLayer kLayers[] = {kLayer0};
  const DriverDisplayConfig kDisplayConfig = {
      .display_id = display::DisplayId(1),
      .mode_id = display::ModeId(2),
      .color_conversion = display::ColorConversion({
          .preoffsets = {0.1f, 0.2f, 0.3f},
          .coefficients = {
              std::array<float, 3>{1.0f, 2.0f, 3.0f},
              std::array<float, 3>{4.0f, 5.0f, 6.0f},
              std::array<float, 3>{7.0f, 8.0f, 9.0f},
          },
          .postoffsets = {0.4f, 0.5f, 0.6f},
      }),
      .layer_count = 1,
  };

  mock_.ExpectCheckConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id),
                  kDisplayConfig.display_id);

        EXPECT_EQ(request->display_config.mode_id.value, kDisplayConfig.mode_id.value());

        EXPECT_THAT(request->display_config.color_conversion.preoffsets,
                    ::testing::ElementsAre(0.1f, 0.2f, 0.3f));

        ASSERT_EQ(request->display_config.color_conversion.coefficients.size(), 3u);
        EXPECT_THAT(request->display_config.color_conversion.coefficients[0],
                    ::testing::ElementsAre(1.0f, 2.0f, 3.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[1],
                    ::testing::ElementsAre(4.0f, 5.0f, 6.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[2],
                    ::testing::ElementsAre(7.0f, 8.0f, 9.0f));

        EXPECT_THAT(request->display_config.color_conversion.postoffsets,
                    ::testing::ElementsAre(0.4f, 0.5f, 0.6f));

        ASSERT_EQ(request->display_config.layers.size(), 1u);
        EXPECT_EQ(display::DriverLayer(request->display_config.layers[0]), kLayer0);

        completer.buffer(arena).ReplySuccess();
      });

  display::ConfigCheckResult result = fidl_client_.CheckConfiguration(kDisplayConfig, kLayers);
  EXPECT_EQ(result, display::ConfigCheckResult::kOk);
}

TEST_F(EngineDriverClientFidlTest, CheckConfigurationError) {
  const display::DriverLayer kLayer0({
      .display_destination = display::Rectangle({.x = 10, .y = 20, .width = 300, .height = 400}),
      .image_source = display::Rectangle({.x = 30, .y = 40, .width = 500, .height = 600}),
      .image_id = display::DriverImageId(4242),
      .image_metadata = display::ImageMetadata(
          {.width = 700, .height = 800, .tiling_type = display::ImageTilingType::kLinear}),
      .fallback_color = display::Color({.format = display::PixelFormat::kR8G8B8A8,
                                        .bytes = {{0xff, 0, 0xff, 0xff, 0, 0, 0, 0}}}),
      .alpha_mode = display::AlphaMode::kPremultiplied,
      .alpha_coefficient = 0.25f,
      .image_source_transformation = display::CoordinateTransformation::kReflectX,
  });
  const display::DriverLayer kLayers[] = {kLayer0};
  const DriverDisplayConfig kDisplayConfig = {
      .display_id = display::DisplayId(1),
      .mode_id = display::ModeId(2),
      .color_conversion = display::ColorConversion({
          .preoffsets = {0.1f, 0.2f, 0.3f},
          .coefficients = {
              std::array<float, 3>{1.0f, 2.0f, 3.0f},
              std::array<float, 3>{4.0f, 5.0f, 6.0f},
              std::array<float, 3>{7.0f, 8.0f, 9.0f},
          },
          .postoffsets = {0.4f, 0.5f, 0.6f},
      }),
      .layer_count = 1,
  };

  mock_.ExpectCheckConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id),
                  kDisplayConfig.display_id);

        EXPECT_EQ(request->display_config.mode_id.value, kDisplayConfig.mode_id.value());
        EXPECT_THAT(request->display_config.color_conversion.preoffsets,
                    ::testing::ElementsAre(0.1f, 0.2f, 0.3f));

        ASSERT_EQ(request->display_config.color_conversion.coefficients.size(), 3u);
        EXPECT_THAT(request->display_config.color_conversion.coefficients[0],
                    ::testing::ElementsAre(1.0f, 2.0f, 3.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[1],
                    ::testing::ElementsAre(4.0f, 5.0f, 6.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[2],
                    ::testing::ElementsAre(7.0f, 8.0f, 9.0f));

        EXPECT_THAT(request->display_config.color_conversion.postoffsets,
                    ::testing::ElementsAre(0.4f, 0.5f, 0.6f));

        ASSERT_EQ(request->display_config.layers.size(), 1u);
        EXPECT_EQ(display::DriverLayer(request->display_config.layers[0]), kLayer0);

        completer.buffer(arena).ReplyError(
            fuchsia_hardware_display_types::ConfigResult::kUnsupportedConfig);
      });

  display::ConfigCheckResult result = fidl_client_.CheckConfiguration(kDisplayConfig, kLayers);
  EXPECT_EQ(result, display::ConfigCheckResult::kUnsupportedConfig);
}

TEST_F(EngineDriverClientFidlTest, SubmitConfiguration) {
  const display::DriverLayer kLayer0({
      .display_destination = display::Rectangle({.x = 10, .y = 20, .width = 300, .height = 400}),
      .image_source = display::Rectangle({.x = 30, .y = 40, .width = 500, .height = 600}),
      .image_id = display::DriverImageId(4242),
      .image_metadata = display::ImageMetadata(
          {.width = 700, .height = 800, .tiling_type = display::ImageTilingType::kLinear}),
      .fallback_color = display::Color({.format = display::PixelFormat::kR8G8B8A8,
                                        .bytes = {{0xff, 0, 0xff, 0xff, 0, 0, 0, 0}}}),
      .alpha_mode = display::AlphaMode::kPremultiplied,
      .alpha_coefficient = 0.25f,
      .image_source_transformation = display::CoordinateTransformation::kReflectX,
  });
  const display::DriverLayer kLayers[] = {kLayer0};
  const DriverDisplayConfig kDisplayConfig = {
      .display_id = display::DisplayId(1),
      .mode_id = display::ModeId(2),
      .color_conversion = display::ColorConversion({
          .preoffsets = {0.1f, 0.2f, 0.3f},
          .coefficients = {
              std::array<float, 3>{1.0f, 2.0f, 3.0f},
              std::array<float, 3>{4.0f, 5.0f, 6.0f},
              std::array<float, 3>{7.0f, 8.0f, 9.0f},
          },
          .postoffsets = {0.4f, 0.5f, 0.6f},
      }),
      .layer_count = 1,
  };
  constexpr display::DriverConfigStamp kConfigStamp(42);

  mock_.ExpectSubmitConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id),
                  kDisplayConfig.display_id);

        EXPECT_EQ(request->display_config.mode_id.value, kDisplayConfig.mode_id.value());

        EXPECT_THAT(request->display_config.color_conversion.preoffsets,
                    ::testing::ElementsAre(0.1f, 0.2f, 0.3f));

        ASSERT_EQ(request->display_config.color_conversion.coefficients.size(), 3u);
        EXPECT_THAT(request->display_config.color_conversion.coefficients[0],
                    ::testing::ElementsAre(1.0f, 2.0f, 3.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[1],
                    ::testing::ElementsAre(4.0f, 5.0f, 6.0f));
        EXPECT_THAT(request->display_config.color_conversion.coefficients[2],
                    ::testing::ElementsAre(7.0f, 8.0f, 9.0f));

        EXPECT_THAT(request->display_config.color_conversion.postoffsets,
                    ::testing::ElementsAre(0.4f, 0.5f, 0.6f));

        ASSERT_EQ(request->display_config.layers.size(), 1u);
        EXPECT_EQ(display::DriverLayer(request->display_config.layers[0]), kLayer0);
        EXPECT_EQ(display::DriverConfigStamp(request->config_stamp), kConfigStamp);

        completer.buffer(arena).Reply();
      });

  fidl_client_.SubmitConfiguration(kDisplayConfig, kLayers, kConfigStamp);
}

TEST_F(EngineDriverClientFidlTest, ReleaseCapture) {
  static constexpr display::DriverCaptureImageId kImageId(1);

  mock_.ExpectReleaseCapture(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseCaptureRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::ReleaseCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverCaptureImageId(request->capture_image_id), kImageId);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.ReleaseCapture(kImageId));
}

TEST_F(EngineDriverClientFidlTest, SetBufferCollectionConstraintsSuccess) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  static constexpr display::ImageBufferUsage kUsage = {{
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  mock_.ExpectSetBufferCollectionConstraints(
      [](fuchsia_hardware_display_engine::wire::EngineSetBufferCollectionConstraintsRequest*
             request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetBufferCollectionConstraintsCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(display::ImageBufferUsage(request->usage), kUsage);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.SetBufferCollectionConstraints(kUsage, kCollectionId));
}

TEST_F(EngineDriverClientFidlTest, SetBufferCollectionConstraintsFailure) {
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  static constexpr display::ImageBufferUsage kUsage = {{
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  mock_.ExpectSetBufferCollectionConstraints(
      [](fuchsia_hardware_display_engine::wire::EngineSetBufferCollectionConstraintsRequest*
             request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetBufferCollectionConstraintsCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), kCollectionId);
        EXPECT_EQ(display::ImageBufferUsage(request->usage), kUsage);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<> result = fidl_client_.SetBufferCollectionConstraints(kUsage, kCollectionId);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, StartCaptureSuccess) {
  static constexpr display::DriverCaptureImageId kImageId(1);

  mock_.ExpectStartCapture(
      [](fuchsia_hardware_display_engine::wire::EngineStartCaptureRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::StartCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverCaptureImageId(request->capture_image_id), kImageId);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.StartCapture(kImageId));
}

TEST_F(EngineDriverClientFidlTest, StartCaptureFailure) {
  static constexpr display::DriverCaptureImageId kImageId(1);

  mock_.ExpectStartCapture(
      [](fuchsia_hardware_display_engine::wire::EngineStartCaptureRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::StartCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverCaptureImageId(request->capture_image_id), kImageId);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<> result = fidl_client_.StartCapture(kImageId);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, SetDisplayPowerModeSuccess) {
  static constexpr display::DisplayId kDisplayId(1);

  mock_.ExpectSetDisplayPowerMode(
      [](fuchsia_hardware_display_engine::wire::EngineSetDisplayPowerModeRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetDisplayPowerModeCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(request->power_mode, fuchsia_hardware_display_types::wire::PowerMode::kOn);
        completer.buffer(arena).ReplySuccess();
      });

  zx::result<> result = fidl_client_.SetDisplayPowerMode(kDisplayId, display::PowerMode::kOn);
  EXPECT_OK(result);
}

TEST_F(EngineDriverClientFidlTest, SetDisplayPowerModeFailure) {
  static constexpr display::DisplayId kDisplayId(1);

  mock_.ExpectSetDisplayPowerMode(
      [](fuchsia_hardware_display_engine::wire::EngineSetDisplayPowerModeRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetDisplayPowerModeCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(request->power_mode, fuchsia_hardware_display_types::wire::PowerMode::kOn);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<> result = fidl_client_.SetDisplayPowerMode(kDisplayId, display::PowerMode::kOn);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, SetMinimumRgbSuccess) {
  static constexpr uint8_t kMinimumRgb = 128;

  mock_.ExpectSetMinimumRgb(
      [](fuchsia_hardware_display_engine::wire::EngineSetMinimumRgbRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::SetMinimumRgbCompleter::Sync& completer) {
        EXPECT_EQ(request->minimum_rgb, kMinimumRgb);
        completer.buffer(arena).ReplySuccess();
      });

  EXPECT_OK(fidl_client_.SetMinimumRgb(kMinimumRgb));
}

TEST_F(EngineDriverClientFidlTest, SetMinimumRgbFailure) {
  static constexpr uint8_t kMinimumRgb = 128;

  mock_.ExpectSetMinimumRgb(
      [](fuchsia_hardware_display_engine::wire::EngineSetMinimumRgbRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::SetMinimumRgbCompleter::Sync& completer) {
        EXPECT_EQ(request->minimum_rgb, kMinimumRgb);
        completer.buffer(arena).ReplyError(ZX_ERR_INVALID_ARGS);
      });

  zx::result<> result = fidl_client_.SetMinimumRgb(kMinimumRgb);
  EXPECT_STATUS(result, zx::error(ZX_ERR_INVALID_ARGS));
}

TEST_F(EngineDriverClientFidlTest, NotifyExpectedPresent) {
  static constexpr display::DisplayId kDisplayId(1);
  static constexpr zx::time_monotonic kExpectedPresentTime(100'000'000);
  static constexpr zx::duration kFrameInterval(8'333'333);

  libsync::Completion completion;
  mock_.ExpectNotifyExpectedPresent(
      [&](fuchsia_hardware_display_engine::wire::EngineNotifyExpectedPresentRequest* request,
          fdf::Arena& arena) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(request->expected_present_time, kExpectedPresentTime);
        EXPECT_EQ(request->frame_interval, kFrameInterval.get());
        completion.Signal();
      });

  fidl_client_.NotifyExpectedPresent(kDisplayId, kExpectedPresentTime, kFrameInterval);
  completion.Wait();
}

TEST_F(EngineDriverClientFidlTest, SetVsyncEnabled) {
  static constexpr display::DisplayId kDisplayId(1);

  libsync::Completion enable_completion;
  mock_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena& arena) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_TRUE(request->enabled);
        enable_completion.Signal();
      });

  fidl_client_.SetVsyncEnabled(kDisplayId, /*enabled=*/true);
  enable_completion.Wait();

  libsync::Completion disable_completion;
  mock_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena& arena) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_FALSE(request->enabled);
        disable_completion.Signal();
      });

  fidl_client_.SetVsyncEnabled(kDisplayId, /*enabled=*/false);
  disable_completion.Wait();
}

TEST_F(EngineDriverClientFidlTest, SetVsyncEnabledPeerClosed) {
  static constexpr display::DisplayId kDisplayId(1);

  auto [client_end, server_end] = fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
  server_end.reset();

  // On Driver-transport one-way calls, ZX_ERR_PEER_CLOSED maps to ZX_OK, so
  // peer-closed one-way delivery succeeds without tripping ZX_ASSERT or crashing.
  EngineDriverClientFidl closed_client(std::move(client_end),
                                       driver_runtime_.GetForegroundDispatcher()->borrow());
  closed_client.SetVsyncEnabled(kDisplayId, /*enabled=*/true);
  closed_client.SetVsyncEnabled(kDisplayId, /*enabled=*/false);
}

TEST_F(EngineDriverClientFidlTest, SetVsyncEnabledUnknownMethodIgnored) {
  static constexpr display::DisplayId kDisplayId(1);

  // Bind an open Driver-transport protocol server that does not recognize
  // Engine.SetVsyncEnabled, causing the FIDL runtime to invoke
  // `handle_unknown_method` for the flexible one-way call.
  class UnknownMethodServer final
      : public fdf::WireServer<fuchsia_hardware_display_engine::EngineListener> {
   public:
    void OnDisplayAdded(fuchsia_hardware_display_engine::wire::EngineListenerOnDisplayAddedRequest*,
                        fdf::Arena&, OnDisplayAddedCompleter::Sync&) override {}
    void OnDisplayRemoved(
        fuchsia_hardware_display_engine::wire::EngineListenerOnDisplayRemovedRequest*, fdf::Arena&,
        OnDisplayRemovedCompleter::Sync&) override {}
    void OnDisplayVsync(fuchsia_hardware_display_engine::wire::EngineListenerOnDisplayVsyncRequest*,
                        fdf::Arena&, OnDisplayVsyncCompleter::Sync&) override {}
    void OnDisplayVsync2(
        fuchsia_hardware_display_engine::wire::EngineListenerOnDisplayVsync2Request*, fdf::Arena&,
        OnDisplayVsync2Completer::Sync&) override {}
    void OnDisplayConfigLatched(
        fuchsia_hardware_display_engine::wire::EngineListenerOnDisplayConfigLatchedRequest*,
        fdf::Arena&, OnDisplayConfigLatchedCompleter::Sync&) override {}
    void OnCaptureComplete(fdf::Arena&, OnCaptureCompleteCompleter::Sync&) override {}
    void handle_unknown_method(
        fidl::UnknownMethodMetadata<fuchsia_hardware_display_engine::EngineListener> metadata,
        fidl::UnknownMethodCompleter::Sync& completer) override {
      unknown_method_called_.Signal();
    }

    void WaitForUnknownMethod() { unknown_method_called_.Wait(); }

   private:
    libsync::Completion unknown_method_called_;
  };

  libsync::Completion server_unbound;
  UnknownMethodServer unknown_server;
  auto [client_end, server_end] = fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
  fdf::ServerBindingRef binding = fdf::BindServer(
      engine_dispatcher_->get(),
      fdf::ServerEnd<fuchsia_hardware_display_engine::EngineListener>(server_end.TakeChannel()),
      &unknown_server,
      [&server_unbound](
          UnknownMethodServer*, fidl::UnbindInfo,
          fdf::ServerEnd<fuchsia_hardware_display_engine::EngineListener> unbound_server_end) {
        unbound_server_end.reset();
        server_unbound.Signal();
      });

  std::optional<EngineDriverClientFidl> client;
  client.emplace(std::move(client_end), driver_runtime_.GetForegroundDispatcher());
  client->SetVsyncEnabled(kDisplayId, /*enabled=*/true);
  unknown_server.WaitForUnknownMethod();
  binding.Unbind();
  server_unbound.Wait();

  // Destroy `client` on its foreground dispatcher so teardown is serialized
  // against any peer-closed callback delivered from `engine_dispatcher_`.
  RunOnClientDispatcher([&] { client.reset(); });
}

}  // namespace

}  // namespace display_coordinator
