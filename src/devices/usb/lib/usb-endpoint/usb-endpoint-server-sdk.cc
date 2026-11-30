// Copyright 2024 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include <lib/async/dispatcher.h>
#include <lib/dma-buffer/phys-iter.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/status.h>

#include <algorithm>
#include <atomic>
#include <memory>
#include <mutex>
#include <new>
#include <optional>
#include <ranges>
#include <utility>
#include <vector>

#include <usb/sdk/request-fidl.h>

#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/sdk/usb-endpoint-server.h"
#include "usb-endpoint/internal/vmo-validation.h"

namespace usb {
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

static const size_t kPageSize = zx_system_get_page_size();

class EndpointServer::BindingProxy final : public fidl::Server<fendpoint::Endpoint> {
 public:
  explicit BindingProxy(EndpointServer* server) : server_(server) {}

  // Permanently disables both FIDL request forwarding and OnUnbound() callback invocation.
  void Invalidate(zx_status_t close_epitaph) {
    RejectRequests(close_epitaph);
    active_->store(false, std::memory_order_release);
  }

  // Stops forwarding FIDL requests to |server_| while keeping active_ true so OnUnbound() still
  // runs when a displaced legacy Connect() binding closes.
  void RejectRequests(zx_status_t close_epitaph) {
    close_epitaph_.store(close_epitaph, std::memory_order_relaxed);
    requests_allowed_.store(false, std::memory_order_release);
  }

  bool IsActive() const { return active_->load(std::memory_order_acquire); }
  const std::shared_ptr<std::atomic<bool>>& active_token() const { return active_; }

  void GetInfo(GetInfoCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    server_->GetInfo(completer);
  }

  void GetAlignmentInfo(GetAlignmentInfoCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    server_->GetAlignmentInfo(completer);
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    server_->RegisterVmos(request, completer);
  }

  void UnregisterVmos(UnregisterVmosRequest& request,
                      UnregisterVmosCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    server_->UnregisterVmos(request, completer);
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    usb::internal::ScopedOrigin origin_scope(active_);
    server_->QueueRequests(request, completer);
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    if (RejectIfInactive(completer)) {
      return;
    }
    server_->CancelAll(completer);
  }

 private:
  template <typename Completer>
  bool RejectIfInactive(Completer& completer) {
    if (!requests_allowed_.load(std::memory_order_acquire)) {
      completer.Close(close_epitaph_.load(std::memory_order_relaxed));
      return true;
    }
    return false;
  }

  EndpointServer* const server_;
  std::shared_ptr<std::atomic<bool>> active_ = std::make_shared<std::atomic<bool>>(true);
  std::atomic<bool> requests_allowed_{true};
  std::atomic<zx_status_t> close_epitaph_{ZX_ERR_CANCELED};
};

// Tracks whether the current thread is inside a BindServer-dispatched virtual OnUnbound() call so
// EndpointServer::OnUnbound() avoids wiping a replacement binding installed during unbind, or
// letting a displaced legacy binding drain a newer binding's state.
class EndpointServer::ScopedUnbinding {
 public:
  ScopedUnbinding(const EndpointServer* server, bool is_legacy)
      : entry_{.server = server, .is_legacy = is_legacy, .prev = current_} {
    current_ = &entry_;
  }
  ~ScopedUnbinding() { current_ = entry_.prev; }

  ScopedUnbinding(const ScopedUnbinding&) = delete;
  ScopedUnbinding& operator=(const ScopedUnbinding&) = delete;

  static bool IsActiveFor(const EndpointServer* server) { return FindEntry(server) != nullptr; }

  static bool IsLegacyFor(const EndpointServer* server) {
    const Entry* entry = FindEntry(server);
    return entry != nullptr && entry->is_legacy;
  }

 private:
  struct Entry {
    const EndpointServer* server;
    bool is_legacy;
    Entry* prev;
  };

