// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/asix-88772b/asix-88772b.h"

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
#include <lib/zircon-internal/thread_annotations.h>
#include <lib/zx/process.h>
#include <zircon/errors.h>
#include <zircon/status.h>
#include <zircon/types.h>

#include <algorithm>
#include <array>
#include <atomic>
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

#include "src/lib/testing/predicates/status.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;

constexpr uint8_t kTestIntrEpAddr = fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x01;
constexpr uint8_t kTestBulkInEpAddr =
    fidl::ToUnderlying(fdescriptor::EndpointDirection::kIn) | 0x02;
constexpr uint8_t kTestBulkOutEpAddr =
    fidl::ToUnderlying(fdescriptor::EndpointDirection::kOut) | 0x03;

constexpr std::array<uint8_t, ETH_MAC_SIZE> kTestMacAddr = {0x02, 0x11, 0x22, 0x33, 0x44, 0x55};
constexpr uint8_t kEmbeddedPhyId = 0x10;
constexpr uint8_t kExternalPhyId = 0x05;
constexpr uint16_t kDefaultPhyBmsr = 0x7809;
constexpr uint16_t kExpectedMediumMode =
    ASIX_MEDIUM_MODE_FD | ASIX_MEDIUM_MODE_AC | ASIX_MEDIUM_MODE_RFC | ASIX_MEDIUM_MODE_TFC |
    ASIX_MEDIUM_MODE_JFE | ASIX_MEDIUM_MODE_RE | ASIX_MEDIUM_MODE_PS;
constexpr uint16_t kExpectedInitialRxControl =
    ASIX_RX_CTRL_AMALL | ASIX_RX_CTRL_AB | ASIX_RX_CTRL_S0;

struct ControlTransfer {
  bool is_in = false;
  uint8_t request_type = 0;
  uint8_t request = 0;
  uint16_t value = 0;
  uint16_t index = 0;

  bool operator==(const ControlTransfer&) const = default;
};

void PrintTo(const ControlTransfer& xfer, std::ostream* os) {
  *os << (xfer.is_in ? "ControlIn(" : "ControlOut(") << "type=0x" << std::hex << std::setfill('0')
      << std::setw(2) << static_cast<unsigned>(xfer.request_type) << ", req=0x" << std::setw(2)
      << static_cast<unsigned>(xfer.request) << ", val=0x" << std::setw(4) << xfer.value
      << ", idx=0x" << std::setw(4) << xfer.index << std::dec << ")";
}

ControlTransfer MakeControlOut(uint8_t request, uint16_t value, uint16_t index = 0) {
  return ControlTransfer{
      .is_in = false,
      .request_type = kVendorDeviceOut,
      .request = request,
      .value = value,
      .index = index,
  };
}

