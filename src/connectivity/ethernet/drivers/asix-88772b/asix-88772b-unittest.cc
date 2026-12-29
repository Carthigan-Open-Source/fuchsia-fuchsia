// Copyright 2026 The Fuchsia Authors. All rights reserved.
// Use of this source code is governed by a BSD-style license that can be
// found in the LICENSE file.

#include "src/connectivity/ethernet/drivers/asix-88772b/asix-88772b.h"

#include <fidl/fuchsia.driver.compat/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.descriptor/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.endpoint/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb.request/cpp/fidl.h>
#include <fidl/fuchsia.hardware.usb/cpp/fidl.h>
#include <fuchsia/hardware/ethernet/c/banjo.h>
#include <fuchsia/hardware/ethernet/cpp/banjo.h>
#include <lib/async/cpp/task.h>
#include <lib/driver/testing/cpp/driver_test.h>
#include <lib/fdf/cpp/dispatcher.h>
#include <lib/fit/defer.h>
#include <lib/fit/function.h>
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
#include <condition_variable>
#include <cstdint>
#include <cstring>
#include <deque>
#include <functional>
#include <iomanip>
#include <limits>
#include <map>
#include <memory>
#include <mutex>
#include <optional>
#include <ostream>
#include <string>
#include <thread>
#include <utility>
#include <variant>
#include <vector>

#include <bind/fuchsia/cpp/bind.h>
#include <gtest/gtest.h>
#include <usb/descriptors.h>

#include "src/devices/usb/lib/usb-endpoint/testing/fake-usb-endpoint-server.h"
#include "src/lib/testing/predicates/status.h"

namespace {

namespace fdescriptor = fuchsia_hardware_usb_descriptor;
namespace fendpoint = fuchsia_hardware_usb_endpoint;
namespace frequest = fuchsia_hardware_usb_request;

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

usb_interface_info_descriptor_t MakeInterfaceDescriptor(uint8_t num_endpoints) {
  return usb_interface_info_descriptor_t{
      .b_length = sizeof(usb_interface_info_descriptor_t),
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

usb_endpoint_info_descriptor_t MakeEndpointDescriptor(uint8_t ep_addr,
                                                      fdescriptor::EndpointType type,
                                                      uint16_t max_packet_size,
                                                      uint8_t interval = 0) {
  return usb_endpoint_info_descriptor_t{
      .b_length = sizeof(usb_endpoint_info_descriptor_t),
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

enum class RequestDataMutation {
  kPreserve,
  kClear,
  kUnset,
};

struct BatchCompletionSpec {
  zx_status_t status = ZX_OK;
  std::variant<size_t, std::vector<uint8_t>> actual_or_data = size_t{0};
  std::optional<size_t> override_transfer_size;
  RequestDataMutation request_data_mutation = RequestDataMutation::kPreserve;
  std::optional<uint64_t> override_vmo_id;
};

class CustomFakeEndpoint : public fake_usb_endpoint::FakeEndpoint {
 public:
  ~CustomFakeEndpoint() {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = std::move(binding_ref_);
      binding_ref_.reset();
    }
    if (local_binding.has_value()) {
      local_binding->Unbind();
    }
  }

  void Connect(async_dispatcher_t* dispatcher,
               fidl::ServerEnd<fendpoint::Endpoint> server) override {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> old_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      old_binding = std::move(binding_ref_);
      std::shared_ptr<UnbindState> unbind_state = unbind_state_;
      binding_ref_.emplace(fidl::BindServer(dispatcher, std::move(server), this,
                                            [unbind_state](CustomFakeEndpoint*, fidl::UnbindInfo,
                                                           fidl::ServerEnd<fendpoint::Endpoint>) {
                                              {
                                                std::lock_guard<std::mutex> lock(
                                                    unbind_state->mutex);
                                                unbind_state->unbind_count++;
                                              }
                                              unbind_state->cv.notify_all();
                                            }));
      connect_count_++;
    }
    if (old_binding.has_value()) {
      old_binding->Unbind();
    }
    cv_.notify_all();
  }

  void QueueRequests(QueueRequestsRequest& request,
                     QueueRequestsCompleter::Sync& completer) override {
    const size_t batch_size = request.req().size();
    FakeEndpoint::QueueRequests(request, completer);
    {
      std::lock_guard<std::mutex> _(lock_);
      total_queued_count_ += batch_size;
    }
    cv_.notify_all();
  }

  void CancelAll(CancelAllCompleter::Sync& completer) override {
    std::optional<zx_status_t> injected_error;
    std::function<void()> on_cancel_all;
    {
      std::lock_guard<std::mutex> _(lock_);
      cancel_all_count_++;
      injected_error = cancel_all_error_;
      on_cancel_all = on_cancel_all_;
      if (injected_error.has_value()) {
        // Mirror hardware teardown dropping pending requests so ~FakeEndpoint stays clean.
        requests_.clear();
      }
    }
    cv_.notify_all();
    if (on_cancel_all) {
      on_cancel_all();
    }
    if (injected_error.has_value()) {
      completer.Reply(fit::as_error(*injected_error));
      return;
    }
    FakeEndpoint::CancelAll(completer);
  }

  void RegisterVmos(RegisterVmosRequest& request, RegisterVmosCompleter::Sync& completer) override {
    {
      std::lock_guard<std::mutex> _(lock_);
      if (max_registered_vmos_.has_value() && request.vmo_ids().size() > *max_registered_vmos_) {
        request.vmo_ids().resize(*max_registered_vmos_);
      }
    }
    FakeEndpoint::RegisterVmos(request, completer);
  }

  // Sends multiple completions in a single OnCompletion FIDL event.
  void CompleteBatch(std::vector<BatchCompletionSpec> specs) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    std::vector<fendpoint::Completion> completions;
    completions.reserve(specs.size());
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
      for (BatchCompletionSpec& spec : specs) {
        std::optional<fendpoint::Completion> completion =
            RequestCompleteLocked(spec.status, std::move(spec.actual_or_data));
        if (!completion.has_value()) {
          continue;
        }
        if (spec.override_transfer_size.has_value()) {
          completion->transfer_size(*spec.override_transfer_size);
        }
        if (completion->request().has_value()) {
          switch (spec.request_data_mutation) {
            case RequestDataMutation::kPreserve:
              if (spec.override_vmo_id.has_value() && completion->request()->data().has_value() &&
                  !completion->request()->data()->empty()) {
                completion->request()->data()->at(0).vmo_id(*spec.override_vmo_id);
              }
              break;
            case RequestDataMutation::kClear:
              completion->request()->data(std::vector<frequest::BufferRegion>{});
              break;
            case RequestDataMutation::kUnset:
              completion->request()->data().reset();
              break;
          }
        }
        completions.emplace_back(std::move(*completion));
      }
    }
    if (!completions.empty() && local_binding.has_value()) {
      auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
    }
  }

  // Sends a synthetic malformed OnCompletion event carrying no request payload.
  void SendCompletionWithoutRequest(zx_status_t status = ZX_OK, size_t transfer_size = 16) {
    std::optional<fidl::ServerBindingRef<fendpoint::Endpoint>> local_binding;
    {
      std::lock_guard<std::mutex> _(lock_);
      local_binding = binding_ref_;
    }
    if (!local_binding.has_value()) {
      return;
    }
    std::vector<fendpoint::Completion> completions;
    completions.emplace_back(
        std::move(fendpoint::Completion().status(status).transfer_size(transfer_size)));
    auto _ = fidl::SendEvent(*local_binding)->OnCompletion(std::move(completions));
  }

  zx::result<std::vector<uint8_t>> ReadPendingRequestDataAt(size_t index) {
    std::lock_guard<std::mutex> _(lock_);
    if (index >= requests_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    std::vector<uint8_t> ret;
    const frequest::Request& request = requests_[index];
    if (!request.data().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    for (const auto& region : *request.data()) {
      if (!region.vmo_id().has_value() || !region.offset().has_value() ||
          !region.size().has_value()) {
        return zx::error(ZX_ERR_IO_INVALID);
      }
      auto it = vmos_.find(*region.vmo_id());
      if (it == vmos_.end()) {
        return zx::error(ZX_ERR_NOT_FOUND);
      }
      const size_t size = *region.size();
      const size_t old_size = ret.size();
      ret.resize(old_size + size);
      if (size > 0) {
        const zx_status_t status = it->second.read(ret.data() + old_size, *region.offset(), size);
        if (status != ZX_OK) {
          return zx::error(status);
        }
      }
    }
    return zx::ok(std::move(ret));
  }

  zx::result<size_t> PendingRequestBufferSizeAt(size_t index) {
    std::lock_guard<std::mutex> _(lock_);
    if (index >= requests_.size()) {
      return zx::error(ZX_ERR_OUT_OF_RANGE);
    }
    const frequest::Request& request = requests_[index];
    if (!request.data().has_value() || request.data()->size() != 1 ||
        !request.data()->at(0).size().has_value()) {
      return zx::error(ZX_ERR_IO_INVALID);
    }
    return zx::ok(*request.data()->at(0).size());
  }

  void set_max_registered_vmos(std::optional<size_t> max_vmos) {
    std::lock_guard<std::mutex> _(lock_);
    max_registered_vmos_ = max_vmos;
  }

  void set_cancel_all_error(std::optional<zx_status_t> status) {
    std::lock_guard<std::mutex> _(lock_);
    cancel_all_error_ = status;
  }

  void set_on_cancel_all(std::function<void()> cb) {
    std::lock_guard<std::mutex> _(lock_);
    on_cancel_all_ = std::move(cb);
  }

  size_t TotalQueuedCount() {
    std::lock_guard<std::mutex> _(lock_);
    return total_queued_count_;
  }

  size_t CancelAllCount() {
    std::lock_guard<std::mutex> _(lock_);
    return cancel_all_count_;
  }

  size_t ConnectCount() {
    std::lock_guard<std::mutex> _(lock_);
    return connect_count_;
  }

  size_t UnbindCount() {
    std::lock_guard<std::mutex> lock(unbind_state_->mutex);
    return unbind_state_->unbind_count;
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForPendingRequests(size_t min_pending) {
    std::unique_lock<std::mutex> lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) { return requests_.size() >= min_pending; });
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForTotalQueued(size_t min_total) {
    std::unique_lock<std::mutex> lock(lock_);
    cv_.wait(lock, [&] __TA_REQUIRES(lock_) { return total_queued_count_ >= min_total; });
  }

  // Must NOT be called on env_dispatcher_ (call from the main test thread).
  void WaitForUnbind(size_t min_unbinds = 1) {
    std::unique_lock<std::mutex> lock(unbind_state_->mutex);
    unbind_state_->cv.wait(lock, [&] { return unbind_state_->unbind_count >= min_unbinds; });
  }

 private:
  struct UnbindState {
    std::mutex mutex;
    std::condition_variable cv;
    size_t unbind_count = 0;
  };

  std::shared_ptr<UnbindState> unbind_state_ = std::make_shared<UnbindState>();
  std::condition_variable cv_;
  size_t total_queued_count_ __TA_GUARDED(lock_) = 0;
  size_t cancel_all_count_ __TA_GUARDED(lock_) = 0;
  size_t connect_count_ __TA_GUARDED(lock_) = 0;
  std::optional<size_t> max_registered_vmos_ __TA_GUARDED(lock_);
  std::optional<zx_status_t> cancel_all_error_ __TA_GUARDED(lock_);
  std::function<void()> on_cancel_all_ __TA_GUARDED(lock_);
};

class CustomUsbFidlProvider
    : public fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, CustomFakeEndpoint> {
 public:
  using Base =
      fake_usb_endpoint::FakeUsbFidlProvider<fuchsia_hardware_usb::Usb, CustomFakeEndpoint>;

  explicit CustomUsbFidlProvider(async_dispatcher_t* dispatcher)
      : Base(dispatcher), descriptors_(BuildValidAsixDescriptors()) {}

  void ConnectToEndpoint(
      fidl::Request<fuchsia_hardware_usb::Usb::ConnectToEndpoint>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ConnectToEndpoint>::Sync&
          completer) override {
    std::optional<zx_status_t> err;
    {
      std::lock_guard<std::mutex> lock(custom_lock_);
      connect_attempts_.push_back(request.ep_addr());
      if (auto it = connect_errors_.find(request.ep_addr()); it != connect_errors_.end()) {
        err = it->second;
      }
    }
    if (err.has_value()) {
      completer.Reply(fit::as_error(*err));
      return;
    }
    ExpectConnectToEndpoint(request.ep_addr());
    Base::ConnectToEndpoint(request, completer);
  }

  void GetDescriptors(
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::GetDescriptors>::Sync& completer)
      override {
    zx_status_t status = ZX_OK;
    std::vector<uint8_t> descriptors;
    {
      std::lock_guard<std::mutex> lock(custom_lock_);
      status = get_descriptors_status_;
      if (status == ZX_OK) {
        descriptors = descriptors_;
      }
    }
    if (status != ZX_OK) {
      completer.Reply(fit::as_error(status));
      return;
    }
    completer.Reply(fit::ok(std::move(descriptors)));
  }

  void ControlTransfer(
      fidl::Request<fuchsia_hardware_usb::Usb::ControlTransfer>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ControlTransfer>::Sync& completer)
      override {
    const fdescriptor::UsbSetup& setup = request.setup();
    const bool is_in = usb_request_is_in(setup.bm_request_type());
    const uint8_t req = setup.b_request();
    const uint16_t val = setup.w_value();
    const uint16_t idx = setup.w_index();
    const uint16_t w_length = setup.w_length();

    if (is_in) {
      if (!request.write_data().empty() || w_length > fuchsia_hardware_usb::kMaxControlRequestLen) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
    } else {
      if (request.write_data().size() != w_length) {
        completer.Reply(fit::as_error(ZX_ERR_INVALID_ARGS));
        return;
      }
    }

    std::function<void(uint8_t, fit::callback<void()>)> on_control_in;
    fit::result<zx_status_t, std::vector<uint8_t>> reply = fit::as_error(ZX_ERR_NOT_SUPPORTED);
    {
      std::lock_guard<std::mutex> lock(custom_lock_);
      control_transfers_.push_back({
          .is_in = is_in,
          .request_type = setup.bm_request_type(),
          .request = req,
          .value = val,
          .index = idx,
      });
      if (!is_in) {
        if (control_out_status_ != ZX_OK) {
          reply = fit::as_error(control_out_status_);
        } else {
          if (req == ASIX_REQ_RX_CONTROL_WRITE) {
            rx_control_reg_ = val;
          }
          reply = fit::ok(std::vector<uint8_t>{});
        }
      } else {
        on_control_in = on_control_in_;
        if (control_in_status_ != ZX_OK) {
          reply = fit::as_error(control_in_status_);
        } else if (override_control_in_data_.has_value()) {
          reply = fit::ok(*override_control_in_data_);
        } else {
          auto make_read_reply = [w_length](const uint8_t* src, size_t src_size,
                                            std::optional<size_t> target_len) {
            const size_t len =
                std::min({static_cast<size_t>(w_length), src_size, target_len.value_or(src_size)});
            return std::vector<uint8_t>(src, src + len);
          };
          switch (req) {
            case ASIX_REQ_PHY_ADDR:
              reply =
                  fit::ok(make_read_reply(phy_addr_.data(), phy_addr_.size(), phy_addr_read_len_));
              break;
            case ASIX_REQ_PHY_READ: {
              uint16_t bmsr = default_bmsr_;
              if (!bmsr_responses_.empty()) {
                bmsr = bmsr_responses_.front();
                bmsr_responses_.pop_front();
              }
              reply = fit::ok(make_read_reply(reinterpret_cast<const uint8_t*>(&bmsr), sizeof(bmsr),
                                              phy_read_len_));
              break;
            }
            case ASIX_REQ_NODE_ID_READ:
              reply =
                  fit::ok(make_read_reply(mac_addr_.data(), mac_addr_.size(), node_id_read_len_));
              break;
            case ASIX_REQ_RX_CONTROL_READ:
              reply = fit::ok(make_read_reply(reinterpret_cast<const uint8_t*>(&rx_control_reg_),
                                              sizeof(rx_control_reg_), rx_control_read_len_));
              break;
            default:
              reply = fit::as_error(ZX_ERR_NOT_SUPPORTED);
              break;
          }
        }
      }
    }

    if (on_control_in) {
      on_control_in(req,
                    [async_completer = completer.ToAsync(), reply = std::move(reply)]() mutable {
                      async_completer.Reply(std::move(reply));
                    });
      return;
    }
    completer.Reply(std::move(reply));
  }

  void ResetEndpoint(
      fidl::Request<fuchsia_hardware_usb::Usb::ResetEndpoint>& request,
      fidl::internal::NaturalCompleter<fuchsia_hardware_usb::Usb::ResetEndpoint>::Sync& completer)
      override {
    std::optional<zx_status_t> error;
    {
      std::lock_guard<std::mutex> lock(custom_lock_);
      const uint8_t ep_address = request.ep_address();
      if (ep_address == kTestIntrEpAddr) {
        intr_reset_count_++;
      } else if (ep_address == kTestBulkInEpAddr) {
        bulk_in_reset_count_++;
      } else if (ep_address == kTestBulkOutEpAddr) {
        bulk_out_reset_count_++;
      }
      error = reset_endpoint_error_;
    }
    if (error.has_value()) {
      completer.Reply(fit::as_error(*error));
      return;
    }
    completer.Reply(fit::ok());
  }

  void set_connect_error(uint8_t ep_addr, zx_status_t status) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    connect_errors_[ep_addr] = status;
  }

  std::vector<uint8_t> connect_attempts() {
    std::lock_guard<std::mutex> lock(custom_lock_);
    return connect_attempts_;
  }

  void set_descriptors(std::vector<uint8_t> descriptors) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    descriptors_ = std::move(descriptors);
  }

  void set_get_descriptors_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    get_descriptors_status_ = status;
  }

