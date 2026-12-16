// Copyright 2015 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_APP_H_
#define SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_APP_H_

#include <fidl/fuchsia.io/cpp/markers.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fit/function.h>

#include "src/lib/fxl/macros.h"
#include "src/ui/bin/virtual_keyboard_manager/focus_dispatcher.h"
#include "src/ui/bin/virtual_keyboard_manager/virtual_keyboard_coordinator.h"

namespace virtual_keyboard_manager {

// Class for serving various input and graphics related APIs.
class App {
 public:
  App(async_dispatcher_t* dispatcher, component::OutgoingDirectory* outgoing,
      fidl::UnownedClientEnd<fuchsia_io::Directory> svc, fit::closure quit_callback);
  ~App() = default;

 private:
  // Exits the loop, terminating the RootPresenter process.
  void Exit() { quit_callback_(); }

  const fit::closure quit_callback_;

  // Coordinates virtual keyboard state changes between
  // `fuchsia.input.virtualkeyboard.Controller`s and the
  // `fuchsia.input.virtualkeyboard.Manager`.
  FidlBoundVirtualKeyboardCoordinator virtual_keyboard_coordinator_;

  // Used to dispatch the focus change messages to interested downstream clients.
  FocusDispatcher focus_dispatcher_;

  FXL_DISALLOW_COPY_AND_ASSIGN(App);
};

}  // namespace virtual_keyboard_manager

#endif  // SRC_UI_BIN_VIRTUAL_KEYBOARD_MANAGER_APP_H_
