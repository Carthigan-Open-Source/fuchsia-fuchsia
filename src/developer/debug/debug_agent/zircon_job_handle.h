// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_JOB_HANDLE_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_JOB_HANDLE_H_

#include <lib/zx/exception.h>
#include <lib/zx/job.h>
#include <zircon/syscalls/exception.h>

#include <memory>
#include <string>
#include <vector>

#include "src/developer/debug/debug_agent/job_exception_observer.h"
#include "src/developer/debug/debug_agent/job_handle.h"
#include "src/lib/fxl/memory/weak_ptr.h"

namespace libsync {
class Completion;
}  // namespace libsync

namespace debug_agent {

// Watches Zircon job exception channels on a shared background dispatcher thread and forwards
// relevant exceptions back to the main message loop.
//
// Self-process exceptions and ignored non-start, non-user events on debugger channels are dropped
// directly on the watcher thread at default ZX_EXCEPTION_STATE_TRY_NEXT so main-loop stalls
// cannot block them.
class ZirconJobHandle final : public JobHandle {
 public:
  explicit ZirconJobHandle(zx::job j);
  // Duplicates the underlying job handle without copying any active exception watch.
  ZirconJobHandle(const ZirconJobHandle& other);
  ZirconJobHandle& operator=(const ZirconJobHandle&) = delete;
  ZirconJobHandle(ZirconJobHandle&&) = delete;
  ZirconJobHandle& operator=(ZirconJobHandle&&) = delete;
  ~ZirconJobHandle() override;

  // JobHandle implementation.
  std::unique_ptr<JobHandle> Duplicate() const override;
  const zx::job& GetNativeHandle() const override { return job_; }
  zx_koid_t GetKoid() const override { return job_koid_; }
  std::string GetName() const override;
  std::vector<std::unique_ptr<JobHandle>> GetChildJobs() const override;
  std::vector<std::unique_ptr<ProcessHandle>> GetChildProcesses() const override;
  debug::Status Attach(JobExceptionObserver* observer, AttachConfig config) override;

 private:
  friend class ZirconJobHandleTest;

  class WatcherThread;
  class WatchState;

  void SetTaskPostedCompletionForTest(libsync::Completion* completion);
  void OnJobException(zx::exception exception_token, zx_exception_info_t exception_info);

  void StopWatching();

  zx_koid_t job_koid_;
  zx::job job_;

  std::shared_ptr<WatcherThread> watcher_thread_;
  std::unique_ptr<WatchState> watch_state_;
  JobExceptionObserver* exception_observer_ = nullptr;
  fxl::WeakPtrFactory<ZirconJobHandle> weak_factory_;
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZIRCON_JOB_HANDLE_H_
