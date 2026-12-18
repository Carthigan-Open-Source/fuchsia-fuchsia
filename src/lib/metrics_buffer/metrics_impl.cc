// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/lib/metrics_buffer/metrics_impl.h"

#include <fidl/fuchsia.metrics/cpp/fidl.h>
#include <fidl/fuchsia.metrics/cpp/wire.h>
#include <lib/async/cpp/task.h>
#include <lib/async/cpp/time.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/fidl/cpp/wire/arena.h>
#include <lib/fidl/cpp/wire/channel.h>

#include <algorithm>
#include <cstdint>
#include <limits>
#include <mutex>
#include <utility>
#include <vector>

#include "src/lib/metrics_buffer/log.h"

namespace cobalt {

using fuchsia_metrics::MetricEventLogger;
using fuchsia_metrics::MetricEventLoggerFactory;

MetricsImpl::MetricsImpl(async_dispatcher_t* dispatcher,
                         fidl::ClientEnd<fuchsia_io::Directory> directory, uint32_t project_id)
    : project_id_(project_id),
      dispatcher_(dispatcher),
      directory_(std::move(directory)),
      checker_(dispatcher, "MetricsImpl must be used on its synchronized dispatcher.") {}

MetricsImpl::~MetricsImpl() {
  std::scoped_lock lock(checker_);
  ResetClients();
}

void MetricsImpl::LoggerEventHandler::on_fidl_error(fidl::UnbindInfo info) {
  LOG(INFO, "MetricEventLogger unbound: %s", info.FormatDescription().c_str());
  std::scoped_lock lock(parent_->checker_);
  parent_->HandleTerminalLoggerError();
}

void MetricsImpl::LogMetricEvents(std::vector<fuchsia_metrics::MetricEvent> events) {
  if (events.empty()) {
    return;
  }
  // failure to post intentionally drops events
  (void)async::PostTask(dispatcher_, [this, events = std::move(events)] mutable {
    std::scoped_lock lock(checker_);
    if (!EnsureConnected()) {
      // drop events
      return;
    }
    logger_->LogMetricEvents({std::move(events)})
        .Then([this](const fidl::Result<MetricEventLogger::LogMetricEvents>& result) {
          std::scoped_lock lock(checker_);
          if (result.is_error()) {
            // Failed batches are intentionally not retried.
            const auto& error = result.error_value();
            if (error.is_framework_error() ||
                (error.is_domain_error() &&
                 error.domain_error() == fuchsia_metrics::Error::kShutDown)) {
              LOG(INFO, "LogMetricEvents failed (async): %s", error.FormatDescription().c_str());
              // Reset clients so a later call to LogMetricEvents will reconnect.
              HandleTerminalLoggerError();
              return;
            }
          }
          // Success or a non-terminal per-batch domain error confirms the logger session is active.
          logger_established_ = true;
          consecutive_connect_failures_ = 0;
          next_connect_allowed_time_ = zx::time::infinite_past();
        });
  });
}

// "Ensure" but only to the extent we can ensure without forcing a round-trip. If this returns true,
// logger_.is_valid() is true, at least until the caller returns back to the dispatcher.
bool MetricsImpl::EnsureConnected() {
  if (logger_.is_valid()) {
    return true;
  }
  if (async::Now(dispatcher_) < next_connect_allowed_time_) {
    return false;
  }
  Connect();
  return logger_.is_valid();
}

void MetricsImpl::Connect() {
  ResetClients();

  auto logger_factory_result = component::ConnectAt<MetricEventLoggerFactory>(directory_);
  if (!logger_factory_result.is_ok()) {
    LOG(INFO, "!logger_factory_result.is_ok() - %s", logger_factory_result.status_string());
    RecordConnectFailureAndResetClients();
    return;
  }

  auto logger_endpoints = fidl::CreateEndpoints<MetricEventLogger>();
  if (!logger_endpoints.is_ok()) {
    LOG(INFO, "!logger_endpoints.is_ok() - %s", logger_endpoints.status_string());
    RecordConnectFailureAndResetClients();
    return;
  }

  logger_factory_ = fidl::WireClient<MetricEventLoggerFactory>(
      std::move(logger_factory_result.value()), dispatcher_);
  logger_ = fidl::Client<MetricEventLogger>(std::move(logger_endpoints->client), dispatcher_,
                                            &logger_event_handler_);

  fidl::Arena<64> arena;
  auto project_spec =
      fuchsia_metrics::wire::ProjectSpec::Builder(arena).project_id(project_id_).Build();
  logger_factory_->CreateMetricEventLogger(project_spec, std::move(logger_endpoints->server))
      .Then([this](const fidl::WireUnownedResult<MetricEventLoggerFactory::CreateMetricEventLogger>&
                       result) {
        std::scoped_lock lock(checker_);
        if (!result.ok()) {
          LOG(INFO, "CreateMetricEventLogger transport error (async): %s",
              result.FormatDescription().c_str());
          // Reset clients so a later call to LogMetricEvents will reconnect.
          RecordConnectFailureAndResetClients();
          return;
        }
        if (result->is_error()) {
          LOG(INFO, "CreateMetricEventLogger domain error (async): %d",
              std::to_underlying(result->error_value()));
          // Reset clients so a later call to LogMetricEvents will reconnect.
          RecordConnectFailureAndResetClients();
          return;
        }
        // Once the logger is created, the factory connection is no longer needed.
        logger_factory_ = {};
      });
}

void MetricsImpl::ResetClients() {
  logger_established_ = false;
  logger_ = {};
  logger_factory_ = {};
}

void MetricsImpl::RecordConnectFailureAndResetClients() {
  ResetClients();
  if (consecutive_connect_failures_ < std::numeric_limits<uint32_t>::max()) {
    ++consecutive_connect_failures_;
  }
  if (consecutive_connect_failures_ >= 2) {
    constexpr uint32_t kMaxBackoffShift = 20;
    const uint32_t shift = std::min<uint32_t>(consecutive_connect_failures_ - 2, kMaxBackoffShift);
    const zx::duration backoff = std::min(
        kMaxReconnectBackoff, kInitialReconnectBackoff * static_cast<int64_t>(1ULL << shift));
    next_connect_allowed_time_ = async::Now(dispatcher_) + backoff;
  }
}

void MetricsImpl::HandleTerminalLoggerError() {
  if (!logger_established_) {
    RecordConnectFailureAndResetClients();
  } else {
    ResetClients();
  }
}

}  // namespace cobalt
