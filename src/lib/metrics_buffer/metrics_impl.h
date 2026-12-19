// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_LIB_METRICS_BUFFER_METRICS_IMPL_H_
#define SRC_LIB_METRICS_BUFFER_METRICS_IMPL_H_

#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.metrics/cpp/fidl.h>
#include <fidl/fuchsia.metrics/cpp/wire.h>
#include <lib/async/cpp/sequence_checker.h>
#include <lib/async/dispatcher.h>
#include <lib/zx/time.h>
#include <zircon/compiler.h>

#include <cstdint>
#include <vector>

namespace cobalt {

// This class connects to the MetricEventLoggerFactory and MetricEventLogger FIDL endpoints, and
// reconnects starting from `fuchsia.io/Directory` on channel/framework errors,
// `CreateMetricEventLogger` errors, or `fuchsia_metrics::Error::kShutDown` (with exponential
// backoff after repeated consecutive connection failures). Per-batch `LogMetricEvents` domain
// errors drop only the failing batch without reconnecting, and failing batches are not retried.
class MetricsImpl final {
 public:
  static constexpr zx::duration kInitialReconnectBackoff = zx::msec(100);
  static constexpr zx::duration kMaxReconnectBackoff = zx::min(5);

  // Must be called on `dispatcher`, which must be a synchronized dispatcher.
  explicit MetricsImpl(async_dispatcher_t* dispatcher,
                       fidl::ClientEnd<fuchsia_io::Directory> directory, uint32_t project_id);
  MetricsImpl(const MetricsImpl&) = delete;
  MetricsImpl& operator=(const MetricsImpl&) = delete;
  MetricsImpl(MetricsImpl&&) = delete;
  MetricsImpl& operator=(MetricsImpl&&) = delete;
  // Must be called on `dispatcher`, with the guarantee that anything queued to `dispatcher` during
  // LogMetricEvents will run before ~MetricsImpl.
  ~MetricsImpl();

  // May be called on any thread (including the dispatcher thread), with the guarantee that
  // ~MetricsImpl will be queued to `dispatcher` after anything queued to `dispatcher` by this call.
  void LogMetricEvents(std::vector<fuchsia_metrics::MetricEvent> events);

 private:
  class LoggerEventHandler final
      : public fidl::AsyncEventHandler<fuchsia_metrics::MetricEventLogger> {
   public:
    explicit LoggerEventHandler(MetricsImpl* parent) : parent_(parent) {}
    void on_fidl_error(fidl::UnbindInfo info) override;

   private:
    MetricsImpl* const parent_;
  };

  bool EnsureConnected() __TA_REQUIRES(checker_);
  void Connect() __TA_REQUIRES(checker_);
  void ResetClients() __TA_REQUIRES(checker_);
  void RecordConnectFailureAndResetClients() __TA_REQUIRES(checker_);
  void HandleTerminalLoggerError() __TA_REQUIRES(checker_);

  const uint32_t project_id_ = 0;
  async_dispatcher_t* const dispatcher_ = nullptr;
  const fidl::ClientEnd<fuchsia_io::Directory> directory_;
  const async::synchronization_checker checker_;

  LoggerEventHandler logger_event_handler_{this};

  // Default-constructed in an unbound state; reassigning to `{}` tears down the binding even if an
  // async response is in flight.
  fidl::WireClient<fuchsia_metrics::MetricEventLoggerFactory> logger_factory_
      __TA_GUARDED(checker_);
  fidl::Client<fuchsia_metrics::MetricEventLogger> logger_ __TA_GUARDED(checker_);
  bool logger_established_ __TA_GUARDED(checker_) = false;
  uint32_t consecutive_connect_failures_ __TA_GUARDED(checker_) = 0;
  zx::time next_connect_allowed_time_ __TA_GUARDED(checker_) = zx::time::infinite_past();
};

}  // namespace cobalt

#endif  // SRC_LIB_METRICS_BUFFER_METRICS_IMPL_H_
