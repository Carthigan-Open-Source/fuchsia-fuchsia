// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/testing/scene_provider/scene_provider_test_fixture.h"

#include <fidl/fuchsia.io/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zx/channel.h>
#include <zircon/assert.h>

#include <utility>

#include <gtest/gtest.h>

namespace ui_testing {

void FakeSceneManager::SetPresentRootViewError(
    std::optional<fuchsia_session_scene::PresentRootViewError> error) {
  std::scoped_lock lock(mutex_);
  present_root_view_error_ = error;
}

void FakeSceneManager::SetCloseChannelOnPresentRootView(bool close) {
  std::scoped_lock lock(mutex_);
  close_channel_on_present_root_view_ = close;
}

void FakeSceneManager::SetRootViewRef(zx::eventpair view_ref) {
  std::scoped_lock lock(mutex_);
  root_view_ref_ = std::move(view_ref);
}

int FakeSceneManager::present_root_view_count() const {
  std::scoped_lock lock(mutex_);
  return present_root_view_count_;
}

fidl::ProtocolHandler<fuchsia_session_scene::Manager> FakeSceneManager::GetHandler(
    async_dispatcher_t* dispatcher) {
  return bindings_.CreateHandler(this, dispatcher, fidl::kIgnoreBindingClosure);
}

void FakeSceneManager::SetRootView(SetRootViewRequest& request,
                                   SetRootViewCompleter::Sync& completer) {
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

void FakeSceneManager::PresentRootViewLegacy(PresentRootViewLegacyRequest& request,
                                             PresentRootViewLegacyCompleter::Sync& completer) {
  completer.Reply(fit::error(fuchsia_session_scene::PresentRootViewError::kInternalError));
}

void FakeSceneManager::PresentRootView(PresentRootViewRequest& request,
                                       PresentRootViewCompleter::Sync& completer) {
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

fuchsia_ui_views::ViewportCreationToken MakeViewportCreationToken() {
  zx::channel client, server;
  ZX_ASSERT(zx::channel::create(0, &client, &server) == ZX_OK);
  return fuchsia_ui_views::ViewportCreationToken(std::move(client));
}

void SceneProviderTest::SetUp() {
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
                 fuchsia_io::wire::kPermReadable | fuchsia_io::wire::Flags::kProtocolDirectory, {},
                 svc_server.TakeChannel());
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

void SceneProviderTest::TearDown() {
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

}  // namespace ui_testing
