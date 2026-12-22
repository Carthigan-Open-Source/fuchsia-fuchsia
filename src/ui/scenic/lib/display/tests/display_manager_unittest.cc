// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display_manager.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.ui.input.internal/cpp/fidl.h>
#include <lib/async-testing/test_loop.h>
#include <lib/async/default.h>
#include <lib/async/time.h>
#include <lib/fpromise/single_threaded_executor.h>
#include <lib/inspect/cpp/hierarchy.h>
#include <lib/inspect/cpp/inspector.h>
#include <lib/inspect/cpp/reader.h>

#include <string>
#include <unordered_set>
#include <utility>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/display/tests/mock_display_coordinator.h"
#include "src/ui/scenic/lib/utils/helpers.h"
#include "src/ui/scenic/lib/utils/range_inclusive.h"

namespace display::test {

namespace {

using fuchsia_ui_input_internal::InputOwnershipSignal;

constexpr uint32_t kMaxDisplayLayersCount = 2;

class DisplayManagerMockTest : public gtest::TestLoopFixture {
 public:
  // `testing::Test`
  void SetUp() override {
    TestLoopFixture::SetUp();

    async_set_default_dispatcher(dispatcher());
    display_manager_ = std::make_unique<DisplayManager>([]() {});
  }

  // `testing::Test`
  void TearDown() override {
    mock_coordinator_.reset();
    vrr_mock_coordinator_.reset();
    ResetDisplayManager();
    TestLoopFixture::TearDown();
  }

  DisplayManager* display_manager() { return display_manager_.get(); }
  void ResetDisplayManager() { display_manager_.reset(); }
  Display* display() { return display_manager()->default_display(); }
  MockDisplayCoordinator* mock_coordinator() { return mock_coordinator_.get(); }
  MockDisplayCoordinator* vrr_mock_coordinator() { return vrr_mock_coordinator_.get(); }

  Display* BindFixedRateDisplay(uint32_t refresh_rate_millihertz = 60'000) {
    display_manager_ = std::make_unique<DisplayManager>([]() {});
    fixed_mode_ = WireDisplayMode{
        .active_area = {.width = 1024, .height = 768},
        .refresh_rate_millihertz = refresh_rate_millihertz,
    };
    fixed_pixel_format_ = fuchsia_images2::wire::PixelFormat::kR8G8B8A8;
    const WireDisplayInfo display_info = {
        .id = kDefaultDisplayId,
        .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&fixed_mode_, 1),
        .pixel_format = fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(
            &fixed_pixel_format_, 1),
        .manufacturer_name = "manufacturer",
        .monitor_name = "model",
        .monitor_serial = "0001",
        .horizontal_size_mm = 120,
        .vertical_size_mm = 100,
        .using_fallback_size = false,
        .max_layer_count = kMaxDisplayLayersCount,
    };

    auto [coordinator_client, coordinator_server] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    auto [listener_client, listener_server] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                     std::move(listener_server));

    mock_coordinator_ = std::make_unique<MockDisplayCoordinator>(display_info);
    mock_coordinator_->Bind(std::move(coordinator_server), std::move(listener_client));
    mock_coordinator_->SendOnDisplayChangedRequest();
    EXPECT_TRUE(RunLoopUntilIdle());
    return display();
  }

  static std::shared_ptr<Display> MakeTestVrrDisplay(
      WireDisplayId display_id, uint32_t refresh_rate_millihertz = 120'000,
      zx::duration vsync_period = zx::nsec(8'333'333)) {
    const WireDisplayMode mode{
        .active_area = {.width = 1080, .height = 2410},
        .refresh_rate_millihertz = refresh_rate_millihertz,
        .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
    };
    fuchsia_hardware_display_types::VrrConfig vrr_config;
    vrr_config.vsync_period(vsync_period.get());
    vrr_config.min_frame_interval(vsync_period.get());
    return std::make_shared<Display>(
        display_id, mode, /*width_in_mm=*/70, /*height_in_mm=*/150, kMaxDisplayLayersCount,
        std::vector<fuchsia_images2::PixelFormat>{fuchsia_images2::PixelFormat::kR8G8B8A8},
        std::move(vrr_config));
  }

  Display* BindDefaultDisplayForTests(WireDisplayId display_id = kDefaultDisplayId,
                                      bool is_vrr = false) {
    display_manager_ = std::make_unique<DisplayManager>([]() {});
    auto [coordinator_client, coordinator_server] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    auto [listener_client, listener_server] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                     std::move(listener_server));
    display_manager()->SetDefaultDisplayForTests(
        is_vrr ? MakeTestVrrDisplay(display_id)
               : std::make_shared<Display>(display_id, 1024, 768, kMaxDisplayLayersCount));

    mock_coordinator_ = std::make_unique<MockDisplayCoordinator>(WireDisplayInfo{});
    mock_coordinator_->Bind(std::move(coordinator_server), std::move(listener_client));
    RunLoopUntilIdle();
    return display();
  }

  void SendVsync2(MockDisplayCoordinator& coordinator, WireDisplayId display_id,
                  zx::time_monotonic timestamp, WireVsyncAckCookie cookie = {0}) {
    ASSERT_TRUE(coordinator.listener().sync()->OnVsync2(display_id, timestamp, cookie).ok());
    EXPECT_TRUE(RunLoopUntilIdle());
  }

  void SendConfigLatched(MockDisplayCoordinator& coordinator, WireDisplayId display_id,
                         zx::time_monotonic timestamp, WireConfigStamp stamp) {
    ASSERT_TRUE(coordinator.listener().sync()->OnConfigLatched(display_id, timestamp, stamp).ok());
    EXPECT_TRUE(RunLoopUntilIdle());
  }

  static std::optional<inspect::Hierarchy> ReadInspect(inspect::Inspector& inspector) {
    std::optional<inspect::Hierarchy> hierarchy;
    fpromise::single_threaded_executor exec;
    exec.schedule_task(
        inspect::ReadFromInspector(inspector).then([&](fpromise::result<inspect::Hierarchy>& res) {
          ASSERT_TRUE(res.is_ok());
          hierarchy = res.take_value();
        }));
    exec.run();
    return hierarchy;
  }

  static std::optional<bool> ReadVsyncTicksRequested(inspect::Inspector& inspector) {
    auto hierarchy = ReadInspect(inspector);
    if (!hierarchy.has_value()) {
      return std::nullopt;
    }
    const auto* dm_node = hierarchy->GetByPath({"DisplayManager"});
    if (!dm_node) {
      return std::nullopt;
    }
    const auto* prop =
        dm_node->node().get_property<inspect::BoolPropertyValue>("vsync_ticks_requested");
    if (!prop) {
      return std::nullopt;
    }
    return prop->value();
  }

  static std::optional<int64_t> ReadTimeSinceLastConfigLatchedMs(inspect::Inspector& inspector) {
    auto hierarchy = ReadInspect(inspector);
    if (!hierarchy.has_value()) {
      return std::nullopt;
    }
    const auto* dm_node = hierarchy->GetByPath({"DisplayManager"});
    if (!dm_node) {
      return std::nullopt;
    }
    const auto* prop = dm_node->node().get_property<inspect::IntPropertyValue>(
        "time_since_last_config_latched_ms");
    if (!prop) {
      return std::nullopt;
    }
    return prop->value();
  }

  const Display* BindVrrDisplay(uint32_t refresh_rate_millihertz, zx::duration vsync_period,
                                std::optional<zx::duration> min_frame_interval = std::nullopt) {
    display_manager_ = std::make_unique<DisplayManager>([]() {});
    vrr_modes_ = {WireDisplayMode{
        .active_area = {.width = 1080, .height = 2410},
        .refresh_rate_millihertz = refresh_rate_millihertz,
        .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
    }};
    vrr_pixel_format_ = fuchsia_images2::PixelFormat::kR8G8B8A8;

    auto vrr_builder = fuchsia_hardware_display_types::wire::VrrConfig::Builder(vrr_arena_)
                           .vsync_period(vsync_period.get());
    if (min_frame_interval.has_value()) {
      vrr_builder.min_frame_interval(min_frame_interval->get());
    }
    vrr_configs_ = {vrr_builder.Build()};

    auto [coordinator_client, coordinator_server] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    auto [listener_client, listener_server] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
    display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                     std::move(listener_server));

    const WireDisplayInfo display_info = {
        .id = kVrrDisplayId,
        .modes = fidl::VectorView<WireDisplayMode>::FromExternal(vrr_modes_),
        .mode_vrr_configs =
            fidl::VectorView<fuchsia_hardware_display_types::wire::VrrConfig>::FromExternal(
                vrr_configs_),
        .pixel_format = fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(
            &vrr_pixel_format_, 1),
        .manufacturer_name = "manufacturer",
        .monitor_name = "model",
        .monitor_serial = "0001",
        .horizontal_size_mm = 70,
        .vertical_size_mm = 155,
        .using_fallback_size = false,
    };

    vrr_mock_coordinator_ = std::make_unique<MockDisplayCoordinator>(display_info);
    vrr_mock_coordinator_->Bind(std::move(coordinator_server), std::move(listener_client));
    vrr_mock_coordinator_->SendOnDisplayChangedRequest();
    EXPECT_TRUE(RunLoopUntilIdle());
    return display_manager()->default_display();
  }

  void SendVrrVsync(zx::time_monotonic timestamp) {
    ASSERT_NE(vrr_mock_coordinator_, nullptr);
    SendVsync2(*vrr_mock_coordinator_, kVrrDisplayId, timestamp);
  }

  void SendVrrConfigLatched(zx::time_monotonic timestamp, WireConfigStamp stamp) {
    ASSERT_NE(vrr_mock_coordinator_, nullptr);
    SendConfigLatched(*vrr_mock_coordinator_, kVrrDisplayId, timestamp, stamp);
  }

  void AdvanceVrrVsync(zx::time_monotonic& t, zx::duration delta, int count = 1) {
    for (int i = 0; i < count; ++i) {
      t += delta;
      SendVrrVsync(t);
    }
  }

 private:
  static constexpr display::WireDisplayId kDefaultDisplayId = {.value = 1};
  static constexpr display::WireDisplayId kVrrDisplayId = {.value = 1};

  std::unique_ptr<DisplayManager> display_manager_;
  WireDisplayMode fixed_mode_ = {};
  fuchsia_images2::wire::PixelFormat fixed_pixel_format_ =
      fuchsia_images2::wire::PixelFormat::kR8G8B8A8;
  std::unique_ptr<MockDisplayCoordinator> mock_coordinator_;
  fidl::Arena<> vrr_arena_;
  std::vector<WireDisplayMode> vrr_modes_;
  std::vector<fuchsia_hardware_display_types::wire::VrrConfig> vrr_configs_;
  fuchsia_images2::PixelFormat vrr_pixel_format_ = fuchsia_images2::PixelFormat::kR8G8B8A8;
  std::unique_ptr<MockDisplayCoordinator> vrr_mock_coordinator_;
};

