// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display_registry_service.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition.internal/cpp/fidl.h>
#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.display.singleton/cpp/fidl.h>
#include <lib/inspect/cpp/inspect.h>

#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/display/display.h"
#include "src/ui/scenic/lib/display/display_manager.h"

namespace display::test {
namespace {

using fuchsia_hardware_display_types::PowerMode;
using fuchsia_ui_composition_internal::DisplayDescriptor;
using fuchsia_ui_composition_internal::DisplayRegistry;
using SingletonPowerMode = fuchsia_ui_display_singleton::PowerMode;

struct TestRegistryEventHandler : public fidl::AsyncEventHandler<DisplayRegistry> {
  std::optional<fidl::UnbindInfo> unbind_info;
  void on_fidl_error(fidl::UnbindInfo info) override { unbind_info = info; }
  void handle_unknown_event(fidl::UnknownEventMetadata<DisplayRegistry>) override {}
};

class DisplayRegistryServiceTest : public gtest::TestLoopFixture {
 protected:
  void SetUp() override {
    TestLoopFixture::SetUp();
    display_manager_ = std::make_unique<DisplayManager>(
        std::nullopt, std::nullopt, DisplayModeConstraints{},
        inspector_.GetRoot().CreateChild("DisplayManager"),
        /*display_available_cb=*/[] {}, CoordinatorProxy::CheckConfigHeuristics{},
        /*enable_multi_display=*/true);
    service_ = std::make_unique<DisplayRegistryService>(
        dispatcher(), *display_manager_,
        [this](DisplayId id, PowerMode mode) {
          power_calls_.emplace_back(id, mode);
          return next_power_status_;
        },
        [this](DisplayId id, fidl::ServerEnd<fuchsia_ui_display_singleton::VsyncSource> server) {
          vsync_calls_.push_back(id);
          last_vsync_server_ = std::move(server);
          return next_vsync_status_;
        },
        [this](DisplayId id, fidl::ServerEnd<fuchsia_ui_composition::FlatlandDisplay> server) {
          flatland_calls_.push_back(id);
          last_flatland_server_ = std::move(server);
          return next_flatland_status_;
        });
  }

  fidl::Client<DisplayRegistry> ConnectClient(TestRegistryEventHandler* handler = nullptr) {
    auto [client_end, server_end] = fidl::Endpoints<DisplayRegistry>::Create();
    service_->CreateBinding(std::move(server_end));
    return fidl::Client<DisplayRegistry>(std::move(client_end), dispatcher(), handler);
  }

  std::shared_ptr<Display> MakeDisplay(
      uint64_t id, uint32_t width_px, uint32_t height_px, uint32_t width_mm, uint32_t height_mm,
      uint32_t refresh_mhz, glm::vec2 dpr,
      std::optional<fuchsia_hardware_display_types::VrrConfig> vrr = std::nullopt) {
    WireDisplayMode mode{
        .active_area = {.width = width_px, .height = height_px},
        .refresh_rate_millihertz = refresh_mhz,
        .flags = vrr.has_value()
                     ? fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate
                     : fuchsia_hardware_display_types::wire::ModeFlags{},
    };
    auto d = std::make_shared<Display>(WireDisplayId{.value = id}, mode, width_mm, height_mm,
                                       /*max_layer_count=*/4,
                                       std::vector<fuchsia_images2::PixelFormat>{}, std::move(vrr));
    d->set_device_pixel_ratio(dpr);
    return d;
  }

  inspect::Inspector inspector_;
  std::unique_ptr<DisplayManager> display_manager_;
  std::unique_ptr<DisplayRegistryService> service_;

  std::vector<std::pair<DisplayId, PowerMode>> power_calls_;
  zx_status_t next_power_status_ = ZX_OK;

  std::vector<DisplayId> vsync_calls_;
  fidl::ServerEnd<fuchsia_ui_display_singleton::VsyncSource> last_vsync_server_;
  zx_status_t next_vsync_status_ = ZX_OK;

  std::vector<DisplayId> flatland_calls_;
  fidl::ServerEnd<fuchsia_ui_composition::FlatlandDisplay> last_flatland_server_;
  zx_status_t next_flatland_status_ = ZX_OK;
};

TEST_F(DisplayRegistryServiceTest, WatchDisplaysEmptyAndFullMetricsAcrossPrimaryAndSecondary) {
  auto client = ConnectClient();

  // Initial WatchDisplays with no connected displays returns an empty vector.
  std::optional<std::vector<DisplayDescriptor>> received;
  client->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result->displays().has_value());
    received = std::move(*result->displays());
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(received.has_value());
  EXPECT_TRUE(received->empty());

