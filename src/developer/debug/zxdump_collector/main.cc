// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.debugger.internal/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fit/result.h>
#include <lib/syslog/cpp/log_settings.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/zx/result.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <utility>

namespace {

// Minimal stub server for fuchsia.debugger.internal.ZxdumpCollector until
// bounded on-device dump collection is wired in.
class StubZxdumpCollectorServer final
    : public fidl::Server<fuchsia_debugger_internal::ZxdumpCollector> {
 public:
  explicit StubZxdumpCollectorServer(async_dispatcher_t* dispatcher) : dispatcher_(dispatcher) {
    FX_CHECK(dispatcher_ != nullptr);
  }

  fidl::ProtocolHandler<fuchsia_debugger_internal::ZxdumpCollector> CreateHandler() {
    return bindings_.CreateHandler(this, dispatcher_, fidl::kIgnoreBindingClosure);
  }

  void Collect(CollectRequest& request, CollectCompleter::Sync& completer) override {
    FX_LOGS(WARNING) << "ZxdumpCollector.Collect is not implemented yet";
    completer.Reply(fit::error(fuchsia_debugger_internal::CollectError::kInternalError));
  }

  void handle_unknown_method(
      fidl::UnknownMethodMetadata<fuchsia_debugger_internal::ZxdumpCollector> metadata,
      fidl::UnknownMethodCompleter::Sync& completer) override {
    FX_LOGS(WARNING) << "Ignoring unknown ZxdumpCollector method ordinal: "
                     << metadata.method_ordinal;
  }

 private:
  async_dispatcher_t* dispatcher_;
  fidl::ServerBindingGroup<fuchsia_debugger_internal::ZxdumpCollector> bindings_;
};

}  // namespace

int main() {
  // Declare loop, server, and outgoing in teardown order so ~outgoing stops
  // new connections before ~server unbinds clients and ~loop shuts down.
  async::Loop loop(&kAsyncLoopConfigNeverAttachToThread);
  fuchsia_logging::LogSettingsBuilder()
      .WithTags({"zxdump_collector"})
      .WithDispatcher(loop.dispatcher())
      .BuildAndInitialize();

  StubZxdumpCollectorServer server(loop.dispatcher());
  component::OutgoingDirectory outgoing(loop.dispatcher());

  if (zx::result result = outgoing.AddUnmanagedProtocol<fuchsia_debugger_internal::ZxdumpCollector>(
          server.CreateHandler());
      result.is_error()) {
    FX_LOGS(ERROR) << "Failed to add ZxdumpCollector protocol: " << result.status_string();
    return 1;
  }

  if (zx::result result = outgoing.ServeFromStartupInfo(); result.is_error()) {
    FX_LOGS(ERROR) << "Failed to serve outgoing directory: " << result.status_string();
    return 1;
  }

  zx_status_t status = loop.Run();
  if (status != ZX_OK && status != ZX_ERR_CANCELED) {
    FX_LOGS(ERROR) << "Message loop exited with error: " << zx_status_get_string(status);
    return 1;
  }

  return 0;
}