ControlTransfer MakeControlIn(uint8_t request, uint16_t value = 0, uint16_t index = 0) {
  return ControlTransfer{
      .is_in = true,
      .request_type = kVendorDeviceIn,
      .request = request,
      .value = value,
      .index = index,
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

std::vector<uint8_t> BuildValidAsixDescriptors() {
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

std::vector<ControlTransfer> ExpectedInitTransfers(uint8_t phy_id, size_t bmsr_polls = 1) {
  const bool embedded = (phy_id & 0x1F) == 0x10;
  std::vector<ControlTransfer> expected = {
      MakeControlOut(ASIX_REQ_GPIOS, ASIX_GPIO_GPO2EN | ASIX_GPIO_GPO_2 | ASIX_GPIO_RSE),
      MakeControlIn(ASIX_REQ_PHY_ADDR),
      MakeControlOut(ASIX_REQ_SW_PHY_SELECT, embedded ? 1 : 0),
      MakeControlOut(ASIX_REQ_SW_RESET, ASIX_RESET_PRL | ASIX_RESET_IPPD),
      MakeControlOut(ASIX_REQ_SW_RESET, 0),
      MakeControlOut(ASIX_REQ_SW_RESET, embedded ? ASIX_RESET_IPRL : ASIX_RESET_PRTE),
      MakeControlOut(ASIX_REQ_RX_CONTROL_WRITE, 0),
  };
  for (size_t i = 0; i < bmsr_polls; ++i) {
    expected.push_back(MakeControlOut(ASIX_REQ_SW_SERIAL_MGMT_CTRL, 0));
    expected.push_back(MakeControlIn(ASIX_REQ_PHY_READ, phy_id, ASIX_PHY_BMSR));
    expected.push_back(MakeControlOut(ASIX_REQ_HW_SERIAL_MGMT_CTRL, 0));
  }
  expected.push_back(MakeControlOut(ASIX_REQ_MEDIUM_MODE, kExpectedMediumMode));
  expected.push_back(MakeControlOut(ASIX_REQ_IPG_WRITE, ASIX_IPG_DEFAULT | (ASIX_IPG1_DEFAULT << 8),
                                    ASIX_IPG2_DEFAULT));
  expected.push_back(MakeControlOut(ASIX_REQ_RX_CONTROL_WRITE, kExpectedInitialRxControl));
  expected.push_back(MakeControlIn(ASIX_REQ_NODE_ID_READ));
  return expected;
}

std::vector<uint8_t> MakePayload(size_t length, uint8_t seed) {
  std::vector<uint8_t> payload(length);
  for (size_t i = 0; i < length; ++i) {
    payload[i] = static_cast<uint8_t>(seed + i);
  }
  return payload;
}

void AppendAsixRxFrame(std::vector<uint8_t>& buffer, const std::vector<uint8_t>& payload,
                       bool append_odd_pad = false, uint8_t pad_byte = 0xEE) {
  const uint16_t length = static_cast<uint16_t>(payload.size());
  const uint8_t lo = static_cast<uint8_t>(length & 0xFF);
  const uint8_t hi = static_cast<uint8_t>((length >> 8) & 0xFF);
  buffer.push_back(lo);
  buffer.push_back(hi);
  buffer.push_back(static_cast<uint8_t>(lo ^ 0xFF));
  buffer.push_back(static_cast<uint8_t>(hi ^ 0xFF));
  buffer.insert(buffer.end(), payload.begin(), payload.end());
  if (append_odd_pad && (payload.size() & 1)) {
    buffer.push_back(pad_byte);
  }
}

struct QueuedUsbRequest {
  usb_request_t* req;
  usb_request_complete_callback_t cb;
};

class FakeUsbParentServer {
 public:
  FakeUsbParentServer() : descriptors_(BuildValidAsixDescriptors()) {
    usb_ops_.get_descriptors_length = UsbGetDescriptorsLength;
    usb_ops_.get_descriptors = UsbGetDescriptors;
    usb_ops_.control_in = UsbControlIn;
    usb_ops_.control_out = UsbControlOut;
    usb_ops_.get_request_size = UsbGetRequestSize;
    usb_ops_.request_queue = UsbRequestQueue;
    usb_ops_.cancel_all = UsbCancelAll;
    usb_ops_.reset_endpoint = UsbResetEndpoint;
  }

  compat::DeviceServer::BanjoConfig GetBanjoConfig() {
    compat::DeviceServer::BanjoConfig config{ZX_PROTOCOL_USB};
    config.callbacks[ZX_PROTOCOL_USB] = usb_banjo_server_.callback();
    return config;
  }

  void set_descriptors(std::vector<uint8_t> descriptors) {
    fbl::AutoLock lock(&mutex_);
    descriptors_ = std::move(descriptors);
  }

  void set_phy_addr(std::array<uint8_t, 2> phy_addr) {
    fbl::AutoLock lock(&mutex_);
    phy_addr_ = phy_addr;
  }

  void set_phy_addr_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    phy_addr_read_len_ = len;
  }

  void set_bmsr_responses(std::deque<uint16_t> responses) {
    fbl::AutoLock lock(&mutex_);
    bmsr_responses_ = std::move(responses);
  }

  void set_default_bmsr(uint16_t bmsr) {
    fbl::AutoLock lock(&mutex_);
    default_bmsr_ = bmsr;
  }

  void set_phy_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    phy_read_len_ = len;
  }

  void set_mac_addr(std::array<uint8_t, ETH_MAC_SIZE> mac_addr) {
    fbl::AutoLock lock(&mutex_);
    mac_addr_ = mac_addr;
  }

  void set_node_id_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    node_id_read_len_ = len;
  }

  void set_rx_control_read_len(std::optional<size_t> len) {
    fbl::AutoLock lock(&mutex_);
    rx_control_read_len_ = len;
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

  void set_defer_cancel_completions(bool defer) {
    fbl::AutoLock lock(&mutex_);
    defer_cancel_completions_ = defer;
  }

  void set_on_cancel_all(std::function<void(uint8_t)> cb) {
    fbl::AutoLock lock(&mutex_);
    on_cancel_all_ = std::move(cb);
  }

  void set_on_control_in(std::function<void(uint8_t)> cb) {
    fbl::AutoLock lock(&mutex_);
    on_control_in_ = std::move(cb);
  }

  void set_on_request_queue(std::function<void(uint8_t)> cb) {
    fbl::AutoLock lock(&mutex_);
    on_request_queue_ = std::move(cb);
  }

  std::vector<ControlTransfer> control_transfers() const {
    fbl::AutoLock lock(&mutex_);
    return control_transfers_;
  }

  size_t ControlTransferCount() const {
    fbl::AutoLock lock(&mutex_);
    return control_transfers_.size();
  }

  uint16_t rx_control_reg() const {
    fbl::AutoLock lock(&mutex_);
    return rx_control_reg_;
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

  static size_t UsbGetDescriptorsLength(void* ctx) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    return self->descriptors_.size();
  }

  static void UsbGetDescriptors(void* ctx, uint8_t* out_descs_buffer, size_t descs_size,
                                size_t* out_descs_actual) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    const size_t len = std::min(descs_size, self->descriptors_.size());
    if (len > 0) {
      memcpy(out_descs_buffer, self->descriptors_.data(), len);
    }
    *out_descs_actual = len;
  }

  static zx_status_t UsbControlIn(void* ctx, uint8_t request_type, uint8_t request, uint16_t value,
                                  uint16_t index, int64_t timeout, uint8_t* out_read_buffer,
                                  size_t read_size, size_t* out_read_actual) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    std::function<void(uint8_t)> on_control_in;
    zx_status_t status = ZX_ERR_NOT_SUPPORTED;
    {
      fbl::AutoLock lock(&self->mutex_);
      on_control_in = self->on_control_in_;
      self->control_transfers_.push_back(ControlTransfer{
          .is_in = true,
          .request_type = request_type,
          .request = request,
          .value = value,
          .index = index,
      });
      if (self->control_in_status_ != ZX_OK) {
        status = self->control_in_status_;
      } else {
        switch (request) {
          case ASIX_REQ_PHY_ADDR: {
            const size_t target_len = self->phy_addr_read_len_.value_or(self->phy_addr_.size());
            const size_t len = std::min({read_size, self->phy_addr_.size(), target_len});
            memcpy(out_read_buffer, self->phy_addr_.data(), len);
            *out_read_actual = len;
            status = ZX_OK;
            break;
          }
          case ASIX_REQ_PHY_READ: {
            uint16_t bmsr = self->default_bmsr_;
            if (!self->bmsr_responses_.empty()) {
              bmsr = self->bmsr_responses_.front();
              self->bmsr_responses_.pop_front();
            }
            const size_t target_len = self->phy_read_len_.value_or(sizeof(bmsr));
            const size_t len = std::min({read_size, sizeof(bmsr), target_len});
            memcpy(out_read_buffer, &bmsr, len);
            *out_read_actual = len;
            status = ZX_OK;
            break;
          }
          case ASIX_REQ_NODE_ID_READ: {
            const size_t target_len = self->node_id_read_len_.value_or(self->mac_addr_.size());
            const size_t len = std::min({read_size, self->mac_addr_.size(), target_len});
            memcpy(out_read_buffer, self->mac_addr_.data(), len);
            *out_read_actual = len;
            status = ZX_OK;
            break;
          }
          case ASIX_REQ_RX_CONTROL_READ: {
            const size_t target_len =
                self->rx_control_read_len_.value_or(sizeof(self->rx_control_reg_));
            const size_t len = std::min({read_size, sizeof(self->rx_control_reg_), target_len});
            memcpy(out_read_buffer, &self->rx_control_reg_, len);
            *out_read_actual = len;
            status = ZX_OK;
            break;
          }
          default:
            status = ZX_ERR_NOT_SUPPORTED;
            break;
        }
      }
    }
    if (on_control_in) {
      on_control_in(request);
    }
    return status;
  }

  static zx_status_t UsbControlOut(void* ctx, uint8_t request_type, uint8_t request, uint16_t value,
                                   uint16_t index, int64_t timeout, const uint8_t* write_buffer,
                                   size_t write_size) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    self->control_transfers_.push_back(ControlTransfer{
        .is_in = false,
        .request_type = request_type,
        .request = request,
        .value = value,
        .index = index,
    });
    if (self->control_out_status_ != ZX_OK) {
      return self->control_out_status_;
    }
    if (request == ASIX_REQ_RX_CONTROL_WRITE) {
      self->rx_control_reg_ = value;
    }
    return ZX_OK;
  }

  static size_t UsbGetRequestSize(void* ctx) { return sizeof(usb_request_t); }

  static void UsbRequestQueue(void* ctx, usb_request_t* usb_request,
                              const usb_request_complete_callback_t* complete_cb) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    std::optional<zx_status_t> inline_status;
    std::function<void(uint8_t)> on_request_queue;
    {
      fbl::AutoLock lock(&self->mutex_);
      inline_status = self->inline_completion_status_;
      on_request_queue = self->on_request_queue_;
      if (!inline_status.has_value()) {
        self->QueueForLocked(usb_request->header.ep_address).push_back({usb_request, *complete_cb});
      }
    }
    if (!inline_status.has_value()) {
      if (on_request_queue) {
        on_request_queue(usb_request->header.ep_address);
      }
      return;
    }
    usb_request_complete(usb_request, *inline_status, 0, complete_cb);
  }

  static zx_status_t UsbCancelAll(void* ctx, uint8_t ep_address) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    std::deque<QueuedUsbRequest> to_cancel;
    std::function<void(uint8_t)> on_cancel_all;
    {
      fbl::AutoLock lock(&self->mutex_);
      if (ep_address == kTestIntrEpAddr) {
        self->intr_cancel_count_++;
      } else if (ep_address == kTestBulkInEpAddr) {
        self->bulk_in_cancel_count_++;
      } else if (ep_address == kTestBulkOutEpAddr) {
        self->bulk_out_cancel_count_++;
      }
      auto& queue = self->QueueForLocked(ep_address);
      if (self->defer_cancel_completions_) {
        while (!queue.empty()) {
          self->deferred_canceled_requests_.push_back(queue.front());
          queue.pop_front();
        }
      } else {
        to_cancel = std::move(queue);
      }
      on_cancel_all = self->on_cancel_all_;
    }
    for (auto& item : to_cancel) {
      usb_request_complete(item.req, ZX_ERR_CANCELED, 0, &item.cb);
    }
    if (on_cancel_all) {
      on_cancel_all(ep_address);
    }
    return ZX_OK;
  }

  static zx_status_t UsbResetEndpoint(void* ctx, uint8_t ep_address) {
    auto* self = static_cast<FakeUsbParentServer*>(ctx);
    fbl::AutoLock lock(&self->mutex_);
    if (ep_address == kTestIntrEpAddr) {
      self->intr_reset_count_++;
    } else if (ep_address == kTestBulkInEpAddr) {
      self->bulk_in_reset_count_++;
    } else if (ep_address == kTestBulkOutEpAddr) {
      self->bulk_out_reset_count_++;
    }
    return ZX_OK;
  }

  mutable fbl::Mutex mutex_;
  std::vector<uint8_t> descriptors_ __TA_GUARDED(mutex_);
  std::vector<ControlTransfer> control_transfers_ __TA_GUARDED(mutex_);
  std::array<uint8_t, 2> phy_addr_ __TA_GUARDED(mutex_) = {0x00, kEmbeddedPhyId};
  std::optional<size_t> phy_addr_read_len_ __TA_GUARDED(mutex_);
  std::deque<uint16_t> bmsr_responses_ __TA_GUARDED(mutex_);
  uint16_t default_bmsr_ __TA_GUARDED(mutex_) = kDefaultPhyBmsr;
  std::optional<size_t> phy_read_len_ __TA_GUARDED(mutex_);
  std::array<uint8_t, ETH_MAC_SIZE> mac_addr_ __TA_GUARDED(mutex_) = kTestMacAddr;
  std::optional<size_t> node_id_read_len_ __TA_GUARDED(mutex_);
  uint16_t rx_control_reg_ __TA_GUARDED(mutex_) = 0;
  std::optional<size_t> rx_control_read_len_ __TA_GUARDED(mutex_);
  zx_status_t control_in_status_ __TA_GUARDED(mutex_) = ZX_OK;
  zx_status_t control_out_status_ __TA_GUARDED(mutex_) = ZX_OK;
  std::optional<zx_status_t> inline_completion_status_ __TA_GUARDED(mutex_);
  bool defer_cancel_completions_ __TA_GUARDED(mutex_) = false;
  std::function<void(uint8_t)> on_cancel_all_ __TA_GUARDED(mutex_);
  std::function<void(uint8_t)> on_control_in_ __TA_GUARDED(mutex_);
  std::function<void(uint8_t)> on_request_queue_ __TA_GUARDED(mutex_);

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

  usb_protocol_ops_t usb_ops_{};
  compat::BanjoServer usb_banjo_server_{ZX_PROTOCOL_USB, this, &usb_ops_};
};

