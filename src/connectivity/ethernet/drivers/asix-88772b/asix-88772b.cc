// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/asix-88772b/asix-88772b.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>

#include <algorithm>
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
#include <usb/descriptors.h>
#include <usb/interface-list.h>

namespace asix_88772b {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;

namespace {

constexpr int kPhyWaitMaxAttempts = 100;
constexpr zx_duration_t kPhyWaitDelay = ZX_USEC(50);

bool IsTerminalStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_BAD_STATE;
}

// xHCI returns ZX_ERR_INVALID_ARGS when an endpoint is not marked stalled; treat other non-OK
// statuses as failed resets so stalled rings do not spin in an immediate requeue loop.
bool IsEndpointResetOk(zx_status_t status) {
  return status == ZX_OK || status == ZX_ERR_INVALID_ARGS;
}

bool IsRetryableStatus(zx_status_t status) {
  switch (status) {
    case ZX_OK:
    case ZX_ERR_IO:
    case ZX_ERR_IO_REFUSED:
    case ZX_ERR_IO_INVALID:
    case ZX_ERR_IO_DATA_INTEGRITY:
    case ZX_ERR_IO_DATA_LOSS:
    case ZX_ERR_IO_OVERRUN:
    case ZX_ERR_IO_MISSED_DEADLINE:
    case ZX_ERR_TIMED_OUT:
      return true;
    default:
      return false;
  }
}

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

zx::result<usb::MappedVmo> GetSingleVmoMapping(const usb::FidlRequest& request,
                                               usb::EndpointClient<Ax88772b>& ep) {
  if (!request->data().has_value() || request->data()->size() != 1 ||
      !request->data()->at(0).vmo_id().has_value()) {
    return zx::error(ZX_ERR_INTERNAL);
  }
  return ep.GetMapped()(*request->data()->at(0).vmo_id());
}

bool HasValidSingleVmoBuffer(const usb::FidlRequest& request, usb::EndpointClient<Ax88772b>& ep) {
  return GetSingleVmoMapping(request, ep).is_ok();
}

zx::result<std::span<const uint8_t>> MapAndInvalidateInBuffer(const usb::FidlRequest& request,
                                                              usb::EndpointClient<Ax88772b>& ep,
                                                              size_t max_buf_size,
                                                              size_t transfer_size) {
  zx::result<usb::MappedVmo> mapped = GetSingleVmoMapping(request, ep);
  if (mapped.is_error()) {
    return mapped.take_error();
  }
  const size_t reg_offset = request->data()->at(0).offset().value_or(0);
  if (transfer_size > max_buf_size || reg_offset > mapped->size ||
      transfer_size > mapped->size - reg_offset) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  const auto* data =
      reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(mapped->addr) + reg_offset);
  if (transfer_size > 0) {
    const zx_status_t status =
        zx_cache_flush(data, transfer_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(std::span<const uint8_t>(data, transfer_size));
}

}  // namespace

void Ax88772b::TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out) {
  if (stop_completer_.has_value() && requeues_in_progress_ == 0 &&
      tx_completions_in_progress_ == 0 && control_ops_in_progress_ == 0) {
    ZX_DEBUG_ASSERT(!out.has_value());
    out.emplace(std::move(*stop_completer_));
    stop_completer_.reset();
  }
}

