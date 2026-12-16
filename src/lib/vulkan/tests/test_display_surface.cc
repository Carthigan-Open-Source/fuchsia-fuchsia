// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.hardware.display.types/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/fidl.h>
#include <fidl/fuchsia.hardware.display/cpp/test_base.h>
#include <fidl/fuchsia.images2/cpp/fidl.h>
#include <fidl/fuchsia.math/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/fidl.h>
#include <fidl/fuchsia.sysmem2/cpp/test_base.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/sync/cpp/completion.h>

#include <mutex>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/vulkan/swapchain/display_coordinator_listener.h"
#include "src/lib/vulkan/swapchain/image_pipe_surface_display.h"

namespace image_pipe_swapchain {
namespace {

const fuchsia_hardware_display_types::DisplayId kTestDisplayId(42);

TEST(DisplayCoordinatorListenerTest, OnVsync2AndOnConfigLatchedForwardArguments) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  std::optional<fuchsia_hardware_display_types::DisplayId> vsync2_display_id;
  std::optional<zx::time> vsync2_timestamp;
  std::optional<fuchsia_hardware_display::VsyncAckCookie> vsync2_cookie;

  std::optional<fuchsia_hardware_display_types::DisplayId> latch_display_id;
  std::optional<zx::time> latch_timestamp;
  std::optional<fuchsia_hardware_display::ConfigStamp> latch_stamp;

  DisplayCoordinatorListener listener(
      std::move(listener_server), /*on_displays_changed=*/nullptr, /*on_vsync=*/nullptr,
      /*on_vsync2=*/
      [&](fuchsia_hardware_display_types::DisplayId display_id, zx::time timestamp,
          fuchsia_hardware_display::VsyncAckCookie cookie) {
        vsync2_display_id = display_id;
        vsync2_timestamp = timestamp;
        vsync2_cookie = cookie;
      },
      /*on_config_latched=*/
      [&](fuchsia_hardware_display_types::DisplayId display_id, zx::time timestamp,
          fuchsia_hardware_display::ConfigStamp stamp) {
        latch_display_id = display_id;
        latch_timestamp = timestamp;
        latch_stamp = stamp;
      },
      /*on_client_ownership_change=*/nullptr, *loop.dispatcher());

  fidl::SyncClient<fuchsia_hardware_display::CoordinatorListener> client(
      std::move(listener_client));
  ASSERT_TRUE(client
                  ->OnConfigLatched({kTestDisplayId, zx::time_monotonic(1234),
                                     fuchsia_hardware_display::ConfigStamp(7)})
                  .is_ok());
  ASSERT_TRUE(client
                  ->OnVsync2({kTestDisplayId, zx::time_monotonic(5678),
                              fuchsia_hardware_display::VsyncAckCookie(9)})
                  .is_ok());

  loop.RunUntilIdle();

  ASSERT_TRUE(latch_display_id.has_value());
  EXPECT_EQ(*latch_display_id, kTestDisplayId);
  EXPECT_EQ(*latch_timestamp, zx::time(1234));
  EXPECT_EQ(latch_stamp->value(), 7u);

