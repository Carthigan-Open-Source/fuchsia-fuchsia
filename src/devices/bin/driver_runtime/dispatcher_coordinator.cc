// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "dispatcher_coordinator.h"

#include <lib/async/cpp/task.h>
#include <lib/fit/defer.h>

#include "dispatcher_internals.h"
#include "src/devices/lib/log/log.h"

namespace driver_runtime {

DispatcherCoordinator& GetDispatcherCoordinator() {
  static DispatcherCoordinator shared_loop;
  return shared_loop;
}

uint32_t DispatcherCoordinator::options_ = 0;
std::atomic_bool DispatcherCoordinator::stall_diagnostics_enabled_for_testing_ = false;

// static
void DispatcherCoordinator::WaitUntilDispatchersIdle() {
  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    for (auto& driver : GetDispatcherCoordinator().drivers_) {
      driver.GetDispatchers(dispatchers);
    }
  }
  for (auto& d : dispatchers) {
    d->WaitUntilIdle();
  }
}

// static
void DispatcherCoordinator::DumpDispatchers(std::vector<DumpState>* out_states) {
  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    for (auto& driver : GetDispatcherCoordinator().drivers_) {
      driver.GetDispatchers(dispatchers);
      driver.GetShutdownDispatchers(dispatchers);
    }
  }
  out_states->clear();
  out_states->reserve(dispatchers.size());
  for (auto& d : dispatchers) {
    DumpState state;
    d->Dump(&state);
    out_states->push_back(std::move(state));
  }
}

// static
void DispatcherCoordinator::DumpThreads(std::vector<DispatcherLoop::ThreadInfo>* out_threads) {
  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);
  out_threads->clear();
  for (auto& driver : coordinator.drivers_) {
    driver.ForEachDispatcher([out_threads](Dispatcher& dispatcher) {
      // Unmanaged dispatchers have no dedicated thread.
      if (auto info = dispatcher.dispatcher_loop()->thread_info(); info.has_value()) {
        out_threads->push_back(*std::move(info));
      }
    });
  }
}

// static
void DispatcherCoordinator::WaitUntilDispatchersDestroyed() {
  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);
  while (!coordinator.AreAllDriversDestroyedLocked()) {
    coordinator.drivers_destroyed_event_.Wait(&coordinator.lock_);
  }

  // Also wait for the dedicated threads of the destroyed dispatchers to be joined. We cannot do
  // this if we are running on the house-keeping thread (which joins the threads), or on a
  // dispatcher thread (which may itself be waiting to be joined), as that would deadlock.
  if (coordinator.IsHousekeepingThreadLocked() ||
      thread_context::GetPortLoopDispatcher() != nullptr) {
    return;
  }
  while (coordinator.num_pending_thread_reaps_ > 0) {
    coordinator.thread_reaps_complete_event_.Wait(&coordinator.lock_);
  }
}

// static
zx_status_t DispatcherCoordinator::TestingRun(zx::time deadline, bool once) {
  std::optional<DispatcherLoop>& unmanaged_dispatcher_loop =
      GetDispatcherCoordinator().unmanaged_dispatcher_loop_;
  if (unmanaged_dispatcher_loop.has_value()) {
    return unmanaged_dispatcher_loop.value().loop()->Run(deadline, once);
  }

  return ZX_ERR_BAD_STATE;
}

// static
zx_status_t DispatcherCoordinator::TestingRunUntilIdle() {
  std::optional<DispatcherLoop>& unmanaged_dispatcher_loop =
      GetDispatcherCoordinator().unmanaged_dispatcher_loop_;
  if (unmanaged_dispatcher_loop.has_value()) {
    return unmanaged_dispatcher_loop.value().loop()->RunUntilIdle();
  }

  return ZX_ERR_BAD_STATE;
}

// static
void DispatcherCoordinator::TestingQuit() {
  std::optional<DispatcherLoop>& unmanaged_dispatcher_loop =
      GetDispatcherCoordinator().unmanaged_dispatcher_loop_;
  if (unmanaged_dispatcher_loop.has_value()) {
    unmanaged_dispatcher_loop.value().loop()->Quit();
  }
}