  static const Entry* FindEntry(const EndpointServer* server) {
    for (const Entry* cur = current_; cur != nullptr; cur = cur->prev) {
      if (cur->server == server) {
        return cur;
      }
    }
    return nullptr;
  }

  Entry entry_;
  static inline thread_local Entry* current_ = nullptr;
};

zx::result<std::vector<dma_buffer::PhysIter>> EndpointServer::get_iter(RequestVariant& req,
                                                                       size_t max_length) const {
  std::vector<dma_buffer::PhysIter> iters;
  auto& fidl_request = std::get<usb::FidlRequest>(req);
  size_t i = 0;
  std::scoped_lock lock(lock_);
  if (!IsOriginActiveLocked(fidl_request.origin_active())) {
    return zx::error(ZX_ERR_CANCELED);
  }
  TagRequestLocked(fidl_request);
  if (!fidl_request->data().has_value()) {
    return zx::ok(std::move(iters));
  }
  if (sg_support_ == ScatterGatherSupport::kUnsupported && fidl_request->data()->size() > 1) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  for (const auto& d : *fidl_request->data()) {
    if (!d.buffer().has_value() || !d.size().has_value() || *d.size() == 0) {
      return zx::error(ZX_ERR_INVALID_ARGS);
    }
    switch (d.buffer()->Which()) {
      case fuchsia_hardware_usb_request::Buffer::Tag::kVmoId: {
        if (!d.buffer()->vmo_id().has_value()) {
          return zx::error(ZX_ERR_INVALID_ARGS);
        }
        auto it = registered_vmos_.find(d.buffer()->vmo_id().value());
        if (it == registered_vmos_.end()) {
          return zx::error(ZX_ERR_NOT_FOUND);
        }
        const auto& registered_vmo = it->second;
        const zx_off_t vmo_offset = d.offset().value_or(0);
        const uint64_t req_size = *d.size();
        if (vmo_offset >= registered_vmo->size || req_size > registered_vmo->size - vmo_offset) {
          return zx::error(ZX_ERR_OUT_OF_RANGE);
        }
        const size_t page_idx = vmo_offset / kPageSize;
        const size_t remaining_count = registered_vmo->phys_count - page_idx;
        const zx_off_t sub_offset = vmo_offset & (kPageSize - 1);
        auto iter = dma_buffer::PhysIter{registered_vmo->phys_list.get() + page_idx,
                                         remaining_count,
                                         kPageSize,
                                         sub_offset,
                                         req_size,
                                         max_length,
                                         /*merge=*/true};
        if (sg_support_ == ScatterGatherSupport::kUnsupported && req_size > 0) {
          auto it_p = iter.begin();
          if (it_p == iter.end() || (*it_p).second < req_size) {
            return zx::error(ZX_ERR_NOT_SUPPORTED);
          }
        }
        fidl_request.add_shared_vmo_context(
            d.buffer()->vmo_id().value(), registered_vmo,
            usb::MappedVmo{.addr = registered_vmo->virt_addr, .size = registered_vmo->size});
        iters.push_back(iter);
        break;
      }
      case fuchsia_hardware_usb_request::Buffer::Tag::kData: {
        zx::result iter = fidl_request.phys_iter(i, max_length);
        if (iter.is_error()) {
          return iter.take_error();
        }
        if (sg_support_ == ScatterGatherSupport::kUnsupported && *d.size() > 0) {
          auto it_p = iter->begin();
          if (it_p == iter->end() || (*it_p).second < *d.size()) {
            return zx::error(ZX_ERR_NOT_SUPPORTED);
          }
        }
        iters.push_back(*std::move(iter));
        break;
      }
      default:
        fdf::error("Not supported buffer type");
        return zx::error(ZX_ERR_NOT_SUPPORTED);
    }
    i++;
  }
  return zx::success(std::move(iters));
}

// NOLINTNEXTLINE(readability-convert-member-functions-to-static)
zx::result<std::optional<usb::MappedVmo>> EndpointServer::GetMapped(
    const fuchsia_hardware_usb_request::Buffer& buffer) const {
  std::scoped_lock lock(lock_);
  if (buffer.data().has_value()) {
    return zx::ok(std::nullopt);
  }
  if (buffer.vmo_id().has_value()) {
    auto it = registered_vmos_.find(buffer.vmo_id().value());
    if (it != registered_vmos_.end() && it->second->virt_addr != 0) {
      return zx::ok(usb::MappedVmo{it->second->virt_addr, it->second->size});
    }

    for (const auto& [id, vmo] : deferred_unpin_vmos_ | std::views::reverse) {
      if (id == buffer.vmo_id().value() && vmo->virt_addr != 0) {
        return zx::ok(usb::MappedVmo{.addr = vmo->virt_addr, .size = vmo->size});
      }
    }

    PruneExpiredInFlightVmosLocked();
    for (const auto& [id, weak_vmo] : unregistered_in_flight_vmos_ | std::views::reverse) {
      if (id == buffer.vmo_id().value()) {
        if (auto locked = weak_vmo.lock()) {
          if (locked->virt_addr != 0) {
            return zx::ok(usb::MappedVmo{.addr = locked->virt_addr, .size = locked->size});
          }
        }
      }
    }
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  return zx::error(ZX_ERR_NOT_SUPPORTED);
}

void EndpointServer::PruneExpiredInFlightVmosLocked() const {
  std::erase_if(unregistered_in_flight_vmos_,
                [](const auto& entry) { return entry.second.expired(); });
}

std::map<frequest::VmoId, std::shared_ptr<EndpointServer::RegisteredVmo>>
EndpointServer::TakeRegisteredVmosLocked() {
  PruneExpiredInFlightVmosLocked();
  for (const auto& [id, vmo] : registered_vmos_) {
    ZX_DEBUG_ASSERT(total_pinned_bytes_ >= vmo->pinned_size);
    total_pinned_bytes_ -= vmo->pinned_size;
    if (vmo.use_count() > 1) {
      unregistered_in_flight_vmos_.emplace_back(id, vmo);
    }
  }
  return std::exchange(registered_vmos_, {});
}

void EndpointServer::RetireActiveBindingLocked() {
  binding_replaced_ = true;
  binding_ref_.reset();
  if (active_proxy_) {
    active_proxy_->Invalidate(ZX_ERR_PEER_CLOSED);
  }
  active_proxy_.reset();
}

std::vector<fidl::ServerBindingRef<fendpoint::Endpoint>> EndpointServer::TakeAllBindingsLocked(
    zx_status_t close_epitaph) {
  if (binding_ref_.has_value() || !legacy_bindings_.empty()) {
    binding_replaced_ = true;
  }
  std::vector<fidl::ServerBindingRef<fendpoint::Endpoint>> bindings;
  if (binding_ref_.has_value()) {
    bindings.push_back(std::move(*binding_ref_));
    binding_ref_.reset();
  }
  if (active_proxy_) {
    active_proxy_->Invalidate(close_epitaph);
    active_proxy_.reset();
  }
  auto legacy_bindings = std::exchange(legacy_bindings_, {});
  for (auto& legacy : legacy_bindings) {
    if (legacy.proxy) {
      legacy.proxy->Invalidate(close_epitaph);
    }
    bindings.push_back(std::move(legacy.binding_ref));
  }
  return bindings;
}

void EndpointServer::BindServerLocked(async_dispatcher_t* dispatcher,
                                      fidl::ServerEnd<fendpoint::Endpoint> server_end) {
  auto proxy = std::make_shared<BindingProxy>(this);
  active_proxy_ = proxy;
  binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server_end), std::move(proxy),
                                        [this](BindingProxy* binding_proxy, fidl::UnbindInfo info,
                                               fidl::ServerEnd<fendpoint::Endpoint> se) {
                                          // Check proxy liveness via atomic load before touching
                                          // |this|; if invalidated by Disconnect() or
                                          // ~EndpointServer(), |this| may already be destroyed.
                                          if (!binding_proxy->IsActive()) {
                                            return;
                                          }
                                          std::optional<LegacyBinding> retired_legacy;
                                          bool is_legacy = false;
                                          {
                                            std::scoped_lock lock(lock_);
                                            if (!binding_proxy->IsActive()) {
                                              return;
                                            }
                                            if (active_proxy_.get() == binding_proxy) {
                                              RetireActiveBindingLocked();
                                            } else {
                                              is_legacy = true;
                                              binding_proxy->Invalidate(ZX_ERR_PEER_CLOSED);
                                              for (auto it = legacy_bindings_.begin();
                                                   it != legacy_bindings_.end(); ++it) {
                                                if (it->proxy.get() == binding_proxy) {
                                                  retired_legacy.emplace(std::move(*it));
                                                  legacy_bindings_.erase(it);
                                                  break;
                                                }
                                              }
                                            }
                                          }
                                          retired_legacy.reset();
                                          ScopedUnbinding unbinding_scope(this, is_legacy);
                                          OnUnbound(info, std::move(se));
                                        }));
}

