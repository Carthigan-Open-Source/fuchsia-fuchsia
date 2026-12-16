// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "asix-88179.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/cksum.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/zircon-internal/align.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <iterator>
#include <memory>
#include <optional>
#include <string>
#include <tuple>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <usb/usb.h>

#include "asix-88179-regs.h"

namespace eth {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

namespace {

struct PhysrModeConfig {
  uint16_t media_mode;
  uint8_t link_speed;
};

// Maps raw PHYSR register value to the MAC media mode and PLSR-equivalent link speed.
constexpr std::optional<PhysrModeConfig> PhysrModeToConfig(uint16_t physr) {
  unsigned int mode = (physr & (AX88179_PHYSR_SPEED | AX88179_PHYSR_DUPLEX)) >> 13;
  switch (mode) {
    case 0:  // 10 Mbps, half-duplex
      return PhysrModeConfig{.media_mode = 0x0130, .link_speed = AX88179_PLSR_EPHY_10};
    case 1:  // 10 Mbps, full-duplex
      return PhysrModeConfig{.media_mode = 0x0132, .link_speed = AX88179_PLSR_EPHY_10};
    case 2:  // 100 Mbps, half-duplex
      return PhysrModeConfig{.media_mode = 0x0330, .link_speed = AX88179_PLSR_EPHY_100};
    // case 4: mode 4 (1G half) is invalid/unused
    case 3:  // 100 Mbps, full-duplex
      return PhysrModeConfig{.media_mode = 0x0332, .link_speed = AX88179_PLSR_EPHY_100};
    case 5:  // 1000 Mbps, full-duplex
      return PhysrModeConfig{.media_mode = 0x0133, .link_speed = AX88179_PLSR_EPHY_1000};
    default:
      return std::nullopt;
  }
}

// The array indices here correspond to the bit positions in the AX88179 MAC
// PLSR register.
constexpr uint8_t kBulkInConfig[5][5][5] = {
    {
        {0},
        {0},
        {0},
        {0},
        {0},
    },
    {
        // Full Speed
        {0},
        {0x07, 0xcc, 0x4c, 0x18, 0x08},  // 10 Mbps
        {0x07, 0xcc, 0x4c, 0x18, 0x08},  // 100 Mbps
        {0},
        {0x07, 0xcc, 0x4c, 0x18, 0x08},  // 1000 Mbps
    },
    {
        // High Speed
        {0},
        {0x07, 0xcc, 0x4c, 0x18, 0x08},  // 10 Mbps
        {0x07, 0xae, 0x07, 0x18, 0xff},  // 100 Mbps
        {0},
        {0x07, 0x20, 0x03, 0x16, 0xff},  // 1000 Mbps
    },
    {
        {0},
        {0},
        {0},
        {0},
        {0},
    },
    {
        // Super Speed
        {0},
        {0x07, 0xcc, 0x4c, 0x18, 0x08},  // 10 Mbps
        {0x07, 0xae, 0x07, 0x18, 0xff},  // 100 Mbps
        {0},
        {0x07, 0x4f, 0x00, 0x12, 0xff},  // 1000 Mbps
    },
};

bool IsTerminalStatus(zx_status_t status) {
  return status == ZX_ERR_IO_NOT_PRESENT || status == ZX_ERR_CANCELED ||
         status == ZX_ERR_PEER_CLOSED || status == ZX_ERR_BAD_STATE;
}

bool IsPermanentTransferError(zx_status_t status) {
  return IsTerminalStatus(status) || status == ZX_ERR_INVALID_ARGS ||
         status == ZX_ERR_NOT_SUPPORTED;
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

void Asix88179Ethernet::TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out) {
  if (stop_completer_.has_value() && in_flight_requests_ == 0 && requeues_in_progress_ == 0 &&
      tx_completions_in_progress_ == 0) {
    ZX_DEBUG_ASSERT(!out.has_value());
    out.emplace(std::move(*stop_completer_));
    stop_completer_.reset();
  }
}

template <typename T>
zx_status_t Asix88179Ethernet::ReadMac(uint8_t register_address, T* data) {
  static_assert(sizeof(T) <= UINT8_MAX);
  size_t out_length = 0;
  constexpr uint8_t kRegisterLength = sizeof(T);

  zx_status_t status = usb_.ControlIn(
      kVendorDeviceIn, AX88179_REQ_MAC, register_address, kRegisterLength, ZX_TIME_INFINITE,
      reinterpret_cast<uint8_t*>(data), kRegisterLength, &out_length);
  if (status == ZX_OK && out_length != kRegisterLength) {
    status = ZX_ERR_IO;
  }

  return status;
}

template <typename T>
zx_status_t Asix88179Ethernet::WriteMac(uint8_t register_address, const T& data) {
  static_assert(sizeof(T) <= UINT8_MAX);
  constexpr uint8_t kRegisterLength = sizeof(T);

  return usb_.ControlOut(kVendorDeviceOut, AX88179_REQ_MAC, register_address, kRegisterLength,
                         ZX_TIME_INFINITE, reinterpret_cast<const uint8_t*>(&data),
                         kRegisterLength);
}

zx_status_t Asix88179Ethernet::ReadPhy(uint8_t register_address, uint16_t* data) {
  size_t out_length = 0;
  zx_status_t status = usb_.ControlIn(kVendorDeviceIn, AX88179_REQ_PHY, AX88179_PHY_ID,
                                      register_address, ZX_TIME_INFINITE,
                                      reinterpret_cast<uint8_t*>(data), sizeof(*data), &out_length);
  if (status == ZX_OK && out_length != sizeof(*data)) {
    status = ZX_ERR_IO;
  }
  if (status == ZX_OK) {
    fdf::trace("read phy {:#x}: {:#x}", register_address, *data);
  }
  return status;
}

zx_status_t Asix88179Ethernet::WritePhy(uint8_t register_address, uint16_t data) {
  fdf::trace("write phy {:#x}: {:#x}", register_address, data);
  return usb_.ControlOut(kVendorDeviceOut, AX88179_REQ_PHY, AX88179_PHY_ID, register_address,
                         ZX_TIME_INFINITE, reinterpret_cast<const uint8_t*>(&data), sizeof(data));
}

zx_status_t Asix88179Ethernet::ConfigureBulkIn(uint8_t usb_mode, uint8_t link_speed) {
  const uint32_t usb_mode_bits = usb_mode;
  if ((usb_mode_bits & (usb_mode_bits - 1u)) != 0 || usb_mode >= std::size(kBulkInConfig)) {
    fdf::error("invalid usb mode: {:#x}", usb_mode);
    return ZX_ERR_INVALID_ARGS;
  }

  const uint32_t link_speed_bits = link_speed;
  const uint8_t speed_index = static_cast<uint8_t>(link_speed_bits >> 4u);
  if ((link_speed_bits & (link_speed_bits - 1u)) != 0 || (link_speed_bits & 0x0fu) != 0 ||
      speed_index >= std::size(kBulkInConfig[0])) {
    fdf::error("invalid eth speed: {:#x}", link_speed);
    return ZX_ERR_INVALID_ARGS;
  }

  zx_status_t status = WriteMac(AX88179_MAC_RQCR, kBulkInConfig[usb_mode][speed_index]);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_RQCR, zx_status_get_string(status));
  }
  return status;
}