  // Add primary (with VRR) and secondary (fixed-rate) displays.
  fuchsia_hardware_display_types::VrrConfig vrr_config;
  vrr_config.min_frame_interval(8'333'333);
  auto primary =
      MakeDisplay(1, 1080, 2342, 68, 148, 120'000, glm::vec2(2.625f, 2.625f), vrr_config);
  auto secondary = MakeDisplay(2, 2152, 2076, 134, 129, 60'000, glm::vec2(2.0f, 2.0f));
  display_manager_->AddDisplayForTests(primary);
  display_manager_->AddDisplayForTests(secondary);
  service_->NotifyDisplaysChanged();

  received.reset();
  client->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    ASSERT_TRUE(result->displays().has_value());
    received = std::move(*result->displays());
  });
  RunLoopUntilIdle();
  ASSERT_TRUE(received.has_value());
  ASSERT_EQ(received->size(), 2u);

  const auto& d1 = (*received)[0];
  EXPECT_EQ(d1.display_id()->value(), 1u);
  EXPECT_TRUE(*d1.is_primary());
  EXPECT_EQ(*d1.power_mode(), SingletonPowerMode::kOn);
  EXPECT_EQ(d1.metrics()->extent_in_px()->width(), 1080u);
  EXPECT_EQ(d1.metrics()->extent_in_px()->height(), 2342u);
  EXPECT_EQ(d1.metrics()->extent_in_mm()->width(), 68u);
  EXPECT_EQ(d1.metrics()->extent_in_mm()->height(), 148u);
  EXPECT_FLOAT_EQ(d1.metrics()->recommended_device_pixel_ratio()->x(), 2.625f);
  EXPECT_FLOAT_EQ(d1.metrics()->recommended_device_pixel_ratio()->y(), 2.625f);
  EXPECT_EQ(*d1.metrics()->maximum_refresh_rate_in_millihertz(), 120'000u);
  EXPECT_EQ(*d1.metrics()->vsync_period(), primary->vsync_period().get());
  ASSERT_TRUE(d1.metrics()->vrr_config().has_value());
  EXPECT_EQ(d1.metrics()->vrr_config()->min_frame_interval(), 8'333'333);

  const auto& d2 = (*received)[1];
  EXPECT_EQ(d2.display_id()->value(), 2u);
  EXPECT_FALSE(*d2.is_primary());
  EXPECT_EQ(*d2.power_mode(), SingletonPowerMode::kOn);
  EXPECT_EQ(d2.metrics()->extent_in_px()->width(), 2152u);
  EXPECT_EQ(d2.metrics()->extent_in_px()->height(), 2076u);
  EXPECT_EQ(d2.metrics()->extent_in_mm()->width(), 134u);
  EXPECT_EQ(d2.metrics()->extent_in_mm()->height(), 129u);
  EXPECT_FLOAT_EQ(d2.metrics()->recommended_device_pixel_ratio()->x(), 2.0f);
  EXPECT_FLOAT_EQ(d2.metrics()->recommended_device_pixel_ratio()->y(), 2.0f);
  EXPECT_EQ(*d2.metrics()->maximum_refresh_rate_in_millihertz(), 60'000u);
  EXPECT_EQ(*d2.metrics()->vsync_period(), secondary->vsync_period().get());
  EXPECT_FALSE(d2.metrics()->vrr_config().has_value());
}

TEST_F(DisplayRegistryServiceTest, HangingGetCoalescingConcurrentWatchAndMultiClient) {
  TestRegistryEventHandler handler1;
  auto client1 = ConnectClient(&handler1);
  TestRegistryEventHandler handler2;
  auto client2 = ConnectClient(&handler2);

  // Initial watch completes immediately for client1; client2 has not watched yet.
  uint32_t c1_replies = 0;
  client1->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok());
    ++c1_replies;
  });
  RunLoopUntilIdle();
  EXPECT_EQ(c1_replies, 1u);

