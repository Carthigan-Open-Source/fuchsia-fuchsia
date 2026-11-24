// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_COORDINATOR_H_
#define SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_COORDINATOR_H_

#include <threads.h>

#include <map>
#include <optional>

#include "dispatcher.h"
#include "dispatcher_loop.h"
#include "token_manager.h"

namespace driver_runtime {

namespace {

constexpr uint64_t kStallTimeMs = 350;
constexpr uint64_t kStaleTimeMs = kStallTimeMs * 5;

}  // namespace

// Coordinator for all dispatchers in a process.
//
// Each managed dispatcher owns a dedicated thread and port loop (see |DispatcherLoop|). The
// coordinator additionally runs a single lightweight house-keeping loop for process-wide
// administrative tasks: watching for token transfers on behalf of |TokenManager|, notifying driver
// shutdown observers for drivers with no dispatchers, and joining the threads of destroyed
// dispatchers. No driver callbacks ever run on the house-keeping loop.
class DispatcherCoordinator {
 public:
  DispatcherCoordinator() { token_manager_.SetGlobalDispatcher(housekeeping_loop_.dispatcher()); }

  static void DestroyAllDispatchers();
  static void WaitUntilDispatchersIdle();
  static void WaitUntilDispatchersDestroyed();
  static zx_status_t TestingRun(zx::time deadline, bool once);
  static zx_status_t TestingRunUntilIdle();
  static void TestingQuit();
  static zx_status_t TestingResetQuit();
  static zx_status_t ShutdownDispatchersAsync(const void* driver,
                                              fdf_env_driver_shutdown_observer_t* observer);
  static zx_status_t SuspendDispatchersAsync(const void* driver,
                                             fdf_env_suspend_completer_t* completer);
  static void ResumeDispatchers(const void* driver);
  static void RegisterResumeRequester(const void* driver, fdf_env_resume_requester_t* requester);

  // Implementation of fdf_token_*.
  static zx_status_t TokenRegister(zx_handle_t token, fdf_dispatcher_t* dispatcher,
                                   fdf_token_t* handler);
  static zx_status_t TokenReceive(zx_handle_t token, fdf_handle_t* handle);
  static zx_status_t TokenTransfer(zx_handle_t token, fdf_handle_t channel);

  // Implementation of fdf_env_*.
  static void DumpDispatchers(std::vector<DumpState>* out_states);
  static void DumpThreads(std::vector<DispatcherLoop::ThreadInfo>* out_threads);
  static uint32_t GetThreadLimit(std::string_view scheduler_role);
  static zx_status_t SetThreadLimit(std::string_view scheduler_role, uint32_t max_threads);
  static uint32_t GetSchedulerRoleOpts(std::string_view scheduler_role);
  static zx_status_t SetSchedulerRoleOpts(std::string_view scheduler_role, uint32_t opts);
  zx_duration_mono_t ScanThreadsForStalls();
  void RegisterStallScanner(fdf_env_stall_scanner_t* stall_scanner);
  void TriggerStallScanner();
  // Called by a dispatcher's dedicated thread each time it begins servicing a port packet.
  // Triggers the stall scanner if it is not already actively scanning, and stall diagnostics are
  // enabled.
  void OnThreadEnteredDispatch() {
    if (stall_scanner_active_.load()) {
      return;
    }
    MaybeTriggerStallScanner();
  }
  // Returns whether stall diagnostics are enabled, i.e. whether the stall scanner is triggered when
  // a dispatcher thread begins servicing a port packet.
  static bool AreStallDiagnosticsEnabled();
  // Forces stall diagnostics to be enabled regardless of the log severity, if |enabled| is true.
  static void SetStallDiagnosticsEnabledForTesting(bool enabled);

  // Returns ZX_OK if |dispatcher| was added successfully.
  // Returns ZX_ERR_BAD_STATE if the driver is currently shutting down.
  zx_status_t AddDispatcher(fbl::RefPtr<Dispatcher> dispatcher, std::string_view scheduler_role,
                            std::unique_ptr<EventWaiter> event_waiter);
  zx_status_t AddUnmanagedDispatcher(fbl::RefPtr<Dispatcher> dispatcher,
                                     std::unique_ptr<EventWaiter> event_waiter);
  // Notifies the dispatcher coordinator that a dispatcher has completed shutdown.
  // |dispatcher_shutdown_observer| is the observer to call.
  void NotifyDispatcherShutdown(driver_runtime::Dispatcher& dispatcher,
                                fdf_dispatcher_shutdown_observer_t* dispatcher_shutdown_observer);
  // Removes a destroyed dispatcher. For managed dispatchers, this schedules the dispatcher's
  // dedicated thread to be stopped and joined on the house-keeping loop.
  void RemoveDispatcher(Dispatcher& dispatcher);
  static zx_status_t Start(uint32_t options);
  static void EnvReset();

  bool AreAllDriversDestroyedLocked() __TA_REQUIRES(&lock_) {
    return (drivers_.size() == 0) && (num_notify_shutdown_threads_ == 0);
  }

