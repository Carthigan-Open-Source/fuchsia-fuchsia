// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/lib/metrics_buffer/metrics_impl.h"

#include <fidl/fuchsia.io/cpp/fidl.h>
#include <fidl/fuchsia.metrics/cpp/fidl.h>
#include <lib/async-testing/test_loop.h>
#include <lib/async/dispatcher.h>
#include <lib/component/outgoing/cpp/outgoing_directory.h>
#include <lib/fidl/cpp/wire/channel.h>
#include <lib/zx/time.h>
#include <zircon/errors.h>

#include <cstdint>
#include <optional>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

namespace {

constexpr uint32_t kProjectId = 42;
constexpr uint32_t kMetricId = 12;
constexpr uint32_t kEventCode = 1;
constexpr uint64_t kEventCount = 1;

class FakeLogger final : public fidl::WireServer<fuchsia_metrics::MetricEventLogger> {
 public:
  enum class LogAction : uint8_t {
    kSucceed,
    kCloseChannel,
    kReplyInvalidArguments,
    kReplyShutDown,
  };

  void set_next_action(LogAction action) { next_action_ = action; }
  void ResetForNewConnection() { is_shut_down_ = false; }
  uint32_t logged_events_count() const { return logged_events_count_; }

  void LogOccurrence(LogOccurrenceRequestView request,
                     LogOccurrenceCompleter::Sync& completer) override {
    ADD_FAILURE() << "LogOccurrence not expected";
    completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
  }

  void LogInteger(LogIntegerRequestView request, LogIntegerCompleter::Sync& completer) override {
    ADD_FAILURE() << "LogInteger not expected";
    completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
  }

  void LogIntegerHistogram(LogIntegerHistogramRequestView request,
                           LogIntegerHistogramCompleter::Sync& completer) override {
    ADD_FAILURE() << "LogIntegerHistogram not expected";
    completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
  }

  void LogString(LogStringRequestView request, LogStringCompleter::Sync& completer) override {
    ADD_FAILURE() << "LogString not expected";
    completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
  }

  void LogMetricEvents(LogMetricEventsRequestView request,
                       LogMetricEventsCompleter::Sync& completer) override {
    if (is_shut_down_) {
      completer.ReplyError(fuchsia_metrics::wire::Error::kShutDown);
      return;
    }

    const LogAction action = std::exchange(next_action_, LogAction::kSucceed);
    switch (action) {
      case LogAction::kCloseChannel:
        completer.Close(ZX_ERR_UNAVAILABLE);
        return;
      case LogAction::kReplyInvalidArguments:
        completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
        return;
      case LogAction::kReplyShutDown:
        is_shut_down_ = true;
        completer.ReplyError(fuchsia_metrics::wire::Error::kShutDown);
        return;
      case LogAction::kSucceed:
        break;
    }

    for (const auto& event : request->events) {
      EXPECT_EQ(kMetricId, event.metric_id);
      if (event.event_codes.size() != 1u || !event.payload.is_count()) {
        ADD_FAILURE() << "Unexpected MetricEvent shape: event_codes.size()="
                      << event.event_codes.size() << " is_count()=" << event.payload.is_count();
        completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
        return;
      }
      EXPECT_EQ(kEventCode, event.event_codes[0]);
      EXPECT_EQ(kEventCount, event.payload.count());
      ++logged_events_count_;
    }
    completer.ReplySuccess();
  }

 private:
  LogAction next_action_ = LogAction::kSucceed;
  bool is_shut_down_ = false;
  uint32_t logged_events_count_ = 0;
};

class FakeLoggerFactory final : public fidl::WireServer<fuchsia_metrics::MetricEventLoggerFactory> {
 public:
  enum class CreateAction : uint8_t {
    kSucceed,
    kCloseFactoryChannel,
    kRejectAndCloseLogger,
    kRejectAndKeepLoggerOpen,
  };

  void Configure(async_dispatcher_t* dispatcher, FakeLogger* logger,
                 fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLogger>* logger_bindings) {
    dispatcher_ = dispatcher;
    logger_ = logger;
    logger_bindings_ = logger_bindings;
  }

  void set_next_create_action(CreateAction action) { next_create_action_ = action; }
  void ClearUnservedLoggers() { unserved_logger_channels_.clear(); }

  uint32_t create_logger_count() const { return create_logger_count_; }
  std::optional<uint32_t> last_project_id() const { return last_project_id_; }