uint64_t EndpointServer::GetTotalPinnedBytes() const {
  std::scoped_lock lock(lock_);
  return GetTotalPinnedBytesLocked();
}

uint64_t EndpointServer::GetTotalPinnedBytesLocked() const {
  uint64_t total = total_pinned_bytes_;
  auto it = unregistered_in_flight_vmos_.begin();
  while (it != unregistered_in_flight_vmos_.end()) {
    if (auto locked = it->second.lock()) {
      total += locked->pinned_size;
      ++it;
    } else {
      it = unregistered_in_flight_vmos_.erase(it);
    }
  }
  return total;
}

void EndpointServer::RecordInFlightVmosLocked() {
  PruneExpiredInFlightVmosLocked();
  for (const auto& [id, vmo] : registered_vmos_) {
    if (vmo.use_count() > 1) {
      unregistered_in_flight_vmos_.emplace_back(id, vmo);
    }
  }
  for (const auto& [id, vmo] : deferred_unpin_vmos_) {
    if (vmo.use_count() > 1) {
      unregistered_in_flight_vmos_.emplace_back(id, vmo);
    }
  }
}

void EndpointServer::QuarantineRegisteredVmosLocked() {
  for (auto& [id, vmo] : registered_vmos_) {
    deferred_unpin_vmos_.emplace_back(id, std::move(vmo));
  }
  registered_vmos_.clear();
}

