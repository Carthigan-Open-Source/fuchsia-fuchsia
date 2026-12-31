// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/usb/composite/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/operation/ethernet.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstring>
#include <limits>
#include <memory>
#include <optional>
#include <span>
#include <string>
#include <tuple>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>
#include <usb/interface-list.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-lib.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace {

// The maximum amount of memory we are willing to allocate to transaction buffers.
constexpr size_t kMaxTxBufferSize = 32768;
constexpr size_t kMaxRxBufferSize = (1500 * 2048);
static_assert(kMaxTxBufferSize <= kMaxRxBufferSize);
constexpr uint64_t kEthernetMaxTransmitDelay = 100;
constexpr uint64_t kEthernetMaxRecvDelay = 100;
constexpr uint64_t kEthernetTransmitDelay = 10;
constexpr uint64_t kEthernetRecvDelay = 10;
static_assert(kEthernetTransmitDelay > 0);
static_assert(kEthernetRecvDelay > 0);
constexpr uint64_t kEthernetInitialTransmitDelay = 0;
constexpr uint64_t kEthernetInitialRecvDelay = 0;
constexpr uint16_t kEthernetInitialPacketFilter =
    (fdescriptor::kCdcPacketTypeDirected | fdescriptor::kCdcPacketTypeBroadcast |
     fdescriptor::kCdcPacketTypeMulticast);

// Steps |delay_us| up by |step|, saturating at |max|. Returns the new delay if it increased, or
// std::nullopt if |delay_us| was already at |max|.
std::optional<uint64_t> IncrementDelayCapped(std::atomic<uint64_t>& delay_us, uint64_t step,
                                             uint64_t max) {
  ZX_DEBUG_ASSERT(step > 0);
  uint64_t delay = delay_us.load(std::memory_order_relaxed);
  while (delay < max) {
    const uint64_t next = delay + std::min(step, max - delay);
    if (delay_us.compare_exchange_weak(delay, next, std::memory_order_relaxed)) {
      return next;
    }
  }
  return std::nullopt;
}

// Statuses indicating expected disconnect or teardown cancellation.
bool IsDisconnectOrCanceledUsbStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_PEER_CLOSED;
}

// Statuses indicating the device or endpoint pipe is torn down or disconnected.
bool IsTerminalUsbStatus(zx_status_t status) {
  return IsDisconnectOrCanceledUsbStatus(status) || status == ZX_ERR_BAD_STATE;
}

// Statuses indicating an invalid or unsupported request/endpoint or inactive transfer ring; must
// not be retried.
bool IsNonRetryableUsbStatus(zx_status_t status) {
  return status == ZX_ERR_INVALID_ARGS || status == ZX_ERR_NOT_SUPPORTED ||
         status == ZX_ERR_INTERNAL;
}

// xHCI returns ZX_ERR_INVALID_ARGS when an endpoint is not marked stalled (for example, on
// ZX_ERR_IO_INVALID or trailing completions after a prior reset; it also uses ZX_ERR_INVALID_ARGS
// for invalid device/endpoint arguments). Treat other non-OK statuses (such as
// ZX_ERR_NOT_SUPPORTED, which cannot clear a host-side halt, or hardware errors) as failed resets.
bool IsEndpointResetOk(zx_status_t status) {
  return status == ZX_OK || status == ZX_ERR_INVALID_ARGS;
}

struct ResolvedSingleVmoBuffer {
  usb::MappedVmo mapped;
  fuchsia_hardware_usb_request::BufferRegion* region;
};

