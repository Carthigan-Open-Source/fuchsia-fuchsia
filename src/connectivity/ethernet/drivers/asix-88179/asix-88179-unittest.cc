// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/asix-88179/asix-88179.h"

#include <endian.h>
#include <fidl/fuchsia.driver.compat/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <fuchsia/hardware/usb/c/banjo.h>
#include <fuchsia/hardware/usb/cpp/banjo.h>
#include <fuchsia/hardware/usb/request/c/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/compat/cpp/banjo_server.h>
#include <lib/driver/compat/cpp/device_server.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/operation/ethernet.h>
#include <lib/sync/cpp/completion.h>
#include <lib/zircon-internal/align.h>
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/process.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
#include <cstddef>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <iomanip>
#include <limits>
#include <optional>
#include <ostream>
#include <string>
#include <thread>
#include <utility>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <fbl/auto_lock.h>
#include <fbl/mutex.h>
#include <gtest/gtest.h>
#include <usb/descriptors.h>
#include <usb/usb-request.h>
#include <usb/usb.h>

#include "src/connectivity/ethernet/drivers/asix-88179/asix-88179-regs.h"
#include "src/lib/testing/predicates/status.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

constexpr uint8_t kTestIntrEpAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x01;
constexpr uint8_t kTestBulkInEpAddr =
    fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x02;
constexpr uint8_t kTestBulkOutEpAddr =
    fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 0x03;

constexpr std::array<uint8_t, ETH_MAC_SIZE> kTestMacAddr = {0x02, 0x17, 0x90, 0xAA, 0xBB, 0xCC};
constexpr uint16_t kDefaultPhyBmcr = 0x0140;
constexpr uint16_t kDefaultPhyPhysr = 0xA000;  // Mode 5: 1000 Mbps, full-duplex.
constexpr uint8_t kDefaultPlsr = AX88179_PLSR_USB_SS | AX88179_PLSR_EPHY_1000;
constexpr uint16_t kExpectedInitialRcr = AX88179_RCR_AMALL | AX88179_RCR_AB | AX88179_RCR_AM |
                                         AX88179_RCR_SO | AX88179_RCR_DROP_CRCE_N |
                                         AX88179_RCR_IPE_N;
constexpr size_t kTxPacketHeaderSize = 8;

struct ControlTransfer {
  bool is_in = false;
  uint8_t request_type = 0;
  uint8_t request = 0;
  uint16_t value = 0;
  uint16_t index = 0;
  size_t length = 0;
  std::vector<uint8_t> data;

  bool operator==(const ControlTransfer&) const = default;
};

void PrintTo(const ControlTransfer& xfer, std::ostream* os) {
  *os << (xfer.is_in ? "ControlIn(" : "ControlOut(") << "type=0x" << std::hex << std::setfill('0')
      << std::setw(2) << static_cast<unsigned>(xfer.request_type) << ", req=0x" << std::setw(2)
      << static_cast<unsigned>(xfer.request) << ", val=0x" << std::setw(4) << xfer.value
      << ", idx=0x" << std::setw(4) << xfer.index << ", len=" << std::dec << xfer.length;
  if (!xfer.data.empty()) {
    *os << ", data=[";
    for (size_t i = 0; i < xfer.data.size(); ++i) {
      if (i > 0) {
        *os << " ";
      }
      *os << std::hex << std::setfill('0') << std::setw(2) << static_cast<unsigned>(xfer.data[i]);
    }
    *os << "]" << std::dec;
  }
  *os << ")";
}

ControlTransfer MakeMacWrite(uint8_t reg, std::vector<uint8_t> data) {
  return ControlTransfer{
      .is_in = false,
      .request_type = kVendorDeviceOut,
      .request = AX88179_REQ_MAC,
      .value = reg,
      .index = static_cast<uint16_t>(data.size()),
      .length = data.size(),
      .data = std::move(data),
  };
}

ControlTransfer MakeMacWrite8(uint8_t reg, uint8_t value) { return MakeMacWrite(reg, {value}); }

ControlTransfer MakeMacWrite16(uint8_t reg, uint16_t value) {
  const uint16_t le_val = htole16(value);
  return MakeMacWrite(
      reg, {static_cast<uint8_t>(le_val & 0xFF), static_cast<uint8_t>((le_val >> 8) & 0xFF)});
}

ControlTransfer MakeMacRead(uint8_t reg, uint16_t length) {
  return ControlTransfer{
      .is_in = true,
      .request_type = kVendorDeviceIn,
      .request = AX88179_REQ_MAC,
      .value = reg,
      .index = length,
      .length = length,
      .data = {},
  };
}

ControlTransfer MakePhyRead(uint8_t reg) {
  return ControlTransfer{
      .is_in = true,
      .request_type = kVendorDeviceIn,
      .request = AX88179_REQ_PHY,
      .value = AX88179_PHY_ID,
      .index = reg,
      .length = sizeof(uint16_t),
      .data = {},
  };
}

ControlTransfer MakePhyWrite(uint8_t reg, uint16_t value) {
  const uint16_t le_val = htole16(value);
  return ControlTransfer{
      .is_in = false,
      .request_type = kVendorDeviceOut,
      .request = AX88179_REQ_PHY,
      .value = AX88179_PHY_ID,
      .index = reg,
      .length = sizeof(uint16_t),
      .data = {static_cast<uint8_t>(le_val & 0xFF), static_cast<uint8_t>((le_val >> 8) & 0xFF)},
  };
}

std::vector<ControlTransfer> ExpectedInitTransfers(uint16_t initial_bmcr = kDefaultPhyBmcr) {
  return {
      MakeMacWrite16(AX88179_MAC_EPPRCR, 0x0000),
      MakeMacWrite16(AX88179_MAC_EPPRCR, 0x0020),
      MakeMacWrite8(AX88179_MAC_CLKSR, 0x03),
      MakeMacRead(AX88179_MAC_NIDR, ETH_MAC_SIZE),
      MakeMacWrite16(AX88179_MAC_RCR, 0x0000),
      MakeMacWrite(AX88179_MAC_RQCR, {0x07, 0x4f, 0x00, 0x12, 0xff}),
      MakeMacWrite8(AX88179_MAC_PWLLR, 0x3c),
      MakeMacWrite8(AX88179_MAC_PWLHR, 0x5c),
      MakeMacWrite8(AX88179_MAC_CRCR, 0x67),
      MakeMacWrite8(AX88179_MAC_CTCR, 0x67),
      MakePhyRead(AX88179_PHY_BMCR),
      MakePhyWrite(AX88179_PHY_BMCR, static_cast<uint16_t>(initial_bmcr | 0x1200)),
      MakeMacWrite16(AX88179_MAC_MSR, 0x013b),
      MakeMacWrite16(AX88179_MAC_RCR, kExpectedInitialRcr),
      MakeMacWrite(AX88179_MAC_MFA, std::vector<uint8_t>(eth::kMulticastFilterNBytes, 0)),
  };
}

template <typename T>
void AppendDescriptor(std::vector<uint8_t>& buffer, const T& desc) {
  const auto* bytes = reinterpret_cast<const uint8_t*>(&desc);
  buffer.insert(buffer.end(), bytes, bytes + sizeof(desc));
}

usb_interface_descriptor_t MakeInterfaceDescriptor(uint8_t num_endpoints) {
  return usb_interface_descriptor_t{
      .b_length = sizeof(usb_interface_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kInterface),
      .b_interface_number = 0,
      .b_alternate_setting = 0,
      .b_num_endpoints = num_endpoints,
      .b_interface_class = 0xFF,
      .b_interface_sub_class = 0xFF,
      .b_interface_protocol = 0x00,
      .i_interface = 0,
  };
}

usb_endpoint_descriptor_t MakeEndpointDescriptor(uint8_t ep_addr, fdescriptor::EndpointType type,
                                                 uint16_t max_packet_size, uint8_t interval = 0) {
  return usb_endpoint_descriptor_t{
      .b_length = sizeof(usb_endpoint_descriptor_t),
      .b_descriptor_type = fidl::ToUnderlying(fdescriptor::DescriptorType::kEndpoint),
      .b_endpoint_address = ep_addr,
      .bm_attributes = fidl::ToUnderlying(type),
      .w_max_packet_size = max_packet_size,
      .b_interval = interval,
  };
}

