// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/display/vsync_source.h"

#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <lib/async-testing/test_loop.h>
#include <lib/async/default.h>

#include <vector>

#include <gmock/gmock.h>
#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/test_loop_fixture.h"
#include "src/ui/scenic/lib/display/display_manager.h"
#include "src/ui/scenic/lib/display/tests/mock_display_coordinator.h"
#include "src/ui/scenic/lib/display/vsync_source_manager.h"

namespace display::test {

static constexpr uint32_t kMaxDisplayLayersCount = 2;

class VsyncSourceTest : public gtest::TestLoopFixture {
 public:
  void SetUp() override {
    TestLoopFixture::SetUp();
    async_set_default_dispatcher(dispatcher());

    display_manager_ = std::make_unique<DisplayManager>([] {});
    vsync_source_manager_ = std::make_unique<VsyncSourceManager>(*display_manager_);

    const WireDisplayId kDisplayId = {.value = 1};
    display_manager_->SetDefaultDisplayForTests(
        std::make_shared<Display>(kDisplayId, 1024, 768, kMaxDisplayLayersCount));
  }

  void TearDown() override {
    vsync_source_manager_.reset();
    display_manager_.reset();
    TestLoopFixture::TearDown();
  }

  VsyncSourceManager* vsync_listener_manager() { return vsync_source_manager_.get(); }
  DisplayManager* display_manager() { return display_manager_.get(); }

 protected:
  size_t NumVsyncSourcesConnected() { return vsync_source_manager_->vsync_listeners_.size(); }

 private:
  std::unique_ptr<DisplayManager> display_manager_;
  std::unique_ptr<VsyncSourceManager> vsync_source_manager_;
};

class MockVsyncEventHandler
    : public fidl::WireAsyncEventHandler<fuchsia_ui_display_singleton::VsyncSource> {
 public:
  void OnVsync(
      fidl::WireEvent<fuchsia_ui_display_singleton::VsyncSource::OnVsync>* event) override {
    last_vsync_timestamp_ = zx::time(event->timestamp);
    vsync_count_++;
  }

  int vsync_count() const { return vsync_count_; }
  zx::time last_vsync_timestamp() const { return last_vsync_timestamp_; }

 private:
  int vsync_count_ = 0;
  zx::time last_vsync_timestamp_{};
};

TEST_F(VsyncSourceTest, EnableAndDisableVsync) {
  MockVsyncEventHandler mock_handler;
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::WireClient client(std::move(client_end), dispatcher(), &mock_handler);

  // Enable vsync.
  auto result1 = client->SetVsyncEnabled(true);
  EXPECT_TRUE(result1.ok());
  RunLoopUntilIdle();

  // Trigger a vsync.
  const zx::time vsync_time = zx::time(12345);
  display_manager()->default_display()->OnVsync(zx::time_monotonic(vsync_time.get()));
  RunLoopUntilIdle();

  EXPECT_EQ(mock_handler.vsync_count(), 1);
  EXPECT_EQ(mock_handler.last_vsync_timestamp(), vsync_time);

  // Disable vsync.
  auto result2 = client->SetVsyncEnabled(false);
  EXPECT_TRUE(result2.ok());
  RunLoopUntilIdle();

  // Trigger another vsync.
  display_manager()->default_display()->OnVsync(zx::time_monotonic(vsync_time.get() + 1));
  RunLoopUntilIdle();

  // No new vsync event should be received.
  EXPECT_EQ(mock_handler.vsync_count(), 1);
}

TEST_F(VsyncSourceTest, MultipleClients) {
  MockVsyncEventHandler mock_handler1;
  auto [client_end1, server_end1] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end1));
  fidl::WireClient client1(std::move(client_end1), dispatcher(), &mock_handler1);

  MockVsyncEventHandler mock_handler2;
  auto [client_end2, server_end2] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end2));
  fidl::WireClient client2(std::move(client_end2), dispatcher(), &mock_handler2);

  // Client 1 enables vsync.
  auto result1 = client1->SetVsyncEnabled(true);
  EXPECT_TRUE(result1.ok());
  RunLoopUntilIdle();

  // Trigger a vsync.
  const zx::time vsync_time1 = zx::time(100);
  display_manager()->default_display()->OnVsync(zx::time_monotonic(vsync_time1.get()));
  RunLoopUntilIdle();

  EXPECT_EQ(mock_handler1.vsync_count(), 1);
  EXPECT_EQ(mock_handler1.last_vsync_timestamp(), vsync_time1);
  EXPECT_EQ(mock_handler2.vsync_count(), 0);

  // Client 2 enables vsync.
  auto result2 = client2->SetVsyncEnabled(true);
  EXPECT_TRUE(result2.ok());
  RunLoopUntilIdle();

  // Trigger another vsync.
  const zx::time vsync_time2 = zx::time(vsync_time1.get() + 100);
  display_manager()->default_display()->OnVsync(zx::time_monotonic(vsync_time2.get()));
  RunLoopUntilIdle();

  EXPECT_EQ(mock_handler1.vsync_count(), 2);
  EXPECT_EQ(mock_handler1.last_vsync_timestamp(), vsync_time2);
  EXPECT_EQ(mock_handler2.vsync_count(), 1);
  EXPECT_EQ(mock_handler2.last_vsync_timestamp(), vsync_time2);

  // Client 1 disables vsync.
  auto result3 = client1->SetVsyncEnabled(false);
  EXPECT_TRUE(result3.ok());
  RunLoopUntilIdle();

  // Trigger another vsync.
  const zx::time vsync_time3 = zx::time(vsync_time2.get() + 100);
  display_manager()->default_display()->OnVsync(zx::time_monotonic(vsync_time3.get()));
  RunLoopUntilIdle();

  EXPECT_EQ(mock_handler1.vsync_count(), 2);
  EXPECT_EQ(mock_handler2.vsync_count(), 2);
  EXPECT_EQ(mock_handler2.last_vsync_timestamp(), vsync_time3);
}