zx::result<ResolvedSingleVmoBuffer> ResolveSingleVmoBuffer(
    usb::FidlRequest& request, usb::EndpointClient<usb_cdc_ecm::UsbCdcEcm>& ep) {
  auto& data_opt = request->data();
  if (!data_opt.has_value() || data_opt->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  auto& region = (*data_opt)[0];
  const auto& vmo_id = region.vmo_id();
  if (!vmo_id.has_value()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  zx::result<usb::MappedVmo> mapped = ep.GetMapped()(*vmo_id);
  if (mapped.is_error()) {
    return mapped.take_error();
  }
  return zx::ok(ResolvedSingleVmoBuffer{
      .mapped = std::move(*mapped),
      .region = &region,
  });
}

zx::result<std::span<const uint8_t>> InvalidateInBuffer(const ResolvedSingleVmoBuffer& buffer,
                                                        size_t max_buf_size, size_t transfer_size) {
  const size_t reg_offset = buffer.region->offset().value_or(0);
  if (transfer_size > max_buf_size || reg_offset > buffer.mapped.size ||
      transfer_size > buffer.mapped.size - reg_offset) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  const auto* data = reinterpret_cast<const uint8_t*>(  // NOLINT(performance-no-int-to-ptr)
      static_cast<uintptr_t>(buffer.mapped.addr) + reg_offset);
  if (transfer_size > 0) {
    const zx_status_t status =
        zx_cache_flush(data, transfer_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(std::span<const uint8_t>(data, transfer_size));
}

zx_status_t PrepareInRequest(usb::FidlRequest& request,
                             usb::EndpointClient<usb_cdc_ecm::UsbCdcEcm>& ep,
                             size_t expected_size) {
  zx::result<ResolvedSingleVmoBuffer> resolved = ResolveSingleVmoBuffer(request, ep);
  if (resolved.is_error()) {
    if (resolved.error_value() == ZX_ERR_INVALID_ARGS) {
      fdf::error("Invalid IN request buffer geometry (expected {} bytes)", expected_size);
      return ZX_ERR_INTERNAL;
    }
    fdf::error("IN request failed to resolve VMO mapping: {}", resolved);
    return resolved.status_value();
  }
  if (resolved->mapped.size < expected_size) {
    fdf::error("Invalid IN request buffer size {} (expected at least {} bytes)",
               resolved->mapped.size, expected_size);
    return ZX_ERR_INTERNAL;
  }
  resolved->region->offset(0).size(expected_size);
  request->short_().reset();
  const zx_status_t status = zx_cache_flush(
      reinterpret_cast<void*>(resolved->mapped.addr),  // NOLINT(performance-no-int-to-ptr)
      expected_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    fdf::error("IN request cache flush/invalidate failed: {}", zx_status_get_string(status));
    return status;
  }
  return ZX_OK;
}

}  // namespace

namespace usb_cdc_ecm {

static zx::result<bool> HasCdcDataInterface(fidl::UnownedClientEnd<fuchsia_hardware_usb::Usb> usb) {
  zx::result interfaces = usb_descriptors::InterfaceList::Create(usb, /*skip_alt=*/true);
  if (interfaces.is_error()) {
    return interfaces.take_error();
  }
  for (const usb_descriptors::Interface& interface : *interfaces) {
    if (interface.descriptor()->b_interface_class ==
        fidl::ToUnderlying(fdescriptor::UsbClass::kCdc)) {
      return zx::ok(true);
    }
  }
  return zx::ok(false);
}

static zx_status_t ClaimCdcDataInterfaces(ddk::UsbCompositeProtocolClient& composite) {
  const size_t length = composite.GetAdditionalDescriptorLength();
  std::vector<uint8_t> descriptors(length);
  size_t actual = 0;
  zx_status_t status =
      composite.GetAdditionalDescriptorList(descriptors.data(), descriptors.size(), &actual);
  if (status != ZX_OK) {
    return status;
  }
  descriptors.resize(std::min(actual, descriptors.size()));

  usb_descriptors::UnownedInterfaceList interfaces(descriptors, /*skip_alt=*/true);
  for (const usb_descriptors::Interface& intf : interfaces) {
    const usb_interface_info_descriptor_t* desc = intf.descriptor();
    if (desc->b_interface_class != fidl::ToUnderlying(fdescriptor::UsbClass::kCdc)) {
      break;
    }
    const size_t intf_length = intf.length(/*skip_alt=*/true);
    if (intf_length > std::numeric_limits<uint32_t>::max()) {
      return ZX_ERR_OUT_OF_RANGE;
    }
    static_assert(sizeof(usb_interface_descriptor_t) == sizeof(usb_interface_info_descriptor_t));
    status = composite.ClaimInterface(reinterpret_cast<const usb_interface_descriptor_t*>(desc),
                                      static_cast<uint32_t>(intf_length));
    if (status != ZX_OK) {
      return status;
    }
  }
  return ZX_OK;
}

void UsbCdcEcm::Stop(fdf::StopCompleter completer) {
  {
    fbl::AutoLock tx_lock(&mutex_);
    unbound_ = true;
    // Wait for any off-dispatcher EthernetImplQueueTx completion callbacks to return before
    // cancelling and closing endpoints and completing Stop().
    while (tx_completions_in_progress_ > 0) {
      tx_completions_done_.Wait(&mutex_);
    }
    // EthernetImplStop() returns the client's netbufs. Anything still queued belongs to a client
    // that is already gone, so release it without calling its completion callback.
    while (auto op = pending_tx_queue_.pop()) {
      std::ignore = op->take();
    }
  }

  // Cancel all pending USB transfers outside mutex_ before closing endpoints.
  auto cancel_and_close = [](usb::EndpointClient<UsbCdcEcm>& ep, const char* name) {
    if (ep.client().is_valid()) {
      fidl::WireResult result = ep.client().wire_sync()->CancelAll();
      if (!result.ok()) {
        if (result.status() == ZX_ERR_PEER_CLOSED || result.status() == ZX_ERR_CANCELED) {
          fdf::debug("Endpoint {} already closed during Stop: {}", name,
                     result.FormatDescription());
        } else {
          fdf::warn("Failed to cancel transfers on {} endpoint: {}", name,
                    result.FormatDescription());
        }
      } else if (result->is_error()) {
        const zx_status_t err = result->error_value();
        if (IsTerminalUsbStatus(err)) {
          fdf::debug("Endpoint {} already absent during Stop: {}", name, zx_status_get_string(err));
        } else {
          fdf::warn("Failed to cancel transfers on {} endpoint: {}", name,
                    zx_status_get_string(err));
        }
      }
    }
    ep.Close();
  };

  cancel_and_close(int_ep_, "interrupt");
  cancel_and_close(rx_ep_, "bulk IN");
  cancel_and_close(tx_ep_, "bulk OUT");
  completer(zx::ok());
}

zx_status_t UsbCdcEcm::ControlOut(uint8_t request_type, uint8_t request, uint16_t value,
                                  uint16_t index) {
  if (!usb_request_is_out(request_type)) {
    return ZX_ERR_INVALID_ARGS;
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = request_type,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = 0,
  };
  const fidl::WireResult result =
      fidl::WireCall(usb_)->ControlTransfer(setup, /*timeout_ns=*/0, {});
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    return err == ZX_OK ? ZX_ERR_INTERNAL : err;
  }
  return ZX_OK;
}

zx_status_t UsbCdcEcm::ResetEndpoint(uint8_t ep_addr) {
  const fidl::WireResult result = fidl::WireCall(usb_)->ResetEndpoint(ep_addr);
  if (!result.ok()) {
    // Keep transport errors distinct from the tolerated ZX_ERR_INVALID_ARGS domain error.
    return result.status() == ZX_ERR_INVALID_ARGS ? ZX_ERR_INTERNAL : result.status();
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    return err == ZX_OK ? ZX_ERR_INTERNAL : err;
  }
  return ZX_OK;
}

zx_status_t UsbCdcEcm::SetInterface(uint8_t interface_number, uint8_t alt_setting) {
  const fidl::WireResult result = fidl::WireCall(usb_)->SetInterface(interface_number, alt_setting);
  if (!result.ok()) {
    return result.status();
  }
  if (result->is_error()) {
    const zx_status_t err = result->error_value();
    return err == ZX_OK ? ZX_ERR_INTERNAL : err;
  }
  return ZX_OK;
}

bool UsbCdcEcm::ResetTxEndpoint() {
  ZX_ASSERT(tx_ep_addr_ != 0);
  fdf::debug("Resetting transmit endpoint");
  const zx_status_t status = ResetEndpoint(tx_ep_addr_);
  if (IsEndpointResetOk(status)) {
    return true;
  }
  if (IsDisconnectOrCanceledUsbStatus(status)) {
    fdf::debug("Failed to reset transmit endpoint: {}", zx_status_get_string(status));
  } else {
    fdf::warn("Failed to reset transmit endpoint: {}", zx_status_get_string(status));
  }
  return false;
}

void UsbCdcEcm::OnEndpointUnbind(const char* name, fidl::UnbindInfo info) {
  bool expected = false;
  eth::BorrowedOperationQueue<> dropped_tx;
  {
    fbl::AutoLock lock(&mutex_);
    expected = unbound_;
    endpoints_unbound_ = true;
    tx_aborted_ = true;
    if (!expected) {
      dropped_tx = std::move(pending_tx_queue_);
      if (!dropped_tx.is_empty()) {
        tx_completions_in_progress_++;
      }
      fbl::AutoLock ethernet_lock(&ethernet_mutex_);
      if (online_) {
        online_ = false;
        if (ethernet_ifc_.ops != nullptr) {
          ethernet_ifc_status(&ethernet_ifc_, 0);
        }
      }
    }
  }

  if (expected) {
    fdf::debug("Endpoint {} unbound during stop: {}", name, info.FormatDescription());
    return;
  }

  fdf::warn("Endpoint {} unexpectedly unbound: {}", name, info.FormatDescription());

  if (!dropped_tx.is_empty()) {
    dropped_tx.CompleteAll(ZX_ERR_UNAVAILABLE);
    fbl::AutoLock lock(&mutex_);
    ZX_DEBUG_ASSERT(tx_completions_in_progress_ > 0);
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
  }
}

zx_status_t UsbCdcEcm::PrepareTxRequest(usb::FidlRequest& request,
                                        const ethernet_netbuf_t* netbuf) {
  zx::result<ResolvedSingleVmoBuffer> resolved = ResolveSingleVmoBuffer(request, tx_ep_);
  if (resolved.is_error()) {
    if (resolved.error_value() == ZX_ERR_INVALID_ARGS) {
      fdf::error("Invalid TX request buffer geometry");
      return ZX_ERR_INTERNAL;
    }
    fdf::error("TX request failed to resolve VMO mapping: {}", resolved);
    return resolved.status_value();
  }
  const size_t length = netbuf->data_size;
  if (length > resolved->mapped.size) {
    fdf::error("TX packet length {} exceeds buffer size {}", length, resolved->mapped.size);
    return ZX_ERR_IO;
  }
  auto* dst =
      reinterpret_cast<uint8_t*>(resolved->mapped.addr);  // NOLINT(performance-no-int-to-ptr)
  std::memcpy(dst, netbuf->data_buffer, length);
  resolved->region->offset(0).size(length);
  // As per the CDC-ECM spec, terminate transfers whose length is an exact multiple of
  // wMaxPacketSize with a zero-length packet.
  request->short_(true);
  const zx_status_t status = zx_cache_flush(dst, length, ZX_CACHE_FLUSH_DATA);
  if (status != ZX_OK) {
    fdf::error("TX request cache flush failed: {}", zx_status_get_string(status));
    return status;
  }
  return ZX_OK;
}

zx_status_t UsbCdcEcm::SendRequestLocked(usb::FidlRequest request,
                                         const ethernet_netbuf_t* netbuf) {
  if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
      tx_delay_us > 0) {
    zx_nanosleep(zx_deadline_after(ZX_USEC(tx_delay_us)));
  }

  const zx_status_t op_status = PrepareTxRequest(request, netbuf);
  if (op_status != ZX_OK) {
    tx_ep_.PutRequest(std::move(request));
    return op_status;
  }

  fidl::OneWayStatus queue_status = tx_ep_.QueueRequest(std::move(request));
  if (!queue_status.ok()) {
    // EndpointClient::QueueRequest already returned |request| to tx_ep_.
    return queue_status.status();
  }
  return ZX_OK;
}

void UsbCdcEcm::TakeRxRequestsLocked(std::vector<usb::FidlRequest>& out) {
  while (std::optional<usb::FidlRequest> request = rx_ep_.GetRequest()) {
    rx_requests_in_flight_++;
    out.push_back(std::move(*request));
  }
}

void UsbCdcEcm::MarkOfflineIfRxExhaustedLocked(zx_status_t reason) {
  if (!unbound_ && !endpoints_unbound_ && rx_requests_in_flight_ == 0) {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    if (online_) {
      fdf::warn("All RX buffers parked after status {}; marking link offline",
                zx_status_get_string(reason));
      online_ = false;
      if (ethernet_ifc_.ops) {
        // Hold locks across non-reentrant ethernet_ifc_status() to synchronize with
        // EthernetImplStop().
        ethernet_ifc_status(&ethernet_ifc_, 0);
      }
    }
  }
}

void UsbCdcEcm::UpdateOnlineStatus(bool is_online) {
  std::vector<usb::FidlRequest> rx_to_queue;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_) {
      return;
    }
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    if (!is_online) {
      if (!online_) {
        return;
      }
      fdf::info("No connection to network");
      online_ = false;
      if (ethernet_ifc_.ops) {
        // Hold locks across non-reentrant ethernet_ifc_status() to synchronize with
        // EthernetImplStop().
        ethernet_ifc_status(&ethernet_ifc_, 0);
      }
      return;
    }

    if (!online_) {
      fdf::info("Connected to network");
      online_ = true;
      if (ethernet_ifc_.ops) {
        // Hold locks across non-reentrant ethernet_ifc_status() to synchronize with
        // EthernetImplStop().
        ethernet_ifc_status(&ethernet_ifc_, ETHERNET_STATUS_ONLINE);
      } else {
        fdf::warn("Not connected to ethermac interface");
      }
    }
    TakeRxRequestsLocked(rx_to_queue);
  }
  SubmitRxQueue(std::move(rx_to_queue));
}

