// Copyright 2023 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/lib/usb-endpoint/include/usb-endpoint/usb-endpoint-client.h"

#include <lib/zx/vmar.h>

#include <mutex>

namespace usb::internal {

EndpointClientBase::~EndpointClientBase() {
  std::map<uint64_t, usb::MappedVmo> vmo_mapped_addrs;
  {
    std::scoped_lock lock(mutex_);
    // Note that VMOs should be unpinned when returned from drivers!
    while (auto req = free_reqs_.Remove()) {
      auto status = DeleteRequest(std::move(*req));
      if (status != ZX_OK) {
        FDF_LOG(ERROR, "Could not delete request %d", status);
      }
    }

    // Unmap all remaining buffers. These entries should only exist due to outstanding
    // usb requests that we will no longer need to access after this endpoint client is
    // destructed anyways.
    vmo_mapped_addrs = std::move(vmo_mapped_addrs_);
  }
  for (auto& [_, mapped] : vmo_mapped_addrs) {
    zx::vmar::root_self()->unmap(mapped.addr, mapped.size);
  }
}

zx_status_t EndpointClientBase::Unmap(const fuchsia_hardware_usb_request::BufferRegion& buffer) {
  if (!buffer.vmo_id().has_value()) {
    return ZX_ERR_INVALID_ARGS;
  }

  auto node = vmo_mapped_addrs_.extract(*buffer.vmo_id());
  if (node.empty()) {
    return ZX_OK;
  }
  auto mapped = node.mapped();
  auto status = zx::vmar::root_self()->unmap(mapped.addr, mapped.size);
  if (status != ZX_OK) {
    FDF_LOG(ERROR, "Failed to unmap VMO %d", status);
    return status;
  }

  return ZX_OK;
}

size_t EndpointClientBase::AddRequests(size_t req_count, size_t size) {
  return RegisterVmos(req_count, size);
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

  if (!vmo_ids.empty()) {
    fidl::WireResult result = client_.wire_sync()->UnregisterVmos(
        fidl::VectorView<uint64_t>::FromExternal(vmo_ids.data(), vmo_ids.size()));
    if (!result.ok()) {
      FDF_LOG(ERROR, "Failed to unregister vmo %s", result.FormatDescription().c_str());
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
      ret_status = status;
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
  teardown_initiated_ = false;
  client_.Bind(std::move(client_end), dispatcher, event_handler, std::move(teardown_observer));
  return old_client;
}

size_t EndpointClientBase::RegisterVmos(size_t vmo_count, size_t vmo_size) {
  fidl::Arena arena;
  fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoInfo> vmo_info(arena, vmo_count);
  for (uint32_t i = 0; i < vmo_count; i++) {
    vmo_info.at(i) = fuchsia_hardware_usb_endpoint::wire::VmoInfo::Builder(arena)
                         .id(buffer_id_++)
                         .size(vmo_size)
                         .Build();
  }

  size_t actual = 0;
  fidl::WireResult result = client_.wire_sync()->RegisterVmos(vmo_info);
  if (!result.ok()) {
    FDF_LOG(ERROR, "Failed to register VMOs %s", result.FormatDescription().c_str());
    return 0;
  }

  fidl::VectorView<fuchsia_hardware_usb_endpoint::wire::VmoHandle>& vmos = result->vmos;
  actual = vmos.size();
  for (const auto& vmo : vmos) {
    free_reqs_.Add(std::move(usb::FidlRequest(ep_type_).add_vmo_id(vmo.id(), vmo_size)));

    zx_vaddr_t mapped_addr;
    auto status = zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo.vmo(), 0,
                                             vmo_size, &mapped_addr);
    if (status != ZX_OK) {
      FDF_LOG(ERROR, "Failed to map the vmo: %d", status);
      // Try for the next one.
      continue;
    }
    std::lock_guard<std::mutex> _(mutex());
    vmo_mapped_addrs_.emplace(vmo.id(), usb::MappedVmo{
                                            .addr = mapped_addr,
                                            .size = vmo_size,
                                        });
  }
  return actual;
}

zx::result<usb::MappedVmo> EndpointClientBase::get_mapped(
    fuchsia_hardware_usb_request::VmoId vmo_id) {
  auto it = vmo_mapped_addrs_.find(vmo_id);
  if (it == vmo_mapped_addrs_.end()) {
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  return zx::ok(it->second);
}

}  // namespace usb::internal
