// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/screen_capture2/screen_capture2.h"

#include <fidl/fuchsia.ui.composition.internal/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/async/cpp/task.h>
#include <lib/fpromise/bridge.h>
#include <lib/fpromise/promise.h>
#include <lib/sys/cpp/testing/component_context_provider.h>
#include <lib/ui/scenic/cpp/buffer_collection_import_export_tokens.h>

#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/fsl/handles/object_info.h"
#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/allocation/allocator.h"
#include "src/ui/scenic/lib/allocation/mock_buffer_collection_importer.h"
#include "src/ui/scenic/lib/flatland/buffers/buffer_collection.h"
#include "src/ui/scenic/lib/flatland/renderer/mock_renderer.h"
#include "src/ui/scenic/lib/flatland/renderer/null_renderer.h"
#include "src/ui/scenic/lib/screen_capture/screen_capture_buffer_collection_importer.h"
#include "src/ui/scenic/lib/screen_capture/tests/fallback_expectations.h"
#include "src/ui/scenic/lib/screen_capture2/tests/common.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/tests/utils/promise.h"

using allocation::Allocator;
using allocation::BufferCollectionImporter;
using flatland::SrcToDest;
using fuchsia_ui_composition_internal::FrameInfo;
using fuchsia_ui_composition_internal::ScreenCaptureConfig;
using fuchsia_ui_composition_internal::ScreenCaptureError;
using integration_tests::ReturnPromise;
using screen_capture::ScreenCaptureBufferCollectionImporter;
using testing::_;

namespace screen_capture2 {
namespace test {

class ScreenCapture2Test : public gtest::TestLoopFixture {
 public:
  ScreenCapture2Test() = default;

  void RunLoopUntil(fit::function<bool()> condition) {
    while (!condition()) {
      RunLoopUntilIdle();
    }
  }

  void SetUp() override {
    // Create the SysmemAllocator.
    sysmem_allocator_ = utils::CreateSysmemAllocatorClient(dispatcher(), "ScreenCapture2Test");

    renderer_ = std::make_shared<flatland::NullRenderer>();
    importer_ = std::make_shared<ScreenCaptureBufferCollectionImporter>(
        utils::CreateSysmemAllocatorClient(dispatcher(), "ScreenCapture2Test-importer"), renderer_);

    renderables_ = {};
  }

  void SetUpMockImporter() {
    mock_renderer_ = std::make_shared<flatland::MockRenderer>();
    importer_ = std::make_shared<ScreenCaptureBufferCollectionImporter>(
        utils::CreateSysmemAllocatorClient(dispatcher(), "ScreenCapture2Test-mock-importer"),
        mock_renderer_);
  }

  fidl::Client<fuchsia_ui_composition_internal::ScreenCapture> BindScreenCapture(
      screen_capture2::ScreenCapture& sc_server) {
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_ui_composition_internal::ScreenCapture>::Create();
    fidl::BindServer(dispatcher(), std::move(server_end), &sc_server);
    return fidl::Client<fuchsia_ui_composition_internal::ScreenCapture>(std::move(client_end),
                                                                        dispatcher());
  }

  // Configures ScreenCapture with given args successfully.
  void SetUpScreenCapture(fidl::Client<fuchsia_ui_composition_internal::ScreenCapture>& sc_client,
                          BufferCount buffer_count, uint32_t image_width, uint32_t image_height,
                          bool is_mock) {
    if (is_mock) {
      EXPECT_CALL(*mock_renderer_.get(), ImportBufferCollection(_, _, _, _, _))
          .WillRepeatedly([](allocation::GlobalBufferCollectionId collection_id,
                             fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                             fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                             allocation::BufferCollectionUsage,
                             std::optional<fuchsia_math::SizeU> size) {
            auto result = flatland::BufferCollectionInfo::New(sysmem_allocator, std::move(token));
            if (result.is_error()) {
              FX_LOGS(WARNING) << "Unable to register collection.";
              return fpromise::make_error_promise();
            }
            return fpromise::make_ok_promise();
          });

      EXPECT_CALL(*mock_renderer_.get(), ImportBufferImage(_, _))
          .WillRepeatedly(ReturnPromise(fpromise::ok()));

      EXPECT_CALL(*mock_renderer_.get(), Render(_, _, _))
          .WillRepeatedly([](const allocation::ImageMetadata& render_target,
                             std::span<const flatland::ResolvedLayer> layers,
                             const flatland::Renderer::RenderArgs& render_args) {
            // Fire all of the release fences.
            for (auto& fence : render_args.release_fences) {
              fence.signal(0, ZX_EVENT_SIGNALED);
            }
          });

      EXPECT_CALL(*mock_renderer_.get(), ReleaseBufferCollection(_, _))
          .Times(::testing::AtLeast(0));
    }

    allocation::cpp::BufferCollectionImportExportTokens ref_pair =
        allocation::cpp::BufferCollectionImportExportTokens::New();

    std::shared_ptr<Allocator> flatland_allocator =
        CreateAllocator(importer_, context_provider_.context(), dispatcher());
    CreateBufferCollectionInfoWithConstraints(
        utils::CreateDefaultConstraints(buffer_count, image_width, image_height),
        std::move(ref_pair.export_token), flatland_allocator, sysmem_allocator_, dispatcher(),
        [this](fit::function<bool()> condition) { RunLoopUntil(std::move(condition)); });

    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(ref_pair.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});

    bool configure_succeeded = false;
    sc_client->Configure(std::move(args)).Then([&configure_succeeded](auto& result) {
      ASSERT_TRUE(result.is_ok());
      configure_succeeded = true;
    });
    RunLoopUntilIdle();
    ASSERT_TRUE(configure_succeeded);
  }