TEST_F(DisplayManagerMockTest, DisplayVsyncCallback) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  const uint32_t kDisplayWidth = 1024;
  const uint32_t kDisplayHeight = 768;
  const size_t kTotalVsync = 10;
  const size_t kAcknowledgeRate = 5;

  std::unordered_set<uint64_t> cookies_sent;
  size_t num_vsync_display_received = 0;
  size_t num_vsync_acknowledgement = 0;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  display_manager()->SetDefaultDisplayForTests(
      std::make_shared<Display>(kDisplayId, kDisplayWidth, kDisplayHeight, kMaxDisplayLayersCount));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.set_acknowledge_vsync_fn(
      [&cookies_sent, &num_vsync_acknowledgement](uint64_t cookie) {
        ASSERT_TRUE(cookies_sent.contains(cookie));
        ++num_vsync_acknowledgement;
      });

  display_manager()->default_display()->AddVsyncCallback(
      [&num_vsync_display_received](display::DisplayId, zx::time_monotonic timestamp) {
        ++num_vsync_display_received;
      });

  for (size_t vsync_id = 1; vsync_id <= kTotalVsync; vsync_id++) {
    // We only require acknowledgement for every `kAcknowledgeRate` Vsync IDs.
    uint64_t cookie = (vsync_id % kAcknowledgeRate == 0) ? vsync_id : 0;

    test_loop().AdvanceTimeByEpsilon();
    fidl::OneWayStatus result = mock_display_coordinator.listener().sync()->OnVsync2(
        kDisplayId, zx::time_monotonic(test_loop().Now().get()), {cookie});
    ASSERT_TRUE(result.ok());
    if (cookie) {
      cookies_sent.insert(cookie);
    }

    // Display coordinator should handle the incoming Vsync message.
    EXPECT_TRUE(RunLoopUntilIdle());
  }

  EXPECT_EQ(num_vsync_display_received, kTotalVsync);
  EXPECT_EQ(num_vsync_acknowledgement, kTotalVsync / kAcknowledgeRate);
}

TEST_F(DisplayManagerMockTest, OnDisplayAdded) {
  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  static constexpr int kDisplayWidth = 1024;
  static constexpr int kDisplayHeight = 768;
  static constexpr int kDisplayRefreshRateHz = 60;
  static constexpr uint32_t kMaxDisplayLayersCount = 7;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  WireDisplayMode mode = {
      .active_area = {.width = kDisplayWidth, .height = kDisplayHeight},
      .refresh_rate_millihertz = kDisplayRefreshRateHz * 1'000,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;
  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&mode, 1),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
      .max_layer_count = kMaxDisplayLayersCount,
  };
  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(RunLoopUntilIdle());

  const Display* default_display = display_manager()->default_display();
  ASSERT_TRUE(default_display != nullptr);
  EXPECT_EQ(default_display->width_in_px(), static_cast<uint32_t>(kDisplayWidth));
  EXPECT_EQ(default_display->height_in_px(), static_cast<uint32_t>(kDisplayHeight));
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            static_cast<uint32_t>(kDisplayRefreshRateHz * 1'000));
  EXPECT_THAT(default_display->pixel_formats(), testing::ElementsAre(pixel_format));
  EXPECT_EQ(default_display->max_layer_count(), kMaxDisplayLayersCount);
}

TEST_F(DisplayManagerMockTest, MultipleDisplayVsyncCallbacks) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  const uint32_t kDisplayWidth = 1024;
  const uint32_t kDisplayHeight = 768;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  display_manager()->SetDefaultDisplayForTests(
      std::make_shared<Display>(kDisplayId, kDisplayWidth, kDisplayHeight, kMaxDisplayLayersCount));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  size_t callback1_calls = 0;
  size_t callback2_calls = 0;

  auto id1 = display_manager()->default_display()->AddVsyncCallback(
      [&](auto, auto) { callback1_calls++; });
  auto id2 = display_manager()->default_display()->AddVsyncCallback(
      [&](auto, auto) { callback2_calls++; });

  // Both callbacks should be called.

  fidl::OneWayStatus result =
      mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, zx::time_monotonic(0), {0});
  ASSERT_TRUE(result.ok());
  RunLoopUntilIdle();
  EXPECT_EQ(callback1_calls, 1u);
  EXPECT_EQ(callback2_calls, 1u);

  // Remove the first callback.
  display_manager()->default_display()->RemoveVsyncCallback(id1);

  // Only the second callback should be called.
  result =
      mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, zx::time_monotonic(0), {0});
  ASSERT_TRUE(result.ok());
  RunLoopUntilIdle();
  EXPECT_EQ(callback1_calls, 1u);
  EXPECT_EQ(callback2_calls, 2u);

  // Remove the second callback.
  display_manager()->default_display()->RemoveVsyncCallback(id2);

  // No callbacks should be called.
  result =
      mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, zx::time_monotonic(0), {0});
  ASSERT_TRUE(result.ok());
  RunLoopUntilIdle();
  EXPECT_EQ(callback1_calls, 1u);
  EXPECT_EQ(callback2_calls, 2u);
}

TEST_F(DisplayManagerMockTest, HardwareVsyncEdgeCallbackOrderingAndLifecycle) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  const uint32_t kDisplayWidth = 1024;
  const uint32_t kDisplayHeight = 768;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  auto display =
      std::make_shared<Display>(kDisplayId, kDisplayWidth, kDisplayHeight, kMaxDisplayLayersCount);
  display_manager()->SetDefaultDisplayForTests(display);

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  std::vector<std::string> call_order;
  auto id1 = display->AddVsyncCallback([&](auto, auto) { call_order.push_back("vsync_1"); });
  auto id2 = display->AddVsyncCallback([&](auto, auto) { call_order.push_back("vsync_2"); });

  zx::time_monotonic observed_edge_timestamp(0);
  zx::time observed_last_vsync(0);
  zx::duration observed_interval(0);
  size_t edge_calls = 0;

  display->SetHardwareVsyncEdgeCallback([&](zx::time_monotonic timestamp) {
    ++edge_calls;
    observed_edge_timestamp = timestamp;
    observed_last_vsync = display->vsync_timing()->last_vsync_time();
    observed_interval = display->vsync_timing()->vsync_interval();
    call_order.push_back("hardware_edge");
  });
  // Register an additional `AddVsyncCallback()` listener AFTER `SetHardwareVsyncEdgeCallback()` to
  // verify ordering is independent of registration order.
  auto id3 = display->AddVsyncCallback([&](auto, auto) { call_order.push_back("vsync_3"); });

  // Send four VSyncs spaced 10ms apart (3 deltas of 10ms shift the 5-sample median interval from
  // the default 16.67ms to 10ms). On every tick, the hardware edge callback must run AFTER all
  // `AddVsyncCallback()` listeners and observe the updated `vsync_timing()`.
  constexpr zx::duration kInterval = zx::msec(10);
  for (int i = 1; i <= 4; ++i) {
    SCOPED_TRACE(i);
    call_order.clear();
    const zx::time_monotonic ts = zx::time_monotonic(0) + kInterval * i;
    fidl::OneWayStatus result =
        mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, ts, {0});
    ASSERT_TRUE(result.ok());
    RunLoopUntilIdle();

    EXPECT_EQ(edge_calls, static_cast<size_t>(i));
    EXPECT_EQ(observed_edge_timestamp, ts);
    EXPECT_EQ(observed_last_vsync, ts);
    ASSERT_EQ(call_order.size(), 4u);
    EXPECT_EQ(call_order.back(), "hardware_edge");
  }
  EXPECT_EQ(observed_interval, kInterval);

  // Clearing with `nullptr` stops delivery and allows registering a new listener.
  display->SetHardwareVsyncEdgeCallback(nullptr);
  {
    const zx::time_monotonic ts = zx::time_monotonic(0) + kInterval * 5;
    fidl::OneWayStatus result =
        mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, ts, {0});
    ASSERT_TRUE(result.ok());
    RunLoopUntilIdle();
    EXPECT_EQ(edge_calls, 4u);
  }

  size_t replacement_calls = 0;
  display->SetHardwareVsyncEdgeCallback([&](zx::time_monotonic timestamp) {
    ++replacement_calls;
    observed_edge_timestamp = timestamp;
  });
  {
    const zx::time_monotonic ts = zx::time_monotonic(0) + kInterval * 6;
    fidl::OneWayStatus result =
        mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, ts, {0});
    ASSERT_TRUE(result.ok());
    RunLoopUntilIdle();
    EXPECT_EQ(edge_calls, 4u);
    EXPECT_EQ(replacement_calls, 1u);
    EXPECT_EQ(observed_edge_timestamp, ts);
  }

  display->SetHardwareVsyncEdgeCallback(nullptr);
  display->RemoveVsyncCallback(id1);
  display->RemoveVsyncCallback(id2);
  display->RemoveVsyncCallback(id3);
}

TEST_F(DisplayManagerMockTest, SelectPreferredMode) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kPreferredMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kNonPreferredMode = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };
  std::vector<WireDisplayMode> modes = {
      kPreferredMode,
      kNonPreferredMode,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(RunLoopUntilIdle());

  const Display* default_display = display_manager()->default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kPreferredMode.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kPreferredMode.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kPreferredMode.refresh_rate_millihertz);
}

TEST_F(DisplayManagerMockTest, SelectPreferredModeWithVariableRefreshRate) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kPreferredMode = {
      .active_area = {.width = 1280, .height = 2856},
      .refresh_rate_millihertz = 117'794,
      .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
  };
  static const WireDisplayMode kNonPreferredMode = {
      .active_area = {.width = 1280, .height = 2856},
      .refresh_rate_millihertz = 60'000,
  };
  std::vector<WireDisplayMode> modes = {
      kPreferredMode,
      kNonPreferredMode,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  fidl::Arena arena;
  std::vector<fuchsia_hardware_display_types::wire::VrrConfig> mode_vrr_configs = {
      fuchsia_hardware_display_types::wire::VrrConfig::Builder(arena)
          .vsync_period(8'489'396)
          .min_frame_interval(8'489'396)
          .Build(),
      fuchsia_hardware_display_types::wire::VrrConfig{},
  };

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .mode_vrr_configs =
          fidl::VectorView<fuchsia_hardware_display_types::wire::VrrConfig>::FromExternal(
              mode_vrr_configs),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(RunLoopUntilIdle());

  Display* default_display = display_manager()->default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kPreferredMode.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kPreferredMode.active_area.height);
  EXPECT_EQ(default_display->mode().flags,
            fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate);
  EXPECT_EQ(default_display->mode().refresh_rate_millihertz,
            kPreferredMode.refresh_rate_millihertz);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kPreferredMode.refresh_rate_millihertz);
  EXPECT_EQ(default_display->vsync_period(), zx::nsec(8'489'396));
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(8'489'396));
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), zx::nsec(8'489'396));
  ASSERT_TRUE(default_display->vrr_config().has_value());
  EXPECT_EQ(default_display->vrr_config()->min_frame_interval(), 8'489'396);

  // VRR displays run in on-demand (`kOnDemand`) tick mode, so hardware VSync ticks remain
  // disabled on attach until a VsyncSource listener requests them.
  ASSERT_FALSE(default_display->vsync_ticks_requested());

  // Simulate VRR self-refresh skipping VSync events: an exact 4x (30fps) multiple normalizes back
  // to the 8,489,396 ns VSync period while the 500ms (> 16x) idle gap is ignored.
  ASSERT_TRUE(mock_display_coordinator.listener()
                  .sync()
                  ->OnVsync2(kDisplayId, zx::time_monotonic(10'000'000), {0})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(8'489'396));

  ASSERT_TRUE(mock_display_coordinator.listener()
                  .sync()
                  ->OnVsync2(kDisplayId, zx::time_monotonic(43'957'584), {0})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(8'489'396));

  ASSERT_TRUE(mock_display_coordinator.listener()
                  .sync()
                  ->OnVsync2(kDisplayId, zx::time_monotonic(543'957'584), {0})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), zx::time(543'957'584));
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(8'489'396));
}

