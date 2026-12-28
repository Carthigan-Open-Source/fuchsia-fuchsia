// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "diagnostics_service.h"

#include "log.h"
#include "src/lib/debug/backtrace-request.h"

namespace network {

namespace {
void TriggerBacktrace() {
  LOG_WARN("Requesting a backtrace from diagnostics, service. This is not a crash.");
  backtrace_request_all_threads();
}
}  // namespace

DiagnosticsService::Server::Server(fit::function<void()> trigger_stack_trace)
    : trigger_stack_trace_(std::move(trigger_stack_trace)) {}

void DiagnosticsService::Server::LogDebugInfoToSyslog(
    LogDebugInfoToSyslogCompleter::Sync& completer) {
  trigger_stack_trace_();
  completer.Reply();
}

DiagnosticsService::DiagnosticsService()
    : server_(TriggerBacktrace), loop_(&kAsyncLoopConfigNeverAttachToThread) {}

DiagnosticsService::~DiagnosticsService() { loop_.Shutdown(); }

void DiagnosticsService::Bind(fidl::ServerEnd<netdev::Diagnostics> server_end) {
  if (!thread_started_.exchange(true)) {
    // Lazily start a thread to serve diagnostics.
    loop_.StartThread("network-device-diagnostics");
  }
  fidl::BindServer(loop_.dispatcher(), std::move(server_end), &server_);
}

}  // namespace network