  struct AllocatedCollection {
    allocation::GlobalBufferCollectionId collection_id;
    fuchsia_ui_composition::BufferCollectionImportToken import_token;
  };

  // Registers a new buffer collection on `flatland_allocator_` (backed by `importer_` and
  // `mock_renderer_`) and waits for sysmem allocation to complete.
  AllocatedCollection CreateAllocatedCollection(BufferCount buffer_count, uint32_t width,
                                                uint32_t height) {
    if (!flatland_allocator_) {
      flatland_allocator_ = CreateAllocator(importer_, context_provider_.context(), dispatcher());
    }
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

    CreateBufferCollectionInfoWithConstraints(
        utils::CreateDefaultConstraints(buffer_count, width, height),
        std::move(ref_pair.export_token), flatland_allocator_, sysmem_allocator_, dispatcher(),
        [this](fit::function<bool()> condition) { RunLoopUntil(std::move(condition)); });
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    return {
        .collection_id = collection_id,
        .import_token = std::move(ref_pair.import_token),
    };
  }

  std::vector<flatland::ResolvedLayer> GetRenderables() { return renderables_; }

  bool GetReceivedLastFrame(screen_capture2::ScreenCapture& sc_server) {
    return sc_server.get_client_received_last_frame();
  }

  const std::deque<uint32_t>& GetAvailableBuffers(
      const screen_capture2::ScreenCapture& sc_server) const {
    return sc_server.available_buffers_;
  }

  const std::unordered_map<uint32_t, allocation::ImageMetadata>& GetImageIds(
      const screen_capture2::ScreenCapture& sc_server) const {
    return sc_server.image_ids_;
  }

 protected:
  std::shared_ptr<flatland::NullRenderer> renderer_;
  std::shared_ptr<flatland::MockRenderer> mock_renderer_;
  std::shared_ptr<ScreenCaptureBufferCollectionImporter> importer_;

  fidl::WireClient<fuchsia_sysmem2::Allocator> sysmem_allocator_;
  sys::testing::ComponentContextProvider context_provider_;
  // Declared after `importer_` and `context_provider_` so `~Allocator()` releases any remaining
  // collections while `importer_` and the dispatcher are still alive.
  std::shared_ptr<Allocator> flatland_allocator_;

 private:
  std::vector<flatland::ResolvedLayer> renderables_;
};

TEST_F(ScreenCapture2Test, ConfigureWithMissingArguments) {
  screen_capture2::ScreenCapture sc_server(importer_, nullptr,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();

  std::shared_ptr<Allocator> flatland_allocator =
      CreateAllocator(importer_, context_provider_.context(), dispatcher());
  CreateBufferCollectionInfoWithConstraints(
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height),
      std::move(ref_pair.export_token), flatland_allocator, sysmem_allocator_, dispatcher(),
      [this](fit::function<bool()> condition) { RunLoopUntil(std::move(condition)); });

  // Missing image size.
  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(ref_pair.import_token));

    bool called = false;
    sc_client->Configure(std::move(args)).Then([&called](auto& result) {
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kMissingArgs);
      called = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(called);
  }

  // Missing import token.
  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.image_size(fuchsia_math::SizeU{image_width, image_height});

    bool called = false;
    sc_client->Configure(std::move(args)).Then([&called](auto& result) {
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kMissingArgs);
      called = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(called);
  }

  // Unable to get buffer count.
  {
    allocation::cpp::BufferCollectionImportExportTokens ref_pair2 =
        allocation::cpp::BufferCollectionImportExportTokens::New();

    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(ref_pair2.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});

    bool called = false;
    sc_client->Configure(std::move(args)).Then([&called](auto& result) {
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kInvalidArgs);
      called = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(called);
  }

  // Has invalid import token.
  {
    allocation::cpp::BufferCollectionImportExportTokens ref_pair2 =
        allocation::cpp::BufferCollectionImportExportTokens::New();
    ref_pair2.import_token.value().reset();

    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(ref_pair2.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});

    bool called = false;
    sc_client->Configure(std::move(args)).Then([&called](auto& result) {
      ASSERT_TRUE(result.is_error());
      called = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(called);
  }
}

// The test uses a mock to fail ImportBufferImage() at a specific buffer during Configure()
// and ensure ReleaseBufferImage gets called the correct number of times.
TEST_F(ScreenCapture2Test, Configure_BufferCollectionFailure) {
  SetUpMockImporter();
  EXPECT_CALL(*mock_renderer_.get(), ImportBufferCollection(_, _, _, _, _))
      .WillRepeatedly([](allocation::GlobalBufferCollectionId collection_id,
                         fidl::WireClient<fuchsia_sysmem2::Allocator>& sysmem_allocator,
                         fidl::ClientEnd<fuchsia_sysmem2::BufferCollectionToken> token,
                         allocation::BufferCollectionUsage,
                         std::optional<fuchsia_math::SizeU> size) {
        auto result = flatland::BufferCollectionInfo::New(sysmem_allocator, std::move(token));
        if (result.is_error()) {
          FX_LOGS(WARNING) << "Unable to register collection.";
          return fpromise::make_error_promise();
        }
        return fpromise::make_ok_promise();
      });

  screen_capture2::ScreenCapture sc_server(importer_, nullptr,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 3;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  allocation::cpp::BufferCollectionImportExportTokens ref_pair =
      allocation::cpp::BufferCollectionImportExportTokens::New();

  std::shared_ptr<Allocator> flatland_allocator =
      CreateAllocator(importer_, context_provider_.context(), dispatcher());
  CreateBufferCollectionInfoWithConstraints(
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height),
      std::move(ref_pair.export_token), flatland_allocator, sysmem_allocator_, dispatcher(),
      [this](fit::function<bool()> condition) { RunLoopUntil(std::move(condition)); });

  fuchsia_ui_composition_internal::ScreenCaptureConfig args;
  args.import_token(std::move(ref_pair.import_token));
  args.image_size(fuchsia_math::SizeU{image_width, image_height});

  EXPECT_CALL(*mock_renderer_.get(), ImportBufferImage(_, _))
      .WillOnce(ReturnPromise(fpromise::ok()))
      .WillOnce(ReturnPromise(fpromise::ok()))
      .WillOnce(ReturnPromise(fpromise::error()));

  EXPECT_CALL(*mock_renderer_.get(), ReleaseBufferImage(_)).Times(buffer_count - 1);

  bool called = false;
  sc_client->Configure(std::move(args)).Then([&called](auto& result) {
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kInvalidArgs);
    called = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(called);

  // Expect all BufferImages are released before any tear down of test.
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);
}

TEST_F(ScreenCapture2Test, Configure_Success) {
  screen_capture2::ScreenCapture sc_server(importer_, renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);
  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, false);
}

