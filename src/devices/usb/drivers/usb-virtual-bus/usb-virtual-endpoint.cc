// Copyright 2025 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-endpoint.h"

#include <algorithm>
#include <optional>

#include <fbl/auto_lock.h>

#include "src/devices/usb/drivers/usb-virtual-bus/usb-virtual-bus.h"
#include "usb-endpoint/internal/vmo-validation.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace usb_virtual_bus {

namespace {

size_t GetLength(RequestVariant& req) {
  return std::holds_alternative<usb::FidlRequest>(req)
             ? std::get<usb::FidlRequest>(req).length()
             : std::get<Request>(req).request()->header.length;
}

std::optional<fdescriptor::UsbSetup> GetSetup(RequestVariant& req) {
  if (std::holds_alternative<usb::FidlRequest>(req)) {
    auto& freq = std::get<usb::FidlRequest>(req);
    if (!freq->information().has_value() || !freq->information()->control().has_value() ||
        !freq->information()->control()->setup().has_value()) {
      return std::nullopt;
    }
    return *freq->information()->control()->setup();
  }

  usb_setup_t setup = std::get<Request>(req).request()->setup;
  return fdescriptor::UsbSetup(setup.bm_request_type, setup.b_request, setup.w_value, setup.w_index,
                               setup.w_length);
}

}  // namespace