  void set_phy_addr(std::array<uint8_t, 2> phy_addr) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    phy_addr_ = phy_addr;
  }

  void set_phy_addr_read_len(std::optional<size_t> len) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    phy_addr_read_len_ = len;
  }

  void set_bmsr_responses(std::deque<uint16_t> responses) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    bmsr_responses_ = std::move(responses);
  }

  void set_default_bmsr(uint16_t bmsr) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    default_bmsr_ = bmsr;
  }

  void set_phy_read_len(std::optional<size_t> len) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    phy_read_len_ = len;
  }

  void set_node_id_read_len(std::optional<size_t> len) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    node_id_read_len_ = len;
  }

  void set_rx_control_read_len(std::optional<size_t> len) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    rx_control_read_len_ = len;
  }

  void set_override_control_in_data(std::optional<std::vector<uint8_t>> data) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    override_control_in_data_ = std::move(data);
  }

  void set_control_in_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    control_in_status_ = status;
  }

  void set_control_out_status(zx_status_t status) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    control_out_status_ = status;
  }

  void set_reset_endpoint_error(std::optional<zx_status_t> error) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    reset_endpoint_error_ = error;
  }

  void set_on_control_in(std::function<void(uint8_t, fit::callback<void()>)> cb) {
    std::lock_guard<std::mutex> lock(custom_lock_);
    on_control_in_ = std::move(cb);
  }

  std::vector<struct ControlTransfer> control_transfers() const {
    std::lock_guard<std::mutex> lock(custom_lock_);
    return control_transfers_;
  }

  size_t ControlTransferCount() const {
    std::lock_guard<std::mutex> lock(custom_lock_);
    return control_transfers_.size();
  }

  uint16_t rx_control_reg() const {
    std::lock_guard<std::mutex> lock(custom_lock_);
    return rx_control_reg_;
  }

  size_t ResetEndpointCount(uint8_t ep_addr) const {
    std::lock_guard<std::mutex> lock(custom_lock_);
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

 private:
  mutable std::mutex custom_lock_;
  std::vector<uint8_t> connect_attempts_ __TA_GUARDED(custom_lock_);
  std::map<uint8_t, zx_status_t> connect_errors_ __TA_GUARDED(custom_lock_);
  std::vector<uint8_t> descriptors_ __TA_GUARDED(custom_lock_);
  zx_status_t get_descriptors_status_ __TA_GUARDED(custom_lock_) = ZX_OK;
  std::vector<struct ControlTransfer> control_transfers_ __TA_GUARDED(custom_lock_);
  std::array<uint8_t, 2> phy_addr_ __TA_GUARDED(custom_lock_) = {0x00, kEmbeddedPhyId};
  std::optional<size_t> phy_addr_read_len_ __TA_GUARDED(custom_lock_);
  std::deque<uint16_t> bmsr_responses_ __TA_GUARDED(custom_lock_);
  uint16_t default_bmsr_ __TA_GUARDED(custom_lock_) = kDefaultPhyBmsr;
  std::optional<size_t> phy_read_len_ __TA_GUARDED(custom_lock_);
  std::array<uint8_t, ETH_MAC_SIZE> mac_addr_ __TA_GUARDED(custom_lock_) = kTestMacAddr;
  std::optional<size_t> node_id_read_len_ __TA_GUARDED(custom_lock_);
  uint16_t rx_control_reg_ __TA_GUARDED(custom_lock_) = 0;
  std::optional<size_t> rx_control_read_len_ __TA_GUARDED(custom_lock_);
  std::optional<std::vector<uint8_t>> override_control_in_data_ __TA_GUARDED(custom_lock_);
  zx_status_t control_in_status_ __TA_GUARDED(custom_lock_) = ZX_OK;
  zx_status_t control_out_status_ __TA_GUARDED(custom_lock_) = ZX_OK;
  std::optional<zx_status_t> reset_endpoint_error_ __TA_GUARDED(custom_lock_);
  std::function<void(uint8_t, fit::callback<void()>)> on_control_in_ __TA_GUARDED(custom_lock_);
  size_t intr_reset_count_ __TA_GUARDED(custom_lock_) = 0;
  size_t bulk_in_reset_count_ __TA_GUARDED(custom_lock_) = 0;
  size_t bulk_out_reset_count_ __TA_GUARDED(custom_lock_) = 0;
};