  // Second watch on client1 parks until NotifyDisplaysChanged().
  client1->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok());
    ++c1_replies;
  });
  RunLoopUntilIdle();
  EXPECT_EQ(c1_replies, 1u);

  // Multiple notifications while client2 is idle coalesce into a single immediate reply for
  // client2, while waking client1's parked watch.
  service_->NotifyDisplaysChanged();
  service_->NotifyDisplaysChanged();
  RunLoopUntilIdle();
  EXPECT_EQ(c1_replies, 2u);

  uint32_t c2_replies = 0;
  client2->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok());
    ++c2_replies;
  });
  RunLoopUntilIdle();
  EXPECT_EQ(c2_replies, 1u);

  // Park watches on both clients, then disconnect client1 while parked; client2 still wakes.
  client1->WatchDisplays().Then([&](auto&) {});
  client2->WatchDisplays().Then([&](auto& result) {
    ASSERT_TRUE(result.is_ok());
    ++c2_replies;
  });
  RunLoopUntilIdle();
  client1 = {};
  RunLoopUntilIdle();

  service_->NotifyDisplaysChanged();
  RunLoopUntilIdle();
  EXPECT_EQ(c2_replies, 2u);

  // Concurrent WatchDisplays() on client2 closes the channel with ZX_ERR_BAD_STATE.
  client2->WatchDisplays().Then([](auto&) {});
  client2->WatchDisplays().Then([](auto&) {});
  RunLoopUntilIdle();
  ASSERT_TRUE(handler2.unbind_info.has_value());
  EXPECT_EQ(handler2.unbind_info->status(), ZX_ERR_BAD_STATE);
}

TEST_F(DisplayRegistryServiceTest, PowerModeTrackingNoOpSuppressionAndRemovalReset) {
  auto d1 = MakeDisplay(1, 1080, 2342, 68, 148, 120'000, glm::vec2(2.f, 2.f));
  auto d2 = MakeDisplay(2, 2152, 2076, 134, 129, 60'000, glm::vec2(2.f, 2.f));
  display_manager_->AddDisplayForTests(d1);
  display_manager_->AddDisplayForTests(d2);

  auto client = ConnectClient();
  std::optional<std::vector<DisplayDescriptor>> latest;
  uint32_t watch_count = 0;
  auto start_watch = [&]() {
    client->WatchDisplays().Then([&](auto& result) {
      ASSERT_TRUE(result.is_ok()) << result.error_value();
      latest = std::move(*result->displays());
      ++watch_count;
    });
  };

  start_watch();
  RunLoopUntilIdle();
  ASSERT_EQ(watch_count, 1u);

  // Park watch: kOn on a newly connected display is a no-op and must NOT wake the watcher.
  start_watch();
  RunLoopUntilIdle();
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kOn);
  RunLoopUntilIdle();
  EXPECT_EQ(watch_count, 1u);

  // kOn -> kOff on display 1 wakes the watcher and affects only display 1.
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kOff);
  RunLoopUntilIdle();
  ASSERT_EQ(watch_count, 2u);
  EXPECT_EQ(*(*latest)[0].power_mode(), SingletonPowerMode::kOff);
  EXPECT_EQ(*(*latest)[1].power_mode(), SingletonPowerMode::kOn);

  // Repeated kOff is a no-op and must NOT wake a parked watch.
  start_watch();
  RunLoopUntilIdle();
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kOff);
  RunLoopUntilIdle();
  EXPECT_EQ(watch_count, 2u);

  // Check kDoze and kDozeSuspend mapping.
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kDoze);
  RunLoopUntilIdle();
  ASSERT_EQ(watch_count, 3u);
  EXPECT_EQ(*(*latest)[0].power_mode(), SingletonPowerMode::kDoze);

  start_watch();
  RunLoopUntilIdle();
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kDozeSuspend);
  RunLoopUntilIdle();
  ASSERT_EQ(watch_count, 4u);
  EXPECT_EQ(*(*latest)[0].power_mode(), SingletonPowerMode::kDozeSuspend);

  // OnDisplayRemoved() erases power_modes_ so re-adding the same DisplayId reports kOn.
  service_->OnDisplayPowerModeChanged(DisplayId(1), PowerMode::kOff);
  display_manager_->RemoveDisplayForTests(DisplayId(1));
  service_->OnDisplayRemoved(DisplayId(1));
  display_manager_->AddDisplayForTests(d1);
  service_->NotifyDisplaysChanged();

  start_watch();
  RunLoopUntilIdle();
  ASSERT_EQ(watch_count, 5u);
  ASSERT_EQ(latest->size(), 2u);
  EXPECT_EQ(*(*latest)[0].power_mode(), SingletonPowerMode::kOn);
}