void UsbCdcEcm::SubmitRxQueue(std::vector<usb::FidlRequest> rx_to_queue) {
  if (rx_to_queue.empty()) {
    return;
  }

  std::vector<usb::FidlRequest> valid_requests;
  valid_requests.reserve(rx_to_queue.size());
  size_t failed_count = 0;
  zx_status_t failure_status = ZX_OK;
  for (usb::FidlRequest& req : rx_to_queue) {
    if (zx_status_t status = PrepareInRequest(req, rx_ep_, mtu_); status == ZX_OK) {
      valid_requests.push_back(std::move(req));
    } else {
      rx_ep_.PutRequest(std::move(req));
      failed_count++;
      failure_status = status;
    }
  }

  if (!valid_requests.empty()) {
    const size_t queued_count = valid_requests.size();
    fidl::OneWayStatus status = rx_ep_.QueueRequests(std::move(valid_requests));
    if (!status.ok()) {
      // EndpointClient::QueueRequests already returned all requests to rx_ep_.
      failed_count += queued_count;
      failure_status = status.status();
      bool stopped = false;
      {
        fbl::AutoLock lock(&mutex_);
        stopped = unbound_ || endpoints_unbound_;
      }
      if (stopped) {
        fdf::debug("Failed to queue bulk IN requests after stop/unbind: {}",
                   status.FormatDescription());
      } else {
        fdf::warn("Failed to queue bulk IN requests: {}", status.FormatDescription());
      }
    }
  }

  if (failed_count > 0) {
    fbl::AutoLock lock(&mutex_);
    rx_requests_in_flight_ =
        rx_requests_in_flight_ >= failed_count ? rx_requests_in_flight_ - failed_count : 0;
    if (!IsDisconnectOrCanceledUsbStatus(failure_status)) {
      MarkOfflineIfRxExhaustedLocked(failure_status);
    }
  }
}