  ASSERT_TRUE(vsync2_display_id.has_value());
  EXPECT_EQ(*vsync2_display_id, kTestDisplayId);
  EXPECT_EQ(*vsync2_timestamp, zx::time(5678));
  EXPECT_EQ(vsync2_cookie->value(), 9u);
}

TEST(DisplayCoordinatorListenerTest, NullCallbacksDoNotCrash) {
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  auto [listener_client, listener_server] =
      fidl::Endpoints<fuchsia_hardware_display::CoordinatorListener>::Create();

  DisplayCoordinatorListener listener(std::move(listener_server),
                                      /*on_displays_changed=*/nullptr,
                                      /*on_vsync=*/nullptr,
                                      /*on_vsync2=*/nullptr,
                                      /*on_config_latched=*/nullptr,
                                      /*on_client_ownership_change=*/nullptr, *loop.dispatcher());

  fidl::SyncClient<fuchsia_hardware_display::CoordinatorListener> client(
      std::move(listener_client));
  ASSERT_TRUE(client->OnDisplaysChanged({{.added = {}, .removed = {}}}).is_ok());
  ASSERT_TRUE(client
                  ->OnVsync({kTestDisplayId, zx::time_monotonic(100),
                             fuchsia_hardware_display::ConfigStamp(1),
                             fuchsia_hardware_display::VsyncAckCookie(2)})
                  .is_ok());
  ASSERT_TRUE(client
                  ->OnVsync2({kTestDisplayId, zx::time_monotonic(200),
                              fuchsia_hardware_display::VsyncAckCookie(3)})
                  .is_ok());
  ASSERT_TRUE(client
                  ->OnConfigLatched({kTestDisplayId, zx::time_monotonic(300),
                                     fuchsia_hardware_display::ConfigStamp(4)})
                  .is_ok());
  ASSERT_TRUE(client->OnClientOwnershipChange({{.has_ownership = true}}).is_ok());

  loop.RunUntilIdle();
}

class FakeSysmemAllocator final : public fidl::testing::TestBase<fuchsia_sysmem2::Allocator> {
 public:
  void SetDebugClientInfo(SetDebugClientInfoRequest& request,
                          SetDebugClientInfoCompleter::Sync& completer) override {}

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Sysmem Allocator call: " << name;
  }

  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_sysmem2::Allocator> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {
    ADD_FAILURE() << "Unexpected unknown Sysmem Allocator method: " << metadata.method_ordinal;
  }
};

class FakeCoordinator final
    : public fidl::testing::TestBase<fuchsia_hardware_display::Coordinator> {
 public:
  struct SetVsyncEnabledCall {
    fuchsia_hardware_display_types::DisplayId display_id;
    bool enabled;
  };

  void SetVsyncEnabled(SetVsyncEnabledRequest& request,
                       SetVsyncEnabledCompleter::Sync& completer) override {
    std::scoped_lock lock(mutex_);
    set_vsync_enabled_calls_.push_back({request.display_id(), request.enabled()});
    set_vsync_enabled_called_.Signal();
  }

  void AcknowledgeVsync(AcknowledgeVsyncRequest& request,
                        AcknowledgeVsyncCompleter::Sync& completer) override {
    std::scoped_lock lock(mutex_);
    acked_cookies_.push_back(request.cookie());
    if (expected_cookie_.has_value() && request.cookie() == *expected_cookie_) {
      expected_cookie_acked_.Signal();
    }
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Coordinator call: " << name;
  }

  void WaitForSetVsyncEnabled() { set_vsync_enabled_called_.Wait(); }

  void ExpectAckCookie(uint64_t cookie) {
    std::scoped_lock lock(mutex_);
    expected_cookie_acked_.Reset();
    expected_cookie_ = cookie;
  }

  void WaitForExpectedAckCookie() { expected_cookie_acked_.Wait(); }

  std::vector<SetVsyncEnabledCall> TakeSetVsyncEnabledCalls() {
    std::scoped_lock lock(mutex_);
    return set_vsync_enabled_calls_;
  }

  std::vector<uint64_t> TakeAckedCookies() {
    std::scoped_lock lock(mutex_);
    return acked_cookies_;
  }

 private:
  std::mutex mutex_;
  std::vector<SetVsyncEnabledCall> set_vsync_enabled_calls_;
  std::vector<uint64_t> acked_cookies_;
  std::optional<uint64_t> expected_cookie_;
  libsync::Completion set_vsync_enabled_called_;
  libsync::Completion expected_cookie_acked_;
};