class Ax88772bTestEnvironment : public fdf_testing::Environment {
 public:
  zx::result<> Serve(fdf::OutgoingDirectory& to_driver_vfs) override {
    async_dispatcher_t* dispatcher = fdf::Dispatcher::GetCurrent()->async_dispatcher();
    if (serve_usb_service_) {
      zx::result<> result = to_driver_vfs.AddService<fuchsia_hardware_usb::UsbService>(
          fuchsia_hardware_usb::UsbService::InstanceHandler({
              .device = usb_fidl_bindings_.CreateHandler(&usb_fidl_provider_, dispatcher,
                                                         fidl::kIgnoreBindingClosure),
          }));
      if (result.is_error()) {
        return result.take_error();
      }
    }
    return zx::ok();
  }

  void set_serve_usb_service(bool serve) { serve_usb_service_ = serve; }
  void CloseUsbBindings(zx_status_t epitaph = ZX_ERR_PEER_CLOSED) {
    usb_fidl_bindings_.CloseAll(epitaph);
  }

  CustomUsbFidlProvider& usb_fidl() { return usb_fidl_provider_; }

 private:
  bool serve_usb_service_ = true;
  // Declare server implementation before its FIDL bindings so bindings tear down first in reverse
  // destruction order.
  CustomUsbFidlProvider usb_fidl_provider_{fdf::Dispatcher::GetCurrent()->async_dispatcher()};
  fidl::ServerBindingGroup<fuchsia_hardware_usb::Usb> usb_fidl_bindings_;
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

CustomFakeEndpoint* GetFakeEndpoint(
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig>& driver_test, uint8_t ep_addr) {
  CustomFakeEndpoint* ep = nullptr;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { ep = &env.usb_fidl().fake_endpoint(ep_addr); });
  return ep;
}

void WaitForClientCloseUnbind(fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig>& driver_test,
                              uint8_t ep_addr) {
  // Pump the foreground dispatcher so EndpointClient::Close()'s AsyncTeardown() closes the client
  // channel before waiting for the server binding on env_dispatcher_ to observe PEER_CLOSED.
  driver_test.runtime().RunUntilIdle();
  GetFakeEndpoint(driver_test, ep_addr)->WaitForUnbind();
}

class Ax88772bDriverTest : public ::testing::Test {
 public:
  void SetUp() override {
    ASSERT_OK(driver_test_.StartDriver().status_value());
    driver_started_ = true;
    // Wait for all 4 initial interrupt requests to arrive at the fake FIDL endpoint.
    Endpoint(kTestIntrEpAddr)->WaitForPendingRequests(asix_88772b::kIntrReqCount);
  }

  void TearDown() override {
    if (driver_started_) {
      ASSERT_OK(StopDriver().status_value());
    }
  }

  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig>& driver_test() { return driver_test_; }
  asix_88772b::Ax88772b* driver() { return driver_test_.driver(); }

  CustomFakeEndpoint* Endpoint(uint8_t ep_addr) { return GetFakeEndpoint(driver_test_, ep_addr); }

  size_t QueryNetbufSize() {
    ethernet_info_t info = {};
    EXPECT_OK(driver()->EthernetImplQuery(0, &info));
    EXPECT_GE(info.netbuf_size, sizeof(ethernet_netbuf_t));
    return info.netbuf_size;
  }

  size_t PendingCount(uint8_t ep_addr) { return Endpoint(ep_addr)->pending_request_count(); }
  size_t TotalQueuedCount(uint8_t ep_addr) { return Endpoint(ep_addr)->TotalQueuedCount(); }
  size_t CancelAllCount(uint8_t ep_addr) { return Endpoint(ep_addr)->CancelAllCount(); }

  size_t ResetEndpointCount(uint8_t ep_addr) {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { count = env.usb_fidl().ResetEndpointCount(ep_addr); });
    return count;
  }

  size_t ControlTransferCount() {
    size_t count = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { count = env.usb_fidl().ControlTransferCount(); });
    return count;
  }

  uint16_t RxControlReg() {
    uint16_t reg = 0;
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { reg = env.usb_fidl().rx_control_reg(); });
    return reg;
  }

  // Completes one pending request on |ep_addr| via OnCompletion and pumps the foreground
  // dispatcher so the driver processes the completion before returning.
  void CompleteRequest(uint8_t ep_addr, zx_status_t status, size_t actual) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, actual);
    });
    driver_test_.runtime().RunUntilIdle();
  }

  void CompleteRequest(uint8_t ep_addr, zx_status_t status, std::vector<uint8_t> data) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).RequestComplete(status, std::move(data));
    });
    driver_test_.runtime().RunUntilIdle();
  }

  void SetOnControlIn(std::function<void(uint8_t, fit::callback<void()>)> cb) {
    driver_test_.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { env.usb_fidl().set_on_control_in(std::move(cb)); });
  }

  void CompleteBatch(uint8_t ep_addr, std::vector<BatchCompletionSpec> specs) {
    driver_test_.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(ep_addr).CompleteBatch(std::move(specs));
    });
    driver_test_.runtime().RunUntilIdle();
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendInterruptStatus(const std::array<uint8_t, asix_88772b::kIntrReqSize>& status_bytes,
                           bool expect_bulk_in_queue = false) {
    CustomFakeEndpoint* intr = Endpoint(kTestIntrEpAddr);
    ASSERT_GE(intr->pending_request_count(), 1u);
    const size_t intr_total_before = intr->TotalQueuedCount();
    CompleteRequest(kTestIntrEpAddr, ZX_OK,
                    std::vector<uint8_t>(status_bytes.begin(), status_bytes.end()));
    intr->WaitForTotalQueued(intr_total_before + 1);
    if (expect_bulk_in_queue) {
      Endpoint(kTestBulkInEpAddr)->WaitForPendingRequests(asix_88772b::kReadReqCount);
    }
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void SendLinkState(bool online, bool expect_bulk_in_queue = false) {
    std::array<uint8_t, asix_88772b::kIntrReqSize> status = {};
    status[2] = online ? 0x01 : 0x00;
    SendInterruptStatus(status, expect_bulk_in_queue);
  }

  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void DeliverBulkInBytes(std::vector<uint8_t> bytes) {
    CustomFakeEndpoint* bulk_in = Endpoint(kTestBulkInEpAddr);
    ASSERT_GE(bulk_in->pending_request_count(), 1u);
    const size_t total_before = bulk_in->TotalQueuedCount();
    CompleteRequest(kTestBulkInEpAddr, ZX_OK, std::move(bytes));
    bulk_in->WaitForTotalQueued(total_before + 1);
  }

  // Verifies a queued bulk OUT FIDL request carries the exact ASIX 4-byte header + payload.
  // Callers must wrap in ASSERT_NO_FATAL_FAILURE.
  void VerifyAsixTxRequestAt(size_t index, const std::vector<uint8_t>& expected_payload) {
    zx::result<std::vector<uint8_t>> wire_bytes =
        Endpoint(kTestBulkOutEpAddr)->ReadPendingRequestDataAt(index);
    ASSERT_OK(wire_bytes.status_value());
    ASSERT_EQ(wire_bytes->size(), expected_payload.size() + asix_88772b::kEthHeaderSize);
    const uint8_t lo = static_cast<uint8_t>(expected_payload.size() & 0xFF);
    const uint8_t hi = static_cast<uint8_t>((expected_payload.size() >> 8) & 0xFF);
    EXPECT_EQ((*wire_bytes)[0], lo);
    EXPECT_EQ((*wire_bytes)[1], hi);
    EXPECT_EQ((*wire_bytes)[2], static_cast<uint8_t>(lo ^ 0xFF));
    EXPECT_EQ((*wire_bytes)[3], static_cast<uint8_t>(hi ^ 0xFF));
    const std::vector<uint8_t> actual_payload(wire_bytes->begin() + asix_88772b::kEthHeaderSize,
                                              wire_bytes->end());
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
// 1. Startup, FIDL Endpoint Init & Hardware Init
// ============================================================================

TEST(Ax88772bStartTest, StartEmbeddedPhyInitializesHardwareAndPublishesChild) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });

  CustomFakeEndpoint* intr_ep = GetFakeEndpoint(driver_test, kTestIntrEpAddr);
  intr_ep->WaitForPendingRequests(asix_88772b::kIntrReqCount);

  std::vector<ControlTransfer> transfers;
  std::vector<uint8_t> connected_eps;
  driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
    transfers = env.usb_fidl().control_transfers();
    connected_eps = env.usb_fidl().connect_attempts();
  });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kEmbeddedPhyId));
  EXPECT_EQ(connected_eps,
            (std::vector<uint8_t>{kTestBulkInEpAddr, kTestBulkOutEpAddr, kTestIntrEpAddr}));
  EXPECT_EQ(intr_ep->pending_request_count(), asix_88772b::kIntrReqCount);
  for (size_t i = 0; i < asix_88772b::kIntrReqCount; ++i) {
    zx::result<size_t> buf_size = intr_ep->PendingRequestBufferSizeAt(i);
    ASSERT_OK(buf_size.status_value());
    EXPECT_EQ(*buf_size, asix_88772b::kIntrReqSize);
  }
  EXPECT_EQ(GetFakeEndpoint(driver_test, kTestBulkInEpAddr)->pending_request_count(), 0u);
  EXPECT_EQ(GetFakeEndpoint(driver_test, kTestBulkOutEpAddr)->pending_request_count(), 0u);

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
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_phy_addr({0x00, kExternalPhyId}); });

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });
  GetFakeEndpoint(driver_test, kTestIntrEpAddr)->WaitForPendingRequests(asix_88772b::kIntrReqCount);

  std::vector<ControlTransfer> transfers;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { transfers = env.usb_fidl().control_transfers(); });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kExternalPhyId));

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(Ax88772bStartTest, StartMdioBmsrPollRetriesUntilNonZero) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  driver_test.RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_bmsr_responses({0x0000, 0x0000, kDefaultPhyBmsr});
  });

  ASSERT_OK(driver_test.StartDriver().status_value());
  auto stop_driver = fit::defer([&] { EXPECT_OK(driver_test.StopDriver().status_value()); });
  GetFakeEndpoint(driver_test, kTestIntrEpAddr)->WaitForPendingRequests(asix_88772b::kIntrReqCount);

  std::vector<ControlTransfer> transfers;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { transfers = env.usb_fidl().control_transfers(); });

  EXPECT_EQ(transfers, ExpectedInitTransfers(kEmbeddedPhyId, /*bmsr_polls=*/3));

  stop_driver.cancel();
  ASSERT_OK(driver_test.StopDriver().status_value());
}