void UsbCdcEcm::QueueInterruptRequests() {
  std::vector<usb::FidlRequest> requests;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_) {
      return;
    }
    while (std::optional<usb::FidlRequest> req = int_ep_.GetRequest()) {
      requests.push_back(std::move(*req));
    }
    if (requests.empty()) {
      return;
    }
  }

  std::vector<usb::FidlRequest> valid_requests;
  valid_requests.reserve(requests.size());
  for (usb::FidlRequest& req : requests) {
    if (PrepareInRequest(req, int_ep_, int_ep_max_packet_size_) == ZX_OK) {
      valid_requests.push_back(std::move(req));
    } else {
      int_ep_.PutRequest(std::move(req));
    }
  }

  if (!valid_requests.empty()) {
    fidl::OneWayStatus status = int_ep_.QueueRequests(std::move(valid_requests));
    if (!status.ok()) {
      bool stopped = false;
      {
        fbl::AutoLock lock(&mutex_);
        stopped = unbound_ || endpoints_unbound_;
      }
      if (stopped) {
        fdf::debug("Failed to queue interrupt requests after stop/unbind: {}",
                   status.FormatDescription());
      } else {
        fdf::warn("Failed to queue interrupt requests: {}", status.FormatDescription());
      }
    }
  }
}

zx_status_t UsbCdcEcm::EthernetImplQuery(uint32_t options, ethernet_info_t* info) {
  fdf::debug("{} called", __FUNCTION__);

  // No options are supported.
  if (options) {
    fdf::error("Unexpected options (0x{:08x}) to EthernetImplQuery", options);
    return ZX_ERR_INVALID_ARGS;
  }

  *info = {};
  info->mtu = mtu_;
  memcpy(info->mac, mac_addr_.data(), mac_addr_.size());
  info->netbuf_size = eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t));

  return ZX_OK;
}

void UsbCdcEcm::EthernetImplStop() {
  eth::BorrowedOperationQueue<> pending_tx;
  {
    fbl::AutoLock tx_lock(&mutex_);
    {
      fbl::AutoLock ethernet_lock(&ethernet_mutex_);
      ethernet_ifc_.ops = nullptr;
    }
    pending_tx = std::move(pending_tx_queue_);
    while (tx_completions_in_progress_ > 0) {
      tx_completions_done_.Wait(&mutex_);
    }
  }
  // Return queued netbufs while the client that owns their completion callbacks is alive.
  pending_tx.CompleteAll(ZX_ERR_UNAVAILABLE);
}

zx_status_t UsbCdcEcm::EthernetImplStart(const ethernet_ifc_protocol_t* ifc) {
  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  zx_status_t status = ZX_OK;

  if (ethernet_ifc_.ops != nullptr) {
    status = ZX_ERR_ALREADY_BOUND;
  } else {
    ethernet_ifc_ = *ifc;
    ethernet_ifc_status(&ethernet_ifc_, online_ ? ETHERNET_STATUS_ONLINE : 0);
  }

  return status;
}

void UsbCdcEcm::DrainPendingTx() {
  for (;;) {
    eth::BorrowedOperationQueue<> aborted_ops;
    std::vector<std::pair<eth::BorrowedOperation<>, zx_status_t>> completed_ops;
    {
      fbl::AutoLock lock(&mutex_);
      if (unbound_) {
        return;
      }
      if (tx_aborted_ || endpoints_unbound_) {
        aborted_ops = std::move(pending_tx_queue_);
        if (!aborted_ops.is_empty()) {
          tx_completions_in_progress_++;
        }
      } else if (!tx_reset_in_progress_) {
        while (!pending_tx_queue_.is_empty()) {
          std::optional<usb::FidlRequest> req = tx_ep_.GetRequest();
          if (!req.has_value()) {
            break;
          }
          std::optional<eth::BorrowedOperation<>> op = pending_tx_queue_.pop();
          if (!op.has_value()) {
            tx_ep_.PutRequest(std::move(*req));
            break;
          }
          const zx_status_t status = SendRequestLocked(std::move(*req), op->operation());
          completed_ops.emplace_back(std::move(*op), status);
        }
        if (!completed_ops.empty()) {
          tx_completions_in_progress_ += completed_ops.size();
        }
      }
    }

    if (!aborted_ops.is_empty()) {
      aborted_ops.CompleteAll(ZX_ERR_UNAVAILABLE);
      fbl::AutoLock lock(&mutex_);
      ZX_DEBUG_ASSERT(tx_completions_in_progress_ > 0);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      return;
    }

    if (completed_ops.empty()) {
      return;
    }

    const size_t batch_size = completed_ops.size();
    for (auto& [op, status] : completed_ops) {
      op.Complete(status);
    }

    {
      fbl::AutoLock lock(&mutex_);
      ZX_DEBUG_ASSERT(tx_completions_in_progress_ >= batch_size);
      tx_completions_in_progress_ -= batch_size;
      if (tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
    }
  }
}

void UsbCdcEcm::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                    ethernet_impl_queue_tx_callback completion_cb, void* cookie) {
  fdf::trace("{} called", __FUNCTION__);
  eth::BorrowedOperation<> op(netbuf, completion_cb, cookie, sizeof(ethernet_netbuf_t));

  const size_t length = op.operation()->data_size;
  if (length > mtu_ || length == 0 || op.operation()->data_buffer == nullptr) {
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }

  fdf::trace("Sending {} bytes to endpoint 0x{:08x}", length, tx_ep_addr_);

  zx_status_t op_status = ZX_OK;
  {
    fbl::AutoLock lock(&mutex_);

    if (unbound_) {
      lock.release();
      op.Complete(ZX_ERR_IO_NOT_PRESENT);
      return;
    }
    {
      fbl::AutoLock ethernet_lock(&ethernet_mutex_);
      if (ethernet_ifc_.ops == nullptr) {
        ethernet_lock.release();
        lock.release();
        op.Complete(ZX_ERR_BAD_STATE);
        return;
      }
    }

    if (tx_aborted_ || endpoints_unbound_) {
      lock.release();
      op.Complete(ZX_ERR_UNAVAILABLE);
      return;
    }

    if (tx_reset_in_progress_ || !pending_tx_queue_.is_empty()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }

    std::optional<usb::FidlRequest> request = tx_ep_.GetRequest();
    if (!request.has_value()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }

    op_status = SendRequestLocked(std::move(*request), op.operation());
    tx_completions_in_progress_++;
  }

  op.Complete(op_status);

  {
    fbl::AutoLock lock(&mutex_);
    ZX_DEBUG_ASSERT(tx_completions_in_progress_ > 0);
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
  }
}

uint16_t UsbCdcEcm::rx_packet_filter_for_testing() const {
  fbl::AutoLock lock(&packet_filter_mutex_);
  return rx_packet_filter_;
}

zx_status_t UsbCdcEcm::EthernetImplSetParam(uint32_t param, int32_t value, const uint8_t* data,
                                            size_t data_size) {
  fdf::debug("{} called", __FUNCTION__);
  zx_status_t status;

  switch (param) {
    case ETHERNET_SETPARAM_PROMISC:
      status =
          SetPacketFilterMode(fdescriptor::kCdcPacketTypePromiscuous, static_cast<bool>(value));
      break;
    default:
      status = ZX_ERR_NOT_SUPPORTED;
  }

  return status;
}