std::vector<uint8_t> BuildValidAsix88179Descriptors() {
  std::vector<uint8_t> buffer;
  AppendDescriptor(buffer, MakeInterfaceDescriptor(3));
  AppendDescriptor(buffer, MakeEndpointDescriptor(kTestIntrEpAddr,
                                                  fdescriptor::EndpointType::kInterrupt, 8, 11));
  AppendDescriptor(
      buffer, MakeEndpointDescriptor(kTestBulkInEpAddr, fdescriptor::EndpointType::kBulk, 512));
  AppendDescriptor(
      buffer, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
  return buffer;
}

std::vector<uint8_t> MakePayload(size_t length, uint8_t seed) {
  std::vector<uint8_t> payload(length);
  for (size_t i = 0; i < length; ++i) {
    payload[i] = static_cast<uint8_t>(seed + i);
  }
  return payload;
}

// Independent IEEE 802.3 Ethernet CRC32 (poly 0x04c11db7, MSB-first, LSB-first wire bits,
// initial 0xffffffff, no final inversion) used by ASIX AX88179 hardware multicast filter hashing.
std::array<uint8_t, eth::kMulticastFilterNBytes> ComputeExpectedMulticastFilter(
    const std::vector<std::array<uint8_t, ETH_MAC_SIZE>>& macs) {
  std::array<uint8_t, eth::kMulticastFilterNBytes> filter = {};
  for (const auto& mac : macs) {
    uint32_t crc = 0xffffffffu;
    for (uint8_t byte : mac) {
      for (int bit = 0; bit < 8; ++bit, byte >>= 1) {
        const bool xor_poly = (((crc >> 31) ^ (byte & 1u)) != 0);
        crc = (crc << 1) ^ (xor_poly ? 0x04c11db7u : 0u);
      }
    }
    const uint32_t index = crc >> 26;
    filter[index >> 3] |= static_cast<uint8_t>(1u << (index & 7u));
  }
  return filter;
}

struct RxBurstPacket {
  std::vector<uint8_t> payload;
  uint32_t flags = AX88179_RX_OK;
  std::array<uint8_t, 2> ip_align_prefix = {0xAA, 0x55};
};

std::vector<uint8_t> BuildAx88179RxBurst(const std::vector<RxBurstPacket>& packets,
                                         bool pad_final_packet = true, uint8_t pad_byte = 0xCC) {
  std::vector<uint8_t> buf;
  std::vector<uint32_t> pkt_headers;
  pkt_headers.reserve(packets.size());

  for (size_t i = 0; i < packets.size(); ++i) {
    const auto& pkt = packets[i];
    const uint16_t pkt_len = static_cast<uint16_t>(pkt.payload.size() + 2);
    buf.insert(buf.end(), pkt.ip_align_prefix.begin(), pkt.ip_align_prefix.end());
    buf.insert(buf.end(), pkt.payload.begin(), pkt.payload.end());
    if (pad_final_packet || i + 1 < packets.size()) {
      buf.resize(ZX_ALIGN(buf.size(), 8), pad_byte);
    }
    const uint32_t header =
        (static_cast<uint32_t>(pkt_len) << 16) | (pkt.flags & ~AX88179_RX_PKTLEN);
    pkt_headers.push_back(header);
  }

  const uint16_t packet_header_offset = static_cast<uint16_t>(buf.size());
  for (uint32_t hdr : pkt_headers) {
    const uint32_t le_hdr = htole32(hdr);
    const auto* bytes = reinterpret_cast<const uint8_t*>(&le_hdr);
    buf.insert(buf.end(), bytes, bytes + sizeof(le_hdr));
  }

  const uint16_t le_count = htole16(static_cast<uint16_t>(packets.size()));
  const uint16_t le_offset = htole16(packet_header_offset);
  const auto* count_bytes = reinterpret_cast<const uint8_t*>(&le_count);
  const auto* offset_bytes = reinterpret_cast<const uint8_t*>(&le_offset);
  buf.insert(buf.end(), count_bytes, count_bytes + sizeof(le_count));
  buf.insert(buf.end(), offset_bytes, offset_bytes + sizeof(le_offset));
  return buf;
}

struct QueuedUsbRequest {
  usb_request_t* req;
  usb_request_complete_callback_t cb;
};

class FakeUsbDevice : public ddk::UsbProtocol<FakeUsbDevice> {
 public:
  FakeUsbDevice() : descriptors_(BuildValidAsix88179Descriptors()) {}

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = usb_banjo_server_.callback();
    return config;
  }

  void set_descriptors(std::vector<uint8_t> descriptors) {
    fbl::AutoLock lock(&mutex_);
    descriptors_ = std::move(descriptors);
  }

  void set_mac_addr(std::array<uint8_t, ETH_MAC_SIZE> mac_addr) {
    fbl::AutoLock lock(&mutex_);
    mac_addr_ = mac_addr;
  }

  void set_bmcr(uint16_t bmcr) {
    fbl::AutoLock lock(&mutex_);
    bmcr_reg_ = bmcr;
  }

  void set_physr(uint16_t physr) {
    fbl::AutoLock lock(&mutex_);
    physr_reg_ = physr;
  }

  void set_plsr(uint8_t plsr) {
    fbl::AutoLock lock(&mutex_);
    plsr_reg_ = plsr;
  }

  void set_nidr_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    nidr_read_len_ = len;
  }

  void set_rcr_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    rcr_read_len_ = len;
  }

  void set_phy_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    phy_read_len_ = len;
  }

  void set_control_in_status(zx_status_t status) {
    fbl::AutoLock lock(&mutex_);
    control_in_status_ = status;
  }

  void set_control_out_status(zx_status_t status) {
    fbl::AutoLock lock(&mutex_);
    control_out_status_ = status;
  }

  void set_inline_completion_status(std::optional<zx_status_t> status) {
    fbl::AutoLock lock(&mutex_);
    inline_completion_status_ = status;
  }

  void set_cancel_all_status(zx_status_t status) {
    fbl::AutoLock lock(&mutex_);
    cancel_all_status_ = status;
  }

  void set_defer_cancel_completions(bool defer) {
    fbl::AutoLock lock(&mutex_);
    defer_cancel_completions_ = defer;
  }

  void set_reset_endpoint_status(zx_status_t status) {
    fbl::AutoLock lock(&mutex_);
    reset_endpoint_status_ = status;
  }

  void set_on_cancel_all(std::function<void(uint8_t)> cb) {
    fbl::AutoLock lock(&mutex_);
    on_cancel_all_ = std::move(cb);
  }

  void clear_control_transfers() {
    fbl::AutoLock lock(&mutex_);
    control_transfers_.clear();
  }

  std::vector<ControlTransfer> control_transfers() const {
    fbl::AutoLock lock(&mutex_);
    return control_transfers_;
  }

  size_t ControlTransferCount() const {
    fbl::AutoLock lock(&mutex_);
    return control_transfers_.size();
  }

  uint16_t rcr_reg() const {
    fbl::AutoLock lock(&mutex_);
    return rcr_reg_;
  }

  uint16_t msr_reg() const {
    fbl::AutoLock lock(&mutex_);
    return msr_reg_;
  }

  std::array<uint8_t, eth::kMulticastFilterNBytes> mfa_reg() const {
    fbl::AutoLock lock(&mutex_);
    return mfa_reg_;
  }

  std::array<uint8_t, 5> rqcr_reg() const {
    fbl::AutoLock lock(&mutex_);
    return rqcr_reg_;
  }

  size_t QueuedCount(uint8_t ep_addr) const {
    fbl::AutoLock lock(&mutex_);
    return QueueForLocked(ep_addr).size();
  }

  size_t CancelAllCount(uint8_t ep_addr) const {
    fbl::AutoLock lock(&mutex_);
    if (ep_addr == kTestIntrEpAddr) {
      return intr_cancel_count_;
    }
    if (ep_addr == kTestBulkInEpAddr) {
      return bulk_in_cancel_count_;
    }
    if (ep_addr == kTestBulkOutEpAddr) {
      return bulk_out_cancel_count_;
    }
    return 0;
  }

  size_t ResetEndpointCount(uint8_t ep_addr) const {
    fbl::AutoLock lock(&mutex_);
    if (ep_addr == kTestIntrEpAddr) {
      return intr_reset_count_;
    }
    if (ep_addr == kTestBulkInEpAddr) {
      return bulk_in_reset_count_;
    }
    if (ep_addr == kTestBulkOutEpAddr) {
      return bulk_out_reset_count_;
    }
    return 0;
  }

  std::optional<QueuedUsbRequest> PopRequest(uint8_t ep_addr) {
    fbl::AutoLock lock(&mutex_);
    auto& queue = QueueForLocked(ep_addr);
    if (queue.empty()) {
      return std::nullopt;
    }
    QueuedUsbRequest item = queue.front();
    queue.pop_front();
    return item;
  }

  size_t DeferredCanceledCount() const {
    fbl::AutoLock lock(&mutex_);
    return deferred_canceled_requests_.size();
  }

  std::optional<QueuedUsbRequest> PopDeferredCanceledRequest() {
    fbl::AutoLock lock(&mutex_);
    if (deferred_canceled_requests_.empty()) {
      return std::nullopt;
    }
    QueuedUsbRequest item = deferred_canceled_requests_.front();
    deferred_canceled_requests_.pop_front();
    return item;
  }

  // ddk::UsbProtocol implementation.
  zx_status_t UsbControlOut(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                            int64_t timeout, const uint8_t* write_buffer, size_t write_size) {
    fbl::AutoLock lock(&mutex_);
    std::vector<uint8_t> data;
    if (write_buffer != nullptr && write_size > 0) {
      data.assign(write_buffer, write_buffer + write_size);
    }
    control_transfers_.push_back(ControlTransfer{
        .is_in = false,
        .request_type = request_type,
        .request = request,
        .value = value,
        .index = index,
        .length = write_size,
        .data = data,
    });
    if (control_out_status_ != ZX_OK) {
      return control_out_status_;
    }
    if (request == AX88179_REQ_MAC) {
      switch (value) {
        case AX88179_MAC_RCR:
          if (write_size == sizeof(rcr_reg_)) {
            uint16_t raw = 0;
            memcpy(&raw, data.data(), sizeof(raw));
            rcr_reg_ = le16toh(raw);
          }
          break;
        case AX88179_MAC_MSR:
          if (write_size == sizeof(msr_reg_)) {
            uint16_t raw = 0;
            memcpy(&raw, data.data(), sizeof(raw));
            msr_reg_ = le16toh(raw);
          }
          break;
        case AX88179_MAC_MFA:
          if (write_size == mfa_reg_.size()) {
            memcpy(mfa_reg_.data(), data.data(), mfa_reg_.size());
          }
          break;
        case AX88179_MAC_RQCR:
          if (write_size == rqcr_reg_.size()) {
            memcpy(rqcr_reg_.data(), data.data(), rqcr_reg_.size());
          }
          break;
        default:
          break;
      }
    } else if (request == AX88179_REQ_PHY && value == AX88179_PHY_ID && index == AX88179_PHY_BMCR &&
               write_size == sizeof(bmcr_reg_)) {
      uint16_t raw = 0;
      memcpy(&raw, data.data(), sizeof(raw));
      bmcr_reg_ = le16toh(raw);
    }
    return ZX_OK;
  }

  zx_status_t UsbControlIn(uint8_t request_type, uint8_t request, uint16_t value, uint16_t index,
                           int64_t timeout, uint8_t* out_read_buffer, size_t read_size,
                           size_t* out_read_actual) {
    fbl::AutoLock lock(&mutex_);
    control_transfers_.push_back(ControlTransfer{
        .is_in = true,
        .request_type = request_type,
        .request = request,
        .value = value,
        .index = index,
        .length = read_size,
        .data = {},
    });
    if (control_in_status_ != ZX_OK) {
      return control_in_status_;
    }

    auto copy_out = [&](const void* src, size_t src_size, std::optional<size_t> override_len) {
      const size_t target_len = override_len.value_or(src_size);
      const size_t len = std::min({read_size, src_size, target_len});
      if (len > 0) {
        memcpy(out_read_buffer, src, len);
      }
      *out_read_actual = len;
      return ZX_OK;
    };

    if (request == AX88179_REQ_MAC) {
      switch (value) {
        case AX88179_MAC_NIDR:
          return copy_out(mac_addr_.data(), mac_addr_.size(), nidr_read_len_);
        case AX88179_MAC_RCR: {
          const uint16_t le_rcr = htole16(rcr_reg_);
          return copy_out(&le_rcr, sizeof(le_rcr), rcr_read_len_);
        }
        case AX88179_MAC_PLSR:
          return copy_out(&plsr_reg_, sizeof(plsr_reg_), std::nullopt);
        case AX88179_MAC_MFA:
          return copy_out(mfa_reg_.data(), mfa_reg_.size(), std::nullopt);
        case AX88179_MAC_MSR: {
          const uint16_t le_msr = htole16(msr_reg_);
          return copy_out(&le_msr, sizeof(le_msr), std::nullopt);
        }
        case AX88179_MAC_GSR:
        case AX88179_MAC_SMSR:
        case AX88179_MAC_CSR:
        case AX88179_MAC_TR:
        case AX88179_MAC_MMSR: {
          const uint8_t reg_val = static_cast<uint8_t>(value);
          return copy_out(&reg_val, sizeof(reg_val), std::nullopt);
        }
        case AX88179_MAC_IPGCR: {
          constexpr std::array<uint8_t, 3> kIpgcr = {0x15, 0x0c, 0x12};
          return copy_out(kIpgcr.data(), kIpgcr.size(), std::nullopt);
        }
        default:
          return ZX_ERR_NOT_SUPPORTED;
      }
    }

    if (request == AX88179_REQ_PHY && value == AX88179_PHY_ID) {
      switch (index) {
        case AX88179_PHY_BMCR: {
          const uint16_t le_bmcr = htole16(bmcr_reg_);
          return copy_out(&le_bmcr, sizeof(le_bmcr), phy_read_len_);
        }
        case AX88179_PHY_PHYSR: {
          const uint16_t le_physr = htole16(physr_reg_);
          return copy_out(&le_physr, sizeof(le_physr), phy_read_len_);
        }
        default:
          return ZX_ERR_NOT_SUPPORTED;
      }
    }

    return ZX_ERR_NOT_SUPPORTED;
  }

  void UsbRequestQueue(usb_request_t* usb_request,
                       const usb_request_complete_callback_t* complete_cb) {
    std::optional<zx_status_t> inline_status;
    {
      fbl::AutoLock lock(&mutex_);
      inline_status = inline_completion_status_;
      if (!inline_status.has_value()) {
        QueueForLocked(usb_request->header.ep_address).push_back({usb_request, *complete_cb});
        return;
      }
    }
    usb_request_complete(usb_request, *inline_status, 0, complete_cb);
  }

  usb_speed_t UsbGetSpeed() { return USB_SPEED_SUPER; }
  zx_status_t UsbSetInterface(uint8_t interface_number, uint8_t alt_setting) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  uint8_t UsbGetConfiguration() { return 0; }
  zx_status_t UsbSetConfiguration(uint8_t configuration) { return ZX_ERR_NOT_SUPPORTED; }
  zx_status_t UsbEnableEndpoint(const usb_endpoint_descriptor_t* ep_desc,
                                const usb_ss_ep_comp_descriptor_t* ss_com_desc, bool enable) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbResetEndpoint(uint8_t ep_address) {
    fbl::AutoLock lock(&mutex_);
    if (ep_address == kTestIntrEpAddr) {
      intr_reset_count_++;
    } else if (ep_address == kTestBulkInEpAddr) {
      bulk_in_reset_count_++;
    } else if (ep_address == kTestBulkOutEpAddr) {
      bulk_out_reset_count_++;
    }
    return reset_endpoint_status_;
  }

  zx_status_t UsbResetDevice() { return ZX_ERR_NOT_SUPPORTED; }
  size_t UsbGetMaxTransferSize(uint8_t ep_address) { return eth::kUsbBufferSize; }
  uint32_t UsbGetDeviceId() { return 0; }
  void UsbGetDeviceDescriptor(usb_device_descriptor_t* out_desc) { *out_desc = {}; }
  zx_status_t UsbGetConfigurationDescriptorLength(uint8_t configuration, size_t* out_length) {
    return ZX_ERR_NOT_SUPPORTED;
  }
  zx_status_t UsbGetConfigurationDescriptor(uint8_t configuration, uint8_t* out_desc_buffer,
                                            size_t desc_size, size_t* out_desc_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  size_t UsbGetDescriptorsLength() {
    fbl::AutoLock lock(&mutex_);
    return descriptors_.size();
  }

  void UsbGetDescriptors(uint8_t* out_descs_buffer, size_t descs_size, size_t* out_descs_actual) {
    fbl::AutoLock lock(&mutex_);
    const size_t len = std::min(descs_size, descriptors_.size());
    if (len > 0) {
      memcpy(out_descs_buffer, descriptors_.data(), len);
    }
    *out_descs_actual = len;
  }

  zx_status_t UsbGetStringDescriptor(uint8_t desc_id, uint16_t lang_id, uint16_t* out_lang_id,
                                     uint8_t* out_string_buffer, size_t string_size,
                                     size_t* out_string_actual) {
    return ZX_ERR_NOT_SUPPORTED;
  }

  zx_status_t UsbCancelAll(uint8_t ep_address) {
    std::deque<QueuedUsbRequest> to_cancel;
    std::function<void(uint8_t)> on_cancel_all;
    zx_status_t status = ZX_OK;
    {
      fbl::AutoLock lock(&mutex_);
      status = cancel_all_status_;
      if (ep_address == kTestIntrEpAddr) {
        intr_cancel_count_++;
      } else if (ep_address == kTestBulkInEpAddr) {
        bulk_in_cancel_count_++;
      } else if (ep_address == kTestBulkOutEpAddr) {
        bulk_out_cancel_count_++;
      }
      auto& queue = QueueForLocked(ep_address);
      if (defer_cancel_completions_) {
        while (!queue.empty()) {
          deferred_canceled_requests_.push_back(queue.front());
          queue.pop_front();
        }
      } else {
        to_cancel.swap(queue);
      }
      on_cancel_all = on_cancel_all_;
    }
    for (auto& item : to_cancel) {
      usb_request_complete(item.req, ZX_ERR_CANCELED, 0, &item.cb);
    }
    if (on_cancel_all) {
      on_cancel_all(ep_address);
    }
    return status;
  }

  uint64_t UsbGetCurrentFrame() { return 0; }
  size_t UsbGetRequestSize() { return sizeof(usb_request_t); }

 private:
  const std::deque<QueuedUsbRequest>& QueueForLocked(uint8_t ep_addr) const __TA_REQUIRES(mutex_) {
    if (ep_addr == kTestIntrEpAddr) {
      return intr_requests_;
    }
    if (ep_addr == kTestBulkInEpAddr) {
      return bulk_in_requests_;
    }
    return bulk_out_requests_;
  }

  std::deque<QueuedUsbRequest>& QueueForLocked(uint8_t ep_addr) __TA_REQUIRES(mutex_) {
    if (ep_addr == kTestIntrEpAddr) {
      return intr_requests_;
    }
    if (ep_addr == kTestBulkInEpAddr) {
      return bulk_in_requests_;
    }
    return bulk_out_requests_;
  }

  mutable fbl::Mutex mutex_;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(mutex_);
  std::vector<ControlTransfer> control_transfers_ __TA_GUARDED(mutex_);
  std::array<uint8_t, ETH_MAC_SIZE> mac_addr_ __TA_GUARDED(mutex_) = kTestMacAddr;
  uint16_t bmcr_reg_ __TA_GUARDED(mutex_) = kDefaultPhyBmcr;
  uint16_t physr_reg_ __TA_GUARDED(mutex_) = kDefaultPhyPhysr;
  uint8_t plsr_reg_ __TA_GUARDED(mutex_) = kDefaultPlsr;
  uint16_t rcr_reg_ __TA_GUARDED(mutex_) = 0;
  uint16_t msr_reg_ __TA_GUARDED(mutex_) = 0;
  std::array<uint8_t, eth::kMulticastFilterNBytes> mfa_reg_ __TA_GUARDED(mutex_) = {};
  std::array<uint8_t, 5> rqcr_reg_ __TA_GUARDED(mutex_) = {};
  std::optional<size_t> nidr_read_len_ __TA_GUARDED(mutex_);
  std::optional<size_t> rcr_read_len_ __TA_GUARDED(mutex_);
  std::optional<size_t> phy_read_len_ __TA_GUARDED(mutex_);
  zx_status_t control_in_status_ __TA_GUARDED(mutex_) = ZX_OK;
  zx_status_t control_out_status_ __TA_GUARDED(mutex_) = ZX_OK;
  zx_status_t cancel_all_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::optional<zx_status_t> inline_completion_status_ __TA_GUARDED(mutex_);
  zx_status_t reset_endpoint_status_ __TA_GUARDED(mutex_) = ZX_OK;
  bool defer_cancel_completions_ __TA_GUARDED(mutex_) = false;
  std::function<void(uint8_t)> on_cancel_all_ __TA_GUARDED(mutex_);

  std::deque<QueuedUsbRequest> intr_requests_ __TA_GUARDED(mutex_);
  std::deque<QueuedUsbRequest> bulk_in_requests_ __TA_GUARDED(mutex_);
  std::deque<QueuedUsbRequest> bulk_out_requests_ __TA_GUARDED(mutex_);
  std::deque<QueuedUsbRequest> deferred_canceled_requests_ __TA_GUARDED(mutex_);

  size_t intr_cancel_count_ __TA_GUARDED(mutex_) = 0;
  size_t bulk_in_cancel_count_ __TA_GUARDED(mutex_) = 0;
  size_t bulk_out_cancel_count_ __TA_GUARDED(mutex_) = 0;
  size_t intr_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t bulk_in_reset_count_ __TA_GUARDED(mutex_) = 0;
  size_t bulk_out_reset_count_ __TA_GUARDED(mutex_) = 0;

  compat::BanjoServer usb_banjo_server_{ZX_PROTOCOL_USB, this, &usb_protocol_ops_};
};