TEST(Ax88772bStartTest, StartMdioBmsrPollTimesOutWhenAlwaysZero) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;

  driver_test.RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_default_bmsr(0x0000); });

  const zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_TIMED_OUT);

  // Rollback must close all 3 previously opened FIDL endpoints cleanly.
  WaitForClientCloseUnbind(driver_test, kTestBulkInEpAddr);
  WaitForClientCloseUnbind(driver_test, kTestBulkOutEpAddr);
  WaitForClientCloseUnbind(driver_test, kTestIntrEpAddr);

  size_t phy_reads = 0;
  driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
    for (const auto& xfer : env.usb_fidl().control_transfers()) {
      if (xfer.is_in && xfer.request == ASIX_REQ_PHY_READ) {
        phy_reads++;
      }
    }
  });
  EXPECT_EQ(phy_reads, 100u);
  EXPECT_EQ(GetFakeEndpoint(driver_test, kTestIntrEpAddr)->pending_request_count(), 0u);

  driver_test.RunInNodeContext(
      [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
}

TEST(Ax88772bStartTest, StartRejectsShortControlReads) {
  struct ShortReadCase {
    const char* name;
    std::function<void(CustomUsbFidlProvider&)> configure;
  };
  const std::array<ShortReadCase, 3> cases = {{
      {
          .name = "ASIX_REQ_PHY_ADDR (1 byte)",
          .configure = [](CustomUsbFidlProvider& usb) { usb.set_phy_addr_read_len(1); },
      },
      {
          .name = "ASIX_REQ_PHY_READ (1 byte)",
          .configure = [](CustomUsbFidlProvider& usb) { usb.set_phy_read_len(1); },
      },
      {
          .name = "ASIX_REQ_NODE_ID_READ (4 bytes)",
          .configure = [](CustomUsbFidlProvider& usb) { usb.set_node_id_read_len(4); },
      },
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext(
        [&](Ax88772bTestEnvironment& env) { test_case.configure(env.usb_fidl()); });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_IO);

    WaitForClientCloseUnbind(driver_test, kTestBulkInEpAddr);
    WaitForClientCloseUnbind(driver_test, kTestBulkOutEpAddr);
    WaitForClientCloseUnbind(driver_test, kTestIntrEpAddr);
    EXPECT_EQ(GetFakeEndpoint(driver_test, kTestIntrEpAddr)->pending_request_count(), 0u);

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
      env.usb_fidl().set_descriptors(test_case.descriptors);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NOT_SUPPORTED);

    size_t control_count = 0;
    std::vector<uint8_t> connected_eps;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      control_count = env.usb_fidl().ControlTransferCount();
      connected_eps = env.usb_fidl().connect_attempts();
    });
    EXPECT_EQ(control_count, 0u);
    EXPECT_TRUE(connected_eps.empty());
  }
}

TEST(Ax88772bStartTest, StartFailsWhenGetDescriptorsReturnsError) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_get_descriptors_status(ZX_ERR_BAD_STATE);
  });

  const zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_BAD_STATE);

  size_t control_count = 0;
  std::vector<uint8_t> connected_eps;
  driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
    control_count = env.usb_fidl().ControlTransferCount();
    connected_eps = env.usb_fidl().connect_attempts();
  });
  EXPECT_EQ(control_count, 0u);
  EXPECT_TRUE(connected_eps.empty());
}

TEST(Ax88772bStartTest, StartFailsWhenUsbServiceNotServed) {
  fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
  driver_test.RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.set_serve_usb_service(false); });

  const zx::result<> start_result = driver_test.StartDriver();
  if (start_result.is_ok()) {
    EXPECT_OK(driver_test.StopDriver().status_value());
  }
  EXPECT_STATUS(start_result.status_value(), ZX_ERR_PEER_CLOSED);

  size_t control_count = 0;
  driver_test.RunInEnvironmentTypeContext(
      [&](Ax88772bTestEnvironment& env) { control_count = env.usb_fidl().ControlTransferCount(); });
  EXPECT_EQ(control_count, 0u);
  driver_test.RunInNodeContext(
      [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
}

TEST(Ax88772bStartTest, StartFailsWhenConnectToEndpointErrorsAndRollsBack) {
  struct ConnectFailureCase {
    const char* name;
    uint8_t fail_ep;
    std::vector<uint8_t> expected_attempts;
    std::vector<uint8_t> expected_rolled_back_eps;
  };
  const std::array<ConnectFailureCase, 2> cases = {{
      {
          .name = "bulk OUT ConnectToEndpoint fails",
          .fail_ep = kTestBulkOutEpAddr,
          .expected_attempts = {kTestBulkInEpAddr, kTestBulkOutEpAddr},
          .expected_rolled_back_eps = {kTestBulkInEpAddr},
      },
      {
          .name = "interrupt ConnectToEndpoint fails",
          .fail_ep = kTestIntrEpAddr,
          .expected_attempts = {kTestBulkInEpAddr, kTestBulkOutEpAddr, kTestIntrEpAddr},
          .expected_rolled_back_eps = {kTestBulkInEpAddr, kTestBulkOutEpAddr},
      },
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_fidl().set_connect_error(test_case.fail_ep, ZX_ERR_IO);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    // EndpointClient::Init maps ConnectToEndpoint FIDL domain errors to ZX_ERR_INTERNAL.
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_INTERNAL);

    for (uint8_t ep_addr : test_case.expected_rolled_back_eps) {
      WaitForClientCloseUnbind(driver_test, ep_addr);
      CustomFakeEndpoint* ep = GetFakeEndpoint(driver_test, ep_addr);
      EXPECT_EQ(ep->ConnectCount(), 1u);
      EXPECT_EQ(ep->UnbindCount(), 1u);
    }

    size_t control_count = 0;
    std::vector<uint8_t> attempts;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      control_count = env.usb_fidl().ControlTransferCount();
      attempts = env.usb_fidl().connect_attempts();
    });
    EXPECT_EQ(attempts, test_case.expected_attempts);
    EXPECT_EQ(control_count, 0u);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
  }
}

TEST(Ax88772bStartTest, StartFailsWhenRegisterVmosReturnsFewerVmosAndRollsBack) {
  struct RegisterVmoFailureCase {
    const char* name;
    uint8_t fail_ep;
    size_t max_vmos;
    std::vector<uint8_t> expected_rolled_back_eps;
  };
  const std::array<RegisterVmoFailureCase, 2> cases = {{
      {
          .name = "bulk OUT partial RegisterVmos (2 of 4)",
          .fail_ep = kTestBulkOutEpAddr,
          .max_vmos = 2,
          .expected_rolled_back_eps = {kTestBulkInEpAddr, kTestBulkOutEpAddr},
      },
      {
          .name = "interrupt empty RegisterVmos (0 of 4)",
          .fail_ep = kTestIntrEpAddr,
          .max_vmos = 0,
          .expected_rolled_back_eps = {kTestBulkInEpAddr, kTestBulkOutEpAddr, kTestIntrEpAddr},
      },
  }};

  for (const auto& test_case : cases) {
    SCOPED_TRACE(test_case.name);
    fdf_testing::ForegroundDriverTest<Ax88772bFixtureConfig> driver_test;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(test_case.fail_ep).set_max_registered_vmos(test_case.max_vmos);
    });

    const zx::result<> start_result = driver_test.StartDriver();
    if (start_result.is_ok()) {
      EXPECT_OK(driver_test.StopDriver().status_value());
    }
    EXPECT_STATUS(start_result.status_value(), ZX_ERR_NO_MEMORY);

    for (uint8_t ep_addr : test_case.expected_rolled_back_eps) {
      WaitForClientCloseUnbind(driver_test, ep_addr);
      CustomFakeEndpoint* ep = GetFakeEndpoint(driver_test, ep_addr);
      EXPECT_EQ(ep->UnbindCount(), 1u);
    }

    size_t control_count = 0;
    driver_test.RunInEnvironmentTypeContext([&](Ax88772bTestEnvironment& env) {
      control_count = env.usb_fidl().ControlTransferCount();
    });
    EXPECT_EQ(control_count, 0u);
    driver_test.RunInNodeContext(
        [](fdf_testing::TestNode& root) { EXPECT_TRUE(root.children().empty()); });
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
                .RunOnBackgroundDispatcherSync([client_end = std::move(compat_client_end.value()),
                                                process_koid = process_info.koid,
                                                &banjo_result]() mutable {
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
                  banjo_result = zx::ok(ethernet_impl_protocol_t{
                      .ops = reinterpret_cast<OpsType>(result.value().value()->ops),
                      .ctx = reinterpret_cast<void*>(result.value().value()->context),
                  });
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
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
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
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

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
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);
  }

  // Going online while stopped must not invoke the cleared ethernet_ifc.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  EXPECT_EQ(ifc.status_history.size(), 1u);

  // Re-starting while online succeeds and immediately notifies ETHERNET_STATUS_ONLINE.
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);

  // QueueTx succeeds again once Ethernet is restarted.
  for (size_t i = 0; i < asix_88772b::kWriteReqCount; ++i) {
    CompleteRequest(kTestBulkOutEpAddr, ZX_OK, size_t{36});
  }
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
  {
    TxOp restarted_op;
    driver()->EthernetImplQueueTx(0, restarted_op.Init(netbuf_size, MakePayload(32, 0x03)),
                                  TxOp::Callback, &restarted_op);
    ASSERT_TRUE(restarted_op.status.has_value());
    EXPECT_OK(restarted_op.status.value());
    Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 1u);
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
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_rx_control_read_len(1); });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_rx_control_read_len(std::nullopt); });

  // Oversized ControlIn response returns ZX_ERR_IO without overflowing the destination buffer.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_override_control_in_data(std::vector<uint8_t>{0x01, 0x02, 0x03, 0x04});
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO);
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_override_control_in_data(std::nullopt);
  });

  // ControlIn error propagates cleanly.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_control_in_status(ZX_ERR_IO_REFUSED);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_REFUSED);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_control_in_status(ZX_OK); });

  // ControlOut error propagates cleanly.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_control_out_status(ZX_ERR_IO_OVERRUN);
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_IO_OVERRUN);
  driver_test().RunInEnvironmentTypeContext(
      [](Ax88772bTestEnvironment& env) { env.usb_fidl().set_control_out_status(ZX_OK); });

  // Closing the Usb channel after ControlIn replies exercises ControlOut's transport-error path.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_on_control_in([&env](uint8_t request, fit::callback<void()> complete) {
      complete();
      if (request == ASIX_REQ_RX_CONTROL_READ) {
        env.CloseUsbBindings(ZX_ERR_PEER_CLOSED);
      }
    });
  });
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_PEER_CLOSED);
  SetOnControlIn(nullptr);

  // Subsequent ControlIn also propagates ZX_ERR_PEER_CLOSED cleanly.
  EXPECT_STATUS(driver()->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0),
                ZX_ERR_PEER_CLOSED);
}