zx_status_t UsbCdcEcm::SetPacketFilterMode(uint16_t mode, bool on) {
  fbl::AutoLock lock(&packet_filter_mutex_);
  zx_status_t status = ZX_OK;
  uint16_t bits = rx_packet_filter_;

  if (on) {
    bits |= mode;
  } else {
    bits &= ~mode;
  }

  // Hold packet_filter_mutex_ across ControlOut() (which never re-enters
  // UsbCdcEcm) so concurrent SetParam() callers serialize wire updates with
  // rx_packet_filter_.
  status = ControlOut(kClassInterfaceOut,
                      fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter), bits,
                      comm_intf_num_);

  if (status != ZX_OK) {
    if (status == ZX_ERR_IO_NOT_PRESENT) {
      fdf::debug("Set packet filter aborted on disconnect: {}", zx_status_get_string(status));
    } else {
      fdf::error("Set packet filter failed: {}", status);
    }
    return status;
  }
  rx_packet_filter_ = bits;
  return status;
}

void UsbCdcEcm::HandleInterrupt(std::span<const uint8_t> data) {
  if (data.size() < sizeof(usb_cdc_notification_t)) {
    fdf::debug("Ignored interrupt (size = {})", data.size());
    return;
  }

  usb_cdc_notification_t usb_req = {};
  std::memcpy(&usb_req, data.data(), sizeof(usb_cdc_notification_t));

  if (usb_req.bmRequestType == kClassInterfaceIn &&
      usb_req.bNotification == fdescriptor::CdcNotification::kNetworkConnection) {
    UpdateOnlineStatus(usb_req.wValue != 0);
  } else if (usb_req.bmRequestType == kClassInterfaceIn &&
             usb_req.bNotification == fdescriptor::CdcNotification::kConnectionSpeedChange) {
    // Per USB Class Definitions for Communications Devices (CDC) v1.2, Section 6.3.2
    // ("ConnectionSpeedChange", Table 69 & Table 70), wLength is 8 and the 8-byte
    // ConnectionSpeedChange data structure carries two 32-bit little-endian bit rates
    // (DLBitRate followed by ULBitRate). The ethermac driver doesn't care about speed changes, so
    // even though we track this information, it's currently unused.
    const uint16_t notif_length = letoh16(usb_req.wLength);
    if (notif_length != 8 || data.size() < sizeof(usb_cdc_speed_change_notification_t)) {
      fdf::error("Invalid size (wLength={}, actual={}) for CONNECTION_SPEED_CHANGE notification",
                 notif_length, data.size());
      return;
    }

    // Data immediately follows notification in packet: the downlink rate, then the uplink rate.
    usb_cdc_speed_change_notification_t speed_change = {};
    std::memcpy(&speed_change, data.data(), sizeof(speed_change));
    const uint32_t new_ds_bps = letoh32(speed_change.downlink_br);
    const uint32_t new_us_bps = letoh32(speed_change.uplink_br);

    if (new_us_bps != us_bps_.load(std::memory_order_relaxed)) {
      fdf::info("Connection speed change... upstream bits/s: {}", new_us_bps);
      us_bps_.store(new_us_bps, std::memory_order_relaxed);
    }
    if (new_ds_bps != ds_bps_.load(std::memory_order_relaxed)) {
      fdf::info("Connection speed change... downstream bits/s: {}", new_ds_bps);
      ds_bps_.store(new_ds_bps, std::memory_order_relaxed);
    }
  } else {
    fdf::error("Ignored interrupt (type = {}, request = {})", usb_req.bmRequestType,
               usb_req.bNotification);
  }
}

void UsbCdcEcm::InterruptComplete(std::vector<fendpoint::Completion> completions) {
  std::vector<usb::FidlRequest> to_requeue;
  to_requeue.reserve(completions.size());
  bool saw_terminal = false;
  bool needs_reset = false;

  for (fendpoint::Completion& completion : completions) {
    auto& req_opt = completion.request();
    if (!req_opt.has_value()) {
      fdf::error("InterruptComplete received completion without request");
      continue;
    }
    usb::FidlRequest request(std::move(*req_opt));
    zx::result<ResolvedSingleVmoBuffer> resolved = ResolveSingleVmoBuffer(request, int_ep_);
    if (resolved.is_error()) {
      fdf::error("InterruptComplete received malformed request buffer; dropping request");
      continue;
    }
    const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t transfer_size = completion.transfer_size().value_or(0);

    bool stopped = false;
    {
      fbl::AutoLock lock(&mutex_);
      stopped = unbound_ || endpoints_unbound_;
    }
    if (stopped || saw_terminal) {
      int_ep_.PutRequest(std::move(request));
      continue;
    }

    if (response_status == ZX_OK) {
      zx::result<std::span<const uint8_t>> buffer =
          InvalidateInBuffer(*resolved, int_ep_max_packet_size_, transfer_size);
      if (buffer.is_ok()) {
        HandleInterrupt(*buffer);
      } else {
        fdf::error("InterruptComplete failed to invalidate buffer: {}", buffer);
      }
      to_requeue.push_back(std::move(request));
    } else if (IsTerminalUsbStatus(response_status)) {
      if (IsDisconnectOrCanceledUsbStatus(response_status)) {
        fdf::debug("Terminating interrupt handling: {}", zx_status_get_string(response_status));
      } else {
        fdf::warn("Terminating interrupt handling: {}", zx_status_get_string(response_status));
      }
      saw_terminal = true;
      int_ep_.PutRequest(std::move(request));
    } else if (IsNonRetryableUsbStatus(response_status)) {
      fdf::error("Non-retryable interrupt error; stopping interrupt polling: {}",
                 zx_status_get_string(response_status));
      saw_terminal = true;
      int_ep_.PutRequest(std::move(request));
    } else if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      needs_reset = true;
      to_requeue.push_back(std::move(request));
    } else {
      fdf::error("Error waiting for interrupt - ignoring: {}",
                 zx_status_get_string(response_status));
      to_requeue.push_back(std::move(request));
    }
  }

  if (to_requeue.empty()) {
    return;
  }

  auto park_all = [&] {
    for (usb::FidlRequest& req : to_requeue) {
      int_ep_.PutRequest(std::move(req));
    }
  };

  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_ || saw_terminal) {
      park_all();
      return;
    }
  }

  if (needs_reset) {
    fdf::debug("Resetting interrupt endpoint");
    const zx_status_t reset_status = ResetEndpoint(int_ep_addr_);
    if (!IsEndpointResetOk(reset_status)) {
      if (IsDisconnectOrCanceledUsbStatus(reset_status)) {
        fdf::debug("Failed to reset interrupt endpoint: {}", zx_status_get_string(reset_status));
      } else {
        fdf::warn("Failed to reset interrupt endpoint: {}", zx_status_get_string(reset_status));
      }
      park_all();
      return;
    }
  }

  std::vector<usb::FidlRequest> valid_requests;
  valid_requests.reserve(to_requeue.size());
  for (usb::FidlRequest& req : to_requeue) {
    if (PrepareInRequest(req, int_ep_, int_ep_max_packet_size_) == ZX_OK) {
      valid_requests.push_back(std::move(req));
    } else {
      int_ep_.PutRequest(std::move(req));
    }
  }

  if (!valid_requests.empty()) {
    fidl::OneWayStatus status = int_ep_.QueueRequests(std::move(valid_requests));
    if (!status.ok()) {
      bool stopped = false;
      {
        fbl::AutoLock lock(&mutex_);
        stopped = unbound_ || endpoints_unbound_;
      }
      if (stopped) {
        fdf::debug("Failed to re-queue interrupt requests after stop/unbind: {}",
                   status.FormatDescription());
      } else {
        fdf::warn("Failed to re-queue interrupt requests: {}", status.FormatDescription());
      }
    }
  }
}

