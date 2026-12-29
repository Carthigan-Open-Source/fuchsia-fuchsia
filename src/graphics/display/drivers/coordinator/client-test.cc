// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/client.h"

#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/wire.h>
#include <fidl/fuchsia.hardware.display/cpp/wire_test_base.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/cpp/arena.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/dispatcher.h>
#include <lib/fidl/cpp/wire/client_base.h>
#include <lib/fidl/cpp/wire/wire_messaging.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/reader.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/result.h>
#include <zircon/assert.h>
#include <zircon/errors.h>

#include <algorithm>
#include <array>
#include <cstdint>
#include <memory>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/graphics/display/drivers/coordinator/added-display-info.h"
#include "src/graphics/display/drivers/coordinator/client-id.h"
#include "src/graphics/display/drivers/coordinator/controller.h"
#include "src/graphics/display/drivers/coordinator/engine-driver-client-fidl.h"
#include "src/graphics/display/drivers/coordinator/testing/deferred-import-image-reply.h"
#include "src/graphics/display/drivers/coordinator/testing/mock-engine-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/client-priority.h"
#include "src/graphics/display/lib/api-types/cpp/color.h"
#include "src/graphics/display/lib/api-types/cpp/config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/coordinate-transformation.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/driver-image-id.h"
#include "src/graphics/display/lib/api-types/cpp/engine-info.h"
#include "src/graphics/display/lib/api-types/cpp/event-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-buffer-usage.h"
#include "src/graphics/display/lib/api-types/cpp/image-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-metadata.h"
#include "src/graphics/display/lib/api-types/cpp/image-tiling-type.h"
#include "src/graphics/display/lib/api-types/cpp/layer-id.h"
#include "src/graphics/display/lib/api-types/cpp/mode.h"
#include "src/graphics/display/lib/api-types/cpp/pixel-format.h"
#include "src/graphics/display/lib/api-types/cpp/power-mode.h"
#include "src/graphics/display/lib/api-types/cpp/rectangle.h"
#include "src/graphics/display/lib/api-types/cpp/vsync-ack-cookie.h"
#include "src/lib/testing/predicates/status.h"