// static
zx_status_t DispatcherCoordinator::TestingResetQuit() {
  std::optional<DispatcherLoop>& unmanaged_dispatcher_loop =
      GetDispatcherCoordinator().unmanaged_dispatcher_loop_;
  if (unmanaged_dispatcher_loop.has_value()) {
    return unmanaged_dispatcher_loop.value().loop()->ResetQuit();
  }

  return ZX_ERR_BAD_STATE;
}

// static
zx_status_t DispatcherCoordinator::ShutdownDispatchersAsync(
    const void* driver, fdf_env_driver_shutdown_observer_t* observer) {
  DriverState::DriverShutdownCallback shutdown_callback;

  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    auto driver_state_iter = GetDispatcherCoordinator().drivers_.find(driver);
    if (!driver_state_iter.IsValid()) {
      return ZX_ERR_INVALID_ARGS;
    }
    driver_state_iter->GetDispatchers(dispatchers);

    auto driver_state_ref = fbl::RefPtr<DriverState>(&(*driver_state_iter));
    shutdown_callback = [driver, observer, driver_state_ref = std::move(driver_state_ref)]() {
      observer->handler(driver, observer);
      driver_state_ref->SetDriverShutdownComplete();
    };
    if (dispatchers.empty()) {
      // The shutdown callback will be posted to the housekeeping loop below, so make sure it is
      // running before committing to the shutdown.
      zx_status_t status = GetDispatcherCoordinator().EnsureHousekeepingThreadLocked();
      if (status != ZX_OK) {
        return status;
      }
    }
    // Set the driver state so that attempts to create new dispatchers on the driver
    // return an error.
    // If there are no dispatchers to shutdown, we will post a task to call the callback
    // immediately rather than set it in the driver state.
    auto status = driver_state_iter->SetDriverShuttingDown(
        dispatchers.empty() ? nullptr : std::move(shutdown_callback));
    if (status != ZX_OK) {
      return status;
    }
  }
  for (auto& dispatcher : dispatchers) {
    async::PostTask(fdf_dispatcher_get_async_dispatcher(dispatcher->GetAlwaysOnDispatcher()),
                    [=]() { dispatcher->ShutdownAsync(); });
  }
  if (dispatchers.empty()) {
    auto& coordinator = GetDispatcherCoordinator();
    ZX_ASSERT(shutdown_callback);
    // The dispatchers have already been shutdown and no calls to |NotifyDispatcherShutdown|
    // will occur, so we need to schedule the handler to be called.
    async::PostTask(coordinator.housekeeping_loop_.dispatcher(),
                    [callback = std::move(shutdown_callback)]() mutable { callback(); });
  }
  return ZX_OK;
}

// static
zx_status_t DispatcherCoordinator::SuspendDispatchersAsync(const void* driver,
                                                           fdf_env_suspend_completer_t* completer) {
  if (!driver || !completer || !completer->handler) {
    return ZX_ERR_INVALID_ARGS;
  }

  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    auto driver_state_iter = GetDispatcherCoordinator().drivers_.find(driver);
    if (!driver_state_iter.IsValid()) {
      return ZX_ERR_INVALID_ARGS;
    }
    driver_state_iter->GetDispatchers(dispatchers);
  }

  if (dispatchers.empty()) {
    completer->handler(completer);
    return ZX_OK;
  }

  struct SuspendContext {
    fdf_env_suspend_completer_t* completer;
    std::atomic<size_t> pending_dispatchers;
  };

  auto context = std::make_shared<SuspendContext>();
  context->completer = completer;
  context->pending_dispatchers.store(dispatchers.size());

  for (auto& dispatcher : dispatchers) {
    dispatcher->SuspendAsync([context]() {
      if (context->pending_dispatchers.fetch_sub(1) == 1) {
        context->completer->handler(context->completer);
      }
    });
  }
  return ZX_OK;
}

// static
void DispatcherCoordinator::ResumeDispatchers(const void* driver) {
  if (!driver) {
    return;
  }

  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    auto driver_state_iter = GetDispatcherCoordinator().drivers_.find(driver);
    if (!driver_state_iter.IsValid()) {
      return;
    }
    driver_state_iter->GetDispatchers(dispatchers);
  }

  for (auto& dispatcher : dispatchers) {
    dispatcher->Resume();
  }
}

