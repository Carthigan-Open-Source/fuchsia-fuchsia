// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/client.h"

#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/wire.h>
#include <fidl/fuchsia.hardware.display/cpp/wire_test_base.h>
#include <fidl/fuchsia.sysmem2/cpp/wire.h>
#include <lib/driver/testing/cpp/driver_runtime.h>
#include <lib/driver/testing/cpp/scoped_global_logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fdf/dispatcher.h>
#include <lib/fidl/cpp/wire/client_base.h>
#include <lib/fidl/cpp/wire/wire_messaging.h>
#include <lib/sync/cpp/completion.h>
#include <zircon/errors.h>

#include <array>
#include <memory>
#include <optional>
#include <utility>

#include <gtest/gtest.h>

#include "src/graphics/display/drivers/coordinator/added-display-info.h"
#include "src/graphics/display/drivers/coordinator/client-id.h"
#include "src/graphics/display/drivers/coordinator/controller.h"
#include "src/graphics/display/drivers/coordinator/engine-driver-client-fidl.h"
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

  // TODO(https://fxbug.dev/589034029): Add ClientTest coverage for OnVsync,
  // OnVsync2, and OnConfigLatched field forwarding.
  void OnVsync(OnVsyncRequestView request, OnVsyncCompleter::Sync& completer) override {
    latest_vsync_display_id_ = display::DisplayId(request->display_id);
    latest_vsync_timestamp_ = zx::time_monotonic(request->timestamp);
    latest_displayed_config_stamp_ = display::ConfigStamp(request->displayed_config_stamp);
    vsync_events_.emplace_back(latest_vsync_display_id_, latest_displayed_config_stamp_);
  }
  void OnVsync2(OnVsync2RequestView request, OnVsync2Completer::Sync& completer) override {}
  void OnConfigLatched(OnConfigLatchedRequestView request,
                       OnConfigLatchedCompleter::Sync& completer) override {
    latched_events_.emplace_back(display::DisplayId(request->display_id),
                                 display::ConfigStamp(request->latched_config_stamp));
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
  display::DisplayId latest_vsync_display_id() const { return latest_vsync_display_id_; }
  zx::time_monotonic latest_vsync_timestamp() const { return latest_vsync_timestamp_; }
  display::ConfigStamp latest_displayed_config_stamp() const {
    return latest_displayed_config_stamp_;
  }
  const std::vector<std::pair<display::DisplayId, display::ConfigStamp>>& vsync_events() const {
    return vsync_events_;
  }
  const std::vector<std::pair<display::DisplayId, display::ConfigStamp>>& latched_events() const {
    return latched_events_;
  }

 private:
  std::vector<fuchsia_hardware_display::wire::Info> latest_added_display_infos_;
  std::vector<display::DisplayId> latest_removed_display_ids_;
  bool client_has_ownership_ = false;
  display::DisplayId latest_vsync_display_id_ = display::kInvalidDisplayId;
  zx::time_monotonic latest_vsync_timestamp_ = zx::time_monotonic::infinite_past();
  display::ConfigStamp latest_displayed_config_stamp_ = display::kInvalidConfigStamp;
  std::vector<std::pair<display::DisplayId, display::ConfigStamp>> vsync_events_;
  std::vector<std::pair<display::DisplayId, display::ConfigStamp>> latched_events_;
};

class ClientTest : public ::testing::Test {
 public:
  void SetUp() override {
    auto [engine_client_end, engine_server_end] =
        fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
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

    controller_.emplace(std::move(engine_driver_client), driver_dispatcher_->borrow(),
                        inspect::Inspector{}, /*fallback_horizontal_size_mm=*/0,
                        /*fallback_vertical_size_mm=*/0);

    zx::result<> create_result = controller_->CreateClient(display::ClientPriority::kCompositor,
                                                           std::move(coordinator_server_end),
                                                           std::move(listener_client_end));
    ASSERT_OK(create_result);

    client_ = controller_->ClientsForTesting().GetClientOwningDisplays();
    ASSERT_EQ(display::ClientPriority::kCompositor, client_->priority());
    ASSERT_EQ(ClientId(1), client_->id());
  }

  void TearDown() override {
    client_ = nullptr;
    controller_->PrepareStop();
    driver_runtime_.RunUntilIdle();
    controller_.reset();
    driver_runtime_.ShutdownAllDispatchers(/*dut_initial_dispatcher=*/nullptr);
  }

 protected:
  fdf_testing::ScopedGlobalLogger logger_;
  fdf_testing::DriverRuntime driver_runtime_;
  inspect::Inspector inspector_;

  fdf::UnownedSynchronizedDispatcher driver_dispatcher_ = driver_runtime_.GetForegroundDispatcher();

  MockCoordinatorListener mock_coordinator_listener;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_display::CoordinatorListener>>
      listener_server_binding_;

  fidl::ClientEnd<fuchsia_hardware_display::Coordinator> coordinator_client_end_;
  std::optional<Controller> controller_;
  Client* client_ = nullptr;
};

TEST_F(ClientTest, ClientVSyncDelivery) {
  constexpr display::DriverConfigStamp kDriverStampValue(1);
  constexpr display::ConfigStamp kClientStampValue(2);

  client_->UpdateConfigStampMapping({
      .driver_stamp = kDriverStampValue,
      .client_stamp = kClientStampValue,
  });

  client_->OnDisplayVsync(display::kInvalidDisplayId, 0, kDriverStampValue);

  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), kClientStampValue);
}

