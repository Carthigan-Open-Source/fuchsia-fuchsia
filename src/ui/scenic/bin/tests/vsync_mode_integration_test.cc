// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.ui.composition/cpp/fidl.h>
#include <fidl/fuchsia.ui.display.singleton/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async/cpp/executor.h>
#include <lib/diagnostics/reader/cpp/archive_reader.h>
#include <lib/ui/scenic/cpp/view_creation_tokens.h>
#include <lib/ui/scenic/cpp/view_identity.h>

#include <memory>
#include <optional>
#include <string>
#include <vector>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/ui/testing/ui_test_realm/ui_test_realm.h"

namespace scenic_impl {
namespace {

using fuchsia_ui_composition::ContentId;
using fuchsia_ui_composition::Flatland;
using fuchsia_ui_composition::FlatlandDisplay;
using fuchsia_ui_composition::ParentViewportStatus;
using fuchsia_ui_composition::ParentViewportWatcher;
using fuchsia_ui_composition::TransformId;
using fuchsia_ui_display_singleton::VsyncSource;

class FlatlandEventHandler : public fidl::AsyncEventHandler<Flatland> {
 public:
  void OnFramePresented(fidl::Event<Flatland::OnFramePresented>&) override { ++frames_presented_; }
  void OnNextFrameBegin(fidl::Event<Flatland::OnNextFrameBegin>&) override { ++next_frame_begins_; }
  void OnError(fidl::Event<Flatland::OnError>& event) override {
    has_error_ = true;
    ADD_FAILURE() << "Flatland error: " << static_cast<uint32_t>(event.error());
  }
  void on_fidl_error(fidl::UnbindInfo error) override {
    has_error_ = true;
    ADD_FAILURE() << "Flatland FIDL error: " << error.FormatDescription();
  }
  void handle_unknown_event(fidl::UnknownEventMetadata<Flatland>) override {}

  uint32_t frames_presented() const { return frames_presented_; }
  uint32_t next_frame_begins() const { return next_frame_begins_; }
  bool has_error() const { return has_error_; }

 private:
  uint32_t frames_presented_ = 0;
  uint32_t next_frame_begins_ = 0;
  bool has_error_ = false;
};

class VsyncSourceEventHandler : public fidl::AsyncEventHandler<VsyncSource> {
 public:
  void OnVsync(fidl::Event<VsyncSource::OnVsync>& event) override {
    ++vsync_count_;
    last_timestamp_ = event.timestamp();
  }
  void on_fidl_error(fidl::UnbindInfo error) override {
    has_error_ = true;
    ADD_FAILURE() << "VsyncSource FIDL error: " << error.FormatDescription();
  }

  uint32_t vsync_count() const { return vsync_count_; }
  zx_time_t last_timestamp() const { return last_timestamp_; }
  bool has_error() const { return has_error_; }

