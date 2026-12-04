// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/tests/fakes/fake_keyboard_focus_controller.h"

#include <lib/syslog/cpp/macros.h>
#include <zircon/assert.h>

namespace virtual_keyboard_manager {
namespace testing {

using fuchsia_ui_keyboard_focus::Controller;
using fuchsia_ui_views::ViewRef;

FakeKeyboardFocusController::FakeKeyboardFocusController(async_dispatcher_t* dispatcher)
    : dispatcher_(dispatcher) {}

FakeKeyboardFocusController::FakeKeyboardFocusController(
    async_dispatcher_t* dispatcher, component::testing::ServiceDirectoryProvider& svc_provider)
    : dispatcher_(dispatcher) {
  ZX_ASSERT(svc_provider.AddProtocol<Controller>(GetHandler()).is_ok());
}

fidl::ProtocolHandler<Controller> FakeKeyboardFocusController::GetHandler() {
  return bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure);
}

void FakeKeyboardFocusController::SetOnNotify(
    std::function<void(const ViewRef& view_ref)> callback) {
  on_notify_callback_ = std::move(callback);
}

void FakeKeyboardFocusController::Notify(NotifyRequest& request, NotifyCompleter::Sync& completer) {
  num_calls_++;
  if (on_notify_callback_) {
    on_notify_callback_(request.view_ref());
  }
  if (defer_notify_response_) {
    deferred_completer_ = completer.ToAsync();
  } else {
    completer.Reply();
  }
}

}  // namespace testing
}  // namespace virtual_keyboard_manager
