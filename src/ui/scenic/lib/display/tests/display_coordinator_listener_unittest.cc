// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/display_coordinator_listener.h"

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/channel.h>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/display/tests/mock_display_coordinator.h"

namespace display::test {

namespace {

class DisplayCoordinatorListenerTest : public gtest::TestLoopFixture {
 public:
  void SetUp() override {
    auto [coordinator_client, coordinator_server] =
        fidl::Endpoints<fuchsia_hardware_display::Coordinator>::Create();
    auto [listener_client, listener_server] =
        fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

    mock_display_coordinator_ = std::make_unique<MockDisplayCoordinator>(WireDisplayInfo{});
    mock_display_coordinator_->Bind(std::move(coordinator_server), std::move(listener_client));

    listener_server_end_ = std::move(listener_server);
  }

  DisplayCoordinatorListener* display_coordinator_listener() {
    return display_coordinator_listener_.get();
  }

  void ResetMockDisplayCoordinator() { mock_display_coordinator_.reset(); }
  void ResetDisplayCoordinatorListener() { display_coordinator_listener_.reset(); }

  MockDisplayCoordinator* mock_display_coordinator() { return mock_display_coordinator_.get(); }

  // Must be called no more than once per test case.
  fidl::ServerEnd<fuchsia_hardware_display::CoordinatorListener> TakeListenerServerEnd() {
    FX_DCHECK(listener_server_end_.is_valid());
    return std::move(listener_server_end_);
  }

 private:
  std::unique_ptr<MockDisplayCoordinator> mock_display_coordinator_;
  std::unique_ptr<DisplayCoordinatorListener> display_coordinator_listener_;