TEST_F(ClientTest, ClientVSyncPeerClosed) {
  listener_server_binding_->Close(ZX_OK);

  client_->OnDisplayVsync(display::kInvalidDisplayId, 0, display::kInvalidDriverConfigStamp);
}

TEST_F(ClientTest, ClientMustDrainUntilThrottledPendingStamps) {
  constexpr size_t kNumPendingStamps = 5;
  constexpr std::array<uint64_t, kNumPendingStamps> kDriverStampValues = {1u, 2u, 3u, 4u, 5u};
  constexpr std::array<uint64_t, kNumPendingStamps> kClientStampValues = {2u, 3u, 4u, 5u, 6u};

  for (size_t i = 0; i < kNumPendingStamps; i++) {
    client_->UpdateConfigStampMapping({
        .driver_stamp = display::DriverConfigStamp(kDriverStampValues[i]),
        .client_stamp = display::ConfigStamp(kClientStampValues[i]),
    });
  }

  client_->OnDisplayVsync(display::kInvalidDisplayId, 0,
                          display::DriverConfigStamp(kDriverStampValues.back()));

  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 1u);
  EXPECT_EQ(client_->pending_displayed_config_stamps().front().driver_stamp,
            display::DriverConfigStamp(kDriverStampValues.back()));
}

TEST_F(ClientTest, PerDisplayConfigStampPruningPreservesOtherDisplay) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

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

  // A VSync on display 2 must not prune display 1's earlier pending stamp.
  client_->OnDisplayVsync(kDisplay2, 0, display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(20));
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 2u);

  // Display 1's subsequent VSync must still resolve to its client stamp.
  client_->OnDisplayVsync(kDisplay1, 0, display::DriverConfigStamp(1));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(10));
}

TEST_F(ClientTest, InterleavedPerDisplayConfigStampsAndMismatchedVsync) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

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

  // Mismatched (kDisplay1, 2) delivers kInvalidConfigStamp without evicting any stamps.
  client_->OnDisplayVsync(kDisplay1, 0, display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(),
            display::kInvalidConfigStamp);
  EXPECT_EQ(client_->pending_displayed_config_stamps().size(), 4u);

  // VSync (kDisplay2, 4) evicts (kDisplay2, 2) while preserving (kDisplay1, 1),
  // (kDisplay1, 3), and (kDisplay2, 4).
  client_->OnDisplayVsync(kDisplay2, 0, display::DriverConfigStamp(4));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(40));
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
  client_->OnDisplayVsync(kDisplay1, 0, display::DriverConfigStamp(1));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(10));

  client_->OnDisplayVsync(kDisplay1, 0, display::DriverConfigStamp(3));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(30));
}

TEST_F(ClientTest, OnDisplaysChangedRemovesOnlyRemovedDisplayStamps) {
  constexpr display::DisplayId kDisplay1(1);
  constexpr display::DisplayId kDisplay2(2);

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

  client_->OnDisplayVsync(kDisplay2, 0, display::DriverConfigStamp(2));
  driver_runtime_.RunUntilIdle();
  EXPECT_EQ(mock_coordinator_listener.latest_displayed_config_stamp(), display::ConfigStamp(20));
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
    // (unbound) engine channel; the subsequent two-way call flushes the channel.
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

  void SetUp() override {
    engine_dispatcher_ = driver_runtime_.StartBackgroundDispatcher();
    auto [engine_client_end, engine_server_end] =
        fdf::Endpoints<fuchsia_hardware_display_engine::Engine>::Create();
    fdf::BindServer(engine_dispatcher_->get(), std::move(engine_server_end), &mock_engine_);
    std::unique_ptr<EngineDriverClient> engine_driver_client =
        std::make_unique<EngineDriverClientFidl>(std::move(engine_client_end),
                                                 driver_dispatcher_->borrow());

    static constexpr display::EngineInfo kEngineInfo({
        .max_layer_count = 4,
        .max_connected_display_count = 2,
        .is_capture_supported = false,
    });
    mock_engine_.ExpectCompleteCoordinatorConnection(
        [](fuchsia_hardware_display_engine::wire::EngineCompleteCoordinatorConnectionRequest*
               request,
           fdf::Arena& arena,
           testing::MockEngineFidl::CompleteCoordinatorConnectionCompleter::Sync& completer) {
          completer.buffer(arena).Reply(kEngineInfo.ToFidl());
        });

    zx::result<std::unique_ptr<Controller>> controller_result = Controller::Create(
        std::move(engine_driver_client), driver_dispatcher_->borrow(), inspect::Inspector{},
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

  // Route VSyncs through Controller::OnDisplayVsync() and ClientSet::DispatchLegacyEngineVsync():
  // display 1 should report stamp 1 (stalled on old image), display 2 should report stamp 2.
  controller_->OnDisplayVsync(kDisplay1, zx::time_monotonic(100), d1_driver_stamp);
  controller_->OnDisplayVsync(kDisplay2, zx::time_monotonic(200), d2_driver_stamp);
  driver_runtime_.RunUntilIdle();

  ASSERT_GE(mock_listener_.vsync_events().size(), 2u);
  const auto& ev1 = mock_listener_.vsync_events()[mock_listener_.vsync_events().size() - 2];
  const auto& ev2 = mock_listener_.vsync_events()[mock_listener_.vsync_events().size() - 1];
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

}  // namespace

}  // namespace display_coordinator