zx_status_t Asix88179Ethernet::ConfigureMediumMode() {
  uint16_t data = 0;
  zx_status_t status = ReadPhy(AX88179_PHY_PHYSR, &data);
  if (status != ZX_OK) {
    fdf::error("ReadPhy to {:#x} failed: {}", AX88179_PHY_PHYSR, zx_status_get_string(status));
    return status;
  }

  auto config = PhysrModeToConfig(data);
  fdf::debug("PHYSR={:#x}", data);
  if (!config) {
    fdf::error("PHYSR mode invalid (physr={:#x})", data);
    return ZX_ERR_NOT_SUPPORTED;
  }

  status = WriteMac(AX88179_MAC_MSR, config->media_mode);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_MSR, zx_status_get_string(status));
    return status;
  }

  uint8_t plsr_value = 0;
  status = ReadMac(AX88179_MAC_PLSR, &plsr_value);
  if (status != ZX_OK) {
    fdf::error("ReadMac to {:#x} failed: {}", AX88179_MAC_PLSR, zx_status_get_string(status));
    return status;
  }

  const uint32_t plsr_bits = plsr_value;
  const uint8_t usb_mode =
      static_cast<uint8_t>(plsr_bits & static_cast<uint32_t>(AX88179_PLSR_USB_MASK));
  uint8_t link_speed =
      static_cast<uint8_t>(plsr_bits & static_cast<uint32_t>(AX88179_PLSR_EPHY_MASK));

  // PLSR EPHY speed bits may not be populated on some devices, so fall back to deriving speed from
  // the PHYSR register. For reference, ASIX's version 4.0.0 ax88179_178a Linux driver reads PHYSR
  // exclusively for ethernet speed so this is a valid fallback.
  if (link_speed == 0) {
    link_speed = config->link_speed;
  }

  return ConfigureBulkIn(usb_mode, link_speed);
}

void Asix88179Ethernet::Receive(usb::Request<>& request) {
  struct ReceiveHeader {
    uint16_t number_packets;
    uint16_t packet_header_offset;
  };
  static_assert(sizeof(ReceiveHeader) == 4);

  const size_t actual = request.request()->response.actual;
  if (actual > request.request()->size) {
    fdf::error("RX actual length {} exceeds buffer size {}", actual, request.request()->size);
    return;
  }
  if (actual < sizeof(ReceiveHeader)) {
    fdf::error("Receive short packet: {} bytes", actual);
    return;
  }

  zx_status_t status = request.CacheFlushInvalidate(0, actual);
  if (status != ZX_OK) {
    fdf::error("CacheFlushInvalidate failed: {}", zx_status_get_string(status));
    return;
  }

  uint8_t* read_data = nullptr;
  status = request.Mmap(reinterpret_cast<void**>(&read_data));
  if (status != ZX_OK) {
    fdf::error("mmap failed: {}", zx_status_get_string(status));
    return;
  }

  const size_t header_offset = actual - sizeof(ReceiveHeader);
  ReceiveHeader raw_header = {};
  memcpy(&raw_header, read_data + header_offset, sizeof(raw_header));
  const uint16_t number_packets = le16toh(raw_header.number_packets);
  const uint16_t packet_header_offset = le16toh(raw_header.packet_header_offset);

  if (number_packets < 1 || packet_header_offset >= header_offset) {
    fdf::error("Receive bad packet: number_packets={} packet_header_offset={} header_offset={}",
               number_packets, packet_header_offset, header_offset);
    return;
  }

  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  if (!ifc_.is_valid()) {
    return;
  }

  size_t offset = 0;
  for (size_t packet = 0; packet < number_packets; packet++) {
    const size_t pkt_hdr_offset = packet_header_offset + (packet * sizeof(uint32_t));
    if (pkt_hdr_offset > header_offset || sizeof(uint32_t) > header_offset - pkt_hdr_offset) {
      fdf::error("Receive packet header out of bounds: pkt_hdr_offset={} header_offset={}",
                 pkt_hdr_offset, header_offset);
      return;
    }

    uint32_t raw_packet_header = 0;
    memcpy(&raw_packet_header, read_data + pkt_hdr_offset, sizeof(raw_packet_header));
    const uint32_t packet_header = le32toh(raw_packet_header);

    const uint16_t packet_length =
        static_cast<uint16_t>((packet_header & static_cast<uint32_t>(AX88179_RX_PKTLEN)) >> 16u);
    if (packet_length < 2) {
      fdf::debug("Receive short packet (len={})", packet_length);
      return;
    }
    if (offset > packet_header_offset || packet_length > packet_header_offset - offset) {
      fdf::error("Receive invalid packet length {} > {} bytes remaining", packet_length,
                 offset <= packet_header_offset ? packet_header_offset - offset : 0);
      return;
    }

    bool drop = false;
    if ((packet_header & static_cast<uint32_t>(AX88179_RX_DROPPKT)) != 0) {
      fdf::trace("Receive DropPkt");
      drop = true;
    }
    if ((packet_header & static_cast<uint32_t>(AX88179_RX_MIIER)) != 0) {
      fdf::trace("Receive MII-Er");
      drop = true;
    }
    if ((packet_header & static_cast<uint32_t>(AX88179_RX_CRCER)) != 0) {
      fdf::trace("Receive CRC-Er");
      drop = true;
    }
    if ((packet_header & static_cast<uint32_t>(AX88179_RX_OK)) == 0) {
      fdf::trace("Receive !GoodPkt");
      drop = true;
    }
    if (!drop) {
      ifc_.Recv(read_data + offset + 2, packet_length - 2, 0);
    }

    // Advance past this packet in the completed read.
    offset += packet_length;
    offset = ZX_ALIGN(offset, 8);
  }
}

