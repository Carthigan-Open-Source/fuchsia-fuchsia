// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/graphics/display/drivers/coordinator/fence.h"

#include <lib/async/cpp/wait.h>
#include <lib/async/dispatcher.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/trace/event.h>
#include <lib/zx/event.h>
#include <lib/zx/handle.h>
#include <lib/zx/result.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls/object.h>
#include <zircon/types.h>

#include <utility>

#include <fbl/alloc_checker.h>
#include <fbl/intrusive_single_list.h>
#include <fbl/ref_ptr.h>

#include "src/graphics/display/lib/api-types/cpp/event-id.h"

namespace display_coordinator {

namespace {

zx_koid_t GetHandleKoid(const zx::handle& handle) {
  zx_info_handle_basic_t info{};
  zx_status_t status = handle.get_info(ZX_INFO_HANDLE_BASIC, &info, sizeof(info), nullptr, nullptr);
  ZX_DEBUG_ASSERT(status == ZX_OK);
  return info.koid;
}

}  // namespace

void Fence::Signal() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
  ZX_DEBUG_ASSERT(kind_ == Kind::kImportedEvent);
  handle_.signal(/*clear_mask=*/0, /*set_mask=*/ZX_EVENT_SIGNALED);
}

zx::result<> Fence::Wait() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
  // Re-waiting on a signaled one-shot fence would spin because `wait_signal_`
  // is never cleared.
  ZX_DEBUG_ASSERT(kind_ == Kind::kImportedEvent || !signaled_);

  if (signal_waiter_.is_pending()) {
    return zx::ok();
  }

  zx_status_t wait_status = signal_waiter_.Begin(dispatcher_->async_dispatcher());
  if (wait_status != ZX_OK) {
    return zx::error(wait_status);
  }
  ZX_DEBUG_ASSERT(signal_waiter_.is_pending());
  return zx::ok();
}

zx_koid_t Fence::GetKoid() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
  if (koid_ == ZX_KOID_INVALID) {
    koid_ = GetHandleKoid(handle_);
  }
  return koid_;
}

void Fence::OnHandleSignaled(async_dispatcher_t* dispatcher, async::WaitBase* self,
                             zx_status_t status, const zx_packet_signal_t* signal) {
  ZX_DEBUG_ASSERT_MSG(status == ZX_OK, "Fence::OnReady failed: %s", zx_status_get_string(status));
  ZX_DEBUG_ASSERT(dispatcher != nullptr);
  ZX_DEBUG_ASSERT((signal->observed & wait_signal_) != 0);
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
  ZX_DEBUG_ASSERT(dispatcher == dispatcher_->async_dispatcher());
  TRACE_DURATION("gfx", "Display::Fence::OnReady");
  TRACE_FLOW_END("gfx", "event_signal", GetKoid());

  ZX_DEBUG_ASSERT(!signal_waiter_.is_pending());
  if (kind_ == Kind::kImportedEvent) {
    handle_.signal(/*clear_mask=*/wait_signal_, /*set_mask=*/0);
  } else {
    signaled_ = true;
  }
  listener_.OnFenceSignaled(*this);
}

Fence::Fence(FenceListener* listener, fdf::UnownedSynchronizedDispatcher dispatcher,
             display::EventId id, zx::event event)
    : Fence(listener, std::move(dispatcher), id, std::move(event), ZX_EVENT_SIGNALED,
            Kind::kImportedEvent) {
  ZX_DEBUG_ASSERT(id != display::kInvalidEventId);
}

