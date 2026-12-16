// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/clock/bin/clock/clock_debug.h"

#include <fidl/fuchsia.scheduler/cpp/fidl.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/component/incoming/cpp/service_member_watcher.h>
#include <lib/zx/clock.h>
#include <lib/zx/thread.h>

#include <algorithm>
#include <print>
#include <unordered_set>

namespace clock_debug {

std::vector<Clock> ListClocks() {
  component::SyncServiceMemberWatcher<fuchsia_hardware_clock::DebugService::Device> watcher;
  std::vector<Clock> clocks;
  std::unordered_set<uint32_t> ids;
  while (true) {
    zx::result<fidl::ClientEnd<fuchsia_hardware_clock::Clock>> result =
        watcher.GetNextInstance(true);
    if (result.is_error()) {
      if (result.error_value() != ZX_ERR_STOP) {
        std::println("Failed to list all clocks: {}", zx_status_get_string(result.error_value()));
      }
      break;
    }

    fidl::Result props = fidl::Call(*result)->GetProperties();
    if (props.is_error()) {
      continue;
    }

    // We only want one entry per clock id since we can have multiple nodes for each one. Doesn't
    // matter which node we go through.
    auto [_, inserted] = ids.insert(props->id());
    if (inserted) {
      clocks.emplace_back(props->id(), props->name(), std::move(*result));
    }
  }

  std::ranges::sort(clocks, {}, &Clock::id);

  return clocks;
}

Clock GetClock(uint32_t id) {
  component::SyncServiceMemberWatcher<fuchsia_hardware_clock::DebugService::Device> watcher;
  while (true) {
    zx::result<fidl::ClientEnd<fuchsia_hardware_clock::Clock>> result =
        watcher.GetNextInstance(true);
    if (result.is_error()) {
      break;
    }

    fidl::Result props = fidl::Call(*result)->GetProperties();
    if (props.is_error()) {
      continue;
    }

    if (props->id() == id) {
      return Clock{
          .id = props->id(),
          .name = props->name(),
          .clock_client = std::move(*result),
      };
    }
  }

  return {};
}

void PrintClocks(const std::vector<Clock>& clocks, bool verbose) {
  if (verbose) {
    for (auto& clock : clocks) {
      ShowClock(clock);
      auto id_length = std::format("{}", clock.id).length();

      // 17 is 15 (length of left column in ShowClock) + 2 (size of "| ")
      size_t separator_width = 17 + std::max(clock.name.length(), id_length);
      std::println("{0:-<{1}}", "", separator_width);
    }

    return;
  }

  size_t id_width = std::string("Clock ID").length();
  size_t name_width = std::string("Name").length();
  for (const auto& [id, name, _] : clocks) {
    auto id_length = std::format("{}", id).length();
    id_width = std::max(id_length, id_width);
    name_width = std::max(name.length(), name_width);
  }

  std::string header = std::format("{:<{}} | {:<{}}", "Clock ID", id_width, "Name", name_width);
  std::string divider(header.length(), '-');

  std::println("{}", header);
  std::println("{}", divider);

  for (const auto& [id, name, _] : clocks) {
    std::println("{:<{}} | {:<{}}", id, id_width, name, name_width);
  }
}

void ShowClock(const Clock& clock) {
  auto& client = clock.clock_client;
  std::optional<bool> enabled;
  auto is_enabled_result = fidl::Call(client)->IsEnabled();
  if (is_enabled_result.is_ok()) {
    enabled = is_enabled_result.value().enabled();
  }

  std::optional<uint32_t> rate;
  auto get_rate_result = fidl::Call(client)->GetRate();
  if (get_rate_result.is_ok()) {
    rate = get_rate_result.value().hz();
  }

  std::optional<uint32_t> input;
  auto get_input_result = fidl::Call(client)->GetInput();
  if (get_input_result.is_ok()) {
    input = get_input_result.value().index();
  }

  std::optional<uint32_t> num_inputs;
  auto num_inputs_result = fidl::Call(client)->GetNumInputs();
  if (num_inputs_result.is_ok()) {
    num_inputs = num_inputs_result.value().n();
  }

  std::println("{:<15}| {}", "Clock ID", clock.id);
  std::println("{:<15}| {}", "Name", clock.name);

  if (enabled) {
    std::println("{:<15}| {}", "Enabled", enabled.value());
  }

  if (rate) {
    std::println("{:<15}| {}hz", "Rate", rate.value());
  }

  if (input) {
    std::println("{:<15}| {}", "Current Input", input.value());
  }

  if (num_inputs) {
    std::println("{:<15}| {}", "Total Inputs", num_inputs.value());
  }
}

void QueryRate(const Clock& clock, uint64_t rate) {
  auto& client = clock.clock_client;

  auto query_result = fidl::Call(client)->QuerySupportedRate({rate});

  if (query_result.is_ok()) {
    std::println("{:<15}| {}hz", "Output Rate", query_result.value().hz_out());
  } else {
    std::println("QueryRate failed: {}", query_result.error_value().FormatDescription());
  }
}

void EnableClock(const Clock& clock) {
  auto& client = clock.clock_client;

  auto result = fidl::Call(client)->Enable();
  if (result.is_ok()) {
    std::println("Enabled successfully.");
  } else {
    std::println("Failed to enable: {}", result.error_value().FormatDescription());
  }
}

void DiableClock(const Clock& clock) {
  auto& client = clock.clock_client;

  auto result = fidl::Call(client)->Disable();
  if (result.is_ok()) {
    std::println("Disabled successfully.");
  } else {
    std::println("Failed to disable: {}", result.error_value().FormatDescription());
  }
}

void ClockSetRate(const Clock& clock, uint64_t rate) {
  auto& client = clock.clock_client;

  auto result = fidl::Call(client)->SetRate({rate});
  if (result.is_ok()) {
    std::println("Set rate successfully.");
  } else {
    std::println("Failed to set rate: {}", result.error_value().FormatDescription());
  }
}

void ClockSetInput(const Clock& clock, uint32_t index) {
  auto& client = clock.clock_client;

  auto result = fidl::Call(client)->SetInput({index});
  if (result.is_ok()) {
    std::println("Set input successfully.");
  } else {
    std::println("Failed to set input: {}", result.error_value().FormatDescription());
  }
}

zx::result<BenchSummary> SummarizeLatencies(std::vector<zx::duration> samples) {
  if (samples.empty()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  std::ranges::sort(samples);

  __int128 total_ns = 0;
  size_t over_1ms = 0;
  size_t over_10ms = 0;
  for (zx::duration d : samples) {
    total_ns += d.to_nsecs();
    if (d >= zx::msec(1)) {
      over_1ms++;
    }
    if (d >= zx::msec(10)) {
      over_10ms++;
    }
  }

  auto percentile = [&samples](uint64_t pct) -> zx::duration {
    // Nearest-rank index: ceil(n * pct / 100) - 1.
    size_t idx =
        static_cast<size_t>(((static_cast<uint64_t>(samples.size()) * pct) + 99) / 100) - 1;
    return samples[idx];
  };

  return zx::ok(BenchSummary{
      .count = samples.size(),
      .min = samples.front(),
      .avg = zx::nsec(static_cast<int64_t>(total_ns / static_cast<__int128>(samples.size()))),
      .p50 = percentile(50),
      .p90 = percentile(90),
      .p99 = percentile(99),
      .max = samples.back(),
      .over_1ms = over_1ms,
      .over_10ms = over_10ms,
  });
}

zx_status_t SetThreadRole(std::string_view role) {
  if (role.empty()) {
    return ZX_ERR_INVALID_ARGS;
  }

  zx::result role_manager = component::Connect<fuchsia_scheduler::RoleManager>();
  if (role_manager.is_error()) {
    return role_manager.status_value();
  }

  zx::thread thread_dup;
  zx_status_t status = zx::thread::self()->duplicate(
      ZX_RIGHT_TRANSFER | ZX_RIGHT_MANAGE_THREAD | ZX_RIGHT_INSPECT, &thread_dup);
  if (status != ZX_OK) {
    return status;
  }

  fuchsia_scheduler::RoleManagerSetRoleRequest request;
  request.target(fuchsia_scheduler::RoleTarget::WithThread(std::move(thread_dup)));
  request.role(fuchsia_scheduler::RoleName{{.role = std::string(role)}});

  fidl::Result result = fidl::Call(*role_manager)->SetRole(std::move(request));
  if (result.is_error()) {
    if (result.error_value().is_domain_error()) {
      return result.error_value().domain_error();
    }
    return result.error_value().framework_error().status();
  }
  return ZX_OK;
}

zx::result<BenchSummary> BenchClock(const Clock& clock, const BenchOptions& options) {
  if (!clock.clock_client.is_valid() || options.iterations == 0) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }

  auto invoke_once = [&] -> zx_status_t {
    switch (options.op) {
      case BenchOp::kIsEnabled: {
        fidl::Result result = fidl::Call(clock.clock_client)->IsEnabled();
        if (result.is_error()) {
          if (result.error_value().is_domain_error()) {
            return result.error_value().domain_error();
          }
          return result.error_value().framework_error().status();
        }
        return ZX_OK;
      }
      case BenchOp::kGetProperties: {
        fidl::Result result = fidl::Call(clock.clock_client)->GetProperties();
        if (result.is_error()) {
          return result.error_value().status();
        }
        return ZX_OK;
      }
    }
  };

  for (uint32_t i = 0; i < options.warmup; ++i) {
    if (zx_status_t status = invoke_once(); status != ZX_OK) {
      return zx::error(status);
    }
  }

  std::vector<zx::duration> samples;
  samples.reserve(options.iterations);
  for (uint32_t i = 0; i < options.iterations; ++i) {
    zx::time start = zx::clock::get_monotonic();
    if (zx_status_t status = invoke_once(); status != ZX_OK) {
      return zx::error(status);
    }
    samples.push_back(zx::clock::get_monotonic() - start);
  }

  return SummarizeLatencies(std::move(samples));
}

void PrintBenchSummary(const Clock& clock, const BenchOptions& options,
                       const BenchSummary& summary) {
  auto format_us = [](zx::duration d) {
    return std::format("{:.1f} us", static_cast<double>(d.to_nsecs()) / 1000.0);
  };
  const char* op_name = options.op == BenchOp::kIsEnabled ? "is-enabled" : "get-properties";

  std::println("{:<15}| {}", "Clock ID", clock.id);
  std::println("{:<15}| {}", "Name", clock.name);
  std::println("{:<15}| {}", "Op", op_name);
  std::println("{:<15}| {}", "Role", options.role.empty() ? "(none)" : options.role);
  std::println("{:<15}| {} (warmup {})", "Iterations", summary.count, options.warmup);
  std::println("{:<15}| {}", "Min", format_us(summary.min));
  std::println("{:<15}| {}", "Avg", format_us(summary.avg));
  std::println("{:<15}| {}", "P50", format_us(summary.p50));
  std::println("{:<15}| {}", "P90", format_us(summary.p90));
  std::println("{:<15}| {}", "P99", format_us(summary.p99));
  std::println("{:<15}| {}", "Max", format_us(summary.max));
  std::println("{:<15}| {}", ">=1 ms", summary.over_1ms);
  std::println("{:<15}| {}", ">=10 ms", summary.over_10ms);
}

}  // namespace clock_debug
