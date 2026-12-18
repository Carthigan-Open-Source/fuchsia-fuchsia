// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "usb-mass-storage.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/scsi/block-device.h>
#include <lib/scsi/controller.h>
#include <stdio.h>
#include <string.h>
#include <zircon/assert.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <limits>
#include <mutex>

#include <usb/descriptors.h>
#include <usb/interface-list.h>
#include <usb/ums.h>

namespace ums {
namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace {

constexpr uint8_t kPlaceholderTarget = 0;

bool IsExpectedShutdownStatus(zx_status_t status) {
  return status == ZX_ERR_CANCELED || status == ZX_ERR_IO_NOT_PRESENT ||
         status == ZX_ERR_PEER_CLOSED;
}

zx::result<usb::MappedVmo> GetMappedVmo(usb::EndpointClient<UsbMassStorageDevice>& client,
                                        const usb::FidlRequest& req, size_t min_size) {
  const auto& data = req.request().data();
  if (!data.has_value() || data->empty()) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  const auto& vmo_id = (*data)[0].vmo_id();
  if (!vmo_id.has_value()) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  zx::result<usb::MappedVmo> mapped = client.GetMapped()(*vmo_id);
  if (mapped.is_error()) {
    return mapped.take_error();
  }
  if (mapped->size < min_size) {
    return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
  }
  return mapped;
}

}  // namespace

class WaiterImpl : public WaiterInterface {
 public:
  zx_status_t Wait(sync_completion_t* completion, zx_duration_t duration) {
    return sync_completion_wait(completion, duration);
  }
};

void UsbMassStorageDevice::ExecuteCommandsAsync(uint8_t target, uint16_t lun,
                                                std::span<scsi::ScsiRequest> batch) {
  if (lun > max_lun_) {
    for (auto& req : batch) {
      req.Complete(ZX_ERR_OUT_OF_RANGE);
    }
    return;
  }

  bool fail_requests = false;
  {
    std::lock_guard<std::mutex> l(queue_lock_);
    if (dead_ || fail_new_requests_[lun]) {
      fail_requests = true;
    } else {
      for (auto& req : batch) {
        queued_txns_.push_back(Transaction{
            .request = std::move(req),
            .lun = static_cast<uint8_t>(lun),
        });
      }
      sync_completion_signal(&txn_completion_);
    }
  }

  if (fail_requests) {
    for (auto& req : batch) {
      req.Complete(ZX_ERR_IO_NOT_PRESENT);
    }
  }
}

void UsbMassStorageDevice::CancelEndpoints() {
  {
    std::scoped_lock lock(bulk_in_.lock);
    bulk_in_.stopping = true;
  }
  {
    std::scoped_lock lock(bulk_out_.lock);
    bulk_out_.stopping = true;
  }

  auto fail_active = [](EndpointState& ep, zx_status_t status) {
    std::scoped_lock lock(ep.lock);
    if (ep.active) {
      ep.status = status;
      ep.actual = 0;
      ep.completed_req.reset();
      ep.active = false;
      sync_completion_signal(&ep.completion);
    }
  };

  auto cancel = [&fail_active](EndpointState& ep, const char* name) {
    if (!ep.client.client().is_valid()) {
      fail_active(ep, ZX_ERR_IO_NOT_PRESENT);
      return;
    }
    fidl::WireResult result = ep.client.client().wire_sync()->CancelAll();
    if (!result.ok()) {
      if (result.is_peer_closed() || result.is_canceled()) {
        fdf::debug("CancelAll for {} endpoint: {}", name, result.FormatDescription());
      } else {
        fdf::error("Failed to cancel all for {} endpoint: {}", name, result.FormatDescription());
      }
      fail_active(ep, result.is_peer_closed() ? ZX_ERR_IO_NOT_PRESENT : result.status());
    } else if (result->is_error()) {
      if (IsExpectedShutdownStatus(result->error_value())) {
        fdf::debug("CancelAll for {} endpoint: {}", name,
                   zx_status_get_string(result->error_value()));
      } else {
        fdf::error("Failed to cancel all for {} endpoint: {}", name,
                   zx_status_get_string(result->error_value()));
      }
      fail_active(ep, result->error_value());
    }
  };

  cancel(bulk_in_, "IN");
  cancel(bulk_out_, "OUT");
}

void UsbMassStorageDevice::CloseEndpoints() {
  bulk_in_.client.Close();
  bulk_out_.client.Close();
  if (ep_dispatcher_.get()) {
    ep_dispatcher_.ShutdownAsync();
    ep_shutdown_completion_.Wait();
  }
}

void UsbMassStorageDevice::ShutdownDevicesAndEndpoints() {
  CancelEndpoints();

  // Wait for worker loop to finish before closing endpoints and removing devices.
  if (worker_dispatcher_.get()) {
    worker_dispatcher_.ShutdownAsync();
    worker_shutdown_completion_.Wait();
  }

  CloseEndpoints();

  std::scoped_lock lock(luns_lock_);
  for (auto& dev : block_devs_) {
    if (dev) {
      libsync::Completion completion;
      dev->ShutdownAsync([&completion] { completion.Signal(); });
      completion.Wait();
      dev.reset();
    }
  }
  block_devs_.clear();
}

void UsbMassStorageDevice::Stop(fdf::StopCompleter completer) {
  {
    std::lock_guard<std::mutex> l(queue_lock_);
    dead_ = true;
    sync_completion_signal(&txn_completion_);
  }

  // Cancel any in-flight USB transfers so WorkerLoop unblocks promptly.
  ShutdownDevicesAndEndpoints();

  completer(zx::ok());
}

void UsbMassStorageDevice::BulkInComplete(std::vector<fendpoint::Completion> completions) {
  HandleEndpointComplete(bulk_in_, std::move(completions));
}

void UsbMassStorageDevice::BulkOutComplete(std::vector<fendpoint::Completion> completions) {
  HandleEndpointComplete(bulk_out_, std::move(completions));
}

void UsbMassStorageDevice::HandleEndpointComplete(EndpointState& ep,
                                                  std::vector<fendpoint::Completion> completions) {
  for (auto& completion : completions) {
    const zx_status_t status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t actual = completion.transfer_size().value_or(0);
    std::optional<usb::FidlRequest> req;
    if (auto& comp_req = completion.request(); comp_req.has_value()) {
      req.emplace(std::move(*comp_req));
    }

    std::scoped_lock lock(ep.lock);
    if (ep.active) {
      ep.status = status;
      ep.actual = actual;
      ep.completed_req.reset();
      if (req.has_value()) {
        ep.completed_req.emplace(std::move(*req));
      }
      ep.active = false;
      sync_completion_signal(&ep.completion);
    } else if (req.has_value()) {
      ep.client.PutRequest(std::move(*req));
    }
  }
}

void UsbMassStorageDevice::HandleEndpointUnbind(EndpointState& ep) {
  std::scoped_lock lock(ep.lock);
  ep.unbound = true;
  if (ep.active) {
    ep.status = ZX_ERR_IO_NOT_PRESENT;
    ep.actual = 0;
    ep.completed_req.reset();
    ep.active = false;
    sync_completion_signal(&ep.completion);
  }
}

zx_status_t UsbMassStorageDevice::SyncTransfer(
    EndpointState& ep, fit::inline_function<zx::result<>(usb::FidlRequest&), 64> prepare,
    fit::inline_function<zx_status_t(usb::FidlRequest&, size_t), 64> on_complete) {
  {
    std::scoped_lock lock(ep.lock);
    if (ep.stopping || ep.unbound) {
      return ZX_ERR_IO_NOT_PRESENT;
    }
    ZX_ASSERT(!ep.active);
  }

  std::optional<usb::FidlRequest> req = ep.client.GetRequest();
  if (!req.has_value()) {
    fdf::error("UMS: no free USB request available");
    return ZX_ERR_BAD_STATE;
  }

  if (zx::result<> prep_status = prepare(*req); prep_status.is_error()) {
    ep.client.PutRequest(std::move(*req));
    return prep_status.status_value();
  }

  {
    std::scoped_lock lock(ep.lock);
    if (ep.stopping || ep.unbound) {
      ep.client.PutRequest(std::move(*req));
      return ZX_ERR_IO_NOT_PRESENT;
    }
    ep.active = true;
    ep.status = ZX_ERR_INTERNAL;
    ep.actual = 0;
    ep.completed_req.reset();
    sync_completion_reset(&ep.completion);

    // QueueRequest is a one-way FIDL send; holding ep.lock serializes it against
    // ep.stopping so no request is queued after Stop() calls CancelAll().
    fidl::OneWayStatus queue_status = ep.client.QueueRequest(std::move(*req));
    if (!queue_status.ok()) {
      ep.active = false;
      return queue_status.status();
    }
  }

  waiter_->Wait(&ep.completion, ZX_TIME_INFINITE);

  zx_status_t status;
  size_t actual;
  std::optional<usb::FidlRequest> completed_req;
  {
    std::scoped_lock lock(ep.lock);
    status = ep.status;
    actual = ep.actual;
    if (ep.completed_req.has_value()) {
      completed_req.emplace(std::move(*ep.completed_req));
      ep.completed_req.reset();
    }
  }
  auto put_back = fit::defer([&] {
    if (completed_req.has_value()) {
      ep.client.PutRequest(std::move(*completed_req));
    }
  });

  if (status == ZX_OK && on_complete) {
    if (!completed_req.has_value()) {
      return ZX_ERR_INTERNAL;
    }
    status = on_complete(*completed_req, actual);
  }
  return status;
}

// Performs the object initialization.
zx_status_t UsbMassStorageDevice::Init() {
  zx::result usb_fidl = incoming()->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.status_value();
  }
  usb_ = std::move(*usb_fidl);

