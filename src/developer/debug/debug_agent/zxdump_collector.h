// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_COLLECTOR_H_
#define SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_COLLECTOR_H_

#include <lib/zx/handle.h>
#include <lib/zx/socket.h>
#include <zircon/types.h>

namespace debug_agent {

// Collects a zstd-compressed Zircon core dump (for a process handle) or job archive (for a
// job handle) in a single pass and streams it over |destination|.
zx_status_t StreamZxdump(zx::handle task, zx::socket destination);

}  // namespace debug_agent

#endif  // SRC_DEVELOPER_DEBUG_DEBUG_AGENT_ZXDUMP_COLLECTOR_H_