class Ax88772bTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    device_server_.Initialize("default", std::nullopt, usb_server_.GetBanjoConfig());
    return zx::make_result(
        device_server_.Serve(fdf::Dispatcher::GetCurrent()->async_dispatcher(), &to_driver_vfs));
  }

  FakeUsbParentServer& usb_server() { return usb_server_; }

 private:
  // Declare usb_server_ before device_server_ so device_server_ tears down its Banjo callbacks
  // before usb_server_ is destroyed.
  FakeUsbParentServer usb_server_;
  compat::DeviceServer device_server_;
};

class Ax88772bFixtureConfig final {
 public:
  using DriverType = asix_88772b::Ax88772b;
  using EnvironmentType = Ax88772bTestEnvironment;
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
  std::vector<uint8_t> storage;
  std::vector<uint8_t> payload;
  std::optional<zx_status_t> status;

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

class Ax88772bDriverTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
  }

  void TearDown() override {
    if (driver_started_) {
      ASSERT_OK(StopDriver().status_value());
    }
  }

  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig>& driver_test() { return driver_test_; }
  asix_88772b::Ax88772b* driver() { return driver_test_.driver(); }

  size_t QueryNetbufSize() {
    ethernet_info_t info = {};
    EXPECT_OK(driver()->EthernetImplQuery(0, &info));
    EXPECT_GE(info.netbuf_size, sizeof(ethernet_netbuf_t));
    return info.netbuf_size;
  }

  size_t QueuedCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { count = env.usb_server().QueuedCount(ep_addr); });
    return count;
  }

  size_t CancelAllCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { count = env.usb_server().CancelAllCount(ep_addr); });
    return count;
  }

  size_t ResetEndpointCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      count = env.usb_server().ResetEndpointCount(ep_addr);
    });
    return count;
  }

  size_t ControlTransferCount() {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { count = env.usb_server().ControlTransferCount(); });
    return count;
  }

  uint16_t RxControlReg() {
    uint16_t reg = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { reg = env.usb_server().rx_control_reg(); });
    return reg;
  }

  std::optional<QueuedUsbRequest> PopRequest(uint8_t ep_addr) {
    std::optional<QueuedUsbRequest> req;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { req = env.usb_server().PopRequest(ep_addr); });
    return req;
  }

  void SetInlineCompletionStatus(std::optional<zx_status_t> status) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_server().set_inline_completion_status(status);
    });
  }

  void SetDeferCancelCompletions(bool defer) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_server().set_defer_cancel_completions(defer);
    });
  }

  void SetOnCancelAll(std::function<void(uint8_t)> cb) {
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { env.usb_server().set_on_cancel_all(std::move(cb)); });
  }

  void SetOnControlIn(std::function<void(uint8_t)> cb) {
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { env.usb_server().set_on_control_in(std::move(cb)); });
  }

  void SetOnRequestQueue(std::function<void(uint8_t)> cb) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_server().set_on_request_queue(std::move(cb));
    });
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendInterruptStatus(const std::array<uint8_t, asix_88772b::kIntrReqSize>& status_bytes) {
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
    std::array<uint8_t, asix_88772b::kIntrReqSize> status = {};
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

  // Reads the raw wire bytes (4-byte ASIX header + payload) from a queued bulk OUT request.
  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  static void ReadUsbRequestData(usb_request_t* req, std::vector<uint8_t>* out) {
    const size_t length = req->header.length;
    out->assign(length, 0);
    if (length > 0) {
      ASSERT_EQ(usb_request_copy_from(req, out->data(), length, 0), static_cast<ssize_t>(length));
    }
  }

  // Verifies a queued bulk OUT request carries the exact ASIX 4-byte header + expected payload.
  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  static void VerifyAsixTxRequest(usb_request_t* req,
                                  const std::vector<uint8_t>& expected_payload) {
    ASSERT_EQ(req->header.length, expected_payload.size() + asix_88772b::kEthHeaderSize);
    std::vector<uint8_t> wire_bytes;
    ASSERT_NO_FATAL_FAILURE(ReadUsbRequestData(req, &wire_bytes));
    const uint8_t lo = static_cast<uint8_t>(expected_payload.size() & 0xFF);
    const uint8_t hi = static_cast<uint8_t>((expected_payload.size() >> 8) & 0xFF);
    EXPECT_EQ(wire_bytes[0], lo);
    EXPECT_EQ(wire_bytes[1], hi);
    EXPECT_EQ(wire_bytes[2], static_cast<uint8_t>(lo ^ 0xFF));
    EXPECT_EQ(wire_bytes[3], static_cast<uint8_t>(hi ^ 0xFF));
    const std::vector<uint8_t> actual_payload(wire_bytes.begin() + asix_88772b::kEthHeaderSize,
                                              wire_bytes.end());
    EXPECT_EQ(actual_payload, expected_payload);
  }

 protected:
  zx::result<> StopDriver() {
    zx::result<> result = driver_test_.StopDriver();
    driver_started_ = false;
    return result;
  }

 private:
  bool driver_started_ = false;
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test_;
};

// ============================================================================
// 1. Startup & Hardware Init
// ============================================================================

