// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/asix-88772b/asix-88772b.h"

#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>
#include <zircon/time.h>

#include <algorithm>
#include <cstring>
#include <memory>
#include <optional>
#include <string>
#include <tuple>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <usb/usb-request.h>

namespace asix_88772b {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

constexpr int kPhyWaitMaxAttempts = 100;
constexpr zx_duration_t kPhyWaitDelay = ZX_USEC(50);

bool IsTerminalStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_BAD_STATE;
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

}  // namespace

void Ax88772b::TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out) {
  if (stop_completer_.has_value() && in_flight_requests_ == 0 && requeues_in_progress_ == 0 &&
      tx_completions_in_progress_ == 0) {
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

void Ax88772b::ParkRequestAndMaybeStop(RequestPoolKind pool_kind, usb::Request<> request) {
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    switch (pool_kind) {
      case RequestPoolKind::kRead:
        free_read_reqs_.Add(std::move(request));
        break;
      case RequestPoolKind::kWrite:
        free_write_reqs_.Add(std::move(request));
        break;
      case RequestPoolKind::kIntr:
        free_intr_reqs_.Add(std::move(request));
        break;
    }
    --in_flight_requests_;
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

zx_status_t Ax88772b::SetValue(uint8_t request, uint16_t value) {
  return usb_.ControlOut(kVendorDeviceOut, request, value, 0, ZX_TIME_INFINITE, nullptr, 0);
}

zx_status_t Ax88772b::GetValue(uint8_t request, uint16_t* value_addr) {
  size_t out_length = 0;
  zx_status_t status =
      usb_.ControlIn(kVendorDeviceIn, request, 0, 0, ZX_TIME_INFINITE,
                     reinterpret_cast<uint8_t*>(value_addr), sizeof(uint16_t), &out_length);
  if (status != ZX_OK) {
    return status;
  }
  if (out_length != sizeof(uint16_t)) {
    return ZX_ERR_IO;
  }
  return ZX_OK;
}

zx_status_t Ax88772b::MdioRead(uint8_t offset, uint16_t* value) {
  zx_status_t status = SetValue(ASIX_REQ_SW_SERIAL_MGMT_CTRL, 0);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_SW_SERIAL_MGMT_CTRL failed: {}", zx_status_get_string(status));
    return status;
  }
  size_t out_length = 0;
  status = usb_.ControlIn(kVendorDeviceIn, ASIX_REQ_PHY_READ, phy_id_, offset, ZX_TIME_INFINITE,
                          reinterpret_cast<uint8_t*>(value), sizeof(*value), &out_length);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_PHY_READ failed: {}", zx_status_get_string(status));
    return status;
  }
  if (out_length != sizeof(*value)) {
    fdf::error("ASIX_REQ_PHY_READ short read: {}", out_length);
    return ZX_ERR_IO;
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
  size_t out_length = 0;
  status = usb_.ControlIn(kVendorDeviceIn, ASIX_REQ_PHY_ADDR, 0, 0, ZX_TIME_INFINITE, phy_addr,
                          sizeof(phy_addr), &out_length);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_PHY_ADDR failed: {}", zx_status_get_string(status));
    return status;
  }
  if (out_length != sizeof(phy_addr)) {
    fdf::error("ASIX_REQ_PHY_ADDR short read: {}", out_length);
    return ZX_ERR_IO;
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

  status = usb_.ControlOut(kVendorDeviceOut, ASIX_REQ_IPG_WRITE,
                           ASIX_IPG_DEFAULT | (ASIX_IPG1_DEFAULT << 8), ASIX_IPG2_DEFAULT,
                           ZX_TIME_INFINITE, nullptr, 0);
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

  status = usb_.ControlIn(kVendorDeviceIn, ASIX_REQ_NODE_ID_READ, 0, 0, ZX_TIME_INFINITE,
                          mac_addr_.data(), mac_addr_.size(), &out_length);
  if (status != ZX_OK) {
    fdf::error("ASIX_REQ_NODE_ID_READ failed: {}", zx_status_get_string(status));
    return status;
  }
  if (out_length != mac_addr_.size()) {
    fdf::error("ASIX_REQ_NODE_ID_READ short read: {}", out_length);
    return ZX_ERR_IO;
  }
  fdf::info("MAC address: {:02x}:{:02x}:{:02x}:{:02x}:{:02x}:{:02x}", mac_addr_[0], mac_addr_[1],
            mac_addr_[2], mac_addr_[3], mac_addr_[4], mac_addr_[5]);
  return ZX_OK;
}

void Ax88772b::QueueInterruptRequests() {
  std::vector<usb::Request<>> requests;
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_) {
      return;
    }
    while (auto req = free_intr_reqs_.Get(request_size)) {
      requests.push_back(std::move(*req));
    }
    in_flight_requests_ += requests.size();
    requeues_in_progress_ += requests.size();
  }

  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<Ax88772b*>(ctx)->InterruptComplete(request);
      },
      .ctx = this,
  };
  for (auto& req : requests) {
    usb_.RequestQueue(req.take(), &complete);
  }

  if (!requests.empty()) {
    FinishRequeue(requests.size());
  }
}