zx_status_t UsbCdcEcm::Init() {
  fdf::debug("Starting {}", __FUNCTION__);

  // Find the CDC descriptors and endpoints.
  auto parser = UsbCdcDescriptorParser::Parse(usb_.borrow());
  if (parser.is_error()) {
    fdf::error("Failed to parse usb descriptor: {}", parser);
    return parser.error_value();
  }

  mtu_ = parser->GetMtu();
  if (mtu_ == 0) {
    fdf::error("Invalid MTU of 0");
    return ZX_ERR_NOT_SUPPORTED;
  }
  if (mtu_ > kMaxTxBufferSize) {
    fdf::error("MTU {} exceeds max TX buffer size {}", mtu_, kMaxTxBufferSize);
    return ZX_ERR_NO_MEMORY;
  }
  if (parser->GetInterruptEndpoint().max_packet_size == 0) {
    fdf::error("Invalid interrupt endpoint max_packet_size of 0");
    return ZX_ERR_NOT_SUPPORTED;
  }

  comm_intf_num_ = parser->GetCommInterface().number;

  // Initialize context.
  if (zx_status_t status = ControlOut(
          kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter),
          kEthernetInitialPacketFilter, comm_intf_num_);
      status != ZX_OK) {
    fdf::error("Failed to set initial packet filter: {}", zx_status_get_string(status));
    return status;
  }
  {
    fbl::AutoLock lock(&packet_filter_mutex_);
    rx_packet_filter_ = kEthernetInitialPacketFilter;
  }

  // Parse endpoint information.
  const EcmEndpoint int_endpoint = parser->GetInterruptEndpoint();
  const EcmEndpoint tx_endpoint = parser->GetTxEndpoint();
  const EcmEndpoint rx_endpoint = parser->GetRxEndpoint();
  int_ep_addr_ = int_endpoint.addr;
  int_ep_max_packet_size_ = int_endpoint.max_packet_size;
  tx_ep_addr_ = tx_endpoint.addr;
  rx_ep_addr_ = rx_endpoint.addr;

  EcmInterface default_ifc = parser->GetDefaultInterface();
  EcmInterface data_ifc = parser->GetDataInterface();

  mac_addr_ = parser->GetMacAddress();

  rx_endpoint_delay_.store(kEthernetInitialRecvDelay, std::memory_order_relaxed);
  tx_endpoint_delay_.store(kEthernetInitialTransmitDelay, std::memory_order_relaxed);

  // Reset by selecting default interface followed by data interface. We can't start queueing
  // transactions until this is complete.
  if (zx_status_t status = SetInterface(default_ifc.number, default_ifc.alternate_setting);
      status != ZX_OK) {
    fdf::warn("Failed to select default interface {} alt {}: {}", default_ifc.number,
              default_ifc.alternate_setting, zx_status_get_string(status));
  }
  if (zx_status_t status = SetInterface(data_ifc.number, data_ifc.alternate_setting);
      status != ZX_OK) {
    fdf::warn("Failed to select data interface {} alt {}: {}", data_ifc.number,
              data_ifc.alternate_setting, zx_status_get_string(status));
  }

  auto init_ep = [this](usb::EndpointClient<UsbCdcEcm>& ep, uint8_t addr, const char* name,
                        size_t req_count, size_t req_size) -> zx_status_t {
    const zx_status_t ep_status = ep.Init(addr, usb_, dispatcher());
    if (ep_status != ZX_OK) {
      fdf::error("Failed to init {} endpoint (0x{:02x}): {}", name, addr,
                 zx_status_get_string(ep_status));
      return ep_status;
    }
    ep.SetOnUnbind([this, name](fidl::UnbindInfo info) { OnEndpointUnbind(name, info); });
    const size_t actual = ep.AddRequests(req_count, req_size);
    if (actual != req_count) {
      fdf::error("Failed to allocate {} requests for {} endpoint (got {})", req_count, name,
                 actual);
      return ZX_ERR_NO_MEMORY;
    }
    return ZX_OK;
  };

  if (zx_status_t status = init_ep(int_ep_, int_ep_addr_, "interrupt", 1, int_ep_max_packet_size_);
      status != ZX_OK) {
    return status;
  }

  const size_t tx_count = std::min(kMaxTxRequests, kMaxTxBufferSize / mtu_);
  if (zx_status_t status = init_ep(tx_ep_, tx_ep_addr_, "bulk OUT", tx_count, mtu_);
      status != ZX_OK) {
    return status;
  }

  const size_t rx_count = std::min(kMaxRxRequests, kMaxRxBufferSize / mtu_);
  if (zx_status_t status = init_ep(rx_ep_, rx_ep_addr_, "bulk IN", rx_count, mtu_);
      status != ZX_OK) {
    return status;
  }

  return ZX_OK;
}