namespace display_coordinator {

namespace {

class MockCoordinatorListener
    : public fidl::WireServer<fuchsia_hardware_display::CoordinatorListener> {
 public:
  MockCoordinatorListener() = default;
  ~MockCoordinatorListener() = default;

  void OnDisplaysChanged(OnDisplaysChangedRequestView request,
                         OnDisplaysChangedCompleter::Sync& completer) override {
    latest_added_display_infos_ = std::vector(request->added.begin(), request->added.end());
    latest_removed_display_ids_ = {};
    for (fuchsia_hardware_display_types::wire::DisplayId fidl_id : request->removed) {
      latest_removed_display_ids_.push_back(display::DisplayId(fidl_id));
    }
  }

  void OnVsync2(OnVsync2RequestView request, OnVsync2Completer::Sync& completer) override {
    ++vsync2_count_;
    latest_vsync_display_id_ = display::DisplayId(request->display_id);
    latest_vsync_timestamp_ = zx::time_monotonic(request->timestamp);
    latest_vsync_cookie_ = display::VsyncAckCookie(request->cookie);
  }
  void OnConfigLatched(OnConfigLatchedRequestView request,
                       OnConfigLatchedCompleter::Sync& completer) override {
    ++config_latched_count_;
    latest_latched_display_id_ = display::DisplayId(request->display_id);
    latest_latched_timestamp_ = zx::time_monotonic(request->timestamp);
    latest_latched_config_stamp_ = display::ConfigStamp(request->latched_config_stamp);
    latched_events_.emplace_back(latest_latched_display_id_, latest_latched_config_stamp_);
  }

  void OnClientOwnershipChange(OnClientOwnershipChangeRequestView request,
                               OnClientOwnershipChangeCompleter::Sync& completer) override {
    client_has_ownership_ = request->has_ownership;
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_hardware_display::CoordinatorListener> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  std::vector<fuchsia_hardware_display::wire::Info> latest_added_display_infos() const {
    return latest_added_display_infos_;
  }
  std::vector<display::DisplayId> latest_removed_display_ids() const {
    return latest_removed_display_ids_;
  }
  bool client_has_ownership() const { return client_has_ownership_; }
  uint64_t vsync2_count() const { return vsync2_count_; }
  uint64_t config_latched_count() const { return config_latched_count_; }
  display::DisplayId latest_vsync_display_id() const { return latest_vsync_display_id_; }
  zx::time_monotonic latest_vsync_timestamp() const { return latest_vsync_timestamp_; }
  display::VsyncAckCookie latest_vsync_cookie() const { return latest_vsync_cookie_; }
  display::DisplayId latest_latched_display_id() const { return latest_latched_display_id_; }
  zx::time_monotonic latest_latched_timestamp() const { return latest_latched_timestamp_; }
  display::ConfigStamp latest_latched_config_stamp() const { return latest_latched_config_stamp_; }
  const std::vector<std::pair<display::DisplayId, display::ConfigStamp>>& latched_events() const {
    return latched_events_;
  }

 private:
  std::vector<fuchsia_hardware_display::wire::Info> latest_added_display_infos_;
  std::vector<display::DisplayId> latest_removed_display_ids_;
  bool client_has_ownership_ = false;
  uint64_t vsync2_count_ = 0;
  uint64_t config_latched_count_ = 0;
  display::DisplayId latest_vsync_display_id_ = display::kInvalidDisplayId;
  zx::time_monotonic latest_vsync_timestamp_ = zx::time_monotonic::infinite_past();
  display::VsyncAckCookie latest_vsync_cookie_ = display::kInvalidVsyncAckCookie;
  display::DisplayId latest_latched_display_id_ = display::kInvalidDisplayId;
  zx::time_monotonic latest_latched_timestamp_ = zx::time_monotonic::infinite_past();
  display::ConfigStamp latest_latched_config_stamp_ = display::kInvalidConfigStamp;
  std::vector<std::pair<display::DisplayId, display::ConfigStamp>> latched_events_;
};

constexpr display::ImageMetadata kImageMetadata({
    .width = 640,
    .height = 480,
    .tiling_type = display::ImageTilingType::kLinear,
});
constexpr display::ImageMetadata kCaptureImageMetadata({
    .width = 640,
    .height = 480,
    .tiling_type = display::ImageTilingType::kCapture,
});

// Not zero, so that a lost buffer index fails the engine request check.
constexpr uint32_t kBufferIndex = 3;

constexpr uint32_t kMaxOutstandingImageImports =
    fuchsia_hardware_display::wire::kMaxOutstandingImageImports;

// A buffer collection, by the IDs the client and the engine driver know it by.
struct TestBufferCollection {
  display::BufferCollectionId id;
  display::DriverBufferCollectionId driver_id;
};

// The Controller assigns driver buffer collection IDs in order, starting at 1.
constexpr TestBufferCollection kBufferCollection = {
    .id = display::BufferCollectionId(1),
    .driver_id = display::DriverBufferCollectionId(1),
};
constexpr TestBufferCollection kOtherBufferCollection = {
    .id = display::BufferCollectionId(2),
    .driver_id = display::DriverBufferCollectionId(2),
};

class CoordinatorEventHandler
    : public fidl::WireAsyncEventHandler<fuchsia_hardware_display::Coordinator> {
 public:
  void on_fidl_error(fidl::UnbindInfo unbind_info) override { unbind_info_ = unbind_info; }

  const std::optional<fidl::UnbindInfo>& unbind_info() const { return unbind_info_; }

  // Forgets the error of a previous connection.
  void Reset() { unbind_info_.reset(); }

 private:
  std::optional<fidl::UnbindInfo> unbind_info_;
};

// A `Coordinator.ImportImage()` call whose `Engine.ImportImage()` call waits in
// the mock engine for its reply.
struct OutstandingImport {
  testing::DeferredImportImageReply engine_reply;

  // Set to the status of the coordinator's reply when it arrives.
  std::optional<zx_status_t> reply;
};

class ClientTest : public ::testing::Test {
 public:
  static constexpr display::DisplayId kDisplayId{1};

  virtual bool IsSplitVsyncSupported() const { return false; }

  uint64_t ReadVsyncMonitorCount() {
    auto hierarchy_result = inspect::ReadFromVmo(inspector_.DuplicateVmo());
    ZX_ASSERT(hierarchy_result.is_ok());
    const inspect::Hierarchy* vsync_monitor =
        hierarchy_result.value().GetByPath({"display", "vsync_monitor"});
    ZX_ASSERT(vsync_monitor != nullptr);
    const inspect::UintPropertyValue* count =
        vsync_monitor->node().get_property<inspect::UintPropertyValue>("vsync_count");
    ZX_ASSERT(count != nullptr);
    return count->value();
  }

  void SetUp() override {
    auto [engine_client_end, engine_server_end] =
        fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
    fdf::BindServer(engine_dispatcher_->get(), std::move(engine_server_end), &mock_engine_);
    std::unique_ptr<EngineDriverClient> engine_driver_client =
        std::make_unique<EngineDriverClientFidl>(std::move(engine_client_end),
                                                 driver_dispatcher_->borrow());

    auto [listener_client_end, listener_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    listener_server_binding_.emplace(fidl::BindServer(driver_dispatcher_->async_dispatcher(),
                                                      std::move(listener_server_end),
                                                      &mock_coordinator_listener));

    auto [coordinator_client_end, coordinator_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    coordinator_client_end_ = std::move(coordinator_client_end);

    const bool is_split_vsync_supported = IsSplitVsyncSupported();
    mock_engine_.ExpectCompleteCoordinatorConnection(
        [is_split_vsync_supported](
            fuchsia_hardware_display_engine::wire::EngineCompleteCoordinatorConnectionRequest*
                request,
            fdf::Arena& arena,
            testing::MockEngineFidl::CompleteCoordinatorConnectionCompleter::Sync& completer) {
          const display::EngineInfo engine_info({
              .max_layer_count = 3,
              .max_connected_display_count = 2,
              .is_capture_supported = true,
              .is_split_vsync_supported = is_split_vsync_supported,
          });
          completer.buffer(arena).Reply(engine_info.ToFidl());
        });
    zx::result<std::unique_ptr<Controller>> create_controller_result = Controller::Create(
        std::move(engine_driver_client), driver_dispatcher_->borrow(), inspector_,
        /*fallback_horizontal_size_mm=*/0, /*fallback_vertical_size_mm=*/0);
    ASSERT_OK(create_controller_result);
    controller_ = std::move(create_controller_result).value();

    AddDisplay(kDisplayId);

    zx::result<> create_result = controller_->CreateClient(display::ClientPriority::kCompositor,
                                                           std::move(coordinator_server_end),
                                                           std::move(listener_client_end));
    ASSERT_OK(create_result);

    client_ = controller_->ClientsForTesting().GetClientOwningDisplays();
    ASSERT_EQ(display::ClientPriority::kCompositor, client_->priority());
    ASSERT_EQ(ClientId(1), client_->id());
  }

  void AddDisplay(display::DisplayId display_id) {
    auto added_display_info = std::make_unique<AddedDisplayInfo>();
    added_display_info->display_id = display_id;
    added_display_info->pixel_formats = {display::PixelFormat::kB8G8R8A8};
    added_display_info->preferred_modes = {
        display::Mode(
            {.active_width = 640, .active_height = 480, .refresh_rate_millihertz = 60'000}),
    };
    controller_->OnDisplayAdded(std::move(added_display_info));
    driver_runtime_.RunUntilIdle();
  }

  // `PrepareStop()` releases the client's remaining images, and then its
  // buffer collections, on the engine driver. Tests that leave either behind
  // set the matching expectations as their last statements.
  void TearDown() override {
    client_ = nullptr;
    coordinator_.reset();
    if (!prepare_stop_called_) {
      PrepareStop();
    }
    driver_runtime_.RunUntilIdle();
    controller_.reset();
    mock_engine_.CheckAllCallsReplayed();
    driver_runtime_.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
    mock_engine_.CheckAllCallsReplayed();
  }

  // Runs `Controller::PrepareStop()`, and waits for its last engine call.
  void PrepareStop() {
    libsync::Completion engine_unset_listener_received;
    mock_engine_.ExpectUnsetListener(
        [&](fdf::Arena& arena, testing::MockEngineFidl::UnsetListenerCompleter::Sync& completer) {
          engine_unset_listener_received.Signal();
        });
    controller_->PrepareStop();
    engine_unset_listener_received.Wait();
    prepare_stop_called_ = true;
  }

  // Binds `coordinator_` to the connection of the client created in `SetUp()`.
  void BindCoordinator() {
    coordinator_.emplace(std::move(coordinator_client_end_), driver_dispatcher_->async_dispatcher(),
                         &coordinator_event_handler_);
  }

  // Connects a new compositor client, and binds `coordinator_` to it.
  //
  // The client created in `SetUp()` must have been destroyed.
  void ConnectNewClient() {
    auto [listener_client_end, listener_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    new_client_listener_server_binding_.emplace(
        fidl::BindServer(driver_dispatcher_->async_dispatcher(), std::move(listener_server_end),
                         &mock_coordinator_listener));
    auto [coordinator_client_end, coordinator_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    ASSERT_OK(controller_->CreateClient(display::ClientPriority::kCompositor,
                                        std::move(coordinator_server_end),
                                        std::move(listener_client_end)));

    coordinator_event_handler_.Reset();
    coordinator_.emplace(std::move(coordinator_client_end), driver_dispatcher_->async_dispatcher(),
                         &coordinator_event_handler_);
  }

  // Sends a two-way call on `coordinator_`, and waits for the reply. The
  // coordinator has processed all the calls sent before it.
  void RoundTripCoordinator() {
    bool replied = false;
    (*coordinator_)
        ->GetLatestCommittedConfigStamp()
        .Then([&](fidl::WireUnownedResult<
                  fuchsia_hardware_display::Coordinator::GetLatestCommittedConfigStamp>& result) {
          EXPECT_TRUE(result.ok()) << result.FormatDescription();
          replied = true;
        });
    driver_runtime_.RunUntil([&] { return replied; });
  }

  void WaitForConnectionClosed() {
    driver_runtime_.RunUntil([&] { return coordinator_event_handler_.unbind_info().has_value(); });
  }

  // The client connected to `coordinator_` is destroyed once it processes the
  // closure of its connection.
  void WaitForClientDestroyed() {
    client_ = nullptr;
    driver_runtime_.RunUntil(
        [&] { return controller_->ClientsForTesting().GetClientOwningDisplays() == nullptr; });
  }

  // Imports `buffer_collection` on `coordinator_`.
  void ImportBufferCollection(const TestBufferCollection& buffer_collection = kBufferCollection) {
    mock_engine_.ExpectImportBufferCollection(
        [driver_id = buffer_collection.driver_id](
            fuchsia_hardware_display_engine::wire::EngineImportBufferCollectionRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::ImportBufferCollectionCompleter::Sync& completer) {
          EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), driver_id);
          completer.buffer(arena).ReplySuccess();
        });

    auto [token_client_end, token_server_end] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    bool replied = false;
    (*coordinator_)
        ->ImportBufferCollection(buffer_collection.id.ToFidl(), std::move(token_client_end))
        .Then([&](fidl::WireUnownedResult<
                  fuchsia_hardware_display::Coordinator::ImportBufferCollection>& result) {
          replied = true;
          ASSERT_OK(result.status()) << result.FormatDescription();
          EXPECT_OK(result.value());
        });
    driver_runtime_.RunUntil([&] { return replied; });
  }

  void CreateLayer(display::LayerId layer_id) {
    bool replied = false;
    (*coordinator_)
        ->CreateLayer(layer_id.ToFidl())
        .Then([&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::CreateLayer>&
                      result) {
          replied = true;
          ASSERT_OK(result.status()) << result.FormatDescription();
          EXPECT_OK(result.value());
        });
    driver_runtime_.RunUntil([&] { return replied; });
  }

  display::DriverConfigStamp CommitColorLayerConfig(display::LayerId layer_id,
                                                    display::ConfigStamp stamp) {
    if (!coordinator_.has_value()) {
      BindCoordinator();
    }
    CreateLayer(layer_id);

    static constexpr std::array<uint8_t, 8> kBlackBytes = {0, 0, 0, 255, 0, 0, 0, 0};
    static constexpr display::Color kBlack({
        .format = display::PixelFormat::kB8G8R8A8,
        .bytes = kBlackBytes,
    });
    static constexpr display::Rectangle kFullscreen({
        .x = 0,
        .y = 0,
        .width = 640,
        .height = 480,
    });
    EXPECT_TRUE((*coordinator_)
                    ->SetLayerColorConfig(layer_id.ToFidl(), kBlack.ToFidl(), kFullscreen.ToFidl())
                    .ok());

    fuchsia_hardware_display::wire::LayerId fidl_layer = layer_id.ToFidl();
    EXPECT_TRUE((*coordinator_)
                    ->SetDisplayLayers(
                        kDisplayId.ToFidl(),
                        fidl::VectorView<fuchsia_hardware_display::wire::LayerId>::FromExternal(
                            &fidl_layer, 1))
                    .ok());

    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
    bool checked = false;
    (*coordinator_)
        ->CheckConfig()
        .Then(
            [&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::CheckConfig>& res) {
              ASSERT_TRUE(res.ok()) << res.FormatDescription();
              EXPECT_EQ(display::ConfigCheckResult(res->res), display::ConfigCheckResult::kOk);
              checked = true;
            });
    driver_runtime_.RunUntil([&] { return checked; });

    if (!expected_initial_minimum_rgb_) {
      expected_initial_minimum_rgb_ = true;
      mock_engine_.ExpectSetMinimumRgb(
          [](fuchsia_hardware_display_engine::wire::EngineSetMinimumRgbRequest*, fdf::Arena& arena,
             testing::MockEngineFidl::SetMinimumRgbCompleter::Sync& completer) {
            completer.buffer(arena).ReplySuccess();
          });
    }

    display::DriverConfigStamp submitted_driver_stamp = display::kInvalidDriverConfigStamp;
    mock_engine_.ExpectSubmitConfiguration(
        [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplayId);
          submitted_driver_stamp = display::DriverConfigStamp(request->config_stamp);
          completer.buffer(arena).Reply();
        });

    fidl::Arena arena;
    auto builder = fuchsia_hardware_display::wire::CoordinatorCommitConfigRequest::Builder(arena);
    builder.stamp(stamp.ToFidl());
    EXPECT_TRUE((*coordinator_)->CommitConfig(builder.Build()).ok());
    RoundTripCoordinator();
    EXPECT_NE(submitted_driver_stamp, display::kInvalidDriverConfigStamp);
    return submitted_driver_stamp;
  }

  // Sends `Coordinator.ImportImage()` on `coordinator_`, for buffer
  // `kBufferIndex` in `buffer_collection`.
  //
  // `reply` must be non-null, and `*reply` must outlive the pending call.
  // `*reply` is set to the status of the reply when it arrives, and is not set
  // if the connection closes first.
  void SendImportImage(display::ImageId image_id, std::optional<zx_status_t>* reply,
                       const display::ImageMetadata& image_metadata = kImageMetadata,
                       const TestBufferCollection& buffer_collection = kBufferCollection) {
    ZX_ASSERT(reply != nullptr);
    (*coordinator_)
        ->ImportImage(image_metadata.ToFidl(), buffer_collection.id.ToFidl(), kBufferIndex,
                      image_id.ToFidl())
        .Then([reply](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::ImportImage>&
                          result) {
          if (!result.ok()) {
            return;
          }
          EXPECT_FALSE(reply->has_value());
          *reply = result->is_ok() ? ZX_OK : result->error_value();
        });
  }

  // Sends `Coordinator.ImportImage()` for `image_id`, and waits until the mock
  // engine has received the resulting `Engine.ImportImage()` call, whose reply
  // the test sends later.
  std::unique_ptr<OutstandingImport> StartOutstandingImport(
      display::ImageId image_id,
      const TestBufferCollection& buffer_collection = kBufferCollection) {
    auto import = std::make_unique<OutstandingImport>();
    mock_engine_.ExpectImportImage(import->engine_reply.Checker({{
        .image_metadata = kImageMetadata,
        .buffer_collection_id = buffer_collection.driver_id,
        .buffer_index = kBufferIndex,
    }}));
    SendImportImage(image_id, &import->reply, kImageMetadata, buffer_collection);
    driver_runtime_.RunUntil([&] { return import->engine_reply.received(); });
    return import;
  }

  // Starts `count` outstanding imports, with image IDs 1 to `count`.
  std::vector<std::unique_ptr<OutstandingImport>> StartOutstandingImports(uint32_t count) {
    std::vector<std::unique_ptr<OutstandingImport>> imports;
    for (uint32_t i = 0; i < count; ++i) {
      imports.push_back(StartOutstandingImport(display::ImageId(i + 1)));
    }
    return imports;
  }

  // Replies to `import`'s engine call from a task on the mock engine's
  // dispatcher, while the coordinator's dispatcher is idle. The driver runtime
  // then delivers the reply on the engine driver's thread, before the task
  // returns. The test thread keeps the coordinator's dispatcher idle until then.
  void ReplySuccessFromEngineDispatcher(OutstandingImport& import,
                                        display::DriverImageId driver_image_id) {
    libsync::Completion engine_reply_sent;
    ASSERT_OK(async::PostTask(engine_dispatcher_->async_dispatcher(), [&] {
      import.engine_reply.ReplySuccess(driver_image_id);
      engine_reply_sent.Signal();
    }));
    engine_reply_sent.Wait();
  }

  // `received`, if not null, is signaled when the call arrives.
  void ExpectEngineReleaseImage(display::DriverImageId driver_image_id,
                                libsync::Completion* received = nullptr) {
    mock_engine_.ExpectReleaseImage(
        [driver_image_id, received](
            fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
            fdf::Arena& arena) {
          EXPECT_EQ(display::DriverImageId(request->image_id), driver_image_id);
          if (received != nullptr) {
            received->Signal();
          }
        });
  }

  // `received`, if not null, is signaled when the call arrives.
  void ExpectEngineReleaseBufferCollection(
      const TestBufferCollection& buffer_collection = kBufferCollection,
      libsync::Completion* received = nullptr) {
    mock_engine_.ExpectReleaseBufferCollection(
        [driver_id = buffer_collection.driver_id, received](
            fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
          EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id), driver_id);
          completer.buffer(arena).ReplySuccess();
          if (received != nullptr) {
            received->Signal();
          }
        });
  }

  // Makes a synchronous engine call. The strict mock engine crashes the test if
  // it received any call that the test did not expect before this one.
  void FlushEngineCalls() {
    mock_engine_.ExpectSetMinimumRgb(
        [](fuchsia_hardware_display_engine::wire::EngineSetMinimumRgbRequest* request,
           fdf::Arena& arena, testing::MockEngineFidl::SetMinimumRgbCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
    EXPECT_OK(controller_->engine_driver_client()->SetMinimumRgb(0));
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;
  inspect::Inspector inspector_;

  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ = driver_runtime_.GetForegroundDispatcher();
  fdf::UnownedSynchronizedDispatcher engine_dispatcher_ =
      driver_runtime_.StartBackgroundDispatcher();

  testing::MockEngineFidl mock_engine_;
  MockCoordinatorListener mock_coordinator_listener;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_display::CoordinatorListener>>
      listener_server_binding_;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_display::CoordinatorListener>>
      new_client_listener_server_binding_;

  fidl::ClientEnd<fuchsia_hardware_display::Coordinator> coordinator_client_end_;
  CoordinatorEventHandler coordinator_event_handler_;
  std::optional<fidl::WireClient<fuchsia_hardware_display::Coordinator>> coordinator_;

  std::unique_ptr<Controller> controller_;
  Client* client_ = nullptr;
  bool expected_initial_minimum_rgb_ = false;
  bool prepare_stop_called_ = false;
};

TEST_F(ClientTest, ClientConfigLatchedDelivery) {
  constexpr display::DriverConfigStamp kDriverStampValue(1);
  constexpr display::ConfigStamp kClientStampValue(2);
  constexpr zx::time_monotonic kLatchTimestamp(123'456'789);

  client_->UpdateConfigStampMapping({
      .display_id = kDisplayId,
      .driver_stamp = kDriverStampValue,
      .client_stamp = kClientStampValue,
  });

  client_->OnDisplayConfigLatched(kDisplayId, kLatchTimestamp, kDriverStampValue);

  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_display_id(), kDisplayId);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_timestamp(), kLatchTimestamp);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), kClientStampValue);
}

TEST_F(ClientTest, ClientVsync2Delivery) {
  constexpr zx::time_monotonic kVsyncTimestamp(987'654'321);

  client_->OnDisplayVsync2(kDisplayId, kVsyncTimestamp);

  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_vsync_display_id(), kDisplayId);
  EXPECT_EQ(mock_coordinator_listener.latest_vsync_timestamp(), kVsyncTimestamp);
  EXPECT_EQ(mock_coordinator_listener.latest_vsync_cookie(), display::kInvalidVsyncAckCookie);
}

TEST_F(ClientTest, ClientVSyncPeerClosed) {
  client_->UpdateConfigStampMapping({
      .display_id = kDisplayId,
      .driver_stamp = display::DriverConfigStamp(1),
      .client_stamp = display::ConfigStamp(2),
  });
  listener_server_binding_->Close(ZX_OK);
  driver_runtime_.RunUntilIdle();

  client_->OnDisplayVsync2(kDisplayId, zx::time_monotonic(0));
  client_->OnDisplayConfigLatched(kDisplayId, zx::time_monotonic(0), display::DriverConfigStamp(1));
}

TEST_F(ClientTest, ClientMustDrainUntilThrottledPendingStamps) {
  constexpr size_t kNumPendingStamps = 5;
  constexpr std::array<uint64_t, kNumPendingStamps> kDriverStampValues = {1u, 2u, 3u, 4u, 5u};
  constexpr std::array<uint64_t, kNumPendingStamps> kClientStampValues = {2u, 3u, 4u, 5u, 6u};

  for (size_t i = 0; i < kNumPendingStamps; i++) {
    client_->UpdateConfigStampMapping({
        .display_id = kDisplayId,
        .driver_stamp = display::DriverConfigStamp(kDriverStampValues[i]),
        .client_stamp = display::ConfigStamp(kClientStampValues[i]),
    });
  }

  client_->OnDisplayConfigLatched(kDisplayId, zx::time_monotonic(0),
                                  display::DriverConfigStamp(kDriverStampValues.back()));

  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 1u);
  EXPECT_EQ(client_->pending_displayed_config_stamps().front().driver_stamp,
            display::DriverConfigStamp(kDriverStampValues.back()));
}

TEST_F(ClientTest, PerDisplayConfigStampPruningPreservesOtherDisplay) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);
  AddDisplay(kDisplay2);

  client_->UpdateConfigStampMapping({
      .display_id = kDisplay1,
      .driver_stamp = display::DriverConfigStamp(1),
      .client_stamp = display::ConfigStamp(10),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay2,
      .driver_stamp = display::DriverConfigStamp(2),
      .client_stamp = display::ConfigStamp(20),
  });

  // A latch on display 2 must not prune display 1's earlier pending stamp.
  client_->OnDisplayConfigLatched(kDisplay2, zx::time_monotonic(0), display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(20));
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 2u);

  // Display 1's subsequent latch must still resolve to its client stamp.
  client_->OnDisplayConfigLatched(kDisplay1, zx::time_monotonic(0), display::DriverConfigStamp(1));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(10));
}