  // find our endpoints
  zx::result interfaces = usb_descriptors::InterfaceList::Create(usb_.borrow(), /*skip_alt=*/true);
  if (interfaces.is_error()) {
    fdf::error("Failed to get USB interface list: {}", interfaces);
    return interfaces.status_value();
  }
  auto interface = interfaces->begin();
  if (interface == interfaces->end()) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  const usb_interface_info_descriptor_t* interface_descriptor = interface->descriptor();
  // Since interface != interface->end(), interface_descriptor is guaranteed not null.
  ZX_DEBUG_ASSERT(interface_descriptor);
  uint8_t interface_number = interface_descriptor->b_interface_number;
  uint8_t bulk_in_addr = 0;
  uint8_t bulk_out_addr = 0;
  size_t bulk_in_max_packet = 0;
  size_t bulk_out_max_packet = 0;

  if (interface_descriptor->b_num_endpoints < 2) {
    fdf::debug("UMS: ums_bind wrong number of endpoints: {}",
               interface_descriptor->b_num_endpoints);
    return ZX_ERR_NOT_SUPPORTED;
  }

  for (const auto& ep_itr : interface->GetEndpointList()) {
    const usb_endpoint_info_descriptor_t* endp = ep_itr.descriptor();
    if (usb_ep_direction(endp) == fdescriptor::EndpointDirection::kOut) {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_out_addr = endp->b_endpoint_address;
        bulk_out_max_packet = usb_ep_max_packet(endp);
      }
    } else {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_in_addr = endp->b_endpoint_address;
        bulk_in_max_packet = usb_ep_max_packet(endp);
      }
    }
  }

  if (!bulk_in_max_packet || !bulk_out_max_packet) {
    fdf::debug("UMS: ums_bind could not find endpoints");
    return ZX_ERR_NOT_SUPPORTED;
  }

  uint8_t max_lun = 0;
  {
    const fdescriptor::wire::UsbSetup setup = {
        .bm_request_type = kClassInterfaceIn,
        .b_request = fidl::ToUnderlying(fdescriptor::MscRequest::kGetMaxLun),
        .w_value = 0x00,
        .w_index = interface_number,
        .w_length = sizeof(max_lun),
    };
    fidl::WireResult result = fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
    if (!result.ok()) {
      fdf::error("UMS: GetMaxLun FIDL call failed: {}", result.FormatDescription());
      return result.status();
    }
    if (result->is_error()) {
      if (result->error_value() == ZX_ERR_IO_REFUSED) {
        // Devices that do not support multiple LUNs may stall this command.
        // See USB Mass Storage Class Spec. 3.2 Get Max LUN.
        // Clear the stall. UsbDevice::Control() already resets EP0 on STALL.
        zx_status_t reset_status = ResetEndpoint(0);
        if (reset_status != ZX_OK) {
          return reset_status;
        }
        fdf::info("Device does not support multiple LUNs");
        max_lun = 0;
      } else {
        return result->error_value();
      }
    } else if (result->value()->read_data.size() != sizeof(max_lun)) {
      return ZX_ERR_BAD_STATE;
    } else {
      max_lun = result->value()->read_data[0];
    }
  }
  {
    std::lock_guard<std::mutex> lock(luns_lock_);
    block_devs_ = std::vector<std::unique_ptr<scsi::BlockDevice>>(max_lun + 1);
  }
  fdf::debug("UMS: Max lun is: {}", max_lun);
  max_lun_ = max_lun;

  {
    std::lock_guard<std::mutex> l(queue_lock_);
    queued_txns_.clear();
    fail_new_requests_ = std::vector<bool>(max_lun + 1, false);
  }
  sync_completion_reset(&txn_completion_);

  bulk_in_addr_ = bulk_in_addr;
  bulk_out_addr_ = bulk_out_addr;
  bulk_in_max_packet_ = bulk_in_max_packet;
  bulk_out_max_packet_ = bulk_out_max_packet;
  interface_number_ = interface_number;

  auto get_max_transfer_size = [this](uint8_t ep_addr) -> zx::result<uint64_t> {
    fidl::WireResult result = fidl::WireCall(usb_)->GetMaxTransferSize(ep_addr);
    if (!result.ok()) {
      fdf::error("UMS: GetMaxTransferSize(0x{:02x}) FIDL call failed: {}", ep_addr,
                 result.FormatDescription());
      return zx::error(result.status());
    }
    if (result->is_error()) {
      fdf::error("UMS: GetMaxTransferSize(0x{:02x}) failed: {}", ep_addr,
                 zx_status_get_string(result->error_value()));
      return zx::error(result->error_value());
    }
    return zx::ok(result->value()->size);
  };
  zx::result<uint64_t> max_in = get_max_transfer_size(bulk_in_addr);
  if (max_in.is_error()) {
    return max_in.status_value();
  }
  zx::result<uint64_t> max_out = get_max_transfer_size(bulk_out_addr);
  if (max_out.is_error()) {
    return max_out.status_value();
  }
  // SendCbw() accepts max transfer length of UINT32_MAX.
  max_transfer_bytes_ = static_cast<uint32_t>(
      std::min<uint64_t>({*max_in, *max_out, std::numeric_limits<uint32_t>::max()}));
  if (max_transfer_bytes_ < std::max(bulk_in_max_packet_, bulk_out_max_packet_)) {
    fdf::error("UMS: max transfer size {} is smaller than max packet size", max_transfer_bytes_);
    return ZX_ERR_NOT_SUPPORTED;
  }

  auto ep_dispatcher = fdf::SynchronizedDispatcher::Create(
      fdf::SynchronizedDispatcher::Options{}, "ums-ep",
      [this](fdf_dispatcher_t*) { ep_shutdown_completion_.Signal(); });
  if (ep_dispatcher.is_error()) {
    fdf::error("Failed to create endpoint dispatcher: {}",
               zx_status_get_string(ep_dispatcher.status_value()));
    return ep_dispatcher.status_value();
  }
  ep_dispatcher_ = *std::move(ep_dispatcher);

  auto cleanup_on_error = fit::defer([this] { ShutdownDevicesAndEndpoints(); });

  bulk_buf_size_ = std::max<size_t>(kBulkBufferSize, zx_system_get_page_size());

  auto init_endpoint = [&](EndpointState& ep, uint8_t ep_addr, const char* name) -> zx_status_t {
    ep.client.SetOnUnbind([&ep](fidl::UnbindInfo) { HandleEndpointUnbind(ep); });
    zx_status_t ep_status = ep.client.Init(ep_addr, usb_, ep_dispatcher_.async_dispatcher());
    if (ep_status != ZX_OK) {
      fdf::error("Failed to init bulk {} endpoint: {}", name, zx_status_get_string(ep_status));
      return ep_status;
    }
    if (ep.client.AddRequests(1, bulk_buf_size_) != 1) {
      fdf::error("Failed to allocate bulk {} USB request", name);
      return ZX_ERR_NO_MEMORY;
    }
    return ZX_OK;
  };

  zx_status_t status = init_endpoint(bulk_in_, bulk_in_addr_, "IN");
  if (status != ZX_OK) {
    return status;
  }
  // Flush and invalidate the bulk IN buffer once up front. Since the CPU never writes to
  // bulk_in_, subsequent IN transfers only need post-DMA cache invalidation before reading.
  {
    std::optional<usb::FidlRequest> req = bulk_in_.client.GetRequest();
    if (!req.has_value()) {
      fdf::error("Failed to get bulk IN USB request for initial cache maintenance");
      return ZX_ERR_BAD_STATE;
    }
    auto put_back = fit::defer([&] { bulk_in_.client.PutRequest(std::move(*req)); });
    zx::result<usb::MappedVmo> mapped = GetMappedVmo(bulk_in_.client, *req, bulk_buf_size_);
    if (mapped.is_error()) {
      fdf::error("Failed to map bulk IN buffer for initial cache maintenance: {}", mapped);
      return mapped.status_value();
    }
    status = zx_cache_flush(reinterpret_cast<const void*>(mapped->addr), bulk_buf_size_,
                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      fdf::error("Failed to flush/invalidate bulk IN buffer: {}", zx_status_get_string(status));
      return status;
    }
  }
  if (status = init_endpoint(bulk_out_, bulk_out_addr_, "OUT"); status != ZX_OK) {
    return status;
  }

  tag_send_ = tag_receive_ = 8;

  for (uint8_t lun = 0; lun <= max_lun_; lun++) {
    zx::result inquiry_data = Inquiry(kPlaceholderTarget, lun);
    if (inquiry_data.is_error()) {
      return inquiry_data.status_value();
    }
  }

  status = CheckLunsReady();
  if (status != ZX_OK) {
    fdf::error("Failed initial check of whether LUNs are ready: {}", zx_status_get_string(status));
    return status;
  }

  auto dispatcher = fdf::SynchronizedDispatcher::Create(
      fdf::SynchronizedDispatcher::Options::kAllowSyncCalls, "ums-worker",
      [&](fdf_dispatcher_t*) { worker_shutdown_completion_.Signal(); });
  if (dispatcher.is_error()) {
    fdf::error("Failed to create dispatcher: {}", zx_status_get_string(dispatcher.status_value()));
    return dispatcher.status_value();
  }
  worker_dispatcher_ = *std::move(dispatcher);

  status = async::PostTask(worker_dispatcher_.async_dispatcher(), [this] { WorkerLoop(); });
  if (status != ZX_OK) {
    fdf::error("Failed to start worker loop: {}", zx_status_get_string(status));
    return status;
  }
  cleanup_on_error.cancel();
  return ZX_OK;
}

