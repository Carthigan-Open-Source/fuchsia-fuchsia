// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/focus_dispatcher.h"

#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/eventpair.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <utility>

#include "src/ui/bin/virtual_keyboard_manager/focus_listener.h"

namespace virtual_keyboard_manager {

void FocusDispatcher::ControllerEventHandler::on_fidl_error(fidl::UnbindInfo error) {
  FX_LOGS(WARNING) << "Unable to connect to fuchsia.ui.keyboard.focus.Controller: " << error;
  parent_->keyboard_focus_ctl_ = {};
}

FocusDispatcher::FocusDispatcher(async_dispatcher_t* dispatcher,
                                 fidl::UnownedClientEnd<fuchsia_io::Directory> svc,
                                 fxl::WeakPtr<FocusListener> local_focus_listener)
    : local_focus_listener_(std::move(local_focus_listener)) {
  ZX_ASSERT(dispatcher != nullptr);

  // Connect to `fuchsia.ui.keyboard.focus.Controller`.
  if (auto client_end = component::ConnectAt<fuchsia_ui_keyboard_focus::Controller>(svc);
      client_end.is_ok()) {
    keyboard_focus_ctl_.Bind(std::move(*client_end), dispatcher,
                             &keyboard_focus_ctl_event_handler_);
  } else {
    FX_LOGS(WARNING) << "Unable to connect to fuchsia.ui.keyboard.focus.Controller: "
                     << client_end.status_string();
  }

  // Connect to `fuchsia.ui.focus.FocusChainListenerRegistry`, then send it
  // a client-side handle to `fuchsia.ui.focus.FocusChainListener`.
  if (auto registry = component::ConnectAt<fuchsia_ui_focus::FocusChainListenerRegistry>(svc);
      registry.is_ok()) {
    auto [listener_client, listener_server] =
        fidl::Endpoints<fuchsia_ui_focus::FocusChainListener>::Create();
    focus_chain_listeners_.AddBinding(dispatcher, std::move(listener_server), this,
                                      fidl::kIgnoreBindingClosure);
    if (auto res = fidl::Call(*registry)->Register({{.listener = std::move(listener_client)}});
        res.is_error()) {
      FX_LOGS(WARNING) << "Unable to connect to fuchsia.ui.focus.FocusChainListenerRegistry: "
                       << res.error_value();
    }
  } else {
    FX_LOGS(WARNING) << "Unable to connect to fuchsia.ui.focus.FocusChainListenerRegistry: "
                     << registry.status_string();
  }
}

void FocusDispatcher::OnFocusChange(OnFocusChangeRequest& request,
                                    OnFocusChangeCompleter::Sync& completer) {
  if (request.focus_chain().focus_chain().has_value()) {
    auto& focus_chain = request.focus_chain().focus_chain().value();
    if (focus_chain.empty()) {
      FX_LOGS(ERROR) << "OnFocusChange: empty focus chain - should not happen";
    } else {
      auto& last_view_ref = focus_chain.back();

      if (local_focus_listener_) {
        zx::eventpair dup;
        if (zx_status_t status = last_view_ref.reference().duplicate(ZX_RIGHT_SAME_RIGHTS, &dup);
            status == ZX_OK) {
          local_focus_listener_->NotifyFocusChange(fuchsia_ui_views::ViewRef(std::move(dup)));
        } else {
          FX_LOGS(ERROR) << "FocusDispatcher::OnFocusChange: failed to duplicate ViewRef: "
                         << zx_status_get_string(status);
        }
      } else {
        FX_LOGS(ERROR) << "FocusDispatcher::OnFocusChange: missing local_focus_listener_.";
      }

      if (keyboard_focus_ctl_.is_valid()) {
        // Use `ThenExactlyOnce()` so `completer.Reply()` still runs if `on_fidl_error()`
        // resets `keyboard_focus_ctl_` before the callback runs; safe because only `completer`
        // is captured.
        keyboard_focus_ctl_->Notify({{.view_ref = std::move(last_view_ref)}})
            .ThenExactlyOnce(
                [completer = completer.ToAsync()](
                    fidl::Result<fuchsia_ui_keyboard_focus::Controller::Notify>& result) mutable {
                  if (result.is_ok()) {
                    FX_LOGS(DEBUG) << "FocusDispatcher::OnFocusChange: notify succeeded.";
                  } else {
                    FX_LOGS(WARNING) << "FocusDispatcher::OnFocusChange: notify failed: "
                                     << result.error_value();
                  }
                  completer.Reply();
                });
        return;
      }
    }
  }
  completer.Reply();
}

}  // namespace virtual_keyboard_manager
