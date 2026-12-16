// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/testing/scene_provider/scene_provider.h"

#include <fidl/fuchsia.ui.observation.test/cpp/fidl.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>

#include "src/lib/fsl/handles/object_info.h"

namespace ui_testing {

void FakeViewController::Dismiss(DismissCompleter::Sync& completer) { dismiss_(); }

SceneProvider::SceneProvider(async_dispatcher_t* dispatcher,
                             fidl::ClientEnd<fuchsia_io::Directory> svc)
    : dispatcher_(dispatcher), svc_(std::move(svc)) {
  auto scene_manager_connect = component::ConnectAt<fuchsia_session_scene::Manager>(svc_);
  FX_CHECK(scene_manager_connect.is_ok()) << "Failed to connect to fuchsia.session.scene.Manager: "
                                          << scene_manager_connect.status_string();
  scene_manager_.Bind(std::move(*scene_manager_connect));
}

void SceneProvider::AttachClientView(AttachClientViewRequest& request,
                                     AttachClientViewCompleter::Sync& completer) {
  FX_LOGS(INFO) << "Attach client view";

  FX_CHECK(request.view_provider().has_value()) << "Missing view provider";

  auto result = scene_manager_->SetRootView({std::move(*request.view_provider())});
  FX_CHECK(result.is_ok()) << "Failed to set root view: " << result.error_value();
  fuchsia_ui_views::ViewRef client_view_ref = std::move(result->view_ref());

  pending_presented_view_count_++;
  NotifyViewPresentationWatcher();

  completer.Reply(fsl::GetKoid(client_view_ref.reference().get()));
}

void SceneProvider::PresentClientView(PresentClientViewRequest& request,
                                      PresentClientViewCompleter::Sync& completer) {
  FX_CHECK(request.viewport_creation_token().has_value()) << "Missing viewport creation token";

  auto result = scene_manager_->PresentRootView({std::move(*request.viewport_creation_token())});
  if (result.is_error()) {
    FX_LOGS(ERROR) << "fuchsia.session.scene.Manager/PresentRootView error: "
                   << result.error_value();
    // Count the view even on error: `PresentClientView()` is one-way, so the
    // caller learns of the failure only from this log.
    // TODO(https://fxbug.dev/594834045): Decide whether to fail instead.
  }

  FX_LOGS(INFO) << "Requested to present client view";

  pending_presented_view_count_++;
  NotifyViewPresentationWatcher();
}

void SceneProvider::RegisterViewTreeWatcher(RegisterViewTreeWatcherRequest& request,
                                            RegisterViewTreeWatcherCompleter::Sync& completer) {
  // Register the client's view tree watcher.
  auto observer_registry_connect =
      component::ConnectAt<fuchsia_ui_observation_test::Registry>(svc_);
  FX_CHECK(observer_registry_connect.is_ok())
      << "Failed to connect to fuchsia.ui.observation.test.Registry: "
      << observer_registry_connect.status_string();
  fidl::SyncClient observer_registry(std::move(*observer_registry_connect));
  auto result = observer_registry->RegisterGlobalViewTreeWatcher({std::move(request.watcher())});
  if (result.is_error()) {
    FX_LOGS(WARNING) << "Failed to register global view tree watcher: " << result.error_value();
  }

  completer.Reply();
}

void SceneProvider::WatchViewPresentation(WatchViewPresentationCompleter::Sync& completer) {
  if (view_presentation_completer_.has_value()) {
    FX_LOGS(ERROR)
        << "Received a WatchViewPresentation request while a prior one was still pending. Ignoring the request.";
    ignored_watch_completers_.push_back(completer.ToAsync());
    return;
  }

  view_presentation_completer_ = completer.ToAsync();
  NotifyViewPresentationWatcher();
}

void SceneProvider::NotifyViewPresentationWatcher() {
  if (pending_presented_view_count_ == 0 || !view_presentation_completer_.has_value()) {
    return;
  }

  view_presentation_completer_->Reply();
  view_presentation_completer_.reset();
  pending_presented_view_count_--;
}

// TODO(https://fxbug.dev/42064159): Refactor to accommodate Flatland + Geometry
// Observation.
void SceneProvider::PresentView(PresentViewRequest& request,
                                PresentViewCompleter::Sync& completer) {
  if (request.annotation_controller().is_valid()) {
    annotation_controller_ = fidl::Client<fuchsia_element::AnnotationController>(
        std::move(request.annotation_controller()), dispatcher_);
  }

  if (request.view_controller_request().is_valid()) {
    fake_view_controller_.emplace(dispatcher_, std::move(request.view_controller_request()),
                                  [this] { this->DismissView(); });
  }

  // TODO(https://fxbug.dev/42057396): Register client's scoped view tree watcher, if
  // requested.

  if (request.view_spec().viewport_creation_token().has_value()) {
    auto result = scene_manager_->PresentRootView(
        {std::move(*request.view_spec().viewport_creation_token())});
    if (result.is_error()) {
      FX_LOGS(ERROR) << "fuchsia.session.scene.Manager/PresentRootView error: "
                     << result.error_value();
      completer.Reply(fit::error(fuchsia_element::PresentViewError::kInvalidArgs));
      return;
    }
  } else {
    FX_LOGS(FATAL) << "Invalid view spec";
  }

  pending_presented_view_count_++;
  NotifyViewPresentationWatcher();

  completer.Reply(fit::ok());
}

fidl::ProtocolHandler<fuchsia_ui_test_scene::Controller>
SceneProvider::GetSceneControllerHandler() {
  return scene_controller_bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure);
}

fidl::ProtocolHandler<fuchsia_element::GraphicalPresenter>
SceneProvider::GetGraphicalPresenterHandler() {
  return graphical_presenter_bindings_.CreateHandler(this, dispatcher_,
                                                     fidl::kIgnoreBindingClosure);
}

void SceneProvider::DismissView() {
  FX_LOGS(FATAL)
      << "Dismissing views on flatland is not yet supported (https://fxbug.dev/42065735)";
}

}  // namespace ui_testing