// static
zx::result<fbl::RefPtr<Fence>> Fence::CreateOneShot(FenceListener* listener,
                                                    fdf::UnownedSynchronizedDispatcher dispatcher,
                                                    zx::handle handle, zx_signals_t wait_signal) {
  ZX_DEBUG_ASSERT(listener != nullptr);
  ZX_DEBUG_ASSERT(dispatcher->get() != nullptr);
  ZX_DEBUG_ASSERT(handle.is_valid());
  ZX_DEBUG_ASSERT(wait_signal != 0);
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher->async_dispatcher());

  zx_signals_t observed = 0;
  zx_status_t status = handle.wait_one(wait_signal, zx::time::infinite_past(), &observed);
  if (status == ZX_OK) {
    ZX_DEBUG_ASSERT((observed & wait_signal) != 0);
    // `TRACE_FLOW_END` evaluates its arguments only when "gfx" tracing is
    // enabled, so passing `GetHandleKoid()` inline avoids a syscall when
    // untraced.
    TRACE_FLOW_END("gfx", "event_signal", GetHandleKoid(handle));
    return zx::ok(nullptr);
  }
  if (status != ZX_ERR_TIMED_OUT) {
    fdf::error("Failed to check wait fence signal state: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  // Per-frame one-shot `Fence` allocation is intentionally not pooled:
  // `async::WaitMethod` requires a stable address and
  // `driver_runtime::Dispatcher::BeginWait()` (`TODO(92740)`) already allocates
  // per wait.
  fbl::AllocChecker alloc_checker;
  fbl::RefPtr<Fence> fence = fbl::AdoptRef(
      new (&alloc_checker) Fence(listener, std::move(dispatcher), display::kInvalidEventId,
                                 std::move(handle), wait_signal, Kind::kOneShot));
  if (!alloc_checker.check()) {
    fdf::error("Failed to allocate one-shot Fence");
    return zx::error(ZX_ERR_NO_MEMORY);
  }
  return zx::ok(std::move(fence));
}

Fence::Fence(FenceListener* listener, fdf::UnownedSynchronizedDispatcher dispatcher,
             display::EventId id, zx::handle handle, zx_signals_t wait_signal, Kind kind)
    : IdMappable(id),
      listener_(*listener),
      dispatcher_(std::move(dispatcher)),
      handle_(std::move(handle)),
      wait_signal_(wait_signal),
      kind_(kind),
      signal_waiter_(this, handle_.get(), /*trigger=*/wait_signal_, /*options=*/0) {
  ZX_DEBUG_ASSERT(listener != nullptr);
  ZX_DEBUG_ASSERT(dispatcher_->get() != nullptr);
  ZX_DEBUG_ASSERT(handle_.is_valid());
  ZX_DEBUG_ASSERT(wait_signal_ != 0);
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
}

Fence::~Fence() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
}

FenceCollection::FenceCollection(FenceListener* listener,
                                 fdf::UnownedSynchronizedDispatcher dispatcher)
    : listener_(*listener), dispatcher_(std::move(dispatcher)) {
  ZX_DEBUG_ASSERT(listener != nullptr);
  ZX_DEBUG_ASSERT(dispatcher_->get() != nullptr);
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
}

void FenceCollection::Clear() {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());
  imported_fences_.clear();
}

zx::result<> FenceCollection::ImportEvent(zx::event event, display::EventId id) {
  ZX_DEBUG_ASSERT(event.is_valid());
  ZX_DEBUG_ASSERT(id != display::kInvalidEventId);
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());

  auto imported_fences_it = imported_fences_.find(id);
  if (imported_fences_it.IsValid()) {
    fdf::error("Refused to import an event with existing ID: {}", id.value());
    return zx::error(ZX_ERR_ALREADY_EXISTS);
  }

  fbl::AllocChecker alloc_checker;
  fbl::RefPtr<Fence> fence = fbl::AdoptRef(
      new (&alloc_checker) Fence(&listener_, dispatcher_->borrow(), id, std::move(event)));
  if (!alloc_checker.check()) {
    fdf::error("Failed to allocate Fence for event ID: {}", id.value());
    return zx::error(ZX_ERR_NO_MEMORY);
  }

  bool successfully_inserted = imported_fences_.insert_or_find(std::move(fence));
  ZX_DEBUG_ASSERT(successfully_inserted);
  return zx::ok();
}

void FenceCollection::ReleaseEvent(display::EventId id) {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());

  auto imported_fences_it = imported_fences_.find(id);
  if (!imported_fences_it.IsValid()) {
    return;
  }
  imported_fences_.erase(imported_fences_it);
}

fbl::RefPtr<Fence> FenceCollection::GetFence(display::EventId id) {
  ZX_DEBUG_ASSERT(fdf::Dispatcher::GetCurrent()->async_dispatcher() ==
                  dispatcher_->async_dispatcher());

  if (id == display::kInvalidEventId) {
    return nullptr;
  }
  auto imported_fences_it = imported_fences_.find(id);
  return imported_fences_it.IsValid() ? imported_fences_it.CopyPointer() : nullptr;
}

}  // namespace display_coordinator