void EndpointServer::Connect(async_dispatcher_t* dispatcher,
                             fidl::ServerEnd<fendpoint::Endpoint> server_end) {
  std::map<frequest::VmoId, std::shared_ptr<RegisteredVmo>> old_vmos;
  {
    std::scoped_lock lock(lock_);
    completions_.clear();
    if (binding_ref_.has_value()) {
      ZX_DEBUG_ASSERT(active_proxy_ != nullptr);
      fdf::warn("EndpointServer ep(0x{:02x}) Connect() called with an active binding", ep_addr_);
      binding_replaced_ = true;
      active_proxy_->RejectRequests(ZX_ERR_PEER_CLOSED);
      legacy_bindings_.push_back(LegacyBinding{
          .proxy = std::move(active_proxy_),
          .binding_ref = std::move(*binding_ref_),
      });
      binding_ref_.reset();
    } else {
      ZX_DEBUG_ASSERT(active_proxy_ == nullptr);
    }
    old_vmos = TakeRegisteredVmosLocked();
    BindServerLocked(dispatcher, std::move(server_end));
  }
}

zx_status_t EndpointServer::TryConnect(async_dispatcher_t* dispatcher,
                                       fidl::ServerEnd<fendpoint::Endpoint> server_end) {
  if (!server_end.is_valid()) {
    return ZX_ERR_INVALID_ARGS;
  }
  std::vector<fendpoint::Completion> stale_completions;
  {
    std::scoped_lock lock(lock_);
    if (binding_ref_.has_value()) {
      return ZX_ERR_ALREADY_BOUND;
    }
    stale_completions = std::exchange(completions_, {});
    QuarantineRegisteredVmosLocked();
    BindServerLocked(dispatcher, std::move(server_end));
  }
  return ZX_OK;
}