bool Asix88179Ethernet::HandleRecoverableTransferError(const char* tag, uint8_t ep_addr,
                                                       zx_status_t response_status,
                                                       std::atomic<uint64_t>* delay_us,
                                                       uint64_t delay_step, uint64_t max_delay) {
  if (response_status == ZX_ERR_IO_INVALID && delay_us != nullptr) {
    if (std::optional<uint64_t> new_delay =
            IncrementDelayCapped(*delay_us, delay_step, max_delay)) {
      fdf::debug("{} slowing down endpoint 0x{:02x} requests to {} usec", tag, ep_addr, *new_delay);
    }
  } else {
    fdf::debug("{} resetting endpoint 0x{:02x}: {}", tag, ep_addr,
               zx_status_get_string(response_status));
  }
  if (const zx_status_t reset_status = usb_.ResetEndpoint(ep_addr);
      IsPermanentTransferError(reset_status)) {
    fdf::debug("{} ResetEndpoint terminal status: {}", tag, zx_status_get_string(reset_status));
    return true;
  }
  return false;
}

void Asix88179Ethernet::ReadComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("ReadComplete terminal status: {}", zx_status_get_string(response_status));
    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&lock_);
      free_read_pool_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (stop_completer.has_value()) {
      (*stop_completer)(zx::ok());
    }
    return;
  }

  bool is_unbound = false;
  {
    fbl::AutoLock lock(&lock_);
    is_unbound = unbound_;
  }

  bool reset_terminal = false;
  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal = HandleRecoverableTransferError(
          "ReadComplete", bulk_in_address_, response_status, &rx_endpoint_delay_,
          kEthernetReceiveDelay, kEthernetMaxReceiveDelay);
    } else if (response_status == ZX_OK) {
      Receive(request);
    } else {
      fdf::warn("ReadComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<usb::Request<>> request_to_requeue;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && online_ && !reset_terminal) {
      request_to_requeue.emplace(std::move(request));
      requeues_in_progress_++;
    } else {
      free_read_pool_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (request_to_requeue.has_value()) {
    if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
        rx_delay_us > 0) {
      zx::nanosleep(zx::deadline_after(zx::usec(static_cast<int64_t>(rx_delay_us))));
    }
    usb_request_complete_callback_t complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Asix88179Ethernet*>(ctx)->ReadComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(request_to_requeue->take(), &complete);

    fbl::AutoLock lock(&lock_);
    if (--requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Asix88179Ethernet::WriteComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("WriteComplete terminal status: {}", zx_status_get_string(response_status));
    eth::BorrowedOperationQueue<> failed_ops;
    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&lock_);
      free_write_pool_.Add(std::move(request));
      --in_flight_requests_;
      --write_requests_in_flight_;
      if (!unbound_ && write_requests_in_flight_ == 0 && !pending_netbuf_queue_.is_empty()) {
        failed_ops = std::move(pending_netbuf_queue_);
        tx_completions_in_progress_++;
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (!failed_ops.is_empty()) {
      failed_ops.CompleteAll(ZX_ERR_UNAVAILABLE);
      fbl::AutoLock lock(&lock_);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (stop_completer.has_value()) {
      (*stop_completer)(zx::ok());
    }
    return;
  }

  bool is_unbound = false;
  {
    fbl::AutoLock lock(&lock_);
    is_unbound = unbound_;
  }

  bool reset_terminal = false;
  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal = HandleRecoverableTransferError(
          "WriteComplete", bulk_out_address_, response_status, &tx_endpoint_delay_,
          kEthernetTransmitDelay, kEthernetMaxTransmitDelay);
    } else if (response_status != ZX_OK) {
      fdf::warn("WriteComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<usb::Request<>> next;
  eth::BorrowedOperationQueue<> ok_ops;
  eth::BorrowedOperationQueue<> err_ops;
  zx_status_t err_status = ZX_ERR_INTERNAL;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_ || reset_terminal) {
      free_write_pool_.Add(std::move(request));
      --in_flight_requests_;
      --write_requests_in_flight_;
      if (!unbound_ && write_requests_in_flight_ == 0 && !pending_netbuf_queue_.is_empty()) {
        err_ops = std::move(pending_netbuf_queue_);
        err_status = ZX_ERR_UNAVAILABLE;
        tx_completions_in_progress_++;
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    } else {
      // If there are pending netbuf packets, add as many as possible to the request.
      request.request()->header.length = 0;
      int count = 0;
      while (auto netbuf_opt = pending_netbuf_queue_.pop()) {
        auto netbuf = std::move(*netbuf_opt);
        const zx_status_t append_status = RequestAppend(request, netbuf);
        if (append_status == ZX_ERR_BUFFER_TOO_SMALL) {
          if (count != 0) {
            pending_netbuf_queue_.push_next(std::move(netbuf));
            break;
          }
          fdf::error("failed to append netbuf to empty request (len={})",
                     netbuf.operation()->data_size);
          err_ops.push(std::move(netbuf));
          continue;
        }
        if (append_status != ZX_OK) {
          fdf::error("failed to append netbuf (len={}): {}", netbuf.operation()->data_size,
                     zx_status_get_string(append_status));
          err_ops.push(std::move(netbuf));
          continue;
        }
        ok_ops.push(std::move(netbuf));
        count++;
      }

      if (request.request()->header.length > 0) {
        pending_usb_transmit_queue_.push(std::move(request));
      } else {
        free_write_pool_.Add(std::move(request));
      }

      next = pending_usb_transmit_queue_.pop();
      if (next.has_value()) {
        requeues_in_progress_++;
      } else {
        --in_flight_requests_;
        --write_requests_in_flight_;
      }
      if (!ok_ops.is_empty() || !err_ops.is_empty()) {
        tx_completions_in_progress_++;
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (next.has_value()) {
    if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
        tx_delay_us > 0) {
      zx::nanosleep(zx::deadline_after(zx::usec(static_cast<int64_t>(tx_delay_us))));
    }
    usb_request_complete_callback_t complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Asix88179Ethernet*>(ctx)->WriteComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(next->take(), &complete);

    fbl::AutoLock lock(&lock_);
    if (--requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }

  if (!ok_ops.is_empty() || !err_ops.is_empty()) {
    ok_ops.CompleteAll(ZX_OK);
    err_ops.CompleteAll(err_status);
    fbl::AutoLock lock(&lock_);
    if (--tx_completions_in_progress_ == 0) {
      tx_completions_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Asix88179Ethernet::NotifyOfflineOnTerminalInterrupt() {
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_ || !online_) {
      return;
    }
  }
  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  bool notify = false;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && online_) {
      online_ = false;
      notify = true;
    }
  }
  if (notify && ifc_.is_valid()) {
    ifc_.Status(0);
  }
}

void Asix88179Ethernet::InterruptComplete(usb_request_t* usb_request) {
  usb::Request<> request(usb_request, parent_req_size_);
  const zx_status_t response_status = request.request()->response.status;

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("InterruptComplete terminal status: {}", zx_status_get_string(response_status));
    NotifyOfflineOnTerminalInterrupt();
    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&lock_);
      free_interrupt_pool_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (stop_completer.has_value()) {
      (*stop_completer)(zx::ok());
    }
    return;
  }

  bool is_unbound = false;
  bool was_online = false;
  {
    fbl::AutoLock lock(&lock_);
    is_unbound = unbound_;
    was_online = online_;
  }

  bool have_status = false;
  bool new_online = false;
  bool reset_terminal = false;
  if (!is_unbound) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal =
          HandleRecoverableTransferError("InterruptComplete", interrupt_address_, response_status);
    } else if (response_status == ZX_OK &&
               request.request()->response.actual == kInterruptRequestSize) {
      uint8_t status[kInterruptRequestSize] = {};
      if (zx::result<size_t> res = request.CachedCopyFrom(status, sizeof(status), 0);
          res.is_ok() && *res == kInterruptRequestSize) {
        have_status = true;
        new_online = (status[2] & 1u) != 0;
      } else {
        fdf::error("InterruptComplete CachedCopyFrom failed: {}", res.status_string());
      }
    } else if (response_status != ZX_OK) {
      fdf::warn("InterruptComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool notify_status = false;
  std::vector<usb::Request<>> reads_to_queue;
  if (!is_unbound && have_status) {
    if (new_online && !was_online) {
      zx_status_t mode_status = ZX_OK;
      {
        fbl::AutoLock control_lock(&control_mutex_);
        mode_status = ConfigureMediumMode();
      }
      if (mode_status == ZX_OK) {
        const size_t request_length = usb::Request<>::RequestSize(parent_req_size_);
        {
          fbl::AutoLock lock(&lock_);
          if (!unbound_) {
            online_ = true;
            while (auto pending_request = free_read_pool_.Get(request_length)) {
              reads_to_queue.push_back(std::move(*pending_request));
            }
            in_flight_requests_ += reads_to_queue.size();
            requeues_in_progress_ += reads_to_queue.size();
            notify_status = true;
          }
        }
        if (notify_status) {
          fdf::debug("now online");
        }
      }
    } else if (!new_online && was_online) {
      {
        fbl::AutoLock lock(&lock_);
        if (!unbound_) {
          online_ = false;
          notify_status = true;
        }
      }
      if (notify_status) {
        fdf::debug("now offline");
      }
    }
  }

  if (!reads_to_queue.empty()) {
    usb_request_complete_callback_t read_complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Asix88179Ethernet*>(ctx)->ReadComplete(req);
        },
        .ctx = this,
    };
    for (auto& read_req : reads_to_queue) {
      usb_.RequestQueue(read_req.take(), &read_complete);
    }
    fbl::AutoLock lock(&lock_);
    requeues_in_progress_ -= reads_to_queue.size();
    if (requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
  }

  if (notify_status) {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    bool current_online = false;
    bool current_unbound = false;
    {
      fbl::AutoLock lock(&lock_);
      current_online = online_;
      current_unbound = unbound_;
    }
    if (!current_unbound && ifc_.is_valid()) {
      ifc_.Status(current_online ? ETHERNET_STATUS_ONLINE : 0);
    }
  }

  if (reset_terminal) {
    NotifyOfflineOnTerminalInterrupt();
  }

  std::optional<usb::Request<>> intr_to_requeue;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && !reset_terminal) {
      intr_to_requeue.emplace(std::move(request));
      requeues_in_progress_++;
    } else {
      free_interrupt_pool_.Add(std::move(request));
      --in_flight_requests_;
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (intr_to_requeue.has_value()) {
    usb_request_complete_callback_t intr_complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Asix88179Ethernet*>(ctx)->InterruptComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(intr_to_requeue->take(), &intr_complete);

    fbl::AutoLock lock(&lock_);
    if (--requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }

  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

void Asix88179Ethernet::QueueInterruptRequests() {
  std::vector<usb::Request<>> requests;
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_) {
      return;
    }
    while (auto req = free_interrupt_pool_.Get(request_size)) {
      requests.push_back(std::move(*req));
    }
    in_flight_requests_ += requests.size();
    requeues_in_progress_ += requests.size();
  }

  usb_request_complete_callback_t complete = {
      .callback = [](void* ctx, usb_request_t* request) {
        static_cast<Asix88179Ethernet*>(ctx)->InterruptComplete(request);
      },
      .ctx = this,
  };
  for (auto& req : requests) {
    usb_.RequestQueue(req.take(), &complete);
  }

  std::optional<fdf::StopCompleter> stop_completer;
  if (!requests.empty()) {
    fbl::AutoLock lock(&lock_);
    requeues_in_progress_ -= requests.size();
    if (requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

zx_status_t Asix88179Ethernet::RequestAppend(usb::Request<>& request,
                                             const eth::BorrowedOperation<>& netbuf) {
  const size_t prev_offset = request.request()->header.length;
  const zx_off_t offset = ZX_ALIGN(prev_offset, 4);
  const size_t data_size = netbuf.operation()->data_size;

  struct {
    uint16_t transmit_length;
    uint16_t unused[3];
  } header = {
      .transmit_length = htole16(static_cast<uint16_t>(data_size)),
      .unused = {},
  };

  if (offset + sizeof(header) + data_size > kUsbBufferSize) {
    return ZX_ERR_BUFFER_TOO_SMALL;
  }

  if (offset > prev_offset) {
    constexpr uint8_t kZeroPad[4] = {};
    const size_t pad_length = offset - prev_offset;
    ssize_t copied = request.CopyTo(kZeroPad, pad_length, prev_offset);
    if (std::cmp_not_equal(copied, pad_length)) {
      return ZX_ERR_IO;
    }
  }

  ssize_t copied = request.CopyTo(&header, sizeof(header), offset);
  if (std::cmp_not_equal(copied, sizeof(header))) {
    return ZX_ERR_IO;
  }
  if (data_size > 0) {
    copied = request.CopyTo(netbuf.operation()->data_buffer, data_size, offset + sizeof(header));
    if (std::cmp_not_equal(copied, data_size)) {
      return ZX_ERR_IO;
    }
  }
  const size_t new_length = offset + sizeof(header) + data_size;
  zx_status_t status = request.CacheFlush(prev_offset, new_length - prev_offset);
  if (status != ZX_OK) {
    return status;
  }
  request.request()->header.length = new_length;

  return ZX_OK;
}

void Asix88179Ethernet::EthernetImplQueueTx(uint32_t options, ethernet_netbuf_t* netbuf,
                                            ethernet_impl_queue_tx_callback completion_cb,
                                            void* cookie) {
  eth::BorrowedOperation<> op(netbuf, completion_cb, cookie, sizeof(ethernet_netbuf_t));

  const size_t length = op.operation()->data_size;
  if (length > (kMtu + kMaxEthernetHeaderSize) ||
      (length > 0 && op.operation()->data_buffer == nullptr)) {
    fdf::error("invalid TX netbuf: {} (length={})",
               op.operation()->data_buffer == nullptr ? "null data_buffer" : "unsupported length",
               length);
    op.Complete(ZX_ERR_INVALID_ARGS);
    return;
  }

  std::optional<usb::Request<>> request_to_queue;
  zx_status_t op_status = ZX_OK;
  bool complete_op = false;
  const size_t request_size = usb::Request<>::RequestSize(parent_req_size_);
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_) {
      lock.release();
      op.Complete(ZX_ERR_PEER_CLOSED);
      return;
    }

    if (!pending_netbuf_queue_.is_empty()) {
      pending_netbuf_queue_.push(std::move(op));
      return;
    }

    std::optional<usb::Request<>> request = pending_usb_transmit_queue_.pop_last();
    if (request.has_value()) {
      // If the pending queue is not empty try to append to the last queued request.
      const zx_status_t append_status = RequestAppend(*request, op);
      if (append_status == ZX_ERR_BUFFER_TOO_SMALL) {
        pending_usb_transmit_queue_.push(std::move(*request));
        request.reset();
      } else if (append_status != ZX_OK) {
        // Keep previously buffered frames intact in pending_usb_transmit_queue_.
        pending_usb_transmit_queue_.push(std::move(*request));
        request.reset();
        fdf::error("append failed, length {}: {}", length, zx_status_get_string(append_status));
        op_status = ZX_ERR_INTERNAL;
        complete_op = true;
        tx_completions_in_progress_++;
      }
    }

    if (!complete_op && !request.has_value()) {
      // Grab a fresh request from the free write pool and append the packet.
      request = free_write_pool_.Get(request_size);
      if (!request.has_value()) {
        pending_netbuf_queue_.push(std::move(op));
        return;
      }
      request->request()->header.length = 0;
      if (zx_status_t status = RequestAppend(*request, op); status != ZX_OK) {
        fdf::error("append failed, length {}: {}", length, zx_status_get_string(status));
        free_write_pool_.Add(std::move(*request));
        request.reset();
        op_status = ZX_ERR_INTERNAL;
        complete_op = true;
        tx_completions_in_progress_++;
      }
    }

    if (!complete_op && request.has_value()) {
      const bool was_transmit_empty = pending_usb_transmit_queue_.is_empty();
      pending_usb_transmit_queue_.push(std::move(*request));
      complete_op = true;
      tx_completions_in_progress_++;
      if (!((options & ETHERNET_TX_OPT_MORE) && was_transmit_empty)) {
        request_to_queue = pending_usb_transmit_queue_.pop();
        in_flight_requests_++;
        write_requests_in_flight_++;
        requeues_in_progress_++;
      }
    }
  }

  if (request_to_queue.has_value()) {
    if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
        tx_delay_us > 0) {
      zx::nanosleep(zx::deadline_after(zx::usec(static_cast<int64_t>(tx_delay_us))));
    }
    usb_request_complete_callback_t complete = {
        .callback = [](void* ctx, usb_request_t* req) {
          static_cast<Asix88179Ethernet*>(ctx)->WriteComplete(req);
        },
        .ctx = this,
    };
    usb_.RequestQueue(request_to_queue->take(), &complete);

    fbl::AutoLock lock(&lock_);
    if (--requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
  }

  if (complete_op) {
    op.Complete(op_status);

    std::optional<fdf::StopCompleter> stop_completer;
    {
      fbl::AutoLock lock(&lock_);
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

zx_status_t Asix88179Ethernet::EthernetImplQuery(uint32_t options, ethernet_info_t* info) {
  if (options != 0 || info == nullptr) {
    return ZX_ERR_INVALID_ARGS;
  }

  *info = {};
  info->mtu = kMtu;
  memcpy(info->mac, mac_addr_.data(), mac_addr_.size());
  info->netbuf_size = eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t));

  return ZX_OK;
}

void Asix88179Ethernet::EthernetImplStop() {
  {
    fbl::AutoLock ethernet_lock(&ethernet_mutex_);
    ifc_.clear();
  }
  eth::BorrowedOperationQueue<> pending_tx;
  {
    fbl::AutoLock lock(&lock_);
    pending_tx = std::move(pending_netbuf_queue_);
    while (auto req = pending_usb_transmit_queue_.pop()) {
      free_write_pool_.Add(std::move(*req));
    }
    while (tx_completions_in_progress_ > 0) {
      tx_completions_done_.Wait(&lock_);
    }
  }
  pending_tx.CompleteAll(ZX_ERR_UNAVAILABLE);
}

zx_status_t Asix88179Ethernet::EthernetImplStart(const ethernet_ifc_protocol_t* ifc) {
  if (ifc == nullptr || ifc->ops == nullptr) {
    return ZX_ERR_INVALID_ARGS;
  }

  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  if (ifc_.is_valid()) {
    fdf::error("Already bound");
    return ZX_ERR_ALREADY_BOUND;
  }

  bool online = false;
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_) {
      return ZX_ERR_PEER_CLOSED;
    }
    online = online_;
  }

  ifc_ = ddk::EthernetIfcProtocolClient(ifc);
  fdf::info("Started");

  // Set status in case the link came up before start.
  ifc_.Status(online ? ETHERNET_STATUS_ONLINE : 0);

  return ZX_OK;
}

zx_status_t Asix88179Ethernet::TwiddleRcrBit(uint16_t bit, bool on) {
  uint16_t rcr_bits = 0;
  zx_status_t status = ReadMac(AX88179_MAC_RCR, &rcr_bits);
  if (status != ZX_OK) {
    fdf::error("ReadMac from {:#x} failed: {}", AX88179_MAC_RCR, zx_status_get_string(status));
    return status;
  }
  if (on) {
    rcr_bits |= bit;
  } else {
    rcr_bits &= static_cast<uint16_t>(~bit);
  }
  status = WriteMac(AX88179_MAC_RCR, rcr_bits);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_RCR, zx_status_get_string(status));
  }
  return status;
}