TEST_F(ScreenCapture2Test, GetNextFrame_Success) {
  screen_capture2::ScreenCapture sc_server(importer_, renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);
  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, false);

  bool get_next_frame_succeeded = false;
  sc_client->GetNextFrame().Then([&get_next_frame_succeeded](auto& result) {
    ASSERT_TRUE(result.is_ok());
    get_next_frame_succeeded = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(get_next_frame_succeeded);
}

// Releasing buffer after first render allows it to be reused during successive call.
TEST_F(ScreenCapture2Test, GetNextFrame_SuccessiveCallSuccess) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);
  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, true);

  fuchsia_ui_composition_internal::FrameInfo info;
  bool first_get_next_frame_succeeded = false;
  sc_client->GetNextFrame().Then([&first_get_next_frame_succeeded, &info](auto& result) {
    ASSERT_TRUE(result.is_ok());
    info = std::move(result.value());
    first_get_next_frame_succeeded = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(first_get_next_frame_succeeded);

  EXPECT_TRUE(GetReceivedLastFrame(sc_server));

  zx::eventpair token = std::move(info.buffer_release_token().value());
  EXPECT_EQ(token.signal_peer(0, ZX_EVENTPAIR_SIGNALED), ZX_OK);
  RunLoopUntilIdle();

  fuchsia_ui_composition_internal::FrameInfo info2;
  bool second_get_next_frame_succeeded = false;
  sc_client->GetNextFrame().Then([&second_get_next_frame_succeeded, &info2](auto& result) {
    ASSERT_TRUE(result.is_ok());
    info2 = std::move(result.value());
    second_get_next_frame_succeeded = true;
  });
  RunLoopUntilIdle();

  // Since |received_last_frame_| is true, GetNextFrame() will be hanging.
  sc_server.MaybeRenderFrame();
  RunLoopUntilIdle();

  EXPECT_TRUE(second_get_next_frame_succeeded);
  EXPECT_EQ(info2.buffer_index().value(), info.buffer_index().value());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCapture2Test, GetNextFrame_Errors) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);
  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, true);

  // Overwriting hanging get.
  {
    // Capture the renderer's release fence instead of immediately signaling it (the default mock
    // behavior in `SetUpScreenCapture()`). This avoids a race by guaranteeing that the first
    // `GetNextFrame()` is still pending on the server when the second request is dispatched, which
    // is the condition that triggers a `kBadHangingGet` error. Without this, the reply to the
    // first call and dispatch of the second would race: `TestLoop` randomizes the dispatch order of
    // concurrently-ready waits, so on some seeds the second call would become a legal hanging get
    // and the test would fail.
    zx::event release_fence;
    EXPECT_CALL(*mock_renderer_.get(), Render(_, _, _))
        .WillOnce([&release_fence](const allocation::ImageMetadata& render_target,
                                   std::span<const flatland::ResolvedLayer> layers,
                                   const flatland::Renderer::RenderArgs& render_args) {
          ASSERT_FALSE(render_args.release_fences.empty());
          render_args.release_fences[0].duplicate(ZX_RIGHT_SAME_RIGHTS, &release_fence);
        });

    bool first_get_next_frame_succeeded = false;
    sc_client->GetNextFrame().Then([&first_get_next_frame_succeeded](auto& result) {
      ASSERT_TRUE(result.is_ok());
      first_get_next_frame_succeeded = true;
    });
    bool second_get_next_frame_succeeded = false;
    sc_client->GetNextFrame().Then([&second_get_next_frame_succeeded](auto& result) {
      ASSERT_TRUE(result.is_error());
      ASSERT_TRUE(result.error_value().is_domain_error());
      EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kBadHangingGet);
      second_get_next_frame_succeeded = true;
    });
    RunLoopUntilIdle();

    // The second request failed immediately with `kBadHangingGet`, and the first request hasn't
    // finished because it's waiting for the release fence to be signaled.
    EXPECT_FALSE(first_get_next_frame_succeeded);
    EXPECT_TRUE(second_get_next_frame_succeeded);

    // Signal the release fence to allow the first GetNextFrame to complete.
    ASSERT_TRUE(release_fence.is_valid());
    release_fence.signal(0, ZX_EVENT_SIGNALED);
    RunLoopUntilIdle();
    EXPECT_TRUE(first_get_next_frame_succeeded);

    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(1);
  }
}