TEST_F(VsyncSourceTest, ClientDisconnects) {
  MockVsyncEventHandler mock_handler;
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::WireClient client(std::move(client_end), dispatcher(), &mock_handler);

  auto result = client->SetVsyncEnabled(true);
  EXPECT_TRUE(result.ok());
  RunLoopUntilIdle();

  // Disconnect client.
  EXPECT_EQ(NumVsyncSourcesConnected(), 1U);
  client = {};
  RunLoopUntilIdle();
  EXPECT_EQ(NumVsyncSourcesConnected(), 0U);

  // Trigger a vsync. No crash should happen.
  display_manager()->default_display()->OnVsync(zx::time_monotonic(123));
  RunLoopUntilIdle();
}

TEST_F(VsyncSourceTest, VsyncSourceDrivesDisplayDemandOnVrrDisplay) {
  const WireDisplayMode mode{
      .active_area = {.width = 640, .height = 480},
      .refresh_rate_millihertz = 120'000,
      .flags = fuchsia_hardware_display_types::wire::ModeFlags::kVariableRefreshRate,
  };
  fuchsia_hardware_display_types::VrrConfig vrr_config;
  vrr_config.min_frame_interval(8'333'333);
  vrr_config.vsync_period(8'333'333);
  display_manager()->SetDefaultDisplayForTests(std::make_shared<Display>(
      WireDisplayId{.value = 1}, mode, /*width_in_mm=*/0, /*height_in_mm=*/0,
      /*max_layer_count=*/1,
      std::vector<fuchsia_images2::PixelFormat>{fuchsia_images2::PixelFormat::kB8G8R8A8},
      std::move(vrr_config)));

  std::vector<bool> requests;
  display_manager()->default_display()->SetVsyncEnabledRequester(
      [&requests](bool enabled) { requests.push_back(enabled); });
  // Installing the requester sends the initial state (false). Clear it to observe transitions.
  ASSERT_THAT(requests, testing::ElementsAre(false));
  requests.clear();

  MockVsyncEventHandler mock_handler1;
  auto [client_end1, server_end1] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end1));
  fidl::WireClient client1(std::move(client_end1), dispatcher(), &mock_handler1);

  MockVsyncEventHandler mock_handler2;
  auto [client_end2, server_end2] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end2));
  fidl::WireClient client2(std::move(client_end2), dispatcher(), &mock_handler2);

  // Client 1 enable -> {true}.
  EXPECT_TRUE(client1->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();
  EXPECT_THAT(requests, testing::ElementsAre(true));

  // Client 2 enable -> no new request.
  EXPECT_TRUE(client2->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();
  EXPECT_THAT(requests, testing::ElementsAre(true));

  // Client 1 disable -> no new request while client 2 still active.
  EXPECT_TRUE(client1->SetVsyncEnabled(false).ok());
  RunLoopUntilIdle();
  EXPECT_THAT(requests, testing::ElementsAre(true));

  // Client 2 disconnect -> {true, false}.
  client2 = {};
  RunLoopUntilIdle();
  EXPECT_THAT(requests, testing::ElementsAre(true, false));
}

TEST_F(VsyncSourceTest, VsyncSourcePreservesContinuousDemandInScenicScheduledMode) {
  std::vector<bool> requests;
  display_manager()->default_display()->SetVsyncEnabledRequester(
      [&requests](bool enabled) { requests.push_back(enabled); });
  ASSERT_THAT(requests, testing::ElementsAre(true));

  MockVsyncEventHandler mock_handler;
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::WireClient client(std::move(client_end), dispatcher(), &mock_handler);

  // Before client enables VSync, ticks stay requested on the display but client receives none.
  display_manager()->default_display()->OnVsync(zx::time_monotonic(100));
  RunLoopUntilIdle();
  EXPECT_EQ(mock_handler.vsync_count(), 0);
  EXPECT_THAT(requests, testing::ElementsAre(true));

  // Client enable, tick, disable, and disconnect never turn off display demand.
  EXPECT_TRUE(client->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();
  display_manager()->default_display()->OnVsync(zx::time_monotonic(200));
  RunLoopUntilIdle();
  EXPECT_EQ(mock_handler.vsync_count(), 1);

  EXPECT_TRUE(client->SetVsyncEnabled(false).ok());
  RunLoopUntilIdle();
  display_manager()->default_display()->OnVsync(zx::time_monotonic(300));
  RunLoopUntilIdle();
  EXPECT_EQ(mock_handler.vsync_count(), 1);

  client = {};
  RunLoopUntilIdle();
  EXPECT_TRUE(display_manager()->default_display()->vsync_ticks_requested());
  EXPECT_THAT(requests, testing::ElementsAre(true));
}

TEST_F(VsyncSourceTest, GetLastVsync) {
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::Client client(std::move(client_end), dispatcher());

  // Before any vsync has been observed, GetLastVsync returns ZX_ERR_UNAVAILABLE.
  bool got_reply = false;
  client->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_reply = true;
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_UNAVAILABLE);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_reply);

  // Trigger vsyncs without enabling OnVsync notifications.
  constexpr zx_time_t kVsyncTime1 = 100'000'000;
  constexpr zx_duration_t kPeriod = 8'333'333;
  display_manager()->default_display()->OnVsync(zx::time_monotonic(kVsyncTime1));
  display_manager()->default_display()->OnVsync(zx::time_monotonic(kVsyncTime1 + kPeriod));

  got_reply = false;
  client->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_reply = true;
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    EXPECT_EQ(result->timestamp(), zx::time_monotonic(kVsyncTime1 + kPeriod));
    EXPECT_GT(result->vsync_period(), 0);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_reply);

  // `OnConfigLatched` also anchors `GetLastVsync` while VSync ticks are disabled.
  constexpr zx_time_t kLatchTime = kVsyncTime1 + 2 * kPeriod;
  display_manager()->default_display()->OnConfigLatched(zx::time_monotonic(kLatchTime),
                                                        {.value = 1u});
  got_reply = false;
  client->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_reply = true;
    ASSERT_TRUE(result.is_ok()) << result.error_value();
    EXPECT_EQ(result->timestamp(), zx::time_monotonic(kLatchTime));
    EXPECT_GT(result->vsync_period(), 0);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_reply);
}