TEST(Ax88772bStartTest, StartEmbeddedPhyInitializesHardwareAndPublishesChild) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

  std::vector<ControlTransfer> transfers;
  size_t intr_queued = 0;
  size_t bulk_in_queued = 0;
  size_t bulk_out_queued = 0;
  driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
    transfers = env.usb_server().control_transfers();
    intr_queued = env.usb_server().QueuedCount(kTestIntrEpAddr);
    bulk_in_queued = env.usb_server().QueuedCount(kTestBulkInEpAddr);
    bulk_out_queued = env.usb_server().QueuedCount(kTestBulkOutEpAddr);
  });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kEmbeddedPhyId));
  EXPECT_EQ(intr_queued, asix_88772b::kIntrReqCount);
  EXPECT_EQ(bulk_in_queued, 0u);
  EXPECT_EQ(bulk_out_queued, 0u);

  driver_test.RunInNodeContext([](fdf_testing::TestNode& root) {
    const auto it = root.children().find(std::string(asix_88772b::Ax88772b::kChildNodeName));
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

TEST(Ax88772bStartTest, StartExternalPhySelectsExternalPhyAndPrteReset) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  driver_test.RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_phy_addr({0x00, kExternalPhyId}); });

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

  std::vector<ControlTransfer> transfers;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { transfers = env.usb_server().control_transfers(); });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kExternalPhyId));

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(Ax88772bStartTest, StartMdioBmsrPollRetriesUntilNonZero) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  driver_test.RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_server().set_bmsr_responses({0x0000, 0x0000, kDefaultPhyBmsr});
  });

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

  std::vector<ControlTransfer> transfers;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { transfers = env.usb_server().control_transfers(); });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kEmbeddedPhyId, /*bmsr_polls=*/3));

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(Ax88772bStartTest, StartMdioBmsrPollTimesOutWhenAlwaysZero) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  driver_test.RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_default_bmsr(0x0000); });

  const zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_TIMED_OUT);

  size_t phy_reads = 0;
  size_t intr_queued = 0;
  driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
    for (const auto& xfer : env.usb_server().control_transfers()) {
      if (xfer.is_in && xfer.request == ASIX_REQ_PHY_READ) {
        phy_reads++;
      }
    }
    intr_queued = env.usb_server().QueuedCount(kTestIntrEpAddr);
  });
  EXPECT_EQ(phy_reads, 100u);
  EXPECT_EQ(intr_queued, 0u);

  driver_test.RunInNodeContext(
      [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
}

TEST(Ax88772bStartTest, StartRejectsShortControlReads) {
  struct ShortReadCase {
    const char* name;
    std::function<void(FakeUsbParentServer&)> configure;
  };
  const std::array<ShortReadCase, 3> cases = {{
      {
          .name = "ASIX_REQ_PHY_ADDR (1 byte)",
          .configure = [](FakeUsbParentServer& usb) { usb.set_phy_addr_read_len(1); },
      },
      {
          .name = "ASIX_REQ_PHY_READ (1 byte)",
          .configure = [](FakeUsbParentServer& usb) { usb.set_phy_read_len(1); },
      },
      {
          .name = "ASIX_REQ_NODE_ID_READ (4 bytes)",
          .configure = [](FakeUsbParentServer& usb) { usb.set_node_id_read_len(4); },
      },
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { test_case.configure(env.usb_server()); });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO);

    size_t intr_queued = 0;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      intr_queued = env.usb_server().QueuedCount(kTestIntrEpAddr);
    });
    EXPECT_EQ(intr_queued, 0u);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
  }
}

TEST(Ax88772bStartTest, StartRejectsInvalidDescriptors) {
  auto make_wrong_count_descriptors = []() {
    std::vector<uint8_t> buf;
    AppendDescriptor(buf, MakeInterfaceDescriptor(2));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkInEpAddr, fdescriptor::EndpointType::kBulk, 512));
    AppendDescriptor(
        buf, MakeEndpointDescriptor(kTestBulkOutEpAddr, fdescriptor::EndpointType::kBulk, 512));
    return buf;
  };
  auto make_missing_intr_descriptors = []() {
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
  auto make_missing_bulk_in_descriptors = []() {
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
  auto make_missing_bulk_out_descriptors = []() {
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

  struct InvalidDescriptorCase {
    const char* name;
    std::vector<uint8_t> descriptors;
  };
  const std::array<InvalidDescriptorCase, 5> cases = {{
      {.name = "no interface descriptor", .descriptors = {}},
      {.name = "wrong endpoint count (b_num_endpoints == 2)",
       .descriptors = make_wrong_count_descriptors()},
      {.name = "missing interrupt endpoint", .descriptors = make_missing_intr_descriptors()},
      {.name = "missing bulk IN endpoint", .descriptors = make_missing_bulk_in_descriptors()},
      {.name = "missing bulk OUT endpoint", .descriptors = make_missing_bulk_out_descriptors()},
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_server().set_descriptors(test_case.descriptors);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NOT_SUPPORTED);

    size_t control_count = 0;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      control_count = env.usb_server().ControlTransferCount();
    });
    EXPECT_EQ(control_count, 0u);
  }
}

// ============================================================================
// 2. EthernetImpl Control Operations
// ============================================================================

TEST_F(Ax88772bDriverTest, CompatDeviceExportsEthernetImplBanjoProtocol) {
  zx::result compat_client_end = driver_test().Connect<fuchsia_driver_compat::Service::Device>(
      asix_88772b::Ax88772b::kChildNodeName);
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
  EXPECT_EQ(info.mtu, asix_88772b::kEthMtu);
  EXPECT_EQ(std::memcmp(info.mac, kTestMacAddr.data(), kTestMacAddr.size()), 0);
}

TEST_F(Ax88772bDriverTest, EthernetImplQueryReturnsHardwareInfoAndValidatesOptions) {
  ethernet_info_t info = {};
  ASSERT_OK(driver()->EthernetImplQuery(0, &info));
  EXPECT_EQ(info.mtu, asix_88772b::kEthMtu);
  EXPECT_EQ(std::memcmp(info.mac, kTestMacAddr.data(), kTestMacAddr.size()), 0);
  EXPECT_EQ(info.netbuf_size, eth::BorrowedOperation<>::OperationSize(sizeof(ethernet_netbuf_t)));

  EXPECT_STATUS(driver()->EthernetImplQuery(1, &info), ZX_ERR_INVALID_ARGS);
}

TEST_F(Ax88772bDriverTest, EthernetImplStartStopLifecycleAndDrainsPendingTx) {
  const size_t netbuf_size = QueryNetbufSize();

  // QueueTx before EthernetImplStart must fail with ZX_ERR_BAD_STATE without transmitting.
  {
    TxOp pre_start_op;
    driver()->EthernetImplQueueTx(0, pre_start_op.Init(netbuf_size, MakePayload(32, 0x01)),
                                  TxOp::Callback, &pre_start_op);
    ASSERT_TRUE(pre_start_op.status.has_value());
    EXPECT_STATUS(pre_start_op.status.value(), ZX_ERR_BAD_STATE);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(ifc.status_history.back(), 0u);

  // Double Start must fail with ZX_ERR_BAD_STATE and emit no extra notification.
  EXPECT_STATUS(driver()->EthernetImplStart(&proto), ZX_ERR_BAD_STATE);
  EXPECT_EQ(ifc.status_history.size(), 1u);

  // Exhaust all 4 write requests and queue 2 pending TX ops behind them.
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    ethernet_netbuf_t* nb =
        in_flight_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i)));
    driver()->EthernetImplQueueTx(0, nb, TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  TxOp pending_op1;
  TxOp pending_op2;
  driver()->EthernetImplQueueTx(0, pending_op1.Init(netbuf_size, MakePayload(40, 0xA0)),
                                TxOp::Callback, &pending_op1);
  driver()->EthernetImplQueueTx(0, pending_op2.Init(netbuf_size, MakePayload(44, 0xB0)),
                                TxOp::Callback, &pending_op2);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  // Stop clears ifc and completes all pending TX ops with ZX_ERR_UNAVAILABLE.
  driver()->EthernetImplStop();
  ASSERT_TRUE(pending_op1.status.has_value());
  EXPECT_STATUS(pending_op1.status.value(), ZX_ERR_UNAVAILABLE);
  ASSERT_TRUE(pending_op2.status.has_value());
  EXPECT_STATUS(pending_op2.status.value(), ZX_ERR_UNAVAILABLE);

  // QueueTx after EthernetImplStop must fail with ZX_ERR_BAD_STATE without enqueueing.
  {
    TxOp post_stop_op;
    driver()->EthernetImplQueueTx(0, post_stop_op.Init(netbuf_size, MakePayload(32, 0x02)),
                                  TxOp::Callback, &post_stop_op);
    ASSERT_TRUE(post_stop_op.status.has_value());
    EXPECT_STATUS(post_stop_op.status.value(), ZX_ERR_BAD_STATE);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);
  }

  // Going online while stopped must not invoke the cleared ethernet_ifc.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 1u);

  // Re-starting while online succeeds and immediately notifies ETHERNET_STATUS_ONLINE.
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);

  // QueueTx succeeds again once Ethernet is restarted.
  for (size_t i = 0; i < asix_88772b::kWriteReqCount; ++i) {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
  }
  {
    TxOp restarted_op;
    driver()->EthernetImplQueueTx(0, restarted_op.Init(netbuf_size, MakePayload(32, 0x03)),
                                  TxOp::Callback, &restarted_op);
    ASSERT_TRUE(restarted_op.status.has_value());
    EXPECT_OK(restarted_op.status.value());
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
  }
}