TEST_F(Ax88772bDriverTest, ResetEndpointErrorsDoNotBlockRecovery) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(/*online=*/true, /*expect_bulk_in_queue=*/true));

  // ZX_ERR_INVALID_ARGS (non-stalled xHCI ring) is treated as recoverable and requeues.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_reset_endpoint_error(ZX_ERR_INVALID_ARGS);
  });
  {
    const size_t resets_before = ResetEndpointCount(kTestBulkInEpAddr);
    const size_t total_before = TotalQueuedCount(kTestBulkInEpAddr);
    CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
    Endpoint(kTestBulkInEpAddr)->WaitForTotalQueued(total_before + 1);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before + 1);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // Domain errors other than ZX_ERR_INVALID_ARGS (including normalized ZX_OK) park requests
  // across bulk IN, interrupt, and bulk OUT without requeueing or submitting pending TX ops.
  for (const zx_status_t err : {ZX_ERR_IO, ZX_OK}) {
    SCOPED_TRACE(zx_status_get_string(err));
    driver_test().RunInEnvironmentTypeContext(
        [err](Ax88772bTestEnvironment& env) { env.usb_fidl().set_reset_endpoint_error(err); });

    const size_t bulk_in_resets = ResetEndpointCount(kTestBulkInEpAddr);
    const size_t bulk_in_total = TotalQueuedCount(kTestBulkInEpAddr);
    const size_t bulk_in_pending = PendingCount(kTestBulkInEpAddr);
    CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), bulk_in_resets + 1);
    EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), bulk_in_total);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), bulk_in_pending - 1);

    const size_t intr_resets = ResetEndpointCount(kTestIntrEpAddr);
    const size_t intr_total = TotalQueuedCount(kTestIntrEpAddr);
    const size_t intr_pending = PendingCount(kTestIntrEpAddr);
    CompleteRequest(kTestIntrEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), intr_resets + 1);
    EXPECT_EQ(TotalQueuedCount(kTestIntrEpAddr), intr_total);
    EXPECT_EQ(PendingCount(kTestIntrEpAddr), intr_pending - 1);
  }

  // Bulk OUT parks the write request and does not submit pending TX ops onto a stalled ring.
  const size_t netbuf_size = QueryNetbufSize();
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(48, static_cast<uint8_t>(0x10 + i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  TxOp pending_op;
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(48, 0x99)),
                                TxOp::Callback, &pending_op);
  EXPECT_FALSE(pending_op.status.has_value());

  const size_t bulk_out_resets = ResetEndpointCount(kTestBulkOutEpAddr);
  const size_t bulk_out_total = TotalQueuedCount(kTestBulkOutEpAddr);
  CompleteRequest(kTestBulkOutEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
  EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), bulk_out_resets + 1);
  EXPECT_EQ(TotalQueuedCount(kTestBulkOutEpAddr), bulk_out_total);
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount - 1);
  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_STATUS(pending_op.status.value(), ZX_ERR_UNAVAILABLE);

  // Subsequent QueueTx and trailing completions do not submit onto or re-reset the aborted EP.
  TxOp post_abort_op;
  driver()->EthernetImplQueueTx(0, post_abort_op.Init(netbuf_size, MakePayload(48, 0xAA)),
                                TxOp::Callback, &post_abort_op);
  ASSERT_TRUE(post_abort_op.status.has_value());
  EXPECT_STATUS(post_abort_op.status.value(), ZX_ERR_UNAVAILABLE);
  EXPECT_EQ(TotalQueuedCount(kTestBulkOutEpAddr), bulk_out_total);

  CompleteRequest(kTestBulkOutEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
  EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), bulk_out_resets + 1);
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount - 2);

  driver()->EthernetImplStop();

  // Transport-level FIDL error (PEER_CLOSED) on ResetEndpoint also parks requests instead of
  // spinning on the still-open Endpoint channels.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().set_reset_endpoint_error(std::nullopt);
    env.CloseUsbBindings(ZX_ERR_PEER_CLOSED);
  });
  const size_t bulk_in_total_before_close = TotalQueuedCount(kTestBulkInEpAddr);
  const size_t bulk_in_pending_before_close = PendingCount(kTestBulkInEpAddr);
  CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
  EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), bulk_in_total_before_close);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), bulk_in_pending_before_close - 1);

  const size_t intr_total_before_close = TotalQueuedCount(kTestIntrEpAddr);
  const size_t intr_pending_before_close = PendingCount(kTestIntrEpAddr);
  CompleteRequest(kTestIntrEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
  EXPECT_EQ(TotalQueuedCount(kTestIntrEpAddr), intr_total_before_close);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), intr_pending_before_close - 1);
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
  ASSERT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
  ASSERT_EQ(PendingCount(kTestBulkInEpAddr), 0u);

  // Short interrupt packet (< 8 bytes) is ignored cleanly and the interrupt request is re-queued.
  {
    const size_t intr_total_before = TotalQueuedCount(kTestIntrEpAddr);
    CompleteRequest(kTestIntrEpAddr, ZX_OK, std::vector<uint8_t>{0x00, 0x00, 0x01, 0x00});
    Endpoint(kTestIntrEpAddr)->WaitForTotalQueued(intr_total_before + 1);
  }
  EXPECT_EQ(ifc.status_history.size(), 1u);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Offline -> online notifies ETHERNET_STATUS_ONLINE, queues all 8 bulk IN reads, and re-queues
  // the interrupt request.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history[1], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Identical repeated status packet emits no duplicate status notification.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true));
  EXPECT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Online -> offline notifies 0; subsequent completing bulk IN requests park in bulk_in_ep_'s
  // free pool instead of re-queueing.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(false));
  ASSERT_EQ(ifc.status_history.size(), 3u);
  EXPECT_EQ(ifc.status_history[2], 0u);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  const size_t bulk_in_total_before = TotalQueuedCount(kTestBulkInEpAddr);
  for (size_t i = 0; i < asix_88772b::kReadReqCount; ++i) {
    CompleteRequest(kTestBulkInEpAddr, ZX_OK, size_t{0});
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1 - i);
  }
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), bulk_in_total_before);

  // Returning online re-queues all 8 parked requests.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(ifc.status_history.size(), 4u);
  EXPECT_EQ(ifc.status_history[3], ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
}

TEST_F(Ax88772bDriverTest, InterruptCompleteStallRecoveryResetsEndpointAndRequeues) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  ASSERT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
  ASSERT_EQ(ResetEndpointCount(kTestIntrEpAddr), 0u);

  for (zx_status_t err : {ZX_ERR_IO_REFUSED, ZX_ERR_IO_INVALID}) {
    SCOPED_TRACE(zx_status_get_string(err));
    const size_t resets_before = ResetEndpointCount(kTestIntrEpAddr);
    const size_t total_before = TotalQueuedCount(kTestIntrEpAddr);
    CompleteRequest(kTestIntrEpAddr, err, size_t{0});
    Endpoint(kTestIntrEpAddr)->WaitForTotalQueued(total_before + 1);

    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), resets_before + 1);
    EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);
    EXPECT_EQ(ifc.status_history.size(), 1u);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  }

  // Subsequent normal interrupt status still transitions online cleanly.
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(ifc.status_history.size(), 2u);
  EXPECT_EQ(ifc.status_history.back(), ETHERNET_STATUS_ONLINE);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // Non-retryable errors park interrupt requests without requeueing or calling ResetEndpoint.
  const size_t resets_before_non_retryable = ResetEndpointCount(kTestIntrEpAddr);
  size_t expected_intr_pending = asix_88772b::kIntrReqCount;
  for (zx_status_t err : {ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    CompleteRequest(kTestIntrEpAddr, err, size_t{0});
    --expected_intr_pending;
    EXPECT_EQ(PendingCount(kTestIntrEpAddr), expected_intr_pending);
    EXPECT_EQ(ResetEndpointCount(kTestIntrEpAddr), resets_before_non_retryable);
  }
}

TEST_F(Ax88772bDriverTest, InterruptBatchedCompletionsProcessedInOrder) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_EQ(ifc.status_history.size(), 1u);
  ASSERT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  const std::vector<uint8_t> online_pkt = {0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x00, 0x00};
  const std::vector<uint8_t> offline_pkt = {0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00};

  const size_t intr_total_before = TotalQueuedCount(kTestIntrEpAddr);
  CompleteBatch(kTestIntrEpAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = online_pkt},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = online_pkt},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = offline_pkt},
                });

  Endpoint(kTestIntrEpAddr)->WaitForTotalQueued(intr_total_before + 3);
  Endpoint(kTestBulkInEpAddr)->WaitForPendingRequests(asix_88772b::kReadReqCount);

  EXPECT_EQ(ifc.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), asix_88772b::kIntrReqCount);

  // Because the final state in the batch is offline, completing all 8 bulk IN reads parks them.
  const size_t bulk_in_total_before = TotalQueuedCount(kTestBulkInEpAddr);
  std::vector<BatchCompletionSpec> park_batch(
      asix_88772b::kReadReqCount,
      BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{0}});
  CompleteBatch(kTestBulkInEpAddr, std::move(park_batch));
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), bulk_in_total_before);
}

// ============================================================================
// 4. RX Framing & Error Recovery
// ============================================================================

TEST_F(Ax88772bDriverTest, RxFramingSingleCoalescedOddBoundaryAndMalformed) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // 1. Single Ethernet frame delivered with exact payload bytes and length.
  {
    const std::vector<uint8_t> frame = MakePayload(60, 0x10);
    std::vector<uint8_t> bulk_in;
    AppendAsixRxFrame(bulk_in, frame);
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bulk_in)));

    ASSERT_EQ(ifc.received_frames.size(), 1u);
    EXPECT_EQ(ifc.received_frames[0], frame);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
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
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bulk_in)));

    ASSERT_EQ(ifc.received_frames.size(), 4u);
    EXPECT_EQ(ifc.received_frames[0], frame1);
    EXPECT_EQ(ifc.received_frames[1], frame2);
    EXPECT_EQ(ifc.received_frames[2], frame3);
    EXPECT_EQ(ifc.received_frames[3], frame4);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 3. Odd-length frame ending at exact buffer end (no trailing alignment byte; exercises len == 0
  //    guard without reading past buffer end).
  {
    ifc.received_frames.clear();
    const std::vector<uint8_t> odd_frame = MakePayload(17, 0xA5);
    std::vector<uint8_t> bulk_in;
    AppendAsixRxFrame(bulk_in, odd_frame, /*append_odd_pad=*/false);
    ASSERT_EQ(bulk_in.size(), asix_88772b::kEthHeaderSize + odd_frame.size());
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bulk_in)));

    ASSERT_EQ(ifc.received_frames.size(), 1u);
    EXPECT_EQ(ifc.received_frames[0], odd_frame);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 4. Malformed framing: mismatched header complement (length1 != length2) drops safely.
  {
    ifc.received_frames.clear();
    std::vector<uint8_t> bad_complement = {0x10, 0x00, 0x00, 0x00};
    const std::vector<uint8_t> payload = MakePayload(16, 0x33);
    bad_complement.insert(bad_complement.end(), payload.begin(), payload.end());
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bad_complement)));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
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
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(truncated)));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 6. Transfer with only header bytes (len <= kEthHeaderSize) drops safely.
  {
    ifc.received_frames.clear();
    ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::vector<uint8_t>{0x00, 0x00, 0xFF, 0xFF}));

    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }
}