zx_status_t UsbMassStorageDevice::ClearEndpointHalt(uint8_t ep_addr) {
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kStandardEndpointOut,
      .b_request = fidl::ToUnderlying(fdescriptor::StandardRequest::kClearFeature),
      .w_value = fidl::ToUnderlying(fdescriptor::FeatureSelector::kEndpointHalt),
      .w_index = ep_addr,
      .w_length = 0,
  };
  fidl::WireResult result = fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  if (!result.ok()) {
    return result.status();
  }
  return result->is_error() ? result->error_value() : ZX_OK;
}

zx_status_t UsbMassStorageDevice::ResetEndpoint(uint8_t ep_addr) {
  fidl::WireResult reset_result = fidl::WireCall(usb_)->ResetEndpoint(ep_addr);
  if (!reset_result.ok()) {
    fdf::error("UMS: ResetEndpoint(0x{:02x}) FIDL call failed: {}", ep_addr,
               reset_result.FormatDescription());
    return reset_result.status();
  }
  if (reset_result->is_error()) {
    const zx_status_t err = reset_result->error_value();
    // xHCI returns ZX_ERR_INVALID_ARGS if the ring is not stalled, and usb-virtual-bus returns
    // ZX_ERR_NOT_SUPPORTED.
    if (err == ZX_ERR_INVALID_ARGS || err == ZX_ERR_NOT_SUPPORTED) {
      fdf::debug("UMS: ResetEndpoint(0x{:02x}) returned {}: endpoint already cleared", ep_addr,
                 zx_status_get_string(err));
      return ZX_OK;
    }
    fdf::error("UMS: ResetEndpoint(0x{:02x}) failed: {}", ep_addr, zx_status_get_string(err));
    return err == ZX_OK ? ZX_ERR_INTERNAL : err;
  }
  return ZX_OK;
}