class Asix88179TestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    device_server_.Initialize("default", std::nullopt, usb_device_.GetBanjoConfig());
    return zx::make_result(
        device_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs));
  }

  FakeUsbDevice& usb_device() { return usb_device_; }

 private:
  // Declare usb_device_ before device_server_ so device_server_ tears down its Banjo callbacks
  // before usb_device_ is destroyed.
  FakeUsbDevice usb_device_;
  compat::DeviceServer device_server_;
};

class Asix88179FixtureConfig final {
 public:
  using DriverType = eth::Asix88179Ethernet;
  using EnvironmentType = Asix88179TestEnvironment;
};

struct MockEthernetIfc {
  std::vector<uint32_t> status_history;
  std::vector<std::vector<uint8_t>> received_frames;
  std::function<void(const uint8_t*, size_t)> on_recv;

  ethernet_ifc_protocol_ops_t ops = {
      .status = [](void* ctx, uint32_t status) {
        static_cast<MockEthernetIfc*>(ctx)->status_history.push_back(status);
      },
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {
        auto* self = static_cast<MockEthernetIfc*>(ctx);
        self->received_frames.emplace_back(data_buffer, data_buffer + data_size);
        if (self->on_recv) {
          self->on_recv(data_buffer, data_size);
        }
      },
  };

  ethernet_ifc_protocol_t proto() { return ethernet_ifc_protocol_t{.ops = &ops, .ctx = this}; }
};

struct TxOp {
  struct AtomicOptionalStatus {
    std::atomic<bool> set{false};
    std::atomic<zx_status_t> val{ZX_OK};

    void reset() { set.store(false, std::memory_order_release); }
    bool has_value() const { return set.load(std::memory_order_acquire); }
    zx_status_t value() const { return val.load(std::memory_order_relaxed); }
    AtomicOptionalStatus& operator=(zx_status_t s) {
      val.store(s, std::memory_order_relaxed);
      set.store(true, std::memory_order_release);
      return *this;
    }
  };

  std::vector<uint8_t> storage;
  std::vector<uint8_t> payload;
  AtomicOptionalStatus status;

  ethernet_netbuf_t* Init(size_t netbuf_size, std::vector<uint8_t> data) {
    storage.assign(netbuf_size, 0);
    payload = std::move(data);
    status.reset();
    auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(storage.data());
    netbuf->data_buffer = payload.data();
    netbuf->data_size = payload.size();
    return netbuf;
  }

  static void Callback(void* cookie, zx_status_t cb_status, ethernet_netbuf_t* netbuf) {
    static_cast<TxOp*>(cookie)->status = cb_status;
  }
};

class Asix88179DriverTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
  }

  void TearDown() override {
    if (driver_started_) {
      ASSERT_OK(driver_test_.StopDriver().status_value());
      driver_started_ = false;
    }
  }

  fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig>& driver_test() { return driver_test_; }
  eth::Asix88179Ethernet* driver() { return driver_test_.driver(); }

  size_t QueryNetbufSize() {
    ethernet_info_t info = {};
    EXPECT_OK(driver()->EthernetImplQuery(0, &info));
    EXPECT_GE(info.netbuf_size, sizeof(ethernet_netbuf_t));
    return info.netbuf_size;
  }

  size_t QueuedCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { count = env.usb_device().QueuedCount(ep_addr); });
    return count;
  }

  size_t CancelAllCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { count = env.usb_device().CancelAllCount(ep_addr); });
    return count;
  }

  size_t ResetEndpointCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      count = env.usb_device().ResetEndpointCount(ep_addr);
    });
    return count;
  }

  std::vector<ControlTransfer> ControlTransfers() {
    std::vector<ControlTransfer> transfers;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { transfers = env.usb_device().control_transfers(); });
    return transfers;
  }

  size_t ControlTransferCount() {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { count = env.usb_device().ControlTransferCount(); });
    return count;
  }

  void ClearControlTransfers() {
    driver_test_.RunInEnvironmentTypeContext(
        [](Asix88179TestEnvironment& env) { env.usb_device().clear_control_transfers(); });
  }

  uint16_t RcrReg() {
    uint16_t reg = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { reg = env.usb_device().rcr_reg(); });
    return reg;
  }

  uint16_t MsrReg() {
    uint16_t reg = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { reg = env.usb_device().msr_reg(); });
    return reg;
  }

  std::array<uint8_t, eth::kMulticastFilterNBytes> MfaReg() {
    std::array<uint8_t, eth::kMulticastFilterNBytes> reg = {};
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { reg = env.usb_device().mfa_reg(); });
    return reg;
  }

  std::array<uint8_t, 5> RqcrReg() {
    std::array<uint8_t, 5> reg = {};
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { reg = env.usb_device().rqcr_reg(); });
    return reg;
  }

  std::optional<QueuedUsbRequest> PopRequest(uint8_t ep_addr) {
    std::optional<QueuedUsbRequest> req;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { req = env.usb_device().PopRequest(ep_addr); });
    return req;
  }

  void SetInlineCompletionStatus(std::optional<zx_status_t> status) {
    driver_test_.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_inline_completion_status(status);
    });
  }

  void SetDeferCancelCompletions(bool defer) {
    driver_test_.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_defer_cancel_completions(defer);
    });
  }

  void SetOnCancelAll(std::function<void(uint8_t)> cb) {
    driver_test_.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { env.usb_device().set_on_cancel_all(std::move(cb)); });
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendInterruptStatus(const std::array<uint8_t, eth::kInterruptRequestSize>& status_bytes) {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    const ssize_t copied =
        usb_request_copy_to(intr_req->req, status_bytes.data(), status_bytes.size(), 0);
    if (copied != static_cast<ssize_t>(status_bytes.size())) {
      usb_request_complete(intr_req->req, ZX_ERR_CANCELED, 0, &intr_req->cb);
      FAIL() << "usb_request_copy_to returned " << copied;
    }
    usb_request_complete(intr_req->req, ZX_OK, status_bytes.size(), &intr_req->cb);
    driver_test_.runtime().RunUntilIdle();
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendLinkState(bool online) {
    std::array<uint8_t, eth::kInterruptRequestSize> status = {};
    status[2] = online ? 0x01 : 0x00;
    SendInterruptStatus(status);
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void DeliverBulkInBytes(const std::vector<uint8_t>& bytes) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    if (!bytes.empty()) {
      const ssize_t copied = usb_request_copy_to(rx_req->req, bytes.data(), bytes.size(), 0);
      if (copied != static_cast<ssize_t>(bytes.size())) {
        usb_request_complete(rx_req->req, ZX_ERR_CANCELED, 0, &rx_req->cb);
        FAIL() << "usb_request_copy_to returned " << copied;
      }
    }
    usb_request_complete(rx_req->req, ZX_OK, bytes.size(), &rx_req->cb);
    driver_test_.runtime().RunUntilIdle();
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  static void ReadUsbRequestData(usb_request_t* req, std::vector<uint8_t>* out) {
    const size_t length = req->header.length;
    out->assign(length, 0);
    if (length > 0) {
      ASSERT_EQ(usb_request_copy_from(req, out->data(), length, 0), static_cast<ssize_t>(length));
    }
  }

  // Verifies a queued bulk OUT request carries the exact sequence of 4-byte-aligned AX88179 TX
  // packets (8-byte little-endian length header + payload), with zero padding bytes between frames.
  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  static void VerifyAsix88179TxRequest(usb_request_t* req,
                                       const std::vector<std::vector<uint8_t>>& expected_frames) {
    std::vector<uint8_t> wire_bytes;
    ASSERT_NO_FATAL_FAILURE(ReadUsbRequestData(req, &wire_bytes));

    size_t offset = 0;
    for (size_t i = 0; i < expected_frames.size(); ++i) {
      SCOPED_TRACE(i);
      const size_t aligned_offset = ZX_ALIGN(offset, 4);
      ASSERT_LE(aligned_offset + kTxPacketHeaderSize, wire_bytes.size());
      for (size_t p = offset; p < aligned_offset; ++p) {
        EXPECT_EQ(wire_bytes[p], 0u) << "non-zero padding byte at offset " << p;
      }
      offset = aligned_offset;

      uint16_t raw_len = 0;
      memcpy(&raw_len, wire_bytes.data() + offset, sizeof(raw_len));
      EXPECT_EQ(le16toh(raw_len), expected_frames[i].size());
      for (size_t h = 2; h < kTxPacketHeaderSize; ++h) {
        EXPECT_EQ(wire_bytes[offset + h], 0u) << "non-zero unused TX header byte " << h;
      }

      offset += kTxPacketHeaderSize;
      ASSERT_LE(offset + expected_frames[i].size(), wire_bytes.size());
      const std::vector<uint8_t> actual_payload(
          wire_bytes.begin() + static_cast<ptrdiff_t>(offset),
          wire_bytes.begin() + static_cast<ptrdiff_t>(offset + expected_frames[i].size()));
      EXPECT_EQ(actual_payload, expected_frames[i]);
      offset += expected_frames[i].size();
    }
    EXPECT_EQ(offset, wire_bytes.size());
  }

 protected:
  bool driver_started_ = false;

 private:
  fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test_;
};

// ============================================================================
// 1. Startup & Hardware Init
// ============================================================================

TEST(Asix88179StartTest, StartInitializesHardwarePublishesChildAndQueuesInterrupt) {
  fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

  std::vector<ControlTransfer> transfers;
  size_t intr_queued = 0;
  size_t bulk_in_queued = 0;
  size_t bulk_out_queued = 0;
  driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
    transfers = env.usb_device().control_transfers();
    intr_queued = env.usb_device().QueuedCount(kTestIntrEpAddr);
    bulk_in_queued = env.usb_device().QueuedCount(kTestBulkInEpAddr);
    bulk_out_queued = env.usb_device().QueuedCount(kTestBulkOutEpAddr);
  });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kDefaultPhyBmcr));
  EXPECT_EQ(intr_queued, eth::kInterruptRequestCount);
  EXPECT_EQ(bulk_in_queued, 0u);
  EXPECT_EQ(bulk_out_queued, 0u);

  ethernet_info_t info = {};
  ASSERT_OK(driver_test.driver()->EthernetImplQuery(0, &info));
  EXPECT_EQ(info.mtu, eth::kMtu);
  EXPECT_EQ(std::memcmp(info.mac, kTestMacAddr.data(), kTestMacAddr.size()), 0);
  EXPECT_EQ(info.netbuf_size, eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t)));

  driver_test.RunInNodeContext([](fdf_testing::TestNode& root) {
    const auto it = root.children().find(std::string(eth::Asix88179Ethernet::kChildNodeName));
    ASSERT_NE(it, root.children().end());
    const auto props = it->second.GetProperties();
    ASSERT_EQ(props.size(), 1u);
    EXPECT_EQ(props[0].key(), bind_fuchsia::COMPATIBLE);
    ASSERT_TRUE(props[0].value().string_value().has_value());
    EXPECT_EQ(props[0].value().string_value().value(), "fuchsia,ethernet-impl");
  });

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(Asix88179StartTest, StartRejectsInvalidDescriptors) {
  auto make_too_few_endpoints = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(2));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkInEpAddr, fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };
  auto make_missing_intr = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(3));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkInEpAddr, fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x04,
                                    fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };
  auto make_missing_bulk_in = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(3));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestIntrEpAddr, fdescriptor::EndpointType::kInterrupt, 8, 11));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x04,
                                    fdescriptor::EndpointType::kInterrupt, 8, 11));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };
  auto make_missing_bulk_out = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(3));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestIntrEpAddr, fdescriptor::EndpointType::kInterrupt, 8, 11));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkInEpAddr, fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x04,
                                    fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };

  auto make_ep0_in = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(3));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestIntrEpAddr, fdescriptor::EndpointType::kInterrupt, 8, 11));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x00,
                                    fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };

  struct InvalidDescriptorCase {
    const char* name;
    std::vector<uint8_t> descriptors;
  };
  const std::array<InvalidDescriptorCase, 6> cases = {{
      {.name = "empty interface list", .descriptors = {}},
      {.name = "fewer than 3 endpoints", .descriptors = make_too_few_endpoints()},
      {.name = "missing interrupt endpoint", .descriptors = make_missing_intr()},
      {.name = "missing bulk IN endpoint", .descriptors = make_missing_bulk_in()},
      {.name = "missing bulk OUT endpoint", .descriptors = make_missing_bulk_out()},
      {.name = "EP0-IN bulk endpoint address", .descriptors = make_ep0_in()},
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_descriptors(test_case.descriptors);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NOT_SUPPORTED);

    size_t control_count = 0;
    size_t intr_queued = 0;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      control_count = env.usb_device().ControlTransferCount();
      intr_queued = env.usb_device().QueuedCount(kTestIntrEpAddr);
    });
    EXPECT_EQ(control_count, 0u);
    EXPECT_EQ(intr_queued, 0u);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
  }
}