 private:
  uint32_t vsync_count_ = 0;
  zx_time_t last_timestamp_ = 0;
  bool has_error_ = false;
};

class ScenicVsyncModeIntegrationTest : public gtest::RealLoopFixture {
 protected:
  void SetUpRealm() {
    ui_testing::UITestRealm::Config config;
    config.use_scene_owner = false;
    config.renderer = ui_testing::UITestRealm::RendererType::NULL_RENDERER;

    realm_.emplace(config);
    realm_->Build();
    exposed_services_ = realm_->CloneExposedServicesDirectory();

    scenic_moniker_ =
        "realm_builder:" + realm_->realm_root()->component().GetChildName() + "/scenic";

    // Connect FlatlandDisplay + Flatland and present one solid-fill frame so fake-display-stack
    // latches an initial config and Scenic completes display initialization.
    auto [display_client, display_server] = *fidl::CreateEndpoints<FlatlandDisplay>();
    ASSERT_EQ(ZX_OK, exposed_services_->Connect(FlatlandDisplay::kDiscoverableName,
                                                display_server.TakeChannel()));
    flatland_display_.Bind(std::move(display_client));

    auto [flatland_client, flatland_server] = *fidl::CreateEndpoints<Flatland>();
    ASSERT_EQ(ZX_OK, exposed_services_->Connect(Flatland::kDiscoverableName,
                                                flatland_server.TakeChannel()));
    flatland_.Bind(std::move(flatland_client), dispatcher(), &flatland_events_);

    auto [child_token, parent_token] = scenic::cpp::ViewCreationTokenPair::New();
    auto [child_watcher_client, child_watcher_server] =
        *fidl::CreateEndpoints<fuchsia_ui_composition::ChildViewWatcher>();
    ASSERT_TRUE(flatland_display_
                    ->SetContent({{.token = std::move(parent_token),
                                   .child_view_watcher = std::move(child_watcher_server)}})
                    .is_ok());

    auto [parent_watcher_client, parent_watcher_server] =
        *fidl::CreateEndpoints<ParentViewportWatcher>();
    ASSERT_TRUE(flatland_
                    ->CreateView2({{.token = std::move(child_token),
                                    .view_identity = scenic::cpp::NewViewIdentityOnCreation(),
                                    .parent_viewport_watcher = std::move(parent_watcher_server)}})
                    .is_ok());

    // Present the empty view and wait until it is connected to the display before presenting
    // content. FlatlandDisplay::SetContent() and Flatland::Present() run on separate Flatland
    // threads, so presenting content immediately can race ahead of SetContent(), get skipped as an
    // empty initial frame, and fire OnFramePresented before fake-display-stack latches a config.
    ASSERT_NO_FATAL_FAILURE(BlockingPresent());

    std::optional<ParentViewportStatus> parent_status;
    bool watcher_error = false;
    bool got_status = false;
    fidl::Client<ParentViewportWatcher> parent_watcher(std::move(parent_watcher_client),
                                                       dispatcher());
    while (!watcher_error && !flatland_events_.has_error() &&
           parent_status != ParentViewportStatus::kConnectedToDisplay) {
      got_status = false;
      parent_watcher->GetStatus().Then([&](fidl::Result<ParentViewportWatcher::GetStatus>& result) {
        got_status = true;
        if (result.is_ok()) {
          parent_status = result->status();
        } else {
          watcher_error = true;
          ADD_FAILURE() << "ParentViewportWatcher::GetStatus failed: "
                        << result.error_value().FormatDescription();
        }
      });
      RunLoopUntil([&] { return got_status || flatland_events_.has_error(); });
    }
    ASSERT_FALSE(watcher_error);
    ASSERT_FALSE(flatland_events_.has_error());

    const TransformId kRootTransform(1);
    const ContentId kRectContent(1);
    ASSERT_TRUE(flatland_->CreateTransform(kRootTransform).is_ok());
    ASSERT_TRUE(flatland_->SetRootTransform(kRootTransform).is_ok());
    ASSERT_TRUE(flatland_->CreateFilledRect(kRectContent).is_ok());
    ASSERT_TRUE(
        flatland_
            ->SetSolidFill({{.rect_id = kRectContent,
                             .color = {{.red = 1.f, .green = 0.f, .blue = 0.f, .alpha = 1.f}},
                             .size = {{.width = 64, .height = 64}}}})
            .is_ok());
    ASSERT_TRUE(
        flatland_->SetContent({{.transform_id = kRootTransform, .content_id = kRectContent}})
            .is_ok());
    ASSERT_NO_FATAL_FAILURE(BlockingPresent());

    auto [vsync_client, vsync_server] = *fidl::CreateEndpoints<VsyncSource>();
    ASSERT_EQ(ZX_OK, exposed_services_->Connect(VsyncSource::kDiscoverableName,
                                                vsync_server.TakeChannel()));
    vsync_source_.Bind(std::move(vsync_client), dispatcher(), &vsync_events_);
  }

  void TearDown() override {
    vsync_source_ = {};
    flatland_ = {};
    flatland_display_ = {};
    exposed_services_.reset();
    if (realm_.has_value()) {
      bool teardown_complete = false;
      realm_->Teardown([&](fit::result<fuchsia::component::Error>) { teardown_complete = true; });
      RunLoopUntil([&] { return teardown_complete; });
      realm_.reset();
    }
    gtest::RealLoopFixture::TearDown();
  }

  std::optional<diagnostics::reader::InspectData> ReadScenicInspect() {
    const std::string selector =
        diagnostics::reader::SanitizeMonikerForSelectors(scenic_moniker_) + ":root";
    diagnostics::reader::ArchiveReader reader(dispatcher(), {selector});
    fpromise::result<std::vector<diagnostics::reader::InspectData>, std::string> result;
    async::Executor executor(dispatcher());
    executor.schedule_task(
        reader.SnapshotInspectUntilPresent({scenic_moniker_})
            .then([&](fpromise::result<std::vector<diagnostics::reader::InspectData>, std::string>&
                          res) { result = std::move(res); }));
    RunLoopUntil([&] { return result.is_ok() || result.is_error(); });
    if (result.is_error() || result.value().size() != 1) {
      return std::nullopt;
    }
    return std::move(result.value()[0]);
  }

