// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "job_watcher.h"

#include <lib/async/cpp/wait.h>
#include <lib/async/dispatcher.h>
#include <lib/syslog/cpp/macros.h>
#include <lib/trace/event.h>
#include <lib/zx/exception.h>
#include <lib/zx/process.h>
#include <lib/zx/result.h>
#include <zircon/errors.h>
#include <zircon/syscalls/exception.h>
#include <zircon/types.h>

#include <cstdint>
#include <utility>

namespace {

// Zircon flag macros expand to signed shifts/masks that trigger bugprone-signed-bitwise.
// NOLINTBEGIN(bugprone-signed-bitwise)
constexpr zx_signals_t kChannelReadable = ZX_CHANNEL_READABLE;
constexpr zx_signals_t kChannelWaitSignals = ZX_CHANNEL_READABLE | ZX_CHANNEL_PEER_CLOSED;
// NOLINTEND(bugprone-signed-bitwise)

}  // namespace

zx::result<> profiler::JobWatcher::Watch(async_dispatcher_t* dispatcher) {
  TRACE_DURATION("cpu_profiler", __PRETTY_FUNCTION__);
  zx::channel exception_channel;
  zx_status_t status =
      job_->create_exception_channel(ZX_EXCEPTION_CHANNEL_DEBUGGER, &exception_channel);

  if (status != ZX_OK) {
    return zx::error(status);
  }

  return WatchChannel(dispatcher, std::move(exception_channel));
}

zx::result<> profiler::JobWatcher::WatchChannel(async_dispatcher_t* dispatcher,
                                                zx::channel exception_channel) {
  Reset();
  exception_channel_ = std::move(exception_channel);
  wait_.emplace(this, exception_channel_.get(), kChannelWaitSignals, /*options=*/0);
  zx_status_t status = wait_->Begin(dispatcher);
  if (status != ZX_OK) {
    Reset();
  }
  return zx::make_result(status);
}

void profiler::JobWatcher::Reset() {
  wait_.reset();
  exception_channel_.reset();
}

void profiler::JobWatcher::HandleException(async_dispatcher_t* dispatcher, async::WaitBase* wait,
                                           zx_status_t status, const zx_packet_signal_t* signal) {
  TRACE_DURATION("cpu_profiler", __PRETTY_FUNCTION__);
  if (status != ZX_OK) {
    FX_PLOGS(ERROR, status) << "Failed to wait on exception";
    Reset();
    return;
  }
  if (!(signal->observed & kChannelReadable)) {
    // ZX_CHANNEL_PEER_CLOSED:
    Reset();
    return;
  }

  zx_exception_info_t info;
  zx::exception exception;
  zx_status_t read_status = exception_channel_.read(0, &info, exception.reset_and_get_address(),
                                                    sizeof(info), 1, nullptr, nullptr);
  if (read_status != ZX_OK) {
    FX_PLOGS(ERROR, read_status) << "Failed to read channel!";
    Reset();
    return;
  }
  if (info.type == ZX_EXCP_PROCESS_STARTING) {
    auto self = weak_factory_.GetWeakPtr();
    zx::process p;
    if (zx_status_t get_status = exception.get_process(&p); get_status != ZX_OK) {
      // Keep going so we still resume the starting process and re-arm the wait for future
      // exceptions on this job.
      FX_PLOGS(ERROR, get_status) << "Failed to get process!";
    } else {
      // Move handler_ onto the stack so synchronous destruction of this JobWatcher inside the
      // callback cannot free a heap-allocated closure mid-call.
      auto handler = std::move(handler_);
      if (handler) {
        handler(info.pid, std::move(p));
      }
      if (self) {
        handler_ = std::move(handler);
      }
    }
    uint32_t state = ZX_EXCEPTION_STATE_HANDLED;
    if (zx_status_t set_status =
            exception.set_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state));
        set_status != ZX_OK) {
      FX_PLOGS(ERROR, set_status) << "Failed to set exception state!";
    }
    if (!self) {
      return;
    }
  }
  // Non-start exceptions (such as architectural faults or ZX_EXCP_USER) fall through with
  // exception closing at its default ZX_EXCEPTION_STATE_TRY_NEXT disposition so downstream
  // exception handlers still receive them.
  // Re-arm unless the handler reset the watcher or re-entrantly started a new pending wait.
  if (wait_ && !wait_->is_pending()) {
    if (zx_status_t begin_status = wait_->Begin(dispatcher); begin_status != ZX_OK) {
      FX_PLOGS(ERROR, begin_status) << "Failed to wait on exception";
      Reset();
    }
  }
}