void Ax88772b::FinishRequeue(size_t count) {
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    requeues_in_progress_ -= count;
    if (requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

zx_status_t Ax88772b::ControlOut(uint8_t request, uint16_t value, uint16_t index) {
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kVendorDeviceOut,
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

zx_status_t Ax88772b::ControlIn(uint8_t request, uint16_t value, uint16_t index,
                                std::span<uint8_t> read_buffer) {
  static_assert(fuchsia_hardware_usb::kMaxControlRequestLen <=
                std::numeric_limits<uint16_t>::max());
  if (read_buffer.size() > fuchsia_hardware_usb::kMaxControlRequestLen) {
    return ZX_ERR_INVALID_ARGS;
  }
  const fdescriptor::wire::UsbSetup setup = {
      .bm_request_type = kVendorDeviceIn,
      .b_request = request,
      .w_value = value,
      .w_index = index,
      .w_length = static_cast<uint16_t>(read_buffer.size()),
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
  const fidl::VectorView<uint8_t>& read_data = result->value()->read_data;
  if (read_data.size() != read_buffer.size()) {
    fdf::error("ControlIn response size mismatch ({} != {})", read_data.size(), read_buffer.size());
    return ZX_ERR_IO;
  }
  if (!read_data.empty()) {
    std::memcpy(read_buffer.data(), read_data.data(), read_data.size());
  }
  return ZX_OK;
}

zx_status_t Ax88772b::ResetEndpoint(uint8_t ep_addr) {
  const fidl::WireResult result = fidl::WireCall(usb_)->ResetEndpoint(ep_addr);
  if (!result.ok()) {
    if (IsTerminalStatus(result.status())) {
      fdf::debug("ResetEndpoint(0x{:02x}) transport closed: {}", ep_addr,
                 result.FormatDescription());
    } else {
      fdf::warn("ResetEndpoint(0x{:02x}) transport failed: {}", ep_addr,
                result.FormatDescription());
    }
    return result.status();
  }
  if (result->is_error()) {
    const zx_status_t err =
        result->error_value() == ZX_OK ? ZX_ERR_INTERNAL : result->error_value();
    if (err == ZX_ERR_INVALID_ARGS || IsTerminalStatus(err)) {
      fdf::debug("ResetEndpoint(0x{:02x}) failed: {}", ep_addr, zx_status_get_string(err));
    } else {
      fdf::warn("ResetEndpoint(0x{:02x}) failed: {}", ep_addr, zx_status_get_string(err));
    }
    return err;
  }
  return ZX_OK;
}

zx_status_t Ax88772b::SetValue(uint8_t request, uint16_t value) {
  return ControlOut(request, value, 0);
}

zx_status_t Ax88772b::GetValue(uint8_t request, uint16_t* value_addr) {
  return ControlIn(request, 0, 0,
                   std::span<uint8_t>(reinterpret_cast<uint8_t*>(value_addr), sizeof(uint16_t)));
}

zx_status_t Ax88772b::MdioRead(uint8_t offset, uint16_t* value) {
  zx_status_t status = SetValue(ASIX_REQ_SW_SERIAL_MGMT_CTRL, 0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_SERIAL_MGMT_CTRL failed: {}", zx_status_get_string(status));
    return status;
  }
  status = ControlIn(ASIX_REQ_PHY_READ, phy_id_, offset,
                     std::span<uint8_t>(reinterpret_cast<uint8_t*>(value), sizeof(*value)));
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_PHY_READ failed: {}", zx_status_get_string(status));
    return status;
  }
  status = SetValue(ASIX_REQ_HW_SERIAL_MGMT_CTRL, 0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_HW_SERIAL_MGMT_CTRL failed: {}", zx_status_get_string(status));
    return status;
  }
  return ZX_OK;
}

zx_status_t Ax88772b::WaitForPhy() {
  for (int i = 0; i < kPhyWaitMaxAttempts; i++) {
    uint16_t bmsr = 0;
    zx_status_t status = MdioRead(ASIX_PHY_BMSR, &bmsr);
    if (status != ZX_OK) {
      fdf::error("MdioRead failed: {}", zx_status_get_string(status));
      return status;
    }
    if (bmsr != 0) {
      return ZX_OK;
    }
    zx_nanosleep(zx_deadline_after(kPhyWaitDelay));
  }

  fdf::info("WaitForPhy timeout");
  return ZX_ERR_TIMED_OUT;
}

zx_status_t Ax88772b::InitHardware() {
  // Set GPIOs.
  zx_status_t status = SetValue(ASIX_REQ_GPIOS, ASIX_GPIO_GPO2EN | ASIX_GPIO_GPO_2 | ASIX_GPIO_RSE);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_GPIOS failed: {}", zx_status_get_string(status));
    return status;
  }

  // Select the PHY.
  uint8_t phy_addr[2] = {};
  status = ControlIn(ASIX_REQ_PHY_ADDR, 0, 0, phy_addr);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_PHY_ADDR failed: {}", zx_status_get_string(status));
    return status;
  }
  phy_id_ = phy_addr[1];
  const uint16_t embed_phy = (phy_id_ & 0x1F) == 0x10 ? 1 : 0;
  status = SetValue(ASIX_REQ_SW_PHY_SELECT, embed_phy);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_PHY_SELECT failed: {}", zx_status_get_string(status));
    return status;
  }

  // Reset.
  status = SetValue(ASIX_REQ_SW_RESET, ASIX_RESET_PRL | ASIX_RESET_IPPD);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_RESET failed: {}", zx_status_get_string(status));
    return status;
  }
  status = SetValue(ASIX_REQ_SW_RESET, 0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_RESET failed: {}", zx_status_get_string(status));
    return status;
  }
  status = SetValue(ASIX_REQ_SW_RESET, embed_phy ? ASIX_RESET_IPRL : ASIX_RESET_PRTE);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_RESET failed: {}", zx_status_get_string(status));
    return status;
  }
  status = SetValue(ASIX_REQ_RX_CONTROL_WRITE, 0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_RX_CONTROL_WRITE failed: {}", zx_status_get_string(status));
    return status;
  }

  status = WaitForPhy();
  if (status != ZX_OK) {
    return status;
  }

  const uint16_t medium = ASIX_MEDIUM_MODE_FD | ASIX_MEDIUM_MODE_AC | ASIX_MEDIUM_MODE_RFC |
                          ASIX_MEDIUM_MODE_TFC | ASIX_MEDIUM_MODE_JFE | ASIX_MEDIUM_MODE_RE |
                          ASIX_MEDIUM_MODE_PS;
  status = SetValue(ASIX_REQ_MEDIUM_MODE, medium);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_MEDIUM_MODE failed: {}", zx_status_get_string(status));
    return status;
  }

  status = ControlOut(ASIX_REQ_IPG_WRITE, ASIX_IPG_DEFAULT | (ASIX_IPG1_DEFAULT << 8),
                      ASIX_IPG2_DEFAULT);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_IPG_WRITE failed: {}", zx_status_get_string(status));
    return status;
  }

  status =
      SetValue(ASIX_REQ_RX_CONTROL_WRITE, ASIX_RX_CTRL_AMALL | ASIX_RX_CTRL_AB | ASIX_RX_CTRL_S0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_RX_CONTROL_WRITE failed: {}", zx_status_get_string(status));
    return status;
  }

  status = ControlIn(ASIX_REQ_NODE_ID_READ, 0, 0, mac_addr_);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_NODE_ID_READ failed: {}", zx_status_get_string(status));
    return status;
  }
  fdf::info("MAC address: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", mac_addr_[0], mac_addr_[1],
            mac_addr_[2], mac_addr_[3], mac_addr_[4], mac_addr_[5]);
  return ZX_OK;
}

