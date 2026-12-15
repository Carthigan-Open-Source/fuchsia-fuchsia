// Copyright 2022 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm.h"

#include <endian.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/composite/c/banjo.h>
#include <fuchsia/hardware/usb/composite/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/operation/ethernet.h>
#include <sys/types.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>
#include <zircon/types.h>

#include <algorithm>
#include <atomic>
#include <cinttypes>
#include <optional>
#include <tuple>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <usb/cdc.h>
#include <usb/descriptors.h>
#include <usb/request-cpp.h>
#include <usb/usb-request.h>

#include "src/connectivity/ethernet/drivers/usb-cdc-ecm/usb-cdc-ecm-lib.h"

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

// The maximum amount of memory we are willing to allocate to transaction buffers
constexpr size_t kMaxTxBufferSize = 32768;
constexpr size_t kMaxRxBufferSize = (1500 * 2048);
static_assert(kMaxTxBufferSize <= kMaxRxBufferSize);
// Cap per-endpoint USB request counts so small non-zero MTUs cannot exhaust
// system VMO handles or VMAR space.
constexpr size_t kMaxTxRequests = 64;
constexpr size_t kMaxRxRequests = 2048;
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

// Steps |delay_us| up by |step|, saturating at |max|. Returns the new delay if
// it increased, or std::nullopt if |delay_us| was already at |max|.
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

// Tracks synchronous inline UsbReadComplete() re-entry during an active
// usb_.RequestQueue() call on the same thread so inline errors park instead of
// recursing unboundedly.
thread_local usb_cdc_ecm::UsbCdcEcm* g_inline_rx_submit_driver = nullptr;

// Statuses indicating expected disconnect or teardown cancellation.
bool IsDisconnectOrCanceledUsbStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_PEER_CLOSED;
}

// Statuses indicating the device or endpoint pipe is torn down or disconnected.
bool IsTerminalUsbStatus(zx_status_t status) {
  return IsDisconnectOrCanceledUsbStatus(status) || status == ZX_ERR_BAD_STATE;
}

// Statuses indicating an invalid or unsupported request/endpoint or inactive
// transfer ring; must not be retried.
bool IsNonRetryableUsbStatus(zx_status_t status) {
  return status == ZX_ERR_INVALID_ARGS || status == ZX_ERR_NOT_SUPPORTED ||
         status == ZX_ERR_INTERNAL;
}

// xHCI returns ZX_ERR_INVALID_ARGS when an endpoint is not marked stalled (for
// example, on ZX_ERR_IO_INVALID or trailing completions after a prior reset; it
// also uses ZX_ERR_INVALID_ARGS for invalid device/endpoint arguments).
// Treat other non-OK statuses (such as ZX_ERR_NOT_SUPPORTED, which cannot clear
// a host-side halt, or hardware errors) as failed resets.
bool IsEndpointResetOk(zx_status_t status) {
  return status == ZX_OK || status == ZX_ERR_INVALID_ARGS;
}

}  // namespace