zx_status_t UsbMassStorageDevice::Reset() {
  // UMS Reset Recovery. See section 5.3.4 of
  // "Universal Serial Bus Mass Storage Class Bulk-Only Transport"
  fdf::debug("UMS: performing reset recovery");
  // Step 1: Send Bulk-Only Mass Storage Reset
  const fdescriptor::wire::UsbSetup reset_setup = {
      .bm_request_type = kClassInterfaceOut,
      .b_request = fidl::ToUnderlying(fdescriptor::MscRequest::kReset),
      .w_value = 0,
      .w_index = interface_number_,
      .w_length = 0,
  };
  fidl::WireResult reset_result =
      fidl::WireCall(usb_)->ControlTransfer(reset_setup, /*timeout_ns=*/0, {});
  zx_status_t status = ZX_OK;
  if (!reset_result.ok()) {
    status = reset_result.status();
  } else if (reset_result->is_error()) {
    status = reset_result->error_value();
  }
  if (status != ZX_OK) {
    fdf::debug("UMS: USB_REQ_RESET failed: {}", zx_status_get_string(status));
    return status;
  }
  // Step 2: Clear Feature HALT to the Bulk-In endpoint and reset the host endpoint ring.
  status = ClearEndpointHalt(bulk_in_addr_);
  if (status != ZX_OK) {
    fdf::debug("UMS: clear endpoint halt failed: {}", zx_status_get_string(status));
    return status;
  }
  status = ResetEndpoint(bulk_in_addr_);
  if (status != ZX_OK) {
    return status;
  }
  // Step 3: Clear Feature HALT to the Bulk-Out endpoint and reset the host endpoint ring.
  status = ClearEndpointHalt(bulk_out_addr_);
  if (status != ZX_OK) {
    fdf::debug("UMS: clear endpoint halt failed: {}", zx_status_get_string(status));
    return status;
  }
  status = ResetEndpoint(bulk_out_addr_);
  if (status != ZX_OK) {
    return status;
  }
  return ZX_OK;
}

