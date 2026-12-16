// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_controller.h"

#include <lib/syslog/cpp/macros.h>
#include <zircon/types.h>

#include <utility>

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {

FidlBoundVirtualKeyboardController::FidlBoundVirtualKeyboardController(
    fxl::WeakPtr<VirtualKeyboardCoordinator> coordinator, zx_koid_t view_koid,
    fuchsia_input_virtualkeyboard::TextType text_type)
    : coordinator_(std::move(coordinator)),
      view_koid_(view_koid),
      text_type_(text_type),
      want_visible_(false) {}

FidlBoundVirtualKeyboardController::~FidlBoundVirtualKeyboardController() {}

void FidlBoundVirtualKeyboardController::SetTextType(SetTextTypeRequest& request,
                                                     SetTextTypeCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__;
  text_type_ = request.text_type();
  NotifyCoordinator();
}

void FidlBoundVirtualKeyboardController::RequestShow(RequestShowCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__;
  want_visible_ = true;
  NotifyCoordinator();
  MaybeNotifyWatcher();
}

void FidlBoundVirtualKeyboardController::RequestHide(RequestHideCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__;
  want_visible_ = false;
  NotifyCoordinator();
  MaybeNotifyWatcher();
}

void FidlBoundVirtualKeyboardController::WatchVisibility(
    WatchVisibilityCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__;
  if (watch_completer_.has_value()) {
    // Called with a watch already active. Resend the current value, so that
    // the old call doesn't hang forever.
    FX_DCHECK(last_sent_visible_ == want_visible_);
    auto old_completer = std::move(*watch_completer_);
    watch_completer_.reset();
    watch_completer_ = completer.ToAsync();
    old_completer.Reply({{.is_visible = want_visible_}});
  } else {
    watch_completer_ = completer.ToAsync();
    MaybeNotifyWatcher();
  }
}

void FidlBoundVirtualKeyboardController::OnUserAction(UserAction action) {
  switch (action) {
    case UserAction::HIDE_KEYBOARD:
      want_visible_ = false;
      break;
    case UserAction::SHOW_KEYBOARD:
      want_visible_ = true;
      break;
  }
  MaybeNotifyWatcher();
}

void FidlBoundVirtualKeyboardController::MaybeNotifyWatcher() {
  FX_LOGS(INFO) << __FUNCTION__;
  FX_LOGS(DEBUG) << __FUNCTION__ << " want_visible_=" << want_visible_ << " last_sent_visibile_="
                 << (last_sent_visible_.has_value()
                         ? (last_sent_visible_.value() ? "true" : "false")
                         : "(unset)");
  if (watch_completer_.has_value() && want_visible_ != last_sent_visible_) {
    auto completer = std::move(*watch_completer_);
    watch_completer_.reset();
    last_sent_visible_ = want_visible_;
    completer.Reply({{.is_visible = want_visible_}});
  }
}

void FidlBoundVirtualKeyboardController::NotifyCoordinator() {
  if (coordinator_) {
    coordinator_->RequestTypeAndVisibility(view_koid_, text_type_, want_visible_);
  } else {
    FX_LOGS(WARNING) << "Ignoring RequestShow()/RequestHide(): no `coordinator_`";
  }
}

}  // namespace virtual_keyboard_manager