namespace usb_cdc_ecm {

static bool WantInterface(usb_interface_descriptor_t* intf, void* arg) {
  return intf->b_interface_class == fidl::ToUnderlying(fdescriptor::UsbClass::kCdc);
}

static bool HasCdcDataInterface(usb::UsbDevice& usb) {
  std::optional<usb::InterfaceList> interfaces;
  if (usb::InterfaceList::Create(usb, /*skip_alt=*/true, &interfaces) != ZX_OK) {
    return false;
  }
  for (const usb::Interface& interface : *interfaces) {
    if (interface.descriptor()->b_interface_class ==
        fidl::ToUnderlying(fdescriptor::UsbClass::kCdc)) {
      return true;
    }
  }
  return false;
}

void UsbCdcEcm::Stop(fdf::StopCompleter completer) {
  int_wait_.Cancel();

  {
    fbl::AutoLock tx_lock(&mutex_);
    unbound_ = true;
    while (rx_requeues_in_progress_ > 0) {
      rx_requeues_done_.Wait(&mutex_);
    }
    // EthernetImplStop() returns the client's netbufs. Anything still queued belongs to a client
    // that is already gone, so release it without calling its completion callback.
    while (auto op = pending_tx_queue_.pop()) {
      std::ignore = op->take();
    }
  }

  // Cancel all pending USB transfers outside mutex_ so completions can acquire mutex_.
  auto cancel_all = [this](const std::optional<EcmEndpoint>& endpoint) {
    if (!endpoint.has_value()) {
      return;
    }
    if (zx_status_t status = usb_.CancelAll(endpoint->addr); status != ZX_OK) {
      fdf::warn("Failed to cancel transfers on endpoint 0x{:02x}: {}", endpoint->addr,
                zx_status_get_string(status));
    }
  };
  cancel_all(int_endpoint_);
  cancel_all(rx_endpoint_);
  cancel_all(tx_endpoint_);

  {
    fbl::AutoLock lock(&mutex_);
    if (in_flight_requests_ > 0) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }
  completer(zx::ok());
}

bool UsbCdcEcm::ResetTxEndpoint() {
  ZX_ASSERT(tx_endpoint_.has_value());
  fdf::debug("Resetting transmit endpoint");
  const zx_status_t status = usb_.ResetEndpoint(tx_endpoint_->addr);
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

std::optional<fdf::StopCompleter> UsbCdcEcm::TakeStopCompleterOnLastRequestLocked() {
  ZX_DEBUG_ASSERT(in_flight_requests_ > 0);
  if (--in_flight_requests_ == 0 && stop_completer_.has_value()) {
    return std::exchange(stop_completer_, std::nullopt);
  }
  return std::nullopt;
}

void UsbCdcEcm::TakeRxRequestsLocked(usb::RequestQueue<void>* out) {
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  while (auto request = rx_request_pool_.Get(request_size)) {
    in_flight_requests_++;
    rx_requests_in_flight_++;
    out->push(*std::move(request));
  }
}

void UsbCdcEcm::UpdateOnlineStatus(bool is_online) {
  usb::RequestQueue<void> rx_to_queue;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_) {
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
        // Hold locks across non-reentrant ethernet_ifc_status() to synchronize
        // with EthernetImplStop().
        ethernet_ifc_status(&ethernet_ifc_, 0);
      }
      return;
    }

    if (!online_) {
      fdf::info("Connected to network");
      online_ = true;
      if (ethernet_ifc_.ops) {
        // Hold locks across non-reentrant ethernet_ifc_status() to synchronize
        // with EthernetImplStop().
        ethernet_ifc_status(&ethernet_ifc_, ETHERNET_STATUS_ONLINE);
      } else {
        fdf::warn("Not connected to ethermac interface");
      }
    }
    TakeRxRequestsLocked(&rx_to_queue);
    if (!rx_to_queue.is_empty()) {
      // Keep Stop() from cancelling RX until SubmitRxQueue() finishes.
      rx_requeues_in_progress_++;
    }
  }
  SubmitRxQueue(std::move(rx_to_queue));
}

void UsbCdcEcm::SubmitRxQueue(usb::RequestQueue<void> rx_to_queue) {
  if (rx_to_queue.is_empty()) {
    return;
  }
  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<UsbCdcEcm*>(ctx)->UsbReadComplete(request);
      },
      .ctx = this,
  };
  // Queued without mutex_ and ethernet_mutex_: parent interfaces (such as
  // usb-composite's UsbInterface on error/teardown) may invoke completions
  // synchronously inline regardless of request->direct.
  {
    auto* prev = std::exchange(g_inline_rx_submit_driver, this);
    auto restore = fit::defer([prev] { g_inline_rx_submit_driver = prev; });
    while (auto request = rx_to_queue.pop()) {
      usb_.RequestQueue(request->take(), &complete);
    }
  }
  fbl::AutoLock lock(&mutex_);
  ZX_DEBUG_ASSERT(rx_requeues_in_progress_ > 0);
  if (--rx_requeues_in_progress_ == 0) {
    rx_requeues_done_.Broadcast();
  }
}