TEST_F(ClientTest, InterleavedPerDisplayConfigStampsAndMismatchedVsync) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);
  AddDisplay(kDisplay2);

  client_->UpdateConfigStampMapping({
      .display_id = kDisplay1,
      .driver_stamp = display::DriverConfigStamp(1),
      .client_stamp = display::ConfigStamp(10),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay2,
      .driver_stamp = display::DriverConfigStamp(2),
      .client_stamp = display::ConfigStamp(20),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay1,
      .driver_stamp = display::DriverConfigStamp(3),
      .client_stamp = display::ConfigStamp(30),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay2,
      .driver_stamp = display::DriverConfigStamp(4),
      .client_stamp = display::ConfigStamp(40),
  });

  // Mismatched (kDisplay1, 2) delivers no OnConfigLatched and evicts no stamps.
  client_->OnDisplayConfigLatched(kDisplay1, zx::time_monotonic(0), display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(mock_coordinator_listener.latched_events().empty());
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 4u);

  // Latch (kDisplay2, 4) evicts (kDisplay2, 2) while preserving (kDisplay1, 1),
  // (kDisplay1, 3), and (kDisplay2, 4).
  client_->OnDisplayConfigLatched(kDisplay2, zx::time_monotonic(0), display::DriverConfigStamp(4));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(40));
  const auto& pending = client_->pending_displayed_config_stamps();
  ASSERT_EQ(pending.size(), 3u);
  auto it = pending.begin();
  EXPECT_EQ(it->display_id, kDisplay1);
  EXPECT_EQ(it->driver_stamp, display::DriverConfigStamp(1));
  ++it;
  EXPECT_EQ(it->display_id, kDisplay1);
  EXPECT_EQ(it->driver_stamp, display::DriverConfigStamp(3));
  ++it;
  EXPECT_EQ(it->display_id, kDisplay2);
  EXPECT_EQ(it->driver_stamp, display::DriverConfigStamp(4));

  // Both kDisplay1 stamps remain resolvable.
  client_->OnDisplayConfigLatched(kDisplay1, zx::time_monotonic(0), display::DriverConfigStamp(1));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(10));

  client_->OnDisplayConfigLatched(kDisplay1, zx::time_monotonic(0), display::DriverConfigStamp(3));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(30));
}

TEST_F(ClientTest, OnDisplaysChangedRemovesOnlyRemovedDisplayStamps) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);
  AddDisplay(kDisplay2);

  client_->UpdateConfigStampMapping({
      .display_id = kDisplay1,
      .driver_stamp = display::DriverConfigStamp(1),
      .client_stamp = display::ConfigStamp(10),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay2,
      .driver_stamp = display::DriverConfigStamp(2),
      .client_stamp = display::ConfigStamp(20),
  });

  std::array<display::DisplayId, 1> removed = {kDisplay1};
  client_->OnDisplaysChanged(/*added_display_ids=*/{}, removed);

  ASSERT_EQ(client_->pending_displayed_config_stamps().size(), 1u);
  EXPECT_EQ(client_->pending_displayed_config_stamps().front().display_id, kDisplay2);

  client_->OnDisplayConfigLatched(kDisplay2, zx::time_monotonic(0), display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), display::ConfigStamp(20));
}

TEST_F(ClientTest, ClientClosesFidlConnection) {
  client_ = nullptr;
  coordinator_client_end_.reset();
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(nullptr, controller_->ClientsForTesting().GetClientOwningDisplays());
}

TEST_F(ClientTest, NonOwningClientCannotStartCaptureOrSetDisplayPowerMode) {
  MockCoordinatorListener virtcon_listener;
  auto [listener_client_end, listener_server_end] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  fidl::ServerBindingRef listener_binding = fidl::BindServer(
      driver_dispatcher_->async_dispatcher(), std::move(listener_server_end), &virtcon_listener);

  auto [coordinator_client_end, coordinator_server_end] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  ASSERT_OK(controller_->CreateClient(display::ClientPriority::kVirtcon,
                                      std::move(coordinator_server_end),
                                      std::move(listener_client_end)));
  driver_runtime_.RunUntilIdle();
  ASSERT_FALSE(virtcon_listener.client_has_ownership());

  fidl::WireSyncClient<fuchsia_hardware_display::Coordinator> virtcon_client(
      std::move(coordinator_client_end));
  driver_runtime_.PerformBlockingWork([&]() {
    auto capture_result =
        virtcon_client->StartCapture(display::EventId(1).ToFidl(), display::ImageId(1).ToFidl());
    ASSERT_TRUE(capture_result.ok());
    ASSERT_TRUE(capture_result->is_error());
    EXPECT_STATUS(capture_result->error_value(), ZX_ERR_NOT_CONNECTED);

    auto power_result = virtcon_client->SetDisplayPowerMode(display::DisplayId(1).ToFidl(),
                                                            display::PowerMode::kOff.ToFidl());
    ASSERT_TRUE(power_result.ok());
    ASSERT_TRUE(power_result->is_error());
    EXPECT_STATUS(power_result->error_value(), ZX_ERR_NOT_CONNECTED);

    // Non-owning clients are silently ignored without forwarding over the
    // engine channel, where the strict mock engine would reject the call; the
    // subsequent two-way call flushes the channel.
    fidl::OneWayStatus present_hint_status = virtcon_client->NotifyExpectedPresent(
        display::DisplayId(1).ToFidl(), zx::time_monotonic(100'000'000),
        /*frame_interval=*/8'333'333);
    EXPECT_TRUE(present_hint_status.ok()) << present_hint_status.FormatDescription();

    auto min_rgb_result = virtcon_client->SetMinimumRgb(16);
    ASSERT_TRUE(min_rgb_result.ok());
    ASSERT_TRUE(min_rgb_result->is_error());
    EXPECT_STATUS(min_rgb_result->error_value(), ZX_ERR_NOT_CONNECTED);
  });

  listener_binding.Unbind();
  driver_runtime_.RunUntilIdle();
}

TEST(ClientWithMockEngineTest, SetBufferCollectionConstraintsEngineError) {
  fdf_testing::ScopedGlobalLogger logger;
  fdf_testing::DriverRuntime driver_runtime;
  fdf::UnownedSynchronizedDispatcher driver_dispatcher = driver_runtime.GetForegroundDispatcher();
  fdf::UnownedSynchronizedDispatcher engine_dispatcher = driver_runtime.StartBackgroundDispatcher();

  testing::MockEngineFidl mock_engine;
  auto [engine_client_end, engine_server_end] =
      fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
  fdf::BindServer(engine_dispatcher->get(), std::move(engine_server_end), &mock_engine);
  std::unique_ptr<EngineDriverClient> engine_driver_client =
      std::make_unique<EngineDriverClientFidl>(std::move(engine_client_end),
                                               driver_dispatcher->borrow());

  MockCoordinatorListener mock_listener;
  auto [listener_client_end, listener_server_end] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  fidl::ServerBindingRef listener_binding = fidl::BindServer(
      driver_dispatcher->async_dispatcher(), std::move(listener_server_end), &mock_listener);

  auto [coordinator_client_end, coordinator_server_end] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();

  std::optional<Controller> controller;
  controller.emplace(std::move(engine_driver_client), driver_dispatcher->borrow(),
                     inspect::Inspector{}, /*fallback_horizontal_size_mm=*/0,
                     /*fallback_vertical_size_mm=*/0);
  ASSERT_OK(controller->CreateClient(display::ClientPriority::kCompositor,
                                     std::move(coordinator_server_end),
                                     std::move(listener_client_end)));

  static constexpr display::BufferCollectionId kBufferCollectionId(1);
  static constexpr display::ImageBufferUsage kImageBufferUsage = {{
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  std::optional<display::DriverBufferCollectionId> driver_collection_id;
  mock_engine.ExpectImportBufferCollection(
      [&driver_collection_id](
          fuchsia_hardware_display_engine::wire::EngineImportBufferCollectionRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::ImportBufferCollectionCompleter::Sync& completer) {
        driver_collection_id = display::DriverBufferCollectionId(request->buffer_collection_id);
        completer.buffer(arena).ReplySuccess();
      });
  mock_engine.ExpectSetBufferCollectionConstraints(
      [&driver_collection_id](
          fuchsia_hardware_display_engine::wire::EngineSetBufferCollectionConstraintsRequest*
              request,
          fdf::Arena& arena,
          testing::MockEngineFidl::SetBufferCollectionConstraintsCompleter::Sync& completer) {
        ASSERT_TRUE(driver_collection_id.has_value());
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id),
                  driver_collection_id.value());
        EXPECT_EQ(display::ImageBufferUsage(request->usage), kImageBufferUsage);
        completer.buffer(arena).ReplyError(ZX_ERR_NO_MEMORY);
      });
  mock_engine.ExpectReleaseBufferCollection(
      [&driver_collection_id](
          fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        ASSERT_TRUE(driver_collection_id.has_value());
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id),
                  driver_collection_id.value());
        completer.buffer(arena).ReplySuccess();
      });
  libsync::Completion unset_listener_called;
  mock_engine.ExpectUnsetListener(
      [&unset_listener_called](fdf::Arena& arena,
                               testing::MockEngineFidl::UnsetListenerCompleter::Sync& completer) {
        unset_listener_called.Signal();
      });

  fidl::WireSyncClient<fuchsia_hardware_display::Coordinator> coordinator_client(
      std::move(coordinator_client_end));
  driver_runtime.PerformBlockingWork([&] {
    auto [token_client_end, token_server_end] =
        fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
    auto import_result = coordinator_client->ImportBufferCollection(kBufferCollectionId.ToFidl(),
                                                                    std::move(token_client_end));
    ASSERT_TRUE(import_result.ok()) << import_result.FormatDescription();
    ASSERT_TRUE(import_result->is_ok()) << zx_status_get_string(import_result->error_value());

    auto constraints_result = coordinator_client->SetBufferCollectionConstraints(
        kBufferCollectionId.ToFidl(), kImageBufferUsage.ToFidl());
    ASSERT_TRUE(constraints_result.ok()) << constraints_result.FormatDescription();
    ASSERT_TRUE(constraints_result->is_error());
    EXPECT_STATUS(constraints_result->error_value(), ZX_ERR_INTERNAL);
  });

  listener_binding.Unbind();
  controller->PrepareStop();
  driver_runtime.RunUntilIdle();
  unset_listener_called.Wait();
  controller.reset();
  driver_runtime.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
  mock_engine.CheckAllCallsReplayed();
}

class MultiDisplayClientTest : public ::testing::Test {
 public:
  static constexpr display::DisplayId kDisplay1{1};
  static constexpr display::DisplayId kDisplay2{2};
  static constexpr display::Mode kDisplay1Mode{{
      .active_width = 100,
      .active_height = 100,
      .refresh_rate_millihertz = 60'000,
  }};
  static constexpr display::Mode kDisplay2Mode{{
      .active_width = 200,
      .active_height = 200,
      .refresh_rate_millihertz = 60'000,
  }};
  static constexpr display::BufferCollectionId kBufferCollectionId{1};
  static constexpr display::ImageMetadata kImageMetadata{{
      .width = 100,
      .height = 100,
      .tiling_type = display::ImageTilingType::kLinear,
  }};

  virtual bool IsSplitVsyncSupported() const { return false; }

  bool ReadVsyncMonitorExpected() {
    auto hierarchy_result = inspect::ReadFromVmo(inspector_.DuplicateVmo());
    ZX_ASSERT(hierarchy_result.is_ok());
    const inspect::Hierarchy* vsync_monitor =
        hierarchy_result.value().GetByPath({"display", "vsync_monitor"});
    ZX_ASSERT(vsync_monitor != nullptr);
    const inspect::BoolPropertyValue* expected =
        vsync_monitor->node().get_property<inspect::BoolPropertyValue>("vsync_expected");
    ZX_ASSERT(expected != nullptr);
    return expected->value();
  }