TEST_F(Ax88772bDriverTest, EthernetImplSetParamPromiscPreservesBitsAndPropagatesErrors) {
  ASSERT_EQ(RxControlReg(), kExpectedInitialRxControl);

  // Enable promiscuous mode: sets ASIX_RX_CTRL_PRO while preserving all other RX control bits.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0));
  EXPECT_EQ(RxControlReg(), static_cast<uint16_t>(kExpectedInitialRxControl | ASIX_RX_CTRL_PRO));

  // Disable promiscuous mode: clears ASIX_RX_CTRL_PRO while preserving all other RX control bits.
  ASSERT_OK(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 0, nullptr, 0));
  EXPECT_EQ(RxControlReg(), kExpectedInitialRxControl);

  // Unsupported parameter returns ZX_ERR_NOT_SUPPORTED.
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_MULTICAST_PROMISC, 1, nullptr, 0),
                ZX_ERR_NOT_SUPPORTED);
  EXPECT_STATUS(driver()->EthernetImplSetParam(0xFFFFu, 0, nullptr, 0), ZX_ERR_NOT_SUPPORTED);

  // Short read on ASIX_REQ_RX_CONTROL_READ returns ZX_ERR_IO.
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_rx_control_read_len(1); });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_rx_control_read_len(std::nullopt); });

  // ControlIn error propagates cleanly.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_server().set_control_in_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_REFUSED);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_control_in_status(ZX_OK); });

  // ControlOut error propagates cleanly.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_server().set_control_out_status(ZX_ERR_IO_OVERRUN);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_OVERRUN);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_server().set_control_out_status(ZX_OK); });
}

// ============================================================================
// 3. Interrupt Status & Online/Offline Lifecycle
// ============================================================================

TEST_F(Ax88772bDriverTest, InterruptStatusOnlineOfflineDuplicatesAndShortPacket) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(ifc.status_history[0], 0u);
  ASSERT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  // Short interrupt packet (< 8 bytes) is ignored cleanly and the interrupt request is re-queued.
  {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    const std::array<uint8_t, 4> short_pkt = {0x00, 0x00, 0x01, 0x00};
    ASSERT_EQ(usb_request_copy_to(intr_req->req, short_pkt.data(), short_pkt.size(), 0),
              static_cast<ssize_t>(short_pkt.size()));
    usb_request_complete(intr_req->req, ZX_OK, short_pkt.size(), &intr_req->cb);
    driver_test().runtime().RunUntilIdle();
  }
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Offline -> online notifies ETHERNET_STATUS_ONLINE, queues all 8 bulk IN reads, and re-queues
  // the interrupt request.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history[1], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Identical repeated status packet emits no duplicate status notification.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Online -> offline notifies 0; subsequent completing bulk IN requests park in free_read_reqs_
  // instead of re-queueing.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
  ASSERT_EQ(ifc.status_history.size(), 3u);
  EXPECT_EQ(ifc.status_history[2], 0u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  for (size_t i = 0; i < asix_88772b::kReadReqCount; ++i) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1 - i);
  }
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  // Returning online re-queues all 8 parked requests from free_read_reqs_.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 4u);
  EXPECT_EQ(ifc.status_history[3], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
}

TEST_F(Ax88772bDriverTest, InterruptCompleteStallRecoveryResetsEndpointAndRequeues) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  ASSERT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
  ASSERT_EQ(ResetEndpointCount(kTestIntrEpAddr), 0u);

  for (zx_status_t err : {ZX_ERR_IO_REFUSED, ZX_ERR_IO_INVALID}) {
    SCOPED_TRACE(zx_status_get_string(err));
    const size_t resets_before = ResetEndpointCount(kTestIntrEpAddr);
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    usb_request_complete(intr_req->req, err, 0, &intr_req->cb);
    driver_test().runtime().RunUntilIdle();

    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), resets_before + 1);
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
    EXPECT_EQ(ifc.status_history.size(), 1u);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  }

  // Subsequent normal interrupt status still transitions online cleanly.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // Non-retryable errors park interrupt requests without requeueing or calling ResetEndpoint.
  const size_t resets_before_non_retryable = ResetEndpointCount(kTestIntrEpAddr);
  size_t expected_intr_queued = asix_88772b::kIntrReqCount;
  for (zx_status_t err : {ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    usb_request_complete(intr_req->req, err, 0, &intr_req->cb);
    driver_test().runtime().RunUntilIdle();
    --expected_intr_queued;
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), expected_intr_queued);
    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), resets_before_non_retryable);
  }
}

// ============================================================================
// 4. RX Framing & Error Recovery
// ============================================================================

TEST_F(Ax88772bDriverTest, RxFramingSingleCoalescedOddBoundaryAndMalformed) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // 1. Single Ethernet frame delivered with exact payload bytes and length.
  {
    const std::vector<uint8_t> frame = MakePayload(60, 0x10);
    std::vector<uint8_t> bulk_in;
    AppendAsixRxFrame(bulk_in, frame);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bulk_in));

    ASSERT_EQ(ifc.received_frames.size(), 1u);
    EXPECT_EQ(ifc.received_frames[0], frame);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 2. Coalesced multi-frame bulk IN transfer including odd-length frames with 16-bit alignment
  //    padding skipped before subsequent frames.
  {
    ifc.received_frames.clear();
    const std::vector<uint8_t> frame1 = MakePayload(15, 0x20);  // odd length
    const std::vector<uint8_t> frame2 = MakePayload(22, 0x40);  // even length
    const std::vector<uint8_t> frame3 = MakePayload(9, 0x60);   // odd length
    const std::vector<uint8_t> frame4 = MakePayload(14, 0x80);  // even length

    std::vector<uint8_t> bulk_in;
    AppendAsixRxFrame(bulk_in, frame1, /*append_odd_pad=*/true, /*pad_byte=*/0xEE);
    AppendAsixRxFrame(bulk_in, frame2, /*append_odd_pad=*/true);
    AppendAsixRxFrame(bulk_in, frame3, /*append_odd_pad=*/true, /*pad_byte=*/0xDD);
    AppendAsixRxFrame(bulk_in, frame4, /*append_odd_pad=*/false);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bulk_in));

    ASSERT_EQ(ifc.received_frames.size(), 4u);
    EXPECT_EQ(ifc.received_frames[0], frame1);
    EXPECT_EQ(ifc.received_frames[1], frame2);
    EXPECT_EQ(ifc.received_frames[2], frame3);
    EXPECT_EQ(ifc.received_frames[3], frame4);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 3. Odd-length frame ending at exact buffer end (no trailing alignment byte; exercises len == 0
  //    guard without reading past buffer end).
  {
    ifc.received_frames.clear();
    const std::vector<uint8_t> odd_frame = MakePayload(17, 0xA5);
    std::vector<uint8_t> bulk_in;
    AppendAsixRxFrame(bulk_in, odd_frame, /*append_odd_pad=*/false);
    ASSERT_EQ(bulk_in.size(), asix_88772b::kEthHeaderSize + odd_frame.size());
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bulk_in));

    ASSERT_EQ(ifc.received_frames.size(), 1u);
    EXPECT_EQ(ifc.received_frames[0], odd_frame);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 4. Malformed framing: mismatched header complement (length1 != length2) drops safely.
  {
    ifc.received_frames.clear();
    std::vector<uint8_t> bad_complement = {0x10, 0x00, 0x00, 0x00};
    const std::vector<uint8_t> payload = MakePayload(16, 0x33);
    bad_complement.insert(bad_complement.end(), payload.begin(), payload.end());
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bad_complement));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 5. Malformed framing: truncated payload (length1 > remaining len) drops safely.
  {
    ifc.received_frames.clear();
    constexpr uint16_t kDeclaredLen = 64;
    const uint8_t lo = static_cast<uint8_t>(kDeclaredLen & 0xFF);
    const uint8_t hi = static_cast<uint8_t>((kDeclaredLen >> 8) & 0xFF);
    std::vector<uint8_t> truncated = {
        lo,
        hi,
        static_cast<uint8_t>(lo ^ 0xFF),
        static_cast<uint8_t>(hi ^ 0xFF),
    };
    const std::vector<uint8_t> partial_payload = MakePayload(10, 0x77);
    truncated.insert(truncated.end(), partial_payload.begin(), partial_payload.end());
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(truncated));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 6. Transfer with only header bytes (len <= kEthHeaderSize) drops safely.
  {
    ifc.received_frames.clear();
    const std::vector<uint8_t> header_only = {0x00, 0x00, 0xFF, 0xFF};
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(header_only));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }
}