TEST(Asix88179StartTest, StartFailsOnControlOutErrorAndShortReads) {
  struct InitErrorCase {
    const char* name;
    std::function<void(FakeUsbDevice&)> configure;
    zx_status_t expected_status;
  };
  const std::array<InitErrorCase, 3> cases = {{
      {
          .name = "ControlOut failure during InitializeRegisters",
          .configure = [](FakeUsbDevice& usb) { usb.set_control_out_status(ZX_ERR_IO_REFUSED); },
          .expected_status = ZX_ERR_IO_REFUSED,
      },
      {
          .name = "short NIDR read (4 of 6 bytes)",
          .configure = [](FakeUsbDevice& usb) { usb.set_nidr_read_len(4); },
          .expected_status = ZX_ERR_IO,
      },
      {
          .name = "short BMCR PHY read (1 of 2 bytes)",
          .configure = [](FakeUsbDevice& usb) { usb.set_phy_read_len(1); },
          .expected_status = ZX_ERR_IO,
      },
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext(
        [&](Asix88179TestEnvironment& env) { test_case.configure(env.usb_device()); });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), test_case.expected_status);

    size_t intr_queued = 0;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      intr_queued = env.usb_device().QueuedCount(kTestIntrEpAddr);
    });
    EXPECT_EQ(intr_queued, 0u);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
  }
}

// ============================================================================
// 2. EthernetImpl Control Operations & SetParam
// ============================================================================

TEST_F(Asix88179DriverTest, CompatDeviceExportsEthernetImplBanjoProtocol) {
  zx::result compat_client_end = driver_test().Connect<fuchsia_driver_compat::Service::Device>(
      eth::Asix88179Ethernet::kChildNodeName);
  ASSERT_OK(compat_client_end.status_value());

  zx_info_handle_basic_t process_info = {};
  ASSERT_OK(zx::process::self()->get_info(ZX_INFO_HANDLE_BASIC, &process_info, sizeof(process_info),
                                          nullptr, nullptr));

  zx::result<ethernet_impl_protocol_t> banjo_result = zx::error(ZX_ERR_INTERNAL);
  ASSERT_OK(driver_test()
                .RunOnBackgroundDispatcherSync([&banjo_result,
                                                client_end = std::move(compat_client_end.value()),
                                                process_koid = process_info.koid]() mutable {
                  fidl::WireResult result =
                      fidl::WireCall(client_end)
                          ->GetBanjoProtocol(ZX_PROTOCOL_ETHERNET_IMPL, process_koid);
                  if (!result.ok()) {
                    banjo_result = zx::error(result.status());
                    return;
                  }
                  if (result.value().is_error()) {
                    banjo_result = zx::error(result.value().error_value());
                    return;
                  }
                  using OpsType = decltype(ethernet_impl_protocol_t::ops);
                  ethernet_impl_protocol_t proto = {
                      .ops = reinterpret_cast<OpsType>(result.value().value()->ops),
                      .ctx = reinterpret_cast<void*>(result.value().value()->context),
                  };
                  banjo_result = zx::ok(proto);
                })
                .status_value());
  ASSERT_OK(banjo_result.status_value());

  ddk::EthernetImplProtocolClient eth_client(&banjo_result.value());
  ASSERT_TRUE(eth_client.is_valid());

  ethernet_info_t info = {};
  ASSERT_OK(eth_client.Query(0, &info));
  EXPECT_EQ(info.mtu, eth::kMtu);
  EXPECT_EQ(std::memcmp(info.mac, kTestMacAddr.data(), kTestMacAddr.size()), 0);
}

TEST_F(Asix88179DriverTest, EthernetImplQueryValidatesArguments) {
  ethernet_info_t info = {};
  ASSERT_OK(driver()->EthernetImplQuery(0, &info));
  EXPECT_EQ(info.mtu, eth::kMtu);
  EXPECT_EQ(std::memcmp(info.mac, kTestMacAddr.data(), kTestMacAddr.size()), 0);
  EXPECT_EQ(info.netbuf_size, eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t)));

  EXPECT_STATUS(driver()->EthernetImplQuery(1, &info), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(driver()->EthernetImplQuery(0, nullptr), ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(driver()->EthernetImplQuery(1, nullptr), ZX_ERR_INVALID_ARGS);
}

TEST_F(Asix88179DriverTest, EthernetImplStartStopLifecycleAndLinkUpBeforeStart) {
  // Null ifc or null ops rejected with ZX_ERR_INVALID_ARGS.
  EXPECT_STATUS(driver()->EthernetImplStart(nullptr), ZX_ERR_INVALID_ARGS);
  const ethernet_ifc_protocol_t null_ops_ifc = {.ops = nullptr, .ctx = nullptr};
  EXPECT_STATUS(driver()->EthernetImplStart(&null_ops_ifc), ZX_ERR_INVALID_ARGS);

  // Initial Start reports offline status (0).
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(ifc.status_history.back(), 0u);

  // Double Start fails with ZX_ERR_ALREADY_BOUND and emits no extra status notification.
  EXPECT_STATUS(driver()->EthernetImplStart(&proto), ZX_ERR_ALREADY_BOUND);
  EXPECT_EQ(ifc.status_history.size(), 1u);

  // Stop clears ifc_; link coming up while stopped must not notify the cleared ifc_.
  driver()->EthernetImplStop();
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  // Starting while already online reports ETHERNET_STATUS_ONLINE immediately.
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);
}

TEST_F(Asix88179DriverTest, EthernetImplSetParamPromiscAndMulticastPromisc) {
  ASSERT_EQ(RcrReg(), kExpectedInitialRcr);

  // PROMISC on/off toggles AX88179_RCR_PROMISC preserving all other bits.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  EXPECT_EQ(RcrReg(), static_cast<uint16_t>(kExpectedInitialRcr | AX88179_RCR_PROMISC));

  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(RcrReg(), kExpectedInitialRcr);

  // MULTICAST_PROMISC off/on toggles AX88179_RCR_AMALL preserving all other bits.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(RcrReg(), static_cast<uint16_t>(kExpectedInitialRcr & ~AX88179_RCR_AMALL));

  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 1, nullptr, 0));
  EXPECT_EQ(RcrReg(), kExpectedInitialRcr);

  // Unsupported parameter returns ZX_ERR_NOT_SUPPORTED.
  EXPECT_STATUS(driver()->EthernetImplSetParam(0xFFFFu, 0, nullptr, 0), ZX_ERR_NOT_SUPPORTED);

  // Error propagation: short RCR read, ControlIn error, ControlOut error.
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_rcr_read_len(1); });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO);
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_rcr_read_len(std::nullopt); });

  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_control_in_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_REFUSED);
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_control_in_status(ZX_OK); });

  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_control_out_status(ZX_ERR_IO_OVERRUN);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_OVERRUN);
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_control_out_status(ZX_OK); });
}

TEST_F(Asix88179DriverTest, EthernetImplSetParamMulticastFilterHashOverflowAndValidation) {
  // 1. Valid multicast addresses set the exact CRC32 hash bits in AX88179_MAC_MFA.
  const std::vector<std::array<uint8_t, ETH_MAC_SIZE>> macs = {
      {0x01, 0x00, 0x5E, 0x00, 0x00, 0x01},
      {0x33, 0x33, 0x00, 0x00, 0x00, 0x01},
      {0x33, 0x33, 0xFF, 0x12, 0x34, 0x56},
  };
  std::vector<uint8_t> flat_macs;
  for (const auto& mac : macs) {
    flat_macs.insert(flat_macs.end(), mac.begin(), mac.end());
  }
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                           static_cast<int32_t>(macs.size()), flat_macs.data(),
                                           flat_macs.size()));
  EXPECT_EQ(MfaReg(), ComputeExpectedMulticastFilter(macs));

  // Empty filter (n_addresses == 0) writes all-zero MFA even with null buffer.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 0, nullptr, 0));
  EXPECT_EQ(MfaReg(), (std::array<uint8_t, eth::kMulticastFilterNBytes>{}));

  // Turn off MULTICAST_PROMISC so we can observe overflow turning AMALL back on.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  ASSERT_EQ(RcrReg() & AX88179_RCR_AMALL, 0);

  // Failed overflow control transfer must NOT latch multicast_filter_overflow_.
  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_control_out_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                               ETHERNET_MULTICAST_FILTER_OVERFLOW, nullptr, 0),
                ZX_ERR_IO_REFUSED);
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_control_out_status(ZX_OK); });
  ClearControlTransfers();
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_GT(ControlTransferCount(), 0u);
  EXPECT_EQ(RcrReg() & AX88179_RCR_AMALL, 0);

  // 2. ETHERNET_MULTICAST_FILTER_OVERFLOW (-1) enables AMALL and blocks MULTICAST_PROMISC(false).
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                           ETHERNET_MULTICAST_FILTER_OVERFLOW, nullptr, 0));
  EXPECT_NE(RcrReg() & AX88179_RCR_AMALL, 0);

  ClearControlTransfers();
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(ControlTransferCount(), 0u);
  EXPECT_NE(RcrReg() & AX88179_RCR_AMALL, 0);

  // 3. Invalid arguments and write errors must NOT corrupt multicast_filter_overflow_.
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, -2, nullptr, 0),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                               std::numeric_limits<int32_t>::min(), nullptr, 0),
                ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(
      driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 1, nullptr, ETH_MAC_SIZE),
      ZX_ERR_INVALID_ARGS);
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 2,
                                               flat_macs.data(), ETH_MAC_SIZE),
                ZX_ERR_OUT_OF_RANGE);
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 2,
                                               flat_macs.data(), 2 * ETH_MAC_SIZE - 1),
                ZX_ERR_OUT_OF_RANGE);

  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_control_out_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 1,
                                               flat_macs.data(), ETH_MAC_SIZE),
                ZX_ERR_IO_REFUSED);
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_control_out_status(ZX_OK); });

  // Overflow must still be active, so MULTICAST_PROMISC(false) remains a no-op.
  ClearControlTransfers();
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(ControlTransferCount(), 0u);
  EXPECT_NE(RcrReg() & AX88179_RCR_AMALL, 0);

  // 4. A valid non-overflow filter clears overflow and unblocks MULTICAST_PROMISC(false).
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER, 1, flat_macs.data(),
                                           ETH_MAC_SIZE));
  EXPECT_EQ(MfaReg(), ComputeExpectedMulticastFilter({macs[0]}));
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(RcrReg() & AX88179_RCR_AMALL, 0);

  // 5. n_addresses > kMaxMulticastFilterAddress (33 > 32) enters overflow and enables AMALL.
  std::vector<std::array<uint8_t, ETH_MAC_SIZE>> max_macs;
  std::vector<uint8_t> flat_max_macs;
  for (int32_t i = 0; i < eth::kMaxMulticastFilterAddress; ++i) {
    std::array<uint8_t, ETH_MAC_SIZE> mac = {0x01, 0x00, 0x5E, 0x01, 0x02, static_cast<uint8_t>(i)};
    max_macs.push_back(mac);
    flat_max_macs.insert(flat_max_macs.end(), mac.begin(), mac.end());
  }
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                           eth::kMaxMulticastFilterAddress + 1, nullptr, 0));
  EXPECT_NE(RcrReg() & AX88179_RCR_AMALL, 0);
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_NE(RcrReg() & AX88179_RCR_AMALL, 0);

  // Exact boundary (n_addresses == kMaxMulticastFilterAddress == 32) succeeds and clears overflow.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_FILTER,
                                           eth::kMaxMulticastFilterAddress, flat_max_macs.data(),
                                           flat_max_macs.size()));
  EXPECT_EQ(MfaReg(), ComputeExpectedMulticastFilter(max_macs));
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(RcrReg() & AX88179_RCR_AMALL, 0);
}

TEST_F(Asix88179DriverTest, EthernetImplSetParamDumpRegsReadsAllTenRegisters) {
  ClearControlTransfers();
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_DUMP_REGS, 0, nullptr, 0));

  const std::vector<ControlTransfer> expected = {
      MakeMacRead(AX88179_MAC_PLSR, 1),  MakeMacRead(AX88179_MAC_GSR, 1),
      MakeMacRead(AX88179_MAC_SMSR, 1),  MakeMacRead(AX88179_MAC_CSR, 1),
      MakeMacRead(AX88179_MAC_RCR, 2),   MakeMacRead(AX88179_MAC_MFA, eth::kMulticastFilterNBytes),
      MakeMacRead(AX88179_MAC_IPGCR, 3), MakeMacRead(AX88179_MAC_TR, 1),
      MakeMacRead(AX88179_MAC_MSR, 2),   MakeMacRead(AX88179_MAC_MMSR, 1),
  };
  EXPECT_EQ(ControlTransfers(), expected);
}