  void CreateMetricEventLogger(CreateMetricEventLoggerRequestView request,
                               CreateMetricEventLoggerCompleter::Sync& completer) override {
    ++create_logger_count_;
    if (request->project_spec.has_project_id()) {
      last_project_id_ = request->project_spec.project_id();
    } else {
      ADD_FAILURE() << "project_spec missing project_id";
    }

    const CreateAction action = std::exchange(next_create_action_, CreateAction::kSucceed);
    switch (action) {
      case CreateAction::kCloseFactoryChannel:
        request->logger.reset();
        completer.Close(ZX_ERR_UNAVAILABLE);
        return;
      case CreateAction::kRejectAndCloseLogger:
        request->logger.reset();
        completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
        return;
      case CreateAction::kRejectAndKeepLoggerOpen:
        unserved_logger_channels_.push_back(std::move(request->logger));
        completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
        return;
      case CreateAction::kSucceed:
        logger_->ResetForNewConnection();
        logger_bindings_->AddBinding(dispatcher_, std::move(request->logger), logger_,
                                     fidl::kIgnoreBindingClosure);
        completer.ReplySuccess();
        return;
    }
  }

  void CreateMetricEventLoggerWithExperiments(
      CreateMetricEventLoggerWithExperimentsRequestView request,
      CreateMetricEventLoggerWithExperimentsCompleter::Sync& completer) override {
    ADD_FAILURE() << "CreateMetricEventLoggerWithExperiments not expected";
    completer.ReplyError(fuchsia_metrics::wire::Error::kInvalidArguments);
  }

 private:
  async_dispatcher_t* dispatcher_ = nullptr;
  FakeLogger* logger_ = nullptr;
  fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLogger>* logger_bindings_ = nullptr;
  CreateAction next_create_action_ = CreateAction::kSucceed;
  uint32_t create_logger_count_ = 0;
  std::optional<uint32_t> last_project_id_;
  std::vector<fidl::ServerEnd<fuchsia_metrics::MetricEventLogger>> unserved_logger_channels_;
};

std::vector<fuchsia_metrics::MetricEvent> OneCountEvent() {
  std::vector<fuchsia_metrics::MetricEvent> events;
  events.emplace_back(kMetricId, std::vector<uint32_t>{kEventCode},
                      fuchsia_metrics::MetricEventPayload::WithCount(kEventCount));
  return events;
}

class MetricsImplTest : public ::testing::Test {
 protected:
  void SetUp() override {
    factory_.Configure(loop_.dispatcher(), &logger_, &logger_bindings_);
    ASSERT_EQ(ZX_OK, AddFactoryServiceEntry());
  }

  zx_status_t AddFactoryServiceEntry() {
    return outgoing_
        .AddUnmanagedProtocol<fuchsia_metrics::MetricEventLoggerFactory>(
            factory_bindings_.CreateHandler(&factory_, loop_.dispatcher(),
                                            fidl::kIgnoreBindingClosure))
        .status_value();
  }

  zx_status_t RemoveFactoryServiceEntry() {
    return outgoing_.RemoveProtocol<fuchsia_metrics::MetricEventLoggerFactory>().status_value();
  }

  void TearDown() override {
    // Ensure any dispatcher tasks queued by LogMetricEvents execute before ~MetricsImpl,
    // then finish unbinding before fixture server members are destroyed.
    loop_.RunUntilIdle();
    metrics_.reset();
    factory_.ClearUnservedLoggers();
    loop_.RunUntilIdle();
  }

  cobalt::MetricsImpl& CreateMetrics(fidl::ClientEnd<fuchsia_io::Directory> directory) {
    return metrics_.emplace(loop_.dispatcher(), std::move(directory), kProjectId);
  }

