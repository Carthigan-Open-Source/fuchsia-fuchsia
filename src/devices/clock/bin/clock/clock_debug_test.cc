// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/clock/bin/clock/clock_debug.h"

#include <fidl/fuchsia.hardware.clock/cpp/fidl.h>
#include <lib/async-loop/cpp/loop.h>
#include <lib/async-loop/default.h>

#include <atomic>

#include <gtest/gtest.h>

namespace clock_debug {
namespace {

class FakeClockServer : public fidl::Server<fuchsia_hardware_clock::Clock> {
 public:
  void Enable(EnableCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void Disable(DisableCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void IsEnabled(IsEnabledCompleter::Sync& completer) override {
    is_enabled_calls_.fetch_add(1, std::memory_order_relaxed);
    if (is_enabled_status_ != ZX_OK) {
      completer.Reply(fit::error(is_enabled_status_));
      return;
    }
    completer.Reply(fit::ok(fuchsia_hardware_clock::ClockIsEnabledResponse{{.enabled = true}}));
  }
  void SetRate(SetRateRequest& request, SetRateCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void QuerySupportedRate(QuerySupportedRateRequest& request,
                          QuerySupportedRateCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetRate(GetRateCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void SetInput(SetInputRequest& request, SetInputCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetNumInputs(GetNumInputsCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetInput(GetInputCompleter::Sync& completer) override {
    completer.Reply(fit::error(ZX_ERR_NOT_SUPPORTED));
  }
  void GetProperties(GetPropertiesCompleter::Sync& completer) override {
    get_properties_calls_.fetch_add(1, std::memory_order_relaxed);
    completer.Reply({{.id = 42, .name = "test-clock"}});
  }
  void handle_unknown_method(fidl::UnknownMethodMetadata<fuchsia_hardware_clock::Clock> metadata,
                             fidl::UnknownMethodCompleter::Sync& completer) override {}

  void set_is_enabled_status(zx_status_t status) { is_enabled_status_ = status; }
  size_t is_enabled_calls() const { return is_enabled_calls_.load(std::memory_order_relaxed); }
  size_t get_properties_calls() const {
    return get_properties_calls_.load(std::memory_order_relaxed);
  }

 private:
  zx_status_t is_enabled_status_ = ZX_OK;
  // ORDERING: Read after all synchronous FIDL calls have completed on the test thread.
  std::atomic<size_t> is_enabled_calls_{0};
  std::atomic<size_t> get_properties_calls_{0};
};

TEST(ClockDebugTest, SummarizeLatenciesRejectsEmpty) {
  zx::result result = SummarizeLatencies({});
  EXPECT_EQ(result.status_value(), ZX_ERR_INVALID_ARGS);
}

TEST(ClockDebugTest, SummarizeLatenciesSingleSample) {
  zx::result result = SummarizeLatencies({zx::usec(250)});
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->count, 1u);
  EXPECT_EQ(result->min, zx::usec(250));
  EXPECT_EQ(result->avg, zx::usec(250));
  EXPECT_EQ(result->p50, zx::usec(250));
  EXPECT_EQ(result->p90, zx::usec(250));
  EXPECT_EQ(result->p99, zx::usec(250));
  EXPECT_EQ(result->max, zx::usec(250));
  EXPECT_EQ(result->over_1ms, 0u);
  EXPECT_EQ(result->over_10ms, 0u);
}

TEST(ClockDebugTest, SummarizeLatenciesPercentilesAndThresholds) {
  // 100 unsorted samples: 100 us, 200 us, ..., 10000 us (10 ms).
  // Samples >= 1 ms: 1000..10000 us (91 samples).
  // Samples >= 10 ms: 10000 us (1 sample).
  std::vector<zx::duration> samples;
  samples.reserve(100);
  for (int64_t i = 100; i >= 1; --i) {
    samples.push_back(zx::usec(i * 100));
  }

  zx::result result = SummarizeLatencies(std::move(samples));
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->count, 100u);
  EXPECT_EQ(result->min, zx::usec(100));
  EXPECT_EQ(result->avg, zx::usec(5050));
  EXPECT_EQ(result->p50, zx::usec(5000));
  EXPECT_EQ(result->p90, zx::usec(9000));
  EXPECT_EQ(result->p99, zx::usec(9900));
  EXPECT_EQ(result->max, zx::usec(10000));
  EXPECT_EQ(result->over_1ms, 91u);
  EXPECT_EQ(result->over_10ms, 1u);
}

TEST(ClockDebugTest, BenchClockRejectsInvalidArgs) {
  Clock invalid_clock{.id = 1, .name = "invalid", .clock_client = {}};
  EXPECT_EQ(BenchClock(invalid_clock, BenchOptions{.iterations = 10}).status_value(),
            ZX_ERR_INVALID_ARGS);

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_clock::Clock>();
  ASSERT_TRUE(endpoints.is_ok());
  Clock valid_clock{.id = 1, .name = "valid", .clock_client = std::move(endpoints->client)};
  EXPECT_EQ(BenchClock(valid_clock, BenchOptions{.iterations = 0}).status_value(),
            ZX_ERR_INVALID_ARGS);
}

TEST(ClockDebugTest, BenchClockIsEnabledCountsWarmupAndMeasured) {
  FakeClockServer server;
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(loop.StartThread("fake-clock"), ZX_OK);

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_clock::Clock>();
  ASSERT_TRUE(endpoints.is_ok());

  fidl::BindServer(loop.dispatcher(), std::move(endpoints->server), &server);

  Clock clock{.id = 42, .name = "test-clock", .clock_client = std::move(endpoints->client)};
  BenchOptions options{.iterations = 25, .warmup = 5, .op = BenchOp::kIsEnabled};

  zx::result result = BenchClock(clock, options);
  loop.Shutdown();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->count, 25u);
  EXPECT_EQ(server.is_enabled_calls(), 30u);
  EXPECT_EQ(server.get_properties_calls(), 0u);
  EXPECT_LE(result->min, result->p50);
  EXPECT_LE(result->p50, result->max);
}

TEST(ClockDebugTest, BenchClockGetProperties) {
  FakeClockServer server;
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(loop.StartThread("fake-clock"), ZX_OK);

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_clock::Clock>();
  ASSERT_TRUE(endpoints.is_ok());

  fidl::BindServer(loop.dispatcher(), std::move(endpoints->server), &server);

  Clock clock{.id = 42, .name = "test-clock", .clock_client = std::move(endpoints->client)};
  BenchOptions options{.iterations = 10, .warmup = 2, .op = BenchOp::kGetProperties};

  zx::result result = BenchClock(clock, options);
  loop.Shutdown();
  ASSERT_TRUE(result.is_ok());
  EXPECT_EQ(result->count, 10u);
  EXPECT_EQ(server.get_properties_calls(), 12u);
  EXPECT_EQ(server.is_enabled_calls(), 0u);
}

TEST(ClockDebugTest, BenchClockPropagatesDomainError) {
  FakeClockServer server;
  server.set_is_enabled_status(ZX_ERR_IO);
  async::Loop loop(&kAsyncLoopConfigNoAttachToCurrentThread);
  ASSERT_EQ(loop.StartThread("fake-clock"), ZX_OK);

  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_clock::Clock>();
  ASSERT_TRUE(endpoints.is_ok());

  fidl::BindServer(loop.dispatcher(), std::move(endpoints->server), &server);

  Clock clock{.id = 42, .name = "test-clock", .clock_client = std::move(endpoints->client)};
  BenchOptions options{.iterations = 5, .warmup = 1, .op = BenchOp::kIsEnabled};

  zx::result result = BenchClock(clock, options);
  loop.Shutdown();
  EXPECT_EQ(result.status_value(), ZX_ERR_IO);
}

TEST(ClockDebugTest, SetThreadRoleRejectsEmptyRole) {
  EXPECT_EQ(SetThreadRole(""), ZX_ERR_INVALID_ARGS);
}

TEST(ClockDebugTest, BenchClockPropagatesPeerClosed) {
  zx::result endpoints = fidl::CreateEndpoints<fuchsia_hardware_clock::Clock>();
  ASSERT_TRUE(endpoints.is_ok());
  endpoints->server.reset();

  Clock clock{.id = 42, .name = "test-clock", .clock_client = std::move(endpoints->client)};
  BenchOptions options{.iterations = 5, .warmup = 0, .op = BenchOp::kIsEnabled};

  zx::result result = BenchClock(clock, options);
  EXPECT_EQ(result.status_value(), ZX_ERR_PEER_CLOSED);
}

}  // namespace
}  // namespace clock_debug