zx_status_t Asix88179Ethernet::SetPromisc(bool on) {
  return TwiddleRcrBit(AX88179_RCR_PROMISC, on);
}

zx_status_t Asix88179Ethernet::SetMulticastPromisc(bool on) {
  if (multicast_filter_overflow_ && !on) {
    return ZX_OK;
  }
  return TwiddleRcrBit(AX88179_RCR_AMALL, on);
}

void Asix88179Ethernet::SetFilterBit(const uint8_t* mac, uint8_t* filter) {
  // Invert the seed (standard is ~0) and output to get usable bits.
  const uint32_t crc = ~crc32(0, mac, ETH_MAC_SIZE);
  constexpr uint8_t kReverse[8] = {0, 4, 2, 6, 1, 5, 3, 7};
  filter[kReverse[crc & 7u]] |= static_cast<uint8_t>(1u << kReverse[(crc >> 3u) & 7u]);
}

zx_status_t Asix88179Ethernet::SetMulticastFilter(int32_t n_addresses, const uint8_t* address_bytes,
                                                  size_t address_size) {
  if (n_addresses == ETHERNET_MULTICAST_FILTER_OVERFLOW ||
      n_addresses > kMaxMulticastFilterAddress) {
    zx_status_t status = SetMulticastPromisc(true);
    if (status == ZX_OK) {
      multicast_filter_overflow_ = true;
    }
    return status;
  }
  if (n_addresses < 0 || (n_addresses > 0 && address_bytes == nullptr)) {
    return ZX_ERR_INVALID_ARGS;
  }
  if (address_size / ETH_MAC_SIZE < static_cast<size_t>(n_addresses)) {
    return ZX_ERR_OUT_OF_RANGE;
  }

  uint8_t filter[kMulticastFilterNBytes] = {};
  for (int32_t i = 0; i < n_addresses; i++) {
    SetFilterBit(address_bytes + (static_cast<size_t>(i) * ETH_MAC_SIZE), filter);
  }
  zx_status_t status = WriteMac(AX88179_MAC_MFA, filter);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_MFA, zx_status_get_string(status));
    return status;
  }
  multicast_filter_overflow_ = false;
  return ZX_OK;
}

