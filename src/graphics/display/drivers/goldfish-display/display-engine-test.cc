// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/goldfish-display/display-engine.h"

#include <fidl/fuchsia.hardware.goldfish.pipe/cpp/wire.h>
#include <fidl/fuchsia.hardware.goldfish/cpp/wire.h>
#include <fidl/fuchsia.hardware.goldfish/cpp/wire_test_base.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <fidl/fuchsia.sysmem2/cpp/wire_test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/loop.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/fake-bti/cpp/fake-bti.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fzl/vmo-mapper.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/vmo.h>

#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <bind/fuchsia/goldfish/platform/sysmem/heap/cpp/bind.h>
#include <gtest/gtest.h>

#include "src/devices/lib/goldfish/pipe_headers/include/base.h"
#include "src/graphics/display/lib/api-protocols/cpp/display-engine-events-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/color-conversion.h"
#include "src/graphics/display/lib/api-types/cpp/config-check-result.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/driver-layer.h"
#include "src/graphics/display/lib/api-types/cpp/mode-id.h"
#include "src/lib/testing/predicates/status.h"

namespace goldfish {

namespace {

constexpr int32_t kDisplayWidthPx = 1024;
constexpr int32_t kDisplayHeightPx = 768;
constexpr int32_t kDisplayRefreshRateHz = 60;

constexpr size_t kMaxLayerCount = 3;  // This is the max size of layer array.

}  // namespace

// TODO(https://fxbug.dev/42072949): Consider creating and using a unified set of sysmem
// testing doubles instead of writing mocks for each display driver test.
class FakeAllocator : public fidl::testing::WireTestBase<fuchsia_sysmem2::Allocator> {
 public:
  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {}
};

class GoldfishDisplayEngineTest : public testing::Test {
 public:
  GoldfishDisplayEngineTest() : loop_(&kAsyncLoopConfigNeverAttachToThread) {}

  void SetUp() override;
  void TearDown() override;

 protected:
  fdf_testing::ScopedGlobalLogger logger_;

  fdf_testing::DriverRuntime driver_runtime_;
  fdf::UnownedSynchronizedDispatcher display_event_dispatcher_ =
      driver_runtime_.StartBackgroundDispatcher();

  display::DisplayEngineEventsFidl engine_events_fidl_;
  std::unique_ptr<DisplayEngine> display_engine_;

  std::optional<fidl::ServerBindingRef<fuchsia_hardware_goldfish_pipe::Bus>> binding_;
  std::optional<fidl::ServerBindingRef<fuchsia_sysmem2::Allocator>> allocator_binding_;
  async::Loop loop_;
  FakeAllocator mock_allocator_;
};

void GoldfishDisplayEngineTest::SetUp() {
  auto [control_client, control_server] =
      fidl::Endpoints<fuchsia_hardware_goldfish::ControlDevice>::Create();
  auto [pipe_bus_client, pipe_bus_server] =
      fidl::Endpoints<fuchsia_hardware_goldfish_pipe::Bus>::Create();
  auto [sysmem_client, sysmem_server] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  allocator_binding_ =
      fidl::BindServer(loop_.dispatcher(), std::move(sysmem_server), &mock_allocator_);

  display_engine_ = std::make_unique<DisplayEngine>(
      std::move(control_client), std::move(pipe_bus_client), std::move(sysmem_client),
      std::make_unique<RenderControl>(), display_event_dispatcher_->async_dispatcher(),
      &engine_events_fidl_);

  // Call SetupPrimaryDisplayForTesting() so that we can set up the display
  // devices without any dependency on proper driver binding.
  display_engine_->SetupPrimaryDisplayForTesting(kDisplayWidthPx, kDisplayHeightPx,
                                                 kDisplayRefreshRateHz);
}

void GoldfishDisplayEngineTest::TearDown() { allocator_binding_->Unbind(); }

TEST_F(GoldfishDisplayEngineTest, CheckConfigMultiLayer) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };
  static_assert(std::size(kLayers) == kMaxLayerCount);

  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerColor) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = display::Rectangle({.x = 0, .y = 0, .width = 0, .height = 0}),
          .image_id = display::kInvalidDriverImageId,
          .image_metadata = display::ImageMetadata(
              {.width = 0, .height = 0, .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };
  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerPrimary) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };

  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kOk, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerDestFrame) {
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = display::Rectangle(
              {.x = 0, .y = 0, .width = kDisplayHeightPx, .height = kDisplayHeightPx}),
          .image_source = display::Rectangle(
              {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}),
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };
  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerSrcFrame) {
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = display::Rectangle(
              {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}),
          .image_source = display::Rectangle(
              {.x = 0, .y = 0, .width = kDisplayHeightPx, .height = kDisplayHeightPx}),
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };
  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerAlpha) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kHwMultiply,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }},
  };

  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerTransform) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kReflectX,
      }},
  };

  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), display::ColorConversion::kIdentity, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
}

