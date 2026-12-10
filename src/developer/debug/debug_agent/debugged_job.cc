// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/debugged_job.h"

#include "lib/syslog/cpp/macros.h"
#include "src/developer/debug/debug_agent/component_manager.h"
#include "src/developer/debug/debug_agent/debug_agent.h"
#include "src/developer/debug/debug_agent/debugged_process.h"
#include "src/developer/debug/debug_agent/system_interface.h"
#include "src/developer/debug/debug_agent/time.h"

namespace debug_agent {

DebuggedJobCreateInfo::DebuggedJobCreateInfo(std::unique_ptr<JobHandle> handle)
    : handle(std::move(handle)) {}

DebuggedJob::DebuggedJob(DebugAgent* debug_agent) : debug_agent_(debug_agent) {}

debug::Status DebuggedJob::Init(DebuggedJobCreateInfo&& info) {
  if (info.handle == nullptr) {
    return debug::Status("Cannot initialize DebuggedJob with an invalid JobHandle.");
  }

  job_handle_ = std::move(info.handle);

  JobHandle::AttachConfig config;
  switch (info.priority) {
    case debug_ipc::AttachConfig::Priority::kMinimal:
      config.exception_channel_type = JobExceptionChannelType::kNone;
      config.catch_exceptions = false;
      break;
    case debug_ipc::AttachConfig::Priority::kWeak:
    case debug_ipc::AttachConfig::Priority::kStrong:
      config.exception_channel_type = JobExceptionChannelType::kDebugger;
      config.catch_exceptions = info.catch_exceptions;
      break;
  }

  if (auto status = job_handle_->Attach(this, config); status.has_error()) {
    return status;
  }

  type_ = config.exception_channel_type;
  catch_exceptions_ = config.catch_exceptions;
  return debug::Status();
}

debug::Status DebuggedJob::SetCatchExceptions(bool catch_exceptions) {
  if (!job_handle_) {
    return debug::Status("DebuggedJob is not initialized.");
  }
  if (catch_exceptions_ == catch_exceptions) {
    return debug::Status();
  }
  if (type_ != JobExceptionChannelType::kDebugger) {
    return debug::Status("Cannot catch exceptions without a debugger job exception channel.");
  }

  JobHandle::AttachConfig config;
  config.exception_channel_type = type_;
  config.catch_exceptions = catch_exceptions;
  if (debug::Status status = job_handle_->Attach(this, config); status.has_error()) {
    return status;
  }

  catch_exceptions_ = catch_exceptions;
  return debug::Status();
}

void DebuggedJob::OnProcessStarting(std::unique_ptr<ProcessHandle> process,
                                    std::unique_ptr<ExceptionHandle> exception) {
  FX_DCHECK(debug_agent_);
  FX_DCHECK(exception);

  debug_agent_->OnProcessChanged(DebugAgent::ProcessChangedHow::kStarting, std::move(process),
                                 exception->GetTid());
}

void DebuggedJob::OnProcessNameChanged(std::unique_ptr<ProcessHandle> process_handle,
                                       std::unique_ptr<ExceptionHandle> exception) {
  FX_DCHECK(debug_agent_);
  FX_DCHECK(exception);

  debug_agent_->OnProcessChanged(DebugAgent::ProcessChangedHow::kNameChanged,
                                 std::move(process_handle), exception->GetTid());
}

void DebuggedJob::OnUnhandledException(std::unique_ptr<ExceptionHandle> exception_handle) {
  FX_DCHECK(debug_agent_);
  FX_DCHECK(exception_handle);

  const zx_koid_t pid = exception_handle->GetPid();
  if (pid != ZX_KOID_INVALID && pid == debug_agent_->system_interface().GetCurrentProcessKoid()) {
    // Never catch debug_agent's own exceptions on a job channel; leave them at TRY_NEXT so
    // external crash handlers can observe them without deadlocking debug_agent.
    return;
  }

  // Processes already attached via their own exception channel handle exceptions directly; skip
  // duplicate delivery on the job channel.
  DebuggedProcess* process = debug_agent_->GetDebuggedProcess(pid);
  if (process && process->IsAttached()) {
    return;
  }

  // Yield to a distinct catching client job attached to this same job (for example, when both
  // root_job_ and an explicit attach to root_job_->koid() exist) so root_job_ does not handle
  // backtrace requests or exceptions owned by jobs_[root_koid].
  if (DebuggedJob* client_job = debug_agent_->GetDebuggedJob(koid());
      client_job && client_job != this && client_job->catches_exceptions()) {
    return;
  }

  // Let exceptions released with TRY_NEXT by DebugAgent::OnDetach or failed OnKill pass through
  // untouched instead of consuming a detached backtrace request or re-tracking the detached
  // process.
  if (debug_agent_->IsDetachedPendingException(exception_handle->GetKoid())) {
    return;
  }

  // Handle Zircon backtrace requests before DebuggedThread::UpdateForSoftwareBreakpoint can rewind
  // x64 RIP. Non-root jobs always forward backtrace requests untouched at TRY_NEXT to crashsvc.
  // DebugAgent's default root_job_ sets catch_exceptions = false and never invokes
  // OnUnhandledException, whereas a catching DebuggedJob matching DebugAgent::IsRootJob(koid())
  // (such as an explicit client attach to root_job_->koid()) silently consumes backtrace requests
  // with HandleBacktraceRequest(true) and kHandled so watchdogs like storage_watchdog don't reach
  // crashsvc and reboot the device (https://fxbug.dev/589545046).
  const bool is_root_job = debug_agent_->IsRootJob(koid());
  auto backtrace_result = exception_handle->HandleBacktraceRequest(is_root_job);
  if (backtrace_result.is_error()) {
    LOGS(Warn) << "Failed to handle backtrace request for pid " << pid << ": "
               << backtrace_result.error_value().message();
    return;
  }
  if (backtrace_result.value()) {
    return;
  }

  std::unique_ptr<ProcessHandle> process_handle;
  if (!process) {
    process_handle = exception_handle->GetProcessHandle();
    if (!process_handle) {
      process_handle = job_handle_->FindProcess(pid);
    }
    if (!process_handle) {
      LOGS(Warn) << "Got exception for unknown process pid: " << pid;
      return;
    }
  }

  const zx_koid_t process_job_koid =
      process ? process->process_handle().GetJobKoid() : process_handle->GetJobKoid();

  // Yield to any catching descendant job so neither the root job nor an ancestor job reports or
  // holds an exception owned by a narrower job attachment.
  if (debug_agent_->IsAttachedToDescendantJobOf(koid(), process_job_koid)) {
    return;
  }

  FX_DCHECK(type_ == JobExceptionChannelType::kDebugger);
  const bool supports_second_chance = process_job_koid == koid();

  // In headless mode without a debug_ipc client, defer first-chance exceptions on direct-parent
  // debugger watches so in-process exception handlers run before DebugAgent reports a fatal crash.
  if (supports_second_chance && !debug_agent_->is_connected()) {
    if (auto strategy = exception_handle->GetStrategy();
        strategy.is_ok() && strategy.value() == debug_ipc::ExceptionStrategy::kFirstChance) {
      auto status = exception_handle->SetStrategy(debug_ipc::ExceptionStrategy::kSecondChance);
      if (status.ok()) {
        return;
      }
      LOGS(Warn) << "Failed to defer exception to second chance: " << status.message();
    }
  }

  if (!process) {
    debug_ipc::NotifyProcessStarting notify;
    notify.type = debug_ipc::NotifyProcessStarting::Type::kAttach;
    notify.koid = process_handle->GetKoid();
    notify.name = process_handle->GetName();
    notify.timestamp = GetNowTimestamp();
    notify.components =
        debug_agent_->system_interface().GetComponentManager().FindComponentInfo(*process_handle);
    notify.attach_config = {
        .priority = debug_ipc::AttachConfig::Priority::kMinimal,
        .target = debug_ipc::TaskType::kJob,
    };
    notify.shared_address_space = process_handle->GetSharedAddressSpace();

    if (debug::Status status = debug_agent_->TrackProcess(std::move(process_handle), &process);
        status.has_error() || !process) {
      LOGS(Warn) << "Failed to attach on-demand to process pid " << pid << ": " << status.message();
      return;
    }
    debug_agent_->SendNotification(notify);
  }

  process->OnException(std::move(exception_handle), supports_second_chance);
}

}  // namespace debug_agent