// Releasing buffer while client has been waiting immediately renders the frame.
TEST_F(ScreenCapture2Test, GetNextFrame_BuffersFull) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, true);

  // Makes buffer unavailable.
  fuchsia_ui_composition_internal::FrameInfo info;
  bool first_get_next_frame_succeeded = false;
  sc_client->GetNextFrame().Then([&first_get_next_frame_succeeded, &info](auto& result) {
    ASSERT_TRUE(result.is_ok());
    info = std::move(result.value());
    first_get_next_frame_succeeded = true;
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(first_get_next_frame_succeeded);

  zx::eventpair token = std::move(info.buffer_release_token().value());

  bool second_get_next_frame_succeeded = false;
  fuchsia_ui_composition_internal::FrameInfo info2;
  sc_client->GetNextFrame().Then([&second_get_next_frame_succeeded, &info2](auto& result) {
    ASSERT_TRUE(result.is_ok());
    info2 = std::move(result.value());
    second_get_next_frame_succeeded = true;
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(second_get_next_frame_succeeded);

  EXPECT_EQ(token.signal_peer(0, ZX_EVENTPAIR_SIGNALED), ZX_OK);
  RunLoopUntilIdle();

  // Since |received_last_frame_| is true, GetNextFrame will be hanging.
  sc_server.MaybeRenderFrame();
  RunLoopUntilIdle();

  EXPECT_TRUE(second_get_next_frame_succeeded);
  EXPECT_EQ(info2.buffer_index().value(), info.buffer_index().value());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(1);
}

TEST_F(ScreenCapture2Test, MaybeRenderFrame_Errors) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;

  SetUpScreenCapture(sc_client, buffer_count, image_width, image_height, true);

  // |available_buffers_| is empty.
  {
    fuchsia_ui_composition_internal::FrameInfo info;
    bool first_get_next_frame_succeeded = false;
    sc_client->GetNextFrame().Then([&first_get_next_frame_succeeded, &info](auto& result) {
      ASSERT_TRUE(result.is_ok());
      info = std::move(result.value());
      first_get_next_frame_succeeded = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(first_get_next_frame_succeeded);
    EXPECT_TRUE(GetReceivedLastFrame(sc_server));

    bool second_get_next_frame_succeeded = false;
    sc_client->GetNextFrame().Then([&second_get_next_frame_succeeded](auto& result) {
      ASSERT_TRUE(result.is_ok());
      second_get_next_frame_succeeded = true;
    });
    RunLoopUntilIdle();
    sc_server.MaybeRenderFrame();
    RunLoopUntilIdle();
    EXPECT_FALSE(second_get_next_frame_succeeded);
    EXPECT_FALSE(GetReceivedLastFrame(sc_server));

    // Clean up test.
    zx::eventpair token = std::move(info.buffer_release_token().value());
    EXPECT_EQ(token.signal_peer(0, ZX_EVENTPAIR_SIGNALED), ZX_OK);
    RunLoopUntilIdle();

    EXPECT_TRUE(GetReceivedLastFrame(sc_server));
  }

  // |current_completer_| does not exist.
  {
    EXPECT_TRUE(GetReceivedLastFrame(sc_server));

    sc_server.MaybeRenderFrame();
    RunLoopUntilIdle();
    EXPECT_FALSE(GetReceivedLastFrame(sc_server));
  }
}

TEST_F(ScreenCapture2Test, ConfigureKeepsImportTokenAliveDuringAsyncFallback) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 2;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  AllocatedCollection collection =
      CreateAllocatedCollection(buffer_count, image_width, image_height);

  auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
      collection.collection_id, screen_capture::test::FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .Times(0);

  fuchsia_ui_composition_internal::ScreenCaptureConfig args;
  args.import_token(std::move(collection.import_token));
  args.image_size(fuchsia_math::SizeU{image_width, image_height});

  bool configure_completed = false;
  sc_client->Configure(std::move(args)).Then([&configure_completed](auto& result) {
    EXPECT_TRUE(result.is_ok());
    configure_completed = true;
  });
  RunLoopUntilIdle();

  // `Configure()` has returned on the server while the fallback collection import is still pending,
  // and the client's sole `import_token` was moved into the request. `Configure()` must keep that
  // token alive so `Allocator` does not prematurely release `kReadback`, and must sequence buffer 1
  // behind buffer 0's fallback.
  EXPECT_FALSE(configure_completed);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  {
    testing::InSequence seq;
    // Buffer 0 completes its fallback readback + render-target imports.
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
                                  allocation::BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    // Buffer 1 then imports against the already-reset fallback render-target + readback
    // collections.
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 1u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 1u),
                                  allocation::BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
  }
  // Once `Configure()` finishes and drops `keepalive_import_token`, `Allocator` releases both
  // collection registrations.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());

  fallback_completer->complete_ok();
  RunLoopUntilIdle();
  EXPECT_TRUE(configure_completed);
  EXPECT_EQ(GetAvailableBuffers(sc_server).size(), buffer_count);
  EXPECT_EQ(GetImageIds(sc_server).size(), buffer_count);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(buffer_count);
}

TEST_F(ScreenCapture2Test, ConfigureStopsOnFirstBufferFallbackFailure) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 2;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  AllocatedCollection collection =
      CreateAllocatedCollection(buffer_count, image_width, image_height);

  auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
      collection.collection_id, screen_capture::test::FallbackImport::kUnallocatable);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .Times(0);

  fuchsia_ui_composition_internal::ScreenCaptureConfig args;
  args.import_token(std::move(collection.import_token));
  args.image_size(fuchsia_math::SizeU{image_width, image_height});

  bool configure_completed = false;
  sc_client->Configure(std::move(args)).Then([&configure_completed](auto& result) {
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kInvalidArgs);
    configure_completed = true;
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(configure_completed);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // When buffer 0's fallback fails, buffer 1 must NOT be imported (no second `ImportBufferImage()`
  // or `ResetRenderTargetsForReadback()`), `deregister_readback` releases `kReadback` once, and
  // dropping `keepalive_import_token` causes `Allocator` to release the collection without
  // double-releasing either `kRenderTarget` (already released before the failed fallback) or
  // `kReadback`.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ImportBufferCollection(_, _, _, _, _)).Times(0);
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .Times(0);

  fallback_completer->complete_error();
  RunLoopUntilIdle();
  EXPECT_TRUE(configure_completed);
  EXPECT_TRUE(GetAvailableBuffers(sc_server).empty());
  EXPECT_TRUE(GetImageIds(sc_server).empty());
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

TEST_F(ScreenCapture2Test, ConfigureRollsBackPriorBuffersOnLaterFallbackImportFailure) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 2;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  AllocatedCollection collection =
      CreateAllocatedCollection(buffer_count, image_width, image_height);

  auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
      collection.collection_id, screen_capture::test::FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height));

  fuchsia_ui_composition_internal::ScreenCaptureConfig args;
  args.import_token(std::move(collection.import_token));
  args.image_size(fuchsia_math::SizeU{image_width, image_height});

  bool configure_completed = false;
  sc_client->Configure(std::move(args)).Then([&configure_completed](auto& result) {
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(), ScreenCaptureError::kInvalidArgs);
    configure_completed = true;
  });
  RunLoopUntilIdle();
  EXPECT_FALSE(configure_completed);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  allocation::GlobalImageId buffer0_id = allocation::kInvalidImageId;
  allocation::GlobalImageId buffer1_id = allocation::kInvalidImageId;
  {
    testing::InSequence seq;
    // Buffer 0 succeeds after the async fallback completes.
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
                                  allocation::BufferCollectionUsage::kReadback))
        .WillOnce([&buffer0_id](const allocation::ImageMetadata& metadata,
                                allocation::BufferCollectionUsage) {
          buffer0_id = metadata.identifier;
          return fpromise::make_ok_promise();
        });
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    // Buffer 1 imports `kRenderTarget` on the reset collection, then fails `kReadback`:
    // `ScreenCaptureBufferCollectionImporter` rolls back `buffer1_id`, and `Configure()`'s
    // `ClearImages()` rolls back `buffer0_id`.
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 1u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce([&buffer1_id](const allocation::ImageMetadata& metadata,
                                allocation::BufferCollectionUsage) {
          buffer1_id = metadata.identifier;
          return fpromise::make_ok_promise();
        });
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(testing::Field(&allocation::ImageMetadata::vmo_index, 1u),
                                  allocation::BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::error()));
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_))
        .WillOnce([&buffer1_id](allocation::GlobalImageId id) { EXPECT_EQ(id, buffer1_id); });
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_))
        .WillOnce([&buffer0_id](allocation::GlobalImageId id) { EXPECT_EQ(id, buffer0_id); });
  }
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());

  fallback_completer->complete_ok();
  RunLoopUntilIdle();
  EXPECT_TRUE(configure_completed);
  EXPECT_TRUE(GetAvailableBuffers(sc_server).empty());
  EXPECT_TRUE(GetImageIds(sc_server).empty());
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// A `Configure()` pipelined behind one whose buffer import is waiting on the async readback
// fallback must not clear or import images until the earlier call finishes, so the earlier call
// cannot overwrite (and leak) the later call's `image_ids_` entries.
TEST_F(ScreenCapture2Test, PipelinedConfigureCallsAreSerialized) {
  SetUpMockImporter();
  screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                           [this]() { return this->GetRenderables(); });
  fidl::Client sc_client = BindScreenCapture(sc_server);

  const BufferCount buffer_count = 2;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  AllocatedCollection first = CreateAllocatedCollection(buffer_count, image_width, image_height);
  AllocatedCollection second = CreateAllocatedCollection(buffer_count, image_width, image_height);

  const auto in_collection = [](allocation::GlobalBufferCollectionId collection_id,
                                uint32_t vmo_index) {
    return testing::AllOf(testing::Field(&allocation::ImageMetadata::collection_id, collection_id),
                          testing::Field(&allocation::ImageMetadata::vmo_index, vmo_index));
  };

  auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, in_collection(first.collection_id, 0u), first.collection_id,
      screen_capture::test::FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height));
  // The second call must not import anything while the first call is still in progress.
  EXPECT_CALL(
      *mock_renderer_,
      ImportBufferImage(
          testing::Field(&allocation::ImageMetadata::collection_id, second.collection_id), _))
      .Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);

  bool first_completed = false;
  bool second_completed = false;
  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(first.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});
    sc_client->Configure(std::move(args)).Then([&first_completed](auto& result) {
      EXPECT_TRUE(result.is_ok());
      first_completed = true;
    });
  }
  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(second.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});
    sc_client->Configure(std::move(args)).Then([&second_completed](auto& result) {
      EXPECT_TRUE(result.is_ok());
      second_completed = true;
    });
  }
  RunLoopUntilIdle();
  EXPECT_FALSE(first_completed);
  EXPECT_FALSE(second_completed);
  ASSERT_TRUE(*fallback_completer);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  {
    testing::InSequence seq;
    // The first call finishes its imports on the reset collection.
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(in_collection(first.collection_id, 0u),
                                                   allocation::BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(first.collection_id, 0u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(first.collection_id, 1u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_, ImportBufferImage(in_collection(first.collection_id, 1u),
                                                   allocation::BufferCollectionUsage::kReadback))
        .WillOnce(ReturnPromise(fpromise::ok()));
    // Only then does the second call release the first call's images and import its own.
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(buffer_count);
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(second.collection_id, 0u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(second.collection_id, 1u),
                                  allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(ReturnPromise(fpromise::ok()));
  }
  // Each finished call drops its import token, so `Allocator` releases that collection. The second
  // collection's `kReadback` registration is released by its zero-copy buffer 0 import.
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(first.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());
  EXPECT_CALL(
      *mock_renderer_,
      ReleaseBufferCollection(first.collection_id, allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());
  EXPECT_CALL(
      *mock_renderer_,
      ReleaseBufferCollection(second.collection_id, allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(second.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());

  fallback_completer->complete_ok();
  RunLoopUntilIdle();
  EXPECT_TRUE(first_completed);
  EXPECT_TRUE(second_completed);
  EXPECT_EQ(GetAvailableBuffers(sc_server).size(), buffer_count);
  ASSERT_EQ(GetImageIds(sc_server).size(), buffer_count);
  for (const auto& [index, metadata] : GetImageIds(sc_server)) {
    EXPECT_EQ(metadata.collection_id, second.collection_id);
  }
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(buffer_count);
}

// `Configure()` must clear `available_buffers_` synchronously before its sequenced import task
// runs `ClearImages()`, so an intervening `MaybeRenderFrame()` cannot render into an image from
// the previous configuration before `ClearImages()` releases it. After the new configuration's
// fallback completes, `GetNextFrame()` renders into the new configuration's image.
TEST_F(ScreenCapture2Test, ConfigureClearsAvailableBuffersBeforeQueuedTaskRuns) {
  SetUpMockImporter();
  const BufferCount buffer_count = 1;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  const auto in_collection = [](allocation::GlobalBufferCollectionId collection_id,
                                uint32_t vmo_index) {
    return testing::AllOf(testing::Field(&allocation::ImageMetadata::collection_id, collection_id),
                          testing::Field(&allocation::ImageMetadata::vmo_index, vmo_index));
  };

  // Part 1: with a hanging `GetNextFrame()` already registered, calling `MaybeRenderFrame()`
  // between `Configure(B)` and its queued `ClearImages()` task must not render into A's image.
  {
    auto sc_server = std::make_unique<screen_capture2::ScreenCapture>(
        importer_, mock_renderer_, [this]() { return this->GetRenderables(); });
    auto [client_end, server_end] =
        fidl::Endpoints<fuchsia_ui_composition_internal::ScreenCapture>::Create();
    std::optional<fidl::ServerBinding<fuchsia_ui_composition_internal::ScreenCapture>> binding(
        std::in_place, dispatcher(), std::move(server_end), sc_server.get(),
        fidl::kIgnoreBindingClosure);
    fidl::Client sc_client(std::move(client_end), dispatcher());

    AllocatedCollection first = CreateAllocatedCollection(buffer_count, image_width, image_height);
    allocation::GlobalImageId first_image_id = allocation::kInvalidImageId;
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(first.collection_id, 0u),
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
      fuchsia_ui_composition_internal::ScreenCaptureConfig args;
      args.import_token(std::move(first.import_token));
      args.image_size(fuchsia_math::SizeU{image_width, image_height});
      sc_client->Configure(std::move(args)).Then([&first_configured](auto& result) {
        EXPECT_TRUE(result.is_ok());
        first_configured = true;
      });
    }
    RunLoopUntilIdle();
    ASSERT_TRUE(first_configured);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Render one frame and return its buffer so `client_received_last_frame_` is true and buffer 0
    // is available again, then queue a hanging `GetNextFrame()`.
    EXPECT_CALL(*mock_renderer_, Render(in_collection(first.collection_id, 0u), _, _))
        .WillOnce([](const allocation::ImageMetadata&, std::span<const flatland::ResolvedLayer>,
                     const flatland::Renderer::RenderArgs& render_args) {
          for (auto& fence : render_args.release_fences) {
            fence.signal(0, ZX_EVENT_SIGNALED);
          }
        });
    fuchsia_ui_composition_internal::FrameInfo frame_info;
    bool got_first_frame = false;
    sc_client->GetNextFrame().Then([&got_first_frame, &frame_info](auto& result) {
      ASSERT_TRUE(result.is_ok());
      frame_info = std::move(result.value());
      got_first_frame = true;
    });
    RunLoopUntilIdle();
    ASSERT_TRUE(got_first_frame);
    ASSERT_EQ(frame_info.buffer_release_token()->signal_peer(0, ZX_EVENTPAIR_SIGNALED), ZX_OK);
    RunLoopUntilIdle();
    ASSERT_EQ(GetAvailableBuffers(*sc_server).size(), 1u);

    bool hanging_frame_replied = false;
    sc_client->GetNextFrame().Then(
        [&hanging_frame_replied](auto&) { hanging_frame_replied = true; });
    RunLoopUntilIdle();
    ASSERT_FALSE(hanging_frame_replied);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Start `Configure(B)` with buffer 0 waiting on a fallback completer, and post
    // `MaybeRenderFrame()` so it runs after `Configure(B)` returns and before its sequenced task
    // runs `ClearImages()`.
    AllocatedCollection second = CreateAllocatedCollection(buffer_count, image_width, image_height);
    EXPECT_CALL(*mock_renderer_, Render(_, _, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(first_image_id)).WillOnce(testing::Return());
    auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
        *mock_renderer_, in_collection(second.collection_id, 0u), second.collection_id,
        screen_capture::test::FallbackImport::kUnallocatable);

    bool second_configured = false;
    {
      fuchsia_ui_composition_internal::ScreenCaptureConfig args;
      args.import_token(std::move(second.import_token));
      args.image_size(fuchsia_math::SizeU{image_width, image_height});
      sc_client->Configure(std::move(args)).Then([&second_configured](auto& result) {
        ASSERT_TRUE(result.is_error());
        second_configured = true;
      });
    }
    bool maybe_render_ran_before_clear = false;
    async::PostTask(dispatcher(), [&] {
      // `ClearImages()` has not run yet, so A's image is still in `image_ids_`. Only the
      // synchronous `available_buffers_.clear()` in `Configure()` prevents `MaybeRenderFrame()`
      // from rendering into it.
      EXPECT_EQ(GetImageIds(*sc_server).size(), 1u);
      EXPECT_TRUE(GetAvailableBuffers(*sc_server).empty());
      sc_server->MaybeRenderFrame();
      maybe_render_ran_before_clear = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(maybe_render_ran_before_clear);
    EXPECT_FALSE(second_configured);
    ASSERT_TRUE(*fallback_completer);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Still no `Render()` while the fallback is pending.
    EXPECT_CALL(*mock_renderer_, Render(_, _, _)).Times(0);
    sc_server->MaybeRenderFrame();
    RunLoopUntilIdle();
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    // Fail `Configure(B)` cleanly without exercising the pre-existing `current_completer_` reset
    // on `Configure()` success, then tear down the server binding before destroying `sc_server`.
    EXPECT_CALL(
        *mock_renderer_,
        ReleaseBufferCollection(second.collection_id, allocation::BufferCollectionUsage::kReadback))
        .WillOnce(testing::Return());
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(second.collection_id,
                                        allocation::BufferCollectionUsage::kRenderTarget))
        .Times(0);
    fallback_completer->complete_error();
    RunLoopUntilIdle();
    EXPECT_TRUE(second_configured);
    EXPECT_FALSE(hanging_frame_replied);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    binding.reset();
    sc_server.reset();
  }

  // Part 2: after `Configure(A)`, starting `Configure(B)` clears `available_buffers_` before its
  // sequenced task runs, and once B completes, `GetNextFrame()` renders into a B image.
  {
    screen_capture2::ScreenCapture sc_server(importer_, mock_renderer_,
                                             [this]() { return this->GetRenderables(); });
    fidl::Client sc_client = BindScreenCapture(sc_server);

    AllocatedCollection first = CreateAllocatedCollection(buffer_count, image_width, image_height);
    allocation::GlobalImageId first_image_id = allocation::kInvalidImageId;
    EXPECT_CALL(*mock_renderer_,
                ImportBufferImage(in_collection(first.collection_id, 0u),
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
      fuchsia_ui_composition_internal::ScreenCaptureConfig args;
      args.import_token(std::move(first.import_token));
      args.image_size(fuchsia_math::SizeU{image_width, image_height});
      sc_client->Configure(std::move(args)).Then([&first_configured](auto& result) {
        EXPECT_TRUE(result.is_ok());
        first_configured = true;
      });
    }
    RunLoopUntilIdle();
    ASSERT_TRUE(first_configured);
    ASSERT_EQ(GetAvailableBuffers(sc_server).size(), 1u);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    AllocatedCollection second = CreateAllocatedCollection(buffer_count, image_width, image_height);
    EXPECT_CALL(*mock_renderer_, Render(_, _, _)).Times(0);
    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(first_image_id)).WillOnce(testing::Return());
    auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
        *mock_renderer_, in_collection(second.collection_id, 0u), second.collection_id,
        screen_capture::test::FallbackImport::kAllocatable,
        utils::CreateDefaultConstraints(buffer_count, image_width, image_height));

    bool second_configured = false;
    {
      fuchsia_ui_composition_internal::ScreenCaptureConfig args;
      args.import_token(std::move(second.import_token));
      args.image_size(fuchsia_math::SizeU{image_width, image_height});
      sc_client->Configure(std::move(args)).Then([&second_configured](auto& result) {
        EXPECT_TRUE(result.is_ok());
        second_configured = true;
      });
    }
    async::PostTask(dispatcher(), QuitLoopClosure());
    RunLoopUntilIdle();
    // `Configure(B)` ran, its queued `ClearImages()` task has not yet run, and
    // `available_buffers_` is already empty.
    EXPECT_EQ(GetImageIds(sc_server).size(), 1u);
    EXPECT_TRUE(GetAvailableBuffers(sc_server).empty());

    RunLoopUntilIdle();
    EXPECT_FALSE(second_configured);
    ASSERT_TRUE(*fallback_completer);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    {
      testing::InSequence seq;
      EXPECT_CALL(*mock_renderer_, ImportBufferImage(in_collection(second.collection_id, 0u),
                                                     allocation::BufferCollectionUsage::kReadback))
          .WillOnce(ReturnPromise(fpromise::ok()));
      EXPECT_CALL(*mock_renderer_,
                  ImportBufferImage(in_collection(second.collection_id, 0u),
                                    allocation::BufferCollectionUsage::kRenderTarget))
          .WillOnce(ReturnPromise(fpromise::ok()));
    }
    EXPECT_CALL(*mock_renderer_,
                ReleaseBufferCollection(second.collection_id,
                                        allocation::BufferCollectionUsage::kRenderTarget))
        .WillOnce(testing::Return());
    EXPECT_CALL(
        *mock_renderer_,
        ReleaseBufferCollection(second.collection_id, allocation::BufferCollectionUsage::kReadback))
        .WillOnce(testing::Return());
    fallback_completer->complete_ok();
    RunLoopUntilIdle();
    EXPECT_TRUE(second_configured);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    EXPECT_CALL(*mock_renderer_, Render(in_collection(second.collection_id, 0u), _, _))
        .WillOnce([](const allocation::ImageMetadata&, std::span<const flatland::ResolvedLayer>,
                     const flatland::Renderer::RenderArgs& render_args) {
          for (auto& fence : render_args.release_fences) {
            fence.signal(0, ZX_EVENT_SIGNALED);
          }
        });
    bool got_second_frame = false;
    sc_client->GetNextFrame().Then([&got_second_frame](auto& result) {
      EXPECT_TRUE(result.is_ok());
      got_second_frame = true;
    });
    RunLoopUntilIdle();
    EXPECT_TRUE(got_second_frame);
    testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

    EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(1);
  }
}

// Destroying `ScreenCapture` after `Configure()` schedules its import task, before the loop runs
// that task, must release any images from the previous configuration, never start the queued
// imports, and drop `keepalive_import_token` so `Allocator` releases the new collection cleanly.
TEST_F(ScreenCapture2Test, DestroyServerBeforeConfigureImportTaskRuns) {
  SetUpMockImporter();
  auto sc_server = std::make_unique<screen_capture2::ScreenCapture>(
      importer_, mock_renderer_, [this]() { return this->GetRenderables(); });
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition_internal::ScreenCapture>::Create();
  std::optional<fidl::ServerBinding<fuchsia_ui_composition_internal::ScreenCapture>> binding(
      std::in_place, dispatcher(), std::move(server_end), sc_server.get(),
      fidl::kIgnoreBindingClosure);
  fidl::Client sc_client(std::move(client_end), dispatcher());

  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  const auto in_collection = [](allocation::GlobalBufferCollectionId collection_id,
                                uint32_t vmo_index) {
    return testing::AllOf(testing::Field(&allocation::ImageMetadata::collection_id, collection_id),
                          testing::Field(&allocation::ImageMetadata::vmo_index, vmo_index));
  };

  AllocatedCollection first = CreateAllocatedCollection(1, image_width, image_height);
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
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(first.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});
    sc_client->Configure(std::move(args)).Then([&first_configured](auto& result) {
      EXPECT_TRUE(result.is_ok());
      first_configured = true;
    });
  }
  RunLoopUntilIdle();
  ASSERT_TRUE(first_configured);
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  AllocatedCollection second = CreateAllocatedCollection(2, image_width, image_height);
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(_)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferCollection(_, _)).Times(0);

  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(second.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});
    sc_client->Configure(std::move(args)).Then([](auto&) {});
  }
  async::PostTask(dispatcher(), QuitLoopClosure());
  RunLoopUntilIdle();
  EXPECT_EQ(GetImageIds(*sc_server).size(), 1u);
  EXPECT_TRUE(GetAvailableBuffers(*sc_server).empty());
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());

  // Destroying the server cancels the queued import task, releases `first_image_id`, and drops the
  // new collection's `keepalive_import_token` so `Allocator` releases both registrations.
  EXPECT_CALL(*mock_renderer_, ImportBufferImage(_, _)).Times(0);
  EXPECT_CALL(*mock_renderer_, ReleaseBufferImage(first_image_id)).WillOnce(testing::Return());
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(second.collection_id,
                                      allocation::BufferCollectionUsage::kRenderTarget))
      .WillOnce(testing::Return());
  EXPECT_CALL(
      *mock_renderer_,
      ReleaseBufferCollection(second.collection_id, allocation::BufferCollectionUsage::kReadback))
      .WillOnce(testing::Return());

  binding.reset();
  sc_server.reset();
  RunLoopUntilIdle();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