zx_status_t UsbMassStorageDevice::SendCbw(uint8_t lun, uint32_t transfer_length, uint8_t flags,
                                          uint8_t command_len, const void* command) {
  ums_cbw_t cbw = {};
  if (command_len > sizeof(cbw.CBWCB)) {
    return ZX_ERR_INVALID_ARGS;
  }

  cbw.dCBWSignature = htole32(CBW_SIGNATURE);
  cbw.dCBWTag = htole32(tag_send_++);
  cbw.dCBWDataTransferLength = htole32(transfer_length);
  cbw.bmCBWFlags = flags;
  cbw.bCBWLUN = lun;
  cbw.bCBWCBLength = command_len;

  // copy command_len bytes from the command passed in into the command_len
  memcpy(cbw.CBWCB, command, command_len);

  return SyncTransfer(
      bulk_out_,
      [&](usb::FidlRequest& req) -> zx::result<> {
        req.clear_buffers();
        zx::result<std::vector<size_t>> copied =
            req.CachedCopyTo(0, &cbw, sizeof(cbw), bulk_out_.client.GetMapped());
        if (copied.is_error()) {
          return copied.take_error();
        }
        if (copied->size() != 1 || (*copied)[0] != sizeof(cbw)) {
          return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
        }
        return zx::ok();
      },
      [](usb::FidlRequest&, size_t actual) -> zx_status_t {
        return actual == sizeof(ums_cbw_t) ? ZX_OK : ZX_ERR_IO;
      });
}

zx_status_t UsbMassStorageDevice::ReadCsw(uint32_t* out_residue, bool retry) {
  ums_csw_t csw = {};
  size_t csw_actual = 0;
  zx_status_t status = ReadSync(&csw, sizeof(csw), &csw_actual);
  if (status != ZX_OK) {
    if (status == ZX_ERR_IO_REFUSED) {
      if (retry) {
        Reset();
        return status;
      }
      // Stalled. Clear Bulk In endpoint and try to receive CSW again.
      zx_status_t reset_status = ResetEndpoint(bulk_in_addr_);
      if (reset_status != ZX_OK) {
        return reset_status;
      }
      reset_status = ClearEndpointHalt(bulk_in_addr_);
      if (reset_status != ZX_OK) {
        fdf::error("UMS: clear endpoint halt failed: {}", zx_status_get_string(reset_status));
        return reset_status;
      }
      return ReadCsw(out_residue, true);
    }
    bool stopping = false;
    {
      std::scoped_lock lock(bulk_in_.lock);
      stopping = bulk_in_.stopping;
    }
    if (stopping && IsExpectedShutdownStatus(status)) {
      fdf::debug("UMS: ReadCsw aborted during shutdown: {}", zx_status_get_string(status));
    } else {
      fdf::error("UMS: ReadCsw failed with status {}", zx_status_get_string(status));
    }
    return status;
  }
  csw_status_t csw_error = CSW_INVALID;
  if (csw_actual != sizeof(ums_csw_t)) {
    fdf::warn("UMS: unexpected CSW length: got {}, expected {}", csw_actual, sizeof(ums_csw_t));
  } else {
    csw_error = VerifyCsw(csw, out_residue);
  }

  if (csw_error == CSW_SUCCESS) {
    return ZX_OK;
  } else if (csw_error == CSW_FAILED) {
    return ZX_ERR_BAD_STATE;
  } else {
    // FIXME - best way to handle this?
    // print error and then reset device due to it
    fdf::debug("UMS: CSW verify returned error. Check ums-hw.h csw_status_t for enum = {}",
               csw_error);
    Reset();
    return ZX_ERR_INTERNAL;
  }
}

csw_status_t UsbMassStorageDevice::VerifyCsw(const ums_csw_t& csw, uint32_t* out_residue) {
  // check signature is "USBS"
  if (letoh32(csw.dCSWSignature) != CSW_SIGNATURE) {
    fdf::debug("UMS: invalid CSW sig: {:08x}", letoh32(csw.dCSWSignature));
    return CSW_INVALID;
  }

  // check if tag matches the tag of last CBW
  if (letoh32(csw.dCSWTag) != tag_receive_++) {
    fdf::debug("UMS: CSW tag mismatch, expected:{:08x} got in CSW:{:08x}", tag_receive_ - 1,
               letoh32(csw.dCSWTag));
    return CSW_TAG_MISMATCH;
  }
  // check if success is true or not?
  if (csw.bmCSWStatus == CSW_FAILED) {
    return CSW_FAILED;
  } else if (csw.bmCSWStatus == CSW_PHASE_ERROR) {
    return CSW_PHASE_ERROR;
  }

  if (out_residue) {
    *out_residue = letoh32(csw.dCSWDataResidue);
  }
  return CSW_SUCCESS;
}

zx_status_t UsbMassStorageDevice::ReadSync(void* out_data, size_t transfer_length,
                                           size_t* out_actual) {
  // Read response code from device
  return SyncTransfer(
      bulk_in_,
      [&](usb::FidlRequest& req) -> zx::result<> {
        if (transfer_length > bulk_buf_size_) {
          return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
        }
        if (!req->data().has_value() || req->data()->empty()) {
          return zx::error(ZX_ERR_INTERNAL);
        }
        req.clear_buffers();
        (*req->data())[0].offset(0).size(transfer_length);
        return zx::ok();
      },
      [&](usb::FidlRequest& req, size_t actual) -> zx_status_t {
        if (out_actual != nullptr) {
          *out_actual = actual;
        }
        memset(out_data, 0, transfer_length);
        const size_t to_copy = std::min(actual, transfer_length);
        if (to_copy == 0) {
          return ZX_OK;
        }
        zx::result<std::vector<size_t>> copied =
            req.CachedCopyFrom(0, out_data, to_copy, bulk_in_.client.GetMapped());
        if (copied.is_error()) {
          return copied.status_value();
        }
        if (copied->size() != 1 || (*copied)[0] != to_copy) {
          return ZX_ERR_IO;
        }
        return ZX_OK;
      });
}