zx_status_t Asix88179Ethernet::EthernetImplSetParam(uint32_t param, int32_t value,
                                                    const uint8_t* data, size_t data_size) {
  fbl::AutoLock control_lock(&control_mutex_);
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_) {
      return ZX_ERR_PEER_CLOSED;
    }
  }

  switch (param) {
    case ETHERNET_SETPARAM_PROMISC:
      return SetPromisc(static_cast<bool>(value));
    case ETHERNET_SETPARAM_MULTICAST_PROMISC:
      return SetMulticastPromisc(static_cast<bool>(value));
    case ETHERNET_SETPARAM_MULTICAST_FILTER:
      return SetMulticastFilter(value, data, data_size);
    case ETHERNET_SETPARAM_DUMP_REGS:
      DumpRegs();
      return ZX_OK;
    default:
      return ZX_ERR_NOT_SUPPORTED;
  }
}

template <uint8_t N>
void Asix88179Ethernet::DumpRegister(const char* name, uint8_t register_address) {
  static_assert(N <= sizeof(uint64_t));
  std::array<uint8_t, N> bytes = {};

  zx_status_t status = ReadMac(register_address, &bytes);
  if (status != ZX_OK) {
    fdf::error("could not read reg {}: {}", name, zx_status_get_string(status));
  } else {
    uint64_t value = 0;
    memcpy(&value, bytes.data(), bytes.size());
    fdf::trace("reg {} = {:x}", name, value);
  }
}