  void SetUp() override {
    engine_dispatcher_ = driver_runtime_.StartBackgroundDispatcher();
    auto [engine_client_end, engine_server_end] =
        fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
    fdf::BindServer(engine_dispatcher_->get(), std::move(engine_server_end), &mock_engine_);
    std::unique_ptr<EngineDriverClient> engine_driver_client =
        std::make_unique<EngineDriverClientFidl>(std::move(engine_client_end),
                                                 driver_dispatcher_->borrow());

    const bool is_split_vsync_supported = IsSplitVsyncSupported();
    mock_engine_.ExpectCompleteCoordinatorConnection(
        [is_split_vsync_supported](
            fuchsia_hardware_display_engine::wire::EngineCompleteCoordinatorConnectionRequest*
                request,
            fdf::Arena& arena,
            testing::MockEngineFidl::CompleteCoordinatorConnectionCompleter::Sync& completer) {
          const display::EngineInfo engine_info({
              .max_layer_count = 4,
              .max_connected_display_count = 2,
              .is_capture_supported = false,
              .is_split_vsync_supported = is_split_vsync_supported,
          });
          completer.buffer(arena).Reply(engine_info.ToFidl());
        });

    zx::result<std::unique_ptr<Controller>> controller_result = Controller::Create(
        std::move(engine_driver_client), driver_dispatcher_->borrow(), inspector_,
        /*fallback_horizontal_size_mm=*/0, /*fallback_vertical_size_mm=*/0);
    ASSERT_OK(controller_result);
    controller_ = std::move(controller_result).value();

    AddDisplay(kDisplay1, kDisplay1Mode);
    AddDisplay(kDisplay2, kDisplay2Mode);

    auto [listener_client_end, listener_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    listener_binding_.emplace(fidl::BindServer(driver_dispatcher_->async_dispatcher(),
                                               std::move(listener_server_end), &mock_listener_));

    auto [coordinator_client_end, coordinator_server_end] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    ASSERT_OK(controller_->CreateClient(display::ClientPriority::kCompositor,
                                        std::move(coordinator_server_end),
                                        std::move(listener_client_end)));
    coordinator_client_.Bind(std::move(coordinator_client_end));
    client_ = controller_->ClientsForTesting().GetClientOwningDisplays();
    ASSERT_NE(client_, nullptr);
    driver_runtime_.RunUntilIdle();
  }

  void TearDown() override {
    if (!torn_down_) {
      TeardownController(/*expect_unset_listener=*/true);
    }
    mock_engine_.CheckAllCallsReplayed();
  }

  void TeardownController(bool expect_unset_listener) {
    torn_down_ = true;
    client_ = nullptr;
    libsync::Completion unset_listener_called;
    if (expect_unset_listener) {
      mock_engine_.ExpectUnsetListener(
          [&unset_listener_called](
              fdf::Arena& arena, testing::MockEngineFidl::UnsetListenerCompleter::Sync& completer) {
            unset_listener_called.Signal();
          });
    }
    if (listener_binding_.has_value()) {
      listener_binding_->Unbind();
      listener_binding_.reset();
    }
    controller_->PrepareStop();
    driver_runtime_.RunUntilIdle();
    if (expect_unset_listener) {
      unset_listener_called.Wait();
    }
    controller_.reset();
    driver_runtime_.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
  }

  void AddDisplay(display::DisplayId display_id, const display::Mode& mode) {
    fbl::Vector<display::PixelFormat> pixel_formats;
    pixel_formats.push_back(display::PixelFormat::kB8G8R8A8);
    fbl::Vector<display::Mode> preferred_modes;
    preferred_modes.push_back(mode);
    auto added_info = std::make_unique<AddedDisplayInfo>(AddedDisplayInfo{
        .display_id = display_id,
        .pixel_formats = std::move(pixel_formats),
        .preferred_modes = std::move(preferred_modes),
    });
    controller_->OnDisplayAdded(std::move(added_info));
    driver_runtime_.RunUntilIdle();
  }

  void ImportBufferCollectionOnce() {
    if (collection_imported_) {
      return;
    }
    collection_imported_ = true;
    mock_engine_.ExpectImportBufferCollection(
        [](fuchsia_hardware_display_engine::wire::EngineImportBufferCollectionRequest* request,
           fdf::Arena& arena,
           testing::MockEngineFidl::ImportBufferCollectionCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
    driver_runtime_.PerformBlockingWork([&]() {
      auto [token_client, token_server] =
          fidl::Endpoints<fuchsia_sysmem2::BufferCollectionToken>::Create();
      auto res = coordinator_client_->ImportBufferCollection(kBufferCollectionId.ToFidl(),
                                                             std::move(token_client));
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
      ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    });
  }

  void ImportImage(display::ImageId client_image_id, display::DriverImageId driver_image_id) {
    ImportBufferCollectionOnce();
    mock_engine_.ExpectImportImage(
        [driver_image_id](fuchsia_hardware_display_engine::wire::EngineImportImageRequest* request,
                          fdf::Arena& arena,
                          testing::MockEngineFidl::ImportImageCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess(driver_image_id.ToFidl());
        });
    driver_runtime_.PerformBlockingWork([&]() {
      auto res =
          coordinator_client_->ImportImage(kImageMetadata.ToFidl(), kBufferCollectionId.ToFidl(),
                                           /*buffer_index=*/0, client_image_id.ToFidl());
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
      ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    });
  }

  void CreateLayer(display::LayerId layer_id) {
    driver_runtime_.PerformBlockingWork([&]() {
      auto res = coordinator_client_->CreateLayer(layer_id.ToFidl());
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
      ASSERT_TRUE(res->is_ok()) << zx_status_get_string(res->error_value());
    });
  }

  void ConfigureColorLayer(display::LayerId layer_id, const display::Rectangle& dest) {
    static constexpr std::array<uint8_t, 8> kBlackBytes = {0, 0, 0, 255, 0, 0, 0, 0};
    static constexpr display::Color kBlack({
        .format = display::PixelFormat::kB8G8R8A8,
        .bytes = kBlackBytes,
    });
    driver_runtime_.PerformBlockingWork([&]() {
      auto res = coordinator_client_->SetLayerColorConfig(layer_id.ToFidl(), kBlack.ToFidl(),
                                                          dest.ToFidl());
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
    });
  }

  void ConfigureImageLayer(display::LayerId layer_id, display::ImageId image_id,
                           display::EventId wait_event_id = display::kInvalidEventId) {
    static constexpr display::Rectangle kRect({.x = 0, .y = 0, .width = 100, .height = 100});
    driver_runtime_.PerformBlockingWork([&]() {
      ASSERT_TRUE(
          coordinator_client_->SetLayerPrimaryConfig(layer_id.ToFidl(), kImageMetadata.ToFidl())
              .ok());
      ASSERT_TRUE(coordinator_client_
                      ->SetLayerPrimaryPosition(
                          layer_id.ToFidl(), display::CoordinateTransformation::kIdentity.ToFidl(),
                          kRect.ToFidl(), kRect.ToFidl())
                      .ok());
      ASSERT_TRUE(coordinator_client_
                      ->SetLayerImage2(layer_id.ToFidl(), image_id.ToFidl(), wait_event_id.ToFidl())
                      .ok());
    });
  }

  void SetLayerImage(display::LayerId layer_id, display::ImageId image_id,
                     display::EventId wait_event_id = display::kInvalidEventId) {
    driver_runtime_.PerformBlockingWork([&]() {
      ASSERT_TRUE(coordinator_client_
                      ->SetLayerImage2(layer_id.ToFidl(), image_id.ToFidl(), wait_event_id.ToFidl())
                      .ok());
    });
  }

  void SetDisplayLayer(display::DisplayId display_id, display::LayerId layer_id) {
    driver_runtime_.PerformBlockingWork([&]() {
      fuchsia_hardware_display::wire::LayerId fidl_layer = layer_id.ToFidl();
      auto res = coordinator_client_->SetDisplayLayers(
          display_id.ToFidl(),
          fidl::VectorView<fuchsia_hardware_display::wire::LayerId>::FromExternal(&fidl_layer, 1));
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
    });
  }

  display::ConfigCheckResult CheckConfig() {
    display::ConfigCheckResult check_result = display::ConfigCheckResult::kInvalidConfig;
    driver_runtime_.PerformBlockingWork([&]() {
      auto res = coordinator_client_->CheckConfig();
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
      check_result = display::ConfigCheckResult(res->res);
    });
    return check_result;
  }

  void ExpectSubmitConfiguration(testing::MockEngineFidl::SubmitConfigurationChecker checker) {
    if (!expected_initial_minimum_rgb_) {
      expected_initial_minimum_rgb_ = true;
      mock_engine_.ExpectSetMinimumRgb(
          [](fuchsia_hardware_display_engine::wire::EngineSetMinimumRgbRequest*, fdf::Arena& arena,
             testing::MockEngineFidl::SetMinimumRgbCompleter::Sync& completer) {
            completer.buffer(arena).ReplySuccess();
          });
    }
    mock_engine_.ExpectSubmitConfiguration(std::move(checker));
  }

  void CommitConfig(display::ConfigStamp stamp) {
    driver_runtime_.PerformBlockingWork([&]() {
      fidl::Arena arena;
      auto builder = fuchsia_hardware_display::wire::CoordinatorCommitConfigRequest::Builder(arena);
      builder.stamp(stamp.ToFidl());
      auto res = coordinator_client_->CommitConfig(builder.Build());
      ASSERT_TRUE(res.ok()) << res.FormatDescription();
      // Flush one-way CommitConfig via a two-way call.
      auto latest = coordinator_client_->GetLatestCommittedConfigStamp();
      ASSERT_TRUE(latest.ok()) << latest.FormatDescription();
    });
    driver_runtime_.RunUntilIdle();
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;
  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ = driver_runtime_.GetForegroundDispatcher();
  fdf::UnownedSynchronizedDispatcher engine_dispatcher_;

  testing::MockEngineFidl mock_engine_;
  MockCoordinatorListener mock_listener_;
  inspect::Inspector inspector_;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_display::CoordinatorListener>>
      listener_binding_;
  fidl::WireSyncClient<fuchsia_hardware_display::Coordinator> coordinator_client_;
  std::unique_ptr<Controller> controller_;
  Client* client_ = nullptr;
  bool collection_imported_ = false;
  bool expected_initial_minimum_rgb_ = false;
  bool torn_down_ = false;
};

TEST_F(MultiDisplayClientTest, SplitVsyncOnConfigLatchedPerDisplayIsolation) {
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay1.ToFidl(), true).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  driver_runtime_.RunUntilIdle();

  client_->UpdateConfigStampMapping({
      .display_id = kDisplay1,
      .driver_stamp = display::DriverConfigStamp(1),
      .client_stamp = display::ConfigStamp(10),
  });
  client_->UpdateConfigStampMapping({
      .display_id = kDisplay2,
      .driver_stamp = display::DriverConfigStamp(2),
      .client_stamp = display::ConfigStamp(20),
  });

  client_->OnDisplayConfigLatched(kDisplay2, zx::time_monotonic(100),
                                  display::DriverConfigStamp(2));
  client_->OnDisplayConfigLatched(kDisplay1, zx::time_monotonic(200),
                                  display::DriverConfigStamp(1));
  driver_runtime_.RunUntilIdle();

  ASSERT_EQ(mock_listener_.latched_events().size(), 2u);
  EXPECT_EQ(mock_listener_.latched_events()[0],
            std::make_pair(kDisplay2, display::ConfigStamp(20)));
  EXPECT_EQ(mock_listener_.latched_events()[1],
            std::make_pair(kDisplay1, display::ConfigStamp(10)));
}

TEST_F(MultiDisplayClientTest, CheckConfigBothDisplaysValid) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ConfigureColorLayer(display::LayerId(1),
                      display::Rectangle({.x = 0, .y = 0, .width = 100, .height = 100}));
  ConfigureColorLayer(display::LayerId(2),
                      display::Rectangle({.x = 0, .y = 0, .width = 200, .height = 200}));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));

  std::vector<display::DisplayId> checked_displays;
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [&checked_displays](
            fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          checked_displays.push_back(display::DisplayId(request->display_config.display_id));
          completer.buffer(arena).ReplySuccess();
        });
  }

  EXPECT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  ASSERT_EQ(checked_displays.size(), 2u);
  EXPECT_NE(checked_displays[0], checked_displays[1]);
}

TEST_F(MultiDisplayClientTest, CheckConfigDisplay1ValidDisplay2InvalidBoundsAndEngineError) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ConfigureColorLayer(display::LayerId(1),
                      display::Rectangle({.x = 0, .y = 0, .width = 100, .height = 100}));
  // Out-of-bounds destination for display 2 (200x200).
  ConfigureColorLayer(display::LayerId(2),
                      display::Rectangle({.x = 0, .y = 0, .width = 300, .height = 200}));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));

  // Display 1 passes engine check; display 2 fails coordinator bounds check.
  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay1);
        completer.buffer(arena).ReplySuccess();
      });
  EXPECT_EQ(CheckConfig(), display::ConfigCheckResult::kInvalidConfig);

  // Now make display 2 in-bounds, but have the engine reject display 2.
  ConfigureColorLayer(display::LayerId(2),
                      display::Rectangle({.x = 0, .y = 0, .width = 200, .height = 200}));
  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay1);
        completer.buffer(arena).ReplySuccess();
      });
  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay2);
        completer.buffer(arena).ReplyError(
            fuchsia_hardware_display_types::wire::ConfigResult::kUnsupportedConfig);
      });
  EXPECT_EQ(CheckConfig(), display::ConfigCheckResult::kUnsupportedConfig);
}