TEST_F(Ax88772bDriverTest, RxDropsTransferWhenActualExceedsRequestBufferSize) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // Stage a valid ASIX frame inside the buffer, but complete the USB request with
  // response.actual > request->size (kUsbBufInSize + 16). Recv() must reject the over-reported
  // length before parsing or invoking ethernet_ifc_recv.
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    std::vector<uint8_t> valid_frame;
    AppendAsixRxFrame(valid_frame, MakePayload(32, 0x55));
    ASSERT_EQ(usb_request_copy_to(rx_req->req, valid_frame.data(), valid_frame.size(), 0),
              static_cast<ssize_t>(valid_frame.size()));
    ASSERT_EQ(rx_req->req->size, asix_88772b::kUsbBufInSize);

    usb_request_complete(rx_req->req, ZX_OK, asix_88772b::kUsbBufInSize + 16, &rx_req->cb);
    driver_test().runtime().RunUntilIdle();

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // Verify normal RX delivery continues cleanly after the rejected transfer.
  const std::vector<uint8_t> payload = MakePayload(24, 0x99);
  std::vector<uint8_t> bulk_in;
  AppendAsixRxFrame(bulk_in, payload);
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bulk_in));
  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], payload);
}

TEST_F(Ax88772bDriverTest, RxErrorPathsResetEndpointIncrementDelayCappedAndParkOnTerminal) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(driver()->rx_endpoint_delay(), 0u);

  // ZX_ERR_IO_REFUSED resets bulk IN and requeues without changing rx_endpoint_delay.
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_REFUSED, 0, &rx_req->cb);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u);
    EXPECT_EQ(driver()->rx_endpoint_delay(), 0u);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // ZX_ERR_IO_INVALID increments rx_endpoint_delay by kEthernetRecvDelay up to
  // kEthernetMaxRecvDelay and resets bulk IN on every error.
  constexpr size_t kInvalidIterations = 12;
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_INVALID, 0, &rx_req->cb);
    const uint64_t expected_delay =
        std::min<uint64_t>(i * asix_88772b::kEthernetRecvDelay, asix_88772b::kEthernetMaxRecvDelay);
    EXPECT_EQ(driver()->rx_endpoint_delay(), expected_delay);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u + i);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }
  EXPECT_EQ(driver()->rx_endpoint_delay(), asix_88772b::kEthernetMaxRecvDelay);

  // ZX_ERR_IO_NOT_PRESENT and ZX_ERR_CANCELED park the request without requeueing or calling
  // ResetEndpoint.
  const size_t resets_before_terminal = ResetEndpointCount(kTestBulkInEpAddr);
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_IO_NOT_PRESENT, 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);
  }
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, ZX_ERR_CANCELED, 0, &rx_req->cb);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 2);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);
  }
  // Non-retryable errors also park the request without requeueing or calling ResetEndpoint.
  size_t expected_rx_queued = asix_88772b::kReadReqCount - 2;
  for (zx_status_t err : {ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    usb_request_complete(rx_req->req, err, 0, &rx_req->cb);
    --expected_rx_queued;
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), expected_rx_queued);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);
  }
}

// ============================================================================
// 5. TX Framing, Queuing & Error Recovery
// ============================================================================

