// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/zxdump_collector/lib/zxdump_suspender.h"

#include <lib/syslog/cpp/macros.h>
#include <lib/zx/clock.h>
#include <lib/zx/thread.h>
#include <lib/zx/time.h>
#include <zircon/status.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <string>
#include <string_view>
#include <unordered_set>
#include <utility>
#include <vector>

#include "src/developer/debug/debug_agent/zircon_utils.h"

namespace zxdump_collector {

namespace {

constexpr size_t kMaxSuspendRounds = 16;
constexpr size_t kMaxThreadCoalescePasses = 8;
constexpr zx::duration kThreadSuspendTimeout = zx::sec(30);

// Reads the address space layout directly from a live zx::process without retaining caches.
zx::result<AspaceLayout> ReadAspaceLayout(const zx::process& process) {
  auto maps = debug_agent::zircon::GetInfoVector<zx_info_maps_t>(process, ZX_INFO_PROCESS_MAPS);
  if (maps.is_error()) {
    return maps.take_error();
  }
  return zx::ok(ClassifyAspaces(*maps));
}

// Resume priority matching starnix_runner (suspend.rs): higher values resume first.
uint8_t ProcessResumePriority(const zx::process& process) {
  const std::string name = debug_agent::zircon::NameForObject(process);
  const std::string_view view(name);
  if (view.contains("starnix_kernel")) {
    return 4;
  }
  if (view.contains("suspend-service") || view.contains("android.system.suspend")) {
    return 3;
  }
  if (view.contains("system_server")) {
    return 2;
  }
  if (view.contains("surfaceflinger")) {
    return 1;
  }
  return 0;
}

bool HasProcessExited(const zx::process& process) {
  zx_info_process_t info = {};
  return process.get_info(ZX_INFO_PROCESS, &info, sizeof(info), nullptr, nullptr) == ZX_OK &&
         (info.flags & ZX_INFO_PROCESS_FLAG_EXITED) != 0;
}

// Returns true when the thread is suspended, in an exception, exiting, or no longer queryable.
bool IsThreadQuiescent(const zx::thread& thread) {
  zx_info_thread_t info = {};
  if (thread.get_info(ZX_INFO_THREAD, &info, sizeof(info), nullptr, nullptr) != ZX_OK) {
    return true;
  }
  return info.state == ZX_THREAD_STATE_SUSPENDED ||
         info.state == ZX_THREAD_STATE_BLOCKED_EXCEPTION || info.state == ZX_THREAD_STATE_DYING ||
         info.state == ZX_THREAD_STATE_DEAD;
}

zx_status_t WaitForThreadSuspended(const zx::thread& thread, zx::time deadline) {
  constexpr zx::duration kPollInterval = zx::msec(10);
  while (true) {
    if (IsThreadQuiescent(thread)) {
      return ZX_OK;
    }
    if (zx::clock::get_monotonic() >= deadline) {
      return ZX_ERR_TIMED_OUT;
    }
    const zx::time slice_deadline = std::min(zx::deadline_after(kPollInterval), deadline);
    zx_signals_t pending = 0;
    zx_status_t status =
        thread.wait_one(ZX_THREAD_SUSPENDED | ZX_THREAD_TERMINATED, slice_deadline, &pending);
    if (status == ZX_OK) {
      if ((pending & ZX_THREAD_TERMINATED) != 0) {
        return ZX_OK;
      }
    } else if (status != ZX_ERR_TIMED_OUT) {
      return status;
    }
  }
}

zx_status_t WaitForThreadsQuiescent(const zx::process& process, zx::time deadline) {
  std::unordered_set<zx_koid_t> waited_koids;
  for (size_t pass = 0; pass < kMaxThreadCoalescePasses; ++pass) {
    auto koids = debug_agent::zircon::GetInfoVector<zx_koid_t>(process, ZX_INFO_PROCESS_THREADS);
    if (koids.is_error()) {
      if (koids.status_value() == ZX_ERR_BAD_STATE) {
        return ZX_OK;
      }
      return koids.status_value();
    }

    bool found_live_thread = false;
    for (zx_koid_t tid : *koids) {
      if (!waited_koids.insert(tid).second) {
        continue;
      }
      zx::thread thread;
      zx_status_t status = process.get_child(tid, ZX_RIGHT_SAME_RIGHTS, &thread);
      if (status == ZX_ERR_NOT_FOUND) {
        continue;
      }
      if (status != ZX_OK) {
        return status;
      }
      found_live_thread = true;
      status = WaitForThreadSuspended(thread, deadline);
      if (status != ZX_OK) {
        return status;
      }
    }

    if (!found_live_thread) {
      return ZX_OK;
    }
  }
  return ZX_ERR_TIMED_OUT;
}

}  // namespace

ZxdumpSuspender::~ZxdumpSuspender() { ReleaseAll(); }

ZxdumpSuspender& ZxdumpSuspender::operator=(ZxdumpSuspender&& other) noexcept {
  if (this != &other) {
    ReleaseAll();
    tokens_ = std::move(other.tokens_);
    processes_ = std::move(other.processes_);
  }
  return *this;
}

void ZxdumpSuspender::AddToken(uint8_t priority, zx::suspend_token token) {
  tokens_.push_back({.priority = priority, .token = std::move(token)});
}

void ZxdumpSuspender::ReleaseAll() {
  if (tokens_.empty()) {
    return;
  }
  std::ranges::stable_sort(
      tokens_, [](const TokenEntry& a, const TokenEntry& b) { return a.priority < b.priority; });
  while (!tokens_.empty()) {
    tokens_.pop_back();
  }
}

zx::result<ZxdumpSuspender> ZxdumpSuspender::SuspendProcess(zx::process target) {
  if (!target.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  ZxdumpSuspender suspender;
  zx::suspend_token token;
  if (zx_status_t status = target.suspend(&token); status != ZX_OK) {
    return zx::error(status);
  }
  suspender.AddToken(ProcessResumePriority(target), std::move(token));
  if (zx_status_t status =
          WaitForThreadsQuiescent(target, zx::deadline_after(kThreadSuspendTimeout));
      status != ZX_OK) {
    return zx::error(status);
  }
  auto layout = ReadAspaceLayout(target);
  if (layout.is_error()) {
    return layout.take_error();
  }
  suspender.processes_.push_back({
      .handle = std::move(target),
      .layout = *layout,
  });
  return zx::ok(std::move(suspender));
}

zx::result<ZxdumpSuspender> ZxdumpSuspender::SuspendJob(const zx::job& job) {
  if (!job.is_valid()) {
    return zx::error(ZX_ERR_BAD_HANDLE);
  }
  const zx_koid_t self_koid = debug_agent::zircon::KoidForObject(*zx::process::self());
  ZxdumpSuspender suspender;
  std::unordered_set<zx_koid_t> seen;
  std::vector<zx::process> suspended;
  bool converged = false;
  for (size_t round = 0; round < kMaxSuspendRounds; ++round) {
    auto koids = debug_agent::zircon::GetInfoVector<zx_koid_t>(job, ZX_INFO_JOB_PROCESSES);
    if (koids.is_error()) {
      FX_LOGS(ERROR) << "Cannot list the processes of job "
                     << debug_agent::zircon::KoidForObject(job) << ": "
                     << zx_status_get_string(koids.status_value());
      return koids.take_error();
    }

    std::vector<zx::process> round_procs;
    bool saw_new_pid = false;
    for (zx_koid_t pid : *koids) {
      if (pid == ZX_KOID_INVALID || !seen.insert(pid).second) {
        continue;
      }
      if (pid == self_koid) {
        FX_LOGS(WARNING) << "Skipping self process " << pid << " during job suspend";
        continue;
      }
      saw_new_pid = true;
      zx::process proc;
      zx_status_t status = job.get_child(pid, ZX_RIGHT_SAME_RIGHTS, &proc);
      if (status == ZX_ERR_NOT_FOUND) {
        continue;
      }
      if (status != ZX_OK) {
        FX_LOGS(ERROR) << "Cannot open process " << pid << ": " << zx_status_get_string(status);
        return zx::error(status);
      }
      zx::suspend_token token;
      status = proc.suspend(&token);
      if (status != ZX_OK) {
        // Dying or already exited.
        FX_LOGS(WARNING) << "Skipping process " << pid << " that could not be suspended";
        continue;
      }
      suspender.AddToken(ProcessResumePriority(proc), std::move(token));
      round_procs.push_back(std::move(proc));
    }

    if (!saw_new_pid) {
      converged = true;
      break;
    }

    for (zx::process& proc : round_procs) {
      zx_status_t status = WaitForThreadsQuiescent(proc, zx::deadline_after(kThreadSuspendTimeout));
      if (status != ZX_OK) {
        if (status == ZX_ERR_TIMED_OUT) {
          FX_LOGS(ERROR) << "Timed out waiting for process "
                         << debug_agent::zircon::KoidForObject(proc) << " to suspend";
        }
        return zx::error(status);
      }
      // WaitForThreadsQuiescent succeeds both when all threads are suspended and when the process
      // exited. Skip exited processes before collection.
      if (HasProcessExited(proc)) {
        FX_LOGS(WARNING) << "Skipping process " << debug_agent::zircon::KoidForObject(proc)
                         << " that exited during suspend";
        continue;
      }
      suspended.push_back(std::move(proc));
    }
  }
  if (!converged) {
    FX_LOGS(ERROR) << "Job " << debug_agent::zircon::KoidForObject(job)
                   << " still gains processes after " << kMaxSuspendRounds << " suspend rounds";
    return zx::error(ZX_ERR_TIMED_OUT);
  }

  for (zx::process& proc : suspended) {
    auto layout = ReadAspaceLayout(proc);
    if (layout.is_error()) {
      FX_LOGS(ERROR) << "Cannot read address space layout of process "
                     << debug_agent::zircon::KoidForObject(proc) << ": "
                     << zx_status_get_string(layout.status_value());
      return layout.take_error();
    }
    suspender.processes_.push_back({
        .handle = std::move(proc),
        .layout = *layout,
    });
  }
  return zx::ok(std::move(suspender));
}

}  // namespace zxdump_collector