zx_status_t UsbCdcEcm::EthernetImplQuery(uint32_t options, ethernet_info_t* info) {
  fdf::debug("{} called", __FUNCTION__);

  // No options are supported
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

void UsbCdcEcm::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                    ethernet_impl_queue_tx_callback completion_cb, void* cookie) {
  fdf::trace("{} called", __FUNCTION__);
  eth::BorrowedOperation<> op(netbuf, completion_cb, cookie, sizeof(ethernet_netbuf_t));

  size_t length = op.operation()->data_size;
  if (length > mtu_ || length == 0) {
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }

  fdf::trace("Sending {} bytes to endpoint 0x{:08x}", length, tx_endpoint_->addr);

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

  if (tx_aborted_) {
    lock.release();
    op.Complete(ZX_ERR_UNAVAILABLE);
    return;
  }

  if (tx_reset_state_ != TxResetState::kIdle || !pending_tx_queue_.is_empty()) {
    pending_tx_queue_.push(std::move(op));
    return;
  }

  zx_status_t status = SendLocked(op);
  if (status == ZX_ERR_SHOULD_WAIT) {
    pending_tx_queue_.push(std::move(op));
  } else {
    lock.release();
    op.Complete(status);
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
  status = usb_.ControlOut(kClassInterfaceOut,
                           fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter),
                           bits, comm_intf_num_, ZX_TIME_INFINITE, nullptr, 0);

  if (status != ZX_OK) {
    fdf::error("Set packet filter failed: {}", status);
    return status;
  }
  rx_packet_filter_ = bits;
  return status;
}

void UsbCdcEcm::HandleInterrupt(usb::Request<void>& request) {
  if (request.request()->response.actual < sizeof(usb_cdc_notification_t)) {
    fdf::debug("Ignored interrupt (size = {})", request.request()->response.actual);
    return;
  }

  usb_cdc_notification_t usb_req = {};
  ssize_t result = request.CopyFrom(&usb_req, sizeof(usb_cdc_notification_t), 0);
  if (result != static_cast<ssize_t>(sizeof(usb_cdc_notification_t))) {
    fdf::debug("Ignored interrupt (copied {} from request)", result);
    return;
  }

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
    if (notif_length != 8 ||
        request.request()->response.actual < sizeof(usb_cdc_speed_change_notification_t)) {
      fdf::error("Invalid size (wLength={}, actual={}) for CONNECTION_SPEED_CHANGE notification",
                 notif_length, request.request()->response.actual);
      return;
    }

    // Data immediately follows notification in packet: the downlink rate, then the uplink rate.
    usb_cdc_speed_change_notification_t speed_change = {};
    result = request.CopyFrom(&speed_change, sizeof(speed_change), 0);
    if (result != static_cast<ssize_t>(sizeof(speed_change))) {
      fdf::error("Failed to read connection speeds: {}", result);
      return;
    }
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
    return;
  }
}

void UsbCdcEcm::InterruptComplete(usb_request_t* request) {
  int_event_.signal(0, ZX_USER_SIGNAL_0);

  std::optional<fdf::StopCompleter> completer;
  {
    fbl::AutoLock lock(&mutex_);
    if (auto c = TakeStopCompleterOnLastRequestLocked()) {
      completer.emplace(std::move(*c));
    }
  }
  if (completer.has_value()) {
    (*completer)(zx::ok());
  }
}

void UsbCdcEcm::ScheduleInterruptTask(async_dispatcher_t* dispatcher) {
  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* request) -> void {
        static_cast<UsbCdcEcm*>(ctx)->InterruptComplete(request);
      },
      .ctx = this,
  };

  int_event_.signal(ZX_USER_SIGNAL_0, 0);  // clear signal.
  usb_request_t* req = nullptr;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_) {
      return;
    }
    in_flight_requests_++;
    req = interrupt_request_->request();
    int_wait_.Begin(dispatcher);
  }
  usb_.RequestQueue(req, &complete);
}

