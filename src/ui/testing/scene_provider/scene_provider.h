// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_H_
#define SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_H_

#include <fidl/fuchsia.element/cpp/fidl.h>
#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.session.scene/cpp/fidl.h>
#include <fidl/fuchsia.ui.test.scene/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>

#include <optional>
#include <vector>

namespace ui_testing {

class FakeViewController : public fidl::Server<fuchsia_element::ViewController> {
 public:
  explicit FakeViewController(async_dispatcher_t* dispatcher,
                              fidl::ServerEnd<fuchsia_element::ViewController> view_controller,
                              fit::function<void()> dismiss)
      : dismiss_(std::move(dismiss)),
        binding_(dispatcher, std::move(view_controller), this, fidl::kIgnoreBindingClosure) {}
  ~FakeViewController() override = default;

  // |fuchsia.element.ViewController|
  void Dismiss(DismissCompleter::Sync& completer) override;

 private:
  fit::function<void()> dismiss_;
  // Declared last so the binding is destroyed before other members.
  fidl::ServerBinding<fuchsia_element::ViewController> binding_;
};

class SceneProvider : public fidl::Server<fuchsia_ui_test_scene::Controller>,
                      public fidl::Server<fuchsia_element::GraphicalPresenter> {
 public:
  explicit SceneProvider(async_dispatcher_t* dispatcher,
                         fidl::ClientEnd<fuchsia_io::Directory> svc);
  ~SceneProvider() override = default;

  // |fuchsia.ui.test.scene.Controller|
  void AttachClientView(AttachClientViewRequest& request,
                        AttachClientViewCompleter::Sync& completer) override;

  // |fuchsia.ui.test.scene.Controller|
  void PresentClientView(PresentClientViewRequest& request,
                         PresentClientViewCompleter::Sync& completer) override;

  // |fuchsia.ui.test.scene.Controller|
  void RegisterViewTreeWatcher(RegisterViewTreeWatcherRequest& request,
                               RegisterViewTreeWatcherCompleter::Sync& completer) override;

  // |fuchsia.ui.test.scene.Controller|
  void WatchViewPresentation(WatchViewPresentationCompleter::Sync& completer) override;

  // |fuchsia.element.GraphicalPresenter|
  void PresentView(PresentViewRequest& request, PresentViewCompleter::Sync& completer) override;

  // Returns a scene controller protocol handler bound to this object.
  fidl::ProtocolHandler<fuchsia_ui_test_scene::Controller> GetSceneControllerHandler();

  // Returns a graphical presenter protocol handler bound to this object.
  fidl::ProtocolHandler<fuchsia_element::GraphicalPresenter> GetGraphicalPresenterHandler();

  // Drops the existing view.
  void DismissView();

 private:
  // Calls a registered view presentation watcher if there was at least one
  // View `Present()`-ed, as counted by way of any of the following presentation
  // methods:
  //   * `fuchsia.ui.test.scene.Controller/AttachClientView()`
  //   * `fuchsia.ui.test.scene.Controller/PresentClientView()`
  //   * `fuchsia.element.GraphicalPresenter/PresentView()`
  void NotifyViewPresentationWatcher();

  async_dispatcher_t* dispatcher_;
  fidl::ClientEnd<fuchsia_io::Directory> svc_;
  fidl::SyncClient<fuchsia_session_scene::Manager> scene_manager_;
  std::optional<FakeViewController> fake_view_controller_;
  fidl::Client<fuchsia_element::AnnotationController> annotation_controller_;

  // A registered view presentation watcher, if any, as registered through
  // `fuchsia.ui.test.scene.Controller/WatchViewPresentation()`.
  std::optional<WatchViewPresentationCompleter::Async> view_presentation_completer_;
  // Duplicate `WatchViewPresentation()` requests are ignored per the FIDL
  // protocol contract, so their completers are held here unreplied instead of
  // being dropped (which would close the client's channel). Unbounded by design
  // in this test-only server.
  std::vector<WatchViewPresentationCompleter::Async> ignored_watch_completers_;

  // The number of views that have been `Present()`-ed but not yet communicated
  // to any registered view presentation watcher via the
  // `view_presentation_completer_`.
  //
  // This count is incremented once any of the following presentation methods
  // completes:
  //   * `fuchsia.ui.test.scene.Controller/AttachClientView()`
  //   * `fuchsia.ui.test.scene.Controller/PresentClientView()`
  //   * `fuchsia.element.GraphicalPresenter/PresentView()`
  //
  // This count is decremented any time `view_presentation_completer_` is replied to.
  uint32_t pending_presented_view_count_ = 0;

  // Declared last so bindings are destroyed before other members.
  fidl::ServerBindingGroup<fuchsia_ui_test_scene::Controller> scene_controller_bindings_;
  fidl::ServerBindingGroup<fuchsia_element::GraphicalPresenter> graphical_presenter_bindings_;
};

}  // namespace ui_testing

#endif  // SRC_UI_TESTING_SCENE_PROVIDER_SCENE_PROVIDER_H_
