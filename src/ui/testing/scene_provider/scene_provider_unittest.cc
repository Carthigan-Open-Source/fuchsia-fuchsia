// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/testing/scene_provider/scene_provider.h"

#include <fidl/fuchsia.element/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/wire.h>
#include <fidl/fuchsia.session.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.app/cpp/fidl.h>
#include <fidl/fuchsia.ui.observation.geometry/cpp/fidl.h>
#include <fidl/fuchsia.ui.test.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/cpp/task.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/channel.h>
#include <lib/zx/eventpair.h>
#include <zircon/assert.h>
#include <zircon/compiler.h>
#include <zircon/types.h>

#include <memory>
#include <mutex>
#include <optional>
#include <string>

#include <gtest/gtest.h>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"

namespace ui_testing {
namespace {

template <typename Protocol>
class ErrorRecorder : public fidl::AsyncEventHandler<Protocol> {
 public:
  void on_fidl_error(fidl::UnbindInfo error) override { error_ = error; }

  bool has_error() const { return error_.has_value(); }
  std::string FormatError() const { return error_.has_value() ? error_->FormatDescription() : ""; }

 private:
  std::optional<fidl::UnbindInfo> error_;
};

class FakeSceneManager : public fidl::Server<fuchsia_session_scene::Manager> {
 public:
  void SetPresentRootViewError(std::optional<fuchsia_session_scene::PresentRootViewError> error) {
    std::scoped_lock lock(mutex_);
    present_root_view_error_ = error;
  }

  void SetCloseChannelOnPresentRootView(bool close) {
    std::scoped_lock lock(mutex_);
    close_channel_on_present_root_view_ = close;
  }

  void SetRootViewRef(zx::eventpair view_ref) {
    std::scoped_lock lock(mutex_);
    root_view_ref_ = std::move(view_ref);
  }

  int present_root_view_count() const {
    std::scoped_lock lock(mutex_);
    return present_root_view_count_;
  }

  fidl::ProtocolHandler<fuchsia_session_scene::Manager> GetHandler(async_dispatcher_t* dispatcher) {
    return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
  }

  // |fuchsia.session.scene.Manager|
  void SetRootView(SetRootViewRequest& request, SetRootViewCompleter::Sync& completer) override {
    std::optional<zx::eventpair> view_ref;
    {
      std::scoped_lock lock(mutex_);
      view_ref = std::move(root_view_ref_);
      root_view_ref_.reset();
    }

    if (view_ref.has_value()) {
      completer.Reply(fit::ok(fuchsia_session_scene::ManagerSetRootViewResponse(
          fuchsia_ui_views::ViewRef(std::move(*view_ref)))));
      return;
    }

    completer.Reply(fit::error(fuchsia_session_scene::PresentRootViewError::kInternalError));
  }

  // |fuchsia.session.scene.Manager|
  void PresentRootViewLegacy(PresentRootViewLegacyRequest& request,
                             PresentRootViewLegacyCompleter::Sync& completer) override {
    completer.Reply(fit::error(fuchsia_session_scene::PresentRootViewError::kInternalError));
  }

  // |fuchsia.session.scene.Manager|
  void PresentRootView(PresentRootViewRequest& request,
                       PresentRootViewCompleter::Sync& completer) override {
    std::optional<fuchsia_session_scene::PresentRootViewError> error;
    bool close_channel = false;
    {
      std::scoped_lock lock(mutex_);
      present_root_view_count_++;
      error = present_root_view_error_;
      close_channel = close_channel_on_present_root_view_;
    }

    if (close_channel) {
      completer.Close(ZX_ERR_PEER_CLOSED);
      return;
    }

    if (error.has_value()) {
      completer.Reply(fit::error(*error));
      return;
    }

    completer.Reply(fit::ok());
  }

 private:
  mutable std::mutex mutex_;
  std::optional<fuchsia_session_scene::PresentRootViewError> present_root_view_error_
      __TA_GUARDED(mutex_);
  bool close_channel_on_present_root_view_ __TA_GUARDED(mutex_) = false;
  int present_root_view_count_ __TA_GUARDED(mutex_) = 0;
  std::optional<zx::eventpair> root_view_ref_ __TA_GUARDED(mutex_);

