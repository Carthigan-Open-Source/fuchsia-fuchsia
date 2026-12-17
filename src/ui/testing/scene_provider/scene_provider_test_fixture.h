// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_TEST_FIXTURE_H_
#define SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_TEST_FIXTURE_H_

#include <fidl/fuchsia.element/cpp/fidl.h>
#include <fidl/fuchsia.session.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.test.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/zx/eventpair.h>
#include <zircon/compiler.h>

#include <memory>
#include <mutex>
#include <optional>
#include <string>

#include "src/lib/testing/loop_fixture/real_loop_fixture.h"
#include "src/ui/testing/scene_provider/scene_provider.h"

namespace ui_testing {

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
  void SetPresentRootViewError(std::optional<fuchsia_session_scene::PresentRootViewError> error);
  void SetCloseChannelOnPresentRootView(bool close);
  void SetRootViewRef(zx::eventpair view_ref);
  int present_root_view_count() const;

  fidl::ProtocolHandler<fuchsia_session_scene::Manager> GetHandler(async_dispatcher_t* dispatcher);

  // |fuchsia.session.scene.Manager|
  void SetRootView(SetRootViewRequest& request, SetRootViewCompleter::Sync& completer) override;

  // |fuchsia.session.scene.Manager|
  void PresentRootViewLegacy(PresentRootViewLegacyRequest& request,
                             PresentRootViewLegacyCompleter::Sync& completer) override;

  // |fuchsia.session.scene.Manager|
  void PresentRootView(PresentRootViewRequest& request,
                       PresentRootViewCompleter::Sync& completer) override;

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

fuchsia_ui_views::ViewportCreationToken MakeViewportCreationToken();

class SceneProviderTest : public gtest::RealLoopFixture {
 protected:
  void SetUp() override;
  void TearDown() override;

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

}  // namespace ui_testing

#endif  // SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_TEST_FIXTURE_H_
