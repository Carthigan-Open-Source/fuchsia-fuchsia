// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_DAP_SESSION_DECORATOR_H_
#define SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_DAP_SESSION_DECORATOR_H_

#include <memory>
#include <vector>

#include <dap/session.h>

#include "src/developer/debug/zxdb/client/analytics_event.h"
#include "src/lib/fxl/memory/weak_ptr.h"

namespace zxdb {

class DebugAdapterContext;
class Session;

// Intercepts DAP request registrations and outbound events so DebugAdapterContext records request
// latency, outcomes, and connection-wide event counts without per-handler boilerplate.
//
// DapSessionDecorator is single-threaded. Callers must poll payloads on the main message loop
// thread via getPayload rather than spawning cppdap's background worker via
// startProcessingMessages.
class DapSessionDecorator final : public dap::Session {
 public:
  using dap::Session::registerHandler;
  using dap::Session::send;

  DapSessionDecorator(std::unique_ptr<dap::Session> inner,
                      fxl::WeakPtr<zxdb::Session> weak_session);
  ~DapSessionDecorator() override;

  void SetContext(fxl::WeakPtr<DebugAdapterContext> weak_context);
  void CancelInFlightRequests();
  const DapEventSummaryReport& event_summary() const { return event_summary_; }

  // dap::Session implementation:
  void setOnInvalidData(dap::OnInvalidData mode) override;
  void onError(const ErrorHandler& handler) override;
  void connect(const std::shared_ptr<dap::Reader>& reader,
               const std::shared_ptr<dap::Writer>& writer) override;
  void startProcessingMessages(const ClosedHandler& on_close) override;
  std::function<void()> getPayload() override;
  void registerHandler(const dap::TypeInfo* typeinfo,
                       const GenericRequestHandler& handler) override;
  void registerHandler(const dap::TypeInfo* typeinfo, const GenericEventHandler& handler) override;
  void registerHandler(const dap::TypeInfo* typeinfo,
                       const GenericResponseSentHandler& handler) override;
  bool send(const dap::TypeInfo* request_typeinfo, const dap::TypeInfo* response_typeinfo,
            const void* request, const GenericResponseHandler& response_handler) override;
  bool send(const dap::TypeInfo* event_typeinfo, const void* event) override;

 private:
  class InFlightRequest;

  std::unique_ptr<dap::Session> inner_;
  fxl::WeakPtr<zxdb::Session> weak_session_;
  fxl::WeakPtr<DebugAdapterContext> weak_context_;
  std::vector<fxl::WeakPtr<InFlightRequest>> in_flight_requests_;
  DapEventSummaryReport event_summary_;
};

}  // namespace zxdb

#endif  // SRC_DEVELOPER_DEBUG_ZXDB_DEBUG_ADAPTER_DAP_SESSION_DECORATOR_H_