TEST_F(DisplayManagerMockTest, VrrDisplayTracksDriftViaBoundedMultiplesAndMedianFiltersOutliers) {
  constexpr zx::duration kNominalVsyncPeriod = zx::nsec(5'000'000);
  const Display* default_display =
      BindVrrDisplay(/*refresh_rate_millihertz=*/120'000, kNominalVsyncPeriod, zx::msec(10));
  ASSERT_NE(default_display, nullptr);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), zx::msec(10));

  zx::time_monotonic t(10'000'000);
  SendVrrVsync(t);

  // Cold-start protection: `set_vsync_interval()` pre-seeds all 5 slots of the median window with
  // `kNominalVsyncPeriod`, so up to two transient in-band post-attach deltas cannot overwrite
  // `vsync_interval()`.
  AdvanceVrrVsync(t, zx::nsec(5'500'000), /*count=*/2);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);

  // Harmonic lock-in protection: sustained `T/2`-like (`2.6ms`) or `1.45*T` (`7.25ms`) outliers
  // cannot drag `vsync_interval()` onto `T/2` or `2*T` (which would wedge `1*T` ticks at `k == 0`).
  AdvanceVrrVsync(t, zx::usec(2'600), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);
  AdvanceVrrVsync(t, zx::usec(7'250), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);

  // Ambiguous high-`k` step protection: `8 * 5.35ms = 42.8ms` (`8.56 * 5ms`) would alias to
  // `k = 9 -> 4.756ms`, but is rejected by the `3/8 * reference_period` residual bound.
  AdvanceVrrVsync(t, zx::usec(42'800), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);

  // Fill all 5 slots of `MedianDurationPredictor` with the nominal 5ms period.
  AdvanceVrrVsync(t, kNominalVsyncPeriod, /*count=*/5);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);

  // Downward-drift step (-2% to `4,900,000 ns`) across `k = 16`, `k = 8`, and `k = 2` exercises
  // rounding `delta / reference_period == k - 1` up to `k`.
  constexpr zx::duration kDownwardStepPeriod = zx::nsec(4'900'000);
  for (const int64_t k : {int64_t{16}, int64_t{8}, int64_t{2}}) {
    AdvanceVrrVsync(t, kDownwardStepPeriod * k);
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDownwardStepPeriod);

  // Non-zero remainder rounding for `k = 16`: remainder `8 ns` rounds up by `1 ns`, while `7 ns`
  // rounds down.
  AdvanceVrrVsync(t, kDownwardStepPeriod * 16 + zx::nsec(8), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(4'900'001));
  AdvanceVrrVsync(t, kDownwardStepPeriod * 16 + zx::nsec(7), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDownwardStepPeriod);

  // Return all 5 slots to the nominal 5ms period before testing upward drift steps.
  AdvanceVrrVsync(t, kNominalVsyncPeriod, /*count=*/5);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalVsyncPeriod);

  // Step +2% (`5,100,000 ns`) across `k = 16`, `k = 8`, and `k = 2`. All three multiples must be
  // accepted without aliasing or dropping for the 5-sample median to flip from 5.0ms to 5.1ms.
  constexpr zx::duration kStep1Period = zx::nsec(5'100'000);
  for (const int64_t k : {int64_t{16}, int64_t{8}, int64_t{2}}) {
    AdvanceVrrVsync(t, kStep1Period * k);
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kStep1Period);

  // Track +10% (`5,500,000 ns`), then step to +12% (`5,600,000 ns`) across `k = 16`, `k = 8`, and
  // `k = 2`. Because `k` is computed against the tracked `vsync_interval()` (`5.5ms`) rather than
  // static `vsync_period_` (`5.0ms`), `k = 16` (`89.6ms`) is not dropped and `k = 8` (`44.8ms`)
  // does not alias to `k = 9`.
  constexpr zx::duration kStep2Period = zx::nsec(5'500'000);
  AdvanceVrrVsync(t, kStep2Period * 2, /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kStep2Period);
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), zx::msec(11));

  constexpr zx::duration kShiftedVsyncPeriod = zx::nsec(5'600'000);
  for (const int64_t k : {int64_t{16}, int64_t{8}, int64_t{2}}) {
    AdvanceVrrVsync(t, kShiftedVsyncPeriod * k);
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kShiftedVsyncPeriod);
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), zx::nsec(11'200'000));

  // A single 12ms interval (`12ms / 2 = 6ms`) outlier followed by a normal sample is filtered out
  // by the 5-sample median window.
  AdvanceVrrVsync(t, zx::msec(12));
  AdvanceVrrVsync(t, kShiftedVsyncPeriod);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kShiftedVsyncPeriod);

  // Sustained 12ms (`k = 2 -> 6ms`) intervals are tracked once they become the median.
  AdvanceVrrVsync(t, zx::msec(12), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));

  // Sustained `delta / reference_period` gaps that round up from `16` to `k == 17` (`101ms` at
  // `6ms` reference -> residual `1ms`, normalized `5,941,176 ns` within +/-20%) are rejected by
  // `VrrVsyncEstimator::kMaxHarmonicMultiple`.
  AdvanceVrrVsync(t, zx::msec(101), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));

  // Sustained long self-refresh sleep gaps (`k = 100 > 16`, normalized `5,990,000 ns` within
  // +/-20%) are ignored so `vsync_interval()` stays at 6ms while `last_vsync_time()` advances.
  AdvanceVrrVsync(t, zx::msec(6) * 100 - zx::msec(1), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), t);

  // Zero, negative, sub-half-period (`k == 0`), and out-of-band (+/-20% of nominal `[4ms, 6ms]`)
  // deltas are ignored without dividing by zero or polluting `vsync_interval()`.
  SendVrrVsync(t);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
  AdvanceVrrVsync(t, -zx::msec(1));
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
  AdvanceVrrVsync(t, zx::msec(2), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
  // Both `6.2ms` (residual `0.2ms <= 2.25ms`) and `3.8ms` (residual `2.2ms <= 2.25ms`) pass the
  // residual check and exercise the `+20%` (`6ms`) and `-20%` (`4ms`) nominal bounds directly.
  AdvanceVrrVsync(t, zx::usec(6'200), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
  AdvanceVrrVsync(t, zx::usec(3'800), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::msec(6));
}

TEST_F(DisplayManagerMockTest, Vrr240HzDisplayTracksDownwardDriftWithoutClamping) {
  // 240Hz TE period (`4,166,666 ns`) is faster than the legacy fixed-rate 240Hz floor
  // (`4,167,000 ns`). Downward drift below nominal must still be tracked without clamping.
  constexpr zx::duration kNominal240HzPeriod = zx::nsec(4'166'666);
  const Display* default_display = BindVrrDisplay(
      /*refresh_rate_millihertz=*/120'000, kNominal240HzPeriod, zx::nsec(8'333'332));
  ASSERT_NE(default_display, nullptr);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominal240HzPeriod);

  zx::time_monotonic t(10'000'000);
  SendVrrVsync(t);

  constexpr zx::duration kFaster240HzPeriod = zx::nsec(4'100'000);
  for (const int64_t k : {int64_t{16}, int64_t{8}, int64_t{2}}) {
    AdvanceVrrVsync(t, kFaster240HzPeriod * k);
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kFaster240HzPeriod);

  // Out-of-band fast glitches (< 80% of nominal) are ignored.
  AdvanceVrrVsync(t, zx::nsec(3'000'000), /*count=*/3);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kFaster240HzPeriod);
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), kFaster240HzPeriod * 2);
}

TEST_F(DisplayManagerMockTest, VrrOmittedMinFrameIntervalUsesNominalRefreshPeriodMultiple) {
  // Omit `VrrConfig.min_frame_interval` on a 120Hz mode with a rounded-up 240Hz TE period
  // (`4,166,667 ns`): `Display` falls back to `NominalRefreshPeriod(mode)` (`8,333,333 ns`) and
  // rounds half-up to `2x` (`1.9999998`, whereas truncation would disable VRR enforcement at `1x`).
  constexpr zx::duration kNominal240HzPeriod = zx::nsec(4'166'667);
  const Display* default_display =
      BindVrrDisplay(/*refresh_rate_millihertz=*/120'000, kNominal240HzPeriod);
  ASSERT_NE(default_display, nullptr);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominal240HzPeriod);
  EXPECT_EQ(default_display->vsync_timing()->min_frame_interval(), kNominal240HzPeriod * 2);
}

TEST_F(DisplayManagerMockTest, VrrDisplayWithUnsetPeriodSkipsEmpiricalCalibration) {
  const Display* default_display =
      BindVrrDisplay(/*refresh_rate_millihertz=*/0, zx::duration(0), zx::duration(0));
  ASSERT_NE(default_display, nullptr);
  const zx::duration initial_interval = default_display->vsync_timing()->vsync_interval();

  zx::time_monotonic t(10'000'000);
  SendVrrVsync(t);
  AdvanceVrrVsync(t, zx::msec(15), /*count=*/5);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), initial_interval);
}

TEST_F(DisplayManagerMockTest, FixedRateDisplaySmoothsEmpiricalVsyncIntervals) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kFixed60HzMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  std::vector<WireDisplayMode> modes = {kFixed60HzMode};
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();
  EXPECT_TRUE(RunLoopUntilIdle());

  const Display* default_display = display_manager()->default_display();
  ASSERT_NE(default_display, nullptr);
  EXPECT_FALSE(default_display->vrr_config().has_value());
  // Seeded from the mode's nominal 60Hz period before any VSync arrives.
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(16'666'666));

  // In default Scenic-Scheduled (`kContinuous`) mode, attach opts into split mode with
  // `SetVsyncEnabled(true)`.
  EXPECT_THAT(mock_display_coordinator.set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(kDisplayId.value, true)));

  // First VSync establishes `last_vsync_time` without treating `timestamp - 0` as an interval.
  zx::time_monotonic t(10'000'000);
  ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), zx::nsec(16'666'666));

  // Simulate an uncalibrated fixed-rate or emulator display whose runtime VSync ticks at 16.98ms
  // with a single +3ms / -3ms IRQ jitter pair.
  constexpr zx::duration kEmpiricalPeriod = zx::nsec(16'980'000);
  for (int i = 0; i < 3; ++i) {
    t += kEmpiricalPeriod;
    ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
    EXPECT_TRUE(RunLoopUntilIdle());
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kEmpiricalPeriod);

  t += kEmpiricalPeriod + zx::msec(3);
  ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  t += kEmpiricalPeriod - zx::msec(3);
  ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kEmpiricalPeriod);
}