TEST_F(Ax88772bDriverTest, TxFramingHeaderOversizedRejectionAndFifoPendingQueue) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // 1. Valid TX frame (> 255 bytes to exercise both lo and hi header bytes) prepends 4-byte ASIX
  //    header [lo, hi, ~lo, ~hi] + payload and completes with ZX_OK.
  {
    const std::vector<uint8_t> payload = MakePayload(300, 0x11);
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, payload), TxOp::Callback, &op);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_OK(op.status.value());

    ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(tx_req->req, payload));
    usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
  }

  // 2. Oversized TX frame (data_size + 4 > 2048) completes immediately with ZX_ERR_INVALID_ARGS
  //    and does NOT leak a write request.
  {
    constexpr size_t kOversizedLen = asix_88772b::kUsbBufOutSize - asix_88772b::kEthHeaderSize + 1;
    TxOp oversized;
    driver()->EthernetImplQueueTx(0, oversized.Init(netbuf_size, MakePayload(kOversizedLen, 0xFF)),
                                  TxOp::Callback, &oversized);
    ASSERT_TRUE(oversized.status.has_value());
    EXPECT_STATUS(oversized.status.value(), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  // 3. All 4 write requests are still available (including exact max length 2044 on slot 0).
  std::array<TxOp, asix_88772b::kWriteReqCount> initial_ops;
  const std::array<size_t, asix_88772b::kWriteReqCount> initial_sizes = {
      asix_88772b::kUsbBufOutSize - asix_88772b::kEthHeaderSize,
      64,
      80,
      96,
  };
  for (size_t i = 0; i < initial_ops.size(); ++i) {
    ethernet_netbuf_t* nb =
        initial_ops[i].Init(netbuf_size, MakePayload(initial_sizes[i], static_cast<uint8_t>(i)));
    driver()->EthernetImplQueueTx(0, nb, TxOp::Callback, &initial_ops[i]);
    ASSERT_TRUE(initial_ops[i].status.has_value());
    EXPECT_OK(initial_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // 4. Exhausting all 4 write requests queues the 5th and 6th TX ops in FIFO order.
  const std::vector<uint8_t> payload5 = MakePayload(55, 0x55);
  const std::vector<uint8_t> payload6 = MakePayload(66, 0x66);
  TxOp op5;
  TxOp op6;
  driver()->EthernetImplQueueTx(0, op5.Init(netbuf_size, payload5), TxOp::Callback, &op5);
  driver()->EthernetImplQueueTx(0, op6.Init(netbuf_size, payload6), TxOp::Callback, &op6);
  EXPECT_FALSE(op5.status.has_value());
  EXPECT_FALSE(op6.status.has_value());
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Completing the 1st USB write request immediately reuses it to transmit op5 (FIFO).
  {
    auto req1 = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req1.has_value());
    usb_request_complete(req1->req, ZX_OK, req1->req->header.length, &req1->cb);
  }
  ASSERT_TRUE(op5.status.has_value());
  EXPECT_OK(op5.status.value());
  EXPECT_FALSE(op6.status.has_value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Completing the 2nd USB write request immediately reuses it to transmit op6.
  {
    auto req2 = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req2.has_value());
    usb_request_complete(req2->req, ZX_OK, req2->req->header.length, &req2->cb);
  }
  ASSERT_TRUE(op6.status.has_value());
  EXPECT_OK(op6.status.value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Drain the remaining 4 queued requests (op3, op4, op5, op6) and verify op5 preceded op6.
  std::vector<QueuedUsbRequest> remaining;
  for (size_t i = 0; i < asix_88772b::kWriteReqCount; ++i) {
    auto req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(req.has_value());
    remaining.push_back(*req);
  }
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(remaining[2].req, payload5));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(remaining[3].req, payload6));

  for (auto& item : remaining) {
    usb_request_complete(item.req, ZX_OK, item.req->header.length, &item.cb);
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, TxErrorPathsResetEndpointIncrementDelayCappedAndParkOnDisconnect) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  EXPECT_EQ(driver()->tx_endpoint_delay(), 0u);

  auto queue_single_tx = [&](uint8_t seed) {
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, MakePayload(32, seed)), TxOp::Callback,
                                  &op);
    ASSERT_TRUE(op.status.has_value());
    ASSERT_OK(op.status.value());
  };

  // ZX_ERR_IO_REFUSED calls ResetEndpoint(bulk_out) without incrementing tx_endpoint_delay.
  ASSERT_NO_FATAL_FAILURE(queue_single_tx(0x01));
  {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_REFUSED, 0, &tx_req->cb);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u);
    EXPECT_EQ(driver()->tx_endpoint_delay(), 0u);
  }

  // ZX_ERR_IO_INVALID increments tx_endpoint_delay capped at kEthernetMaxTransmitDelay and calls
  // ResetEndpoint(bulk_out).
  constexpr size_t kInvalidIterations = 12;
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    ASSERT_NO_FATAL_FAILURE(queue_single_tx(static_cast<uint8_t>(i)));
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_INVALID, 0, &tx_req->cb);
    const uint64_t expected_delay = std::min<uint64_t>(i * asix_88772b::kEthernetTransmitDelay,
                                                       asix_88772b::kEthernetMaxTransmitDelay);
    EXPECT_EQ(driver()->tx_endpoint_delay(), expected_delay);
    EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u + i);
  }
  EXPECT_EQ(driver()->tx_endpoint_delay(), asix_88772b::kEthernetMaxTransmitDelay);

  // ZX_ERR_IO_NOT_PRESENT parks the write request without reusing it for a pending TX op or
  // calling ResetEndpoint.
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(0x30 + i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  TxOp pending_op;
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(48, 0x99)),
                                TxOp::Callback, &pending_op);
  EXPECT_FALSE(pending_op.status.has_value());
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  const size_t resets_before_disconnect = ResetEndpointCount(kTestBulkOutEpAddr);
  {
    auto tx_req = PopRequest(kTestBulkOutEpAddr);
    ASSERT_TRUE(tx_req.has_value());
    usb_request_complete(tx_req->req, ZX_ERR_IO_NOT_PRESENT, 0, &tx_req->cb);
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount - 1);
  EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), resets_before_disconnect);
  EXPECT_FALSE(pending_op.status.has_value());

  // Cleanly drain the pending op via EthernetImplStop.
  driver()->EthernetImplStop();
  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_STATUS(pending_op.status.value(), ZX_ERR_UNAVAILABLE);
}

TEST_F(Ax88772bDriverTest, TxReentrantFromEthernetIfcRecvDoesNotDeadlock) {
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
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

  std::vector<uint8_t> bulk_in;
  AppendAsixRxFrame(bulk_in, rx_payload);
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(bulk_in));

  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], rx_payload);
  ASSERT_TRUE(reply_op.status.has_value());
  EXPECT_OK(reply_op.status.value());

  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);
  auto tx_req = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(tx_req.has_value());
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(tx_req->req, reply_payload));
  usb_request_complete(tx_req->req, ZX_OK, tx_req->req->header.length, &tx_req->cb);
}

TEST_F(Ax88772bDriverTest, QueueTxRejectsWraparoundDataSizeWithoutLeakingRequests) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  const std::array<size_t, 3> wraparound_sizes = {
      std::numeric_limits<size_t>::max() - 2,
      std::numeric_limits<size_t>::max() - asix_88772b::kEthHeaderSize + 1,
      std::numeric_limits<size_t>::max(),
  };

  for (size_t bad_size : wraparound_sizes) {
    SCOPED_TRACE(bad_size);
    TxOp op;
    op.storage.assign(netbuf_size, 0);
    auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(op.storage.data());
    netbuf->data_buffer = nullptr;
    netbuf->data_size = bad_size;

    driver()->EthernetImplQueueTx(0, netbuf, TxOp::Callback, &op);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_STATUS(op.status.value(), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
  }

  // Confirm none of the 4 write requests were leaked by queueing 4 valid TX frames immediately.
  std::array<TxOp, asix_88772b::kWriteReqCount> valid_ops;
  for (size_t i = 0; i < valid_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, valid_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(i))), TxOp::Callback,
        &valid_ops[i]);
    ASSERT_TRUE(valid_ops[i].status.has_value());
    EXPECT_OK(valid_ops[i].status.value());
  }
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);
}

// ============================================================================
// 6. Teardown & Async Stop
// ============================================================================

TEST_F(Ax88772bDriverTest, StopCancelsAllEndpointsAndDefersUntilInFlightRequestsComplete) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));

  // Put requests in flight across all 3 endpoints: 4 intr + 8 bulk IN + 1 bulk OUT = 13 total.
  TxOp tx_op;
  driver()->EthernetImplQueueTx(0, tx_op.Init(netbuf_size, MakePayload(64, 0x42)), TxOp::Callback,
                                &tx_op);
  ASSERT_TRUE(tx_op.status.has_value());
  EXPECT_OK(tx_op.status.value());

  constexpr size_t kExpectedInFlight = asix_88772b::kIntrReqCount + asix_88772b::kReadReqCount + 1;
  ASSERT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);

  // Defer USB cancel completions so Stop() observes all 13 requests still in flight and must
  // store StopCompleter until every canceled request completes asynchronously.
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
    // Stop() runs on the foreground synchronized dispatcher, so a task posted here cannot run
    // until Stop() has observed in_flight_requests_ > 0, stored stop_completer_, and returned.
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    ASSERT_OK(async::PostTask(dispatcher, [&, dispatcher]() {
      task1_ran = true;
      std::vector<QueuedUsbRequest> batch;
      driver_test().RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
        deferred_count_at_task1 = env.usb_server().DeferredCanceledCount();
        // Complete all but the final request in task 1; Stop() must remain deferred until task 2.
        while (env.usb_server().DeferredCanceledCount() > 1) {
          auto item = env.usb_server().PopDeferredCanceledRequest();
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
        driver_test().RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
          deferred_count_at_task2 = env.usb_server().DeferredCanceledCount();
          last_item = env.usb_server().PopDeferredCanceledRequest();
        });
        final_request_completing = true;
        if (last_item.has_value()) {
          usb_request_complete(last_item->req, ZX_ERR_CANCELED, 0, &last_item->cb);
        }
      }));
    }));
  });

  ASSERT_OK(StopDriver().status_value());
  cleanup_hooks.call();

  EXPECT_TRUE(task1_ran);
  EXPECT_EQ(deferred_count_at_task1, kExpectedInFlight);
  EXPECT_TRUE(final_request_completing);
  EXPECT_EQ(deferred_count_at_task2, 1u);

  EXPECT_EQ(CancelAllCount(kTestIntrEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkInEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkOutEpAddr), 1u);
  EXPECT_EQ(QueuedCount(kTestIntrEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, StopWaitsForInFlightReadCallbackToFinish) {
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
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  auto rx_req = PopRequest(kTestBulkInEpAddr);
  ASSERT_TRUE(rx_req.has_value());
  std::vector<uint8_t> bulk_in;
  AppendAsixRxFrame(bulk_in, MakePayload(16, 0x5A));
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

  ASSERT_OK(StopDriver().status_value());
  SetOnCancelAll(nullptr);

  EXPECT_TRUE(posted_allow_exit);
  EXPECT_TRUE(recv_state.exited.load(std::memory_order_acquire));
  EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);

  rx_thread.join();
}