zx_status_t UsbMassStorageDevice::ExecuteCommandSync(uint8_t target, uint16_t lun, iovec cdb,
                                                     bool is_write, iovec data) {
  if (lun > UINT8_MAX) {
    return ZX_ERR_OUT_OF_RANGE;
  }
  if (data.iov_len > max_transfer_bytes_) {
    fdf::error("Request exceeding max transfer size.");
    return ZX_ERR_INVALID_ARGS;
  }
  if (is_write && data.iov_len > 0) {
    fdf::error("Write data transfers are not supported in ExecuteCommandSync.");
    return ZX_ERR_NOT_SUPPORTED;
  }
  const bool read_data_transfer = !is_write && data.iov_base != nullptr;
  if (read_data_transfer && data.iov_len > zx_system_get_page_size()) {
    fdf::error("Read data transfer request exceeding page size.");
    return ZX_ERR_INVALID_ARGS;
  }

  // Per section 6.5 of UMS specification version 1.0
  // the device should report any errors in the CSW stage,
  // which seems to suggest that stalling here is out-of-spec.
  // Some devices that we tested with do stall the CBW or data transfer stage,
  // so to accommodate those devices we consider the transfer to have ended (with an error)
  // when we receive a stall condition from the device.
  zx_status_t status = SendCbw(static_cast<uint8_t>(lun), static_cast<uint32_t>(data.iov_len),
                               is_write ? fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut)
                                        : fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn),
                               static_cast<uint8_t>(cdb.iov_len), cdb.iov_base);
  if (status != ZX_OK) {
    if (is_dead() && IsExpectedShutdownStatus(status)) {
      fdf::debug("UMS: SendCbw aborted during shutdown: {}", zx_status_get_string(status));
    } else {
      fdf::warn("UMS: SendCbw failed with status {}", zx_status_get_string(status));
    }
    return status;
  }

  if (read_data_transfer) {
    // read response
    status = ReadSync(data.iov_base, data.iov_len);
    if (status != ZX_OK) {
      if (is_dead() && IsExpectedShutdownStatus(status)) {
        fdf::debug("UMS: ReadSync aborted during shutdown: {}", zx_status_get_string(status));
      } else {
        fdf::warn("UMS: ReadSync failed with status {}", zx_status_get_string(status));
      }
      return status;
    }
  }

  // wait for CSW
  return ReadCsw(nullptr);
}

zx_status_t UsbMassStorageDevice::DataTransfer(zx_handle_t vmo_handle, zx_off_t offset,
                                               size_t length, uint8_t ep_address) {
  if (length == 0) {
    return ZX_OK;
  }
  zx_off_t end_offset = 0;
  if (__builtin_add_overflow(offset, length, &end_offset)) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  const bool is_in = ep_address == bulk_in_addr_;
  ZX_DEBUG_ASSERT(is_in || ep_address == bulk_out_addr_);
  EndpointState& ep = is_in ? bulk_in_ : bulk_out_;
  const size_t ep_max_packet = is_in ? bulk_in_max_packet_ : bulk_out_max_packet_;

  size_t max_chunk = std::min<size_t>(bulk_buf_size_, max_transfer_bytes_);
  max_chunk -= max_chunk % ep_max_packet;
  ZX_ASSERT(max_chunk > 0);

  size_t transferred = 0;
  while (transferred < length) {
    const size_t chunk_len = std::min(length - transferred, max_chunk);
    zx_status_t status;
    if (is_in) {
      status = SyncTransfer(
          ep,
          [&](usb::FidlRequest& req) -> zx::result<> {
            if (!req->data().has_value() || req->data()->empty()) {
              return zx::error(ZX_ERR_INTERNAL);
            }
            req.clear_buffers();
            (*req->data())[0].offset(0).size(chunk_len);
            return zx::ok();
          },
          [&](usb::FidlRequest& req, size_t actual) -> zx_status_t {
            if (actual != chunk_len) {
              return ZX_ERR_IO;
            }
            zx::result<usb::MappedVmo> mapped = GetMappedVmo(ep.client, req, actual);
            if (mapped.is_error()) {
              return mapped.status_value();
            }
            const void* addr = reinterpret_cast<const void*>(mapped->addr);
            zx_status_t cache_status =
                zx_cache_flush(addr, actual, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
            if (cache_status != ZX_OK) {
              return cache_status;
            }
            return zx_vmo_write(vmo_handle, addr, offset + transferred, actual);
          });
    } else {
      status = SyncTransfer(
          ep,
          [&](usb::FidlRequest& req) -> zx::result<> {
            zx::result<usb::MappedVmo> mapped = GetMappedVmo(ep.client, req, chunk_len);
            if (mapped.is_error()) {
              return mapped.take_error();
            }
            void* addr = reinterpret_cast<void*>(mapped->addr);
            zx_status_t read_status =
                zx_vmo_read(vmo_handle, addr, offset + transferred, chunk_len);
            if (read_status != ZX_OK) {
              return zx::error(read_status);
            }
            req.clear_buffers();
            (*req->data())[0].offset(0).size(chunk_len);
            return zx::make_result(zx_cache_flush(addr, chunk_len, ZX_CACHE_FLUSH_DATA));
          },
          [&](usb::FidlRequest&, size_t actual) -> zx_status_t {
            return actual == chunk_len ? ZX_OK : ZX_ERR_IO;
          });
    }
    if (status != ZX_OK) {
      return status;
    }
    transferred += chunk_len;
  }
  return ZX_OK;
}

zx_status_t UsbMassStorageDevice::DataTransferImmediate(std::span<const uint8_t> data) {
  if (data.empty()) {
    return ZX_OK;
  }
  size_t max_chunk = std::min<size_t>(bulk_buf_size_, max_transfer_bytes_);
  max_chunk -= max_chunk % bulk_out_max_packet_;
  ZX_ASSERT(max_chunk > 0);

  size_t transferred = 0;
  while (transferred < data.size()) {
    const size_t chunk_len = std::min(data.size() - transferred, max_chunk);
    zx_status_t status = SyncTransfer(
        bulk_out_,
        [&](usb::FidlRequest& req) -> zx::result<> {
          req.clear_buffers();
          zx::result<std::vector<size_t>> copied = req.CachedCopyTo(
              0, data.data() + transferred, chunk_len, bulk_out_.client.GetMapped());
          if (copied.is_error()) {
            return copied.take_error();
          }
          if (copied->size() != 1 || (*copied)[0] != chunk_len) {
            return zx::error(ZX_ERR_BUFFER_TOO_SMALL);
          }
          return zx::ok();
        },
        [&](usb::FidlRequest&, size_t actual) -> zx_status_t {
          return actual == chunk_len ? ZX_OK : ZX_ERR_IO;
        });
    if (status != ZX_OK) {
      return status;
    }
    transferred += chunk_len;
  }
  return ZX_OK;
}

zx_status_t UsbMassStorageDevice::DoTransaction(scsi::ScsiRequest& req, uint8_t lun,
                                                std::string_view action) {
  const bool has_immediate = !req.immediate_data().empty();
  const size_t num_bytes =
      has_immediate ? req.immediate_data().size() : req.transfer_length_bytes();

  const uint8_t flags = req.is_write() ? fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut)
                                       : fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn);
  const uint8_t ep_address = req.is_write() ? bulk_out_addr_ : bulk_in_addr_;

  zx_status_t status = SendCbw(lun, static_cast<uint32_t>(num_bytes), flags,
                               static_cast<uint8_t>(req.cdb().size()), req.cdb().data());
  if (status != ZX_OK) {
    if (is_dead() && IsExpectedShutdownStatus(status)) {
      fdf::debug("UMS: SendCbw during {} aborted during shutdown: {}", action,
                 zx_status_get_string(status));
    } else {
      fdf::warn("UMS: SendCbw during {} failed with status {}", action,
                zx_status_get_string(status));
    }
    return status;
  }

  if (num_bytes) {
    if (has_immediate) {
      status = DataTransferImmediate(req.immediate_data());
    } else {
      status = DataTransfer(req.data_vmo()->get(), req.vmo_offset(), num_bytes, ep_address);
    }
    if (status != ZX_OK) {
      return status;
    }
  }

  // receive CSW
  uint32_t residue;
  status = ReadCsw(&residue);
  if (status == ZX_OK && residue) {
    fdf::error("unexpected residue in {}", action);
    status = ZX_ERR_IO;
  }

  return status;
}