TEST_F(DisplayManagerMockTest, FixedRateDisplayTracksPeriodOutsideVrrNominalBounds) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kFixed60HzMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  std::vector<WireDisplayMode> modes = {kFixed60HzMode};
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();
  EXPECT_TRUE(RunLoopUntilIdle());

  const Display* default_display = display_manager()->default_display();
  ASSERT_NE(default_display, nullptr);
  EXPECT_FALSE(default_display->vrr_config().has_value());

  // 25ms (+50% above 60Hz nominal) is outside VRR's +/-20% nominal band; fixed-rate displays
  // (e.g. emulators or uncalibrated panels) must still track it via `FixedRateVsyncEstimator`.
  zx::time_monotonic t(10'000'000);
  ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  constexpr zx::duration kUncalibratedPeriod = zx::msec(25);
  for (int i = 0; i < 3; ++i) {
    t += kUncalibratedPeriod;
    ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
    EXPECT_TRUE(RunLoopUntilIdle());
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kUncalibratedPeriod);
}

TEST_F(DisplayManagerMockTest, FixedRateInitialInBandVsyncDoesNotInjectZeroBasedSample) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kFixed60HzMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  std::vector<WireDisplayMode> modes = {kFixed60HzMode};
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  mock_display_coordinator.SendOnDisplayChangedRequest();
  EXPECT_TRUE(RunLoopUntilIdle());

  const Display* default_display = display_manager()->default_display();
  ASSERT_NE(default_display, nullptr);
  constexpr zx::duration kNominal60Hz = zx::nsec(16'666'666);
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), zx::time(0));
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominal60Hz);

  // An early-boot initial timestamp of 20ms is in-band for `FixedRateVsyncEstimator`. With the
  // `last_vsync_time() > 0` guard in `Display::OnVsync()`, the first VSync only sets the baseline,
  // so two subsequent 20ms deltas leave the 5-slot median at nominal (whereas a missing guard
  // would inject `20ms - 0` as a 3rd sample and flip the median to 20ms).
  constexpr zx::duration kEmpiricalPeriod = zx::msec(20);
  zx::time_monotonic t = zx::time_monotonic(0) + kEmpiricalPeriod;
  for (int i = 0; i < 3; ++i) {
    ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
    EXPECT_TRUE(RunLoopUntilIdle());
    t += kEmpiricalPeriod;
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominal60Hz);

  // The 3rd real delta flips the 5-slot median to 20ms.
  ASSERT_TRUE(mock_display_coordinator.listener().sync()->OnVsync2(kDisplayId, t, {0}).ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kEmpiricalPeriod);
}

TEST_F(DisplayManagerMockTest, VrrInitialInBandVsyncDoesNotInjectZeroBasedSample) {
  constexpr zx::duration kNominalTe = zx::msec(4);
  const Display* default_display =
      BindVrrDisplay(/*refresh_rate_millihertz=*/120'000, kNominalTe, zx::msec(8));
  ASSERT_NE(default_display, nullptr);
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), zx::time(0));
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalTe);

  // An early-boot initial timestamp of 4.4ms is within +/-20% of 4ms nominal. With the
  // `last_vsync_time() > 0` guard, the first VSync plus two 4.4ms deltas yield only 2 samples and
  // keep the 5-slot median at nominal.
  constexpr zx::duration kDriftedTe = zx::usec(4'400);
  zx::time_monotonic t = zx::time_monotonic(0) + kDriftedTe;
  SendVrrVsync(t);
  AdvanceVrrVsync(t, kDriftedTe, /*count=*/2);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kNominalTe);

  // The 3rd real delta flips the 5-slot median to 4.4ms.
  AdvanceVrrVsync(t, kDriftedTe);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDriftedTe);
}

TEST(DisplayManager, ICanHazDisplayMode) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kPreferredMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kNonPreferredButSelectedMode = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };

  std::vector<WireDisplayMode> modes = {
      kPreferredMode,
      kNonPreferredButSelectedMode,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  async::TestLoop loop;
  async_set_default_dispatcher(loop.dispatcher());

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  DisplayManager display_manager(/*i_can_haz_display_id=*/std::nullopt,
                                 /*display_mode_index_override=*/std::make_optional(1),
                                 DisplayModeConstraints{}, inspect::Node(),
                                 /*display_available_cb=*/[]() {});
  display_manager.BindDefaultDisplayCoordinator(loop.dispatcher(), std::move(coordinator_client),
                                                std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(loop.RunUntilIdle());

  const Display* default_display = display_manager.default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kNonPreferredButSelectedMode.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kNonPreferredButSelectedMode.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kNonPreferredButSelectedMode.refresh_rate_millihertz);
}

TEST(DisplayManager, DisplayModeConstraintsHorizontalResolution) {
  static const DisplayModeConstraints kDisplayModeConstraints = {
      .width_px_range = utils::RangeInclusive(700, 900),
  };

  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kModeNotSatisfyingConstraints = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kModeSatisfyingConstraints = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };
  std::vector<WireDisplayMode> modes = {
      kModeNotSatisfyingConstraints,
      kModeSatisfyingConstraints,
  };
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kR8G8B8A8;

  async::TestLoop loop;
  async_set_default_dispatcher(loop.dispatcher());

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  DisplayManager display_manager(/*i_can_haz_display_id=*/std::nullopt,
                                 /*display_mode_index_override=*/std::nullopt,
                                 kDisplayModeConstraints, inspect::Node(),
                                 /*display_available_cb=*/[]() {});
  display_manager.BindDefaultDisplayCoordinator(loop.dispatcher(), std::move(coordinator_client),
                                                std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(loop.RunUntilIdle());

  const Display* default_display = display_manager.default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kModeSatisfyingConstraints.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kModeSatisfyingConstraints.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kModeSatisfyingConstraints.refresh_rate_millihertz);
}

TEST(DisplayManager, DisplayModeConstraintsVerticalResolution) {
  static const DisplayModeConstraints kDisplayModeConstraints = {
      .height_px_range = utils::RangeInclusive(500, 700),
  };

  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kModeNotSatisfyingConstraints = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kModeSatisfyingConstraints = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };
  std::vector<WireDisplayMode> modes = {
      kModeNotSatisfyingConstraints,
      kModeSatisfyingConstraints,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  async::TestLoop loop;
  async_set_default_dispatcher(loop.dispatcher());

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  DisplayManager display_manager(/*i_can_haz_display_id=*/std::nullopt,
                                 /*display_mode_index_override=*/std::nullopt,
                                 kDisplayModeConstraints, inspect::Node(),
                                 /*display_available_cb=*/[]() {});
  display_manager.BindDefaultDisplayCoordinator(loop.dispatcher(), std::move(coordinator_client),
                                                std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(loop.RunUntilIdle());

  const Display* default_display = display_manager.default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kModeSatisfyingConstraints.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kModeSatisfyingConstraints.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kModeSatisfyingConstraints.refresh_rate_millihertz);
}

TEST(DisplayManager, DisplayModeConstraintsRefreshRateLimit) {
  static const DisplayModeConstraints kDisplayModeConstraints = {
      .refresh_rate_millihertz_range = utils::RangeInclusive(20'000, 50'000),
  };

  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kModeNotSatisfyingConstraints = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kModeSatisfyingConstraints = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };
  std::vector<WireDisplayMode> modes = {
      kModeNotSatisfyingConstraints,
      kModeSatisfyingConstraints,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  async::TestLoop loop;
  async_set_default_dispatcher(loop.dispatcher());

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  DisplayManager display_manager(/*i_can_haz_display_id=*/std::nullopt,
                                 /*display_mode_index_override=*/std::nullopt,
                                 kDisplayModeConstraints, inspect::Node(),
                                 /*display_available_cb=*/[]() {});
  display_manager.BindDefaultDisplayCoordinator(loop.dispatcher(), std::move(coordinator_client),
                                                std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(loop.RunUntilIdle());

  const Display* default_display = display_manager.default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kModeSatisfyingConstraints.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kModeSatisfyingConstraints.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kModeSatisfyingConstraints.refresh_rate_millihertz);
}

TEST(DisplayManager, DisplayModeConstraintsOverriddenByModeIndex) {
  static const DisplayModeConstraints kDisplayModeConstraints = {
      .width_px_range = utils::RangeInclusive(700, 900),
  };

  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kModeNotSatisfyingConstraints = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  static const WireDisplayMode kModeSatisfyingConstraints = {
      .active_area = {.width = 800, .height = 600},
      .refresh_rate_millihertz = 30'000,
  };
  static const WireDisplayMode kModeOverridden = {
      .active_area = {.width = 1280, .height = 960},
      .refresh_rate_millihertz = 30'000,
  };
  std::vector<WireDisplayMode> modes = {
      kModeNotSatisfyingConstraints,
      kModeSatisfyingConstraints,
      kModeOverridden,
  };
  auto pixel_format = fuchsia_images2::PixelFormat::kR8G8B8A8;

  async::TestLoop loop;
  async_set_default_dispatcher(loop.dispatcher());

  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  DisplayManager display_manager(/*i_can_haz_display_id=*/std::nullopt,
                                 /*display_mode_index_override=*/std::make_optional(2),
                                 kDisplayModeConstraints, inspect::Node(),
                                 /*display_available_cb=*/[]() {});
  display_manager.BindDefaultDisplayCoordinator(loop.dispatcher(), std::move(coordinator_client),
                                                std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();

  EXPECT_TRUE(loop.RunUntilIdle());

  const Display* default_display = display_manager.default_display();
  ASSERT_TRUE(default_display != nullptr);

  EXPECT_EQ(default_display->width_in_px(), kModeOverridden.active_area.width);
  EXPECT_EQ(default_display->height_in_px(), kModeOverridden.active_area.height);
  EXPECT_EQ(default_display->maximum_refresh_rate_in_millihertz(),
            kModeOverridden.refresh_rate_millihertz);
}

bool IsSignalled(const zx::event& event, InputOwnershipSignal signal) {
  return utils::IsEventSignalled(event, static_cast<uint32_t>(signal));
}

void ExpectOwnershipSignals(const zx::event& event, InputOwnershipSignal expected) {
  EXPECT_EQ(IsSignalled(event, InputOwnershipSignal::kDisplayUnowned),
            static_cast<bool>(expected & InputOwnershipSignal::kDisplayUnowned));
  EXPECT_EQ(IsSignalled(event, InputOwnershipSignal::kDisplayPlatformOwned),
            static_cast<bool>(expected & InputOwnershipSignal::kDisplayPlatformOwned));
  EXPECT_EQ(IsSignalled(event, InputOwnershipSignal::kInputClientOwned),
            static_cast<bool>(expected & InputOwnershipSignal::kInputClientOwned));
  EXPECT_EQ(IsSignalled(event, InputOwnershipSignal::kInputPlatformOwned),
            static_cast<bool>(expected & InputOwnershipSignal::kInputPlatformOwned));
}

TEST_F(DisplayManagerMockTest, InitialOwnershipSignals) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  Display test_display(kDisplayId, 1024, 768, kMaxDisplayLayersCount);

  // `ownership_event` should be initialized with `DISPLAY_UNOWNED | INPUT_PLATFORM_OWNED`.
  ExpectOwnershipSignals(
      test_display.ownership_event(),
      InputOwnershipSignal::kDisplayUnowned | InputOwnershipSignal::kInputPlatformOwned);
}