void UsbCdcEcm::TaskHandler(async_dispatcher_t* dispatcher, async::WaitBase* wait,
                            zx_status_t status, const zx_packet_signal_t* signal) {
  if (status == ZX_ERR_CANCELED) {
    return;
  }

  zx_status_t request_status = interrupt_request_->request()->response.status;
  if (request_status == ZX_OK) {
    HandleInterrupt(interrupt_request_.value());
  } else if (request_status == ZX_ERR_PEER_CLOSED || request_status == ZX_ERR_IO_NOT_PRESENT ||
             request_status == ZX_ERR_CANCELED) {
    fdf::debug("Terminating interrupt handling thread");
    return;
  } else if (request_status == ZX_ERR_IO_REFUSED || request_status == ZX_ERR_IO_INVALID) {
    fdf::debug("Resetting interrupt endpoint");
    usb_.ResetEndpoint(int_endpoint_->addr);
  } else {
    fdf::error("Error waiting for interrupt - ignoring: {}", zx_status_get_string(request_status));
  }

  ScheduleInterruptTask(dispatcher);
}

zx_status_t UsbCdcEcm::Init() {
  fdf::debug("Starting {}", __FUNCTION__);

  // Find the CDC descriptors and endpoints
  auto parser = UsbCdcDescriptorParser::Parse(usb_);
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

  comm_intf_num_ = parser->GetCommInterface().number;

  // Initialize context
  if (zx_status_t status = usb_.ControlOut(
          kClassInterfaceOut, fidl::ToUnderlying(fdescriptor::CdcRequest::kSetEthernetPacketFilter),
          kEthernetInitialPacketFilter, comm_intf_num_, ZX_TIME_INFINITE, nullptr, 0);
      status != ZX_OK) {
    fdf::error("Failed to set initial packet filter: {}", zx_status_get_string(status));
    return status;
  }
  {
    fbl::AutoLock lock(&packet_filter_mutex_);
    rx_packet_filter_ = kEthernetInitialPacketFilter;
  }

  // Parse endpoint information
  int_endpoint_ = parser->GetInterruptEndpoint();
  tx_endpoint_ = parser->GetTxEndpoint();
  rx_endpoint_ = parser->GetRxEndpoint();

  EcmInterface default_ifc = parser->GetDefaultInterface();
  EcmInterface data_ifc = parser->GetDataInterface();

  mac_addr_ = parser->GetMacAddress();

  rx_endpoint_delay_.store(kEthernetInitialRecvDelay, std::memory_order_relaxed);
  tx_endpoint_delay_.store(kEthernetInitialTransmitDelay, std::memory_order_relaxed);

  // Reset by selecting default interface followed by data interface. We can't start
  // queueing transactions until this is complete.
  usb_.SetInterface(default_ifc.number, default_ifc.alternate_setting);
  usb_.SetInterface(data_ifc.number, data_ifc.alternate_setting);

  // Allocate interrupt transaction buffer
  parent_req_size_ = usb_.GetRequestSize();
  if (zx_status_t status =
          usb::Request<void>::Alloc(&interrupt_request_, int_endpoint_->max_packet_size,
                                    int_endpoint_->addr, parent_req_size_);
      status != ZX_OK) {
    return status;
  }

  // Allocate tx and rx transaction buffers.
  fbl::AutoLock lock(&mutex_);

  auto allocate_pool = [this](usb::RequestPool<void>& pool, uint8_t ep_addr, size_t max_buffer_size,
                              size_t max_requests, bool send_zlp) -> zx_status_t {
    const size_t count = std::min(max_requests, max_buffer_size / mtu_);
    for (size_t i = 0; i < count; ++i) {
      std::optional<usb::Request<void>> request;
      if (zx_status_t status = usb::Request<void>::Alloc(&request, mtu_, ep_addr, parent_req_size_);
          status != ZX_OK) {
        return status;
      }
      request->request()->direct = true;
      if (send_zlp) {
        // As per the CDC-ECM spec, we need to send a zero-length packet to signify the end of
        // transmission when the endpoint max packet size is a factor of the total transmission size
        request->request()->header.send_zlp = true;
      }
      pool.Add(*std::move(request));
    }
    return ZX_OK;
  };

  if (zx_status_t status = allocate_pool(tx_request_pool_, tx_endpoint_->addr, kMaxTxBufferSize,
                                         kMaxTxRequests, /*send_zlp=*/true);
      status != ZX_OK) {
    return status;
  }
  if (zx_status_t status = allocate_pool(rx_request_pool_, rx_endpoint_->addr, kMaxRxBufferSize,
                                         kMaxRxRequests, /*send_zlp=*/false);
      status != ZX_OK) {
    return status;
  }

  return ZX_OK;
}