zx::result<> Ax88772b::PrepareInRequest(usb::FidlRequest& request,
                                        usb::EndpointClient<Ax88772b>& ep, size_t expected_size) {
  zx::result<usb::MappedVmo> mapped = GetSingleVmoMapping(request, ep);
  if (mapped.is_error()) {
    fdf::error("IN request failed to resolve VMO mapping (expected {} bytes): {}", expected_size,
               mapped);
    return mapped.take_error();
  }
  if (mapped->size < expected_size) {
    fdf::error("Invalid IN request buffer size {} (expected at least {} bytes)", mapped->size,
               expected_size);
    return zx::error(ZX_ERR_INTERNAL);
  }
  request->data()->at(0).offset(0).size(expected_size);
  const zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped->addr), expected_size,
                                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    fdf::error("IN request cache flush/invalidate failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }
  return zx::ok();
}

void Ax88772b::OnEndpointUnbind(const char* name, fidl::UnbindInfo info) {
  bool expected = false;
  bool was_online = false;
  eth::BorrowedOperationQueue<> dropped_tx;
  {
    fbl::AutoLock lock(&mutex_);
    expected = unbound_;
    was_online = online_;
    online_ = false;
    endpoints_unbound_ = true;
    if (!expected) {
      dropped_tx = std::move(pending_tx_queue_);
      if (!dropped_tx.is_empty()) {
        tx_completions_in_progress_++;
      }
    }
  }

  if (expected) {
    fdf::debug("Endpoint {} unbound during stop: {}", name, info.FormatDescription());
    return;
  }

  fdf::warn("Endpoint {} unexpectedly unbound: {}", name, info.FormatDescription());

  if (was_online) {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    bool is_unbound = false;
    {
      fbl::AutoLock lock(&mutex_);
      is_unbound = unbound_;
    }
    if (!is_unbound && ethernet_ifc_.ops != nullptr) {
      ethernet_ifc_status(&ethernet_ifc_, 0);
    }
  }

  if (!dropped_tx.is_empty()) {
    dropped_tx.CompleteAll(ZX_ERR_PEER_CLOSED);
    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&mutex_);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (stop_completer.has_value()) {
      (*stop_completer)(zx::ok());
    }
  }
}

void Ax88772b::QueueInterruptRequests() {
  std::vector<usb::FidlRequest> requests;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_) {
      return;
    }
    while (std::optional<usb::FidlRequest> req = intr_ep_.GetRequest()) {
      requests.push_back(std::move(*req));
    }
    requeues_in_progress_ += requests.size();
  }

  const size_t popped_count = requests.size();
  if (popped_count == 0) {
    return;
  }

  std::vector<usb::FidlRequest> valid_requests;
  valid_requests.reserve(popped_count);
  for (usb::FidlRequest& req : requests) {
    if (PrepareInRequest(req, intr_ep_, kIntrReqSize).is_ok()) {
      valid_requests.push_back(std::move(req));
    } else {
      intr_ep_.PutRequest(std::move(req));
    }
  }

  if (!valid_requests.empty()) {
    fidl::OneWayStatus status = intr_ep_.QueueRequests(std::move(valid_requests));
    if (!status.ok()) {
      fdf::warn("Failed to queue interrupt requests: {}", status.FormatDescription());
    }
  }

  FinishRequeue(popped_count);
}

void Ax88772b::Recv(const usb::FidlRequest& request, size_t transfer_size) {
  if (transfer_size == 0) {
    return;
  }
  zx::result<std::span<const uint8_t>> buffer =
      MapAndInvalidateInBuffer(request, bulk_in_ep_, kUsbBufInSize, transfer_size);
  if (buffer.is_error()) {
    fdf::error("RX completion buffer error (transfer_size {}): {}", transfer_size, buffer);
    return;
  }

  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  if (ethernet_ifc_.ops == nullptr) {
    return;
  }

  const uint8_t* pkt = buffer->data();
  size_t len = buffer->size();
  while (len > kEthHeaderSize) {
    const uint16_t length1 = (pkt[0] | (static_cast<uint16_t>(pkt[1]) << 8)) & 0x7FF;
    const uint16_t length2 = (~(pkt[2] | (static_cast<uint16_t>(pkt[3]) << 8))) & 0x7FF;
    pkt += kEthHeaderSize;
    len -= kEthHeaderSize;

    if (length1 != length2) {
      fdf::error("invalid header: length1: {} length2: {}", length1, length2);
      return;
    }

    if (length1 > len) {
      return;
    }

    ethernet_ifc_recv(&ethernet_ifc_, pkt, length1, 0);
    pkt += length1;
    len -= length1;

    // Align to uint16.
    if (length1 & 1) {
      if (len == 0) {
        return;
      }
      pkt++;
      len--;
    }
  }
}

