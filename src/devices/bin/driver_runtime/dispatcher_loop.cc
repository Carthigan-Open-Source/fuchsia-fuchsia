// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dispatcher_loop.h"

#include <fidl/fuchsia.scheduler/cpp/wire.h>
#include <lib/component/incoming/cpp/protocol.h>
#include <lib/zx/thread.h>
#include <zircon/threads.h>

#include "dispatcher_coordinator.h"
#include "dispatcher_internals.h"
#include "src/devices/lib/log/log.h"

namespace driver_runtime {

DispatcherLoop::DispatcherLoop()
    : dispatcher_(nullptr),
      scheduler_role_(kNoSchedulerRole),
      config_(MakeConfig(this)),
      loop_(&config_) {}

DispatcherLoop::DispatcherLoop(Dispatcher* dispatcher, std::string_view scheduler_role,
                               fbl::RefPtr<SchedulerRoleState> role_state)
    : dispatcher_(dispatcher),
      scheduler_role_(scheduler_role),
      role_state_(std::move(role_state)),
      config_(MakeConfig(this)),
      loop_(&config_) {
  ZX_ASSERT(dispatcher_ != nullptr);
}

DispatcherLoop::~DispatcherLoop() { ShutdownLoop(); }

void DispatcherLoop::ThreadWakeupPrologue() {
  if (is_unmanaged() || loop_shutting_down_.load(std::memory_order_acquire)) {
    return;
  }
  dispatcher_->OnPortLoopPrologue();

  task_entry_time_.store(zx_clock_get_monotonic(), std::memory_order_seq_cst);
  GetDispatcherCoordinator().OnThreadEnteredDispatch();

  if (scheduler_role_ != kNoSchedulerRole) {
    if (thread_context::GetRoleProfileStatus().has_value()) {
      // We have already attempted to set the role profile for the current thread.
      return;
    }
    zx_status_t status = SetRoleProfile();
    if (status != ZX_OK) {
      // Failing to set the role profile is not a fatal error.
      LOGF(WARNING, "Failed to set scheduler role: %d", status);
    }
    thread_context::SetRoleProfileStatus(status);
  }
}

void DispatcherLoop::ThreadWakeupEpilogue() {
  if (is_unmanaged() || loop_shutting_down_.load(std::memory_order_acquire)) {
    return;
  }
  task_entry_time_.store(0, std::memory_order_relaxed);
  dispatcher_->OnPortLoopEpilogue();
}

zx_status_t DispatcherLoop::SetRoleProfile() {
#if FUCHSIA_API_LEVEL_AT_LEAST(20)
  zx::result client_end = component::Connect<fuchsia_scheduler::RoleManager>();
  if (client_end.is_error()) {
    return client_end.status_value();
  }
  auto role_manager = *std::move(client_end);

  const zx_rights_t kRights = ZX_RIGHT_TRANSFER | ZX_RIGHT_MANAGE_THREAD;
  zx::thread duplicate;

  zx_status_t status = zx::thread::self()->duplicate(kRights, &duplicate);
  if (status != ZX_OK) {
    return status;
  }

  fidl::Arena arena;
  auto request =
      fuchsia_scheduler::wire::RoleManagerSetRoleRequest::Builder(arena)
          .target(fuchsia_scheduler::wire::RoleTarget::WithThread(std::move(duplicate)))
          .role(fuchsia_scheduler::wire::RoleName{fidl::StringView::FromExternal(scheduler_role())})
          .Build();
  auto result = fidl::WireCall(role_manager)->SetRole(request);
  if (result.status() != ZX_OK) {
    return result.status();
  }
  if (!result.value().is_ok()) {
    return result.value().error_value();
  }
  return ZX_OK;
#endif
  return ZX_ERR_NOT_SUPPORTED;
}

zx_status_t DispatcherLoop::StartThread(std::string_view name) {
  if (is_unmanaged()) {
    // No-op for the unmanaged dispatcher loop.
    return ZX_OK;
  }

  fbl::AutoLock lock(&lock_);
  ZX_ASSERT_MSG(!thread_.has_value(), "Dispatcher loop already has a thread");

  std::string thread_name(name);
  thrd_t thread;
  zx_status_t status = loop_.StartThread(thread_name.c_str(), &thread);
  if (status != ZX_OK) {
    return status;
  }
  thread_ = thread;

  zx_info_handle_basic_t info;
  zx_status_t info_status = zx_object_get_info(thrd_get_zx_handle(thread), ZX_INFO_HANDLE_BASIC,
                                               &info, sizeof(info), nullptr, nullptr);
  ZX_DEBUG_ASSERT(info_status == ZX_OK);
  if (info_status == ZX_OK) {
    thread_info_ = ThreadInfo{
        .koid = info.koid,
        .name = std::move(thread_name),
        .scheduler_role = scheduler_role_,
    };
  } else {
    LOGF(WARNING, "Failed to get thread info for '%s': %d", thread_name.c_str(), info_status);
  }
  return ZX_OK;
}

std::optional<DispatcherLoop::ThreadInfo> DispatcherLoop::thread_info() const {
  fbl::AutoLock lock(&lock_);
  return thread_info_;
}

void DispatcherLoop::ShutdownLoop() {
  if (loop_shutting_down_.load(std::memory_order_acquire)) {
    return;
  }
  {
    fbl::AutoLock lock(&lock_);
    if (thread_.has_value()) {
      ZX_ASSERT_MSG(!thrd_equal(thrd_current(), *thread_),
                    "A dispatcher thread attempted to join with itself");
    }
  }
  loop_.Quit();
  loop_.JoinThreads();
  loop_shutting_down_.store(true, std::memory_order_release);
  // Cancel anything that remains on the loop. The prologue and epilogue are no-ops from now on.
  loop_.Shutdown();
}

void DispatcherLoop::OnDispatcherSealed() {
  if (role_state_) {
    role_state_->DecrementAllowSyncCallDispatchers();
  }
}

void DispatcherLoop::OnDispatcherRemoved() {
  if (role_state_ && dispatcher_->allow_sync_calls()) {
    role_state_->DecrementAllowSyncCallDispatchers();
  }
}

void DispatcherLoop::Reset() {
  ZX_ASSERT(is_unmanaged());
  loop_.Quit();
  loop_.JoinThreads();
  loop_.ResetQuit();
  loop_.RunUntilIdle();
}

void DispatcherLoop::CacheUnboundIrq(std::unique_ptr<AsyncIrq> irq) {
  fbl::AutoLock lock(&lock_);
  cached_irqs_.AddIrqLocked(std::move(irq));
}

void DispatcherLoop::OnThreadWakeup() {
  uint32_t thread_irq_generation_id = thread_context::GetIrqGenerationId();
  // Check if we have already tracked this thread wakeup for the current generation of irqs.
  // |cur_generatiom_id| is atomic - we do not acquire the lock here to avoid unnecessary lock
  // contention per thread wakeup. If the generation id changes in the meanwhile, the next wakeuup
  // of this thread can handle that.
  if (thread_irq_generation_id == cached_irqs_.cur_generation_id()) {
    return;
  }

  fbl::AutoLock lock(&lock_);
  // We should set this first, as |cached_irqs_.NewThreadWakeupLocked| may increment the generation
  // id if it clears the current generation.
  thread_context::SetIrqGenerationId(cached_irqs_.cur_generation_id());
  cached_irqs_.NewThreadWakeupLocked(num_threads_locked());
}

void DispatcherLoop::CachedIrqs::AddIrqLocked(std::unique_ptr<AsyncIrq> irq) {
  // Check if we are tracking a new generation of irqs.
  if (cur_generation_.is_empty()) {
    IncrementGenerationId();
  }
  // We should only add to the current generation of cached irqs if no thread has woken up yet.
  if (threads_wakeup_count_ == 0) {
    cur_generation_.push_back(std::move(irq));
  } else {
    next_generation_.push_back(std::move(irq));
  }
}

void DispatcherLoop::CachedIrqs::NewThreadWakeupLocked(uint32_t total_number_threads) {
  threads_wakeup_count_++;
  // If all threads have woken up since the current generation of cached irqs was populated,
  // we can be sure that no threads have a pending irq packet that correspond to these unbound irqs.
  if (threads_wakeup_count_ < total_number_threads) {
    return;
  }
  // Drop the current generation of irqs, and begin tracking thread wakeups for the next generation.
  cur_generation_ = std::move(next_generation_);
  // If the next generation already has irqs, we need to increment the generation counter
  // so that thread wakeups will be tracked.
  if (cur_generation_.size() > 0) {
    IncrementGenerationId();
  }
  threads_wakeup_count_ = 0;
}

}  // namespace driver_runtime
