// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/minidump_iterator.h"

#include "fidl/fuchsia.debugger/cpp/fidl.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debugged_process.h"
#include "src/developer/debug/debug_agent/process_handle.h"

namespace debug_agent {

MinidumpIterator::MinidumpIterator(fxl::WeakPtr<DebugAgent> debug_agent,
                                   std::vector<std::unique_ptr<ProcessHandle>> processes)
    : processes_(std::move(processes)), debug_agent_(std::move(debug_agent)) {}

MinidumpIterator::~MinidumpIterator() = default;

void MinidumpIterator::GetNext(GetNextCompleter::Sync& completer) {
  FX_CHECK(debug_agent_);

  if (processes_.empty()) {
    completer.Reply(fit::error(fuchsia_debugger::MinidumpError::kNoProcesses));
    completer.Close(ZX_ERR_BAD_STATE);
    return;
  }

  zx::vmo vmo;
  if (!Advance()) {
    zx::vmo::create(0, 0, &vmo);

    completer.Reply(fit::success(
        fuchsia_debugger::MinidumpIteratorGetNextResponse{{.minidump = std::move(vmo)}}));

    completer.Close(ZX_OK);
    return;
  }

  // |current_process_| should always be valid after |Advance| returns true.
  FX_DCHECK(current_process_);

  std::vector<DebuggedThread*> threads;
  if (DebuggedProcess* debugged = debug_agent_->GetDebuggedProcess(current_process_->GetKoid())) {
    threads = debugged->GetThreads();
  }

  std::vector<uint8_t> core_data;
  if (auto status = current_process_->SaveMinidump(threads, &core_data); status.has_error()) {
    LOGS(Warn) << status.message();
    completer.Reply(fit::error(fuchsia_debugger::MinidumpError::kInternalError));
    return;
  }

  if (auto status = zx::vmo::create(core_data.size(), 0, &vmo); status != ZX_OK) {
    completer.Reply(fit::error(fuchsia_debugger::MinidumpError::kInternalError));
    return;
  }

  if (auto status = vmo.write(core_data.data(), 0, core_data.size()); status != ZX_OK) {
    completer.Reply(fit::error(fuchsia_debugger::MinidumpError::kInternalError));
    return;
  }

  completer.Reply(fit::success(
      fuchsia_debugger::MinidumpIteratorGetNextResponse{{.minidump = std::move(vmo)}}));
}

bool MinidumpIterator::Advance() {
  if (processes_.empty() || index_ == processes_.size()) {
    current_process_ = nullptr;
    return false;
  }

  current_process_ = processes_[index_++].get();
  return true;
}

}  // namespace debug_agent
