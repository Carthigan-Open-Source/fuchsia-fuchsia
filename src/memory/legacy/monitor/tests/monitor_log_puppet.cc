// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <fidl/fuchsia.memorypressure/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>

#include <utility>

#include "src/memory/legacy/metrics/capture.h"
#include "src/memory/legacy/monitor/memory_monitor_config.h"
#include "src/memory/legacy/monitor/monitor.h"
#include "src/memory/legacy/monitor/tests/mock_os.h"

int main(int argc, const char** argv) {
  // Intentionally do NOT call LogSettingsBuilder::WithTags({"memory_monitor"}).
  // This puppet validates that Archivist component moniker attribution supplies
  // the "memory_monitor" tag end-to-end without relying on self-attribution
  // (see https://fxbug.dev/508683746 and https://fxbug.dev/509713815).
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);

  auto capture_maker = memory::CaptureMaker::Create(monitor::test::CreateMockOS());
  FX_CHECK(capture_maker.is_ok()) << "Failed to create CaptureMaker: "
                                  << zx_status_get_string(capture_maker.error_value());

  zx::result pressure_client_end = component::Connect<fuchsia_memorypressure::Provider>();
  FX_CHECK(pressure_client_end.is_ok()) << "Failed to connect to fuchsia.memorypressure.Provider: "
                                        << pressure_client_end.status_string();

  fidl::Client<fuchsia_memorypressure::Provider> pressure_provider(std::move(*pressure_client_end),
                                                                   loop.dispatcher());

  monitor::Monitor app{
      loop.dispatcher(),
      memory_monitor_config::Config{{
          .capture_on_pressure_change = true,
          .capture_periodically = false,
          .critical_capture_delay_s = 60,
          .imminent_oom_capture_delay_s = 30,
          .normal_capture_delay_s = 600,
          .periodic_capture_delay_s = 300,
          .warning_capture_delay_s = 300,
      }},
      std::move(*capture_maker),
      std::move(pressure_provider),
  };

  loop.Run();
  return 0;
}
