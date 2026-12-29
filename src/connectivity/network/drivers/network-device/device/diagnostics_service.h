// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_CONNECTIVITY_NETWORK_DRIVERS_NETWORK_DEVICE_DEVICE_DIAGNOSTICS_SERVICE_H_
#define SRC_CONNECTIVITY_NETWORK_DRIVERS_NETWORK_DEVICE_DEVICE_DIAGNOSTICS_SERVICE_H_

#include <lib/async-loop/cpp/loop.h>
#include <lib/async/dispatcher.h>
#include <lib/fit/function.h>

#include <atomic>

#include "definitions.h"

namespace network::testing {
class NetworkDeviceTest;
}  // namespace network::testing

namespace network {
class DiagnosticsService {
 public:
  DiagnosticsService();
  ~DiagnosticsService();

  // Binds |server_end| to the diagnostics service.
  //
  // All requests are served from a dedicated diagnostics thread.
  void Bind(fidl::ServerEnd<netdev::Diagnostics> server_end);

 private:
  friend testing::NetworkDeviceTest;

  class Server final : public fidl::WireServer<netdev::Diagnostics> {
   public:
    explicit Server(fit::function<void()> trigger_stack_trace);
    void LogDebugInfoToSyslog(LogDebugInfoToSyslogCompleter::Sync& completer) override;

    // Function hook for override in tests.
    fit::function<void()> trigger_stack_trace_;
  };

  std::atomic<bool> thread_started_ = false;
  Server server_;

  // Shut down in ~DiagnosticsService() and declared last so the diagnostics thread is joined and
  // all FIDL bindings are torn down before |server_| begins destruction.
  async::Loop loop_;
};
}  // namespace network

#endif  // SRC_CONNECTIVITY_NETWORK_DRIVERS_NETWORK_DEVICE_DEVICE_DIAGNOSTICS_SERVICE_H_