// static
void DispatcherCoordinator::RegisterResumeRequester(const void* driver,
                                                    fdf_env_resume_requester_t* requester) {
  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));
    auto driver_state_iter = GetDispatcherCoordinator().drivers_.find(driver);
    if (!driver_state_iter.IsValid()) {
      return;
    }
    driver_state_iter->GetDispatchers(dispatchers);
    driver_state_iter->SetResumeRequester(requester);
  }

  for (auto& dispatcher : dispatchers) {
    dispatcher->SetResumeRequester(requester);
  }
}

// static
void DispatcherCoordinator::DestroyAllDispatchers() {
  std::vector<fbl::RefPtr<Dispatcher>> dispatchers;
  {
    fbl::AutoLock lock(&(GetDispatcherCoordinator().lock_));

    for (auto& driver_state : GetDispatcherCoordinator().drivers_) {
      // We should have already shutdown all dispatchers.
      ZX_ASSERT(driver_state.CompletedShutdown());
      ZX_ASSERT_MSG(
          driver_state.num_pending_observer_calls() == 0,
          "Attempted to destroy a dispatcher which was still in a shutdown observer callback");
      driver_state.GetShutdownDispatchers(dispatchers);
    }
  }

  for (auto& dispatcher : dispatchers) {
    dispatcher->Destroy(false /* user_initiated */);
  }

  WaitUntilDispatchersDestroyed();
}

// static
zx_status_t DispatcherCoordinator::TokenRegister(zx_handle_t token, fdf_dispatcher_t* dispatcher,
                                                 fdf_token_t* handler) {
  DispatcherCoordinator& coordinator = GetDispatcherCoordinator();
  return coordinator.token_manager_.Register(token, dispatcher, handler);
}

// static
zx_status_t DispatcherCoordinator::TokenReceive(zx_handle_t token, fdf_handle_t* handle) {
  DispatcherCoordinator& coordinator = GetDispatcherCoordinator();
  return coordinator.token_manager_.Receive(token, handle);
}

// static
zx_status_t DispatcherCoordinator::TokenTransfer(zx_handle_t token, fdf_handle_t handle) {
  DispatcherCoordinator& coordinator = GetDispatcherCoordinator();
  return coordinator.token_manager_.Transfer(token, handle);
}

zx_status_t DispatcherCoordinator::AddDispatcher(fbl::RefPtr<Dispatcher> dispatcher,
                                                 std::string_view scheduler_role,
                                                 std::unique_ptr<EventWaiter> event_waiter) {
  fbl::AutoLock lock(&lock_);

  // Every managed dispatcher runs on its own dedicated thread with |scheduler_role| applied, so
  // the role must be allowed for the driver creating the dispatcher.
  if (scheduler_role != DispatcherLoop::kNoSchedulerRole &&
      !AllowedSchedulerRoles::Get()->IsAllowed(scheduler_role)) {
    return ZX_ERR_ACCESS_DENIED;
  }
  zx::result role_state = GetOrCreateRoleStateLocked(scheduler_role, /*check_allowed=*/false);
  if (role_state.is_error()) {
    return role_state.status_value();
  }

  bool role_no_sync_calls = (*role_state)->options() & FDF_SCHEDULER_ROLE_OPTION_NO_SYNC_CALLS;
  // don't allow a sync calls dispatcher that is also unsynchronized or running on a no sync calls
  // scheduler role.
  if (dispatcher->allow_sync_calls() && (dispatcher->unsynchronized() || role_no_sync_calls)) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  bool no_thread_migration = dispatcher->options() & FDF_DISPATCHER_OPTION_NO_THREAD_MIGRATION;
  // only allow limiting thread migration when on a no sync calls dispatcher *and* scheduler role
  if (no_thread_migration && (!role_no_sync_calls || dispatcher->allow_sync_calls())) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  // Give the dispatcher its own loop and dedicated thread. If anything below fails, the thread
  // will be stopped and joined when the caller drops its reference to |dispatcher|.
  auto owned_dispatcher_loop =
      std::make_unique<DispatcherLoop>(dispatcher.get(), scheduler_role, *role_state);
  DispatcherLoop* dispatcher_loop = owned_dispatcher_loop.get();
  dispatcher->SetOwnedDispatcherLoop(std::move(owned_dispatcher_loop));

  std::string thread_name = "fdf-dispatcher-thread-";
  thread_name += dispatcher->name();
  if (scheduler_role != DispatcherLoop::kNoSchedulerRole) {
    thread_name += ':';
    thread_name += scheduler_role;
  }
  zx_status_t status = dispatcher_loop->StartThread(thread_name);
  if (status != ZX_OK) {
    return status;
  }

  // The house-keeping thread is responsible for joining the dispatcher's thread once it is
  // destroyed.
  status = EnsureHousekeepingThreadLocked();
  if (status != ZX_OK) {
    return status;
  }

  // This may fail if the entire driver is being shut down by the driver host.
  status = RegisterDispatcherLocked(dispatcher, std::move(event_waiter));
  if (status != ZX_OK) {
    return status;
  }

  if (dispatcher->allow_sync_calls()) {
    (*role_state)->IncrementAllowSyncCallDispatchers();
  }

  if (scheduler_role != DispatcherLoop::kNoSchedulerRole) {
    // The dispatcher's thread will set its scheduler role the first time it wakes up. Post a task
    // so that we get the scheduler role set ASAP.
    status = async::PostTask(dispatcher_loop->loop()->dispatcher(), [] {});
    if (status != ZX_OK) {
      LOGF(ERROR, "Failed to post task to set scheduler role");
    }
  }

  return ZX_OK;
}