void EndpointServer::Disconnect(zx_status_t close_epitaph) {
  std::vector<fidl::ServerBindingRef<fendpoint::Endpoint>> old_bindings;
  std::vector<fendpoint::Completion> stale_completions;
  {
    std::scoped_lock lock(lock_);
    old_bindings = TakeAllBindingsLocked(close_epitaph);
    stale_completions = std::exchange(completions_, {});
    QuarantineRegisteredVmosLocked();
  }
  for (auto& binding : old_bindings) {
    binding.Close(close_epitaph);
  }
}

void EndpointServer::UnpinDeferredVmos() {
  std::vector<std::pair<frequest::VmoId, std::shared_ptr<RegisteredVmo>>> deferred_vmos;
  {
    std::scoped_lock lock(lock_);
    PruneExpiredInFlightVmosLocked();
    for (const auto& [id, vmo] : deferred_unpin_vmos_) {
      ZX_DEBUG_ASSERT(total_pinned_bytes_ >= vmo->pinned_size);
      total_pinned_bytes_ -= vmo->pinned_size;
      if (vmo.use_count() > 1) {
        unregistered_in_flight_vmos_.emplace_back(id, vmo);
      }
    }
    deferred_vmos.swap(deferred_unpin_vmos_);
  }
  deferred_vmos.clear();
}

namespace {
// Maximum number of completions sent in a single FIDL event to avoid exceeding channel message
// size limits and reduce serialization latency.
constexpr size_t kMaxBatchSize = fendpoint::kMaxCompletionsPerEvent;

template <typename Target>
void SendCompletionsBatch(const Target& target, std::vector<fendpoint::Completion> completions) {
  if (completions.empty()) {
    return;
  }

  // Fast path: send directly without vector chunking allocations if within limit.
  if (completions.size() <= kMaxBatchSize) {
    auto status = fidl::SendEvent(target)->OnCompletion(std::move(completions));
    if (status.is_error()) {
      fdf::error("Error sending event: {}", status.error_value().status_string());
    }
    return;
  }

  auto iter = completions.begin();
  while (iter != completions.end()) {
    size_t chunk_size =
        std::min(static_cast<size_t>(std::distance(iter, completions.end())), kMaxBatchSize);
    std::vector<fendpoint::Completion> chunk(std::make_move_iterator(iter),
                                             std::make_move_iterator(iter + chunk_size));
    iter += chunk_size;

    auto status = fidl::SendEvent(target)->OnCompletion(std::move(chunk));
    if (status.is_error()) {
      fdf::error("Error sending event: {}", status.error_value().status_string());
      break;
    }
  }
}
}  // namespace

