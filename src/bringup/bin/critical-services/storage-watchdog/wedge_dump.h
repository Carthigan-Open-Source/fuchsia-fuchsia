// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_BRINGUP_BIN_CRITICAL_SERVICES_STORAGE_WATCHDOG_WEDGE_DUMP_H_
#define SRC_BRINGUP_BIN_CRITICAL_SERVICES_STORAGE_WATCHDOG_WEDGE_DUMP_H_

#include <fidl/fuchsia.driver.development/cpp/fidl.h>
#include <lib/zx/job.h>
#include <lib/zx/process.h>
#include <lib/zx/time.h>

#include <functional>
#include <string>
#include <string_view>

#include "src/bringup/bin/critical-services/storage-watchdog/archivist_snapshot.h"
#include "src/bringup/bin/critical-services/storage-watchdog/pager_fault.h"

namespace storage_watchdog {

// Must exceed driver_manager's FAST health-check backstop (2 s deadline + 1 s slack) plus
// GetNodeInfo pagination time so slow drivers report driver_manager's ERROR=TIMEOUT rather than a
// local client timeout.
constexpr zx::duration kHealthCheckTimeout = zx::sec(4);
constexpr zx::duration kArchivistTimeout = zx::sec(10);
constexpr size_t kMaxDebuglogBytes = 64ULL * 1024;

struct WedgeDumpOptions {
  zx::duration health_check_timeout = kHealthCheckTimeout;
  zx::duration archivist_timeout = kArchivistTimeout;
  size_t max_debuglog_bytes = kMaxDebuglogBytes;
  // Optional overrides for unit tests.
  fidl::ClientEnd<fuchsia_driver_development::Manager> driver_manager;
  std::function<ArchivistSnapshots(zx::time deadline)> take_archivist_snapshots;
};

// Runs bounded driver health checks, snapshots Archivist logs and Inspect, and formats the
// post-backtrace diagnostics section of the wedge dump within the remaining debuglog budget.
std::string BuildWedgeDump(std::string_view reason, std::string_view process_summary,
                           size_t debuglog_used, WedgeDumpOptions options = {});

// Writes |reason| and backtraces of the storage stack (the |focus| processes, fxfs, busy driver
// host and Starnix threads, and every thread blocked on a pager) to the debuglog as symbolizer
// markup. Then dies as a process critical to |root_job|: the kernel reboots with USERSPACE ROOT
// JOB TERMINATION, which keeps the debuglog in the crashlog, and feedback files the reboot as
// fuchsia-reboot-storage-watchdog-terminated.
//
// Nothing here waits on storage without a timeout, and a separate thread reboots after 60 s
// however far the dump got.
[[noreturn]] void DumpWedgeDiagnosticsAndReboot(std::string_view reason, zx::job root_job,
                                                const WedgeDumpFocus& focus = {});

}  // namespace storage_watchdog

#endif  // SRC_BRINGUP_BIN_CRITICAL_SERVICES_STORAGE_WATCHDOG_WEDGE_DUMP_H_