  std::optional<bool> ReadVsyncTicksRequested() {
    auto data = ReadScenicInspect();
    if (!data.has_value()) {
      return std::nullopt;
    }
    const auto& value =
        data->GetByPath({"root", "scenic", "DisplayManager", "vsync_ticks_requested"});
    if (!value.IsBool()) {
      return std::nullopt;
    }
    return value.GetBool();
  }

  std::optional<std::string> ReadOverallHealth() {
    auto data = ReadScenicInspect();
    if (!data.has_value()) {
      return std::nullopt;
    }
    const auto& value = data->GetByPath({"root", "health", "overall_health"});
    if (!value.IsString()) {
      return std::nullopt;
    }
    return value.GetString();
  }

  void BlockingPresent() {
    const uint32_t expected_frames = flatland_events_.frames_presented() + 1;
    const uint32_t expected_begins = flatland_events_.next_frame_begins() + 1;
    ASSERT_TRUE(flatland_->Present({}).is_ok());
    RunLoopUntil([this, expected_frames, expected_begins] {
      return (flatland_events_.frames_presented() >= expected_frames &&
              flatland_events_.next_frame_begins() >= expected_begins) ||
             flatland_events_.has_error();
    });
    ASSERT_FALSE(flatland_events_.has_error());
  }

  void ExpectGetLastVsyncSucceeds() {
    bool got_reply = false;
    vsync_source_->GetLastVsync().Then([&](fidl::Result<VsyncSource::GetLastVsync>& result) {
      got_reply = true;
      ASSERT_TRUE(result.is_ok()) << result.error_value().FormatDescription();
      EXPECT_GT(result->timestamp().get(), 0);
      EXPECT_GT(result->vsync_period(), 0);
    });
    RunLoopUntil([&] { return got_reply; });
  }

  std::optional<ui_testing::UITestRealm> realm_;
  std::unique_ptr<sys::ServiceDirectory> exposed_services_;
  std::string scenic_moniker_;
  fidl::SyncClient<FlatlandDisplay> flatland_display_;
  FlatlandEventHandler flatland_events_;
  fidl::Client<Flatland> flatland_;
  VsyncSourceEventHandler vsync_events_;
  fidl::Client<VsyncSource> vsync_source_;
};

TEST_F(ScenicVsyncModeIntegrationTest, FixedRateDisplayKeepsVsyncTicksRequestedAndDeliversVsync) {
  ASSERT_NO_FATAL_FAILURE(SetUpRealm());

  // On a fixed-rate display (fake-display), Scenic keeps hardware VSync ticks requested
  // continuously even with zero `VsyncSource` subscribers, and Flatland presents via
  // `OnConfigLatched`.
  EXPECT_EQ(ReadVsyncTicksRequested(), true);
  EXPECT_EQ(ReadOverallHealth(), "NOT_UNHEALTHY");

  // `GetLastVsync()` returns a valid monotonic timestamp and positive period.
  ASSERT_NO_FATAL_FAILURE(ExpectGetLastVsyncSucceeds());

  // Enabling `VsyncSource` delivers `OnVsync` ticks, and disabling keeps ticks requested on
  // fixed-rate displays.
  ASSERT_TRUE(vsync_source_->SetVsyncEnabled(true).is_ok());
  RunLoopUntil([this] { return vsync_events_.vsync_count() >= 1 || vsync_events_.has_error(); });
  ASSERT_FALSE(vsync_events_.has_error());
  EXPECT_GT(vsync_events_.last_timestamp(), 0);
  EXPECT_EQ(ReadVsyncTicksRequested(), true);

  ASSERT_TRUE(vsync_source_->SetVsyncEnabled(false).is_ok());
  ASSERT_NO_FATAL_FAILURE(ExpectGetLastVsyncSucceeds());
  EXPECT_EQ(ReadVsyncTicksRequested(), true);
  EXPECT_EQ(ReadOverallHealth(), "NOT_UNHEALTHY");
}

}  // namespace
}  // namespace scenic_impl