#define STRINGIFY(x) #x

void Asix88179Ethernet::DumpRegs() {
  DumpRegister<1>(STRINGIFY(AX88179_MAC_PLSR), AX88179_MAC_PLSR);
  DumpRegister<1>(STRINGIFY(AX88179_MAC_GSR), AX88179_MAC_GSR);
  DumpRegister<1>(STRINGIFY(AX88179_MAC_SMSR), AX88179_MAC_SMSR);
  DumpRegister<1>(STRINGIFY(AX88179_MAC_CSR), AX88179_MAC_CSR);
  DumpRegister<2>(STRINGIFY(AX88179_MAC_RCR), AX88179_MAC_RCR);
  DumpRegister<kMulticastFilterNBytes>(STRINGIFY(AX88179_MAC_MFA), AX88179_MAC_MFA);
  DumpRegister<3>(STRINGIFY(AX88179_MAC_IPGCR), AX88179_MAC_IPGCR);
  DumpRegister<1>(STRINGIFY(AX88179_MAC_TR), AX88179_MAC_TR);
  DumpRegister<2>(STRINGIFY(AX88179_MAC_MSR), AX88179_MAC_MSR);
  DumpRegister<1>(STRINGIFY(AX88179_MAC_MMSR), AX88179_MAC_MMSR);
}

