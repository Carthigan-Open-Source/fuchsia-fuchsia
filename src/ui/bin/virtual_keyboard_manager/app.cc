// Copyright 2015 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/bin/virtual_keyboard_manager/app.h"

#include <lib/syslog/cpp/macros.h>

#include <utility>

namespace virtual_keyboard_manager {

App::App(async_dispatcher_t* dispatcher, component::OutgoingDirectory* outgoing,
         fidl::UnownedClientEnd<fuchsia_io::Directory> svc, fit::closure quit_callback)
    : quit_callback_(std::move(quit_callback)),
      virtual_keyboard_coordinator_(dispatcher, outgoing),
      focus_dispatcher_(dispatcher, svc, virtual_keyboard_coordinator_.GetWeakPtr()) {
  FX_DCHECK(dispatcher);
  FX_DCHECK(outgoing);
}

}  // namespace virtual_keyboard_manager