zx::result<void*> UsbEpServer::GetBuffer(RequestVariant& req, size_t min_size) {
  if (std::holds_alternative<Request>(req)) {
    auto& banjo_req = std::get<Request>(req);
    const usb_request_t* raw = banjo_req.request();
    const size_t required_size = std::max(min_size, static_cast<size_t>(raw->header.length));
    if (raw->header.length < min_size || raw->size < raw->offset ||
        raw->size - raw->offset < required_size || (required_size > 0 && raw->virt == 0)) {
      return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
    }
    void* buffer;
    auto status = banjo_req.Mmap(&buffer);
    if (status != ZX_OK) {
      fdf::error("usb_request_mmap failed: {}", zx_status_get_string(status));
      return zx::error(status);
    }
    if (required_size > 0 && buffer == nullptr) {
      return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
    }
    return zx::ok(buffer);
  }

  auto& freq = std::get<usb::FidlRequest>(req);
  if (!freq->data().has_value() || freq->data()->empty()) {
    fdf::error("{}: Missing data buffer regions", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  if (freq->data()->size() != 1) {
    fdf::error("{}: Scatter-gather requests with {} regions are not supported", __func__,
               freq->data()->size());
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  const auto& region = (*freq->data())[0];
  if (!region.vmo_id().has_value() || !region.size().has_value()) {
    fdf::error("{}: Missing vmo_id or size", __func__);
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const uint64_t offset = region.offset().value_or(0);
  const uint64_t size = *region.size();
  uint64_t end = 0;
  if (add_overflow(offset, size, &end)) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  auto it = registered_vmos_.find(region.vmo_id().value());
  if (it == registered_vmos_.end()) {
    fdf::error("Failed to find registered VMO {}", region.vmo_id().value());
    return zx::error(ZX_ERR_NOT_FOUND);
  }
  if (offset >= it->second->size || end > it->second->size) {
    fdf::error("Request buffer range [{}, +{}) out of bounds for VMO size {}", offset, size,
               it->second->size);
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  if (size < min_size) {
    fdf::error("Request buffer size {} smaller than required min {}", size, min_size);
    return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
  }
  freq.add_shared_context(it->second);
  return zx::ok(reinterpret_cast<uint8_t*>(it->second->addr) + offset);
}

std::vector<RequestVariant> UsbEpServer::DrainRequestsLocked() {
  std::vector<RequestVariant> reqs = std::move(halted_reqs_);
  halted_reqs_.clear();
  if (current_req_) {
    reqs.push_back(std::move(current_req_->req));
    current_req_.reset();
  }
  while (!pending_reqs_.empty()) {
    reqs.push_back(std::move(pending_reqs_.front()));
    pending_reqs_.pop();
  }
  return reqs;
}

std::shared_ptr<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>>
UsbEpServer::RetireConnection(std::optional<uint64_t> expected_generation) {
  std::map<uint64_t, std::shared_ptr<RegisteredVmo>> vmos_to_unmap;
  std::shared_ptr<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>> old_binding;
  std::vector<RequestVariant> reqs_to_drop;
  {
    fbl::AutoLock lock(&lock_);
    if (expected_generation.has_value() && connection_generation_ != *expected_generation) {
      return nullptr;
    }
    ++connection_generation_;
    reqs_to_drop = DrainRequestsLocked();
    vmos_to_unmap = std::move(registered_vmos_);
    completions_.clear();
    old_binding = std::move(binding_);
  }
  for (auto& req : reqs_to_drop) {
    if (std::holds_alternative<Request>(req)) {
      std::get<Request>(req).Complete(ZX_ERR_IO_NOT_PRESENT, 0);
    }
  }
  reqs_to_drop.clear();
  vmos_to_unmap.clear();
  return old_binding;
}

zx_status_t UsbEpServer::Connect(
    fidl::ServerEnd<fuchsia_hardware_usb_endpoint::Endpoint> server_end) {
  fbl::AutoLock lock(&lock_);
  if (binding_) {
    fdf::error("Endpoint already bound");
    return ZX_ERR_ALREADY_BOUND;
  }
  const uint64_t generation = ++connection_generation_;
  binding_ = std::make_shared<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>>(
      ep_->bus()->async_dispatcher(), std::move(server_end), this,
      [this, generation](fidl::UnbindInfo) {
        if (auto old_binding = RetireConnection(generation)) {
          async::PostTask(ep_->bus()->async_dispatcher(),
                          [old_binding = std::move(old_binding)] mutable { old_binding.reset(); });
        }
      });
  return ZX_OK;
}

void UsbEpServer::Disconnect() {
  if (auto old_binding = RetireConnection(std::nullopt)) {
    old_binding->Close(ZX_ERR_CANCELED);
  }
}

void UsbEpServer::QueueRequest(RequestVariant req) {
  if (is_host_ && ep_->is_stalled()) {
    // Host transfers to a stalled endpoint immediately receive STALL (ZX_ERR_IO_REFUSED).
    RequestComplete(ZX_ERR_IO_REFUSED, 0, req);
    return;
  }

  if (!ep_->is_control()) {
    {
      fbl::AutoLock lock(&lock_);
      pending_reqs_.push(std::move(req));
    }
    if (!ep_->is_stalled()) {
      ep_->PostProcessRequests();
    }
  } else {
    ep_->HandleControl(std::move(req));
  }
}

void UsbEpServer::CommonCancelAll(zx_status_t status) {
  std::vector<RequestVariant> reqs_to_complete;
  {
    fbl::AutoLock lock(&lock_);
    reqs_to_complete = DrainRequestsLocked();
  }
  for (auto& req : reqs_to_complete) {
    RequestComplete(status, 0, req);
  }
}

void UsbEpServer::HoldPreHaltRequests() {
  fbl::AutoLock lock(&lock_);
  halted_reqs_ = DrainRequestsLocked();
}

void UsbEpServer::AbortPreHaltRequests(zx_status_t status) {
  std::vector<RequestVariant> reqs_to_complete;
  {
    fbl::AutoLock lock(&lock_);
    reqs_to_complete = std::move(halted_reqs_);
    halted_reqs_.clear();
  }
  for (auto& req : reqs_to_complete) {
    RequestComplete(status, 0, req);
  }
}

void UsbEpServer::RegisterVmos(RegisterVmosRequest& request,
                               RegisterVmosCompleter::Sync& completer) {
  std::vector<fuchsia_hardware_usb_endpoint::VmoHandle> vmos;
  const uint64_t max_vmo_size = usb::internal::MaxPinnableVmoSize(zx_system_get_page_size());
  {
    fbl::AutoLock lock(&lock_);
    for (auto& info : request.vmo_ids()) {
      const auto& opt_id = info.id();
      if (!opt_id.has_value()) {
        fdf::error("VmoInfo missing required id");
        continue;
      }
      auto id = *opt_id;

      if (registered_vmos_.contains(id)) {
        fdf::error("VMO ID {} already registered", id);
        continue;
      }

      auto validated = usb::internal::ValidateRegisterVmoInfo(info, max_vmo_size);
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
            fdf::error("Invalid VMO size {} (max={}) for VMO ID {}", validated.size, max_vmo_size,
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
      zx_status_t status = ZX_OK;
      if (!client_supplied) {
        status = zx::vmo::create(size, 0, &vmo);
        if (status != ZX_OK) {
          fdf::error("Failed to create registered VMO {}", zx_status_get_string(status));
          continue;
        }
      }

      // Map VMO.
      zx_vaddr_t mapped_addr;
      status = zx::vmar::root_self()->map(ZX_VM_PERM_READ | ZX_VM_PERM_WRITE, 0, vmo, 0, size,
                                          &mapped_addr);
      if (status != ZX_OK) {
        fdf::error("Failed to map the vmo: {}", zx_status_get_string(status));
        continue;
      }

      // Once mapped, zx_vmo_set_cache_policy() cannot modify the VMO's cache policy; re-verify
      // cached policy to close any pre-map race.
      if (client_supplied) {
        uint32_t post_map_cache_policy = 0;
        status = usb::internal::VerifyPinnedVmoCached(vmo, &post_map_cache_policy);
        if (status != ZX_OK) {
          fdf::error("Supplied VMO ID {} cache policy changed before map (cache_policy={}): {}", id,
                     post_map_cache_policy, zx_status_get_string(status));
          zx_status_t unmap_status = zx::vmar::root_self()->unmap(mapped_addr, size);
          ZX_DEBUG_ASSERT(unmap_status == ZX_OK);
          continue;
        }
      }

      // Save
      vmos.emplace_back(
          std::move(fuchsia_hardware_usb_endpoint::VmoHandle().id(id).vmo(std::move(vmo))));
      registered_vmos_.emplace(id, std::make_shared<RegisteredVmo>(mapped_addr, size));
    }
  }

  completer.Reply({std::move(vmos)});
}

void UsbEpServer::UnregisterVmos(UnregisterVmosRequest& request,
                                 UnregisterVmosCompleter::Sync& completer) {
  std::vector<zx_status_t> errors;
  std::vector<uint64_t> failed_vmo_ids;

  std::vector<std::shared_ptr<RegisteredVmo>> vmos_to_unmap;

  {
    fbl::AutoLock lock(&lock_);
    for (const auto& id : request.vmo_ids()) {
      auto node = registered_vmos_.extract(id);
      if (node.empty()) {
        failed_vmo_ids.emplace_back(id);
        errors.emplace_back(ZX_ERR_NOT_FOUND);
        continue;
      }
      vmos_to_unmap.push_back(std::move(node.mapped()));
    }
  }

  vmos_to_unmap.clear();
  completer.Reply({std::move(failed_vmo_ids), std::move(errors)});
}

void UsbEpServer::QueueRequests(QueueRequestsRequest& request,
                                QueueRequestsCompleter::Sync& completer) {
  for (auto& req : request.req()) {
    QueueRequest(usb::FidlRequest{std::move(req)});
  }
}

void UsbEpServer::CancelAll(CancelAllCompleter::Sync& completer) {
  CommonCancelAll(ZX_ERR_CANCELED);
  completer.Reply(zx::ok());
}

void UsbEpServer::RequestComplete(zx_status_t status, size_t actual, RequestVariant& request) {
  if (std::holds_alternative<usb::BorrowedRequest<void>>(request)) {
    std::get<usb::BorrowedRequest<void>>(request).Complete(status, actual);
    return;
  }

  auto& freq = std::get<usb::FidlRequest>(request);
  auto defer_completion = freq->defer_completion().value_or(false);
  auto fidl_req = freq.take_request();

  std::vector<fuchsia_hardware_usb_endpoint::Completion> completions;

  std::shared_ptr<fidl::ServerBinding<fuchsia_hardware_usb_endpoint::Endpoint>> binding;

  {
    fbl::AutoLock lock(&lock_);
    if (!binding_) {
      return;
    }

    completions_.emplace_back(std::move(fuchsia_hardware_usb_endpoint::Completion()
                                            .request(std::move(fidl_req))
                                            .status(status)
                                            .transfer_size(actual)));
    if (defer_completion && status == ZX_OK) {
      return;
    }

    binding = binding_;
    completions.swap(completions_);
  }

  auto result = fidl::SendEvent(*binding)->OnCompletion(std::move(completions));
  if (result.is_error()) {
    fdf::error("Error sending event: {}", result.error_value().status_string());
  }
}

void UsbVirtualEp::ProcessRequests() {
  ZX_DEBUG_ASSERT(!is_control());

  // Device can queue up requests when not connected to host. Host must return ZX_ERR_IO_NOT_PRESENT
  // immediately.
  if (bus_->connected_ != UsbVirtualBus::ConnectedState::kConnected &&
      bus_->connected_ != UsbVirtualBus::ConnectedState::kConnecting) {
    // Do not process any requests if not connected. Cancel all host requests.
    host_.CommonCancelAll(ZX_ERR_IO_NOT_PRESENT);
    return;
  }

  if (stalled_) {
    host_.CommonCancelAll(ZX_ERR_IO_REFUSED);
    return;
  }

  struct DeferredCompletion {
    UsbEpServer* server;
    zx_status_t status;
    size_t actual;
    RequestVariant req;
  };
  std::vector<DeferredCompletion> completions;

  std::optional<UsbEpServer::CurrentRequest> host_current_req;
  std::optional<UsbEpServer::CurrentRequest> device_current_req;

  auto fill_req = [this, &completions](bool is_host,
                                       std::optional<UsbEpServer::CurrentRequest>& cur) {
    UsbEpServer& server = is_host ? host_ : device_;
    fbl::AutoLock lock(&server.lock());

    if (server.current_req_) {
      cur.emplace(std::move(*server.current_req_));
      server.current_req_.reset();
      return;
    }

    if (!server.pending_reqs_.empty()) {
      RequestVariant req = std::move(server.pending_reqs_.front());
      server.pending_reqs_.pop();

      zx::result buffer = server.GetBuffer(req);
      if (buffer.is_error()) {
        fdf::error("Failed to get buffer {}", buffer);
        completions.push_back({&server, buffer.error_value(), 0, std::move(req)});
        return;
      }

      size_t length = GetLength(req);
      cur.emplace(UsbEpServer::CurrentRequest{
          .req = std::move(req),
          .buffer = reinterpret_cast<uint8_t*>(*buffer),
          .length = length,
      });
    }
  };

  // Data transfer between device/host
  while (true) {
    if (!host_current_req) {
      fill_req(true, host_current_req);
    }
    if (!device_current_req) {
      fill_req(false, device_current_req);
    }

    if (!host_current_req || !device_current_req) {
      break;
    }

    // Transfer data (No locks held here)
    const size_t to_do = std::min(host_current_req->todo(), device_current_req->todo());
    if (to_do > 0) {
      if (is_out()) {
        std::memcpy(device_current_req->ptr(), host_current_req->ptr(), to_do);
      } else {
        std::memcpy(host_current_req->ptr(), device_current_req->ptr(), to_do);
      }
    }

    // Complete requests
    const bool host_done = (host_current_req->offset += to_do) == host_current_req->length;
    const bool device_done = (device_current_req->offset += to_do) == device_current_req->length;

    const bool expected_data_transferred = host_done && device_done;
    // TODO(b/395946042): Support cases that need to send ZLP.
    const bool zlp = false;

    if (expected_data_transferred) {
      // Transferred exactly the requested amount
      completions.push_back(
          {&host_, ZX_OK, host_current_req->offset, std::move(host_current_req->req)});
      completions.push_back(
          {&device_, ZX_OK, device_current_req->offset, std::move(device_current_req->req)});
      host_current_req.reset();
      device_current_req.reset();
    } else if (!host_done && device_done) {
      // Non max packet size aligned transfer or ZLP. End early.
      if (is_in() && ((device_current_req->offset % max_packet_size_) != 0 || zlp)) {
        completions.push_back(
            {&host_, ZX_OK, host_current_req->offset, std::move(host_current_req->req)});
        completions.push_back(
            {&device_, ZX_OK, device_current_req->offset, std::move(device_current_req->req)});
        host_current_req.reset();
        device_current_req.reset();
      } else {
        // Host has more to transfer to device. It's ok, just transfer on the next request.
        completions.push_back(
            {&device_, ZX_OK, device_current_req->offset, std::move(device_current_req->req)});
        device_current_req.reset();
      }
    } else if (host_done && !device_done) {
      if (is_in()) {
        // IN: This is an error. Device should not send more than requested to the host.
        completions.push_back({&host_, ZX_ERR_IO_OVERRUN, 0, std::move(host_current_req->req)});
        completions.push_back({&device_, ZX_ERR_IO_OVERRUN, 0, std::move(device_current_req->req)});
        host_current_req.reset();
        device_current_req.reset();
      } else {
        // OUT: Device wants to read more from host. It's OK, just tell the device we only have so
        // much.
        completions.push_back(
            {&host_, ZX_OK, host_current_req->offset, std::move(host_current_req->req)});
        completions.push_back(
            {&device_, ZX_OK, device_current_req->offset, std::move(device_current_req->req)});
        host_current_req.reset();
        device_current_req.reset();
      }
    } else {
      ZX_ASSERT_MSG(false,
                    "Impossible state: to_do calculation error. host_done: %d, device_done: %d",
                    host_done, device_done);
    }
  }

  // Put back remaining requests if any
  if (host_current_req) {
    fbl::AutoLock lock(&host_.lock());
    host_.current_req_.emplace(std::move(*host_current_req));
  }
  if (device_current_req) {
    fbl::AutoLock lock(&device_.lock());
    device_.current_req_.emplace(std::move(*device_current_req));
  }

  // Call completions outside the lock
  for (auto& c : completions) {
    c.server->RequestComplete(c.status, c.actual, c.req);
  }
}

void UsbVirtualEp::HandleControl(RequestVariant req) {
  ZX_DEBUG_ASSERT(is_control());

  if (bus_->connected_ != UsbVirtualBus::ConnectedState::kConnected &&
      bus_->connected_ != UsbVirtualBus::ConnectedState::kConnecting) {
    // Do not process any requests if not connected.
    host_.RequestComplete(ZX_ERR_IO_NOT_PRESENT, 0, req);
    return;
  }

  std::optional<fdescriptor::UsbSetup> maybe_setup = GetSetup(req);
  if (!maybe_setup.has_value()) {
    host_.RequestComplete(ZX_ERR_INVALID_ARGS, 0, req);
    return;
  }
  fdescriptor::UsbSetup setup = *maybe_setup;

  fdf::debug("{} type: 0x{:02X} req: {} value: {} index: {} length: {}", __func__,
             setup.bm_request_type(), setup.b_request(), setup.w_value(), setup.w_index(),
             setup.w_length());

  if (!bus_->dci_intf_.is_valid()) {
    fdf::error("Dci Interface not ready");
    host_.RequestComplete(ZX_ERR_UNAVAILABLE, 0, req);
    return;
  }

  const bool is_in = usb_request_is_in(setup.bm_request_type());
  std::vector<uint8_t> write(0);
  if (!is_in && setup.w_length() > 0) {
    zx::result<void*> result;
    {
      fbl::AutoLock lock(&host_.lock());
      result = host_.GetBuffer(req, setup.w_length());
    }
    if (result.is_error()) {
      fdf::error("Failed to get buffer pointer {}", result);
      host_.RequestComplete(result.error_value(), 0, req);
      return;
    }
    write = std::vector<uint8_t>(reinterpret_cast<uint8_t*>(*result),
                                 reinterpret_cast<uint8_t*>(*result) + setup.w_length());
  }

  const std::optional<uint64_t> expected_generation =
      std::holds_alternative<usb::FidlRequest>(req)
          ? std::optional<uint64_t>(host_.connection_generation())
          : std::nullopt;

  bus_->dci_intf_->Control({setup, std::move(write)})
      .Then([this, req = std::move(req), length = setup.w_length(), expected_generation](
                fidl::Result<fuchsia_hardware_usb_dci::UsbDciInterface::Control>& result) mutable {
        if (expected_generation.has_value() &&
            host_.connection_generation() != *expected_generation) {
          return;
        }
        if (result.is_error()) {
          host_.RequestComplete(result.error_value().is_framework_error()
                                    ? ZX_ERR_IO_NOT_PRESENT
                                    : result.error_value().domain_error(),
                                0, req);
          return;
        }
        if (result->read().size() > length) {
          fdf::error("Buffer overflow!");
          host_.RequestComplete(ZX_ERR_NO_MEMORY, 0, req);
          return;
        }
        if (result->read().empty()) {
          host_.RequestComplete(ZX_OK, 0, req);
          return;
        }

        zx::result<void*> buffer;
        {
          fbl::AutoLock lock(&host_.lock());
          buffer = host_.GetBuffer(req, result->read().size());
        }
        if (buffer.is_error()) {
          fdf::error("Failed to get buffer pointer {}", buffer);
          host_.RequestComplete(buffer.error_value(), 0, req);
          return;
        }
        std::memcpy(*buffer, result->read().data(), result->read().size());
        host_.RequestComplete(ZX_OK, result->read().size(), req);
      });
}

void UsbVirtualEp::PostProcessRequests() { process_requests_.Post(bus_->async_dispatcher()); }

void UsbVirtualEp::SetStall(bool stall) {
  if (stall) {
    if (!stalled_) {
      stalled_ = true;
      device_.HoldPreHaltRequests();
    }
    host_.CommonCancelAll(ZX_ERR_IO_REFUSED);
    return;
  }

  if (!stalled_) {
    return;
  }

  stalled_ = false;
  device_.AbortPreHaltRequests(ZX_ERR_IO_REFUSED);
  if (!is_control()) {
    PostProcessRequests();
  }
}

void UsbVirtualEp::Disable(zx_status_t status) {
  stalled_ = false;
  device_.CommonCancelAll(status);
}

void UsbVirtualEp::Disconnect(zx_status_t status) {
  stalled_ = false;
  host_.CommonCancelAll(status);
  device_.CommonCancelAll(status);
}

}  // namespace usb_virtual_bus
