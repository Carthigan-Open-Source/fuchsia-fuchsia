// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/client/analytics_reporter.h"

#include <chrono>
#include <utility>

#include "src/developer/debug/zxdb/client/analytics.h"
#include "src/developer/debug/zxdb/client/analytics_event.h"
#include "src/lib/analytics/cpp/core_dev_tools/environment_status.h"
#include "src/lib/uuid/uuid.h"

namespace zxdb {

AnalyticsReporter::AnalyticsReporter() : session_id_(uuid::Generate()) {}

void AnalyticsReporter::Init(Session* session) {
  session_ = session;
  start_time_ = std::chrono::steady_clock::now();
}

void AnalyticsReporter::ReportInvoked() const {
  Analytics::IfEnabledSendEvent(session_,
                                std::make_unique<analytics::core_dev_tools::InvokeEvent>());
}

void AnalyticsReporter::ReportSessionStarted() const {
  auto session_started = std::make_unique<SessionStarted>(session_id_);
  session_started->SetRunByAgent(analytics::core_dev_tools::IsRunByAgent());

  Analytics::IfEnabledSendEvent(session_, std::move(session_started));
}

void AnalyticsReporter::ReportSessionConnected(bool is_minidump, bool local_agent) const {
  auto connected = std::make_unique<SessionConnected>(session_id_);

  // Check for minidump first, since this will also set System::Where to local and we want to
  // differentiate between a locally running DebugAgent and a minidump.
  if (is_minidump) {
    connected->SetRemoteType(SessionConnected::RemoteType::kMinidump);
  } else if (local_agent) {
    connected->SetRemoteType(SessionConnected::RemoteType::kLocalAgent);
  } else {
    connected->SetRemoteType(SessionConnected::RemoteType::kRemoteAgent);
  }

  Analytics::IfEnabledSendEvent(session_, std::move(connected));
}

void AnalyticsReporter::ReportSessionEnded() const {
  auto session_ended = std::make_unique<SessionEnded>(session_id_);

  auto session_time = std::chrono::steady_clock::now() - start_time_;
  session_ended->SetSessionTime(
      std::chrono::duration_cast<std::chrono::milliseconds>(session_time));

  Analytics::IfEnabledSendEvent(session_, std::move(session_ended));
}

void AnalyticsReporter::ReportCommand(const CommandReport& report) const {
  auto command_event = std::make_unique<CommandEvent>(session_id_);
  command_event->FromCommandReport(report);

  Analytics::IfEnabledSendEvent(session_, std::move(command_event));
}

void AnalyticsReporter::ReportConsoleType(ConsoleType::Type type) const {
  auto console_type = std::make_unique<ConsoleType>(session_id_);
  console_type->SetConsoleType(type);

  Analytics::IfEnabledSendEvent(session_, std::move(console_type));
}

void AnalyticsReporter::ReportDapRequest(const DapRequestReport& report) const {
  if (dap_request_observer_) {
    dap_request_observer_(report);
  }

  auto event = std::make_unique<DapRequestEvent>(session_id_);
  event->FromDapRequestReport(report);
  Analytics::IfEnabledSendEvent(session_, std::move(event));
}

void AnalyticsReporter::ReportDapEventSummary(const DapEventSummaryReport& report) const {
  if (report.TotalCount() <= 0) {
    return;
  }
  if (dap_event_summary_observer_) {
    dap_event_summary_observer_(report);
  }

  auto event = std::make_unique<DapEventSummary>(session_id_);
  event->FromDapEventSummaryReport(report);
  Analytics::IfEnabledSendEvent(session_, std::move(event));
}

void AnalyticsReporter::SetDapRequestObserverForTesting(
    fit::function<void(const DapRequestReport&)> observer) {
  dap_request_observer_ = std::move(observer);
}

void AnalyticsReporter::SetDapEventSummaryObserverForTesting(
    fit::function<void(const DapEventSummaryReport&)> observer) {
  dap_event_summary_observer_ = std::move(observer);
}

}  // namespace zxdb