zx_status_t Ax88772b::PrepareTxRequest(usb::FidlRequest& request, const ethernet_netbuf_t* netbuf) {
  const size_t length = netbuf->data_size;
  if (length > kUsbBufOutSize - kEthHeaderSize) {
    fdf::error("unsupported packet length {}", length);
    return ZX_ERR_INVALID_ARGS;
  }
  if (length > 0 && netbuf->data_buffer == nullptr) {
    fdf::error("TX netbuf has null data_buffer with length {}", length);
    return ZX_ERR_INVALID_ARGS;
  }

  const size_t total_size = length + kEthHeaderSize;
  zx::result<usb::MappedVmo> mapped = GetSingleVmoMapping(request, bulk_out_ep_);
  if (mapped.is_error()) {
    fdf::error("TX failed to resolve VMO mapping: {}", mapped);
    return mapped.status_value();
  }
  if (total_size > mapped->size) {
    fdf::error("TX packet size {} exceeds VMO size {}", total_size, mapped->size);
    return ZX_ERR_BUFFER_TOO_SMALL;
  }

  const uint8_t lo = static_cast<uint8_t>(length);
  const uint8_t hi = static_cast<uint8_t>(length >> 8);
  const uint8_t header[kEthHeaderSize] = {
      lo,
      hi,
      static_cast<uint8_t>(lo ^ 0xFF),
      static_cast<uint8_t>(hi ^ 0xFF),
  };

  auto* dst = reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(mapped->addr));
  std::memcpy(dst, header, kEthHeaderSize);
  if (length > 0) {
    std::memcpy(dst + kEthHeaderSize, netbuf->data_buffer, length);
  }
  request->data()->at(0).offset(0).size(total_size);

  const zx_status_t flush_status = zx_cache_flush(dst, total_size, ZX_CACHE_FLUSH_DATA);
  if (flush_status != ZX_OK) {
    fdf::error("TX cache flush failed: {}", zx_status_get_string(flush_status));
    return flush_status;
  }
  return ZX_OK;
}

