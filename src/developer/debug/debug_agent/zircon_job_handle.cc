// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_job_handle.h"

#include <lib/syslog/cpp/macros.h>

#include "src/developer/debug/debug_agent/zircon_exception_handle.h"
#include "src/developer/debug/debug_agent/zircon_process_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/shared/message_loop_fuchsia.h"

namespace debug_agent {

ZirconJobHandle::ZirconJobHandle(zx::job j)
    : job_koid_(zircon::KoidForObject(j)), job_(std::move(j)) {}

ZirconJobHandle::ZirconJobHandle(const ZirconJobHandle& other) : job_koid_(other.job_koid_) {
  other.job_.duplicate(ZX_RIGHT_SAME_RIGHTS, &job_);
}

std::unique_ptr<JobHandle> ZirconJobHandle::Duplicate() const {
  return std::make_unique<ZirconJobHandle>(*this);
}

std::string ZirconJobHandle::GetName() const { return zircon::NameForObject(job_); }

std::vector<std::unique_ptr<JobHandle>> ZirconJobHandle::GetChildJobs() const {
  std::vector<std::unique_ptr<JobHandle>> result;
  for (auto& zx_job : zircon::GetChildJobs(job_))
    result.push_back(std::make_unique<ZirconJobHandle>(std::move(zx_job)));
  return result;
}

std::vector<std::unique_ptr<ProcessHandle>> ZirconJobHandle::GetChildProcesses() const {
  std::vector<std::unique_ptr<ProcessHandle>> result;
  for (auto& zx_process : zircon::GetChildProcesses(job_))
    result.push_back(std::make_unique<ZirconProcessHandle>(std::move(zx_process)));
  return result;
}

debug::Status ZirconJobHandle::Attach(JobExceptionObserver* observer, AttachConfig attach_config) {
  if (!observer || attach_config.exception_channel_type == JobExceptionChannelType::kNone) {
    if (job_watch_handle_.watching()) {
      job_watch_handle_.StopWatching();
    }
    exception_observer_ = observer;
    exception_channel_type_ = JobExceptionChannelType::kNone;
    catch_exceptions_ = false;
    return debug::Status();
  }

  if (job_watch_handle_.watching() &&
      attach_config.exception_channel_type != exception_channel_type_) {
    job_watch_handle_.StopWatching();
  }

  debug::Status status;

  if (!job_watch_handle_.watching()) {
    // Registering for the first time or re-registering after StopWatching().
    debug::MessageLoopFuchsia* loop = debug::MessageLoopFuchsia::Current();
    FX_DCHECK(loop);  // Loop must be created on this thread first.

    DEBUG_LOG(Agent) << "Registering for JobExceptions";
    debug::MessageLoopFuchsia::WatchJobConfig watch_config;
    watch_config.job_name = GetName();
    watch_config.job_handle = job_.get();
    watch_config.job_koid = job_koid_;
    watch_config.use_debugger_channel =
        attach_config.exception_channel_type == JobExceptionChannelType::kDebugger;
    watch_config.watcher = this;
    status = debug::ZxStatus(loop->WatchJobExceptions(std::move(watch_config), &job_watch_handle_));
  }

  if (status.ok()) {
    exception_observer_ = observer;
    exception_channel_type_ = attach_config.exception_channel_type;
    catch_exceptions_ = attach_config.catch_exceptions;
  } else if (!job_watch_handle_.watching()) {
    exception_channel_type_ = JobExceptionChannelType::kNone;
    catch_exceptions_ = false;
  }
  return status;
}

void ZirconJobHandle::OnJobException(zx::exception exception, zx_exception_info_t exception_info) {
  const bool forward_non_start_exceptions =
      exception_channel_type_ == JobExceptionChannelType::kException ||
      (exception_channel_type_ == JobExceptionChannelType::kDebugger && catch_exceptions_);
  if (!forward_non_start_exceptions && exception_info.type != ZX_EXCP_PROCESS_STARTING &&
      exception_info.type != ZX_EXCP_USER) {
    // Non-start exceptions also arrive on kDebugger job channels under RFC-0281. Leave them at
    // default ZX_EXCEPTION_STATE_TRY_NEXT when catch_exceptions_ is false so downstream exception
    // channels handle them.
    return;
  }

  zx::thread thread;
  zx_status_t status = exception.get_thread(&thread);
  if (status != ZX_OK) {
    LOGS(Warn) << "Failed to get thread " << exception_info.tid
               << " from exception_info: " << zx_status_get_string(status);
    return;
  }

  zx_exception_report_t report = {};
  status =
      thread.get_info(ZX_INFO_THREAD_EXCEPTION_REPORT, &report, sizeof(report), nullptr, nullptr);
  if (status != ZX_OK) {
    LOGS(Warn) << "Failed to get thread exception report for thread " << exception_info.tid << ": "
               << zx_status_get_string(status);
    return;
  }

  if (exception_info.type == ZX_EXCP_USER &&
      report.context.synth_code != ZX_EXCP_USER_CODE_PROCESS_NAME_CHANGED) {
    return;
  }

  std::unique_ptr<ZirconProcessHandle> process_handle;
  if (exception_info.type == ZX_EXCP_PROCESS_STARTING || exception_info.type == ZX_EXCP_USER) {
    zx::process process;
    if (zx_status_t proc_status = exception.get_process(&process); proc_status != ZX_OK) {
      LOGS(Warn) << "Failed to get process " << exception_info.pid
                 << " from exception_info: " << zx_status_get_string(proc_status);
      return;
    }
    process_handle = std::make_unique<ZirconProcessHandle>(std::move(process));
  }

  auto exception_handle =
      std::make_unique<ZirconExceptionHandle>(std::move(exception), exception_info, report);
  if (exception_info.type == ZX_EXCP_PROCESS_STARTING) {
    exception_observer_->OnProcessStarting(std::move(process_handle), std::move(exception_handle));
  } else if (exception_info.type == ZX_EXCP_USER) {
    exception_observer_->OnProcessNameChanged(std::move(process_handle),
                                              std::move(exception_handle));
  } else {
    FX_DCHECK(forward_non_start_exceptions);
    // We got an architectural or policy exception on a kException or opted-in kDebugger job
    // channel. Forward it to the observer for interactive or crash reporting.
    exception_observer_->OnUnhandledException(std::move(exception_handle));
  }
}

}  // namespace debug_agent