zx::result<> UsbCdcEcm::Start(fdf::DriverContext context) {
  fdf::debug("Starting {}", __FUNCTION__);

  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  zx::result<ddk::UsbProtocolClient> usb_client =
      compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming);
  if (usb_client.is_error()) {
    fdf::error("Failed to connect to USB banjo protocol: {}", usb_client);
    return usb_client.take_error();
  }
  usb_protocol_t usb_proto;
  usb_client->GetProto(&usb_proto);
  usb_ = usb::UsbDevice(&usb_proto);
  if (!usb_.is_valid()) {
    fdf::error("Received invalid USB banjo protocol client");
    return zx::error(ZX_ERR_PROTOCOL_NOT_SUPPORTED);
  }

  // When bound to an Interface Association Descriptor (BIND_PROTOCOL.INTERFACE_ASSOCIATION),
  // usb-composite already includes both the communications and CDC data interfaces in usb_'s
  // descriptor list. Only claim additional interfaces when bound to the standalone communications
  // interface (BIND_PROTOCOL.INTERFACE).
  if (!HasCdcDataInterface(usb_)) {
    zx::result<ddk::UsbCompositeProtocolClient> usb_composite_client =
        compat::ConnectBanjo<ddk::UsbCompositeProtocolClient>(incoming);
    if (usb_composite_client.is_error()) {
      fdf::error("Failed to connect to USB composite banjo protocol: {}", usb_composite_client);
      return usb_composite_client.take_error();
    }
    usb_composite_protocol_t usb_composite;
    usb_composite_client->GetProto(&usb_composite);

    if (zx_status_t status =
            usb_claim_additional_interfaces(&usb_composite, WantInterface, nullptr);
        status != ZX_OK) {
      fdf::error("Failed to claim additional interfaces: {}", zx::make_result(status));
      return zx::error(status);
    }
  }

  zx_status_t status = zx::event::create(0, &int_event_);
  if (status != ZX_OK) {
    fdf::error("Failed to create interrupt event ({})", zx_status_get_string(status));
    return zx::error(status);
  }
  int_wait_.set_object(int_event_.get());
  int_wait_.set_trigger(ZX_USER_SIGNAL_0);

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

  ScheduleInterruptTask(dispatcher());
  return zx::ok();
}

zx_status_t UsbCdcEcm::SendLocked(const eth::BorrowedOperation<void>& op) {
  // Make sure that we can get all of the tx buffers we need to use
  std::optional<usb::Request<>> request;
  request = tx_request_pool_.Get(usb::Request<>::RequestSize(parent_req_size_));
  if (!request.has_value()) {
    return ZX_ERR_SHOULD_WAIT;
  }

  if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
      tx_delay_us > 0) {
    zx_nanosleep(zx_deadline_after(ZX_USEC(tx_delay_us)));
  }

  request->request()->header.length = op.operation()->data_size;
  ssize_t bytes_copied = request->CopyTo(op.operation()->data_buffer, op.operation()->data_size, 0);
  if (bytes_copied < 0) {
    fdf::error("Failed to copy data into send txn (error {})", bytes_copied);
    tx_request_pool_.Add(*std::move(request));
    return ZX_ERR_IO;
  }

  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<UsbCdcEcm*>(ctx)->UsbWriteComplete(request);
      },
      .ctx = this,
  };
  in_flight_requests_++;
  usb_.RequestQueue(request->take(), &complete);
  return ZX_OK;
}