void Ax88772b::TransmitAndDrain(usb::FidlRequest request, eth::BorrowedOperation<> op) {
  std::optional<usb::FidlRequest> active_request(std::move(request));
  std::optional<fdf::StopCompleter> stop_completer;

  while (true) {
    zx_status_t send_status = PrepareTxRequest(*active_request, op.operation());
    const bool prepared = (send_status == ZX_OK);
    if (prepared) {
      if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
          tx_delay_us > 0) {
        zx_nanosleep(zx_deadline_after(ZX_USEC(tx_delay_us)));
      }
      fidl::OneWayStatus queue_status = bulk_out_ep_.QueueRequest(std::move(*active_request));
      if (!queue_status.ok()) {
        // EndpointClient::QueueRequest has already returned |active_request| to the free pool.
        send_status = queue_status.status();
        bool is_stopped = false;
        {
          fbl::AutoLock lock(&mutex_);
          is_stopped = unbound_ || endpoints_unbound_;
        }
        if (is_stopped) {
          fdf::debug("Bulk OUT QueueRequest failed after stop/unbind: {}",
                     queue_status.FormatDescription());
        } else {
          fdf::warn("Bulk OUT QueueRequest failed: {}", queue_status.FormatDescription());
        }
      }

      {
        fbl::AutoLock lock(&mutex_);
        if (--requeues_in_progress_ == 0) {
          requeues_done_.Broadcast();
        }
      }

      op.Complete(send_status);

      fbl::AutoLock lock(&mutex_);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      if (!unbound_ && !endpoints_unbound_ && !tx_aborted_ && started_ &&
          !pending_tx_queue_.is_empty()) {
        if (std::optional<usb::FidlRequest> next_req = bulk_out_ep_.GetRequest()) {
          std::optional<eth::BorrowedOperation<>> next_op = pending_tx_queue_.pop();
          ZX_DEBUG_ASSERT(next_op.has_value());
          active_request.emplace(std::move(*next_req));
          op = std::move(*next_op);
          requeues_in_progress_++;
          tx_completions_in_progress_++;
          continue;
        }
      }
      tx_submitting_ = false;
      TakeStopCompleterIfDrainedLocked(stop_completer);
      break;
    }

    // PrepareTxRequest failed, so we still own |active_request| and keep requeues_in_progress_ held
    // until we either reuse |active_request| (for per-netbuf ZX_ERR_INVALID_ARGS errors) or
    // drop/return it.
    op.Complete(send_status);

    const bool request_reusable = (send_status == ZX_ERR_INVALID_ARGS);
    fbl::AutoLock lock(&mutex_);
    if (request_reusable && !unbound_ && !endpoints_unbound_ && !tx_aborted_ && started_) {
      if (std::optional<eth::BorrowedOperation<>> next_op = pending_tx_queue_.pop()) {
        op = std::move(*next_op);
        continue;
      }
    }
    if (request_reusable) {
      bulk_out_ep_.PutRequest(std::move(*active_request));
    }
    if (--requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
    tx_submitting_ = false;
    TakeStopCompleterIfDrainedLocked(stop_completer);
    break;
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Ax88772b::HandleReadCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("ReadComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  if (!HasValidSingleVmoBuffer(request, bulk_in_ep_)) {
    fdf::error("ReadComplete received malformed request buffer; dropping request");
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
  const size_t transfer_size = completion.transfer_size().value_or(0);

  if (!IsRetryableStatus(response_status)) {
    if (IsTerminalStatus(response_status)) {
      fdf::debug("ReadComplete terminal status: {}", zx_status_get_string(response_status));
    } else {
      fdf::warn("ReadComplete non-retryable status: {}; stopping requeue",
                zx_status_get_string(response_status));
    }
    bulk_in_ep_.PutRequest(std::move(request));
    return;
  }

  bool is_stopped = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_stopped = unbound_ || endpoints_unbound_;
  }

  bool reset_failed = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED) {
      fdf::debug("ReadComplete resetting bulk IN endpoint");
      reset_failed = !IsEndpointResetOk(ResetEndpoint(bulk_in_addr_));
    } else if (response_status == ZX_ERR_IO_INVALID) {
      if (std::optional<uint64_t> new_delay =
              IncrementDelayCapped(rx_endpoint_delay_, kEthernetRecvDelay, kEthernetMaxRecvDelay)) {
        fdf::debug("ReadComplete slowing down RX requests to {} usec", *new_delay);
      }
      reset_failed = !IsEndpointResetOk(ResetEndpoint(bulk_in_addr_));
    } else if (response_status == ZX_OK) {
      Recv(request, transfer_size);
    } else {
      fdf::warn("ReadComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool requeue = false;
  {
    fbl::AutoLock lock(&mutex_);
    if (!reset_failed && !unbound_ && !endpoints_unbound_ && online_) {
      requeue = true;
      requeues_in_progress_++;
    } else {
      bulk_in_ep_.PutRequest(std::move(request));
    }
  }

  if (requeue) {
    if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
        rx_delay_us > 0) {
      zx_nanosleep(zx_deadline_after(ZX_USEC(rx_delay_us)));
    }
    if (PrepareInRequest(request, bulk_in_ep_, kUsbBufInSize).is_ok()) {
      fidl::OneWayStatus status = bulk_in_ep_.QueueRequest(std::move(request));
      if (!status.ok()) {
        bool stopped = false;
        {
          fbl::AutoLock lock(&mutex_);
          stopped = unbound_ || endpoints_unbound_;
        }
        if (stopped) {
          fdf::debug("Failed to re-queue bulk IN request after stop/unbind: {}",
                     status.FormatDescription());
        } else {
          fdf::warn("Failed to re-queue bulk IN request: {}", status.FormatDescription());
        }
      }
    } else {
      bulk_in_ep_.PutRequest(std::move(request));
    }

    FinishRequeue(1);
  }
}

void Ax88772b::ReadComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleReadCompletion(std::move(completion));
  }
}

void Ax88772b::HandleWriteCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("WriteComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  if (!HasValidSingleVmoBuffer(request, bulk_out_ep_)) {
    fdf::error("WriteComplete received malformed request buffer; dropping request");
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);

  if (IsTerminalStatus(response_status)) {
    fdf::debug("WriteComplete terminal status: {}", zx_status_get_string(response_status));
    fbl::AutoLock lock(&mutex_);
    bulk_out_ep_.PutRequest(std::move(request));
    return;
  }

  bool is_stopped = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_stopped = unbound_ || endpoints_unbound_ || tx_aborted_;
  }

  bool reset_failed = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED) {
      fdf::debug("WriteComplete resetting bulk OUT endpoint");
      reset_failed = !IsEndpointResetOk(ResetEndpoint(bulk_out_addr_));
    } else if (response_status == ZX_ERR_IO_INVALID) {
      if (std::optional<uint64_t> new_delay = IncrementDelayCapped(
              tx_endpoint_delay_, kEthernetTransmitDelay, kEthernetMaxTransmitDelay)) {
        fdf::debug("WriteComplete slowing down TX requests to {} usec", *new_delay);
      }
      reset_failed = !IsEndpointResetOk(ResetEndpoint(bulk_out_addr_));
    } else if (response_status != ZX_OK) {
      fdf::warn("WriteComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<eth::BorrowedOperation<>> next_op;
  eth::BorrowedOperationQueue<> aborted_tx;
  {
    fbl::AutoLock lock(&mutex_);
    if (reset_failed) {
      tx_aborted_ = true;
      aborted_tx = std::move(pending_tx_queue_);
      if (!aborted_tx.is_empty()) {
        tx_completions_in_progress_++;
      }
      bulk_out_ep_.PutRequest(std::move(request));
    } else {
      if (!tx_submitting_ && !tx_aborted_ && !unbound_ && !endpoints_unbound_ && started_) {
        next_op = pending_tx_queue_.pop();
      }

      if (next_op.has_value()) {
        tx_submitting_ = true;
        requeues_in_progress_++;
        tx_completions_in_progress_++;
      } else {
        bulk_out_ep_.PutRequest(std::move(request));
      }
    }
  }

  if (!aborted_tx.is_empty()) {
    aborted_tx.CompleteAll(ZX_ERR_UNAVAILABLE);
    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&mutex_);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (stop_completer.has_value()) {
      (*stop_completer)(zx::ok());
    }
  }

  if (next_op.has_value()) {
    TransmitAndDrain(std::move(request), std::move(*next_op));
  }
}