TEST_F(Ax88772bDriverTest, RxDropsOversizedAndMalformedFidlCompletions) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  // 1. Over-reported transfer_size (> kUsbBufInSize) with a valid frame staged in the VMO must be
  //    rejected before parsing or invoking ethernet_ifc_recv, and the request must be re-queued.
  {
    std::vector<uint8_t> valid_frame;
    AppendAsixRxFrame(valid_frame, MakePayload(32, 0x55));
    const size_t total_before = TotalQueuedCount(kTestBulkInEpAddr);
    CompleteBatch(kTestBulkInEpAddr, {BatchCompletionSpec{
                                         .status = ZX_OK,
                                         .actual_or_data = std::move(valid_frame),
                                         .override_transfer_size = asix_88772b::kUsbBufInSize + 16,
                                     }});
    Endpoint(kTestBulkInEpAddr)->WaitForTotalQueued(total_before + 1);
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 2. Synthetic completion missing its request field is ignored safely without crashing.
  {
    driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
      env.usb_fidl().fake_endpoint(kTestBulkInEpAddr).SendCompletionWithoutRequest(ZX_OK, 32);
    });
    driver_test().runtime().RunUntilIdle();
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // 3. Completion with empty request.data drops safely without delivering corrupt frames or
  //    returning the malformed request to the pool.
  {
    CompleteBatch(kTestBulkInEpAddr, {BatchCompletionSpec{
                                         .status = ZX_OK,
                                         .actual_or_data = size_t{32},
                                         .request_data_mutation = RequestDataMutation::kClear,
                                     }});
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1);
  }

  // 4. Completion with absent request.data (std::nullopt) drops safely without calling PutRequest
  //    (preventing UB in EndpointClient::Close()).
  {
    CompleteBatch(kTestBulkInEpAddr, {BatchCompletionSpec{
                                         .status = ZX_OK,
                                         .actual_or_data = size_t{32},
                                         .request_data_mutation = RequestDataMutation::kUnset,
                                     }});
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 2);
  }

  // 5. Completion with an unregistered vmo_id drops safely without poisoning the pool.
  {
    CompleteBatch(kTestBulkInEpAddr, {BatchCompletionSpec{
                                         .status = ZX_OK,
                                         .actual_or_data = size_t{32},
                                         .override_vmo_id = uint64_t{9999},
                                     }});
    EXPECT_TRUE(ifc.received_frames.empty());
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 3);
  }

  // 6. Normal RX delivery continues cleanly on the remaining bulk IN requests.
  const std::vector<uint8_t> payload = MakePayload(24, 0x99);
  std::vector<uint8_t> bulk_in;
  AppendAsixRxFrame(bulk_in, payload);
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bulk_in)));
  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], payload);

  // 7. StopDriver() tears down EndpointClient cleanly with no crash or UB.
  ASSERT_OK(StopDriver().status_value());
  WaitForClientCloseUnbind(driver_test(), kTestIntrEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkInEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkOutEpAddr);
}

TEST_F(Ax88772bDriverTest, RxBatchedCompletionsDeliverAllFramesAndRequeue) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);

  const std::vector<uint8_t> frame1 = MakePayload(20, 0x11);
  const std::vector<uint8_t> frame2 = MakePayload(17, 0x22);  // odd length at buffer end
  const std::vector<uint8_t> frame3a = MakePayload(15, 0x33);
  const std::vector<uint8_t> frame3b = MakePayload(18, 0x44);

  std::vector<uint8_t> buf1;
  AppendAsixRxFrame(buf1, frame1);
  std::vector<uint8_t> buf2;
  AppendAsixRxFrame(buf2, frame2, /*append_odd_pad=*/false);
  std::vector<uint8_t> buf3;
  AppendAsixRxFrame(buf3, frame3a, /*append_odd_pad=*/true);
  AppendAsixRxFrame(buf3, frame3b, /*append_odd_pad=*/false);

  const size_t total_before = TotalQueuedCount(kTestBulkInEpAddr);
  CompleteBatch(kTestBulkInEpAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = std::move(buf1)},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = std::move(buf2)},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = std::move(buf3)},
                });
  Endpoint(kTestBulkInEpAddr)->WaitForTotalQueued(total_before + 3);

  ASSERT_EQ(ifc.received_frames.size(), 4u);
  EXPECT_EQ(ifc.received_frames[0], frame1);
  EXPECT_EQ(ifc.received_frames[1], frame2);
  EXPECT_EQ(ifc.received_frames[2], frame3a);
  EXPECT_EQ(ifc.received_frames[3], frame3b);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
}

TEST_F(Ax88772bDriverTest, RxErrorPathsResetEndpointIncrementDelayCappedAndParkOnTerminal) {
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  EXPECT_EQ(driver()->rx_endpoint_delay(), 0u);

  // ZX_ERR_IO_REFUSED resets bulk IN and requeues without changing rx_endpoint_delay.
  {
    const size_t total_before = TotalQueuedCount(kTestBulkInEpAddr);
    CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
    Endpoint(kTestBulkInEpAddr)->WaitForTotalQueued(total_before + 1);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u);
    EXPECT_EQ(driver()->rx_endpoint_delay(), 0u);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }

  // ZX_ERR_IO_INVALID increments rx_endpoint_delay by kEthernetRecvDelay up to
  // kEthernetMaxRecvDelay and resets bulk IN on every error.
  constexpr size_t kInvalidIterations = 12;
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    const size_t total_before = TotalQueuedCount(kTestBulkInEpAddr);
    CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_INVALID, size_t{0});
    Endpoint(kTestBulkInEpAddr)->WaitForTotalQueued(total_before + 1);
    const uint64_t expected_delay =
        std::min<uint64_t>(i * asix_88772b::kEthernetRecvDelay, asix_88772b::kEthernetMaxRecvDelay);
    EXPECT_EQ(driver()->rx_endpoint_delay(), expected_delay);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), 1u + i);
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount);
  }
  EXPECT_EQ(driver()->rx_endpoint_delay(), asix_88772b::kEthernetMaxRecvDelay);

  // ZX_ERR_IO_NOT_PRESENT and ZX_ERR_CANCELED park the request without requeueing or calling
  // ResetEndpoint.
  const size_t resets_before_terminal = ResetEndpointCount(kTestBulkInEpAddr);
  const size_t total_before_terminal = TotalQueuedCount(kTestBulkInEpAddr);
  CompleteRequest(kTestBulkInEpAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 1);
  EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);

  CompleteRequest(kTestBulkInEpAddr, ZX_ERR_CANCELED, size_t{0});
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), asix_88772b::kReadReqCount - 2);
  EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);
  EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), total_before_terminal);

  // Non-retryable errors also park the request without requeueing or calling ResetEndpoint.
  size_t expected_rx_pending = asix_88772b::kReadReqCount - 2;
  for (zx_status_t err : {ZX_ERR_INVALID_ARGS, ZX_ERR_NOT_SUPPORTED, ZX_ERR_INTERNAL}) {
    CompleteRequest(kTestBulkInEpAddr, err, size_t{0});
    --expected_rx_pending;
    EXPECT_EQ(PendingCount(kTestBulkInEpAddr), expected_rx_pending);
    EXPECT_EQ(ResetEndpointCount(kTestBulkInEpAddr), resets_before_terminal);
  }
  EXPECT_EQ(TotalQueuedCount(kTestBulkInEpAddr), total_before_terminal);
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

    Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);
    ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(0, payload));
    CompleteRequest(kTestBulkOutEpAddr, ZX_OK, payload.size() + asix_88772b::kEthHeaderSize);
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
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
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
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
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  // 4. Exhausting all 4 write requests queues the 5th and 6th TX ops in FIFO order.
  const std::vector<uint8_t> payload5 = MakePayload(55, 0x55);
  const std::vector<uint8_t> payload6 = MakePayload(66, 0x66);
  TxOp op5;
  TxOp op6;
  driver()->EthernetImplQueueTx(0, op5.Init(netbuf_size, payload5), TxOp::Callback, &op5);
  driver()->EthernetImplQueueTx(0, op6.Init(netbuf_size, payload6), TxOp::Callback, &op6);
  EXPECT_FALSE(op5.status.has_value());
  EXPECT_FALSE(op6.status.has_value());
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Completing the 1st USB write request immediately reuses it to transmit op5 (FIFO).
  {
    const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
    CompleteRequest(kTestBulkOutEpAddr, ZX_OK, initial_sizes[0] + asix_88772b::kEthHeaderSize);
    Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 1);
  }
  ASSERT_TRUE(op5.status.has_value());
  EXPECT_OK(op5.status.value());
  EXPECT_FALSE(op6.status.has_value());
  ASSERT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Completing the 2nd USB write request immediately reuses it to transmit op6.
  {
    const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
    CompleteRequest(kTestBulkOutEpAddr, ZX_OK, initial_sizes[1] + asix_88772b::kEthHeaderSize);
    Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 1);
  }
  ASSERT_TRUE(op6.status.has_value());
  EXPECT_OK(op6.status.value());
  ASSERT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);

  // Pending bulk OUT requests now hold [op3, op4, op5, op6] in strict FIFO order.
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(2, payload5));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(3, payload6));

  for (size_t i = 0; i < asix_88772b::kWriteReqCount; ++i) {
    CompleteRequest(kTestBulkOutEpAddr, ZX_OK, size_t{0});
  }
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, TxBatchedCompletionsDrainMultiplePendingOpsInFifoOrder) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  std::array<TxOp, asix_88772b::kWriteReqCount> initial_ops;
  for (size_t i = 0; i < initial_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, initial_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))),
        TxOp::Callback, &initial_ops[i]);
    ASSERT_TRUE(initial_ops[i].status.has_value());
    EXPECT_OK(initial_ops[i].status.value());
  }
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  const std::vector<uint8_t> payload5 = MakePayload(50, 0x51);
  const std::vector<uint8_t> payload6 = MakePayload(60, 0x62);
  const std::vector<uint8_t> payload7 = MakePayload(70, 0x73);
  TxOp op5;
  TxOp op6;
  TxOp op7;
  driver()->EthernetImplQueueTx(0, op5.Init(netbuf_size, payload5), TxOp::Callback, &op5);
  driver()->EthernetImplQueueTx(0, op6.Init(netbuf_size, payload6), TxOp::Callback, &op6);
  driver()->EthernetImplQueueTx(0, op7.Init(netbuf_size, payload7), TxOp::Callback, &op7);

  // Complete 2 bulk OUT requests in a single OnCompletion FIDL batch -> drains op5 and op6 in FIFO
  // order while leaving op7 queued.
  const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
  CompleteBatch(kTestBulkOutEpAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{36}},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{36}},
                });
  Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 2);

  ASSERT_TRUE(op5.status.has_value());
  EXPECT_OK(op5.status.value());
  ASSERT_TRUE(op6.status.has_value());
  EXPECT_OK(op6.status.value());
  EXPECT_FALSE(op7.status.has_value());
  ASSERT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(2, payload5));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(3, payload6));

  // Complete 1 more request -> drains op7.
  CompleteRequest(kTestBulkOutEpAddr, ZX_OK, size_t{36});
  Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 3);
  ASSERT_TRUE(op7.status.has_value());
  EXPECT_OK(op7.status.value());
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(3, payload7));
}

