// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_manager.h"

#include <lib/syslog/cpp/macros.h>
#include <zircon/errors.h>
#include <zircon/types.h>

#include <utility>

#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {

VirtualKeyboardManager::VirtualKeyboardManager(
    fxl::WeakPtr<VirtualKeyboardCoordinator> coordinator,
    fuchsia_input_virtualkeyboard::TextType initial_text_type)
    : coordinator_(std::move(coordinator)) {
  pending_config_ = KeyboardConfig{.text_type = initial_text_type, .is_visible = false};
}

void VirtualKeyboardManager::WatchTypeAndVisibility(
    WatchTypeAndVisibilityCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__;
  if (watch_completer_.has_value()) {
    // The caller has violated the constraints of the protocol. Report the error
    // to the coordinator. The coordinator will close the connection, and destroy
    // this VirtualKeyboardManager.
    watch_completer_->Close(ZX_ERR_BAD_STATE);
    watch_completer_.reset();
    completer.Close(ZX_ERR_BAD_STATE);
    if (coordinator_) {
      coordinator_->NotifyManagerError(ZX_ERR_BAD_STATE);
    } else {
      FX_LOGS(WARNING) << "Ignoring redundant WatchTypeAndVisibility() call";
    }
    return;
  }

  watch_completer_ = completer.ToAsync();
  MaybeNotifyWatcher();
}

void VirtualKeyboardManager::Notify(NotifyRequest& request, NotifyCompleter::Sync& completer) {
  FX_LOGS(INFO) << __FUNCTION__ << " is_visible=" << request.is_visible();
  if (coordinator_) {
    coordinator_->NotifyVisibilityChange(request.is_visible(), request.reason());
  } else {
    FX_LOGS(WARNING) << "Ignoring Notify() call: no `coordinator_`";
  }
  completer.Reply();
}

void VirtualKeyboardManager::SetTypeAndVisibility(fuchsia_input_virtualkeyboard::TextType text_type,
                                                  bool is_visible) {
  const KeyboardConfig proposed_config = {.text_type = text_type, .is_visible = is_visible};
  if (last_sent_config_ != proposed_config) {
    pending_config_ = proposed_config;
    MaybeNotifyWatcher();
  } else {
    pending_config_.reset();
  }
}

void VirtualKeyboardManager::SetVisibility(bool is_visible) {
  FX_DCHECK(pending_config_.has_value() || last_sent_config_.has_value());
  const KeyboardConfig proposed_config = {
      .text_type = pending_config_.has_value() ? pending_config_.value().text_type
                   : last_sent_config_.has_value()
                       ? last_sent_config_.value().text_type
                       : fuchsia_input_virtualkeyboard::TextType::kAlphanumeric,
      .is_visible = is_visible};
  if (last_sent_config_ != proposed_config) {
    pending_config_ = proposed_config;
    MaybeNotifyWatcher();
  } else {
    pending_config_.reset();
  }
}

void VirtualKeyboardManager::MaybeNotifyWatcher() {
  if (watch_completer_.has_value() && pending_config_.has_value()) {
    auto completer = std::move(*watch_completer_);
    watch_completer_.reset();
    auto config = *pending_config_;
    last_sent_config_ = config;
    pending_config_.reset();
    completer.Reply({{.text_type = config.text_type, .is_visible = config.is_visible}});
  }
}

}  // namespace virtual_keyboard_manager
