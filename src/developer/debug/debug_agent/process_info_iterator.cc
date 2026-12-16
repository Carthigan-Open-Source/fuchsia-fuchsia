// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/process_info_iterator.h"

#include "src/developer/debug/debug_agent/backtrace_utils.h"
#include "src/developer/debug/debug_agent/component_manager.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debugged_thread.h"
#include "src/developer/debug/debug_agent/process_handle.h"
#include "src/developer/debug/debug_agent/system_interface.h"
#include "src/developer/debug/debug_agent/thread_handle.h"

namespace debug_agent {

ProcessInfoIterator::ProcessInfoIterator(
    fxl::WeakPtr<DebugAgent> debug_agent, std::vector<std::unique_ptr<ProcessHandle>> processes,
    std::optional<fuchsia_debugger::ThreadDetailsInterest> interest)
    : debug_agent_(std::move(debug_agent)),
      interest_(std::move(interest)),
      processes_(std::move(processes)) {
  // Do initializations if we were given some processes. The case where no processes matched a
  // filter or DebugAgent isn't actually attached to anything will return an error to the client
  // when they call |GetNext|.
  if (!processes_.empty()) {
    SetCurrentProcess(0);
  }
}

ProcessInfoIterator::~ProcessInfoIterator() = default;

void ProcessInfoIterator::SetCurrentProcess(size_t index) {
  process_index_ = index;
  current_process_ = processes_[process_index_].get();
  FX_DCHECK(current_process_);
  current_process_threads_ = current_process_->GetChildThreads();
  thread_index_ = 0;

  current_moniker_.clear();
  if (debug_agent_) {
    auto component_info =
        debug_agent_->system_interface().GetComponentManager().FindComponentInfo(*current_process_);
    if (!component_info.empty()) {
      current_moniker_ = component_info[0].moniker;
    }
  }
}

void ProcessInfoIterator::GetNext(GetNextCompleter::Sync& completer) {
  FX_DCHECK(debug_agent_);

  fuchsia_debugger::ProcessInfoIteratorGetNextResponse response;

  if (processes_.empty()) {
    // Not attached to anything yet. Return an error and hang up.
    completer.Reply(fit::error(fuchsia_debugger::ProcessInfoError::kNoProcesses));
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }

  if (!Advance()) {
    // No more processes, we're done.
    completer.Reply(fit::success(response));
    completer.Close(ZX_OK);
    return;
  }

  auto& info = response.info().emplace_back();

  info.process(current_process_->GetKoid());
  info.moniker(current_moniker_);
  info.thread(current_thread_->GetKoid());

  if (CaptureBacktrace()) {
    // Suspend the thread while capturing its backtrace.
    auto suspend_handle = current_thread_->Suspend();
    current_thread_->WaitForSuspension(DebuggedThread::DefaultSuspendDeadline());
    info.details().backtrace(GetBacktraceMarkupForThread(*current_process_, *current_thread_));
  }

  completer.Reply(fit::success(std::move(response)));
}

bool ProcessInfoIterator::Advance() {
  if (processes_.empty()) {
    return false;
  }

  while (thread_index_ == current_process_threads_.size()) {
    if (process_index_ + 1 >= processes_.size()) {
      current_thread_ = nullptr;
      return false;
    }
    SetCurrentProcess(process_index_ + 1);
  }

  current_thread_ = current_process_threads_[thread_index_++].get();
  return true;
}

bool ProcessInfoIterator::CaptureBacktrace() const {
  return interest_ && interest_->backtrace() && *interest_->backtrace();
}

}  // namespace debug_agent