void EndpointServer::OnUnbound(fidl::UnbindInfo info,
                               fidl::ServerEnd<fendpoint::Endpoint> server_end) {
  if (ScopedUnbinding::IsLegacyFor(this)) {
    return;
  }
  const bool is_unbinding = ScopedUnbinding::IsActiveFor(this);
  const bool unpin_vmos = !HasPendingRequests();
  std::vector<fendpoint::Completion> completions;
  std::map<frequest::VmoId, std::shared_ptr<RegisteredVmo>> registered_vmos;
  std::vector<std::pair<frequest::VmoId, std::shared_ptr<RegisteredVmo>>> deferred_vmos;
  {
    std::scoped_lock lock(lock_);
    if (is_unbinding && (active_proxy_ != nullptr || binding_ref_.has_value())) {
      return;
    }
    completions = std::exchange(completions_, {});
    if (unpin_vmos) {
      RecordInFlightVmosLocked();
      registered_vmos.swap(registered_vmos_);
      deferred_vmos.swap(deferred_unpin_vmos_);
      total_pinned_bytes_ = 0;
    } else {
      QuarantineRegisteredVmosLocked();
    }
    RetireActiveBindingLocked();
  }

  SendCompletionsBatch(server_end, std::move(completions));

  registered_vmos.clear();
  deferred_vmos.clear();

  if (info.is_user_initiated()) {
    return;
  }

  if (info.is_peer_closed()) {
    fdf::info(
        "EndpointServer ep(0x{:x}) fuchsia.hardware.usb.endpoint.Endpoint client disconnected",
        ep_addr_);
  } else {
    fdf::error("Server error: {}", info.ToError().status_string());
  }
}

void EndpointServer::RegisterVmos(RegisterVmosRequest& request,
                                  RegisterVmosCompleter::Sync& completer) {
  std::vector<fendpoint::VmoHandle> vmos;
  static_assert(kMaxRegisteredVmoSize == usb::internal::kDefaultMaxRegisteredVmoSize);
  const size_t max_addrs = usb::internal::MaxBtiPinAddrs(kPageSize);
  const uint64_t max_pin_size = usb::internal::MaxPinnableVmoSize(kPageSize, kMaxRegisteredVmoSize);
  {
    std::lock_guard<std::mutex> lock(lock_);
    for (auto& info : request.vmo_ids()) {
      const auto& opt_id = info.id();
      if (!opt_id.has_value()) {
        fdf::error("VmoInfo missing required id");
        continue;
      }
      auto id = *opt_id;

      if (registered_vmos_.size() >= kMaxRegisteredVmos) {
        fdf::error("VMO ID {} exceeds maximum registered VMO count ({})", id, kMaxRegisteredVmos);
        continue;
      }

      if (registered_vmos_.contains(id)) {
        fdf::error("VMO ID {} already registered", id);
        continue;
      }

      auto validated = usb::internal::ValidateRegisterVmoInfo(info, max_pin_size);
      if (!validated.is_ok()) {
        switch (validated.error) {
          case usb::internal::VmoInfoError::kMissingOrBothSizeAndVmo:
            fdf::error("VmoInfo ID {} must specify exactly one of size or vmo", id);
            break;
          case usb::internal::VmoInfoError::kInvalidHandle:
            fdf::error("Invalid VMO handle for VMO ID {}", id);
            break;
          case usb::internal::VmoInfoError::kGetInfoFailed:
            fdf::error("vmo.get_info(ZX_INFO_VMO) failed for VMO ID {}: {}", id,
                       zx_status_get_string(validated.get_info_status));
            break;
          case usb::internal::VmoInfoError::kInvalidSuppliedVmoProperties:
            fdf::error(
                "Invalid supplied VMO (size={}, flags=0x{:x}, cache_policy={}, rights=0x{:x}) "
                "for ID {}",
                validated.vmo_info.size_bytes, validated.vmo_info.flags,
                validated.vmo_info.cache_policy, validated.vmo_info.handle_rights, id);
            break;
          case usb::internal::VmoInfoError::kInvalidSize:
            fdf::error("Invalid VMO size {} (max={}) for VMO ID {}", validated.size, max_pin_size,
                       id);
            break;
          case usb::internal::VmoInfoError::kNone:
            break;
        }
        continue;
      }

      zx::vmo vmo = std::move(validated.vmo);
      const bool client_supplied = vmo.is_valid();
      const uint64_t size = validated.size;

      zx_handle_t pmt = ZX_HANDLE_INVALID;
      const size_t pin_size = USB_ROUNDUP(size, kPageSize);
      const size_t num_addrs = pin_size / kPageSize;
      ZX_DEBUG_ASSERT(num_addrs > 0 && num_addrs <= max_addrs);
      const uint64_t pinned_size = static_cast<uint64_t>(num_addrs) * kPageSize;
      const uint64_t current_pinned = GetTotalPinnedBytesLocked();
      if (pinned_size > kMaxTotalPinnedBytes ||
          current_pinned > kMaxTotalPinnedBytes - pinned_size) {
        fdf::error("VMO ID {} size {} (num_addrs={}) exceeds quota ({})", id, size, num_addrs,
                   kMaxTotalPinnedBytes);
        continue;
      }

      if (!client_supplied) {
        auto status = zx::vmo::create(size, 0, &vmo);
        if (status != ZX_OK) {
          fdf::error("Failed to create registered VMO: {}", zx_status_get_string(status));
          continue;
        }
      }

      std::unique_ptr<zx_paddr_t[]> paddrs{new (std::nothrow) zx_paddr_t[num_addrs]};
      if (!paddrs) {
        fdf::error("Failed to allocate {} paddrs for VMO ID {}", num_addrs, id);
        continue;
      }
      zx_status_t status = zx_bti_pin(bti_.get(), ZX_BTI_PERM_READ | ZX_BTI_PERM_WRITE, vmo.get(),
                                      0, pin_size, paddrs.get(), num_addrs, &pmt);
      if (status != ZX_OK) {
        fdf::error("zx_bti_pin(): {}", zx_status_get_string(status));
        continue;
      }

      if (client_supplied) {
        uint32_t post_pin_cache_policy = 0;
        status = usb::internal::VerifyPinnedVmoCached(vmo, &post_pin_cache_policy);
        if (status != ZX_OK) {
          fdf::error("Supplied VMO ID {} cache policy changed before pin (cache_policy={}): {}", id,
                     post_pin_cache_policy, zx_status_get_string(status));
          zx_pmt_unpin(pmt);
          continue;
        }
      }

      zx_vaddr_t virt_addr = 0;
      const size_t map_size = pin_size;
      if (map_size > 0) {
        status = zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, map_size,
                                            &virt_addr);
        if (status != ZX_OK) {
          fdf::error("zx::vmar::map(): {}", zx_status_get_string(status));
          zx_pmt_unpin(pmt);
          continue;
        }
      }

      // Save
      vmos.emplace_back(std::move(fendpoint::VmoHandle().id(id).vmo(std::move(vmo))));
      total_pinned_bytes_ += pinned_size;
      registered_vmos_.emplace(
          id, std::make_shared<RegisteredVmo>(pmt, std::move(paddrs), num_addrs, size, virt_addr,
                                              map_size, pinned_size));
    }
  }

  completer.Reply({std::move(vmos)});
}