TEST_F(Ax88772bDriverTest, TxErrorPathsResetEndpointIncrementDelayCappedAndParkOnDisconnect) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  EXPECT_EQ(driver()->tx_endpoint_delay(), 0u);

  auto queue_single_tx = [&](uint8_t seed) {
    const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
    TxOp op;
    driver()->EthernetImplQueueTx(0, op.Init(netbuf_size, MakePayload(32, seed)), TxOp::Callback,
                                  &op);
    ASSERT_TRUE(op.status.has_value());
    ASSERT_OK(op.status.value());
    Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 1);
  };

  // ZX_ERR_IO_REFUSED calls ResetEndpoint(bulk_out) without incrementing tx_endpoint_delay.
  ASSERT_NO_FATAL_FAILURE(queue_single_tx(0x01));
  CompleteRequest(kTestBulkOutEpAddr, ZX_ERR_IO_REFUSED, size_t{0});
  EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), 1u);
  EXPECT_EQ(driver()->tx_endpoint_delay(), 0u);

  // ZX_ERR_IO_INVALID increments tx_endpoint_delay capped at kEthernetMaxTransmitDelay and calls
  // ResetEndpoint(bulk_out).
  constexpr size_t kInvalidIterations = 12;
  for (size_t i = 1; i <= kInvalidIterations; ++i) {
    ASSERT_NO_FATAL_FAILURE(queue_single_tx(static_cast<uint8_t>(i)));
    CompleteRequest(kTestBulkOutEpAddr, ZX_ERR_IO_INVALID, size_t{0});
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
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  TxOp pending_op;
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(48, 0x99)),
                                TxOp::Callback, &pending_op);
  EXPECT_FALSE(pending_op.status.has_value());

  const size_t resets_before_disconnect = ResetEndpointCount(kTestBulkOutEpAddr);
  const size_t total_before_disconnect = TotalQueuedCount(kTestBulkOutEpAddr);
  CompleteRequest(kTestBulkOutEpAddr, ZX_ERR_IO_NOT_PRESENT, size_t{0});
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount - 1);
  EXPECT_EQ(TotalQueuedCount(kTestBulkOutEpAddr), total_before_disconnect);
  EXPECT_EQ(ResetEndpointCount(kTestBulkOutEpAddr), resets_before_disconnect);
  EXPECT_FALSE(pending_op.status.has_value());

  // Cleanly drain the pending op via EthernetImplStop.
  driver()->EthernetImplStop();
  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_STATUS(pending_op.status.value(), ZX_ERR_UNAVAILABLE);
}

TEST_F(Ax88772bDriverTest, TxReentrantFromRecvAndTxCompletionDoesNotDeadlock) {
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
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));

  std::vector<uint8_t> bulk_in;
  AppendAsixRxFrame(bulk_in, rx_payload);
  ASSERT_NO_FATAL_FAILURE(DeliverBulkInBytes(std::move(bulk_in)));

  ASSERT_EQ(ifc.received_frames.size(), 1u);
  EXPECT_EQ(ifc.received_frames[0], rx_payload);
  ASSERT_TRUE(reply_op.status.has_value());
  EXPECT_OK(reply_op.status.value());

  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(0, reply_payload));
  CompleteRequest(kTestBulkOutEpAddr, ZX_OK, reply_payload.size() + asix_88772b::kEthHeaderSize);

  // Also verify calling EthernetImplQueueTx synchronously from inside a drained pending TX
  // completion callback (invoked from WriteComplete -> TransmitAndDrain) does not deadlock.
  std::array<TxOp, asix_88772b::kWriteReqCount> fill_ops;
  for (size_t i = 0; i < fill_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, fill_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))), TxOp::Callback,
        &fill_ops[i]);
    ASSERT_TRUE(fill_ops[i].status.has_value());
    EXPECT_OK(fill_ops[i].status.value());
  }
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  TxOp pending_op;
  TxOp reentrant_op;
  struct ReentrantCtx {
    asix_88772b::Ax88772b* drv;
    size_t netbuf_size;
    TxOp* pending_op;
    TxOp* reentrant_op;
  } ctx = {
      .drv = driver(),
      .netbuf_size = netbuf_size,
      .pending_op = &pending_op,
      .reentrant_op = &reentrant_op,
  };
  auto reentrant_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
    auto* c = static_cast<ReentrantCtx*>(cookie);
    c->pending_op->status = status;
    c->drv->EthernetImplQueueTx(0, c->reentrant_op->Init(c->netbuf_size, MakePayload(28, 0xEE)),
                                TxOp::Callback, c->reentrant_op);
  };
  driver()->EthernetImplQueueTx(0, pending_op.Init(netbuf_size, MakePayload(28, 0xDD)),
                                reentrant_cb, &ctx);
  EXPECT_FALSE(pending_op.status.has_value());

  const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
  CompleteRequest(kTestBulkOutEpAddr, ZX_OK, size_t{36});
  Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 1);

  ASSERT_TRUE(pending_op.status.has_value());
  EXPECT_OK(pending_op.status.value());
  EXPECT_FALSE(reentrant_op.status.has_value());  // Queued in pending_tx_queue_ cleanly.
  driver()->EthernetImplStop();
  ASSERT_TRUE(reentrant_op.status.has_value());
  EXPECT_STATUS(reentrant_op.status.value(), ZX_ERR_UNAVAILABLE);
}

TEST_F(Ax88772bDriverTest, TxMalformedCompletionsDropBadRequestsWithoutWipingPendingQueue) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  // Exhaust all 4 write requests.
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  // Queue 2 valid pending TX ops in pending_tx_queue_.
  const std::vector<uint8_t> payload1 = MakePayload(52, 0xA1);
  const std::vector<uint8_t> payload2 = MakePayload(60, 0xB2);
  TxOp pending_op1;
  TxOp pending_op2;
  driver()->EthernetImplQueueTx(0, pending_op1.Init(netbuf_size, payload1), TxOp::Callback,
                                &pending_op1);
  driver()->EthernetImplQueueTx(0, pending_op2.Init(netbuf_size, payload2), TxOp::Callback,
                                &pending_op2);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  // Complete 2 in-flight writes with malformed request buffers (absent request.data and
  // unregistered vmo_id). HandleWriteCompletion must drop both bad requests without failing or
  // wiping out pending_tx_queue_.
  const size_t total_before = TotalQueuedCount(kTestBulkOutEpAddr);
  CompleteBatch(kTestBulkOutEpAddr, {
                                        BatchCompletionSpec{
                                            .status = ZX_OK,
                                            .actual_or_data = size_t{36},
                                            .request_data_mutation = RequestDataMutation::kUnset,
                                        },
                                        BatchCompletionSpec{
                                            .status = ZX_OK,
                                            .actual_or_data = size_t{36},
                                            .override_vmo_id = uint64_t{9999},
                                        },
                                    });
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 2u);
  EXPECT_EQ(TotalQueuedCount(kTestBulkOutEpAddr), total_before);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  // Completing the remaining 2 healthy in-flight writes drains both queued TX ops in FIFO order.
  CompleteBatch(kTestBulkOutEpAddr,
                {
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{36}},
                    BatchCompletionSpec{.status = ZX_OK, .actual_or_data = size_t{36}},
                });
  Endpoint(kTestBulkOutEpAddr)->WaitForTotalQueued(total_before + 2);

  ASSERT_TRUE(pending_op1.status.has_value());
  EXPECT_OK(pending_op1.status.value());
  ASSERT_TRUE(pending_op2.status.has_value());
  EXPECT_OK(pending_op2.status.value());
  ASSERT_EQ(PendingCount(kTestBulkOutEpAddr), 2u);
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(0, payload1));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(1, payload2));

  // Verify StopDriver() completes cleanly with no UB in EndpointClient::Close().
  ASSERT_OK(StopDriver().status_value());
  WaitForClientCloseUnbind(driver_test(), kTestIntrEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkInEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkOutEpAddr);
}

TEST_F(Ax88772bDriverTest, QueueTxRejectsWraparoundAndNullBufferWithoutLeakingRequests) {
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
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
  }

  // Non-zero data_size with null data_buffer must also return ZX_ERR_INVALID_ARGS.
  for (size_t bad_len : {size_t{1}, size_t{64}}) {
    SCOPED_TRACE(bad_len);
    TxOp op;
    op.storage.assign(netbuf_size, 0);
    auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(op.storage.data());
    netbuf->data_buffer = nullptr;
    netbuf->data_size = bad_len;

    driver()->EthernetImplQueueTx(0, netbuf, TxOp::Callback, &op);
    ASSERT_TRUE(op.status.has_value());
    EXPECT_STATUS(op.status.value(), ZX_ERR_INVALID_ARGS);
    EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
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
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), asix_88772b::kWriteReqCount);
}

// ============================================================================
// 6. Teardown, Unexpected Endpoint Unbind & Async Stop
// ============================================================================

