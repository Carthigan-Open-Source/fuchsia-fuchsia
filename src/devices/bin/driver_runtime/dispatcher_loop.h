// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_LOOP_H_
#define SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_LOOP_H_

#include <lib/async-loop/cpp/loop.h>
#include <threads.h>
#include <zircon/types.h>

#include <atomic>
#include <optional>
#include <string_view>

#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>

#include "dispatcher.h"
#include "dispatcher_internals.h"

namespace driver_runtime {

// Per-scheduler-role configuration that is shared between all dispatchers that were created with
// the same scheduler role.
//
// All mutations happen under the |DispatcherCoordinator| lock. |options| is atomic so that it can
// be read on the hot path (|Dispatcher::ShouldInline|) without taking any lock.
class SchedulerRoleState : public fbl::RefCounted<SchedulerRoleState> {
 public:
  static constexpr uint32_t kDefaultThreadLimit = 20;

  uint32_t options() const { return options_.load(std::memory_order_relaxed); }
  void set_options(uint32_t options) { options_.store(options, std::memory_order_relaxed); }

  // The thread limit set by |fdf_env_set_thread_limit| and reported by |fdf_env_get_thread_limit|.
  // It does not affect how many threads are spawned, as every managed dispatcher runs on its own
  // dedicated thread.
  uint32_t thread_limit() const { return thread_limit_.load(std::memory_order_relaxed); }
  void set_thread_limit(uint32_t limit) { thread_limit_.store(limit, std::memory_order_relaxed); }

  // The number of live dispatchers with this role that allow sync calls. This is used to reject
  // setting |FDF_SCHEDULER_ROLE_OPTION_NO_SYNC_CALLS| while such dispatchers exist.
  uint32_t allow_sync_call_dispatchers() const {
    return allow_sync_call_dispatchers_.load(std::memory_order_relaxed);
  }
  void IncrementAllowSyncCallDispatchers() { allow_sync_call_dispatchers_.fetch_add(1); }
  void DecrementAllowSyncCallDispatchers() {
    uint32_t prev = allow_sync_call_dispatchers_.fetch_sub(1);
    ZX_ASSERT(prev > 0);
  }

 private:
  std::atomic<uint32_t> options_ = 0;
  std::atomic<uint32_t> thread_limit_ = kDefaultThreadLimit;
  std::atomic<uint32_t> allow_sync_call_dispatchers_ = 0;
};

// Owns the port loop (|async::Loop|) that backs one or more dispatchers.
//
// There are two kinds of dispatcher loops:
//
//  * Managed: Owned 1:1 by a single managed |Dispatcher|, and running exactly one dedicated
//    thread. The scheduler role of the dispatcher (if any) is applied to that thread.
//
//  * Unmanaged: A single threadless loop shared by all unmanaged (testing) dispatchers, and driven
//    manually by the |fdf_testing_run*| APIs.
class DispatcherLoop {
 public:
  // The empty scheduler role, used by dispatchers which have no specified scheduler role.
  static constexpr std::string_view kNoSchedulerRole = "";
  static constexpr uint32_t kDefaultThreadLimit = SchedulerRoleState::kDefaultThreadLimit;

  struct ThreadInfo {
    zx_koid_t koid;
    std::string name;
    std::string scheduler_role;
  };

  // Creates the threadless loop shared by unmanaged dispatchers.
  DispatcherLoop();

  // Creates a loop dedicated to |dispatcher|. |StartThread| must be called before the
  // dispatcher will process any work.
  DispatcherLoop(Dispatcher* dispatcher, std::string_view scheduler_role,
                 fbl::RefPtr<SchedulerRoleState> role_state);

  ~DispatcherLoop();

  DispatcherLoop(const DispatcherLoop&) = delete;
  DispatcherLoop& operator=(const DispatcherLoop&) = delete;

  // Starts the single dedicated thread of a managed dispatcher loop, naming it |name|.
  // Must be called at most once. No-op for the unmanaged dispatcher loop.
  zx_status_t StartThread(std::string_view name);

  // Stops the loop: wakes the dedicated thread, joins with it, and then shuts down the loop,
  // cancelling any remaining work. This is idempotent.
  //
  // Must not be called from the dedicated thread itself, as that would result in a self-join.
  void ShutdownLoop();

  // Resets the unmanaged dispatcher loop so that it may be reused by another test.
  // Must only be called when there are no outstanding dispatchers.
  void Reset();

  // Stores |irq| which has been unbound.
  // This is avoid destroying the irq wrapper immediately after unbinding, as it's possible
  // the dispatcher's port thread has already pulled an irq packet from the port and may attempt to
  // call the irq handler.
  void CacheUnboundIrq(std::unique_ptr<AsyncIrq> irq);

  // Updates the thread tracking and checks whether to garbage collect the current generation of
  // irqs.
  void OnThreadWakeup();

  // Returns the number of threads that have been started on |loop_|.
  uint32_t num_threads() const {
    fbl::AutoLock lock(&lock_);
    return num_threads_locked();
  }
  uint32_t num_threads_locked() const __TA_REQUIRES(&lock_) { return thread_.has_value() ? 1 : 0; }

  // Returns the options for this loop's scheduler role.
  uint32_t scheduler_role_options() const { return role_state_ ? role_state_->options() : 0; }

  // Called when the dispatcher seals the |FDF_DISPATCHER_OPTION_ALLOW_SYNC_CALLS| option.
  void OnDispatcherSealed();

