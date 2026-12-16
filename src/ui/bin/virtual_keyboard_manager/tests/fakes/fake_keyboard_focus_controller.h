// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_TESTS_FAKES_FAKE_KEYBOARD_FOCUS_CONTROLLER_H_
#define SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_TESTS_FAKES_FAKE_KEYBOARD_FOCUS_CONTROLLER_H_

#include <fidl/fuchsia.ui.keyboard.focus/cpp/fidl.h>
#include <fidl/fuchsia.ui.keyboard.focus/cpp/test_base.h>
#include <fidl/fuchsia.ui.views/cpp/fidl.h>
#include <lib/async/dispatcher.h>
#include <lib/component/testing/cpp/service_directory_provider.h>

#include <functional>
#include <optional>

namespace virtual_keyboard_manager::testing {

// A fake server for "fuchsia.ui.keyboard.focus.Controller".
//
// It does very little: it can be bound as a server for this protocol, responds with a success on
// each call to Notify (the only method), and keeps a count on how many times Notify has been
// called.
class FakeKeyboardFocusController
    : public fidl::testing::TestBase<fuchsia_ui_keyboard_focus::Controller> {
 public:
  explicit FakeKeyboardFocusController(async_dispatcher_t* dispatcher);

  // Creates a new fake keyboard focus controller, and registers it with `svc_provider`.
  FakeKeyboardFocusController(async_dispatcher_t* dispatcher,
                              component::testing::ServiceDirectoryProvider& svc_provider);

  ~FakeKeyboardFocusController() override = default;

  // Call to get a working handler for this protocol.  It still needs to be exposed as a service.
  fidl::ProtocolHandler<fuchsia_ui_keyboard_focus::Controller> GetHandler();

  // Sets a callback to be invoked when a `Notify` call is received.  The callback will be passed
  // the value of the ViewRef that was forwarded.
  void SetOnNotify(std::function<void(const fuchsia_ui_views::ViewRef&)> on_notify_callback);

  void NotImplemented_(const std::string& name, fidl::CompleterBase& completer) final {
    completer.Close(ZX_ERR_NOT_SUPPORTED);
  }

  // Implements `fuchsia.ui.keyboard.focus.Controller.Notify`.
  void Notify(NotifyRequest& request, NotifyCompleter::Sync& completer) override;

  // Returns the number of calls issued to this fake.
  int num_calls() const { return num_calls_; }

  // Control whether Notify calls should be responded to immediately.
  void SetDeferNotifyResponse(bool defer) { defer_notify_response_ = defer; }

  // Completes a deferred Notify call.
  void CompleteNotify() {
    if (deferred_completer_.has_value()) {
      auto completer = std::move(*deferred_completer_);
      deferred_completer_.reset();
      completer.Reply();
    }
  }

 private:
  async_dispatcher_t* const dispatcher_;
  int num_calls_{};
  std::function<void(const fuchsia_ui_views::ViewRef& received_view_ref)> on_notify_callback_;
  bool defer_notify_response_{false};
  // Declared before `bindings_` so `bindings_` unbinds before dropping any deferred completer.
  std::optional<NotifyCompleter::Async> deferred_completer_;
  fidl::ServerBindingGroup<fuchsia_ui_keyboard_focus::Controller> bindings_;
};

}  // namespace virtual_keyboard_manager::testing

#endif  // SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_TESTS_FAKES_FAKE_KEYBOARD_FOCUS_CONTROLLER_H_