EndpointServer::RegisteredVmo::~RegisteredVmo() {
  if (virt_addr != 0 && mapped_size != 0) {
    zx_status_t status = zx::vmar::root_self()->unmap(virt_addr, mapped_size);
    ZX_DEBUG_ASSERT(status == ZX_OK);
  }
  if (pmt != ZX_HANDLE_INVALID) {
    zx_status_t status = zx_pmt_unpin(pmt);
    ZX_DEBUG_ASSERT(status == ZX_OK);
  }
}

void EndpointServer::UnregisterVmos(UnregisterVmosRequest& request,
                                    UnregisterVmosCompleter::Sync& completer) {
  std::vector<zx_status_t> errors;
  std::vector<uint64_t> failed_vmo_ids;
  const bool defer_unpin = HasPendingRequests();

  std::vector<std::shared_ptr<RegisteredVmo>> vmos_to_unmap;
  {
    std::scoped_lock lock(lock_);
    PruneExpiredInFlightVmosLocked();
    for (const auto& id : request.vmo_ids()) {
      auto node = registered_vmos_.extract(id);
      if (node.empty()) {
        failed_vmo_ids.emplace_back(id);
        errors.emplace_back(ZX_ERR_NOT_FOUND);
        continue;
      }
      if (defer_unpin) {
        deferred_unpin_vmos_.emplace_back(id, std::move(node.mapped()));
      } else {
        ZX_DEBUG_ASSERT(total_pinned_bytes_ >= node.mapped()->pinned_size);
        total_pinned_bytes_ -= node.mapped()->pinned_size;
        if (node.mapped().use_count() > 1) {
          unregistered_in_flight_vmos_.emplace_back(id, node.mapped());
        }
        vmos_to_unmap.push_back(std::move(node.mapped()));
      }
    }
  }
  vmos_to_unmap.clear();
  completer.Reply({std::move(failed_vmo_ids), std::move(errors)});
}

