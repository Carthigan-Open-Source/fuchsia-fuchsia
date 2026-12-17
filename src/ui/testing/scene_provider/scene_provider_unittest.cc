// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.element/cpp/fidl.h>
#include <fidl/fuchsia.session.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.app/cpp/fidl.h>
#include <fidl/fuchsia.ui.observation.geometry/cpp/fidl.h>
#include <fidl/fuchsia.ui.test.scene/cpp/fidl.h>
#include <lib/zx/eventpair.h>
#include <zircon/types.h>

#include <utility>

#include <gtest/gtest.h>

#include "src/ui/testing/scene_provider/scene_provider_test_fixture.h"

namespace ui_testing {
namespace {

TEST_F(SceneProviderTest, WatchViewPresentationIgnoresDuplicateCallAndKeepsChannelOpen) {
  bool watch1_completed = false;
  bool watch2_completed = false;

  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch1_completed = true;
      });
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        watch2_completed = true;
      });

  RunLoopUntilIdle();
  EXPECT_FALSE(watch1_completed);
  EXPECT_FALSE(watch2_completed);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();

  ASSERT_TRUE(controller()
                  ->PresentClientView({{.viewport_creation_token = MakeViewportCreationToken()}})
                  .is_ok());
  RunLoopUntil([&] { return watch1_completed; });
  RunLoopUntilIdle();

  EXPECT_TRUE(watch1_completed);
  EXPECT_FALSE(watch2_completed);
  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 1);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();

  // Verify the channel stays open and the ignored duplicate is not promoted to
  // the active watcher once the slot frees.
  ASSERT_TRUE(controller()
                  ->PresentClientView({{.viewport_creation_token = MakeViewportCreationToken()}})
                  .is_ok());
  bool watch3_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch3_completed = true;
      });
  RunLoopUntil([&] { return watch3_completed; });
  RunLoopUntilIdle();

  EXPECT_TRUE(watch3_completed);
  EXPECT_FALSE(watch2_completed);
  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 2);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
}

TEST_F(SceneProviderTest, PresentViewFailureRepliesInvalidArgsAndDoesNotWakeWatcher) {
  fake_scene_manager().SetPresentRootViewError(
      fuchsia_session_scene::PresentRootViewError::kInternalError);

  bool watch_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        watch_completed = true;
      });
  RunLoopUntilIdle();
  ASSERT_FALSE(watch_completed);

  fuchsia_element::ViewSpec view_spec;
  view_spec.viewport_creation_token(MakeViewportCreationToken());

  bool present_completed = false;
  presenter()
      ->PresentView({std::move(view_spec), {}, {}})
      .Then([&](fidl::Result<fuchsia_element::GraphicalPresenter::PresentView>& result) {
        present_completed = true;
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error());
        EXPECT_EQ(result.error_value().domain_error(),
                  fuchsia_element::PresentViewError::kInvalidArgs);
      });

  RunLoopUntil([&] { return present_completed; });
  RunLoopUntilIdle();

  EXPECT_TRUE(present_completed);
  EXPECT_FALSE(watch_completed);
  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 1);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
  EXPECT_FALSE(presenter_errors().has_error()) << presenter_errors().FormatError();
}

TEST_F(SceneProviderTest, PresentViewTransportFailureRepliesInvalidArgsAndDoesNotWakeWatcher) {
  fake_scene_manager().SetCloseChannelOnPresentRootView(true);

  bool watch_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        watch_completed = true;
      });
  RunLoopUntilIdle();
  ASSERT_FALSE(watch_completed);

  fuchsia_element::ViewSpec view_spec;
  view_spec.viewport_creation_token(MakeViewportCreationToken());

  bool present_completed = false;
  presenter()
      ->PresentView({std::move(view_spec), {}, {}})
      .Then([&](fidl::Result<fuchsia_element::GraphicalPresenter::PresentView>& result) {
        present_completed = true;
        ASSERT_TRUE(result.is_error());
        ASSERT_TRUE(result.error_value().is_domain_error());
        EXPECT_EQ(result.error_value().domain_error(),
                  fuchsia_element::PresentViewError::kInvalidArgs);
      });

  RunLoopUntil([&] { return present_completed; });
  RunLoopUntilIdle();

  EXPECT_TRUE(present_completed);
  EXPECT_FALSE(watch_completed);
  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 1);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
  EXPECT_FALSE(presenter_errors().has_error()) << presenter_errors().FormatError();
}

