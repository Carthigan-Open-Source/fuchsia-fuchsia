// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zxdump_suspender.h"

#include <zircon/status.h>
#include <zircon/syscalls/object.h>

#include <chrono>
#include <memory>
#include <unordered_set>
#include <utility>

#include "src/developer/debug/debug_agent/zircon_process_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/shared/logging/logging.h"

namespace debug_agent {

namespace {

constexpr size_t kMaxSuspendRounds = 16;
constexpr auto kThreadSuspendTimeout = std::chrono::seconds(30);

template <typename T>
zx::result<std::vector<T>> GetInfoVector(const zx::object_base& obj, zx_object_info_topic_t topic) {
  size_t actual = 0;
  size_t avail = 0;
  zx_status_t status = zx_object_get_info(obj.get(), topic, nullptr, 0, &actual, &avail);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  std::vector<T> out;
  if (avail == 0) {
    return zx::ok(std::move(out));
  }
  out.resize(avail);
  status =
      zx_object_get_info(obj.get(), topic, out.data(), out.size() * sizeof(T), &actual, &avail);
  if (status != ZX_OK) {
    return zx::error(status);
  }
  out.resize(actual);
  return zx::ok(std::move(out));
}

bool HasProcessExited(const zx::process& process) {
  zx_info_process_t info = {};
  return process.get_info(ZX_INFO_PROCESS, &info, sizeof(info), nullptr, nullptr) == ZX_OK &&
         (info.flags & ZX_INFO_PROCESS_FLAG_EXITED) != 0;
}

}  // namespace

zx::result<ZxdumpSuspender> ZxdumpSuspender::SuspendProcess(zx::process target) {
  ZxdumpSuspender suspender;
  ZirconProcessHandle proc_handle(std::move(target));
  std::unique_ptr<SuspendHandle> token = proc_handle.Suspend();
  if (!token) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  suspender.tokens_.push_back(std::move(token));
  auto result =
      proc_handle.WaitForThreadsSuspended(std::chrono::steady_clock::now() + kThreadSuspendTimeout);
  if (!result.settled) {
    return zx::error(ZX_ERR_TIMED_OUT);
  }
  suspender.processes_.push_back(std::move(proc_handle.GetNativeHandle()));
  return zx::ok(std::move(suspender));
}

zx::result<ZxdumpSuspender> ZxdumpSuspender::SuspendJob(const zx::job& job) {
  const zx_koid_t self_koid = zircon::KoidForObject(*zx::process::self());
  ZxdumpSuspender suspender;
  std::unordered_set<zx_koid_t> seen;
  bool converged = false;
  for (size_t round = 0; round < kMaxSuspendRounds; ++round) {
    auto koids = GetInfoVector<zx_koid_t>(job, ZX_INFO_JOB_PROCESSES);
    if (koids.is_error()) {
      LOGS(Error) << "Cannot list the processes of job " << zircon::KoidForObject(job) << ": "
                  << zx_status_get_string(koids.status_value());
      return koids.take_error();
    }

    std::vector<std::unique_ptr<ZirconProcessHandle>> round_procs;
    bool saw_new_pid = false;
    for (zx_koid_t pid : *koids) {
      if (pid == ZX_KOID_INVALID || !seen.insert(pid).second) {
        continue;
      }
      if (pid == self_koid) {
        LOGS(Warn) << "Skipping self process " << pid << " during job suspend";
        continue;
      }
      saw_new_pid = true;
      zx::process proc;
      zx_status_t status = job.get_child(pid, ZX_RIGHT_SAME_RIGHTS, &proc);
      if (status == ZX_ERR_NOT_FOUND) {
        continue;
      }
      if (status != ZX_OK) {
        LOGS(Error) << "Cannot open process " << pid << ": " << zx_status_get_string(status);
        return zx::error(status);
      }
      auto proc_handle = std::make_unique<ZirconProcessHandle>(std::move(proc));
      std::unique_ptr<SuspendHandle> token = proc_handle->Suspend();
      if (!token) {
        // Dying or already exited.
        LOGS(Warn) << "Skipping process " << pid << " that could not be suspended";
        continue;
      }
      suspender.tokens_.push_back(std::move(token));
      round_procs.push_back(std::move(proc_handle));
    }

    if (!saw_new_pid) {
      converged = true;
      break;
    }

    for (auto& proc_handle : round_procs) {
      auto result = proc_handle->WaitForThreadsSuspended(std::chrono::steady_clock::now() +
                                                         kThreadSuspendTimeout);
      if (!result.settled) {
        LOGS(Error) << "Timed out waiting for process " << proc_handle->GetKoid() << " to suspend";
        return zx::error(ZX_ERR_TIMED_OUT);
      }
      // WaitForThreadsSuspended reports settled=true both when all threads are suspended and when
      // the process exited (all threads dying or dead). Skip exited processes before collection.
      if (HasProcessExited(proc_handle->GetNativeHandle())) {
        LOGS(Warn) << "Skipping process " << proc_handle->GetKoid()
                   << " that exited during suspend";
        continue;
      }
      suspender.processes_.push_back(std::move(proc_handle->GetNativeHandle()));
    }
  }
  if (!converged) {
    LOGS(Error) << "Job " << zircon::KoidForObject(job) << " still gains processes after "
                << kMaxSuspendRounds << " suspend rounds";
    return zx::error(ZX_ERR_TIMED_OUT);
  }
  return zx::ok(std::move(suspender));
}

}  // namespace debug_agent