// ============================================================================
// 3. Link Status & ConfigureMediumMode
// ============================================================================

TEST_F(Asix88179DriverTest, LinkStatusConfigureMediumModeAllModesUsbSpeedsAndPlsrFallback) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);

  struct MediumModeCase {
    const char* name;
    uint16_t physr;
    uint8_t plsr;
    uint16_t expected_msr;
    std::array<uint8_t, 5> expected_rqcr;
  };
  const std::array<MediumModeCase, 11> cases = {{
      // All 5 valid PHYSR modes with explicit PLSR speed bits.
      {
          .name = "10H + USB FS",
          .physr = 0u << 13,
          .plsr = AX88179_PLSR_USB_FS | AX88179_PLSR_EPHY_10,
          .expected_msr = 0x0130,
          .expected_rqcr = {0x07, 0xcc, 0x4c, 0x18, 0x08},
      },
      {
          .name = "10F + USB HS",
          .physr = 1u << 13,
          .plsr = AX88179_PLSR_USB_HS | AX88179_PLSR_EPHY_10,
          .expected_msr = 0x0132,
          .expected_rqcr = {0x07, 0xcc, 0x4c, 0x18, 0x08},
      },
      {
          .name = "100H + USB FS",
          .physr = 2u << 13,
          .plsr = AX88179_PLSR_USB_FS | AX88179_PLSR_EPHY_100,
          .expected_msr = 0x0330,
          .expected_rqcr = {0x07, 0xcc, 0x4c, 0x18, 0x08},
      },
      {
          .name = "100F + USB HS",
          .physr = 3u << 13,
          .plsr = AX88179_PLSR_USB_HS | AX88179_PLSR_EPHY_100,
          .expected_msr = 0x0332,
          .expected_rqcr = {0x07, 0xae, 0x07, 0x18, 0xff},
      },
      {
          .name = "1000F + USB SS",
          .physr = 5u << 13,
          .plsr = AX88179_PLSR_USB_SS | AX88179_PLSR_EPHY_1000,
          .expected_msr = 0x0133,
          .expected_rqcr = {0x07, 0x4f, 0x00, 0x12, 0xff},
      },
      // Additional USB FS/HS/SS RQCR matrix entries.
      {
          .name = "1000F + USB HS",
          .physr = 5u << 13,
          .plsr = AX88179_PLSR_USB_HS | AX88179_PLSR_EPHY_1000,
          .expected_msr = 0x0133,
          .expected_rqcr = {0x07, 0x20, 0x03, 0x16, 0xff},
      },
      {
          .name = "1000F + USB FS",
          .physr = 5u << 13,
          .plsr = AX88179_PLSR_USB_FS | AX88179_PLSR_EPHY_1000,
          .expected_msr = 0x0133,
          .expected_rqcr = {0x07, 0xcc, 0x4c, 0x18, 0x08},
      },
      {
          .name = "100F + USB SS",
          .physr = 3u << 13,
          .plsr = AX88179_PLSR_USB_SS | AX88179_PLSR_EPHY_100,
          .expected_msr = 0x0332,
          .expected_rqcr = {0x07, 0xae, 0x07, 0x18, 0xff},
      },
      // PLSR link_speed == 0 fallback derives speed from PHYSR for 10, 100, and 1000 Mbps.
      {
          .name = "PLSR link_speed==0 fallback (10F + USB SS)",
          .physr = 1u << 13,
          .plsr = AX88179_PLSR_USB_SS,
          .expected_msr = 0x0132,
          .expected_rqcr = {0x07, 0xcc, 0x4c, 0x18, 0x08},
      },
      {
          .name = "PLSR link_speed==0 fallback (100H + USB HS)",
          .physr = 2u << 13,
          .plsr = AX88179_PLSR_USB_HS,
          .expected_msr = 0x0330,
          .expected_rqcr = {0x07, 0xae, 0x07, 0x18, 0xff},
      },
      {
          .name = "PLSR link_speed==0 fallback (1000F + USB SS)",
          .physr = 5u << 13,
          .plsr = AX88179_PLSR_USB_SS,
          .expected_msr = 0x0133,
          .expected_rqcr = {0x07, 0x4f, 0x00, 0x12, 0xff},
      },
  }};

  for (const auto& tc : cases) {
    SCOPED_TRACE(tc.name);
    driver_test().RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_physr(tc.physr);
      env.usb_device().set_plsr(tc.plsr);
      env.usb_device().clear_control_transfers();
    });

    const size_t statuses_before = ifc.status_history.size();
    ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

    ASSERT_EQ(ifc.status_history.size(), statuses_before + 1);
    EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
    EXPECT_EQ(MsrReg(), tc.expected_msr);
    EXPECT_EQ(RqcrReg(), tc.expected_rqcr);

    const std::vector<ControlTransfer> expected_xfers = {
        MakePhyRead(AX88179_PHY_PHYSR),
        MakeMacWrite16(AX88179_MAC_MSR, tc.expected_msr),
        MakeMacRead(AX88179_MAC_PLSR, 1),
        MakeMacWrite(AX88179_MAC_RQCR,
                     std::vector<uint8_t>(tc.expected_rqcr.begin(), tc.expected_rqcr.end())),
    };
    EXPECT_EQ(ControlTransfers(), expected_xfers);

    // Go offline and park all 8 bulk IN reads before the next mode transition.
    ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
    EXPECT_EQ(ifc.status_history.back(), 0u);
    for (size_t i = 0; i < eth::kReadRequestCount; ++i) {
      auto rx_req = PopRequest(kTestBulkInEpAddr);
      ASSERT_TRUE(rx_req.has_value());
      usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
    }
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  }
}

TEST_F(Asix88179DriverTest, LinkStatusRejectsInvalidPhysrModeShortPhyReadAndShortInterrupt) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);

  // 1. Short interrupt packet (< 8 bytes) is ignored cleanly and interrupt request is re-queued.
  {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    const std::array<uint8_t, 4> short_pkt = {0x00, 0x00, 0x01, 0x00};
    ASSERT_EQ(usb_request_copy_to(intr_req->req, short_pkt.data(), short_pkt.size(), 0),
              static_cast<ssize_t>(short_pkt.size()));
    usb_request_complete(intr_req->req, ZX_OK, short_pkt.size(), &intr_req->cb);
    driver_test().runtime().RunUntilIdle();

    EXPECT_EQ(ifc.status_history.size(), 1u);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);
  }

  // 2. Invalid PHYSR mode 4 (1G half-duplex, unused) rejects link-up.
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_physr(4u << 13); });
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);

  // 3. Short ReadPhy(PHYSR) (1 byte instead of 2) rejects link-up.
  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_physr(kDefaultPhyPhysr);
    env.usb_device().set_phy_read_len(1);
  });
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);

  // 4. Invalid multi-bit PLSR usb_mode (0x03) and link_speed (0x30) reject link-up.
  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_phy_read_len(std::nullopt);
    env.usb_device().set_plsr(AX88179_PLSR_USB_FS | AX88179_PLSR_USB_HS | AX88179_PLSR_EPHY_1000);
  });
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_plsr(AX88179_PLSR_USB_SS | AX88179_PLSR_EPHY_10 | AX88179_PLSR_EPHY_100);
  });
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  // 5. Subsequent valid PHYSR and PLSR reads bring the link online cleanly.
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_plsr(kDefaultPlsr); });
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
}

TEST_F(Asix88179DriverTest, LinkStatusRepeatedOnlineOfflineParkingAndReconnect) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(ifc.status_history[0], 0u);
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  // Link UP queues all kReadRequestCount (8) bulk IN reads.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history[1], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);

  // Repeated online interrupt does not re-configure medium mode or emit duplicate status.
  ClearControlTransfers();
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ControlTransferCount(), 0u);
  EXPECT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);

  // Link DOWN notifies status 0; completing reads park in free_read_pool_ without re-queueing.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
  ASSERT_EQ(ifc.status_history.size(), 3u);
  EXPECT_EQ(ifc.status_history[2], 0u);
  for (size_t i = 0; i < eth::kReadRequestCount; ++i) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount - 1 - i);
  }
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  // Second link UP re-configures medium mode and re-queues all 8 parked reads.
  ClearControlTransfers();
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_GT(ControlTransferCount(), 0u);
  ASSERT_EQ(ifc.status_history.size(), 4u);
  EXPECT_EQ(ifc.status_history[3], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
}

// ============================================================================
// 4. RX Framing, Drop Flags & Corrupt Header Rejection
// ============================================================================

TEST_F(Asix88179DriverTest, RxSingleFrameAndCoalescedBurstWithAlignmentPadding) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  // 1. Single frame strips 2-byte IP-alignment prefix and delivers exact payload.
  {
    const std::vector<uint8_t> frame = MakePayload(60, 0x10);
    const std::vector<uint8_t> burst =
        BuildAx88179RxBurst({RxBurstPacket{.payload = frame, .ip_align_prefix = {0xDE, 0xAD}}});
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(burst));

    ASSERT_EQ(ifc.received_frames.size(), 1u);
    EXPECT_EQ(ifc.received_frames[0], frame);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 2. Multi-packet coalesced burst with varying lengths exercising 8-byte alignment padding
  //    between frames (including unaligned tail packet without trailing pad).
  {
    ifc.received_frames.clear();
    const std::vector<uint8_t> f1 = MakePayload(11, 0x20);  // wire len 13 -> pad 3 to 16
    const std::vector<uint8_t> f2 = MakePayload(15, 0x40);  // wire len 17 -> pad 7 to 24
    const std::vector<uint8_t> f3 = MakePayload(19, 0x60);  // wire len 21 -> pad 3 to 24
    const std::vector<uint8_t> f4 = MakePayload(22, 0x80);  // wire len 24 -> pad 0 to 24
    const std::vector<uint8_t> f5 = MakePayload(9, 0xA0);   // wire len 11 -> unpadded tail
    const std::vector<uint8_t> burst = BuildAx88179RxBurst(
        {
            RxBurstPacket{.payload = f1, .ip_align_prefix = {0x01, 0x02}},
            RxBurstPacket{.payload = f2, .ip_align_prefix = {0x03, 0x04}},
            RxBurstPacket{.payload = f3, .ip_align_prefix = {0x05, 0x06}},
            RxBurstPacket{.payload = f4, .ip_align_prefix = {0x07, 0x08}},
            RxBurstPacket{.payload = f5, .ip_align_prefix = {0x09, 0x0A}},
        },
        /*pad_final_packet=*/false, /*pad_byte=*/0xEE);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(burst));

    ASSERT_EQ(ifc.received_frames.size(), 5u);
    EXPECT_EQ(ifc.received_frames[0], f1);
    EXPECT_EQ(ifc.received_frames[1], f2);
    EXPECT_EQ(ifc.received_frames[2], f3);
    EXPECT_EQ(ifc.received_frames[3], f4);
    EXPECT_EQ(ifc.received_frames[4], f5);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 3. RX transfer arriving while ifc_ is stopped drops safely and re-queues read request.
  {
    ifc.received_frames.clear();
    driver()->EthernetImplStop();
    const std::vector<uint8_t> burst = BuildAx88179RxBurst({{.payload = MakePayload(32, 0x77)}});
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(burst));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }
}

TEST_F(Asix88179DriverTest, RxDropFlagsSkipBadPacketsWhileDeliveringGoodPacketsInBurst) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

  const std::vector<uint8_t> good_first = MakePayload(48, 0x11);
  const std::vector<uint8_t> good_last = MakePayload(52, 0x99);
  const std::vector<uint8_t> burst = BuildAx88179RxBurst({
      RxBurstPacket{.payload = good_first, .flags = AX88179_RX_OK},
      RxBurstPacket{.payload = MakePayload(30, 0x22), .flags = AX88179_RX_OK | AX88179_RX_DROPPKT},
      RxBurstPacket{.payload = MakePayload(31, 0x33), .flags = AX88179_RX_OK | AX88179_RX_MIIER},
      RxBurstPacket{.payload = MakePayload(32, 0x44), .flags = AX88179_RX_OK | AX88179_RX_CRCER},
      RxBurstPacket{.payload = MakePayload(33, 0x55), .flags = 0},  // missing AX88179_RX_OK
      RxBurstPacket{.payload = good_last, .flags = AX88179_RX_OK},
  });
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(burst));

  ASSERT_EQ(ifc.received_frames.size(), 2u);
  EXPECT_EQ(ifc.received_frames[0], good_first);
  EXPECT_EQ(ifc.received_frames[1], good_last);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
}