TEST_F(Ax88772bDriverTest, StopCallsFidlCancelAllOnAllEndpointsAndUnbindsCleanly) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));

  TxOp tx_op;
  driver()->EthernetImplQueueTx(0, tx_op.Init(netbuf_size, MakePayload(64, 0x42)), TxOp::Callback,
                                &tx_op);
  ASSERT_TRUE(tx_op.status.has_value());
  EXPECT_OK(tx_op.status.value());
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);

  ASSERT_OK(StopDriver().status_value());

  WaitForClientCloseUnbind(driver_test(), kTestIntrEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkInEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkOutEpAddr);

  EXPECT_EQ(CancelAllCount(kTestIntrEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkInEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkOutEpAddr), 1u);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), 0u);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, StopHandlesCancelAllNotPresentBadStateAndPeerClosedCleanly) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));

  TxOp tx_op;
  driver()->EthernetImplQueueTx(0, tx_op.Init(netbuf_size, MakePayload(64, 0x10)), TxOp::Callback,
                                &tx_op);
  ASSERT_TRUE(tx_op.status.has_value());
  EXPECT_OK(tx_op.status.value());
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);

  // Inject ZX_ERR_IO_NOT_PRESENT on intr, ZX_ERR_BAD_STATE on bulk_in (controller stopped), and
  // close bulk_out peer before Stop.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kTestIntrEpAddr).set_cancel_all_error(ZX_ERR_IO_NOT_PRESENT);
    env.usb_fidl().fake_endpoint(kTestBulkInEpAddr).set_cancel_all_error(ZX_ERR_BAD_STATE);
    env.usb_fidl().fake_endpoint(kTestBulkOutEpAddr).Disconnect();
  });
  Endpoint(kTestBulkOutEpAddr)->WaitForUnbind();

  ASSERT_OK(StopDriver().status_value());

  WaitForClientCloseUnbind(driver_test(), kTestIntrEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkInEpAddr);

  EXPECT_EQ(CancelAllCount(kTestIntrEpAddr), 1u);
  EXPECT_EQ(CancelAllCount(kTestBulkInEpAddr), 1u);
  EXPECT_EQ(PendingCount(kTestIntrEpAddr), 0u);
  EXPECT_EQ(PendingCount(kTestBulkInEpAddr), 0u);
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, StopDefersCompleterUntilInFlightTxCompletionExits) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  struct BlockingTxState {
    libsync::Completion entered;
    libsync::Completion allow_exit;
    std::atomic<bool> exited{false};
    std::optional<zx_status_t> status;
  } tx_state;

  std::vector<uint8_t> storage(netbuf_size, 0);
  std::vector<uint8_t> payload = MakePayload(64, 0x33);
  auto* netbuf = reinterpret_cast<ethernet_netbuf_t*>(storage.data());
  netbuf->data_buffer = payload.data();
  netbuf->data_size = payload.size();

  auto blocking_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t* cb_netbuf) {
    auto* state = static_cast<BlockingTxState*>(cookie);
    state->status = status;
    state->entered.Signal();
    state->allow_exit.Wait();
    state->exited.store(true, std::memory_order_release);
  };

  asix_88772b::Ax88772b* drv = driver();
  std::thread tx_thread([drv, netbuf, blocking_cb, &tx_state]() {
    drv->EthernetImplQueueTx(0, netbuf, blocking_cb, &tx_state);
  });
  auto join_tx_thread = fit::defer([&]() {
    Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all(nullptr);
    tx_state.allow_exit.Signal();
    if (tx_thread.joinable()) {
      tx_thread.join();
    }
  });

  // Wait until TransmitAndDrain has already queued the FIDL request, decremented
  // requeues_in_progress_ to 0, and entered op.Complete() with tx_completions_in_progress_ == 1.
  tx_state.entered.Wait();
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);

  bool posted_allow_exit = false;
  async_dispatcher_t* fg_dispatcher =
      driver_test().runtime().GetForegroundDispatcher()->async_dispatcher();
  Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all([&, fg_dispatcher]() {
    // Stop() is blocked on fg_dispatcher inside bulk_out_ep_.client().wire_sync()->CancelAll(),
    // so this task cannot execute until Stop() has observed tx_completions_in_progress_ > 0,
    // stored stop_completer_, and returned.
    ASSERT_OK(async::PostTask(fg_dispatcher, [&]() {
      posted_allow_exit = true;
      tx_state.allow_exit.Signal();
    }));
  });

  ASSERT_OK(StopDriver().status_value());
  Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all(nullptr);

  EXPECT_TRUE(posted_allow_exit);
  EXPECT_TRUE(tx_state.exited.load(std::memory_order_acquire));
  ASSERT_TRUE(tx_state.status.has_value());
  EXPECT_OK(tx_state.status.value());

  tx_thread.join();
}

TEST_F(Ax88772bDriverTest, UnexpectedEndpointUnbindGoesOfflineFailsPendingTxAndStopsCleanly) {
  const size_t netbuf_size = QueryNetbufSize();

  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));
  ASSERT_NO_FATAL_FAILURE(SendLinkState(true, /*expect_bulk_in_queue=*/true));
  ASSERT_EQ(ifc.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE}));

  // Exhaust all 4 write requests and queue 2 pending TX ops in pending_tx_queue_.
  std::array<TxOp, asix_88772b::kWriteReqCount> in_flight_ops;
  for (size_t i = 0; i < in_flight_ops.size(); ++i) {
    driver()->EthernetImplQueueTx(
        0, in_flight_ops[i].Init(netbuf_size, MakePayload(32, static_cast<uint8_t>(i))),
        TxOp::Callback, &in_flight_ops[i]);
    ASSERT_TRUE(in_flight_ops[i].status.has_value());
    EXPECT_OK(in_flight_ops[i].status.value());
  }
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

  TxOp pending_op1;
  TxOp pending_op2;
  driver()->EthernetImplQueueTx(0, pending_op1.Init(netbuf_size, MakePayload(40, 0xD1)),
                                TxOp::Callback, &pending_op1);
  driver()->EthernetImplQueueTx(0, pending_op2.Init(netbuf_size, MakePayload(44, 0xD2)),
                                TxOp::Callback, &pending_op2);
  EXPECT_FALSE(pending_op1.status.has_value());
  EXPECT_FALSE(pending_op2.status.has_value());

  // Server abruptly closes the bulk OUT endpoint channel mid-session.
  driver_test().RunInEnvironmentTypeContext([](Ax88772bTestEnvironment& env) {
    env.usb_fidl().fake_endpoint(kTestBulkOutEpAddr).Disconnect();
  });
  Endpoint(kTestBulkOutEpAddr)->WaitForUnbind();

  // Pump the foreground dispatcher event-driven until OnEndpointUnbind notifies offline and
  // completes both pending TX ops.
  driver_test().runtime().RunUntil(
      [&]() {
        return ifc.status_history.size() >= 3u && pending_op1.status.has_value() &&
               pending_op2.status.has_value();
      },
      zx::duration::infinite());

  EXPECT_EQ(ifc.status_history, (std::vector<uint32_t>{0u, ETHERNET_STATUS_ONLINE, 0u}));
  ASSERT_TRUE(pending_op1.status.has_value());
  EXPECT_STATUS(pending_op1.status.value(), ZX_ERR_PEER_CLOSED);
  ASSERT_TRUE(pending_op2.status.has_value());
  EXPECT_STATUS(pending_op2.status.value(), ZX_ERR_PEER_CLOSED);

  // Subsequent QueueTx immediately fails with ZX_ERR_PEER_CLOSED.
  TxOp after_unbind_op;
  driver()->EthernetImplQueueTx(0, after_unbind_op.Init(netbuf_size, MakePayload(32, 0xFF)),
                                TxOp::Callback, &after_unbind_op);
  ASSERT_TRUE(after_unbind_op.status.has_value());
  EXPECT_STATUS(after_unbind_op.status.value(), ZX_ERR_PEER_CLOSED);

  // StopDriver() still completes cleanly even with bulk OUT already unbound.
  ASSERT_OK(StopDriver().status_value());
  WaitForClientCloseUnbind(driver_test(), kTestIntrEpAddr);
  WaitForClientCloseUnbind(driver_test(), kTestBulkInEpAddr);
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
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);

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
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(asix_88772b::kWriteReqCount);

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
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 0u);
}

TEST_F(Ax88772bDriverTest, StopDefersUntilInFlightSetParamCompletes) {
  libsync::Completion entered;
  std::mutex resume_mutex;
  fit::callback<void()> resume_control_in;
  zx_status_t param_status = ZX_ERR_INTERNAL;

  auto release_control_in = [&]() {
    fit::callback<void()> complete;
    {
      std::lock_guard<std::mutex> lock(resume_mutex);
      complete = std::move(resume_control_in);
    }
    if (complete) {
      complete();
    }
  };

  SetOnControlIn([&](uint8_t request, fit::callback<void()> complete) {
    if (request == ASIX_REQ_RX_CONTROL_READ) {
      {
        std::lock_guard<std::mutex> lock(resume_mutex);
        resume_control_in = std::move(complete);
      }
      entered.Signal();
    } else {
      complete();
    }
  });

  asix_88772b::Ax88772b* drv = driver();
  std::thread param_thread([&]() {
    param_status = drv->EthernetImplSetParam(ETHERNET_SETPARAM_PROMISC, 1, nullptr, 0);
  });
  auto cleanup = fit::defer([&]() {
    Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all(nullptr);
    SetOnControlIn(nullptr);
    release_control_in();
    if (param_thread.joinable()) {
      param_thread.join();
    }
  });

  entered.Wait();

  bool posted_allow_exit = false;
  async_dispatcher_t* fg_dispatcher =
      driver_test().runtime().GetForegroundDispatcher()->async_dispatcher();
  Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all([&, fg_dispatcher]() {
    ASSERT_OK(async::PostTask(fg_dispatcher, [&]() {
      posted_allow_exit = true;
      release_control_in();
    }));
  });

  ASSERT_OK(StopDriver().status_value());
  Endpoint(kTestBulkOutEpAddr)->set_on_cancel_all(nullptr);
  SetOnControlIn(nullptr);
  ASSERT_TRUE(posted_allow_exit);
  EXPECT_EQ(RxControlReg(), static_cast<uint16_t>(kExpectedInitialRxControl | ASIX_RX_CTRL_PRO));
  param_thread.join();

  EXPECT_OK(param_status);
}

TEST_F(Ax88772bDriverTest, QueueTxPreservesSubmissionOrderUnderConcurrency) {
  const size_t netbuf_size = QueryNetbufSize();
  MockEthernetIfc ifc;
  const ethernet_ifc_protocol_t proto = ifc.proto();
  ASSERT_OK(driver()->EthernetImplStart(&proto));

  const std::vector<uint8_t> payload1 = MakePayload(36, 0x11);
  const std::vector<uint8_t> payload2 = MakePayload(48, 0x22);

  struct BlockingTxState {
    libsync::Completion entered;
    libsync::Completion allow_exit;
    std::optional<zx_status_t> status;
  } op1_state;

  std::vector<uint8_t> op1_storage(netbuf_size, 0);
  auto* op1_netbuf = reinterpret_cast<ethernet_netbuf_t*>(op1_storage.data());
  op1_netbuf->data_buffer = payload1.data();
  op1_netbuf->data_size = payload1.size();

  auto op1_cb = [](void* cookie, zx_status_t status, ethernet_netbuf_t* netbuf) {
    auto* state = static_cast<BlockingTxState*>(cookie);
    state->status = status;
    state->entered.Signal();
    state->allow_exit.Wait();
  };

  TxOp op2;
  asix_88772b::Ax88772b* drv = driver();
  std::thread t1([&]() { drv->EthernetImplQueueTx(0, op1_netbuf, op1_cb, &op1_state); });
  auto cleanup = fit::defer([&]() {
    op1_state.allow_exit.Signal();
    if (t1.joinable()) {
      t1.join();
    }
  });

  // Wait until t1 has queued request 1 and is inside op1.Complete() with tx_submitting_ == true.
  op1_state.entered.Wait();
  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(1);

  // Submit op2 concurrently while t1 is still inside TransmitAndDrain; it must queue behind op1
  // instead of grabbing another free write request and overtaking it.
  drv->EthernetImplQueueTx(0, op2.Init(netbuf_size, payload2), TxOp::Callback, &op2);
  EXPECT_FALSE(op2.status.has_value());
  EXPECT_EQ(PendingCount(kTestBulkOutEpAddr), 1u);

  op1_state.allow_exit.Signal();
  t1.join();

  ASSERT_TRUE(op1_state.status.has_value());
  EXPECT_OK(op1_state.status.value());
  ASSERT_TRUE(op2.status.has_value());
  EXPECT_OK(op2.status.value());

  Endpoint(kTestBulkOutEpAddr)->WaitForPendingRequests(2);
  ASSERT_EQ(PendingCount(kTestBulkOutEpAddr), 2u);
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(0, payload1));
  ASSERT_NO_FATAL_FAILURE(VerifyAsixTxRequestAt(1, payload2));
}

}  // namespace