TEST_F(GoldfishDisplayEngineTest, CheckConfigLayerColorConversionSupported) {
  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  static constexpr display::DriverLayer kLayers[] = {
      {{
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = display::kInvalidDriverImageId,
          .image_metadata =
              display::ImageMetadata({.width = kDisplayWidthPx,
                                      .height = kDisplayHeightPx,
                                      .tiling_type = display::ImageTilingType::kLinear}),
          .fallback_color = display::Color({.format = display::PixelFormat::kB8G8R8A8,
                                            .bytes = {{0x41, 0x42, 0x43, 0x44, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kReflectX,
      }},
  };
  const display::ColorConversion kColorConversion = {{
      .preoffsets = {0.1f, 0.2f, 0.3f},
      .coefficients = {
          std::array<float, 3>{1.0f, 2.0f, 3.0f},
          std::array<float, 3>{4.0f, 5.0f, 6.0f},
          std::array<float, 3>{7.0f, 8.0f, 9.0f},
      },
      .postoffsets = {0.4f, 0.5f, 0.6f},
  }};

  display::ConfigCheckResult res = display_engine_->CheckConfiguration(
      display::DisplayId(1), display::ModeId(1), kColorConversion, kLayers);
  EXPECT_EQ(display::ConfigCheckResult::kUnsupportedConfig, res);
  // TODO(https://fxbug.dev/435550805): For now, driver will pretend it
  // supports color conversion.
}

TEST_F(GoldfishDisplayEngineTest, ImportBufferCollection) {
  zx::result token1_endpoints = fidl::CreateEndpoints<fuchsia_sysmem2::BufferCollectionToken>();
  ASSERT_TRUE(token1_endpoints.is_ok());
  zx::result token2_endpoints = fidl::CreateEndpoints<fuchsia_sysmem2::BufferCollectionToken>();
  ASSERT_TRUE(token2_endpoints.is_ok());

  // Test ImportBufferCollection().
  static constexpr display::DriverBufferCollectionId kValidCollectionId(1);
  EXPECT_OK(display_engine_->ImportBufferCollection(kValidCollectionId,
                                                    std::move(token1_endpoints->client)));

  // `collection_id` must be unused.
  EXPECT_EQ(display_engine_
                ->ImportBufferCollection(kValidCollectionId, std::move(token2_endpoints->client))
                .status_value(),
            ZX_ERR_ALREADY_EXISTS);

  // Test ReleaseBufferCollection().
  static constexpr display::DriverBufferCollectionId kInvalidCollectionId(2);
  EXPECT_EQ(display_engine_->ReleaseBufferCollection(kInvalidCollectionId).status_value(),
            ZX_ERR_NOT_FOUND);
  EXPECT_OK(display_engine_->ReleaseBufferCollection(kValidCollectionId));

  loop_.Shutdown();
}

// TODO(https://fxbug.dev/42073664): Implement a fake sysmem and a fake goldfish-pipe
// driver to test importing images using ImportImage().

namespace {

class FakeControlDevice
    : public fidl::testing::WireTestBase<fuchsia_hardware_goldfish::ControlDevice> {
 public:
  void GetBufferHandle(GetBufferHandleRequestView request,
                       GetBufferHandleCompleter::Sync& completer) override {
    get_buffer_handle_calls_.fetch_add(1);
    completer.Reply(ZX_OK, /*id=*/1u, fuchsia_hardware_goldfish::BufferHandleType::kColorBuffer);
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected ControlDevice call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  int get_buffer_handle_calls() const { return get_buffer_handle_calls_.load(); }

 private:
  std::atomic<int> get_buffer_handle_calls_{0};
};

class FailingCallPipeBus : public fidl::WireServer<fuchsia_hardware_goldfish_pipe::Bus> {
 public:
  void Create(CreateCompleter::Sync& completer) override {
    zx::vmo vmo;
    zx_status_t status = zx::vmo::create(zx_system_get_page_size(), 0u, &vmo);
    if (status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    status = cmd_buffer_mapping_.Map(vmo, 0, sizeof(PipeCmdBuffer));
    if (status != ZX_OK) {
      completer.ReplyError(status);
      return;
    }
    completer.ReplySuccess(kPipeId, std::move(vmo));
  }

  void SetEvent(SetEventRequestView request, SetEventCompleter::Sync& completer) override {
    pipe_event_ = std::move(request->pipe_event);
    completer.ReplySuccess();
  }

  void Destroy(DestroyRequestView request, DestroyCompleter::Sync& completer) override {
    cmd_buffer_mapping_.Unmap();
    completer.Reply();
  }

  void Open(OpenRequestView request, OpenCompleter::Sync& completer) override {
    auto* cmd_buffer = static_cast<PipeCmdBuffer*>(cmd_buffer_mapping_.start());
    cmd_buffer->status = 0;
    completer.Reply();
  }

  void Exec(ExecRequestView request, ExecCompleter::Sync& completer) override {
    auto* cmd_buffer = static_cast<PipeCmdBuffer*>(cmd_buffer_mapping_.start());
    if (cmd_buffer->cmd == std::to_underlying(fuchsia_hardware_goldfish_pipe::PipeCmdCode::kCall)) {
      call_count_.fetch_add(1);
      cmd_buffer->rw_params.consumed_size = 0;
      cmd_buffer->status = std::to_underlying(fuchsia_hardware_goldfish_pipe::PipeError::kIo);
    } else if (cmd_buffer->cmd ==
               std::to_underlying(fuchsia_hardware_goldfish_pipe::PipeCmdCode::kWrite)) {
      cmd_buffer->rw_params.consumed_size = static_cast<int32_t>(cmd_buffer->rw_params.sizes[0]);
      cmd_buffer->status = 0;
    } else {
      cmd_buffer->status = 0;
    }
    completer.Reply();
  }

  void GetBti(GetBtiCompleter::Sync& completer) override {
    zx::result<zx::bti> bti = fake_bti::CreateFakeBti();
    if (bti.is_error()) {
      completer.ReplyError(bti.error_value());
      return;
    }
    completer.ReplySuccess(std::move(bti.value()));
  }

  int call_count() const { return call_count_.load(); }

 private:
  static constexpr int32_t kPipeId = 1;
  fzl::VmoMapper cmd_buffer_mapping_;
  zx::event pipe_event_;
  std::atomic<int> call_count_{0};
};

class DeviceLocalBufferCollection
    : public fidl::testing::WireTestBase<fuchsia_sysmem2::BufferCollection> {
 public:
  void CheckAllBuffersAllocated(CheckAllBuffersAllocatedCompleter::Sync& completer) override {
    completer.ReplySuccess();
  }

  void WaitForAllBuffersAllocated(WaitForAllBuffersAllocatedCompleter::Sync& completer) override {
    fidl::Arena arena;
    zx::vmo vmo;
    zx_status_t status = zx::vmo::create(zx_system_get_page_size(), 0u, &vmo);
    if (status != ZX_OK) {
      completer.Close(status);
      return;
    }

    std::vector<fuchsia_sysmem2::wire::VmoBuffer> buffers;
    buffers.push_back(fuchsia_sysmem2::wire::VmoBuffer::Builder(arena)
                          .vmo(std::move(vmo))
                          .vmo_usable_start(0)
                          .Build());

    auto heap = fuchsia_sysmem2::wire::Heap::Builder(arena)
                    .heap_type(fidl::StringView::FromExternal(
                        bind_fuchsia_goldfish_platform_sysmem_heap::HEAP_TYPE_DEVICE_LOCAL))
                    .id(0)
                    .Build();
    auto settings =
        fuchsia_sysmem2::wire::SingleBufferSettings::Builder(arena)
            .buffer_settings(
                fuchsia_sysmem2::wire::BufferMemorySettings::Builder(arena).heap(heap).Build())
            .image_format_constraints(
                fuchsia_sysmem2::wire::ImageFormatConstraints::Builder(arena)
                    .pixel_format(fuchsia_images2::wire::PixelFormat::kB8G8R8A8)
                    .Build())
            .Build();
    auto info = fuchsia_sysmem2::wire::BufferCollectionInfo::Builder(arena)
                    .buffers(std::move(buffers))
                    .settings(settings)
                    .Build();
    auto response =
        fuchsia_sysmem2::wire::BufferCollectionWaitForAllBuffersAllocatedResponse::Builder(arena)
            .buffer_collection_info(info)
            .Build();
    completer.Reply(fit::ok(&response));
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected BufferCollection call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }
};

class BindingFakeAllocator : public fidl::testing::WireTestBase<fuchsia_sysmem2::Allocator> {
 public:
  BindingFakeAllocator(async_dispatcher_t* dispatcher, DeviceLocalBufferCollection* collection)
      : dispatcher_(dispatcher), collection_(collection) {}

  void BindSharedCollection(BindSharedCollectionRequestView request,
                            BindSharedCollectionCompleter::Sync& completer) override {
    fidl::BindServer(dispatcher_, std::move(request->buffer_collection_request()), collection_);
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Allocator call: " << name;
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

 private:
  async_dispatcher_t* const dispatcher_;
  DeviceLocalBufferCollection* const collection_;
};

class GoldfishDisplayEngineSubmitConfigTest : public testing::Test {
 protected:
  void SetUp() override {
    ASSERT_OK(server_loop_.StartThread("goldfish-display-test-servers"));

    auto [control_client, control_server] =
        fidl::Endpoints<fuchsia_hardware_goldfish::ControlDevice>::Create();
    fidl::BindServer(server_loop_.dispatcher(), std::move(control_server), &fake_control_);

    auto [rc_pipe_client, rc_pipe_server] =
        fidl::Endpoints<fuchsia_hardware_goldfish_pipe::Bus>::Create();
    fidl::BindServer(server_loop_.dispatcher(), std::move(rc_pipe_server), &fake_pipe_bus_);

    auto [engine_pipe_client, engine_pipe_server] =
        fidl::Endpoints<fuchsia_hardware_goldfish_pipe::Bus>::Create();

    auto [sysmem_client, sysmem_server] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
    fidl::BindServer(server_loop_.dispatcher(), std::move(sysmem_server), &fake_allocator_);

    auto render_control = std::make_unique<RenderControl>();
    ASSERT_OK(render_control->InitRcPipe(fidl::WireSyncClient(std::move(rc_pipe_client))));

    display_engine_ = std::make_unique<DisplayEngine>(
        std::move(control_client), std::move(engine_pipe_client), std::move(sysmem_client),
        std::move(render_control), display_event_dispatcher_->async_dispatcher(),
        &engine_events_fidl_);
    display_engine_->SetupPrimaryDisplayForTesting(kDisplayWidthPx, kDisplayHeightPx,
                                                   kDisplayRefreshRateHz);
  }

  void TearDown() override {
    if (display_engine_ != nullptr && imported_image_id_.has_value()) {
      display_engine_->ReleaseImage(imported_image_id_.value());
      imported_image_id_.reset();
    }
    if (display_engine_ != nullptr && imported_collection_id_.has_value()) {
      EXPECT_OK(display_engine_->ReleaseBufferCollection(imported_collection_id_.value()));
      imported_collection_id_.reset();
    }

    // Drain any tasks already posted to the background event dispatcher (such
    // as SubmitConfiguration and ReleaseImage's ColorBuffer deletion) before
    // shutting down dispatchers, so shutdown cannot cancel ColorBuffer deletion.
    libsync::Completion dispatcher_drained;
    zx_status_t post_status =
        async::PostTask(display_event_dispatcher_->async_dispatcher(),
                        [&dispatcher_drained] { dispatcher_drained.Signal(); });
    if (post_status == ZX_OK) {
      dispatcher_drained.Wait();
    }

    driver_runtime_.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
    display_engine_.reset();
    server_loop_.Shutdown();
  }

  DisplayEngine& display_engine() { return *display_engine_; }
  const FakeControlDevice& fake_control() const { return fake_control_; }
  const FailingCallPipeBus& fake_pipe_bus() const { return fake_pipe_bus_; }

  void SetImportedCollectionId(display::DriverBufferCollectionId id) {
    imported_collection_id_ = id;
  }
  void ClearImportedCollectionId() { imported_collection_id_.reset(); }
  void SetImportedImageId(display::DriverImageId id) { imported_image_id_ = id; }
  void ClearImportedImageId() { imported_image_id_.reset(); }

 private:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;
  fdf::UnownedSynchronizedDispatcher display_event_dispatcher_ =
      driver_runtime_.StartBackgroundDispatcher();

  async::Loop server_loop_{&kAsyncLoopConfigNeverAttachToThread};
  FakeControlDevice fake_control_;
  FailingCallPipeBus fake_pipe_bus_;
  DeviceLocalBufferCollection fake_collection_;
  BindingFakeAllocator fake_allocator_{server_loop_.dispatcher(), &fake_collection_};

  display::DisplayEngineEventsFidl engine_events_fidl_;
  std::unique_ptr<DisplayEngine> display_engine_;
  std::optional<display::DriverBufferCollectionId> imported_collection_id_;
  std::optional<display::DriverImageId> imported_image_id_;
};

TEST_F(GoldfishDisplayEngineSubmitConfigTest, HandlesSetColorBufferVulkanModeError) {
  auto [token_client, token_server] =
      fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
  static constexpr display::DriverBufferCollectionId kCollectionId(1);
  ASSERT_OK(display_engine().ImportBufferCollection(kCollectionId, std::move(token_client)));
  SetImportedCollectionId(kCollectionId);

  static constexpr display::ImageMetadata kImageMetadata({
      .width = kDisplayWidthPx,
      .height = kDisplayHeightPx,
      .tiling_type = display::ImageTilingType::kLinear,
  });
  zx::result<display::DriverImageId> image_id =
      display_engine().ImportImage(kImageMetadata, kCollectionId, /*buffer_index=*/0);
  ASSERT_OK(image_id);
  SetImportedImageId(image_id.value());

  static constexpr display::Rectangle kDisplayArea = {
      {.x = 0, .y = 0, .width = kDisplayWidthPx, .height = kDisplayHeightPx}};
  const display::DriverLayer layers[] = {
      display::DriverLayer({
          .display_destination = kDisplayArea,
          .image_source = kDisplayArea,
          .image_id = image_id.value(),
          .image_metadata = kImageMetadata,
          .fallback_color = display::Color(
              {.format = display::PixelFormat::kB8G8R8A8, .bytes = {{0, 0, 0, 0, 0, 0, 0, 0}}}),
          .alpha_mode = display::AlphaMode::kDisable,
          .image_source_transformation = display::CoordinateTransformation::kIdentity,
      }),
  };

  // Regression test: SubmitConfiguration() must not dereference status.value()
  // when RenderControl::SetColorBufferVulkanMode() returns an error.
  display_engine().SubmitConfiguration(display::DisplayId(1), display::ModeId(1),
                                       display::ColorConversion::kIdentity, layers,
                                       display::DriverConfigStamp(1));
  EXPECT_EQ(fake_control().get_buffer_handle_calls(), 1);
  EXPECT_EQ(fake_pipe_bus().call_count(), 1);

  display_engine().ReleaseImage(image_id.value());
  ClearImportedImageId();
  ASSERT_OK(display_engine().ReleaseBufferCollection(kCollectionId));
  ClearImportedCollectionId();
}

}  // namespace

}  // namespace goldfish