TEST_F(MultiDisplayClientTest, CheckConfigEmptyAndSingleDisplayConfigured) {
  // Both displays empty -> kEmptyConfig.
  EXPECT_EQ(CheckConfig(), display::ConfigCheckResult::kEmptyConfig);

  // Display 1 empty, display 2 valid -> kOk (only display 2 checked).
  CreateLayer(display::LayerId(2));
  ConfigureColorLayer(display::LayerId(2),
                      display::Rectangle({.x = 0, .y = 0, .width = 200, .height = 200}));
  SetDisplayLayer(kDisplay2, display::LayerId(2));

  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
         fdf::Arena& arena, testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay2);
        completer.buffer(arena).ReplySuccess();
      });
  EXPECT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  // SubmitConfig() with layers committed only on display 2 submits only display 2.
  ExpectSubmitConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay2);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(1));
}

TEST_F(MultiDisplayClientTest, SubmitConfigFenceBlockedDisplay1StillSubmitsDisplay2) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(101));

  // Import an unsignaled wait fence for display 1's image layer.
  zx::event wait_event;
  ASSERT_OK(zx::event::create(0, &wait_event));
  zx::event dup_event;
  ASSERT_OK(wait_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_event));
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(
        coordinator_client_->ImportEvent(std::move(dup_event), display::EventId(1).ToFidl()).ok());
  });

  ConfigureImageLayer(display::LayerId(1), display::ImageId(1), display::EventId(1));
  ConfigureColorLayer(display::LayerId(2),
                      display::Rectangle({.x = 0, .y = 0, .width = 200, .height = 200}));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));

  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest* request,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  // Display 1 has no committed_image yet (fence blocked), so only display 2 is submitted.
  ExpectSubmitConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay2);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(1));

  // Release buffer collection during teardown.
  mock_engine_.ExpectReleaseImage(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest*, fdf::Arena&) {});
  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, SubmitConfigStalledDisplay1AndReadyDisplay2RecordOwnStamps) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(101));
  ImportImage(display::ImageId(2), display::DriverImageId(102));
  ImportImage(display::ImageId(3), display::DriverImageId(103));
  ImportImage(display::ImageId(4), display::DriverImageId(104));

  // Commit stamp 1 with ready images on both displays.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(2));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(1));

  // Commit stamp 2 with a fence-blocked image on display 1 and a ready image on display 2.
  zx::event wait_event;
  ASSERT_OK(zx::event::create(0, &wait_event));
  zx::event dup_event;
  ASSERT_OK(wait_event.duplicate(ZX_RIGHT_SAME_RIGHTS, &dup_event));
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(
        coordinator_client_->ImportEvent(std::move(dup_event), display::EventId(1).ToFidl()).ok());
  });
  // Update images without calling SetLayerPrimaryConfig() again (which clears committed_image_).
  SetLayerImage(display::LayerId(1), display::ImageId(3), display::EventId(1));
  SetLayerImage(display::LayerId(2), display::ImageId(4));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  display::DriverConfigStamp d1_driver_stamp = display::kInvalidDriverConfigStamp;
  display::DriverConfigStamp d2_driver_stamp = display::kInvalidDriverConfigStamp;
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          const display::DisplayId id(request->display_config.display_id);
          if (id == kDisplay1) {
            d1_driver_stamp = display::DriverConfigStamp(request->config_stamp);
          } else if (id == kDisplay2) {
            d2_driver_stamp = display::DriverConfigStamp(request->config_stamp);
          }
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(2));

  // Route VSyncs through Controller::OnDisplayVsync() and
  // ClientSet::DispatchOnDisplayConfigLatched(): display 1 should report stamp 1 (stalled on old
  // image), display 2 should report stamp 2.
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(100), d1_driver_stamp);
  controller_->OnDisplayVsync(kDisplay2, zx::time_monotonic(200), d2_driver_stamp);
  driver_runtime_.RunUntilIdle();

  ASSERT_GE(mock_listener_.latched_events().size(), 2u);
  const auto& ev1 = mock_listener_.latched_events()[mock_listener_.latched_events().size() - 2];
  const auto& ev2 = mock_listener_.latched_events()[mock_listener_.latched_events().size() - 1];
  EXPECT_EQ(ev1, std::make_pair(kDisplay1, display::ConfigStamp(1)));
  EXPECT_EQ(ev2, std::make_pair(kDisplay2, display::ConfigStamp(2)));

  // Teardown releases images 2 (retired by d2 VSync) and 3 (unpresented waiting) plus the buffer
  // collection; presented images 1 and 4 are MarkDisposed() in PrepareStop().
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectReleaseImage(
        [](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest*, fdf::Arena&) {});
  }
  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, UpdatingOnlyDisplay1SkipsUnchangedDisplay2) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(101));
  ImportImage(display::ImageId(2), display::DriverImageId(102));
  ImportImage(display::ImageId(3), display::DriverImageId(103));

  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(2));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(1));
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 2u);

  // Update only display 1's layer image; display 2 is unchanged and must NOT be submitted again.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(3));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  // Strict MockEngineFidl verifies SubmitConfiguration is called ONLY ONCE and only for kDisplay1.
  ExpectSubmitConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay1);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(2));

  // Only one new pending stamp (for kDisplay1) was added; kDisplay2's stamp count did not grow.
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 3u);
  size_t d2_stamps = 0;
  for (const auto& pair : client_->pending_displayed_config_stamps()) {
    if (pair.display_id == kDisplay2) {
      ++d2_stamps;
    }
  }
  EXPECT_EQ(d2_stamps, 1u);

  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, SharedImageReleasedOnlyAfterBothDisplaysLatchNewerConfig) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(201));
  ImportImage(display::ImageId(2), display::DriverImageId(202));
  ImportImage(display::ImageId(3), display::DriverImageId(203));

  // Present shared image 1 on BOTH displays 1 and 2.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(1));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(1));

  // Replace image 1 with images 2 and 3 on displays 1 and 2, then release image 1 from client.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(2));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(3));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  display::DriverConfigStamp d1_new_stamp = display::kInvalidDriverConfigStamp;
  display::DriverConfigStamp d2_new_stamp = display::kInvalidDriverConfigStamp;
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          if (display::DisplayId(request->display_config.display_id) == kDisplay1) {
            d1_new_stamp = display::DriverConfigStamp(request->config_stamp);
          } else {
            d2_new_stamp = display::DriverConfigStamp(request->config_stamp);
          }
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(2));

  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->ReleaseImage(display::ImageId(1).ToFidl()).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  driver_runtime_.RunUntilIdle();

  // Latching newer config on display 1 must NOT call Engine::ReleaseImage(201) yet.
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(100), d1_new_stamp);
  driver_runtime_.RunUntilIdle();

  // Latching newer config on display 2 drops the last presented reference and releases image 201
  // exactly once.
  libsync::Completion release_called;
  mock_engine_.ExpectReleaseImage(
      [&release_called](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
                        fdf::Arena&) {
        EXPECT_EQ(display::DriverImageId(request->image_id), display::DriverImageId(201));
        release_called.Signal();
      });
  controller_->OnDisplayVsync(kDisplay2, zx::time_monotonic(200), d2_new_stamp);
  driver_runtime_.RunUntilIdle();
  release_called.Wait();

  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

// Covers only the image's lifetime, not the stamps that `OnConfigLatched()`
// reports to the client.
TEST_F(MultiDisplayClientTest, ImageSharedByLayersReleasedOnlyAfterNoLayerUsesIt) {
  static constexpr display::DriverImageId kSharedDriverImageId(501);
  static constexpr display::DriverImageId kOtherDriverImageId(502);

  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), kSharedDriverImageId);
  ImportImage(display::ImageId(2), kOtherDriverImageId);

  auto expect_check_configuration = [&] {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  };

  display::DriverConfigStamp submitted_stamp = display::kInvalidDriverConfigStamp;
  auto expect_submit_with_images = [&](display::DriverImageId layer1_image_id,
                                       display::DriverImageId layer2_image_id) {
    ExpectSubmitConfiguration(
        [&submitted_stamp, layer1_image_id, layer2_image_id](
            fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
            fdf::Arena& arena,
            testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay1);
          ASSERT_EQ(request->display_config.layers.size(), 2u);
          EXPECT_EQ(display::DriverLayer(request->display_config.layers[0]).image_id(),
                    layer1_image_id);
          EXPECT_EQ(display::DriverLayer(request->display_config.layers[1]).image_id(),
                    layer2_image_id);
          submitted_stamp = display::DriverConfigStamp(request->config_stamp);
          completer.buffer(arena).Reply();
        });
  };

  // Present image 1 on both layers of display 1.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(1));
  driver_runtime_.PerformBlockingWork([&]() {
    std::array<fuchsia_hardware_display::wire::LayerId, 2> fidl_layers = {
        display::LayerId(1).ToFidl(),
        display::LayerId(2).ToFidl(),
    };
    ASSERT_TRUE(coordinator_client_
                    ->SetDisplayLayers(
                        kDisplay1.ToFidl(),
                        fidl::VectorView<fuchsia_hardware_display::wire::LayerId>::FromExternal(
                            fidl_layers))
                    .ok());
  });
  expect_check_configuration();
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  expect_submit_with_images(kSharedDriverImageId, kSharedDriverImageId);
  CommitConfig(display::ConfigStamp(1));
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(100), submitted_stamp);
  driver_runtime_.RunUntilIdle();

  // Latch a config where only layer 2 still uses image 1.
  SetLayerImage(display::LayerId(1), display::ImageId(2));
  expect_submit_with_images(kOtherDriverImageId, kSharedDriverImageId);
  CommitConfig(display::ConfigStamp(2));
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(200), submitted_stamp);
  driver_runtime_.RunUntilIdle();

  // The client's own reference to image 1 would hide a premature retirement
  // from the engine, so check the display's references directly.
  bool display_references_shared_image = false;
  ASSERT_TRUE(controller_->FindDisplayInfo(kDisplay1, [&](const DisplayInfo& info) {
    display_references_shared_image =
        std::ranges::any_of(info.images, [](const DisplayInfo::PresentedImage& entry) {
          return entry.image->driver_id() == kSharedDriverImageId;
        });
  }));
  EXPECT_TRUE(display_references_shared_image);

  // Submit a config that does not use image 1, then release image 1 from the client.
  SetLayerImage(display::LayerId(2), display::ImageId(2));
  expect_submit_with_images(kOtherDriverImageId, kOtherDriverImageId);
  CommitConfig(display::ConfigStamp(3));
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->ReleaseImage(display::ImageId(1).ToFidl()).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  driver_runtime_.RunUntilIdle();

  // The latched config still uses image 1. `Engine::ReleaseImage()` is one-way,
  // so make a two-way engine call to ensure the mock would have received it.
  expect_check_configuration();
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  // Latching the config that does not use image 1 releases it.
  libsync::Completion release_called;
  mock_engine_.ExpectReleaseImage(
      [&release_called](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
                        fdf::Arena&) {
        EXPECT_EQ(display::DriverImageId(request->image_id), kSharedDriverImageId);
        release_called.Signal();
      });
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(300), submitted_stamp);
  driver_runtime_.RunUntilIdle();
  release_called.Wait();

  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, ResubmittingSameImageAcrossStampsDoesNotPrematurelyRetire) {
  CreateLayer(display::LayerId(1));
  ImportImage(display::ImageId(1), display::DriverImageId(301));

  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*, fdf::Arena& arena,
         testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  display::DriverConfigStamp stamp1 = display::kInvalidDriverConfigStamp;
  ExpectSubmitConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        stamp1 = display::DriverConfigStamp(request->config_stamp);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(1));

  // Re-submit the same image on display 1 under a second stamp.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  mock_engine_.ExpectCheckConfiguration(
      [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*, fdf::Arena& arena,
         testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);

  display::DriverConfigStamp stamp2 = display::kInvalidDriverConfigStamp;
  ExpectSubmitConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        stamp2 = display::DriverConfigStamp(request->config_stamp);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(2));

  // Latching stamp2 must not retire image 301 (its latest stamp is stamp2) and there must be
  // only a single entry in DisplayInfo::images.
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(100), stamp2);
  driver_runtime_.RunUntilIdle();

  size_t presented_count = 0;
  ASSERT_TRUE(controller_->FindDisplayInfo(
      kDisplay1, [&](const DisplayInfo& info) { presented_count = info.images.size(); }));
  EXPECT_EQ(presented_count, 1u);

  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, RemovingDisplay1DropsRefWithoutReleasingImageOnDisplay2) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(401));
  ImportImage(display::ImageId(2), display::DriverImageId(402));

  // Present shared image 1 on both displays.
  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(1));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(1));

  // Replace display 2's layer with image 2 (still unlatched) and release image 1 from client.
  ConfigureImageLayer(display::LayerId(2), display::ImageId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  display::DriverConfigStamp d2_new_stamp = display::kInvalidDriverConfigStamp;
  ExpectSubmitConfiguration(
      [&](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest* request,
          fdf::Arena& arena,
          testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_config.display_id), kDisplay2);
        d2_new_stamp = display::DriverConfigStamp(request->config_stamp);
        completer.buffer(arena).Reply();
      });
  CommitConfig(display::ConfigStamp(2));

  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->ReleaseImage(display::ImageId(1).ToFidl()).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  driver_runtime_.RunUntilIdle();

  // Removing display 1 drops display 1's reference to image 401 without calling ReleaseImage()
  // because display 2 is still presenting image 401.
  controller_->OnDisplayRemoved(kDisplay1);
  driver_runtime_.RunUntilIdle();

  // Latching the newer config on display 2 now releases image 401 once.
  libsync::Completion release_called;
  mock_engine_.ExpectReleaseImage(
      [&release_called](fuchsia_hardware_display_engine::wire::EngineReleaseImageRequest* request,
                        fdf::Arena&) {
        EXPECT_EQ(display::DriverImageId(request->image_id), display::DriverImageId(401));
        release_called.Signal();
      });
  controller_->OnDisplayVsync(kDisplay2, zx::time_monotonic(100), d2_new_stamp);
  driver_runtime_.RunUntilIdle();
  release_called.Wait();

  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
}