  // Declared last so bindings are destroyed before other members.
  fidl::ServerBindingGroup<fuchsia_session_scene::Manager> bindings_;
};

fuchsia_ui_views::ViewportCreationToken MakeViewportCreationToken() {
  zx::channel client, server;
  ZX_ASSERT(zx::channel::create(0, &client, &server) == ZX_OK);
  return fuchsia_ui_views::ViewportCreationToken(std::move(client));
}

class SceneProviderTest : public gtest::RealLoopFixture {
 protected:
  void SetUp() override {
    gtest::RealLoopFixture::SetUp();

    // Run `FakeSceneManager` on its own thread because `SceneProvider` uses
    // `fidl::SyncClient<fuchsia_session_scene::Manager>`.
    server_loop_.StartThread("fake-scene-manager-loop");

    auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    libsync::Completion server_ready;
    async::PostTask(server_loop_.dispatcher(), [this, root_server = std::move(root_server),
                                                &server_ready] mutable {
      fake_scene_manager_ = std::make_unique<FakeSceneManager>();
      outgoing_ = std::make_unique<component::OutgoingDirectory>(server_loop_.dispatcher());
      ZX_ASSERT(outgoing_
                    ->AddUnmanagedProtocol<fuchsia_session_scene::Manager>(
                        fake_scene_manager_->GetHandler(server_loop_.dispatcher()))
                    .is_ok());
      ZX_ASSERT(outgoing_->Serve(std::move(root_server)).is_ok());
      server_ready.Signal();
    });
    server_ready.Wait();

    auto [svc_client, svc_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    fidl::OneWayStatus status =
        fidl::WireCall(root_client)
            ->Open("svc",
                   fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory,
                   {}, svc_server.TakeChannel());
    ASSERT_TRUE(status.ok());

    scene_provider_ = std::make_unique<SceneProvider>(dispatcher(), std::move(svc_client));

    auto [controller_client, controller_server] =
        fidl::Endpoints<fuchsia_ui_test_scene::Controller>::Create();
    scene_provider_->GetSceneControllerHandler()(std::move(controller_server));
    controller_.Bind(std::move(controller_client), dispatcher(), &controller_errors_);

    auto [presenter_client, presenter_server] =
        fidl::Endpoints<fuchsia_element::GraphicalPresenter>::Create();
    scene_provider_->GetGraphicalPresenterHandler()(std::move(presenter_server));
    presenter_.Bind(std::move(presenter_client), dispatcher(), &presenter_errors_);
  }

  void TearDown() override {
    controller_ = {};
    presenter_ = {};
    scene_provider_.reset();
    RunLoopUntilIdle();

    libsync::Completion server_stopped;
    async::PostTask(server_loop_.dispatcher(), [this, &server_stopped] {
      outgoing_.reset();
      fake_scene_manager_.reset();
      server_stopped.Signal();
    });
    server_stopped.Wait();

    server_loop_.Quit();
    server_loop_.JoinThreads();

    gtest::RealLoopFixture::TearDown();
  }

  FakeSceneManager& fake_scene_manager() { return *fake_scene_manager_; }
  fidl::Client<fuchsia_ui_test_scene::Controller>& controller() { return controller_; }
  const ErrorRecorder<fuchsia_ui_test_scene::Controller>& controller_errors() const {
    return controller_errors_;
  }
  fidl::Client<fuchsia_element::GraphicalPresenter>& presenter() { return presenter_; }
  const ErrorRecorder<fuchsia_element::GraphicalPresenter>& presenter_errors() const {
    return presenter_errors_;
  }

 private:
  async::Loop server_loop_{&kAsyncLoopConfigNoAttachToCurrentThread};
  std::unique_ptr<FakeSceneManager> fake_scene_manager_;
  std::unique_ptr<component::OutgoingDirectory> outgoing_;

  std::unique_ptr<SceneProvider> scene_provider_;
  ErrorRecorder<fuchsia_ui_test_scene::Controller> controller_errors_;
  fidl::Client<fuchsia_ui_test_scene::Controller> controller_;
  ErrorRecorder<fuchsia_element::GraphicalPresenter> presenter_errors_;
  fidl::Client<fuchsia_element::GraphicalPresenter> presenter_;
};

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

TEST_F(SceneProviderTest, PresentClientViewFailureStillCountsViewAndWakesWatcher) {
  fake_scene_manager().SetPresentRootViewError(
      fuchsia_session_scene::PresentRootViewError::kInternalError);

  bool watch_completed = false;
  controller()->WatchViewPresentation().Then(
      [&](fidl::Result<fuchsia_ui_test_scene::Controller::WatchViewPresentation>& result) {
        EXPECT_TRUE(result.is_ok()) << result.error_value();
        watch_completed = true;
      });
  RunLoopUntilIdle();
  ASSERT_FALSE(watch_completed);

  ASSERT_TRUE(controller()
                  ->PresentClientView({{.viewport_creation_token = MakeViewportCreationToken()}})
                  .is_ok());
  RunLoopUntil([&] { return watch_completed; });

  EXPECT_TRUE(watch_completed);
  EXPECT_EQ(fake_scene_manager().present_root_view_count(), 1);
  EXPECT_FALSE(controller_errors().has_error()) << controller_errors().FormatError();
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