zx::result<> UsbCdcEcm::Start(fdf::DriverContext context) {
  fdf::debug("Starting {}", __FUNCTION__);

  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  zx::result usb_fidl = incoming->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.take_error();
  }
  usb_ = std::move(*usb_fidl);

  // When bound to an Interface Association Descriptor (BIND_PROTOCOL.INTERFACE_ASSOCIATION),
  // usb-composite already includes both the communications and CDC data interfaces in usb_'s
  // descriptor list. Only claim additional interfaces when bound to the standalone communications
  // interface (BIND_PROTOCOL.INTERFACE).
  zx::result<bool> has_cdc_data = HasCdcDataInterface(usb_.borrow());
  if (has_cdc_data.is_error()) {
    fdf::error("Failed to inspect USB descriptors: {}", has_cdc_data);
    return has_cdc_data.take_error();
  }
  if (!*has_cdc_data) {
    zx::result<ddk::UsbCompositeProtocolClient> usb_composite_client =
        compat::ConnectBanjo<ddk::UsbCompositeProtocolClient>(incoming);
    if (usb_composite_client.is_error()) {
      fdf::error("Failed to connect to USB composite banjo protocol: {}", usb_composite_client);
      return usb_composite_client.take_error();
    }
    if (!usb_composite_client->is_valid()) {
      fdf::error("Received invalid USB composite banjo protocol client");
      return zx::error(ZX_ERR_PROTOCOL_NOT_SUPPORTED);
    }

    if (zx_status_t status = ClaimCdcDataInterfaces(*usb_composite_client); status != ZX_OK) {
      fdf::error("Failed to claim additional interfaces: {}", zx::make_result(status));
      return zx::error(status);
    }
  }

  auto close_endpoints = fit::defer([this] {
    int_ep_.Close();
    rx_ep_.Close();
    tx_ep_.Close();
  });

  if (zx_status_t status = Init(); status != ZX_OK) {
    fdf::error("Failed to initialize device: {}", zx::make_result(status));
    return zx::error(status);
  }

  // Serve the EthernetImpl banjo protocol to the child node through the compat device server.
  compat::DeviceServer::BanjoConfig banjo_config;
  banjo_config.callbacks[ZX_PROTOCOL_ETHERNET_IMPL] = banjo_server_.callback();

  device_server_.Initialize(std::string(kChildNodeName), std::nullopt, std::move(banjo_config));
  if (zx_status_t status = device_server_.Serve(dispatcher(), outgoing().get()); status != ZX_OK) {
    fdf::error("Failed to serve compat device server: {}", zx::make_result(status));
    return zx::error(status);
  }

  const std::array<fuchsia_driver_framework::NodeProperty2, 1> properties = {
      fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,ethernet-impl"),
  };
  std::vector<fuchsia_driver_framework::Offer> offers = device_server_.CreateOffers2();

  zx::result child = AddChild(kChildNodeName, properties, offers);
  if (child.is_error()) {
    fdf::error("Error adding child node: {}", child);
    return child.take_error();
  }
  child_ = std::move(child.value());

  close_endpoints.cancel();
  QueueInterruptRequests();
  return zx::ok();
}

void UsbCdcEcm::ReadComplete(std::vector<fendpoint::Completion> completions) {
  std::vector<usb::FidlRequest> rx_to_requeue;
  rx_to_requeue.reserve(completions.size());
  bool saw_ok = false;
  bool saw_disconnect_or_canceled = false;
  bool saw_park_error = false;
  zx_status_t park_error_status = ZX_OK;
  bool needs_rx_reset = false;
  size_t io_invalid_count = 0;

  for (fendpoint::Completion& completion : completions) {
    auto& req_opt = completion.request();
    if (!req_opt.has_value()) {
      fdf::error("ReadComplete received completion without request");
      fbl::AutoLock lock(&mutex_);
      if (rx_requests_in_flight_ > 0) {
        rx_requests_in_flight_--;
      }
      continue;
    }
    usb::FidlRequest request(std::move(*req_opt));
    zx::result<ResolvedSingleVmoBuffer> resolved = ResolveSingleVmoBuffer(request, rx_ep_);
    if (resolved.is_error()) {
      fdf::error("ReadComplete received malformed request buffer; dropping request");
      fbl::AutoLock lock(&mutex_);
      if (rx_requests_in_flight_ > 0) {
        rx_requests_in_flight_--;
      }
      continue;
    }

    const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
    const size_t transfer_size = completion.transfer_size().value_or(0);

    if (response_status != ZX_OK) {
      fdf::debug("ReadComplete called with status {}", zx_status_get_string(response_status));
    }

    bool stopped = false;
    {
      fbl::AutoLock lock(&mutex_);
      stopped = unbound_ || endpoints_unbound_;
    }

    if (stopped || saw_disconnect_or_canceled || IsTerminalUsbStatus(response_status) ||
        IsNonRetryableUsbStatus(response_status)) {
      if (IsDisconnectOrCanceledUsbStatus(response_status)) {
        saw_disconnect_or_canceled = true;
      } else if (!stopped && !saw_disconnect_or_canceled) {
        fdf::warn("USB request status: {}", zx_status_get_string(response_status));
        saw_park_error = true;
        if (park_error_status == ZX_OK) {
          park_error_status = response_status;
        }
      }
      // Do not immediately re-arm freshly parked buffers from an earlier ZX_OK in this batch.
      saw_ok = false;
      fbl::AutoLock lock(&mutex_);
      if (rx_requests_in_flight_ > 0) {
        rx_requests_in_flight_--;
      }
      rx_ep_.PutRequest(std::move(request));
      if (!saw_disconnect_or_canceled && !IsDisconnectOrCanceledUsbStatus(response_status)) {
        MarkOfflineIfRxExhaustedLocked(response_status);
      }
      continue;
    }

    if (response_status == ZX_ERR_IO_REFUSED) {
      needs_rx_reset = true;
    } else if (response_status == ZX_ERR_IO_INVALID) {
      io_invalid_count++;
      needs_rx_reset = true;
    } else if (response_status == ZX_OK) {
      zx::result<std::span<const uint8_t>> buffer =
          InvalidateInBuffer(*resolved, mtu_, transfer_size);
      if (buffer.is_ok()) {
        saw_ok = true;
        fbl::AutoLock ethernet_lock(&ethernet_mutex_);
        if (ethernet_ifc_.ops) {
          ethernet_ifc_recv(&ethernet_ifc_, buffer->data(), buffer->size(), 0);
        }
      } else {
        fdf::error("ReadComplete failed to invalidate buffer: {}", buffer);
      }
    } else {
      fdf::warn("USB request status: {}", zx_status_get_string(response_status));
    }

    rx_to_requeue.push_back(std::move(request));
  }

  if (rx_to_requeue.empty()) {
    return;
  }

  auto park_requeue = [&](bool mark_offline, zx_status_t reason) {
    fbl::AutoLock lock(&mutex_);
    const size_t returned = rx_to_requeue.size();
    for (usb::FidlRequest& req : rx_to_requeue) {
      rx_ep_.PutRequest(std::move(req));
    }
    rx_to_requeue.clear();
    rx_requests_in_flight_ =
        rx_requests_in_flight_ >= returned ? rx_requests_in_flight_ - returned : 0;
    if (mark_offline) {
      MarkOfflineIfRxExhaustedLocked(reason);
    }
  };

  bool should_park = false;
  {
    fbl::AutoLock lock(&mutex_);
    should_park = unbound_ || endpoints_unbound_ || saw_disconnect_or_canceled;
  }
  if (should_park) {
    park_requeue(/*mark_offline=*/false, ZX_OK);
    return;
  }

  if (needs_rx_reset) {
    if (saw_park_error) {
      // A terminal or non-retryable status already occurred in this batch; skip resetting and park
      // the remaining requests instead of requeuing into an inactive/bad endpoint.
      park_requeue(/*mark_offline=*/true, park_error_status);
      return;
    }
    std::optional<uint64_t> last_new_delay;
    for (size_t i = 0; i < io_invalid_count; ++i) {
      if (std::optional<uint64_t> new_delay =
              IncrementDelayCapped(rx_endpoint_delay_, kEthernetRecvDelay, kEthernetMaxRecvDelay)) {
        last_new_delay = new_delay;
      }
    }
    if (last_new_delay.has_value()) {
      fdf::debug("Slowing down RX requests to {} usec", *last_new_delay);
    }
    fdf::debug("Resetting receive endpoint");
    const zx_status_t reset_status = ResetEndpoint(rx_ep_addr_);
    if (!IsEndpointResetOk(reset_status)) {
      if (IsDisconnectOrCanceledUsbStatus(reset_status)) {
        fdf::debug("Failed to reset receive endpoint: {}", zx_status_get_string(reset_status));
      } else {
        fdf::warn("Failed to reset receive endpoint: {}", zx_status_get_string(reset_status));
      }
      park_requeue(/*mark_offline=*/!IsDisconnectOrCanceledUsbStatus(reset_status), reset_status);
      return;
    }
  }

  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_) {
      should_park = true;
    } else if (saw_ok && !saw_park_error && !rx_ep_.RequestsEmpty()) {
      fbl::AutoLock ethernet_lock(&ethernet_mutex_);
      if (online_) {
        TakeRxRequestsLocked(rx_to_requeue);
      }
    }
  }
  if (should_park) {
    park_requeue(/*mark_offline=*/false, ZX_OK);
    return;
  }

  if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
      rx_delay_us > 0) {
    zx_nanosleep(zx_deadline_after(ZX_USEC(rx_delay_us)));
  }
  SubmitRxQueue(std::move(rx_to_requeue));
}