TEST_F(SceneProviderTest, PresentViewSuccessWakesWatchersBeforeAndAfterPresent) {
  // Watch sent before PresentView().
  bool watch_before_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch_before_completed = true;
      });
  RunLoopUntilIdle();
  ASSERT_FALSE(watch_before_completed);

  fuchsia_element::ViewSpec view_spec_before;
  view_spec_before.viewport_creation_token(MakeViewportCreationToken());

  bool present_before_completed = false;
  presenter()
      ->PresentView({std::move(view_spec_before), {}, {}})
      .Then([&](fidl::Result<fuchsia_element::GraphicalPresenter::PresentView>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        present_before_completed = true;
      });
  RunLoopUntil([&] { return present_before_completed && watch_before_completed; });

  // Watch sent after PresentView().
  fuchsia_element::ViewSpec view_spec_after;
  view_spec_after.viewport_creation_token(MakeViewportCreationToken());

  bool present_after_completed = false;
  presenter()
      ->PresentView({std::move(view_spec_after), {}, {}})
      .Then([&](fidl::Result<fuchsia_element::GraphicalPresenter::PresentView>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        present_after_completed = true;
      });
  RunLoopUntil([&] { return present_after_completed; });

  bool watch_after_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch_after_completed = true;
      });
  RunLoopUntil([&] { return watch_after_completed; });

  bool watch_extra_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        watch_extra_completed = true;
      });
  RunLoopUntilIdle();
  EXPECT_FALSE(watch_extra_completed);

  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 2);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
  EXPECT_FALSE(presenter_errors().has_error()) << presenter_errors().FormatError();
}

TEST_F(SceneProviderTest, AttachClientViewRepliesViewRefKoidAndWakesWatcher) {
  zx::eventpair view_ref_control, view_ref;
  ASSERT_EQ(zx::eventpair::create(0, &view_ref_control, &view_ref), ZX_OK);
  zx_info_handle_basic_t info{};
  ASSERT_EQ(view_ref.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr), ZX_OK);
  fake_scene_manager().SetRootViewRef(std::move(view_ref));

  bool watch_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch_completed = true;
      });
  RunLoopUntilIdle();
  ASSERT_FALSE(watch_completed);

  auto [view_provider_client, view_provider_server] =
      fidl::Endpoints<fuchsia_ui_app::ViewProvider>::Create();
  bool attach_completed = false;
  controller()
      ->AttachClientView({{.view_provider = std::move(view_provider_client)}})
      .Then([&](fidl::Result<fuchsia_ui_test_scene::Controller::AttachClientView>& result) {
        attach_completed = true;
        ASSERT_TRUE(result.is_ok()) << result.error_value();
        EXPECT_EQ(result->view_ref_koid(), info.koid);
      });
  RunLoopUntil([&] { return attach_completed && watch_completed; });

  EXPECT_TRUE(attach_completed);
  EXPECT_TRUE(watch_completed);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
}

TEST_F(SceneProviderTest, RegisterViewTreeWatcherRepliesWhenRegistryUnavailable) {
  auto [watcher_client, watcher_server] =
      fidl::Endpoints<fuchsia_ui_observation_geometry::ViewTreeWatcher>::Create();

  bool register_completed = false;
  controller()
      ->RegisterViewTreeWatcher({std::move(watcher_server)})
      .Then([&](fidl::Result<fuchsia_ui_test_scene::Controller::RegisterViewTreeWatcher>& result) {
        register_completed = true;
        EXPECT_TRUE(result.is_ok()) << result.error_value();
      });
  RunLoopUntil([&] { return register_completed; });

  EXPECT_TRUE(register_completed);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
}

}  // namespace
}  // namespace ui_testing
