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

#include "src/graphics/display/drivers/coordinator/client-id.h"
#include "src/graphics/display/drivers/coordinator/controller.h"
#include "src/graphics/display/drivers/coordinator/engine-driver-client-fidl.h"
#include "src/graphics/display/drivers/coordinator/testing/mock-engine-fidl.h"
#include "src/graphics/display/lib/api-types/cpp/buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/client-priority.h"
#include "src/graphics/display/lib/api-types/cpp/config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/display-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-buffer-collection-id.h"
#include "src/graphics/display/lib/api-types/cpp/driver-config-stamp.h"
#include "src/graphics/display/lib/api-types/cpp/event-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-buffer-usage.h"
#include "src/graphics/display/lib/api-types/cpp/image-id.h"
#include "src/graphics/display/lib/api-types/cpp/image-tiling-type.h"
#include "src/graphics/display/lib/api-types/cpp/power-mode.h"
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
    latest_vsync_timestamp_ = zx::time_monotonic(request->timestamp);
    latest_displayed_config_stamp_ = display::ConfigStamp(request->displayed_config_stamp);
  }
  void OnVsync2(OnVsync2RequestView request, OnVsync2Completer::Sync& completer) override {}
  void OnConfigLatched(OnConfigLatchedRequestView request,
                       OnConfigLatchedCompleter::Sync& completer) override {}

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
  zx::time_monotonic latest_vsync_timestamp() const { return latest_vsync_timestamp_; }
  display::ConfigStamp latest_displayed_config_stamp() const {
    return latest_displayed_config_stamp_;
  }

 private:
  std::vector<fuchsia_hardware_display::wire::Info> latest_added_display_infos_;
  std::vector<display::DisplayId> latest_removed_display_ids_;
  bool client_has_ownership_ = false;
  zx::time_monotonic latest_vsync_timestamp_ = zx::time_monotonic::infinite_past();
  display::ConfigStamp latest_displayed_config_stamp_ = display::kInvalidConfigStamp;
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

}  // namespace

}  // namespace display_coordinator