TEST_F(DisplayManagerMockTest, ClientOwnershipChangeUpdatesDisplaySignals) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  display_manager()->SetDefaultDisplayForTests(
      std::make_shared<Display>(kDisplayId, 1024, 768, kMaxDisplayLayersCount));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  // Initial state before ownership is granted.
  ExpectOwnershipSignals(
      display()->ownership_event(),
      InputOwnershipSignal::kDisplayUnowned | InputOwnershipSignal::kInputPlatformOwned);

  // Grant display ownership.
  fidl::OneWayStatus result =
      mock_display_coordinator.listener().sync()->OnClientOwnershipChange(true);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // `DISPLAY_UNOWNED` cleared, `DISPLAY_PLATFORM_OWNED` set, `INPUT_PLATFORM_OWNED` preserved.
  ExpectOwnershipSignals(
      display()->ownership_event(),
      InputOwnershipSignal::kDisplayPlatformOwned | InputOwnershipSignal::kInputPlatformOwned);

  // Revoke display ownership (e.g. switch to Virtcon).
  result = mock_display_coordinator.listener().sync()->OnClientOwnershipChange(false);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // `DISPLAY_PLATFORM_OWNED` cleared, `DISPLAY_UNOWNED` set, `INPUT_PLATFORM_OWNED` preserved.
  ExpectOwnershipSignals(
      display()->ownership_event(),
      InputOwnershipSignal::kDisplayUnowned | InputOwnershipSignal::kInputPlatformOwned);
}

TEST_F(DisplayManagerMockTest, ClientOwnershipChangePreservesClientInputOwnershipBits) {
  const display::WireDisplayId kDisplayId = {.value = 1};
  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  display_manager()->SetDefaultDisplayForTests(
      std::make_shared<Display>(kDisplayId, 1024, 768, kMaxDisplayLayersCount));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  // Grant display ownership.
  fidl::OneWayStatus result =
      mock_display_coordinator.listener().sync()->OnClientOwnershipChange(true);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  ExpectOwnershipSignals(
      display()->ownership_event(),
      InputOwnershipSignal::kDisplayPlatformOwned | InputOwnershipSignal::kInputPlatformOwned);

  // Simulate `ViewTree` transferring input ownership to client (assert `INPUT_CLIENT_OWNED`, clear
  // `INPUT_PLATFORM_OWNED`).
  display()->ownership_event().signal(
      static_cast<uint32_t>(InputOwnershipSignal::kInputPlatformOwned),
      static_cast<uint32_t>(InputOwnershipSignal::kInputClientOwned));

  ExpectOwnershipSignals(display()->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                           InputOwnershipSignal::kInputClientOwned);

  // Lost display ownership to Virtcon.
  result = mock_display_coordinator.listener().sync()->OnClientOwnershipChange(false);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // `DISPLAY_UNOWNED` set, `DISPLAY_PLATFORM_OWNED` cleared.
  // Crucially, `INPUT_CLIENT_OWNED` (ZX_USER_SIGNAL_3) must be preserved!
  ExpectOwnershipSignals(display()->ownership_event(), InputOwnershipSignal::kDisplayUnowned |
                                                           InputOwnershipSignal::kInputClientOwned);

  // Regain display ownership from Virtcon.
  result = mock_display_coordinator.listener().sync()->OnClientOwnershipChange(true);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // `DISPLAY_PLATFORM_OWNED` restored, `INPUT_CLIENT_OWNED` still preserved (auto-resumed direct
  // input).
  ExpectOwnershipSignals(display()->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                           InputOwnershipSignal::kInputClientOwned);
}

TEST_F(DisplayManagerMockTest, DisplayAddedAfterOwnershipAlreadyAcquired) {
  static const display::WireDisplayId kDisplayId = {.value = 1};
  static const WireDisplayMode kMode = {
      .active_area = {.width = 1024, .height = 768},
      .refresh_rate_millihertz = 60'000,
  };
  std::vector<WireDisplayMode> modes = {kMode};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kR8G8B8A8;
  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(modes),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 120,
      .vertical_size_mm = 100,
      .using_fallback_size = false,
      .max_layer_count = kMaxDisplayLayersCount,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));

  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  // Gain ownership before any display is added.
  fidl::OneWayStatus result =
      mock_display_coordinator.listener().sync()->OnClientOwnershipChange(true);
  ASSERT_TRUE(result.ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(display_manager()->default_display(), nullptr);

  // Now display is added.
  mock_display_coordinator.SendOnDisplayChangedRequest();
  EXPECT_TRUE(RunLoopUntilIdle());

  // Default display should now exist and reflect that ownership was already granted.
  const Display* default_display = display_manager()->default_display();
  ASSERT_NE(default_display, nullptr);
  ExpectOwnershipSignals(
      default_display->ownership_event(),
      InputOwnershipSignal::kDisplayPlatformOwned | InputOwnershipSignal::kInputPlatformOwned);
}

TEST_F(DisplayManagerMockTest, MultiDisplayAddVsyncAndRemove) {
  size_t display_available_calls = 0;
  std::vector<DisplayId> added_ids;
  std::vector<DisplayId> removed_ids;

  auto manager = std::make_unique<DisplayManager>(
      /*i_can_haz_display_id=*/std::nullopt,
      /*display_mode_index_override=*/std::nullopt,
      /*display_mode_constraints=*/DisplayModeConstraints{}, inspect::Node(),
      [&display_available_calls]() { ++display_available_calls; },
      CoordinatorProxy::CheckConfigHeuristics{.enable_heuristics = false},
      /*enable_multi_display=*/true);

  manager->SetDisplayAddedCallback(
      [&added_ids](Display& d) { added_ids.push_back(d.display_id()); });
  manager->SetDisplayRemovedCallback([&removed_ids](DisplayId id) { removed_ids.push_back(id); });

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  manager->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                         std::move(listener_server));

  MockDisplayCoordinator mock_coordinator(WireDisplayInfo{});
  mock_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  WireDisplayMode mode1 = {
      .active_area = {.width = 1080, .height = 2342},
      .refresh_rate_millihertz = 120'000,
  };
  WireDisplayMode mode2 = {
      .active_area = {.width = 2152, .height = 2076},
      .refresh_rate_millihertz = 60'000,
  };
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo infos[2] = {
      {
          .id = {.value = 1},
          .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&mode1, 1),
          .pixel_format =
              fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
          .manufacturer_name = "mfr",
          .monitor_name = "outer",
          .monitor_serial = "0001",
          .horizontal_size_mm = 70,
          .vertical_size_mm = 150,
          .max_layer_count = 4,
      },
      {
          .id = {.value = 2},
          .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&mode2, 1),
          .pixel_format =
              fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
          .manufacturer_name = "mfr",
          .monitor_name = "inner",
          .monitor_serial = "0002",
          .horizontal_size_mm = 140,
          .vertical_size_mm = 135,
          .max_layer_count = 4,
      },
  };

  ASSERT_TRUE(mock_coordinator.listener()
                  .sync()
                  ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(infos, 2), {})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_EQ(display_available_calls, 1u);
  EXPECT_THAT(added_ids, testing::ElementsAre(DisplayId(1), DisplayId(2)));
  ASSERT_EQ(manager->displays().size(), 2u);
  ASSERT_NE(manager->default_display(), nullptr);
  EXPECT_EQ(manager->default_display()->display_id(), DisplayId(1));

  auto d1 = manager->GetDisplay(DisplayId(1));
  auto d2 = manager->GetDisplay(DisplayId(2));
  ASSERT_NE(d1, nullptr);
  ASSERT_NE(d2, nullptr);
  EXPECT_EQ(d1->width_in_px(), 1080u);
  EXPECT_EQ(d2->width_in_px(), 2152u);

  // VSync and config-latch events route independently to each display.
  size_t d1_vsyncs = 0;
  size_t d2_vsyncs = 0;
  size_t d1_latches = 0;
  size_t d2_latches = 0;
  d1->AddVsyncCallback([&d1_vsyncs](auto, auto) { ++d1_vsyncs; });
  d2->AddVsyncCallback([&d2_vsyncs](auto, auto) { ++d2_vsyncs; });
  d1->AddConfigLatchedCallback([&d1_latches](auto, auto, auto) { ++d1_latches; });
  d2->AddConfigLatchedCallback([&d2_latches](auto, auto, auto) { ++d2_latches; });

  ASSERT_TRUE(
      mock_coordinator.listener().sync()->OnVsync2({.value = 1}, zx::time_monotonic(10), {0}).ok());
  ASSERT_TRUE(mock_coordinator.listener()
                  .sync()
                  ->OnConfigLatched({.value = 1}, zx::time_monotonic(10), {1u})
                  .ok());
  ASSERT_TRUE(
      mock_coordinator.listener().sync()->OnVsync2({.value = 2}, zx::time_monotonic(20), {0}).ok());
  ASSERT_TRUE(
      mock_coordinator.listener().sync()->OnVsync2({.value = 2}, zx::time_monotonic(30), {0}).ok());
  ASSERT_TRUE(mock_coordinator.listener()
                  .sync()
                  ->OnConfigLatched({.value = 2}, zx::time_monotonic(30), {3u})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_EQ(d1_vsyncs, 1u);
  EXPECT_EQ(d2_vsyncs, 2u);
  EXPECT_EQ(d1_latches, 1u);
  EXPECT_EQ(d2_latches, 1u);

  // Removing display 1 promotes display 2 to default without crashing.
  WireDisplayId remove_id = {.value = 1};
  ASSERT_TRUE(
      mock_coordinator.listener()
          .sync()
          ->OnDisplaysChanged({}, fidl::VectorView<WireDisplayId>::FromExternal(&remove_id, 1))
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_THAT(removed_ids, testing::ElementsAre(DisplayId(1)));
  EXPECT_EQ(manager->GetDisplay(DisplayId(1)), nullptr);
  ASSERT_NE(manager->default_display(), nullptr);
  EXPECT_EQ(manager->default_display()->display_id(), DisplayId(2));
}

namespace {

WireDisplayInfo MakeTestDisplayInfo(uint64_t id, WireDisplayMode* mode,
                                    fuchsia_images2::wire::PixelFormat* pixel_format) {
  return WireDisplayInfo{
      .id = {.value = id},
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(mode, 1),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(pixel_format, 1),
      .manufacturer_name = "mfr",
      .monitor_name = "panel",
      .monitor_serial = "0001",
      .horizontal_size_mm = 70,
      .vertical_size_mm = 150,
      .max_layer_count = 4,
  };
}

std::pair<std::unique_ptr<DisplayManager>, std::unique_ptr<MockDisplayCoordinator>>
MakeBoundDisplayManager(async_dispatcher_t* dispatcher, bool enable_multi_display,
                        size_t* display_available_calls) {
  auto manager = std::make_unique<DisplayManager>(
      /*i_can_haz_display_id=*/std::nullopt,
      /*display_mode_index_override=*/std::nullopt,
      /*display_mode_constraints=*/DisplayModeConstraints{}, inspect::Node(),
      [display_available_calls]() {
        if (display_available_calls) {
          ++(*display_available_calls);
        }
      },
      CoordinatorProxy::CheckConfigHeuristics{.enable_heuristics = false}, enable_multi_display);

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  manager->BindDefaultDisplayCoordinator(dispatcher, std::move(coordinator_client),
                                         std::move(listener_server));

  auto mock_coordinator = std::make_unique<MockDisplayCoordinator>(WireDisplayInfo{});
  mock_coordinator->Bind(std::move(coordinator_server), std::move(listener_client));
  return {std::move(manager), std::move(mock_coordinator)};
}

}  // namespace

TEST_F(DisplayManagerMockTest, MultiDisplayCallbackReplayAndClear) {
  size_t available_calls = 0;
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/true, &available_calls);

  WireDisplayMode mode = {.active_area = {.width = 1080, .height = 2342},
                          .refresh_rate_millihertz = 60'000};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo infos[2] = {MakeTestDisplayInfo(5, &mode, &pixel_format),
                              MakeTestDisplayInfo(2, &mode, &pixel_format)};

  ASSERT_TRUE(mock_coordinator->listener()
                  .sync()
                  ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(infos, 2), {})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // SetDisplayAddedCallback replays existing displays in DisplayId order.
  std::vector<DisplayId> replayed;
  manager->SetDisplayAddedCallback([&replayed](Display& d) { replayed.push_back(d.display_id()); });
  EXPECT_THAT(replayed, testing::ElementsAre(DisplayId(2), DisplayId(5)));

  // Clearing the callback with nullptr must not crash.
  manager->SetDisplayAddedCallback(nullptr);
}