void Ax88772b::WriteComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleWriteCompletion(std::move(completion));
  }
}

void Ax88772b::HandleInterruptCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("InterruptComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  if (!HasValidSingleVmoBuffer(request, intr_ep_)) {
    fdf::error("InterruptComplete received malformed request buffer; dropping request");
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
  const size_t transfer_size = completion.transfer_size().value_or(0);

  if (!IsRetryableStatus(response_status)) {
    if (IsTerminalStatus(response_status)) {
      fdf::debug("InterruptComplete terminal status: {}", zx_status_get_string(response_status));
    } else {
      fdf::warn("InterruptComplete non-retryable status: {}; stopping requeue",
                zx_status_get_string(response_status));
    }
    intr_ep_.PutRequest(std::move(request));
    return;
  }

  bool is_stopped = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_stopped = unbound_ || endpoints_unbound_;
  }

  bool reset_failed = false;
  std::array<uint8_t, kIntrReqSize> new_status = {};
  bool have_status = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      fdf::debug("InterruptComplete resetting interrupt endpoint: {}",
                 zx_status_get_string(response_status));
      reset_failed = !IsEndpointResetOk(ResetEndpoint(intr_addr_));
    } else if (response_status == ZX_OK && transfer_size == new_status.size()) {
      zx::result<std::span<const uint8_t>> buffer =
          MapAndInvalidateInBuffer(request, intr_ep_, kIntrReqSize, transfer_size);
      if (buffer.is_ok()) {
        std::memcpy(new_status.data(), buffer->data(), new_status.size());
        have_status = true;
      } else {
        fdf::error("InterruptComplete failed to read status buffer: {}", buffer);
      }
    } else if (response_status != ZX_OK) {
      fdf::warn("InterruptComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool online_changed = false;
  std::vector<usb::FidlRequest> reads_to_queue;
  bool requeue_intr = false;
  {
    fbl::AutoLock lock(&mutex_);
    if (!unbound_ && !endpoints_unbound_ && have_status && new_status != status_) {
      fdf::debug("status changed: {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
                 new_status[0], new_status[1], new_status[2], new_status[3], new_status[4],
                 new_status[5], new_status[6], new_status[7]);
      status_ = new_status;
      const bool online = (status_[2] & 1) != 0;
      const bool was_online = online_;
      online_ = online;
      online_changed = (online != was_online);
      if (online && !was_online) {
        while (std::optional<usb::FidlRequest> read_req = bulk_in_ep_.GetRequest()) {
          reads_to_queue.push_back(std::move(*read_req));
        }
        requeues_in_progress_ += reads_to_queue.size();
      }
    }

    if (!reset_failed && !unbound_ && !endpoints_unbound_) {
      requeue_intr = true;
      requeues_in_progress_++;
    } else {
      intr_ep_.PutRequest(std::move(request));
    }
  }

  if (online_changed) {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    bool current_online = false;
    bool is_unbound = false;
    {
      fbl::AutoLock lock(&mutex_);
      current_online = online_;
      is_unbound = unbound_;
    }
    if (!is_unbound && ethernet_ifc_.ops != nullptr) {
      ethernet_ifc_status(&ethernet_ifc_, current_online ? ETHERNET_STATUS_ONLINE : 0);
    }
  }

  if (!reads_to_queue.empty()) {
    const size_t popped_reads = reads_to_queue.size();
    std::vector<usb::FidlRequest> valid_reads;
    valid_reads.reserve(popped_reads);
    for (usb::FidlRequest& read_req : reads_to_queue) {
      if (PrepareInRequest(read_req, bulk_in_ep_, kUsbBufInSize).is_ok()) {
        valid_reads.push_back(std::move(read_req));
      } else {
        bulk_in_ep_.PutRequest(std::move(read_req));
      }
    }
    if (!valid_reads.empty()) {
      fidl::OneWayStatus status = bulk_in_ep_.QueueRequests(std::move(valid_reads));
      if (!status.ok()) {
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
    FinishRequeue(popped_reads);
  }

  if (requeue_intr) {
    if (PrepareInRequest(request, intr_ep_, kIntrReqSize).is_ok()) {
      fidl::OneWayStatus status = intr_ep_.QueueRequest(std::move(request));
      if (!status.ok()) {
        bool stopped = false;
        {
          fbl::AutoLock lock(&mutex_);
          stopped = unbound_ || endpoints_unbound_;
        }
        if (stopped) {
          fdf::debug("Failed to re-queue interrupt request after stop/unbind: {}",
                     status.FormatDescription());
        } else {
          fdf::warn("Failed to re-queue interrupt request: {}", status.FormatDescription());
        }
      }
    } else {
      intr_ep_.PutRequest(std::move(request));
    }

    FinishRequeue(1);
  }
}

void Ax88772b::InterruptComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleInterruptCompletion(std::move(completion));
  }
}

zx_status_t Ax88772b::EthernetImplQuery(uint32_t options, ethernet_info_t* info) {
  if (options != 0) {
    return ZX_ERR_INVALID_ARGS;
  }

  *info = {};
  static_assert(kUsbBufOutSize - kEthHeaderSize >= kEthMtu);
  info->mtu = kEthMtu;
  memcpy(info->mac, mac_addr_.data(), mac_addr_.size());
  info->netbuf_size = eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t));
  return ZX_OK;
}

