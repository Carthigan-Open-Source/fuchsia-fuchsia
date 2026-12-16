// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdb/debug_adapter/dap_session_decorator.h"

#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>

#include <algorithm>
#include <chrono>
#include <string>
#include <utility>
#include <vector>

#include <dap/protocol.h>
#include <dap/typeof.h>

#include "src/developer/debug/zxdb/client/analytics_reporter.h"
#include "src/developer/debug/zxdb/client/session.h"
#include "src/developer/debug/zxdb/debug_adapter/async_backtrace_subscription.h"
#include "src/developer/debug/zxdb/debug_adapter/context.h"
#include "src/developer/debug/zxdb/debug_adapter/handlers/request_pause.h"
#include "src/developer/debug/zxdb/debug_adapter/handlers/request_threads.h"
#include "src/developer/debug/zxdb/debug_adapter/handlers/request_tracepoint.h"
#include "src/lib/fxl/memory/ref_counted.h"
#include "src/lib/fxl/memory/ref_ptr.h"

namespace zxdb {
namespace {

void RecordStoppedEvent(const dap::StoppedEvent& stopped, DapEventSummaryReport& summary) {
  if (stopped.reason == "breakpoint" || stopped.reason == "data breakpoint") {
    ++summary.stopped_breakpoint_count;
  } else if (stopped.reason == "exception") {
    ++summary.stopped_exception_count;
  } else if (stopped.reason == "pause") {
    ++summary.stopped_pause_count;
  } else if (stopped.reason == "step") {
    ++summary.stopped_step_count;
  } else {
    ++summary.stopped_other_count;
  }
}

void RecordOutboundEvent(const dap::TypeInfo* event_typeinfo, const void* event,
                         DapEventSummaryReport& summary) {
  if (!event_typeinfo || !event) {
    return;
  }
  if (event_typeinfo == dap::TypeOf<dap::InitializedEvent>::type()) {
    ++summary.initialized_count;
  } else if (event_typeinfo == dap::TypeOf<dap::ProcessEvent>::type()) {
    ++summary.process_count;
  } else if (event_typeinfo == dap::TypeOf<dap::StoppedEvent>::type()) {
    RecordStoppedEvent(*static_cast<const dap::StoppedEvent*>(event), summary);
  } else if (event_typeinfo == dap::TypeOf<dap::ProcessStoppedEventZxdb>::type()) {
    ++summary.process_stopped_count;
  } else if (event_typeinfo == dap::TypeOf<dap::ThreadEvent>::type() ||
             event_typeinfo == dap::TypeOf<dap::ThreadEventZxdb>::type()) {
    ++summary.thread_event_count;
  } else if (event_typeinfo == dap::TypeOf<dap::BreakpointEvent>::type()) {
    ++summary.breakpoint_event_count;
  } else if (event_typeinfo == dap::TypeOf<dap::ZxdbTracepointEvent>::type()) {
    ++summary.tracepoint_hit_count;
  } else if (event_typeinfo == dap::TypeOf<dap::AsyncBacktraceUpdate>::type()) {
    ++summary.async_backtrace_update_count;
  } else if (event_typeinfo == dap::TypeOf<dap::InvalidatedEvent>::type()) {
    ++summary.invalidated_count;
  } else if (event_typeinfo == dap::TypeOf<dap::ExitedEvent>::type()) {
    ++summary.exited_count;
  } else if (event_typeinfo == dap::TypeOf<dap::TerminatedEvent>::type()) {
    ++summary.terminated_count;
  }
}

}  // namespace

class DapSessionDecorator::InFlightRequest
    : public fxl::RefCountedThreadSafe<DapSessionDecorator::InFlightRequest> {
 public:
  InFlightRequest(std::string request, fxl::WeakPtr<DebugAdapterContext> weak_context,
                  fxl::WeakPtr<zxdb::Session> weak_session)
      : request_(std::move(request)),
        start_time_(std::chrono::steady_clock::now()),
        weak_context_(std::move(weak_context)),
        weak_session_(std::move(weak_session)) {}

  ~InFlightRequest() { Cancel(); }

  fxl::WeakPtr<InFlightRequest> GetWeakPtr() { return weak_factory_.GetWeakPtr(); }

  void Cancel() {
    if (reported_) {
      return;
    }
    reported_ = true;
    DapRequestReport report;
    report.request = request_;
    report.duration = ComputeDuration();
    report.cancelled = true;
    EmitReport(report);
  }

  void Complete(bool has_error, fit::callback<void()> forward) {
    if (reported_) {
      return;
    }
    reported_ = true;

    DapRequestReport report;
    report.request = request_;
    report.duration = ComputeDuration();
    report.cancelled = !weak_context_;
    if (weak_context_) {
      report.has_error = has_error;
    }
    EmitReport(report);
    // Skip cppdap response callbacks once DebugAdapterContext is destroyed, since the underlying
    // session and stream buffers may no longer be valid.
    if (weak_context_) {
      forward();
    }
  }

 private:
  std::chrono::milliseconds ComputeDuration() const {
    auto elapsed = std::chrono::steady_clock::now() - start_time_;
    return std::max(std::chrono::milliseconds{0},
                    std::chrono::duration_cast<std::chrono::milliseconds>(elapsed));
  }

  void EmitReport(const DapRequestReport& report) const {
    if (weak_session_) {
      weak_session_->analytics().ReportDapRequest(report);
    }
  }

  const std::string request_;
  const std::chrono::steady_clock::time_point start_time_;
  fxl::WeakPtr<DebugAdapterContext> weak_context_;
  fxl::WeakPtr<zxdb::Session> weak_session_;
  bool reported_ = false;
  fxl::WeakPtrFactory<InFlightRequest> weak_factory_{this};
};

DapSessionDecorator::DapSessionDecorator(std::unique_ptr<dap::Session> inner,
                                         fxl::WeakPtr<zxdb::Session> weak_session)
    : inner_(std::move(inner)), weak_session_(std::move(weak_session)) {}

DapSessionDecorator::~DapSessionDecorator() = default;

void DapSessionDecorator::SetContext(fxl::WeakPtr<DebugAdapterContext> weak_context) {
  weak_context_ = std::move(weak_context);
}

void DapSessionDecorator::CancelInFlightRequests() {
  auto active = std::move(in_flight_requests_);
  in_flight_requests_.clear();
  for (const auto& weak_req : active) {
    if (weak_req) {
      weak_req->Cancel();
    }
  }
}

void DapSessionDecorator::setOnInvalidData(dap::OnInvalidData mode) {
  inner_->setOnInvalidData(mode);
}

void DapSessionDecorator::onError(const ErrorHandler& handler) { inner_->onError(handler); }

void DapSessionDecorator::connect(const std::shared_ptr<dap::Reader>& reader,
                                  const std::shared_ptr<dap::Writer>& writer) {
  inner_->connect(reader, writer);
}

void DapSessionDecorator::startProcessingMessages(const ClosedHandler& /*on_close*/) {
  // DapSessionDecorator state and weak pointers are single-threaded; poll via getPayload instead.
  FX_NOTREACHED();
}

std::function<void()> DapSessionDecorator::getPayload() { return inner_->getPayload(); }

void DapSessionDecorator::registerHandler(const dap::TypeInfo* typeinfo,
                                          const GenericRequestHandler& handler) {
  // Capture the request wire name at registration time because cppdap response TypeInfo names are
  // empty. Read weak_context_ and weak_session_ at dispatch time so handler registration does not
  // depend on SetContext call ordering.
  std::string request_name = typeinfo ? typeinfo->name() : "";

  inner_->registerHandler(typeinfo, [this, request_name = std::move(request_name), handler](
                                        const void* args,
                                        const RequestHandlerSuccessCallback& on_success,
                                        const RequestHandlerErrorCallback& on_error) {
    auto tracker = fxl::MakeRefCounted<InFlightRequest>(request_name, weak_context_, weak_session_);
    std::erase_if(in_flight_requests_,
                  [](const fxl::WeakPtr<InFlightRequest>& entry) { return !entry; });
    in_flight_requests_.push_back(tracker->GetWeakPtr());

    auto wrapped_success = [tracker, on_success](const dap::TypeInfo* response_typeinfo,
                                                 const void* response_data) {
      tracker->Complete(/*has_error=*/false, [&] { on_success(response_typeinfo, response_data); });
    };
    auto wrapped_error = [tracker, on_error](const dap::TypeInfo* response_typeinfo,
                                             const dap::Error& error) {
      tracker->Complete(/*has_error=*/true, [&] { on_error(response_typeinfo, error); });
    };
    handler(args, wrapped_success, wrapped_error);
  });
}

void DapSessionDecorator::registerHandler(const dap::TypeInfo* typeinfo,
                                          const GenericEventHandler& handler) {
  inner_->registerHandler(typeinfo, handler);
}

void DapSessionDecorator::registerHandler(const dap::TypeInfo* typeinfo,
                                          const GenericResponseSentHandler& handler) {
  inner_->registerHandler(typeinfo, handler);
}

bool DapSessionDecorator::send(const dap::TypeInfo* request_typeinfo,
                               const dap::TypeInfo* response_typeinfo, const void* request,
                               const GenericResponseHandler& response_handler) {
  return inner_->send(request_typeinfo, response_typeinfo, request, response_handler);
}

bool DapSessionDecorator::send(const dap::TypeInfo* event_typeinfo, const void* event) {
  if (!inner_->send(event_typeinfo, event)) {
    return false;
  }
  RecordOutboundEvent(event_typeinfo, event, event_summary_);
  return true;
}

}  // namespace zxdb