zx_status_t UsbMassStorageDevice::CheckLunsReady() {
  // If the device is marked as dead (e.g. disconnected or shutting down),
  // stop checking and return an appropriate error.
  if (is_dead()) {
    return ZX_ERR_IO_NOT_PRESENT;
  }
  std::lock_guard<std::mutex> lock(luns_lock_);

  zx_status_t final_status = ZX_OK;
  for (uint8_t lun = 0; lun <= max_lun_; lun++) {
    bool ready = false;
    zx_status_t status = TestUnitReady(kPlaceholderTarget, lun);
    if (status == ZX_OK) {
      ready = true;
    } else if (status == ZX_ERR_BAD_STATE) {
      // command returned CSW_FAILED. device is there but media is not ready.
      uint8_t request_sense_data[UMS_REQUEST_SENSE_TRANSFER_LENGTH];
      zx_status_t sense_status = RequestSense(
          kPlaceholderTarget, lun, {request_sense_data, UMS_REQUEST_SENSE_TRANSFER_LENGTH});
      if (sense_status != ZX_OK) {
        fdf::warn("RequestSense failed with status {}", zx_status_get_string(sense_status));
        final_status = sense_status;
        continue;
      }
    } else if (status == ZX_ERR_IO_NOT_PRESENT) {
      std::lock_guard<std::mutex> l(queue_lock_);
      dead_ = true;
      sync_completion_signal(&txn_completion_);
      return status;
    } else {
      // LUN check failed, record the error but continue to ensure any
      // other healthy LUNs are initialized.
      fdf::warn("TestUnitReady returned error - {}", zx_status_get_string(status));
      final_status = status;
      continue;
    }

    if (ready && !block_devs_[lun]) {
      scsi::DeviceOptions options(/*check_unmap_support*/ true, /*use_mode_sense_6*/ true,
                                  /*use_read_write_12*/ false);
      zx::result result =
          scsi::BlockDevice::Bind(this, kPlaceholderTarget, lun, max_transfer_bytes_, options);
      if (result.is_ok() && result.value()->block_size_bytes() != 0) {
        block_devs_[lun] = std::move(result.value());
        {
          std::lock_guard<std::mutex> l(queue_lock_);
          fail_new_requests_[lun] = false;
        }
        scsi::BlockDevice* dev = block_devs_[lun].get();
        fdf::debug("UMS: block size is: {:#010x}", dev->block_size_bytes());
        fdf::debug("UMS: total blocks is: {}", dev->block_count());
        fdf::debug("UMS: total size is: {}", dev->block_count() * dev->block_size_bytes());
        fdf::debug("UMS: read-only: {} removable: {}", dev->write_protected(), dev->removable());
      } else {
        zx_status_t error = result.status_value();
        if (error == ZX_OK) {
          fdf::error("UMS zero block size");
          error = ZX_ERR_INVALID_ARGS;
        }
        fdf::error("UMS: device_add for block device failed: {}", zx_status_get_string(error));
        final_status = error;
      }
    } else if (!ready && block_devs_[lun]) {
      // Failing new requests and draining queued transactions before ShutdownAsync is
      // required because BlockServer::DestroyAsync waits for all active requests to complete
      // (via Complete/SendReply) before terminating sessions; failing to complete them before
      // ShutdownAsync causes a deadlock.
      std::deque<Transaction> txns_to_complete;
      {
        std::lock_guard<std::mutex> l(queue_lock_);
        fail_new_requests_[lun] = true;
        for (auto it = queued_txns_.begin(); it != queued_txns_.end();) {
          if (it->lun == lun) {
            txns_to_complete.push_back(std::move(*it));
            it = queued_txns_.erase(it);
          } else {
            ++it;
          }
        }
      }
      for (auto& txn : txns_to_complete) {
        txn.request.Complete(ZX_ERR_IO_NOT_PRESENT);
      }

      if (on_pre_shutdown_) {
        on_pre_shutdown_(lun);
      }

      libsync::Completion completion;
      block_devs_[lun]->ShutdownAsync([&completion] { completion.Signal(); });
      completion.Wait();

      block_devs_[lun].reset();
    }
  }

  return final_status;
}