void Ax88772b::EthernetImplStop() {
  {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    ethernet_ifc_.ops = nullptr;
  }
  eth::BorrowedOperationQueue<> pending_tx;
  {
    fbl::AutoLock lock(&mutex_);
    started_ = false;
    pending_tx = std::move(pending_tx_queue_);
    while (tx_completions_in_progress_ > 0) {
      tx_completions_done_.Wait(&mutex_);
    }
  }
  pending_tx.CompleteAll(ZX_ERR_UNAVAILABLE);
}

zx_status_t Ax88772b::EthernetImplStart(const ethernet_ifc_protocol_t* ifc) {
  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  if (ethernet_ifc_.ops != nullptr) {
    return ZX_ERR_BAD_STATE;
  }
  bool online = false;
  {
    fbl::AutoLock lock(&mutex_);
    online = online_;
    started_ = true;
  }
  ethernet_ifc_ = *ifc;
  ethernet_ifc_status(&ethernet_ifc_, online ? ETHERNET_STATUS_ONLINE : 0);
  return ZX_OK;
}

void Ax88772b::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                   ethernet_impl_queue_tx_callback completion_cb, void* cookie) {
  eth::BorrowedOperation<> op(netbuf, completion_cb, cookie, sizeof(ethernet_netbuf_t));

  const size_t data_size = op.operation()->data_size;
  if (data_size > kUsbBufOutSize - kEthHeaderSize) {
    fdf::error("unsupported packet length {}", data_size);
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }
  if (data_size > 0 && op.operation()->data_buffer == nullptr) {
    fdf::error("TX netbuf has null data_buffer with length {}", data_size);
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }

  std::optional<usb::FidlRequest> request;
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_ || endpoints_unbound_) {
      lock.release();
      op.Complete(ZX_ERR_PEER_CLOSED);
      return;
    }
    if (!started_) {
      lock.release();
      op.Complete(ZX_ERR_BAD_STATE);
      return;
    }
    if (tx_aborted_) {
      lock.release();
      op.Complete(ZX_ERR_UNAVAILABLE);
      return;
    }
    if (tx_submitting_ || !pending_tx_queue_.is_empty()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }
    std::optional<usb::FidlRequest> req = bulk_out_ep_.GetRequest();
    if (!req.has_value()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }
    tx_submitting_ = true;
    request.emplace(std::move(*req));
    requeues_in_progress_++;
    tx_completions_in_progress_++;
  }

  TransmitAndDrain(std::move(*request), std::move(op));
}

zx_status_t Ax88772b::SetPromisc(bool on) {
  uint16_t rx_bits = 0;
  zx_status_t status = GetValue(ASIX_REQ_RX_CONTROL_READ, &rx_bits);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_RX_CONTROL_READ failed; SetPromisc() will fail: {}",
               zx_status_get_string(status));
    return status;
  }
  if (on) {
    rx_bits |= ASIX_RX_CTRL_PRO;
  } else {
    rx_bits &= ~ASIX_RX_CTRL_PRO;
  }
  status = SetValue(ASIX_REQ_RX_CONTROL_WRITE, rx_bits);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_RX_CONTROL_WRITE failed: {}", zx_status_get_string(status));
  }
  return status;
}

zx_status_t Ax88772b::EthernetImplSetParam(uint32_t param, int32_t value, const uint8_t* data,
                                           size_t data_size) {
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_) {
      return ZX_ERR_PEER_CLOSED;
    }
    if (param != ETHERNET_SETPARAM_PROMISC) {
      return ZX_ERR_NOT_SUPPORTED;
    }
    control_ops_in_progress_++;
  }

  zx_status_t status = ZX_OK;
  {
    fbl::AutoLock control_lock(&control_mutex_);
    status = SetPromisc(static_cast<bool>(value));
  }

  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    --control_ops_in_progress_;
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
  return status;
}