zx_status_t DispatcherCoordinator::AddUnmanagedDispatcher(
    fbl::RefPtr<Dispatcher> dispatcher, std::unique_ptr<EventWaiter> event_waiter) {
  fbl::AutoLock lock(&lock_);

  auto* dispatcher_loop = GetOrCreateUnmanagedDispatcherLoop();
  dispatcher->SetDispatcherLoop(dispatcher_loop, dispatcher_loop->loop()->dispatcher());
  return RegisterDispatcherLocked(dispatcher, std::move(event_waiter));
}

zx_status_t DispatcherCoordinator::RegisterDispatcherLocked(
    fbl::RefPtr<Dispatcher> dispatcher, std::unique_ptr<EventWaiter> event_waiter) {
  fbl::RefPtr<DriverState> driver_state;
  auto driver_state_iter = drivers_.find(dispatcher->owner());
  if (driver_state_iter == drivers_.end()) {
    // Don't insert the new driver state until we have succeeded, so that we don't leave behind an
    // empty driver state on failure.
    driver_state = fbl::AdoptRef(new DriverState(dispatcher->owner()));
  } else {
    // If the driver is shutting down, we should not allow creating new dispatchers.
    if (driver_state_iter->IsShuttingDown()) {
      return ZX_ERR_BAD_STATE;
    }
    driver_state = fbl::RefPtr<DriverState>(&(*driver_state_iter));
  }

  dispatcher->SetEventWaiter(event_waiter.get());
  zx_status_t status = EventWaiter::BeginWaitWithRef(
      std::move(event_waiter), dispatcher, dispatcher->dispatcher_loop()->loop()->dispatcher());
  if (status != ZX_OK) {
    dispatcher->SetEventWaiter(nullptr);
    return status;
  }

  if (!driver_state->InContainer()) {
    drivers_.insert(driver_state);
  }
  dispatcher->SetResumeRequester(driver_state->GetResumeRequester());
  driver_state->AddDispatcher(std::move(dispatcher));

  return ZX_OK;
}

zx::result<fbl::RefPtr<SchedulerRoleState>> DispatcherCoordinator::GetOrCreateRoleStateLocked(
    std::string_view scheduler_role, bool check_allowed) {
  auto iter = role_states_.find(scheduler_role);
  if (iter != role_states_.end()) {
    return zx::ok(iter->second);
  }
  if (check_allowed && scheduler_role != DispatcherLoop::kNoSchedulerRole &&
      !AllowedSchedulerRoles::Get()->IsAllowed(scheduler_role)) {
    return zx::error(ZX_ERR_ACCESS_DENIED);
  }
  auto role_state = fbl::MakeRefCounted<SchedulerRoleState>();
  role_states_.emplace(std::string(scheduler_role), role_state);
  return zx::ok(std::move(role_state));
}

// static
uint32_t DispatcherCoordinator::GetThreadLimit(std::string_view scheduler_role) {
  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);

  auto iter = coordinator.role_states_.find(scheduler_role);
  if (iter == coordinator.role_states_.end()) {
    return DispatcherLoop::kDefaultThreadLimit;
  }
  return iter->second->thread_limit();
}