TEST_F(DisplayRegistryServiceTest, SetPowerModeAndCreateCallbacksForwardAndPropagateErrors) {
  auto client = ConnectClient();

  // Forward all four valid power modes.
  const std::vector<std::pair<SingletonPowerMode, PowerMode>> modes = {
      {SingletonPowerMode::kOff, PowerMode::kOff},
      {SingletonPowerMode::kOn, PowerMode::kOn},
      {SingletonPowerMode::kDoze, PowerMode::kDoze},
      {SingletonPowerMode::kDozeSuspend, PowerMode::kDozeSuspend},
  };
  for (const auto& [fidl_mode, expected_hw_mode] : modes) {
    bool done = false;
    client->SetPowerMode({fuchsia_hardware_display_types::DisplayId(7), fidl_mode})
        .Then([&](auto& result) {
          done = true;
          EXPECT_TRUE(result.is_ok()) << result.error_value();
        });
    RunLoopUntilIdle();
    ASSERT_TRUE(done);
    ASSERT_FALSE(power_calls_.empty());
    EXPECT_EQ(power_calls_.back().first, DisplayId(7));
    EXPECT_EQ(power_calls_.back().second, expected_hw_mode);
  }

  // Unknown flexible PowerMode replies ZX_ERR_NOT_SUPPORTED without invoking callback.
  const size_t calls_before = power_calls_.size();
  bool unknown_done = false;
  client
      ->SetPowerMode(
          {fuchsia_hardware_display_types::DisplayId(7), static_cast<SingletonPowerMode>(99)})
      .Then([&](auto& result) {
        unknown_done = true;
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error());
        EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_NOT_SUPPORTED);
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(unknown_done);
  EXPECT_EQ(power_calls_.size(), calls_before);

  // SetPowerMode propagates callback errors.
  next_power_status_ = ZX_ERR_NOT_FOUND;
  bool err_done = false;
  client->SetPowerMode({fuchsia_hardware_display_types::DisplayId(8), SingletonPowerMode::kOff})
      .Then([&](auto& result) {
        err_done = true;
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error());
        EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_NOT_FOUND);
      });
  RunLoopUntilIdle();
  ASSERT_TRUE(err_done);

  // CreateVsyncSource: ZX_OK and ZX_ERR_NOT_FOUND propagation.
  {
    auto [vc, vs] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
    bool ok_done = false;
    client->CreateVsyncSource({fuchsia_hardware_display_types::DisplayId(11), std::move(vs)})
        .Then([&](auto& result) {
          ok_done = true;
          EXPECT_TRUE(result.is_ok());
        });
    RunLoopUntilIdle();
    ASSERT_TRUE(ok_done);
    ASSERT_EQ(vsync_calls_.size(), 1u);
    EXPECT_EQ(vsync_calls_[0], DisplayId(11));
    EXPECT_TRUE(last_vsync_server_.is_valid());

    next_vsync_status_ = ZX_ERR_NOT_FOUND;
    auto [vc2, vs2] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
    bool fail_done = false;
    client->CreateVsyncSource({fuchsia_hardware_display_types::DisplayId(12), std::move(vs2)})
        .Then([&](auto& result) {
          fail_done = true;
          ASSERT_TRUE(result.is_error());
          ASSERT_TRUE(result.error_value().is_domain_error());
          EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_NOT_FOUND);
        });
    RunLoopUntilIdle();
    ASSERT_TRUE(fail_done);
  }

  // CreateFlatlandDisplay: ZX_OK and ZX_ERR_ALREADY_BOUND propagation.
  {
    auto [fc, fs] = fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
    bool ok_done = false;
    client->CreateFlatlandDisplay({fuchsia_hardware_display_types::DisplayId(21), std::move(fs)})
        .Then([&](auto& result) {
          ok_done = true;
          EXPECT_TRUE(result.is_ok());
        });
    RunLoopUntilIdle();
    ASSERT_TRUE(ok_done);
    ASSERT_EQ(flatland_calls_.size(), 1u);
    EXPECT_EQ(flatland_calls_[0], DisplayId(21));
    EXPECT_TRUE(last_flatland_server_.is_valid());

    next_flatland_status_ = ZX_ERR_ALREADY_BOUND;
    auto [fc2, fs2] = fidl::Endpoints<fuchsia_ui_composition::FlatlandDisplay>::Create();
    bool fail_done = false;
    client->CreateFlatlandDisplay({fuchsia_hardware_display_types::DisplayId(22), std::move(fs2)})
        .Then([&](auto& result) {
          fail_done = true;
          ASSERT_TRUE(result.is_error());
          ASSERT_TRUE(result.error_value().is_domain_error());
          EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_ALREADY_BOUND);
        });
    RunLoopUntilIdle();
    ASSERT_TRUE(fail_done);
  }
}

}  // namespace
}  // namespace display::test
