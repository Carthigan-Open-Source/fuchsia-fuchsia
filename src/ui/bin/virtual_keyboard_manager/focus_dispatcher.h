// Copyright 2021 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_FOCUS_DISPATCHER_H_
#define SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_FOCUS_DISPATCHER_H_

#include <fidl/fuchsia.io/cpp/markers.h>
#include <fidl/fuchsia.ui.focus/cpp/fidl.h>
#include <fidl/fuchsia.ui.keyboard.focus/cpp/fidl.h>
#include <lib/async/dispatcher.h>

#include "src/lib/fxl/memory/weak_ptr.h"
#include "src/ui/bin/virtual_keyboard_manager/focus_listener.h"

namespace virtual_keyboard_manager {

// Forwards the focus change messages from fuchsia.ui.focus.FocusChainListener to
// fuchsia.ui.keyboard.focus.Controller.
//
// When constructed, it registers itself as a handler for `OnFocusChange`
// notifications from `fuchsia.ui.focus.FocusChainListener`.
//
// When a focus change notification comes in, the information about the most precise
// view reference is forwarded on to `fuchsia.ui.keyboard.focus.Controller.Notify`,
// and to `local_focus_listener`.
class FocusDispatcher : public fidl::Server<fuchsia_ui_focus::FocusChainListener> {
 public:
  // Makes a new `FocusDispatcher`.
  //
  // * `dispatcher` is the synchronized dispatcher for FIDL bindings and clients.
  // * `svc` is the incoming service directory used to connect to focus protocols.
  // * `local_focus_listener` is the local object which should receive focus updates.
  FocusDispatcher(async_dispatcher_t* dispatcher, fidl::UnownedClientEnd<fuchsia_io::Directory> svc,
                  fxl::WeakPtr<FocusListener> local_focus_listener);

  // Implements `fuchsia.ui.focus.FocusChainListener`.
  //
  // When an `OnFocusChange` message arrives, it is sent to `keyboard.focus.Controller.Notify`.
  void OnFocusChange(OnFocusChangeRequest& request,
                     OnFocusChangeCompleter::Sync& completer) override;

 private:
  class ControllerEventHandler
      : public fidl::AsyncEventHandler<fuchsia_ui_keyboard_focus::Controller> {
   public:
    explicit ControllerEventHandler(FocusDispatcher* parent) : parent_(parent) {}
    void on_fidl_error(fidl::UnbindInfo error) override;

   private:
    FocusDispatcher* parent_;
  };

  // Declared before `keyboard_focus_ctl_` so it outlives the client.
  ControllerEventHandler keyboard_focus_ctl_event_handler_{this};

  // A client-side connection to Controller.
  fidl::Client<fuchsia_ui_keyboard_focus::Controller> keyboard_focus_ctl_;

  // A server-side binding to FocusChainListener.
  // Declared after `keyboard_focus_ctl_` so server bindings unbind before any
  // in-flight `Controller::Notify` callbacks holding `Completer::Async` are canceled.
  fidl::ServerBindingGroup<fuchsia_ui_focus::FocusChainListener> focus_chain_listeners_;

  // Reference to a local object which is also interested in focus changes.
  fxl::WeakPtr<FocusListener> local_focus_listener_;
};

}  // namespace virtual_keyboard_manager

#endif  // SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_FOCUS_DISPATCHER_H_