void UsbMassStorageDevice::WorkerLoop() {
  bool wait = true;
  while (1) {
    if (wait) {
      zx_status_t status = waiter_->Wait(&txn_completion_, ZX_SEC(1));
      std::lock_guard<std::mutex> l(queue_lock_);
      if (dead_) {
        break;
      }
      sync_completion_reset(&txn_completion_);
      if (queued_txns_.empty()) {
        if (status == ZX_ERR_TIMED_OUT) {
          async::PostTask(dispatcher(), [&] {
            // This must be done in the default dispatcher because it accesses
            // fdf::DriverBase::outgoing().
            zx_status_t status = CheckLunsReady();
            if (status != ZX_OK) {
              // keep going
              fdf::error("Failed to periodically check whether LUNs are ready: {}",
                         zx_status_get_string(status));
            }
          });
        }
        continue;
      }
    }
    std::lock_guard<std::mutex> lock(luns_lock_);
    Transaction txn;
    {
      std::lock_guard<std::mutex> l(queue_lock_);
      if (dead_) {
        break;
      }
      if (queued_txns_.empty()) {
        wait = true;
        continue;
      }
      wait = false;
      txn = std::move(queued_txns_.front());
      queued_txns_.pop_front();
    }

    // Note: luns_lock_ held above guards block_devs_ against concurrent reset in CheckLunsReady.
    // Pending transactions for this LUN are drained before resetting block_devs_[txn.lun],
    // so dev is guaranteed to be valid here.
    scsi::BlockDevice* dev = block_devs_[txn.lun].get();
    ZX_ASSERT(dev != nullptr);

    std::string_view action = "IO";
    switch (txn.request.opcode()) {
      case scsi::Opcode::READ_10:
      case scsi::Opcode::READ_12:
      case scsi::Opcode::READ_16:
        action = "Read";
        break;
      case scsi::Opcode::WRITE_10:
      case scsi::Opcode::WRITE_12:
      case scsi::Opcode::WRITE_16:
        action = "Write";
        break;
      case scsi::Opcode::SYNCHRONIZE_CACHE_10:
      case scsi::Opcode::SYNCHRONIZE_CACHE_16:
        action = "Flush";
        break;
      case scsi::Opcode::UNMAP:
        action = "Trim";
        break;
      default:
        action = "Command";
        break;
    }
    zx_status_t status = DoTransaction(txn.request, txn.lun, action);
    if (status != ZX_OK) {
      if (is_dead() && IsExpectedShutdownStatus(status)) {
        fdf::debug("UMS: {} aborted during shutdown: {}", action, zx_status_get_string(status));
      } else if (txn.request.transfer_length() > 0) {
        fdf::error("UMS: {} of {} blocks @ {} failed: {}", action, txn.request.transfer_length(),
                   txn.request.device_offset(), zx_status_get_string(status));
      } else {
        fdf::error("UMS: {} failed: {}", action, zx_status_get_string(status));
      }
    }
    txn.request.Complete(status);
  }

  // complete any pending txns
  std::deque<Transaction> txns;
  {
    std::lock_guard<std::mutex> l(queue_lock_);
    txns.swap(queued_txns_);
  }

  for (auto& txn : txns) {
    txn.request.Complete(ZX_ERR_IO_NOT_PRESENT);
  }
}

zx::result<> UsbMassStorageDevice::Start(fdf::DriverContext context) {
  incoming_ = std::shared_ptr<fdf::Namespace>(context.take_incoming());
  node_name_ = context.node_name();

  auto [controller_client_end, controller_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::NodeController>::Create();
  auto [node_client_end, node_server_end] =
      fidl::Endpoints<fuchsia_driver_framework::Node>::Create();

  node_controller_.Bind(std::move(controller_client_end));
  root_node_.Bind(std::move(node_client_end));

  fidl::Arena arena;

  const auto args =
      fuchsia_driver_framework::wire::NodeAddArgs::Builder(arena).name(arena, name()).Build();

  // Add root device, which will contain block devices for logical units
  auto result = fidl::WireCall(node().borrow())
                    ->AddChild(args, std::move(controller_server_end), std::move(node_server_end));
  if (!result.ok()) {
    fdf::error("Failed to add child: {}", result.status_string());
    return zx::error(result.status());
  }

  if (!waiter_) {
    waiter_ = fbl::MakeRefCounted<WaiterImpl>();
  }
  zx_status_t status = Init();
  if (status != ZX_OK) {
    return zx::error(status);
  }
  return zx::ok();
}

}  // namespace ums