void EndpointServer::RequestComplete(zx_status_t status, size_t actual, RequestVariant request,
                                     bool send_now) {
  auto& req = std::get<usb::FidlRequest>(request);

  const bool defer_completion = req->defer_completion().value_or(false);
  auto origin_active = req.origin_active();
  auto fidl_req = req.take_request();

  {
    std::scoped_lock lock(lock_);
    if (!binding_ref_ || !IsOriginActiveLocked(origin_active)) {
      return;
    }
    completions_.emplace_back(std::move(
        fendpoint::Completion().request(std::move(fidl_req)).status(status).transfer_size(actual)));
    if ((defer_completion && status == ZX_OK) || !send_now) {
      return;
    }
  }

  SendCompletions();
}

bool EndpointServer::IsOriginActiveLocked(
    const std::shared_ptr<const std::atomic<bool>>& origin_active) const {
  if (!origin_active) {
    if (!binding_replaced_) {
      return true;
    }
    const auto& scoped_origin = usb::internal::ScopedOrigin::Current();
    return scoped_origin && active_proxy_ &&
           scoped_origin.get() == active_proxy_->active_token().get();
  }
  return origin_active->load(std::memory_order_acquire) && active_proxy_ &&
         origin_active.get() == active_proxy_->active_token().get();
}

void EndpointServer::TagRequest(usb::FidlRequest& request) const {
  std::scoped_lock lock(lock_);
  TagRequestLocked(request);
}

void EndpointServer::TagRequestLocked(usb::FidlRequest& request) const {
  if (!request.origin_active() && active_proxy_ && IsOriginActiveLocked(nullptr)) {
    request.set_origin_active(active_proxy_->active_token());
  }
}

void EndpointServer::SendCompletions() {
  std::vector<fendpoint::Completion> completions;
  std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> binding;
  {
    std::scoped_lock lock(lock_);
    if (!binding_ref_ || completions_.empty()) {
      return;
    }
    completions.swap(completions_);
    binding = *binding_ref_;
  }

  SendCompletionsBatch(*binding, std::move(completions));
}

std::vector<EndpointServer::VmoInfo> EndpointServer::GetRegisteredVmosInfo() const {
  std::scoped_lock lock(lock_);
  std::vector<VmoInfo> info;
  for (const auto& [id, vmo] : registered_vmos_) {
    info.push_back({id, vmo->size});
  }
  return info;
}

EndpointServer::~EndpointServer() {
  std::vector<fidl::ServerBindingRef<fendpoint::Endpoint>> bindings;
  std::map<frequest::VmoId, std::shared_ptr<RegisteredVmo>> vmos;
  std::vector<std::pair<frequest::VmoId, std::shared_ptr<RegisteredVmo>>> deferred_vmos;
  {
    std::scoped_lock lock(lock_);
    bindings = TakeAllBindingsLocked(ZX_ERR_PEER_CLOSED);
    completions_.clear();
    vmos = std::exchange(registered_vmos_, {});
    deferred_vmos = std::exchange(deferred_unpin_vmos_, {});
    total_pinned_bytes_ = 0;
  }
  for (auto& binding : bindings) {
    binding.Unbind();
  }
}

}  // namespace usb