  cobalt::MetricsImpl& CreateMetricsServingTestDirectory() {
    auto [directory_client, directory_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
    {
      auto [root_client, root_server] = fidl::Endpoints<fuchsia_io::Directory>::Create();
      EXPECT_TRUE(outgoing_.Serve(std::move(root_server)).is_ok());
      EXPECT_TRUE(fidl::WireCall(root_client)
                      ->Open("svc", fuchsia_io::kPermReadable, {}, directory_server.TakeChannel())
                      .ok());
    }
    // Drain OutgoingDirectory's initial sync-check task and the Open("svc") + root_client close
    // so tests start from an idle loop.
    loop_.RunUntilIdle();
    return CreateMetrics(std::move(directory_client));
  }

  FakeLogger& logger() { return logger_; }
  FakeLoggerFactory& factory() { return factory_; }
  async::TestLoop& loop() { return loop_; }
  fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLoggerFactory>& factory_bindings() {
    return factory_bindings_;
  }
  fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLogger>& logger_bindings() {
    return logger_bindings_;
  }

 private:
  // Declared in dependency order so reverse destruction tears down outgoing directory and server
  // bindings while `loop_` is still alive, and destroys `loop_` before `factory_` and `logger_`.
  FakeLogger logger_;
  FakeLoggerFactory factory_;
  async::TestLoop loop_;
  fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLoggerFactory> factory_bindings_;
  fidl::ServerBindingGroup<fuchsia_metrics::MetricEventLogger> logger_bindings_;
  component::OutgoingDirectory outgoing_{loop_.dispatcher()};
  std::optional<cobalt::MetricsImpl> metrics_;
};

// Passing an empty batch does not post a connect/log task or contact the factory.
TEST_F(MetricsImplTest, EmptyEventsBatchDoesNotConnectOrLog) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();
  metrics.LogMetricEvents({});
  EXPECT_FALSE(loop().RunUntilIdle());

  EXPECT_EQ(0u, factory().create_logger_count());
  EXPECT_EQ(0u, logger().logged_events_count());
}

// If connecting to MetricEventLoggerFactory through an invalid directory client fails
// synchronously, the events are dropped cleanly without contacting the factory.
// Note: one-way fuchsia.io/Directory.Open calls suppress ZX_ERR_PEER_CLOSED for pipelining,
// whereas an invalid directory handle fails synchronously with ZX_ERR_BAD_HANDLE.
TEST_F(MetricsImplTest, ConnectFailureDropsEvents) {
  cobalt::MetricsImpl& metrics = CreateMetrics(fidl::ClientEnd<fuchsia_io::Directory>());
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());

  EXPECT_EQ(0u, factory().create_logger_count());
  EXPECT_EQ(0u, logger().logged_events_count());
}

// When MetricEventLoggerFactory is absent from the served directory, pipelined Directory.Open
// closes the factory channel without an epitaph (raw ZX_CHANNEL_PEER_CLOSED), dropping the batch,
// and MetricsImpl reconnects once the service becomes available.
TEST_F(MetricsImplTest, UnroutedFactoryRawPeerClosedReconnectsOnceAvailable) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();
  ASSERT_EQ(ZX_OK, RemoveFactoryServiceEntry());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(0u, factory().create_logger_count());
  EXPECT_EQ(0u, logger().logged_events_count());

  ASSERT_EQ(ZX_OK, AddFactoryServiceEntry());
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());
}

// If MetricEventLoggerFactory closes its channel with an epitaph (transport/framework error on
// CreateMetricEventLogger), the batch is dropped and the next LogMetricEvents reconnects.
TEST_F(MetricsImplTest, CreateLoggerPeerClosedReconnectsOnNextLog) {
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kCloseFactoryChannel);
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(kProjectId, factory().last_project_id());
  EXPECT_EQ(0u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());
}

// If the factory rejects CreateMetricEventLogger and closes the logger channel, the failed batch is
// dropped, and a subsequent LogMetricEvents call reconnects and logs events.
TEST_F(MetricsImplTest, CreateLoggerErrorAndClosedLoggerReconnectsOnNextLog) {
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kRejectAndCloseLogger);
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(kProjectId, factory().last_project_id());
  EXPECT_EQ(0u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());
}

// Even if a rejecting factory keeps the requested logger channel open instead of closing it,
// CreateMetricEventLogger's domain error resets the client so the next LogMetricEvents reconnects.
TEST_F(MetricsImplTest, CreateLoggerDomainErrorWithOpenLoggerReconnectsOnNextLog) {
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kRejectAndKeepLoggerOpen);
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(kProjectId, factory().last_project_id());
  EXPECT_EQ(0u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());
}

// Closing the logger channel either during an in-flight LogMetricEvents call or while idle causes
// MetricsImpl to reconnect from the service directory on the next LogMetricEvents call.
TEST_F(MetricsImplTest, PeerClosedLoggerMidCallAndWhileIdleReconnects) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  // Close the logger mid-call during the first LogMetricEvents request.
  logger().set_next_action(FakeLogger::LogAction::kCloseChannel);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(0u, logger().logged_events_count());

  // Next call reconnects and succeeds.
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());

  // Close the active logger channel while idle, then verify the next call reconnects again.
  EXPECT_TRUE(logger_bindings().RemoveAll());
  EXPECT_TRUE(loop().RunUntilIdle());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(3u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(2u, logger().logged_events_count());
}

