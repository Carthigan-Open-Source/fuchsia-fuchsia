// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.settings/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <stdlib.h>
#include <zircon/assert.h>

#include <vector>

class SetUIAccessibility : public fidl::Server<fuchsia_settings::Accessibility> {
 public:
  explicit SetUIAccessibility(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {}

  fidl::ProtocolHandler<fuchsia_settings::Accessibility> GetHandler() {
    return bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure);
  }

  // |fuchsia.settings.Accessibility|
  void Watch(WatchCompleter::Sync& completer) override {
    // Watch() will response immediately for the first call, otherwise Watch()
    // will hang until AccessibilitySettings is updated. Because this fake
    // setui service does not support Set(), store the completer without
    // replying so the channel stays open.
    if (!is_first_watch_call_) {
      pending_watch_completers_.push_back(completer.ToAsync());
      return;
    }

    is_first_watch_call_ = false;

    // just return default settings.
    completer.Reply(fuchsia_settings::AccessibilitySettings{});
  }

  // |fuchsia.settings.Accessibility|
  void Set(SetRequest& request, SetCompleter::Sync& completer) override {
    // Do nothing. Store the completer so the channel stays open.
    pending_set_completers_.push_back(completer.ToAsync());
  }

 private:
  async_dispatcher_t* dispatcher_;
  bool is_first_watch_call_ = true;
  std::vector<WatchCompleter::Async> pending_watch_completers_;
  std::vector<SetCompleter::Async> pending_set_completers_;
  fidl::ServerBindingGroup<fuchsia_settings::Accessibility> bindings_;
};

int main(int argc, const char** argv) {
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  SetUIAccessibility set_ui_accessibility(loop.dispatcher());
  component::OutgoingDirectory outgoing(loop.dispatcher());

  ZX_ASSERT(
      outgoing
          .AddUnmanagedProtocol<fuchsia_settings::Accessibility>(set_ui_accessibility.GetHandler())
          .is_ok());
  ZX_ASSERT(outgoing.ServeFromStartupInfo().is_ok());

  loop.Run();
  return EXIT_SUCCESS;
}