void UsbCdcEcm::UsbReadComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;
  const bool inline_error = g_inline_rx_submit_driver == this && response_status != ZX_OK;

  if (response_status != ZX_OK) {
    fdf::debug("UsbReadComplete called with status {}", zx_status_get_string(response_status));
  }

  auto request_cleanup = fit::defer([this, &request, response_status, inline_error] {
    std::optional<fdf::StopCompleter> completer;
    usb::RequestQueue<void> rx_to_requeue;
    {
      fbl::AutoLock lock(&mutex_);
      if (unbound_ || inline_error || response_status == ZX_ERR_IO_NOT_PRESENT ||
          response_status == ZX_ERR_CANCELED || response_status == ZX_ERR_PEER_CLOSED ||
          response_status == ZX_ERR_BAD_STATE) {
        ZX_DEBUG_ASSERT(rx_requests_in_flight_ > 0);
        rx_requests_in_flight_--;
        rx_request_pool_.Add(std::move(request));
        if (!unbound_ && rx_requests_in_flight_ == 0 && response_status != ZX_ERR_IO_NOT_PRESENT &&
            response_status != ZX_ERR_CANCELED && response_status != ZX_ERR_PEER_CLOSED) {
          fbl::AutoLock ethernet_lock(&ethernet_mutex_);
          if (online_) {
            fdf::warn("All RX buffers parked after status {}; marking link offline",
                      zx_status_get_string(response_status));
            online_ = false;
            if (ethernet_ifc_.ops) {
              // Hold locks across non-reentrant ethernet_ifc_status() to
              // synchronize with EthernetImplStop().
              ethernet_ifc_status(&ethernet_ifc_, 0);
            }
          }
        }
        if (auto c = TakeStopCompleterOnLastRequestLocked()) {
          completer.emplace(std::move(*c));
        }
      } else {
        rx_to_requeue.push(std::move(request));
        if (response_status == ZX_OK && !rx_request_pool_.is_empty()) {
          fbl::AutoLock ethernet_lock(&ethernet_mutex_);
          if (online_) {
            TakeRxRequestsLocked(&rx_to_requeue);
          }
        }
        // Stop() waits for in-progress requeues before cancelling endpoints.
        rx_requeues_in_progress_++;
      }
    }
    if (!rx_to_requeue.is_empty()) {
      if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
          rx_delay_us > 0) {
        zx_nanosleep(zx_deadline_after(ZX_USEC(rx_delay_us)));
      }
      SubmitRxQueue(std::move(rx_to_requeue));
    }
    if (completer.has_value()) {
      (*completer)(zx::ok());
    }
  });

  if (response_status == ZX_ERR_IO_NOT_PRESENT) {
    fdf::warn("USB device not present");
    return;
  }
  if (response_status == ZX_ERR_CANCELED || response_status == ZX_ERR_PEER_CLOSED) {
    return;
  }

  if (response_status == ZX_ERR_IO_REFUSED) {
    fdf::debug("Resetting receive endpoint");
    usb_.ResetEndpoint(rx_endpoint_->addr);
    return;
  }
  if (response_status == ZX_ERR_IO_INVALID) {
    if (std::optional<uint64_t> new_delay =
            IncrementDelayCapped(rx_endpoint_delay_, kEthernetRecvDelay, kEthernetMaxRecvDelay)) {
      fdf::debug("Slowing down RX requests to {} usec", *new_delay);
    }
    fdf::debug("Resetting receive endpoint");
    usb_.ResetEndpoint(rx_endpoint_->addr);
    return;
  }
  if (response_status != ZX_OK) {
    fdf::warn("USB request status: {}", zx_status_get_string(response_status));
    return;
  }

  void* read_data;
  const size_t len = request.request()->response.actual;
  const zx_status_t status = request.Mmap(&read_data);
  if (status != ZX_OK) {
    fdf::error("request.Mmap failed with status: {}", zx_status_get_string(status));
    return;
  }

  {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    if (ethernet_ifc_.ops) {
      ethernet_ifc_recv(&ethernet_ifc_, static_cast<uint8_t*>(read_data), len, 0);
    }
  }
}