#undef STRINGIFY

zx_status_t Asix88179Ethernet::InitializeRegisters() {
  fbl::AutoLock control_lock(&control_mutex_);

  // Enable embedded PHY.
  zx_status_t status = WriteMac<uint16_t>(AX88179_MAC_EPPRCR, 0x0000);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_EPPRCR, zx_status_get_string(status));
    return status;
  }
  zx::nanosleep(zx::deadline_after(zx::msec(1)));

  status = WriteMac<uint16_t>(AX88179_MAC_EPPRCR, 0x0020);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_EPPRCR, zx_status_get_string(status));
    return status;
  }
  zx::nanosleep(zx::deadline_after(zx::msec(200)));

  // Switch clock to normal speed.
  status = WriteMac<uint8_t>(AX88179_MAC_CLKSR, 0x03);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_CLKSR, zx_status_get_string(status));
    return status;
  }
  zx::nanosleep(zx::deadline_after(zx::msec(1)));

  // Read the MAC addr.
  status = ReadMac(AX88179_MAC_NIDR, &mac_addr_);
  if (status != ZX_OK) {
    fdf::error("ReadMac to {:#x} failed: {}", AX88179_MAC_NIDR, zx_status_get_string(status));
    return status;
  }

  fdf::info("MAC address: {:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}", mac_addr_[0], mac_addr_[1],
            mac_addr_[2], mac_addr_[3], mac_addr_[4], mac_addr_[5]);

  // Ensure that the MAC RX is disabled.
  status = WriteMac<uint16_t>(AX88179_MAC_RCR, 0x0000);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_RCR, zx_status_get_string(status));
    return status;
  }

  // Set RX Bulk-in sizes -- use USB 3.0/1000Mbps at this point.
  status = ConfigureBulkIn(AX88179_PLSR_USB_SS, AX88179_PLSR_EPHY_1000);
  if (status != ZX_OK) {
    return status;
  }

  // Configure flow control watermark.
  status = WriteMac<uint8_t>(AX88179_MAC_PWLLR, 0x3c);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_PWLLR, zx_status_get_string(status));
    return status;
  }
  status = WriteMac<uint8_t>(AX88179_MAC_PWLHR, 0x5c);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_PWLHR, zx_status_get_string(status));
    return status;
  }

  // RX/TX checksum offload: ipv4, tcp, udp, tcpv6, udpv6.
  status = WriteMac<uint8_t>(AX88179_MAC_CRCR, 0x67);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_CRCR, zx_status_get_string(status));
    return status;
  }
  status = WriteMac<uint8_t>(AX88179_MAC_CTCR, 0x67);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_CTCR, zx_status_get_string(status));
    return status;
  }

  // PHY auto-negotiation.
  uint16_t phy_data = 0;
  status = ReadPhy(AX88179_PHY_BMCR, &phy_data);
  if (status != ZX_OK) {
    fdf::error("ReadPhy to {:#x} failed: {}", AX88179_PHY_BMCR, zx_status_get_string(status));
    return status;
  }
  phy_data |= 0x1200;
  status = WritePhy(AX88179_PHY_BMCR, phy_data);
  if (status != ZX_OK) {
    fdf::error("WritePhy to {:#x} failed: {}", AX88179_PHY_BMCR, zx_status_get_string(status));
    return status;
  }

  // Default Ethernet medium mode.
  status = WriteMac<uint16_t>(AX88179_MAC_MSR, 0x013b);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_MSR, zx_status_get_string(status));
    return status;
  }

  // Enable MAC RX.
  // TODO(eventually): Once we get IGMP, turn off AMALL unless someone wants it.
  status = WriteMac<uint16_t>(AX88179_MAC_RCR, AX88179_RCR_AMALL | AX88179_RCR_AB | AX88179_RCR_AM |
                                                   AX88179_RCR_SO | AX88179_RCR_DROP_CRCE_N |
                                                   AX88179_RCR_IPE_N);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_RCR, zx_status_get_string(status));
    return status;
  }

  uint8_t filter[kMulticastFilterNBytes] = {};
  status = WriteMac(AX88179_MAC_MFA, filter);
  if (status != ZX_OK) {
    fdf::error("WriteMac to {:#x} failed: {}", AX88179_MAC_MFA, zx_status_get_string(status));
    return status;
  }

  return ZX_OK;
}