class FakeDisplayProvider final
    : public fidl::testing::TestBase<fuchsia_hardware_display::Provider> {
 public:
  FakeDisplayProvider(async_dispatcher_t* dispatcher, FakeCoordinator* coordinator)
      : dispatcher_(dispatcher), coordinator_(coordinator) {}

  void OpenCoordinator(OpenCoordinatorRequest& request,
                       OpenCoordinatorCompleter::Sync& completer) override {
    ASSERT_TRUE(request.coordinator().has_value());
    ASSERT_TRUE(request.coordinator_listener().has_value());
    coordinator_binding_ =
        fidl::BindServer(dispatcher_, std::move(*request.coordinator()), coordinator_);
    listener_client_.Bind(std::move(*request.coordinator_listener()));

    fuchsia_hardware_display::Info display_info;
    display_info.id(kTestDisplayId);
    display_info.modes({fuchsia_hardware_display_types::Mode{{
        .active_area = fuchsia_math::SizeU{{.width = 640, .height = 480}},
        .refresh_rate_millihertz = 60'000,
    }}});
    display_info.pixel_format({fuchsia_images2::PixelFormat::kB8G8R8A8});
    display_info.max_layer_count(1);

    ASSERT_TRUE(
        listener_client_->OnDisplaysChanged({{.added = {std::move(display_info)}, .removed = {}}})
            .is_ok());
    completer.Reply(fit::ok());
  }

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) override {
    ADD_FAILURE() << "Unexpected Provider call: " << name;
  }

  fidl::SyncClient<fuchsia_hardware_display::CoordinatorListener>& listener_client() {
    return listener_client_;
  }

 private:
  async_dispatcher_t* const dispatcher_;
  FakeCoordinator* const coordinator_;
  std::optional<fidl::ServerBindingRef<fuchsia_hardware_display::Coordinator>> coordinator_binding_;
  fidl::SyncClient<fuchsia_hardware_display::CoordinatorListener> listener_client_;
};

TEST(ImagePipeSurfaceDisplayTest, InitDisablesVsyncAndAcksNonZeroCookies) {
  async::Loop server_loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(server_loop.StartThread("fake-display-server"), ZX_OK);

  FakeSysmemAllocator fake_sysmem;
  FakeCoordinator fake_coordinator;
  FakeDisplayProvider fake_provider(server_loop.dispatcher(), &fake_coordinator);

  auto [sysmem_client, sysmem_server] = fidl::Endpoints<fuchsia_sysmem2::Allocator>::Create();
  auto [provider_client, provider_server] =
      fidl::Endpoints<fuchsia_hardware_display::Provider>::Create();

  fidl::BindServer(server_loop.dispatcher(), std::move(sysmem_server), &fake_sysmem);
  fidl::BindServer(server_loop.dispatcher(), std::move(provider_server), &fake_provider);

  {
    ImagePipeSurfaceDisplay surface;
    ASSERT_TRUE(surface.InitWithProviders(std::move(sysmem_client), std::move(provider_client)));

    // `InitWithProviders()` must opt into split events with VSync disabled.
    fake_coordinator.WaitForSetVsyncEnabled();
    const auto set_vsync_calls = fake_coordinator.TakeSetVsyncEnabledCalls();
    ASSERT_EQ(set_vsync_calls.size(), 1u);
    EXPECT_EQ(set_vsync_calls[0].display_id, kTestDisplayId);
    EXPECT_FALSE(set_vsync_calls[0].enabled);

    // Send zero and non-zero cookies on both legacy `OnVsync` and `OnVsync2`.
    // Wait on the last non-zero cookie so all preceding events are fenced in FIFO order.
    fake_coordinator.ExpectAckCookie(22);
    ASSERT_TRUE(fake_provider.listener_client()
                    ->OnVsync({kTestDisplayId, zx::time_monotonic(1000),
                               fuchsia_hardware_display::ConfigStamp(1),
                               fuchsia_hardware_display::VsyncAckCookie(0)})
                    .is_ok());
    ASSERT_TRUE(fake_provider.listener_client()
                    ->OnVsync({kTestDisplayId, zx::time_monotonic(2000),
                               fuchsia_hardware_display::ConfigStamp(1),
                               fuchsia_hardware_display::VsyncAckCookie(11)})
                    .is_ok());
    ASSERT_TRUE(fake_provider.listener_client()
                    ->OnVsync2({kTestDisplayId, zx::time_monotonic(3000),
                                fuchsia_hardware_display::VsyncAckCookie(0)})
                    .is_ok());
    ASSERT_TRUE(fake_provider.listener_client()
                    ->OnVsync2({kTestDisplayId, zx::time_monotonic(4000),
                                fuchsia_hardware_display::VsyncAckCookie(22)})
                    .is_ok());

    fake_coordinator.WaitForExpectedAckCookie();
    EXPECT_EQ(fake_coordinator.TakeAckedCookies(), (std::vector<uint64_t>{11u, 22u}));
  }

  server_loop.Shutdown();
}

}  // namespace
}  // namespace image_pipe_swapchain