TEST_F(VsyncSourceTest, GetLastVsyncWithoutDisplayReturnsUnavailable) {
  display_manager()->SetDefaultDisplayForTests(nullptr);

  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::Client client(std::move(client_end), dispatcher());

  bool got_reply = false;
  client->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_reply = true;
    ASSERT_TRUE(result.is_error());
    ASSERT_TRUE(result.error_value().is_domain_error());
    EXPECT_EQ(result.error_value().domain_error(), ZX_ERR_UNAVAILABLE);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_reply);
}

TEST_F(VsyncSourceTest, DisableAndDestroyAfterDisplayReplacementPreservesOtherClients) {
  auto old_display = display_manager()->default_display_shared();
  ASSERT_NE(old_display, nullptr);

  MockVsyncEventHandler mock_handler1;
  auto [client_end1, server_end1] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end1));
  fidl::WireClient client1(std::move(client_end1), dispatcher(), &mock_handler1);
  ASSERT_TRUE(client1->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  // Replace the default display and register a second client on the new display (which gets the
  // same VsyncCallbackId on the new Display instance).
  auto new_display =
      std::make_shared<Display>(WireDisplayId{.value = 2}, 1024, 768, kMaxDisplayLayersCount);
  display_manager()->SetDefaultDisplayForTests(new_display);

  MockVsyncEventHandler mock_handler2;
  auto [client_end2, server_end2] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end2));
  fidl::WireClient client2(std::move(client_end2), dispatcher(), &mock_handler2);
  ASSERT_TRUE(client2->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  // Disabling and disconnecting client1 must unregister from old_display, not remove client2's
  // callback on new_display.
  ASSERT_TRUE(client1->SetVsyncEnabled(false).ok());
  RunLoopUntilIdle();
  client1 = {};
  RunLoopUntilIdle();

  old_display->OnVsync(zx::time_monotonic(100));
  new_display->OnVsync(zx::time_monotonic(200));
  RunLoopUntilIdle();

  EXPECT_EQ(mock_handler1.vsync_count(), 0);
  EXPECT_EQ(mock_handler2.vsync_count(), 1);
  EXPECT_EQ(mock_handler2.last_vsync_timestamp(), zx::time(200));
}