TEST_F(Asix88179DriverTest, RxRejectsCorruptHeadersAndOverreportedActualWithoutCrashing) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  auto append_u16 = [](std::vector<uint8_t>& buf, uint16_t v) {
    const uint16_t le = htole16(v);
    const auto* p = reinterpret_cast<const uint8_t*>(&le);
    buf.insert(buf.end(), p, p + sizeof(le));
  };
  auto append_u32 = [](std::vector<uint8_t>& buf, uint32_t v) {
    const uint32_t le = htole32(v);
    const auto* p = reinterpret_cast<const uint8_t*>(&le);
    buf.insert(buf.end(), p, p + sizeof(le));
  };

  // 1. Short transfers (< sizeof(ReceiveHeader) == 4).
  for (size_t short_len : {0u, 1u, 3u}) {
    SCOPED_TRACE(short_len);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(MakePayload(short_len, 0x10)));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 2. actual > request->size (over-reported USB response length).
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    const std::vector<uint8_t> valid = BuildAx88179RxBurst({{.payload = MakePayload(32, 0x55)}});
    ASSERT_EQ(usb_request_copy_to(rx_req->req, valid.data(), valid.size(), 0),
              static_cast<ssize_t>(valid.size()));
    ASSERT_EQ(rx_req->req->size, eth::kUsbBufferSize);
    usb_request_complete(rx_req->req, ZX_OK, eth::kUsbBufferSize + 16, &rx_req->cb);
    driver_test().runtime().RunUntilIdle();

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 3. number_packets == 0.
  {
    std::vector<uint8_t> bad(16, 0xAA);
    append_u16(bad, /*number_packets=*/0);
    append_u16(bad, /*packet_header_offset=*/8);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 4. packet_header_offset == header_offset and packet_header_offset > header_offset.
  for (uint16_t bad_offset : {static_cast<uint16_t>(16), static_cast<uint16_t>(24)}) {
    SCOPED_TRACE(bad_offset);
    std::vector<uint8_t> bad(16, 0xBB);
    append_u16(bad, /*number_packets=*/1);
    append_u16(bad, bad_offset);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 5. Out-of-bounds packet header (only 2 bytes between packet_header_offset and header_offset).
  {
    std::vector<uint8_t> bad(16, 0xCC);
    append_u16(bad, /*number_packets=*/1);
    append_u16(bad, /*packet_header_offset=*/14);  // header_offset == 16; 14 + 4 > 16.
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 6. Second packet header out of bounds (number_packets == 2, only 4 bytes before header_offset;
  //    packet 0 is dropped so ifc_.Recv is not called before rejecting packet 1).
  {
    std::vector<uint8_t> bad(8, 0xDD);
    append_u32(bad, (8u << 16) | AX88179_RX_DROPPKT);  // pkt 0 header at offset 8..11
    append_u16(bad, /*number_packets=*/2);  // header_offset == 12; pkt 1 hdr at 12..15 OOB
    append_u16(bad, /*packet_header_offset=*/8);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 7. packet_length < 2 (0 and 1).
  for (uint32_t bad_len : {0u, 1u}) {
    SCOPED_TRACE(bad_len);
    std::vector<uint8_t> bad(8, 0xEE);
    append_u32(bad, (bad_len << 16) | AX88179_RX_OK);
    append_u16(bad, /*number_packets=*/1);
    append_u16(bad, /*packet_header_offset=*/8);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 8. offset + packet_length > packet_header_offset (single packet exceeding payload area).
  {
    std::vector<uint8_t> bad(8, 0x11);
    append_u32(bad, (12u << 16) | AX88179_RX_OK);  // packet_length 12 > packet_header_offset 8
    append_u16(bad, /*number_packets=*/1);
    append_u16(bad, /*packet_header_offset=*/8);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // 9. Multi-packet where 8-byte alignment after packet 0 pushes offset > packet_header_offset.
  {
    std::vector<uint8_t> bad(10, 0x22);                 // packet_header_offset = 10
    append_u32(bad, (10u << 16) | AX88179_RX_DROPPKT);  // pkt 0 len=10 -> aligned offset=16 > 10
    append_u32(bad, (4u << 16) | AX88179_RX_OK);        // pkt 1 sees offset(16) > 10
    append_u16(bad, /*number_packets=*/2);
    append_u16(bad, /*packet_header_offset=*/10);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad));
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // Verify normal RX delivery continues cleanly after all rejected transfers.
  const std::vector<uint8_t> good = MakePayload(28, 0x7A);
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(BuildAx88179RxBurst({{.payload = good}})));
  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], good);
}

// ============================================================================
// 5. TX Framing, Coalescing, Backpressure & Re-entrancy
// ============================================================================

TEST_F(Asix88179DriverTest, TxSinglePacketCoalescingZeroPaddingAndBufferRollover) {
  const size_t netbuf_size = QueryNetbufSize();

  // 1. Pre-dirty all write request buffers in the FIFO pool with 0xAA bytes so subsequent
  //    coalescing is guaranteed to reuse a dirtied buffer and prove RequestAppend explicitly
  //    zeroes 4-byte alignment padding bytes.
  {
    const std::vector<uint8_t> dirty(256, 0xAA);
    std::array<TxOp, eth::kWriteRequestCount> dirty_ops;
    for (size_t i = 0; i < eth::kWriteRequestCount; ++i) {
      driver()->EthernetImplQueueTx(0, dirty_ops[i].Init(netbuf_size, dirty), TxOp::Callback,
                                    &dirty_ops[i]);
      ASSERT_TRUE(dirty_ops[i].status.has_value());
      EXPECT_OK(dirty_ops[i].status.value());
    }
    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);
    for (size_t i = 0; i < eth::kWriteRequestCount; ++i) {
      auto tx_req = PopRequest(kTestBulkOutEpAddr);
      ASSERT_TRUE(tx_req.has_value());
      ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req->req, {dirty}));
      usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
    }
    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  // 2. Single packet (> 255 bytes to verify 16-bit little-endian transmit_length).
  {
    const std::vector<uint8_t> payload = MakePayload(300, 0x11);
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, payload), TxOp::Callback, &op);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_OK(op.status.value());

    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req->req, {payload}));
    usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
  }

  // 3. ETHERNET_TX_OPT_MORE coalesces multiple non-4-byte-aligned packets into one Bulk OUT
  //    transfer with zeroed 4-byte alignment padding between frames.
  {
    const std::vector<uint8_t> f1 = MakePayload(13, 0x21);  // ends at 21 -> 3 zero pad bytes to 24
    const std::vector<uint8_t> f2 = MakePayload(17, 0x41);  // ends at 49 -> 3 zero pad bytes to 52
    const std::vector<uint8_t> f3 = MakePayload(10, 0x61);  // ends at 70

    TxOp op1;
    TxOp op2;
    TxOp op3;
    driver()->EthernetImplQueueTx(ETHERNET_TX_OPT_MORE, op1.Init(netbuf_size, f1), TxOp::Callback,
                                  &op1);
    ASSERT_TRUE(op1.status.has_value());
    EXPECT_OK(op1.status.value());
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

    driver()->EthernetImplQueueTx(ETHERNET_TX_OPT_MORE, op2.Init(netbuf_size, f2), TxOp::Callback,
                                  &op2);
    ASSERT_TRUE(op2.status.has_value());
    EXPECT_OK(op2.status.value());
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

    driver()->EthernetImplQueueTx(0, op3.Init(netbuf_size, f3), TxOp::Callback, &op3);
    ASSERT_TRUE(op3.status.has_value());
    EXPECT_OK(op3.status.value());
    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);

    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req->req, {f1, f2, f3}));
    usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
  }

  // 4. Buffer overflow with ETHERNET_TX_OPT_MORE rolls over into a second Bulk OUT request.
  //    16 * (8 + 1500) = 24128 <= kUsbBufferSize (24576); 17th frame (24128 + 1508 > 24576)
  //    flushes the full first request and starts a second buffered request.
  {
    constexpr size_t kFramesPerFullReq = 16;
    std::vector<std::vector<uint8_t>> req1_frames;
    std::vector<std::vector<uint8_t>> req2_frames;
    std::array<TxOp, kFramesPerFullReq + 2> ops;

    for (size_t i = 0; i < kFramesPerFullReq; ++i) {
      std::vector<uint8_t> frame = MakePayload(eth::kMtu, static_cast<uint8_t>(i));
      req1_frames.push_back(frame);
      driver()->EthernetImplQueueTx(ETHERNET_TX_OPT_MORE, ops[i].Init(netbuf_size, frame),
                                    TxOp::Callback, &ops[i]);
      ASSERT_TRUE(ops[i].status.has_value());
      EXPECT_OK(ops[i].status.value());
    }
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

    // 17th frame triggers rollover: flushes request 1 immediately while buffering frame 17 in
    // req 2.
    std::vector<uint8_t> frame17 = MakePayload(eth::kMtu, 0x80);
    req2_frames.push_back(frame17);
    driver()->EthernetImplQueueTx(ETHERNET_TX_OPT_MORE,
                                  ops[kFramesPerFullReq].Init(netbuf_size, frame17), TxOp::Callback,
                                  &ops[kFramesPerFullReq]);
    ASSERT_TRUE(ops[kFramesPerFullReq].status.has_value());
    EXPECT_OK(ops[kFramesPerFullReq].status.value());
    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);

    // 18th frame with options == 0 flushes request 2 containing frames 17 and 18.
    std::vector<uint8_t> frame18 = MakePayload(60, 0x90);
    req2_frames.push_back(frame18);
    driver()->EthernetImplQueueTx(0, ops[kFramesPerFullReq + 1].Init(netbuf_size, frame18),
                                  TxOp::Callback, &ops[kFramesPerFullReq + 1]);
    ASSERT_TRUE(ops[kFramesPerFullReq + 1].status.has_value());
    EXPECT_OK(ops[kFramesPerFullReq + 1].status.value());
    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 2u);

    auto tx_req1 = PopRequest(kTestBulkOutEpAddr);
    auto tx_req2 = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req1.has_value());
    ASSERT_TRUE(tx_req2.has_value());
    ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req1->req, req1_frames));
    ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req2->req, req2_frames));

    usb_request_complete(tx_req1->req, ZX_OK, tx_req1->req->header.length, &tx_req1->cb);
    usb_request_complete(tx_req2->req, ZX_OK, tx_req2->req->header.length, &tx_req2->cb);
  }
}

