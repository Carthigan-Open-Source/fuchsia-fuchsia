// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#ifndef SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_FENCE_H_
#define SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_FENCE_H_

#include <lib/async/cpp/wait.h>
#include <lib/async/dispatcher.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/zx/event.h>
#include <lib/zx/handle.h>
#include <lib/zx/result.h>
#include <zircon/syscalls/port.h>
#include <zircon/types.h>

#include <cstdint>

#include <fbl/intrusive_single_list.h>
#include <fbl/ref_counted.h>
#include <fbl/ref_ptr.h>

#include "src/graphics/display/drivers/coordinator/id-map.h"
#include "src/graphics/display/lib/api-types/cpp/event-id.h"

namespace display_coordinator {

class Fence;

// Interface between a Fence and the class that waits on it.
class FenceListener {
 public:
  FenceListener() = default;

  // FenceListener pointers must remain stable.
  FenceListener(const FenceListener&) = delete;
  FenceListener& operator=(const FenceListener&) = delete;

  // Called after a waited-for Fence's handle was signaled.
  //
  // Must be called on the dispatcher used to access the Fence. The listener may
  // cause `fence` to be destroyed, so the caller must not assume that `fence`
  // is still valid after the method call.
  //
  // `fence` is no longer in the waited-for state at the time of the call. For
  // imported event fences (not one-shot wait fences), the listener may call
  // `Fence::Wait()` to bring the fence back in the waited-for state.
  virtual void OnFenceSignaled(Fence& fence) = 0;

 protected:
  // FenceListener is not intended to be an owning pointer type.
  virtual ~FenceListener() = default;
};

// Manages a synchronization fence (an imported event or a one-shot wait handle)
// for a Coordinator client.
//
// The class currently uses Vulkan terminology, rather than Fuchsia event
// terminology.
//
// Fences are reference-counted. When all the references are dropped, any
// pending wait operation is canceled, and the underlying handle is closed.
//
// Instances are not thread-safe and must be accessed on a single synchronized
// dispatcher.
class Fence : public fbl::RefCounted<Fence>,
              public IdMappable<fbl::RefPtr<Fence>, display::EventId>,
              public fbl::SinglyLinkedListable<fbl::RefPtr<Fence>> {
 public:
  // Creates a fence for an event imported via `Coordinator.ImportEvent()`.
  //
  // `listener` methods are called on `dispatcher`. `listener`
  // must not be null and must outlive the newly created instance.
  //
  // `dispatcher` must not be null and must outlive the newly created instance.
  // The instance must be accessed exclusively on the dispatcher.
  //
  // `id` and `event` must be valid.
  Fence(FenceListener* listener, fdf::UnownedSynchronizedDispatcher dispatcher, display::EventId id,
        zx::event event);

  // Creates a one-shot wait fence for `handle` waiting on `wait_signal`.
  //
  // Unlike imported event fences, one-shot fences are not registered in a
  // `FenceCollection`, do not support `Signal()`, and do not clear
  // `wait_signal` when signaled (so `handle` only needs `ZX_RIGHT_WAIT`).
  //
  // Must be called on `dispatcher`. `listener` methods are called on
  // `dispatcher`. `listener` and `dispatcher` must not be null and must outlive
  // the created instance. The returned `Fence` instance must be accessed
  // exclusively on `dispatcher`.
  //
  // `handle` must be valid and `wait_signal` must be non-zero.
  //
  // If `wait_signal` is already asserted on `handle` at creation time, returns
  // `zx::ok(nullptr)` without allocating a `Fence`. Returns `ZX_ERR_NO_MEMORY`
  // on allocation failure, or any non-`ZX_ERR_TIMED_OUT` error returned by
  // `zx_object_wait_one()` (such as `ZX_ERR_ACCESS_DENIED` if `handle` lacks
  // `ZX_RIGHT_WAIT`).
  static zx::result<fbl::RefPtr<Fence>> CreateOneShot(FenceListener* listener,
                                                      fdf::UnownedSynchronizedDispatcher dispatcher,
                                                      zx::handle handle, zx_signals_t wait_signal);

  Fence(const Fence&) = delete;
  Fence& operator=(const Fence&) = delete;

  ~Fence();

  // Brings the fence in the waited-for state.
  //
  // Signaling a waited-for fence's handle causes a call to
  // `FenceListener::OnFenceSignaled()`.
  //
  // This method is idempotent. It makes no change if the fence is already
  // waited-for. Must not be called again on a one-shot wait fence after it has
  // been signaled.
  //
  // The wait operation is automatically canceled when a waited-for fence is
  // destroyed. This can be avoided by holding a reference to the fence while
  // waiting for it to be signaled.
  zx::result<> Wait();

  // Signals the fence's underlying event.
  //
  // Must only be called on imported event fences (not one-shot wait fences).
  void Signal();

  zx_koid_t GetKoidForTesting() { return GetKoid(); }

 private:
  enum class Kind : uint8_t {
    kImportedEvent,
    kOneShot,
  };

  Fence(FenceListener* listener, fdf::UnownedSynchronizedDispatcher dispatcher, display::EventId id,
        zx::handle handle, zx_signals_t wait_signal, Kind kind);

  // Lazily queries and caches the handle's koid so untraced or superseded
  // fences avoid an eager kernel syscall at construction.
  zx_koid_t GetKoid();

  // Called by `signal_waiter_`.
  void OnHandleSignaled(async_dispatcher_t* dispatcher, async::WaitBase* self, zx_status_t status,
                        const zx_packet_signal_t* signal);

  FenceListener& listener_;
  const fdf::UnownedSynchronizedDispatcher dispatcher_;
  const zx::handle handle_;
  const zx_signals_t wait_signal_;
  const Kind kind_;
  // One-way latch used only for `Kind::kOneShot` fences.
  bool signaled_ = false;
  zx_koid_t koid_ = ZX_KOID_INVALID;

  // Pending when the fence is waited-for.
  async::WaitMethod<Fence, &Fence::OnHandleSignaled> signal_waiter_;
};

// Manages the events (Fences) imported by a Coordinator client.
//
// Instances are not thread-safe and must be accessed on a single synchronized
// dispatcher.
class FenceCollection {
 public:
  // Creates an empty collection.
  //
  // `listener` methods are called on `dispatcher`. `listener`
  // must not be null and must outlive the newly created instance.
  //
  // `dispatcher` must not be null and must outlive the newly created instance.
  // The instance must be accessed exclusively on the dispatcher.
  FenceCollection(FenceListener* listener, fdf::UnownedSynchronizedDispatcher dispatcher);