TEST_F(VsyncSourceTest, DisableWhileDefaultDisplayNullAllowsReEnableAfterReconnect) {
  MockVsyncEventHandler mock_handler;
  auto [client_end, server_end] =
      fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(server_end));
  fidl::WireClient client(std::move(client_end), dispatcher(), &mock_handler);

  ASSERT_TRUE(client->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  // Clear default display and disable vsync while default_display() is nullptr.
  display_manager()->SetDefaultDisplayForTests(nullptr);
  ASSERT_TRUE(client->SetVsyncEnabled(false).ok());
  RunLoopUntilIdle();

  // Reconnect a new display and re-enable vsync; events should resume cleanly.
  auto reconnected =
      std::make_shared<Display>(WireDisplayId{.value = 3}, 1024, 768, kMaxDisplayLayersCount);
  display_manager()->SetDefaultDisplayForTests(reconnected);
  ASSERT_TRUE(client->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  reconnected->OnVsync(zx::time_monotonic(555));
  RunLoopUntilIdle();
  EXPECT_EQ(mock_handler.vsync_count(), 1);
  EXPECT_EQ(mock_handler.last_vsync_timestamp(), zx::time(555));
}

TEST_F(VsyncSourceTest, MultiDisplayPerDisplayBindingsIsolationAndRemoval) {
  auto primary = display_manager()->default_display_shared();
  ASSERT_NE(primary, nullptr);
  const DisplayId kPrimaryId = primary->display_id();

  const DisplayId kSecondaryId(2);
  auto secondary =
      std::make_shared<Display>(kSecondaryId.ToFidl(), 2152, 2076, kMaxDisplayLayersCount);
  display_manager()->AddDisplayForTests(secondary);

  // Unknown DisplayId returns ZX_ERR_NOT_FOUND and leaves NumVsyncSourcesConnected() at 0.
  {
    auto [c, s] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
    EXPECT_EQ(vsync_listener_manager()->CreateBindingForDisplay(DisplayId(999), std::move(s)),
              ZX_ERR_NOT_FOUND);
    EXPECT_EQ(NumVsyncSourcesConnected(), 0u);
  }

  // Bind primary and secondary per-display VsyncSource clients.
  MockVsyncEventHandler primary_handler;
  auto [c1, s1] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  ASSERT_EQ(vsync_listener_manager()->CreateBindingForDisplay(kPrimaryId, std::move(s1)), ZX_OK);
  fidl::WireClient client1(std::move(c1), dispatcher(), &primary_handler);

  MockVsyncEventHandler secondary_handler;
  auto [c2, s2] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  ASSERT_EQ(vsync_listener_manager()->CreateBindingForDisplay(kSecondaryId, std::move(s2)), ZX_OK);
  fidl::WireClient client2(std::move(c2), dispatcher(), &secondary_handler);
  EXPECT_EQ(NumVsyncSourcesConnected(), 2u);

  ASSERT_TRUE(client1->SetVsyncEnabled(true).ok());
  ASSERT_TRUE(client2->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  // Trigger VSync on primary only -> only client1 receives it; client2's GetLastVsync is
  // ZX_ERR_UNAVAILABLE.
  constexpr zx_time_t kPrimaryT1 = 100'000'000;
  constexpr zx_duration_t kPrimaryPeriod = 8'333'333;
  primary->OnVsync(zx::time_monotonic(kPrimaryT1));
  primary->OnVsync(zx::time_monotonic(kPrimaryT1 + kPrimaryPeriod));
  RunLoopUntilIdle();

  EXPECT_EQ(primary_handler.vsync_count(), 2);
  EXPECT_EQ(secondary_handler.vsync_count(), 0);

  bool got_c1 = false;
  client1->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_c1 = true;
    ASSERT_TRUE(result.ok()) << result.status_string();
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->timestamp, zx::time_monotonic(kPrimaryT1 + kPrimaryPeriod));
    EXPECT_GT(result->value()->vsync_period, 0);
  });
  bool got_c2 = false;
  client2->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_c2 = true;
    ASSERT_TRUE(result.ok()) << result.status_string();
    ASSERT_TRUE(result->is_error());
    EXPECT_EQ(result->error_value(), ZX_ERR_UNAVAILABLE);
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_c1);
  EXPECT_TRUE(got_c2);

  // Trigger VSync on secondary only -> only client2 receives it and reports its own timestamp.
  constexpr zx_time_t kSecondaryT1 = 200'000'000;
  constexpr zx_duration_t kSecondaryPeriod = 16'666'667;
  secondary->OnVsync(zx::time_monotonic(kSecondaryT1));
  secondary->OnVsync(zx::time_monotonic(kSecondaryT1 + kSecondaryPeriod));
  RunLoopUntilIdle();

  EXPECT_EQ(primary_handler.vsync_count(), 2);
  EXPECT_EQ(secondary_handler.vsync_count(), 2);

  got_c2 = false;
  client2->GetLastVsync().ThenExactlyOnce([&](auto& result) {
    got_c2 = true;
    ASSERT_TRUE(result.ok()) << result.status_string();
    ASSERT_TRUE(result->is_ok());
    EXPECT_EQ(result->value()->timestamp, zx::time_monotonic(kSecondaryT1 + kSecondaryPeriod));
  });
  RunLoopUntilIdle();
  EXPECT_TRUE(got_c2);

  // Disconnecting a CreateBindingForDisplay() client removes it and unregisters its callback.
  client2 = {};
  RunLoopUntilIdle();
  EXPECT_EQ(NumVsyncSourcesConnected(), 1u);
  secondary->OnVsync(zx::time_monotonic(kSecondaryT1 + 2 * kSecondaryPeriod));
  RunLoopUntilIdle();
  EXPECT_EQ(secondary_handler.vsync_count(), 2);

  // Re-bind secondary and bind a singleton client; remove secondary via OnDisplayRemoved() ->
  // closes secondary's binding without disturbing primary or singleton.
  MockVsyncEventHandler secondary_handler2;
  auto [c2b, s2b] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  ASSERT_EQ(vsync_listener_manager()->CreateBindingForDisplay(kSecondaryId, std::move(s2b)), ZX_OK);
  fidl::WireClient client2b(std::move(c2b), dispatcher(), &secondary_handler2);
  ASSERT_TRUE(client2b->SetVsyncEnabled(true).ok());

  MockVsyncEventHandler singleton_handler;
  auto [cs, ss] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  vsync_listener_manager()->CreateBinding(std::move(ss));
  fidl::WireClient singleton_client(std::move(cs), dispatcher(), &singleton_handler);
  ASSERT_TRUE(singleton_client->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();
  EXPECT_EQ(NumVsyncSourcesConnected(), 3u);

  display_manager()->RemoveDisplayForTests(kSecondaryId);
  vsync_listener_manager()->OnDisplayRemoved(kSecondaryId);
  RunLoopUntilIdle();
  EXPECT_EQ(NumVsyncSourcesConnected(), 2u);

  // Verify primary & singleton still deliver VSyncs after secondary removal.
  primary->OnVsync(zx::time_monotonic(kPrimaryT1 + 2 * kPrimaryPeriod));
  RunLoopUntilIdle();
  EXPECT_EQ(primary_handler.vsync_count(), 3);
  EXPECT_EQ(singleton_handler.vsync_count(), 1);

  // Failover: add display 3, remove primary -> primary's per-display binding closes, display 3
  // becomes default, singleton can disable & re-enable onto display 3 without disturbing another
  // client bound to display 3.
  const DisplayId kTertiaryId(3);
  auto tertiary = std::make_shared<Display>(kTertiaryId.ToFidl(), 800, 600, kMaxDisplayLayersCount);
  display_manager()->AddDisplayForTests(tertiary);

  MockVsyncEventHandler tertiary_handler;
  auto [c3, s3] = fidl::Endpoints<fuchsia_ui_display_singleton::VsyncSource>::Create();
  ASSERT_EQ(vsync_listener_manager()->CreateBindingForDisplay(kTertiaryId, std::move(s3)), ZX_OK);
  fidl::WireClient client3(std::move(c3), dispatcher(), &tertiary_handler);
  ASSERT_TRUE(client3->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();

  display_manager()->RemoveDisplayForTests(kPrimaryId);
  vsync_listener_manager()->OnDisplayRemoved(kPrimaryId);
  RunLoopUntilIdle();

  // Singleton disables (unregistering from old primary, NOT removing client3's callback on
  // tertiary) then re-enables onto promoted default (tertiary).
  ASSERT_TRUE(singleton_client->SetVsyncEnabled(false).ok());
  RunLoopUntilIdle();
  tertiary->OnVsync(zx::time_monotonic(300'000'000));
  RunLoopUntilIdle();
  EXPECT_EQ(tertiary_handler.vsync_count(), 1);
  EXPECT_EQ(singleton_handler.vsync_count(), 1);

  ASSERT_TRUE(singleton_client->SetVsyncEnabled(true).ok());
  RunLoopUntilIdle();
  tertiary->OnVsync(zx::time_monotonic(316'666'667));
  RunLoopUntilIdle();
  EXPECT_EQ(tertiary_handler.vsync_count(), 2);
  EXPECT_EQ(singleton_handler.vsync_count(), 2);
}

}  // namespace display::test
