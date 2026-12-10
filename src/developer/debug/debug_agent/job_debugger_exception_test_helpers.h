// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_DEBUGGER_EXCEPTION_TEST_HELPERS_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_DEBUGGER_EXCEPTION_TEST_HELPERS_H_

#include <fidl/fuchsia.debugger/cpp/fidl.h>
#include <lib/async/default.h>
#include <lib/fit/function.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/types.h>

#include <memory>
#include <string>
#include <utility>
#include <vector>

#include <gtest/gtest.h>

#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debug_agent_observer.h"
#include "src/developer/debug/debug_agent/debug_agent_server.h"
#include "src/developer/debug/debug_agent/test_utils.h"
#include "src/developer/debug/ipc/protocol.h"
#include "src/developer/debug/shared/message_loop.h"
#include "src/lib/fxl/macros.h"

namespace debug_agent {

// Observes DebugAgent notifications in emission order for mock and live tests.
class RecordingNotificationObserver : public DebugAgentObserver {
 public:
  explicit RecordingNotificationObserver(DebugAgent* agent) : agent_(agent) {
    FX_DCHECK(agent_);
    agent_->AddObserver(this);
  }

  ~RecordingNotificationObserver() { agent_->RemoveObserver(this); }

  void OnNotification(const debug_ipc::NotifyProcessStarting& notify) override {
    events_.push_back("process_starting");
    process_starts_.push_back(notify);
  }

  void OnNotification(const debug_ipc::NotifyThreadStarting& notify) override {
    events_.push_back("thread_starting");
  }

  void OnNotification(const debug_ipc::NotifyException& notify) override {
    events_.push_back("exception");
    exceptions_.push_back(notify);
    if (on_exception_) {
      on_exception_(notify);
    }
  }

  void OnNotification(const debug_ipc::NotifyProcessExiting& notify) override {
    events_.push_back("process_exiting");
    if (on_process_exiting_) {
      on_process_exiting_(notify);
    }
  }

  void set_on_exception(fit::function<void(const debug_ipc::NotifyException&)> cb) {
    on_exception_ = std::move(cb);
  }
  void set_on_process_exiting(fit::function<void(const debug_ipc::NotifyProcessExiting&)> cb) {
    on_process_exiting_ = std::move(cb);
  }

  const std::vector<std::string>& events() const { return events_; }
  const std::vector<debug_ipc::NotifyProcessStarting>& process_starts() const {
    return process_starts_;
  }
  const std::vector<debug_ipc::NotifyException>& exceptions() const { return exceptions_; }

 private:
  DebugAgent* agent_ = nullptr;
  std::vector<std::string> events_;
  std::vector<debug_ipc::NotifyProcessStarting> process_starts_;
  std::vector<debug_ipc::NotifyException> exceptions_;
  fit::function<void(const debug_ipc::NotifyException&)> on_exception_;
  fit::function<void(const debug_ipc::NotifyProcessExiting&)> on_process_exiting_;

  FXL_DISALLOW_COPY_AND_ASSIGN(RecordingNotificationObserver);
};

class RecordingFidlFatalClient : public fidl::AsyncEventHandler<fuchsia_debugger::DebugAgent> {
 public:
  RecordingFidlFatalClient(fidl::ClientEnd<fuchsia_debugger::DebugAgent> client_end,
                           async_dispatcher_t* dispatcher, fit::closure on_fatal = {})
      : client_(std::move(client_end), dispatcher, this), on_fatal_(std::move(on_fatal)) {}

  void OnFatalException(
      fidl::Event<fuchsia_debugger::DebugAgent::OnFatalException>& event) override {
    exceptions_.emplace_back(event);
    if (on_fatal_) {
      on_fatal_();
    }
  }

  void handle_unknown_event(
      fidl::UnknownEventMetadata<fuchsia_debugger::DebugAgent> metadata) override {}

  fidl::Client<fuchsia_debugger::DebugAgent>& client() { return client_; }

  const std::vector<fidl::Event<fuchsia_debugger::DebugAgent::OnFatalException>>& exceptions()
      const {
    return exceptions_;
  }

 private:
  std::vector<fidl::Event<fuchsia_debugger::DebugAgent::OnFatalException>> exceptions_;
  fidl::Client<fuchsia_debugger::DebugAgent> client_;
  fit::closure on_fatal_;
};

// Keeps an observer attached across DebugAgentServer unbinding so teardown does not quit the loop.
class ScopedFidlFatalClient {
 public:
  ScopedFidlFatalClient(DebugAgent* agent, debug::MessageLoop* loop, fit::closure on_fatal = {})
      : loop_(loop), keep_alive_observer_(agent) {
    auto [client_end, server_end] = *fidl::CreateEndpoints<fuchsia_debugger::DebugAgent>();
    client_ = std::make_unique<RecordingFidlFatalClient>(
        std::move(client_end), async_get_default_dispatcher(), std::move(on_fatal));
    DebugAgentServer::BindServer(async_get_default_dispatcher(), std::move(server_end),
                                 agent->GetWeakPtr());
  }

  ~ScopedFidlFatalClient() {
    client_.reset();
    loop_->RunUntilNoTasks();
  }

  // Performs a no-op two-way AttachTo("") round-trip (rejected with kNoPattern without mutating
  // agent state) to drain prior FIDL events on the channel and pending loop tasks.
  void Sync() {
    fuchsia_debugger::Filter invalid_filter;
    invalid_filter.type(fuchsia_debugger::FilterType::kMoniker);
    bool reply_received = false;
    client_->client()
        ->AttachTo(invalid_filter)
        .Then([&](fidl::Result<fuchsia_debugger::DebugAgent::AttachTo>& result) {
          EXPECT_TRUE(result.is_error());
          EXPECT_TRUE(result.error_value().is_domain_error());
          EXPECT_EQ(result.error_value().domain_error(), fuchsia_debugger::FilterError::kNoPattern);
          reply_received = true;
          loop_->QuitNow();
        });
    ASSERT_TRUE(RunLoopWithTimeout(*loop_));
    EXPECT_TRUE(reply_received);
    loop_->RunUntilNoTasks();
  }

  const std::vector<fidl::Event<fuchsia_debugger::DebugAgent::OnFatalException>>& exceptions()
      const {
    return client_->exceptions();
  }

 private:
  debug::MessageLoop* loop_;
  RecordingNotificationObserver keep_alive_observer_;
  std::unique_ptr<RecordingFidlFatalClient> client_;

  FXL_DISALLOW_COPY_AND_ASSIGN(ScopedFidlFatalClient);
};

inline void DetachTask(DebugAgent* agent, zx_koid_t koid) {
  debug_ipc::DetachRequest request;
  request.koid = koid;
  debug_ipc::DetachReply reply;
  agent->OnDetach(request, &reply);
  EXPECT_TRUE(reply.status.ok()) << reply.status.message();
}

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_JOB_DEBUGGER_EXCEPTION_TEST_HELPERS_H_