zx::result<> Ax88772b::Start(fdf::DriverContext context) {
  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  zx::result usb_fidl = incoming->Connect<fuchsia_hardware_usb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.take_error();
  }
  usb_ = std::move(*usb_fidl);

  zx::result interfaces = usb_descriptors::InterfaceList::Create(usb_.borrow(), /*skip_alt=*/true);
  if (interfaces.is_error()) {
    fdf::error("usb_descriptors::InterfaceList::Create failed: {}", interfaces);
    return interfaces.take_error();
  }

  auto intf_it = interfaces->begin();
  if (intf_it == interfaces->end() || intf_it->descriptor()->b_num_endpoints != 3) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  uint8_t bulk_in_addr = 0;
  uint8_t bulk_out_addr = 0;
  uint8_t intr_addr = 0;
  for (const auto& ep : intf_it->GetEndpointList()) {
    const usb_endpoint_info_descriptor_t* endp = ep.descriptor();
    if (usb_ep_direction(endp) == fdescriptor::EndpointDirection::kOut) {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_out_addr = endp->b_endpoint_address;
      }
    } else {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_in_addr = endp->b_endpoint_address;
      } else if (usb_ep_type(endp) == fdescriptor::EndpointType::kInterrupt) {
        intr_addr = endp->b_endpoint_address;
      }
    }
  }

  if (usb_ep_num(bulk_in_addr) == 0 || usb_ep_num(bulk_out_addr) == 0 ||
      usb_ep_num(intr_addr) == 0) {
    fdf::error("could not find required USB endpoints");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  bulk_in_addr_ = bulk_in_addr;
  bulk_out_addr_ = bulk_out_addr;
  intr_addr_ = intr_addr;

  auto close_endpoints = fit::defer([this]() {
    intr_ep_.Close();
    bulk_in_ep_.Close();
    bulk_out_ep_.Close();
  });

  auto init_ep = [this](usb::EndpointClient<Ax88772b>& ep, uint8_t addr, const char* name,
                        size_t req_count, size_t req_size) -> zx::result<> {
    const zx_status_t ep_status = ep.Init(addr, usb_, dispatcher());
    if (ep_status != ZX_OK) {
      fdf::error("Failed to init {} endpoint (0x{:02x}): {}", name, addr,
                 zx_status_get_string(ep_status));
      return zx::error(ep_status);
    }
    ep.SetOnUnbind([this, name](fidl::UnbindInfo info) { OnEndpointUnbind(name, info); });
    const size_t actual = ep.AddRequests(req_count, req_size);
    if (actual != req_count) {
      fdf::error("Failed to allocate {} requests for {} endpoint (got {})", req_count, name,
                 actual);
      return zx::error(ZX_ERR_NO_MEMORY);
    }
    return zx::ok();
  };

  if (zx::result<> result =
          init_ep(bulk_in_ep_, bulk_in_addr_, "bulk IN", kReadReqCount, kUsbBufInSize);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result =
          init_ep(bulk_out_ep_, bulk_out_addr_, "bulk OUT", kWriteReqCount, kUsbBufOutSize);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = init_ep(intr_ep_, intr_addr_, "interrupt", kIntrReqCount, kIntrReqSize);
      result.is_error()) {
    return result.take_error();
  }

  zx_status_t status = InitHardware();
  if (status != ZX_OK) {
    return zx::error(status);
  }

  compat::DeviceServer::BanjoConfig banjo_config;
  banjo_config.callbacks[ZX_PROTOCOL_ETHERNET_IMPL] = banjo_server_.callback();
  device_server_.Initialize(std::string(kChildNodeName), std::nullopt, std::move(banjo_config));
  status = device_server_.Serve(dispatcher(), outgoing().get());
  if (status != ZX_OK) {
    fdf::error("Failed to serve compat device server: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  const std::array<fuchsia_driver_framework::NodeProperty2, 1> properties = {
      fdf::MakeProperty2(bind_fuchsia::COMPATIBLE, "fuchsia,ethernet-impl"),
  };
  std::vector<fuchsia_driver_framework::Offer> offers = device_server_.CreateOffers2();

  zx::result child = AddChild(kChildNodeName, properties, offers);
  if (child.is_error()) {
    fdf::error("Failed to add child node: {}", child);
    return child.take_error();
  }
  child_ = std::move(child.value());

  close_endpoints.cancel();
  QueueInterruptRequests();
  return zx::ok();
}

void Ax88772b::Stop(fdf::StopCompleter completer) {
  {
    fbl::AutoLock lock(&mutex_);
    unbound_ = true;
    started_ = false;
    online_ = false;
    while (requeues_in_progress_ > 0) {
      requeues_done_.Wait(&mutex_);
    }
    // EthernetImplStop() returns the client's netbufs. Anything still queued belongs to a client
    // that is already gone, so release it without calling its completion callback.
    while (auto op = pending_tx_queue_.pop()) {
      std::ignore = op->take();
    }
  }

  auto cancel_and_close_ep = [](usb::EndpointClient<Ax88772b>& ep, const char* name) {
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
        if (IsTerminalStatus(err)) {
          fdf::debug("Endpoint {} already absent during Stop: {}", name, zx_status_get_string(err));
        } else {
          fdf::warn("Failed to cancel transfers on {} endpoint: {}", name,
                    zx_status_get_string(err));
        }
      }
    }
    ep.Close();
  };

  cancel_and_close_ep(intr_ep_, "interrupt");
  cancel_and_close_ep(bulk_in_ep_, "bulk IN");
  cancel_and_close_ep(bulk_out_ep_, "bulk OUT");

  {
    fbl::AutoLock lock(&mutex_);
    if (requeues_in_progress_ > 0 || tx_completions_in_progress_ > 0 ||
        control_ops_in_progress_ > 0) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }
  completer(zx::ok());
}

}  // namespace asix_88772b

FUCHSIA_DRIVER_EXPORT2(asix_88772b::Ax88772b);