  // Resets the environment, joining all threads started by the coordinator.
  // Must only be called when there are no outstanding dispatchers.
  // Must not be called from within a driver_runtime managed thread as that will result in a
  // deadlock.
  void Reset();

  // Returns the unmanaged dispatcher loop. Creates it first if it doesn't exist.
  DispatcherLoop* GetOrCreateUnmanagedDispatcherLoop() {
    if (!unmanaged_dispatcher_loop_.has_value()) {
      unmanaged_dispatcher_loop_.emplace();
    }

    return &unmanaged_dispatcher_loop_.value();
  }

  static bool enforce_allowed_scheduler_roles() {
    return options_ & FDF_ENV_ENFORCE_ALLOWED_SCHEDULER_ROLES;
  }

 private:
  // Tracks the dispatchers owned by a driver.
  class DriverState : public fbl::RefCounted<DriverState>,
                      public fbl::WAVLTreeContainable<fbl::RefPtr<DriverState>> {
   public:
    using DriverShutdownCallback = fit::inline_callback<void(void), sizeof(void*) * 3>;

    explicit DriverState(const void* driver) : driver_(driver) {}

    void SetResumeRequester(fdf_env_resume_requester_t* r) { resume_requester_ = r; }
    fdf_env_resume_requester_t* GetResumeRequester() const { return resume_requester_; }

    // Required to instantiate fbl::DefaultKeyedObjectTraits.
    const void* GetKey() const { return driver_; }

    void AddDispatcher(fbl::RefPtr<driver_runtime::Dispatcher> dispatcher) {
      if (initial_dispatcher_ == nullptr) {
        initial_dispatcher_ = dispatcher;
      }
      dispatchers_.push_back(std::move(dispatcher));
    }
    void SetDispatcherShutdown(driver_runtime::Dispatcher& dispatcher) {
      shutdown_dispatchers_.push_back(dispatchers_.erase(dispatcher));
    }
    void RemoveDispatcher(driver_runtime::Dispatcher& dispatcher) {
      shutdown_dispatchers_.erase(dispatcher);
    }

    // Appends reference pointers of the driver's dispatchers to the |dispatchers| vector.
    void GetDispatchers(std::vector<fbl::RefPtr<driver_runtime::Dispatcher>>& dispatchers) {
      dispatchers.reserve(dispatchers.size() + dispatchers_.size_slow());
      for (auto& dispatcher : dispatchers_) {
        dispatchers.emplace_back(fbl::RefPtr<Dispatcher>(&dispatcher));
      }
    }

    // Appends reference pointers of the driver's shutdown dispatchers to the |dispatchers| vector.
    void GetShutdownDispatchers(std::vector<fbl::RefPtr<driver_runtime::Dispatcher>>& dispatchers) {
      for (auto& dispatcher : shutdown_dispatchers_) {
        dispatchers.emplace_back(fbl::RefPtr<Dispatcher>(&dispatcher));
      }
    }

    // Invokes |func| for every dispatcher owned by the driver, including those that have been
    // shutdown but not yet destroyed.
    template <typename F>
    void ForEachDispatcher(F func) {
      for (auto& dispatcher : dispatchers_) {
        func(dispatcher);
      }
      for (auto& dispatcher : shutdown_dispatchers_) {
        func(dispatcher);
      }
    }

    // Sets the driver as shutting down, and the callback which will be invoked once
    // shutting down the driver's dispatchers completes.
    zx_status_t SetDriverShuttingDown(DriverShutdownCallback callback) {
      if (shutdown_callback_ || driver_shutting_down_) {
        // Currently we only support one observer at a time.
        return ZX_ERR_BAD_STATE;
      }
      driver_shutting_down_ = true;
      shutdown_callback_ = std::move(callback);
      return ZX_OK;
    }

    void SetDriverShutdownComplete() {
      ZX_ASSERT(driver_shutting_down_);
      // We should have already called the shutdown observer.
      ZX_ASSERT(!shutdown_callback_);
      driver_shutting_down_ = false;
    }

    // Returns whether all dispatchers owned by the driver have completed shutdown.
    bool CompletedShutdown() { return dispatchers_.is_empty(); }

    // Returns whether the driver is currently being shut down.
    bool IsShuttingDown() { return driver_shutting_down_; }

    // Returns whether there are dispatchers that have not yet been removed with |RemoveDispatcher|.
    bool HasDispatchers() { return !dispatchers_.is_empty() || !shutdown_dispatchers_.is_empty(); }

    void ObserverCallStarted() { num_pending_observer_calls_++; }

    void ObserverCallComplete() {
      ZX_ASSERT(num_pending_observer_calls_ > 0);
      num_pending_observer_calls_--;
    }

    DriverShutdownCallback take_driver_shutdown_callback() {
      auto callback = std::move(shutdown_callback_);
      shutdown_callback_ = nullptr;
      return callback;
    }

    fbl::RefPtr<driver_runtime::Dispatcher> initial_dispatcher() { return initial_dispatcher_; }

    uint32_t num_pending_observer_calls() const { return num_pending_observer_calls_; }

   private:
    const void* driver_ = nullptr;
    // Dispatchers that have been shutdown.
    fbl::DoublyLinkedList<fbl::RefPtr<driver_runtime::Dispatcher>> shutdown_dispatchers_;
    // All other dispatchers owned by |driver|.
    fbl::DoublyLinkedList<fbl::RefPtr<driver_runtime::Dispatcher>> dispatchers_;
    // The first dispatcher created for the driver.
    fbl::RefPtr<driver_runtime::Dispatcher> initial_dispatcher_ = nullptr;
    // Whether the driver is in the process of shutting down.
    bool driver_shutting_down_ = false;
    // The callback which will be invoked once shutdown completes.
    DriverShutdownCallback shutdown_callback_ = nullptr;
    // The number of threads currently calling a dispatcher shutdown observer handler
    // for a dispatcher.
    uint32_t num_pending_observer_calls_ = 0;

    fdf_env_resume_requester_t* resume_requester_ = nullptr;
  };

