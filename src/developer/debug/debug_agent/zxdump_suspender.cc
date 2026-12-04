// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/developer/debug/debug_agent/zxdump_suspender.h"

#include <zircon/status.h>
#include <zircon/syscalls/object.h>

#include <algorithm>
#include <chrono>
#include <memory>
#include <string>
#include <string_view>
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

// Reads the address space layout directly from a live zx::process without retaining caches.
zx::result<AspaceLayout> ReadAspaceLayout(const zx::process& process) {
  auto maps = GetInfoVector<zx_info_maps_t>(process, ZX_INFO_PROCESS_MAPS);
  if (maps.is_error()) {
    return maps.take_error();
  }
  return zx::ok(ClassifyAspaces(*maps));
}

// Resume priority matching starnix_runner (suspend.rs): higher values resume first.
uint8_t ProcessResumePriority(const ProcessHandle& process) {
  const std::string name = process.GetName();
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

void ZxdumpSuspender::AddToken(uint8_t priority, std::unique_ptr<SuspendHandle> token) {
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
  ZxdumpSuspender suspender;
  ZirconProcessHandle proc_handle(std::move(target));
  std::unique_ptr<SuspendHandle> token = proc_handle.Suspend();
  if (!token) {
    return zx::error(ZX_ERR_BAD_STATE);
  }
  suspender.AddToken(ProcessResumePriority(proc_handle), std::move(token));
  auto result =
      proc_handle.WaitForThreadsSuspended(std::chrono::steady_clock::now() + kThreadSuspendTimeout);
  if (!result.settled) {
    return zx::error(ZX_ERR_TIMED_OUT);
  }
  auto layout = ReadAspaceLayout(proc_handle.GetNativeHandle());
  if (layout.is_error()) {
    return layout.take_error();
  }
  suspender.processes_.push_back({
      .handle = std::move(proc_handle.GetNativeHandle()),
      .layout = *layout,
  });
  return zx::ok(std::move(suspender));
}

zx::result<ZxdumpSuspender> ZxdumpSuspender::SuspendJob(const zx::job& job) {
  const zx_koid_t self_koid = zircon::KoidForObject(*zx::process::self());
  ZxdumpSuspender suspender;
  std::unordered_set<zx_koid_t> seen;
  std::vector<zx::process> suspended;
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
      suspender.AddToken(ProcessResumePriority(*proc_handle), std::move(token));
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
      suspended.push_back(std::move(proc_handle->GetNativeHandle()));
    }
  }
  if (!converged) {
    LOGS(Error) << "Job " << zircon::KoidForObject(job) << " still gains processes after "
                << kMaxSuspendRounds << " suspend rounds";
    return zx::error(ZX_ERR_TIMED_OUT);
  }

  for (zx::process& proc : suspended) {
    auto layout = ReadAspaceLayout(proc);
    if (layout.is_error()) {
      LOGS(Error) << "Cannot read address space layout of process " << zircon::KoidForObject(proc)
                  << ": " << zx_status_get_string(layout.status_value());
      return layout.take_error();
    }
    suspender.processes_.push_back({
        .handle = std::move(proc),
        .layout = *layout,
    });
  }
  return zx::ok(std::move(suspender));
}

}  // namespace debug_agent
