// Copyright 2018 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/ui/scenic/lib/utils/object_linker.h"

#include <lib/async/cpp/task.h>
#include <lib/async/default.h>
#include <lib/async/wait.h>
#include <lib/syslog/cpp/macros.h>
#include <zircon/status.h>

#include <algorithm>
#include <functional>

#include "src/lib/fsl/handles/object_info.h"

namespace utils {

void ObjectLinkerBase::Link::LinkInvalidatedLocked(bool on_destruction) {
  if (link_invalidated_) {
    // link_invalidated_ will be reset to nullptr; this way we can avoid
    // assignment operators to |link_validated_|.
    auto link_invalidated = std::move(link_invalidated_);
    link_invalidated_ = [](auto) {};
    link_invalidated(on_destruction);
  }
}

void ObjectLinkerBase::Link::LinkUnresolvedLocked() {
  if (link_invalidated_) {
    // It's janky that we need to copy the closure before invoking it, but if we don't then there is
    // a crash when the mutable closure from `flatland::LinkSystem::CreateLinkToChild/Parent()` is
    // run a second time.  For unknown reasons, this causes the `ChildView/ParentViewportWatcher` to
    // be destroyed on the wrong dispatcher (as evidenced by a CHECK in the watcher's destructor).
    auto link_invalidated = link_invalidated_;
    link_invalidated(false);
  }
}

ObjectLinkerBase::PeerDeathWaiter::PeerDeathWaiter(zx_handle_t object, zx_signals_t trigger,
                                                   fxl::WeakPtr<ObjectLinkerBase> weak_linker,
                                                   zx_koid_t endpoint_id, bool is_import)
    : async_wait_t{{ASYNC_STATE_INIT}, &PeerDeathWaiter::HandleSignal, object, trigger, 0},
      weak_linker_(std::move(weak_linker)),
      endpoint_id_(endpoint_id),
      is_import_(is_import) {}

zx_status_t ObjectLinkerBase::PeerDeathWaiter::Begin(async_dispatcher_t* dispatcher) {
  return async_begin_wait(dispatcher, static_cast<async_wait_t*>(this));
}

zx_status_t ObjectLinkerBase::PeerDeathWaiter::Cancel(async_dispatcher_t* dispatcher) {
  return async_cancel_wait(dispatcher, static_cast<async_wait_t*>(this));
}

void ObjectLinkerBase::PeerDeathWaiter::HandleSignal(async_dispatcher_t* dispatcher,
                                                     async_wait_t* wait, zx_status_t status,
                                                     const zx_packet_signal_t* signal) {
  auto* self = static_cast<PeerDeathWaiter*>(wait);
  // Copy fields onto the stack before acquiring `ObjectLinkerBase::mutex_` or destroying `self`
  // via `Invalidate()` or `peer_death_waiter.reset()`.
  const fxl::WeakPtr<ObjectLinkerBase> weak_linker = self->weak_linker_;
  const zx_koid_t endpoint_id = self->endpoint_id_;
  const bool is_import = self->is_import_;

  // If `ObjectLinkerBase` has been destroyed, there isn't really anything we can do here, so skip
  // entirely.
  if (!weak_linker.get()) {
    FX_LOGS(ERROR) << "ObjectLinkerBase destroyed; skipping Endpoint cleanup";
    return;
  }

  auto access = weak_linker->GetScopedAccess();
  auto& endpoints = is_import ? weak_linker->imports_ : weak_linker->exports_;
  auto endpoint_iter = endpoints.find(endpoint_id);
  if (endpoint_iter == endpoints.end()) {
    return;
  }
  Endpoint& endpoint = endpoint_iter->second;

  if (status == ZX_ERR_CANCELED) {
    // The dispatcher is shutting down. The wait is done, so drop it; otherwise a later
    // cross-thread `CancelPeerDeathWaiterLocked()` would abort although freeing it is safe.
    // Calling `reset()` destroys `self`, so do not access `self` afterwards.
    if (endpoint.peer_death_waiter.get() == self) {
      endpoint.peer_death_waiter.reset();
    }
    return;
  }

  // Invalidate the endpoint. If `Initialize()` has already been called on the endpoint, then close
  // its connection (which will destroy it). Otherwise, clear `peer_death_waiter` now so a later
  // cross-thread teardown does not attempt to cancel a completed wait; any future `Initialize()`
  // will immediately invalidate because `peer_endpoint_id` is invalid.
  endpoint.peer_endpoint_id = ZX_KOID_INVALID;
  if (endpoint.link) {
    endpoint.link->Invalidate(/*on_destruction=*/false, /*invalidate_peer=*/true);
  } else if (endpoint.peer_death_waiter.get() == self) {
    // Calling `reset()` destroys `self`, so do not access `self` afterwards.
    endpoint.peer_death_waiter.reset();
  }
}

void ObjectLinkerBase::Endpoint::CancelPeerDeathWaiterLocked() {
  if (!peer_death_waiter) {
    return;
  }

  // Cancelling `peer_death_waiter` on `dispatcher`'s thread is safe because the handler cannot run
  // concurrently (and if called from inside `PeerDeathWaiter::HandleSignal()`, `Cancel()` returns
  // `ZX_ERR_NOT_FOUND` cleanly). On any other thread, a failed `Cancel()` means the handler may
  // already be running on `dispatcher`; abort before freeing `peer_death_waiter` to prevent a
  // use-after-free.
  const zx_status_t res = peer_death_waiter->Cancel(dispatcher);
  if (dispatcher != async_get_default_dispatcher()) {
    FX_CHECK(res == ZX_OK) << "Failed to cancel peer_death_waiter from another thread: "
                           << zx_status_get_string(res);
  }
  peer_death_waiter.reset();
}

size_t ObjectLinkerBase::UnresolvedExportCount() {
  auto access = GetScopedAccess();
  return std::count_if(exports_.begin(), exports_.end(),
                       [](const auto& iter) { return iter.second.IsUnresolved(); });
}

size_t ObjectLinkerBase::UnresolvedImportCount() {
  auto access = GetScopedAccess();
  return std::count_if(imports_.begin(), imports_.end(),
                       [](const auto& iter) { return iter.second.IsUnresolved(); });
}

zx_koid_t ObjectLinkerBase::CreateEndpoint(zx::handle token, ErrorReporter* error_reporter,
                                           bool is_import) {
  // Select imports or exports to operate on based on the flag.
  auto& endpoints = is_import ? imports_ : exports_;
  auto access = GetScopedAccess();

  if (!token) {
    error_reporter->ERROR() << "Token is invalid";
    return ZX_KOID_INVALID;
  }

  zx_koid_t endpoint_id;
  zx_koid_t peer_endpoint_id;
  std::tie(endpoint_id, peer_endpoint_id) = fsl::GetKoids(token.get());
  if (endpoint_id == ZX_KOID_INVALID || peer_endpoint_id == ZX_KOID_INVALID) {
    error_reporter->ERROR() << "Token with ID " << token.get() << " refers to invalid objects";
    return ZX_KOID_INVALID;
  }

  auto endpoint_iter = endpoints.find(endpoint_id);
  if (endpoint_iter != endpoints.end()) {
    error_reporter->ERROR() << "Endpoint with id " << endpoint_id
                            << " is already in use by this ObjectLinker";
    return ZX_KOID_INVALID;
  }

  // Create a new endpoint in an unresolved state.  Full linking cannot occur
  // until Initialize() is called on the endpoint to provide a link object and
  // handler callbacks.
  auto raw_token = token.get();  // Read handle before move()-ing into Endpoint.
  auto dispatcher = async_get_default_dispatcher();
  auto emplaced_endpoint = endpoints.emplace(
      endpoint_id, Endpoint(peer_endpoint_id, std::move(token), dispatcher,
                            WaitForPeerDeath(dispatcher, raw_token, endpoint_id, is_import)));
  FX_DCHECK(emplaced_endpoint.second);

  return endpoint_id;
}

void ObjectLinkerBase::DestroyEndpoint(zx_koid_t endpoint_id, bool is_import, bool destroy_peer) {
  auto& endpoints = is_import ? imports_ : exports_;
  auto& peer_endpoints = is_import ? exports_ : imports_;
  auto access = GetScopedAccess();

  auto endpoint_iter = endpoints.find(endpoint_id);
  if (endpoint_iter == endpoints.end()) {
    FX_LOGS(ERROR) << "Attempted to remove an unknown endpoint " << endpoint_id
                   << " from ObjectLinker";
    return;
  }

  // If the object has a peer linked tell it about the object being removed,
  // which will immediately invalidate the peer.
  if (destroy_peer) {
    zx_koid_t peer_endpoint_id = endpoint_iter->second.peer_endpoint_id;
    auto peer_endpoint_iter = peer_endpoints.find(peer_endpoint_id);
    if (peer_endpoint_iter != peer_endpoints.end()) {
      Endpoint& peer_endpoint = peer_endpoint_iter->second;

      // Invalidate the peer endpoint.  If Initialize() has already been called on
      // the peer endpoint, then close its connection which will destroy it.
      // Otherwise, any future connection attempts will fail immediately with a
      // link_failed callback, due to peer_endpoint_id being marked as
      // invalid.
      //
      // This handles the case where the peer exists but Initialize() has not been
      // called on it yet (so no callbacks exist).
      peer_endpoint.peer_endpoint_id = ZX_KOID_INVALID;

      // Both tokens must remain open before cancelling waiters and invalidating `peer_endpoint`:
      // - `endpoint_iter->second.token` keeps `peer_endpoint.peer_death_waiter` from firing on
      //   `peer_endpoint.dispatcher` before `peer_endpoint.link->Invalidate()` or
      //   `peer_endpoint.CancelPeerDeathWaiterLocked()` cancels it.
      // - `peer_endpoint.token` keeps `endpoint_iter->second.peer_death_waiter` from firing on
      //   `endpoint_iter->second.dispatcher`, so cancel the acting endpoint's waiter before
      //   `peer_endpoint.link->Invalidate()` closes `peer_endpoint.token`.
      FX_CHECK(endpoint_iter->second.token.is_valid())
          << "DestroyEndpoint() called with an already-closed acting token before invalidating "
             "peer.";
      FX_CHECK(peer_endpoint.token.is_valid())
          << "DestroyEndpoint() called with an already-closed peer token before invalidating peer.";
      endpoint_iter->second.CancelPeerDeathWaiterLocked();

      if (peer_endpoint.link) {
        peer_endpoint.link->Invalidate(/*on_destruction=*/false, /*invalidate_peer=*/true);
      } else {
        // The peer endpoint called `CreateEndpoint()` but not yet `Initialize()`. Cancel its waiter
        // while `endpoint_iter->second.token` is still open; `peer_endpoint.peer_endpoint_id` is
        // already `ZX_KOID_INVALID`, so a belated `Initialize()` will immediately invalidate it.
        peer_endpoint.CancelPeerDeathWaiterLocked();
      }
    }
  }

  // At this point it is safe to completely erase the endpoint for the object.
  endpoints.erase(endpoint_iter);
}

void ObjectLinkerBase::InitializeEndpoint(ObjectLinkerBase::Link* link, zx_koid_t endpoint_id,
                                          bool is_import) {
  FX_DCHECK(link);

  auto& endpoints = is_import ? imports_ : exports_;
  auto access = GetScopedAccess();

  // Update the endpoint with the connection information.
  auto endpoint_iter = endpoints.find(endpoint_id);
  FX_DCHECK(endpoint_iter != endpoints.end());
  Endpoint& endpoint = endpoint_iter->second;

  // If the endpoint is no longer valid (i.e. its peer no longer exists), then
  // immediately signal a disconnection (which will destroy the endpoint)
  // instead of linking.
  //
  // This edge-case happens if the endpoint's peer is destroyed after the
  // endpoint is created, but before Initialize() is called on it.
  zx_koid_t peer_endpoint_id = endpoint.peer_endpoint_id;
  if (peer_endpoint_id == ZX_KOID_INVALID) {
    link->Invalidate(/*on_destruction=*/false, /*invalidate_peer=*/true);
    return;
  }

  if (!endpoint.link) {
    endpoint.link = link;

    // Attempt to locate and link with the endpoint's peer.
    AttemptLinking(endpoint_id, peer_endpoint_id, is_import);
  } else {
    endpoint.link = link;
  }
}

void ObjectLinkerBase::AttemptLinking(zx_koid_t endpoint_id, zx_koid_t peer_endpoint_id,
                                      bool is_import) {
  auto& endpoints = is_import ? imports_ : exports_;
  auto& peer_endpoints = is_import ? exports_ : imports_;
  auto access = GetScopedAccess();

  auto endpoint_iter = endpoints.find(endpoint_id);
  FX_DCHECK(endpoint_iter != endpoints.end());

  auto peer_endpoint_iter = peer_endpoints.find(peer_endpoint_id);
  if (peer_endpoint_iter == peer_endpoints.end()) {
    return;  // Peer endpoint hasn't even been created yet, bail.
  }

  Endpoint& endpoint = endpoint_iter->second;
  Endpoint& peer_endpoint = peer_endpoint_iter->second;
  if (!peer_endpoint.link) {
    return;  // Peer endpoint isn't connected yet, bail.
  }

  // Both tokens must remain open while cancelling the peer death waiters, so neither endpoint can
  // receive `PEER_CLOSED` and dispatch its waiter concurrently on its dispatcher thread.
  FX_CHECK(endpoint.token.is_valid())
      << "AttemptLinking() called with an already-closed acting token.";
  FX_CHECK(peer_endpoint.token.is_valid())
      << "AttemptLinking() called with an already-closed peer token.";

  // Cancel and delete the peer waiters now that the endpoints are resolved.
  endpoint.CancelPeerDeathWaiterLocked();
  peer_endpoint.CancelPeerDeathWaiterLocked();
  endpoint.is_unresolved = false;
  peer_endpoint.is_unresolved = false;

  // Do linking last, so clients see a consistent view of the Linker.
  // Always fire the callback for the Export first, so clients can rely on
  // callbacks firing in a certain order.
  if (is_import) {
    peer_endpoint.link->LinkResolved(endpoint.link);
    endpoint.link->LinkResolved(peer_endpoint.link);
  } else {
    endpoint.link->LinkResolved(peer_endpoint.link);
    peer_endpoint.link->LinkResolved(endpoint.link);
  }
}

std::unique_ptr<ObjectLinkerBase::PeerDeathWaiter> ObjectLinkerBase::WaitForPeerDeath(
    async_dispatcher_t* dispatcher, zx_handle_t endpoint_handle, zx_koid_t endpoint_id,
    bool is_import) {
  FX_DCHECK(dispatcher);
  auto access = GetScopedAccess();
  // Each endpoint must be removed from being considered for linking if its
  // peer's handle is closed before the two entries are successfully linked.
  // This communication happens via the link_failed callback.
  //
  // Once linking has occurred, this communication happens via UnregisterExport
  // or UnregisterImport and the peer_destroyed callback.
  // TODO(https://fxbug.dev/42098366): Follow up on __ZX_OBJECT_PEER_CLOSED with Zircon.
  static_assert(ZX_CHANNEL_PEER_CLOSED == __ZX_OBJECT_PEER_CLOSED, "enum mismatch");
  static_assert(ZX_EVENTPAIR_PEER_CLOSED == __ZX_OBJECT_PEER_CLOSED, "enum mismatch");
  static_assert(ZX_FIFO_PEER_CLOSED == __ZX_OBJECT_PEER_CLOSED, "enum mismatch");
  static_assert(ZX_SOCKET_PEER_CLOSED == __ZX_OBJECT_PEER_CLOSED, "enum mismatch");
  auto waiter =
      std::make_unique<PeerDeathWaiter>(endpoint_handle, __ZX_OBJECT_PEER_CLOSED,
                                        weak_ptr_factory_.GetWeakPtr(), endpoint_id, is_import);

  if (const zx_status_t status = waiter->Begin(dispatcher); status != ZX_OK) {
    FX_LOGS(WARNING) << "Failed to begin peer_death_waiter: " << zx_status_get_string(status);
    return nullptr;
  }

  return waiter;
}

zx::handle ObjectLinkerBase::ReleaseToken(zx_koid_t endpoint_id, bool is_import) {
  auto& endpoints = is_import ? imports_ : exports_;
  auto& peer_endpoints = is_import ? exports_ : imports_;
  auto access = GetScopedAccess();

  // If the endpoint was resolved, it will still be invalidated, but the peer endpoint must be
  // unresolved first if it exists.
  auto endpoint_iter = endpoints.find(endpoint_id);
  FX_DCHECK(endpoint_iter != endpoints.end());

  zx_koid_t peer_endpoint_id = endpoint_iter->second.peer_endpoint_id;
  auto peer_endpoint_iter = peer_endpoints.find(peer_endpoint_id);
  if (peer_endpoint_iter == peer_endpoints.end()) {
    return std::move(endpoint_iter->second.token);
  }

  // Both tokens must remain open before notifying `peer_endpoint` and replacing its waiter:
  // - `endpoint_iter->second.token` keeps `peer_endpoint.token` from receiving `PEER_CLOSED` and
  //   dispatching `peer_endpoint.peer_death_waiter` concurrently on `peer_endpoint.dispatcher`
  //   before `peer_endpoint.CancelPeerDeathWaiterLocked()` cancels and re-arms it.
  // - `peer_endpoint.token` is needed to re-arm `peer_endpoint.peer_death_waiter` and keeps
  //   `endpoint_iter->second.token` from receiving `PEER_CLOSED` before `Link::ReleaseToken()`
  //   destroys the acting endpoint.
  auto& peer_endpoint = peer_endpoint_iter->second;
  FX_CHECK(endpoint_iter->second.token.is_valid())
      << "ReleaseToken() called with an already-closed acting token before re-arming peer waiter.";
  FX_CHECK(peer_endpoint.token.is_valid())
      << "ReleaseToken() called with an already-closed peer token before re-arming peer waiter.";

  // Signal that the link is now unresolved, then re-create the peer death waiter.
  if (peer_endpoint.link) {
    peer_endpoint.link->LinkUnresolvedLocked();
  }

  peer_endpoint.CancelPeerDeathWaiterLocked();
  peer_endpoint.peer_death_waiter = WaitForPeerDeath(
      peer_endpoint.dispatcher, peer_endpoint.token.get(), peer_endpoint_id, !is_import);
  peer_endpoint.is_unresolved = true;

  return std::move(endpoint_iter->second.token);
}

}  // namespace utils