// Per-batch domain errors (e.g. kInvalidArguments) keep the existing logger connection, whereas
// Error::kShutDown resets the logger so subsequent batches reconnect.
TEST_F(MetricsImplTest, LogMetricEventsShutDownReconnectsWhileInvalidArgumentsKeepsConnection) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  logger().set_next_action(FakeLogger::LogAction::kReplyInvalidArguments);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(0u, logger().logged_events_count());

  // Connection remains valid after kInvalidArguments without reconnecting.
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(1u, logger().logged_events_count());

  // Error::kShutDown resets the client so the following batch reconnects.
  logger().set_next_action(FakeLogger::LogAction::kReplyShutDown);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(1u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(2u, logger().logged_events_count());
}

// Multiple batches queued back-to-back share a single connection attempt, and pipelined batches on
// a failing connection passivate cleanly without clobbering a subsequent reconnect.
TEST_F(MetricsImplTest, PipelinedBatchesShareConnectionAndRecoverCleanly) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  // Two pipelined batches on initial connect share a single CreateMetricEventLogger call.
  metrics.LogMetricEvents(OneCountEvent());
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(2u, logger().logged_events_count());

  // Two pipelined batches when the logger closes mid-call drop cleanly without clobbering the
  // following reconnect.
  logger().set_next_action(FakeLogger::LogAction::kCloseChannel);
  metrics.LogMetricEvents(OneCountEvent());
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());
  EXPECT_EQ(2u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(3u, logger().logged_events_count());

  // Two pipelined batches when the logger replies kShutDown also drop cleanly and reconnect on the
  // next batch.
  logger().set_next_action(FakeLogger::LogAction::kReplyShutDown);
  metrics.LogMetricEvents(OneCountEvent());
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(3u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(3u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(4u, logger().logged_events_count());
}

// Repeated consecutive connection failures apply exponential backoff starting on the 2nd failure
// (allowing the 1st retry immediately), and a healthy session resets the failure counter to 0.
TEST_F(MetricsImplTest, RepeatedConnectFailuresApplyExponentialBackoffAndResetOnSuccess) {
  cobalt::MetricsImpl& metrics = CreateMetricsServingTestDirectory();

  // Failure #1 at t = 0: first retry remains immediately allowed (0ms backoff).
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kCloseFactoryChannel);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(1u, factory().create_logger_count());

  // Failure #2 at t = 0: runs immediately, then arms kInitialReconnectBackoff (100ms).
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kCloseFactoryChannel);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());

  // At t = 99ms (1ms before backoff expires), batches are dropped without contacting the factory.
  loop().RunFor(cobalt::MetricsImpl::kInitialReconnectBackoff - zx::msec(1));
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(2u, factory().create_logger_count());
  EXPECT_EQ(0u, logger().logged_events_count());

  // At t = 100ms, Failure #3 runs and doubles backoff to 200ms (until t = 300ms).
  loop().RunFor(zx::msec(1));
  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kCloseFactoryChannel);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(3u, factory().create_logger_count());

  // At t = 299ms, still gated by the 200ms backoff.
  loop().RunFor((cobalt::MetricsImpl::kInitialReconnectBackoff * 2) - zx::msec(1));
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(3u, factory().create_logger_count());

  // At t = 300ms, attempt #4 succeeds and logs the event, resetting consecutive failures to 0.
  loop().RunFor(zx::msec(1));
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(4u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(1u, logger().logged_events_count());

  // Prove the failure counter was reset to 0: after an idle disconnect and one failed reconnect at
  // t = 300ms (0 -> 1), the very next batch at t = 300ms (0ms elapsed) still retries immediately.
  EXPECT_TRUE(logger_bindings().RemoveAll());
  EXPECT_TRUE(loop().RunUntilIdle());

  factory().set_next_create_action(FakeLoggerFactory::CreateAction::kCloseFactoryChannel);
  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(5u, factory().create_logger_count());
  EXPECT_EQ(1u, logger().logged_events_count());

  metrics.LogMetricEvents(OneCountEvent());
  EXPECT_TRUE(loop().RunUntilIdle());
  EXPECT_EQ(6u, factory().create_logger_count());
  EXPECT_EQ(0u, factory_bindings().size());
  EXPECT_EQ(2u, logger().logged_events_count());
}

}  // namespace