// static
zx_status_t DispatcherCoordinator::SetThreadLimit(std::string_view scheduler_role,
                                                  uint32_t max_threads) {
  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);

  zx::result role_state =
      coordinator.GetOrCreateRoleStateLocked(scheduler_role, /*check_allowed=*/true);
  if (role_state.is_error()) {
    return role_state.error_value();
  }
  // The thread limit is only stored so that |fdf_env_get_thread_limit| can report it. It does not
  // affect how many threads are spawned, as each managed dispatcher runs on its own dedicated
  // thread.
  (*role_state)->set_thread_limit(max_threads);
  return ZX_OK;
}

// static
uint32_t DispatcherCoordinator::GetSchedulerRoleOpts(std::string_view scheduler_role) {
  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);

  auto iter = coordinator.role_states_.find(scheduler_role);
  if (iter == coordinator.role_states_.end()) {
    return 0;
  }
  return iter->second->options();
}

// static
zx_status_t DispatcherCoordinator::SetSchedulerRoleOpts(std::string_view scheduler_role,
                                                        uint32_t opts) {
  // reject unknown options
  if ((opts & ~FDF_SCHEDULER_ROLE_OPTION_NO_SYNC_CALLS) != 0) {
    return ZX_ERR_INVALID_ARGS;
  }

  auto& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);

  zx::result role_state =
      coordinator.GetOrCreateRoleStateLocked(scheduler_role, /*check_allowed=*/true);
  if (role_state.is_error()) {
    return role_state.error_value();
  }
  // don't allow setting no-sync-calls if there's already an allow-sync-calls dispatcher.
  if ((opts & FDF_SCHEDULER_ROLE_OPTION_NO_SYNC_CALLS) &&
      (*role_state)->allow_sync_call_dispatchers() != 0) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  (*role_state)->set_options(opts);
  return ZX_OK;
}

zx_duration_mono_t DispatcherCoordinator::ScanThreadsForStalls() {
  // Clear the active flag before inspecting any threads. If a thread enters a dispatch after we
  // have inspected it, it will observe the cleared flag and trigger the scanner again.
  stall_scanner_active_.store(false);

  zx::time current_time = zx::time(zx_clock_get_monotonic());
  zx::time stalled_time = current_time - zx::msec(kStallTimeMs);
  zx::time stale_time = current_time - zx::msec(kStaleTimeMs);
  bool any_thread_busy = false;
  {
    fbl::AutoLock lock(&lock_);
    // Thread safety note: A dispatcher's loop outlives the dispatcher's presence in
    // |drivers_|, so it is safe to inspect it here.
    for (auto& driver : drivers_) {
      driver.ForEachDispatcher([&](Dispatcher& dispatcher) {
        DispatcherLoop* dispatcher_loop = dispatcher.dispatcher_loop();
        if (dispatcher_loop->is_unmanaged()) {
          return;
        }
        zx::time timestamp(dispatcher_loop->task_entry_time());
        if (timestamp == zx::time(0)) {
          return;
        }
        any_thread_busy = true;
        // TODO(468352723): Make these logs less annoying so they can be raised above DEBUG
        if (timestamp < stalled_time && timestamp > stale_time) {
          auto info = dispatcher_loop->thread_info();
          LOGF(DEBUG, "Found a thread (id: %lu, name: '%s') that has been stalled for %ld ms",
               info ? info->koid : ZX_KOID_INVALID, info ? info->name.c_str() : "",
               (current_time - timestamp).to_msecs());
        }
      });
    }
  }

  if (!any_thread_busy) {
    return 0;
  }
  // Tell the caller to check again in half the stall time, so we worst-case to finding stalled
  // threads in (stalltime*1.5).
  stall_scanner_active_.store(true);
  return zx::msec(kStallTimeMs / 2).get();
}

void DispatcherCoordinator::RegisterStallScanner(fdf_env_stall_scanner_t* stall_scanner) {
  stall_scanner_.store(stall_scanner);
  // Make sure the next thread to enter a dispatch triggers the newly registered scanner.
  stall_scanner_active_.store(false);
}

// static
void DispatcherCoordinator::SetStallDiagnosticsEnabledForTesting(bool enabled) {
  stall_diagnostics_enabled_for_testing_.store(enabled);
}