TEST_F(MultiDisplayClientTest, PrepareStopSuppressesReleaseImageOnBothDisplays) {
  CreateLayer(display::LayerId(1));
  CreateLayer(display::LayerId(2));
  ImportImage(display::ImageId(1), display::DriverImageId(501));
  ImportImage(display::ImageId(2), display::DriverImageId(502));

  ConfigureImageLayer(display::LayerId(1), display::ImageId(1));
  ConfigureImageLayer(display::LayerId(2), display::ImageId(2));
  SetDisplayLayer(kDisplay1, display::LayerId(1));
  SetDisplayLayer(kDisplay2, display::LayerId(2));
  for (int i = 0; i < 2; ++i) {
    mock_engine_.ExpectCheckConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineCheckConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::CheckConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).ReplySuccess();
        });
  }
  ASSERT_EQ(CheckConfig(), display::ConfigCheckResult::kOk);
  for (int i = 0; i < 2; ++i) {
    ExpectSubmitConfiguration(
        [](fuchsia_hardware_display_engine::wire::EngineSubmitConfigurationRequest*,
           fdf::Arena& arena,
           testing::MockEngineFidl::SubmitConfigurationCompleter::Sync& completer) {
          completer.buffer(arena).Reply();
        });
  }
  CommitConfig(display::ConfigStamp(1));

  // No ExpectReleaseImage() is registered: strict MockEngineFidl asserts that PrepareStop()
  // calls MarkDisposed() and suppresses ReleaseImage() for presented images on both displays.
  mock_engine_.ExpectReleaseBufferCollection(
      [](fuchsia_hardware_display_engine::wire::EngineReleaseBufferCollectionRequest*,
         fdf::Arena& arena,
         testing::MockEngineFidl::ReleaseBufferCollectionCompleter::Sync& completer) {
        completer.buffer(arena).ReplySuccess();
      });
  TeardownController(/*expect_unset_listener=*/true);
}

class MultiDisplaySplitVsyncClientTest : public MultiDisplayClientTest {
 public:
  bool IsSplitVsyncSupported() const override { return true; }
};

TEST_F(MultiDisplaySplitVsyncClientTest, PerDisplaySetVsyncEnabledAndMonitorExpectation) {
  EXPECT_FALSE(ReadVsyncMonitorExpected());

  // Enabling kDisplay1 sends SetVsyncEnabled(kDisplay1, true) only and sets
  // vsync_expected to true.
  libsync::Completion d1_enabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay1);
        EXPECT_TRUE(request->enabled);
        d1_enabled.Signal();
      });
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay1.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  d1_enabled.Wait();
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  // Enabling kDisplay2 sends SetVsyncEnabled(kDisplay2, true) only without
  // re-sending for kDisplay1.
  libsync::Completion d2_enabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay2);
        EXPECT_TRUE(request->enabled);
        d2_enabled.Signal();
      });
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay2.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  d2_enabled.Wait();
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  // Disabling kDisplay1 keeps vsync_expected true while kDisplay2 stays enabled.
  libsync::Completion d1_disabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay1);
        EXPECT_FALSE(request->enabled);
        d1_disabled.Signal();
      });
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay1.ToFidl(), /*enabled=*/false).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  d1_disabled.Wait();
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  // Disabling kDisplay2 sets vsync_expected to false while kDisplay1 remains
  // attached and disabled.
  libsync::Completion d2_disabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay2);
        EXPECT_FALSE(request->enabled);
        d2_disabled.Signal();
      });
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay2.ToFidl(), /*enabled=*/false).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  d2_disabled.Wait();
  driver_runtime_.RunUntilIdle();
  EXPECT_FALSE(ReadVsyncMonitorExpected());
}

TEST_F(MultiDisplaySplitVsyncClientTest, RemovingEnabledDisplayUpdatesVsyncMonitorExpectation) {
  EXPECT_FALSE(ReadVsyncMonitorExpected());

  libsync::Completion d1_enabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay1);
        EXPECT_TRUE(request->enabled);
        d1_enabled.Signal();
      });
  libsync::Completion d2_enabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplay2);
        EXPECT_TRUE(request->enabled);
        d2_enabled.Signal();
      });
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay1.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client_->SetVsyncEnabled(kDisplay2.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client_->GetLatestCommittedConfigStamp().ok());
  });
  d1_enabled.Wait();
  d2_enabled.Wait();
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  // Removing kDisplay1 keeps vsync_expected true while kDisplay2 stays enabled.
  controller_->OnDisplayRemoved(kDisplay1);
  driver_runtime_.RunUntilIdle();
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  // Re-add kDisplay1 (starts attached with VSync disabled), then remove
  // kDisplay2: vsync_expected becomes false while kDisplay1 remains attached
  // and disabled.
  AddDisplay(kDisplay1, kDisplay1Mode);
  EXPECT_TRUE(ReadVsyncMonitorExpected());

  controller_->OnDisplayRemoved(kDisplay2);
  driver_runtime_.RunUntilIdle();
  EXPECT_FALSE(ReadVsyncMonitorExpected());
}

TEST_F(ClientTest, OtherRequestsProcessedWhileImportImageOutstanding) {
  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(display::ImageId(1));

  // Engine driver VSync events reach the client through tasks on the same
  // driver dispatcher that processes these requests.
  bool check_config_replied = false;
  (*coordinator_)
      ->CheckConfig()
      .Then(
          [&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::CheckConfig>& result) {
            ASSERT_TRUE(result.ok()) << result.FormatDescription();
            check_config_replied = true;
          });
  driver_runtime_.RunUntil([&] { return check_config_replied; });

  fidl::OneWayStatus acknowledge_vsync_status = (*coordinator_)->AcknowledgeVsync(/*cookie=*/1);
  ASSERT_TRUE(acknowledge_vsync_status.ok()) << acknowledge_vsync_status.FormatDescription();
  RoundTripCoordinator();

  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_NOT_SUPPORTED);

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageSucceedsWhenEngineSucceeds) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);
  static constexpr display::LayerId kLayerId(3);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  RoundTripCoordinator();
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  // The imported image can be used.
  CreateLayer(kLayerId);
  ASSERT_TRUE(
      (*coordinator_)->SetLayerPrimaryConfig(kLayerId.ToFidl(), kImageMetadata.ToFidl()).ok());
  ASSERT_TRUE(
      (*coordinator_)
          ->SetLayerImage2(kLayerId.ToFidl(), kImageId.ToFidl(), display::kInvalidEventId.ToFidl())
          .ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageRepliesInAnyOrder) {
  static constexpr display::ImageId kFirstImageId(1);
  static constexpr display::ImageId kSecondImageId(2);
  static constexpr display::DriverImageId kFirstDriverImageId(10);
  static constexpr display::DriverImageId kSecondDriverImageId(20);
  static constexpr display::LayerId kLayerId(3);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> first_import = StartOutstandingImport(kFirstImageId);
  std::unique_ptr<OutstandingImport> second_import = StartOutstandingImport(kSecondImageId);

  second_import->engine_reply.ReplySuccess(kSecondDriverImageId);
  driver_runtime_.RunUntil([&] { return second_import->reply.has_value(); });
  EXPECT_OK(*second_import->reply);
  EXPECT_FALSE(first_import->reply.has_value());

  // The second image can be used while the first import is still outstanding.
  CreateLayer(kLayerId);
  ASSERT_TRUE(
      (*coordinator_)->SetLayerPrimaryConfig(kLayerId.ToFidl(), kImageMetadata.ToFidl()).ok());
  ASSERT_TRUE((*coordinator_)
                  ->SetLayerImage2(kLayerId.ToFidl(), kSecondImageId.ToFidl(),
                                   display::kInvalidEventId.ToFidl())
                  .ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());

  first_import->engine_reply.ReplySuccess(kFirstDriverImageId);
  driver_runtime_.RunUntil([&] { return first_import->reply.has_value(); });
  EXPECT_OK(*first_import->reply);

  ASSERT_TRUE((*coordinator_)
                  ->SetLayerImage2(kLayerId.ToFidl(), kFirstImageId.ToFidl(),
                                   display::kInvalidEventId.ToFidl())
                  .ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());

  libsync::Completion engine_release_second_image_received;
  ExpectEngineReleaseImage(kSecondDriverImageId, &engine_release_second_image_received);
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kSecondImageId.ToFidl()).ok());
  driver_runtime_.RunUntil([&] { return engine_release_second_image_received.signaled(); });

  ExpectEngineReleaseImage(kFirstDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageForwardsEngineError) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> failed_import = StartOutstandingImport(kImageId);
  failed_import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return failed_import->reply.has_value(); });
  EXPECT_STATUS(*failed_import->reply, ZX_ERR_NOT_SUPPORTED);

  // The image ID can be used again.
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageWithImageIdOutstandingFails) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  // The strict mock engine fails the test if this import reaches the engine.
  std::optional<zx_status_t> duplicate_import_reply;
  SendImportImage(kImageId, &duplicate_import_reply);
  driver_runtime_.RunUntil([&] { return duplicate_import_reply.has_value(); });
  EXPECT_STATUS(*duplicate_import_reply, ZX_ERR_ALREADY_EXISTS);
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageWithCaptureTilingAndImageIdOutstandingFails) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  // The strict mock engine fails the test if this import reaches the engine.
  std::optional<zx_status_t> capture_import_reply;
  SendImportImage(kImageId, &capture_import_reply, kCaptureImageMetadata);
  driver_runtime_.RunUntil([&] { return capture_import_reply.has_value(); });
  EXPECT_STATUS(*capture_import_reply, ZX_ERR_ALREADY_EXISTS);
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_NOT_SUPPORTED);

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageFailsWhenTooManyOutstanding) {
  static constexpr display::ImageId kExtraImageId(kMaxOutstandingImageImports + 1);

  BindCoordinator();
  ImportBufferCollection();
  std::vector<std::unique_ptr<OutstandingImport>> imports =
      StartOutstandingImports(kMaxOutstandingImageImports);

  // The strict mock engine fails the test if this import reaches the engine.
  std::optional<zx_status_t> over_limit_reply;
  SendImportImage(kExtraImageId, &over_limit_reply);
  driver_runtime_.RunUntil([&] { return over_limit_reply.has_value(); });
  EXPECT_STATUS(*over_limit_reply, ZX_ERR_SHOULD_WAIT);
  for (size_t i = 0; i < imports.size(); ++i) {
    SCOPED_TRACE(i);
    EXPECT_FALSE(imports[i]->reply.has_value());
  }

  // Once an import concludes, another import is accepted.
  imports[0]->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return imports[0]->reply.has_value(); });
  imports.push_back(StartOutstandingImport(kExtraImageId));

  for (size_t i = 1; i < imports.size(); ++i) {
    SCOPED_TRACE(i);
    imports[i]->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
    driver_runtime_.RunUntil([&] { return imports[i]->reply.has_value(); });
    EXPECT_STATUS(*imports[i]->reply, ZX_ERR_NOT_SUPPORTED);
  }

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageWithCaptureTilingFailsWhenTooManyOutstanding) {
  static constexpr display::ImageId kExtraImageId(kMaxOutstandingImageImports + 1);

  BindCoordinator();
  ImportBufferCollection();
  std::vector<std::unique_ptr<OutstandingImport>> imports =
      StartOutstandingImports(kMaxOutstandingImageImports);

  // The strict mock engine fails the test if this import reaches the engine.
  std::optional<zx_status_t> capture_import_reply;
  SendImportImage(kExtraImageId, &capture_import_reply, kCaptureImageMetadata);
  driver_runtime_.RunUntil([&] { return capture_import_reply.has_value(); });
  EXPECT_STATUS(*capture_import_reply, ZX_ERR_SHOULD_WAIT);

  for (size_t i = 0; i < imports.size(); ++i) {
    SCOPED_TRACE(i);
    imports[i]->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
    driver_runtime_.RunUntil([&] { return imports[i]->reply.has_value(); });
  }

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ReleaseImageReleasesImportedImage) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kReleasedDriverImageId(2);
  static constexpr display::DriverImageId kDriverImageId(3);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> released_import = StartOutstandingImport(kImageId);
  released_import->engine_reply.ReplySuccess(kReleasedDriverImageId);
  driver_runtime_.RunUntil([&] { return released_import->reply.has_value(); });
  EXPECT_OK(*released_import->reply);

  libsync::Completion engine_release_image_received;
  ExpectEngineReleaseImage(kReleasedDriverImageId, &engine_release_image_received);
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  driver_runtime_.RunUntil([&] { return engine_release_image_received.signaled(); });
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());

  // The image ID can be used again.
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ReleaseImageWhileOutstandingCancelsImportThatSucceeds) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(import->reply.has_value());

  libsync::Completion engine_release_image_received;
  ExpectEngineReleaseImage(kDriverImageId, &engine_release_image_received);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_CANCELED);
  engine_release_image_received.Wait();

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ReleaseImageWhileOutstandingCancelsImportThatFails) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  RoundTripCoordinator();
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_CANCELED);

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ReleaseImageAfterAlreadyExistsReplyCancelsOutstandingImport) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  std::optional<zx_status_t> duplicate_import_reply;
  SendImportImage(kImageId, &duplicate_import_reply);
  driver_runtime_.RunUntil([&] { return duplicate_import_reply.has_value(); });
  EXPECT_STATUS(*duplicate_import_reply, ZX_ERR_ALREADY_EXISTS);

  // The image ID still refers to the first import.
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(import->reply.has_value());

  libsync::Completion engine_release_image_received;
  ExpectEngineReleaseImage(kDriverImageId, &engine_release_image_received);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_CANCELED);
  engine_release_image_received.Wait();

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ReleaseImageAfterImportErrorReplyIsIgnored) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_NOT_SUPPORTED);

  // A client that released the image before it received the error reply does
  // not lose its connection.
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, CanceledImportOutstandingKeepsImageIdAndCountsTowardsLimit) {
  // Image ID 1 is the first import started below.
  static constexpr display::ImageId kCanceledImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::vector<std::unique_ptr<OutstandingImport>> imports =
      StartOutstandingImports(kMaxOutstandingImageImports);

  ASSERT_TRUE((*coordinator_)->ReleaseImage(kCanceledImageId.ToFidl()).ok());
  // Releasing the image again has no effect.
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kCanceledImageId.ToFidl()).ok());

  // The strict mock engine fails the test if these imports reach the engine.
  std::optional<zx_status_t> duplicate_import_reply;
  SendImportImage(kCanceledImageId, &duplicate_import_reply);
  driver_runtime_.RunUntil([&] { return duplicate_import_reply.has_value(); });
  EXPECT_STATUS(*duplicate_import_reply, ZX_ERR_ALREADY_EXISTS);

  std::optional<zx_status_t> over_limit_reply;
  SendImportImage(display::ImageId(kMaxOutstandingImageImports + 1), &over_limit_reply);
  driver_runtime_.RunUntil([&] { return over_limit_reply.has_value(); });
  EXPECT_STATUS(*over_limit_reply, ZX_ERR_SHOULD_WAIT);

  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(imports[0]->reply.has_value());

  ExpectEngineReleaseImage(kDriverImageId);
  imports[0]->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return imports[0]->reply.has_value(); });
  EXPECT_STATUS(*imports[0]->reply, ZX_ERR_CANCELED);

  for (size_t i = 1; i < imports.size(); ++i) {
    SCOPED_TRACE(i);
    imports[i]->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
    driver_runtime_.RunUntil([&] { return imports[i]->reply.has_value(); });
  }

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, SetLayerImageWithCanceledImportOutstandingClosesConnection) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::LayerId kLayerId(2);

  BindCoordinator();
  ImportBufferCollection();
  CreateLayer(kLayerId);
  ASSERT_TRUE(
      (*coordinator_)->SetLayerPrimaryConfig(kLayerId.ToFidl(), kImageMetadata.ToFidl()).ok());
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  ASSERT_TRUE(
      (*coordinator_)
          ->SetLayerImage2(kLayerId.ToFidl(), kImageId.ToFidl(), display::kInvalidEventId.ToFidl())
          .ok());
  WaitForConnectionClosed();
  EXPECT_STATUS(coordinator_event_handler_.unbind_info()->status(), ZX_ERR_INVALID_ARGS);
  WaitForClientDestroyed();

  // The buffer collection is released once the import concludes.
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  EXPECT_FALSE(import->reply.has_value());
}