  FenceCollection(const FenceCollection&) = delete;
  FenceCollection& operator=(const FenceCollection&) = delete;

  virtual ~FenceCollection() = default;

  // Releases the FenceCollection instance's references to all imported events.
  //
  // Any Fence that has no reference remaining will be destroyed.
  void Clear();

  // Adds an event to the set of imported events.
  //
  // `id` must be valid.
  //
  // Errors with ZX_ERR_ALREADY_EXISTS if `id` is already assigned to an
  // imported event. Errors with ZX_ERR_NO_MEMORY if a memory allocation fails.
  //
  // If successful, passing `id` to `GetFence()` will retrieve the Fence that
  // manages `event`.
  zx::result<> ImportEvent(zx::event event, display::EventId id);

  // Removes an event from the set of imported events.
  //
  // The method is idempotent. It makes no change if `id` is not assigned to
  // an imported event.
  //
  // The call releases the FenceCollection instance's reference to the Fence
  // managing the imported event. If there are no references remaining, the
  // Fence will be destroyed.
  void ReleaseEvent(display::EventId id);

  // Retrieves the fence managing an imported event.
  //
  // Returns nullptr if `id` is not assigned to an imported event.
  //
  // The returned reference can be used to ensure that the fence is not
  // destroyed (releasing the event and canceling any wait operation) when
  // `ReleaseEvent()` is called with `id`.
  fbl::RefPtr<Fence> GetFence(display::EventId id);

 private:
  Fence::Map imported_fences_;
  FenceListener& listener_;
  const fdf::UnownedSynchronizedDispatcher dispatcher_;
};

}  // namespace display_coordinator

#endif  // SRC_GRAPHICS_DISPLAY_DRIVERS_COORDINATOR_FENCE_H_