void UsbCdcEcm::UsbWriteComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  bool needs_reset = false;
  bool reset_ok = true;
  if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
    std::optional<uint64_t> new_delay;
    {
      fbl::AutoLock tx_lock(&mutex_);
      if (!unbound_ && !tx_aborted_) {
        if (response_status == ZX_ERR_IO_INVALID) {
          new_delay = IncrementDelayCapped(tx_endpoint_delay_, kEthernetTransmitDelay,
                                           kEthernetMaxTransmitDelay);
        }
        if (tx_reset_state_ == TxResetState::kIdle) {
          tx_reset_state_ = response_status == ZX_ERR_IO_REFUSED
                                ? TxResetState::kInProgress
                                : TxResetState::kNonStallInProgress;
          needs_reset = true;
        } else if (response_status == ZX_ERR_IO_REFUSED &&
                   tx_reset_state_ == TxResetState::kNonStallInProgress) {
          tx_reset_state_ = TxResetState::kStallQueued;
        }
      }
    }
    if (new_delay.has_value()) {
      fdf::debug("Slowing down TX requests to {} usec", *new_delay);
    }
  }

  // Return transmission buffer to pool, run any TX reset (plus at most one
  // sequential follow-up stall reset if IO_REFUSED arrived during an
  // IO_INVALID reset), then drain or abort pending TX.
  bool log_tx_abort = false;
  std::optional<fdf::StopCompleter> completer;
  std::vector<std::pair<eth::BorrowedOperation<>, zx_status_t>> completed_ops;
  for (;;) {
    if (needs_reset) {
      reset_ok = ResetTxEndpoint();
    }
    {
      fbl::AutoLock tx_lock(&mutex_);
      if (needs_reset) {
        if (reset_ok && !unbound_ && !tx_aborted_ &&
            tx_reset_state_ == TxResetState::kStallQueued) {
          tx_reset_state_ = TxResetState::kInProgress;
          continue;
        }
        tx_reset_state_ = TxResetState::kIdle;
      }
      tx_request_pool_.Add(std::move(request));

      const bool was_tx_aborted = tx_aborted_;
      const bool non_retryable = IsNonRetryableUsbStatus(response_status);
      if (!reset_ok || IsTerminalUsbStatus(response_status) || non_retryable) {
        tx_aborted_ = true;
        log_tx_abort =
            !was_tx_aborted && !unbound_ && (non_retryable || response_status == ZX_ERR_BAD_STATE);
      }
      if (!unbound_ && (tx_aborted_ || tx_reset_state_ == TxResetState::kIdle)) {
        while (std::optional<eth::BorrowedOperation<>> op = pending_tx_queue_.pop()) {
          if (tx_aborted_) {
            completed_ops.emplace_back(std::move(*op), ZX_ERR_UNAVAILABLE);
            continue;
          }
          zx_status_t status = SendLocked(*op);
          if (status == ZX_ERR_SHOULD_WAIT) {
            pending_tx_queue_.push_next(std::move(*op));
            break;
          }
          completed_ops.emplace_back(std::move(*op), status);
        }
      }
      if (completed_ops.empty()) {
        if (auto c = TakeStopCompleterOnLastRequestLocked()) {
          completer.emplace(std::move(*c));
        }
      } else {
        tx_completions_in_progress_ += completed_ops.size();
      }
      break;
    }
  }
  if (log_tx_abort) {
    fdf::warn("Transmit completion error ({}); aborting any pending TX",
              zx_status_get_string(response_status));
  }
  if (!completed_ops.empty()) {
    for (auto& [op, status] : completed_ops) {
      op.Complete(status);
    }
    fbl::AutoLock tx_lock(&mutex_);
    tx_completions_in_progress_ -= completed_ops.size();
    if (tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
    if (auto c = TakeStopCompleterOnLastRequestLocked()) {
      completer.emplace(std::move(*c));
    }
  }
  if (completer.has_value()) {
    (*completer)(zx::ok());
  }
}

}  // namespace usb_cdc_ecm

FUCHSIA_DRIVER_EXPORT2(usb_cdc_ecm::UsbCdcEcm);