TEST_F(Asix88179DriverTest, TxValidationRejectsOversizedNullAndWraparoundWithoutLeakingRequests) {
  const size_t netbuf_size = QueryNetbufSize();
  constexpr size_t kMaxFrameSize = eth::kMtu + eth::kMaxEthernetHeaderSize;

  // Oversized, wraparound, and null-buffer non-zero-length frames are rejected immediately.
  const std::array<std::pair<size_t, bool>, 4> invalid_cases = {{
      {kMaxFrameSize + 1, true},
      {std::numeric_limits<size_t>::max(), false},
      {std::numeric_limits<size_t>::max() - kTxPacketHeaderSize + 1, false},
      {64, false},  // valid length with null data_buffer
  }};

  for (const auto& [size, provide_buffer] : invalid_cases) {
    SCOPED_TRACE(size);
    TxOp op;
    op.storage.assign(netbuf_size, 0);
    auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(op.storage.data());
    if (provide_buffer) {
      op.payload = MakePayload(size, 0xFF);
      netbuf->data_buffer = op.payload.data();
    } else {
      netbuf->data_buffer = nullptr;
    }
    netbuf->data_size = size;

    driver()->EthernetImplQueueTx(0, netbuf, TxOp::Callback, &op);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_STATUS(op.status.value(), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  // All kWriteRequestCount (8) write requests are still available, including exact max length.
  std::array<TxOp, eth::kWriteRequestCount> valid_ops;
  for (size_t i = 0; i < valid_ops.size(); ++i) {
    const size_t frame_len = (i == 0) ? kMaxFrameSize : 64 + i;
    driver()->EthernetImplQueueTx(
        0, valid_ops[i].Init(netbuf_size, MakePayload(frame_len, static_cast<uint8_t>(i))),
        TxOp::Callback, &valid_ops[i]);
    ASSERT_TRUE(valid_ops[i].status.has_value());
    EXPECT_OK(valid_ops[i].status.value());
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);
}

TEST_F(Asix88179DriverTest, TxBackpressureFifoAndWriteCompletePacksMultiplePendingNetbufs) {
  const size_t netbuf_size = QueryNetbufSize();

  // Exhaust all 8 write requests in flight.
  std::array<TxOp, eth::kWriteRequestCount> initial_ops;
  for (size_t i = 0; i < initial_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, initial_ops[i].Init(netbuf_size, MakePayload(64, static_cast<uint8_t>(i))),
        TxOp::Callback, &initial_ops[i]);
    ASSERT_TRUE(initial_ops[i].status.has_value());
    EXPECT_OK(initial_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  // Queue 18 pending netbufs (17 x 1500B + 1 x 100B): 16 fit in one Bulk OUT request (24128B),
  // and the remaining 2 stay in pending_netbuf_queue_ until a second write request completes.
  constexpr size_t kFirstBatchCount = 16;
  constexpr size_t kTotalPending = 18;
  std::array<TxOp, kTotalPending> pending_ops;
  std::vector<std::vector<uint8_t>> batch1_frames;
  std::vector<std::vector<uint8_t>> batch2_frames;

  for (size_t i = 0; i < kTotalPending; ++i) {
    const size_t len = (i < kTotalPending - 1) ? eth::kMtu : 100;
    std::vector<uint8_t> payload = MakePayload(len, static_cast<uint8_t>(0x30 + i));
    if (i < kFirstBatchCount) {
      batch1_frames.push_back(payload);
    } else {
      batch2_frames.push_back(payload);
    }
    driver()->EthernetImplQueueTx(0, pending_ops[i].Init(netbuf_size, payload), TxOp::Callback,
                                  &pending_ops[i]);
    EXPECT_FALSE(pending_ops[i].status.has_value());
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  // Completing the 1st Bulk OUT request packs pending ops 0..15 into one USB transfer and
  // completes them with ZX_OK, leaving ops 16..17 queued in FIFO order.
  {
    auto req1 = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req1.has_value());
    usb_request_complete(req1->req, ZX_OK, req1->req->header.length, &req1->cb);
  }
  for (size_t i = 0; i < kFirstBatchCount; ++i) {
    ASSERT_TRUE(pending_ops[i].status.has_value()) << "op " << i;
    EXPECT_OK(pending_ops[i].status.value());
  }
  EXPECT_FALSE(pending_ops[16].status.has_value());
  EXPECT_FALSE(pending_ops[17].status.has_value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  // Completing the 2nd Bulk OUT request packs pending ops 16..17 into one USB transfer.
  {
    auto req2 = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req2.has_value());
    usb_request_complete(req2->req, ZX_OK, req2->req->header.length, &req2->cb);
  }
  ASSERT_TRUE(pending_ops[16].status.has_value());
  EXPECT_OK(pending_ops[16].status.value());
  ASSERT_TRUE(pending_ops[17].status.has_value());
  EXPECT_OK(pending_ops[17].status.value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  // Drain all 8 queued Bulk OUT requests: the last 2 are our packed FIFO batches.
  std::vector<QueuedUsbRequest> remaining;
  for (size_t i = 0; i < eth::kWriteRequestCount; ++i) {
    auto req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req.has_value());
    remaining.push_back(*req);
  }
  ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(remaining[6].req, batch1_frames));
  ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(remaining[7].req, batch2_frames));

  for (auto& item : remaining) {
    usb_request_complete(item.req, ZX_OK, item.req->header.length, &item.cb);
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Asix88179DriverTest, EthernetImplStopDrainsPendingNetbufsAndSynchronizesWithTxCompletions) {
  const size_t netbuf_size = QueryNetbufSize();
  eth::Asix88179Ethernet* drv = driver();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(drv->EthernetImplStart(&proto));

  // Exhaust all 8 Bulk OUT requests.
  std::array<TxOp, eth::kWriteRequestCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    drv->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  // Queue 17 pending 1500B ops: completing one Bulk OUT request will pack ops 0..15 (leaving op 16
  // in pending_netbuf_queue_) and block inside op 0's completion callback so
  // tx_completions_in_progress_ == 1 when EthernetImplStop() runs.
  struct BlockingTxState {
    libsync::Completion entered;
    libsync::Completion allow_exit;
    std::atomic<bool> exited{false};
    std::optional<zx_status_t> status;
  } blocking_state;

  constexpr size_t kTotalPending = 17;
  std::array<TxOp, kTotalPending> pending_ops;
  drv->EthernetImplQueueTx(
      0, pending_ops[0].Init(netbuf_size, MakePayload(eth::kMtu, 0x00)),
      [](void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
        auto* state = static_cast<BlockingTxState*>(cookie);
        state->status = status;
        state->entered.Signal();
        state->allow_exit.Wait();
        state->exited.store(true, std::memory_order_release);
      },
      &blocking_state);
  for (size_t i = 1; i < kTotalPending; ++i) {
    drv->EthernetImplQueueTx(
        0, pending_ops[i].Init(netbuf_size, MakePayload(eth::kMtu, static_cast<uint8_t>(i))),
        TxOp::Callback, &pending_ops[i]);
    EXPECT_FALSE(pending_ops[i].status.has_value());
  }

  auto first_req = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(first_req.has_value());

  std::thread tx_thread([&]() {
    usb_request_complete(first_req->req, ZX_OK, first_req->req->header.length, &first_req->cb);
  });
  std::thread stop_thread;
  libsync::Completion stop_done;

  auto cleanup = fit::defer([&]() {
    blocking_state.allow_exit.Signal();
    if (tx_thread.joinable()) {
      tx_thread.join();
    }
    if (stop_thread.joinable()) {
      stop_thread.join();
    }
  });

  // Wait until WriteComplete is actively invoking op 0's callback (tx_completions_in_progress_ >
  // 0).
  blocking_state.entered.Wait();

  stop_thread = std::thread([drv, &stop_done]() {
    drv->EthernetImplStop();
    stop_done.Signal();
  });

  // Wait deterministically until EthernetImplStop() has cleared ifc_ (proving stop_thread is
  // inside EthernetImplStop() and heading into tx_completions_done_.Wait(&lock_)).
  MockEthernetIfc probe_ifc;
  const ethernet_ifc_protocol_t probe_proto = probe_ifc.proto();
  zx_status_t probe_status = ZX_ERR_ALREADY_BOUND;
  while ((probe_status = drv->EthernetImplStart(&probe_proto)) == ZX_ERR_ALREADY_BOUND) {
    std::this_thread::yield();
  }
  ASSERT_OK(probe_status);

  // While op 0's TX completion is still in progress, EthernetImplStop() must stay blocked and
  // must not yet have completed pending op 16.
  EXPECT_FALSE(stop_done.signaled());
  EXPECT_FALSE(blocking_state.exited.load(std::memory_order_acquire));
  EXPECT_FALSE(pending_ops[16].status.has_value());

  // Release the in-progress TX completion callback; EthernetImplStop() must now unblock and drain
  // op 16 with ZX_ERR_UNAVAILABLE.
  blocking_state.allow_exit.Signal();
  stop_done.Wait();
  tx_thread.join();
  stop_thread.join();
  cleanup.cancel();

  EXPECT_TRUE(blocking_state.exited.load(std::memory_order_acquire));
  ASSERT_TRUE(blocking_state.status.has_value());
  EXPECT_OK(blocking_state.status.value());
  for (size_t i = 1; i < 16; ++i) {
    ASSERT_TRUE(pending_ops[i].status.has_value()) << "op " << i;
    EXPECT_OK(pending_ops[i].status.value());
  }
  ASSERT_TRUE(pending_ops[16].status.has_value());
  EXPECT_STATUS(pending_ops[16].status.value(), ZX_ERR_UNAVAILABLE);

  // Clear the probe interface before teardown.
  drv->EthernetImplStop();
}

TEST_F(Asix88179DriverTest, TxReentrantFromEthernetIfcRecvDoesNotDeadlock) {
  const size_t netbuf_size = QueryNetbufSize();

  const std::vector<uint8_t> rx_payload = MakePayload(42, 0x22);
  const std::vector<uint8_t> reply_payload = MakePayload(50, 0x77);
  TxOp reply_op;

  MockEthernetIfc ifc;
  ifc.on_recv = [&](const uint8_t* data, size_t size) {
    driver()->EthernetImplQueueTx(0, reply_op.Init(netbuf_size, reply_payload), TxOp::Callback,
                                  &reply_op);
  };
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(BuildAx88179RxBurst({{.payload = rx_payload}})));

  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], rx_payload);
  ASSERT_TRUE(reply_op.status.has_value());
  EXPECT_OK(reply_op.status.value());

  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
  auto tx_req = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(tx_req.has_value());
  ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req->req, {reply_payload}));
  usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
}

// ============================================================================
// 6. Endpoint Error Recovery, Terminal Statuses & Async Stop
// ============================================================================

TEST_F(Asix88179DriverTest, EndpointStallAndInvalidErrorRecoveryAndDelayCaps) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // 1. Interrupt IN: ZX_ERR_IO_REFUSED and ZX_ERR_IO_INVALID reset interrupt endpoint and re-queue.
  for (zx_status_t err : {ZX_ERR_IO_REFUSED, ZX_ERR_IO_INVALID}) {
    SCOPED_TRACE(zx_status_get_string(err));
    const size_t resets_before = ResetEndpointCount(kTestIntrEpAddr);
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    usb_request_complete(intr_req->req, err, 0, &intr_req->cb);
    driver_test().runtime().RunUntilIdle();

    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), resets_before + 1);
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);
    EXPECT_EQ(ifc.status_history.size(), 1u);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  }

  // Bring link online to test Bulk IN error recovery.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  EXPECT_EQ(driver()->rx_endpoint_delay(), eth::kEthernetInitialReceiveDelay);

  // 2. Bulk IN: ZX_ERR_IO_REFUSED resets endpoint without changing rx_endpoint_delay.
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_REFUSED, 0, &rx_req->cb);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u);
    EXPECT_EQ(driver()->rx_endpoint_delay(), eth::kEthernetInitialReceiveDelay);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }

  // Bulk IN: ZX_ERR_IO_INVALID resets endpoint and increments rx_endpoint_delay up to cap.
  constexpr size_t kInvalidIterations = 12;
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_INVALID, 0, &rx_req->cb);
    const uint64_t expected_delay =
        std::min<uint64_t>(eth::kEthernetInitialReceiveDelay + i * eth::kEthernetReceiveDelay,
                           eth::kEthernetMaxReceiveDelay);
    EXPECT_EQ(driver()->rx_endpoint_delay(), expected_delay);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u + i);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  }
  EXPECT_EQ(driver()->rx_endpoint_delay(), eth::kEthernetMaxReceiveDelay);

  // 3. Bulk OUT: initial delay is kEthernetInitialTransmitDelay (15); ZX_ERR_IO_REFUSED resets
  //    endpoint without changing delay.
  EXPECT_EQ(driver()->tx_endpoint_delay(), eth::kEthernetInitialTransmitDelay);
  auto queue_single_tx = [&](uint8_t seed) {
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, MakePayload(32, seed)), TxOp::Callback,
                                  &op);
    ASSERT_TRUE(op.status.has_value());
    ASSERT_OK(op.status.value());
  };

  ASSERT_NO_FATAL_FAILURE(queue_single_tx(0x01));
  {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_REFUSED, 0, &tx_req->cb);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u);
    EXPECT_EQ(driver()->tx_endpoint_delay(), eth::kEthernetInitialTransmitDelay);
  }

  // Bulk OUT: ZX_ERR_IO_INVALID resets endpoint and increments tx_endpoint_delay up to cap.
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    ASSERT_NO_FATAL_FAILURE(queue_single_tx(static_cast<uint8_t>(i)));
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_INVALID, 0, &tx_req->cb);
    const uint64_t expected_delay =
        std::min<uint64_t>(eth::kEthernetInitialTransmitDelay + i * eth::kEthernetTransmitDelay,
                           eth::kEthernetMaxTransmitDelay);
    EXPECT_EQ(driver()->tx_endpoint_delay(), expected_delay);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u + i);
  }
  EXPECT_EQ(driver()->tx_endpoint_delay(), eth::kEthernetMaxTransmitDelay);
}

TEST_F(Asix88179DriverTest, TerminalStatusesParkBulkInAndBulkOutRequestsWithoutRequeueOrReset) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  constexpr std::array<zx_status_t, 6> kTerminalStatuses = {
      ZX_ERR_IO_NOT_PRESENT, ZX_ERR_CANCELED,     ZX_ERR_PEER_CLOSED,
      ZX_ERR_BAD_STATE,      ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED,
  };

  // Bulk IN: all terminal/permanent statuses park requests without re-queueing or resetting.
  for (size_t i = 0; i < kTerminalStatuses.size(); ++i) {
    SCOPED_TRACE(zx_status_get_string(kTerminalStatuses[i]));
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, kTerminalStatuses[i], 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount - 1 - i);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 0u);
  }

  // Bulk IN: ResetEndpoint returning terminal status parks the request instead of re-queueing.
  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_reset_endpoint_status(ZX_ERR_IO_NOT_PRESENT);
  });
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_REFUSED, 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr),
              eth::kReadRequestCount - kTerminalStatuses.size() - 1);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u);
  }
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_reset_endpoint_status(ZX_OK); });

  // Bulk OUT: exhaust all 8 requests + 1 pending netbuf; terminal/permanent statuses park requests
  // without reusing them for pending_netbuf_queue_ or resetting endpoint.
  std::array<TxOp, eth::kWriteRequestCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  TxOp pending_op;
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(48, 0x99)),
                                TxOp::Callback, &pending_op);
  EXPECT_FALSE(pending_op.status.has_value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  for (size_t i = 0; i < kTerminalStatuses.size(); ++i) {
    SCOPED_TRACE(zx_status_get_string(kTerminalStatuses[i]));
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, kTerminalStatuses[i], 0, &tx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount - 1 - i);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 0u);
    EXPECT_FALSE(pending_op.status.has_value());
  }

  // Bulk OUT: ResetEndpoint returning terminal status parks the request without draining pending.
  driver_test().RunInEnvironmentTypeContext([](Asix88179TestEnvironment& env) {
    env.usb_device().set_reset_endpoint_status(ZX_ERR_IO_NOT_PRESENT);
  });
  {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_REFUSED, 0, &tx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr),
              eth::kWriteRequestCount - kTerminalStatuses.size() - 1);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u);
    EXPECT_FALSE(pending_op.status.has_value());
  }
  driver_test().RunInEnvironmentTypeContext(
      [](Asix88179TestEnvironment& env) { env.usb_device().set_reset_endpoint_status(ZX_OK); });

  // Drain pending op cleanly.
  driver()->EthernetImplStop();
  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_STATUS(pending_op.status.value(), ZX_ERR_UNAVAILABLE);
}

TEST_F(Asix88179DriverTest, TerminalStatusOnAllBulkOutRequestsFailsPendingNetbufs) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  std::array<TxOp, eth::kWriteRequestCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount);

  TxOp pending_op;
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(48, 0xAA)),
                                TxOp::Callback, &pending_op);
  EXPECT_FALSE(pending_op.status.has_value());

  for (size_t i = 0; i + 1 < eth::kWriteRequestCount; ++i) {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_NOT_PRESENT, 0, &tx_req->cb);
    EXPECT_FALSE(pending_op.status.has_value());
  }

  // Completing the last in-flight Bulk OUT request with a terminal error must fail queued netbufs.
  auto last_tx_req = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(last_tx_req.has_value());
  usb_request_complete(last_tx_req->req, ZX_ERR_IO_NOT_PRESENT, 0, &last_tx_req->cb);
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_STATUS(pending_op.status.value(), ZX_ERR_UNAVAILABLE);
}

TEST_F(Asix88179DriverTest, EthernetImplStopReturnsBufferedCoalescedRequestsToPool) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // Coalesce a frame with ETHERNET_TX_OPT_MORE so it sits in pending_usb_transmit_queue_.
  TxOp stale_op;
  driver()->EthernetImplQueueTx(ETHERNET_TX_OPT_MORE,
                                stale_op.Init(netbuf_size, MakePayload(40, 0x11)), TxOp::Callback,
                                &stale_op);
  ASSERT_TRUE(stale_op.status.has_value());
  EXPECT_OK(stale_op.status.value());
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

  // EthernetImplStop must return the buffered write request without transmitting stale frames.
  driver()->EthernetImplStop();
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

  // Re-starting and transmitting a fresh frame must contain only the new frame, and all
  // kWriteRequestCount pool requests remain available.
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  const std::vector<uint8_t> fresh_payload = MakePayload(44, 0x22);
  TxOp fresh_op;
  driver()->EthernetImplQueueTx(0, fresh_op.Init(netbuf_size, fresh_payload), TxOp::Callback,
                                &fresh_op);
  ASSERT_TRUE(fresh_op.status.has_value());
  EXPECT_OK(fresh_op.status.value());

  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
  auto tx_req = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(tx_req.has_value());
  ASSERT_NO_FATAL_FAILURE(VerifyAsix88179TxRequest(tx_req->req, {fresh_payload}));
  usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
}