TEST_F(DisplayManagerMockTest, SingleDisplayModeIgnoresSecondaryAddAndRemove) {
  size_t available_calls = 0;
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/false, &available_calls);

  std::vector<DisplayId> added_ids;
  std::vector<DisplayId> removed_ids;
  manager->SetDisplayAddedCallback(
      [&added_ids](Display& d) { added_ids.push_back(d.display_id()); });
  manager->SetDisplayRemovedCallback([&removed_ids](DisplayId id) { removed_ids.push_back(id); });

  WireDisplayMode mode = {.active_area = {.width = 1080, .height = 2342},
                          .refresh_rate_millihertz = 60'000};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo infos[2] = {MakeTestDisplayInfo(1, &mode, &pixel_format),
                              MakeTestDisplayInfo(2, &mode, &pixel_format)};

  ASSERT_TRUE(mock_coordinator->listener()
                  .sync()
                  ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(infos, 2), {})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_EQ(manager->displays().size(), 1u);
  EXPECT_NE(manager->GetDisplay(DisplayId(1)), nullptr);
  EXPECT_EQ(manager->GetDisplay(DisplayId(2)), nullptr);
  EXPECT_THAT(added_ids, testing::ElementsAre(DisplayId(1)));

  WireDisplayId remove_id = {.value = 2};
  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged({}, fidl::VectorView<WireDisplayId>::FromExternal(&remove_id, 1))
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(removed_ids.empty());
  EXPECT_EQ(manager->displays().size(), 1u);
}

TEST_F(DisplayManagerMockTest, MultiDisplayDuplicateAddIsNoOp) {
  size_t available_calls = 0;
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/true, &available_calls);

  std::vector<DisplayId> added_ids;
  manager->SetDisplayAddedCallback(
      [&added_ids](Display& d) { added_ids.push_back(d.display_id()); });

  WireDisplayMode mode = {.active_area = {.width = 1080, .height = 2342},
                          .refresh_rate_millihertz = 60'000};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo info1 = MakeTestDisplayInfo(1, &mode, &pixel_format);

  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(&info1, 1), {})
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  auto original_ptr = manager->GetDisplay(DisplayId(1));
  ASSERT_NE(original_ptr, nullptr);

  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(&info1, 1), {})
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_THAT(added_ids, testing::ElementsAre(DisplayId(1)));
  EXPECT_EQ(manager->GetDisplay(DisplayId(1)), original_ptr);
}

TEST_F(DisplayManagerMockTest, MultiDisplayOwnershipSignalingAndPreOwnedSecondary) {
  size_t available_calls = 0;
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/true, &available_calls);

  WireDisplayMode mode = {.active_area = {.width = 1080, .height = 2342},
                          .refresh_rate_millihertz = 60'000};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo info1 = MakeTestDisplayInfo(1, &mode, &pixel_format);
  WireDisplayInfo info2 = MakeTestDisplayInfo(2, &mode, &pixel_format);

  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(&info1, 1), {})
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  // Gain ownership while only display 1 exists, then add display 2.
  ASSERT_TRUE(mock_coordinator->listener().sync()->OnClientOwnershipChange(true).ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(&info2, 1), {})
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  auto d1 = manager->GetDisplay(DisplayId(1));
  auto d2 = manager->GetDisplay(DisplayId(2));
  ASSERT_NE(d1, nullptr);
  ASSERT_NE(d2, nullptr);

  // Set client input ownership on d2 and verify toggling display ownership preserves input bits.
  ASSERT_EQ(
      d2->ownership_event().signal(static_cast<uint32_t>(InputOwnershipSignal::kInputPlatformOwned),
                                   static_cast<uint32_t>(InputOwnershipSignal::kInputClientOwned)),
      ZX_OK);

  ExpectOwnershipSignals(d1->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                    InputOwnershipSignal::kInputPlatformOwned);
  ExpectOwnershipSignals(d2->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                    InputOwnershipSignal::kInputClientOwned);

  ASSERT_TRUE(mock_coordinator->listener().sync()->OnClientOwnershipChange(false).ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  ExpectOwnershipSignals(d1->ownership_event(), InputOwnershipSignal::kDisplayUnowned |
                                                    InputOwnershipSignal::kInputPlatformOwned);
  ExpectOwnershipSignals(d2->ownership_event(), InputOwnershipSignal::kDisplayUnowned |
                                                    InputOwnershipSignal::kInputClientOwned);

  ASSERT_TRUE(mock_coordinator->listener().sync()->OnClientOwnershipChange(true).ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  ExpectOwnershipSignals(d1->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                    InputOwnershipSignal::kInputPlatformOwned);
  ExpectOwnershipSignals(d2->ownership_event(), InputOwnershipSignal::kDisplayPlatformOwned |
                                                    InputOwnershipSignal::kInputClientOwned);
}

TEST_F(DisplayManagerMockTest, MultiDisplayRemovalEdgeCasesAndStaleVsync) {
  size_t available_calls = 0;
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/true, &available_calls);

  std::vector<DisplayId> removed_ids;
  manager->SetDisplayRemovedCallback([&removed_ids](DisplayId id) { removed_ids.push_back(id); });

  WireDisplayMode mode = {.active_area = {.width = 1080, .height = 2342},
                          .refresh_rate_millihertz = 60'000};
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo infos[3] = {MakeTestDisplayInfo(2, &mode, &pixel_format),
                              MakeTestDisplayInfo(1, &mode, &pixel_format),
                              MakeTestDisplayInfo(3, &mode, &pixel_format)};

  ASSERT_TRUE(mock_coordinator->listener()
                  .sync()
                  ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(infos, 3), {})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(available_calls, 1u);
  ASSERT_NE(manager->default_display(), nullptr);
  EXPECT_EQ(manager->default_display()->display_id(), DisplayId(2));

  // Unknown-ID removal is a no-op.
  WireDisplayId unknown_id = {.value = 99};
  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged({}, fidl::VectorView<WireDisplayId>::FromExternal(&unknown_id, 1))
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_TRUE(removed_ids.empty());
  EXPECT_EQ(manager->displays().size(), 3u);

  // Removing non-default displays 1 and 3 keeps default_display() on 2.
  auto d1 = manager->GetDisplay(DisplayId(1));
  size_t d1_vsyncs = 0;
  d1->AddVsyncCallback([&d1_vsyncs](auto, auto) { ++d1_vsyncs; });

  WireDisplayId non_default_ids[2] = {{.value = 1}, {.value = 3}};
  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged({}, fidl::VectorView<WireDisplayId>::FromExternal(non_default_ids, 2))
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_THAT(removed_ids, testing::ElementsAre(DisplayId(1), DisplayId(3)));
  ASSERT_NE(manager->default_display(), nullptr);
  EXPECT_EQ(manager->default_display()->display_id(), DisplayId(2));

  // Stale VSync for removed display 1 does not invoke its callback.
  ASSERT_TRUE(mock_coordinator->listener()
                  .sync()
                  ->OnVsync2({.value = 1}, zx::time_monotonic(100), {0})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(d1_vsyncs, 0u);

  // Removing the last display clears default_display() and displays().
  WireDisplayId last_id = {.value = 2};
  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged({}, fidl::VectorView<WireDisplayId>::FromExternal(&last_id, 1))
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  EXPECT_EQ(manager->default_display(), nullptr);
  EXPECT_TRUE(manager->displays().empty());

  // Re-adding a display restores default_display() without re-firing display_available_cb_.
  WireDisplayInfo info4 = MakeTestDisplayInfo(4, &mode, &pixel_format);
  ASSERT_TRUE(
      mock_coordinator->listener()
          .sync()
          ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(&info4, 1), {})
          .ok());
  EXPECT_TRUE(RunLoopUntilIdle());
  ASSERT_NE(manager->default_display(), nullptr);
  EXPECT_EQ(manager->default_display()->display_id(), DisplayId(4));
  EXPECT_EQ(available_calls, 1u);
}

TEST_F(DisplayManagerMockTest, FixedRateAttachEnablesContinuousVsyncTicks) {
  Display* default_display = BindFixedRateDisplay(60'000);
  ASSERT_NE(default_display, nullptr);
  EXPECT_EQ(default_display->vsync_tick_mode(), VsyncTickMode::kContinuous);
  EXPECT_TRUE(default_display->vsync_ticks_requested());
  EXPECT_THAT(mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, true)));

  // Continuous ticks keep smoothing the empirical period and never turn off demand.
  constexpr zx::duration kEmpiricalPeriod = zx::nsec(16'980'000);
  zx::time_monotonic t(10'000'000);
  for (int i = 0; i < 10; ++i) {
    SendVsync2(*mock_coordinator(), {.value = 1}, t);
    t += kEmpiricalPeriod;
  }
  EXPECT_TRUE(default_display->vsync_ticks_requested());
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kEmpiricalPeriod);

  // Interleaved mid-period `OnConfigLatched` events must not shorten the intervals fed into
  // `FixedRateVsyncEstimator` by subsequent `OnVsync2` ticks.
  for (uint64_t stamp = 1; stamp <= 6; ++stamp) {
    SendConfigLatched(*mock_coordinator(), {.value = 1}, t - kEmpiricalPeriod + zx::msec(4),
                      {.value = stamp});
    SendVsync2(*mock_coordinator(), {.value = 1}, t);
    t += kEmpiricalPeriod;
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kEmpiricalPeriod);

  // Adding and removing a VSync callback does not toggle hardware tick demand.
  auto cb_id = default_display->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  default_display->RemoveVsyncCallback(cb_id);
  RunLoopUntilIdle();
  EXPECT_TRUE(default_display->vsync_ticks_requested());
  EXPECT_THAT(mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, true)));
}