  // Called when the dispatcher which owns this loop is removed from the coordinator.
  void OnDispatcherRemoved();

  // Returns the time at which the dedicated thread entered its current port packet dispatch, or
  // zero if the thread is not currently dispatching.
  zx_instant_mono_t task_entry_time() const {
    return task_entry_time_.load(std::memory_order_seq_cst);
  }

  // Returns information about the dedicated thread, if one has been started.
  std::optional<ThreadInfo> thread_info() const;

  // Requests the profile provider set the role profile on the calling thread.
  zx_status_t SetRoleProfile();

  bool is_unmanaged() const { return dispatcher_ == nullptr; }

  std::string_view scheduler_role() const { return scheduler_role_; }
  async::Loop* loop() { return &loop_; }

 private:
  // This stores irqs to avoid destroying them immediately after unbinding.
  // Even though unbinding an irq will clear all irq packets on a port,
  // it's possible the port thread has already pulled an irq packet
  // from the port and may attempt to call the irq handler.
  //
  // It is safe to destroy a cached irq once we can determine that all threads
  // have woken up at least once since the irq was unbound. As each managed dispatcher loop has
  // exactly one thread, this reduces to waiting for one more wakeup of that thread.
  class CachedIrqs {
   public:
    // Adds an unbound irq to the cached irqs.
    void AddIrqLocked(std::unique_ptr<AsyncIrq> irq) __TA_REQUIRES(&lock_);

    void NewThreadWakeupLocked(uint32_t total_number_threads) __TA_REQUIRES(&lock_);

    // The loop can compare the current generation id to a thread's stored generation id to
    // see if the thread wakeup has not yet been tracked, in which case |NewThreadWakeupLocked|
    // should be called.
    uint32_t cur_generation_id() { return cur_generation_id_.load(); }

   private:
    using List = fbl::DoublyLinkedList<std::unique_ptr<AsyncIrq>, fbl::DefaultObjectTag,
                                       fbl::SizeOrder::Constant>;

    void IncrementGenerationId() __TA_REQUIRES(&lock_) {
      if (cur_generation_id_.fetch_add(1) == UINT32_MAX) {
        // |fetch_add| returns the value before adding. Avoid using 0 for a new generation id,
        // since new threads may be spawned with default generation id 0.
        cur_generation_id_++;
      }
    }

    // The current generation of cached irqs to be garbage collected once all threads wakeup.
    List cur_generation_ __TA_GUARDED(&lock_);
    // These are the irqs that were unbound after we already tracked a thread wakeup for the
    // current generation.
    List next_generation_ __TA_GUARDED(&lock_);

    // The number of threads that have woken up since the irqs in the |cur_generation_| list was
    // populated.
    uint32_t threads_wakeup_count_ __TA_GUARDED(&lock_) = 0;

    // This is not locked for reads, so that threads do not need to deal with lock contention if
    // there are no cached irqs.
    std::atomic<uint32_t> cur_generation_id_ = 0;
  };

  static constexpr async_loop_config_t MakeConfig(DispatcherLoop* self) {
    async_loop_config_t config = kAsyncLoopConfigNeverAttachToThread;
    config.irq_support = true;
    config.data = self;
    // Add a thread wakeup handler.
    config.prologue = [](async_loop_t* loop, void* data) {
      DispatcherLoop* dispatcher_loop = static_cast<DispatcherLoop*>(data);
      dispatcher_loop->ThreadWakeupPrologue();
    };
    config.epilogue = [](async_loop_t* loop, void* data) {
      DispatcherLoop* dispatcher_loop = static_cast<DispatcherLoop*>(data);
      dispatcher_loop->ThreadWakeupEpilogue();
    };
    return config;
  }

  // Function that runs for every thread wakeup before any handler is called.
  void ThreadWakeupPrologue();

  // Function that runs for every thread wakeup after any handler is called.
  void ThreadWakeupEpilogue();

  // The dispatcher which owns this loop, or nullptr for the unmanaged loop.
  //
  // The dispatcher is guaranteed to outlive the dedicated thread: the dispatcher's thread is
  // joined by the coordinator (which holds a reference to the dispatcher until the join
  // completes) before the dispatcher may be destructed.
  Dispatcher* const dispatcher_;

  const std::string scheduler_role_;
  const fbl::RefPtr<SchedulerRoleState> role_state_;

  mutable fbl::Mutex lock_;

  // The dedicated thread, if it has been started.
  std::optional<thrd_t> thread_ __TA_GUARDED(&lock_);
  std::optional<ThreadInfo> thread_info_ __TA_GUARDED(&lock_);

  // Set once |ShutdownLoop| has joined the dedicated thread. After this point, the prologue and
  // epilogue no longer touch the dispatcher, so that any cancellation handlers invoked by
  // shutting down the loop do not interact with a dispatcher that may be mid-destruction.
  std::atomic_bool loop_shutting_down_ = false;

  // The time at which the dedicated thread entered its current dispatch, or 0 if idle.
  std::atomic<zx_instant_mono_t> task_entry_time_ = 0;

  // Stores unbound irqs which will be garbage collected at a later time.
  CachedIrqs cached_irqs_;

  async_loop_config_t config_;
  // |loop_| must be declared last, to ensure that the loop shuts down before
  // other members are destructed.
  async::Loop loop_;
};

}  // namespace driver_runtime

#endif  // SRC_DEVICES_BIN_DRIVER_RUNTIME_DISPATCHER_LOOP_H_
