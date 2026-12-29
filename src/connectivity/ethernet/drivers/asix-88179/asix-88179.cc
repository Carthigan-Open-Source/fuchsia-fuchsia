// Copyright 2016 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "asix-88179.h"

#include <endian.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <lib/cksum.h>
#include <lib/driver/compat/cpp/banjo_client.h>
#include <lib/driver/component/cpp/driver_export2.h>
#include <lib/driver/component/cpp/node_add_args.h>
#include <lib/driver/logging/cpp/logger.h>
#include <lib/fit/defer.h>
#include <lib/zircon-internal/align.h>
#include <lib/zx/time.h>
#include <zircon/assert.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/syscalls.h>

#include <algorithm>
#include <array>
#include <cstring>
#include <iterator>
#include <memory>
#include <optional>
#include <span>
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
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace fusb = fuchsia_hardware_usb;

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

zx::result<usb::MappedVmo> ValidateAndMapSingleVmoBuffer(
    const usb::FidlRequest& request, usb::EndpointClient<Asix88179Ethernet>& ep) {
  if (!request->data().has_value() || request->data()->size() != 1 ||
      !request->data()->at(0).vmo_id().has_value()) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  return ep.GetMapped()(*request->data()->at(0).vmo_id());
}

zx::result<std::span<const uint8_t>> MapAndInvalidateInBuffer(const usb::FidlRequest& request,
                                                              const usb::MappedVmo& mapped,
                                                              size_t max_buf_size,
                                                              size_t transfer_size) {
  if (!request->data().has_value() || request->data()->size() != 1) {
    return zx::error(ZX_ERR_INVALID_ARGS);
  }
  const auto& region = request->data()->at(0);
  const size_t reg_offset = region.offset().value_or(0);
  if (transfer_size > max_buf_size || reg_offset > mapped.size ||
      transfer_size > mapped.size - reg_offset) {
    return zx::error(ZX_ERR_OUT_OF_RANGE);
  }
  const auto* data =
      reinterpret_cast<const uint8_t*>(static_cast<uintptr_t>(mapped.addr) + reg_offset);
  if (transfer_size > 0) {
    const zx_status_t status =
        zx_cache_flush(data, transfer_size, ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
    if (status != ZX_OK) {
      return zx::error(status);
    }
  }
  return zx::ok(std::span<const uint8_t>(data, transfer_size));
}

size_t TxRequestLength(const usb::FidlRequest& request) {
  if (!request->data().has_value() || request->data()->empty()) {
    return 0;
  }
  return request->data()->at(0).size().value_or(0);
}

void ResetTxRequestLength(usb::FidlRequest& request) {
  if (request->data().has_value() && !request->data()->empty()) {
    request->data()->at(0).offset(0).size(0);
  }
}

}  // namespace