TEST_F(DisplayManagerMockTest, VrrAttachDisablesVsyncTicksAndOrdersBeforeSubsequentCalls) {
  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  WireDisplayMode mode = {
      .active_area = {.width = 1280, .height = 2856},
      .refresh_rate_millihertz = 120'000,
      .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
  };
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kR8G8B8A8;
  fidl::Arena arena;
  auto vrr_config = fuchsia_hardware_display_types::wire::VrrConfig::Builder(arena)
                        .vsync_period(8'333'333)
                        .min_frame_interval(8'333'333)
                        .Build();
  const WireDisplayInfo kDisplayInfo = {
      .id = kDisplayId,
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&mode, 1),
      .mode_vrr_configs =
          fidl::VectorView<fuchsia_hardware_display_types::wire::VrrConfig>::FromExternal(
              &vrr_config, 1),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "manufacturer",
      .monitor_name = "model",
      .monitor_serial = "0001",
      .horizontal_size_mm = 70,
      .vertical_size_mm = 150,
      .using_fallback_size = false,
      .max_layer_count = kMaxDisplayLayersCount,
  };

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  std::vector<std::string> server_order;
  MockDisplayCoordinator mock_display_coordinator(kDisplayInfo);
  mock_display_coordinator.set_set_vsync_enabled_fn(
      [&server_order](WireDisplayId, bool) { server_order.push_back("SetVsyncEnabled"); });
  mock_display_coordinator.set_notify_expected_present_fn(
      [&server_order](WireDisplayId, zx::time_monotonic, zx::duration) {
        server_order.push_back("NotifyExpectedPresent");
      });
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  bool display_available_called = false;
  std::unique_ptr<DisplayManager> dm;
  dm = std::make_unique<DisplayManager>([&] {
    display_available_called = true;
    // Queue a coordinator request from `display_available_cb`; `SetVsyncEnabled` must precede
    // it on the FIFO channel.
    dm->coordinator_proxy()->NotifyExpectedPresent(display::DisplayId(kDisplayId),
                                                   zx::time_monotonic(100), zx::msec(8));
  });
  dm->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                    std::move(listener_server));

  mock_display_coordinator.SendOnDisplayChangedRequest();
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_TRUE(display_available_called);
  ASSERT_NE(dm->default_display(), nullptr);
  EXPECT_EQ(dm->default_display()->vsync_tick_mode(), VsyncTickMode::kOnDemand);
  EXPECT_FALSE(dm->default_display()->vsync_ticks_requested());
  EXPECT_THAT(mock_display_coordinator.set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(kDisplayId.value, false)));
  EXPECT_THAT(server_order, testing::ElementsAre("SetVsyncEnabled", "NotifyExpectedPresent"));
}

TEST_F(DisplayManagerMockTest, MultiDisplayHeterogeneousVrrAndFixedRateTickModes) {
  auto [manager, mock_coordinator] =
      MakeBoundDisplayManager(dispatcher(), /*enable_multi_display=*/true, nullptr);

  WireDisplayMode vrr_mode = {
      .active_area = {.width = 1080, .height = 2410},
      .refresh_rate_millihertz = 120'000,
      .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
  };
  WireDisplayMode fixed_mode = {
      .active_area = {.width = 1920, .height = 1080},
      .refresh_rate_millihertz = 60'000,
  };
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  fidl::Arena arena;
  auto vrr_config = fuchsia_hardware_display_types::wire::VrrConfig::Builder(arena)
                        .vsync_period(8'333'333)
                        .min_frame_interval(8'333'333)
                        .Build();
  WireDisplayInfo infos[2] = {
      {
          .id = {.value = 1},
          .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&vrr_mode, 1),
          .mode_vrr_configs =
              fidl::VectorView<fuchsia_hardware_display_types::wire::VrrConfig>::FromExternal(
                  &vrr_config, 1),
          .pixel_format =
              fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
          .manufacturer_name = "mfr",
          .monitor_name = "vrr-internal",
          .monitor_serial = "0001",
          .horizontal_size_mm = 70,
          .vertical_size_mm = 150,
          .max_layer_count = 4,
      },
      MakeTestDisplayInfo(2, &fixed_mode, &pixel_format),
  };

  ASSERT_TRUE(mock_coordinator->listener()
                  .sync()
                  ->OnDisplaysChanged(fidl::VectorView<WireDisplayInfo>::FromExternal(infos, 2), {})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  auto d1 = manager->GetDisplay(DisplayId(1));
  auto d2 = manager->GetDisplay(DisplayId(2));
  ASSERT_NE(d1, nullptr);
  ASSERT_NE(d2, nullptr);
  EXPECT_EQ(d1->vsync_tick_mode(), VsyncTickMode::kOnDemand);
  EXPECT_FALSE(d1->vsync_ticks_requested());
  EXPECT_EQ(d2->vsync_tick_mode(), VsyncTickMode::kContinuous);
  EXPECT_TRUE(d2->vsync_ticks_requested());
  EXPECT_THAT(mock_coordinator->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, false), testing::Pair(2u, true)));
}

TEST_F(DisplayManagerMockTest, LegacyOnVsyncIsAckedAndIgnored) {
  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  ASSERT_NE(BindDefaultDisplayForTests(kDisplayId), nullptr);

  int tick_calls = 0;
  int latch_calls = 0;
  display()->AddVsyncCallback([&](display::DisplayId, zx::time_monotonic) { ++tick_calls; });
  display()->AddConfigLatchedCallback(
      [&](display::DisplayId, zx::time_monotonic, WireConfigStamp) { ++latch_calls; });
  RunLoopUntilIdle();

  const zx::time_monotonic initial_vsync_time = display()->vsync_timing()->last_vsync_time();
  ASSERT_TRUE(mock_coordinator()
                  ->listener()
                  .sync()
                  ->OnVsync(kDisplayId, zx::time_monotonic(50'000'000), {9u}, {5u})
                  .ok());
  EXPECT_TRUE(RunLoopUntilIdle());

  EXPECT_EQ(mock_coordinator()->acknowledge_vsync_count(), 1u);
  EXPECT_EQ(tick_calls, 0);
  EXPECT_EQ(latch_calls, 0);
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), initial_vsync_time);
}

TEST_F(DisplayManagerMockTest, OnConfigLatchedNotifiesLatchCallbacksAndEdgeCallback) {
  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  ASSERT_NE(BindDefaultDisplayForTests(kDisplayId, /*is_vrr=*/true), nullptr);
  EXPECT_FALSE(display()->last_latched_config_stamp_for_testing().has_value());
  EXPECT_FALSE(display()->vsync_ticks_requested());
  EXPECT_THAT(mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(kDisplayId.value, false)));

  std::vector<std::string> order;
  display::DisplayId latched_display_id = kInvalidDisplayId;
  zx::time_monotonic latched_ts;
  WireConfigStamp latched_stamp = {.value = fuchsia_hardware_display::kInvalidConfigStampValue};

  // Adding a `ConfigLatchedCallback` must not request VSync ticks.
  auto latch_cb_id = display()->AddConfigLatchedCallback(
      [&](display::DisplayId id, zx::time_monotonic ts, WireConfigStamp stamp) {
        order.push_back("config_latched");
        latched_display_id = id;
        latched_ts = ts;
        latched_stamp = stamp;
      });
  display()->SetHardwareVsyncEdgeCallback(
      [&](zx::time_monotonic ts) { order.push_back("hardware_edge"); });
  RunLoopUntilIdle();
  EXPECT_FALSE(display()->vsync_ticks_requested());
  EXPECT_THAT(mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(kDisplayId.value, false)));

  int tick_calls = 0;
  display()->AddVsyncCallback([&](display::DisplayId, zx::time_monotonic) { ++tick_calls; });
  RunLoopUntilIdle();

  const zx::time_monotonic kTimestamp(42'000'000);
  const WireConfigStamp kStamp = {.value = 7u};
  SendConfigLatched(*mock_coordinator(), kDisplayId, kTimestamp, kStamp);

  EXPECT_EQ(tick_calls, 0);
  EXPECT_THAT(order, testing::ElementsAre("config_latched", "hardware_edge"));
  EXPECT_EQ(latched_display_id, display::DisplayId(kDisplayId));
  EXPECT_EQ(latched_ts, kTimestamp);
  EXPECT_EQ(latched_stamp.value, kStamp.value);
  ASSERT_TRUE(display()->last_latched_config_stamp_for_testing().has_value());
  EXPECT_EQ(display()->last_latched_config_stamp_for_testing()->value, kStamp.value);
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), kTimestamp);
  EXPECT_EQ(mock_coordinator()->acknowledge_vsync_count(), 0u);

  // Removing the callback stops further notifications.
  display()->RemoveConfigLatchedCallback(latch_cb_id);
  display()->SetHardwareVsyncEdgeCallback(nullptr);
  SendConfigLatched(*mock_coordinator(), kDisplayId, kTimestamp + zx::msec(16), {.value = 8u});
  EXPECT_EQ(order.size(), 2u);
  ASSERT_TRUE(display()->last_latched_config_stamp_for_testing().has_value());
  EXPECT_EQ(display()->last_latched_config_stamp_for_testing()->value, 8u);
}