TEST_F(ClientTest, ReleaseBufferCollectionWithCanceledImportOutstandingClosesConnection) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  ASSERT_TRUE((*coordinator_)->ReleaseBufferCollection(kBufferCollection.id.ToFidl()).ok());
  WaitForConnectionClosed();
  EXPECT_STATUS(coordinator_event_handler_.unbind_info()->status(), ZX_ERR_BAD_STATE);
  WaitForClientDestroyed();

  // The buffer collection is released once the import concludes.
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  EXPECT_FALSE(import->reply.has_value());
}

TEST_F(ClientTest, ImageIdCanBeImportedAgainAfterCanceledReply) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kCanceledDriverImageId(2);
  static constexpr display::DriverImageId kDriverImageId(3);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> canceled_import = StartOutstandingImport(kImageId);
  ASSERT_TRUE((*coordinator_)->ReleaseImage(kImageId.ToFidl()).ok());
  RoundTripCoordinator();
  ExpectEngineReleaseImage(kCanceledDriverImageId);
  canceled_import->engine_reply.ReplySuccess(kCanceledDriverImageId);
  driver_runtime_.RunUntil([&] { return canceled_import->reply.has_value(); });
  EXPECT_STATUS(*canceled_import->reply, ZX_ERR_CANCELED);

  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, SetLayerImageWithImportOutstandingClosesConnection) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);
  static constexpr display::LayerId kLayerId(3);

  BindCoordinator();
  ImportBufferCollection();
  CreateLayer(kLayerId);
  ASSERT_TRUE(
      (*coordinator_)->SetLayerPrimaryConfig(kLayerId.ToFidl(), kImageMetadata.ToFidl()).ok());
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE(
      (*coordinator_)
          ->SetLayerImage2(kLayerId.ToFidl(), kImageId.ToFidl(), display::kInvalidEventId.ToFidl())
          .ok());
  WaitForConnectionClosed();
  EXPECT_STATUS(coordinator_event_handler_.unbind_info()->status(), ZX_ERR_INVALID_ARGS);
  WaitForClientDestroyed();

  // The image is released once the import succeeds, followed by the buffer
  // collection.
  ExpectEngineReleaseImage(kDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  EXPECT_FALSE(import->reply.has_value());
}

TEST_F(ClientTest, ReleaseBufferCollectionWithImportOutstandingClosesConnection) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ASSERT_TRUE((*coordinator_)->ReleaseBufferCollection(kBufferCollection.id.ToFidl()).ok());
  WaitForConnectionClosed();
  EXPECT_STATUS(coordinator_event_handler_.unbind_info()->status(), ZX_ERR_BAD_STATE);
  WaitForClientDestroyed();

  // The buffer collection is not released while the import is outstanding.
  FlushEngineCalls();

  ExpectEngineReleaseImage(kDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
}

TEST_F(ClientTest, ReleaseBufferCollectionWithImportOutstandingOnOtherCollectionSucceeds) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection(kBufferCollection);
  ImportBufferCollection(kOtherBufferCollection);
  std::unique_ptr<OutstandingImport> import =
      StartOutstandingImport(kImageId, kOtherBufferCollection);

  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  ASSERT_TRUE((*coordinator_)->ReleaseBufferCollection(kBufferCollection.id.ToFidl()).ok());
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(import->reply.has_value());

  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_NOT_SUPPORTED);

  ExpectEngineReleaseBufferCollection(kOtherBufferCollection);
}

TEST_F(ClientTest, ClientDisconnectsWithImportsOutstanding) {
  static constexpr display::DriverImageId kFirstDriverImageId(1);
  static constexpr display::DriverImageId kSecondDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> first_import = StartOutstandingImport(display::ImageId(1));
  std::unique_ptr<OutstandingImport> second_import = StartOutstandingImport(display::ImageId(2));

  coordinator_.reset();
  WaitForClientDestroyed();

  // The buffer collection is not released while imports are outstanding.
  FlushEngineCalls();

  libsync::Completion engine_release_first_image_received;
  ExpectEngineReleaseImage(kFirstDriverImageId, &engine_release_first_image_received);
  first_import->engine_reply.ReplySuccess(kFirstDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_first_image_received.signaled(); });

  ExpectEngineReleaseImage(kSecondDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  second_import->engine_reply.ReplySuccess(kSecondDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });

  // The buffer collection is released exactly once.
  driver_runtime_.RunUntilIdle();
  FlushEngineCalls();
}

TEST_F(ClientTest, ClientDisconnectsWithImportsOutstandingOnTwoCollections) {
  static constexpr display::DriverImageId kDriverImageId(1);

  BindCoordinator();
  ImportBufferCollection(kBufferCollection);
  ImportBufferCollection(kOtherBufferCollection);
  std::unique_ptr<OutstandingImport> import =
      StartOutstandingImport(display::ImageId(1), kBufferCollection);
  std::unique_ptr<OutstandingImport> other_import =
      StartOutstandingImport(display::ImageId(2), kOtherBufferCollection);

  coordinator_.reset();
  WaitForClientDestroyed();

  // Neither buffer collection is released while it has an outstanding import.
  FlushEngineCalls();

  // Each buffer collection is released once its own import concludes.
  ExpectEngineReleaseImage(kDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  driver_runtime_.RunUntilIdle();
  FlushEngineCalls();

  libsync::Completion engine_release_other_collection_received;
  ExpectEngineReleaseBufferCollection(kOtherBufferCollection,
                                      &engine_release_other_collection_received);
  other_import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return engine_release_other_collection_received.signaled(); });
}

TEST_F(ClientTest, EngineReplyAfterClientReconnectsIsNotRoutedToNewClient) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kOldClientDriverImageId(1);
  static constexpr display::DriverImageId kNewClientDriverImageId(2);

  // The new client uses the same client-side IDs as the old client. The
  // Controller assigns the next driver buffer collection ID to its import.
  static constexpr TestBufferCollection kNewClientBufferCollection = {
      .id = kBufferCollection.id,
      .driver_id = display::DriverBufferCollectionId(2),
  };

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> old_client_import = StartOutstandingImport(kImageId);

  coordinator_.reset();
  WaitForClientDestroyed();

  ConnectNewClient();
  ImportBufferCollection(kNewClientBufferCollection);
  std::unique_ptr<OutstandingImport> new_client_import =
      StartOutstandingImport(kImageId, kNewClientBufferCollection);

  // The old client's import concludes as if the old client had not been
  // replaced.
  ExpectEngineReleaseImage(kOldClientDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  old_client_import->engine_reply.ReplySuccess(kOldClientDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
  RoundTripCoordinator();
  EXPECT_FALSE(coordinator_event_handler_.unbind_info().has_value());
  EXPECT_FALSE(new_client_import->reply.has_value());
  EXPECT_FALSE(old_client_import->reply.has_value());

  new_client_import->engine_reply.ReplySuccess(kNewClientDriverImageId);
  driver_runtime_.RunUntil([&] { return new_client_import->reply.has_value(); });
  EXPECT_OK(*new_client_import->reply);

  ExpectEngineReleaseImage(kNewClientDriverImageId);
  ExpectEngineReleaseBufferCollection(kNewClientBufferCollection);
}

TEST_F(ClientTest, ImportImageSucceedsWhenEngineRepliesFromItsDispatcher) {
  static constexpr display::ImageId kImageId(1);
  static constexpr display::DriverImageId kDriverImageId(2);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);

  ReplySuccessFromEngineDispatcher(*import, kDriverImageId);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_OK(*import->reply);

  ExpectEngineReleaseImage(kDriverImageId);
  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ClientDisconnectsWithImportOutstandingAndEngineRepliesFromItsDispatcher) {
  static constexpr display::DriverImageId kDriverImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(display::ImageId(1));

  coordinator_.reset();
  WaitForClientDestroyed();

  ExpectEngineReleaseImage(kDriverImageId);
  libsync::Completion engine_release_collection_received;
  ExpectEngineReleaseBufferCollection(kBufferCollection, &engine_release_collection_received);
  ReplySuccessFromEngineDispatcher(*import, kDriverImageId);
  driver_runtime_.RunUntil([&] { return engine_release_collection_received.signaled(); });
}

