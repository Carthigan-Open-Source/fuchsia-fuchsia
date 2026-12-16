// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_CLOCK_BIN_CLOCK_CLOCK_DEBUG_H_
#define SRC_DEVICES_CLOCK_BIN_CLOCK_CLOCK_DEBUG_H_

#include <fidl/fuchsia.hardware.clock/cpp/fidl.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>

#include <cstddef>
#include <cstdint>
#include <string>
#include <string_view>
#include <vector>

namespace clock_debug {

struct Clock {
  uint32_t id;
  std::string name;
  fidl::ClientEnd<fuchsia_hardware_clock::Clock> clock_client;
};

enum class BenchOp : uint8_t {
  kIsEnabled,
  kGetProperties,
};

struct BenchOptions {
  uint32_t iterations = 1000;
  uint32_t warmup = 50;
  BenchOp op = BenchOp::kIsEnabled;
  std::string role;
};

struct BenchSummary {
  size_t count = 0;
  zx::duration min;
  zx::duration avg;
  zx::duration p50;
  zx::duration p90;
  zx::duration p99;
  zx::duration max;
  size_t over_1ms = 0;
  size_t over_10ms = 0;
};

std::vector<Clock> ListClocks();

Clock GetClock(uint32_t id);

void PrintClocks(const std::vector<Clock>& clocks, bool verbose);

void ShowClock(const Clock& clock);

void QueryRate(const Clock& clock, uint64_t rate);

void EnableClock(const Clock& clock);

void DiableClock(const Clock& clock);

void ClockSetRate(const Clock& clock, uint64_t rate);

void ClockSetInput(const Clock& clock, uint32_t index);

zx::result<BenchSummary> SummarizeLatencies(std::vector<zx::duration> samples);

zx_status_t SetThreadRole(std::string_view role);

zx::result<BenchSummary> BenchClock(const Clock& clock, const BenchOptions& options);

void PrintBenchSummary(const Clock& clock, const BenchOptions& options,
                       const BenchSummary& summary);

}  // namespace clock_debug

#endif  // SRC_DEVICES_CLOCK_BIN_CLOCK_CLOCK_DEBUG_H_