TEST_F(Ax88772bDriverTest, InlineSynchronousCompletionInUsbRequestQueueDoesNotDeadlock) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // 1. Inline completion during InterruptComplete queueing bulk IN reads and requeueing interrupt.
  {
    auto intr_req = PopRequest(kTestIntrEpAddr);
    ASSERT_TRUE(intr_req.has_value());
    std::array<uint8_t, asix_88772b::kIntrReqSize> online_status = {};
    online_status[2] = 0x01;
    ASSERT_EQ(usb_request_copy_to(intr_req->req, online_status.data(), online_status.size(), 0),
              static_cast<ssize_t>(online_status.size()));

    SetInlineCompletionStatus(ZX_ERR_IO_NOT_PRESENT);
    usb_request_complete(intr_req->req, ZX_OK, online_status.size(), &intr_req->cb);
    SetInlineCompletionStatus(std::nullopt);

    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), 0u);
    EXPECT_EQ(QueuedCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount - 1);
  }

  // 2. Inline completion during ReadComplete requeueing bulk IN request.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  ASSERT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  {
    auto rx_req = PopRequest(kTestBulkInEpAddr);
    ASSERT_TRUE(rx_req.has_value());
    SetInlineCompletionStatus(ZX_ERR_IO_NOT_PRESENT);
    usb_request_complete(rx_req->req, ZX_OK, 0, &rx_req->cb);
    SetInlineCompletionStatus(std::nullopt);
    EXPECT_EQ(QueuedCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1);
  }

  // 3. Inline completion during direct EthernetImplQueueTx.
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

  // 4. Inline completion during WriteComplete draining pending_tx_queue_.
  {
    std::array<TxOp, asix_88772b::kWriteReqCount> fill_ops;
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
    EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount - 1);
  }
}

TEST_F(Ax88772bDriverTest, QueueTxAndSetParamAfterStopReturnPeerClosed) {
  const size_t netbuf_size = QueryNetbufSize();

  ASSERT_OK(StopDriver().status_value());

  const size_t control_transfers_before = ControlTransferCount();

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

TEST_F(Ax88772bDriverTest, StopWithPendingTxReleasesOpsWithoutInvokingCallbacks) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // Fill all 4 write requests so subsequent TX ops enter pending_tx_queue_.
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  TxOp pending_op1;
  TxOp pending_op2;
  driver()->EthernetImplQueueTx(0, pending_op1.Init(netbuf_size, MakePayload(40, 0xC1)),
                                TxOp::Callback, &pending_op1);
  driver()->EthernetImplQueueTx(0, pending_op2.Init(netbuf_size, MakePayload(44, 0xC2)),
                                TxOp::Callback, &pending_op2);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  // Stop() releases leftover pending_tx_queue_ entries via op->take() without invoking callbacks
  // belonging to a client that is already torn down, and without asserting in ~BorrowedOperation.
  ASSERT_OK(StopDriver().status_value());
  driver_test().runtime().RunUntilIdle();

  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());
  EXPECT_EQ(CancelAllCount(kTestBulkOutEpAddr), 1u);
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, StopDefersUntilInFlightSetParamCompletes) {
  libsync::Completion entered;
  libsync::Completion allow_exit;
  std::atomic<bool> exited{false};
  zx_status_t param_status = ZX_ERR_INTERNAL;

  SetOnControlIn([&](uint8_t request) {
    if (request == ASIX_REQ_RX_CONTROL_READ) {
      entered.Signal();
      allow_exit.Wait();
      exited.store(true, std::memory_order_release);
    }
  });

  asix_88772b::Ax88772b* drv = driver();
  std::thread param_thread([&]() {
    param_status = drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0);
  });
  auto cleanup = fit::defer([&]() {
    SetOnCancelAll(nullptr);
    SetOnControlIn(nullptr);
    allow_exit.Signal();
    if (param_thread.joinable()) {
      param_thread.join();
    }
  });

  entered.Wait();

  bool posted_allow_exit = false;
  SetOnCancelAll([&](uint8_t ep_addr) {
    if (ep_addr == kTestBulkOutEpAddr) {
      ASSERT_OK(async::PostTask(fdf::Dispatcher::GetCurrent()->async_dispatcher(), [&]() {
        posted_allow_exit = true;
        allow_exit.Signal();
      }));
    }
  });

  ASSERT_OK(StopDriver().status_value());
  SetOnCancelAll(nullptr);
  SetOnControlIn(nullptr);
  param_thread.join();

  EXPECT_TRUE(posted_allow_exit);
  EXPECT_TRUE(exited.load(std::memory_order_acquire));
  EXPECT_OK(param_status);
  EXPECT_EQ(RxControlReg(), static_cast<uint16_t>(kExpectedInitialRxControl | ASIX_RX_CTRL_PRO));
}

TEST_F(Ax88772bDriverTest, QueueTxPreservesSubmissionOrderUnderConcurrency) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  const std::vector<uint8_t> payload1 = MakePayload(36, 0x11);
  const std::vector<uint8_t> payload2 = MakePayload(48, 0x22);

  libsync::Completion first_in_queue;
  libsync::Completion allow_first_return;
  std::atomic<bool> block_first{true};

  SetOnRequestQueue([&](uint8_t ep_addr) {
    if (ep_addr == kTestBulkOutEpAddr && block_first.exchange(false, std::memory_order_acq_rel)) {
      first_in_queue.Signal();
      allow_first_return.Wait();
    }
  });

  TxOp op1;
  TxOp op2;
  asix_88772b::Ax88772b* drv = driver();
  std::thread t1([&]() {
    drv->EthernetImplQueueTx(0, op1.Init(netbuf_size, payload1), TxOp::Callback, &op1);
  });
  auto cleanup = fit::defer([&]() {
    SetOnRequestQueue(nullptr);
    allow_first_return.Signal();
    if (t1.joinable()) {
      t1.join();
    }
  });

  first_in_queue.Wait();

  // Submit op2 concurrently while op1 is still in USB submission; it must queue behind op1
  // instead of grabbing another free write request and overtaking it.
  drv->EthernetImplQueueTx(0, op2.Init(netbuf_size, payload2), TxOp::Callback, &op2);
  EXPECT_FALSE(op2.status.has_value());
  EXPECT_EQ(QueuedCount(kTestBulkOutEpAddr), 1u);

  allow_first_return.Signal();
  t1.join();
  SetOnRequestQueue(nullptr);

  ASSERT_TRUE(op1.status.has_value());
  EXPECT_OK(op1.status.value());
  ASSERT_TRUE(op2.status.has_value());
  EXPECT_OK(op2.status.value());

  ASSERT_EQ(QueuedCount(kTestBulkOutEpAddr), 2u);
  auto req1 = PopRequest(kTestBulkOutEpAddr);
  auto req2 = PopRequest(kTestBulkOutEpAddr);
  ASSERT_TRUE(req1.has_value());
  ASSERT_TRUE(req2.has_value());
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(req1->req, payload1));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequest(req2->req, payload2));
  usb_request_complete(req1->req, ZX_OK, req1->req->header.length, &req1->cb);
  usb_request_complete(req2->req, ZX_OK, req2->req->header.length, &req2->cb);
}

}  // namespace