void Asix88179Ethernet::TakeStopCompleterIfDrainedLocked(std::optional<fdf::StopCompleter>& out) {
  if (stop_completer_.has_value() && requeues_in_progress_ == 0 &&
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

zx_status_t Asix88179Ethernet::PrepareInRequest(usb::FidlRequest& request,
                                                const usb::MappedVmo& mapped,
                                                size_t expected_size) {
  if (!request->data().has_value() || request->data()->size() != 1) {
    fdf::error("Invalid IN request buffer geometry (expected {} bytes)", expected_size);
    return ZX_ERR_INTERNAL;
  }
  if (mapped.size < expected_size) {
    fdf::error("Invalid IN request buffer size {} (expected at least {} bytes)", mapped.size,
               expected_size);
    return ZX_ERR_INTERNAL;
  }
  request->data()->at(0).offset(0).size(expected_size);
  const zx_status_t status = zx_cache_flush(reinterpret_cast<void*>(mapped.addr), expected_size,
                                            ZX_CACHE_FLUSH_DATA | ZX_CACHE_FLUSH_INVALIDATE);
  if (status != ZX_OK) {
    fdf::error("IN request cache flush/invalidate failed: {}", zx_status_get_string(status));
    return status;
  }
  return ZX_OK;
}

zx_status_t Asix88179Ethernet::PrepareInRequest(usb::FidlRequest& request,
                                                usb::EndpointClient<Asix88179Ethernet>& ep,
                                                size_t expected_size) {
  zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, ep);
  if (mapped.is_error()) {
    fdf::error("IN request failed to resolve VMO mapping: {}", mapped);
    return mapped.status_value();
  }
  return PrepareInRequest(request, *mapped, expected_size);
}

void Asix88179Ethernet::OnEndpointUnbind(const char* name, fidl::UnbindInfo info) {
  bool expected = false;
  bool was_online = false;
  eth::BorrowedOperationQueue<> dropped_tx;
  {
    fbl::AutoLock lock(&lock_);
    expected = unbound_;
    was_online = online_;
    online_ = false;
    endpoints_unbound_ = true;
    while (!pending_usb_transmit_queue_.empty()) {
      bulk_out_ep_.PutRequest(std::move(pending_usb_transmit_queue_.front()));
      pending_usb_transmit_queue_.pop_front();
    }
    if (!expected) {
      dropped_tx = std::move(pending_netbuf_queue_);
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
      fbl::AutoLock lock(&lock_);
      is_unbound = unbound_;
    }
    if (!is_unbound && ifc_.is_valid()) {
      ifc_.Status(0);
    }
  }

  if (!dropped_tx.is_empty()) {
    dropped_tx.CompleteAll(ZX_ERR_PEER_CLOSED);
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

void Asix88179Ethernet::Receive(const usb::FidlRequest& request, const usb::MappedVmo& mapped,
                                size_t transfer_size) {
  struct ReceiveHeader {
    uint16_t number_packets;
    uint16_t packet_header_offset;
  };
  static_assert(sizeof(ReceiveHeader) == 4);

  if (transfer_size > kUsbBufferSize) {
    fdf::error("RX actual length {} exceeds buffer size {}", transfer_size, kUsbBufferSize);
    return;
  }
  if (transfer_size < sizeof(ReceiveHeader)) {
    fdf::error("Receive short packet: {} bytes", transfer_size);
    return;
  }

  zx::result<std::span<const uint8_t>> buffer =
      MapAndInvalidateInBuffer(request, mapped, kUsbBufferSize, transfer_size);
  if (buffer.is_error()) {
    fdf::error("RX completion buffer error (transfer_size {}): {}", transfer_size, buffer);
    return;
  }

  const uint8_t* read_data = buffer->data();
  const size_t actual = buffer->size();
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

void Asix88179Ethernet::HandleReadCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("ReadComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, bulk_in_ep_);
  if (mapped.is_error()) {
    fdf::error("ReadComplete received malformed request buffer ({}); dropping request", mapped);
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
  const size_t transfer_size = completion.transfer_size().value_or(0);

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("ReadComplete terminal status: {}", zx_status_get_string(response_status));
    bulk_in_ep_.PutRequest(std::move(request));
    return;
  }

  bool is_stopped = false;
  {
    fbl::AutoLock lock(&lock_);
    is_stopped = unbound_ || endpoints_unbound_;
  }

  bool reset_terminal = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal = HandleRecoverableTransferError(
          "ReadComplete", bulk_in_address_, response_status, &rx_endpoint_delay_,
          kEthernetReceiveDelay, kEthernetMaxReceiveDelay);
    } else if (response_status == ZX_OK) {
      Receive(request, *mapped, transfer_size);
    } else {
      fdf::warn("ReadComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<usb::FidlRequest> request_to_requeue;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && !endpoints_unbound_ && online_ && !reset_terminal) {
      request_to_requeue.emplace(std::move(request));
      requeues_in_progress_++;
    } else {
      bulk_in_ep_.PutRequest(std::move(request));
    }
  }

  if (request_to_requeue.has_value()) {
    if (const uint64_t rx_delay_us = rx_endpoint_delay_.load(std::memory_order_relaxed);
        rx_delay_us > 0) {
      zx::nanosleep(zx::deadline_after(zx::usec(static_cast<int64_t>(rx_delay_us))));
    }
    if (PrepareInRequest(*request_to_requeue, *mapped, kUsbBufferSize) == ZX_OK) {
      fidl::OneWayStatus status = bulk_in_ep_.QueueRequest(std::move(*request_to_requeue));
      if (!status.ok()) {
        bool stopped = false;
        {
          fbl::AutoLock lock(&lock_);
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
      bulk_in_ep_.PutRequest(std::move(*request_to_requeue));
    }

    std::optional<fdf::StopCompleter> stop_completer;
    {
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
}

void Asix88179Ethernet::ReadComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleReadCompletion(std::move(completion));
  }
}

void Asix88179Ethernet::FinishDroppedWriteRequest() {
  eth::BorrowedOperationQueue<> failed_ops;
  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&lock_);
    --write_requests_in_flight_;
    if (!unbound_ && !endpoints_unbound_ && write_requests_in_flight_ == 0 &&
        !pending_netbuf_queue_.is_empty()) {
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
}

void Asix88179Ethernet::HandleWriteCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("WriteComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  if (zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, bulk_out_ep_);
      mapped.is_error()) {
    fdf::error("WriteComplete received malformed request buffer ({}); dropping request", mapped);
    FinishDroppedWriteRequest();
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("WriteComplete terminal status: {}", zx_status_get_string(response_status));
    bulk_out_ep_.PutRequest(std::move(request));
    FinishDroppedWriteRequest();
    return;
  }

  bool is_stopped = false;
  {
    fbl::AutoLock lock(&lock_);
    is_stopped = unbound_ || endpoints_unbound_;
  }

  bool reset_terminal = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal = HandleRecoverableTransferError(
          "WriteComplete", bulk_out_address_, response_status, &tx_endpoint_delay_,
          kEthernetTransmitDelay, kEthernetMaxTransmitDelay);
    } else if (response_status != ZX_OK) {
      fdf::warn("WriteComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  std::optional<usb::FidlRequest> next;
  eth::BorrowedOperationQueue<> ok_ops;
  eth::BorrowedOperationQueue<> err_ops;
  zx_status_t err_status = ZX_ERR_INTERNAL;
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_ || endpoints_unbound_ || reset_terminal) {
      bulk_out_ep_.PutRequest(std::move(request));
      --write_requests_in_flight_;
      if (!unbound_ && !endpoints_unbound_ && write_requests_in_flight_ == 0 &&
          !pending_netbuf_queue_.is_empty()) {
        err_ops = std::move(pending_netbuf_queue_);
        err_status = ZX_ERR_UNAVAILABLE;
        tx_completions_in_progress_++;
      }
    } else {
      // If there are pending netbuf packets, add as many as possible to the request.
      ResetTxRequestLength(request);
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

      if (TxRequestLength(request) > 0) {
        pending_usb_transmit_queue_.push_back(std::move(request));
      } else {
        bulk_out_ep_.PutRequest(std::move(request));
      }

      if (!pending_usb_transmit_queue_.empty()) {
        next.emplace(std::move(pending_usb_transmit_queue_.front()));
        pending_usb_transmit_queue_.pop_front();
        requeues_in_progress_++;
      } else {
        --write_requests_in_flight_;
      }
      if (!ok_ops.is_empty() || !err_ops.is_empty()) {
        tx_completions_in_progress_++;
      }
    }
  }

  std::optional<fdf::StopCompleter> stop_completer;
  zx_status_t send_status = ZX_OK;
  if (next.has_value()) {
    if (const uint64_t tx_delay_us = tx_endpoint_delay_.load(std::memory_order_relaxed);
        tx_delay_us > 0) {
      zx::nanosleep(zx::deadline_after(zx::usec(static_cast<int64_t>(tx_delay_us))));
    }
    fidl::OneWayStatus queue_status = bulk_out_ep_.QueueRequest(std::move(*next));
    if (!queue_status.ok()) {
      // EndpointClient::QueueRequest has already returned |*next| to the free pool.
      send_status = queue_status.status();
      bool stopped = false;
      {
        fbl::AutoLock lock(&lock_);
        stopped = unbound_ || endpoints_unbound_;
      }
      if (stopped) {
        fdf::debug("Bulk OUT QueueRequest failed after stop/unbind: {}",
                   queue_status.FormatDescription());
      } else {
        fdf::warn("Bulk OUT QueueRequest failed: {}", queue_status.FormatDescription());
      }
    }

    eth::BorrowedOperationQueue<> stranded_ops;
    {
      fbl::AutoLock lock(&lock_);
      if (!queue_status.ok()) {
        --write_requests_in_flight_;
        if (!unbound_ && !endpoints_unbound_ && write_requests_in_flight_ == 0 &&
            !pending_netbuf_queue_.is_empty()) {
          stranded_ops = std::move(pending_netbuf_queue_);
          tx_completions_in_progress_++;
        }
      }
      if (--requeues_in_progress_ == 0) {
        requeues_done_.Broadcast();
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
    if (!stranded_ops.is_empty()) {
      stranded_ops.CompleteAll(ZX_ERR_UNAVAILABLE);
      fbl::AutoLock lock(&lock_);
      if (--tx_completions_in_progress_ == 0) {
        tx_completions_done_.Broadcast();
      }
      TakeStopCompleterIfDrainedLocked(stop_completer);
    }
  }

  if (!ok_ops.is_empty() || !err_ops.is_empty()) {
    ok_ops.CompleteAll(send_status);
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
    if (unbound_ || endpoints_unbound_ || !online_) {
      return;
    }
  }
  fbl::AutoLock ethernet_lock(&ethernet_mutex_);
  bool notify = false;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && !endpoints_unbound_ && online_) {
      online_ = false;
      notify = true;
    }
  }
  if (notify && ifc_.is_valid()) {
    ifc_.Status(0);
  }
}

void Asix88179Ethernet::WriteComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleWriteCompletion(std::move(completion));
  }
}

void Asix88179Ethernet::HandleInterruptCompletion(fendpoint::Completion completion) {
  if (!completion.request().has_value()) {
    fdf::error("InterruptComplete received completion without request");
    return;
  }
  usb::FidlRequest request(std::move(*completion.request()));
  zx::result<usb::MappedVmo> mapped = ValidateAndMapSingleVmoBuffer(request, intr_ep_);
  if (mapped.is_error()) {
    fdf::error("InterruptComplete received malformed request buffer ({}); dropping request",
               mapped);
    NotifyOfflineOnTerminalInterrupt();
    return;
  }
  const zx_status_t response_status = completion.status().value_or(ZX_ERR_INTERNAL);
  const size_t transfer_size = completion.transfer_size().value_or(0);

  if (IsPermanentTransferError(response_status)) {
    fdf::debug("InterruptComplete terminal status: {}", zx_status_get_string(response_status));
    NotifyOfflineOnTerminalInterrupt();
    intr_ep_.PutRequest(std::move(request));
    return;
  }

  bool is_stopped = false;
  bool was_online = false;
  {
    fbl::AutoLock lock(&lock_);
    is_stopped = unbound_ || endpoints_unbound_;
    was_online = online_;
  }

  bool have_status = false;
  bool new_online = false;
  bool reset_terminal = false;
  if (!is_stopped) {
    if (response_status == ZX_ERR_IO_REFUSED || response_status == ZX_ERR_IO_INVALID) {
      reset_terminal =
          HandleRecoverableTransferError("InterruptComplete", interrupt_address_, response_status);
    } else if (response_status == ZX_OK && transfer_size == kInterruptRequestSize) {
      zx::result<std::span<const uint8_t>> buffer =
          MapAndInvalidateInBuffer(request, *mapped, kInterruptRequestSize, transfer_size);
      if (buffer.is_ok()) {
        have_status = true;
        new_online = ((*buffer)[2] & 1u) != 0;
      } else {
        fdf::error("InterruptComplete failed to read status buffer: {}", buffer);
      }
    } else if (response_status != ZX_OK) {
      fdf::warn("InterruptComplete unexpected status: {}", zx_status_get_string(response_status));
    }
  }

  bool notify_status = false;
  std::vector<usb::FidlRequest> reads_to_queue;
  if (!is_stopped && have_status) {
    if (new_online && !was_online) {
      zx_status_t mode_status = ZX_OK;
      {
        fbl::AutoLock control_lock(&control_mutex_);
        mode_status = ConfigureMediumMode();
      }
      if (mode_status == ZX_OK) {
        {
          fbl::AutoLock lock(&lock_);
          if (!unbound_ && !endpoints_unbound_) {
            online_ = true;
            while (std::optional<usb::FidlRequest> pending_request = bulk_in_ep_.GetRequest()) {
              reads_to_queue.push_back(std::move(*pending_request));
            }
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
        if (!unbound_ && !endpoints_unbound_) {
          online_ = false;
          notify_status = true;
        }
      }
      if (notify_status) {
        fdf::debug("now offline");
      }
    }
  }

  std::optional<fdf::StopCompleter> stop_completer;
  if (!reads_to_queue.empty()) {
    const size_t popped_reads = reads_to_queue.size();
    std::vector<usb::FidlRequest> valid_reads;
    valid_reads.reserve(popped_reads);
    for (usb::FidlRequest& read_req : reads_to_queue) {
      if (PrepareInRequest(read_req, bulk_in_ep_, kUsbBufferSize) == ZX_OK) {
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
          fbl::AutoLock lock(&lock_);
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
    fbl::AutoLock lock(&lock_);
    requeues_in_progress_ -= popped_reads;
    if (requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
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

  std::optional<usb::FidlRequest> intr_to_requeue;
  {
    fbl::AutoLock lock(&lock_);
    if (!unbound_ && !endpoints_unbound_ && !reset_terminal) {
      intr_to_requeue.emplace(std::move(request));
      requeues_in_progress_++;
    } else {
      intr_ep_.PutRequest(std::move(request));
    }
  }

  if (intr_to_requeue.has_value()) {
    if (PrepareInRequest(*intr_to_requeue, *mapped, kInterruptRequestSize) == ZX_OK) {
      fidl::OneWayStatus status = intr_ep_.QueueRequest(std::move(*intr_to_requeue));
      if (!status.ok()) {
        bool stopped = false;
        {
          fbl::AutoLock lock(&lock_);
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
      intr_ep_.PutRequest(std::move(*intr_to_requeue));
    }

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

void Asix88179Ethernet::InterruptComplete(std::vector<fendpoint::Completion> completions) {
  for (fendpoint::Completion& completion : completions) {
    HandleInterruptCompletion(std::move(completion));
  }
}

void Asix88179Ethernet::QueueInterruptRequests() {
  std::vector<usb::FidlRequest> requests;
  {
    fbl::AutoLock lock(&lock_);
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
    if (PrepareInRequest(req, intr_ep_, kInterruptRequestSize) == ZX_OK) {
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

  std::optional<fdf::StopCompleter> stop_completer;
  {
    fbl::AutoLock lock(&lock_);
    requeues_in_progress_ -= popped_count;
    if (requeues_in_progress_ == 0) {
      requeues_done_.Broadcast();
    }
    TakeStopCompleterIfDrainedLocked(stop_completer);
  }
  if (stop_completer.has_value()) {
    (*stop_completer)(zx::ok());
  }
}

zx_status_t Asix88179Ethernet::RequestAppend(usb::FidlRequest& request,
                                             const eth::BorrowedOperation<>& netbuf) {
  if (!request->data().has_value() || request->data()->size() != 1 ||
      !request->data()->at(0).vmo_id().has_value()) {
    fdf::error("TX request missing VMO buffer");
    return ZX_ERR_INTERNAL;
  }

  auto& region = request->data()->at(0);
  const uint64_t vmo_id = *region.vmo_id();
  zx::result<usb::MappedVmo> mapped = bulk_out_ep_.GetMapped()(vmo_id);
  if (mapped.is_error()) {
    fdf::error("TX failed to resolve VMO mapping: {}", mapped);
    return mapped.status_value();
  }

  const size_t max_buf_size = std::min(kUsbBufferSize, mapped->size);
  const size_t prev_offset = region.size().value_or(0);
  if (prev_offset > max_buf_size) {
    return ZX_ERR_INTERNAL;
  }

  const size_t offset = ZX_ALIGN(prev_offset, 4);
  const size_t data_size = netbuf.operation()->data_size;

  struct {
    uint16_t transmit_length;
    uint16_t unused[3];
  } header = {
      .transmit_length = htole16(static_cast<uint16_t>(data_size)),
      .unused = {},
  };
  static_assert(sizeof(header) == 8);

  if (offset > max_buf_size || sizeof(header) > max_buf_size - offset ||
      data_size > max_buf_size - offset - sizeof(header)) {
    return ZX_ERR_BUFFER_TOO_SMALL;
  }

  auto* dst = reinterpret_cast<uint8_t*>(static_cast<uintptr_t>(mapped->addr));
  if (offset > prev_offset) {
    std::memset(dst + prev_offset, 0, offset - prev_offset);
  }
  std::memcpy(dst + offset, &header, sizeof(header));
  if (data_size > 0) {
    std::memcpy(dst + offset + sizeof(header), netbuf.operation()->data_buffer, data_size);
  }

  const size_t new_length = offset + sizeof(header) + data_size;
  const zx_status_t flush_status =
      zx_cache_flush(dst + prev_offset, new_length - prev_offset, ZX_CACHE_FLUSH_DATA);
  if (flush_status != ZX_OK) {
    fdf::error("TX cache flush failed: {}", zx_status_get_string(flush_status));
    return flush_status;
  }
  region.offset(0).size(new_length);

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

  std::optional<usb::FidlRequest> request_to_queue;
  zx_status_t op_status = ZX_OK;
  bool complete_op = false;
  {
    fbl::AutoLock lock(&lock_);
    if (unbound_ || endpoints_unbound_) {
      lock.release();
      op.Complete(ZX_ERR_PEER_CLOSED);
      return;
    }

    if (!pending_netbuf_queue_.is_empty()) {
      pending_netbuf_queue_.push(std::move(op));
      return;
    }

    std::optional<usb::FidlRequest> request;
    if (!pending_usb_transmit_queue_.empty()) {
      request.emplace(std::move(pending_usb_transmit_queue_.back()));
      pending_usb_transmit_queue_.pop_back();
      // If the pending queue is not empty try to append to the last queued request.
      const zx_status_t append_status = RequestAppend(*request, op);
      if (append_status == ZX_ERR_BUFFER_TOO_SMALL) {
        pending_usb_transmit_queue_.push_back(std::move(*request));
        request.reset();
      } else if (append_status != ZX_OK) {
        // Keep previously buffered frames intact in pending_usb_transmit_queue_.
        pending_usb_transmit_queue_.push_back(std::move(*request));
        request.reset();
        fdf::error("append failed, length {}: {}", length, zx_status_get_string(append_status));
        op_status = ZX_ERR_INTERNAL;
        complete_op = true;
        tx_completions_in_progress_++;
      }
    }

    if (!complete_op && !request.has_value()) {
      // Grab a fresh request from the bulk OUT pool and append the packet.
      if (std::optional<usb::FidlRequest> free_req = bulk_out_ep_.GetRequest();
          free_req.has_value()) {
        request.emplace(std::move(*free_req));
      } else {
        pending_netbuf_queue_.push(std::move(op));
        return;
      }
      ResetTxRequestLength(*request);
      if (zx_status_t status = RequestAppend(*request, op); status != ZX_OK) {
        fdf::error("append failed, length {}: {}", length, zx_status_get_string(status));
        if (ValidateAndMapSingleVmoBuffer(*request, bulk_out_ep_).is_ok()) {
          bulk_out_ep_.PutRequest(std::move(*request));
        }
        request.reset();
        op_status = ZX_ERR_INTERNAL;
        complete_op = true;
        tx_completions_in_progress_++;
      }
    }

    if (!complete_op && request.has_value()) {
      const bool was_transmit_empty = pending_usb_transmit_queue_.empty();
      pending_usb_transmit_queue_.push_back(std::move(*request));
      complete_op = true;
      tx_completions_in_progress_++;
      if (!((options & ETHERNET_TX_OPT_MORE) && was_transmit_empty)) {
        request_to_queue.emplace(std::move(pending_usb_transmit_queue_.front()));
        pending_usb_transmit_queue_.pop_front();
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
    fidl::OneWayStatus queue_status = bulk_out_ep_.QueueRequest(std::move(*request_to_queue));
    if (!queue_status.ok()) {
      // EndpointClient::QueueRequest has already returned |*request_to_queue| to the free pool.
      op_status = queue_status.status();
      bool stopped = false;
      {
        fbl::AutoLock lock(&lock_);
        stopped = unbound_ || endpoints_unbound_;
      }
      if (stopped) {
        fdf::debug("Bulk OUT QueueRequest failed after stop/unbind: {}",
                   queue_status.FormatDescription());
      } else {
        fdf::warn("Bulk OUT QueueRequest failed: {}", queue_status.FormatDescription());
      }
    }

    eth::BorrowedOperationQueue<> stranded_ops;
    {
      fbl::AutoLock lock(&lock_);
      if (!queue_status.ok()) {
        --write_requests_in_flight_;
        if (!unbound_ && !endpoints_unbound_ && write_requests_in_flight_ == 0 &&
            !pending_netbuf_queue_.is_empty()) {
          stranded_ops = std::move(pending_netbuf_queue_);
          tx_completions_in_progress_++;
        }
      }
      if (--requeues_in_progress_ == 0) {
        requeues_done_.Broadcast();
      }
    }
    if (!stranded_ops.is_empty()) {
      stranded_ops.CompleteAll(ZX_ERR_UNAVAILABLE);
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
    while (!pending_usb_transmit_queue_.empty()) {
      bulk_out_ep_.PutRequest(std::move(pending_usb_transmit_queue_.front()));
      pending_usb_transmit_queue_.pop_front();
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
    if (unbound_ || endpoints_unbound_) {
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

  zx::result<fidl::ClientEnd<fusb::Usb>> usb_fidl = incoming->Connect<fusb::UsbService::Device>();
  if (usb_fidl.is_error()) {
    fdf::error("Failed to connect to USB FIDL service: {}", usb_fidl);
    return usb_fidl.take_error();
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

  auto close_endpoints = fit::defer([this]() {
    intr_ep_.Close();
    bulk_in_ep_.Close();
    bulk_out_ep_.Close();
  });

  auto init_ep = [this, &usb_fidl](usb::EndpointClient<Asix88179Ethernet>& ep, uint8_t addr,
                                   const char* name, size_t req_count,
                                   size_t req_size) -> zx::result<> {
    const zx_status_t ep_status = ep.Init(addr, *usb_fidl, dispatcher());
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
          init_ep(bulk_in_ep_, bulk_in_address_, "bulk IN", kReadRequestCount, kUsbBufferSize);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result =
          init_ep(bulk_out_ep_, bulk_out_address_, "bulk OUT", kWriteRequestCount, kUsbBufferSize);
      result.is_error()) {
    return result.take_error();
  }
  if (zx::result<> result = init_ep(intr_ep_, interrupt_address_, "interrupt",
                                    kInterruptRequestCount, kInterruptRequestSize);
      result.is_error()) {
    return result.take_error();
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

  close_endpoints.cancel();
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
    while (!pending_usb_transmit_queue_.empty()) {
      bulk_out_ep_.PutRequest(std::move(pending_usb_transmit_queue_.front()));
      pending_usb_transmit_queue_.pop_front();
    }
  }

  auto cancel_and_close_ep = [](usb::EndpointClient<Asix88179Ethernet>& ep, const char* name) {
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
    fbl::AutoLock lock(&lock_);
    if (requeues_in_progress_ > 0 || tx_completions_in_progress_ > 0) {
      stop_completer_.emplace(std::move(completer));
      return;
    }
  }
  completer(zx::ok());
}

}  // namespace eth

FUCHSIA_DRIVER_EXPORT2(eth::Asix88179Ethernet);