  fidl::ServerEnd<fuchsia_hardware_display::CoordinatorListener> listener_server_end_;
};

using DisplayCoordinatorListenerBasicTest = gtest::TestLoopFixture;

// Verify the documented constructor behavior doesn't cause any crash.
TEST_F(DisplayCoordinatorListenerBasicTest, ConstructorArgs) {
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();
  DisplayCoordinatorListener listener(std::move(listener_server), /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr, /*on_client_ownership_change=*/nullptr,
                                      /*on_vsync2=*/nullptr, /*on_config_latched=*/nullptr);
}

TEST_F(DisplayCoordinatorListenerTest, OnDisplaysChanged) {
  std::vector<fuchsia_hardware_display::Info> displays_added;
  std::vector<fuchsia_hardware_display_types::DisplayId> displays_removed;
  auto displays_changed_cb = [&displays_added, &displays_removed](
                                 fidl::VectorView<WireDisplayInfo> added,
                                 fidl::VectorView<display::WireDisplayId> removed) {
    displays_added = fidl::ToNatural(added).value();
    displays_removed = fidl::ToNatural(removed).value();
  };

  DisplayCoordinatorListener listener(TakeListenerServerEnd(), std::move(displays_changed_cb),
                                      /*on_vsync=*/nullptr, /*on_client_ownership_change=*/nullptr,
                                      /*on_vsync2=*/nullptr, /*on_config_latched=*/nullptr);

  WireDisplayMode test_mode = {
      .active_area = fuchsia_math::wire::SizeU{.width = 1024, .height = 800},
      .refresh_rate_millihertz = 60'000,
  };
  auto pixel_format = fuchsia_images2::wire::PixelFormat::kB8G8R8A8;
  WireDisplayInfo test_display = {
      .id = {.value = 1},
      .modes = fidl::VectorView<WireDisplayMode>::FromExternal(&test_mode, 1),
      .pixel_format =
          fidl::VectorView<fuchsia_images2::wire::PixelFormat>::FromExternal(&pixel_format, 1),
      .manufacturer_name = "fake_manufacturer_name",
      .monitor_name = "fake_monitor_name",
      .monitor_serial = "fake_monitor_serial",
  };
  display::WireDisplayId removed = {.value = 2};
  fidl::OneWayError result = mock_display_coordinator()->listener().sync()->OnDisplaysChanged(
      fidl::VectorView<WireDisplayInfo>::FromExternal(&test_display, 1),
      fidl::VectorView<display::WireDisplayId>::FromExternal(&removed, 1));
  ASSERT_TRUE(result.ok());

  ASSERT_EQ(0u, displays_added.size());
  ASSERT_EQ(0u, displays_removed.size());
  RunLoopUntilIdle();
  ASSERT_EQ(1u, displays_added.size());
  ASSERT_EQ(1u, displays_removed.size());
  EXPECT_EQ(displays_added[0], fidl::ToNatural(test_display));
  EXPECT_EQ(displays_removed[0].value(), 2u);

  // Expect no crashes on teardown.
  ResetDisplayCoordinatorListener();
  RunLoopUntilIdle();
}

TEST_F(DisplayCoordinatorListenerTest, OnClientOwnershipChangeCallback) {
  bool has_ownership = false;
  auto client_ownership_change_cb = [&has_ownership](bool ownership) { has_ownership = ownership; };

  DisplayCoordinatorListener listener(TakeListenerServerEnd(), /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr, std::move(client_ownership_change_cb),
                                      /*on_vsync2=*/nullptr, /*on_config_latched=*/nullptr);

  fidl::OneWayStatus result =
      mock_display_coordinator()->listener().sync()->OnClientOwnershipChange(true);
  ASSERT_TRUE(result.ok());

  EXPECT_FALSE(has_ownership);
  RunLoopUntilIdle();
  EXPECT_TRUE(has_ownership);

  // Expect no crashes on teardown.
  ResetDisplayCoordinatorListener();
  RunLoopUntilIdle();
}

TEST_F(DisplayCoordinatorListenerTest, OnVsyncCallback) {
  display::WireDisplayId last_display_id = {
      .value = fuchsia_hardware_display_types::kInvalidDispId,
  };
  zx::time_monotonic last_timestamp = zx::time_monotonic::infinite_past();
  WireConfigStamp last_config_stamp = {
      .value = fuchsia_hardware_display::kInvalidConfigStampValue,
  };

  auto vsync_cb = [&](display::WireDisplayId display_id, zx::time_monotonic timestamp,
                      WireConfigStamp stamp, display::WireVsyncAckCookie cookie) {
    last_display_id = display_id;
    last_timestamp = timestamp;
    last_config_stamp = stamp;
  };
  DisplayCoordinatorListener listener(TakeListenerServerEnd(), /*on_displays_changed=*/nullptr,
                                      std::move(vsync_cb), /*on_client_ownership_change=*/nullptr,
                                      /*on_vsync2=*/nullptr, /*on_config_latched=*/nullptr);

  const display::WireDisplayId kTestDisplayId = {.value = 1};
  const display::WireDisplayId kInvalidDisplayId = {.value = 2};
  const zx::time_monotonic kTestTimestamp(111111);
  const WireConfigStamp kConfigStamp = {.value = 2u};

  fidl::OneWayStatus result = mock_display_coordinator()->listener().sync()->OnVsync(
      kTestDisplayId, kTestTimestamp, kConfigStamp, {0});
  ASSERT_EQ(fuchsia_hardware_display::kInvalidConfigStampValue, last_config_stamp.value);
  RunLoopUntilIdle();
  EXPECT_EQ(kTestDisplayId.value, last_display_id.value);
  EXPECT_EQ(kTestTimestamp, last_timestamp);
  EXPECT_EQ(last_config_stamp.value, kConfigStamp.value);

  // Expect no crashes on teardown.
  ResetDisplayCoordinatorListener();
  RunLoopUntilIdle();
}

TEST_F(DisplayCoordinatorListenerTest, OnVsync2Callback) {
  display::WireDisplayId last_display_id = {
      .value = fuchsia_hardware_display_types::kInvalidDispId,
  };
  zx::time_monotonic last_timestamp = zx::time_monotonic::infinite_past();
  WireVsyncAckCookie last_cookie = {
      .value = fuchsia_hardware_display_types::kInvalidDispId,
  };

  auto vsync2_cb = [&](display::WireDisplayId display_id, zx::time_monotonic timestamp,
                       WireVsyncAckCookie cookie) {
    last_display_id = display_id;
    last_timestamp = timestamp;
    last_cookie = cookie;
  };
  DisplayCoordinatorListener listener(TakeListenerServerEnd(), /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr, /*on_client_ownership_change=*/nullptr,
                                      std::move(vsync2_cb), /*on_config_latched=*/nullptr);

  const display::WireDisplayId kTestDisplayId = {.value = 1};
  const zx::time_monotonic kTestTimestamp(111111);
  const WireVsyncAckCookie kCookie = {.value = 7u};

  fidl::OneWayStatus result = mock_display_coordinator()->listener().sync()->OnVsync2(
      kTestDisplayId, kTestTimestamp, kCookie);
  ASSERT_TRUE(result.ok());
  EXPECT_EQ(fuchsia_hardware_display_types::kInvalidDispId, last_cookie.value);
  RunLoopUntilIdle();
  EXPECT_EQ(kTestDisplayId.value, last_display_id.value);
  EXPECT_EQ(kTestTimestamp, last_timestamp);
  EXPECT_EQ(kCookie.value, last_cookie.value);
}

TEST_F(DisplayCoordinatorListenerTest, OnConfigLatchedCallback) {
  display::WireDisplayId last_display_id = {
      .value = fuchsia_hardware_display_types::kInvalidDispId,
  };
  zx::time_monotonic last_timestamp = zx::time_monotonic::infinite_past();
  WireConfigStamp last_config_stamp = {
      .value = fuchsia_hardware_display::kInvalidConfigStampValue,
  };

  auto config_latched_cb = [&](display::WireDisplayId display_id, zx::time_monotonic timestamp,
                               WireConfigStamp latched_config_stamp) {
    last_display_id = display_id;
    last_timestamp = timestamp;
    last_config_stamp = latched_config_stamp;
  };
  DisplayCoordinatorListener listener(TakeListenerServerEnd(), /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr, /*on_client_ownership_change=*/nullptr,
                                      /*on_vsync2=*/nullptr, std::move(config_latched_cb));

  const display::WireDisplayId kTestDisplayId = {.value = 1};
  const zx::time_monotonic kTestTimestamp(222);
  const WireConfigStamp kConfigStamp = {.value = 5u};

  fidl::OneWayStatus result = mock_display_coordinator()->listener().sync()->OnConfigLatched(
      kTestDisplayId, kTestTimestamp, kConfigStamp);
  ASSERT_TRUE(result.ok());
  EXPECT_EQ(fuchsia_hardware_display::kInvalidConfigStampValue, last_config_stamp.value);
  RunLoopUntilIdle();
  EXPECT_EQ(kTestDisplayId.value, last_display_id.value);
  EXPECT_EQ(kTestTimestamp, last_timestamp);
  EXPECT_EQ(kConfigStamp.value, last_config_stamp.value);
}

TEST_F(DisplayCoordinatorListenerTest, NullCallbacksDoNotCrash) {
  DisplayCoordinatorListener listener(TakeListenerServerEnd(), /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr, /*on_client_ownership_change=*/nullptr,
                                      /*on_vsync2=*/nullptr, /*on_config_latched=*/nullptr);

  const display::WireDisplayId kTestDisplayId = {.value = 1};
  ASSERT_TRUE(mock_display_coordinator()
                  ->listener()
                  .sync()
                  ->OnVsync(kTestDisplayId, zx::time_monotonic(1), {1u}, {0u})
                  .ok());
  ASSERT_TRUE(mock_display_coordinator()
                  ->listener()
                  .sync()
                  ->OnVsync2(kTestDisplayId, zx::time_monotonic(2), {0u})
                  .ok());
  ASSERT_TRUE(mock_display_coordinator()
                  ->listener()
                  .sync()
                  ->OnConfigLatched(kTestDisplayId, zx::time_monotonic(3), {2u})
                  .ok());
  RunLoopUntilIdle();
}

}  // namespace

}  // namespace display::test
