// Copyright 2020 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be found in the LICENSE file.

#include "src/developer/debug/debug_agent/zircon_exception_handle.h"

#include <lib/zx/thread.h>
#include <zircon/status.h>
#include <zircon/syscalls/debug.h>
#include <zircon/syscalls/exception.h>

#include "src/developer/debug/debug_agent/zircon_arch.h"
#include "src/developer/debug/debug_agent/zircon_process_handle.h"
#include "src/developer/debug/debug_agent/zircon_thread_handle.h"
#include "src/developer/debug/debug_agent/zircon_utils.h"
#include "src/developer/debug/shared/logging/logging.h"
#include "src/developer/debug/shared/status.h"
#include "src/lib/debug/backtrace-request-utils.h"

namespace debug_agent {

std::unique_ptr<ThreadHandle> ZirconExceptionHandle::GetThreadHandle() const {
  zx::thread thread;
  if (zx_status_t status = exception_.get_thread(&thread); status != ZX_OK)
    return nullptr;
  return std::make_unique<ZirconThreadHandle>(std::move(thread));
}

std::unique_ptr<ProcessHandle> ZirconExceptionHandle::GetProcessHandle() const {
  zx::process process;
  if (zx_status_t status = exception_.get_process(&process); status != ZX_OK)
    return nullptr;
  return std::make_unique<ZirconProcessHandle>(std::move(process));
}

debug_ipc::ExceptionType ZirconExceptionHandle::GetType(const ThreadHandle& thread) const {
  return arch::DecodeExceptionType(thread.GetNativeHandle(), info_.type);
}

fit::result<debug::Status, ExceptionHandle::Resolution> ZirconExceptionHandle::GetResolution()
    const {
  uint32_t state = 0;
  if (zx_status_t status = exception_.get_property(ZX_PROP_EXCEPTION_STATE, &state, sizeof(state));
      status != ZX_OK)
    return fit::error(debug::ZxStatus(status));

  switch (state) {
    case ZX_EXCEPTION_STATE_TRY_NEXT:
      return fit::ok(Resolution::kTryNext);
    case ZX_EXCEPTION_STATE_HANDLED:
      return fit::ok(Resolution::kHandled);
  }
  FX_NOTREACHED();
  return fit::error(debug::ZxStatus(ZX_ERR_BAD_STATE));
}

debug::Status ZirconExceptionHandle::SetResolution(Resolution state) {
  uint32_t zx_state = 0;
  switch (state) {
    case Resolution::kTryNext:
      zx_state = ZX_EXCEPTION_STATE_TRY_NEXT;
      break;
    case Resolution::kHandled:
      zx_state = ZX_EXCEPTION_STATE_HANDLED;
      break;
  }
  return debug::ZxStatus(
      exception_.set_property(ZX_PROP_EXCEPTION_STATE, &zx_state, sizeof(state)));
}

fit::result<debug::Status, debug_ipc::ExceptionStrategy> ZirconExceptionHandle::GetStrategy()
    const {
  uint32_t raw_strategy = 0;
  zx_status_t status =
      exception_.get_property(ZX_PROP_EXCEPTION_STRATEGY, &raw_strategy, sizeof(raw_strategy));
  if (status != ZX_OK) {
    return fit::error(debug::ZxStatus(status));
  }
  auto strategy = debug_ipc::ToExceptionStrategy(raw_strategy);
  if (!strategy.has_value()) {
    return fit::error(debug::ZxStatus(ZX_ERR_BAD_STATE));
  }
  return fit::ok(strategy.value());
}

debug::Status ZirconExceptionHandle::SetStrategy(debug_ipc::ExceptionStrategy strategy) {
  auto raw_strategy = debug_ipc::ToRawValue(strategy);
  if (!raw_strategy.has_value()) {
    return debug::ZxStatus(ZX_ERR_BAD_STATE);
  }
  return debug::ZxStatus(exception_.set_property(ZX_PROP_EXCEPTION_STRATEGY, &raw_strategy.value(),
                                                 sizeof(raw_strategy.value())));
}

debug_ipc::ExceptionRecord ZirconExceptionHandle::GetRecord() const {
  if (report_)
    return arch::FillExceptionRecord(report_.value());
  return debug_ipc::ExceptionRecord();
}

uint64_t ZirconExceptionHandle::GetPid() const { return info_.pid; }

uint64_t ZirconExceptionHandle::GetTid() const { return info_.tid; }

uint64_t ZirconExceptionHandle::GetKoid() const { return zircon::KoidForObject(exception_); }

fit::result<debug::Status, bool> ZirconExceptionHandle::HandleBacktraceRequest(bool consume) {
  if (info_.type != ZX_EXCP_SW_BREAKPOINT) {
    return fit::ok(false);
  }

  zx::thread thread;
  if (zx_status_t status = exception_.get_thread(&thread); status != ZX_OK) {
    return fit::ok(false);
  }
  zx_thread_state_general_regs_t regs = {};
  if (zx_status_t status = thread.read_state(ZX_THREAD_STATE_GENERAL_REGS, &regs, sizeof(regs));
      status != ZX_OK) {
    return fit::ok(false);
  }
  if (!is_backtrace_request(info_.type, &regs)) {
    return fit::ok(false);
  }
  if (!consume) {
    return fit::ok(true);
  }
  const zx_thread_state_general_regs_t original_regs = regs;
  if (zx_status_t status = cleanup_backtrace_request(thread.get(), &regs); status != ZX_OK) {
    return fit::error(debug::ZxStatus(status));
  }
  if (debug::Status status = SetResolution(Resolution::kHandled); status.has_error()) {
    if (zx_status_t write_status =
            thread.write_state(ZX_THREAD_STATE_GENERAL_REGS, &original_regs, sizeof(original_regs));
        write_status != ZX_OK) {
      LOGS(Warn) << "Failed to restore thread registers after SetResolution failure: "
                 << zx_status_get_string(write_status);
    }
    return fit::error(std::move(status));
  }
  return fit::ok(true);
}

}  // namespace debug_agent
