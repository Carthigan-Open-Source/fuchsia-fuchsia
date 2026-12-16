// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/usb-endpoint-client.h"

#include <lib/zx/vmar.h>

#include <algorithm>
#include <mutex>
#include <tuple>

namespace usb::internal {

// MappedVmoEntry owns the VMAR mapping of a registered VMO and unmaps it when the last reference is
// dropped. References are held by |vmo_mapped_addrs_| and by every usb::MappedVmo returned from
// get_mapped(), so a copy or cache operation that resolved the mapping keeps it alive even if the
// VMO is concurrently removed from |vmo_mapped_addrs_| or this client is destroyed.
struct EndpointClientBase::MappedVmoEntry {
  MappedVmoEntry(zx_vaddr_t addr, size_t size) : addr(addr), size(size) {}
  ~MappedVmoEntry() {
    zx_status_t status = zx::vmar::root_self()->unmap(addr, size);
    if (status != ZX_OK) {
      FDF_LOG(ERROR, "Failed to unmap VMO: %s", zx_status_get_string(status));
    }
  }
  MappedVmoEntry(const MappedVmoEntry&) = delete;
  MappedVmoEntry& operator=(const MappedVmoEntry&) = delete;

  const zx_vaddr_t addr;
  const size_t size;
};

EndpointClientBase::~EndpointClientBase() {
  zx_status_t unmap_status = ZX_OK;
  std::vector<uint64_t> vmo_ids;
  std::vector<std::shared_ptr<MappedVmoEntry>> dropped_mappings;
  std::map<uint64_t, std::shared_ptr<MappedVmoEntry>> vmo_mapped_addrs;
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client;
  {
    std::scoped_lock lock(mutex_);
    // Note that VMOs should be unpinned when returned from drivers!
    std::tie(vmo_ids, dropped_mappings) = DrainFreeRequestsLocked(&unmap_status);
    if (!teardown_initiated_ && client_.is_valid()) {
      client = client_.Clone();
    }

    // Unmap all remaining buffers. These entries should only exist due to outstanding
    // usb requests that we will no longer need to access after this endpoint client is
    // destructed anyways.
    vmo_mapped_addrs = std::move(vmo_mapped_addrs_);
  }
  // Drop the map's references and unregister VMOs outside |mutex_|. A mapping still held by a
  // usb::MappedVmo (for example by a concurrent FidlRequest copy) is unmapped when that last owner
  // releases it.
  dropped_mappings.clear();
  vmo_mapped_addrs.clear();
  if (unmap_status != ZX_OK) {
    FDF_LOG(ERROR, "Could not unmap free requests during destruction: %s",
            zx_status_get_string(unmap_status));
  }
  zx_status_t status = UnregisterVmosSync(client, vmo_ids);
  if (status != ZX_OK && status != ZX_ERR_PEER_CLOSED && status != ZX_ERR_CANCELED) {
    FDF_LOG(ERROR, "Could not unregister requests during destruction: %s",
            zx_status_get_string(status));
  }
}

zx_status_t EndpointClientBase::Unmap(const fuchsia_hardware_usb_request::BufferRegion& buffer) {
  if (!buffer.vmo_id().has_value()) {
    return ZX_ERR_INVALID_ARGS;
  }

  // Dropping the map's reference unmaps the VMO now, unless a usb::MappedVmo returned by
  // get_mapped() is still alive, in which case its last owner unmaps it.
  vmo_mapped_addrs_.erase(*buffer.vmo_id());
  return ZX_OK;
}

size_t EndpointClientBase::AddRequests(size_t req_count, size_t size) {
  return RegisterVmos(req_count, size);
}

zx_status_t EndpointClientBase::DeleteFreeRequests() {
  zx_status_t unmap_status = ZX_OK;
  std::vector<uint64_t> vmo_ids;
  std::vector<std::shared_ptr<MappedVmoEntry>> dropped_mappings;
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client;
  {
    std::scoped_lock lock(mutex_);
    std::tie(vmo_ids, dropped_mappings) = DrainFreeRequestsLocked(&unmap_status);
    if (!teardown_initiated_ && client_.is_valid()) {
      client = client_.Clone();
    }
  }
  dropped_mappings.clear();
  zx_status_t unregister_status = UnregisterVmosSync(client, vmo_ids);
  return unregister_status != ZX_OK ? unregister_status : unmap_status;
}

fidl::OneWayStatus EndpointClientBase::QueueRequests(
    fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> requests) {
  if (requests.empty()) {
    return fidl::OneWayStatus(fidl::Status::Ok());
  }
  ZX_DEBUG_ASSERT(GetInFlightCount() >= requests.size());
  fidl::OneWayStatus status = client_.is_valid() ? client_.wire()->QueueRequests(requests)
                                                 : fidl::OneWayStatus(fidl::Status::Unbound());
  if (!status.ok()) {
    for (fuchsia_hardware_usb_request::wire::Request& req : requests) {
      PutRequest(usb::FidlRequest(fidl::ToNatural(req)));
    }
  }
  return status;
}

fidl::OneWayStatus EndpointClientBase::QueueRequests(std::span<usb::FidlRequest> requests) {
  if (requests.empty()) {
    return fidl::OneWayStatus(fidl::Status::Ok());
  }
  ZX_DEBUG_ASSERT(GetInFlightCount() >= requests.size());
  if (!client_.is_valid()) {
    for (usb::FidlRequest& req : requests) {
      PutRequest(std::move(req));
    }
    return fidl::OneWayStatus(fidl::Status::Unbound());
  }
  fidl::Arena<2048> arena;
  fidl::VectorView<fuchsia_hardware_usb_request::wire::Request> wire_reqs(arena, requests.size());
  for (size_t i = 0; i < requests.size(); ++i) {
    wire_reqs[i] = fidl::ToWire(arena, requests[i].take_request());
  }
  return QueueRequests(wire_reqs);
}

zx_status_t EndpointClientBase::DeleteRequest(usb::FidlRequest&& request) {
  zx_status_t ret_status = ZX_OK;
  std::vector<uint64_t> vmo_ids;
  for (auto& d : *request->data()) {
    auto status = Unmap(d);
    if (status != ZX_OK) {
      FDF_LOG(ERROR, "Could not unmap buffer region %d", status);
      // Return the latest failed status value, but keep trying to unmap the rest of the buffer
      // regions
      ret_status = status;
    }

    if (d.vmo_id().has_value()) {
      vmo_ids.push_back(*d.vmo_id());
    }
  }

  zx_status_t unreg_status = teardown_initiated_ ? ZX_OK : UnregisterVmosSync(client_, vmo_ids);
  return unreg_status != ZX_OK ? unreg_status : ret_status;
}

std::pair<std::vector<uint64_t>, std::vector<std::shared_ptr<EndpointClientBase::MappedVmoEntry>>>
EndpointClientBase::DrainFreeRequestsLocked(zx_status_t* unmap_status) {
  zx_status_t ret_status = ZX_OK;
  std::vector<uint64_t> vmo_ids;
  std::vector<std::shared_ptr<MappedVmoEntry>> dropped_mappings;
  while (std::optional<usb::FidlRequest> req = free_reqs_.Remove()) {
    if (!(*req)->data().has_value()) {
      continue;
    }
    for (const fuchsia_hardware_usb_request::BufferRegion& d : *(*req)->data()) {
      if (!d.vmo_id().has_value()) {
        FDF_LOG(ERROR, "Could not unmap buffer region %d", ZX_ERR_INVALID_ARGS);
        ret_status = ZX_ERR_INVALID_ARGS;
        continue;
      }
      const uint64_t vmo_id = *d.vmo_id();
      vmo_ids.push_back(vmo_id);
      if (auto it = vmo_mapped_addrs_.find(vmo_id); it != vmo_mapped_addrs_.end()) {
        dropped_mappings.push_back(std::move(it->second));
        vmo_mapped_addrs_.erase(it);
      }
    }
  }
  if (unmap_status != nullptr) {
    *unmap_status = ret_status;
  }
  return {std::move(vmo_ids), std::move(dropped_mappings)};
}

zx_status_t EndpointClientBase::UnregisterVmosSync(
    const fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint>& client,
    std::span<const uint64_t> vmo_ids) {
  if (vmo_ids.empty() || !client.is_valid()) {
    return ZX_OK;
  }

  constexpr size_t kMaxBatch = fuchsia_hardware_usb_endpoint::kVmoVectorMax;
  zx_status_t ret_status = ZX_OK;
  for (size_t offset = 0; offset < vmo_ids.size(); offset += kMaxBatch) {
    const size_t count = std::min(kMaxBatch, vmo_ids.size() - offset);
    std::vector<uint64_t> batch(vmo_ids.begin() + static_cast<std::ptrdiff_t>(offset),
                                vmo_ids.begin() + static_cast<std::ptrdiff_t>(offset + count));
    fidl::WireResult result = client.wire_sync()->UnregisterVmos(
        fidl::VectorView<uint64_t>::FromExternal(batch.data(), batch.size()));
    if (!result.ok()) {
      if (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED) {
        FDF_LOG(DEBUG, "UnregisterVmos failed during disconnect/teardown: %s",
                result.FormatDescription().c_str());
      } else {
        FDF_LOG(ERROR, "Failed to unregister vmo %s", result.FormatDescription().c_str());
      }
      return result.status();
    }
    if (result->failed_vmo_ids.size() != result->errors.size()) {
      FDF_LOG(ERROR, "Inconsistent failed vmo ids and errors");
      return ZX_ERR_INTERNAL;
    }
    for (size_t i = 0; i < result->failed_vmo_ids.size(); i++) {
      zx_status_t status = result->errors.at(i);
      FDF_LOG(ERROR, "Failed to unregister vmo %lu: %s", result->failed_vmo_ids.at(i),
              zx_status_get_string(status));
      if (ret_status == ZX_OK) {
        ret_status = status;
      }
    }
  }
  return ret_status;
}

zx_status_t EndpointClientBase::UnmapFreeRequestsLocked() {
  zx_status_t ret_status = ZX_OK;
  while (std::optional<usb::FidlRequest> req = free_reqs_.Remove()) {
    for (fuchsia_hardware_usb_request::BufferRegion& d : *req.value()->data()) {
      zx_status_t status = Unmap(d);
      if (status != ZX_OK) {
        FDF_LOG(ERROR, "Could not unmap buffer region %d", status);
        // Return the latest failed status value, but keep trying to unmap the rest of the buffer
        // regions
        ret_status = status;
      }
    }
  }
  return ret_status;
}

zx_status_t EndpointClientBase::CloseBaseLocked() {
  zx_status_t ret_status = UnmapFreeRequestsLocked();
  ++binding_generation_;
  if (!teardown_initiated_ && client_.is_valid()) {
    teardown_initiated_ = true;
    client_.AsyncTeardown();
  }
  return ret_status;
}

fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> EndpointClientBase::BindClientLocked(
    fidl::ClientEnd<fuchsia_hardware_usb_endpoint::Endpoint> client_end,
    async_dispatcher_t* dispatcher,
    fidl::AsyncEventHandler<fuchsia_hardware_usb_endpoint::Endpoint>* event_handler,
    fidl::AnyTeardownObserver teardown_observer, bool drain_existing) {
  if (drain_existing || client_.is_valid()) {
    (void)UnmapFreeRequestsLocked();
  }
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> old_client = std::move(client_);
  if (!teardown_initiated_ && old_client.is_valid()) {
    old_client.AsyncTeardown();
  }
  teardown_initiated_ = false;
  ++binding_generation_;
  client_.Bind(std::move(client_end), dispatcher, event_handler, std::move(teardown_observer));
  return old_client;
}

size_t EndpointClientBase::RegisterVmos(size_t vmo_count, size_t vmo_size) {
  if (vmo_count == 0) {
    return 0;
  }
  fidl::SharedClient<fuchsia_hardware_usb_endpoint::Endpoint> client;
  uint64_t generation = 0;
  {
    std::scoped_lock lock(mutex_);
    if (teardown_initiated_ || !client_.is_valid()) {
      return 0;
    }
    generation = binding_generation_;
    client = client_.Clone();
  }

  constexpr size_t kMaxBatch = fuchsia_hardware_usb_endpoint::kVmoVectorMax;
  size_t total_actual = 0;
  for (size_t offset = 0; offset < vmo_count; offset += kMaxBatch) {
    if (offset > 0) {
      std::scoped_lock lock(mutex_);
      if (teardown_initiated_ || binding_generation_ != generation) {
        break;
      }
    }

    const size_t batch_count = std::min(kMaxBatch, vmo_count - offset);
    fidl::Arena arena;
    fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoInfo> vmo_info(arena, batch_count);
    for (size_t i = 0; i < batch_count; i++) {
      vmo_info.at(i) = fuchsia_hardware_usb_endpoint::wire::VmoInfo::Builder(arena)
                           .id(buffer_id_++)
                           .size(vmo_size)
                           .Build();
    }

    fidl::WireResult result = client.wire_sync()->RegisterVmos(vmo_info);
    if (!result.ok()) {
      if (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED) {
        FDF_LOG(DEBUG, "RegisterVmos failed during disconnect/teardown: %s",
                result.FormatDescription().c_str());
      } else {
        FDF_LOG(ERROR, "Failed to register VMOs %s", result.FormatDescription().c_str());
      }
      return total_actual;
    }

    fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoHandle>& vmos = result->vmos;
    for (const auto& vmo : vmos) {
      std::shared_ptr<MappedVmoEntry> entry;
      zx_vaddr_t mapped_addr;
      auto status = zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo.vmo(), 0,
                                               vmo_size, &mapped_addr);
      if (status != ZX_OK) {
        FDF_LOG(ERROR, "Failed to map the vmo: %d", status);
      } else {
        entry = std::make_shared<MappedVmoEntry>(mapped_addr, vmo_size);
      }
      // Record the mapping and publish the request together under |mutex()| only while the cloned
      // binding is still active, so a concurrent Close() or Init() rebinding cannot miss the
      // request in UnmapFreeRequestsLocked() or inherit VMOs from a prior binding, and
      // get_mapped() always sees the mapping once the request is in |free_reqs_|.
      bool published = false;
      {
        std::scoped_lock _(mutex());
        if (!teardown_initiated_ && binding_generation_ == generation) {
          if (entry) {
            vmo_mapped_addrs_.emplace(vmo.id(), std::move(entry));
          }
          free_reqs_.Add(std::move(usb::FidlRequest(ep_type_).add_vmo_id(vmo.id(), vmo_size)));
          published = true;
        }
      }
      if (!published) {
        // Drop |entry| outside |mutex()| so VMAR unmapping runs unlocked.
        entry.reset();
        return total_actual;
      }
      ++total_actual;
    }
    if (vmos.size() < batch_count) {
      break;
    }
  }
  return total_actual;
}

zx::result<usb::MappedVmo> EndpointClientBase::get_mapped(
    fuchsia_hardware_usb_request::VmoId vmo_id) {
  auto it = vmo_mapped_addrs_.find(vmo_id);
  if (it == vmo_mapped_addrs_.end()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  const std::shared_ptr<MappedVmoEntry>& entry = it->second;
  return zx::ok(usb::MappedVmo{.addr = entry->addr, .size = entry->size, .owner = entry});
}

}  // namespace usb::internal
