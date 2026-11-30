// Copyright 2019 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>
#include <lib/syslog/cpp/macros.h>

#include <memory>

#include "src/memory/legacy/metrics/capture.h"
#include "src/memory/legacy/monitor/memory_monitor_config.h"
#include "src/memory/legacy/monitor/monitor.h"
#include "src/memory/legacy/monitor/tests/mock_os.h"

int main(int argc, const char** argv) {
  auto os = monitor::test::CreateMockOS();
  auto capture_maker = memory::CaptureMaker::Create(monitor::test::CreateMockOS()).value();
  async::Loop loop(&kAsyncLoopConfigAttachToCurrentThread);
  monitor::Monitor app{loop.dispatcher(),
                       // Pick non-zero arbitrary delays.
                       memory_monitor_config::Config{{.capture_periodically = true,
                                                      .critical_capture_delay_s = 10,
                                                      .imminent_oom_capture_delay_s = 10,
                                                      .normal_capture_delay_s = 10,
                                                      .periodic_capture_delay_s = 300,
                                                      .warning_capture_delay_s = 10}},
                       std::move(capture_maker)};
  loop.Run();
  return 0;
}