// static
bool DispatcherCoordinator::AreStallDiagnosticsEnabled() {
  // Stalls are only reported in DEBUG logs, so there is no need to wake the stall scanner, or for
  // it to scan, unless those logs will be emitted.
  return fdf_log::GetLogger().GetSeverity() <= FUCHSIA_LOG_DEBUG ||
         stall_diagnostics_enabled_for_testing_.load(std::memory_order_relaxed);
}

void DispatcherCoordinator::MaybeTriggerStallScanner() {
  if (!AreStallDiagnosticsEnabled()) {
    return;
  }
  if (stall_scanner_active_.exchange(true)) {
    return;
  }
  TriggerStallScanner();
}

void DispatcherCoordinator::TriggerStallScanner() {
  auto* stall_scanner = stall_scanner_.load();
  if (stall_scanner != nullptr) {
    stall_scanner->handler(stall_scanner, zx::msec(kStallTimeMs / 2).get());
  }
}

void DispatcherCoordinator::NotifyDispatcherShutdown(
    Dispatcher& dispatcher, fdf_dispatcher_shutdown_observer_t* dispatcher_shutdown_observer) {
  DriverState::DriverShutdownCallback shutdown_callback = nullptr;
  fbl::RefPtr<Dispatcher> initial_dispatcher;
  fbl::RefPtr<DriverState> driver_state;

  auto dec = fit::defer([&]() {
    fbl::AutoLock lock(&lock_);
    num_notify_shutdown_threads_--;
    // The last dispatcher may have been destroyed during a shutdown handler, so check
    // if all drivers have been destroyed.
    if (AreAllDriversDestroyedLocked()) {
      drivers_destroyed_event_.Broadcast();
    }
  });

  {
    fbl::AutoLock lock(&lock_);
    num_notify_shutdown_threads_++;

    auto driver_state_iter = drivers_.find(dispatcher.owner());
    ZX_ASSERT(driver_state_iter != drivers_.end());
    driver_state = fbl::RefPtr<DriverState>(&(*driver_state_iter));
    // Prepare to call the dispatcher's shutdown observer.
    // We need to set the dispatcher as shutdown beforehand, in case the user tries to
    // destroy the dispatcher.
    driver_state->SetDispatcherShutdown(dispatcher);
    driver_state->ObserverCallStarted();
  }

  // We need to call the dispatcher shutdown observer before calling the driver shutdown observer
  // (if any).
  if (dispatcher_shutdown_observer) {
    // We should have already set up the driver call stack before calling
    // |NotifyDispatcherShutdown|.
    ZX_ASSERT(thread_context::GetCurrentDispatcher() == &dispatcher);
    dispatcher_shutdown_observer->handler(dispatcher.to_fdf_dispatcher(),
                                          dispatcher_shutdown_observer);
  }
  {
    fbl::AutoLock lock(&lock_);
    driver_state->ObserverCallComplete();
    // Check if we are still waiting for dispatchers to complete shutting down.
    if (!driver_state->CompletedShutdown()) {
      return;
    }
    // Check that we are the last shutdown handler, so we don't
    // call any driver shutdown observer before all dispatcher shutdown observers have returned.
    if (driver_state->num_pending_observer_calls() > 0) {
      return;
    }
    // We should take ownership of the driver shutdown callback before dropping the lock.
    // This ensures we do not attempt to call it multiple times.
    shutdown_callback = driver_state->take_driver_shutdown_callback();
    if (!shutdown_callback) {
      // No one to notify.
      return;
    }
    // There should always be an initial dispatcher, as the dispatcher is the one that calls
    // |NotifyDispatcherShutdown|.
    initial_dispatcher = driver_state->initial_dispatcher();
    ZX_ASSERT(initial_dispatcher != nullptr);
  }
  {
    // Make sure the shutdown context looks like it is happening from the initial
    // dispatcher's thread.
    thread_context::PushDriver(initial_dispatcher->owner(), initial_dispatcher.get());
    auto pop_driver = fit::defer([]() { thread_context::PopDriver(); });

    shutdown_callback();
  }
}