  // Make sure this destructs after |housekeeping_loop_|. This is as dispatchers will remove
  // themselves from this list on shutdown.
  fbl::Mutex lock_;
  // Maps from driver owner to driver state.
  fbl::WAVLTree<const void*, fbl::RefPtr<DriverState>> drivers_ __TA_GUARDED(&lock_);
  // Notified when all drivers are destroyed.
  fbl::ConditionVariable drivers_destroyed_event_ __TA_GUARDED(&lock_);

  // Per scheduler role configuration, keyed by scheduler role. The empty role is used for
  // dispatchers which have no specified scheduler role.
  std::map<std::string, fbl::RefPtr<SchedulerRoleState>, std::less<>> role_states_
      __TA_GUARDED(&lock_);
  // Returns the state for |scheduler_role|, creating it if it doesn't exist.
  // If |check_allowed| is true and the state doesn't yet exist, the role must be allowed for the
  // current driver.
  zx::result<fbl::RefPtr<SchedulerRoleState>> GetOrCreateRoleStateLocked(
      std::string_view scheduler_role, bool check_allowed) __TA_REQUIRES(&lock_);

  // Dispatcher loop that is not managed.
  std::optional<DispatcherLoop> unmanaged_dispatcher_loop_;

  zx_status_t RegisterDispatcherLocked(fbl::RefPtr<Dispatcher> dispatcher,
                                       std::unique_ptr<EventWaiter> event_waiter)
      __TA_REQUIRES(&lock_);

  // Starts the house-keeping thread if it is not already running.
  zx_status_t EnsureHousekeepingThreadLocked() __TA_REQUIRES(&lock_);
  // Returns true if the current thread is the house-keeping thread.
  bool IsHousekeepingThreadLocked() __TA_REQUIRES(&lock_);
  // Schedules the dedicated thread of the destroyed |dispatcher| to be stopped and joined on the
  // house-keeping loop. The dispatcher is kept alive until the thread has been joined, so that the
  // thread can safely complete its current port loop epilogue.
  void ReapDispatcherThreadLocked(fbl::RefPtr<Dispatcher> dispatcher) __TA_REQUIRES(&lock_);

  // Triggers the stall scanner if stall diagnostics are enabled, and it is not already actively
  // scanning.
  void MaybeTriggerStallScanner();

  // The options that were passed to the last call to |Start|.
  // Static to make lookup fast in hot paths.
  static uint32_t options_;

  // Number of threads that are in the process of handling |NotifyDispatcherShutdown| events.
  uint32_t num_notify_shutdown_threads_ = 0;
  TokenManager token_manager_;

  std::atomic<fdf_env_stall_scanner_t*> stall_scanner_ = nullptr;
  // True if the stall scanner has been triggered and is still actively scanning, i.e. the last
  // call to |ScanThreadsForStalls| found at least one dispatcher thread executing a callback.
  std::atomic_bool stall_scanner_active_ = false;
  // If true, stall diagnostics are enabled regardless of the log severity.
  static std::atomic_bool stall_diagnostics_enabled_for_testing_;

  // The house-keeping thread, if it has been started.
  std::optional<thrd_t> housekeeping_thread_ __TA_GUARDED(&lock_);
  // Number of destroyed dispatchers whose threads have not yet been joined.
  uint32_t num_pending_thread_reaps_ __TA_GUARDED(&lock_) = 0;
  // Notified when |num_pending_thread_reaps_| drops to zero.
  fbl::ConditionVariable thread_reaps_complete_event_ __TA_GUARDED(&lock_);

  // The house-keeping loop. No driver callbacks are run on this loop.
  // This must be declared last, so that we shutdown the loop first, before any other members
  // that its tasks may reference are destroyed.
  async::Loop housekeeping_loop_{&kAsyncLoopConfigNeverAttachToThread};
};

// Returns the currently active dispatcher coordinator
DispatcherCoordinator& GetDispatcherCoordinator();

}  // namespace driver_runtime

#endif  // SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_COORDINATOR_H_