TEST_F(ClientTest, PrepareStopWithImportOutstanding) {
  static constexpr display::DriverImageId kDriverImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(display::ImageId(1));

  // The buffer collection is not released, because an import is outstanding.
  client_ = nullptr;
  PrepareStop();

  // The engine driver is not asked to release the image or the buffer
  // collection after the import concludes.
  import->engine_reply.ReplySuccess(kDriverImageId);
  driver_runtime_.RunUntilIdle();
  FlushEngineCalls();
}

TEST_F(ClientTest, ImportImageReportsEngineCanceledAsInternal) {
  static constexpr display::ImageId kImageId(1);

  BindCoordinator();
  ImportBufferCollection();
  std::unique_ptr<OutstandingImport> failed_import = StartOutstandingImport(kImageId);
  failed_import->engine_reply.ReplyError(ZX_ERR_CANCELED);
  driver_runtime_.RunUntil([&] { return failed_import->reply.has_value(); });
  EXPECT_STATUS(*failed_import->reply, ZX_ERR_INTERNAL);

  // The image ID can be used again.
  std::unique_ptr<OutstandingImport> import = StartOutstandingImport(kImageId);
  import->engine_reply.ReplyError(ZX_ERR_NOT_SUPPORTED);
  driver_runtime_.RunUntil([&] { return import->reply.has_value(); });
  EXPECT_STATUS(*import->reply, ZX_ERR_NOT_SUPPORTED);

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, ImportImageWithCaptureTilingReportsEngineCanceledAsInternal) {
  BindCoordinator();
  ImportBufferCollection();
  mock_engine_.ExpectImportImageForCapture(
      [](fuchsia_hardware_display_engine::wire::EngineImportImageForCaptureRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::ImportImageForCaptureCompleter::Sync& completer) {
        EXPECT_EQ(display::DriverBufferCollectionId(request->buffer_collection_id),
                  kBufferCollection.driver_id);
        EXPECT_EQ(request->buffer_collection_index, kBufferIndex);
        completer.buffer(arena).ReplyError(ZX_ERR_CANCELED);
      });

  std::optional<zx_status_t> import_reply;
  SendImportImage(display::ImageId(1), &import_reply, kCaptureImageMetadata);
  driver_runtime_.RunUntil([&] { return import_reply.has_value(); });
  EXPECT_STATUS(*import_reply, ZX_ERR_INTERNAL);

  ExpectEngineReleaseBufferCollection();
}

TEST_F(ClientTest, LegacyEngineIgnoresSplitEvents) {
  constexpr display::DriverConfigStamp kDriverStamp1(1);
  constexpr display::DriverConfigStamp kDriverStamp2(2);
  constexpr display::ConfigStamp kClientStamp1(10);
  constexpr display::ConfigStamp kClientStamp2(20);
  constexpr zx::time_monotonic kIgnoredLatchTime(100);
  constexpr zx::time_monotonic kIgnoredVsync2Time(200);
  constexpr zx::time_monotonic kValidVsyncTime(300);

  client_->UpdateConfigStampMapping(
      {.display_id = kDisplayId, .driver_stamp = kDriverStamp1, .client_stamp = kClientStamp1});
  client_->UpdateConfigStampMapping(
      {.display_id = kDisplayId, .driver_stamp = kDriverStamp2, .client_stamp = kClientStamp2});

  fidl::WireSyncClient<fuchsia_hardware_display::Coordinator> coordinator_client(
      std::move(coordinator_client_end_));
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client->SetVsyncEnabled(kDisplayId.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client->GetLatestCommittedConfigStamp().ok());
  });
  driver_runtime_.RunUntilIdle();

  // Inject mismatched split events on a legacy engine (twice each to also cover
  // one-shot warning guards); none should deliver client events, retire stamps,
  // or advance VsyncMonitor's vsync_count.
  controller_->OnDisplayConfigLatched(kDisplayId, kIgnoredLatchTime, kDriverStamp1);
  controller_->OnDisplayConfigLatched(kDisplayId, kIgnoredLatchTime, kDriverStamp1);
  controller_->OnDisplayVsync2(kDisplayId, kIgnoredVsync2Time);
  controller_->OnDisplayVsync2(kDisplayId, kIgnoredVsync2Time);
  driver_runtime_.RunUntilIdle();

  EXPECT_EQ(mock_coordinator_listener.config_latched_count(), 0u);
  EXPECT_EQ(mock_coordinator_listener.vsync2_count(), 0u);
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 2u);
  EXPECT_EQ(ReadVsyncMonitorCount(), 0u);

  // Fence with a valid legacy OnDisplayVsync event.
  controller_->OnDisplayVsync(kDisplayId, kValidVsyncTime, kDriverStamp2);
  driver_runtime_.RunUntilIdle();

  EXPECT_EQ(mock_coordinator_listener.config_latched_count(), 1u);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_timestamp(), kValidVsyncTime);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), kClientStamp2);
  EXPECT_EQ(mock_coordinator_listener.vsync2_count(), 1u);
  EXPECT_EQ(mock_coordinator_listener.latest_vsync_timestamp(), kValidVsyncTime);
  EXPECT_EQ(ReadVsyncMonitorCount(), 1u);
}

class SplitVsyncClientTest : public ClientTest {
 public:
  bool IsSplitVsyncSupported() const override { return true; }
};

TEST_F(SplitVsyncClientTest, MigratedEngineIgnoresLegacyVsync) {
  constexpr display::DriverConfigStamp kDriverStamp1(1);
  constexpr display::DriverConfigStamp kDriverStamp2(2);
  constexpr display::ConfigStamp kClientStamp1(10);
  constexpr display::ConfigStamp kClientStamp2(20);
  constexpr zx::time_monotonic kIgnoredLegacyTime(100);
  constexpr zx::time_monotonic kValidLatchTime(200);
  constexpr zx::time_monotonic kValidVsync2Time(300);

  client_->UpdateConfigStampMapping(
      {.display_id = kDisplayId, .driver_stamp = kDriverStamp1, .client_stamp = kClientStamp1});
  client_->UpdateConfigStampMapping(
      {.display_id = kDisplayId, .driver_stamp = kDriverStamp2, .client_stamp = kClientStamp2});

  libsync::Completion engine_vsync_enabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_TRUE(request->enabled);
        engine_vsync_enabled.Signal();
      });

  fidl::WireSyncClient<fuchsia_hardware_display::Coordinator> coordinator_client(
      std::move(coordinator_client_end_));
  driver_runtime_.PerformBlockingWork([&]() {
    ASSERT_TRUE(coordinator_client->SetVsyncEnabled(kDisplayId.ToFidl(), /*enabled=*/true).ok());
    ASSERT_TRUE(coordinator_client->GetLatestCommittedConfigStamp().ok());
  });
  engine_vsync_enabled.Wait();
  driver_runtime_.RunUntilIdle();

  // Inject mismatched legacy OnDisplayVsync on a migrated engine (twice to cover
  // the one-shot warning guard); none should deliver events, retire stamps, or
  // advance VsyncMonitor's vsync_count.
  controller_->OnDisplayVsync(kDisplayId, kIgnoredLegacyTime, kDriverStamp1);
  controller_->OnDisplayVsync(kDisplayId, kIgnoredLegacyTime, kDriverStamp1);
  driver_runtime_.RunUntilIdle();

  EXPECT_EQ(mock_coordinator_listener.config_latched_count(), 0u);
  EXPECT_EQ(mock_coordinator_listener.vsync2_count(), 0u);
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 2u);
  EXPECT_EQ(ReadVsyncMonitorCount(), 0u);

  // Fence with valid split events.
  controller_->OnDisplayConfigLatched(kDisplayId, kValidLatchTime, kDriverStamp2);
  controller_->OnDisplayVsync2(kDisplayId, kValidVsync2Time);
  driver_runtime_.RunUntilIdle();

  EXPECT_EQ(mock_coordinator_listener.config_latched_count(), 1u);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_timestamp(), kValidLatchTime);
  EXPECT_EQ(mock_coordinator_listener.latest_latched_config_stamp(), kClientStamp2);
  EXPECT_EQ(mock_coordinator_listener.vsync2_count(), 1u);
  EXPECT_EQ(mock_coordinator_listener.latest_vsync_timestamp(), kValidVsync2Time);
  EXPECT_EQ(ReadVsyncMonitorCount(), 1u);

  // Disconnecting the client disables engine VSync before TearDown().
  libsync::Completion engine_vsync_disabled;
  mock_engine_.ExpectSetVsyncEnabled(
      [&](fuchsia_hardware_display_engine::wire::EngineSetVsyncEnabledRequest* request,
          fdf::Arena&) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_FALSE(request->enabled);
        engine_vsync_disabled.Signal();
      });
  coordinator_client = {};
  driver_runtime_.RunUntilIdle();
  engine_vsync_disabled.Wait();
}

TEST_F(ClientTest, LegacyEngineCommitDoesNotArmLatchMonitoring) {
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
  const display::DriverConfigStamp driver_stamp =
      CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));

  controller_->OnDisplayVsync(kDisplayId, zx::time_monotonic(100), driver_stamp);
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
}

TEST_F(SplitVsyncClientTest, CommitWithoutLatchLeavesPendingLatch) {
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
  CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 1u);
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));
}

TEST_F(SplitVsyncClientTest, ConfigLatchedClearsPendingLatch) {
  const display::DriverConfigStamp driver_stamp =
      CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 1u);
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));

  controller_->OnDisplayConfigLatched(kDisplayId, zx::time_monotonic(100), driver_stamp);
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));
}

TEST_F(SplitVsyncClientTest, RemoveDisplayClearsPendingLatch) {
  CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 1u);
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));

  controller_->OnDisplayRemoved(kDisplayId);
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(controller_->VsyncMonitorForTesting().pending_latch_count(), 0u);
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));
}

TEST_F(SplitVsyncClientTest, SetDisplayPowerModePausesAndResumesLatchMonitoring) {
  CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().is_latch_monitoring_paused(kDisplayId));

  mock_engine_.ExpectSetDisplayPowerMode(
      [](fuchsia_hardware_display_engine::wire::EngineSetDisplayPowerModeRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetDisplayPowerModeCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(display::PowerMode(request->power_mode), display::PowerMode::kOff);
        completer.buffer(arena).ReplySuccess();
      });
  bool off_replied = false;
  (*coordinator_)
      ->SetDisplayPowerMode(kDisplayId.ToFidl(), display::PowerMode::kOff.ToFidl())
      .Then([&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::SetDisplayPowerMode>&
                    result) {
        ASSERT_TRUE(result.ok()) << result.FormatDescription();
        EXPECT_TRUE(result->is_ok());
        off_replied = true;
      });
  driver_runtime_.RunUntil([&] { return off_replied; });
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().is_latch_monitoring_paused(kDisplayId));
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));

  mock_engine_.ExpectSetDisplayPowerMode(
      [](fuchsia_hardware_display_engine::wire::EngineSetDisplayPowerModeRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetDisplayPowerModeCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(display::PowerMode(request->power_mode), display::PowerMode::kOn);
        completer.buffer(arena).ReplySuccess();
      });
  bool on_replied = false;
  (*coordinator_)
      ->SetDisplayPowerMode(kDisplayId.ToFidl(), display::PowerMode::kOn.ToFidl())
      .Then([&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::SetDisplayPowerMode>&
                    result) {
        ASSERT_TRUE(result.ok()) << result.FormatDescription();
        EXPECT_TRUE(result->is_ok());
        on_replied = true;
      });
  driver_runtime_.RunUntil([&] { return on_replied; });
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().is_latch_monitoring_paused(kDisplayId));
}

TEST_F(SplitVsyncClientTest, SetDisplayPowerModeEngineErrorDoesNotPauseLatchMonitoring) {
  CommitColorLayerConfig(display::LayerId(1), display::ConfigStamp(1));
  EXPECT_TRUE(controller_->VsyncMonitorForTesting().has_pending_latch(kDisplayId));
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().is_latch_monitoring_paused(kDisplayId));

  mock_engine_.ExpectSetDisplayPowerMode(
      [](fuchsia_hardware_display_engine::wire::EngineSetDisplayPowerModeRequest* request,
         fdf::Arena& arena,
         testing::MockEngineFidl::SetDisplayPowerModeCompleter::Sync& completer) {
        EXPECT_EQ(display::DisplayId(request->display_id), kDisplayId);
        EXPECT_EQ(display::PowerMode(request->power_mode), display::PowerMode::kOff);
        completer.buffer(arena).ReplyError(ZX_ERR_NOT_SUPPORTED);
      });
  bool off_replied = false;
  (*coordinator_)
      ->SetDisplayPowerMode(kDisplayId.ToFidl(), display::PowerMode::kOff.ToFidl())
      .Then([&](fidl::WireUnownedResult<fuchsia_hardware_display::Coordinator::SetDisplayPowerMode>&
                    result) {
        ASSERT_TRUE(result.ok()) << result.FormatDescription();
        ASSERT_TRUE(result->is_error());
        EXPECT_STATUS(result->error_value(), ZX_ERR_NOT_SUPPORTED);
        off_replied = true;
      });
  driver_runtime_.RunUntil([&] { return off_replied; });
  EXPECT_FALSE(controller_->VsyncMonitorForTesting().is_latch_monitoring_paused(kDisplayId));
}

}  // namespace

}  // namespace display_coordinator