zx::result<> Asix88179Ethernet::Start(fdf::DriverContext context) {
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

  // Find our endpoints.
  std::optional<usb::InterfaceList> usb_interface_list;
  zx_status_t status = usb::InterfaceList::Create(usb_, /*skip_alt=*/true, &usb_interface_list);
  if (status != ZX_OK) {
    fdf::error("usb::InterfaceList::Create failed: {}", zx_status_get_string(status));
    return zx::error(status);
  }

  auto interface = usb_interface_list->begin();
  if (interface == usb_interface_list->end()) {
    fdf::error("No USB interface found");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }
  const usb_interface_descriptor_t* interface_descriptor = interface->descriptor();
  if (interface_descriptor->b_num_endpoints < 3) {
    fdf::error("Wrong number of endpoints: {}", interface_descriptor->b_num_endpoints);
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  uint8_t bulk_in_address = 0;
  uint8_t bulk_out_address = 0;
  uint8_t interrupt_address = 0;

  for (auto endpoint : interface->GetEndpointList()) {
    const usb_endpoint_descriptor_t* endp = endpoint.descriptor();
    if (usb_ep_direction(endp) == fdescriptor::EndpointDirection::kOut) {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_out_address = endp->b_endpoint_address;
      }
    } else {
      if (usb_ep_type(endp) == fdescriptor::EndpointType::kBulk) {
        bulk_in_address = endp->b_endpoint_address;
      } else if (usb_ep_type(endp) == fdescriptor::EndpointType::kInterrupt) {
        interrupt_address = endp->b_endpoint_address;
      }
    }
  }

  if (usb_ep_num(bulk_in_address) == 0 || usb_ep_num(bulk_out_address) == 0 ||
      usb_ep_num(interrupt_address) == 0) {
    fdf::error("could not find required USB endpoints");
    return zx::error(ZX_ERR_NOT_SUPPORTED);
  }

  bulk_in_address_ = bulk_in_address;
  bulk_out_address_ = bulk_out_address;
  interrupt_address_ = interrupt_address;
  parent_req_size_ = usb_.GetRequestSize();

  {
    fbl::AutoLock lock(&lock_);
    for (size_t i = 0; i < kReadRequestCount; i++) {
      std::optional<usb::Request<>> request;
      status = usb::Request<>::Alloc(&request, kUsbBufferSize, bulk_in_address_, parent_req_size_);
      if (status != ZX_OK || !request.has_value()) {
        fdf::error("allocating reads failed: {}", zx_status_get_string(status));
        return zx::error(status != ZX_OK ? status : ZX_ERR_NO_MEMORY);
      }
      free_read_pool_.Add(std::move(*request));
    }

    for (size_t i = 0; i < kWriteRequestCount; i++) {
      std::optional<usb::Request<>> request;
      status = usb::Request<>::Alloc(&request, kUsbBufferSize, bulk_out_address_, parent_req_size_);
      if (status != ZX_OK || !request.has_value()) {
        fdf::error("allocating writes failed: {}", zx_status_get_string(status));
        return zx::error(status != ZX_OK ? status : ZX_ERR_NO_MEMORY);
      }
      free_write_pool_.Add(std::move(*request));
    }

    for (size_t i = 0; i < kInterruptRequestCount; i++) {
      std::optional<usb::Request<>> request;
      status = usb::Request<>::Alloc(&request, kInterruptRequestSize, interrupt_address_,
                                     parent_req_size_);
      if (status != ZX_OK || !request.has_value()) {
        fdf::error("allocating interrupt failed: {}", zx_status_get_string(status));
        return zx::error(status != ZX_OK ? status : ZX_ERR_NO_MEMORY);
      }
      free_interrupt_pool_.Add(std::move(*request));
    }
  }

  status = InitializeRegisters();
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

void Asix88179Ethernet::Stop(fdf::StopCompleter completer) {
  {
    fbl::AutoLock lock(&lock_);
    unbound_ = true;
    online_ = false;
    while (requeues_in_progress_ > 0) {
      requeues_done_.Wait(&lock_);
    }
    // EthernetImplStop() returns the client's netbufs. Anything still queued belongs to a client
    // that is already gone, so release it without calling its completion callback.
    while (auto op = pending_netbuf_queue_.pop()) {
      std::ignore = op->take();
    }
    while (auto req = pending_usb_transmit_queue_.pop()) {
      free_write_pool_.Add(std::move(*req));
    }
  }

  auto cancel_ep = [this](uint8_t ep_addr) {
    if (ep_addr == 0) {
      return;
    }
    if (zx_status_t status = usb_.CancelAll(ep_addr); IsTerminalStatus(status)) {
      fdf::debug("Endpoint 0x{:02x} already absent during Stop: {}", ep_addr,
                 zx_status_get_string(status));
    } else if (status != ZX_OK) {
      fdf::warn("Failed to cancel transfers on endpoint 0x{:02x}: {}", ep_addr,
                zx_status_get_string(status));
    }
  };
  cancel_ep(interrupt_address_);
  cancel_ep(bulk_in_address_);
  cancel_ep(bulk_out_address_);

  {
    fbl::AutoLock lock(&lock_);
    if (in_flight_requests_ > 0 || requeues_in_progress_ > 0 || tx_completions_in_progress_ > 0) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }
  completer(zx::ok());
}

}  // namespace eth

FUCHSIA_DRIVER_EXPORT2(eth::Asix88179Ethernet);