void UsbCdcEcm::WriteComplete(std::vector<fendpoint::Completion> completions) {
  std::vector<usb::FidlRequest> returned_reqs;
  returned_reqs.reserve(completions.size());

  size_t io_invalid_count = 0;
  bool saw_io_refused = false;
  bool saw_terminal = false;
  bool saw_non_retryable = false;
  zx_status_t abort_status = ZX_OK;
  zx_status_t transient_status = ZX_OK;

  for (fendpoint::Completion& completion : completions) {
    auto& req_opt = completion.request();
    if (!req_opt.has_value()) {
      fdf::error("WriteComplete received completion without request");
      continue;
    }
    usb::FidlRequest request(std::move(*req_opt));
    if (ResolveSingleVmoBuffer(request, tx_ep_).is_error()) {
      fdf::error("WriteComplete received malformed request buffer; dropping request");
      continue;
    }
    returned_reqs.push_back(std::move(request));

    const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
    if (response_status == ZX_ERR_IO_REFUSED) {
      saw_io_refused = true;
    } else if (response_status == ZX_ERR_IO_INVALID) {
      io_invalid_count++;
    } else if (IsTerminalUsbStatus(response_status)) {
      saw_terminal = true;
      if (abort_status == ZX_OK) {
        abort_status = response_status;
      }
    } else if (IsNonRetryableUsbStatus(response_status)) {
      saw_non_retryable = true;
      if (abort_status == ZX_OK) {
        abort_status = response_status;
      }
    } else if (response_status != ZX_OK && transient_status == ZX_OK) {
      transient_status = response_status;
    }
  }

  bool needs_reset = false;
  bool log_tx_abort = false;
  std::optional<uint64_t> last_new_delay;
  eth::BorrowedOperationQueue<> transient_aborted_ops;
  {
    fbl::AutoLock tx_lock(&mutex_);
    if (saw_terminal || saw_non_retryable) {
      const bool was_tx_aborted = tx_aborted_;
      tx_aborted_ = true;
      log_tx_abort =
          !was_tx_aborted && !unbound_ && (saw_non_retryable || abort_status == ZX_ERR_BAD_STATE);
    } else if (!unbound_ && !endpoints_unbound_ && !tx_aborted_) {
      if (transient_status != ZX_OK) {
        // Drop pre-batch queued TX frames on unclassified non-ZX_OK errors
        // (e.g., xHCI ZX_ERR_IO / ZX_ERR_NO_MEMORY), including mixed reset
        // batches, to avoid draining a backlog into a desynced ring or
        // exhausted allocator; leave tx_aborted_ clear so later
        // EthernetImplQueueTx() calls can recover.
        transient_aborted_ops = std::move(pending_tx_queue_);
        if (!transient_aborted_ops.is_empty()) {
          tx_completions_in_progress_++;
        }
      }
      if (saw_io_refused || io_invalid_count > 0) {
        for (size_t i = 0; i < io_invalid_count; ++i) {
          if (std::optional<uint64_t> new_delay = IncrementDelayCapped(
                  tx_endpoint_delay_, kEthernetTransmitDelay, kEthernetMaxTransmitDelay)) {
            last_new_delay = new_delay;
          }
        }
        tx_reset_in_progress_ = true;
        needs_reset = true;
      }
    }
    if (!needs_reset) {
      for (usb::FidlRequest& req : returned_reqs) {
        tx_ep_.PutRequest(std::move(req));
      }
      returned_reqs.clear();
    }
  }

  if (last_new_delay.has_value()) {
    fdf::debug("Slowing down TX requests to {} usec", *last_new_delay);
  }

  if (!transient_aborted_ops.is_empty()) {
    fdf::warn("Transient TX error ({}); aborting queued TX frames",
              zx_status_get_string(transient_status));
    transient_aborted_ops.CompleteAll(ZX_ERR_UNAVAILABLE);
    fbl::AutoLock tx_lock(&mutex_);
    ZX_DEBUG_ASSERT(tx_completions_in_progress_ > 0);
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
  }

  if (needs_reset) {
    const bool reset_ok = ResetTxEndpoint();
    fbl::AutoLock tx_lock(&mutex_);
    tx_reset_in_progress_ = false;
    for (usb::FidlRequest& req : returned_reqs) {
      tx_ep_.PutRequest(std::move(req));
    }
    returned_reqs.clear();
    if (!reset_ok) {
      tx_aborted_ = true;
    }
  }

  if (log_tx_abort) {
    fdf::warn("Transmit completion error ({}); aborting any pending TX",
              zx_status_get_string(abort_status));
  }

  DrainPendingTx();
}

}  // namespace usb_cdc_ecm

FUCHSIA_DRIVER_EXPORT2(usb_cdc_ecm::UsbCdcEcm);
