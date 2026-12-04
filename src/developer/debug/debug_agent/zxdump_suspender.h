// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_

#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/result.h>

#include <cstdint>
#include <memory>
#include <vector>

#include "src/developer/debug/debug_agent/suspend_handle.h"
#include "src/developer/debug/debug_agent/zxdump_collector.h"

namespace debug_agent {

struct SuspendedProcess {
  zx::process handle;
  AspaceLayout layout;
};

// Suspends a single process or all direct processes of a job and holds their suspend tokens until
// destruction, releasing tokens in priority order on scope exit.
class ZxdumpSuspender {
 public:
  ZxdumpSuspender() = default;
  ~ZxdumpSuspender();

  ZxdumpSuspender(const ZxdumpSuspender&) = delete;
  ZxdumpSuspender& operator=(const ZxdumpSuspender&) = delete;
  ZxdumpSuspender(ZxdumpSuspender&&) noexcept = default;
  ZxdumpSuspender& operator=(ZxdumpSuspender&& other) noexcept;

  // Suspends |target|, waits for its threads to become quiescent (skipping threads blocked in an
  // exception), and classifies its address space.
  static zx::result<ZxdumpSuspender> SuspendProcess(zx::process target);

  // Suspends all direct processes of |job| (skipping the current process) in convergence rounds
  // until a round finds no new process, then classifies each suspended process's address space.
  // TODO(https://fxbug.dev/580132563): Simplify once zx_job_suspend is available.
  static zx::result<ZxdumpSuspender> SuspendJob(const zx::job& job);

  const std::vector<SuspendedProcess>& processes() const { return processes_; }

 private:
  struct TokenEntry {
    uint8_t priority = 0;
    std::unique_ptr<SuspendHandle> token;
  };

  void AddToken(uint8_t priority, std::unique_ptr<SuspendHandle> token);
  void ReleaseAll();

  std::vector<TokenEntry> tokens_;
  std::vector<SuspendedProcess> processes_;
};

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_SUSPENDER_H_