// Destroying `ScreenCapture` while buffer 0's fallback `ImportBufferCollection()` is pending must
// cancel the fallback import, release `kReadback` once, and leave no fallback `kRenderTarget`
// registration or unreleased image behind.
TEST_F(ScreenCapture2Test, DestroyServerDuringPendingFallbackImport) {
  SetUpMockImporter();
  auto sc_server = std::make_unique<screen_capture2::ScreenCapture>(
      importer_, mock_renderer_, [this]() { return this->GetRenderables(); });
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_composition_internal::ScreenCapture>::Create();
  std::optional<fidl::ServerBinding<fuchsia_ui_composition_internal::ScreenCapture>> binding(
      std::in_place, dispatcher(), std::move(server_end), sc_server.get(),
      fidl::kIgnoreBindingClosure);
  fidl::Client sc_client(std::move(client_end), dispatcher());

  const BufferCount buffer_count = 2;
  const uint32_t image_width = 1;
  const uint32_t image_height = 1;
  AllocatedCollection collection =
      CreateAllocatedCollection(buffer_count, image_width, image_height);

  auto fallback_completer = screen_capture::test::ExpectRenderTargetFailureThenFallback(
      *mock_renderer_, testing::Field(&allocation::ImageMetadata::vmo_index, 0u),
      collection.collection_id, screen_capture::test::FallbackImport::kAllocatable,
      utils::CreateDefaultConstraints(buffer_count, image_width, image_height));
  EXPECT_CALL(*mock_renderer_,
              ReleaseBufferCollection(collection.collection_id,
                                      allocation::BufferCollectionUsage::kReadback))
      .Times(0);

  bool configure_completed = false;
  {
    fuchsia_ui_composition_internal::ScreenCaptureConfig args;
    args.import_token(std::move(collection.import_token));
    args.image_size(fuchsia_math::SizeU{image_width, image_height});
    sc_client->Configure(std::move(args)).Then([&configure_completed](auto&) {
      configure_completed = true;
    });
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

  binding.reset();
  sc_server.reset();
  EXPECT_TRUE(fallback_completer->was_canceled());
  RunLoopUntilIdle();
  testing::Mock::VerifyAndClearExpectations(mock_renderer_.get());
}

}  // namespace test
}  // namespace screen_capture2
