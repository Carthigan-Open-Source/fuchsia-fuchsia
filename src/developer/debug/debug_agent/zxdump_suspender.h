// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_

#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/result.h>

#include <memory>
#include <vector>

#include "src/developer/debug/debug_agent/suspend_handle.h"

namespace debug_agent {

// Suspends a single process or all direct processes of a job and holds their suspend tokens until
// destruction.
class ZxdumpSuspender {
 public:
  ZxdumpSuspender() = default;
  ~ZxdumpSuspender() = default;

  ZxdumpSuspender(const ZxdumpSuspender&) = delete;
  ZxdumpSuspender& operator=(const ZxdumpSuspender&) = delete;
  ZxdumpSuspender(ZxdumpSuspender&&) noexcept = default;
  ZxdumpSuspender& operator=(ZxdumpSuspender&&) noexcept = default;

  // Suspends |target| and waits for its threads to become quiescent (skipping threads blocked in an
  // exception).
  static zx::result<ZxdumpSuspender> SuspendProcess(zx::process target);

  // Suspends all direct processes of |job| (skipping the current process) in convergence rounds
  // until a round finds no new process.
  // TODO(https://fxbug.dev/580132563): Simplify once zx_job_suspend is available.
  static zx::result<ZxdumpSuspender> SuspendJob(const zx::job& job);

  const std::vector<zx::process>& processes() const { return processes_; }

 private:
  std::vector<std::unique_ptr<SuspendHandle>> tokens_;
  std::vector<zx::process> processes_;
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_