TEST_F(DisplayManagerMockTest, VrrOnConfigLatchedFeedsVrrIntervalEstimatorWithTicksOff) {
  constexpr zx::duration kNominalPeriod = zx::nsec(8'333'333);
  constexpr zx::duration kDriftedPeriod = zx::nsec(8'450'000);
  const Display* default_display = BindVrrDisplay(120'000, kNominalPeriod, kNominalPeriod);
  ASSERT_NE(default_display, nullptr);
  EXPECT_FALSE(default_display->vsync_ticks_requested());

  // Drive 60 fps (`k = 2` multiples of the drifted 120 Hz TE period) purely via `OnConfigLatched`
  // with `OnVsync2` ticks disabled. `VrrVsyncEstimator` must track the drifted TE period.
  zx::time_monotonic t(10'000'000);
  SendVrrConfigLatched(t, {.value = 1u});
  for (uint64_t stamp = 2; stamp <= 7; ++stamp) {
    t += kDriftedPeriod * 2;
    SendVrrConfigLatched(t, {.value = stamp});
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDriftedPeriod);
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), t);

  // A coinciding `OnVsync2` at the same timestamp `t` (or an older buffered tick) must neither
  // corrupt the interval estimate nor move `last_vsync_time` backward.
  SendVrrVsync(t);
  SendVrrVsync(t - kDriftedPeriod);
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDriftedPeriod);
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), t);
}

TEST_F(DisplayManagerMockTest, VrrOffsetBetweenVsyncAndLatchDoesNotBiasIntervalEstimator) {
  constexpr zx::duration kNominalPeriod = zx::nsec(8'333'333);
  constexpr zx::duration kDriftedPeriod = zx::nsec(8'450'000);
  constexpr zx::duration kLatchOffset = zx::usec(200);
  const Display* default_display = BindVrrDisplay(120'000, kNominalPeriod, kNominalPeriod);
  ASSERT_NE(default_display, nullptr);

  // Interleave `OnVsync2` ticks at `t` with `OnConfigLatched` events offset by `kLatchOffset`
  // (modeling e.g. TE rising edge vs. `FRM_START`). Because VRR tracks separate tick and latch
  // baselines, the offset latch never biases the next VSync delta to `kDriftedPeriod - 200 us`.
  zx::time_monotonic t(10'000'000);
  for (uint64_t stamp = 1; stamp <= 8; ++stamp) {
    SendVrrVsync(t);
    SendVrrConfigLatched(t + kLatchOffset, {.value = stamp});
    t += kDriftedPeriod;
  }
  EXPECT_EQ(default_display->vsync_timing()->vsync_interval(), kDriftedPeriod);
  EXPECT_EQ(default_display->vsync_timing()->last_vsync_time(), t - kDriftedPeriod + kLatchOffset);
}

TEST_F(DisplayManagerMockTest, VrrFirstTickCallbackEnablesLastDisables) {
  ASSERT_NE(BindVrrDisplay(120'000, zx::nsec(8'333'333), zx::nsec(8'333'333)), nullptr);
  Display* default_display = display();
  ASSERT_NE(default_display, nullptr);
  EXPECT_THAT(vrr_mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, false)));

  // Add callback A -> (1, true).
  auto id_a = default_display->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  EXPECT_THAT(vrr_mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, false), testing::Pair(1u, true)));

  // Add callback B -> no new call.
  auto id_b = default_display->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  EXPECT_EQ(vrr_mock_coordinator()->set_vsync_enabled_count(), 2u);

  // Remove callback A -> no new call.
  default_display->RemoveVsyncCallback(id_a);
  RunLoopUntilIdle();
  EXPECT_EQ(vrr_mock_coordinator()->set_vsync_enabled_count(), 2u);

  // Remove callback B -> (1, false).
  default_display->RemoveVsyncCallback(id_b);
  RunLoopUntilIdle();
  EXPECT_THAT(vrr_mock_coordinator()->set_vsync_enabled_calls(),
              testing::ElementsAre(testing::Pair(1u, false), testing::Pair(1u, true),
                                   testing::Pair(1u, false)));
}

TEST_F(DisplayManagerMockTest, LastVsyncTimeIsMonotonic) {
  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  ASSERT_NE(BindDefaultDisplayForTests(kDisplayId), nullptr);

  // `OnVsync2` followed by an older `OnConfigLatched` must not move `last_vsync_time` backward.
  SendVsync2(*mock_coordinator(), kDisplayId, zx::time_monotonic(500));
  EXPECT_EQ(display()->last_vsync_tick_time(), zx::time_monotonic(500));
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), zx::time_monotonic(500));

  SendConfigLatched(*mock_coordinator(), kDisplayId, zx::time_monotonic(400), {1u});
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), zx::time_monotonic(500));

  // `OnConfigLatched` followed by an older `OnVsync2` must not move `last_vsync_time` backward.
  SendConfigLatched(*mock_coordinator(), kDisplayId, zx::time_monotonic(800), {2u});
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), zx::time_monotonic(800));

  SendVsync2(*mock_coordinator(), kDisplayId, zx::time_monotonic(700));
  EXPECT_EQ(display()->last_vsync_tick_time(), zx::time_monotonic(700));
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), zx::time_monotonic(800));

  // `OnVsync2` followed by an older `OnVsync2` must not move `last_vsync_tick_time` backward.
  SendVsync2(*mock_coordinator(), kDisplayId, zx::time_monotonic(600));
  EXPECT_EQ(display()->last_vsync_tick_time(), zx::time_monotonic(700));
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), zx::time_monotonic(800));
}

TEST_F(DisplayManagerMockTest, NonDefaultDisplayAndPreAttachEventsIgnoredButAcked) {
  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  display_manager()->BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                                   std::move(listener_server));
  MockDisplayCoordinator coordinator(WireDisplayInfo{});
  coordinator.Bind(std::move(coordinator_server), std::move(listener_client));

  // Before any default display is bound, `OnVsync2` is still acked and `OnConfigLatched` no-ops.
  SendVsync2(coordinator, {.value = 1}, zx::time_monotonic(100), {.value = 10u});
  SendConfigLatched(coordinator, {.value = 1}, zx::time_monotonic(110), {.value = 1u});
  EXPECT_EQ(coordinator.acknowledge_vsync_count(), 1u);

  // Bind display 1, then deliver events for display 2.
  display_manager()->SetDefaultDisplayForTests(
      std::make_shared<Display>(WireDisplayId{.value = 1}, 1024, 768, kMaxDisplayLayersCount));
  RunLoopUntilIdle();

  int tick_calls = 0;
  int latch_calls = 0;
  display()->AddVsyncCallback([&](display::DisplayId, zx::time_monotonic) { ++tick_calls; });
  display()->AddConfigLatchedCallback(
      [&](display::DisplayId, zx::time_monotonic, WireConfigStamp) { ++latch_calls; });
  const zx::time_monotonic initial_vsync_time = display()->vsync_timing()->last_vsync_time();

  SendVsync2(coordinator, {.value = 2}, zx::time_monotonic(200), {.value = 20u});
  SendConfigLatched(coordinator, {.value = 2}, zx::time_monotonic(210), {.value = 2u});

  EXPECT_EQ(coordinator.acknowledge_vsync_count(), 2u);
  EXPECT_EQ(tick_calls, 0);
  EXPECT_EQ(latch_calls, 0);
  EXPECT_FALSE(display()->last_latched_config_stamp_for_testing().has_value());
  EXPECT_EQ(display()->vsync_timing()->last_vsync_time(), initial_vsync_time);
}

TEST_F(DisplayManagerMockTest, RequesterSafeAfterDisplayManagerDestroyed) {
  ASSERT_NE(BindDefaultDisplayForTests(WireDisplayId{.value = 1}, /*is_vrr=*/true), nullptr);
  std::shared_ptr<Display> held_display = display_manager()->default_display_shared();
  ASSERT_NE(held_display, nullptr);
  const size_t calls_before_destroy = mock_coordinator()->set_vsync_enabled_calls().size();

  // Destroy `DisplayManager` while `held_display` remains alive; toggling tick demand must safely
  // no-op via the expired weak `CoordinatorProxy` pointer without UAF or new coordinator calls.
  ResetDisplayManager();

  auto cb_id = held_display->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  held_display->RemoveVsyncCallback(cb_id);
  RunLoopUntilIdle();

  EXPECT_EQ(mock_coordinator()->set_vsync_enabled_calls().size(), calls_before_destroy);
}

TEST_F(DisplayManagerMockTest, VsyncMetricsInspectFixedRate) {
  inspect::Inspector inspector;
  DisplayManager dm(std::nullopt, std::nullopt, /*display_mode_constraints=*/{},
                    inspector.GetRoot().CreateChild("DisplayManager"), [] {});

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  dm.BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                   std::move(listener_server));

  EXPECT_EQ(ReadVsyncTicksRequested(inspector), false);

  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  dm.SetDefaultDisplayForTests(
      std::make_shared<Display>(kDisplayId, 1024, 768, kMaxDisplayLayersCount));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  RunLoopUntilIdle();

  RunLoopFor(zx::msec(100));
  SendConfigLatched(mock_display_coordinator, kDisplayId,
                    zx::time_monotonic(test_loop().Now().get()), {1u});
  RunLoopFor(zx::msec(25));

  EXPECT_EQ(ReadTimeSinceLastConfigLatchedMs(inspector), 25);
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), true);

  auto cb_id =
      dm.default_display()->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), true);

  dm.default_display()->RemoveVsyncCallback(cb_id);
  RunLoopUntilIdle();
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), true);
}

TEST_F(DisplayManagerMockTest, VsyncMetricsInspectVrr) {
  inspect::Inspector inspector;
  DisplayManager dm(std::nullopt, std::nullopt, /*display_mode_constraints=*/{},
                    inspector.GetRoot().CreateChild("DisplayManager"), [] {});

  auto [coordinator_client, coordinator_server] =
      fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  dm.BindDefaultDisplayCoordinator(dispatcher(), std::move(coordinator_client),
                                   std::move(listener_server));

  // Before any display attaches, `vsync_ticks_requested` must be `false`.
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), false);

  static constexpr display::WireDisplayId kDisplayId = {.value = 1};
  dm.SetDefaultDisplayForTests(MakeTestVrrDisplay(kDisplayId));

  MockDisplayCoordinator mock_display_coordinator(WireDisplayInfo{});
  mock_display_coordinator.Bind(std::move(coordinator_server), std::move(listener_client));
  RunLoopUntilIdle();

  RunLoopFor(zx::msec(100));
  SendConfigLatched(mock_display_coordinator, kDisplayId,
                    zx::time_monotonic(test_loop().Now().get()), {1u});
  RunLoopFor(zx::msec(25));

  EXPECT_EQ(ReadTimeSinceLastConfigLatchedMs(inspector), 25);
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), false);

  auto cb_id =
      dm.default_display()->AddVsyncCallback([](display::DisplayId, zx::time_monotonic) {});
  RunLoopUntilIdle();
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), true);

  dm.default_display()->RemoveVsyncCallback(cb_id);
  RunLoopUntilIdle();
  EXPECT_EQ(ReadVsyncTicksRequested(inspector), false);
}

}  // namespace

}  // namespace display::test