void Ax88772b::Recv(usb::Request<>& request) {
  size_t len = request.request()->response.actual;
  if (len > request.request()->size) {
    fdf::error("RX actual length {} exceeds buffer size {}", len, request.request()->size);
    return;
  }
  void* data = nullptr;
  zx_status_t status = request.Mmap(&data);
  if (status != ZX_OK) {
    fdf::error("request.Mmap failed: {}", zx_status_get_string(status));
    return;
  }

  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  if (ethernet_ifc_.ops == nullptr) {
    return;
  }

  const uint8_t* pkt = static_cast<const uint8_t*>(data);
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

zx_status_t Ax88772b::PrepareTxRequest(usb::Request<>& request, const ethernet_netbuf_t* netbuf) {
  const size_t length = netbuf->data_size;
  if (length > kUsbBufOutSize - kEthHeaderSize) {
    fdf::error("unsupported packet length {}", length);
    return ZX_ERR_INVALID_ARGS;
  }

  const uint8_t lo = static_cast<uint8_t>(length);
  const uint8_t hi = static_cast<uint8_t>(length >> 8);
  const uint8_t header[kEthHeaderSize] = {
      lo,
      hi,
      static_cast<uint8_t>(lo ^ 0xFF),
      static_cast<uint8_t>(hi ^ 0xFF),
  };

  ssize_t copied = request.CopyTo(header, kEthHeaderSize, 0);
  if (copied != static_cast<ssize_t>(kEthHeaderSize)) {
    fdf::error("failed to copy TX header: {}", copied);
    return ZX_ERR_IO;
  }
  copied = request.CopyTo(netbuf->data_buffer, length, kEthHeaderSize);
  if (copied != static_cast<ssize_t>(length)) {
    fdf::error("failed to copy TX payload: {}", copied);
    return ZX_ERR_IO;
  }
  request.request()->header.length = length + kEthHeaderSize;
  return ZX_OK;
}

void Ax88772b::ReadComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (!IsRetryableStatus(response_status)) {
    if (IsTerminalStatus(response_status)) {
      fdf::debug("ReadComplete terminal status: {}", zx_status_get_string(response_status));
    } else {
      fdf::warn("ReadComplete non-retryable status: {}; stopping requeue",
                zx_status_get_string(response_status));
    }
    ParkRequestAndMaybeStop(RequestPoolKind::kRead, std::move(request));
    return;
  }

  bool is_unbound = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_unbound = unbound_;
  }

  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED) {
      fdf::debug("ReadComplete resetting bulk IN endpoint");
      usb_.ResetEndpoint(bulk_in_addr_);
    } else if (response_status == ZX_ERR_IO_INVALID) {
      if (std::optional<uint64_t> new_delay =
              IncrementDelayCapped(rx_endpoint_delay_, kEthernetRecvDelay, kEthernetMaxRecvDelay)) {
        fdf::debug("ReadComplete slowing down RX requests to {} usec", *new_delay);
      }
      usb_.ResetEndpoint(bulk_in_addr_);
    } else if (response_status == ZX_OK) {
      Recv(request);
    } else {
      fdf::warn("ReadComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool requeue = false;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    if (!unbound_ && online_) {
      requeue = true;
      requeues_in_progress_++;
    } else {
      free_read_reqs_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (requeue) {
    if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
        rx_delay_us > 0) {
      zx_nanosleep(zx_deadline_after(ZX_USEC(rx_delay_us)));
    }
    usb_request_complete_callback_t complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Ax88772b*>(ctx)->ReadComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(request.take(), &complete);

    FinishRequeue(1);
    return;
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Ax88772b::WriteComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (IsTerminalStatus(response_status)) {
    fdf::debug("WriteComplete terminal status: {}", zx_status_get_string(response_status));
    ParkRequestAndMaybeStop(RequestPoolKind::kWrite, std::move(request));
    return;
  }

  bool is_unbound = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_unbound = unbound_;
  }

  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED) {
      fdf::debug("WriteComplete resetting bulk OUT endpoint");
      usb_.ResetEndpoint(bulk_out_addr_);
    } else if (response_status == ZX_ERR_IO_INVALID) {
      if (std::optional<uint64_t> new_delay = IncrementDelayCapped(
              tx_endpoint_delay_, kEthernetTransmitDelay, kEthernetMaxTransmitDelay)) {
        fdf::debug("WriteComplete slowing down TX requests to {} usec", *new_delay);
      }
      usb_.ResetEndpoint(bulk_out_addr_);
    } else if (response_status != ZX_OK) {
      fdf::warn("WriteComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<eth::BorrowedOperation<>> next_op;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    if (!tx_submitting_ && !unbound_ && started_) {
      next_op = pending_tx_queue_.pop();
    }

    if (next_op.has_value()) {
      tx_submitting_ = true;
      requeues_in_progress_++;
      tx_completions_in_progress_++;
    } else {
      free_write_reqs_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (next_op.has_value()) {
    SubmitAndDrainTx(std::move(request), std::move(*next_op));
    return;
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Ax88772b::InterruptComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (!IsRetryableStatus(response_status)) {
    if (IsTerminalStatus(response_status)) {
      fdf::debug("InterruptComplete terminal status: {}", zx_status_get_string(response_status));
    } else {
      fdf::warn("InterruptComplete non-retryable status: {}; stopping requeue",
                zx_status_get_string(response_status));
    }
    ParkRequestAndMaybeStop(RequestPoolKind::kIntr, std::move(request));
    return;
  }

  bool is_unbound = false;
  {
    fbl::AutoLock lock(&mutex_);
    is_unbound = unbound_;
  }

  std::array<uint8_t, kIntrReqSize> new_status = {};
  bool have_status = false;
  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      fdf::debug("InterruptComplete resetting interrupt endpoint: {}",
                 zx_status_get_string(response_status));
      usb_.ResetEndpoint(intr_addr_);
    } else if (response_status == ZX_OK &&
               request.request()->response.actual == new_status.size()) {
      const ssize_t copied = request.CopyFrom(new_status.data(), new_status.size(), 0);
      if (copied == static_cast<ssize_t>(new_status.size())) {
        have_status = true;
      } else {
        fdf::error("InterruptComplete CopyFrom failed: {}", copied);
      }
    } else if (response_status != ZX_OK) {
      fdf::warn("InterruptComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool online_changed = false;
  std::vector<usb::Request<>> reads_to_queue;
  bool requeue_intr = false;
  std::optional<fdf::StopCompleter> stop_completer;
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  {
    fbl::AutoLock lock(&mutex_);
    if (!unbound_ && have_status && new_status != status_) {
      fdf::debug("status changed: {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X} {:02X}",
                 new_status[0], new_status[1], new_status[2], new_status[3], new_status[4],
                 new_status[5], new_status[6], new_status[7]);
      status_ = new_status;
      const bool online = (status_[2] & 1) != 0;
      const bool was_online = online_;
      online_ = online;
      online_changed = (online != was_online);
      if (online && !was_online) {
        while (auto read_req = free_read_reqs_.Get(request_size)) {
          reads_to_queue.push_back(std::move(*read_req));
        }
        in_flight_requests_ += reads_to_queue.size();
        requeues_in_progress_ += reads_to_queue.size();
      }
    }

    if (!unbound_) {
      requeue_intr = true;
      requeues_in_progress_++;
    } else {
      free_intr_reqs_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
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
    usb_request_complete_callback_t read_complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Ax88772b*>(ctx)->ReadComplete(req);
        },
        .ctx = this,
    };
    for (auto& read_req : reads_to_queue) {
      usb_.RequestQueue(read_req.take(), &read_complete);
    }
    FinishRequeue(reads_to_queue.size());
  }

  if (requeue_intr) {
    usb_request_complete_callback_t intr_complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Ax88772b*>(ctx)->InterruptComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(request.take(), &intr_complete);

    FinishRequeue(1);
    return;
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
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

void Ax88772b::SubmitAndDrainTx(usb::Request<> request, eth::BorrowedOperation<> op) {
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  std::optional<fdf::StopCompleter> stop_completer;

  while (true) {
    const zx_status_t status = PrepareTxRequest(request, op.operation());
    if (status == ZX_OK) {
      if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
          tx_delay_us > 0) {
        zx_nanosleep(zx_deadline_after(ZX_USEC(tx_delay_us)));
      }
      usb_request_complete_callback_t complete = {
          .callback = [](void* ctx, usb_request_t* req) {
            static_cast<Ax88772b*>(ctx)->WriteComplete(req);
          },
          .ctx = this,
      };
      usb_.RequestQueue(request.take(), &complete);
    }

    {
      fbl::AutoLock lock(&mutex_);
      if (status != ZX_OK) {
        free_write_reqs_.Add(std::move(request));
        --in_flight_requests_;
      }
      if (--requeues_in_progress_ == 0) {
        requeues_done_.Broadcast();
      }
    }

    op.Complete(status);

    fbl::AutoLock lock(&mutex_);
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }

    if (!unbound_ && started_ && !pending_tx_queue_.is_empty()) {
      std::optional<usb::Request<>> next_req = free_write_reqs_.Get(request_size);
      if (next_req.has_value()) {
        std::optional<eth::BorrowedOperation<>> next_op = pending_tx_queue_.pop();
        ZX_DEBUG_ASSERT(next_op.has_value());
        request = std::move(*next_req);
        op = std::move(*next_op);
        in_flight_requests_++;
        requeues_in_progress_++;
        tx_completions_in_progress_++;
        continue;
      }
    }

    tx_submitting_ = false;
    TakeStopCompleterIfDrainedLocked(stop_completer);
    break;
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Ax88772b::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                   ethernet_impl_queue_tx_callback completion_cb, void* cookie) {
  eth::BorrowedOperation<> op(netbuf, completion_cb, cookie, sizeof(ethernet_netbuf_t));

  if (op.operation()->data_size > kUsbBufOutSize - kEthHeaderSize) {
    fdf::error("unsupported packet length {}", op.operation()->data_size);
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }

  std::optional<usb::Request<>> request;
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  {
    fbl::AutoLock lock(&mutex_);
    if (unbound_) {
      lock.release();
      op.Complete(ZX_ERR_PEER_CLOSED);
      return;
    }
    if (!started_) {
      lock.release();
      op.Complete(ZX_ERR_BAD_STATE);
      return;
    }
    if (tx_submitting_ || !pending_tx_queue_.is_empty()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }
    request = free_write_reqs_.Get(request_size);
    if (!request.has_value()) {
      pending_tx_queue_.push(std::move(op));
      return;
    }
    tx_submitting_ = true;
    in_flight_requests_++;
    requeues_in_progress_++;
    tx_completions_in_progress_++;
  }

  SubmitAndDrainTx(std::move(*request), std::move(op));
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
    in_flight_requests_++;
  }

  zx_status_t status = ZX_OK;
  {
    fbl::AutoLock control_lock(&control_mutex_);
    status = SetPromisc(static_cast<bool>(value));
  }

  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&mutex_);
    --in_flight_requests_;
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
  return status;
}

zx::result<> Ax88772b::Start(fdf::DriverContext context) {
  auto incoming = std::shared_ptr<fdf::Namespace>(context.take_incoming());

  zx::result<ddk::UsbProtocolClient> usb_client =
      compat::ConnectBanjo<ddk::UsbProtocolClient>(incoming);
  if (usb_client.is_error()) {
    fdf::error("Failed to connect to USB banjo protocol: {}", usb_client);
    return usb_client.take_error();
  }
  usb_protocol_t usb_proto = {};
  usb_client->GetProto(&usb_proto);
  usb_ = usb::UsbDevice(&usb_proto);
  if (!usb_.is_valid()) {
    fdf::error("Received invalid USB banjo protocol client");
    return zx::error(ZX_ERR_PROTOCOL_NOT_SUPPORTED);
  }

  std::optional<usb::InterfaceList> interfaces;
  zx_status_t status = usb::InterfaceList::Create(usb_, /*skip_alt=*/true, &interfaces);
  if (status != ZX_OK) {
    fdf::error("usb::InterfaceList::Create failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  auto intf_it = interfaces->begin();
  if (intf_it == interfaces->end() || intf_it->descriptor()->b_num_endpoints != 3) {
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  uint8_t bulk_in_addr = 0;
  uint8_t bulk_out_addr = 0;
  uint8_t intr_addr = 0;
  for (const auto& ep : intf_it->GetEndpointList()) {
    const usb_endpoint_descriptor_t* endp = ep.descriptor();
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
  parent_req_size_ = usb_.GetRequestSize();

  {
    fbl::AutoLock lock(&mutex_);
    for (size_t i = 0; i < kReadReqCount; i++) {
      std::optional<usb::Request<>> req;
      status = usb::Request<>::Alloc(&req, kUsbBufInSize, bulk_in_addr_, parent_req_size_);
      if (status != ZX_OK) {
        fdf::error("Failed to allocate read request: {}", zx_status_get_string(status));
        return zx::error(status);
      }
      free_read_reqs_.Add(std::move(*req));
    }
    for (size_t i = 0; i < kWriteReqCount; i++) {
      std::optional<usb::Request<>> req;
      status = usb::Request<>::Alloc(&req, kUsbBufOutSize, bulk_out_addr_, parent_req_size_);
      if (status != ZX_OK) {
        fdf::error("Failed to allocate write request: {}", zx_status_get_string(status));
        return zx::error(status);
      }
      free_write_reqs_.Add(std::move(*req));
    }
    for (size_t i = 0; i < kIntrReqCount; i++) {
      std::optional<usb::Request<>> req;
      status = usb::Request<>::Alloc(&req, kIntrReqSize, intr_addr_, parent_req_size_);
      if (status != ZX_OK) {
        fdf::error("Failed to allocate interrupt request: {}", zx_status_get_string(status));
        return zx::error(status);
      }
      free_intr_reqs_.Add(std::move(*req));
    }
  }

  status = InitHardware();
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

  auto cancel_ep = [this](uint8_t ep_addr) {
    if (ep_addr == 0) {
      return;
    }
    if (zx_status_t status = usb_.CancelAll(ep_addr); status == ZX_ERR_IO_NOT_PRESENT) {
      fdf::debug("Endpoint 0x{:02x} already absent during Stop", ep_addr);
    } else if (status != ZX_OK) {
      fdf::warn("Failed to cancel transfers on endpoint 0x{:02x}: {}", ep_addr,
                zx_status_get_string(status));
    }
  };
  cancel_ep(intr_addr_);
  cancel_ep(bulk_in_addr_);
  cancel_ep(bulk_out_addr_);

  {
    fbl::AutoLock lock(&mutex_);
    if (in_flight_requests_ > 0 || requeues_in_progress_ > 0 || tx_completions_in_progress_ > 0) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }
  completer(zx::ok());
}

}  // namespace asix_88772b

FUCHSIA_DRIVER_EXPORT2(asix_88772b::Ax88772b);