void DispatcherCoordinator::RemoveDispatcher(Dispatcher& dispatcher) {
  fbl::AutoLock lock(&lock_);

  auto driver_state = drivers_.find(dispatcher.owner());
  ZX_ASSERT(driver_state != drivers_.end());

  auto dispatcher_loop = dispatcher.dispatcher_loop();
  if (!dispatcher_loop->is_unmanaged()) {
    dispatcher_loop->OnDispatcherRemoved();
    ReapDispatcherThreadLocked(fbl::RefPtr<Dispatcher>(&dispatcher));
  }

  driver_state->RemoveDispatcher(dispatcher);
  // If all dispatchers have been destroyed, the driver can be removed from the
  // driver state map.
  if (!driver_state->HasDispatchers()) {
    drivers_.erase(driver_state);
  }

  if (AreAllDriversDestroyedLocked()) {
    drivers_destroyed_event_.Broadcast();
  }
}

void DispatcherCoordinator::ReapDispatcherThreadLocked(fbl::RefPtr<Dispatcher> dispatcher) {
  // |RemoveDispatcher| may be called on the dispatcher's own thread (e.g. if the dispatcher is
  // destroyed from within its shutdown observer), so we cannot join with the thread here.
  // Instead, the house-keeping thread will wait for the dispatcher's thread to finish its current
  // port packet dispatch (including the epilogue), and then join it. We hold a reference to the
  // dispatcher until then, so that the dispatcher outlives the thread.
  num_pending_thread_reaps_++;
  zx_status_t status = async::PostTask(housekeeping_loop_.dispatcher(),
                                       [this, dispatcher = std::move(dispatcher)]() mutable {
                                         dispatcher->dispatcher_loop()->ShutdownLoop();
                                         dispatcher.reset();

                                         fbl::AutoLock lock(&lock_);
                                         ZX_ASSERT(num_pending_thread_reaps_ > 0);
                                         if (--num_pending_thread_reaps_ == 0) {
                                           thread_reaps_complete_event_.Broadcast();
                                         }
                                       });
  if (status != ZX_OK) {
    // This should only happen if the house-keeping loop has been shut down, which only happens
    // when the coordinator itself is being destroyed.
    LOGF(WARNING, "Failed to schedule joining a dispatcher thread: %s",
         zx_status_get_string(status));
    num_pending_thread_reaps_--;
  }
}

zx_status_t DispatcherCoordinator::EnsureHousekeepingThreadLocked() {
  if (housekeeping_thread_.has_value()) {
    return ZX_OK;
  }
  thrd_t thread;
  zx_status_t status = housekeeping_loop_.StartThread("fdf-env-housekeeping", &thread);
  if (status != ZX_OK) {
    return status;
  }
  housekeeping_thread_ = thread;
  return ZX_OK;
}

bool DispatcherCoordinator::IsHousekeepingThreadLocked() {
  return housekeeping_thread_.has_value() && thrd_equal(thrd_current(), *housekeeping_thread_);
}

zx_status_t DispatcherCoordinator::Start(uint32_t options) {
  DispatcherCoordinator& coordinator = GetDispatcherCoordinator();
  fbl::AutoLock lock(&coordinator.lock_);
  if (coordinator.housekeeping_thread_.has_value()) {
    return ZX_ERR_BAD_STATE;
  }
  options_ = options;
  // Pre-start the house-keeping thread. Dispatcher threads are started as dispatchers are created.
  return coordinator.EnsureHousekeepingThreadLocked();
}

// static
void DispatcherCoordinator::EnvReset() {
  DispatcherCoordinator& coordinator = GetDispatcherCoordinator();
  coordinator.Reset();
}

void DispatcherCoordinator::Reset() {
  {
    fbl::AutoLock al(&lock_);
    ZX_ASSERT(drivers_.is_empty());
  }

  // Stop the house-keeping thread, and then complete any work it had not yet gotten to on the
  // current thread. This includes joining the threads of any recently destroyed dispatchers.
  housekeeping_loop_.Quit();
  housekeeping_loop_.JoinThreads();
  housekeeping_loop_.ResetQuit();
  housekeeping_loop_.RunUntilIdle();

  {
    fbl::AutoLock al(&lock_);
    ZX_ASSERT_MSG(num_pending_thread_reaps_ == 0,
                  "Resetting with %u dispatcher threads that have not been joined",
                  num_pending_thread_reaps_);
    housekeeping_thread_.reset();
    role_states_.clear();
  }

  if (unmanaged_dispatcher_loop_.has_value()) {
    unmanaged_dispatcher_loop_.value().Reset();
  }
  unmanaged_dispatcher_loop_.reset();
  options_ = 0;
  stall_scanner_active_.store(false);
}

}  // namespace driver_runtime