TEST_F(Asix88179DriverTest, InterruptTerminalErrorNotifiesOfflineWhenOnline) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);

  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);

  auto intr_req = PopRequest(kTestIntrEpAddr);
  ASSERT_TRUE(intr_req.has_value());
  usb_request_complete(intr_req->req, ZX_ERR_IO_NOT_PRESENT, 0, &intr_req->cb);
  driver_test().runtime().RunUntilIdle();

  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), 0u);
  ASSERT_EQ(ifc.status_history.size(), 3u);
  EXPECT_EQ(ifc.status_history.back(), 0u);
}

TEST(Asix88179TerminalTest, TerminalStatusesParkInterruptRequestWithoutRequeueOrReset) {
  constexpr std::array<zx_status_t, 6> kTerminalStatuses = {
      ZX_ERR_IO_NOT_PRESENT, ZX_ERR_CANCELED,     ZX_ERR_PEER_CLOSED,
      ZX_ERR_BAD_STATE,      ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED,
  };

  for (zx_status_t status : kTerminalStatuses) {
    SCOPED_TRACE(zx_status_get_string(status));
    fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

    std::optional<QueuedUsbRequest> intr_req;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      intr_req = env.usb_device().PopRequest(kTestIntrEpAddr);
    });
    ASSERT_TRUE(intr_req.has_value());

    usb_request_complete(intr_req->req, status, 0, &intr_req->cb);
    driver_test.runtime().RunUntilIdle();

    size_t intr_queued = 0;
    size_t intr_resets = 0;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      intr_queued = env.usb_device().QueuedCount(kTestIntrEpAddr);
      intr_resets = env.usb_device().ResetEndpointCount(kTestIntrEpAddr);
    });
    EXPECT_EQ(intr_queued, 0u);
    EXPECT_EQ(intr_resets, 0u);

    stop_driver.cancel();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }

  // Interrupt IN: ResetEndpoint returning terminal status parks the request without re-queueing.
  {
    fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

    std::optional<QueuedUsbRequest> intr_req;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_reset_endpoint_status(ZX_ERR_IO_NOT_PRESENT);
      intr_req = env.usb_device().PopRequest(kTestIntrEpAddr);
    });
    ASSERT_TRUE(intr_req.has_value());

    usb_request_complete(intr_req->req, ZX_ERR_IO_REFUSED, 0, &intr_req->cb);
    driver_test.runtime().RunUntilIdle();

    size_t intr_queued = 0;
    size_t intr_resets = 0;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      intr_queued = env.usb_device().QueuedCount(kTestIntrEpAddr);
      intr_resets = env.usb_device().ResetEndpointCount(kTestIntrEpAddr);
    });
    EXPECT_EQ(intr_queued, 0u);
    EXPECT_EQ(intr_resets, 1u);

    stop_driver.cancel();
    ASSERT_OK(driver_test.StopDriver().status_value());
  }
}

TEST_F(Asix88179DriverTest, StopCancelsAllEndpointsDefersUntilDrainedAndDropsPendingTx) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

  // Put 7 Bulk OUT requests in flight, fill the 8th request in pending_usb_transmit_queue_ via
  // ETHERNET_TX_OPT_MORE (16 x 1500B), and push 2 ops into pending_netbuf_queue_.
  constexpr size_t kInFlightBulkOut = eth::kWriteRequestCount - 1;
  std::array<TxOp, kInFlightBulkOut> in_flight_ops;
  for (size_t i = 0; i < kInFlightBulkOut; ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(64, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), kInFlightBulkOut);

  std::array<TxOp, 16> buffered_ops;
  for (size_t i = 0; i < buffered_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        ETHERNET_TX_OPT_MORE,
        buffered_ops[i].Init(netbuf_size, MakePayload(eth::kMtu, static_cast<uint8_t>(0x40 + i))),
        TxOp::Callback, &buffered_ops[i]);
    ASSERT_TRUE(buffered_ops[i].status.has_value());
    EXPECT_OK(buffered_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), kInFlightBulkOut);

  TxOp pending_op1;
  TxOp pending_op2;
  driver()->EthernetImplQueueTx(0, pending_op1.Init(netbuf_size, MakePayload(eth::kMtu, 0xC1)),
                                TxOp::Callback, &pending_op1);
  driver()->EthernetImplQueueTx(0, pending_op2.Init(netbuf_size, MakePayload(44, 0xC2)),
                                TxOp::Callback, &pending_op2);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  constexpr size_t kExpectedInFlight =
      eth::kInterruptRequestCount + eth::kReadRequestCount + kInFlightBulkOut;
  ASSERT_EQ(QueuedCount(kTestIntrEpAddr), eth::kInterruptRequestCount);
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), kInFlightBulkOut);

  // Defer USB cancel completions so Stop() observes all 16 requests still in flight across
  // Interrupt IN, Bulk IN, and Bulk OUT and must hold StopCompleter until every one drains.
  SetDeferCancelCompletions(true);
  auto cleanup_hooks = fit::defer([&] {
    SetOnCancelAll(nullptr);
    SetDeferCancelCompletions(false);
  });

  bool task1_ran = false;
  bool final_request_completing = false;
  size_t deferred_count_at_task1 = 0;
  size_t deferred_count_at_task2 = 0;

  SetOnCancelAll([&](uint8_t ep_addr) {
    if (ep_addr != kTestBulkOutEpAddr) {
      return;
    }
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    ASSERT_OK(async::PostTask(dispatcher, [&, dispatcher]() {
      task1_ran = true;
      std::vector<QueuedUsbRequest> batch;
      driver_test().RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
        deferred_count_at_task1 = env.usb_device().DeferredCanceledCount();
        while (env.usb_device().DeferredCanceledCount() > 1) {
          auto item = env.usb_device().PopDeferredCanceledRequest();
          if (item.has_value()) {
            batch.push_back(*item);
          }
        }
      });
      for (auto& item : batch) {
        usb_request_complete(item.req, ZX_ERR_CANCELED, 0, &item.cb);
      }

      ASSERT_OK(async::PostTask(dispatcher, [&]() {
        std::optional<QueuedUsbRequest> last_item;
        driver_test().RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
          deferred_count_at_task2 = env.usb_device().DeferredCanceledCount();
          last_item = env.usb_device().PopDeferredCanceledRequest();
        });
        final_request_completing = true;
        if (last_item.has_value()) {
          usb_request_complete(last_item->req, ZX_ERR_CANCELED, 0, &last_item->cb);
        }
      }));
    }));
  });

  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;
  cleanup_hooks.call();

  EXPECT_TRUE(task1_ran);
  EXPECT_EQ(deferred_count_at_task1, kExpectedInFlight);
  EXPECT_TRUE(final_request_completing);
  EXPECT_EQ(deferred_count_at_task2, 1u);

  // Stop() must drop pending_netbuf_queue_ without invoking client callbacks.
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  EXPECT_EQ(CancelAllCount(kTestIntrEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkInEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkOutEpAddr), 1u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Asix88179DriverTest, StopWaitsForInFlightReadCallbackToFinish) {
  struct BlockingRecvState {
    libsync::Completion entered;
    libsync::Completion allow_exit;
    std::atomic<bool> exited{false};
  } recv_state;

  ethernet_ifc_protocol_ops_t ifc_ops = {
      .status = [](void* ctx, uint32_t status) {},
      .recv = [](void* ctx, const uint8_t* data_buffer, size_t data_size, uint32_t flags) {
        auto* state = static_cast<BlockingRecvState*>(ctx);
        state->entered.Signal();
        state->allow_exit.Wait();
        state->exited.store(true, std::memory_order_release);
      },
  };
  ethernet_ifc_protocol_t ifc = {.ops = &ifc_ops, .ctx = &recv_state};
  ASSERT_OK(driver()->EthernetImplStart(&ifc));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  auto rx_req = PopRequest(kTestBulkInEpAddr);
  ASSERT_TRUE(rx_req.has_value());
  const std::vector<uint8_t> bulk_in = BuildAx88179RxBurst({{.payload = MakePayload(16, 0x5A)}});
  ASSERT_EQ(usb_request_copy_to(rx_req->req, bulk_in.data(), bulk_in.size(), 0),
            static_cast<ssize_t>(bulk_in.size()));

  std::thread rx_thread(
      [&]() { usb_request_complete(rx_req->req, ZX_OK, bulk_in.size(), &rx_req->cb); });
  auto join_rx_thread = fit::defer([&]() {
    SetOnCancelAll(nullptr);
    recv_state.allow_exit.Signal();
    if (rx_thread.joinable()) {
      rx_thread.join();
    }
  });

  recv_state.entered.Wait();

  bool posted_allow_exit = false;
  SetOnCancelAll([&](uint8_t ep_addr) {
    if (ep_addr == kTestBulkOutEpAddr) {
      ASSERT_OK(async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(), [&]() {
        posted_allow_exit = true;
        recv_state.allow_exit.Signal();
      }));
    }
  });

  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;
  SetOnCancelAll(nullptr);

  EXPECT_TRUE(posted_allow_exit);
  EXPECT_TRUE(recv_state.exited.load(std::memory_order_acquire));
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  rx_thread.join();
  join_rx_thread.cancel();
}

TEST(Asix88179StopTest, StopHandlesCancelAllReturningTerminalStatuses) {
  for (zx_status_t cancel_status : {ZX_ERR_IO_NOT_PRESENT, ZX_ERR_BAD_STATE}) {
    SCOPED_TRACE(zx_status_get_string(cancel_status));
    fdf_testing::ForegroundDriverTest<Asix88179FixtureConfig> driver_test;
    ASSERT_OK(driver_test.StartDriver().status_value());
    auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      env.usb_device().set_cancel_all_status(cancel_status);
    });

    stop_driver.cancel();
    ASSERT_OK(driver_test.StopDriver().status_value());

    size_t intr_cancels = 0;
    size_t bulk_in_cancels = 0;
    size_t bulk_out_cancels = 0;
    driver_test.RunInEnvironmentTypeContext([&](Asix88179TestEnvironment& env) {
      intr_cancels = env.usb_device().CancelAllCount(kTestIntrEpAddr);
      bulk_in_cancels = env.usb_device().CancelAllCount(kTestBulkInEpAddr);
      bulk_out_cancels = env.usb_device().CancelAllCount(kTestBulkOutEpAddr);
    });
    EXPECT_EQ(intr_cancels, 1u);
    EXPECT_EQ(bulk_in_cancels, 1u);
    EXPECT_EQ(bulk_out_cancels, 1u);
  }
}

TEST_F(Asix88179DriverTest, InlineSynchronousCompletionInUsbRequestQueueDoesNotDeadlock) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  auto stop_eth = fit::defer([&] { driver()->EthernetImplStop(); });
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount);

  // 1. Inline completion during ReadComplete re-queueing a Bulk IN request.
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    SetInlineCompletionStatus(ZX_ERR_IO_NOT_PRESENT);
    usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
    SetInlineCompletionStatus(std::nullopt);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), eth::kReadRequestCount - 1);
  }

  // 2. Inline completion during direct EthernetImplQueueTx.
  {
    SetInlineCompletionStatus(ZX_OK);
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, MakePayload(32, 0x05)), TxOp::Callback,
                                  &op);
    SetInlineCompletionStatus(std::nullopt);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_OK(op.status.value());
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  // 3. Inline completion during WriteComplete draining pending_netbuf_queue_.
  {
    std::array<TxOp, eth::kWriteRequestCount> fill_ops;
    for (size_t i = 0; i < fill_ops.size(); ++i) {
      driver()->EthernetImplQueueTx(
          0, fill_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))),
          TxOp::Callback, &fill_ops[i]);
      ASSERT_TRUE(fill_ops[i].status.has_value());
      EXPECT_OK(fill_ops[i].status.value());
    }
    TxOp pending_op;
    driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(32, 0xAA)),
                                  TxOp::Callback, &pending_op);
    EXPECT_FALSE(pending_op.status.has_value());

    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    SetInlineCompletionStatus(ZX_OK);
    usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
    SetInlineCompletionStatus(std::nullopt);

    ASSERT_TRUE(pending_op.status.has_value());
    EXPECT_OK(pending_op.status.value());
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), eth::kWriteRequestCount - 1);
  }

  // 4. Inline completion during InterruptComplete queueing Bulk IN reads and re-queueing intr.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
  while (auto rx_req = PopRequest(kTestBulkInEpAddr)) {
    usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
  }
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    std::array<uint8_t, eth::kInterruptRequestSize> online_status = {};
    online_status[2] = 0x01;
    ASSERT_EQ(usb_request_copy_to(intr_req->req, online_status.data(), online_status.size(), 0),
              static_cast<ssize_t>(online_status.size()));

    SetInlineCompletionStatus(ZX_ERR_IO_NOT_PRESENT);
    usb_request_complete(intr_req->req, ZX_OK, online_status.size(), &intr_req->cb);
    SetInlineCompletionStatus(std::nullopt);

    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), 0u);
  }
}

TEST_F(Asix88179DriverTest, StartQueueTxAndSetParamAfterStopReturnPeerClosed) {
  const size_t netbuf_size = QueryNetbufSize();

  ASSERT_OK(driver_test().StopDriver().status_value());
  driver_started_ = false;

  const size_t control_transfers_before = ControlTransferCount();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  EXPECT_STATUS(driver()->EthernetImplStart(&proto), ZX_ERR_PEER_CLOSED);

  TxOp op;
  driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, MakePayload(64, 0x01)), TxOp::Callback,
                                &op);
  ASSERT_TRUE(op.status.has_value());
  EXPECT_STATUS(op.status.value(), ZX_ERR_PEER_CLOSED);
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);

  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_PEER_CLOSED);
  EXPECT_STATUS(driver()->EthernetImplSetParam(0xFFFFu, 0, nullptr, 0), ZX_ERR_PEER_CLOSED);
  EXPECT_EQ(ControlTransferCount(), control_transfers_before);
}

}  // namespace
